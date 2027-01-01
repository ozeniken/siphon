//! Which quality each adaptive lane of one connection gets.
//!
//! The daemon has every quality at hand; what runs short is the connection to
//! the client. This is the decision only: it is handed what the lanes and the
//! sender measured, once a second, and says what to change. The switch itself
//! is [`crate::media::lane`]'s.
//!
//! # Down
//!
//! A lane that sends slower than its media plays builds up *debt*: the time it
//! waited for the connection minus the media it sent meanwhile. A burst the
//! connection carries in less time than it plays leaves none, however long the
//! queue was full. Past [`DEBT_LIMIT`] the lanes share what the connection was
//! measured to carry: every lane its lowest quality first, then the focused one
//! as much as fits, then the rest. Nothing goes up on the way down.
//!
//! # Up
//!
//! Live media arrives at the speed it plays, so a lane that keeps up says
//! nothing about what else would fit. That is asked: a [`Action::Probe`] sends
//! filler worth the next quality's extra bits, behind all media. One that gets
//! through in time is followed by one step up. One that does not, or a step
//! that soon has to be taken back, doubles the wait before the next.

//!
//! # Size
//!
//! A stream drawn small looks the same in a lower quality. [`best_needed`] says
//! which one, and [`refit`] moves the lane there, and back once it is drawn larger,
//! whatever the connection is. That quality is then the lane's best.
//!
//! An enhanced broadcast has lower qualities that the broadcaster encoded. They are
//! as close to live as the best one, so the lowest that has the lines on screen is
//! used. Twitch's transcodes arrive 0.1 to 0.3 s later (measured,
//! `notes/hls-transport-probe.md`), so only a very small picture, or one that lags,
//! gets those. A client may say that it takes them like the others.

use std::num::NonZeroU16;
use std::rc::Rc;
use std::time::Duration;
use std::time::Instant;

use siphon_shared::riffle::StreamKey;
#[cfg(doc)]
use siphon_shared::riffle::StreamPlayback;

/// Falling this far behind is no hiccup any more. The client has about two
/// seconds of media in hand at the live edge, so this is before it runs dry.
const DEBT_LIMIT: Duration = Duration::from_secs(1);
/// A lane with this much debt is not one to add load beside.
const DEBT_CALM: Duration = Duration::from_millis(300);
/// How long after a step down its effect is waited for.
const SETTLE: Duration = Duration::from_secs(4);
/// Percent of the measured rate that media may take: the bitrate of a
/// playlist is an average, and audio is sent twice.
const SHARE: u64 = 75;
/// Without trouble for this long, a better quality is tried.
const FIRST_WAIT: Duration = Duration::from_secs(10);
/// Between two steps up that both worked.
const STEP_WAIT: Duration = Duration::from_secs(5);
const LONGEST_WAIT: Duration = Duration::from_mins(5);
/// A step up that lasted this long was right.
const PROVEN: Duration = Duration::from_secs(30);
/// How long a probe takes on a connection that has the room.
pub const PROBE_TIME: Duration = Duration::from_secs(2);
/// How long one may take and still count.
const PROBE_LIMIT: Duration = Duration::from_millis(2_500);
/// A probe's size, in percent of the bits the next quality adds.
const PROBE_SIZE: u64 = 140;

/// One quality a lane can be served in.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Rung {
    /// Its `STABLE-VARIANT-ID`.
    pub id: Box<str>,
    /// Bits per second.
    pub bandwidth: u32,
    /// The height of its picture.
    pub lines: u16,
    /// The broadcaster encoded it, as opposed to Twitch.
    pub source: bool,
}

/// Below this height on screen, in pixels, a transcode is good enough.
const VERY_SMALL: u16 = 200;
/// How many lines a transcode needs for that, in percent of the height on screen.
const TRANSCODE_LINES: u32 = 250;

/// What a client has a use for, from its [`StreamPlayback`].
#[derive(Clone, Copy, Default)]
pub struct Need {
    pub height: Option<NonZeroU16>,
    pub less: u8,
    pub transcodes: bool,
}

/// The rung of a `ladder`, from `top` on, for what a client needs. Without a height
/// it is `top`.
#[must_use]
pub fn best_needed(ladder: &[Rung], top: usize, need: Need) -> usize {
    let fits = need.height.map(NonZeroU16::get).and_then(|height| {
        ladder.iter().rposition(|rung| {
            if rung.source || need.transcodes {
                rung.lines >= height
            } else {
                let wanted = u32::from(height) * TRANSCODE_LINES / 100;
                height < VERY_SMALL && u32::from(rung.lines) >= wanted
            }
        })
    });
    let lowest = ladder.len().saturating_sub(1);
    (fits.unwrap_or(top).max(top) + usize::from(need.less)).min(lowest)
}

/// One lane, as the decision sees it.
#[allow(
    clippy::struct_excessive_bools,
    reason = "independent facts, measured apart"
)]
pub struct Load {
    pub key: StreamKey,
    /// What the broadcast is offered in, best first.
    pub ladder: Rc<[Rung]>,
    /// What was asked for, and the most it gets.
    pub top: usize,
    /// The one it is served now.
    pub rung: usize,
    /// The best one it has a use for (see [`best_needed`]).
    pub best: usize,
    /// It is on its way to another.
    pub moving: bool,
    /// The connection is why it is below its best.
    pub slow: bool,
    pub adaptive: bool,
    pub focused: bool,
    pub debt: Duration,
}

impl Load {
    fn bandwidth(&self, rung: usize) -> u64 {
        self.ladder
            .get(rung)
            .map_or(0, |rung| u64::from(rung.bandwidth))
    }

    fn can_go_lower(&self) -> bool {
        self.adaptive && self.rung + 1 < self.ladder.len()
    }
}

/// Moves the lanes that are served more or less than they need, for a reason
/// other than the connection. One that stopped adapting needs what it asked for.
#[must_use]
pub fn refit(lanes: &[Load]) -> Vec<Action> {
    lanes
        .iter()
        .filter_map(|lane| {
            let best = if lane.adaptive { lane.best } else { lane.top };
            let wrong = if lane.adaptive && lane.slow {
                lane.rung < best
            } else {
                lane.rung != best
            };
            (wrong && !lane.moving).then(|| Action::Switch {
                key: lane.key.clone(),
                rung: best,
                urgent: false,
            })
        })
        .collect()
}

/// How a probe is doing.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Probe {
    #[default]
    Idle,
    Running,
    /// Everything left, this long after the first of it.
    Done(Duration),
}

/// What the connection's sender measured since the last tick.
#[derive(Clone, Copy, Debug, Default)]
pub struct Link {
    /// Bits per second while there was always more to send than the connection
    /// took. `None` when it was not kept busy long enough to say.
    pub rate: Option<u64>,
    pub probe: Probe,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Action {
    /// Serve `key` in this rung of its ladder. An `urgent` one does not wait
    /// for the current segment's end.
    Switch {
        key: StreamKey,
        rung: usize,
        urgent: bool,
    },
    /// Send this much filler over [`PROBE_TIME`].
    Probe { bytes: usize },
    /// Give up on the filler that is still queued.
    StopProbe,
}

/// One connection's decisions so far.
pub struct Adapt {
    /// The last measured rate, and when.
    rate: Option<(u64, Instant)>,
    /// Debt is not looked at before this.
    settled_at: Instant,
    /// The next probe.
    probe_at: Instant,
    /// The wait after the next failure.
    wait: Duration,
    /// The lane that the running probe is for, and when it started.
    probing: Option<(StreamKey, Instant)>,
    raised_at: Option<Instant>,
}

impl Adapt {
    #[must_use]
    pub fn new(now: Instant) -> Self {
        Self {
            rate: None,
            settled_at: now,
            probe_at: now + FIRST_WAIT,
            wait: FIRST_WAIT,
            probing: None,
            raised_at: None,
        }
    }

    /// Looks at the lanes and the connection. `switching` says that an earlier
    /// switch is still under way, which has to land before the next step.
    pub fn tick(
        &mut self,
        now: Instant,
        link: Link,
        lanes: &[Load],
        switching: bool,
    ) -> Vec<Action> {
        if let Some(sample) = link.rate {
            let recent = self
                .rate
                .filter(|(_, at)| now.saturating_duration_since(*at) < SETTLE);
            let rate = recent.map_or(sample, |(rate, _)| u64::midpoint(rate, sample));
            self.rate = Some((rate, now));
        }
        if self
            .raised_at
            .is_some_and(|at| now.saturating_duration_since(at) >= PROVEN)
        {
            self.raised_at = None;
            self.wait = FIRST_WAIT;
        }

        let mut actions = refit(lanes);
        if switching || !actions.is_empty() {
            return actions;
        }

        let debt = lanes.iter().map(|lane| lane.debt).max().unwrap_or_default();
        if debt > DEBT_LIMIT && now >= self.settled_at {
            actions = self.lower(now, lanes);
            if self.probing.take().is_some() {
                actions.push(Action::StopProbe);
            }
            return actions;
        }
        if let Some((key, started)) = &self.probing {
            let overdue = now.saturating_duration_since(*started) > PROBE_LIMIT + DEBT_LIMIT;
            let passed = match link.probe {
                Probe::Done(took) => took <= PROBE_LIMIT && debt <= DEBT_CALM,
                Probe::Running if !overdue => return actions,
                Probe::Running | Probe::Idle => false,
            };
            let lane = lanes
                .iter()
                .find(|lane| lane.key == *key && lane.rung > lane.best);
            if let (true, Some(lane)) = (passed, lane) {
                actions.push(Action::Switch {
                    key: lane.key.clone(),
                    rung: lane.rung - 1,
                    urgent: false,
                });
                self.raised_at = Some(now);
                self.probe_at = now + STEP_WAIT;
            } else {
                actions.push(Action::StopProbe);
                self.back_off(now);
            }
            self.probing = None;
            return actions;
        }
        if now >= self.probe_at
            && debt <= DEBT_CALM
            && let Some(lane) = Self::next_up(lanes)
        {
            let more = lane
                .bandwidth(lane.rung - 1)
                .saturating_sub(lane.bandwidth(lane.rung));
            let bits = more * PROBE_TIME.as_secs() * PROBE_SIZE / 100;
            self.probing = Some((lane.key.clone(), now));
            actions.push(Action::Probe {
                bytes: usize::try_from(bits / 8).unwrap_or(usize::MAX),
            });
        }
        actions
    }

    /// A switch that was asked for did not happen.
    pub fn switch_failed(&mut self, now: Instant) {
        self.raised_at = None;
        self.back_off(now);
    }

    fn back_off(&mut self, now: Instant) {
        self.wait = (self.wait * 2).min(LONGEST_WAIT);
        self.probe_at = now + self.wait;
    }

    /// The lane that is raised next: the focused one, then the one that has the
    /// least.
    fn next_up(lanes: &[Load]) -> Option<&Load> {
        lanes
            .iter()
            .filter(|lane| lane.adaptive && lane.rung > lane.best)
            .min_by(|a, b| {
                b.focused
                    .cmp(&a.focused)
                    .then(a.bandwidth(a.rung).cmp(&b.bandwidth(b.rung)))
            })
    }

    fn lower(&mut self, now: Instant, lanes: &[Load]) -> Vec<Action> {
        self.settled_at = now + SETTLE;
        if self.raised_at.take().is_some() {
            self.back_off(now);
        } else {
            self.probe_at = now + self.wait;
        }
        let mut order: Vec<&Load> = lanes.iter().filter(|lane| lane.adaptive).collect();
        order.sort_by_key(|lane| !lane.focused);

        // Everybody's lowest, then upwards again while it fits.
        let fixed: u64 = lanes
            .iter()
            .filter(|lane| !lane.adaptive)
            .map(|lane| lane.bandwidth(lane.rung))
            .sum();
        let mut left = self
            .rate
            .filter(|(_, at)| now.saturating_duration_since(*at) < SETTLE)
            .map_or(u64::MAX, |(rate, _)| rate * SHARE / 100)
            .saturating_sub(fixed);
        let lowest = |lane: &Load| lane.ladder.len().saturating_sub(1).max(lane.rung);
        for lane in &order {
            left = left.saturating_sub(lane.bandwidth(lowest(lane)));
        }
        let mut rungs: Vec<usize> = Vec::with_capacity(order.len());
        for lane in &order {
            let mut rung = lowest(lane);
            while rung > lane.rung {
                let more = lane
                    .bandwidth(rung - 1)
                    .saturating_sub(lane.bandwidth(rung));
                if more > left {
                    break;
                }
                left -= more;
                rung -= 1;
            }
            rungs.push(rung);
        }
        // It would all have fit, and yet it did not: one step anyway, for the
        // heaviest of those that nobody is looking at.
        if order
            .iter()
            .zip(&rungs)
            .all(|(lane, rung)| *rung == lane.rung)
        {
            let heaviest = (0..order.len())
                .filter(|index| order[*index].can_go_lower())
                .max_by(|a, b| {
                    let (a, b) = (order[*a], order[*b]);
                    b.focused
                        .cmp(&a.focused)
                        .then(a.bandwidth(a.rung).cmp(&b.bandwidth(b.rung)))
                });
            if let Some(index) = heaviest {
                rungs[index] += 1;
            }
        }
        order
            .iter()
            .zip(rungs)
            .filter(|(lane, rung)| *rung != lane.rung)
            .map(|(lane, rung)| Action::Switch {
                key: lane.key.clone(),
                rung,
                urgent: true,
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MBIT: u32 = 1_000_000;

    fn load(channel: u64, focused: bool) -> Load {
        let ladder = [("1080p60", 6), ("720p60", 3), ("480p", 1)].map(|(id, mbit)| Rung {
            lines: id.split('p').next().unwrap().parse().unwrap(),
            source: id == "1080p60",
            id: id.into(),
            bandwidth: mbit * MBIT,
        });
        Load {
            key: StreamKey::new(channel, None),
            ladder: Rc::new(ladder),
            top: 0,
            rung: 0,
            best: 0,
            moving: false,
            // Only the connection lowers a lane in these tests.
            slow: true,
            adaptive: true,
            focused,
            debt: Duration::ZERO,
        }
    }

    fn rate(mbit: u32) -> Link {
        Link {
            rate: Some(u64::from(mbit * MBIT)),
            probe: Probe::Idle,
        }
    }

    fn switch(channel: u64, rung: usize, urgent: bool) -> Action {
        Action::Switch {
            key: StreamKey::new(channel, None),
            rung,
            urgent,
        }
    }

    const fn secs(secs: u64) -> Duration {
        Duration::from_secs(secs)
    }

    #[test]
    fn a_lane_that_keeps_up_at_its_best_is_left_alone() {
        let start = Instant::now();
        let mut adapt = Adapt::new(start);
        for second in 0..600 {
            let lanes = [load(1, true)];
            let actions = adapt.tick(start + secs(second), rate(8), &lanes, false);
            assert_eq!(actions, [], "at {second} s");
        }
    }

    #[test]
    fn a_slow_connection_goes_straight_to_what_fits() {
        let start = Instant::now();
        let mut adapt = Adapt::new(start);
        let mut lane = load(1, true);
        lane.debt = secs(2);
        assert_eq!(
            adapt.tick(start, rate(2), &[lane], false),
            [switch(1, 2, true)]
        );
    }

    #[test]
    fn the_focused_stream_is_lowered_last() {
        let start = Instant::now();
        let mut lanes = [load(1, false), load(2, true), load(3, false)];
        lanes[1].debt = secs(2);
        // 9 Mbit/s for media: the focused stream's 6 and two of the least.
        let mut adapt = Adapt::new(start);
        assert_eq!(
            adapt.tick(start, rate(12), &lanes, false),
            [switch(1, 2, true), switch(3, 2, true)]
        );
    }

    /// A rate that says it all fits does not argue with a lane that lags.
    #[test]
    fn lagging_always_lowers_something() {
        let start = Instant::now();
        let mut lanes = [load(1, true), load(2, false)];
        lanes[0].debt = secs(2);
        let mut adapt = Adapt::new(start);
        assert_eq!(
            adapt.tick(start, rate(100), &lanes, false),
            [switch(2, 1, true)]
        );
        // Not again before that had its effect.
        lanes[1].rung = 1;
        assert_eq!(adapt.tick(start + secs(1), rate(100), &lanes, false), []);
        assert_eq!(
            adapt.tick(start + SETTLE, Link::default(), &lanes, false),
            [switch(2, 2, true)]
        );
        // Then it is the focused one's turn, and at the bottom nobody's.
        lanes[1].rung = 2;
        assert_eq!(
            adapt.tick(start + SETTLE * 2, Link::default(), &lanes, false),
            [switch(1, 1, true)]
        );
        lanes[0].rung = 2;
        assert_eq!(
            adapt.tick(start + SETTLE * 3, Link::default(), &lanes, false),
            []
        );
    }

    #[test]
    fn a_probe_that_gets_through_is_followed_by_one_step() {
        let start = Instant::now();
        let mut adapt = Adapt::new(start);
        let mut lanes = [load(1, false), load(2, true)];
        lanes[0].rung = 2;
        lanes[1].rung = 1;
        assert_eq!(adapt.tick(start, Link::default(), &lanes, false), []);
        let mut now = start + FIRST_WAIT;
        // 3 Mbit/s more, by 1.4, for two seconds.
        assert_eq!(
            adapt.tick(now, Link::default(), &lanes, false),
            [Action::Probe { bytes: 1_050_000 }]
        );
        let probe = |probe| Link { rate: None, probe };
        now += secs(1);
        assert_eq!(adapt.tick(now, probe(Probe::Running), &lanes, false), []);
        now += secs(1);
        let done = probe(Probe::Done(PROBE_TIME));
        assert_eq!(
            adapt.tick(now, done, &lanes, false),
            [switch(2, 0, false)],
            "the focused one first"
        );
        lanes[1].rung = 0;
        assert_eq!(
            adapt.tick(now + STEP_WAIT, Link::default(), &lanes, false),
            [Action::Probe { bytes: 700_000 }]
        );
    }

    fn drawn(height: u16) -> Need {
        Need {
            height: NonZeroU16::new(height),
            ..Need::default()
        }
    }

    #[test]
    fn a_client_that_takes_transcodes_gets_them_by_the_same_rule() {
        let ladder = load(1, true).ladder;
        let best = |height| {
            let need = Need {
                transcodes: true,
                ..drawn(height)
            };
            best_needed(&ladder, 0, need)
        };
        assert_eq!(best(721), 0);
        assert_eq!(best(720), 1);
        assert_eq!(best(480), 2);
    }

    #[test]
    fn only_a_very_small_picture_gets_a_transcode() {
        let ladder = load(1, true).ladder;
        let best = |height| best_needed(&ladder, 0, drawn(height));
        assert_eq!(best(0), 0, "drawn in full");
        assert_eq!(best(1080), 0);
        assert_eq!(best(360), 0);
        assert_eq!(best(200), 0);
        assert_eq!(best(199), 1);
        assert_eq!(best(180), 2);
        assert_eq!(best(40), 2);
    }

    #[test]
    fn a_quality_from_the_broadcaster_has_at_least_the_lines_on_screen() {
        let mut ladder = load(1, true).ladder.to_vec();
        for rung in &mut ladder {
            rung.source = true;
        }
        let best = |height| best_needed(&ladder, 0, drawn(height));
        assert_eq!(best(1440), 0);
        assert_eq!(best(721), 0);
        assert_eq!(best(720), 1);
        assert_eq!(best(481), 1);
        assert_eq!(best(480), 2);
        assert_eq!(best(20), 2);
    }

    #[test]
    fn a_client_that_cannot_keep_up_gets_less() {
        let ladder = load(1, true).ladder;
        let best = |top, height, less| {
            let need = Need {
                less,
                ..drawn(height)
            };
            best_needed(&ladder, top, need)
        };
        assert_eq!(best(0, 0, 1), 1);
        assert_eq!(best(0, 400, 2), 2);
        assert_eq!(best(0, 400, 9), 2, "there is nothing under the lowest");
        assert_eq!(best(1, 400, 0), 1, "no more than was asked for");
        assert_eq!(best_needed(&[], 0, drawn(400)), 0);
    }

    #[test]
    fn a_lane_follows_the_size_of_its_picture() {
        let mut lane = load(1, false);
        lane.slow = false;
        lane.best = 2;
        assert_eq!(refit(&[lane]), [switch(1, 2, false)]);

        // Drawn larger again: at once, without asking the connection.
        let mut lane = load(1, false);
        lane.slow = false;
        lane.rung = 2;
        assert_eq!(refit(&[lane]), [switch(1, 0, false)]);

        let mut lane = load(1, false);
        lane.rung = 2;
        assert_eq!(refit(&[lane]), [], "the connection is too slow for that");

        let mut lane = load(1, false);
        lane.best = 1;
        lane.moving = true;
        assert_eq!(refit(&[lane]), [], "one step at a time");
    }

    #[test]
    fn a_probe_that_is_late_doubles_the_wait() {
        let start = Instant::now();
        let mut adapt = Adapt::new(start);
        let mut lane = load(1, true);
        lane.rung = 1;
        let lanes = [lane];
        let mut now = start + FIRST_WAIT;
        for wait in [20, 40, 80, 160, 300, 300] {
            assert!(matches!(
                adapt.tick(now, Link::default(), &lanes, false)[..],
                [Action::Probe { .. }]
            ));
            now += secs(3);
            let slow = Link {
                rate: None,
                probe: Probe::Done(secs(3)),
            };
            assert_eq!(adapt.tick(now, slow, &lanes, false), [Action::StopProbe]);
            now += secs(wait);
            let before = now.checked_sub(secs(1)).expect("after the start");
            assert_eq!(adapt.tick(before, Link::default(), &lanes, false), []);
        }
    }

    #[test]
    fn a_step_up_that_has_to_be_taken_back_doubles_the_wait() {
        let start = Instant::now();
        let mut adapt = Adapt::new(start);
        let mut lanes = [load(1, true)];
        lanes[0].rung = 1;
        let mut now = start + FIRST_WAIT;
        adapt.tick(now, Link::default(), &lanes, false);
        now += PROBE_TIME;
        let done = Link {
            rate: None,
            probe: Probe::Done(PROBE_TIME),
        };
        assert_eq!(adapt.tick(now, done, &lanes, false), [switch(1, 0, false)]);
        lanes[0].rung = 0;
        lanes[0].debt = secs(2);
        now += secs(6);
        assert_eq!(
            adapt.tick(now, rate(5), &lanes, false),
            [switch(1, 1, true)]
        );
        lanes[0].rung = 1;
        lanes[0].debt = Duration::ZERO;
        now += FIRST_WAIT * 2;
        let before = now.checked_sub(secs(1)).expect("after the start");
        assert_eq!(adapt.tick(before, Link::default(), &lanes, false), []);
        assert_eq!(adapt.tick(now, Link::default(), &lanes, false).len(), 1);
    }

    #[test]
    fn a_picked_quality_is_moved_to_from_either_side() {
        for (rung, top) in [(0, 1), (2, 1), (2, 0)] {
            let mut lane = load(1, true);
            lane.adaptive = false;
            (lane.rung, lane.top) = (rung, top);
            assert_eq!(refit(&[lane]), [switch(1, top, false)]);
        }
    }

    #[test]
    fn a_lane_that_stops_adapting_gets_what_it_asked_for() {
        let start = Instant::now();
        let mut lane = load(1, true);
        lane.rung = 2;
        lane.adaptive = false;
        lane.debt = secs(5);
        assert_eq!(
            Adapt::new(start).tick(start, rate(1), &[lane], false),
            [switch(1, 0, false)]
        );
    }
}
