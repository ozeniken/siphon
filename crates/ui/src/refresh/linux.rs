//! The refreshes as a Wayland compositor reports them.

use std::sync::Arc;
use std::time::Duration;
use std::time::Instant;

use zgui::platform::Surface;

use super::Tick;
use super::USUAL;

/// The window whose display is waited for.
pub struct Window(Arc<dyn Surface>);

impl Window {
    pub fn of(surface: &Arc<dyn Surface>) -> Self {
        Self(Arc::clone(surface))
    }
}

/// Waits for the refreshes of the display a window is on.
///
/// The compositor says when it last showed a frame and how often it does, which
/// is enough to know when the next refresh is without asking for one.
pub struct Display {
    surface: Arc<dyn Surface>,
    last: Instant,
}

impl Display {
    pub fn new(window: &Window) -> Self {
        Self {
            surface: Arc::clone(&window.0),
            last: Instant::now(),
        }
    }

    /// Returns right after the next refresh.
    pub fn wait(&mut self) -> Tick {
        let timing = self.surface.presentation_timing();
        let interval = timing
            .and_then(|timing| timing.interval)
            .or_else(|| {
                let rate = self.surface.refresh_rate_millihertz()?;
                Some(Duration::from_secs_f64(1000.0 / f64::from(rate)))
            })
            .filter(|interval| *interval >= Duration::from_millis(1))
            .unwrap_or(USUAL);
        let now = Instant::now();
        let mut next = timing
            .and_then(|timing| timing.refresh_after(now))
            .unwrap_or_else(|| {
                let last = Tick {
                    at: self.last,
                    interval,
                };
                last.next_after(now).shown_at
            });
        // The prediction moves a little, and must not give one refresh twice.
        if next < self.last + interval / 2 {
            next += interval;
        }
        std::thread::sleep(next.saturating_duration_since(now));
        self.last = next;
        Tick { at: next, interval }
    }
}
