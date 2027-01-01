//! Audio sync groups: streams of one color play the audio they share at the
//! same moment. A group listens all the time while two of its streams play, and
//! corrects what it finds. Streams that are lined up also catch up as one.

use std::cell::Cell;
use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;
use std::time::Instant;

use siphon_shared::few::FewMap;
use siphon_shared::riffle::ChannelView;
use zgui::prelude::*;
use zgui::reactive::LocalStorage;
use zgui::reactive::RwSignal;

use super::channels::display_name_for;
use super::wall::Wall;
use crate::decode::AudioTap;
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

/// How long after a pass that failed the next one starts.
const RETRY: Duration = Duration::from_secs(5);

/// How much longer than its recording a pass takes, for the last buffer.
const LAST_BUFFER: Duration = Duration::from_millis(250);

/// Streams closer together than this are left as they are.
const CLOSE_ENOUGH: Duration = Duration::from_millis(10);

/// A group that was lined up, and saw no gap since, is not expected to be this
/// far off. Two passes have to agree on it.
const UNLIKELY: Duration = Duration::from_millis(150);

/// How far apart two passes that agree can be.
const AGREES: Duration = Duration::from_millis(20);

/// How many passes in a row may hear nothing in common before the group counts as
/// out of sync: of one where nothing moved, and of one that had a gap. A quiet
/// scene or an ad on one of the streams takes this long.
const MISSES_AT_REST: u32 = 12;
const MISSES_AFTER_GAP: u32 = 3;

#[derive(Clone, Debug, Default)]
enum Phase {
    /// Nothing to listen to yet.
    #[default]
    Idle,
    /// Listens once `due` has passed and its streams play.
    Waiting { due: Instant },
    /// Records what each of `streams` plays, until `ends`.
    Listening {
        pass: u64,
        streams: Vec<u64>,
        seconds: f64,
        ends: Instant,
    },
}

/// How long to hold each stream back.
type Delays = Vec<(u64, Duration)>;

/// The streams of one color. Its color is its place in [`SYNC_COLORS`].
#[derive(Clone, Debug, Default)]
pub(super) struct SyncGroup {
    members: Vec<u64>,
    /// The ones that a pass lined up and that were not moved since. They share
    /// one speed.
    aligned: Vec<u64>,
    /// Whether nothing is known to have moved since the last good pass.
    at_rest: bool,
    phase: Phase,
    /// The passes in a row that did not hear every stream.
    misses: u32,
    failure: Option<String>,
    /// The unlikely result of the last pass.
    doubted: Option<Delays>,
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

/// What a pass heard.
#[derive(Debug, Default)]
struct Heard {
    delays: Delays,
    /// Why it did not hear every stream.
    failure: Option<String>,
}

impl SyncGroup {
    pub(super) fn members(&self) -> &[u64] {
        &self.members
    }

    /// The streams that share one speed.
    pub(super) fn aligned(&self) -> &[u64] {
        &self.aligned
    }

    /// Whether its streams have to play at about normal speed for the next pass: one
    /// of them had a gap.
    pub(super) const fn needs_pass(&self) -> bool {
        !self.at_rest && self.failure.is_none()
    }

    pub(super) fn status(&self) -> SyncStatus {
        if self.members.len() < 2 {
            return SyncStatus::Alone;
        }
        match &self.failure {
            Some(failure) => SyncStatus::Failed(failure.clone()),
            None if self.at_rest => SyncStatus::Synced,
            None => SyncStatus::Syncing,
        }
    }

    /// Whether a tick has something to do for it.
    fn is_due(&self, now: Instant) -> bool {
        match &self.phase {
            Phase::Waiting { due: at } => self.members.len() > 1 && *at <= now,
            Phase::Listening { ends: at, .. } => *at <= now,
            Phase::Idle => false,
        }
    }

    /// Listens again a moment from now: a stream had a gap. Returns whether what
    /// the menu shows may have changed.
    fn recheck(&mut self, now: Instant) -> bool {
        let shows = std::mem::take(&mut self.at_rest) || self.failure.take().is_some();
        self.phase = Phase::Waiting { due: now + SETTLE };
        self.misses = 0;
        self.doubted = None;
        shows
    }

    /// The same after `id` went to another place in its stream: it is no longer
    /// lined up with the others.
    fn restart(&mut self, id: u64, now: Instant) -> bool {
        let before = self.aligned.len();
        self.aligned.retain(|member| *member != id);
        if self.aligned.len() < 2 {
            self.aligned.clear();
        }
        self.recheck(now) || self.aligned.len() != before
    }

    /// Ends a pass that is on its way, because the streams change speed together.
    fn postpone(&mut self, now: Instant) {
        if !matches!(self.phase, Phase::Idle) {
            self.phase = Phase::Waiting { due: now + SETTLE };
        }
    }

    /// The streams the next pass listens to, or `None` while it has to wait. One
    /// that is paused or on its way elsewhere does not hold up the others.
    fn ready(&self, steady: impl Fn(u64) -> Option<bool>) -> Option<Vec<u64>> {
        let waits = self.aligned.iter().any(|id| steady(*id) == Some(false));
        let ready = self.members.iter().copied();
        let ready: Vec<u64> = ready.filter(|id| steady(*id) == Some(true)).collect();
        (!waits && ready.len() > 1).then_some(ready)
    }

    /// Takes what a pass heard. Returns the delays to apply.
    fn take(&mut self, heard: Heard, now: Instant) -> Delays {
        let Heard { delays, failure } = heard;
        self.phase = Phase::Waiting { due: now };
        let farthest = delays.iter().map(|(_, delay)| *delay).max();
        let farthest = farthest.unwrap_or_default();
        let known = delays.iter().all(|(id, _)| self.aligned.contains(id));
        if self.at_rest && known && farthest > UNLIKELY {
            let doubted = self.doubted.take();
            if !doubted.is_some_and(|doubted| agree(&doubted, &delays)) {
                self.doubted = Some(delays);
                return Delays::new();
            }
        }
        self.doubted = None;
        if let Some(failure) = failure {
            self.misses += 1;
            let most = match (self.aligned.is_empty(), self.at_rest) {
                (true, _) => 1,
                (false, true) => MISSES_AT_REST,
                (false, false) => MISSES_AFTER_GAP,
            };
            if self.misses >= most {
                self.aligned = delays.iter().map(|(id, _)| *id).collect();
                self.at_rest = false;
                self.failure = Some(failure);
                self.phase = Phase::Waiting { due: now + RETRY };
            }
        } else {
            self.aligned = delays.iter().map(|(id, _)| *id).collect();
            self.at_rest = true;
            self.misses = 0;
            self.failure = None;
        }
        if farthest < CLOSE_ENOUGH {
            return Delays::new();
        }
        self.postpone(now);
        delays
    }
}

/// Whether two passes found the same.
fn agree(one: &Delays, other: &Delays) -> bool {
    one.len() == other.len()
        && one
            .iter()
            .zip(other)
            .all(|((_, one), (_, other))| one.abs_diff(*other) <= AGREES)
}

/// The group in which a stream is lined up with others.
pub(super) fn aligned_group(groups: &[SyncGroup], id: u64) -> Option<&SyncGroup> {
    groups.iter().find(|group| group.aligned.contains(&id))
}

/// Whether a stream is in a group with others and not lined up with them yet.
pub(super) fn awaits_pass(groups: &[SyncGroup], id: u64) -> bool {
    groups.iter().any(|group| {
        group.members.len() > 1 && group.members.contains(&id) && !group.aligned.contains(&id)
    })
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
        // The others still play together.
        let at_rest = group.at_rest;
        group.restart(id, now);
        group.at_rest = at_rest && !group.aligned.is_empty();
    }
    if let Some(group) = color.and_then(|color| groups.get_mut(color)) {
        group.members.push(id);
        group.restart(id, now);
    }
    true
}

/// What dragging a stream onto another with the right button does.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Link {
    /// Both groups become the one of this color.
    Joins(usize),
    /// They are in one group already, and the dragged one leaves it.
    Leaves,
    /// Every color has streams in sync.
    NoColor,
}

/// The color in which two streams come together: the one that they have, and that
/// of `to` when both have one. Otherwise a color without streams, or else one that
/// a single stream waits in.
pub(super) fn link_of(groups: &[SyncGroup], from: u64, to: u64) -> Link {
    match (sync_color_of(groups, from), sync_color_of(groups, to)) {
        (Some(from), Some(to)) if from == to => Link::Leaves,
        (_, Some(color)) | (Some(color), None) => Link::Joins(color),
        (None, None) => (0..2)
            .find_map(|count| groups.iter().position(|group| group.members.len() == count))
            .map_or(Link::NoColor, Link::Joins),
    }
}

/// The streams that come together when `from` and `to` are linked, with the ones
/// that are in a group with them.
pub(super) fn linked(groups: &[SyncGroup], from: u64, to: u64) -> Vec<u64> {
    let mut linked = Vec::new();
    for id in [from, to] {
        match sync_color_of(groups, id) {
            Some(color) => linked.extend_from_slice(&groups[color].members),
            None => linked.push(id),
        }
    }
    linked.sort_unstable();
    linked.dedup();
    linked
}

/// Puts two streams, and all that are in a group with them, in one group. Takes
/// `from` out if they are in one already. Returns whether anything changed.
fn link(groups: &mut [SyncGroup], from: u64, to: u64, now: Instant) -> bool {
    let color = match link_of(groups, from, to) {
        Link::Joins(color) => color,
        Link::Leaves => {
            move_to(groups, from, None, now);
            // Nothing is left to sync a single stream with.
            if linked(groups, to, to).len() == 1 {
                move_to(groups, to, None, now);
            }
            return true;
        }
        Link::NoColor => return false,
    };
    let together = linked(groups, from, to);
    let waiting = groups[color].members.iter().copied();
    let waiting: Vec<u64> = waiting.filter(|id| !together.contains(id)).collect();
    for id in waiting {
        move_to(groups, id, None, now);
    }
    for id in together {
        move_to(groups, id, Some(color), now);
    }
    true
}

/// How long to hold each stream back so that all play what the latest one
/// plays, and the streams that share no audio with the first. When that is all
/// others, there are no delays.
fn delays(captures: &[(u64, Vec<f32>)]) -> (Delays, Vec<u64>) {
    let Some(((first, reference), others)) = captures.split_first() else {
        return Default::default();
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
    if lags.len() < 2 {
        return (Delays::new(), strangers);
    }
    let latest = lags.iter().map(|(_, lag)| *lag).max().unwrap_or(0);
    let delays = lags
        .into_iter()
        .map(|(id, lag)| {
            let behind = (latest - lag) as f64 / f64::from(CAPTURE_RATE);
            (id, Duration::from_secs_f64(behind))
        })
        .collect();
    (delays, strangers)
}

/// What the window keeps to play streams in sync.
#[derive(Clone)]
pub(super) struct SyncUi {
    /// The groups, one for each color.
    pub(super) groups: RwSignal<[SyncGroup; SYNC_COLORS.len()], LocalStorage>,
    /// Per-stream audio output taps, for listening and delays.
    pub(super) taps: Rc<RefCell<FewMap<u64, Arc<AudioTap>>>>,
    /// The number of the last listening pass.
    listen_seq: Rc<Cell<u64>>,
}

impl SyncUi {
    pub(super) fn new() -> Self {
        Self {
            groups: RwSignal::new_local(Default::default()),
            taps: Rc::default(),
            listen_seq: Rc::default(),
        }
    }
}

impl Wall {
    /// Puts a stream in the group of a color, or in none.
    pub(super) fn set_sync_color(&self, id: u64, color: Option<usize>) {
        self.sync
            .groups
            .maybe_update(|groups| move_to(groups, id, color, Instant::now()));
    }

    /// Puts two streams and the groups they are in together, or takes `from` out of the
    /// one they share.
    pub(super) fn link_sync(&self, from: u64, to: u64) {
        self.sync
            .groups
            .maybe_update(|groups| link(groups, from, to, Instant::now()));
    }

    /// Makes a stream's group line it up anew: it went to another place, or its
    /// player came or went.
    pub(super) fn invalidate_member(&self, id: u64) {
        if let Some(tap) = self.sync.taps.borrow().get(&id) {
            tap.clear_delay();
        }
        self.change_group(id, |group| group.restart(id, Instant::now()));
    }

    /// Makes a stream's group listen again: its audio had a gap.
    pub(super) fn recheck_member(&self, id: u64) {
        self.change_group(id, |group| group.recheck(Instant::now()));
    }

    /// Makes a stream's group listen later, because its speed changes.
    pub(super) fn postpone_sync(&self, id: u64) {
        self.change_group(id, |group| {
            group.postpone(Instant::now());
            false
        });
    }

    fn change_group(&self, id: u64, change: impl FnOnce(&mut SyncGroup) -> bool) {
        self.sync.groups.maybe_update(|groups| {
            sync_color_of(groups, id)
                .and_then(|color| groups.get_mut(color))
                .is_some_and(change)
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
            let Some(mut group) = self.sync.groups.with_untracked(|groups| {
                groups.get(color).filter(|group| group.is_due(now)).cloned()
            }) else {
                continue;
            };
            let before = (group.status(), group.aligned.clone());
            if let Phase::Listening {
                pass,
                streams,
                seconds,
                ..
            } = std::mem::take(&mut group.phase)
            {
                let heard = self.measure(pass, &streams, seconds, channels);
                tracing::debug!(target: "media", color, ?heard, "sync group heard");
                let delays = group.take(heard, now);
                if !delays.is_empty() {
                    tracing::debug!(target: "media", color, ?delays, "sync group lined up");
                }
                let taps = self.sync.taps.borrow();
                for (member, delay) in delays {
                    if let Some(tap) = taps.get(&member) {
                        tap.delay_by(delay);
                    }
                }
                drop(taps);
                if group.aligned != before.1 {
                    self.level_catch_up(&group.aligned);
                }
            } else {
                let Some(mut streams) = group.ready(&steady) else {
                    continue;
                };
                // The others are compared with the first, which may be the one that
                // plays something else.
                let first = group.misses as usize % streams.len();
                streams.rotate_left(first);
                let lined_up = streams.iter().all(|stream| group.aligned.contains(stream));
                let seconds = if lined_up {
                    align::CHECK_SECS
                } else {
                    align::CAPTURE_SECS
                };
                group.phase = Phase::Listening {
                    pass: self.listen(&streams, seconds, now),
                    streams,
                    seconds,
                    ends: now + Duration::from_secs_f64(seconds) + LAST_BUFFER,
                };
            }
            let shows = before != (group.status(), group.aligned.clone());
            self.sync.groups.maybe_update(|groups| {
                if let Some(slot) = groups.get_mut(color) {
                    *slot = group;
                }
                shows
            });
        }
    }

    /// Starts recording what `streams` play. Returns the number of the pass.
    fn listen(&self, streams: &[u64], seconds: f64, now: Instant) -> u64 {
        let pass = self.sync.listen_seq.get() + 1;
        self.sync.listen_seq.set(pass);
        let samples = (f64::from(CAPTURE_RATE) * seconds).ceil() as usize;
        let taps = self.sync.taps.borrow();
        for tap in streams.iter().filter_map(|stream| taps.get(stream)) {
            tap.begin_capture(pass, samples, now);
        }
        pass
    }

    /// Compares what a pass recorded: how long to hold each stream back, and a
    /// sentence about the ones it can't tell for.
    fn measure(
        &self,
        pass: u64,
        streams: &[u64],
        seconds: f64,
        channels: &[RwSignal<ChannelView, LocalStorage>],
    ) -> Heard {
        let needed = (f64::from(CAPTURE_RATE) * seconds * 0.7) as usize;
        let names = |ids: &[u64]| {
            ids.iter()
                .map(|id| display_name_for(channels, *id))
                .collect::<Vec<_>>()
                .join(", ")
        };
        let mut captures = Vec::new();
        let mut broken = Vec::new();
        {
            let taps = self.sync.taps.borrow();
            for stream in streams {
                match taps.get(stream).and_then(|tap| tap.take_capture(pass)) {
                    Some(audio) if audio.len() >= needed => captures.push((*stream, audio)),
                    _ => broken.push(*stream),
                }
            }
        }
        let (delays, strangers) = delays(&captures);
        let failure = if !broken.is_empty() {
            Some(format!("The audio of {} had a gap.", names(&broken)))
        } else if !strangers.is_empty() {
            Some(format!(
                "{} and {} don't share audio, or are more than {} seconds apart.",
                names(&streams[..1]),
                names(&strangers),
                align::MAX_LAG_SECS
            ))
        } else {
            None
        };
        Heard { delays, failure }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOBODY: [u64; 0] = [];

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
    fn links_chain_and_pick_a_color_by_themselves() {
        let now = Instant::now();
        let mut groups = groups();
        assert!(link(&mut groups, 1, 2, now));
        assert!(link(&mut groups, 2, 3, now));
        assert!(link(&mut groups, 4, 1, now));
        assert_eq!(groups[0].members, [1, 2, 3, 4]);
        // Two others get a color of their own.
        assert!(link(&mut groups, 5, 6, now));
        assert_eq!(groups[1].members, [5, 6]);
        // Two groups become one, in the color of the second stream.
        assert!(link(&mut groups, 2, 5, now));
        assert_eq!(groups[0].members, NOBODY);
        assert_eq!(groups[1].members, [5, 6, 1, 2, 3, 4]);
        assert_eq!(groups[1].status(), SyncStatus::Syncing);
    }

    #[test]
    fn linking_again_takes_the_dragged_stream_out() {
        let now = Instant::now();
        let mut groups = lined_up(3, now);
        assert_eq!(link_of(&groups, 1, 3), Link::Leaves);
        assert!(link(&mut groups, 1, 3, now));
        assert_eq!(groups[0].members, [2, 3]);
        assert_eq!(groups[0].status(), SyncStatus::Synced);
        // Of two, none stays behind in the color.
        assert!(link(&mut groups, 3, 2, now));
        assert_eq!(groups[0].members, NOBODY);
        assert!(link(&mut groups, 3, 2, now));
        assert_eq!(groups[0].members, [2, 3]);
    }

    #[test]
    fn a_link_takes_the_color_of_a_lone_stream_when_no_other_is_left() {
        let now = Instant::now();
        let mut groups = groups();
        for color in 0..4 {
            move_to(&mut groups, color, Some(color as usize), now);
        }
        move_to(&mut groups, 10, Some(0), now);
        assert!(link(&mut groups, 20, 21, now));
        assert_eq!(groups[1].members, [20, 21]);
        for color in 0..4 {
            move_to(&mut groups, 30 + color, Some(color as usize), now);
        }
        assert_eq!(link_of(&groups, 40, 41), Link::NoColor);
        assert!(!link(&mut groups, 40, 41, now));
    }

    #[test]
    fn a_stream_that_joins_leaves_the_others_lined_up() {
        let now = Instant::now();
        let mut groups = lined_up(2, now);
        assert!(link(&mut groups, 9, 2, now));
        assert_eq!(groups[0].aligned(), [1, 2]);
        assert!(awaits_pass(&groups, 9));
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

    fn heard(ids: &[u64], ms: &[u64]) -> Heard {
        Heard {
            delays: ids
                .iter()
                .zip(ms)
                .map(|(id, ms)| (*id, Duration::from_millis(*ms)))
                .collect(),
            failure: None,
        }
    }

    fn silence() -> Heard {
        Heard {
            failure: Some("No.".to_owned()),
            ..Heard::default()
        }
    }

    /// The red group with streams 1 to `count`, lined up.
    fn lined_up(count: u64, now: Instant) -> [SyncGroup; SYNC_COLORS.len()] {
        let mut groups = groups();
        let ids: Vec<u64> = (1..=count).collect();
        for id in &ids {
            move_to(&mut groups, *id, Some(0), now);
        }
        groups[0].take(heard(&ids, &vec![0; ids.len()]), now);
        assert_eq!(groups[0].status(), SyncStatus::Synced);
        groups
    }

    #[test]
    fn a_stream_that_leaves_does_not_disturb_the_others() {
        let now = Instant::now();
        let mut groups = lined_up(3, now);
        move_to(&mut groups, 3, Some(1), now);
        assert_eq!(groups[0].status(), SyncStatus::Synced);
        assert_eq!(groups[0].aligned(), [1, 2]);
        move_to(&mut groups, 2, None, now);
        assert_eq!(groups[0].status(), SyncStatus::Alone);
        assert_eq!(groups[0].aligned(), NOBODY);
        move_to(&mut groups, 2, Some(0), now);
        assert_eq!(groups[0].status(), SyncStatus::Syncing);
    }

    #[test]
    fn a_group_that_is_lined_up_goes_on_listening() {
        let now = Instant::now();
        let mut groups = lined_up(2, now);
        let group = &mut groups[0];
        assert!(group.is_due(now), "at once");
        assert_eq!(group.take(heard(&[1, 2], &[0, 9]), now), Delays::new());
        let drifted = group.take(heard(&[1, 2], &[0, 30]), now);
        assert_eq!(drifted[1], (2, Duration::from_millis(30)));
        assert!(!group.is_due(now), "once the delay had time to play");
        assert!(group.is_due(now + SETTLE));
        assert_eq!(group.status(), SyncStatus::Synced);
    }

    #[test]
    fn a_large_step_out_of_nowhere_needs_a_second_pass() {
        let now = Instant::now();
        let mut groups = lined_up(2, now);
        let group = &mut groups[0];
        assert_eq!(group.take(heard(&[1, 2], &[0, 900]), now), Delays::new());
        assert_eq!(group.take(heard(&[1, 2], &[400, 0]), now), Delays::new());
        assert_eq!(group.take(heard(&[1, 2], &[405, 0]), now).len(), 2);
        // After a gap it is expected.
        assert!(group.recheck(now));
        assert_eq!(group.status(), SyncStatus::Syncing);
        assert_eq!(group.take(heard(&[1, 2], &[0, 900]), now).len(), 2);
    }

    #[test]
    fn a_paused_stream_does_not_hold_up_the_others() {
        let now = Instant::now();
        let mut groups = lined_up(3, now);
        let group = &mut groups[0];
        let steady = |id| Some(id != 3);
        assert_eq!(group.ready(steady), None, "it may only be on its delay");
        group.restart(3, now);
        assert_eq!(group.ready(steady), Some(vec![1, 2]));
        group.take(heard(&[1, 2], &[0, 0]), now);
        assert_eq!(group.ready(|_| Some(true)), Some(vec![1, 2, 3]));
        // Where it goes on is not what the others are expected to be at.
        assert_eq!(group.take(heard(&[1, 2, 3], &[0, 0, 900]), now).len(), 3);
    }

    #[test]
    fn a_quiet_scene_does_not_end_the_sync() {
        let now = Instant::now();
        let mut groups = lined_up(2, now);
        let group = &mut groups[0];
        for _ in 1..MISSES_AT_REST {
            group.take(silence(), now);
            assert_eq!(group.status(), SyncStatus::Synced);
        }
        group.take(silence(), now);
        assert_eq!(group.status(), SyncStatus::Failed("No.".to_owned()));
        assert_eq!(group.aligned(), NOBODY);
        assert!(!group.is_due(now));
        assert!(group.is_due(now + RETRY), "it keeps trying");
        group.take(heard(&[1, 2], &[0, 0]), now);
        assert_eq!(group.status(), SyncStatus::Synced);
    }

    #[test]
    fn a_gap_keeps_the_streams_together_and_a_seek_does_not() {
        let now = Instant::now();
        let mut groups = lined_up(3, now);
        let group = &mut groups[0];
        group.recheck(now);
        assert_eq!(group.aligned(), [1, 2, 3]);
        assert!(group.needs_pass());
        group.restart(2, now);
        assert_eq!(group.aligned(), [1, 3]);
        group.restart(3, now);
        assert_eq!(group.aligned(), NOBODY);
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
            let (found, strangers) = delays(&captures);
            assert_eq!(strangers, NOBODY);
            assert_eq!(found.len(), 2);
            for (id, delay) in found {
                let expected = if id == 1 { 0.25 } else { 0.0 };
                assert!((delay.as_secs_f64() - expected).abs() < 0.001, "{id}");
            }
        }
    }
}
