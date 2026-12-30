//! Decoded frames on their way to the renderer.

use std::collections::VecDeque;
use std::sync::Mutex;
use std::sync::MutexGuard;
use std::sync::PoisonError;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::Instant;

use super::DecodedFrame as Frame;

/// Decoded frames waiting to be presented, oldest first: the decode thread puts
/// to it in bursts and the renderer takes one frame per draw. The frame
/// reference travels with the queue entry, so the GPU map in the renderer never
/// races the decoder.
pub struct VideoSlot {
    queue: Mutex<Queue>,
    /// Frames the renderer mapped for presenting (see `Stats`).
    presented: AtomicU64,
}

struct Queue {
    frames: VecDeque<SlotFrame>,
    /// When the renderer last took a frame, or the first one was put since the
    /// queue was empty. `None` while it is empty.
    waiting_since: Option<Instant>,
}

/// Frames that wait longer than this are not being drawn: the stream is not on
/// screen. Only the newest is then kept, because every one holds video memory
/// (3 MB at 1080p), and the ones before it would be shown late, behind the sound.
const UNSEEN_AFTER: Duration = Duration::from_millis(250);

/// Most frames the queue holds before dropping the oldest: enough to ride out
/// the ~1 s decode-thread blocks measured at segment bursts under GPU
/// contention. Every one pins a decoder surface, so a backend sizes its pool to
/// hold these, the player's pending frames and the mapped one besides what it
/// decodes with (`HELD_FRAMES`).
pub const SLOT_BOUND: usize = 56;

/// One frame in the slot, with the presentation time the player stamps on
/// it (broadcast milliseconds — see `player`).
pub struct SlotFrame {
    pub frame: Frame,
    pub pts_ms: i64,
}

impl VideoSlot {
    #[must_use]
    pub const fn new() -> Self {
        Self {
            queue: Mutex::new(Queue {
                frames: VecDeque::new(),
                waiting_since: None,
            }),
            presented: AtomicU64::new(0),
        }
    }

    fn lock(&self) -> MutexGuard<'_, Queue> {
        self.queue.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Counts one frame mapped for presenting (the renderer, after a
    /// successful map).
    pub fn note_presented(&self) {
        self.presented.fetch_add(1, Ordering::Relaxed);
    }

    /// Frames mapped for presenting so far.
    #[must_use]
    pub fn presented_count(&self) -> u64 {
        self.presented.load(Ordering::Relaxed)
    }

    /// Queues one decoded frame for presenting, dropping the oldest queued
    /// frame past the bound, and all of them when nobody draws this stream.
    pub fn put(&self, frame: SlotFrame) {
        self.lock().put(frame, Instant::now());
    }

    /// Returns a frame whose map failed to the front, for a retry on
    /// the next draw.
    pub fn put_front(&self, frame: SlotFrame) {
        let mut queue = self.lock();
        queue.frames.push_front(frame);
        queue.waiting_since.get_or_insert_with(Instant::now);
    }

    /// Drops every queued frame (a seek, a close).
    pub fn clear(&self) {
        let mut queue = self.lock();
        queue.frames.clear();
        queue.waiting_since = None;
    }

    /// Drops the queued frames older than `pts_ms`, but never the newest one:
    /// a decoder that cannot keep up would otherwise show nothing at all.
    /// Returns how many went.
    ///
    /// The renderer takes one frame per draw, so frames that piled up while it
    /// was held up would keep the picture that far behind the sound for as long
    /// as the display draws no faster than frames come.
    pub fn trim_before(&self, pts_ms: i64) -> usize {
        self.lock().trim_before(pts_ms)
    }

    /// Drops every queued frame but the newest. For a renderer that starts late:
    /// it takes a frame per draw, so it would stay behind the sound by as much as
    /// has piled up.
    pub fn keep_newest(&self) {
        let mut queue = self.lock();
        let stale = queue.frames.len().saturating_sub(1);
        queue.frames.drain(..stale);
    }

    /// Whether a frame is queued.
    #[must_use]
    pub fn is_waiting(&self) -> bool {
        !self.lock().frames.is_empty()
    }

    /// Takes the oldest queued frame.
    pub fn pop(&self) -> Option<SlotFrame> {
        self.lock().pop(Instant::now())
    }
}

impl Queue {
    fn put(&mut self, frame: SlotFrame, now: Instant) {
        let since = *self.waiting_since.get_or_insert(now);
        if now.duration_since(since) > UNSEEN_AFTER {
            self.frames.clear();
        }
        self.frames.push_back(frame);
        while self.frames.len() > SLOT_BOUND {
            self.frames.pop_front();
        }
    }

    fn trim_before(&mut self, pts_ms: i64) -> usize {
        let newest = self.frames.len().saturating_sub(1);
        let late = self
            .frames
            .iter()
            .take(newest)
            .take_while(|frame| frame.pts_ms < pts_ms)
            .count();
        self.frames.drain(..late);
        late
    }

    fn pop(&mut self, now: Instant) -> Option<SlotFrame> {
        let frame = self.frames.pop_front();
        self.waiting_since = (!self.frames.is_empty()).then_some(now);
        frame
    }
}

impl Default for VideoSlot {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    fn frame(pts_ms: i64) -> SlotFrame {
        SlotFrame {
            frame: Frame::alloc().expect("a frame"),
            pts_ms,
        }
    }

    const fn empty() -> Queue {
        Queue {
            frames: VecDeque::new(),
            waiting_since: None,
        }
    }

    #[test]
    fn a_stream_nobody_draws_keeps_only_its_newest_frame() {
        let (mut queue, start) = (empty(), Instant::now());
        for index in 0..60 {
            queue.put(
                frame(index * 16),
                start + Duration::from_millis(16) * index as u32,
            );
            assert!(queue.frames.len() <= 17, "{} frames", queue.frames.len());
        }
        assert_eq!(queue.frames.len(), 1);
        let shown = queue.pop(start + Duration::from_secs(1));
        assert_eq!(shown.map(|frame| frame.pts_ms), Some(59 * 16));
    }

    #[test]
    fn a_burst_that_is_being_drawn_keeps_every_frame() {
        let (mut queue, start) = (empty(), Instant::now());
        for index in 0..30 {
            queue.put(frame(index), start);
        }
        // Drawn slower than frames come in, but drawn.
        for index in 0..20 {
            let now = start + Duration::from_millis(100) * (index as u32 + 1);
            assert_eq!(queue.pop(now).map(|frame| frame.pts_ms), Some(index));
            queue.put(frame(30 + index), now);
        }
        assert_eq!(queue.frames.len(), 30);
    }

    fn queue_with(times: impl IntoIterator<Item = i64>) -> Queue {
        let (mut queue, now) = (empty(), Instant::now());
        for pts_ms in times {
            queue.put(frame(pts_ms), now);
        }
        queue
    }

    fn drain(queue: &Queue) -> Vec<i64> {
        queue.frames.iter().map(|frame| frame.pts_ms).collect()
    }

    #[test]
    fn late_frames_make_way_for_the_ones_that_are_due() {
        let mut queue = queue_with([0, 17, 33, 50, 67]);
        assert_eq!(queue.trim_before(33), 2);
        assert_eq!(drain(&queue), [33, 50, 67]);
    }

    #[test]
    fn the_newest_frame_is_shown_however_late_it_is() {
        let mut queue = queue_with([0, 17, 33]);
        assert_eq!(queue.trim_before(5_000), 2);
        assert_eq!(queue.trim_before(5_000), 0);
        assert_eq!(drain(&queue), [33]);
        assert_eq!(empty().trim_before(5_000), 0);
    }
}
