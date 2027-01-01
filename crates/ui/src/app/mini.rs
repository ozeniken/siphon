//! The mini player: the same window, made small and kept above the others, with
//! nothing in it but the focused stream.

use std::cell::Cell;
use std::cell::RefCell;
use std::rc::Rc;
use std::time::Duration;

use siphon_shared::settings::ClientSettings;
use siphon_shared::settings::MiniFrame;
use zgui::platform::MonitorInfo;
use zgui::prelude::*;
use zgui::reactive::LocalStorage;
use zgui::reactive::RwSignal;
use zgui::reactive::Signal;
use zgui::view::TimeoutHandle;

/// The smallest the main window gets, in CSS pixels.
pub(super) const WINDOW_MIN: (f32, f32) = (840.0, 560.0);

/// The smallest the mini player gets. The narrower it is, the fewer controls it
/// shows.
const MINI_MIN: (f32, f32) = (160.0, 90.0);

/// How wide it opens the first time.
const MINI_WIDTH: u16 = 480;

/// How far it opens from the right and the bottom of the screen the first time.
/// The second leaves room for a taskbar.
const MARGIN: (f32, f32) = (24.0, 72.0);

/// How long a window takes to have its normal size back after it was maximized,
/// full screen or the mini player. A Wayland compositor may answer late, and its
/// answer replaces a size that was asked for before it.
const RESTORE: Duration = Duration::from_millis(if cfg!(windows) { 100 } else { 300 });

/// How long a resize rests before the window gets the shape of the video, where
/// it did not keep it on the way.
const SETTLE: Duration = Duration::from_millis(200);

/// How far the pointer goes with the button down before that is a drag.
const DRAG_SLOP: f32 = 4.0;

/// The 16:9 size for a window resized from `was` to `now`, by the side that
/// changed more. `None` when it has that shape already.
fn shaped(was: (f32, f32), now: (f32, f32)) -> Option<(f32, f32)> {
    let (width, height) = now;
    // A drag on Windows adds a pixel below the window (`chain/composition.rs`).
    if width.mul_add(-9.0 / 16.0, height).abs() < 2.5 {
        return None;
    }
    let by_width = (width - was.0).abs() * 9.0 >= (height - was.1).abs() * 16.0;
    let width = if by_width { width } else { height * 16.0 / 9.0 };
    let width = width.max(MINI_MIN.0);
    Some((width, width * 9.0 / 16.0))
}

/// What the window goes back to.
#[derive(Clone, Copy)]
struct Before {
    size: (f32, f32),
    /// In physical pixels. `None` where the desktop places windows itself.
    position: Option<(i32, i32)>,
    maximized: bool,
}

/// An area of the desktop, in physical pixels.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Area {
    x: f32,
    y: f32,
    width: f32,
    height: f32,
}

impl Area {
    fn center_in(self, screen: &Self) -> bool {
        let x = self.width.mul_add(0.5, self.x);
        let y = self.height.mul_add(0.5, self.y);
        (screen.x..screen.x + screen.width).contains(&x)
            && (screen.y..screen.y + screen.height).contains(&y)
    }
}

impl From<&MonitorInfo> for Area {
    fn from(monitor: &MonitorInfo) -> Self {
        Self {
            x: monitor.position.x.0,
            y: monitor.position.y.0,
            width: monitor.size.width.0,
            height: monitor.size.height.0,
        }
    }
}

/// Where a mini player of `size` physical pixels goes: where it was, as long as
/// that is still on a screen, or else the bottom right of the screen that shows
/// `window`.
fn place(
    was: Option<(i32, i32)>,
    size: (f32, f32),
    scale: f32,
    window: Area,
    screens: &[Area],
) -> Option<(i32, i32)> {
    let (width, height) = size;
    let visible = |&(x, y): &(i32, i32)| {
        let area = Area {
            x: x as f32,
            y: y as f32,
            width,
            height,
        };
        screens.iter().any(|screen| area.center_in(screen))
    };
    was.filter(visible).or_else(|| {
        let screen = screens
            .iter()
            .find(|screen| window.center_in(screen))
            .or_else(|| screens.first())?;
        let x = MARGIN.0.mul_add(-scale, screen.x + screen.width - width);
        let y = MARGIN.1.mul_add(-scale, screen.y + screen.height - height);
        Some((x.max(screen.x) as i32, y.max(screen.y) as i32))
    })
}

/// Where the window is, in physical pixels: a CSS position means something else
/// on a screen with another scale.
fn position_of(window: &WindowHandle) -> Option<(i32, i32)> {
    let scale = window.scale().get_untracked();
    let at = window.position()?;
    Some((
        (at.x.0 * scale).round() as i32,
        (at.y.0 * scale).round() as i32,
    ))
}

fn move_to(window: &WindowHandle, (x, y): (i32, i32)) {
    let scale = window.scale().get_untracked();
    window.set_position(x as f32 / scale, y as f32 / scale);
}

#[derive(Clone)]
pub(super) struct MiniPlayer {
    on: RwSignal<bool, LocalStorage>,
    before: Rc<Cell<Option<Before>>>,
    /// Where the button went down on the picture, until it moves the window.
    pressed: Rc<Cell<Option<(f32, f32)>>>,
    /// The last size that had the shape of the video.
    shape: Rc<Cell<(f32, f32)>>,
    settle: Rc<RefCell<Option<TimeoutHandle>>>,
    monitors: Option<Signal<Vec<MonitorInfo>>>,
    /// The window's own clock. A timer that a button starts by itself is dropped
    /// with the button, and the mini player has no button for itself.
    timers: Option<Timers>,
    settings: RwSignal<ClientSettings, LocalStorage>,
}

impl MiniPlayer {
    pub(super) fn new(settings: RwSignal<ClientSettings, LocalStorage>) -> Self {
        Self {
            on: RwSignal::new_local(false),
            before: Rc::new(Cell::new(None)),
            pressed: Rc::new(Cell::new(None)),
            shape: Rc::new(Cell::new(MINI_MIN)),
            settle: Rc::new(RefCell::new(None)),
            monitors: try_use_monitors(),
            timers: Timers::current(),
            settings,
        }
    }

    /// Whether the window is the mini player now.
    pub(super) const fn on(&self) -> RwSignal<bool, LocalStorage> {
        self.on
    }

    /// Makes the window the mini player. `restore_maximized` says that a window
    /// in full screen was maximized before.
    pub(super) fn enter(&self, window: &WindowHandle, restore_maximized: bool) {
        if self.on.get_untracked() {
            return;
        }
        let maximized = restore_maximized || window.maximized().get_untracked();
        let fullscreen = window.fullscreen().get_untracked().is_some();
        self.on.set(true);
        if !maximized && !fullscreen {
            self.shrink(window, false);
            return;
        }
        if fullscreen {
            window.set_fullscreen(None);
        }
        if window.maximized().get_untracked() {
            window.set_maximized(false);
        }
        // The size to go back to is only known once it has it.
        self.once_restored({
            let mini = self.clone();
            let window = window.clone();
            move || mini.shrink(&window, maximized)
        });
    }

    /// Runs `callback` once the window has had time to take its normal size.
    pub(super) fn once_restored(&self, callback: impl FnOnce() + 'static) {
        if let Some(timers) = &self.timers {
            std::mem::forget(timers.set_timeout(RESTORE, callback));
        }
    }

    fn shrink(&self, window: &WindowHandle, maximized: bool) {
        if !self.on.get_untracked() || self.before.get().is_some() {
            return;
        }
        let size = window.size().get_untracked();
        let position = position_of(window);
        self.before.set(Some(Before {
            size: (size.width.0, size.height.0),
            position,
            maximized,
        }));

        let saved = self.settings.with_untracked(|settings| settings.mini);
        let width = f32::from(saved.map_or(MINI_WIDTH, |frame| frame.width)).max(MINI_MIN.0);
        let height = width * 9.0 / 16.0;
        self.shape.set((width, height));
        crate::chain::keep_shape(true);
        let scale = window.scale().get_untracked();
        window.set_min_size(Some(MINI_MIN));
        // The size first: moved to a screen with another scale, a window keeps
        // its size in CSS pixels.
        window.request_size(width, height);
        if let (Some((x, y)), Some(monitors)) = (position, self.monitors) {
            let screens: Vec<Area> =
                monitors.with_untracked(|monitors| monitors.iter().map(Area::from).collect());
            let window_area = Area {
                x: x as f32,
                y: y as f32,
                width: size.width.0 * scale,
                height: size.height.0 * scale,
            };
            let at = place(
                saved.and_then(|frame| frame.position),
                (width * scale, height * scale),
                scale,
                window_area,
                &screens,
            );
            if let Some(at) = at {
                move_to(window, at);
            }
        }
        window.set_level(WindowLevel::AlwaysOnTop);
    }

    /// Makes it the full window again.
    pub(super) fn leave(&self, window: &WindowHandle) {
        if self.restore(window) {
            window.set_maximized(true);
        }
    }

    /// Gives the window its normal size and place back, and remembers those of
    /// the mini player. Returns whether the window was maximized before.
    pub(super) fn restore(&self, window: &WindowHandle) -> bool {
        if !self.on.get_untracked() {
            return false;
        }
        self.on.set(false);
        self.pressed.set(None);
        self.settle.take();
        crate::chain::keep_shape(false);
        let Some(before) = self.before.take() else {
            return false;
        };
        let size = window.size().get_untracked();
        let frame = MiniFrame {
            position: position_of(window),
            width: size.width.0.round() as u16,
            height: size.height.0.round() as u16,
        };
        if self.settings.with_untracked(|settings| settings.mini) != Some(frame) {
            crate::settings::update(self.settings, |settings| settings.mini = Some(frame));
        }

        window.set_level(WindowLevel::Normal);
        window.request_size(before.size.0, before.size.1);
        window.set_min_size(Some(WINDOW_MIN));
        if let Some(at) = before.position {
            move_to(window, at);
        }
        before.maximized
    }

    /// Gives the mini player the shape of the video again after it was resized
    /// to `size` in one step, as when it is snapped to an edge. Only on Windows:
    /// a Wayland compositor may still be resizing the window, and the two sizes
    /// then replace each other without end.
    pub(super) fn resized(&self, window: &WindowHandle, size: (f32, f32)) {
        self.settle.take();
        if !cfg!(windows) || self.before.get().is_none() {
            return;
        }
        let Some((width, height)) = shaped(self.shape.get(), size) else {
            self.shape.set(size);
            return;
        };
        let on = self.on;
        let window = window.clone();
        let correct = move || {
            if on.get_untracked() {
                window.request_size(width, height);
            }
        };
        let timers = self.timers.as_ref();
        self.settle
            .replace(timers.map(|timers| timers.set_timeout(SETTLE, correct)));
    }

    /// Notes a press on the picture, which may become a drag.
    pub(super) fn press(&self, ev: &EventCx<'_, events::PointerDown>) {
        let primary = ev.button == Some(PointerButton::Primary) && ev.primary;
        if primary && self.on.get_untracked() {
            self.pressed.set(Some((ev.position.x.0, ev.position.y.0)));
        }
    }

    /// Moves the window once a press on the picture has gone far enough. Before
    /// that it may still be a click.
    pub(super) fn drag(&self, ev: &EventCx<'_, events::PointerMove>, window: &WindowHandle) {
        let Some((x, y)) = self.pressed.get() else {
            return;
        };
        if (ev.position.x.0 - x).hypot(ev.position.y.0 - y) >= DRAG_SLOP {
            self.pressed.set(None);
            window.begin_move_drag();
        }
    }

    pub(super) fn release(&self) {
        self.pressed.set(None);
    }
}

pub(super) const ICON_MINI: &str = r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24"><path d="M21 10V6a2 2 0 0 0-2-2H5a2 2 0 0 0-2 2v11a2 2 0 0 0 2 2h4" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" fill="none"/><path d="M13 13h8v7h-8z" stroke="currentColor" stroke-width="2" stroke-linejoin="round" fill="currentColor"/></svg>"#;
pub(super) const ICON_MINI_LEAVE: &str = r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24"><path d="M9 4H4v5M4 4l7 7M15 20h5v-5M20 20l-7-7" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" fill="none"/></svg>"#;

#[cfg(test)]
mod tests {
    use super::*;

    const SCREENS: [Area; 2] = [
        Area {
            x: 0.0,
            y: 0.0,
            width: 1920.0,
            height: 1080.0,
        },
        Area {
            x: 1920.0,
            y: 0.0,
            width: 3840.0,
            height: 2160.0,
        },
    ];

    fn window_at(x: f32) -> Area {
        Area {
            x,
            y: 100.0,
            width: 1280.0,
            height: 720.0,
        }
    }

    #[test]
    fn the_first_time_it_opens_in_the_corner_of_the_screen_the_window_is_on() {
        let at = |x, scale| {
            let size = (480.0 * scale, 270.0 * scale);
            place(None, size, scale, window_at(x), &SCREENS)
        };
        assert_eq!(at(100.0, 1.0), Some((1416, 738)));
        assert_eq!(at(2500.0, 2.0), Some((4752, 1476)));
        assert_eq!(at(-9000.0, 1.0), Some((1416, 738)), "on no screen");
        assert_eq!(place(None, (480.0, 270.0), 1.0, window_at(0.0), &[]), None);
    }

    #[test]
    fn a_resize_ends_in_the_shape_of_the_video() {
        let was = (480.0, 270.0);
        assert_eq!(shaped(was, (640.0, 360.0)), None);
        assert_eq!(shaped(was, (640.0, 270.0)), Some((640.0, 360.0)));
        assert_eq!(shaped(was, (480.0, 360.0)), Some((640.0, 360.0)));
        assert_eq!(shaped(was, (320.0, 270.0)), Some((320.0, 180.0)));
    }

    #[test]
    fn it_opens_where_it_was_unless_that_screen_is_gone() {
        let at = |screens| {
            let was = Some((2000, 50));
            place(was, (480.0, 270.0), 1.0, window_at(0.0), screens)
        };
        assert_eq!(at(&SCREENS), Some((2000, 50)));
        assert_eq!(at(&SCREENS[..1]), Some((1416, 738)));
    }
}
