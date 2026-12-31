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

#[cfg(windows)]
pub use self::windows::Display;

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
}
