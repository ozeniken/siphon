//! Scalar telemetry. Nothing here holds a `Segment`, a `Reader` or a spool:
//! cloning those would pin arena slots, so only counters and scalars survive.

use std::cell::Cell;
use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use siphon_shared::riffle::DiskView;
use siphon_shared::riffle::PipelineView;
use siphon_shared::riffle::SavedSpan;
use siphon_shared::riffle::StreamKey;

use crate::media::SegmentMeta;

/// The last pipeline views the loop published: the diff state for the publisher
/// in `app.rs`, so an unchanged view is not re-published every tick.
#[derive(Debug, Default)]
pub struct LastPublished {
    pub pipelines: HashMap<StreamKey, PipelineView>,
}

/// What one running pipeline reports about itself.
pub struct StreamMetrics {
    pub segment_tail: Cell<u64>,
    pub last_error: RefCell<Option<String>>,
    pub variant: Option<String>,
}

impl StreamMetrics {
    #[must_use]
    pub fn new(variant: Option<String>) -> Rc<Self> {
        Rc::new(Self {
            segment_tail: Cell::new(0),
            last_error: RefCell::new(None),
            variant,
        })
    }

    pub fn set_error(&self, error: Option<String>) {
        *self.last_error.borrow_mut() = error;
    }
}

/// Live counters from one recording task. The disk owns the values; the
/// registry only reads them.
#[derive(Default)]
pub struct DiskMetrics {
    pub active: Cell<bool>,
    pub segments: Cell<u64>,
    pub bytes: Cell<u64>,
    pub position_ms: Cell<u64>,
    pub last_error: RefCell<Option<String>>,
    pub saved: RefCell<Saved>,
}

impl From<&DiskMetrics> for DiskView {
    fn from(metrics: &DiskMetrics) -> Self {
        Self {
            active: metrics.active.get(),
            bytes: metrics.bytes.get(),
            position_ms: metrics.position_ms.get(),
            last_error: metrics.last_error.borrow().clone(),
            saved: metrics.saved.borrow().0.clone(),
        }
    }
}

impl DiskMetrics {
    /// Accounts for one segment that is now in the recording.
    pub fn note_written(&self, meta: &SegmentMeta, bytes: u64) {
        self.segments.set(self.segments.get().saturating_add(1));
        self.bytes.set(self.bytes.get().saturating_add(bytes));
        self.position_ms
            .set(self.position_ms.get().max(meta.start_ms.get()));
        self.saved
            .borrow_mut()
            .add(meta.start_ms.get(), meta.end_ms().get());
    }
}

/// What of a broadcast is on disk, as spans in order that never touch.
#[derive(Default)]
pub struct Saved(Vec<SavedSpan>);

impl Saved {
    /// How far apart two spans may be and still count as one. The live and the
    /// archive playlist may disagree this much about the same instant.
    const TOLERANCE_MS: u64 = 1_000;

    /// Adds one stretch, joining the spans it reaches.
    pub fn add(&mut self, start_ms: u64, end_ms: u64) {
        if end_ms <= start_ms {
            return;
        }
        let first = self
            .0
            .partition_point(|span| span.end_ms.saturating_add(Self::TOLERANCE_MS) < start_ms);
        let last = self
            .0
            .partition_point(|span| span.start_ms <= end_ms.saturating_add(Self::TOLERANCE_MS));
        let joined =
            self.0[first..last]
                .iter()
                .fold(SavedSpan { start_ms, end_ms }, |joined, span| SavedSpan {
                    start_ms: joined.start_ms.min(span.start_ms),
                    end_ms: joined.end_ms.max(span.end_ms),
                });
        self.0.splice(first..last, [joined]);
    }

    /// Takes one stretch out, for media that turned out not to be usable.
    pub fn remove(&mut self, start_ms: u64, end_ms: u64) {
        self.0 = self
            .0
            .iter()
            .flat_map(|span| {
                let before = SavedSpan {
                    end_ms: span.end_ms.min(start_ms),
                    ..*span
                };
                let after = SavedSpan {
                    start_ms: span.start_ms.max(end_ms),
                    ..*span
                };
                [before, after]
            })
            .filter(|span| span.start_ms < span.end_ms)
            .collect();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spans(saved: &Saved) -> Vec<(u64, u64)> {
        saved
            .0
            .iter()
            .map(|span| (span.start_ms, span.end_ms))
            .collect()
    }

    #[test]
    fn spans_join_where_they_meet_and_stay_apart_over_a_gap() {
        let mut saved = Saved::default();
        saved.add(60_000, 62_000);
        saved.add(62_000, 64_000);
        saved.add(90_000, 92_000);
        saved.add(0, 10_000);
        assert_eq!(
            spans(&saved),
            [(0, 10_000), (60_000, 64_000), (90_000, 92_000)]
        );
        saved.add(10_000, 60_500);
        assert_eq!(spans(&saved), [(0, 64_000), (90_000, 92_000)]);
        saved.add(20_000, 30_000);
        assert_eq!(spans(&saved), [(0, 64_000), (90_000, 92_000)], "a replay");
        saved.add(64_400, 89_300);
        assert_eq!(spans(&saved), [(0, 92_000)], "clocks a little apart");
    }

    #[test]
    fn a_removed_stretch_leaves_a_gap() {
        let mut saved = Saved::default();
        saved.add(0, 100_000);
        saved.remove(40_000, 60_000);
        assert_eq!(spans(&saved), [(0, 40_000), (60_000, 100_000)]);
        saved.remove(50_000, 200_000);
        assert_eq!(spans(&saved), [(0, 40_000)]);
    }
}
