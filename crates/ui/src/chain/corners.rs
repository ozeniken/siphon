//! Windows 11's rounded corners, with the thin border and the shadow DWM draws
//! along with them. A window that has no system frame gets none of the three
//! unless it asks.
//!
//! DWM squares the corners itself while the window is maximized or snapped. It
//! does not in full screen, where the window is one without a frame that covers
//! the monitor, so the request is taken back there.

use std::ffi::c_void;

use tracing::info;
use tracing::warn;
use windows::Win32::Foundation::HWND;
use windows::Win32::Foundation::LPARAM;
use windows::Win32::Foundation::LRESULT;
use windows::Win32::Foundation::WPARAM;
use windows::Win32::Graphics::Dwm::DWMWA_WINDOW_CORNER_PREFERENCE;
use windows::Win32::Graphics::Dwm::DWMWCP_DEFAULT;
use windows::Win32::Graphics::Dwm::DWMWCP_ROUND;
use windows::Win32::Graphics::Dwm::DwmSetWindowAttribute;
use windows::Win32::UI::Shell::DefSubclassProc;
use windows::Win32::UI::Shell::RemoveWindowSubclass;
use windows::Win32::UI::Shell::SetWindowSubclass;
use windows::Win32::UI::WindowsAndMessaging::GWL_STYLE;
use windows::Win32::UI::WindowsAndMessaging::GetWindowLongW;
use windows::Win32::UI::WindowsAndMessaging::WM_STYLECHANGED;
use windows::Win32::UI::WindowsAndMessaging::WS_CAPTION;

/// The subclass slot this module owns on the window.
const SUBCLASS_ID: usize = 0x5152;

/// Rounds a window's corners for as long as this lives.
pub struct Corners(HWND);

impl Corners {
    /// Failure leaves the corners square and is only logged.
    pub fn round(hwnd: HWND) -> Self {
        if let Err(error) = apply(hwnd) {
            // Windows 10 has no such attribute, and square corners everywhere.
            info!(target: "ui", "no rounded window corners: {error}");
            return Self(hwnd);
        }
        // SAFETY: `hwnd` is the live ZGUI window and `style_proc` is a plain
        // `extern "system"` fn; the id is unique to this module.
        let installed = unsafe { SetWindowSubclass(hwnd, Some(style_proc), SUBCLASS_ID, 0) };
        if !installed.as_bool() {
            warn!(target: "ui", "corners: could not subclass the window for full screen");
        }
        Self(hwnd)
    }
}

impl Drop for Corners {
    fn drop(&mut self) {
        // SAFETY: the window `round` subclassed, with the same id. Removing one
        // that was never installed does nothing.
        let _ = unsafe { RemoveWindowSubclass(self.0, Some(style_proc), SUBCLASS_ID) };
    }
}

/// Asks for round corners, or in full screen for what DWM does unasked. The
/// toolkit takes the caption style off a full screen window and off no other.
fn apply(hwnd: HWND) -> windows::core::Result<()> {
    // SAFETY: `hwnd` is a live window handle.
    let style = unsafe { GetWindowLongW(hwnd, GWL_STYLE) }.cast_unsigned();
    let preference = if style & WS_CAPTION.0 == WS_CAPTION.0 {
        DWMWCP_ROUND
    } else {
        DWMWCP_DEFAULT
    };
    // SAFETY: the attribute takes exactly this type, which outlives the call.
    unsafe {
        DwmSetWindowAttribute(
            hwnd,
            DWMWA_WINDOW_CORNER_PREFERENCE,
            (&raw const preference).cast::<c_void>(),
            size_of_val(&preference) as u32,
        )
    }
}

unsafe extern "system" fn style_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _id: usize,
    _data: usize,
) -> LRESULT {
    if message == WM_STYLECHANGED
        && let Err(error) = apply(hwnd)
    {
        warn!(target: "ui", "corners: {error}");
    }
    // SAFETY: chained to the next procedure in the subclass chain.
    unsafe { DefSubclassProc(hwnd, message, wparam, lparam) }
}
