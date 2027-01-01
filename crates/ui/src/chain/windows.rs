//! Which chain a Windows window presents with: the composition swapchain, or
//! the Vulkan one where that is unavailable, and for a while after it has failed.

use std::ffi::c_void;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;
use std::time::Instant;

use raw_window_handle::HasWindowHandle as _;
use raw_window_handle::RawWindowHandle;
use tracing::info;
use tracing::warn;
use windows::Win32::Foundation::HWND;
use windows::Win32::UI::WindowsAndMessaging::IsIconic;
use zgui::platform::GpuSurface;
use zgui::platform::Surface;
use zgui_render_wgpu::Gpu;

use super::Acquired;
use super::StandIn;
use super::Wait;
use super::composition::Composition;
use super::corners::Corners;
use super::display::Watch;
use super::drags::Drags;
use super::drags::dragging;
use super::note_stand_in;
use super::wsi;
use crate::placebo::Placebo;

/// How long the Vulkan chain stands in after the first failure of the composition
/// swapchain. Every further one doubles it, [`LONGEST`] times at most.
const STAND_IN: Duration = Duration::from_secs(1);
const LONGEST: u32 = 9;
/// How long it has to work for its earlier failures not to count any more.
const STEADY: Duration = Duration::from_secs(300);

fn window(gpu_surface: &Arc<dyn GpuSurface>) -> Option<HWND> {
    let RawWindowHandle::Win32(window) = gpu_surface.window_handle().ok()?.as_raw() else {
        return None;
    };
    Some(HWND(window.hwnd.get() as *mut c_void))
}

enum Backend {
    Composition(Box<Composition>),
    Vulkan(wsi::Chain),
    /// Between the two, or after the second also failed.
    None,
}

pub struct Chain {
    backend: Backend,
    gpu: Arc<Gpu>,
    placebo: Rc<Placebo>,
    surface: Arc<dyn Surface>,
    gpu_surface: Arc<dyn GpuSurface>,
    display: Rc<crate::settings::Display>,
    size: (u32, u32),
    /// How often the composition swapchain has failed without working for
    /// [`STEADY`] in between.
    failures: u32,
    /// Since when it has worked, while it does.
    working: Option<Instant>,
    /// When to go back to it.
    back_at: Option<Instant>,
    window: Option<HWND>,
    /// The window's own, so they outlive a change of backend.
    _corners: Option<Corners>,
    _drags: Option<Drags>,
    _watch: Option<Watch>,
}

impl Chain {
    pub fn new(
        gpu: &Arc<Gpu>,
        placebo: &Rc<Placebo>,
        surface: &Arc<dyn Surface>,
        gpu_surface: &Arc<dyn GpuSurface>,
        width: u32,
        height: u32,
        display: &Rc<crate::settings::Display>,
    ) -> eros::Result<Self> {
        let window = window(gpu_surface);
        if let Some(window) = window {
            crate::tray::set_window_icon(window.0);
        }
        let mut this = Self {
            backend: Backend::None,
            gpu: Arc::clone(gpu),
            placebo: Rc::clone(placebo),
            surface: Arc::clone(surface),
            gpu_surface: Arc::clone(gpu_surface),
            display: Rc::clone(display),
            size: (width, height),
            failures: 0,
            working: None,
            back_at: None,
            window,
            _corners: window.map(Corners::round),
            _drags: window.map(Drags::watch),
            // Before a backend, which picks its format by it.
            _watch: window.map(|window| Watch::new(window, Arc::clone(surface))),
        };
        // SIPHON_PRESENT=vulkan: the Vulkan chain, to compare the two.
        if std::env::var_os("SIPHON_PRESENT").is_none_or(|value| value != "vulkan") {
            match this.composition() {
                Ok(chain) => {
                    this.backend = chain;
                    this.working = Some(Instant::now());
                    return Ok(this);
                }
                Err(error) => {
                    info!(target: "ui", "no composition swapchain, using Vulkan's: {error:?}");
                    note_stand_in(StandIn::Now);
                }
            }
        }
        this.backend = Backend::Vulkan(this.vulkan()?);
        Ok(this)
    }

    fn composition(&self) -> eros::Result<Backend> {
        Composition::new(
            &self.placebo,
            &self.surface,
            &self.gpu_surface,
            self.size.0,
            self.size.1,
            &self.display,
        )
        .map(|chain| Backend::Composition(Box::new(chain)))
    }

    fn vulkan(&self) -> eros::Result<wsi::Chain> {
        wsi::Chain::new(
            &self.gpu,
            &self.placebo,
            &self.surface,
            &self.gpu_surface,
            self.size.0,
            self.size.1,
            &self.display,
        )
    }

    pub fn hdr(&self) -> bool {
        match &self.backend {
            Backend::Composition(chain) => chain.hdr(),
            Backend::Vulkan(chain) => chain.hdr(),
            Backend::None => false,
        }
    }

    /// Puts the Vulkan chain in the place of a composition swapchain that has
    /// failed. Resizes are only in step with the window on the latter, so it comes
    /// back after a while.
    fn stand_in(&mut self) {
        let working = self.working.take();
        if working.is_some_and(|since| since.elapsed() >= STEADY) {
            self.failures = 0;
        }
        self.back_at = Some(Instant::now() + STAND_IN * (1 << self.failures.min(LONGEST)));
        self.failures += 1;
        note_stand_in(StandIn::Now);
        // The window has to be free of the old chain first.
        self.backend = Backend::None;
        match self.vulkan() {
            Ok(chain) => self.backend = Backend::Vulkan(chain),
            Err(error) => warn!(target: "ui", "no Vulkan swapchain either: {error:?}"),
        }
    }

    fn come_back(&mut self) {
        self.back_at = None;
        self.backend = Backend::None;
        match self.composition() {
            Ok(chain) => {
                self.backend = chain;
                self.working = Some(Instant::now());
                if super::stand_in() == StandIn::Now {
                    note_stand_in(StandIn::Over);
                }
            }
            Err(error) => {
                warn!(target: "ui", "composition swapchain: still not working: {error}");
                self.stand_in();
            }
        }
    }

    /// Whether it is time for the composition swapchain to come back, which the
    /// next frame of the interface does.
    pub fn wants_frame(&self) -> bool {
        self.back_at.is_some_and(|at| Instant::now() >= at) && !dragging() && !self.is_minimized()
    }

    /// Follows the display before a frame is acquired, and changes the chain when
    /// the composition swapchain has failed or is to be tried again.
    pub fn apply_display(&mut self) {
        if matches!(&self.backend, Backend::Composition(chain) if chain.failed()) {
            self.stand_in();
        } else if self.wants_frame() {
            self.come_back();
        }
        match &mut self.backend {
            Backend::Composition(chain) => chain.apply_display(),
            Backend::Vulkan(chain) => chain.apply_display(),
            Backend::None => {}
        }
    }

    pub fn declare(&self, width: u32, height: u32, scale: f32) {
        if let Backend::Vulkan(chain) = &self.backend {
            chain.declare(width, height, scale);
        }
    }

    pub fn configure(&mut self, ui: (u32, u32)) -> (u32, u32) {
        self.size = match &mut self.backend {
            Backend::Composition(chain) => chain.configure(ui),
            Backend::Vulkan(chain) => chain.configure(ui),
            Backend::None => ui,
        };
        self.size
    }

    /// Whether nothing of the window can be seen because it is minimized.
    pub fn is_minimized(&self) -> bool {
        // SAFETY: a plain query, which also takes the handle of a closed window.
        self.window
            .is_some_and(|window| unsafe { IsIconic(window) }.as_bool())
    }

    /// Whether a step of a resize is not on screen yet. No other frame may come
    /// between.
    pub fn is_stepping(&self) -> bool {
        matches!(&self.backend, Backend::Composition(chain) if chain.is_stepping())
    }

    /// Whether the size of the window is being dragged.
    pub fn is_resizing(&self) -> bool {
        match &self.backend {
            Backend::Composition(chain) => chain.is_resizing(),
            Backend::Vulkan(chain) => chain.is_resizing(),
            Backend::None => false,
        }
    }

    pub fn begin(&self, wait: Wait) -> Option<Acquired> {
        match &self.backend {
            Backend::Composition(chain) => chain.begin(wait),
            Backend::Vulkan(chain) => chain.begin(wait),
            Backend::None => None,
        }
    }

    pub fn end(&self, width: u32, height: u32, scale: f64, wait: Wait) -> bool {
        match &self.backend {
            Backend::Composition(chain) => chain.end(width, height, scale, wait),
            Backend::Vulkan(chain) => chain.end(width, height, scale, wait),
            Backend::None => false,
        }
    }
}
