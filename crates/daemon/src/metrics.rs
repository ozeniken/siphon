//! Scalar telemetry. Nothing here holds a `Segment`, a `Reader` or a spool:
//! cloning those would pin arena slots, so only counters and scalars survive.

use std::cell::Cell;
use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use siphon_shared::riffle::DiskView;
use siphon_shared::riffle::PipelineView;
use siphon_shared::riffle::StreamKey;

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
    variant: RefCell<Option<String>>,
}

impl StreamMetrics {
    #[must_use]
    pub fn new(variant: Option<String>) -> Rc<Self> {
        Rc::new(Self {
            segment_tail: Cell::new(0),
            last_error: RefCell::new(None),
            variant: RefCell::new(variant),
        })
    }

    #[must_use]
    pub fn variant(&self) -> Option<String> {
        self.variant.borrow().clone()
    }

    pub fn set_variant(&self, variant: Option<String>) {
        *self.variant.borrow_mut() = variant;
    }

    pub fn set_error(&self, error: Option<String>) {
        *self.last_error.borrow_mut() = error;
    }
}

/// Live counters from one recording task. The disk owns the values; the
/// registry only reads them.
pub struct DiskMetrics {
    pub active: Cell<bool>,
    pub segments: Cell<u64>,
    pub bytes: Cell<u64>,
    pub position_ms: Cell<u64>,
    pub last_error: RefCell<Option<String>>,
}

impl DiskMetrics {
    #[must_use]
    pub const fn new() -> Self {
        Self {
            active: Cell::new(false),
            segments: Cell::new(0),
            bytes: Cell::new(0),
            position_ms: Cell::new(0),
            last_error: RefCell::new(None),
        }
    }
}

impl Default for DiskMetrics {
    fn default() -> Self {
        Self::new()
    }
}

impl From<&DiskMetrics> for DiskView {
    fn from(metrics: &DiskMetrics) -> Self {
        Self {
            active: metrics.active.get(),
            bytes: metrics.bytes.get(),
            position_ms: metrics.position_ms.get(),
            last_error: metrics.last_error.borrow().clone(),
        }
    }
}

impl DiskMetrics {
    pub fn note_written(&self, position_ms: u64, bytes: u64) {
        self.segments.set(self.segments.get().saturating_add(1));
        self.bytes.set(self.bytes.get().saturating_add(bytes));
        self.position_ms
            .set(self.position_ms.get().max(position_ms));
    }
}
