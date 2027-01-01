//! Drags of the window that this program starts and Windows carries out.
//!
//! The toolkit notes that a drag is on before it asks Windows for one, and
//! starts no other until it hears `WM_EXITSIZEMOVE`. Windows does not begin a
//! drag when the button is already up again, so that message never came, and the
//! window could not be moved or resized any more. It is made up for here.
//!
//! The mini player also keeps the shape of its video while it is resized.

use std::cell::Cell;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;

use tracing::warn;
use windows::Win32::Foundation::HWND;
use windows::Win32::Foundation::LPARAM;
use windows::Win32::Foundation::LRESULT;
use windows::Win32::Foundation::RECT;
use windows::Win32::Foundation::WPARAM;
use windows::Win32::UI::Shell::DefSubclassProc;
use windows::Win32::UI::Shell::RemoveWindowSubclass;
use windows::Win32::UI::Shell::SetWindowSubclass;
use windows::Win32::UI::WindowsAndMessaging::SendMessageW;
use windows::Win32::UI::WindowsAndMessaging::WM_ENTERSIZEMOVE;
use windows::Win32::UI::WindowsAndMessaging::WM_EXITSIZEMOVE;
use windows::Win32::UI::WindowsAndMessaging::WM_NCLBUTTONDOWN;
use windows::Win32::UI::WindowsAndMessaging::WM_SIZING;
use windows::Win32::UI::WindowsAndMessaging::WMSZ_BOTTOM;
use windows::Win32::UI::WindowsAndMessaging::WMSZ_BOTTOMLEFT;
use windows::Win32::UI::WindowsAndMessaging::WMSZ_LEFT;
use windows::Win32::UI::WindowsAndMessaging::WMSZ_RIGHT;
use windows::Win32::UI::WindowsAndMessaging::WMSZ_TOP;
use windows::Win32::UI::WindowsAndMessaging::WMSZ_TOPLEFT;
use windows::Win32::UI::WindowsAndMessaging::WMSZ_TOPRIGHT;

/// The subclass slot this module owns on the window.
const SUBCLASS_ID: usize = 0x5153;

/// Whether a resize keeps the window 16:9.
static KEEP_SHAPE: AtomicBool = AtomicBool::new(false);

thread_local! {
    /// Whether a drag has ended since the last press that asked for one. Only
    /// the window's thread has a use for it.
    static ENDED: Cell<bool> = const { Cell::new(false) };
    static DRAGGING: Cell<bool> = const { Cell::new(false) };
}

/// Whether the window is being moved or resized by hand.
pub fn dragging() -> bool {
    DRAGGING.get()
}

/// Makes every resize by hand keep the window 16:9, or stops that.
pub fn keep_shape(keep: bool) {
    KEEP_SHAPE.store(keep, Ordering::Relaxed);
}

/// Looks after a window's drags for as long as this lives.
pub struct Drags(HWND);

impl Drags {
    pub fn watch(hwnd: HWND) -> Self {
        // SAFETY: `hwnd` is the live ZGUI window and `drags_proc` is a plain
        // `extern "system"` fn; the id is unique to this module.
        let installed = unsafe { SetWindowSubclass(hwnd, Some(drags_proc), SUBCLASS_ID, 0) };
        if !installed.as_bool() {
            warn!(target: "ui", "drags: could not subclass the window");
        }
        Self(hwnd)
    }
}

impl Drop for Drags {
    fn drop(&mut self) {
        // SAFETY: the window `watch` subclassed, with the same id. Removing one
        // that was never installed does nothing.
        let _ = unsafe { RemoveWindowSubclass(self.0, Some(drags_proc), SUBCLASS_ID) };
    }
}

unsafe extern "system" fn drags_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _id: usize,
    _data: usize,
) -> LRESULT {
    match message {
        WM_NCLBUTTONDOWN => ENDED.set(false),
        WM_ENTERSIZEMOVE => DRAGGING.set(true),
        WM_EXITSIZEMOVE => {
            ENDED.set(true);
            DRAGGING.set(false);
        }
        _ => {}
    }
    // SAFETY: chained to the next procedure in the subclass chain.
    let result = unsafe { DefSubclassProc(hwnd, message, wparam, lparam) };
    match message {
        // Windows runs the whole drag inside this message.
        WM_NCLBUTTONDOWN if !ENDED.get() => {
            // SAFETY: a plain message without pointers to the live window.
            unsafe { SendMessageW(hwnd, WM_EXITSIZEMOVE, None, None) };
        }
        WM_SIZING if KEEP_SHAPE.load(Ordering::Relaxed) => {
            // SAFETY: `lparam` of this message is the rectangle being dragged,
            // which is there to be changed.
            let rect = unsafe { &mut *(lparam.0 as *mut RECT) };
            shape(rect, wparam.0 as u32);
            return LRESULT(1);
        }
        _ => {}
    }
    result
}

/// Makes `rect` 16:9 while `edge` is dragged. The opposite edge or corner stays
/// where it is.
const fn shape(rect: &mut RECT, edge: u32) {
    let width = rect.right - rect.left;
    let height = rect.bottom - rect.top;
    let by_width = match edge {
        WMSZ_LEFT | WMSZ_RIGHT => true,
        WMSZ_TOP | WMSZ_BOTTOM => false,
        // A corner follows the pointer in the direction it went further.
        _ => width * 9 >= height * 16,
    };
    let (width, height) = if by_width {
        (width, width * 9 / 16)
    } else {
        (height * 16 / 9, height)
    };
    if matches!(edge, WMSZ_LEFT | WMSZ_TOPLEFT | WMSZ_BOTTOMLEFT) {
        rect.left = rect.right - width;
    } else {
        rect.right = rect.left + width;
    }
    if matches!(edge, WMSZ_TOP | WMSZ_TOPLEFT | WMSZ_TOPRIGHT) {
        rect.top = rect.bottom - height;
    } else {
        rect.bottom = rect.top + height;
    }
}

#[cfg(test)]
mod tests {
    use windows::Win32::UI::WindowsAndMessaging::WMSZ_BOTTOMRIGHT;

    use super::*;

    #[test]
    fn a_resize_keeps_the_shape_and_the_opposite_side() {
        let shaped = |edge, left, top, right, bottom| {
            let mut rect = RECT {
                left,
                top,
                right,
                bottom,
            };
            shape(&mut rect, edge);
            (rect.left, rect.top, rect.right, rect.bottom)
        };
        assert_eq!(shaped(WMSZ_RIGHT, 0, 0, 640, 270), (0, 0, 640, 360));
        assert_eq!(shaped(WMSZ_LEFT, -160, 0, 480, 270), (-160, 0, 480, 360));
        assert_eq!(shaped(WMSZ_BOTTOM, 0, 0, 480, 360), (0, 0, 640, 360));
        assert_eq!(shaped(WMSZ_TOP, 0, -90, 480, 270), (0, -90, 640, 270));
        assert_eq!(shaped(WMSZ_BOTTOMRIGHT, 0, 0, 640, 300), (0, 0, 640, 360));
        assert_eq!(
            shaped(WMSZ_TOPLEFT, 0, -90, 480, 270),
            (-160, -90, 480, 270)
        );
    }
}
