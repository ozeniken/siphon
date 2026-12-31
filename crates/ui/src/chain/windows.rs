//! Which chain a Windows window presents with: the composition swapchain, or
//! the Vulkan one where that is unavailable or has failed.

use std::ffi::c_void;
use std::rc::Rc;
use std::sync::Arc;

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
use super::Wait;
use super::composition::Composition;
use super::corners::Corners;
use super::display::Watch;
use super::drags::Drags;
use super::wsi;
use crate::placebo::Placebo;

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
            window,
            _corners: window.map(Corners::round),
            _drags: window.map(Drags::watch),
            // Before a backend, which picks its format by it.
            _watch: window.map(|window| Watch::new(window, Arc::clone(surface))),
        };
        // SIPHON_PRESENT=vulkan: the Vulkan chain, to compare the two.
        if std::env::var_os("SIPHON_PRESENT").is_none_or(|value| value != "vulkan") {
            match Composition::new(placebo, surface, gpu_surface, width, height, display) {
                Ok(chain) => {
                    this.backend = Backend::Composition(Box::new(chain));
                    return Ok(this);
                }
                Err(error) => {
                    info!(target: "ui", "no composition swapchain, using Vulkan's: {error}");
                }
            }
        }
        this.backend = Backend::Vulkan(this.vulkan()?);
        Ok(this)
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

    /// Follows the display before a frame is acquired, and replaces a
    /// composition swapchain that has failed.
    pub fn apply_display(&mut self) {
        if matches!(&self.backend, Backend::Composition(chain) if chain.failed()) {
            // The window has to be free of the old chain first.
            self.backend = Backend::None;
            match self.vulkan() {
                Ok(chain) => self.backend = Backend::Vulkan(chain),
                Err(error) => warn!(target: "ui", "no Vulkan swapchain either: {error:?}"),
            }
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
