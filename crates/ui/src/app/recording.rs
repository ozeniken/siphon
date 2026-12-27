//! How much of a broadcast a recording holds, and where the gaps are.

use siphon_shared::riffle::PipelineView;
use siphon_shared::riffle::SavedSpan;

use crate::format::format_duration_ms;

/// How far a recording may trail the stream before it counts as behind.
const BEHIND_MS: u64 = 60_000;

/// What is saved of a broadcast, against how long it has run.
#[derive(Clone, Default, PartialEq, Eq)]
pub(super) struct Coverage {
    saved: Vec<SavedSpan>,
    /// Where the broadcast is now, or where it ended.
    length_ms: u64,
}

/// One saved stretch as the timeline draws it, in CSS lengths.
#[derive(Clone, PartialEq, Eq, Hash)]
pub(super) struct SavedPiece {
    pub(super) left: String,
    pub(super) width: String,
}

impl Coverage {
    pub(super) fn of(pipeline: &PipelineView) -> Self {
        let saved = pipeline
            .disk
            .as_ref()
            .map_or_else(Vec::new, |disk| disk.saved.clone());
        let end = saved.last().map_or(0, |span| span.end_ms);
        Self {
            saved,
            length_ms: pipeline.live_edge_ms.unwrap_or(0).max(end),
        }
    }

    fn saved_ms(&self) -> u64 {
        self.saved
            .iter()
            .map(|span| span.end_ms - span.start_ms)
            .sum()
    }

    fn missing_ms(&self) -> u64 {
        self.gap_lengths().sum()
    }

    /// The stretches before and between what is saved. What the stream sent in
    /// the last seconds is on its way, not missing.
    fn gap_lengths(&self) -> impl Iterator<Item = u64> {
        let ends = std::iter::once(0).chain(self.saved.iter().map(|span| span.end_ms));
        ends.zip(&self.saved)
            .map(|(end, span)| span.start_ms.saturating_sub(end))
            .filter(|&gap| gap > 0)
    }

    #[allow(clippy::cast_precision_loss)]
    fn share(&self, ms: u64) -> f64 {
        ms as f64 * 100.0 / self.length_ms.max(1) as f64
    }

    pub(super) fn pieces(&self) -> Vec<SavedPiece> {
        self.saved
            .iter()
            .map(|span| SavedPiece {
                left: format!("{:.2}%", self.share(span.start_ms)),
                width: format!("{:.2}%", self.share(span.end_ms - span.start_ms)),
            })
            .collect()
    }

    /// The saved share. It says 100% only when nothing is missing.
    fn percent(&self) -> String {
        let share = self.share(self.saved_ms());
        let most = if self.missing_ms() > 0 { 99.0 } else { 100.0 };
        format!("{:.0}%", share.min(most))
    }

    /// Where the recording is: the end of the newest part on disk.
    fn recorded_to_ms(&self) -> u64 {
        self.saved.last().map_or(0, |span| span.end_ms)
    }

    pub(super) fn recording_at(&self) -> String {
        format!("Recording at {}", format_duration_ms(self.recorded_to_ms()))
    }

    pub(super) fn stream_at(&self) -> String {
        format!("Stream at {}", format_duration_ms(self.length_ms))
    }

    pub(super) fn saved_text(&self) -> String {
        format!(
            "{} saved ({})",
            format_duration_ms(self.saved_ms()),
            self.percent()
        )
    }

    fn behind_ms(&self) -> u64 {
        self.length_ms - self.recorded_to_ms()
    }

    /// Whether the recording lacks something, more than the seconds a healthy
    /// one trails the stream by.
    pub(super) fn is_incomplete(&self) -> bool {
        self.missing_ms() > 0 || self.behind_ms() > BEHIND_MS
    }

    pub(super) fn gaps(&self) -> String {
        let mut parts = Vec::new();
        let count = self.gap_lengths().count();
        if count > 0 {
            parts.push(format!(
                "{count} gap{}, {} missing",
                if count == 1 { "" } else { "s" },
                format_duration_ms(self.missing_ms())
            ));
        }
        if self.behind_ms() > BEHIND_MS {
            parts.push(format!("{} behind", format_duration_ms(self.behind_ms())));
        }
        if parts.is_empty() {
            "No gaps".to_owned()
        } else {
            parts.join(" · ")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn coverage(saved: &[(u64, u64)], length_ms: u64) -> Coverage {
        Coverage {
            saved: saved
                .iter()
                .map(|&(start_ms, end_ms)| SavedSpan { start_ms, end_ms })
                .collect(),
            length_ms,
        }
    }

    #[test]
    fn gaps_are_what_lies_before_and_between_the_saved_parts() {
        let joined_late = coverage(
            &[(0, 60_000), (120_000, 180_000), (200_000, 240_000)],
            240_000,
        );
        assert_eq!(joined_late.gaps(), "2 gaps, 01:20 missing");
        assert_eq!(joined_late.percent(), "67%");
        assert_eq!(joined_late.saved_text(), "02:40 saved (67%)");
        assert_eq!(joined_late.pieces()[1].left, "50.00%");
        assert_eq!(
            coverage(&[(30_000, 60_000)], 60_000).gaps(),
            "1 gap, 00:30 missing"
        );
    }

    #[test]
    fn a_small_gap_never_reads_as_everything() {
        let nearly = coverage(&[(0, 9_990_000), (9_995_000, 10_000_000)], 10_000_000);
        assert_eq!(nearly.percent(), "99%");
        let whole = coverage(&[(0, 9_998_000)], 10_000_000);
        assert_eq!(
            (whole.percent().as_str(), whole.gaps().as_str()),
            ("100%", "No gaps")
        );
        assert_eq!(coverage(&[], 0).percent(), "0%");
    }

    #[test]
    fn a_recording_that_stopped_is_behind_the_stream() {
        let stopped = coverage(&[(0, 1_860_000)], 7_320_000);
        assert_eq!(stopped.recording_at(), "Recording at 31:00");
        assert_eq!(stopped.stream_at(), "Stream at 2:02:00");
        assert_eq!(stopped.gaps(), "1:31:00 behind");
        assert!(stopped.is_incomplete());
        assert!(!coverage(&[(0, 994_000)], 1_000_000).is_incomplete());
    }
}
