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
use std::sync::PoisonError;

use libplacebo_sys as pl;
use siphon_shared::settings::HdrMode;
use zgui::platform::Surface;
use zgui::render::GpuUnavailable;
use zgui::render::RenderTarget;
use zgui::runtime::AppError;

use crate::placebo::Placebo;
use crate::renderer::UiRenderer;
use crate::renderer::compose_renderer;
use crate::renderer::ui_texture;
use crate::window_renderer::Graphics;
use crate::window_renderer::Sources;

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

/// Whether the Vulkan chain stands in for the composition swapchain on Windows,
/// where only the latter keeps a resize in sync.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[cfg_attr(not(windows), allow(dead_code, reason = "only Windows has two chains"))]
pub enum StandIn {
    /// It does not, or the user has seen that it does.
    #[default]
    No,
    Now,
    /// It did, and the user has not seen that yet.
    Over,
}

static STAND_IN: Mutex<StandIn> = Mutex::new(StandIn::No);

pub fn stand_in() -> StandIn {
    *STAND_IN.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Notes a change of the chain, or with [`StandIn::No`] that the user has seen it.
pub fn note_stand_in(state: StandIn) {
    *STAND_IN.lock().unwrap_or_else(PoisonError::into_inner) = state;
}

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

/// Whether a frame may wait for a buffer to draw into.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Wait {
    /// For the compositor to give one back. Only on the window's thread, which is
    /// also the one that answers its resizes.
    Compositor,
    /// Not at all: there is another refresh soon.
    No,
}

/// The frame a chain acquired for this presentation, and the extent of the
/// image it draws into. The overlay parts are expressed in that extent.
pub struct Acquired {
    pub frame: pl::pl_frame,
    pub width: u32,
    pub height: u32,
}

/// Builds the renderer for a window, wiring the shared parts to the platform's
/// chain. Called when the window opens, and again each time it wakes.
pub fn renderer(
    graphics: &Graphics,
    surface: &Arc<dyn Surface>,
    target: RenderTarget,
    sources: &Sources,
) -> Result<UiRenderer, AppError> {
    let Graphics { shared, gpu } = graphics;
    let display = &sources.display;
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
    let inner = compose_renderer(shared, target, &ui).map_err(AppError::from)?;
    UiRenderer::new(
        inner,
        chain,
        placebo,
        Rc::clone(display),
        ui,
        shared.clone(),
        Arc::clone(gpu),
        Arc::clone(&sources.video),
        Arc::clone(&sources.video_rect),
        target,
    )
    .map_err(|error| gpu_error(format!("{error}")))
}

/// Every failure here means the window cannot be presented by this backend.
pub fn gpu_error(reason: impl Into<String>) -> AppError {
    AppError::GpuUnavailable(GpuUnavailable::new().rejected("presentation", reason))
}
