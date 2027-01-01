//! Full screen for one video or for all of them, and the mini player.

use zgui::prelude::*;

use crate::app::wall::Wall;

/// Puts the window in full screen or takes it out.
///
/// On Windows a maximized window keeps the size of the work area while it is
/// full screen, which leaves the taskbar's strip uncovered. So it is restored
/// first, and maximized again on the way out.
fn toggle_fullscreen(window: &WindowHandle, wall: &Wall) {
    if wall.screen.mini.on().get_untracked() {
        wall.screen
            .restore_maximized
            .set(wall.screen.mini.restore(window));
        // Leaving full screen goes back to the size the window has now, so it
        // needs its normal one first.
        wall.screen.mini.once_restored({
            let window = window.clone();
            move || window.set_fullscreen(Some(FullscreenMode::Borderless))
        });
        return;
    }
    if window.fullscreen().get_untracked().is_some() {
        window.set_fullscreen(None);
        if wall.screen.restore_maximized.take() {
            window.set_maximized(true);
        }
    } else {
        if cfg!(windows) && window.maximized().get_untracked() {
            wall.screen.restore_maximized.set(true);
            window.set_maximized(false);
        }
        window.set_fullscreen(Some(FullscreenMode::Borderless));
    }
}

/// Has one video fill the screen, or gives the screen back to what had it before:
/// the whole wall, or the window.
pub(super) fn toggle_fill(window: &WindowHandle, wall: &Wall, id: u64) {
    if window.fullscreen().get_untracked().is_none() {
        wall.screen.filled.set(Some(id));
        wall.screen.back_to_all.set(false);
        toggle_fullscreen(window, wall);
    } else if wall.screen.filled.get_untracked() == Some(id) {
        leave_fullscreen(window, wall);
    } else {
        wall.screen.filled.set(Some(id));
        wall.screen.back_to_all.set(true);
    }
}

/// Goes one step out of full screen: from one video to the wall that filled the
/// screen before it, or else to the window.
pub(in crate::app) fn leave_fullscreen(window: &WindowHandle, wall: &Wall) {
    if wall.screen.filled.get_untracked().is_some() && wall.screen.back_to_all.take() {
        wall.screen.filled.set(None);
    } else {
        toggle_fullscreen(window, wall);
    }
}

/// Has the whole wall fill the screen, or takes it out of full screen.
pub(super) fn toggle_wall_fullscreen(window: &WindowHandle, wall: &Wall) {
    if window.fullscreen().get_untracked().is_some() && wall.screen.filled.get_untracked().is_some()
    {
        wall.screen.filled.set(None);
    } else {
        toggle_fullscreen(window, wall);
    }
}

/// Makes the window the mini player of a stream, or gives it its size back.
pub(super) fn toggle_mini(window: &WindowHandle, wall: &Wall, id: u64) {
    if wall.screen.mini.on().get_untracked() {
        wall.screen.mini.leave(window);
    } else {
        wall.screen.mini_stream.set(Some(id));
        wall.screen
            .mini
            .enter(window, wall.screen.restore_maximized.take());
    }
}
