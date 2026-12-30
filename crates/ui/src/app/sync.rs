//! Audio sync groups: streams of one color play the audio they share at the
//! same moment. A group listens and lines itself up once two of its streams
//! play, and again after anything that moved one of them.

use std::time::Duration;
use std::time::Instant;

use siphon_shared::riffle::ChannelView;
use zgui::prelude::*;
use zgui::reactive::LocalStorage;
use zgui::reactive::RwSignal;

use super::channels::display_name_for;
use super::wall::Wall;
use crate::decode::CAPTURE_RATE;
use crate::decode::align;

/// The name and the color of each group.
pub(super) const SYNC_COLORS: [(&str, &str); 4] = [
    ("Red", "oklch(0.640 0.240 25)"),
    ("Blue", "oklch(0.640 0.190 255)"),
    ("Green", "oklch(0.740 0.210 148)"),
    ("Yellow", "oklch(0.860 0.175 92)"),
];

/// How long a group rests after a change before it listens: a stream that was
/// just opened or sought plays unevenly at first.
const SETTLE: Duration = Duration::from_millis(1500);

/// How long after a pass that found nothing the next one starts. It doubles
/// with each one, up to the second.
const FIRST_RETRY: Duration = Duration::from_secs(5);
const LAST_RETRY: Duration = Duration::from_secs(60);

/// How long a pass records, and a little more for the last buffer to come in.
const LISTEN: Duration = Duration::from_millis((align::CAPTURE_SECS * 1000.0) as u64 + 250);

#[derive(Clone, Debug, Default)]
enum Phase {
    /// Listens once `due` has passed and its streams play.
    #[default]
    Idle,
    Waiting {
        due: Instant,
        failure: Option<String>,
    },
    /// Records what each of `streams` plays, until `ends`.
    Listening {
        pass: u64,
        streams: Vec<u64>,
        ends: Instant,
    },
    Synced,
}

/// The streams of one color. Its color is its place in [`SYNC_COLORS`].
#[derive(Clone, Debug, Default)]
pub(super) struct SyncGroup {
    members: Vec<u64>,
    phase: Phase,
    /// The passes that failed since something last changed.
    failures: u32,
}

/// What a group's menu says about it.
#[derive(Clone, PartialEq, Eq, Debug)]
pub(super) enum SyncStatus {
    /// Only one stream is in it.
    Alone,
    Syncing,
    Synced,
    Failed(String),
}

impl SyncGroup {
    pub(super) fn members(&self) -> &[u64] {
        &self.members
    }

    pub(super) fn status(&self) -> SyncStatus {
        match &self.phase {
            _ if self.members.len() < 2 => SyncStatus::Alone,
            Phase::Synced => SyncStatus::Synced,
            Phase::Waiting {
                failure: Some(failure),
                ..
            } => SyncStatus::Failed(failure.clone()),
            Phase::Idle | Phase::Waiting { .. } | Phase::Listening { .. } => SyncStatus::Syncing,
        }
    }

    /// Whether a tick has something to do for it.
    fn is_due(&self, now: Instant) -> bool {
        match &self.phase {
            Phase::Waiting { due: at, .. } => self.members.len() > 1 && *at <= now,
            Phase::Listening { ends: at, .. } => *at <= now,
            Phase::Idle | Phase::Synced => false,
        }
    }

    /// Forgets what was measured. Returns whether its status may have changed.
    fn restart(&mut self, now: Instant) -> bool {
        let quiet = matches!(self.phase, Phase::Waiting { failure: None, .. });
        self.phase = Phase::Waiting {
            due: now + SETTLE,
            failure: None,
        };
        self.failures = 0;
        !quiet
    }

    fn fail(&mut self, now: Instant, reason: String) {
        self.phase = Phase::Waiting {
            due: now + retry_after(self.failures),
            failure: Some(reason),
        };
        self.failures += 1;
    }
}

/// How long to wait after a pass that followed `failures` others that failed.
fn retry_after(failures: u32) -> Duration {
    FIRST_RETRY
        .saturating_mul(2_u32.saturating_pow(failures))
        .min(LAST_RETRY)
}

/// Whether a stream is in a group with others to keep it together with.
pub(super) fn in_sync_group(groups: &[SyncGroup], id: u64) -> bool {
    groups
        .iter()
        .any(|group| group.members.len() > 1 && group.members.contains(&id))
}

/// The group a stream is in.
pub(super) fn sync_color_of(groups: &[SyncGroup], id: u64) -> Option<usize> {
    groups.iter().position(|group| group.members.contains(&id))
}

/// Moves a stream to the group of a color, or out of every group. Both groups
/// it touches measure again. Returns whether anything changed.
fn move_to(groups: &mut [SyncGroup], id: u64, color: Option<usize>, now: Instant) -> bool {
    let from = sync_color_of(groups, id);
    if from == color {
        return false;
    }
    if let Some(group) = from.and_then(|from| groups.get_mut(from)) {
        group.members.retain(|member| *member != id);
        // The others still play together, unless a pass has to start over.
        if !matches!(group.phase, Phase::Synced) || group.members.len() < 2 {
            group.restart(now);
        }
    }
    if let Some(group) = color.and_then(|color| groups.get_mut(color)) {
        group.members.push(id);
        group.restart(now);
    }
    true
}

/// How long to hold each stream back so that all play what the latest one
/// plays, or the streams that share no audio with the first.
fn delays(captures: &[(u64, Vec<f32>)]) -> Result<Vec<(u64, Duration)>, Vec<u64>> {
    let Some(((first, reference), others)) = captures.split_first() else {
        return Ok(Vec::new());
    };
    let samples: Vec<&[f32]> = others
        .iter()
        .map(|(_, samples)| samples.as_slice())
        .collect();
    let mut lags = vec![(*first, 0_i64)];
    let mut strangers = Vec::new();
    for ((id, _), found) in others
        .iter()
        .zip(align::find_lags(reference, &samples, CAPTURE_RATE))
    {
        match found {
            Some((lag, _)) => lags.push((*id, lag)),
            None => strangers.push(*id),
        }
    }
    if !strangers.is_empty() {
        return Err(strangers);
    }
    let latest = lags.iter().map(|(_, lag)| *lag).max().unwrap_or(0);
    Ok(lags
        .into_iter()
        .map(|(id, lag)| {
            let behind = (latest - lag) as f64 / f64::from(CAPTURE_RATE);
            (id, Duration::from_secs_f64(behind))
        })
        .collect())
}

impl Wall {
    /// Puts a stream in the group of a color, or in none.
    pub(super) fn set_sync_color(&self, id: u64, color: Option<usize>) {
        self.groups
            .maybe_update(|groups| move_to(groups, id, color, Instant::now()));
    }

    /// Makes a stream's group measure again: its playback moved, or its player
    /// came or went.
    pub(super) fn invalidate_member(&self, id: u64) {
        self.groups.maybe_update(|groups| {
            sync_color_of(groups, id)
                .and_then(|color| groups.get_mut(color))
                .is_some_and(|group| group.restart(Instant::now()))
        });
    }

    /// Starts the passes that are due and ends the ones that heard enough.
    /// `steady` says whether a stream plays and stays in its place, and is
    /// `None` for one without a player.
    pub(super) fn run_sync(
        &self,
        channels: &[RwSignal<ChannelView, LocalStorage>],
        steady: impl Fn(u64) -> Option<bool>,
    ) {
        let now = Instant::now();
        for color in 0..SYNC_COLORS.len() {
            let Some(group) = self.groups.with_untracked(|groups| {
                groups.get(color).filter(|group| group.is_due(now)).cloned()
            }) else {
                continue;
            };
            let mut next = group.clone();
            if let Phase::Listening { pass, streams, .. } = &group.phase {
                match self.measure(*pass, streams, channels) {
                    Ok(delays) => {
                        tracing::debug!(target: "media", color, ?delays, "sync group lined up");
                        let taps = self.taps.borrow();
                        for (member, delay) in delays {
                            if let Some(tap) = taps.get(&member) {
                                tap.delay_by(delay);
                            }
                        }
                        next.phase = Phase::Synced;
                    }
                    Err(reason) => {
                        tracing::debug!(target: "media", color, reason, "sync group failed");
                        next.fail(now, reason);
                    }
                }
            } else {
                let players: Vec<(u64, bool)> = group
                    .members
                    .iter()
                    .filter_map(|member| Some((*member, steady(*member)?)))
                    .collect();
                if players.len() < 2 || players.iter().any(|(_, steady)| !steady) {
                    continue;
                }
                let streams: Vec<u64> = players.into_iter().map(|(member, _)| member).collect();
                next.phase = Phase::Listening {
                    pass: self.listen(&streams, now),
                    streams,
                    ends: now + LISTEN,
                };
            }
            self.groups.update(|groups| {
                if let Some(group) = groups.get_mut(color) {
                    *group = next;
                }
            });
        }
    }

    /// Starts recording what `streams` play. Returns the number of the pass.
    fn listen(&self, streams: &[u64], now: Instant) -> u64 {
        let pass = self.listen_seq.get() + 1;
        self.listen_seq.set(pass);
        let samples = (f64::from(CAPTURE_RATE) * align::CAPTURE_SECS).ceil() as usize;
        let taps = self.taps.borrow();
        for tap in streams.iter().filter_map(|stream| taps.get(stream)) {
            tap.clear_delay();
            tap.begin_capture(pass, samples, now);
        }
        pass
    }

    /// Compares what a pass recorded: how long to hold each stream back, or a
    /// sentence about why it can't tell.
    fn measure(
        &self,
        pass: u64,
        streams: &[u64],
        channels: &[RwSignal<ChannelView, LocalStorage>],
    ) -> Result<Vec<(u64, Duration)>, String> {
        let needed = (f64::from(CAPTURE_RATE) * align::CAPTURE_SECS * 0.7) as usize;
        let names = |ids: &[u64]| {
            ids.iter()
                .map(|id| display_name_for(channels, *id))
                .collect::<Vec<_>>()
                .join(", ")
        };
        let mut captures = Vec::new();
        let mut broken = Vec::new();
        {
            let taps = self.taps.borrow();
            for stream in streams {
                match taps.get(stream).and_then(|tap| tap.take_capture(pass)) {
                    Some(audio) if audio.len() >= needed => captures.push((*stream, audio)),
                    _ => broken.push(*stream),
                }
            }
        }
        if !broken.is_empty() {
            return Err(format!("The audio of {} had a gap.", names(&broken)));
        }
        delays(&captures).map_err(|strangers| {
            format!(
                "{} and {} don't share audio, or are more than {} seconds apart.",
                names(&streams[..1]),
                names(&strangers),
                align::MAX_LAG_SECS
            )
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn groups() -> [SyncGroup; SYNC_COLORS.len()] {
        Default::default()
    }

    #[test]
    fn a_stream_is_in_one_group_at_most() {
        let now = Instant::now();
        let mut groups = groups();
        assert!(move_to(&mut groups, 1, Some(0), now));
        assert!(!move_to(&mut groups, 1, Some(0), now));
        assert!(move_to(&mut groups, 1, Some(2), now));
        assert_eq!(groups[0].members, Vec::<u64>::new());
        assert_eq!(sync_color_of(&groups, 1), Some(2));
        assert!(move_to(&mut groups, 1, None, now));
        assert_eq!(sync_color_of(&groups, 1), None);
    }

    #[test]
    fn a_group_listens_by_itself_once_it_has_two_streams() {
        let now = Instant::now();
        let mut groups = groups();
        move_to(&mut groups, 1, Some(0), now);
        assert_eq!(groups[0].status(), SyncStatus::Alone);
        assert!(!groups[0].is_due(now + SETTLE));
        move_to(&mut groups, 2, Some(0), now);
        assert_eq!(groups[0].status(), SyncStatus::Syncing);
        assert!(!groups[0].is_due(now));
        assert!(groups[0].is_due(now + SETTLE));
    }

    #[test]
    fn a_stream_that_leaves_does_not_disturb_the_others() {
        let now = Instant::now();
        let mut groups = groups();
        for id in 1..=3 {
            move_to(&mut groups, id, Some(0), now);
        }
        groups[0].phase = Phase::Synced;
        move_to(&mut groups, 3, Some(1), now);
        assert_eq!(groups[0].status(), SyncStatus::Synced);
        move_to(&mut groups, 2, None, now);
        assert_eq!(groups[0].status(), SyncStatus::Alone);
        move_to(&mut groups, 2, Some(0), now);
        assert_eq!(groups[0].status(), SyncStatus::Syncing);
    }

    #[test]
    fn failed_passes_are_tried_again_further_and_further_apart() {
        let now = Instant::now();
        let mut group = SyncGroup {
            members: vec![1, 2],
            ..SyncGroup::default()
        };
        group.fail(now, "No.".to_owned());
        assert_eq!(group.status(), SyncStatus::Failed("No.".to_owned()));
        assert!(group.is_due(now + FIRST_RETRY));
        group.fail(now, "No.".to_owned());
        assert!(!group.is_due(now + FIRST_RETRY));
        assert_eq!(retry_after(40), LAST_RETRY);
        assert!(group.restart(now));
        assert!(!group.restart(now));
        assert!(group.is_due(now + SETTLE));
    }

    #[test]
    fn the_early_stream_waits_for_the_late_one() {
        // Noise, the second stream hearing it a quarter of a second later.
        let shift = CAPTURE_RATE as usize / 4;
        let length = (f64::from(CAPTURE_RATE) * align::CAPTURE_SECS) as usize;
        let mut state = 1_u32;
        let noise: Vec<f32> = (0..length + shift)
            .map(|_| {
                state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                (state >> 16) as f32 / 32_768.0 - 1.0
            })
            .collect();
        let early = (1, noise[shift..].to_vec());
        let late = (2, noise[..length].to_vec());
        for captures in [[early.clone(), late.clone()], [late, early]] {
            let found = delays(&captures).expect("the same audio");
            for (id, delay) in found {
                let expected = if id == 1 { 0.25 } else { 0.0 };
                assert!((delay.as_secs_f64() - expected).abs() < 0.001, "{id}");
            }
        }
    }
}
