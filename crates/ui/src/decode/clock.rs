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
use std::sync::atomic::AtomicU32;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::time::Instant;

use super::slot::Reading;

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
    pub fn skip(&self, samples: usize) {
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
    pub fn reading(&self, ring: &Ring, asked: u64) -> Option<Reading> {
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
    pub fn position_ms(&self, ring: &Ring, origin_ms: i64) -> Option<i64> {
        let mut state = self.lock();
        let origin_ms = state.offset_ms.map_or(origin_ms, |_| 0);
        Some(state.now_ms(ring)?.saturating_add(origin_ms))
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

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
}
