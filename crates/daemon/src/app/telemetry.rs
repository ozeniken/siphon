//! The counters that windows show, sent while one is connected.

use std::time::Instant;

use siphon_shared::riffle::PipelineView;
use siphon_shared::riffle::Update;

use super::App;

/// What goes to the windows on a clock.
pub(super) struct Telemetry {
    /// When the next counter flush is due, while a UI is connected.
    pub(super) at: Instant,
    /// The pipeline views as last published, so that one that did not change is
    /// not published again every tick.
    pipelines: Vec<PipelineView>,
}

impl Telemetry {
    pub(super) fn new() -> Self {
        Self {
            at: Instant::now() + crate::constants::TELEMETRY_INTERVAL,
            pipelines: Vec::new(),
        }
    }
}

impl App {
    /// Publishes telemetry, so a UI showing live counters updates without polling.
    pub(crate) fn publish_telemetry(&mut self) {
        self.telemetry.at = Instant::now() + crate::constants::TELEMETRY_INTERVAL;
        let views = self.registry.views();
        for view in &views {
            if !self.telemetry.pipelines.contains(view) {
                self.bus.publish(Update::PipelineUpsert(view.clone()));
            }
        }
        for old in &self.telemetry.pipelines {
            if !views.iter().any(|view| view.key == old.key) {
                self.bus.publish(Update::PipelineRemove(old.key.clone()));
            }
        }
        self.telemetry.pipelines = views;
    }
}
