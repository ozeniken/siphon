//! Sharing D3D12 objects with the Vulkan device.
//!
//! The decoder's planes (`decode/d3d12.rs`) and the window's buffers
//! (`chain/composition.rs`) are both D3D12 textures that libplacebo uses
//! through Vulkan. Textures and fences cross over as NT handles.

use ash::vk;
use eros::Context as _;
use windows::Win32::Foundation::CloseHandle;
use windows::Win32::Foundation::GENERIC_ALL;
use windows::Win32::Foundation::HANDLE;
use windows::Win32::Foundation::LUID;
use windows::Win32::Graphics::Direct3D::D3D_FEATURE_LEVEL_11_0;
use windows::Win32::Graphics::Direct3D12::D3D12CreateDevice;
use windows::Win32::Graphics::Direct3D12::ID3D12Device;
use windows::Win32::Graphics::Direct3D12::ID3D12DeviceChild;
use windows::Win32::Graphics::Dxgi::CreateDXGIFactory2;
use windows::Win32::Graphics::Dxgi::DXGI_CREATE_FACTORY_FLAGS;
use windows::Win32::Graphics::Dxgi::IDXGIAdapter1;
use windows::Win32::Graphics::Dxgi::IDXGIFactory4;
use windows::core::PCWSTR;
use windows::core::Param;

use crate::placebo::Placebo;

/// An NT handle, closed on drop.
pub struct Shared(HANDLE);

// SAFETY: an NT handle names a kernel object from any thread.
unsafe impl Send for Shared {}
// SAFETY: as `Send`.
unsafe impl Sync for Shared {}

impl Shared {
    /// Shares a D3D12 resource or fence that was created shareable.
    pub fn new(device: &ID3D12Device, object: impl Param<ID3D12DeviceChild>) -> eros::Result<Self> {
        // SAFETY: a live device and object, unnamed and with default security.
        let handle =
            unsafe { device.CreateSharedHandle(object, None, GENERIC_ALL.0, PCWSTR::null()) }
                .context("share a D3D12 object")?;
        Ok(Self(handle))
    }

    fn vulkan(&self) -> vk::HANDLE {
        self.0.0 as vk::HANDLE
    }
}

impl Drop for Shared {
    fn drop(&mut self) {
        // SAFETY: from `CreateSharedHandle`, closed once.
        let _ = unsafe { CloseHandle(self.0) };
    }
}

/// Opens D3D12 on the adapter the window draws with: a shared texture cannot
/// cross adapters.
pub fn open_device() -> eros::Result<ID3D12Device> {
    let luid = crate::gpu::adapter_luid().context("the Vulkan adapter has no LUID")?;
    let luid = u64::from_le_bytes(luid);
    let luid = LUID {
        LowPart: (luid & u64::from(u32::MAX)) as u32,
        HighPart: (luid >> 32) as i32,
    };
    // SAFETY: plain factory and device creation with valid out-pointers.
    unsafe {
        let factory: IDXGIFactory4 =
            CreateDXGIFactory2(DXGI_CREATE_FACTORY_FLAGS(0)).context("create the DXGI factory")?;
        let adapter: IDXGIAdapter1 = factory
            .EnumAdapterByLuid(luid)
            .context("find the Vulkan adapter in DXGI")?;
        let mut device: Option<ID3D12Device> = None;
        D3D12CreateDevice(&adapter, D3D_FEATURE_LEVEL_11_0, &mut device)
            .context("create the D3D12 device")?;
        Ok(device.context("D3D12 returned no device")?)
    }
}

/// Imports a shared D3D12 fence as a timeline semaphore. The caller destroys
/// it, once nothing waits on it.
pub fn import_fence(placebo: &Placebo, fence: &Shared) -> eros::Result<vk::Semaphore> {
    let device = placebo.device();
    let mut timeline =
        vk::SemaphoreTypeCreateInfo::default().semaphore_type(vk::SemaphoreType::TIMELINE);
    let info = vk::SemaphoreCreateInfo::default().push_next(&mut timeline);
    // SAFETY: a plain timeline semaphore on the live device.
    let semaphore =
        unsafe { device.create_semaphore(&info, None) }.context("create the fence semaphore")?;
    let import = vk::ImportSemaphoreWin32HandleInfoKHR::default()
        .semaphore(semaphore)
        .handle_type(vk::ExternalSemaphoreHandleTypeFlags::D3D12_FENCE)
        .handle(fence.vulkan());
    let loader = ash::khr::external_semaphore_win32::Device::new(placebo.instance(), device);
    // SAFETY: the handle is a shared D3D12 fence; importing it does not
    // consume it.
    if let Err(error) = unsafe { loader.import_semaphore_win32_handle(&import) } {
        // SAFETY: just created, unused.
        unsafe { device.destroy_semaphore(semaphore, None) };
        eros::bail!("import the D3D12 fence: {error}");
    }
    Ok(semaphore)
}

/// A shared D3D12 texture imported into Vulkan.
#[derive(Clone, Copy)]
pub struct Image {
    pub raw: vk::Image,
    memory: vk::DeviceMemory,
    pub format: vk::Format,
    pub width: u32,
    pub height: u32,
}

impl Image {
    /// Imports `texture`, which has these dimensions and this format.
    pub fn import(
        placebo: &Placebo,
        texture: &Shared,
        format: vk::Format,
        (width, height): (u32, u32),
        usage: vk::ImageUsageFlags,
    ) -> eros::Result<Self> {
        let device = placebo.device();
        let handle_type = vk::ExternalMemoryHandleTypeFlags::D3D12_RESOURCE;
        let handle = texture.vulkan();
        let mut external = vk::ExternalMemoryImageCreateInfo::default().handle_types(handle_type);
        let info = vk::ImageCreateInfo::default()
            .image_type(vk::ImageType::TYPE_2D)
            .format(format)
            .extent(vk::Extent3D {
                width,
                height,
                depth: 1,
            })
            .mip_levels(1)
            .array_layers(1)
            .samples(vk::SampleCountFlags::TYPE_1)
            .tiling(vk::ImageTiling::OPTIMAL)
            .usage(usage)
            .push_next(&mut external);
        // SAFETY: a valid description on the live device.
        let image = unsafe { device.create_image(&info, None) }.context("create a shared image")?;
        let loader = ash::khr::external_memory_win32::Device::new(placebo.instance(), device);
        let memory = (|| {
            let mut properties = vk::MemoryWin32HandlePropertiesKHR::default();
            // SAFETY: the handle is a shared D3D12 resource.
            unsafe {
                loader.get_memory_win32_handle_properties(handle_type, handle, &mut properties)
            }
            .context("query the shared texture's memory")?;
            // SAFETY: `image` is live.
            let needs = unsafe { device.get_image_memory_requirements(image) };
            let types = properties.memory_type_bits & needs.memory_type_bits;
            eros::ensure!(types != 0, "no memory type can import the shared texture");
            let mut import = vk::ImportMemoryWin32HandleInfoKHR::default()
                .handle_type(handle_type)
                .handle(handle);
            let mut dedicated = vk::MemoryDedicatedAllocateInfo::default().image(image);
            let allocate = vk::MemoryAllocateInfo::default()
                .allocation_size(needs.size)
                .memory_type_index(types.trailing_zeros())
                .push_next(&mut import)
                .push_next(&mut dedicated);
            // SAFETY: a dedicated import of the handle for this image.
            let memory = unsafe { device.allocate_memory(&allocate, None) }
                .context("import the shared texture")?;
            // SAFETY: fresh memory, unbound image.
            if let Err(error) = unsafe { device.bind_image_memory(image, memory, 0) } {
                // SAFETY: just allocated, unused.
                unsafe { device.free_memory(memory, None) };
                eros::bail!("bind the shared texture: {error}");
            }
            Ok(memory)
        })();
        match memory {
            Ok(memory) => Ok(Self {
                raw: image,
                memory,
                format,
                width,
                height,
            }),
            Err(error) => {
                // SAFETY: just created, unused.
                unsafe { device.destroy_image(image, None) };
                Err(error)
            }
        }
    }

    /// Destroys the import. No texture may wrap the image any more, and the
    /// GPU must be done with it.
    pub fn destroy(self, placebo: &Placebo) {
        // SAFETY: the caller's condition.
        unsafe {
            placebo.device().destroy_image(self.raw, None);
            placebo.device().free_memory(self.memory, None);
        }
    }
}
