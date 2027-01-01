//! The Vulkan WSI chain: libplacebo owns a `VkSwapchainKHR` on ZGUI's surface.
//!
//! Linux always uses this chain, and Windows does where the composition
//! swapchain (`composition.rs`) is unavailable. The surface handle differs — Wayland
//! gives us a `wl_surface`, Win32 an `HWND` — but everything after that is the
//! same Vulkan instance, the same libplacebo swapchain and the same mailbox
//! present. The interface is drawn once into the acquired image; there is no
//! cross-API copy and no driver layering to synchronize with.

use std::cell::Cell;
use std::rc::Rc;
use std::sync::Arc;

use ash::khr;
use ash::vk;
use ash::vk::Handle as _;
use eros::Context as _;
use libplacebo_sys as pl;
use raw_window_handle::HasDisplayHandle as _;
use raw_window_handle::HasWindowHandle as _;
use raw_window_handle::RawDisplayHandle;
use raw_window_handle::RawWindowHandle;
use tracing::info;
use tracing::warn;
use zgui::geom::Device;
use zgui::geom::Size;
use zgui::platform::GpuSurface;
use zgui::platform::Surface;
use zgui::surface::wgpu;
use zgui_render_wgpu::Gpu;

use super::Acquired;
use super::Wait;
use crate::placebo::Placebo;

/// The swapchain libplacebo presents with, and the handles it needs to live.
pub struct Chain {
    /// Keeps libvulkan loaded for the extension function pointers below.
    _entry: ash::Entry,
    surface: Arc<dyn Surface>,
    swapchain: pl::pl_swapchain,
    vk_surface: vk::SurfaceKHR,
    surface_ext: khr::surface::Instance,
    width: u32,
    height: u32,
    /// Whether the swapchain was last hinted for HDR; compared against the
    /// live setting in `apply_display` so a toggle recreates it in place.
    hdr: bool,
    /// The display settings, re-read per frame so an HDR change is followed
    /// without the renderer knowing settings exist.
    display: Rc<crate::settings::Display>,
    /// The surface format and color space last logged, so a recreation (or a
    /// format the driver swaps under us) is in the log once, not per frame.
    logged: Cell<Option<SurfaceColors>>,
}

/// A surface's format, primaries, transfer, maximum luminance and light level.
type SurfaceColors = (
    pl::pl_fmt,
    pl::pl_color_primaries,
    pl::pl_color_transfer,
    f32,
    f32,
);

/// Hints the swapchain for an HDR (PQ / BT.2020) or an SDR (sRGB / BT.709)
/// surface format.
fn hint(swapchain: pl::pl_swapchain, hdr: bool) {
    let (primaries, transfer) = if hdr {
        (
            pl::pl_color_primaries::PL_COLOR_PRIM_BT_2020,
            pl::pl_color_transfer::PL_COLOR_TRC_PQ,
        )
    } else {
        (
            pl::pl_color_primaries::PL_COLOR_PRIM_BT_709,
            pl::pl_color_transfer::PL_COLOR_TRC_SRGB,
        )
    };
    let colorspace = pl::pl_color_space {
        primaries,
        transfer,
        ..Default::default()
    };
    // SAFETY: the swapchain is live and the color space is a local.
    unsafe { pl::pl_swapchain_colorspace_hint(swapchain, &colorspace) };
}

impl Chain {
    pub fn new(
        gpu: &Arc<Gpu>,
        placebo: &Placebo,
        surface: &Arc<dyn Surface>,
        gpu_surface: &Arc<dyn GpuSurface>,
        width: u32,
        height: u32,
        display: &Rc<crate::settings::Display>,
    ) -> eros::Result<Self> {
        // SAFETY: `ash::Entry::load` only resolves the Vulkan loader's symbols;
        // the resulting entry is owned by the chain and outlives every use.
        let entry = unsafe { ash::Entry::load() }.context("load the Vulkan loader")?;
        // SAFETY: `as_hal` only asks that the adapter stay alive while borrowed.
        let hal_adapter = unsafe { gpu.adapter().as_hal::<wgpu::hal::api::Vulkan>() }
            .context("the UI device is not Vulkan")?;
        let instance = hal_adapter.shared_instance().raw_instance();
        let physical = hal_adapter.raw_physical_device();

        let raw_display = gpu_surface
            .display_handle()
            .map_err(|error| eros::error!("display handle: {error}"))?;
        let window = gpu_surface
            .window_handle()
            .map_err(|error| eros::error!("window handle: {error}"))?;
        let surface_ext = khr::surface::Instance::new(&entry, instance);
        let vk_surface = match (raw_display.as_raw(), window.as_raw()) {
            (RawDisplayHandle::Wayland(raw), RawWindowHandle::Wayland(window)) => {
                let wayland_ext = khr::wayland_surface::Instance::new(&entry, instance);
                let create = vk::WaylandSurfaceCreateInfoKHR::default()
                    .display(raw.display.as_ptr())
                    .surface(window.surface.as_ptr());
                // SAFETY: both pointers belong to the live ZGUI surface and the
                // instance is wgpu's, which enables VK_KHR_wayland_surface.
                unsafe { wayland_ext.create_wayland_surface(&create, None) }
                    .context("vkCreateWaylandSurfaceKHR")?
            }
            (RawDisplayHandle::Windows(_), RawWindowHandle::Win32(window)) => {
                let win32_ext = khr::win32_surface::Instance::new(&entry, instance);
                let hwnd = window.hwnd.get();
                let hinstance = window.hinstance.map_or_else(
                    || {
                        #[cfg(windows)]
                        {
                            use std::ffi::c_void;

                            use windows::Win32::Foundation::HWND;
                            use windows::Win32::UI::WindowsAndMessaging::GWLP_HINSTANCE;
                            use windows::Win32::UI::WindowsAndMessaging::GetWindowLongPtrW;
                            // SAFETY: `hwnd` is the live window ZGUI handed us.
                            unsafe { GetWindowLongPtrW(HWND(hwnd as *mut c_void), GWLP_HINSTANCE) }
                        }
                        #[cfg(not(windows))]
                        unreachable!("a Win32 handle cannot be used on another platform")
                    },
                    std::num::NonZeroIsize::get,
                );
                let create = vk::Win32SurfaceCreateInfoKHR::default()
                    .hinstance(hinstance)
                    .hwnd(hwnd);
                // SAFETY: the handles belong to the live ZGUI window and wgpu
                // enables VK_KHR_win32_surface on every Windows instance.
                unsafe { win32_ext.create_win32_surface(&create, None) }
                    .context("vkCreateWin32SurfaceKHR")?
            }
            other => return Err(eros::error!("unsupported WSI surface: {other:?}")),
        };

        // SAFETY: the physical device and the surface just created are live.
        let modes = match unsafe {
            surface_ext.get_physical_device_surface_present_modes(physical, vk_surface)
        } {
            Ok(modes) => modes,
            Err(error) => {
                // SAFETY: the surface was made above and nothing uses it.
                unsafe { surface_ext.destroy_surface(vk_surface, None) };
                eros::bail!("vkGetPhysicalDeviceSurfacePresentModesKHR: {error}");
            }
        };
        // Mailbox is latest-frame-wins with no queue and no tearing.
        let present_mode = [
            vk::PresentModeKHR::MAILBOX,
            vk::PresentModeKHR::FIFO_RELAXED,
            vk::PresentModeKHR::FIFO,
        ]
        .into_iter()
        .find(|mode| modes.contains(mode))
        .unwrap_or(vk::PresentModeKHR::FIFO);
        if present_mode != vk::PresentModeKHR::MAILBOX {
            warn!(target: "ui", "WSI: mailbox unavailable; presenting in {present_mode:?} mode");
        }

        let params = pl::pl_vulkan_swapchain_params {
            surface: vk_surface.as_raw() as usize as *mut pl::VkSurfaceKHR_T,
            // SAFETY: `VkPresentModeKHR` is the same Vulkan enum in both bindings.
            present_mode: unsafe {
                std::mem::transmute::<i32, pl::VkPresentModeKHR>(present_mode.as_raw())
            },
            // Two frames in flight: libplacebo asks for `depth + 1` images, so
            // there is one displayed, one in the mailbox and one being drawn.
            swapchain_depth: 2,
            allow_suboptimal: true,
            ..Default::default()
        };
        // SAFETY: the surface was created on this instance and libplacebo owns
        // the imported device, which has VK_KHR_swapchain enabled by wgpu.
        let swapchain = unsafe { pl::pl_vulkan_create_swapchain(placebo.vulkan(), &params) };
        if swapchain.is_null() {
            // SAFETY: the surface was made above and is destroyed exactly once.
            unsafe { surface_ext.destroy_surface(vk_surface, None) };
            return Err(eros::error!(
                "libplacebo refused to create the WSI swapchain"
            ));
        }

        // HDR is a surface-format hint: libplacebo picks a PQ/BT.2020 format
        // when the display advertises one and stays SDR when it does not.
        let hdr = super::wants_hdr(display);
        if hdr {
            hint(swapchain, true);
        }

        let mut this = Self {
            _entry: entry,
            surface: Arc::clone(surface),
            swapchain,
            vk_surface,
            surface_ext,
            width,
            height,
            hdr,
            display: Rc::clone(display),
            logged: Cell::new(None),
        };
        this.resize(width, height);
        Ok(this)
    }

    /// Whether this presentation is HDR.
    pub const fn hdr(&self) -> bool {
        self.hdr
    }

    /// Follows the HDR setting and the display's own state (the window can move
    /// to another monitor): when either flips, the swapchain is re-hinted
    /// and resized, which makes libplacebo recreate the underlying
    /// `VkSwapchainKHR` with the new surface format. Called
    /// before a frame is acquired, so no frame is in flight across it.
    pub fn apply_display(&mut self) {
        let want = super::wants_hdr(&self.display);
        if want == self.hdr {
            return;
        }
        self.hdr = want;
        hint(self.swapchain, want);
        // The hint only marks the swapchain for recreation when the picked
        // format actually changes; resizing at the same extent is what
        // performs it (and is a no-op when the format stayed the same).
        self.resize(self.width, self.height);
        info!(
            target: "ui",
            "display: HDR hint {}",
            if want { "on" } else { "off" }
        );
    }

    /// Declares the window extent before the swapchain has followed a resize.
    pub fn declare(&self, width: u32, height: u32, scale: f32) {
        self.surface.pre_present_frame(
            Size::<i32, Device>::new(width as i32, height as i32),
            f64::from(scale),
        );
    }

    pub fn configure(&mut self, ui: (u32, u32)) -> (u32, u32) {
        if (self.width, self.height) != ui {
            self.resize(ui.0, ui.1);
        }
        (self.width, self.height)
    }

    fn resize(&mut self, width: u32, height: u32) {
        let mut width = i32::try_from(width.max(1)).unwrap_or(i32::MAX);
        let mut height = i32::try_from(height.max(1)).unwrap_or(i32::MAX);
        // SAFETY: the swapchain is live; libplacebo writes back the extent it
        // actually created, which can differ from the request by surface caps.
        if !unsafe { pl::pl_swapchain_resize(self.swapchain, &mut width, &mut height) } {
            warn!(target: "ui", "WSI: swapchain resize failed");
            return;
        }
        self.width = u32::try_from(width).unwrap_or(1);
        self.height = u32::try_from(height).unwrap_or(1);
    }

    /// Acquires the next image. A frame that is returned must be followed by
    /// [`Self::end`].
    ///
    /// In mailbox mode one is always free, so `_wait` changes nothing.
    pub fn begin(&self, _wait: Wait) -> Option<Acquired> {
        let mut sc_frame = pl::pl_swapchain_frame::default();
        // SAFETY: the swapchain is live and the out-parameter is a local.
        if !unsafe { pl::pl_swapchain_start_frame(self.swapchain, &mut sc_frame) } {
            return None;
        }
        // Log the container the driver actually picked for this
        // swapchain, once per change: the colors here are the difference
        // between the SDR container grading like Windows G22 (piecewise
        // sRGB) and it grading like something else entirely.
        let space = sc_frame.color_space;
        // SAFETY: `sc_frame.fbo` is the live image just acquired.
        let format = unsafe { (*sc_frame.fbo).params.format };
        let (primaries, transfer) = (space.primaries, space.transfer);
        let (max_luma, max_cll) = (space.hdr.max_luma, space.hdr.max_cll);
        let seen = Some((format, primaries, transfer, max_luma, max_cll));
        if self.logged.replace(seen) != seen {
            info!(
                target: "ui",
                "swapchain surface: format {format:?} primaries {primaries:?} transfer {transfer:?} max_luma {max_luma:.0} max_cll {max_cll:.0}",
            );
        }
        let mut frame = pl::pl_frame::default();
        // SAFETY: `sc_frame` describes a live image from this swapchain, and
        // the frame borrows only its color metadata and texture handle.
        unsafe { pl::pl_frame_from_swapchain(&mut frame, &sc_frame) };
        Some(Acquired {
            frame,
            width: self.width,
            height: self.height,
        })
    }

    /// The compositor does not say.
    #[cfg(not(windows))]
    #[allow(clippy::unused_self, reason = "the Windows chain has the same call")]
    pub const fn is_minimized(&self) -> bool {
        false
    }

    /// There is no other chain to go back to.
    #[cfg(not(windows))]
    #[allow(clippy::unused_self, reason = "the Windows chain has the same call")]
    pub const fn wants_frame(&self) -> bool {
        false
    }

    #[cfg(not(windows))]
    #[allow(clippy::unused_self, reason = "the Windows chain has the same call")]
    pub const fn is_stepping(&self) -> bool {
        false
    }

    /// A resize has no steps of its own here.
    #[allow(clippy::unused_self, reason = "the Windows chain has the same call")]
    pub const fn is_resizing(&self) -> bool {
        false
    }

    pub fn end(&self, width: u32, height: u32, scale: f64, wait: Wait) -> bool {
        // SAFETY: a frame was acquired and rendered before this call.
        if !unsafe { pl::pl_swapchain_submit_frame(self.swapchain) } {
            warn!(target: "ui", "WSI: swapchain submit failed");
            return false;
        }
        // What ZGUI is told of a frame it did not draw would count as its own.
        if wait == Wait::Compositor {
            self.surface
                .pre_present_frame(Size::<i32, Device>::new(width as i32, height as i32), scale);
        }
        // SAFETY: the submitted image is the one acquired by `begin`.
        unsafe { pl::pl_swapchain_swap_buffers(self.swapchain) };
        true
    }
}

impl Drop for Chain {
    fn drop(&mut self) {
        // SAFETY: the swapchain, instance and surface all came from the calls
        // above and are destroyed once, in reverse order of creation.
        unsafe {
            pl::pl_swapchain_destroy(&raw mut self.swapchain);
            self.surface_ext.destroy_surface(self.vk_surface, None);
        }
    }
}
