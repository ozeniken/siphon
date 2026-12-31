//! The refreshes as Windows' compositor keeps them.
//!
//! Its clock runs at the pace of one display, seen to be the main and fastest one.
//! A window on a slower one is looked at more often than it needs, which costs next
//! to nothing: only a new picture is presented.

use std::sync::Arc;
use std::time::Duration;
use std::time::Instant;

use windows::Win32::Foundation::HWND;
use windows::Win32::Graphics::DirectComposition::DCompositionWaitForCompositorClock;
use windows::Win32::Graphics::Dwm::DWM_TIMING_INFO;
use windows::Win32::Graphics::Dwm::DwmGetCompositionTimingInfo;
use windows::Win32::System::Performance::QueryPerformanceCounter;
use windows::Win32::System::Performance::QueryPerformanceFrequency;
use zgui::platform::Surface;

use super::Tick;
use super::USUAL;

/// How long a wait lasts when no refresh comes, as with the display asleep.
const TIMEOUT_MS: u32 = 100;
/// What the wait returns after that.
const WAIT_TIMEOUT: u32 = 258;

/// Waits for the refreshes of the display.
pub struct Display {
    /// Counts of the performance counter in a second.
    frequency: u64,
    interval: Duration,
}

impl Display {
    pub fn new(_surface: &Arc<dyn Surface>) -> Self {
        let mut frequency = 0;
        // SAFETY: writes the local it is given. It cannot fail since Windows XP.
        let _ = unsafe { QueryPerformanceFrequency(&raw mut frequency) };
        Self {
            frequency: u64::try_from(frequency).unwrap_or(0).max(1),
            interval: USUAL,
        }
    }

    /// Returns right after the next refresh, or after [`TIMEOUT_MS`] if there is
    /// none.
    pub fn wait(&mut self) -> Tick {
        // SAFETY: a plain wait.
        let result = unsafe { DCompositionWaitForCompositorClock(None, TIMEOUT_MS) };
        // No handles were given, so 0 is the clock. With the display off the call
        // fails at once, and must not spin.
        if result != 0 && result != WAIT_TIMEOUT {
            std::thread::sleep(Duration::from_millis(u64::from(TIMEOUT_MS)));
        }
        let at = (result == 0).then(|| self.passed()).flatten();
        Tick {
            at: at.unwrap_or_else(Instant::now),
            interval: self.interval,
        }
    }

    /// The refresh that just passed. Also takes over how often they come.
    ///
    /// DWM names the one of the last frame it composed: one to come while it is
    /// busy, or one long past while nothing on screen changes. All of them are
    /// whole periods from it.
    fn passed(&mut self) -> Option<Instant> {
        let mut info = DWM_TIMING_INFO {
            cbSize: size_of::<DWM_TIMING_INFO>() as u32,
            ..Default::default()
        };
        // SAFETY: writes the local it is given; since Windows 8.1 it takes no window.
        unsafe { DwmGetCompositionTimingInfo(HWND::default(), &raw mut info) }.ok()?;
        let now = Instant::now();
        let mut counter = 0;
        // SAFETY: writes the local it is given.
        unsafe { QueryPerformanceCounter(&raw mut counter) }.ok()?;
        let vblank = info.qpcVBlank.cast_signed();
        let period = info.qpcRefreshPeriod.cast_signed();
        if vblank == 0 || period <= 0 {
            return None;
        }
        self.interval = self.duration(period);
        // A wake may come a moment before the refresh it is for.
        let early = period / 8;
        let since = (counter - vblank + early).rem_euclid(period) - early;
        if since < 0 {
            now.checked_add(self.duration(since))
        } else {
            now.checked_sub(self.duration(since))
        }
    }

    fn duration(&self, counts: i64) -> Duration {
        let nanos = u128::from(counts.unsigned_abs()) * 1_000_000_000 / u128::from(self.frequency);
        Duration::from_nanos(nanos as u64)
    }
}
