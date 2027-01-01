//! What the controls on a stream say: whether it plays, where it is, and how far
//! behind live.

use crate::format::clock;
use crate::format::format_duration_ms;
use crate::format::now_ms;

/// How far behind the live edge still reads as live. Twitch lists segments in
/// steps of two seconds, so a stream that was just opened is a few behind.
const LIVE_WITHIN_MS: u64 = 12_000;

/// The same for a stream that was sought back, so one press of the left arrow
/// shows that it is behind.
const CAUGHT_UP_WITHIN_MS: u64 = 4_000;

/// What one stream's controls show. Its times are in milliseconds, rounded so
/// that a playing stream changes them twice a second; [`Readout`] has the exact
/// ones.
#[derive(Clone, Default, PartialEq)]
pub(in crate::app) struct Playback {
    /// Whether it has shown a picture yet, or is heard where there is none.
    pub(in crate::app) playing: bool,
    /// Whether it plays without a picture.
    pub(super) sound_only: bool,
    edge_ms: Option<u64>,
    /// How far behind live it is.
    pub(super) lag_ms: Option<u64>,
    pub(in crate::app) failure: Option<String>,
    sought_back: bool,
    /// Where the recording that plays starts; `None` for a live stream.
    pub(super) recorded_from_ms: Option<u64>,
}

impl Playback {
    pub(in crate::app) fn new(
        playing: bool,
        position_ms: Option<u64>,
        edge_ms: Option<u64>,
        lag_ms: Option<u64>,
        failure: Option<String>,
    ) -> Self {
        let round = |ms: u64| ms / 500 * 500;
        Self {
            playing,
            sound_only: false,
            edge_ms: edge_ms.max(position_ms).map(round),
            lag_ms: lag_ms.map(round),
            failure,
            sought_back: false,
            recorded_from_ms: None,
        }
    }

    pub(in crate::app) const fn recorded_from(mut self, start_ms: Option<u64>) -> Self {
        self.recorded_from_ms = start_ms;
        self
    }

    pub(in crate::app) const fn sound_only(mut self, sound_only: bool) -> Self {
        self.sound_only = sound_only;
        self
    }

    pub(in crate::app) const fn has_picture(&self) -> bool {
        self.playing && !self.sound_only
    }

    /// The part of the broadcast that the seek bar covers: all of it so far, or
    /// what a recording has.
    pub(super) fn bar_ms(&self) -> Option<(u64, u64)> {
        Some((self.recorded_from_ms.unwrap_or(0), self.edge_ms?))
    }

    /// Notes whether its last seek went behind the live edge.
    pub(in crate::app) const fn sought_back(mut self, sought_back: bool) -> Self {
        self.sought_back = sought_back;
        self
    }

    /// How far behind the live edge it is, or `None` where that reads as live.
    pub(in crate::app) fn behind_ms(&self) -> Option<u64> {
        let behind = self.lag_ms?;
        let live_within = if self.sought_back {
            CAUGHT_UP_WITHIN_MS
        } else {
            LIVE_WITHIN_MS
        };
        (behind > live_within).then_some(behind)
    }
}

/// How many seconds away being live again has to be for the time of day to say it.
const WORTH_A_CLOCK: f64 = 60.0;

/// The numbers in a stream's controls that change with every frame. They are apart
/// from [`Playback`] so that such a change only touches what shows them.
#[derive(Clone, Copy, Default, PartialEq)]
pub(in crate::app) struct Readout {
    /// How far behind live it is, to a hundredth of a second.
    pub(super) lag_ms: Option<u64>,
    speed: f32,
    pub(in crate::app) position_ms: Option<u64>,
    pub(in crate::app) edge_ms: Option<u64>,
    /// When it is live again if it catches up, in whole minutes since the Unix
    /// epoch, and the seconds until then. `None` when that is soon.
    caught_up: Option<(i64, u64)>,
}

impl Readout {
    pub(in crate::app) fn new(
        lag_ms: Option<u64>,
        speed: f32,
        position_ms: Option<u64>,
        edge_ms: Option<u64>,
        seconds_to_live: Option<f64>,
    ) -> Self {
        let caught_up = seconds_to_live
            .filter(|seconds| *seconds >= WORTH_A_CLOCK)
            .map(|seconds| {
                let at_ms = now_ms() + (seconds * 1000.0) as i64;
                ((at_ms + 30_000).div_euclid(60_000), seconds as u64)
            });
        Self {
            caught_up,
            lag_ms: lag_ms.map(|ms| ms / 10 * 10),
            speed: (speed * 100.0).round() / 100.0,
            position_ms,
            edge_ms,
        }
    }

    /// The catch-up button: how fast it plays while it does, and the time of day at
    /// which it is live again.
    pub(super) fn catch_up_label(&self, catching_up: bool) -> String {
        let speed = if catching_up {
            format!(" {:.2}×", self.speed)
        } else {
            String::new()
        };
        let time = self.caught_up.map_or_else(String::new, |(minute, _)| {
            format!(" ({})", clock(minute * 60_000))
        });
        format!("Catch up{speed}{time}")
    }

    /// What the button says when the pointer rests on it.
    pub(super) fn catch_up_hint(&self) -> String {
        self.caught_up.map_or_else(
            || "Play faster to stay at the live edge".to_owned(),
            |(_, seconds)| format!("Live again in {}", format_duration_ms(seconds * 1000)),
        )
    }

    /// Where a stream is on its seek bar, which runs from `start_ms` to the live
    /// edge or to the end of a recording.
    pub(super) fn fraction(&self, start_ms: u64) -> f64 {
        match (self.position_ms, self.edge_ms) {
            (Some(position), Some(edge)) if edge > start_ms => {
                (position.saturating_sub(start_ms) as f64 / (edge - start_ms) as f64).min(1.0)
            }
            _ => 1.0,
        }
    }

    /// How far into a recording from `start_ms` it is, and how long that is.
    pub(super) fn time_label(&self, start_ms: u64) -> String {
        let since =
            |ms: Option<u64>| format_duration_ms(ms.unwrap_or(start_ms).saturating_sub(start_ms));
        format!("{} / {}", since(self.position_ms), since(self.edge_ms))
    }
}

/// A delay behind live as the controls show it: `-4.27s`, then `-02:36`.
pub(super) fn lag_label(lag_ms: u64) -> String {
    if lag_ms < 60_000 {
        format!("-{}.{:02}s", lag_ms / 1000, lag_ms % 1000 / 10)
    } else {
        format!("-{}", format_duration_ms(lag_ms))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(position_ms: u64, edge_ms: u64) -> Playback {
        let lag_ms = edge_ms.saturating_sub(position_ms);
        Playback::new(true, Some(position_ms), Some(edge_ms), Some(lag_ms), None)
    }

    #[test]
    fn a_stream_a_few_seconds_behind_is_live() {
        assert_eq!(at(595_000, 600_000).behind_ms(), None);
        assert_eq!(at(540_000, 600_000).behind_ms(), Some(60_000));
        assert_eq!(at(601_000, 600_000).behind_ms(), None, "ahead of the list");
        assert_eq!(Playback::default().behind_ms(), None);
        let sought = at(590_000, 600_000).sought_back(true);
        assert_eq!(sought.behind_ms(), Some(10_000), "but not once sought back");
    }

    #[test]
    fn the_delay_shows_hundredths_under_a_minute() {
        assert_eq!(lag_label(600), "-0.60s");
        assert_eq!(lag_label(12_340), "-12.34s");
        assert_eq!(lag_label(156_000), "-02:36");
    }

    #[test]
    fn the_seek_bar_ends_at_the_live_edge() {
        let fraction = |position_ms, edge_ms| {
            Readout::new(None, 1.0, Some(position_ms), Some(edge_ms), None).fraction(0)
        };
        assert!((fraction(150_000, 600_000) - 0.25).abs() < 1e-9);
        assert!((fraction(601_000, 600_000) - 1.0).abs() < 1e-9);
        assert!((fraction(0, 0) - 1.0).abs() < 1e-9);
    }

    #[test]
    fn the_catch_up_button_says_when_it_is_live_again() {
        let near = Readout::new(Some(5_000), 1.36, None, None, Some(20.0));
        assert_eq!(near.catch_up_label(true), "Catch up 1.36×");
        assert_eq!(near.catch_up_label(false), "Catch up");
        let far = Readout::new(Some(3_000_000), 3.2, None, None, Some(1_363.0));
        assert!(far.catch_up_label(false).starts_with("Catch up ("));
        assert_eq!(far.catch_up_hint(), "Live again in 22:43");
    }

    #[test]
    fn a_recording_is_timed_from_where_it_starts() {
        let start_ms = 3_600_000;
        let at = Readout::new(None, 1.0, Some(3_690_000), Some(3_960_000), None);
        assert!((at.fraction(start_ms) - 0.25).abs() < 1e-9);
        assert_eq!(at.time_label(start_ms), "01:30 / 06:00");
        let opening = Readout::new(None, 1.0, None, Some(3_960_000), None);
        assert_eq!(opening.time_label(start_ms), "00:00 / 06:00");
    }
}
