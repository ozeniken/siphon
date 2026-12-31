//! The refreshes of the monitor the window is on.
//!
//! Each monitor has its own, and a full screen window is shown at exactly those.
//! Windows' compositor clock is no use for that: it runs at the pace of one
//! monitor, the fastest one, wherever the window is.

use std::ffi::c_void;
use std::sync::Arc;
use std::time::Duration;
use std::time::Instant;

use raw_window_handle::HasWindowHandle as _;
use raw_window_handle::RawWindowHandle;
use tracing::info;
use windows::Win32::Foundation::HWND;
use windows::Win32::Graphics::DirectComposition::DCompositionWaitForCompositorClock;
use windows::Win32::Graphics::Dwm::DWM_TIMING_INFO;
use windows::Win32::Graphics::Dwm::DwmGetCompositionTimingInfo;
use windows::Win32::Graphics::Dxgi::CreateDXGIFactory1;
use windows::Win32::Graphics::Dxgi::IDXGIFactory1;
use windows::Win32::Graphics::Dxgi::IDXGIOutput;
use windows::Win32::Graphics::Gdi::DEVMODEW;
use windows::Win32::Graphics::Gdi::ENUM_CURRENT_SETTINGS;
use windows::Win32::Graphics::Gdi::EnumDisplaySettingsW;
use windows::Win32::Graphics::Gdi::HMONITOR;
use windows::Win32::Graphics::Gdi::MONITOR_DEFAULTTONEAREST;
use windows::Win32::Graphics::Gdi::MonitorFromWindow;
use windows::core::PCWSTR;
use zgui::platform::Surface;

use super::Rhythm;
use super::Tick;
use super::USUAL;

/// How long a wait for the compositor lasts when no refresh comes, as with the
/// display asleep.
const TIMEOUT_MS: u32 = 100;
/// What that wait returns then.
const WAIT_TIMEOUT: u32 = 258;
/// How often the monitor is asked whether it still refreshes as often.
const LOOK: Duration = Duration::from_secs(1);

/// The window whose monitor is waited for.
pub struct Window(Option<isize>);

impl Window {
    /// Only the window's own thread is told its handle.
    pub fn of(surface: &Arc<dyn Surface>) -> Self {
        let handle = surface.gpu().and_then(|surface| {
            let handle = surface.window_handle().ok()?;
            Some(handle.as_raw())
        });
        Self(match handle {
            Some(RawWindowHandle::Win32(window)) => Some(window.hwnd.get()),
            _ => None,
        })
    }
}

/// Waits for the refreshes of the monitor the window is on.
pub struct Display {
    window: Option<HWND>,
    monitor: Option<Monitor>,
    looked: Instant,
    rhythm: Rhythm,
    /// When the last wait was over.
    woken: Instant,
    /// How many waits in a row were over at once.
    hasty: u32,
}

struct Monitor {
    handle: HMONITOR,
    /// Goes out of date when the monitors change.
    factory: IDXGIFactory1,
    /// Nothing if no graphics card has this monitor, as over Remote Desktop.
    output: Option<IDXGIOutput>,
}

impl Display {
    pub fn new(window: &Window) -> Self {
        let now = Instant::now();
        Self {
            window: window.0.map(|window| HWND(window as *mut c_void)),
            monitor: None,
            looked: now,
            rhythm: Rhythm::new(compositor_interval()),
            woken: now,
            hasty: 0,
        }
    }

    /// Returns right after the next refresh, or after [`TIMEOUT_MS`] if there is
    /// none.
    pub fn wait(&mut self) -> Tick {
        self.follow_window();
        let output = self
            .monitor
            .as_ref()
            .and_then(|monitor| monitor.output.as_ref());
        if let Some(output) = output {
            // SAFETY: a plain wait. It fails if the monitor has gone.
            if unsafe { output.WaitForVBlank() }.is_ok() {
                self.hold_back();
            } else {
                // Asked for again at the next look.
                self.monitor = None;
                self.rhythm = Rhythm::new(compositor_interval());
                wait_for_compositor();
            }
        } else {
            wait_for_compositor();
        }
        self.woken = Instant::now();
        self.rhythm.woken(self.woken)
    }

    /// With the monitor asleep the wait is over at once, and must not spin. One
    /// such wait may also just follow a late one.
    fn hold_back(&mut self) {
        let interval = self.rhythm.named;
        let since = self.woken.elapsed();
        if since >= interval / 2 {
            self.hasty = 0;
            return;
        }
        self.hasty += 1;
        if self.hasty > 1 {
            std::thread::sleep(interval.saturating_sub(since));
        }
    }

    /// Goes by the monitor the window is on now.
    fn follow_window(&mut self) {
        let Some(window) = self.window else {
            return;
        };
        // SAFETY: a plain query, which also takes the handle of a closed window.
        let handle = unsafe { MonitorFromWindow(window, MONITOR_DEFAULTTONEAREST) };
        let look = self.looked.elapsed() >= LOOK;
        let same = self.monitor.as_ref().is_some_and(|monitor| {
            monitor.handle == handle
                // SAFETY: a plain query.
                && (!look || unsafe { monitor.factory.IsCurrent() }.as_bool())
        });
        // Without a monitor it is looked for once a second, not at every refresh.
        if !look && (same || self.monitor.is_none() && self.rhythm.tick.is_some()) {
            return;
        }
        self.looked = Instant::now();
        if !same {
            self.monitor = Monitor::find(handle);
        }
        let interval = self
            .monitor
            .as_ref()
            .and_then(|monitor| monitor.output.as_ref())
            .and_then(interval_of)
            .unwrap_or_else(compositor_interval);
        if !same || interval != self.rhythm.named {
            self.rhythm = Rhythm::new(interval);
            info!(
                target: "ui",
                hz = 1.0 / interval.as_secs_f64(),
                own_clock = self.monitor.as_ref().is_some_and(|monitor| monitor.output.is_some()),
                "video follows this monitor"
            );
        }
    }
}

impl Monitor {
    fn find(handle: HMONITOR) -> Option<Self> {
        // SAFETY: plain creation.
        let factory: IDXGIFactory1 = unsafe { CreateDXGIFactory1() }.ok()?;
        let output = output_of(&factory, handle);
        Some(Self {
            handle,
            factory,
            output,
        })
    }
}

fn output_of(factory: &IDXGIFactory1, monitor: HMONITOR) -> Option<IDXGIOutput> {
    // SAFETY: a plain query, which fails past the last one.
    let adapters = (0..).map_while(|index| unsafe { factory.EnumAdapters1(index) }.ok());
    for adapter in adapters {
        // SAFETY: a plain query, which fails past the last one.
        let outputs = (0..).map_while(|index| unsafe { adapter.EnumOutputs(index) }.ok());
        for output in outputs {
            // SAFETY: a plain query.
            let description = unsafe { output.GetDesc() };
            if description.is_ok_and(|description| description.Monitor == monitor) {
                return Some(output);
            }
        }
    }
    None
}

fn interval_of(output: &IDXGIOutput) -> Option<Duration> {
    // SAFETY: a plain query.
    let description = unsafe { output.GetDesc() }.ok()?;
    let mut mode = DEVMODEW {
        dmSize: size_of::<DEVMODEW>() as u16,
        ..Default::default()
    };
    let name = PCWSTR(description.DeviceName.as_ptr());
    // SAFETY: the name ends in a zero, and `mode` says how large it is.
    let known = unsafe { EnumDisplaySettingsW(name, ENUM_CURRENT_SETTINGS, &raw mut mode) };
    // 0 and 1 stand for "whatever the hardware does".
    (known.as_bool() && mode.dmDisplayFrequency > 1)
        .then(|| Duration::from_secs(1) / mode.dmDisplayFrequency)
}

/// How often the compositor's clock ticks.
fn compositor_interval() -> Duration {
    let mut info = DWM_TIMING_INFO {
        cbSize: size_of::<DWM_TIMING_INFO>() as u32,
        ..Default::default()
    };
    // SAFETY: writes the local it is given; since Windows 8.1 it takes no window.
    let known = unsafe { DwmGetCompositionTimingInfo(HWND::default(), &raw mut info) };
    let rate = info.rateRefresh;
    if known.is_err() || rate.uiNumerator == 0 || rate.uiDenominator == 0 {
        return USUAL;
    }
    Duration::from_secs(1) * rate.uiDenominator / rate.uiNumerator
}

/// Waits for the clock of Windows' compositor, for want of a monitor's own.
fn wait_for_compositor() {
    // SAFETY: a plain wait.
    let result = unsafe { DCompositionWaitForCompositorClock(None, TIMEOUT_MS) };
    // No handles were given, so 0 is the clock. With the display off the call
    // fails at once, and must not spin.
    if result != 0 && result != WAIT_TIMEOUT {
        std::thread::sleep(Duration::from_millis(u64::from(TIMEOUT_MS)));
    }
}
