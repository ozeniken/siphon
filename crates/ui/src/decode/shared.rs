//! What a player's handle and its decode thread share.

use std::sync::Arc;
use std::sync::Mutex;
use std::sync::MutexGuard;
use std::sync::PoisonError;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicI64;
use std::sync::atomic::AtomicU32;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;

use super::Stats;
use super::clock::Clock;
use super::clock::Ring;
use super::slot::VideoSlot;
use super::tap::AudioTap;

#[derive(Clone)]
pub struct Shared {
    pub slot: Arc<VideoSlot>,
    pub clock: Arc<Clock>,
    pub ring: Arc<Ring>,
    pub counters: Arc<Counters>,
    pub tap: Arc<AudioTap>,
    faults: Arc<Faults>,
}

/// The current failures, by [`Fault`].
type Faults = Mutex<[Option<String>; 3]>;

impl Shared {
    /// For sound in `channels` at `sample_rate`, of which the ring holds `seconds`.
    pub fn new(channels: u16, sample_rate: u32, seconds: usize) -> Self {
        let counters = Arc::new(Counters::default());
        let clock = Arc::new(Clock::new());
        let ring = Arc::new(Ring::with_capacity(
            usize::try_from(sample_rate).unwrap_or(48_000) * seconds,
            usize::from(channels),
        ));
        let slot = Arc::new(VideoSlot::new({
            let (clock, ring) = (Arc::clone(&clock), Arc::clone(&ring));
            let counters = Arc::clone(&counters);
            move || clock.reading(&ring, counters.asked.load(Ordering::Relaxed))
        }));
        Self {
            slot,
            clock,
            ring,
            counters,
            tap: Arc::new(AudioTap::new(sample_rate)),
            faults: Arc::default(),
        }
    }

    /// The current playhead: see [`Clock::now_ms`].
    pub fn now_ms(&self) -> Option<i64> {
        self.clock.now_ms(&self.ring)
    }

    pub fn set_fault(&self, fault: Fault, message: Option<String>) {
        self.lock_faults()[fault as usize] = message;
    }

    pub fn first_fault(&self) -> Option<String> {
        self.lock_faults().iter().flatten().next().cloned()
    }

    fn lock_faults(&self) -> MutexGuard<'_, [Option<String>; 3]> {
        self.faults.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// The decode thread's counters (see `Stats` for what the window sees).
pub struct Counters {
    pub video_frames: AtomicU64,
    pub video_dropped_late: AtomicU64,
    pub video_dropped_seek: AtomicU64,
    pub audio_packets: AtomicU64,
    pub audio_samples_dropped: AtomicU64,
    pub underruns: AtomicU64,
    /// The most samples the output ever asked for at once.
    pub asked: AtomicU64,
    pub resyncs: AtomicU64,
    /// Whether a frame went to the slot since the picture was last closed.
    pub pictured: AtomicBool,
    /// The picture's width and height, 16 bits each. 0 until they are known.
    pub size: AtomicU32,
    /// Mixer routing, gain (linear, 0-4) and balance pan (-1..1): the
    /// window stores them, the audio callback reads them.
    pub audible: AtomicBool,
    pub gain: AtomicU32,
    pub pan: AtomicU32,
    /// Pts (broadcast ms) of the last frame put to the slot: the true
    /// consumed position reported to the daemon for flow control.
    /// `i64::MIN` until the first put.
    pub last_put_pts: AtomicI64,
    /// Broadcast ms of the newest video received; zero while unknown.
    pub newest_ms: AtomicI64,
    /// The origin of the sound's clock while there is no picture, else
    /// `i64::MIN`. Then nothing is put to the slot, and the consumed position is
    /// the clock's.
    pub sound_origin_ms: AtomicI64,
    /// The same while there is a picture that is closed. Until it has a frame
    /// again, the consumed position is the clock's too.
    pub heard_origin_ms: AtomicI64,
    /// Where a seek starts, while the decode thread has not taken it yet, else
    /// `i64::MIN`. The playhead still shows the old position until then, and
    /// the daemon would take that for the client being ahead of the replay.
    pub seeking_to: AtomicI64,
    /// The first and the last broadcast ms to seek to without the daemon, else
    /// `i64::MIN`.
    pub reach_from: AtomicI64,
    pub reach_to: AtomicI64,
    /// How far behind the playhead packets are kept, in ms.
    pub back_ms: AtomicI64,
    /// Where [`Player::seek_here`] was to go, when that was gone by then, else
    /// `i64::MIN`.
    pub missed: AtomicI64,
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
    pub fn target_gain(&self) -> f32 {
        if self.audible.load(Ordering::Relaxed) {
            f32::from_bits(self.gain.load(Ordering::Relaxed))
        } else {
            0.0
        }
    }

    pub fn snapshot(&self) -> Stats {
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
pub enum Fault {
    Output,
    Audio,
    Video,
}
