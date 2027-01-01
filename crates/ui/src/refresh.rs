//! The display's refreshes, which pace the video.

use std::sync::Arc;
use std::sync::Mutex;
use std::sync::PoisonError;
use std::time::Duration;
use std::time::Instant;

use crate::decode::Refresh;

#[cfg(not(windows))]
mod linux;
#[cfg(windows)]
mod windows;

#[cfg(not(windows))]
pub use linux::Display;
#[cfg(not(windows))]
pub use linux::Window;

#[cfg(windows)]
pub use self::windows::Display;
#[cfg(windows)]
pub use self::windows::Window;

/// What a display is taken for that does not say how often it refreshes.
const USUAL: Duration = Duration::from_nanos(16_666_667);

/// One refresh of the display.
#[derive(Clone, Copy, Debug)]
pub struct Tick {
    pub at: Instant,
    pub interval: Duration,
}

impl Tick {
    /// The first refresh after `now`, going by this one.
    pub fn next_after(self, now: Instant) -> Refresh {
        let interval = self.interval.max(Duration::from_millis(1));
        let since = now.saturating_duration_since(self.at);
        let passed = since.div_duration_f64(interval).floor() as u32;
        Refresh {
            shown_at: self.at + interval * passed.saturating_add(1),
            interval,
        }
    }
}

/// The rhythm of a display that only says when a refresh is there.
///
/// A thread may be woken a little late, never early by much, so one wake moves the
/// rhythm only a little.
#[cfg(any(windows, test))]
struct Rhythm {
    /// The refresh rate as the system names it, which may be a whole number.
    named: Duration,
    tick: Option<Tick>,
}

#[cfg(any(windows, test))]
impl Rhythm {
    const fn new(named: Duration) -> Self {
        Self { named, tick: None }
    }

    /// The refresh that a thread was woken for at `now`.
    fn woken(&mut self, now: Instant) -> Tick {
        let tick = self
            .tick
            .and_then(|last| self.after(last, now))
            .unwrap_or(Tick {
                at: now,
                interval: self.named,
            });
        self.tick = Some(tick);
        tick
    }

    /// The refresh at `now`, if it is one that belongs after `last`.
    fn after(&self, last: Tick, now: Instant) -> Option<Tick> {
        let interval = last.interval.as_secs_f64();
        let since = now.saturating_duration_since(last.at).as_secs_f64();
        let count = (since / interval).round();
        let off = count.mul_add(-interval, since);
        // After a pause the rhythm is not known well enough to go by.
        if !(1.0..=32.0).contains(&count) || off.abs() > interval / 4.0 {
            return None;
        }
        let named = self.named.as_secs_f64();
        let interval = (off / count / 64.0 + interval).clamp(named * 0.97, named * 1.03);
        Some(Tick {
            at: last.at + Duration::from_secs_f64(since - off * 7.0 / 8.0),
            interval: Duration::from_secs_f64(interval),
        })
    }
}

/// The last refresh there was, for a frame that is drawn at any time.
#[derive(Clone)]
pub struct LastTick(Arc<Mutex<Tick>>);

impl LastTick {
    pub fn new() -> Self {
        Self(Arc::new(Mutex::new(Tick {
            at: Instant::now(),
            interval: USUAL,
        })))
    }

    pub fn set(&self, tick: Tick) {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = tick;
    }

    pub fn next(&self) -> Refresh {
        let tick = *self.0.lock().unwrap_or_else(PoisonError::into_inner);
        tick.next_after(Instant::now())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_next_refresh_is_counted_from_the_last_one() {
        let at = Instant::now();
        let ms = Duration::from_millis;
        let tick = Tick {
            at,
            interval: ms(10),
        };
        assert_eq!(tick.next_after(at).shown_at, at + ms(10));
        assert_eq!(tick.next_after(at + ms(9)).shown_at, at + ms(10));
        assert_eq!(tick.next_after(at + ms(73)).shown_at, at + ms(80));
    }

    #[test]
    fn a_late_wake_hardly_moves_the_rhythm() {
        let start = Instant::now();
        let real = Duration::from_secs_f64(1.0 / 59.94);
        // Windows names 59.94 Hz as 59.
        let mut rhythm = Rhythm::new(Duration::from_secs(1) / 59);
        let mut worst = Duration::ZERO;
        for refresh in 0..2000_u32 {
            let due = start + real * refresh;
            let late = Duration::from_micros(if refresh % 50 == 49 { 1500 } else { 40 });
            let tick = rhythm.woken(due + late);
            if refresh > 1000 {
                worst = worst.max(tick.at.duration_since(due));
                assert!(tick.interval.abs_diff(real) < Duration::from_micros(40));
            }
        }
        assert!(worst < Duration::from_micros(400), "{worst:?}");
    }

    #[test]
    fn a_rhythm_starts_anew_after_a_pause() {
        let start = Instant::now();
        let ms = Duration::from_millis;
        let mut rhythm = Rhythm::new(ms(7));
        rhythm.woken(start);
        assert_eq!(rhythm.woken(start + ms(703)).at, start + ms(703));
    }
}
