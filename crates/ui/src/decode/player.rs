//! The decode thread of one watched lane, and the handle the window drives it
//! with.

use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::thread::JoinHandle;
use std::time::Duration;
use std::time::Instant;

use cpal::traits::DeviceTrait;
use cpal::traits::StreamTrait;
use siphon_shared::riffle::Class;
use siphon_shared::riffle::StreamConfig;
use siphon_shared::riffle::StreamKey;
use siphon_shared::settings::SoundOutput;

use super::DecodedFrame as Frame;
use super::PlayerCmd;
use super::Stats;
use super::backend::HwDevice;
use super::backend::VideoDecoder;
use super::clock::Ring;
use super::clock::ticks_to_ms;
use super::lanes::Lanes;
use super::lanes::Route;
use super::output;
use super::seek::Seek;
use super::shared::Counters;
use super::shared::Fault;
use super::shared::Shared;
use super::slot::SlotFrame;
use super::slot::VideoSlot;
use super::sound::AudioSpec;
use super::sound::RING_SECONDS;
use super::sound::Sound;
use super::tap::AudioTap;
use super::tape::Tape;
use crate::media::Bell;
use crate::media::Feed;
use crate::media::FeedMsg;
use crate::media::Packet;

/// One watched lane's player: a decode thread fed by `feed`, presenting
/// into `slot` and sounding through the output device. The UI thread
/// drives it with [`Player::seek`]/[`Player::close`] and reads
/// [`Player::position`] for its `StreamPlayback` heartbeat.
pub struct Player {
    commands: Commands,
    thread: Option<JoinHandle<()>>,
    /// Tells the decode thread to end.
    stop: Arc<AtomicBool>,
    shared: Shared,
    /// The device last asked for.
    output: Option<SoundOutput>,
}

impl Player {
    /// Starts decoding `key`'s stream off `feed` (the connection's packet
    /// feed). The lane number its packets carry is learned from its first
    /// configuration message.
    ///
    /// It sounds on `output`, or on the system's default device while that one
    /// is not connected. Without any device it plays on in silence until there
    /// is one, and [`Player::error`] says so.
    ///
    /// # Errors
    ///
    /// A thread could not spawn. (A codec the GPU cannot decode is not an
    /// error here: see [`Player::error`].)
    pub fn start(
        feed: Feed,
        key: StreamKey,
        device: Arc<HwDevice>,
        audible: bool,
        output: Option<SoundOutput>,
    ) -> eros::Result<Self> {
        // The first device's shape sizes the ring and gives the resampler its
        // target, and it stays when another device takes over.
        let spec = AudioSpec::of(output.as_ref());
        let shared = Shared::new(spec.channels, spec.sample_rate, RING_SECONDS);
        shared.counters.audible.store(audible, Ordering::Relaxed);

        // Unbounded, so that no seek or speed change is lost while the decode
        // thread is busy.
        let (sender, commands) = kanal::unbounded();
        let sender = Commands {
            sender,
            bell: Arc::clone(&feed.bell),
        };
        let stop = Arc::new(AtomicBool::new(false));
        let runner = Runner::new(
            feed,
            commands,
            Arc::clone(&stop),
            key,
            shared.clone(),
            Some(device),
            Sound::new(spec),
        );
        let thread = {
            let sound = Output::new(output.clone(), sender.clone());
            spawn("siphon-decode", move || runner.run(sound))?
        };
        Ok(Self {
            commands: sender,
            thread: Some(thread),
            stop,
            shared,
            output,
        })
    }

    /// Whether what plays has no picture.
    #[must_use]
    pub fn is_sound_only(&self) -> bool {
        self.shared.counters.sound_origin_ms.load(Ordering::Relaxed) != i64::MIN
    }

    /// Whether it has a picture to show, or played a sound where there is none.
    /// It has none from [`Player::set_picture`] closing it until the next frame.
    #[must_use]
    pub fn has_started(&self) -> bool {
        let counters = &self.shared.counters;
        counters.pictured.load(Ordering::Relaxed)
            || (self.is_sound_only() && counters.audio_packets.load(Ordering::Relaxed) > 0)
    }

    /// The picture's width over its height, which is known before the first one.
    #[must_use]
    pub fn shape(&self) -> Option<f32> {
        let size = self.shared.counters.size.load(Ordering::Relaxed);
        let (width, height) = ((size >> 16) as u16, size as u16);
        (width > 0 && height > 0).then(|| f32::from(width) / f32::from(height))
    }

    /// Broadcast milliseconds of the newest media received, which runs ahead
    /// of the playlist's edge while a segment is still downloading.
    #[must_use]
    pub fn newest_pts(&self) -> Option<u64> {
        u64::try_from(self.shared.counters.newest_ms.load(Ordering::Relaxed))
            .ok()
            .filter(|ms| *ms > 0)
    }

    /// A seek went to the daemon: clear what is playing and hold what arrives,
    /// which can be the new position already, until [`Self::seek`] says where
    /// that starts. `target_ms` is `None` for the live edge.
    pub fn seek_sent(&self, target_ms: Option<u64>) {
        self.shared.counters.seeking_to.store(
            target_ms.map_or(i64::MIN, |ms| i64::try_from(ms).unwrap_or(i64::MAX)),
            Ordering::Relaxed,
        );
        self.send(PlayerCmd::SeekSent);
    }

    /// Seeks: `target_ms` is the user's target (broadcast ms, for the
    /// discard), `start_pts_ms` where the daemon actually started.
    pub fn seek(&self, target_ms: u64, start_pts_ms: u64) {
        self.send(PlayerCmd::Seek {
            target_ms,
            start_pts_ms,
        });
    }

    /// The daemon refused the seek that was sent.
    pub fn seek_refused(&self) {
        self.send(PlayerCmd::SeekRefused);
    }

    /// The first and the last broadcast millisecond that [`Self::seek_here`] can
    /// go to.
    #[must_use]
    pub fn reach(&self) -> Option<(u64, u64)> {
        let from = u64::try_from(self.shared.counters.reach_from.load(Ordering::Relaxed)).ok()?;
        let to = u64::try_from(self.shared.counters.reach_to.load(Ordering::Relaxed)).ok()?;
        Some((from, to))
    }

    /// Seeks in what was received, which takes no answer of the daemon. Check
    /// [`Self::reach`] first, and [`Self::take_missed`] later.
    pub fn seek_here(&self, target_ms: u64) {
        let target = i64::try_from(target_ms).unwrap_or(i64::MAX);
        self.shared
            .counters
            .seeking_to
            .store(target, Ordering::Relaxed);
        self.send(PlayerCmd::SeekHere(target_ms));
    }

    /// The target of a [`Self::seek_here`] that came too late, once.
    #[must_use]
    pub fn take_missed(&self) -> Option<u64> {
        u64::try_from(
            self.shared
                .counters
                .missed
                .swap(i64::MIN, Ordering::Relaxed),
        )
        .ok()
    }

    /// Keeps this much of what has played, to seek back in.
    pub fn keep_behind(&self, back: Duration) {
        let back_ms = i64::try_from(back.as_millis()).unwrap_or(i64::MAX);
        self.shared
            .counters
            .back_ms
            .store(back_ms, Ordering::Relaxed);
    }

    fn send(&self, cmd: PlayerCmd) {
        self.commands.send(cmd);
    }

    /// Sets whether this wall player's audio is routed to the output. The
    /// ring is consumed either way, so unmuting lands at the live point.
    pub fn set_audible(&self, audible: bool) {
        self.shared
            .counters
            .audible
            .store(audible, Ordering::Relaxed);
    }

    /// Moves the sound to another device; `None` is the system's default.
    pub fn set_output(&mut self, output: Option<&SoundOutput>) {
        if self.output.as_ref() != output {
            self.output = output.cloned();
            self.send(PlayerCmd::SetOutput(self.output.clone()));
        }
    }

    /// Per-stream mixer gain (linear 0..4; 1.0 is unity).
    pub fn set_gain(&self, gain: f32) {
        let gain = if gain.is_finite() { gain } else { 1.0 };
        self.shared
            .counters
            .gain
            .store(gain.clamp(0.0, 4.0).to_bits(), Ordering::Relaxed);
    }

    /// Per-stream mixer pan/balance (-1 left .. 0 center .. 1 right).
    pub fn set_pan(&self, pan: f32) {
        let pan = if pan.is_finite() { pan } else { 0.0 };
        self.shared
            .counters
            .pan
            .store(pan.clamp(-1.0, 1.0).to_bits(), Ordering::Relaxed);
    }

    /// Shared output tap and sync-delay handle for group audio sync.
    #[must_use]
    pub fn tap(&self) -> Arc<AudioTap> {
        Arc::clone(&self.shared.tap)
    }

    /// Sets the playback tempo (catch-up): 1.0 normal, above 1.0 speeds up
    /// with WSOLA audio stretching.
    pub fn set_speed(&self, speed: f32) {
        self.send(PlayerCmd::SetSpeed(sanitize_speed(speed)));
    }

    /// Pauses, or plays on from the same place. What arrives meanwhile is held,
    /// up to a bound: whoever pauses for longer seeks when it goes on. A seek
    /// sent while paused shows the picture it lands on.
    pub fn set_paused(&self, paused: bool) {
        self.send(PlayerCmd::Pause(paused));
    }

    /// Decodes the picture on `device`, or with `None` closes the decoder and
    /// goes on with the sound alone. The compressed packets are then kept from
    /// the last keyframe on, so that the picture is back as fast as those
    /// decode. Paused there are none, and it takes a seek to show one again.
    pub fn set_picture(&self, device: Option<Arc<HwDevice>>) {
        self.send(PlayerCmd::SetPicture(device));
    }

    /// Silences it and tells the decode thread to end, without waiting: that one
    /// may be in the middle of a frame, and this is the window's thread. The
    /// audio stream and the decoders go with it. [`join_closed`] waits.
    pub fn close(&mut self) {
        self.set_audible(false);
        self.stop.store(true, Ordering::Relaxed);
        self.commands.bell.ring();
        if let Some(thread) = self.thread.take() {
            let mut closing = lock_closing();
            closing.retain(|thread| !thread.is_finished());
            closing.push(thread);
        }
    }

    /// The playhead in broadcast milliseconds, when a seek has anchored
    /// it. `None` on a live lane (the heartbeat reports `Live`).
    #[must_use]
    pub fn position(&self) -> Option<i64> {
        if self.shared.counters.seeking_to.load(Ordering::Relaxed) != i64::MIN {
            return None;
        }
        self.shared.clock.broadcast_ms(&self.shared.ring)
    }

    /// The current audio output or decode failure, for the Watch tab to show.
    #[must_use]
    pub fn error(&self) -> Option<String> {
        self.shared.first_fault()
    }

    /// The decode counters so far, presented filled in from the slot
    /// (the renderer owns that count; the decode thread's snapshot
    /// leaves it zero).
    #[must_use]
    pub fn stats(&self) -> Stats {
        let mut stats = self.shared.counters.snapshot();
        stats.video_presented = self.shared.slot.presented_count();
        stats.video_dropped_late += self.shared.slot.late_count();
        stats
    }

    /// Whether the decode thread has ended (its feed closed, or it was
    /// stopped). The window's watch tick uses it to notice a dead lane.
    pub fn is_finished(&self) -> bool {
        self.thread.as_ref().is_none_or(JoinHandle::is_finished)
    }

    /// The slot the renderer presents from.
    pub const fn slot(&self) -> &Arc<VideoSlot> {
        &self.shared.slot
    }

    /// Broadcast-ms pts of the last frame this player put to its
    /// slot: the consumed position the daemon's flow control should
    /// pace against (a muted lane that never reports leaves the
    /// daemon estimating from wall time alone, measured as
    /// producer pause/supersede cycles at segment cadence).
    /// `None` until the first put.
    #[must_use]
    pub fn last_put_pts(&self) -> Option<u64> {
        let seeking_to = self.shared.counters.seeking_to.load(Ordering::Relaxed);
        let sound_origin_ms = self
            .shared
            .counters
            .sound_origin_ms
            .load(Ordering::Relaxed)
            .max(self.shared.counters.heard_origin_ms.load(Ordering::Relaxed));
        let pts = if seeking_to != i64::MIN {
            seeking_to
        } else if sound_origin_ms != i64::MIN
            && let Some(heard) = self
                .shared
                .clock
                .position_ms(&self.shared.ring, sound_origin_ms)
        {
            heard
        } else {
            self.shared.counters.last_put_pts.load(Ordering::Relaxed)
        };
        match pts {
            i64::MIN => None,
            pts => u64::try_from(pts).ok(),
        }
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        self.close();
    }
}

/// The decode threads of closed players that may still run.
static CLOSING: Mutex<Vec<JoinHandle<()>>> = Mutex::new(Vec::new());

fn lock_closing() -> std::sync::MutexGuard<'static, Vec<JoinHandle<()>>> {
    CLOSING
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Waits for the threads of all closed players. Called before the program ends:
/// the graphics driver must not be taken down under a thread that decodes.
pub fn join_closed() {
    let closing = std::mem::take(&mut *lock_closing());
    for thread in closing {
        let _ = thread.join();
    }
}

/// Where a player's commands go.
#[derive(Clone)]
struct Commands {
    sender: kanal::Sender<PlayerCmd>,
    /// The decode thread's, which its feed rings too.
    bell: Arc<Bell>,
}

impl Commands {
    fn send(&self, command: PlayerCmd) {
        // Fails only once the decode thread has ended.
        let _ = self.sender.send(command);
        self.bell.ring();
    }
}

fn spawn(name: &str, body: impl FnOnce() + Send + 'static) -> eros::Result<JoinHandle<()>> {
    std::thread::Builder::new()
        .name(name.to_owned())
        .spawn(body)
        .map_err(|failure| eros::error!("spawn {name}: {failure}"))
}

/// Builds the output stream on `device` at `spec`, pulling from `ring`
/// (the callback owns clones; silence fills an underrun and freezes the
/// clock by not counting it — see `Clock`). The stream is left paused:
/// the decode loop starts it once the first samples exist, so an empty
/// ring waiting on the lane open is not counted as underruns. Called on
/// the decode thread, which `lost` tells when the stream is no longer good.
fn build_stream(
    device: &cpal::Device,
    spec: AudioSpec,
    ring: &Arc<Ring>,
    counters: &Arc<Counters>,
    tap: &Arc<AudioTap>,
    lost: impl Fn() + Send + 'static,
) -> eros::Result<cpal::Stream> {
    let config = cpal::StreamConfig {
        channels: spec.channels,
        sample_rate: spec.sample_rate,
        buffer_size: cpal::BufferSize::Default,
    };
    let ring = Arc::clone(ring);
    let counters = Arc::clone(counters);
    let tap = Arc::clone(tap);
    let channels = usize::from(spec.channels);
    // Another device goes on as loud as the one before it.
    let mut last_gain = counters.target_gain();
    let mut last_pan = f32::from_bits(counters.pan.load(Ordering::Relaxed));
    let stream = device
        .build_output_stream(
            config,
            move |data: &mut [f32], info: &cpal::OutputCallbackInfo| {
                counters
                    .asked
                    .fetch_max(data.len() as u64, Ordering::Relaxed);
                // When the first frame of this buffer is heard.
                let time = info.timestamp();
                let plays_at = Instant::now() + time.playback.duration_since(time.callback);
                // A sync delay plays silence without consuming the ring, which
                // freezes the clock, and the video paced by it.
                let silent = tap.take_delay(data.len() / channels) * channels;
                let (silence, data) = data.split_at_mut(silent);
                silence.fill(0.0);
                let read = ring.pop(data);
                let frames = read / channels;
                tap.record(
                    &data[..read],
                    channels,
                    plays_at,
                    silent == 0 && read == data.len(),
                );
                if frames > 0 {
                    let target_gain = counters.target_gain();
                    let target_pan = f32::from_bits(counters.pan.load(Ordering::Relaxed));
                    let gain_step = (target_gain - last_gain) / frames as f32;
                    let pan_step = (target_pan - last_pan) / frames as f32;
                    for (index, frame) in data[..frames * channels]
                        .chunks_exact_mut(channels)
                        .enumerate()
                    {
                        let at = (index + 1) as f32;
                        let gain = gain_step.mul_add(at, last_gain);
                        let pan = pan_step.mul_add(at, last_pan).clamp(-1.0, 1.0);
                        if channels == 2 {
                            let (left, right) = if pan >= 0.0 {
                                (1.0 - pan, 1.0)
                            } else {
                                (1.0, 1.0 + pan)
                            };
                            frame[0] *= gain * left;
                            frame[1] *= gain * right;
                        } else {
                            for sample in frame.iter_mut() {
                                *sample *= gain;
                            }
                        }
                    }
                    last_gain = target_gain;
                    last_pan = target_pan;
                }
                data[read..].fill(0.0);
                if read < data.len() {
                    counters.underruns.fetch_add(1, Ordering::Relaxed);
                }
            },
            move |failure| match failure.kind() {
                cpal::ErrorKind::Xrun
                | cpal::ErrorKind::RealtimeDenied
                | cpal::ErrorKind::DeviceChanged => {
                    tracing::debug!(target: "media", "audio output: {failure}");
                }
                _ => {
                    tracing::warn!(target: "media", "audio output: {failure}");
                    lost();
                }
            },
            None,
        )
        .map_err(|failure| eros::error!("audio stream: {failure}"))?;
    Ok(stream)
}

/// The most feed messages a seek holds, and for how long, before playing them
/// without an answer.
const HELD_MAX: usize = 8192;
const HELD_FOR: Duration = Duration::from_secs(10);

/// What the decode thread has to do next.
enum InMsg {
    Feed(FeedMsg),
    /// The feed's sender is gone: the stream was closed.
    FeedClosed,
    Cmd(PlayerCmd),
}

/// How long until a device that was missing is looked for again.
const OUTPUT_RETRY: Duration = Duration::from_secs(2);

/// How long until an output that failed is opened again, after `failures` in a
/// row before it. A driver that sets its devices up anew refuses for a moment,
/// and waiting all of [`OUTPUT_RETRY`] for that is a hole in the sound.
fn reopen_after(failures: u32) -> Duration {
    const FIRST: Duration = Duration::from_millis(100);
    FIRST
        .saturating_mul(2_u32.saturating_pow(failures))
        .min(OUTPUT_RETRY)
}

/// The audio output, on the decode thread for the thread's life.
struct Output {
    /// Where to play; `None` is the system's default device.
    wanted: Option<SoundOutput>,
    /// `None` when it could not be built. The ring is then emptied at the pace
    /// it would play at, which keeps the clock and the picture going.
    stream: Option<cpal::Stream>,
    /// Tells `stream`'s failures from those of the ones before it, and when it
    /// was built.
    serial: u32,
    opened_at: Option<Instant>,
    /// Whether it is playing: from the first samples produced until a seek.
    /// An empty ring outside that is waiting, not an underrun.
    started: bool,
    /// When to look for a device again, while `wanted` is missing or nothing
    /// could be opened.
    retry_at: Option<Instant>,
    /// Outputs in a row that did not open, or failed as soon as they had.
    failures: u32,
    /// Up to when the ring was emptied without a stream.
    drained_at: Instant,
    /// Where a stream reports that it is lost.
    lost: Commands,
}

impl Output {
    fn new(wanted: Option<SoundOutput>, lost: Commands) -> Self {
        Self {
            wanted,
            stream: None,
            serial: 0,
            opened_at: None,
            started: false,
            retry_at: None,
            failures: 0,
            drained_at: Instant::now(),
            lost,
        }
    }

    /// Opens it again soon, and later each time that does not help.
    fn retry(&mut self) {
        self.retry_at = Some(Instant::now() + reopen_after(self.failures));
        self.failures = self.failures.saturating_add(1);
    }
}

/// What becomes of the feed.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Flow {
    Playing,
    /// Nothing plays, and [`Runner::held`] takes it.
    Paused,
    /// Paused and sought since: it is decoded until it has given the one picture
    /// that shows where the seek went.
    Previewing,
}

/// The picture of a player, from its packets to the slot.
struct Picture {
    /// `None` while no picture is wanted. A decoder that is still open then
    /// goes on until the next keyframe (see [`Runner::goes_dark`]).
    device: Option<Arc<HwDevice>>,
    decoder: Option<VideoDecoder>,
    /// Whether the decoder has failed since its last frame.
    broken: bool,
    /// Decoders opened since the last frame, to replace a failing one.
    reopens: u32,
    /// The picture was just opened again, and is decoded up to the clock. Only
    /// what is due now is shown, not what was passed on the way.
    rejoining: bool,
    /// The speed at which the decoder last could not keep up. Near it, the
    /// frames that no other needs are left out.
    overrun_at: Option<f32>,
    /// Packets held back because `pending` is at [`DEFER_BOUND`]. A
    /// compressed packet pins no decoder surface, and holding it lets the
    /// audio packets behind it decode first. While the picture is closed, all of
    /// them since the last keyframe the clock has passed.
    deferred: VecDeque<Packet>,
    /// Decoded frames waiting for the clock to reach them, in pts order.
    /// They wait here rather than in a sleep, because this thread also
    /// decodes the audio that the clock runs on.
    pending: VecDeque<SlotFrame>,
    /// The newest frame decoded, in milliseconds as `SlotFrame` has them. After a
    /// change of quality everything up to `shown_ms` is there already: the new
    /// one starts at a keyframe before it.
    newest_ms: i64,
    shown_ms: i64,
}

impl Picture {
    const fn new(device: Option<Arc<HwDevice>>) -> Self {
        Self {
            device,
            decoder: None,
            broken: false,
            reopens: 0,
            rejoining: false,
            overrun_at: None,
            deferred: VecDeque::new(),
            pending: VecDeque::new(),
            newest_ms: i64::MIN,
            shown_ms: i64::MIN,
        }
    }

    /// Whether it is closed: none is wanted, and no decoder is left.
    const fn is_dark(&self) -> bool {
        self.device.is_none() && self.decoder.is_none()
    }

    /// Lets go of every packet and frame. A decoder given up on gets another
    /// chance with the next ones.
    fn start_over(&mut self) {
        self.deferred.clear();
        self.pending.clear();
        self.reopens = 0;
    }

    /// The timeline that `shown_ms` is on is over.
    const fn forget_shown(&mut self) {
        self.newest_ms = i64::MIN;
        self.shown_ms = i64::MIN;
    }
}

/// The decode thread's state and loop. One lane, one thread.
struct Runner {
    feed: Feed,
    commands: kanal::Receiver<PlayerCmd>,
    stop: Arc<AtomicBool>,
    shared: Shared,

    /// The stream being played (packets name only its lane number).
    key: StreamKey,
    /// The lane numbers that stream's packets carry, learned from its
    /// configuration messages.
    lanes: Lanes,
    /// The last configuration seen, to reopen from after an error.
    config: Option<StreamConfig>,
    /// The container origin (`VideoConfig::origin_ms`) that the clock's
    /// offset was anchored under, once known.
    origin_ms: Option<i64>,

    picture: Picture,
    sound: Sound,
    /// Current playback tempo.
    speed: f32,

    flow: Flow,
    seek: Seek,
    /// The feed since a seek was sent, while its answer is out, or since a
    /// pause.
    held: VecDeque<FeedMsg>,
    /// What was received, to seek in.
    tape: Tape,
}

/// Held decoded frames, those in the slot included, at which new video packets stop decoding until
/// `flush_pending` puts some.
///
/// Every one is video memory, 3 MB at 1080p. Fewer frames are late with more held,
/// but only once decoding is too slow for half a second or so.
pub const DEFER_BOUND: usize = 12;

/// How far behind the clock a frame may be, in milliseconds, before it makes way
/// for a newer one (see [`late_after_ms`]).
const LATE_MS: i64 = 40;

/// [`LATE_MS`], and what one of the largest buffers the output `asked` for plays
/// at `speed`. The clock goes ahead by that much at once, which makes the frames
/// of that time due together. They are not late: the display draws them one after
/// the other.
fn late_after_ms(per_second: u64, asked: u64, speed: f32) -> i64 {
    let step_ms = asked as f64 * 1000.0 / per_second.max(1) as f64 * f64::from(speed);
    LATE_MS.saturating_add(step_ms as i64)
}

/// Above this speed the video decoder may be too slow. Sound then goes first, and
/// packets of the picture are passed over to keep up with it.
const FAST: f32 = 1.5;

/// How much sound, in seconds of playing it, is decoded before more of the picture
/// when playing [`FAST`].
const FAST_SOUND: f64 = 0.5;

/// How long one AAC packet sounds: 1024 samples, at 48 kHz.
const AUDIO_PACKET_MS: i64 = 21;

/// How often a failing video decoder is replaced before giving up on it,
/// until the next configuration or seek.
const MAX_REOPENS: u32 = 3;

impl Runner {
    fn new(
        feed: Feed,
        commands: kanal::Receiver<PlayerCmd>,
        stop: Arc<AtomicBool>,
        key: StreamKey,
        shared: Shared,
        device: Option<Arc<HwDevice>>,
        sound: Sound,
    ) -> Self {
        Self {
            feed,
            commands,
            stop,
            shared,
            key,
            lanes: Lanes::default(),
            config: None,
            origin_ms: None,
            picture: Picture::new(device),
            sound,
            speed: 1.0,
            flow: Flow::Playing,
            seek: Seek::Done,
            held: VecDeque::new(),
            tape: Tape::default(),
        }
    }

    fn run(mut self, mut output: Output) {
        self.open_output(&mut output);
        while !self.stop.load(Ordering::Relaxed) {
            self.tend_output(&mut output);
            self.sound.fill_ring(&self.shared, self.speed);
            if self.is_short_of_sound()
                && let Some(message) = self.next_message()
            {
                if !self.handle(message, &mut output) {
                    break;
                }
                continue;
            }
            self.pass_over_late();
            // Deferred video goes ahead of what arrives: behind a feed that never
            // runs dry it would starve, and age past the late window. That is one
            // decode ahead of the next audio packet, and only below the bound.
            if self.frames_held() < DEFER_BOUND
                && !self.picture.is_dark()
                && let Some(packet) = self.picture.deferred.pop_front()
            {
                if self.goes_dark(&packet) {
                    self.close_picture();
                    self.picture.deferred.push_front(packet);
                } else {
                    self.on_packet(&packet, &mut output);
                }
                continue;
            }
            let Some(message) = self.next_message() else {
                // Frames wait on the clock and audio on the ring, which nothing
                // announces.
                if self.flow == Flow::Playing
                    && (!self.picture.pending.is_empty() || self.sound.has_more())
                {
                    std::thread::sleep(Duration::from_millis(4));
                    self.flush_pending();
                } else {
                    self.feed.bell.wait();
                }
                continue;
            };
            if !self.handle(message, &mut output) {
                break;
            }
        }
        tracing::debug!(target: "media", channel = self.key.channel, "decode thread stopped");
    }

    /// Decoded frames that wait to be shown.
    fn frames_held(&self) -> usize {
        self.picture.pending.len() + self.shared.slot.waiting()
    }

    /// How far behind the clock a frame of this stream may be.
    fn late_after_ms(&self) -> i64 {
        let spec = self.sound.spec;
        let per_second = u64::from(spec.sample_rate) * u64::from(spec.channels);
        // Without sound the clock is the wall's, which has no steps.
        let asked = if self.sound.is_open() {
            self.shared.counters.asked.load(Ordering::Relaxed)
        } else {
            0
        };
        late_after_ms(per_second, asked, self.speed)
    }

    /// Commands go first: a seek need not wait for what it throws away.
    fn next_message(&self) -> Option<InMsg> {
        if let Ok(Some(command)) = self.commands.try_recv() {
            return Some(InMsg::Cmd(command));
        }
        let message = self.feed.messages.try_recv();
        message.map_or(Some(InMsg::FeedClosed), |message| message.map(InMsg::Feed))
    }

    /// Whether the picture has to wait for sound to be decoded. With video decoded
    /// in the order it comes, a decoder that is too slow would hold the sound back,
    /// and that would stop and go.
    fn is_short_of_sound(&self) -> bool {
        if self.speed <= FAST || self.flow != Flow::Playing || !self.sound.is_open() {
            return false;
        }
        self.sound.waiting() < FAST_SOUND * f64::from(self.speed)
    }

    /// Goes on at a later keyframe when the next video packet should have been
    /// seen by now.
    fn pass_over_late(&mut self) {
        if self.speed <= FAST || self.flow != Flow::Playing || self.picture.is_dark() {
            return;
        }
        let Some(now_ms) = self.shared.now_ms() else {
            return;
        };
        let offset_ms = self.shared.clock.offset_ms().unwrap_or(0);
        let shown_at = |packet: &Packet| Some(self.container_ms(packet)? + offset_ms);
        let late_ms = now_ms.saturating_sub(self.late_after_ms());
        let is_late = self
            .picture
            .deferred
            .front()
            .and_then(shown_at)
            .is_some_and(|at| at < late_ms);
        if !is_late {
            return;
        }
        // The last one the clock has passed, or the first that is still to come.
        let mut next = None;
        for (index, packet) in self.picture.deferred.iter().enumerate().skip(1) {
            if !packet.keyframe {
                continue;
            }
            let is_due = shown_at(packet).is_some_and(|at| at < now_ms);
            if is_due || next.is_none() {
                next = Some(index);
            }
            if !is_due {
                break;
            }
        }
        let Some(next) = next else {
            return;
        };
        self.picture.deferred.drain(..next);
        self.shared
            .counters
            .video_dropped_late
            .fetch_add(next as u64, Ordering::Relaxed);
        self.picture.overrun_at = Some(
            self.picture
                .overrun_at
                .map_or(self.speed, |at| at.min(self.speed)),
        );
    }

    /// Opens the output on the device that is wanted, or on the system's default
    /// while that one is missing. What is in the ring goes on there.
    fn open_output(&self, output: &mut Output) {
        // The old one first: only one callback may empty the ring.
        output.stream = None;
        output.serial = output.serial.wrapping_add(1);
        output.retry_at = None;
        output.drained_at = Instant::now();
        let wanted = output.wanted.as_ref().and_then(output::find);
        if output.wanted.is_some() && wanted.is_none() {
            output.retry_at = Some(Instant::now() + OUTPUT_RETRY);
        }
        for device in wanted.into_iter().chain(output::system_default()) {
            let lost = {
                let (cmd, serial) = (output.lost.clone(), output.serial);
                move || {
                    cmd.send(PlayerCmd::OutputLost(serial));
                }
            };
            let (ring, counters) = (&self.shared.ring, &self.shared.counters);
            match build_stream(
                &device,
                self.sound.spec,
                ring,
                counters,
                &self.shared.tap,
                lost,
            ) {
                Ok(stream) => {
                    tracing::info!(target: "media", channel = self.key.channel, %device, "sound output");
                    output.stream = Some(stream);
                    break;
                }
                Err(error) => {
                    tracing::warn!(target: "media", channel = self.key.channel, %device, "{error}");
                }
            }
        }
        if output.stream.is_none() {
            let failure = "No sound: there is no output that works".to_owned();
            self.shared.set_fault(Fault::Output, Some(failure));
            output.retry();
            return;
        }
        self.shared.set_fault(Fault::Output, None);
        output.opened_at = Some(Instant::now());
        if std::mem::take(&mut output.started) {
            self.start_output(output);
        }
    }

    /// Opens the output again, for another device or because it was lost.
    fn change_output(&self, output: &mut Output) {
        // The sound stops for a moment, which moves it against its sync group.
        self.shared
            .counters
            .underruns
            .fetch_add(1, Ordering::Relaxed);
        self.open_output(output);
    }

    /// Looks for a missing device when it is time, and empties the ring while
    /// there is no stream to do it.
    fn tend_output(&self, output: &mut Output) {
        if output.stream.is_some() && output.retry_at.is_none() {
            return;
        }
        let now = Instant::now();
        if output.retry_at.is_some_and(|at| at <= now) {
            let found = output.wanted.as_ref().and_then(output::find).is_some();
            if found || output.stream.is_none() {
                self.change_output(output);
            } else {
                output.retry_at = Some(now + OUTPUT_RETRY);
            }
        }
        if output.stream.is_none() && output.started {
            let rate = self.sound.spec.sample_rate;
            let frames = now
                .saturating_duration_since(output.drained_at)
                .as_secs_f64()
                * f64::from(rate);
            let frames = frames as u32;
            self.shared
                .ring
                .skip(frames as usize * usize::from(self.sound.spec.channels));
            output.drained_at += Duration::from_secs(1) * frames / rate;
        }
    }

    /// Starts the output on the first samples produced.
    fn start_output(&self, output: &mut Output) {
        if output.started || self.flow != Flow::Playing {
            return;
        }
        output.started = true;
        output.drained_at = Instant::now();
        if let Some(stream) = &output.stream
            && let Err(failure) = stream.play()
        {
            self.note_fault(Fault::Output, format!("start the audio stream: {failure}"));
        }
    }

    fn pause_output(&self, output: &mut Output) {
        if !output.started {
            return;
        }
        output.started = false;
        if let Some(stream) = &output.stream
            && let Err(failure) = stream.pause()
        {
            self.note_fault(Fault::Output, format!("pause the audio stream: {failure}"));
        }
    }

    /// One message; `false` when the feed has closed.
    fn handle(&mut self, msg: InMsg, output: &mut Output) -> bool {
        match msg {
            InMsg::FeedClosed => return false,
            InMsg::Cmd(PlayerCmd::SetSpeed(speed)) => {
                self.speed = speed;
                // A tenth slower it may manage.
                if self.picture.overrun_at.is_some_and(|at| speed < at * 0.9) {
                    self.picture.overrun_at = None;
                }
                self.set_clock_speed();
                tracing::debug!(target: "media", channel = self.key.channel, speed, "playback speed");
            }
            InMsg::Cmd(PlayerCmd::SetOutput(wanted)) => {
                output.wanted = wanted;
                output.failures = 0;
                self.change_output(output);
            }
            InMsg::Cmd(PlayerCmd::OutputLost(serial)) if serial == output.serial => {
                // One that fails as soon as it is built must not be built again
                // and again.
                let brief = output
                    .opened_at
                    .is_some_and(|at| at.elapsed() < Duration::from_secs(1));
                if brief {
                    output.stream = None;
                    output.drained_at = Instant::now();
                    output.retry();
                } else {
                    output.failures = 0;
                    self.change_output(output);
                }
            }
            InMsg::Cmd(PlayerCmd::OutputLost(_)) => {}
            InMsg::Cmd(PlayerCmd::Pause(paused)) => self.set_paused(paused, output),
            InMsg::Cmd(PlayerCmd::SetPicture(device)) => self.set_picture(device),
            InMsg::Cmd(PlayerCmd::SeekSent) => {
                self.flush_for_seek();
                self.tape.clear();
                self.note_reach();
                if self.flow == Flow::Paused {
                    self.flow = Flow::Previewing;
                }
                self.seek = Seek::ask();
                self.pause_output(output);
            }
            InMsg::Cmd(PlayerCmd::SeekRefused) => {
                if self.seek.asked_since().is_some() {
                    self.release_sought(output);
                }
            }
            InMsg::Cmd(PlayerCmd::SeekHere(target_ms)) => self.seek_here(target_ms, output),
            InMsg::Cmd(PlayerCmd::Seek {
                target_ms,
                start_pts_ms,
            }) => {
                let announced = self.seek.asked_since().is_some();
                // Without the announcement there is still the old position to drop.
                if !announced {
                    self.flush_for_seek();
                    self.tape.clear();
                }
                self.on_seek(target_ms, start_pts_ms);
                if announced {
                    self.drop_old_feed();
                }
                self.release_sought(output);
            }
            InMsg::Feed(message) => {
                if let Some(since) = self.seek.asked_since() {
                    self.held.push_back(message);
                    // A seek the daemon never answered must not hold for good.
                    if self.held.len() > HELD_MAX || since.elapsed() > HELD_FOR {
                        self.release_sought(output);
                    }
                } else {
                    self.record(&message);
                    self.take_feed(message, output);
                }
            }
        }
        true
    }

    /// Plays a message, or holds it while paused.
    fn take_feed(&mut self, message: FeedMsg, output: &mut Output) {
        if self.flow != Flow::Paused {
            self.on_feed(message, output);
        } else if self.held.len() < HELD_MAX {
            self.held.push_back(message);
        }
    }

    fn set_paused(&mut self, paused: bool, output: &mut Output) {
        if paused != (self.flow == Flow::Playing) {
            return;
        }
        self.flow = if paused { Flow::Paused } else { Flow::Playing };
        self.set_clock_speed();
        if paused {
            if self.picture.device.is_none() {
                self.close_picture();
            }
            self.pause_output(output);
        } else if self.seek.asked_since().is_none() {
            if self.shared.ring.pushed_total() > self.shared.ring.popped_total() {
                self.start_output(output);
            }
            self.release_paused(output);
        }
    }

    /// The clock of a stream without audio runs on wall time, also while
    /// nothing plays.
    fn set_clock_speed(&self) {
        let speed = if self.flow == Flow::Playing {
            self.speed
        } else {
            0.0
        };
        self.shared.clock.set_speed(speed, &self.shared.ring);
    }

    fn on_feed(&mut self, message: FeedMsg, output: &mut Output) {
        match message {
            FeedMsg::Config {
                lane,
                key,
                config,
                seamless,
            } if key == self.key => {
                if !seamless || !self.lanes.is_bound() {
                    self.seek.config_came();
                    self.lanes.bind(lane);
                    self.on_config(config);
                } else if !self.seek.awaits_config() {
                    self.lanes.announce(lane, config);
                }
            }
            FeedMsg::Config { .. } => {}
            FeedMsg::Packet(_) if self.seek.awaits_config() => {}
            FeedMsg::Packet(packet) => {
                self.note_newest(&packet);
                if packet.class == Class::Video
                    && (self.picture.is_dark() || self.goes_dark(&packet))
                {
                    if self.picture.decoder.is_some() {
                        self.close_picture();
                    }
                    self.keep(packet);
                } else if packet.class == Class::Video
                    && (self.frames_held() >= DEFER_BOUND
                        || !self.picture.deferred.is_empty()
                        || self.speed > FAST)
                {
                    // Behind the packets already held: a later one decoded
                    // first loses its references.
                    self.picture.deferred.push_back(packet);
                } else {
                    self.on_packet(&packet, output);
                }
            }
        }
    }

    fn note_fault(&self, fault: Fault, message: String) {
        tracing::warn!(target: "media", channel = self.key.channel, "{message}");
        self.shared.set_fault(fault, Some(message));
    }

    fn on_config(&mut self, config: StreamConfig) {
        let origin_ms = config.origin_ms();
        // An origin-only re-send (the producer's anchor correction, once per
        // segment on TS lanes) must not flush the decoders.
        let same = self
            .config
            .as_ref()
            .is_some_and(|old| old.same_media(&config));
        if self.config.as_ref() != Some(&config) {
            // Computed from the origin that just changed.
            self.shared.counters.newest_ms.store(0, Ordering::Relaxed);
        }
        let sound_origin_ms = if config.is_sound_only() {
            origin_ms.unwrap_or(0)
        } else {
            i64::MIN
        };
        self.shared
            .counters
            .sound_origin_ms
            .store(sound_origin_ms, Ordering::Relaxed);
        self.config = Some(config);
        self.picture.forget_shown();
        if same {
            if let Some(new) = origin_ms {
                if let Some(old) = self.origin_ms {
                    if old != new {
                        // A small step only corrects the origin. After a large
                        // one, the times that packets are kept by mean
                        // something else.
                        if self.picture.is_dark() && old.abs_diff(new) > 1_000 {
                            self.picture.deferred.clear();
                        }
                        // What is left of the old timeline goes by its origin.
                        self.sound.stretch_rest(&self.shared, self.speed);
                    }
                    self.shared.clock.shift_offset(new.saturating_sub(old));
                }
                self.origin_ms = origin_ms;
            }
            self.anchor_by_origin();
            return;
        }
        self.origin_ms = origin_ms;
        // A seek's targets are in broadcast time. The clock loses that here, unless
        // the origin brings it back.
        let sought = self.shared.clock.offset_ms();
        self.seek.lose_clock(sought.filter(|_| origin_ms.is_some()));
        self.shared.clock.clear();
        self.shared.ring.discard_all();
        self.shared.slot.clear();
        self.picture.start_over();
        self.sound.forget_stretched();
        self.open_video();
        self.open_audio();
        self.anchor_by_origin();
    }

    /// Anchors a seek before its first frame, when the configuration says where
    /// the container's clock starts. Sound before the target is then known.
    fn anchor_by_origin(&mut self) {
        if self.origin_ms.is_some() {
            self.anchor(0);
        }
    }

    /// Goes on with `class` in another quality, from the packet that is played
    /// next. What was decoded before stays, and so does the clock.
    fn change_quality(&mut self, class: Class, new: StreamConfig) {
        if class == Class::Audio {
            // Mostly it is the same sound, and then its decoder just goes on.
            let kept = self.sound.is_open()
                && self
                    .config
                    .as_ref()
                    .is_some_and(|old| old.audio == new.audio);
            if !kept {
                if let Some(config) = &mut self.config {
                    config.audio = new.audio;
                }
                self.sound.stretch_rest(&self.shared, self.speed);
                self.open_audio();
            }
            return;
        }
        if let Some(mut old) = self.picture.decoder.take() {
            let timescale = old.timescale;
            match old.finish() {
                Ok(frames) => {
                    for frame in frames {
                        self.present_video(frame, timescale);
                    }
                }
                Err(failure) => {
                    tracing::debug!(target: "media", "the last frames of a quality: {failure}");
                }
            }
        }
        self.picture.shown_ms = self.picture.newest_ms;
        self.origin_ms = new.video.as_ref().and_then(|video| video.origin_ms);
        let size = new.video.as_ref().map(|video| (video.width, video.height));
        tracing::info!(target: "media", channel = self.key.channel, ?size, "another quality");
        if let Some(config) = &mut self.config {
            config.video = new.video;
        }
        self.picture.reopens = 0;
        // What was wrong with the quality before says nothing about this one.
        self.shared.set_fault(Fault::Video, None);
        self.open_video();
    }

    /// Whether the picture closes before `packet`, the next one to decode. It
    /// has to be a keyframe, because what is kept from there on has to decode on
    /// its own. A seek first gets the frame that anchors it.
    const fn goes_dark(&self, packet: &Packet) -> bool {
        self.picture.device.is_none()
            && packet.keyframe
            && matches!(self.flow, Flow::Playing)
            && !self.seek.awaits_anchor()
    }

    fn set_picture(&mut self, device: Option<Arc<HwDevice>>) {
        let reopens = device.is_some() && self.picture.is_dark();
        if reopens {
            self.trim_kept();
        }
        self.picture.device = device;
        if self.picture.device.is_none() {
            // No keyframe comes while paused, and the feed is held.
            if self.flow == Flow::Paused {
                self.close_picture();
            }
        } else if reopens {
            self.picture.rejoining = self.flow == Flow::Playing;
            self.picture.reopens = 0;
            let started = Instant::now();
            self.open_video();
            tracing::debug!(
                target: "media",
                channel = self.key.channel,
                kept = self.picture.deferred.len(),
                took = ?started.elapsed(),
                "picture opened again"
            );
        }
    }

    /// Closes the decoder and lets go of every frame.
    fn close_picture(&mut self) {
        self.picture.decoder = None;
        self.picture.broken = false;
        self.picture.rejoining = false;
        self.picture.pending.clear();
        self.shared.slot.clear();
        self.shared
            .counters
            .pictured
            .store(false, Ordering::Relaxed);
        self.shared.set_fault(Fault::Video, None);
        tracing::debug!(target: "media", channel = self.key.channel, "picture closed");
    }

    /// Keeps a video packet for when the picture is wanted again.
    fn keep(&mut self, packet: Packet) {
        let keyframe = packet.keyframe;
        // With no frame to do it, the keyframe a seek starts at anchors it.
        if keyframe
            && self.seek.awaits_anchor()
            && let Some(container_ms) = self.container_ms(&packet)
        {
            self.anchor(container_ms);
        }
        self.picture.deferred.push_back(packet);
        if keyframe {
            self.trim_kept();
        }
    }

    /// Drops the kept packets before the last keyframe that the clock has
    /// passed, and takes over the quality that one is in.
    fn trim_kept(&mut self) {
        let offset_ms = self.shared.clock.offset_ms().unwrap_or(0);
        let now_ms = self.shared.now_ms();
        let is_past = |packet: &Packet| {
            // Sound that is still to come starts the clock. Without any, only a
            // frame does, and the newest will do.
            now_ms.map_or_else(
                || !self.sound.is_open(),
                |now_ms| {
                    self.container_ms(packet)
                        .is_some_and(|ms| ms.saturating_add(offset_ms) <= now_ms)
                },
            )
        };
        let start = self
            .picture
            .deferred
            .iter()
            .rposition(|packet| packet.keyframe && is_past(packet))
            // Nothing decodes without the keyframe before it.
            .or_else(|| {
                self.picture
                    .deferred
                    .iter()
                    .position(|packet| packet.keyframe)
            });
        self.picture
            .deferred
            .drain(..start.unwrap_or(self.picture.deferred.len()));
        if let Some(lane) = self.picture.deferred.front().map(|packet| packet.lane)
            && let Route::Change(config) = self.lanes.route(Class::Video, lane)
        {
            self.change_quality(Class::Video, config);
        }
    }

    /// When a video packet is shown, in its container's milliseconds.
    fn container_ms(&self, packet: &Packet) -> Option<i64> {
        let config = if self.lanes.plays(Class::Video, packet.lane) {
            self.config.as_ref()
        } else {
            self.lanes.upcoming(packet.lane)
        };
        let video = config?.video.as_ref()?;
        Some(ticks_to_ms(packet.pts, video.timescale))
    }

    /// Anchors the clock's offset for a seek that still waits for its first frame.
    fn anchor(&mut self, container_ms: i64) {
        if let Some(start_ms) = self.seek.anchor() {
            // The seek named the keyframe it starts at, but that one may have been
            // lost on the way, and this is then a later frame.
            let at_ms = self
                .origin_ms
                .map_or(start_ms, |origin_ms| container_ms.saturating_add(origin_ms));
            let moved = self.shared.clock.anchor_offset(container_ms, at_ms);
            self.sound.shift(moved);
        }
    }

    fn open_video(&mut self) {
        self.picture.decoder = None;
        self.picture.broken = false;
        let Some(config) = self
            .config
            .as_ref()
            .and_then(|config| config.video.as_ref())
        else {
            return;
        };
        if let (Ok(width), Ok(height)) = (u16::try_from(config.width), u16::try_from(config.height))
        {
            let size = u32::from(width) << 16 | u32::from(height);
            self.shared.counters.size.store(size, Ordering::Relaxed);
        }
        let Some(device) = &self.picture.device else {
            return;
        };
        match VideoDecoder::open(config, device) {
            Ok(decoder) => self.picture.decoder = Some(decoder),
            Err(failure) => self.video_failed("video decoder", &failure),
        }
    }

    /// A decoder that failed is kept, because one damaged packet does not cost
    /// it its references. `on_video` replaces it if no frame follows.
    fn video_failed(&mut self, what: &str, failure: &eros::ErrorUnion) {
        if !self.picture.broken {
            self.picture.broken = true;
            self.note_fault(Fault::Video, format!("{what}: {failure}"));
        }
        if self.picture.reopens >= MAX_REOPENS {
            self.picture.decoder = None;
        }
    }

    fn open_audio(&mut self) {
        let config = self.config.as_ref();
        let config = config.and_then(|config| config.audio.as_ref());
        if let Err(failure) = self.sound.open(config) {
            self.note_fault(Fault::Audio, format!("audio decoder: {failure}"));
        }
    }

    fn note_newest(&self, packet: &Packet) {
        let config = if self.lanes.plays(packet.class, packet.lane) {
            self.config.as_ref()
        } else {
            self.lanes.upcoming(packet.lane)
        };
        let Some(config) = config else {
            return;
        };
        // The picture's clock counts where there is one.
        let timescale = match (packet.class, &config.video, &config.audio) {
            (Class::Video, Some(video), _) => video.timescale,
            (Class::Audio, None, Some(audio)) => audio.timescale,
            _ => return,
        };
        let offset = self
            .shared
            .clock
            .offset_ms()
            .or_else(|| config.origin_ms())
            .unwrap_or_default();
        let pts_ms = ticks_to_ms(packet.pts, timescale).saturating_add(offset);
        self.shared
            .counters
            .newest_ms
            .fetch_max(pts_ms, Ordering::Relaxed);
    }

    /// Lets go of the place that is played, and of a seek that is not through.
    fn flush_for_seek(&mut self) {
        self.shared.counters.newest_ms.store(0, Ordering::Relaxed);
        if let Some(decoder) = &mut self.picture.decoder {
            decoder.flush();
        }
        self.sound.flush();
        self.shared.ring.discard_all();
        self.shared.slot.clear();
        self.picture.start_over();
        self.picture.overrun_at = None;
        self.picture.forget_shown();
        self.held.clear();
        self.lanes.forget_next();
        self.shared.clock.clear();
        self.origin_ms = None;
        self.seek = Seek::Done;
    }

    /// A seek restarts the lane, and the new one opens with its configuration:
    /// whatever came before that is from the position being left, a change of
    /// quality there included.
    fn drop_old_feed(&mut self) {
        let start = self.held.iter().position(|message| {
            matches!(message, FeedMsg::Config { key, seamless: false, .. } if *key == self.key)
        });
        if let Some(start) = start {
            self.held.drain(..start);
        } else {
            self.held.clear();
            self.seek.await_config();
        }
    }

    fn on_seek(&mut self, target_ms: u64, start_pts_ms: u64) {
        let target_ms = i64::try_from(target_ms).unwrap_or(i64::MAX);
        let start_ms = i64::try_from(start_pts_ms).unwrap_or(i64::MAX);
        self.seek = Seek::land(target_ms, start_ms);
        // Until the first new frame, the target is where playback is.
        self.shared
            .counters
            .last_put_pts
            .store(target_ms, Ordering::Relaxed);
    }

    /// Notes what arrived on the tape.
    fn record(&mut self, message: &FeedMsg) {
        match message {
            FeedMsg::Config {
                lane,
                key,
                config,
                seamless,
            } if *key == self.key && !(*seamless && self.seek.awaits_config()) => {
                self.tape.configure(*lane, config.clone());
            }
            FeedMsg::Config { .. } => {}
            FeedMsg::Packet(_) if self.seek.awaits_config() => {}
            FeedMsg::Packet(packet) => {
                let now_ms = self.origin_ms.or_else(|| self.shared.clock.offset_ms());
                let now_ms = now_ms.and_then(|origin_ms| {
                    self.shared.clock.position_ms(&self.shared.ring, origin_ms)
                });
                let back_ms = self.shared.counters.back_ms.load(Ordering::Relaxed);
                self.tape.push(packet, now_ms, back_ms);
            }
        }
        self.note_reach();
    }

    fn note_reach(&self) {
        let (from_ms, to_ms) = self.tape.reach().unwrap_or((i64::MIN, i64::MIN));
        self.shared
            .counters
            .reach_from
            .store(from_ms, Ordering::Relaxed);
        self.shared
            .counters
            .reach_to
            .store(to_ms, Ordering::Relaxed);
    }

    /// Goes to `target_ms` on the tape. When that was let go meanwhile, playback
    /// goes on and the window hears of it.
    fn seek_here(&mut self, target_ms: u64, output: &mut Output) {
        let target = i64::try_from(target_ms).unwrap_or(i64::MAX);
        let counters = Arc::clone(&self.shared.counters);
        // With the key held down, only the last one counts.
        if counters.seeking_to.load(Ordering::Relaxed) != target {
            return;
        }
        let arrive = || {
            let _ = counters.seeking_to.compare_exchange(
                target,
                i64::MIN,
                Ordering::Relaxed,
                Ordering::Relaxed,
            );
        };
        let Some(messages) = self.tape.play_from(&self.key, target) else {
            counters.missed.store(target, Ordering::Relaxed);
            arrive();
            return;
        };
        let newest_ms = counters.newest_ms.load(Ordering::Relaxed);
        self.flush_for_seek();
        if self.flow == Flow::Paused {
            self.flow = Flow::Previewing;
        }
        self.pause_output(output);
        // The configuration that comes first has the origin that anchors it.
        self.on_seek(target_ms, target_ms);
        for message in messages {
            self.take_feed(message, output);
        }
        counters.newest_ms.fetch_max(newest_ms, Ordering::Relaxed);
        arrive();
    }

    /// Plays what a seek held back, which is not on the tape yet.
    fn release_sought(&mut self, output: &mut Output) {
        if self.seek.asked_since().is_some() {
            self.seek = Seek::Done;
        }
        // Also without an answer: the playhead is what plays now.
        self.shared
            .counters
            .seeking_to
            .store(i64::MIN, Ordering::Relaxed);
        for message in std::mem::take(&mut self.held) {
            self.record(&message);
            self.take_feed(message, output);
        }
    }

    /// Plays what a pause held back, in arrival order.
    fn release_paused(&mut self, output: &mut Output) {
        for message in std::mem::take(&mut self.held) {
            self.take_feed(message, output);
        }
    }

    fn on_packet(&mut self, packet: &Packet, output: &mut Output) {
        match self.lanes.route(packet.class, packet.lane) {
            Route::Play => {}
            Route::Change(config) => self.change_quality(packet.class, config),
            Route::Drop => return,
        }
        if packet.class == Class::Video {
            self.on_video(packet);
        } else if packet.class == Class::Audio && self.on_audio(packet) {
            self.start_output(output);
        }
    }

    fn on_video(&mut self, packet: &Packet) {
        if packet.keyframe
            && (self.picture.broken || self.picture.decoder.is_none())
            && self.picture.reopens < MAX_REOPENS
        {
            self.picture.reopens += 1;
            self.shared.counters.resyncs.fetch_add(1, Ordering::Relaxed);
            self.open_video();
        }
        let Some(decoder) = &mut self.picture.decoder else {
            return;
        };
        let timescale = decoder.timescale;
        decoder.skip_unreferenced(self.picture.overrun_at.is_some());
        match decoder.push(packet) {
            Ok(frames) => {
                if !frames.is_empty() && (self.picture.broken || self.picture.reopens > 0) {
                    self.picture.broken = false;
                    self.picture.reopens = 0;
                    self.shared.set_fault(Fault::Video, None);
                }
                for frame in frames {
                    self.present_video(frame, timescale);
                }
            }
            Err(failure) => self.video_failed("video decode", &failure),
        }
    }

    /// One decoded frame's way to the slot: the seek's discard, the drop of
    /// frames a second behind the audio, then the wait for the clock.
    fn present_video(&mut self, frame: Frame, timescale: u32) {
        let container_ms = ticks_to_ms(frame.pts(), timescale);
        self.anchor(container_ms);
        let pts_ms = container_ms.saturating_add(self.shared.clock.offset_ms().unwrap_or(0));
        if self.seek.skips_picture(pts_ms) {
            self.shared
                .counters
                .video_dropped_seek
                .fetch_add(1, Ordering::Relaxed);
            return;
        }
        if self.sound.is_open()
            && let Some(now_ms) = self.shared.now_ms()
            && pts_ms < now_ms - 1_000
        {
            let dropped = self
                .shared
                .counters
                .video_dropped_late
                .fetch_add(1, Ordering::Relaxed)
                + 1;
            if dropped <= 3 || dropped.is_multiple_of(120) {
                tracing::debug!(
                    target: "media",
                    pts_ms,
                    now_ms,
                    "video frame dropped as late"
                );
            }
            return;
        }
        if pts_ms <= self.picture.shown_ms {
            return;
        }
        self.picture.newest_ms = self.picture.newest_ms.max(pts_ms);
        self.picture.pending.push_back(SlotFrame {
            frame,
            pts_ms,
            at_once: false,
        });
        self.flush_pending();
    }

    /// Puts every pending frame the clock has reached into the
    /// slot, oldest first. They go 50 ms early, and the slot has each one shown at
    /// its own refresh.
    ///
    /// Without audio the wall clock starts at the first frame, and again
    /// whenever the frames are more than a second away from it: a stall it ran
    /// through, or a container that restarted. Never per frame, which would
    /// make every frame due at once.
    ///
    /// While paused no frame is due, except the one that shows where a seek went.
    fn flush_pending(&mut self) {
        if self.flow == Flow::Paused {
            return;
        }
        if self.picture.is_dark() {
            self.note_heard();
        }
        while let Some(front_ms) = self.picture.pending.front().map(|frame| frame.pts_ms) {
            let mut now_ms = self.shared.now_ms();
            let astray_ms = (1_000.0 * self.speed.max(1.0)) as u64;
            if !self.sound.is_open()
                && now_ms.is_none_or(|now_ms| front_ms.abs_diff(now_ms) > astray_ms)
            {
                self.shared.clock.set_video_anchor(front_ms);
                now_ms = Some(front_ms);
            }
            if self.flow == Flow::Previewing {
                now_ms = Some(front_ms);
            }
            // As early at any speed that needs it: this looks every few milliseconds.
            let early_ms = ((20.0 * self.speed) as i64).max(50);
            let Some(now_ms) = now_ms.filter(|now_ms| front_ms <= now_ms.saturating_add(early_ms))
            else {
                break;
            };
            let mut frame = self
                .picture
                .pending
                .pop_front()
                .expect("the front was just borrowed");
            // A picture that is decoded up to the clock starts with what is due.
            if self.picture.rejoining {
                if frame.pts_ms < now_ms.saturating_sub(self.late_after_ms()) {
                    continue;
                }
                self.picture.rejoining = false;
            }
            // Report in broadcast ms, which frames already carry once a seek
            // has anchored the clock.
            self.note_consumed(frame.pts_ms);
            frame.at_once = self.flow == Flow::Previewing;
            self.shared.slot.put(frame);
            self.shared.counters.pictured.store(true, Ordering::Relaxed);
            self.shared
                .counters
                .heard_origin_ms
                .store(i64::MIN, Ordering::Relaxed);
            self.shared
                .counters
                .video_frames
                .fetch_add(1, Ordering::Relaxed);
            if self.flow == Flow::Previewing {
                self.flow = Flow::Paused;
                if self.picture.device.is_none() {
                    self.close_picture();
                }
                break;
            }
        }
    }

    /// What turns the picture's milliseconds into broadcast ones while no seek
    /// has anchored the clock. `None` without a picture.
    fn picture_origin_ms(&self) -> Option<i64> {
        let video = self.config.as_ref()?.video.as_ref()?;
        Some(video.origin_ms.unwrap_or_default())
    }

    /// Notes the position consumed, `pts_ms` being on the timeline of the media
    /// pushed.
    fn note_consumed(&self, pts_ms: i64) {
        let origin_ms = match self.shared.clock.offset_ms() {
            Some(_) => 0,
            None => self.picture_origin_ms().unwrap_or_default(),
        };
        self.shared
            .counters
            .last_put_pts
            .store(pts_ms.saturating_add(origin_ms), Ordering::Relaxed);
    }

    /// While the picture is closed, what is consumed is what is heard. That is
    /// asked of the clock, which goes on while this thread waits for media.
    fn note_heard(&self) {
        if let Some(origin_ms) = self.picture_origin_ms()
            && let Some(now_ms) = self.shared.now_ms()
        {
            self.note_consumed(now_ms);
            self.shared
                .counters
                .heard_origin_ms
                .store(origin_ms, Ordering::Relaxed);
        }
    }

    /// Leaves out the sound before a seek's target. The picture goes by the sound,
    /// so it would stand still until that has played. Without a picture the first
    /// packet anchors the clock.
    fn sound_is_due(&mut self, packet: &Packet) -> bool {
        let Some(config) = &self.config else {
            return true;
        };
        let Some(audio) = &config.audio else {
            return true;
        };
        let container_ms = ticks_to_ms(packet.pts, audio.timescale);
        if config.is_sound_only() {
            self.anchor(container_ms);
        }
        let pts_ms = container_ms.saturating_add(self.shared.clock.offset_ms().unwrap_or(0));
        // The packet before the target holds it.
        !self
            .seek
            .skips_sound(pts_ms.saturating_add(AUDIO_PACKET_MS))
    }

    /// Decodes one audio packet into the ring; `true` when it produced
    /// samples (the loop starts the output stream on the first of those).
    fn on_audio(&mut self, packet: &Packet) -> bool {
        if !self.sound_is_due(packet) {
            return false;
        }
        let Some(result) = self.sound.decode(packet, &self.shared, self.speed) else {
            return false;
        };
        let produced = self.sound.fill_ring(&self.shared, self.speed);
        match result {
            Ok(()) => {
                self.shared
                    .counters
                    .audio_packets
                    .fetch_add(1, Ordering::Relaxed);
                if self.sound.broken {
                    self.sound.broken = false;
                    self.shared.set_fault(Fault::Audio, None);
                }
            }
            // The next packet stands on its own: keep the decoder.
            Err(failure) => {
                if !self.sound.broken {
                    self.sound.broken = true;
                    self.note_fault(Fault::Audio, format!("audio decode: {failure}"));
                }
            }
        }
        // The anchor just moved: pending frames may be due now.
        self.flush_pending();
        if produced
            && self.flow == Flow::Previewing
            && self.shared.counters.sound_origin_ms.load(Ordering::Relaxed) != i64::MIN
        {
            // There is no picture to wait for.
            self.flow = Flow::Paused;
        }
        produced
    }
}

/// A playback tempo WSOLA can produce.
const fn sanitize_speed(speed: f32) -> f32 {
    if speed.is_finite() {
        speed.clamp(0.25, 8.0)
    } else {
        1.0
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicI64;

    use super::*;

    #[test]
    fn a_failed_output_is_opened_again_soon_and_then_less_often() {
        let waits: Vec<u128> = (0..7).map(|n| reopen_after(n).as_millis()).collect();
        assert_eq!(waits, [100, 200, 400, 800, 1600, 2000, 2000]);
        assert_eq!(reopen_after(u32::MAX), OUTPUT_RETRY);
    }

    #[test]
    fn frames_an_output_makes_due_together_are_not_late() {
        // 10 ms at a time, as most do, and 200 ms at a time.
        assert_eq!(late_after_ms(96_000, 960, 1.0), 50);
        assert_eq!(late_after_ms(96_000, 19_200, 1.5), 340);
        assert_eq!(late_after_ms(96_000, 0, 1.5), LATE_MS);
    }

    /// A player whose picture is closed, playing lane 1 in milliseconds.
    fn dark_runner() -> Runner {
        let (_, feed) = crate::media::feed(1);
        let (_, commands) = kanal::bounded(1);
        let spec = AudioSpec {
            channels: 1,
            sample_rate: 1_000,
        };
        let key = StreamKey {
            channel: 1,
            stream_id: None,
            quality: None,
            origin: siphon_shared::riffle::Origin::Live,
        };
        let shared = Shared::new(1, 1_000, 20);
        let sound = Sound::new(spec);
        let mut runner = Runner::new(feed, commands, Arc::default(), key, shared, None, sound);
        runner.lanes.bind(1);
        runner.config = Some(video_config(1080));
        runner
    }

    fn video_config(height: u32) -> StreamConfig {
        StreamConfig {
            video: Some(siphon_shared::riffle::VideoConfig {
                codec: siphon_shared::riffle::VideoCodec::H264,
                extradata: Vec::new(),
                width: height * 16 / 9,
                height,
                timescale: 1_000,
                origin_ms: None,
            }),
            audio: None,
        }
    }

    fn picture(lane: u16, pts: i64) -> Packet {
        Packet {
            lane,
            class: Class::Video,
            pts,
            dts: pts,
            keyframe: pts % 2_000 == 0,
            bytes: [].into(),
        }
    }

    /// Plays the sound of `runner` up to `ms`, from zero.
    fn hear(runner: &Runner, ms: usize) {
        runner.shared.clock.push_audio_anchor(0, 0, 1_000.0, 1.0);
        runner.shared.ring.push(&vec![0.0; ms]);
        runner.shared.ring.skip(ms);
    }

    fn kept(runner: &Runner) -> Vec<i64> {
        runner
            .picture
            .deferred
            .iter()
            .map(|packet| packet.pts)
            .collect()
    }

    #[test]
    fn a_closed_picture_keeps_packets_from_the_last_keyframe_passed() {
        let mut runner = dark_runner();
        hear(&runner, 4_100);
        for pts in (1_500..=8_000).step_by(500) {
            runner.keep(picture(1, pts));
        }
        let expected: Vec<i64> = (4_000..=8_000).step_by(500).collect();
        assert_eq!(kept(&runner), expected);
    }

    #[test]
    fn a_closed_picture_takes_over_a_new_quality_once_the_clock_is_there() {
        let mut runner = dark_runner();
        runner.lanes.announce(2, video_config(720));
        hear(&runner, 1_000);
        runner.keep(picture(1, 0));
        runner.keep(picture(2, 2_000));
        runner.trim_kept();
        assert_eq!(kept(&runner), [0, 2_000]);
        assert!(runner.lanes.plays(Class::Video, 1));
        hear(&runner, 1_500);
        runner.trim_kept();
        assert_eq!(kept(&runner), [2_000]);
        assert!(runner.lanes.plays(Class::Video, 2));
        assert_eq!(runner.config, Some(video_config(720)));
    }

    fn origin_config(origin_ms: i64) -> StreamConfig {
        let mut config = video_config(720);
        config.audio = Some(siphon_shared::riffle::AudioConfig {
            extradata: Vec::new(),
            timescale: 1_000,
            sample_rate: 1_000,
            channels: 1,
            origin_ms: None,
        });
        config.set_origin_ms(Some(origin_ms));
        config
    }

    fn sound(pts: i64) -> Packet {
        Packet {
            class: Class::Audio,
            ..picture(1, pts)
        }
    }

    #[test]
    fn the_sound_before_the_target_of_a_seek_is_left_out() {
        let mut runner = dark_runner();
        runner.config = Some(origin_config(0));
        runner.on_seek(61_500, 60_000);
        // The origin anchors it before any frame does.
        runner.on_config(origin_config(60_000));
        assert_eq!(runner.shared.clock.offset_ms(), Some(60_000));
        assert!(!runner.sound_is_due(&sound(0)));
        assert!(!runner.sound_is_due(&sound(1_479)));
        assert!(runner.sound_is_due(&sound(1_480)), "it holds the target");
        assert!(runner.sound_is_due(&sound(1_000)), "only until the first");
    }

    #[test]
    fn the_target_of_a_seek_is_gone_with_the_next_one() {
        let mut runner = dark_runner();
        runner.on_seek(61_500, 60_000);
        runner.flush_for_seek();
        assert_eq!(runner.seek, Seek::Done);
    }

    #[test]
    fn a_seek_in_what_was_received_plays_from_its_keyframe() {
        let mut runner = dark_runner();
        runner.config = None;
        let (sender, _commands) = kanal::unbounded();
        let bell = Arc::default();
        let mut output = Output::new(None, Commands { sender, bell });
        let feed = |runner: &mut Runner, output: &mut Output, message| {
            runner.handle(InMsg::Feed(message), output);
        };
        let config = FeedMsg::Config {
            lane: 1,
            key: runner.key.clone(),
            config: origin_config(60_000),
            seamless: false,
        };
        feed(&mut runner, &mut output, config);
        for pts in (0..10_000).step_by(500) {
            feed(&mut runner, &mut output, FeedMsg::Packet(picture(1, pts)));
            feed(&mut runner, &mut output, FeedMsg::Packet(sound(pts)));
        }
        let reach = |runner: &Runner| {
            let load = |of: &AtomicI64| of.load(Ordering::Relaxed);
            let counters = &runner.shared.counters;
            (load(&counters.reach_from), load(&counters.reach_to))
        };
        assert_eq!(reach(&runner), (60_000, 69_500));

        let go = |runner: &mut Runner, output: &mut Output, target: u64| {
            let counters = &runner.shared.counters;
            counters.seeking_to.store(target as i64, Ordering::Relaxed);
            runner.handle(InMsg::Cmd(PlayerCmd::SeekHere(target)), output);
        };
        go(&mut runner, &mut output, 65_200);
        assert_eq!(kept(&runner).first(), Some(&4_000));
        let sought = runner.seek;
        assert_ne!(sought, Seek::Done);
        assert_eq!(reach(&runner), (60_000, 69_500), "nothing is lost");
        assert_eq!(
            runner.shared.counters.newest_ms.load(Ordering::Relaxed),
            69_500
        );

        go(&mut runner, &mut output, 80_000);
        assert_eq!(runner.seek, sought, "it plays on");
        assert_eq!(
            runner.shared.counters.missed.load(Ordering::Relaxed),
            80_000
        );
        let seeking = runner.shared.counters.seeking_to.load(Ordering::Relaxed);
        assert_eq!(seeking, i64::MIN);
    }

    /// A player without a picture, and the output it plays nothing on.
    struct Driven {
        runner: Runner,
        output: Output,
    }

    impl Driven {
        /// Nothing has arrived yet.
        fn new() -> Self {
            let mut runner = dark_runner();
            runner.config = None;
            runner.lanes = Lanes::default();
            let (sender, _commands) = kanal::unbounded();
            let bell = Arc::default();
            let output = Output::new(None, Commands { sender, bell });
            Self { runner, output }
        }

        fn command(&mut self, command: PlayerCmd) {
            self.runner.handle(InMsg::Cmd(command), &mut self.output);
        }

        /// What [`Player::seek_sent`] does.
        fn seek_sent(&mut self, target_ms: i64) {
            let seeking_to = &self.runner.shared.counters.seeking_to;
            seeking_to.store(target_ms, Ordering::Relaxed);
            self.command(PlayerCmd::SeekSent);
        }

        fn config(&mut self, lane: u16, config: StreamConfig, seamless: bool) {
            let message = FeedMsg::Config {
                lane,
                key: self.runner.key.clone(),
                config,
                seamless,
            };
            self.runner.handle(InMsg::Feed(message), &mut self.output);
        }

        /// Pictures 500 ms apart.
        fn pictures(&mut self, lane: u16, pts: std::ops::Range<i64>) {
            for pts in pts.step_by(500) {
                let message = InMsg::Feed(FeedMsg::Packet(picture(lane, pts)));
                self.runner.handle(message, &mut self.output);
            }
        }

        fn is_seeking(&self) -> bool {
            self.runner
                .shared
                .counters
                .seeking_to
                .load(Ordering::Relaxed)
                != i64::MIN
        }

        fn position_ms(&self) -> i64 {
            self.runner
                .shared
                .counters
                .last_put_pts
                .load(Ordering::Relaxed)
        }

        fn offset_ms(&self) -> Option<i64> {
            self.runner.shared.clock.offset_ms()
        }

        /// How many pictures a frame with this time adds to those shown or waiting.
        #[cfg(target_os = "linux")]
        fn decoded(&mut self, pts: i64) -> usize {
            let frame = Frame::alloc().expect("a frame");
            // SAFETY: the frame was just allocated, and nothing else has it.
            unsafe { (*frame.ptr()).pts = pts };
            let count = |runner: &Runner| {
                let shown = runner.shared.counters.video_frames.load(Ordering::Relaxed);
                shown as usize + runner.picture.pending.len()
            };
            let before = count(&self.runner);
            self.runner.present_video(frame, 1_000);
            count(&self.runner) - before
        }
    }

    fn halves(range: std::ops::Range<i64>) -> Vec<i64> {
        range.step_by(500).collect()
    }

    /// The window notes the target before the decode thread goes on, and that must
    /// not take the jump for one that was replaced.
    #[test]
    fn a_jump_right_after_a_pause_is_taken() {
        let mut player = Driven::new();
        player.config(1, origin_config(60_000), false);
        player.pictures(1, 0..10_000);
        for pts in (0..10_000).step_by(500) {
            let message = InMsg::Feed(FeedMsg::Packet(sound(pts)));
            player.runner.handle(message, &mut player.output);
        }
        player.command(PlayerCmd::Pause(true));
        let seeking_to = &player.runner.shared.counters.seeking_to;
        seeking_to.store(65_200, Ordering::Relaxed);
        player.command(PlayerCmd::Pause(false));
        player.command(PlayerCmd::SeekHere(65_200));
        assert_eq!(player.position_ms(), 65_200);
        assert!(!player.is_seeking());
    }

    /// What is under way from the old place is dropped, whether the new lane's
    /// configuration comes before the daemon's answer or after it.
    #[test]
    fn a_seek_plays_only_what_follows_its_configuration() {
        for early in [false, true] {
            let mut player = Driven::new();
            player.config(1, origin_config(60_000), false);
            player.pictures(1, 0..2_000);
            assert_eq!(kept(&player.runner), halves(0..2_000));

            player.seek_sent(33_000);
            assert!(player.is_seeking());
            assert_eq!(kept(&player.runner), halves(0..0));
            player.pictures(1, 2_000..4_000);
            let answer = PlayerCmd::Seek {
                target_ms: 33_000,
                start_pts_ms: 32_000,
            };
            if early {
                player.config(2, origin_config(30_000), false);
                player.pictures(2, 2_000..3_000);
                assert_eq!(kept(&player.runner), halves(0..0), "held");
                player.command(answer);
            } else {
                player.command(answer);
                player.pictures(1, 4_000..5_000);
                assert_eq!(kept(&player.runner), halves(0..0), "the old place");
                // Another quality of the old place is none of the new one.
                player.config(3, origin_config(60_000), true);
                player.config(2, origin_config(30_000), false);
                player.pictures(2, 2_000..3_000);
            }
            assert!(!player.is_seeking());
            assert_eq!(player.position_ms(), 33_000);
            assert_eq!(player.offset_ms(), Some(30_000));
            assert_eq!(kept(&player.runner), halves(2_000..3_000));
            player.pictures(2, 3_000..4_000);
            assert_eq!(kept(&player.runner), halves(2_000..4_000));
        }
    }

    #[test]
    fn a_seek_without_success_plays_what_was_held() {
        let mut player = Driven::new();
        player.config(1, origin_config(60_000), false);
        player.seek_sent(33_000);
        player.pictures(1, 0..2_000);
        player.command(PlayerCmd::SeekRefused);
        assert!(!player.is_seeking());
        assert_eq!(kept(&player.runner), halves(0..2_000));
        player.command(PlayerCmd::SeekRefused);

        // Nor does one that is never answered hold for good.
        player.seek_sent(33_000);
        for _ in 0..=HELD_MAX {
            assert!(player.is_seeking());
            player.pictures(1, 4_000..4_500);
        }
        assert!(!player.is_seeking());
        assert_ne!(kept(&player.runner), halves(0..0));
    }

    #[test]
    fn a_pause_holds_the_feed_and_gives_it_back_in_order() {
        let mut player = Driven::new();
        player.config(1, origin_config(0), false);
        player.pictures(1, 0..1_000);
        player.command(PlayerCmd::Pause(true));
        player.command(PlayerCmd::Pause(true));
        player.pictures(1, 1_000..2_000);
        assert_eq!(kept(&player.runner), halves(0..1_000));
        player.command(PlayerCmd::Pause(false));
        player.pictures(1, 2_000..3_000);
        assert_eq!(kept(&player.runner), halves(0..3_000));

        // Going on before the answer of a seek still waits for that.
        player.command(PlayerCmd::Pause(true));
        player.seek_sent(33_000);
        player.command(PlayerCmd::Pause(false));
        player.config(2, origin_config(30_000), false);
        player.pictures(2, 2_000..3_000);
        assert_eq!(kept(&player.runner), halves(0..0));
        player.command(PlayerCmd::Seek {
            target_ms: 33_000,
            start_pts_ms: 32_000,
        });
        assert_eq!(kept(&player.runner), halves(2_000..3_000));
    }

    /// The picture starts at the target, by the configuration's origin or, without
    /// one, by the keyframe that the daemon named.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_seek_shows_nothing_before_its_target() {
        for origin_ms in [Some(30_000), None] {
            let mut config = origin_config(0);
            config.set_origin_ms(origin_ms);
            let mut player = Driven::new();
            player.seek_sent(33_000);
            player.command(PlayerCmd::Seek {
                target_ms: 33_000,
                start_pts_ms: 32_000,
            });
            player.config(2, config, false);
            assert_eq!(player.offset_ms(), origin_ms);
            let shown: Vec<usize> = [2_000, 2_500, 3_000, 2_900, 3_500]
                .map(|pts| player.decoded(pts))
                .into();
            assert_eq!(shown, [0, 0, 1, 1, 1], "only up to the target");
            assert_eq!(player.offset_ms(), Some(30_000));
        }
    }

    /// Another configuration for the same place, before the target is there.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_new_configuration_keeps_a_seeks_target_while_its_origin_is_known() {
        for (origin_ms, kept) in [(Some(20_000), true), (None, false)] {
            let mut player = Driven::new();
            player.seek_sent(33_000);
            player.command(PlayerCmd::Seek {
                target_ms: 33_000,
                start_pts_ms: 32_000,
            });
            player.config(2, origin_config(30_000), false);
            assert_eq!(player.decoded(2_000), 0);
            let mut other = video_config(1_080);
            other.set_origin_ms(origin_ms);
            player.config(2, other, false);
            assert_eq!(player.offset_ms(), origin_ms);
            assert_eq!(player.decoded(12_500), usize::from(!kept));
            assert_eq!(player.decoded(13_000), 1);
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_seek_while_paused_shows_one_picture() {
        let mut player = Driven::new();
        player.config(1, origin_config(60_000), false);
        player.command(PlayerCmd::Pause(true));
        player.seek_sent(33_000);
        player.command(PlayerCmd::Seek {
            target_ms: 33_000,
            start_pts_ms: 32_000,
        });
        player.config(2, origin_config(30_000), false);
        player.pictures(2, 2_000..3_500);
        assert_eq!(kept(&player.runner), halves(2_000..3_500), "not paused yet");
        assert_eq!(player.decoded(2_500), 0);
        assert_eq!(player.decoded(3_000), 1);
        assert_eq!(player.position_ms(), 33_000);
        // Paused again: the next one waits, and so does the feed.
        player.decoded(3_500);
        assert_eq!(player.position_ms(), 33_000);
        player.pictures(2, 3_500..4_500);
        assert_eq!(kept(&player.runner), halves(2_000..3_500));
        player.command(PlayerCmd::Pause(false));
        assert_eq!(kept(&player.runner).last(), Some(&4_000));
    }

    /// The origin is corrected without the timeline being broken.
    #[test]
    fn another_origin_moves_what_comes_and_drops_nothing() {
        let mut player = Driven::new();
        player.seek_sent(33_000);
        player.command(PlayerCmd::Seek {
            target_ms: 33_000,
            start_pts_ms: 32_000,
        });
        player.config(2, origin_config(30_000), false);
        player.pictures(2, 2_000..4_000);
        player.config(2, origin_config(30_040), false);
        assert_eq!(player.offset_ms(), Some(30_040));
        assert_eq!(kept(&player.runner), halves(2_000..4_000));
        // After a large step their times mean something else.
        player.config(2, origin_config(90_000), false);
        assert_eq!(player.offset_ms(), Some(90_000));
        assert_eq!(kept(&player.runner), halves(0..0));
    }

    #[test]
    fn a_seek_without_a_picture_is_anchored_by_its_keyframe() {
        let mut runner = dark_runner();
        runner.seek = Seek::land(62_000, 62_000);
        runner.keep(picture(1, 2_000));
        assert_eq!(runner.shared.clock.offset_ms(), Some(60_000));
    }
}
