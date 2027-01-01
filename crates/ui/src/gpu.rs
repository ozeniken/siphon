//! The one Vulkan device the UI, libplacebo and FFmpeg share.
//!
//! wgpu creates it, because wgpu cannot adopt an externally created device.
//! The hal callback adds what wgpu never asks for:
//!
//! * the Vulkan 1.2 features libplacebo requires (`hostQueryReset`,
//!   `timelineSemaphore`), and `synchronization2` where the driver has it, for
//!   libplacebo's barriers;
//! * the dmabuf import extensions (`VK_EXT_external_memory_dma_buf`,
//!   `VK_EXT_image_drm_format_modifier`) VA-API frames reach libplacebo
//!   through (`notes/video-decode.md`). They can only be enabled at device
//!   creation, so whether to enable them is decided here, from what the
//!   driver advertises, and reported back: a device without them can
//!   present the UI but cannot import a decoded frame.

#![allow(dead_code)]
use std::ffi::CStr;
use std::sync::Arc;

use ash::vk;
use eros::Context as _;
use zgui::surface::wgpu;
use zgui_render_wgpu::Gpu;

/// The device extensions libplacebo needs to import a VA-API surface as a
/// dmabuf: the memory import itself, and the format-modifier list it uses
/// to describe the surface's tiling. Both or neither — one without the
/// other does not make `PL_HANDLE_DMA_BUF` appear.
const DMA_BUF_EXTENSIONS: [&CStr; 2] = [
    c"VK_EXT_external_memory_dma_buf",
    c"VK_EXT_image_drm_format_modifier",
];

/// Whether this device can import dmabuf-backed images (decoded frames),
/// per extension, so a failure names the missing half.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DmabufImport {
    pub external_memory_dma_buf: bool,
    pub image_drm_format_modifier: bool,
}

impl DmabufImport {
    /// Both halves present: libplacebo will advertise dmabuf import.
    #[must_use]
    pub const fn supported(self) -> bool {
        self.external_memory_dma_buf && self.image_drm_format_modifier
    }
}

/// What Windows needs instead: importing D3D12's textures and fences.
#[cfg(windows)]
const WIN32_EXTENSIONS: [&CStr; 2] = [
    c"VK_KHR_external_memory_win32",
    c"VK_KHR_external_semaphore_win32",
];

/// The adapter the last device was created on, for D3D12 to open the same one.
#[cfg(windows)]
static ADAPTER_LUID: std::sync::Mutex<Option<[u8; 8]>> = std::sync::Mutex::new(None);

/// The LUID of the adapter [`create`] picked.
#[cfg(windows)]
pub fn adapter_luid() -> Option<[u8; 8]> {
    *ADAPTER_LUID
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Records the adapter's LUID and returns which of [`WIN32_EXTENSIONS`] it has.
#[cfg(windows)]
fn win32_support(adapter: &wgpu::hal::vulkan::Adapter) -> Vec<&'static CStr> {
    let instance = adapter.shared_instance().raw_instance();
    let physical = adapter.raw_physical_device();
    let mut id = vk::PhysicalDeviceIDProperties::default();
    let mut properties = vk::PhysicalDeviceProperties2::default().push_next(&mut id);
    // SAFETY: `physical` belongs to `instance`.
    unsafe { instance.get_physical_device_properties2(physical, &mut properties) };
    if id.device_luid_valid == vk::TRUE {
        *ADAPTER_LUID
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(id.device_luid);
    }
    let advertised = extensions(adapter);
    WIN32_EXTENSIONS
        .into_iter()
        .filter(|name| has_extension(&advertised, name))
        .collect()
}

/// Creates the shared device, enabling the dmabuf import extensions the
/// driver advertises and reporting which of them it had.
pub fn create() -> eros::Result<(Arc<Gpu>, DmabufImport)> {
    let mut instance_descriptor = wgpu::InstanceDescriptor::new_without_display_handle();
    instance_descriptor.backends = wgpu::Backends::VULKAN;
    // `WGPU_ALLOW_UNDERLYING_NONCOMPLIANT_ADAPTER=1` lets CI draw with Mesa's
    // Vulkan on D3D12, which has no conformance certificate.
    instance_descriptor.flags = instance_descriptor.flags.with_env();
    let instance = wgpu::Instance::new(instance_descriptor);
    let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
        power_preference: wgpu::PowerPreference::HighPerformance,
        compatible_surface: None,
        force_fallback_adapter: false,
        apply_limit_buckets: false,
    }))
    .context("no Vulkan adapter")?;

    let descriptor = wgpu::DeviceDescriptor {
        label: Some("video.device"),
        required_features: wgpu::Features::empty(),
        required_limits: adapter.limits(),
        // `Performance`, the default, has gpu-allocator carve 128 MiB device
        // and 64 MiB host blocks for a UI whose resources are megabytes: the
        // same window commits 418 MB with it and 228 MB with blocks of this
        // size, and holds 363 MB of VRAM instead of 474 MB.
        memory_hints: wgpu::MemoryHints::Manual {
            suballocated_device_memory_block_size: 4 * 1024 * 1024..8 * 1024 * 1024,
        },
        ..Default::default()
    };

    let (device, queue, imported) = {
        // SAFETY: `as_hal` requires the resource behind the guard not to be
        // destroyed while borrowed. Nothing here destroys it.
        let hal_adapter = unsafe { adapter.as_hal::<wgpu::hal::api::Vulkan>() }
            .context("the adapter is not Vulkan")?;
        let imported = dmabuf_support(&hal_adapter);
        let mut extensions: Vec<&'static CStr> = Vec::new();
        if imported.external_memory_dma_buf {
            extensions.push(DMA_BUF_EXTENSIONS[0]);
        }
        if imported.image_drm_format_modifier {
            extensions.push(DMA_BUF_EXTENSIONS[1]);
        }

        #[cfg(windows)]
        extensions.extend(win32_support(&hal_adapter));
        let synchronization2 = synchronization2(&hal_adapter);

        let callback: Box<wgpu::hal::vulkan::CreateDeviceCallback<'_>> = Box::new(move |args| {
            // The p_next chain points into this after the callback returns,
            // so it has to outlive the device creation call. Two tiny leaks
            // per device are cheaper than a vendored wgpu-hal.
            let features: &'static mut vk::PhysicalDeviceVulkan12Features<'static> =
                Box::leak(Box::new(
                    vk::PhysicalDeviceVulkan12Features::default()
                        .host_query_reset(true)
                        .timeline_semaphore(true),
                ));
            let barriers: &'static mut vk::PhysicalDeviceSynchronization2Features<'static> =
                Box::leak(Box::new(
                    vk::PhysicalDeviceSynchronization2Features::default()
                        .synchronization2(synchronization2),
                ));
            let mut info = std::mem::take(args.create_info).push_next(features);
            if synchronization2 {
                info = info.push_next(barriers);
            }
            *args.create_info = info;

            args.extensions.extend_from_slice(&extensions);
        });

        // SAFETY: the callback only enables features and extensions the
        // physical device advertises, and leaves every other create-info field
        // as wgpu built it.
        let opened = unsafe {
            hal_adapter.open_with_callback(
                descriptor.required_features,
                &descriptor.required_limits,
                &descriptor.memory_hints,
                Some(callback),
            )
        }
        .context("open Vulkan device with libplacebo and dmabuf import")?;
        // SAFETY: `opened` came from this adapter immediately above, and the
        // descriptor states the features and limits it was created with.
        let (device, queue) = unsafe { adapter.create_device_from_hal(opened, &descriptor) }
            .context("adopt the hal device")?;
        (device, queue, imported)
    };

    Ok((
        Gpu::from_existing(instance, adapter, device, queue),
        imported,
    ))
}

/// Whether the device has `synchronization2` in its core version, for the
/// barriers of libplacebo. [`create`] enables it whenever this is true.
pub fn synchronization2(adapter: &wgpu::hal::vulkan::Adapter) -> bool {
    let instance = adapter.shared_instance().raw_instance();
    let device = adapter.raw_physical_device();
    // SAFETY: the physical device belongs to `instance`.
    let properties = unsafe { instance.get_physical_device_properties(device) };
    if properties.api_version < vk::API_VERSION_1_3 {
        return false;
    }
    let mut barriers = vk::PhysicalDeviceSynchronization2Features::default();
    let mut features = vk::PhysicalDeviceFeatures2::default().push_next(&mut barriers);
    // SAFETY: as above, and the chain holds one structure that version 1.3 has.
    unsafe { instance.get_physical_device_features2(device, &mut features) };
    barriers.synchronization2 == vk::TRUE
}

/// Which of the dmabuf import extensions the physical device advertises.
fn dmabuf_support(adapter: &wgpu::hal::vulkan::Adapter) -> DmabufImport {
    let advertised = extensions(adapter);
    DmabufImport {
        external_memory_dma_buf: has_extension(&advertised, DMA_BUF_EXTENSIONS[0]),
        image_drm_format_modifier: has_extension(&advertised, DMA_BUF_EXTENSIONS[1]),
    }
}

/// What the physical device advertises; nothing when it cannot be asked.
fn extensions(adapter: &wgpu::hal::vulkan::Adapter) -> Vec<vk::ExtensionProperties> {
    let instance = adapter.shared_instance().raw_instance();
    // SAFETY: the physical device belongs to `instance`.
    unsafe { instance.enumerate_device_extension_properties(adapter.raw_physical_device()) }
        .unwrap_or_default()
}

fn has_extension(advertised: &[vk::ExtensionProperties], name: &CStr) -> bool {
    advertised
        .iter()
        .any(|extension| extension.extension_name_as_c_str() == Ok(name))
}
