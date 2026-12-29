//! Decoded frames on their way to the renderer.

use std::collections::VecDeque;
use std::sync::Mutex;
use std::sync::MutexGuard;
use std::sync::PoisonError;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;

use super::DecodedFrame as Frame;

/// Decoded frames waiting to be presented, oldest first: the decode thread puts
/// to it in bursts and the renderer takes one frame per draw. The frame
/// reference travels with the queue entry, so the GPU map in the renderer never
/// races the decoder.
pub struct VideoSlot {
    queue: Mutex<VecDeque<SlotFrame>>,
    /// Frames the renderer mapped for presenting (see `Stats`).
    presented: AtomicU64,
}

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
            queue: Mutex::new(VecDeque::new()),
            presented: AtomicU64::new(0),
        }
    }

    fn lock(&self) -> MutexGuard<'_, VecDeque<SlotFrame>> {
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

    /// Queues one decoded frame for presenting, dropping the oldest
    /// queued frame past the bound.
    pub fn put(&self, frame: SlotFrame) {
        let mut queue = self.lock();
        queue.push_back(frame);
        while queue.len() > SLOT_BOUND {
            queue.pop_front();
        }
        drop(queue);
    }

    /// Returns a frame whose map failed to the front, for a retry on
    /// the next draw.
    pub fn put_front(&self, frame: SlotFrame) {
        self.lock().push_front(frame);
    }

    /// Drops every queued frame (a seek, a close).
    pub fn clear(&self) {
        self.lock().clear();
    }

    /// Drops queued frames older than `pts_ms`. During a catch-up the
    /// decoder makes frames due faster than a 60 Hz display can draw
    /// them; without this the slot would accumulate a backlog that
    /// remains when the tempo returns to 1x.
    pub fn trim_before(&self, pts_ms: i64) {
        let mut queue = self.lock();
        while queue.front().is_some_and(|frame| frame.pts_ms < pts_ms) {
            queue.pop_front();
        }
        drop(queue);
    }

    /// Whether a frame is queued.
    #[must_use]
    pub fn is_waiting(&self) -> bool {
        !self.lock().is_empty()
    }

    /// Takes the oldest queued frame.
    pub fn pop(&self) -> Option<SlotFrame> {
        self.lock().pop_front()
    }
}

impl Default for VideoSlot {
    fn default() -> Self {
        Self::new()
    }
}
