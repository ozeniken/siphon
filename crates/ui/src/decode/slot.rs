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

/// Most frames the slot queue holds before dropping the oldest.
/// Sized with the player's pending bound (24) and the mapped frame
/// against the 128-surface pool: 56 + 24 + 1 held frames leave the
/// decoder's reorder/DPB share ample room, and the queue rides out
/// the ~1 s decode-thread blocks measured at segment bursts under
/// GPU contention (a 16-deep slot drained dry mid-block and froze
/// the tile; the original 40 + 16 against a 64 pool starved the DPB
/// and stalled in cycles — both measured on real 1080p60).
const SLOT_BOUND: usize = 56;

/// One frame in the slot, with the presentation time the player stamps on
/// it (broadcast milliseconds — see `player`).
pub struct SlotFrame {
    pub frame: Frame,
    pub pts_ms: i64,
    pub width: u32,
    pub height: u32,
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
