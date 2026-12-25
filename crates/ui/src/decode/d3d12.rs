//! D3D12 Video decode on Windows (see `super`).
//!
//! `FFmpeg` decodes into `AV_PIX_FMT_D3D12` textures on a D3D12 device we
//! open on the Vulkan adapter. libplacebo draws in Vulkan, and the two APIs
//! do not lay out a planar NV12 image the same way everywhere (NVIDIA reads
//! the chroma plane from the wrong offset), so each decoded frame is copied
//! once, on a D3D12 compute queue, into two single-plane textures that both
//! agree on. Those are shared with Vulkan by NT handle, and a shared fence
//! orders the copy before the draw (`notes/video-decode.md`).

use std::ffi::c_void;
use std::os::raw::c_int;
use std::sync::Arc;
use std::sync::Weak;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;

use ash::vk;
use ash::vk::Handle as _;
use eros::Context as _;
use libplacebo_sys as pl;
use windows::Win32::Foundation::CloseHandle;
use windows::Win32::Foundation::GENERIC_ALL;
use windows::Win32::Foundation::HANDLE;
use windows::Win32::Foundation::LUID;
use windows::Win32::Graphics::Direct3D::D3D_FEATURE_LEVEL_11_0;
use windows::Win32::Graphics::Direct3D12::D3D12_BOX;
use windows::Win32::Graphics::Direct3D12::D3D12_COMMAND_LIST_TYPE_COMPUTE;
use windows::Win32::Graphics::Direct3D12::D3D12_COMMAND_QUEUE_DESC;
use windows::Win32::Graphics::Direct3D12::D3D12_FENCE_FLAG_SHARED;
use windows::Win32::Graphics::Direct3D12::D3D12_HEAP_FLAG_SHARED;
use windows::Win32::Graphics::Direct3D12::D3D12_HEAP_PROPERTIES;
use windows::Win32::Graphics::Direct3D12::D3D12_HEAP_TYPE_DEFAULT;
use windows::Win32::Graphics::Direct3D12::D3D12_RESOURCE_DESC;
use windows::Win32::Graphics::Direct3D12::D3D12_RESOURCE_DIMENSION_TEXTURE2D;
use windows::Win32::Graphics::Direct3D12::D3D12_RESOURCE_FLAG_ALLOW_SIMULTANEOUS_ACCESS;
use windows::Win32::Graphics::Direct3D12::D3D12_RESOURCE_STATE_COMMON;
use windows::Win32::Graphics::Direct3D12::D3D12_TEXTURE_COPY_LOCATION;
use windows::Win32::Graphics::Direct3D12::D3D12_TEXTURE_COPY_LOCATION_0;
use windows::Win32::Graphics::Direct3D12::D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX;
use windows::Win32::Graphics::Direct3D12::D3D12CreateDevice;
use windows::Win32::Graphics::Direct3D12::ID3D12CommandAllocator;
use windows::Win32::Graphics::Direct3D12::ID3D12CommandList;
use windows::Win32::Graphics::Direct3D12::ID3D12CommandQueue;
use windows::Win32::Graphics::Direct3D12::ID3D12Device;
use windows::Win32::Graphics::Direct3D12::ID3D12Fence;
use windows::Win32::Graphics::Direct3D12::ID3D12GraphicsCommandList;
use windows::Win32::Graphics::Direct3D12::ID3D12Resource;
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT;
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_R8_UNORM;
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_R8G8_UNORM;
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_R16_UNORM;
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_R16G16_UNORM;
use windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC;
use windows::Win32::Graphics::Dxgi::CreateDXGIFactory2;
use windows::Win32::Graphics::Dxgi::DXGI_CREATE_FACTORY_FLAGS;
use windows::Win32::Graphics::Dxgi::IDXGIAdapter1;
use windows::Win32::Graphics::Dxgi::IDXGIFactory4;
use windows::core::Interface;
use windows::core::PCWSTR;

use super::Capabilities;
use super::ffmpeg::Frame;
use super::ffmpeg::VideoContext;
use super::ffmpeg::av_error;
use super::ffmpeg::codec_has_hw;
use super::ffmpeg::pick_format;
use super::sys;
use crate::placebo::Placebo;

/// Ids for fences and plane sets, so the renderer can cache its imports.
static NEXT_ID: AtomicU64 = AtomicU64::new(1);

/// Most plane sets one decoder allocates. Above the slot queue, the
/// player's pending bound and the mapped frame together.
const POOL_BOUND: usize = 96;

/// `AVD3D12VADeviceContext` (`libavutil/hwcontext_d3d12va.h`), spelled out:
/// bindgen would drag the whole of `d3d12.h` in to read it.
#[repr(C)]
struct AvDeviceContext {
    device: *mut c_void,
    video_device: *mut c_void,
    lock: *mut c_void,
    unlock: *mut c_void,
    lock_ctx: *mut c_void,
    resource_flags: c_int,
    heap_flags: c_int,
}

/// The leading fields of `AVD3D12VAFrame`, what `AVFrame::data[0]` points at.
#[repr(C)]
struct AvFrameDescriptor {
    texture: *mut c_void,
    subresource_index: c_int,
    fence: *mut c_void,
    event: HANDLE,
    fence_value: u64,
}

/// The D3D12 device, shared by every decoder this window runs.
pub struct HwDevice {
    device: ID3D12Device,
    // `AVBufferRef*` wrapping the same device for FFmpeg.
    ctx: *mut sys::AVBufferRef,
}

// SAFETY: D3D12 devices are free-threaded, and the `AVBufferRef` is only
// cloned and dropped after creation, both atomically.
unsafe impl Send for HwDevice {}
// SAFETY: as `Send`.
unsafe impl Sync for HwDevice {}

impl HwDevice {
    /// Opens D3D12 on the adapter the window draws with: a shared texture
    /// cannot cross adapters.
    ///
    /// # Errors
    ///
    /// No such adapter, no D3D12 video support on it, or `FFmpeg` refused
    /// the device.
    pub fn open() -> eros::Result<Self> {
        let luid = crate::gpu::adapter_luid().context("the Vulkan adapter has no LUID")?;
        let luid = u64::from_le_bytes(luid);
        let luid = LUID {
            LowPart: (luid & u64::from(u32::MAX)) as u32,
            HighPart: (luid >> 32) as i32,
        };
        // SAFETY: plain factory and device creation with valid out-pointers.
        let device = unsafe {
            let factory: IDXGIFactory4 = CreateDXGIFactory2(DXGI_CREATE_FACTORY_FLAGS(0))
                .context("create the DXGI factory")?;
            let adapter: IDXGIAdapter1 = factory
                .EnumAdapterByLuid(luid)
                .context("find the Vulkan adapter in DXGI")?;
            let mut device: Option<ID3D12Device> = None;
            D3D12CreateDevice(&adapter, D3D_FEATURE_LEVEL_11_0, &mut device)
                .context("create the D3D12 device")?;
            device.context("D3D12 returned no device")?
        };
        // SAFETY: allocates an uninitialized device context or returns null.
        let mut ctx =
            unsafe { sys::av_hwdevice_ctx_alloc(sys::AVHWDeviceType::AV_HWDEVICE_TYPE_D3D12VA) };
        eros::ensure!(
            !ctx.is_null(),
            "av_hwdevice_ctx_alloc: D3D12VA is not built in"
        );
        // SAFETY: `ctx` is a D3D12VA device context, so `hwctx` is its
        // `AVD3D12VADeviceContext`. FFmpeg takes over one device reference.
        let ret = unsafe {
            let base = &mut *(*ctx).data.cast::<sys::AVHWDeviceContext>();
            let d3d = &mut *base.hwctx.cast::<AvDeviceContext>();
            d3d.device = device.clone().into_raw();
            sys::av_hwdevice_ctx_init(ctx)
        };
        if ret < 0 {
            // SAFETY: still ours.
            unsafe { sys::av_buffer_unref(&mut ctx) };
            eros::bail!(
                "this GPU driver offers no D3D12 video decoding: {}",
                av_error(ret)
            );
        }
        Ok(Self { device, ctx })
    }
}

impl Drop for HwDevice {
    fn drop(&mut self) {
        // SAFETY: from `av_hwdevice_ctx_alloc`, unref'd once.
        unsafe { sys::av_buffer_unref(&mut self.ctx) };
    }
}

/// Probes D3D12 decode: the device opens, and `FFmpeg` has a D3D12 config
/// for each codec. Whether the driver takes a given profile and size is only
/// known when the first packet is decoded.
pub fn probe() -> Capabilities {
    let has = |codec| {
        codec_has_hw(
            codec,
            sys::AVHWDeviceType::AV_HWDEVICE_TYPE_D3D12VA,
            sys::AVPixelFormat::AV_PIX_FMT_D3D12,
        )
    };
    if let Err(error) = HwDevice::open() {
        return Capabilities {
            hardware: false,
            h264: false,
            hevc: false,
            reason: Some(format!("{error}")),
        };
    }
    let h264 = has(sys::AVCodecID::AV_CODEC_ID_H264);
    let hevc = has(sys::AVCodecID::AV_CODEC_ID_HEVC);
    Capabilities {
        hardware: h264 || hevc,
        h264,
        hevc,
        reason: (!h264 && !hevc).then(|| "FFmpeg was built without D3D12 decoders".to_owned()),
    }
}

/// An NT handle, closed on drop.
struct Shared(HANDLE);

// SAFETY: an NT handle names a kernel object from any thread.
unsafe impl Send for Shared {}
// SAFETY: as `Send`.
unsafe impl Sync for Shared {}

impl Drop for Shared {
    fn drop(&mut self) {
        // SAFETY: from `CreateSharedHandle`, closed once.
        let _ = unsafe { CloseHandle(self.0) };
    }
}

/// The plane copies' fence, signalled once per copied frame.
struct Fence {
    id: u64,
    raw: ID3D12Fence,
    handle: Shared,
}

// SAFETY: D3D12 fences are free-threaded and the handle is only read.
unsafe impl Send for Fence {}
// SAFETY: as `Send`.
unsafe impl Sync for Fence {}

/// One plane's texture.
struct Plane {
    texture: ID3D12Resource,
    handle: Shared,
    width: u32,
    height: u32,
}

// SAFETY: D3D12 resources are free-threaded; the other fields are plain data.
unsafe impl Send for Plane {}
// SAFETY: as `Send`.
unsafe impl Sync for Plane {}

/// The pair of textures one decoded frame is copied into.
pub struct Planes {
    id: u64,
    /// `(width, height)` of the picture.
    size: (u32, u32),
    /// Two bytes per component (P010) rather than one (NV12).
    wide: bool,
    luma: Plane,
    chroma: Plane,
    fence: Arc<Fence>,
}

// SAFETY: D3D12 resources and fences are free-threaded, and nothing here is
// mutated after creation.
unsafe impl Send for Planes {}
// SAFETY: as `Send`.
unsafe impl Sync for Planes {}

/// One decoded picture, on its way to the renderer.
pub struct Picture {
    planes: Arc<Planes>,
    /// The fence value that says the copy into `planes` is complete.
    value: u64,
    /// A frame without pixels: size, timestamp, color and HDR metadata, in
    /// the software format libplacebo reads the plane layout from.
    props: Frame,
}

impl Picture {
    #[must_use]
    pub fn pts(&self) -> i64 {
        self.props.pts()
    }

    #[must_use]
    pub fn width(&self) -> u32 {
        self.props.width()
    }

    #[must_use]
    pub fn height(&self) -> u32 {
        self.props.height()
    }
}

/// A pool entry: its textures and the command list that fills them.
struct PoolSlot {
    planes: Arc<Planes>,
    allocator: ID3D12CommandAllocator,
    list: ID3D12GraphicsCommandList,
    value: u64,
}

// SAFETY: D3D12 devices, queues and command objects may be used from any
// thread; a copier is used by the one that owns its decoder.
unsafe impl Send for Copier {}

/// Copies decoded frames into pooled plane textures.
struct Copier {
    device: ID3D12Device,
    queue: ID3D12CommandQueue,
    fence: Arc<Fence>,
    value: u64,
    pool: Vec<PoolSlot>,
    /// Decoder surfaces the queued copies still read.
    sources: Vec<Frame>,
}

impl Copier {
    fn new(device: &ID3D12Device) -> eros::Result<Self> {
        // SAFETY: plain creation calls on a live device.
        unsafe {
            // A compute queue, not the copy queue: AMD's copy engine writes
            // the chroma texture in a layout Vulkan reads back scrambled.
            let queue: ID3D12CommandQueue = device
                .CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC {
                    Type: D3D12_COMMAND_LIST_TYPE_COMPUTE,
                    ..Default::default()
                })
                .context("create the plane copy queue")?;
            let fence: ID3D12Fence = device
                .CreateFence(0, D3D12_FENCE_FLAG_SHARED)
                .context("create the copy fence")?;
            let handle = device
                .CreateSharedHandle(&fence, None, GENERIC_ALL.0, PCWSTR::null())
                .context("share the copy fence")?;
            Ok(Self {
                device: device.clone(),
                queue,
                fence: Arc::new(Fence {
                    id: NEXT_ID.fetch_add(1, Ordering::Relaxed),
                    raw: fence,
                    handle: Shared(handle),
                }),
                value: 0,
                pool: Vec::new(),
                sources: Vec::new(),
            })
        }
    }

    /// Blocks until every queued copy is done, then lets go of the surfaces
    /// they read. The decoder reuses a surface as a reference on its own
    /// queue, so it must not run while a copy still reads one. At live pace
    /// the copies finished long ago and this does not block.
    fn wait_idle(&mut self) -> eros::Result<()> {
        if self.sources.is_empty() {
            return Ok(());
        }
        // SAFETY: a null event makes the call block until the value is reached.
        unsafe {
            if self.fence.raw.GetCompletedValue() < self.value {
                self.fence
                    .raw
                    .SetEventOnCompletion(self.value, HANDLE::default())
                    .context("wait for the plane copy")?;
            }
        }
        self.sources.clear();
        Ok(())
    }

    fn plane(&self, format: DXGI_FORMAT, width: u32, height: u32) -> eros::Result<Plane> {
        let heap = D3D12_HEAP_PROPERTIES {
            Type: D3D12_HEAP_TYPE_DEFAULT,
            ..Default::default()
        };
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
            Width: u64::from(width),
            Height: height,
            DepthOrArraySize: 1,
            MipLevels: 1,
            Format: format,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            // Lets the copy queue write and Vulkan read without barriers.
            Flags: D3D12_RESOURCE_FLAG_ALLOW_SIMULTANEOUS_ACCESS,
            ..Default::default()
        };
        let mut texture: Option<ID3D12Resource> = None;
        // SAFETY: valid descriptions and out-pointer.
        unsafe {
            self.device
                .CreateCommittedResource(
                    &heap,
                    D3D12_HEAP_FLAG_SHARED,
                    &desc,
                    D3D12_RESOURCE_STATE_COMMON,
                    None,
                    &mut texture,
                )
                .context("create a plane texture")?;
        }
        let texture = texture.context("D3D12 returned no texture")?;
        // SAFETY: the texture was created shared.
        let handle = unsafe {
            self.device
                .CreateSharedHandle(&texture, None, GENERIC_ALL.0, PCWSTR::null())
        }
        .context("share a plane texture")?;
        Ok(Plane {
            texture,
            handle: Shared(handle),
            width,
            height,
        })
    }

    /// The index of a pool slot of this shape that nothing is using.
    fn free_slot(&mut self, size: (u32, u32), wide: bool) -> eros::Result<usize> {
        // SAFETY: reading a live fence.
        let done = unsafe { self.fence.raw.GetCompletedValue() };
        let idle = |slot: &PoolSlot| Arc::strong_count(&slot.planes) == 1 && slot.value <= done;
        // A resolution change leaves the old shape's slots behind.
        self.pool
            .retain(|slot| !idle(slot) || (slot.planes.size == size && slot.planes.wide == wide));
        if let Some(index) = self.pool.iter().position(idle) {
            return Ok(index);
        }
        eros::ensure!(
            self.pool.len() < POOL_BOUND,
            "the plane pool is exhausted: frames are not being released"
        );
        let (luma_format, chroma_format) = if wide {
            (DXGI_FORMAT_R16_UNORM, DXGI_FORMAT_R16G16_UNORM)
        } else {
            (DXGI_FORMAT_R8_UNORM, DXGI_FORMAT_R8G8_UNORM)
        };
        let planes = Arc::new(Planes {
            id: NEXT_ID.fetch_add(1, Ordering::Relaxed),
            size,
            wide,
            luma: self.plane(luma_format, size.0, size.1)?,
            chroma: self.plane(chroma_format, size.0.div_ceil(2), size.1.div_ceil(2))?,
            fence: Arc::clone(&self.fence),
        });
        // SAFETY: plain creation calls; a new list is closed at once so that
        // every use starts with `Reset`.
        let (allocator, list) = unsafe {
            let allocator: ID3D12CommandAllocator = self
                .device
                .CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_COMPUTE)
                .context("create a command allocator")?;
            let list: ID3D12GraphicsCommandList = self
                .device
                .CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_COMPUTE, &allocator, None)
                .context("create a command list")?;
            list.Close().context("close a command list")?;
            (allocator, list)
        };
        self.pool.push(PoolSlot {
            planes,
            allocator,
            list,
            value: 0,
        });
        Ok(self.pool.len() - 1)
    }

    /// Queues the copy of `frame` (an `AV_PIX_FMT_D3D12` frame).
    fn copy(&mut self, frame: &Frame) -> eros::Result<Picture> {
        // SAFETY: a D3D12 frame's `data[0]` is its `AVD3D12VAFrame` and its
        // frames context names the software format.
        let (source, sw_format) = unsafe {
            let raw = &*frame.ptr();
            eros::ensure!(
                !raw.data[0].is_null() && !raw.hw_frames_ctx.is_null(),
                "the decoder returned a frame without a D3D12 surface"
            );
            let frames = &*(*raw.hw_frames_ctx).data.cast::<sys::AVHWFramesContext>();
            (&*raw.data[0].cast::<AvFrameDescriptor>(), frames.sw_format)
        };
        let wide = match sw_format {
            sys::AVPixelFormat::AV_PIX_FMT_NV12 => false,
            sys::AVPixelFormat::AV_PIX_FMT_P010LE => true,
            other => eros::bail!("unsupported decoder surface format {other:?}"),
        };
        let size = (frame.width(), frame.height());
        let index = self.free_slot(size, wide)?;
        let props = Frame::alloc()?;
        // SAFETY: `props` is a fresh frame; only scalar fields and the
        // metadata references are set on it.
        let ret = unsafe {
            (*props.ptr()).format = sw_format as c_int;
            (*props.ptr()).width = (*frame.ptr()).width;
            (*props.ptr()).height = (*frame.ptr()).height;
            sys::av_frame_copy_props(props.ptr(), frame.ptr())
        };
        eros::ensure!(ret >= 0, "av_frame_copy_props: {}", av_error(ret));

        self.value += 1;
        let value = self.value;
        let slot = &mut self.pool[index];
        // SAFETY: the pointers are FFmpeg's live COM objects, borrowed for
        // the call. The slot is idle, so resetting its list is allowed. The
        // source rests in COMMON after a decode and the destinations allow
        // simultaneous access, so the copy needs no barriers.
        unsafe {
            let texture = ID3D12Resource::from_raw_borrowed(&source.texture)
                .context("the frame has no texture")?;
            let decoded =
                ID3D12Fence::from_raw_borrowed(&source.fence).context("the frame has no fence")?;
            let slices = u32::from(texture.GetDesc().DepthOrArraySize);
            let slice = u32::try_from(source.subresource_index).unwrap_or(0);
            slot.allocator.Reset().context("reset the allocator")?;
            slot.list
                .Reset(&slot.allocator, None)
                .context("reset the command list")?;
            for (plane, target) in [&slot.planes.luma, &slot.planes.chroma]
                .into_iter()
                .enumerate()
            {
                let plane = u32::try_from(plane).unwrap_or(0);
                let to = D3D12_TEXTURE_COPY_LOCATION {
                    pResource: std::mem::transmute_copy(&target.texture),
                    Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                    Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                        SubresourceIndex: 0,
                    },
                };
                let from = D3D12_TEXTURE_COPY_LOCATION {
                    pResource: std::mem::transmute_copy(texture),
                    Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                    Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                        SubresourceIndex: slice + plane * slices,
                    },
                };
                // The decoder's surface is the coded size; copy the picture.
                let region = D3D12_BOX {
                    left: 0,
                    top: 0,
                    front: 0,
                    right: target.width,
                    bottom: target.height,
                    back: 1,
                };
                slot.list
                    .CopyTextureRegion(&to, 0, 0, 0, &from, Some(&region));
            }
            slot.list.Close().context("close the command list")?;
            self.queue
                .Wait(decoded, source.fence_value)
                .context("wait for the decode")?;
            let list: ID3D12CommandList = slot.list.cast().context("command list")?;
            self.queue.ExecuteCommandLists(&[Some(list)]);
            self.queue
                .Signal(&self.fence.raw, value)
                .context("signal the copy fence")?;
        }
        slot.value = value;
        let planes = Arc::clone(&slot.planes);
        self.sources.push(frame.clone_ref()?);
        Ok(Picture {
            planes,
            value,
            props,
        })
    }
}

impl Drop for Copier {
    fn drop(&mut self) {
        let _ = self.wait_idle();
    }
}

/// Hardware video decoding (D3D12) for one lane's configuration.
pub struct VideoDecoder {
    // Declared first: it drops before the decoder whose surfaces it reads.
    copier: Copier,
    context: VideoContext,
    /// Track timescale (ticks per second), for the packet timestamps.
    pub timescale: u32,
}

// SAFETY: a decoder lives on the one thread that owns its lane; the bound is
// only for moving it there.
unsafe impl Send for VideoDecoder {}

impl VideoDecoder {
    /// Opens the decoder for `config` on `device`.
    ///
    /// # Errors
    ///
    /// No decoder for the codec, or `FFmpeg` refused the configuration.
    pub fn open(
        config: &siphon_shared::riffle::VideoConfig,
        device: &HwDevice,
    ) -> eros::Result<Self> {
        let context = VideoContext::open(config, |ctx| {
            // SAFETY: the device context is live.
            let device_ref = unsafe { sys::av_buffer_ref(device.ctx) };
            eros::ensure!(!device_ref.is_null(), "av_buffer_ref: out of memory");
            // SAFETY: `ctx` is live and unopened and adopts the reference.
            unsafe {
                (*ctx).hw_device_ctx = device_ref;
                (*ctx).get_format = Some(pick_d3d12_format);
            }
            Ok(())
        })?;
        Ok(Self {
            copier: Copier::new(&device.device)?,
            context,
            timescale: config.timescale,
        })
    }

    /// Feeds one access unit; returns every frame it completes.
    pub fn push(&mut self, packet: &crate::media::Packet) -> eros::Result<Vec<Picture>> {
        self.copier.wait_idle()?;
        let mut pictures = Vec::new();
        let copier = &mut self.copier;
        self.context.push(packet, |frame| {
            pictures.push(copier.copy(frame)?);
            Ok(())
        })?;
        Ok(pictures)
    }

    pub fn flush(&mut self) {
        let _ = self.copier.wait_idle();
        self.context.flush();
    }
}

/// `get_format` callback: accept D3D12 surfaces only.
unsafe extern "C" fn pick_d3d12_format(
    _ctx: *mut sys::AVCodecContext,
    formats: *const sys::AVPixelFormat,
) -> sys::AVPixelFormat {
    // SAFETY: `FFmpeg` hands a null-terminated array valid for the call.
    unsafe { pick_format(formats, sys::AVPixelFormat::AV_PIX_FMT_D3D12) }
}

/// One plane imported into Vulkan.
#[derive(Clone, Copy)]
struct Image {
    raw: vk::Image,
    memory: vk::DeviceMemory,
    format: vk::Format,
    width: u32,
    height: u32,
}

/// A plane set's Vulkan images, kept while the decoder keeps the textures.
struct Import {
    id: u64,
    alive: Weak<Planes>,
    planes: [Image; 2],
}

/// A copy fence's Vulkan semaphore, kept while its decoder keeps the fence.
struct FenceImport {
    id: u64,
    alive: Weak<Fence>,
    semaphore: vk::Semaphore,
}

/// Turns decoded pictures into libplacebo frames for the renderer.
#[derive(Default)]
pub struct Mapper {
    imports: Vec<Import>,
    /// Imported copy fences as timeline semaphores.
    fences: Vec<FenceImport>,
}

/// What images are created for, and what libplacebo is told they allow.
fn usage() -> vk::ImageUsageFlags {
    vk::ImageUsageFlags::SAMPLED | vk::ImageUsageFlags::TRANSFER_SRC
}

impl Mapper {
    pub fn new() -> Self {
        Self::default()
    }

    fn semaphore(&mut self, placebo: &Placebo, fence: &Arc<Fence>) -> eros::Result<vk::Semaphore> {
        if let Some(import) = self.fences.iter().find(|import| import.id == fence.id) {
            return Ok(import.semaphore);
        }
        let device = placebo.device();
        let mut timeline =
            vk::SemaphoreTypeCreateInfo::default().semaphore_type(vk::SemaphoreType::TIMELINE);
        let info = vk::SemaphoreCreateInfo::default().push_next(&mut timeline);
        // SAFETY: a plain timeline semaphore on the live device.
        let semaphore = unsafe { device.create_semaphore(&info, None) }
            .context("create the fence semaphore")?;
        let import = vk::ImportSemaphoreWin32HandleInfoKHR::default()
            .semaphore(semaphore)
            .handle_type(vk::ExternalSemaphoreHandleTypeFlags::D3D12_FENCE)
            .handle(fence.handle.0.0 as vk::HANDLE);
        let loader = ash::khr::external_semaphore_win32::Device::new(placebo.instance(), device);
        // SAFETY: the handle is a shared D3D12 fence; importing it does not
        // consume it.
        if let Err(error) = unsafe { loader.import_semaphore_win32_handle(&import) } {
            // SAFETY: just created, unused.
            unsafe { device.destroy_semaphore(semaphore, None) };
            eros::bail!("import the D3D12 fence: {error}");
        }
        self.fences.push(FenceImport {
            id: fence.id,
            alive: Arc::downgrade(fence),
            semaphore,
        });
        Ok(semaphore)
    }

    fn import(placebo: &Placebo, plane: &Plane, format: vk::Format) -> eros::Result<Image> {
        let device = placebo.device();
        let handle_type = vk::ExternalMemoryHandleTypeFlags::D3D12_RESOURCE;
        let handle = plane.handle.0.0 as vk::HANDLE;
        let mut external = vk::ExternalMemoryImageCreateInfo::default().handle_types(handle_type);
        let info = vk::ImageCreateInfo::default()
            .image_type(vk::ImageType::TYPE_2D)
            .format(format)
            .extent(vk::Extent3D {
                width: plane.width,
                height: plane.height,
                depth: 1,
            })
            .mip_levels(1)
            .array_layers(1)
            .samples(vk::SampleCountFlags::TYPE_1)
            .tiling(vk::ImageTiling::OPTIMAL)
            .usage(usage())
            .push_next(&mut external);
        // SAFETY: a valid description on the live device.
        let image = unsafe { device.create_image(&info, None) }.context("create a plane image")?;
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
            Ok(memory) => Ok(Image {
                raw: image,
                memory,
                format,
                width: plane.width,
                height: plane.height,
            }),
            Err(error) => {
                // SAFETY: just created, unused.
                unsafe { device.destroy_image(image, None) };
                Err(error)
            }
        }
    }

    fn destroy_image(placebo: &Placebo, image: Image) {
        // SAFETY: no texture wraps the image any more and the GPU is done
        // with it (the caller's condition).
        unsafe {
            placebo.device().destroy_image(image.raw, None);
            placebo.device().free_memory(image.memory, None);
        }
    }

    fn images(&mut self, placebo: &Placebo, planes: &Arc<Planes>) -> eros::Result<[Image; 2]> {
        if let Some(import) = self.imports.iter().find(|import| import.id == planes.id) {
            return Ok(import.planes);
        }
        let (luma_format, chroma_format) = if planes.wide {
            (vk::Format::R16_UNORM, vk::Format::R16G16_UNORM)
        } else {
            (vk::Format::R8_UNORM, vk::Format::R8G8_UNORM)
        };
        let luma = Self::import(placebo, &planes.luma, luma_format)?;
        let chroma = match Self::import(placebo, &planes.chroma, chroma_format) {
            Ok(chroma) => chroma,
            Err(error) => {
                Self::destroy_image(placebo, luma);
                return Err(error);
            }
        };
        self.imports.push(Import {
            id: planes.id,
            alive: Arc::downgrade(planes),
            planes: [luma, chroma],
        });
        Ok([luma, chroma])
    }

    /// Wraps the picture's two planes, each released to libplacebo behind
    /// the copy fence.
    pub fn map(&mut self, placebo: &Placebo, picture: &Picture) -> eros::Result<pl::pl_frame> {
        let semaphore = self.semaphore(placebo, &picture.planes.fence)?;
        let images = self.images(placebo, &picture.planes)?;
        let mut out = pl::pl_frame::default();
        // SAFETY: `props` is a valid frame in a software format, which is all
        // the call reads; `out` borrows its side data and the caller keeps
        // the picture for as long as the mapping.
        unsafe {
            pl::libav::pl_frame_from_avframe(&mut out, picture.props.ptr().cast::<c_void>());
        }
        for (index, image) in images.into_iter().enumerate() {
            let mut texture =
                match placebo.wrap(image.raw, image.width, image.height, image.format, usage()) {
                    Ok(texture) => texture,
                    Err(error) => {
                        if index > 0 {
                            placebo.destroy_texture(&mut out.planes[0].texture);
                        }
                        return Err(error);
                    }
                };
            placebo.release_external(texture, semaphore.as_raw(), picture.value);
            std::mem::swap(&mut out.planes[index].texture, &mut texture);
        }
        Ok(out)
    }

    /// Releases a mapped frame whose last GPU use has finished.
    #[allow(clippy::unused_self, reason = "the VA-API mapper has the same shape")]
    pub fn unmap(&self, placebo: &Placebo, mapped: &mut pl::pl_frame) {
        for plane in &mut mapped.planes[..2] {
            placebo.destroy_texture(&mut plane.texture);
        }
    }

    /// Lets go of what closed decoders left behind, so their textures do not
    /// outlive the watch. Every mapped frame holds its planes and fence
    /// alive, so a dead entry's textures were all unmapped.
    pub fn trim(&mut self, placebo: &Placebo) {
        self.imports.retain(|import| {
            let alive = import.alive.strong_count() > 0;
            if !alive {
                for image in import.planes {
                    Self::destroy_image(placebo, image);
                }
            }
            alive
        });
        self.fences.retain(|import| {
            let alive = import.alive.strong_count() > 0;
            if !alive {
                // SAFETY: its frames were polled to completion before being
                // unmapped, so nothing still waits on it.
                unsafe { placebo.device().destroy_semaphore(import.semaphore, None) };
            }
            alive
        });
    }

    /// Releases the imports. Every frame must be unmapped and the GPU idle.
    pub fn destroy(&mut self, placebo: &Placebo) {
        for import in self.imports.drain(..) {
            for image in import.planes {
                Self::destroy_image(placebo, image);
            }
        }
        for import in self.fences.drain(..) {
            // SAFETY: the GPU is idle, so nothing waits on it.
            unsafe { placebo.device().destroy_semaphore(import.semaphore, None) };
        }
    }
}

#[cfg(test)]
mod tests {
    use std::process::Command;

    use super::*;

    const WIDTH: u32 = 854;
    const HEIGHT: u32 = 480;

    /// Runs the `ffmpeg` program, `None` when there is none to run.
    fn ffmpeg(args: &[&str]) -> Option<Vec<u8>> {
        let output = Command::new("ffmpeg")
            .args(["-v", "error"])
            .args(args)
            .output()
            .ok()?;
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        Some(output.stdout)
    }

    /// Splits an Annex B stream written with access unit delimiters, whose
    /// start code and first header byte are `aud`.
    fn access_units<'a>(stream: &'a [u8], aud: &[u8]) -> Vec<&'a [u8]> {
        let mut starts: Vec<usize> = (0..stream.len())
            .filter(|at| stream[*at..].starts_with(aud))
            .collect();
        starts.push(stream.len());
        starts
            .windows(2)
            .map(|pair| &stream[pair[0]..pair[1]])
            .collect()
    }

    fn download(placebo: &Placebo, texture: pl::pl_tex, row: usize, rows: usize) -> Vec<u8> {
        let mut bytes = vec![0u8; row * rows];
        let params = pl::pl_tex_transfer_params {
            tex: texture,
            row_pitch: row,
            ptr: bytes.as_mut_ptr().cast(),
            // SAFETY: an all-zero rectangle means the whole texture.
            rc: unsafe { std::mem::zeroed() },
            ..Default::default()
        };
        // SAFETY: the texture is live and `bytes` holds all of it.
        assert!(unsafe { pl::pl_tex_download(placebo.gpu(), &params) });
        bytes
    }

    /// How to make one test clip and read it back.
    struct Clip {
        codec: siphon_shared::riffle::VideoCodec,
        encoder: &'static [&'static str],
        /// Start code and header byte of an access unit delimiter.
        aud: [u8; 5],
        /// The raw layout `FFmpeg` writes the expected frames in.
        raw: &'static str,
        bytes_per_sample: usize,
    }

    /// The whole Windows path without a window: D3D12 decodes, the planes are
    /// copied and imported, and what libplacebo reads back is byte for byte
    /// what `FFmpeg`'s own decoder produces. H.264 for the 8-bit path and HEVC
    /// Main10 for the 16-bit one. Skips without a GPU or `ffmpeg`.
    #[test]
    fn decoded_planes_reach_libplacebo_unchanged() {
        let Ok((gpu, _)) = crate::gpu::create() else {
            eprintln!("skipped: no Vulkan device");
            return;
        };
        let Ok(device) = HwDevice::open() else {
            eprintln!("skipped: no D3D12 video device");
            return;
        };
        let placebo = Placebo::import(&gpu).expect("import into libplacebo");
        let mut mapper = Mapper::new();
        for clip in [
            Clip {
                codec: siphon_shared::riffle::VideoCodec::H264,
                encoder: &[
                    "-pix_fmt",
                    "yuv420p",
                    "-c:v",
                    "libx264",
                    "-bf",
                    "0",
                    "-g",
                    "15",
                    "-x264-params",
                    "aud=1",
                    "-f",
                    "h264",
                ],
                aud: [0, 0, 0, 1, 0x09],
                raw: "nv12",
                bytes_per_sample: 1,
            },
            Clip {
                codec: siphon_shared::riffle::VideoCodec::H265,
                encoder: &[
                    "-pix_fmt",
                    "yuv420p10le",
                    "-c:v",
                    "libx265",
                    "-x265-params",
                    "aud=1:bframes=0:keyint=15:log-level=error",
                    "-f",
                    "hevc",
                ],
                aud: [0, 0, 0, 1, 0x46],
                raw: "p010le",
                bytes_per_sample: 2,
            },
        ] {
            check(&device, &placebo, &mut mapper, &clip);
        }
        mapper.destroy(&placebo);
    }

    fn check(device: &HwDevice, placebo: &Placebo, mapper: &mut Mapper, clip: &Clip) {
        let codec = clip.codec;
        let path =
            std::env::temp_dir().join(format!("siphon-d3d12-{}-{codec:?}", std::process::id()));
        let file = path.to_str().expect("utf-8 temp path");
        let source = format!("testsrc2=size={WIDTH}x{HEIGHT}:rate=30");
        let mut encode = vec!["-y", "-f", "lavfi", "-i", &source, "-frames:v", "40"];
        encode.extend_from_slice(clip.encoder);
        encode.push(file);
        if ffmpeg(&encode).is_none() {
            eprintln!("skipped: no ffmpeg program");
            return;
        }
        let expected = ffmpeg(&["-i", file, "-f", "rawvideo", "-pix_fmt", clip.raw, "-"])
            .expect("ffmpeg ran a moment ago");
        let stream = std::fs::read(&path).expect("read the clip");
        let _ = std::fs::remove_file(&path);

        let mut decoder = VideoDecoder::open(
            &siphon_shared::riffle::VideoConfig {
                codec,
                extradata: Vec::new(),
                width: WIDTH,
                height: HEIGHT,
                timescale: 90_000,
                origin_ms: 0,
            },
            device,
        )
        .expect("open the decoder");
        let (row, rows) = (WIDTH as usize * clip.bytes_per_sample, HEIGHT as usize);
        let frame_bytes = row * rows * 3 / 2;
        let mut seen = 0;
        for (index, unit) in access_units(&stream, &clip.aud).into_iter().enumerate() {
            let pts = i64::try_from(index).unwrap_or(0) * 3000;
            let packet = crate::media::Packet {
                lane: 0,
                class: siphon_shared::riffle::Class::Video,
                bytes: unit.to_vec(),
                pts,
                dts: pts,
                keyframe: index % 15 == 0,
            };
            for picture in decoder.push(&packet).expect("decode") {
                let mut frame = mapper.map(placebo, &picture).expect("map");
                let want = &expected[seen * frame_bytes..][..frame_bytes];
                let luma = download(placebo, frame.planes[0].texture, row, rows);
                let chroma = download(placebo, frame.planes[1].texture, row, rows / 2);
                assert!(luma == want[..row * rows], "{codec:?} luma of frame {seen}");
                assert!(
                    chroma == want[row * rows..],
                    "{codec:?} chroma of frame {seen}"
                );
                placebo.finish();
                mapper.unmap(placebo, &mut frame);
                seen += 1;
            }
        }
        // The decoder may still hold its last frames for reordering.
        assert!(seen >= 30, "{codec:?}: only {seen} frames came out");
    }
}
