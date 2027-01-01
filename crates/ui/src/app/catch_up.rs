//! Catching up with live: how fast a stream plays, and when.

use std::time::Duration;

use siphon_shared::settings::Speed;

use super::tile::PendingSeek;

/// The catch-up controller: keeps the least media there is to play, over the last
/// few seconds, near a small target by steering playback tempo
/// ([`catch_up_speed`] and a hysteresis deadzone). It decides again with every
/// tick.
///
/// Media comes in pieces, up to a whole segment at once, so how much there is
/// goes up and down all the time. The least of it does not, and is what the
/// sound would run dry by.
pub(super) struct CatchUp {
    enabled: bool,
    correction_active: bool,
    pub(super) current_speed: f32,
    /// The speed before the 0.01 step, which climbs too little in one tick to
    /// pass it.
    ramp: f64,
    /// The media there was to play, in seconds, with `gained` added: that makes
    /// a sample from before a change of speed comparable with one after it.
    samples: std::collections::VecDeque<(std::time::Instant, f64)>,
    /// The seconds played beyond normal speed.
    gained: f64,
    /// The media that should always be left, in seconds.
    floor: f64,
    /// The player's underrun count when last seen.
    underruns: Option<u64>,
    /// When the floor last moved.
    floor_moved: Option<std::time::Instant>,
    /// Since when it has been too far behind to start by itself.
    far_since: Option<std::time::Instant>,
}

// Playback stays as close to the newest media as it can. The floor starts low and
// rises each time the audio runs dry.
const CATCH_UP_FLOOR_START: f64 = 0.15;

const CATCH_UP_FLOOR_STEP: f64 = 0.1;

const CATCH_UP_FLOOR_MAX: f64 = 1.5;

/// A floor raised by a network hiccup comes back down after this long without
/// another.
const CATCH_UP_FLOOR_DECAY: Duration = Duration::from_secs(20);

const CATCH_UP_MIN_SPEED: f64 = 0.9;

/// What the speed nears a few seconds behind live, however fast it may get.
const CATCH_UP_NEAR_SPEED: f64 = 1.5;

/// How far behind the target, in seconds, half of that extra speed is used.
/// Together they make ten seconds take about thirty to catch up.
const CATCH_UP_HALF_SPEED_AT: f64 = 2.0;

/// Further behind the target than this, in seconds, the speed goes on to the
/// fastest that Settings allows.
const CATCH_UP_FAR: f64 = 10.0;

/// How much further that takes: at once this much, two thirds of the rest is used,
/// and at twice this much nearly all of it.
const CATCH_UP_FAR_SPREAD: f64 = 60.0;

/// The most the speed may climb in a second, as a part of what it is, so that it
/// does not jump when catch-up starts. It may fall at once: the media could be
/// running out.
const CATCH_UP_RISE_PER_SECOND: f64 = 0.25;

/// A speed the user picked slows down to normal over the last seconds before live:
/// it is never more than normal plus the seconds left divided by this.
const PICKED_SLOWS_OVER: f64 = 4.0;

/// With this much media left, in seconds, it takes no look at how it comes in to
/// know that there is enough.
const CATCH_UP_PLENTY: f64 = 10.0;

const CATCH_UP_DEADZONE_OUTER: f64 = 0.08;

const CATCH_UP_DEADZONE_INNER: f64 = 0.02;

/// How much of the way the media goes up and down is added to the outer one: no
/// two segments are equally late.
const CATCH_UP_DEADZONE_SWING: f64 = 0.1;

/// How far back the least is looked for: longer than a segment, so that there is
/// always the end of one in it.
const CATCH_UP_WINDOW: Duration = Duration::from_secs(4);

/// How long to look before the first change of speed: about a segment.
const CATCH_UP_FIRST_LOOK: Duration = Duration::from_secs(2);

/// How much of the way the media goes up and down is kept on top of the floor.
/// Whole segments are late by more than small pieces are.
const CATCH_UP_SWING_KEPT: f64 = 0.2;

/// The most that way counts for, in seconds: more is a stall and not a segment.
const CATCH_UP_SWING_MAX: f64 = 2.0;

/// How long the sound has to run dry, or the stream to be far behind, to count
/// again.
const CATCH_UP_SPELL: Duration = Duration::from_secs(1);

/// Listed media this far past the newest received is still to be downloaded, and
/// does count as there. Closer than that it is a segment on its way.
pub(super) const CATCH_UP_ON_ITS_WAY: f64 = 3.0;

/// This many seconds behind live counts as there, to say when that will be.
const CAUGHT_UP: f64 = 1.0;

/// How fast a stream behind live is played.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Pace {
    /// The further behind, the faster, up to this.
    UpTo(Speed),
    /// This fast until shortly before live.
    Picked(Speed),
}

impl Pace {
    /// The tempo for playing `error` seconds further behind live than wanted. It
    /// eases off towards the target.
    fn speed(self, error: f64) -> f64 {
        if error <= 0.0 {
            // As steep below the target as just above it.
            return ((CATCH_UP_NEAR_SPEED - 1.0) / CATCH_UP_HALF_SPEED_AT)
                .mul_add(error, 1.0)
                .max(CATCH_UP_MIN_SPEED);
        }
        match self {
            Self::UpTo(top) => {
                let top = top.factor();
                let near = top.min(CATCH_UP_NEAR_SPEED) - 1.0;
                let far = (top - CATCH_UP_NEAR_SPEED).max(0.0);
                let beyond = (error - CATCH_UP_FAR).max(0.0) / CATCH_UP_FAR_SPREAD;
                let far = far * (1.0 - (-beyond * beyond).exp());
                near.mul_add(error / (error + CATCH_UP_HALF_SPEED_AT), 1.0 + far)
            }
            Self::Picked(speed) => speed.factor().min(1.0 + error / PICKED_SLOWS_OVER),
        }
    }

    /// The seconds until a stream `behind` seconds behind live is [`CAUGHT_UP`].
    /// Live moves on meanwhile, so only what the speed has over normal gains on it,
    /// and that is less and less towards the end.
    pub(super) fn time_to_live(self, behind: f64) -> f64 {
        const STEPS: u32 = 100;
        if behind <= CAUGHT_UP {
            return 0.0;
        }
        // Every step is the same part of what is left before it.
        let ratio = (behind / CAUGHT_UP).powf(1.0 / f64::from(STEPS));
        let mut left = CAUGHT_UP;
        let mut seconds = 0.0;
        for _ in 0..STEPS {
            let step = left * (ratio - 1.0);
            seconds += step / (self.speed(left + step / 2.0) - 1.0);
            left += step;
        }
        seconds
    }
}

impl Default for CatchUp {
    fn default() -> Self {
        Self {
            enabled: false,
            correction_active: true,
            current_speed: 1.0,
            ramp: 1.0,
            samples: std::collections::VecDeque::new(),
            gained: 0.0,
            floor: CATCH_UP_FLOOR_START,
            underruns: None,
            floor_moved: None,
            far_since: None,
        }
    }
}

/// Whether a stream is kept at the live edge by playing it faster.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum CatchUpWish {
    /// By itself. In a sync group only once that lined it up.
    #[default]
    Auto,
    /// The user turned it on, and it runs from however far behind. That lasts
    /// until it is there.
    On,
    /// The stream is where the user went back to, or too far behind to play
    /// all of it fast.
    Held,
    /// The user turned it off.
    Off,
    /// The user picked a speed. A faster one than normal lasts until the stream is
    /// at the live edge, and a past broadcast plays at any to its end.
    At(Speed),
}

impl CatchUpWish {
    pub(super) fn runs(self) -> bool {
        match self {
            Self::Auto | Self::On => true,
            Self::Held | Self::Off => false,
            Self::At(speed) => speed > Speed::NORMAL,
        }
    }

    /// The speed the user picked, or normal.
    pub(super) const fn picked(self) -> Speed {
        match self {
            Self::At(speed) => speed,
            _ => Speed::NORMAL,
        }
    }

    pub(super) fn toggled(self) -> Self {
        if self.runs() { Self::Off } else { Self::On }
    }

    /// After the user went to a place in the stream.
    pub(super) const fn sought(self, target: PendingSeek) -> Self {
        match (self, target) {
            (Self::Off, _) => Self::Off,
            (_, PendingSeek::LiveEdge) => Self::Auto,
            (Self::At(speed), PendingSeek::Precise(_)) => Self::At(speed),
            (_, PendingSeek::Precise(_)) => Self::Held,
        }
    }
}

/// Further behind the target than this, in seconds, catch-up does not start by
/// itself.
pub(super) const CATCH_UP_AUTO_WITHIN: f64 = 30.0;

impl CatchUp {
    /// Enables the servo: starts looking for an outer-deadzone error.
    pub(super) fn enable(&mut self) {
        if !self.enabled {
            self.enabled = true;
            self.correction_active = true;
            self.samples.clear();
            self.underruns = None;
        }
    }

    /// Moves the floor by whether the audio ran dry since the last
    /// look, and returns it.
    fn floor(&mut self, now: std::time::Instant, underruns: u64) -> f64 {
        let moved = *self.floor_moved.get_or_insert(now);
        if self.underruns.is_some_and(|seen| underruns > seen) {
            // One raise per dry spell, however many callbacks it spans.
            if now.saturating_duration_since(moved) >= CATCH_UP_SPELL {
                self.floor = (self.floor + CATCH_UP_FLOOR_STEP).min(CATCH_UP_FLOOR_MAX);
                self.floor_moved = Some(now);
            }
        } else if now.saturating_duration_since(moved) >= CATCH_UP_FLOOR_DECAY {
            self.floor = (self.floor - CATCH_UP_FLOOR_STEP / 2.0).max(CATCH_UP_FLOOR_START);
            self.floor_moved = Some(now);
        }
        self.underruns = Some(underruns);
        self.floor
    }

    /// Whether it has been too far behind for a whole spell. One look
    /// is not enough: a seek's answer takes a moment to move the playhead.
    pub(super) fn stays_far(&mut self, now: std::time::Instant, far: bool) -> bool {
        if !far {
            self.far_since = None;
            return false;
        }
        let since = *self.far_since.get_or_insert(now);
        now.saturating_duration_since(since) >= CATCH_UP_SPELL
    }

    /// Whether it is where it should be and plays at normal speed.
    pub(super) const fn is_there(&self) -> bool {
        self.enabled && !self.correction_active && !self.samples.is_empty()
    }

    /// Disables the servo and plays at one speed.
    pub(super) fn hold(&mut self, speed: Speed) {
        self.enabled = false;
        self.correction_active = false;
        self.current_speed = speed.factor() as f32;
        self.ramp = speed.factor();
        self.samples.clear();
    }

    /// The speed it would play at, and the same before the 0.01 step.
    pub(super) const fn offer(&self) -> (f32, f64) {
        (self.current_speed, self.ramp)
    }

    /// Plays at the speed of its sync group from now on.
    pub(super) const fn follow(&mut self, (speed, ramp): (f32, f64)) {
        self.current_speed = speed;
        self.ramp = ramp;
    }

    /// One observation of the seconds of media there are to play. `beyond` is how
    /// many seconds further behind live it is than the user wants, if they said so.
    /// It gets there or as close as the media allows. Returns the new speed when it
    /// changed by more than a 0.01 step.
    pub(super) fn update(
        &mut self,
        now: std::time::Instant,
        remaining: f64,
        beyond: Option<f64>,
        underruns: u64,
        pace: Pace,
    ) -> Option<f32> {
        if !self.enabled {
            return None;
        }
        let floor = self.floor(now, underruns);
        let since_last = self
            .samples
            .back()
            .map_or(Duration::ZERO, |(at, _)| now.saturating_duration_since(*at));
        if since_last > CATCH_UP_WINDOW {
            // It was paused.
            self.samples.clear();
        }
        let faster = f64::from(self.current_speed) - 1.0;
        self.gained = faster.mul_add(since_last.as_secs_f64(), self.gained);
        self.samples.push_back((now, remaining + self.gained));
        while self
            .samples
            .front()
            .is_some_and(|(at, _)| now.saturating_duration_since(*at) > CATCH_UP_WINDOW)
        {
            self.samples.pop_front();
        }
        let looked_for = self
            .samples
            .front()
            .map_or(Duration::ZERO, |(at, _)| now.saturating_duration_since(*at));
        if looked_for < CATCH_UP_FIRST_LOOK && remaining < CATCH_UP_PLENTY {
            return None;
        }
        let (least, most) = self.samples.iter().fold(
            (f64::INFINITY, f64::NEG_INFINITY),
            |(least, most), (_, value)| (least.min(*value), most.max(*value)),
        );
        let swing = (most - least).min(CATCH_UP_SWING_MAX);
        let error = least - self.gained - CATCH_UP_SWING_KEPT.mul_add(swing, floor);
        let error = beyond.map_or(error, |beyond| error.min(beyond));
        let abs_error = error.abs();
        if self.correction_active && abs_error <= CATCH_UP_DEADZONE_INNER {
            self.correction_active = false;
            self.ramp = 1.0;
            if (self.current_speed - 1.0).abs() > 1e-3 {
                self.current_speed = 1.0;
                return Some(1.0);
            }
            return None;
        }
        self.correction_active |=
            abs_error >= CATCH_UP_DEADZONE_SWING.mul_add(swing, CATCH_UP_DEADZONE_OUTER);
        let wanted = if self.correction_active {
            pace.speed(error)
        } else {
            1.0
        };
        let highest = match pace {
            Pace::UpTo(_) => {
                self.ramp.max(1.0)
                    * since_last
                        .as_secs_f64()
                        .mul_add(CATCH_UP_RISE_PER_SECOND, 1.0)
            }
            Pace::Picked(_) => f64::INFINITY,
        };
        self.ramp = wanted.min(highest);
        let speed = self.ramp as f32;
        if (self.current_speed - speed).abs() <= 0.01 {
            return None;
        }
        self.current_speed = speed;
        Some(speed)
    }
}

#[cfg(test)]
mod tests {

    use super::*;

    #[test]
    fn the_catch_up_floor_rises_when_audio_runs_dry_and_settles_back() {
        let start = std::time::Instant::now();
        let at = |seconds| start + Duration::from_secs(seconds);
        let mut catch_up = CatchUp::default();
        let first = catch_up.floor(at(0), 1);
        let raised = catch_up.floor(at(2), 4);
        assert!(raised > first, "a dry spell raises it");
        assert!((catch_up.floor(at(3), 4) - raised).abs() < 1e-9);
        assert!(catch_up.floor(at(30), 4) < raised, "and quiet lowers it");
    }

    #[test]
    fn catch_up_runs_by_itself_until_the_user_goes_back() {
        use CatchUpWish::Auto;
        use CatchUpWish::Held;
        use CatchUpWish::Off;
        use CatchUpWish::On;
        let back = PendingSeek::Precise(1);
        assert!(Auto.runs());
        assert_eq!(Auto.sought(back), Held);
        assert_eq!(Held.sought(PendingSeek::LiveEdge), Auto);
        assert_eq!(Held.toggled(), On);
        assert_eq!(On.sought(back), Held);
        assert_eq!(Auto.toggled(), Off);
        assert_eq!(Off.sought(PendingSeek::LiveEdge), Off, "off stays off");
        let (fast, slow) = (
            CatchUpWish::At(Speed::of(2.0)),
            CatchUpWish::At(Speed::of(0.5)),
        );
        assert!(fast.runs() && !slow.runs());
        assert_eq!(fast.sought(back), fast);
        assert_eq!(fast.sought(PendingSeek::LiveEdge), Auto);
        assert_eq!(slow.toggled(), On);
    }

    #[test]
    fn catch_up_holds_only_when_far_behind_for_a_while() {
        let start = std::time::Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        let mut catch_up = CatchUp::default();
        assert!(!catch_up.stays_far(at(0), true));
        assert!(!catch_up.stays_far(at(500), false));
        assert!(!catch_up.stays_far(at(1_200), true), "it starts over");
        assert!(catch_up.stays_far(at(2_300), true));
    }

    /// The same with a target of `target` seconds behind live.
    fn play_to_target(behind: f64, piece: f64, target: f64) -> Vec<(f64, f64)> {
        const TICK: Duration = Duration::from_millis(50);
        let start = std::time::Instant::now();
        let mut catch_up = CatchUp::default();
        catch_up.enable();
        let mut lag = behind;
        let mut ticks = Vec::new();
        for tick in 0..3_600 {
            let elapsed = TICK * tick;
            lag = (1.0 - f64::from(catch_up.current_speed)).mul_add(TICK.as_secs_f64(), lag);
            let remaining = lag - elapsed.as_secs_f64() % piece;
            catch_up.update(
                start + elapsed,
                remaining,
                Some(lag - target),
                0,
                up_to(1.5),
            );
            ticks.push((lag, f64::from(catch_up.current_speed)));
        }
        ticks
    }

    #[test]
    fn a_target_is_reached_from_both_sides_and_held() {
        for piece in PIECES {
            for behind in [4.0, 20.0] {
                let ticks = play_to_target(behind, piece, 8.0);
                for (lag, speed) in &ticks[3_000..] {
                    assert!((lag - 8.0).abs() < 0.3, "{lag} s from {behind}");
                    assert!((speed - 1.0).abs() < 0.02, "{speed}x");
                }
            }
        }
        // Closer than whole segments allow: as close as it can.
        let (lag, _) = play_to_target(8.0, 2.0, 1.0)[3_599];
        assert!((2.0..3.5).contains(&lag), "{lag}");
    }

    /// Plays from `behind` seconds behind the newest media, which comes `piece`
    /// seconds at a time. Returns the media there is and the speed at each tick.
    fn play_catch_up(behind: f64, piece: f64, seconds: u64, pace: Pace) -> Vec<(f64, f64)> {
        const TICK: Duration = Duration::from_millis(16);
        let start = std::time::Instant::now();
        let mut catch_up = CatchUp::default();
        catch_up.enable();
        let mut position = -behind;
        let mut ticks = Vec::new();
        let mut elapsed = Duration::ZERO;
        while elapsed < Duration::from_secs(seconds) {
            let newest = (elapsed.as_secs_f64() / piece).floor() * piece;
            let speed = f64::from(catch_up.current_speed);
            position = speed.mul_add(TICK.as_secs_f64(), position);
            catch_up.update(start + elapsed, newest - position, None, 0, pace);
            elapsed += TICK;
            ticks.push((newest - position, f64::from(catch_up.current_speed)));
        }
        ticks
    }

    /// Small pieces as they download, and whole segments.
    const PIECES: [f64; 2] = [0.1, 2.0];

    fn up_to(top: f64) -> Pace {
        Pace::UpTo(Speed::of(top))
    }

    #[test]
    fn far_behind_it_plays_at_the_top_speed_and_slows_down_evenly() {
        for piece in PIECES {
            for pace in [
                up_to(3.2),
                up_to(8.0),
                Pace::Picked(Speed::of(3.2)),
                Pace::Picked(Speed::FASTEST),
            ] {
                let (Pace::UpTo(top) | Pace::Picked(top)) = pace;
                let ticks = play_catch_up(400.0, piece, 400, pace);
                assert!(ticks.iter().all(|(left, _)| *left > 0.0), "it runs dry");
                let fastest = ticks.iter().map(|(_, speed)| *speed).fold(0.0, f64::max);
                assert!((fastest - top.factor()).abs() < 0.02, "{fastest} of {top}");
                let start = ticks
                    .iter()
                    .position(|(_, speed)| *speed >= fastest - 0.02)
                    .expect("the top");
                for pair in ticks[start..].windows(2) {
                    let change = pair[1].1 - pair[0].1;
                    assert!(
                        (-0.06..0.03).contains(&change),
                        "a step of {change} to {pace:?}"
                    );
                }
                let (_, last) = ticks.last().expect("ticks");
                assert!((last - 1.0).abs() < 0.02, "{last}x in the end");
            }
        }
    }

    #[test]
    fn the_time_to_live_is_what_catching_up_takes() {
        for pace in [up_to(1.5), up_to(3.2), Pace::Picked(Speed::of(2.0))] {
            for behind in [60.0, 600.0] {
                let told = pace.time_to_live(behind);
                let ticks = play_catch_up(behind, 0.1, told as u64 + 60, pace);
                let there = ticks
                    .iter()
                    .position(|(left, _)| *left < CAUGHT_UP)
                    .expect("caught up");
                let took = there as f64 * 0.016;
                assert!(
                    (took - told).abs() < 12.0,
                    "{took} and not {told} s at {pace:?}"
                );
            }
        }
        // Twice the speed gains one second a second, and not two.
        let hour = Pace::Picked(Speed::of(2.0)).time_to_live(3_600.0);
        assert!((3_600.0..3_620.0).contains(&hour), "{hour}");
    }

    #[test]
    fn a_higher_top_speed_changes_nothing_close_to_live() {
        for behind in [1.0, 5.0, 10.0] {
            let speeds = [1.5, 3.2, 8.0].map(|top| up_to(top).speed(behind));
            assert!(speeds.iter().all(|speed| (speed - speeds[0]).abs() < 1e-9));
        }
        assert!(up_to(1.2).speed(3_600.0) <= 1.2);
        assert!(up_to(3.2).speed(3_600.0) > 3.19);
    }

    #[test]
    fn catch_up_takes_about_half_a_minute_from_ten_seconds_behind() {
        for piece in PIECES {
            for (behind, fastest) in [(5.0, 1.4), (10.0, 1.45)] {
                let ticks = play_catch_up(behind, piece, 60, up_to(1.5));
                let segment = &ticks[33 * 1000 / 16..36 * 1000 / 16];
                let least = segment
                    .iter()
                    .map(|(left, _)| *left)
                    .fold(f64::MAX, f64::min);
                assert!(least < 1.0, "{least} s left from {behind}");
                let top = ticks.iter().map(|(_, speed)| *speed).fold(1.0, f64::max);
                assert!(top < fastest, "{top}x from {behind} s behind");
            }
            let far = play_catch_up(600.0, piece, 60, up_to(1.5));
            assert!(far.iter().all(|(_, speed)| *speed < 1.5));
        }
    }

    #[test]
    fn catch_up_changes_speed_without_a_jump_and_settles() {
        for piece in PIECES {
            let ticks = play_catch_up(10.0, piece, 90, up_to(1.5));
            assert!(ticks.iter().all(|(left, _)| *left > 0.0), "it runs dry");
            for pair in ticks.windows(2) {
                let change = (pair[1].1 - pair[0].1).abs();
                assert!(change < 0.03, "a step of {change}");
            }
            // It only ever slows down once it has sped up.
            let top = ticks
                .iter()
                .enumerate()
                .max_by(|a, b| a.1.1.total_cmp(&b.1.1))
                .map_or(0, |(at, _)| at);
            for pair in ticks[top..].windows(2) {
                assert!(pair[1].1 <= pair[0].1 + 0.02, "faster again");
            }
            // Once there it plays at normal speed, also between segments.
            let settled = &ticks[60 * 1000 / 16..];
            assert!(settled.iter().all(|(_, speed)| (speed - 1.0).abs() < 0.02));
        }
    }
}
