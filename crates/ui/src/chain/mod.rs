//! The presentation seam: what a finished frame is drawn into and shown with.
//!
//! Everything above the chain — the ZGUI compose into a `Bgra8Unorm` texture,
//! the overlay parts and libplacebo's render call — is shared. Windows presents
//! through a composition swapchain (`composition.rs`). Linux, and a Windows that
//! cannot do that, use a Vulkan swapchain libplacebo owns (`wsi.rs`). Either way
//! a frame is exactly the window's extent.
//!
//! The buffers pace presentation, not ZGUI's surface callbacks. Do not call
//! `Surface::present_now()` for it: besides answering whether a callback is
//! owed, it marks the frame as held in ZGUI's pacer, which only a renderer that
//! finishes held frames can release.

use std::rc::Rc;
use std::sync::Arc;
use std::sync::Mutex;

use libplacebo_sys as pl;
use siphon_shared::settings::HdrMode;
use zgui::platform::Surface;
use zgui::render::GpuUnavailable;
use zgui::render::RenderTarget;
use zgui::render::Renderer;
use zgui::runtime::AppError;
use zgui_render_wgpu::Gpu;
use zgui_render_wgpu::SharedGraphics;

use crate::decode::VideoSlot;
use crate::placebo::Placebo;
use crate::renderer::UiRenderer;
use crate::renderer::VideoRect;
use crate::renderer::compose_renderer;
use crate::renderer::ui_texture;

#[cfg(windows)]
mod composition;
#[cfg(windows)]
mod corners;
#[cfg(windows)]
mod display;
#[cfg(windows)]
mod drags;
#[cfg(windows)]
mod windows;
mod wsi;
#[cfg(not(windows))]
pub use wsi::Chain;

#[cfg(windows)]
pub use self::windows::Chain;

/// Whether to present in HDR now. Only Windows has it, and says whether the
/// display the window is on is in it.
fn wants_hdr(display: &crate::settings::Display) -> bool {
    #[cfg(windows)]
    let on = display::display_hdr();
    #[cfg(not(windows))]
    let on = false;
    match display.present().hdr {
        HdrMode::Off => false,
        HdrMode::Auto => on,
        HdrMode::On => cfg!(windows),
    }
}

#[cfg(windows)]
pub use drags::keep_shape;
/// Only Windows lets a program change a resize while it goes on.
#[cfg(not(windows))]
pub const fn keep_shape(_keep: bool) {}

#[cfg(windows)]
pub use display::sdr_white;
/// The SDR white point in nits, which only Windows reports.
#[cfg(not(windows))]
pub const fn sdr_white() -> f32 {
    200.0
}

/// The frame a chain acquired for this presentation, and the extent of the
/// image it draws into. The overlay parts are expressed in that extent.
pub struct Acquired {
    pub frame: pl::pl_frame,
    pub width: u32,
    pub height: u32,
}

/// Builds the renderer for a window, wiring the shared parts to the platform's
/// chain. Called by `App::with_renderer`, once per window.
pub fn renderer(
    graphics: &SharedGraphics,
    gpu: &Arc<Gpu>,
    surface: &Arc<dyn Surface>,
    target: RenderTarget,
    display: &Rc<crate::settings::Display>,
    video: Arc<Mutex<std::collections::HashMap<siphon_shared::riffle::StreamKey, Arc<VideoSlot>>>>,
    video_rect: Arc<Mutex<std::collections::HashMap<u64, VideoRect>>>,
) -> Result<Box<dyn Renderer>, AppError> {
    let gpu_surface = Arc::clone(surface)
        .gpu_shared()
        .ok_or_else(|| gpu_error("the surface has no native window handle"))?;
    let width = u32::try_from(target.size.width)
        .map_err(|_| gpu_error("the target width is not positive"))?;
    let height = u32::try_from(target.size.height)
        .map_err(|_| gpu_error("the target height is not positive"))?;

    // The UI texture is always exactly the window's extent.
    let ui = ui_texture(gpu, width, height);
    let placebo =
        Rc::new(Placebo::import(gpu).map_err(|error| gpu_error(format!("libplacebo: {error}")))?);
    let chain = Chain::new(gpu, &placebo, surface, &gpu_surface, width, height, display)
        .map_err(|error| gpu_error(format!("{error}")))?;
    let inner = compose_renderer(graphics, target, &ui).map_err(AppError::from)?;
    let renderer = UiRenderer::new(
        inner,
        chain,
        placebo,
        Rc::clone(display),
        ui,
        graphics.clone(),
        Arc::clone(gpu),
        video,
        video_rect,
        target,
    )
    .map_err(|error| gpu_error(format!("{error}")))?;
    Ok(Box::new(renderer))
}

/// Every failure here means the window cannot be presented by this backend.
pub fn gpu_error(reason: impl Into<String>) -> AppError {
    AppError::GpuUnavailable(GpuUnavailable::new().rejected("presentation", reason))
}
