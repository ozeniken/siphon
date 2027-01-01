//! Lowers streams when this PC cannot keep up with them.
//!
//! The daemon lowers a stream when the connection is too slow for it, and cannot
//! know that frames come too late because decoding or drawing them takes too long.
//! This looks at the late frames of every stream once a second and says how many
//! qualities each should be lowered by. The graphics card is shared, so it is the
//! streams beside the main one that make way, whichever of them lags.

use std::time::Duration;
use std::time::Instant;

use siphon_shared::few::FewMap;

const LOOK_EVERY: Duration = Duration::from_secs(1);
/// So many seconds in a row with late frames are no hiccup.
const PATIENCE: u32 = 3;
/// How long a stream takes to change its quality and the rest to recover.
const SETTLE: Duration = Duration::from_secs(8);
/// Without trouble for this long, a stream gets a better quality back.
const FIRST_WAIT: Duration = Duration::from_mins(1);
const LONGEST_WAIT: Duration = Duration::from_mins(15);
/// A quality given back that lasted this long was right.
const PROVEN: Duration = Duration::from_mins(1);
/// The lowest quality is never further down than this.
const MOST: u8 = 4;

/// What one stream shows of how it is doing.
pub(super) struct Sign {
    pub(super) id: u64,
    /// Its frames so far that were drawn, and the ones that came too late.
    pub(super) drawn: u64,
    pub(super) late: u64,
    /// It plays at about normal speed. Late frames say nothing at a high one.
    pub(super) steady: bool,
    /// Its quality may be lowered.
    pub(super) adaptive: bool,
    /// It comes before the others.
    pub(super) main: bool,
}

pub(super) struct Strain {
    /// How many qualities each stream is lowered by.
    less: FewMap<u64, u8>,
    /// Each stream's drawn and late frames at the last look.
    seen: FewMap<u64, (u64, u64)>,
    look_at: Option<Instant>,
    /// Seconds in a row with too many late frames.
    bad: u32,
    settled_at: Option<Instant>,
    raise_at: Option<Instant>,
    raised_at: Option<Instant>,
    wait: Duration,
    /// What the smaller streams may use: [`Self::allow_transcodes`].
    transcodes: bool,
}

impl Default for Strain {
    fn default() -> Self {
        Self {
            less: FewMap::new(),
            seen: FewMap::new(),
            look_at: None,
            bad: 0,
            settled_at: None,
            raise_at: None,
            raised_at: None,
            wait: FIRST_WAIT,
            transcodes: false,
        }
    }
}

impl Strain {
    /// How many qualities each stream is to be lowered by from now on.
    pub(super) const fn less(&self) -> &FewMap<u64, u8> {
        &self.less
    }

    /// Whether the smaller streams may use transcodes. A change gives them other
    /// qualities, and what was learned about the ones before is forgotten.
    pub(super) fn allow_transcodes(&mut self, transcodes: bool) {
        if self.transcodes != transcodes {
            *self = Self {
                transcodes,
                ..Self::default()
            };
        }
    }

    /// Looks at the streams, at most once a second.
    pub(super) fn look(&mut self, now: Instant, streams: &[Sign]) {
        if self.look_at.is_some_and(|at| now < at) {
            return;
        }
        self.look_at = Some(now + LOOK_EVERY);
        self.less
            .retain(|id, _| streams.iter().any(|stream| stream.id == *id));
        let lags = streams.iter().filter(|stream| self.lags(stream)).count() > 0;
        self.seen = streams
            .iter()
            .map(|stream| (stream.id, (stream.drawn, stream.late)))
            .collect();
        self.bad = if lags { self.bad + 1 } else { 0 };
        if lags {
            self.raise_at = Some(now + self.wait);
        }
        if self.raised_at.is_some_and(|at| now >= at + PROVEN) {
            self.raised_at = None;
            self.wait = FIRST_WAIT;
        }
        if self.settled_at.is_some_and(|at| now < at) {
            return;
        }
        if self.bad >= PATIENCE {
            self.lower(now, streams);
        } else if self.bad == 0 && self.raise_at.is_none_or(|at| now >= at) {
            self.raise(now, streams);
        }
    }

    /// Whether a stream had too many late frames since the last look: one in ten.
    fn lags(&self, stream: &Sign) -> bool {
        // A player that was opened anew counts from zero.
        let Some((drawn, late)) = self.seen.get(&stream.id) else {
            return false;
        };
        let drawn = stream.drawn.saturating_sub(*drawn);
        let late = stream.late.saturating_sub(*late);
        stream.steady && late >= 3 && late * 10 >= drawn + late
    }

    fn lowered(&self, id: u64) -> u8 {
        self.less.get(&id).copied().unwrap_or(0)
    }

    /// Lowers the stream that was lowered least, the main one last.
    fn lower(&mut self, now: Instant, streams: &[Sign]) {
        let next = streams
            .iter()
            .filter(|stream| stream.adaptive && self.lowered(stream.id) < MOST)
            .min_by_key(|stream| (stream.main, self.lowered(stream.id)));
        let Some(next) = next else {
            return;
        };
        *self.less.get_or_insert_with(next.id, || 0) += 1;
        self.bad = 0;
        self.settled_at = Some(now + SETTLE);
        if self.raised_at.take().is_some() {
            self.wait = (self.wait * 2).min(LONGEST_WAIT);
        }
        self.raise_at = Some(now + self.wait);
    }

    /// Gives a stream one quality back: the main one first, then the lowest.
    fn raise(&mut self, now: Instant, streams: &[Sign]) {
        let next = streams
            .iter()
            .filter(|stream| self.lowered(stream.id) > 0)
            .max_by_key(|stream| (stream.main, self.lowered(stream.id)));
        let Some(next) = next else {
            return;
        };
        let less = self.lowered(next.id) - 1;
        if less == 0 {
            self.less.remove(&next.id);
        } else {
            self.less.insert(next.id, less);
        }
        self.settled_at = Some(now + SETTLE);
        self.raised_at = Some(now);
        self.raise_at = Some(now + self.wait);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Plays 60 frames a second on streams 1 (the main one), 2 and 3.
    struct Wall {
        strain: Strain,
        now: Instant,
        drawn: u64,
        late: u64,
    }

    impl Wall {
        fn new() -> Self {
            Self {
                strain: Strain::default(),
                now: Instant::now(),
                drawn: 0,
                late: 0,
            }
        }

        /// Plays on while stream 2 has this many late frames each second.
        fn play(&mut self, secs: u32, late: u64) -> [u8; 3] {
            for _ in 0..secs {
                self.now += LOOK_EVERY;
                self.drawn += 60 - late;
                self.late += late;
                let signs = [1, 2, 3].map(|id| Sign {
                    id,
                    drawn: self.drawn,
                    late: if id == 2 { self.late } else { 0 },
                    steady: true,
                    adaptive: true,
                    main: id == 1,
                });
                self.strain.look(self.now, &signs);
            }
            [1, 2, 3].map(|id| self.strain.lowered(id))
        }
    }

    #[test]
    fn a_hiccup_lowers_nothing() {
        let mut wall = Wall::new();
        assert_eq!(wall.play(10, 2), [0, 0, 0], "a few late ones");
        assert_eq!(wall.play(2, 30), [0, 0, 0]);
        assert_eq!(wall.play(60, 0), [0, 0, 0]);
    }

    #[test]
    fn the_main_stream_makes_way_last() {
        let mut wall = Wall::new();
        wall.play(1, 0);
        assert_eq!(wall.play(3, 30), [0, 1, 0]);
        assert_eq!(wall.play(7, 30), [0, 1, 0], "that takes a while to help");
        assert_eq!(wall.play(1, 30), [0, 1, 1]);
        assert_eq!(wall.play(200, 30), [MOST, MOST, MOST]);
    }

    #[test]
    fn other_qualities_start_over() {
        let mut wall = Wall::new();
        wall.play(1, 0);
        assert_eq!(wall.play(3, 30), [0, 1, 0]);
        wall.strain.allow_transcodes(false);
        assert_eq!(wall.play(1, 0), [0, 1, 0]);
        wall.strain.allow_transcodes(true);
        assert_eq!(wall.play(1, 0), [0, 0, 0]);
    }

    #[test]
    fn a_quality_comes_back_and_waits_longer_each_time_it_fails() {
        let mut wall = Wall::new();
        wall.play(1, 0);
        assert_eq!(wall.play(3, 30), [0, 1, 0]);
        assert_eq!(wall.play(59, 0), [0, 1, 0]);
        assert_eq!(wall.play(1, 0), [0, 0, 0]);
        assert_eq!(wall.play(8, 30), [0, 1, 0]);
        assert_eq!(wall.play(119, 0), [0, 1, 0]);
        assert_eq!(wall.play(1, 0), [0, 0, 0]);
    }
}
