//! The player's shared timing state: the audio ring buffer and the clock.
//!
//! Audio is the master clock (`notes/riffle.md`): the output callback
//! pulls samples from the ring, and the playhead is where the *consumed*
//! samples say it is — an underrun freezes the clock (silence is played,
//! but not counted), so video freezes with it instead of drifting.
//! The decode thread re-anchors the clock on every frame it pushes: the
//! frame's presentation time paired with the ring position it was written
//! at. Between anchors the clock is that pairing plus the samples the
//! callback has consumed since, which stays exact across seeks (a new
//! anchor, after the ring is discarded) and drops (a missing frame is a
//! jump at the next anchor, not a permanent offset).
//!
//! Everything past the anchors is in milliseconds: container time until a
//! seek's `StreamStarted` anchors the broadcast offset, broadcast time after.
//!
//! Video-only streams have no audio clock; the playhead then advances by
//! wall time from the frame it was last anchored at.

use std::collections::VecDeque;
use std::sync::Mutex;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicI64;
use std::sync::atomic::AtomicU32;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::Instant;

/// Converts track ticks to milliseconds, saturating rather than wrapping
/// (a lying timestamp must not become a wild playhead).
#[must_use]
pub fn ticks_to_ms(ticks: i64, timescale: u32) -> i64 {
    if timescale == 0 {
        return 0;
    }
    let ms = i128::from(ticks) * 1000 / i128::from(timescale);
    i64::try_from(ms).unwrap_or(if ticks < 0 { i64::MIN } else { i64::MAX })
}

/// A single-producer/single-consumer ring of interleaved `f32` samples,
/// in whole frames: pushes and pops round down to the frame size so a
/// partial write can never split a frame the callback half-plays.
///
/// `tail` and `head` count every sample ever accepted and consumed, masked
/// into the buffer on use. The clock anchors against those counts, so
/// dropping the buffer's contents does not renumber the timeline.
pub struct Ring {
    /// Samples as `f32` bits, atomic because a discard lets the producer
    /// overwrite what a pop is still copying (the pop then rejects its copy).
    buffer: Box<[AtomicU32]>,
    /// Samples per frame (the device's channel count).
    frame: usize,
    /// Written by the decode thread only.
    tail: AtomicU64,
    /// Advanced by the audio callback, and by the decode thread's
    /// [`Self::discard_all`].
    head: AtomicU64,
}

impl Ring {
    /// A ring holding at least `frames` frames of `channels` samples,
    /// rounded up to a power of two.
    #[must_use]
    pub fn with_capacity(frames: usize, channels: usize) -> Self {
        let channels = channels.max(1);
        let capacity = frames.max(1).saturating_mul(channels).next_power_of_two();
        Self {
            buffer: (0..capacity).map(|_| AtomicU32::new(0)).collect(),
            frame: channels,
            tail: AtomicU64::new(0),
            head: AtomicU64::new(0),
        }
    }

    /// The buffer's samples from position `at` on, wrapping around.
    fn slots(&self, at: u64) -> impl Iterator<Item = &AtomicU32> {
        let (before, from) = self.buffer.split_at(at as usize & (self.buffer.len() - 1));
        from.iter().chain(before)
    }

    /// Writes as much of `samples` as fits (whole frames only), returning
    /// how many samples were accepted. The rest is the caller's to count.
    pub fn push(&self, samples: &[f32]) -> usize {
        let tail = self.tail.load(Ordering::Relaxed);
        let head = self.head.load(Ordering::Acquire);
        let room = self.buffer.len() - (tail - head) as usize;
        let accept = room.min(samples.len()) / self.frame * self.frame;
        for (slot, sample) in self.slots(tail).zip(&samples[..accept]) {
            slot.store(sample.to_bits(), Ordering::Relaxed);
        }
        self.tail.store(tail + accept as u64, Ordering::Release);
        accept
    }

    /// Reads up to `out.len()` samples (whole frames), returning how many
    /// were there. Short reads are the callback's underrun signal.
    pub fn pop(&self, out: &mut [f32]) -> usize {
        let head = self.head.load(Ordering::Acquire);
        let tail = self.tail.load(Ordering::Acquire);
        let read = ((tail - head) as usize).min(out.len()) / self.frame * self.frame;
        for (slot, sample) in self.slots(head).zip(&mut out[..read]) {
            *sample = f32::from_bits(slot.load(Ordering::Relaxed));
        }
        // A discard during the copy moved `head`: these samples are gone.
        match self.head.compare_exchange(
            head,
            head + read as u64,
            Ordering::AcqRel,
            Ordering::Relaxed,
        ) {
            Ok(_) => read,
            Err(_) => 0,
        }
    }

    /// Consumes up to `samples` (whole frames) unheard. Decode thread only, and
    /// only while no callback pops.
    fn skip(&self, samples: usize) {
        let head = self.head.load(Ordering::Relaxed);
        let left = (self.tail.load(Ordering::Relaxed) - head) as usize;
        let skipped = left.min(samples) / self.frame * self.frame;
        self.head.store(head + skipped as u64, Ordering::Release);
    }

    /// Drops everything buffered (a seek), counting it as consumed. Decode
    /// thread only, like [`Self::push`].
    pub fn discard_all(&self) {
        self.head
            .store(self.tail.load(Ordering::Relaxed), Ordering::Release);
    }

    /// Every sample ever accepted (the producer's timeline position).
    #[must_use]
    pub fn pushed_total(&self) -> u64 {
        self.tail.load(Ordering::Relaxed)
    }

    /// Every sample ever consumed (the callback's timeline position).
    #[must_use]
    pub fn popped_total(&self) -> u64 {
        self.head.load(Ordering::Relaxed)
    }
}

/// One time-stretched audio chunk pushed into the ring: output samples
/// from `out_pos` onward carry media time from `pts_ms`, advancing at
/// `speed` media seconds per output second. The ring can hold chunks
/// stretched at different speeds during a catch-up, so the clock keeps
/// the anchors queued and picks the one covering the consumed position.
#[derive(Clone, Copy)]
struct AudioAnchor {
    out_pos: u64,
    pts_ms: i64,
    /// Interleaved samples per second.
    rate: f64,
    speed: f32,
}

struct State {
    /// Audio anchors, oldest first. `out_pos` is in interleaved samples.
    audio: VecDeque<AudioAnchor>,
    /// Without audio: the playhead at an instant. At most one of the two
    /// clocks is anchored.
    video: Option<(Instant, i64)>,
    /// Playback speed for the video-only wall clock (the audio clock
    /// carries each chunk's speed in its anchor).
    speed: f32,
    /// What turns container milliseconds into broadcast milliseconds, once
    /// a seek has anchored it. A live lane never sought reports `Live`.
    offset_ms: Option<i64>,
}

impl State {
    fn now_ms(&mut self, ring: &Ring) -> Option<i64> {
        self.now(ring).map(|(now_ms, _)| now_ms.round() as i64)
    }

    /// The playhead in milliseconds, and how fast it moves.
    fn now(&mut self, ring: &Ring) -> Option<(f64, f32)> {
        if let Some((at, pts_ms)) = self.video {
            let elapsed = at.elapsed().as_secs_f64() * 1000.0 * f64::from(self.speed);
            return Some((pts_ms as f64 + elapsed, self.speed));
        }
        let popped = ring.popped_total();
        while self.audio.get(1).is_some_and(|next| next.out_pos <= popped) {
            self.audio.pop_front();
        }
        let anchor = self.audio.front()?;
        let consumed = popped as f64 - anchor.out_pos as f64;
        let elapsed = consumed * 1000.0 * f64::from(anchor.speed) / anchor.rate;
        Some((anchor.pts_ms as f64 + elapsed, anchor.speed))
    }
}

/// The playhead estimate shared by the decode thread (writer), the audio
/// callback (reader, via the ring) and the UI thread (position queries).
pub struct Clock {
    state: Mutex<State>,
}

impl Clock {
    #[must_use]
    pub const fn new() -> Self {
        Self {
            state: Mutex::new(State {
                audio: VecDeque::new(),
                video: None,
                speed: 1.0,
                offset_ms: None,
            }),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Appends an audio anchor for a chunk pushed at ring sample position
    /// `out_pos`, `rate` interleaved samples per second.
    pub fn push_audio_anchor(&self, pts_ms: i64, out_pos: u64, rate: f64, speed: f32) {
        let mut state = self.lock();
        state.video = None;
        state.audio.push_back(AudioAnchor {
            out_pos,
            pts_ms,
            rate,
            speed,
        });
        // A ring's worth of history is plenty; the consumed anchors are
        // trimmed in `now_ms` well before this.
        if state.audio.len() > 4096 {
            state.audio.pop_front();
        }
        drop(state);
    }

    /// Sets the tempo of the video-only wall clock, from now on.
    pub fn set_speed(&self, speed: f32, ring: &Ring) {
        let mut state = self.lock();
        if state.video.is_some() {
            state.video = state.now_ms(ring).map(|now_ms| (Instant::now(), now_ms));
        }
        state.speed = speed;
    }

    /// Runs the clock on wall time from `pts_ms`, for a stream without audio.
    pub fn set_video_anchor(&self, pts_ms: i64) {
        let mut state = self.lock();
        state.audio.clear();
        state.video = Some((Instant::now(), pts_ms));
    }

    /// Anchors the broadcast offset from a seek's `StreamStarted`: the
    /// keyframe it named, at `keyframe_ms` in the container, is at
    /// `start_pts_ms`. Audio that arrived before that keyframe moves along, by
    /// the milliseconds returned.
    pub fn anchor_offset(&self, keyframe_ms: i64, start_pts_ms: i64) -> i64 {
        let mut state = self.lock();
        let offset_ms = start_pts_ms.saturating_sub(keyframe_ms);
        let moved = offset_ms.saturating_sub(state.offset_ms.unwrap_or(0));
        state.offset_ms = Some(offset_ms);
        for anchor in &mut state.audio {
            anchor.pts_ms = anchor.pts_ms.saturating_add(moved);
        }
        if let Some((_, pts_ms)) = &mut state.video {
            *pts_ms = pts_ms.saturating_add(moved);
        }
        drop(state);
        moved
    }

    /// Moves an anchored offset by `delta_ms`, for media pushed from now on:
    /// the container's timeline restarted, and what is queued belongs to the
    /// old one.
    pub fn shift_offset(&self, delta_ms: i64) {
        let mut state = self.lock();
        state.offset_ms = state.offset_ms.map(|ms| ms.saturating_add(delta_ms));
    }

    /// The broadcast offset, when a seek has anchored it.
    #[must_use]
    pub fn offset_ms(&self) -> Option<i64> {
        self.lock().offset_ms
    }

    /// Forgets every anchor (a seek before its anchors land, a new
    /// configuration). The speed stays.
    pub fn clear(&self) {
        let mut state = self.lock();
        state.audio.clear();
        state.video = None;
        state.offset_ms = None;
        drop(state);
    }

    /// The current playhead, on the timeline of the media pushed; `None`
    /// before the first anchor.
    #[must_use]
    pub fn now_ms(&self, ring: &Ring) -> Option<i64> {
        self.lock().now_ms(ring)
    }

    /// What frames are shown by. `asked` is the largest buffer the output took, in
    /// samples.
    fn reading(&self, ring: &Ring, asked: u64) -> Option<Reading> {
        let mut state = self.lock();
        let (now_ms, speed) = state.now(ring)?;
        let anchor = state.audio.front();
        // The wall clock, without sound, has no steps.
        let step_ms = anchor.map_or(0.0, |anchor| {
            asked as f64 * 1000.0 / anchor.rate * f64::from(speed)
        });
        drop(state);
        Some(Reading {
            now_ms,
            speed: f64::from(speed),
            step_ms,
        })
    }

    /// The playhead in broadcast milliseconds, when a seek has anchored
    /// the offset. `None` on a live lane never sought (report `Live`).
    #[must_use]
    pub fn broadcast_ms(&self, ring: &Ring) -> Option<i64> {
        let mut state = self.lock();
        state.offset_ms?;
        state.now_ms(ring)
    }

    /// The playhead in broadcast milliseconds, by `origin_ms` while no seek has
    /// anchored the offset.
    fn position_ms(&self, ring: &Ring, origin_ms: i64) -> Option<i64> {
        let mut state = self.lock();
        let origin_ms = state.offset_ms.map_or(origin_ms, |_| 0);
        Some(state.now_ms(ring)?.saturating_add(origin_ms))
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
    use super::*;

    #[test]
    fn a_failed_output_is_opened_again_soon_and_then_less_often() {
        let waits: Vec<u128> = (0..7).map(|n| reopen_after(n).as_millis()).collect();
        assert_eq!(waits, [100, 200, 400, 800, 1600, 2000, 2000]);
        assert_eq!(reopen_after(u32::MAX), OUTPUT_RETRY);
    }

    #[test]
    fn ring_round_trips_and_wraps() {
        let ring = Ring::with_capacity(4, 2); // 8 samples
        let data: Vec<f32> = (0..10i16).map(f32::from).collect();
        assert_eq!(ring.push(&data), 8, "whole frames only, up to capacity");
        let mut out = [0.0f32; 4];
        assert_eq!(ring.pop(&mut out), 4);
        assert_eq!(out, [0.0, 1.0, 2.0, 3.0]);
        assert_eq!(ring.push(&data[8..]), 2);
        let mut rest = [0.0f32; 8];
        assert_eq!(ring.pop(&mut rest), 6);
        assert_eq!(&rest[..6], &[4.0, 5.0, 6.0, 7.0, 8.0, 9.0]);
        assert_eq!(ring.pop(&mut rest), 0);
        assert_eq!(ring.pushed_total(), 10);
        assert_eq!(ring.popped_total(), 10);
    }

    #[test]
    fn ring_discards_to_the_producers_position() {
        let ring = Ring::with_capacity(16, 1);
        assert_eq!(ring.push(&[1.0, 2.0, 3.0, 4.0]), 4);
        ring.discard_all();
        assert_eq!(ring.pushed_total(), 4);
        assert_eq!(ring.popped_total(), 4);
        assert_eq!(ring.push(&[9.0]), 1);
        let mut out = [0.0f32; 1];
        assert_eq!(ring.pop(&mut out), 1);
        assert_eq!(out, [9.0]);
    }

    #[test]
    fn ring_skips_whole_frames_up_to_what_is_there() {
        let ring = Ring::with_capacity(8, 2);
        assert_eq!(ring.push(&[1.0, 2.0, 3.0, 4.0, 5.0, 6.0]), 6);
        ring.skip(3);
        let mut out = [0.0f32; 2];
        assert_eq!(ring.pop(&mut out), 2);
        assert_eq!(out, [3.0, 4.0]);
        ring.skip(100);
        assert_eq!(ring.popped_total(), 6);
    }

    #[test]
    fn the_audio_clock_counts_consumed_samples() {
        let ring = Ring::with_capacity(48_000, 2);
        let clock = Clock::new();
        assert_eq!(clock.now_ms(&ring), None);
        clock.push_audio_anchor(1_000, 0, 96_000.0, 1.0);
        assert_eq!(clock.now_ms(&ring), Some(1_000));
        // One second of 48 kHz stereo is 96_000 samples.
        let mut second = vec![0.0f32; 96_000];
        assert_eq!(ring.push(&second), 96_000);
        assert_eq!(ring.pop(&mut second), 96_000);
        assert_eq!(clock.now_ms(&ring), Some(2_000));
        // An underrun (nothing to pop) freezes the clock.
        assert_eq!(ring.pop(&mut second), 0);
        assert_eq!(clock.now_ms(&ring), Some(2_000));
    }

    #[test]
    fn a_restarted_container_moves_only_later_audio() {
        let ring = Ring::with_capacity(4_000, 1);
        let clock = Clock::new();
        clock.push_audio_anchor(900, 0, 1_000.0, 1.0);
        assert_eq!(clock.broadcast_ms(&ring), None, "unanchored reports Live");
        // The keyframe at container second 1 is broadcast ms 61_000.
        clock.anchor_offset(1_000, 61_000);
        assert_eq!(clock.broadcast_ms(&ring), Some(60_900), "audio before it");
        // The container restarts at 0, one second into what is queued.
        clock.shift_offset(900 + 1_000);
        let offset = clock.offset_ms().expect("anchored");
        clock.push_audio_anchor(offset, 1_000, 1_000.0, 1.0);
        let mut half = vec![0.0f32; 500];
        for (played, expected) in [(500, 61_400), (1_000, 61_900), (1_500, 62_400)] {
            assert_eq!(ring.push(&half), 500);
            assert_eq!(ring.pop(&mut half), 500);
            assert_eq!(clock.broadcast_ms(&ring), Some(expected), "at {played}");
        }
    }

    #[test]
    fn the_ring_holds_two_of_the_largest_buffers_asked_for() {
        assert_eq!(ring_ahead(96_000, 0), 28_800);
        assert_eq!(ring_ahead(96_000, 960), 28_800);
        assert_eq!(ring_ahead(96_000, 192_000), 384_000);
    }

    #[test]
    fn frames_an_output_makes_due_together_are_not_late() {
        // 10 ms at a time, as most do, and 200 ms at a time.
        assert_eq!(late_after_ms(96_000, 960, 1.0), 50);
        assert_eq!(late_after_ms(96_000, 19_200, 1.5), 340);
        assert_eq!(late_after_ms(96_000, 0, 1.5), LATE_MS);
    }

    #[test]
    fn a_new_speed_does_not_move_the_wall_clock() {
        let ring = Ring::with_capacity(16, 1);
        let clock = Clock::new();
        let hour = Duration::from_secs(3_600);
        let Some(started) = Instant::now().checked_sub(hour) else {
            return;
        };
        clock.lock().video = Some((started, 0));
        clock.set_speed(1.1, &ring);
        let now = clock.now_ms(&ring).expect("anchored");
        assert!((3_600_000..3_601_000).contains(&now), "got {now}");
    }

    #[test]
    fn a_paused_wall_clock_stands_still() {
        let ring = Ring::with_capacity(16, 1);
        let clock = Clock::new();
        clock.set_video_anchor(1_000);
        clock.set_speed(0.0, &ring);
        let paused = clock.now_ms(&ring);
        std::thread::sleep(Duration::from_millis(20));
        assert_eq!(clock.now_ms(&ring), paused);
        clock.set_speed(1.0, &ring);
        std::thread::sleep(Duration::from_millis(20));
        assert!(clock.now_ms(&ring) > paused);
    }

    /// A player whose picture is closed, playing lane 1 in milliseconds.
    fn dark_runner() -> Runner {
        let (_, feed) = crate::media::feed(1);
        let (_, commands) = kanal::bounded(1);
        let spec = AudioSpec {
            channels: 1,
            sample_rate: 1_000,
        };
        let mut runner = Runner {
            feed,
            commands,
            stop: Arc::default(),
            key: StreamKey {
                channel: 1,
                stream_id: None,
                quality: None,
                origin: siphon_shared::riffle::Origin::Live,
            },
            lanes: Lanes::default(),
            device: None,
            slot: Arc::new(VideoSlot::new(|| None)),
            clock: Arc::new(Clock::new()),
            ring: Arc::new(Ring::with_capacity(20_000, 1)),
            counters: Arc::default(),
            tap: Arc::new(AudioTap::new(1_000)),
            faults: Arc::default(),
            audio_spec: spec,
            video: None,
            audio: None,
            video_broken: false,
            video_reopens: 0,
            audio_broken: false,
            config: None,
            origin_ms: None,
            discard_before_ms: i64::MIN,
            silent_before_ms: i64::MIN,
            tape: Tape::default(),
            pending_anchor_ms: None,
            newest_frame_ms: i64::MIN,
            shown_ms: i64::MIN,
            pending: VecDeque::new(),
            deferred: VecDeque::new(),
            stretched: VecDeque::new(),
            held: VecDeque::new(),
            holding: None,
            rejoining: false,
            awaiting_config: false,
            flow: Flow::Playing,
            tempo: None,
            tempo_out: Vec::new(),
            speed: 1.0,
            overrun_at: None,
        };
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
        runner.clock.push_audio_anchor(0, 0, 1_000.0, 1.0);
        runner.ring.push(&vec![0.0; ms]);
        runner.ring.skip(ms);
    }

    fn kept(runner: &Runner) -> Vec<i64> {
        runner.deferred.iter().map(|packet| packet.pts).collect()
    }

    #[test]
    fn the_end_of_a_timeline_plays_whole_before_the_next_one() {
        let mut runner = dark_runner();
        runner.ring = Arc::new(Ring::with_capacity(RING_SECONDS * 1_000, 1));
        let mut tempo = TempoStretcher::new(1, 1_000, 1_000);
        tempo.push(0, &vec![0.5; 20_000]);
        runner.tempo = Some(tempo);
        runner.stretch_rest();
        if let Some(tempo) = &mut runner.tempo {
            tempo.push(60_000, &[0.5; 1_000]);
        }
        let mut heard = Vec::new();
        while runner.has_audio_to_come() {
            runner.fill_ring();
            runner.ring.skip(100);
            heard.extend(runner.clock.now_ms(&runner.ring));
        }
        let old = heard.iter().take_while(|&&ms| ms < 60_000).count();
        let expected: Vec<i64> = (1..=old as i64).map(|step| step * 100).collect();
        assert_eq!(heard[..old], expected);
        assert!(old >= 199, "{old} steps of 100 ms out of 20 s");
        assert!(heard[old..].is_sorted() && heard.len() > old + 5);
        let dropped = &runner.counters.audio_samples_dropped;
        assert_eq!(dropped.load(Ordering::Relaxed), 0);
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
        assert_eq!(runner.clock.offset_ms(), Some(60_000));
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
        assert_eq!(runner.pending_anchor_ms, None);
        assert_eq!(runner.discard_before_ms, i64::MIN);
        assert_eq!(runner.silent_before_ms, i64::MIN);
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
            let counters = &runner.counters;
            (load(&counters.reach_from), load(&counters.reach_to))
        };
        assert_eq!(reach(&runner), (60_000, 69_500));

        let go = |runner: &mut Runner, output: &mut Output, target: u64| {
            let counters = &runner.counters;
            counters.seeking_to.store(target as i64, Ordering::Relaxed);
            runner.handle(InMsg::Cmd(PlayerCmd::SeekHere(target)), output);
        };
        go(&mut runner, &mut output, 65_200);
        assert_eq!(kept(&runner).first(), Some(&4_000));
        assert_eq!(runner.discard_before_ms, 65_200);
        assert_eq!(reach(&runner), (60_000, 69_500), "nothing is lost");
        assert_eq!(runner.counters.newest_ms.load(Ordering::Relaxed), 69_500);

        go(&mut runner, &mut output, 80_000);
        assert_eq!(runner.discard_before_ms, 65_200, "it plays on");
        assert_eq!(runner.counters.missed.load(Ordering::Relaxed), 80_000);
        let seeking = runner.counters.seeking_to.load(Ordering::Relaxed);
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
            let seeking_to = &self.runner.counters.seeking_to;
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
            self.runner.counters.seeking_to.load(Ordering::Relaxed) != i64::MIN
        }

        fn position_ms(&self) -> i64 {
            self.runner.counters.last_put_pts.load(Ordering::Relaxed)
        }

        fn offset_ms(&self) -> Option<i64> {
            self.runner.clock.offset_ms()
        }

        /// How many pictures a frame with this time adds to those shown or waiting.
        #[cfg(target_os = "linux")]
        fn decoded(&mut self, pts: i64) -> usize {
            let frame = Frame::alloc().expect("a frame");
            // SAFETY: the frame was just allocated, and nothing else has it.
            unsafe { (*frame.ptr()).pts = pts };
            let count = |runner: &Runner| {
                let shown = runner.counters.video_frames.load(Ordering::Relaxed);
                shown as usize + runner.pending.len()
            };
            let before = count(&self.runner);
            self.runner.present_video(frame, 1_000);
            count(&self.runner) - before
        }
    }

    fn halves(range: std::ops::Range<i64>) -> Vec<i64> {
        range.step_by(500).collect()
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
            assert!(kept(&player.runner).is_empty());
            player.pictures(1, 2_000..4_000);
            let answer = PlayerCmd::Seek {
                target_ms: 33_000,
                start_pts_ms: 32_000,
            };
            if early {
                player.config(2, origin_config(30_000), false);
                player.pictures(2, 2_000..3_000);
                assert!(kept(&player.runner).is_empty(), "held");
                player.command(answer);
            } else {
                player.command(answer);
                player.pictures(1, 4_000..5_000);
                assert!(kept(&player.runner).is_empty(), "the old place");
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
        assert!(!kept(&player.runner).is_empty());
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
        assert!(kept(&player.runner).is_empty());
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
        assert!(kept(&player.runner).is_empty());
    }

    #[test]
    fn a_seek_without_a_picture_is_anchored_by_its_keyframe() {
        let mut runner = dark_runner();
        runner.pending_anchor_ms = Some(62_000);
        runner.keep(picture(1, 2_000));
        assert_eq!(runner.clock.offset_ms(), Some(60_000));
    }
}

// ------------------------------------------------------- decode thread

use std::sync::Arc;
use std::thread::JoinHandle;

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
use super::ffmpeg::AudioDecoder;
use super::lanes::Lanes;
use super::lanes::Route;
use super::output;
use super::slot::Reading;
use super::slot::SlotFrame;
use super::slot::VideoSlot;
use super::tap::AudioTap;
use super::tape::Tape;
use super::tempo::TempoStretcher;
use crate::media::Bell;
use crate::media::Feed;
use crate::media::FeedMsg;
use crate::media::Packet;

/// The decode thread's counters (see `Stats` for what the window sees).
struct Counters {
    video_frames: AtomicU64,
    video_dropped_late: AtomicU64,
    video_dropped_seek: AtomicU64,
    audio_packets: AtomicU64,
    audio_samples_dropped: AtomicU64,
    underruns: AtomicU64,
    /// The most samples the output ever asked for at once.
    asked: AtomicU64,
    resyncs: AtomicU64,
    /// Whether a frame went to the slot since the picture was last closed.
    pictured: AtomicBool,
    /// The picture's width and height, 16 bits each. 0 until they are known.
    size: AtomicU32,
    /// Mixer routing, gain (linear, 0-4) and balance pan (-1..1): the
    /// window stores them, the audio callback reads them.
    audible: AtomicBool,
    gain: AtomicU32,
    pan: AtomicU32,
    /// Pts (broadcast ms) of the last frame put to the slot: the true
    /// consumed position reported to the daemon for flow control.
    /// `i64::MIN` until the first put.
    last_put_pts: AtomicI64,
    /// Broadcast ms of the newest video received; zero while unknown.
    newest_ms: AtomicI64,
    /// The origin of the sound's clock while there is no picture, else
    /// `i64::MIN`. Then nothing is put to the slot, and the consumed position is
    /// the clock's.
    sound_origin_ms: AtomicI64,
    /// The same while there is a picture that is closed. Until it has a frame
    /// again, the consumed position is the clock's too.
    heard_origin_ms: AtomicI64,
    /// Where a seek starts, while the decode thread has not taken it yet, else
    /// `i64::MIN`. The playhead still shows the old position until then, and
    /// the daemon would take that for the client being ahead of the replay.
    seeking_to: AtomicI64,
    /// The first and the last broadcast ms to seek to without the daemon, else
    /// `i64::MIN`.
    reach_from: AtomicI64,
    reach_to: AtomicI64,
    /// How far behind the playhead packets are kept, in ms.
    back_ms: AtomicI64,
    /// Where [`Player::seek_here`] was to go, when that was gone by then, else
    /// `i64::MIN`.
    missed: AtomicI64,
}

impl Default for Counters {
    fn default() -> Self {
        Self {
            video_frames: AtomicU64::new(0),
            video_dropped_late: AtomicU64::new(0),
            video_dropped_seek: AtomicU64::new(0),
            audio_packets: AtomicU64::new(0),
            audio_samples_dropped: AtomicU64::new(0),
            underruns: AtomicU64::new(0),
            asked: AtomicU64::new(0),
            resyncs: AtomicU64::new(0),
            pictured: AtomicBool::new(false),
            size: AtomicU32::new(0),
            audible: AtomicBool::new(true),
            gain: AtomicU32::new(1.0f32.to_bits()),
            pan: AtomicU32::new(0.0f32.to_bits()),
            last_put_pts: AtomicI64::new(i64::MIN),
            newest_ms: AtomicI64::new(0),
            sound_origin_ms: AtomicI64::new(i64::MIN),
            heard_origin_ms: AtomicI64::new(i64::MIN),
            seeking_to: AtomicI64::new(i64::MIN),
            reach_from: AtomicI64::new(i64::MIN),
            reach_to: AtomicI64::new(i64::MIN),
            back_ms: AtomicI64::new(0),
            missed: AtomicI64::new(i64::MIN),
        }
    }
}

impl Counters {
    /// The gain the mixer asks for, which the output callback ramps to.
    fn target_gain(&self) -> f32 {
        if self.audible.load(Ordering::Relaxed) {
            f32::from_bits(self.gain.load(Ordering::Relaxed))
        } else {
            0.0
        }
    }

    fn snapshot(&self) -> Stats {
        Stats {
            video_frames: self.video_frames.load(Ordering::Relaxed),
            video_presented: 0,
            video_dropped_late: self.video_dropped_late.load(Ordering::Relaxed),
            video_dropped_seek: self.video_dropped_seek.load(Ordering::Relaxed),
            audio_packets: self.audio_packets.load(Ordering::Relaxed),
            audio_samples_dropped: self.audio_samples_dropped.load(Ordering::Relaxed),
            underruns: self.underruns.load(Ordering::Relaxed),
            resyncs: self.resyncs.load(Ordering::Relaxed),
        }
    }
}

/// What a failure is about: each is cleared by its own recovery.
#[derive(Clone, Copy)]
enum Fault {
    Output,
    Audio,
    Video,
}

/// The current failures, by [`Fault`].
type Faults = Mutex<[Option<String>; 3]>;

/// One watched lane's player: a decode thread fed by `feed`, presenting
/// into `slot` and sounding through the output device. The UI thread
/// drives it with [`Player::seek`]/[`Player::close`] and reads
/// [`Player::position`] for its `StreamPlayback` heartbeat.
pub struct Player {
    commands: Commands,
    thread: Option<JoinHandle<()>>,
    /// Tells the decode thread to end.
    stop: Arc<AtomicBool>,
    slot: Arc<VideoSlot>,
    clock: Arc<Clock>,
    ring: Arc<Ring>,
    counters: Arc<Counters>,
    faults: Arc<Faults>,
    tap: Arc<AudioTap>,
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
        let counters = Arc::new(Counters::default());
        counters.audible.store(audible, Ordering::Relaxed);
        let clock = Arc::new(Clock::new());
        let faults = Arc::new(Faults::default());

        // The first device's shape sizes the ring and gives the resampler its
        // target, and it stays when another device takes over.
        let spec = AudioSpec::of(output.as_ref());
        let ring = Arc::new(Ring::with_capacity(
            usize::try_from(spec.sample_rate).unwrap_or(48_000) * RING_SECONDS,
            usize::from(spec.channels),
        ));

        let slot = Arc::new(VideoSlot::new({
            let (clock, ring) = (Arc::clone(&clock), Arc::clone(&ring));
            let counters = Arc::clone(&counters);
            move || clock.reading(&ring, counters.asked.load(Ordering::Relaxed))
        }));

        let tap = Arc::new(AudioTap::new(spec.sample_rate));

        // Unbounded, so that no seek or speed change is lost while the decode
        // thread is busy.
        let (sender, commands) = kanal::unbounded();
        let sender = Commands {
            sender,
            bell: Arc::clone(&feed.bell),
        };
        let stop = Arc::new(AtomicBool::new(false));
        let runner = Runner {
            feed,
            commands,
            stop: Arc::clone(&stop),
            key,
            lanes: Lanes::default(),
            device: Some(device),
            slot: Arc::clone(&slot),
            clock: Arc::clone(&clock),
            ring: Arc::clone(&ring),
            counters: Arc::clone(&counters),
            faults: Arc::clone(&faults),
            audio_spec: spec,
            video: None,
            audio: None,
            video_broken: false,
            video_reopens: 0,
            audio_broken: false,
            config: None,
            origin_ms: None,
            discard_before_ms: i64::MIN,
            silent_before_ms: i64::MIN,
            tape: Tape::default(),
            pending_anchor_ms: None,
            newest_frame_ms: i64::MIN,
            shown_ms: i64::MIN,
            pending: VecDeque::new(),
            deferred: VecDeque::new(),
            stretched: VecDeque::new(),
            held: VecDeque::new(),
            holding: None,
            rejoining: false,
            awaiting_config: false,
            flow: Flow::Playing,
            tap: Arc::clone(&tap),
            tempo: None,
            tempo_out: Vec::with_capacity(8192),
            speed: 1.0,
            overrun_at: None,
        };
        let thread = {
            let sound = Output::new(output.clone(), sender.clone());
            spawn("siphon-decode", move || runner.run(sound))?
        };
        Ok(Self {
            commands: sender,
            thread: Some(thread),
            stop,
            slot,
            clock,
            ring,
            counters,
            faults,
            tap,
            output,
        })
    }

    /// Whether what plays has no picture.
    #[must_use]
    pub fn is_sound_only(&self) -> bool {
        self.counters.sound_origin_ms.load(Ordering::Relaxed) != i64::MIN
    }

    /// Whether it has a picture to show, or played a sound where there is none.
    /// It has none from [`Player::set_picture`] closing it until the next frame.
    #[must_use]
    pub fn has_started(&self) -> bool {
        let counters = &self.counters;
        counters.pictured.load(Ordering::Relaxed)
            || (self.is_sound_only() && counters.audio_packets.load(Ordering::Relaxed) > 0)
    }

    /// The picture's width over its height, which is known before the first one.
    #[must_use]
    pub fn shape(&self) -> Option<f32> {
        let size = self.counters.size.load(Ordering::Relaxed);
        let (width, height) = ((size >> 16) as u16, size as u16);
        (width > 0 && height > 0).then(|| f32::from(width) / f32::from(height))
    }

    /// Broadcast milliseconds of the newest media received, which runs ahead
    /// of the playlist's edge while a segment is still downloading.
    #[must_use]
    pub fn newest_pts(&self) -> Option<u64> {
        u64::try_from(self.counters.newest_ms.load(Ordering::Relaxed))
            .ok()
            .filter(|ms| *ms > 0)
    }

    /// A seek went to the daemon: clear what is playing and hold what arrives,
    /// which can be the new position already, until [`Self::seek`] says where
    /// that starts. `target_ms` is `None` for the live edge.
    pub fn seek_sent(&self, target_ms: Option<u64>) {
        self.counters.seeking_to.store(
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
        let from = u64::try_from(self.counters.reach_from.load(Ordering::Relaxed)).ok()?;
        let to = u64::try_from(self.counters.reach_to.load(Ordering::Relaxed)).ok()?;
        Some((from, to))
    }

    /// Seeks in what was received, which takes no answer of the daemon. Check
    /// [`Self::reach`] first, and [`Self::take_missed`] later.
    pub fn seek_here(&self, target_ms: u64) {
        let target = i64::try_from(target_ms).unwrap_or(i64::MAX);
        self.counters.seeking_to.store(target, Ordering::Relaxed);
        self.send(PlayerCmd::SeekHere(target_ms));
    }

    /// The target of a [`Self::seek_here`] that came too late, once.
    #[must_use]
    pub fn take_missed(&self) -> Option<u64> {
        u64::try_from(self.counters.missed.swap(i64::MIN, Ordering::Relaxed)).ok()
    }

    /// Keeps this much of what has played, to seek back in.
    pub fn keep_behind(&self, back: Duration) {
        let back_ms = i64::try_from(back.as_millis()).unwrap_or(i64::MAX);
        self.counters.back_ms.store(back_ms, Ordering::Relaxed);
    }

    fn send(&self, cmd: PlayerCmd) {
        self.commands.send(cmd);
    }

    /// Sets whether this wall player's audio is routed to the output. The
    /// ring is consumed either way, so unmuting lands at the live point.
    pub fn set_audible(&self, audible: bool) {
        self.counters.audible.store(audible, Ordering::Relaxed);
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
        self.counters
            .gain
            .store(gain.clamp(0.0, 4.0).to_bits(), Ordering::Relaxed);
    }

    /// Per-stream mixer pan/balance (-1 left .. 0 center .. 1 right).
    pub fn set_pan(&self, pan: f32) {
        let pan = if pan.is_finite() { pan } else { 0.0 };
        self.counters
            .pan
            .store(pan.clamp(-1.0, 1.0).to_bits(), Ordering::Relaxed);
    }

    /// Shared output tap and sync-delay handle for group audio sync.
    #[must_use]
    pub fn tap(&self) -> Arc<AudioTap> {
        Arc::clone(&self.tap)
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
        if self.counters.seeking_to.load(Ordering::Relaxed) != i64::MIN {
            return None;
        }
        self.clock.broadcast_ms(&self.ring)
    }

    /// The current audio output or decode failure, for the Watch tab to show.
    #[must_use]
    pub fn error(&self) -> Option<String> {
        self.faults
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .flatten()
            .next()
            .cloned()
    }

    /// The decode counters so far, presented filled in from the slot
    /// (the renderer owns that count; the decode thread's snapshot
    /// leaves it zero).
    #[must_use]
    pub fn stats(&self) -> Stats {
        let mut stats = self.counters.snapshot();
        stats.video_presented = self.slot.presented_count();
        stats.video_dropped_late += self.slot.late_count();
        stats
    }

    /// Whether the decode thread has ended (its feed closed, or it was
    /// stopped). The window's watch tick uses it to notice a dead lane.
    pub fn is_finished(&self) -> bool {
        self.thread.as_ref().is_none_or(JoinHandle::is_finished)
    }

    /// The slot the renderer presents from.
    pub const fn slot(&self) -> &Arc<VideoSlot> {
        &self.slot
    }

    /// Broadcast-ms pts of the last frame this player put to its
    /// slot: the consumed position the daemon's flow control should
    /// pace against (a muted lane that never reports leaves the
    /// daemon estimating from wall time alone, measured as
    /// producer pause/supersede cycles at segment cadence).
    /// `None` until the first put.
    #[must_use]
    pub fn last_put_pts(&self) -> Option<u64> {
        let seeking_to = self.counters.seeking_to.load(Ordering::Relaxed);
        let sound_origin_ms = self
            .counters
            .sound_origin_ms
            .load(Ordering::Relaxed)
            .max(self.counters.heard_origin_ms.load(Ordering::Relaxed));
        let pts = if seeking_to != i64::MIN {
            seeking_to
        } else if sound_origin_ms != i64::MIN
            && let Some(heard) = self.clock.position_ms(&self.ring, sound_origin_ms)
        {
            heard
        } else {
            self.counters.last_put_pts.load(Ordering::Relaxed)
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

fn set_fault(faults: &Faults, fault: Fault, message: Option<String>) {
    faults
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)[fault as usize] = message;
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

/// The shape of the sound: the channels and the rate the resampler targets.
#[derive(Clone, Copy)]
struct AudioSpec {
    channels: u16,
    sample_rate: u32,
}

impl AudioSpec {
    /// The shape of `output`, or of the system's default device without it.
    fn of(output: Option<&SoundOutput>) -> Self {
        let device = output
            .and_then(output::find)
            .or_else(output::system_default);
        let config = device.and_then(|device| device.default_output_config().ok());
        config.map_or(
            Self {
                channels: 2,
                sample_rate: 48_000,
            },
            |config| Self {
                channels: config.channels(),
                sample_rate: config.sample_rate(),
            },
        )
    }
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

/// The decode thread's state and loop. One lane, one thread.
#[allow(
    clippy::struct_excessive_bools,
    reason = "each says something about another part of the pipeline"
)]
struct Runner {
    feed: Feed,
    commands: kanal::Receiver<PlayerCmd>,
    stop: Arc<AtomicBool>,
    /// The stream being played (packets name only its lane number).
    key: StreamKey,
    /// The lane numbers that stream's packets carry, learned from its
    /// configuration messages.
    lanes: Lanes,
    /// `None` while no picture is wanted. A decoder that is still open then
    /// goes on until the next keyframe (see [`Runner::is_dark`]).
    device: Option<Arc<HwDevice>>,
    slot: Arc<VideoSlot>,
    clock: Arc<Clock>,
    ring: Arc<Ring>,
    counters: Arc<Counters>,
    tap: Arc<AudioTap>,
    faults: Arc<Faults>,
    audio_spec: AudioSpec,
    video: Option<VideoDecoder>,
    /// `None` without an audio track or a decoder. Video is then paced by wall
    /// time.
    audio: Option<AudioDecoder>,
    /// Whether the video decoder has failed since its last frame.
    video_broken: bool,
    /// Decoders opened since the last frame, to replace a failing one.
    video_reopens: u32,
    /// Whether the last audio packet failed.
    audio_broken: bool,
    /// The last configuration seen, to reopen from after an error.
    config: Option<StreamConfig>,
    /// The container origin (`VideoConfig::origin_ms`) that the clock's
    /// offset was anchored under, once known.
    origin_ms: Option<i64>,
    /// Discard decoded video before this broadcast-ms position (a seek).
    discard_before_ms: i64,
    /// The same for sound that is not decoded yet.
    silent_before_ms: i64,
    /// What was received, to seek in.
    tape: Tape,
    /// A seek's start, to anchor the clock offset on the next frame.
    pending_anchor_ms: Option<i64>,
    /// The newest frame decoded, in milliseconds as `SlotFrame` has them. After a
    /// change of quality everything up to `shown_ms` is there already: the new
    /// one starts at a keyframe before it.
    newest_frame_ms: i64,
    shown_ms: i64,
    /// Decoded frames waiting for the clock to reach them, in pts order.
    /// They wait here rather than in a sleep, because this thread also
    /// decodes the audio that the clock runs on.
    pending: VecDeque<SlotFrame>,
    /// Video packets held back because `pending` is at [`DEFER_BOUND`]. A
    /// compressed packet pins no decoder surface, and holding it lets the
    /// audio packets behind it decode first. Without a picture, all of them since
    /// the last keyframe the clock has passed.
    deferred: VecDeque<Packet>,
    /// What was left of a timeline when it ended, already stretched. It goes into
    /// the ring before anything the stretcher makes of the next one.
    stretched: VecDeque<Stretched>,
    /// The feed since a seek was sent, while its answer is out, or since a
    /// pause.
    held: VecDeque<FeedMsg>,
    /// When that seek was sent.
    holding: Option<Instant>,
    /// The picture was just opened again, and is decoded up to the clock. Only
    /// what is due now is shown, not what was passed on the way.
    rejoining: bool,
    /// Packets are dropped until the restarted lane's configuration.
    awaiting_config: bool,
    flow: Flow,
    /// Real-time WSOLA tempo stretcher feeding the audio ring, and its
    /// reusable output scratch. `None` until an audio track is opened.
    tempo: Option<TempoStretcher>,
    tempo_out: Vec<f32>,
    /// Current playback tempo.
    speed: f32,
    /// The speed at which the video decoder last could not keep up. Near it, the
    /// frames that no other needs are left out.
    overrun_at: Option<f32>,
}

/// Sound on its way into the ring.
struct Stretched {
    pts_ms: i64,
    speed: f32,
    samples: Vec<f32>,
}

/// How long the ring is, at least. Its memory is all in use once it has gone round,
/// for every stream, so only what an output may ask for at once goes in.
const RING_SECONDS: usize = 5;

/// How much stretched audio waits in the ring, at least. The rest of a backlog waits
/// before the stretcher, so that a new speed is heard this soon and not once the
/// whole backlog has played at the old one.
const RING_AHEAD: Duration = Duration::from_millis(300);

/// How many samples to keep in the ring: [`RING_AHEAD`], or two of the largest
/// buffers the output `asked` for. Some outputs take seconds at once, and would
/// get silence for what is not there.
fn ring_ahead(per_second: u64, asked: u64) -> u64 {
    let least = per_second * RING_AHEAD.as_millis() as u64 / 1000;
    // The ring has room for this and a chunk more.
    let most = per_second * (RING_SECONDS as u64 - 1);
    least.max(asked.saturating_mul(2)).min(most)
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
    fn run(mut self, mut output: Output) {
        self.open_output(&mut output);
        while !self.stop.load(Ordering::Relaxed) {
            self.tend_output(&mut output);
            self.fill_ring();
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
                && !self.is_dark()
                && let Some(packet) = self.deferred.pop_front()
            {
                if self.goes_dark(&packet) {
                    self.close_picture();
                    self.deferred.push_front(packet);
                } else {
                    self.on_packet(&packet, &mut output);
                }
                continue;
            }
            let Some(message) = self.next_message() else {
                // Frames wait on the clock and audio on the ring, which nothing
                // announces.
                if self.flow == Flow::Playing
                    && (!self.pending.is_empty() || self.has_audio_to_come())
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
        self.pending.len() + self.slot.waiting()
    }

    /// How far behind the clock a frame of this stream may be.
    fn late_after_ms(&self) -> i64 {
        let spec = self.audio_spec;
        let per_second = u64::from(spec.sample_rate) * u64::from(spec.channels);
        // Without sound the clock is the wall's, which has no steps.
        let asked = if self.audio.is_some() {
            self.counters.asked.load(Ordering::Relaxed)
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
        if self.speed <= FAST || self.flow != Flow::Playing || self.audio.is_none() {
            return false;
        }
        let waiting = self.tempo.as_ref().map_or(0.0, TempoStretcher::waiting);
        waiting < FAST_SOUND * f64::from(self.speed)
    }

    /// Goes on at a later keyframe when the next video packet should have been
    /// seen by now.
    fn pass_over_late(&mut self) {
        if self.speed <= FAST || self.flow != Flow::Playing || self.is_dark() {
            return;
        }
        let Some(now_ms) = self.clock.now_ms(&self.ring) else {
            return;
        };
        let offset_ms = self.clock.offset_ms().unwrap_or(0);
        let shown_at = |packet: &Packet| Some(self.container_ms(packet)? + offset_ms);
        let late_ms = now_ms.saturating_sub(self.late_after_ms());
        let is_late = self
            .deferred
            .front()
            .and_then(shown_at)
            .is_some_and(|at| at < late_ms);
        if !is_late {
            return;
        }
        // The last one the clock has passed, or the first that is still to come.
        let mut next = None;
        for (index, packet) in self.deferred.iter().enumerate().skip(1) {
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
        self.deferred.drain(..next);
        self.counters
            .video_dropped_late
            .fetch_add(next as u64, Ordering::Relaxed);
        self.overrun_at = Some(self.overrun_at.map_or(self.speed, |at| at.min(self.speed)));
    }

    fn has_audio_to_come(&self) -> bool {
        !self.stretched.is_empty() || self.tempo.as_ref().is_some_and(TempoStretcher::is_ready)
    }

    /// Stretches decoded audio into the ring, up to [`ring_ahead`]. `true` when
    /// there was some.
    fn fill_ring(&mut self) -> bool {
        let spec = self.audio_spec;
        let per_second = u64::from(spec.sample_rate) * u64::from(spec.channels);
        let rate = f64::from(spec.sample_rate) * f64::from(spec.channels);
        let asked = self.counters.asked.load(Ordering::Relaxed);
        let ahead = ring_ahead(per_second, asked);
        let mut produced = false;
        loop {
            let before = self.ring.pushed_total();
            if before.saturating_sub(self.ring.popped_total()) >= ahead {
                break;
            }
            let Some(chunk) = self.stretched.pop_front().or_else(|| self.next_stretched()) else {
                break;
            };
            let written = self.ring.push(&chunk.samples);
            if written < chunk.samples.len() {
                self.counters.audio_samples_dropped.fetch_add(
                    u64::try_from(chunk.samples.len() - written).unwrap_or(0),
                    Ordering::Relaxed,
                );
            }
            if written > 0 {
                produced = true;
                self.clock
                    .push_audio_anchor(chunk.pts_ms, before, rate, chunk.speed);
            }
            self.tempo_out = chunk.samples;
        }
        produced
    }

    /// The next of the decoded audio, at the current speed.
    fn next_stretched(&mut self) -> Option<Stretched> {
        let tempo = self.tempo.as_mut()?;
        let mut samples = std::mem::take(&mut self.tempo_out);
        // A small delay of its sync group.
        let glide = self.tap.glide();
        let speed = self.speed * glide;
        let Some(pts) = tempo.next_chunk(speed, &mut samples) else {
            self.tempo_out = samples;
            return None;
        };
        if glide < 1.0 {
            let rate = f64::from(self.audio_spec.sample_rate);
            let frames = samples.len() / usize::from(self.audio_spec.channels).max(1);
            self.tap.glided(frames as f64 / rate);
        }
        let offset_ms = self.clock.offset_ms().unwrap_or(0);
        Some(Stretched {
            pts_ms: ticks_to_ms(pts, tempo.timescale()).saturating_add(offset_ms),
            speed,
            samples,
        })
    }

    /// Stretches all that is left of the decoded audio, whose timeline is over.
    fn stretch_rest(&mut self) {
        while let Some(chunk) = self.next_stretched() {
            self.stretched.push_back(chunk);
        }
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
            let (ring, counters) = (&self.ring, &self.counters);
            match build_stream(&device, self.audio_spec, ring, counters, &self.tap, lost) {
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
            set_fault(&self.faults, Fault::Output, Some(failure));
            output.retry();
            return;
        }
        set_fault(&self.faults, Fault::Output, None);
        output.opened_at = Some(Instant::now());
        if std::mem::take(&mut output.started) {
            self.start_output(output);
        }
    }

    /// Opens the output again, for another device or because it was lost.
    fn change_output(&self, output: &mut Output) {
        // The sound stops for a moment, which moves it against its sync group.
        self.counters.underruns.fetch_add(1, Ordering::Relaxed);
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
            let rate = self.audio_spec.sample_rate;
            let frames = now
                .saturating_duration_since(output.drained_at)
                .as_secs_f64()
                * f64::from(rate);
            let frames = frames as u32;
            self.ring
                .skip(frames as usize * usize::from(self.audio_spec.channels));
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
                if self.overrun_at.is_some_and(|at| speed < at * 0.9) {
                    self.overrun_at = None;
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
                self.holding = Some(Instant::now());
                self.pause_output(output);
            }
            InMsg::Cmd(PlayerCmd::SeekRefused) => {
                if self.holding.is_some() {
                    self.release_held(output);
                }
            }
            InMsg::Cmd(PlayerCmd::SeekHere(target_ms)) => self.seek_here(target_ms, output),
            InMsg::Cmd(PlayerCmd::Seek {
                target_ms,
                start_pts_ms,
            }) => {
                let announced = self.holding.is_some();
                // Without the announcement there is still the old position to drop.
                if !announced {
                    self.flush_for_seek();
                    self.tape.clear();
                }
                self.on_seek(target_ms, start_pts_ms);
                if announced {
                    self.drop_old_feed();
                }
                self.release_held(output);
            }
            InMsg::Feed(message) => {
                if let Some(since) = self.holding {
                    self.held.push_back(message);
                    // A seek the daemon never answered must not hold for good.
                    if self.held.len() > HELD_MAX || since.elapsed() > HELD_FOR {
                        self.release_held(output);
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
            if self.device.is_none() {
                self.close_picture();
            }
            self.pause_output(output);
        } else if self.holding.is_none() {
            if self.ring.pushed_total() > self.ring.popped_total() {
                self.start_output(output);
            }
            self.release_held(output);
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
        self.clock.set_speed(speed, &self.ring);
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
                    self.awaiting_config = false;
                    self.lanes.bind(lane);
                    self.on_config(config);
                } else if !self.awaiting_config {
                    self.lanes.announce(lane, config);
                }
            }
            FeedMsg::Config { .. } => {}
            FeedMsg::Packet(_) if self.awaiting_config => {}
            FeedMsg::Packet(packet) => {
                self.note_newest(&packet);
                if packet.class == Class::Video && (self.is_dark() || self.goes_dark(&packet)) {
                    if self.video.is_some() {
                        self.close_picture();
                    }
                    self.keep(packet);
                } else if packet.class == Class::Video
                    && (self.frames_held() >= DEFER_BOUND
                        || !self.deferred.is_empty()
                        || self.speed > FAST)
                {
                    // Behind the packets already held: a later one decoded
                    // first loses its references.
                    self.deferred.push_back(packet);
                } else {
                    self.on_packet(&packet, output);
                }
            }
        }
    }

    fn note_fault(&self, fault: Fault, message: String) {
        tracing::warn!(target: "media", channel = self.key.channel, "{message}");
        set_fault(&self.faults, fault, Some(message));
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
            self.counters.newest_ms.store(0, Ordering::Relaxed);
        }
        let sound_origin_ms = if config.is_sound_only() {
            origin_ms.unwrap_or(0)
        } else {
            i64::MIN
        };
        self.counters
            .sound_origin_ms
            .store(sound_origin_ms, Ordering::Relaxed);
        self.config = Some(config);
        self.forget_shown();
        if same {
            if let Some(new) = origin_ms {
                if let Some(old) = self.origin_ms {
                    if old != new {
                        // A small step only corrects the origin. After a large
                        // one, the times that packets are kept by mean
                        // something else.
                        if self.is_dark() && old.abs_diff(new) > 1_000 {
                            self.deferred.clear();
                        }
                        // What is left of the old timeline goes by its origin.
                        self.stretch_rest();
                    }
                    self.clock.shift_offset(new.saturating_sub(old));
                }
                self.origin_ms = origin_ms;
            }
            self.anchor_by_origin();
            return;
        }
        self.origin_ms = origin_ms;
        // A seek's target is in broadcast time. The clock loses that here, unless
        // the origin brings it back or that seek is still to be anchored.
        let sought = self.clock.offset_ms();
        if self.pending_anchor_ms.is_none() {
            if sought.is_some() && origin_ms.is_some() {
                self.pending_anchor_ms = sought;
            } else {
                self.discard_before_ms = i64::MIN;
                self.silent_before_ms = i64::MIN;
            }
        }
        self.clock.clear();
        self.ring.discard_all();
        self.slot.clear();
        self.pending.clear();
        self.deferred.clear();
        self.stretched.clear();
        self.video_reopens = 0;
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

    /// The timeline that `shown_ms` is on is over.
    const fn forget_shown(&mut self) {
        self.newest_frame_ms = i64::MIN;
        self.shown_ms = i64::MIN;
    }

    /// Goes on with `class` in another quality, from the packet that is played
    /// next. What was decoded before stays, and so does the clock.
    fn change_quality(&mut self, class: Class, new: StreamConfig) {
        if class == Class::Audio {
            // Mostly it is the same sound, and then its decoder just goes on.
            let kept = self.audio.is_some()
                && self
                    .config
                    .as_ref()
                    .is_some_and(|old| old.audio == new.audio);
            if !kept {
                if let Some(config) = &mut self.config {
                    config.audio = new.audio;
                }
                self.stretch_rest();
                self.open_audio();
            }
            return;
        }
        if let Some(mut old) = self.video.take() {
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
        self.shown_ms = self.newest_frame_ms;
        self.origin_ms = new.video.as_ref().and_then(|video| video.origin_ms);
        let size = new.video.as_ref().map(|video| (video.width, video.height));
        tracing::info!(target: "media", channel = self.key.channel, ?size, "another quality");
        if let Some(config) = &mut self.config {
            config.video = new.video;
        }
        self.video_reopens = 0;
        // What was wrong with the quality before says nothing about this one.
        set_fault(&self.faults, Fault::Video, None);
        self.open_video();
    }

    /// Whether the picture is closed: none is wanted, and no decoder is left.
    const fn is_dark(&self) -> bool {
        self.device.is_none() && self.video.is_none()
    }

    /// Whether the picture closes before `packet`, the next one to decode. It
    /// has to be a keyframe, because what is kept from there on has to decode on
    /// its own. A seek first gets the frame that anchors it.
    const fn goes_dark(&self, packet: &Packet) -> bool {
        self.device.is_none()
            && packet.keyframe
            && matches!(self.flow, Flow::Playing)
            && self.pending_anchor_ms.is_none()
    }

    fn set_picture(&mut self, device: Option<Arc<HwDevice>>) {
        let reopens = device.is_some() && self.is_dark();
        if reopens {
            self.trim_kept();
        }
        self.device = device;
        if self.device.is_none() {
            // No keyframe comes while paused, and the feed is held.
            if self.flow == Flow::Paused {
                self.close_picture();
            }
        } else if reopens {
            self.rejoining = self.flow == Flow::Playing;
            self.video_reopens = 0;
            let started = Instant::now();
            self.open_video();
            tracing::debug!(
                target: "media",
                channel = self.key.channel,
                kept = self.deferred.len(),
                took = ?started.elapsed(),
                "picture opened again"
            );
        }
    }

    /// Closes the decoder and lets go of every frame.
    fn close_picture(&mut self) {
        self.video = None;
        self.video_broken = false;
        self.rejoining = false;
        self.pending.clear();
        self.slot.clear();
        self.counters.pictured.store(false, Ordering::Relaxed);
        set_fault(&self.faults, Fault::Video, None);
        tracing::debug!(target: "media", channel = self.key.channel, "picture closed");
    }

    /// Keeps a video packet for when the picture is wanted again.
    fn keep(&mut self, packet: Packet) {
        let keyframe = packet.keyframe;
        // With no frame to do it, the keyframe a seek starts at anchors it.
        if keyframe
            && self.pending_anchor_ms.is_some()
            && let Some(container_ms) = self.container_ms(&packet)
        {
            self.anchor(container_ms);
        }
        self.deferred.push_back(packet);
        if keyframe {
            self.trim_kept();
        }
    }

    /// Drops the kept packets before the last keyframe that the clock has
    /// passed, and takes over the quality that one is in.
    fn trim_kept(&mut self) {
        let offset_ms = self.clock.offset_ms().unwrap_or(0);
        let now_ms = self.clock.now_ms(&self.ring);
        let is_past = |packet: &Packet| {
            // Sound that is still to come starts the clock. Without any, only a
            // frame does, and the newest will do.
            now_ms.map_or_else(
                || self.audio.is_none(),
                |now_ms| {
                    self.container_ms(packet)
                        .is_some_and(|ms| ms.saturating_add(offset_ms) <= now_ms)
                },
            )
        };
        let start = self
            .deferred
            .iter()
            .rposition(|packet| packet.keyframe && is_past(packet))
            // Nothing decodes without the keyframe before it.
            .or_else(|| self.deferred.iter().position(|packet| packet.keyframe));
        self.deferred.drain(..start.unwrap_or(self.deferred.len()));
        if let Some(lane) = self.deferred.front().map(|packet| packet.lane)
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
        if let Some(start_ms) = self.pending_anchor_ms.take() {
            // The seek named the keyframe it starts at, but that one may have been
            // lost on the way, and this is then a later frame.
            let at_ms = self
                .origin_ms
                .map_or(start_ms, |origin_ms| container_ms.saturating_add(origin_ms));
            let moved = self.clock.anchor_offset(container_ms, at_ms);
            for chunk in &mut self.stretched {
                chunk.pts_ms = chunk.pts_ms.saturating_add(moved);
            }
        }
    }

    fn open_video(&mut self) {
        self.video = None;
        self.video_broken = false;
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
            self.counters.size.store(size, Ordering::Relaxed);
        }
        let Some(device) = &self.device else {
            return;
        };
        match VideoDecoder::open(config, device) {
            Ok(decoder) => self.video = Some(decoder),
            Err(failure) => self.video_failed("video decoder", &failure),
        }
    }

    /// A decoder that failed is kept, because one damaged packet does not cost
    /// it its references. `on_video` replaces it if no frame follows.
    fn video_failed(&mut self, what: &str, failure: &eros::ErrorUnion) {
        if !self.video_broken {
            self.video_broken = true;
            self.note_fault(Fault::Video, format!("{what}: {failure}"));
        }
        if self.video_reopens >= MAX_REOPENS {
            self.video = None;
        }
    }

    fn open_audio(&mut self) {
        self.audio = None;
        self.audio_broken = false;
        self.tempo = None;
        let Some(config) = self
            .config
            .as_ref()
            .and_then(|config| config.audio.as_ref())
        else {
            return;
        };
        let spec = self.audio_spec;
        match AudioDecoder::open(config) {
            Ok(mut decoder) => {
                decoder.configure_output(spec.channels, spec.sample_rate);
                self.tempo = Some(TempoStretcher::new(
                    spec.channels,
                    spec.sample_rate,
                    decoder.timescale,
                ));
                self.audio = Some(decoder);
            }
            Err(failure) => self.note_fault(Fault::Audio, format!("audio decoder: {failure}")),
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
            .clock
            .offset_ms()
            .or_else(|| config.origin_ms())
            .unwrap_or_default();
        let pts_ms = ticks_to_ms(packet.pts, timescale).saturating_add(offset);
        self.counters.newest_ms.fetch_max(pts_ms, Ordering::Relaxed);
    }

    fn flush_for_seek(&mut self) {
        self.counters.newest_ms.store(0, Ordering::Relaxed);
        if let Some(video) = &mut self.video {
            video.flush();
        }
        if let Some(audio) = &mut self.audio {
            audio.flush();
        }
        self.ring.discard_all();
        self.slot.clear();
        self.pending.clear();
        self.deferred.clear();
        self.stretched.clear();
        self.held.clear();
        self.awaiting_config = false;
        self.lanes.forget_next();
        self.forget_shown();
        self.clock.clear();
        self.origin_ms = None;
        // One that is not through yet must not count for the next.
        self.pending_anchor_ms = None;
        self.discard_before_ms = i64::MIN;
        self.silent_before_ms = i64::MIN;
        // A decoder given up on gets another chance.
        self.video_reopens = 0;
        self.overrun_at = None;
        if let Some(tempo) = self.tempo.as_mut() {
            tempo.clear();
        }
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
            self.awaiting_config = true;
        }
    }

    fn on_seek(&mut self, target_ms: u64, start_pts_ms: u64) {
        self.discard_before_ms = i64::try_from(target_ms).unwrap_or(i64::MAX);
        let start_ms = i64::try_from(start_pts_ms).unwrap_or(i64::MAX);
        self.silent_before_ms = self.discard_before_ms;
        self.pending_anchor_ms = Some(start_ms);
        // Until the first new frame, the target is where playback is.
        self.counters
            .last_put_pts
            .store(self.discard_before_ms, Ordering::Relaxed);
    }

    /// Notes what arrived on the tape.
    fn record(&mut self, message: &FeedMsg) {
        match message {
            FeedMsg::Config {
                lane,
                key,
                config,
                seamless,
            } if *key == self.key && !(*seamless && self.awaiting_config) => {
                self.tape.configure(*lane, config.clone());
            }
            FeedMsg::Config { .. } => {}
            FeedMsg::Packet(_) if self.awaiting_config => {}
            FeedMsg::Packet(packet) => {
                let now_ms = self.origin_ms.or_else(|| self.clock.offset_ms());
                let now_ms =
                    now_ms.and_then(|origin_ms| self.clock.position_ms(&self.ring, origin_ms));
                let back_ms = self.counters.back_ms.load(Ordering::Relaxed);
                self.tape.push(packet, now_ms, back_ms);
            }
        }
        self.note_reach();
    }

    fn note_reach(&self) {
        let (from_ms, to_ms) = self.tape.reach().unwrap_or((i64::MIN, i64::MIN));
        self.counters.reach_from.store(from_ms, Ordering::Relaxed);
        self.counters.reach_to.store(to_ms, Ordering::Relaxed);
    }

    /// Goes to `target_ms` on the tape. When that was let go meanwhile, playback
    /// goes on and the window hears of it.
    fn seek_here(&mut self, target_ms: u64, output: &mut Output) {
        let target = i64::try_from(target_ms).unwrap_or(i64::MAX);
        let counters = Arc::clone(&self.counters);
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
        self.holding = None;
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

    /// Plays what a seek or a pause held back, in arrival order.
    fn release_held(&mut self, output: &mut Output) {
        let sought = self.holding.take().is_some();
        // Also without an answer: the playhead is what plays now.
        self.counters.seeking_to.store(i64::MIN, Ordering::Relaxed);
        for message in std::mem::take(&mut self.held) {
            // What a pause held back is on the tape already.
            if sought {
                self.record(&message);
            }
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
            && (self.video_broken || self.video.is_none())
            && self.video_reopens < MAX_REOPENS
        {
            self.video_reopens += 1;
            self.counters.resyncs.fetch_add(1, Ordering::Relaxed);
            self.open_video();
        }
        let Some(decoder) = &mut self.video else {
            return;
        };
        let timescale = decoder.timescale;
        decoder.skip_unreferenced(self.overrun_at.is_some());
        match decoder.push(packet) {
            Ok(frames) => {
                if !frames.is_empty() && (self.video_broken || self.video_reopens > 0) {
                    self.video_broken = false;
                    self.video_reopens = 0;
                    set_fault(&self.faults, Fault::Video, None);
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
        let pts_ms = container_ms.saturating_add(self.clock.offset_ms().unwrap_or(0));
        if pts_ms < self.discard_before_ms {
            self.counters
                .video_dropped_seek
                .fetch_add(1, Ordering::Relaxed);
            return;
        }
        self.discard_before_ms = i64::MIN;
        if self.audio.is_some()
            && let Some(now_ms) = self.clock.now_ms(&self.ring)
            && pts_ms < now_ms - 1_000
        {
            let dropped = self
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
        if pts_ms <= self.shown_ms {
            return;
        }
        self.newest_frame_ms = self.newest_frame_ms.max(pts_ms);
        self.pending.push_back(SlotFrame {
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
        if self.is_dark() {
            self.note_heard();
        }
        while let Some(front_ms) = self.pending.front().map(|frame| frame.pts_ms) {
            let mut now_ms = self.clock.now_ms(&self.ring);
            let astray_ms = (1_000.0 * self.speed.max(1.0)) as u64;
            if self.audio.is_none()
                && now_ms.is_none_or(|now_ms| front_ms.abs_diff(now_ms) > astray_ms)
            {
                self.clock.set_video_anchor(front_ms);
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
                .pending
                .pop_front()
                .expect("the front was just borrowed");
            // A picture that is decoded up to the clock starts with what is due.
            if self.rejoining {
                if frame.pts_ms < now_ms.saturating_sub(self.late_after_ms()) {
                    continue;
                }
                self.rejoining = false;
            }
            // Report in broadcast ms, which frames already carry once a seek
            // has anchored the clock.
            self.note_consumed(frame.pts_ms);
            frame.at_once = self.flow == Flow::Previewing;
            self.slot.put(frame);
            self.counters.pictured.store(true, Ordering::Relaxed);
            self.counters
                .heard_origin_ms
                .store(i64::MIN, Ordering::Relaxed);
            self.counters.video_frames.fetch_add(1, Ordering::Relaxed);
            if self.flow == Flow::Previewing {
                self.flow = Flow::Paused;
                if self.device.is_none() {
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
        let origin_ms = match self.clock.offset_ms() {
            Some(_) => 0,
            None => self.picture_origin_ms().unwrap_or_default(),
        };
        self.counters
            .last_put_pts
            .store(pts_ms.saturating_add(origin_ms), Ordering::Relaxed);
    }

    /// While the picture is closed, what is consumed is what is heard. That is
    /// asked of the clock, which goes on while this thread waits for media.
    fn note_heard(&self) {
        if let Some(origin_ms) = self.picture_origin_ms()
            && let Some(now_ms) = self.clock.now_ms(&self.ring)
        {
            self.note_consumed(now_ms);
            self.counters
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
        let sound_only = config.is_sound_only();
        let container_ms = ticks_to_ms(packet.pts, audio.timescale);
        if sound_only {
            self.anchor(container_ms);
        } else if self.pending_anchor_ms.is_some() {
            return true;
        }
        let pts_ms = container_ms.saturating_add(self.clock.offset_ms().unwrap_or(0));
        // The one before the target holds it.
        if pts_ms.saturating_add(AUDIO_PACKET_MS) <= self.silent_before_ms {
            return false;
        }
        self.silent_before_ms = i64::MIN;
        true
    }

    /// Decodes one audio packet into the ring; `true` when it produced
    /// samples (the loop starts the output stream on the first of those).
    fn on_audio(&mut self, packet: &Packet) -> bool {
        if !self.sound_is_due(packet) || self.tempo.is_none() {
            return false;
        }
        // Out of the way for the call, which needs the rest of the player.
        let Some(mut decoder) = self.audio.take() else {
            return false;
        };
        let result = decoder.push(packet, &mut |pts, samples: &[f32]| {
            if samples.is_empty() {
                return;
            }
            if self.tempo.as_ref().is_some_and(|tempo| !tempo.follows(pts)) {
                // The stretcher forgets what is before a gap: play it first.
                self.stretch_rest();
            }
            if let Some(tempo) = &mut self.tempo {
                tempo.push(pts, samples);
            }
        });
        self.audio = Some(decoder);
        let produced = self.fill_ring();
        match result {
            Ok(()) => {
                self.counters.audio_packets.fetch_add(1, Ordering::Relaxed);
                if self.audio_broken {
                    self.audio_broken = false;
                    set_fault(&self.faults, Fault::Audio, None);
                }
            }
            // The next packet stands on its own: keep the decoder.
            Err(failure) => {
                if !self.audio_broken {
                    self.audio_broken = true;
                    self.note_fault(Fault::Audio, format!("audio decode: {failure}"));
                }
            }
        }
        // The anchor just moved: pending frames may be due now.
        self.flush_pending();
        if produced
            && self.flow == Flow::Previewing
            && self.counters.sound_origin_ms.load(Ordering::Relaxed) != i64::MIN
        {
            // There is no picture to wait for.
            self.flow = Flow::Paused;
        }
        produced
    }
}
