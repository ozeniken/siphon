//! The Windows chain: a composition swapchain, resizing in step with the window.
//!
//! libplacebo draws into shared D3D12 textures. At rest they are the buffers
//! of a presentation manager (the composition swapchain API), which can reach
//! independent flip. Once a border drag has resized the window, composition
//! textures are shown instead, each put on screen by a DirectComposition commit
//! tagged with DWM's resize object. DWM applies that commit in the same frame
//! as the window's new size, so neither is ever seen without the other.
//!
//! Joining a D3D12 queue to either, and the resize object itself, go through
//! interfaces Microsoft does not document. They were worked out on Windows 11
//! 24H2, so [`Composition::new`] refuses every build outside [`BUILDS`] and the
//! window falls back to the Vulkan chain (`wsi.rs`). `notes/windows-present.md`
//! has the measurements behind the choices here.

use std::cell::Cell;
use std::cell::RefCell;
use std::ffi::c_void;
use std::ops::RangeInclusive;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;
use std::time::Instant;

use ash::vk;
use eros::Context as _;
use libplacebo_sys as pl;
use raw_window_handle::HasWindowHandle as _;
use raw_window_handle::RawWindowHandle;
use tracing::info;
use tracing::warn;
use windows::Win32::Foundation::CloseHandle;
use windows::Win32::Foundation::HANDLE;
use windows::Win32::Foundation::HWND;
use windows::Win32::Foundation::LPARAM;
use windows::Win32::Foundation::LRESULT;
use windows::Win32::Foundation::RECT;
use windows::Win32::Foundation::WAIT_OBJECT_0;
use windows::Win32::Foundation::WPARAM;
use windows::Win32::Graphics::CompositionSwapchain::CreatePresentationFactory;
use windows::Win32::Graphics::CompositionSwapchain::IPresentationBuffer;
use windows::Win32::Graphics::CompositionSwapchain::IPresentationFactory;
use windows::Win32::Graphics::CompositionSwapchain::IPresentationManager;
use windows::Win32::Graphics::CompositionSwapchain::IPresentationSurface;
use windows::Win32::Graphics::Direct3D12::D3D12_COMMAND_LIST_TYPE_DIRECT;
use windows::Win32::Graphics::Direct3D12::D3D12_COMMAND_QUEUE_DESC;
use windows::Win32::Graphics::Direct3D12::D3D12_FENCE_FLAG_NONE;
use windows::Win32::Graphics::Direct3D12::D3D12_FENCE_FLAG_SHARED;
use windows::Win32::Graphics::Direct3D12::D3D12_HEAP_FLAG_ALLOW_DISPLAY;
use windows::Win32::Graphics::Direct3D12::D3D12_HEAP_FLAG_NONE;
use windows::Win32::Graphics::Direct3D12::D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET;
use windows::Win32::Graphics::Direct3D12::D3D12_RESOURCE_FLAG_ALLOW_SIMULTANEOUS_ACCESS;
use windows::Win32::Graphics::Direct3D12::ID3D12CommandAllocator;
use windows::Win32::Graphics::Direct3D12::ID3D12CommandQueue;
use windows::Win32::Graphics::Direct3D12::ID3D12Device;
use windows::Win32::Graphics::Direct3D12::ID3D12Fence;
use windows::Win32::Graphics::Direct3D12::ID3D12GraphicsCommandList;
use windows::Win32::Graphics::Direct3D12::ID3D12Resource;
use windows::Win32::Graphics::DirectComposition::DCompositionCreateDevice3;
use windows::Win32::Graphics::DirectComposition::DCompositionCreateSurfaceHandle;
use windows::Win32::Graphics::DirectComposition::DCompositionWaitForCompositorClock;
use windows::Win32::Graphics::DirectComposition::IDCompositionDesktopDevice;
use windows::Win32::Graphics::DirectComposition::IDCompositionDevice4;
use windows::Win32::Graphics::DirectComposition::IDCompositionTarget;
use windows::Win32::Graphics::DirectComposition::IDCompositionTexture;
use windows::Win32::Graphics::DirectComposition::IDCompositionVisual2;
use windows::Win32::Graphics::Dxgi::Common::DXGI_ALPHA_MODE_IGNORE;
use windows::Win32::Graphics::Dxgi::Common::DXGI_ALPHA_MODE_PREMULTIPLIED;
use windows::Win32::Graphics::Dxgi::Common::DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709;
use windows::Win32::Graphics::Dxgi::Common::DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020;
use windows::Win32::Graphics::Dxgi::Common::DXGI_COLOR_SPACE_TYPE;
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT;
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_R10G10B10A2_UNORM;
use windows::Win32::Graphics::Gdi::GetMonitorInfoW;
use windows::Win32::Graphics::Gdi::MONITOR_DEFAULTTONEAREST;
use windows::Win32::Graphics::Gdi::MONITORINFO;
use windows::Win32::Graphics::Gdi::MonitorFromWindow;
use windows::Win32::Graphics::Gdi::RDW_INTERNALPAINT;
use windows::Win32::Graphics::Gdi::RDW_NOCHILDREN;
use windows::Win32::Graphics::Gdi::RDW_UPDATENOW;
use windows::Win32::Graphics::Gdi::RedrawWindow;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::LibraryLoader::GetProcAddress;
use windows::Win32::System::Threading::WaitForMultipleObjects;
use windows::Win32::UI::Shell::DefSubclassProc;
use windows::Win32::UI::Shell::RemoveWindowSubclass;
use windows::Win32::UI::Shell::SetWindowSubclass;
use windows::Win32::UI::WindowsAndMessaging::CreateWindowExW;
use windows::Win32::UI::WindowsAndMessaging::DestroyWindow;
use windows::Win32::UI::WindowsAndMessaging::PostMessageW;
use windows::Win32::UI::WindowsAndMessaging::RegisterWindowMessageW;
use windows::Win32::UI::WindowsAndMessaging::SIZE_MINIMIZED;
use windows::Win32::UI::WindowsAndMessaging::WINDOW_EX_STYLE;
use windows::Win32::UI::WindowsAndMessaging::WM_ENTERSIZEMOVE;
use windows::Win32::UI::WindowsAndMessaging::WM_EXITSIZEMOVE;
use windows::Win32::UI::WindowsAndMessaging::WM_SIZE;
use windows::Win32::UI::WindowsAndMessaging::WS_CHILD;
use windows::core::GUID;
use windows::core::HRESULT;
use windows::core::IUnknown;
use windows::core::Interface;
use windows::core::PCSTR;
use windows::core::w;
use zgui::geom::Device;
use zgui::geom::Size;
use zgui::platform::GpuSurface;
use zgui::platform::Surface;

use super::Acquired;
use super::wants_hdr;
use crate::interop;
use crate::interop::Image;
use crate::interop::Shared;
use crate::placebo::Placebo;

/// The Windows builds whose private interfaces are the ones used here: 24H2,
/// where they were measured, and 25H2, which is the same system files behind an
/// enablement package.
const BUILDS: [RangeInclusive<u32>; 2] = [26100..=26100, 26200..=26200];

/// Buffers at rest: on screen, queued and being drawn.
const REST_BUFFERS: usize = 3;
/// And in a drag, where the compositor was counted holding two replaced ones.
const DRAG_BUFFERS: usize = 4;
/// Past this width DWM falls behind a resize, for reasons unknown, so a drag's
/// buffers only get wider when the window itself is.
const CLEAN_WIDTH: u32 = 4096;
/// How a drag's buffers grow once the window outgrows them.
const GROWTH: u32 = 256;
/// How long to wait for the compositor to give a buffer back.
const BUFFER_WAIT_MS: u32 = 100;
/// Buffers failing to come back this many times in a row, in a drag, means the
/// presents are stuck, which once froze the display until a restart.
const STUCK: u32 = 5;
/// How long the GPU may take over a frame before the chain is given up on.
const GPU_WAIT_MS: u32 = 2000;
/// How long the window waits for a frame of its new size. The toolkit answers
/// one resize a refresh, so this has to cover a slow display and a slow frame.
const RESIZE_WAIT: Duration = Duration::from_millis(100);

/// The composition device's `SetSynchronization(HANDLE)`, slot 3.
const DEVICE_SYNC: GUID = GUID::from_u128(0xfb4ad130_2175_48d8_9cb5_ba840543452a);
/// Its `PresentCompositionTextures(queues, count)`, slot 40.
const DEVICE_PRESENT: GUID = GUID::from_u128(0x07b0bfd7_bba5_4f37_8965_b9333275ca51);
/// The presentation manager's `ExecuteCommandListsAndPresent`, slot 6.
const MANAGER_PRESENT: GUID = GUID::from_u128(0xd6ae97ae_0d90_401a_af03_2ee8c6f858ee);

type SetSynchronization = unsafe extern "system" fn(*mut c_void, HANDLE) -> HRESULT;
type PresentTextures = unsafe extern "system" fn(*mut c_void, *const *mut c_void, u32) -> HRESULT;
type ExecuteAndPresent =
    unsafe extern "system" fn(*mut c_void, *mut c_void, u32, *const *mut c_void) -> HRESULT;

/// Entry `slot` of a COM object's method table.
///
/// # Safety
///
/// `F` must be the type of that method.
unsafe fn method<F: Copy>(object: &IUnknown, slot: usize) -> F {
    // SAFETY: a COM object starts with a pointer to its table; the caller
    // vouches for the slot and its type.
    unsafe {
        let table = *object.as_raw().cast::<*const *const c_void>();
        std::mem::transmute_copy(&*table.add(slot))
    }
}

/// An interface the bindings do not have.
fn query(object: &impl Interface, iid: GUID) -> windows::core::Result<IUnknown> {
    let mut raw: *mut c_void = std::ptr::null_mut();
    // SAFETY: a live object; a successful query hands over a reference.
    unsafe {
        object.query(&iid, &mut raw).ok()?;
        Ok(IUnknown::from_raw(raw))
    }
}

/// Whether this is a Windows build in [`BUILDS`].
fn known_build() -> eros::Result<()> {
    let build: String = winreg::RegKey::predef(winreg::enums::HKEY_LOCAL_MACHINE)
        .open_subkey(r"SOFTWARE\Microsoft\Windows NT\CurrentVersion")
        .and_then(|key| key.get_value("CurrentBuildNumber"))
        .context("read the Windows build")?;
    let number = build.parse::<u32>().context("read the Windows build")?;
    eros::ensure!(
        BUILDS.iter().any(|known| known.contains(&number)),
        "Windows build {number} is not one its private interfaces are known on"
    );
    Ok(())
}

/// user32's resize synchronization, exported by ordinal only.
#[derive(Clone, Copy)]
struct Layout {
    /// The synchronization object of the resize step in progress.
    object: unsafe extern "system" fn(HWND, *mut HANDLE) -> i32,
    enable: unsafe extern "system" fn(HWND, i32),
    /// Lets DWM show the window's new size.
    completed: unsafe extern "system" fn(HWND) -> i32,
}

impl Layout {
    fn load() -> eros::Result<Self> {
        // SAFETY: user32 is loaded for the life of a process with a window. The
        // ordinals have these signatures on `BUILDS`, which was checked.
        unsafe {
            let user32 = GetModuleHandleW(w!("user32.dll")).context("find user32")?;
            let at = |ordinal: usize| {
                GetProcAddress(user32, PCSTR(ordinal as *const u8))
                    .context("user32 has no resize synchronization")
            };
            Ok(Self {
                object: std::mem::transmute::<
                    unsafe extern "system" fn() -> isize,
                    unsafe extern "system" fn(HWND, *mut HANDLE) -> i32,
                >(at(2614)?),
                enable: std::mem::transmute::<
                    unsafe extern "system" fn() -> isize,
                    unsafe extern "system" fn(HWND, i32),
                >(at(2615)?),
                completed: std::mem::transmute::<
                    unsafe extern "system" fn() -> isize,
                    unsafe extern "system" fn(HWND) -> i32,
                >(at(2538)?),
            })
        }
    }
}

/// The subclass slot this chain owns on the window.
const SUBCLASS_ID: usize = 0x5152;

/// What the window procedure and the chain tell each other. Both run on the
/// window's thread.
struct Drag {
    layout: Layout,
    /// Layout synchronization only starts for a window that has a child with it
    /// enabled as well. This one is never shown.
    child: HWND,
    surface: Arc<dyn Surface>,
    /// Between `WM_ENTERSIZEMOVE` and `WM_EXITSIZEMOVE`.
    active: Cell<bool>,
    /// The size the window waits for a frame of.
    awaited: Cell<Option<(u32, u32)>>,
    /// The size of the last step.
    size: Cell<(u32, u32)>,
    /// The resize step's object, until a commit takes it.
    object: Cell<HANDLE>,
    /// Whether the frame the window waits for has been committed.
    drawn: Cell<bool>,
    /// Whether DWM is still holding the last step back.
    held: Cell<bool>,
    /// Posted by a step to itself, to let go of it once `WM_SIZE` has returned.
    release: u32,
}

impl Drag {
    fn install(hwnd: HWND, surface: &Arc<dyn Surface>) -> eros::Result<Rc<Self>> {
        let layout = Layout::load()?;
        // SAFETY: a hidden child of our own window, made on its thread.
        let child = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("STATIC"),
                w!(""),
                WS_CHILD,
                0,
                0,
                1,
                1,
                Some(hwnd),
                None,
                None,
                None,
            )
        }
        .context("create the resize child")?;
        let this = Rc::new(Self {
            layout,
            child,
            surface: Arc::clone(surface),
            active: Cell::new(false),
            awaited: Cell::new(None),
            size: Cell::new((0, 0)),
            object: Cell::new(HANDLE::default()),
            drawn: Cell::new(false),
            held: Cell::new(false),
            // SAFETY: a plain registration of a constant name.
            release: unsafe { RegisterWindowMessageW(w!("SiphonLayoutCompleted")) },
        });
        // SAFETY: the pointer stays valid until `remove`, which takes the
        // subclass off before the chain lets go of its reference.
        let installed = unsafe {
            SetWindowSubclass(
                hwnd,
                Some(drag_proc),
                SUBCLASS_ID,
                Rc::as_ptr(&this) as usize,
            )
        };
        if !installed.as_bool() {
            // SAFETY: created above.
            let _ = unsafe { DestroyWindow(child) };
            eros::bail!("could not subclass the window for resizes");
        }
        // SAFETY: both windows are ours.
        unsafe {
            (layout.enable)(hwnd, 1);
            (layout.enable)(child, 1);
        }
        Ok(this)
    }

    fn remove(&self, hwnd: HWND) {
        self.complete(hwnd);
        // SAFETY: both windows are ours; each call undoes one in `install`.
        unsafe {
            (self.layout.enable)(self.child, 0);
            (self.layout.enable)(hwnd, 0);
            let _ = RemoveWindowSubclass(hwnd, Some(drag_proc), SUBCLASS_ID);
            let _ = DestroyWindow(self.child);
        }
        self.close_object();
    }

    fn close_object(&self) {
        let object = self.object.take();
        if !object.is_invalid() {
            // SAFETY: the query handed us the handle, and it was not used.
            let _ = unsafe { CloseHandle(object) };
        }
    }

    /// Lets DWM show the last step's size. One call does it: the step counts
    /// one layout, whichever of the two windows reports it.
    fn complete(&self, hwnd: HWND) {
        if self.held.take() {
            // SAFETY: our window, on its own thread.
            unsafe { (self.layout.completed)(hwnd) };
        }
    }

    /// One size step of a drag: returns once a frame of the new size has been
    /// committed with the step's object, and has DWM show both right after.
    fn resized(&self, hwnd: HWND, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
        self.complete(hwnd);
        self.close_object();
        let mut object = HANDLE::default();
        // SAFETY: our window, on its own thread.
        unsafe { (self.layout.object)(hwnd, &mut object) };
        self.object.set(object);
        self.awaited.set(Some(self.size.get()));
        self.drawn.set(false);
        // SAFETY: the rest of the subclass chain; it tells the toolkit the size.
        let result = unsafe { DefSubclassProc(hwnd, WM_SIZE, wparam, lparam) };
        let started = Instant::now();
        loop {
            // SAFETY: our window; paints it before returning.
            let _ = unsafe {
                RedrawWindow(
                    Some(hwnd),
                    None,
                    None,
                    RDW_INTERNALPAINT | RDW_UPDATENOW | RDW_NOCHILDREN,
                )
            };
            if self.drawn.get() || started.elapsed() >= RESIZE_WAIT {
                break;
            }
            // The toolkit declines a second resize inside one refresh.
            // SAFETY: a plain wait.
            unsafe { DCompositionWaitForCompositorClock(None, 20) };
        }
        self.awaited.set(None);
        self.close_object();
        self.held.set(true);
        // Not from in here: this window has a redirection bitmap, and for such a
        // window a step completed inside `WM_SIZE` leaves its timeout running.
        // That then fires in the first long pause and ends synchronization for
        // the rest of the drag.
        // SAFETY: a message of our own to our own window.
        let posted = self.release != 0
            && unsafe { PostMessageW(Some(hwnd), self.release, WPARAM(0), LPARAM(0)) }.is_ok();
        if !posted {
            self.complete(hwnd);
        }
        result
    }
}

unsafe extern "system" fn drag_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _id: usize,
    data: usize,
) -> LRESULT {
    let data = data as *const Drag;
    // A frame drawn from in here can replace the chain, so hold on to it.
    // SAFETY: `data` is the chain's `Rc`, alive while the subclass is installed.
    let drag = unsafe {
        Rc::increment_strong_count(data);
        Rc::from_raw(data)
    };
    match message {
        _ if message == drag.release && message != 0 => {
            drag.complete(hwnd);
            return LRESULT(0);
        }
        WM_ENTERSIZEMOVE => {
            drag.active.set(true);
            drag.size.set((0, 0));
        }
        WM_EXITSIZEMOVE => {
            drag.complete(hwnd);
            drag.active.set(false);
            // The frame that goes back to buffers of the window's size.
            drag.surface.request_redraw();
        }
        WM_SIZE if drag.active.get() && wparam.0 != SIZE_MINIMIZED as usize => {
            let packed = lparam.0 as u32;
            let size = (packed & 0xffff, packed >> 16);
            // A repeated size gets no new frame from the toolkit to wait for.
            if drag.size.replace(size) != size {
                return drag.resized(hwnd, wparam, lparam);
            }
        }
        _ => {}
    }
    // SAFETY: chained to the next procedure in the subclass chain.
    unsafe { DefSubclassProc(hwnd, message, wparam, lparam) }
}

/// What a set of buffers was made for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Shape {
    width: u32,
    height: u32,
    hdr: bool,
}

impl Shape {
    const fn format(self) -> (DXGI_FORMAT, vk::Format) {
        if self.hdr {
            (
                DXGI_FORMAT_R10G10B10A2_UNORM,
                vk::Format::A2B10G10R10_UNORM_PACK32,
            )
        } else {
            (DXGI_FORMAT_B8G8R8A8_UNORM, vk::Format::B8G8R8A8_UNORM)
        }
    }

    const fn color_space(self) -> DXGI_COLOR_SPACE_TYPE {
        if self.hdr {
            DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020
        } else {
            // What Windows calls the sRGB desktop.
            DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709
        }
    }
}

/// One D3D12 texture as libplacebo draws into it.
struct Target {
    texture: pl::pl_tex,
    image: Image,
    resource: ID3D12Resource,
}

/// A buffer of the presentation manager.
struct RestBuffer {
    target: Target,
    buffer: IPresentationBuffer,
    /// Signalled while the compositor does not hold the buffer.
    available: HANDLE,
    allocator: ID3D12CommandAllocator,
    /// Empty: presenting appends its own work to a list of ours.
    list: ID3D12GraphicsCommandList,
}

/// A composition texture, for a drag.
struct DragBuffer {
    target: Target,
    texture: IDCompositionTexture,
    /// Reached when no later compositor frame will show it. The GPU can still
    /// be reading it then.
    free: Option<(ID3D12Fence, u64)>,
}

#[derive(Clone, Copy)]
enum Slot {
    Rest(usize),
    Drag(usize),
}

struct State {
    placebo: Rc<Placebo>,
    hwnd: HWND,
    device: ID3D12Device,
    queue: ID3D12CommandQueue,
    /// Signalled by libplacebo when a frame is drawn; `semaphore` is its
    /// Vulkan side.
    rendered: ID3D12Fence,
    semaphore: vk::Semaphore,
    value: u64,
    idle: ID3D12Fence,
    idle_value: u64,

    composition: IDCompositionDevice4,
    sync: IUnknown,
    present: IUnknown,
    visual: IDCompositionVisual2,
    _target: IDCompositionTarget,
    manager: IPresentationManager,
    manager_present: IUnknown,
    surface: IPresentationSurface,
    _surface_handle: Shared,
    /// The manager's surface, as the visual's content.
    content: IUnknown,

    rest: Vec<RestBuffer>,
    rest_shape: Option<Shape>,
    drag: Vec<DragBuffer>,
    drag_shape: Option<Shape>,
    /// The composition texture on screen, when that is what is shown.
    shown: Option<usize>,
    acquired: Option<Slot>,
    stuck: u32,
}

impl State {
    fn new(placebo: &Rc<Placebo>, hwnd: HWND) -> eros::Result<Self> {
        let device = interop::open_device()?;
        // SAFETY: plain creation calls on live objects. The private interfaces
        // are queried for, not assumed.
        unsafe {
            let queue: ID3D12CommandQueue = device
                .CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC {
                    Type: D3D12_COMMAND_LIST_TYPE_DIRECT,
                    ..Default::default()
                })
                .context("create the present queue")?;
            let rendered: ID3D12Fence = device
                .CreateFence(0, D3D12_FENCE_FLAG_SHARED)
                .context("create the render fence")?;
            let idle: ID3D12Fence = device
                .CreateFence(0, D3D12_FENCE_FLAG_NONE)
                .context("create the idle fence")?;

            let desktop: IDCompositionDesktopDevice =
                DCompositionCreateDevice3(None::<&IUnknown>).context("open DirectComposition")?;
            let composition: IDCompositionDevice4 =
                desktop.cast().context("composition textures")?;
            let sync = query(&desktop, DEVICE_SYNC).context("resize synchronization")?;
            let present = query(&desktop, DEVICE_PRESENT).context("D3D12 composition textures")?;

            let factory: IPresentationFactory =
                CreatePresentationFactory(&device).context("open the composition swapchain")?;
            eros::ensure!(
                factory.IsPresentationSupported() != 0,
                "the driver does not support the composition swapchain"
            );
            let manager = factory
                .CreatePresentationManager()
                .context("create the presentation manager")?;
            let manager_present = query(&manager, MANAGER_PRESENT).context("D3D12 presents")?;

            let target = desktop
                .CreateTargetForHwnd(hwnd, false)
                .context("create the composition target")?;
            let visual = desktop.CreateVisual().context("create the visual")?;
            target.SetRoot(&visual).context("set the visual")?;
            // Read and write access.
            let handle =
                DCompositionCreateSurfaceHandle(3, None).context("create the surface handle")?;
            let surface_handle = Shared::own(handle);
            let surface = manager
                .CreatePresentationSurface(handle)
                .context("create the presentation surface")?;
            let content = desktop
                .CreateSurfaceFromHandle(handle)
                .context("show the presentation surface")?;
            visual.SetContent(&content).context("set the content")?;
            composition.Commit().context("commit the visual")?;

            // Last, so that nothing above can leak it.
            let semaphore = interop::import_fence(placebo, &Shared::new(&device, &rendered)?)?;
            Ok(Self {
                placebo: Rc::clone(placebo),
                hwnd,
                device,
                queue,
                rendered,
                semaphore,
                value: 0,
                idle,
                idle_value: 0,
                composition,
                sync,
                present,
                visual,
                _target: target,
                manager,
                manager_present,
                surface,
                _surface_handle: surface_handle,
                content,
                rest: Vec::new(),
                rest_shape: None,
                drag: Vec::new(),
                drag_shape: None,
                shown: None,
                acquired: None,
                stuck: 0,
            })
        }
    }

    fn target(&self, shape: Shape, for_drag: bool) -> eros::Result<Target> {
        let (format, vk_format) = shape.format();
        // `ALLOW_DISPLAY` is what lets a buffer reach a display plane.
        let (heap, access) = if for_drag {
            (
                D3D12_HEAP_FLAG_NONE,
                D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET
                    | D3D12_RESOURCE_FLAG_ALLOW_SIMULTANEOUS_ACCESS,
            )
        } else {
            (
                D3D12_HEAP_FLAG_ALLOW_DISPLAY,
                D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET,
            )
        };
        let size = (shape.width, shape.height);
        let resource = interop::shared_texture(&self.device, format, size, heap, access)
            .context("create a window buffer")?;
        let usage = vk::ImageUsageFlags::COLOR_ATTACHMENT
            | vk::ImageUsageFlags::TRANSFER_SRC
            | vk::ImageUsageFlags::TRANSFER_DST;
        let handle = Shared::new(&self.device, &resource)?;
        let image = Image::import(&self.placebo, &handle, vk_format, size, usage)?;
        match self
            .placebo
            .wrap(image.raw, size.0, size.1, vk_format, usage)
        {
            Ok(texture) => Ok(Target {
                texture,
                image,
                resource,
            }),
            Err(error) => {
                image.destroy(&self.placebo);
                Err(error)
            }
        }
    }

    fn free_target(&self, mut target: Target) {
        self.placebo.destroy_texture(&mut target.texture);
        target.image.destroy(&self.placebo);
    }

    /// Waits until neither API has work left on the buffers. When this returns
    /// false the GPU may still use them, so they have to be leaked, not freed.
    fn drain(&mut self) -> bool {
        self.placebo.finish();
        self.idle_value += 1;
        // SAFETY: live queue and fences. On a removed device the signal fails
        // and nothing is pending.
        let queued = unsafe {
            // Vulkan is done, so a frame it has not signalled was lost with its
            // device, and the queue would wait for it forever.
            if self.rendered.GetCompletedValue() < self.value {
                let _ = self.rendered.Signal(self.value);
            }
            self.queue.Signal(&self.idle, self.idle_value).is_ok()
        };
        if queued && let Err(error) = interop::wait_fence(&self.idle, self.idle_value, GPU_WAIT_MS)
        {
            warn!(target: "ui", "composition swapchain: {error}");
            return false;
        }
        true
    }

    /// Lets go of the manager's buffers. The system keeps one that is still on
    /// screen until something replaces it.
    fn drop_rest(&mut self) {
        self.rest_shape = None;
        if self.rest.is_empty() {
            return;
        }
        let idle = self.drain();
        for entry in std::mem::take(&mut self.rest) {
            if !idle {
                std::mem::forget(entry);
                continue;
            }
            // SAFETY: our handle to the buffer's event, not used again.
            let _ = unsafe { CloseHandle(entry.available) };
            self.free_target(entry.target);
        }
    }

    fn drop_drag(&mut self) {
        self.drag_shape = None;
        self.shown = None;
        if self.drag.is_empty() {
            return;
        }
        let idle = self.drain();
        for entry in std::mem::take(&mut self.drag) {
            if !idle {
                std::mem::forget(entry);
                continue;
            }
            self.free_target(entry.target);
        }
    }

    fn ensure_rest(&mut self, shape: Shape) -> eros::Result<()> {
        if self.rest_shape == Some(shape) {
            return Ok(());
        }
        self.drop_rest();
        for _ in 0..REST_BUFFERS {
            let target = self.target(shape, false)?;
            match self.register(&target) {
                Ok((buffer, available, allocator, list)) => self.rest.push(RestBuffer {
                    target,
                    buffer,
                    available,
                    allocator,
                    list,
                }),
                Err(error) => {
                    self.free_target(target);
                    return Err(error);
                }
            }
        }
        // Both take effect with the next present.
        // SAFETY: a live surface.
        unsafe {
            self.surface
                .SetSourceRect(&RECT {
                    left: 0,
                    top: 0,
                    right: shape.width as i32,
                    bottom: shape.height as i32,
                })
                .context("set the surface size")?;
            self.surface
                .SetColorSpace(shape.color_space())
                .context("set the surface color space")?;
        }
        self.rest_shape = Some(shape);
        Ok(())
    }

    fn register(
        &self,
        target: &Target,
    ) -> eros::Result<(
        IPresentationBuffer,
        HANDLE,
        ID3D12CommandAllocator,
        ID3D12GraphicsCommandList,
    )> {
        let (allocator, list) =
            interop::command_list(&self.device, D3D12_COMMAND_LIST_TYPE_DIRECT)?;
        // SAFETY: plain creation calls on live objects.
        unsafe {
            let buffer = self
                .manager
                .AddBufferFromResource(&target.resource)
                .context("register a window buffer")?;
            let available = buffer
                .GetAvailableEvent()
                .context("follow a window buffer")?;
            Ok((buffer, available, allocator, list))
        }
    }

    fn ensure_drag(&mut self, need: Shape) -> eros::Result<()> {
        let have = self.drag_shape.filter(|have| have.hdr == need.hdr);
        let (width, height) = have.map_or_else(
            || {
                let (width, height) = monitor_size(self.hwnd);
                (width.min(CLEAN_WIDTH), height)
            },
            |have| (have.width, have.height),
        );
        let shape = Shape {
            width: grown(width, need.width),
            height: grown(height, need.height),
            hdr: need.hdr,
        };
        if self.drag_shape == Some(shape) {
            return Ok(());
        }
        self.drop_drag();
        for _ in 0..DRAG_BUFFERS {
            let target = self.target(shape, true)?;
            // SAFETY: live device and resource.
            let texture = unsafe {
                self.composition
                    .CreateCompositionTexture(&target.resource)
                    .and_then(|texture| {
                        texture.SetAlphaMode(DXGI_ALPHA_MODE_IGNORE)?;
                        texture.SetColorSpace(shape.color_space())?;
                        Ok(texture)
                    })
            };
            match texture {
                Ok(texture) => self.drag.push(DragBuffer {
                    target,
                    texture,
                    free: None,
                }),
                Err(error) => {
                    self.free_target(target);
                    eros::bail!("create a composition texture: {error}");
                }
            }
        }
        self.drag_shape = Some(shape);
        Ok(())
    }

    /// A manager buffer the compositor is done with, if one turns up in time.
    fn free_rest(&self) -> Option<usize> {
        // Both sides are `REST_BUFFERS` long.
        let mut events = [HANDLE::default(); REST_BUFFERS];
        for (event, entry) in events.iter_mut().zip(&self.rest) {
            *event = entry.available;
        }
        // SAFETY: the events live as long as their buffers.
        let woke = unsafe { WaitForMultipleObjects(&events, false, BUFFER_WAIT_MS) };
        let index = woke.0.wrapping_sub(WAIT_OBJECT_0.0) as usize;
        (index < events.len()).then_some(index)
    }

    /// The composition texture replaced longest ago, once the compositor has
    /// taken the last commit.
    ///
    /// A texture's fence passes when DWM starts the frame that no longer shows
    /// it, while the GPU may still be reading it for the frame before. So the
    /// wait is for the texture replaced last, not for the one handed out: no two
    /// commits then share a DWM frame, and the oldest texture is at least one
    /// whole frame past its own fence.
    fn free_drag(&self) -> Option<usize> {
        let Some(shown) = self.shown else {
            return Some(0);
        };
        let count = self.drag.len();
        if let Some((fence, value)) = &self.drag[(shown + count - 1) % count].free
            && interop::wait_fence(fence, *value, BUFFER_WAIT_MS).is_err()
        {
            return None;
        }
        Some((shown + 1) % count)
    }

    /// The next buffer to draw `shape` into, which [`Self::show`] must follow,
    /// or `None` when the compositor has not given one back.
    fn acquire(
        &mut self,
        shape: Shape,
        dragging: bool,
        resizing: bool,
    ) -> eros::Result<Option<pl::pl_tex>> {
        // A drag stays on composition textures once it has resized.
        let slot = if dragging && (resizing || self.shown.is_some()) {
            self.ensure_drag(shape)?;
            self.free_drag().map(Slot::Drag)
        } else {
            self.ensure_rest(shape)?;
            self.free_rest().map(Slot::Rest)
        };
        let Some(slot) = slot else {
            // Outside a drag the display may just be asleep.
            self.stuck += u32::from(dragging);
            eros::ensure!(self.stuck < STUCK, "the compositor stopped taking frames");
            return Ok(None);
        };
        self.stuck = 0;
        let texture = self.texture(slot);
        self.acquired = Some(slot);
        // The whole buffer is drawn, so what it held does not matter.
        self.placebo
            .release(texture, pl::VkImageLayout::VK_IMAGE_LAYOUT_UNDEFINED);
        Ok(Some(texture))
    }

    fn texture(&self, slot: Slot) -> pl::pl_tex {
        match slot {
            Slot::Rest(index) => self.rest[index].target.texture,
            Slot::Drag(index) => self.drag[index].target.texture,
        }
    }

    /// Shows the frame drawn into the acquired buffer.
    fn show(&mut self, drag: &Drag, size: (u32, u32)) -> eros::Result<()> {
        let slot = self.acquired.take().context("no frame was acquired")?;
        self.value += 1;
        eros::ensure!(
            self.placebo
                .hold_external(self.texture(slot), self.semaphore, self.value),
            "libplacebo did not hand the frame over"
        );
        // SAFETY: a live queue and fence.
        unsafe { self.queue.Wait(&self.rendered, self.value) }.context("wait for the frame")?;
        match slot {
            Slot::Rest(index) => {
                self.present_rest(index, drag.active.get())?;
                if self.shown.is_some() {
                    self.show_surface()?;
                    self.drop_drag();
                }
            }
            Slot::Drag(index) => {
                self.commit_drag(index, drag, drag.awaited.get() == Some(size))?;
                self.drop_rest();
            }
        }
        Ok(())
    }

    fn present_rest(&self, index: usize, dragging: bool) -> eros::Result<()> {
        let entry = &self.rest[index];
        // Alpha keeps the surface off a display plane, though the frames are
        // opaque: a present can get stuck when a drag starts on one.
        let alpha = if dragging {
            DXGI_ALPHA_MODE_PREMULTIPLIED
        } else {
            DXGI_ALPHA_MODE_IGNORE
        };
        // SAFETY: live objects; the buffer is available, so its list has run.
        // The call takes the last list open, appends to it and closes it.
        unsafe {
            entry.allocator.Reset().context("reset the allocator")?;
            entry
                .list
                .Reset(&entry.allocator, None)
                .context("reset the command list")?;
            self.surface.SetAlphaMode(alpha).context("set the alpha")?;
            self.surface
                .SetBuffer(&entry.buffer)
                .context("set the buffer")?;
            let present: ExecuteAndPresent = method(&self.manager_present, 6);
            let lists = [entry.list.as_raw()];
            present(
                self.manager_present.as_raw(),
                self.queue.as_raw(),
                1,
                lists.as_ptr(),
            )
            .ok()
            .context("present")?;
        }
        Ok(())
    }

    fn set_synchronization(&self, object: HANDLE) -> windows::core::Result<()> {
        // SAFETY: slot 3 is `SetSynchronization`.
        unsafe {
            let set: SetSynchronization = method(&self.sync, 3);
            set(self.sync.as_raw(), object).ok()
        }
    }

    /// `answers` is whether this is the frame the window is waiting for.
    fn commit_drag(&mut self, index: usize, drag: &Drag, answers: bool) -> eros::Result<()> {
        // A commit does not wait for the drawing, so wait for it here.
        interop::wait_fence(&self.rendered, self.value, GPU_WAIT_MS)
            .context("wait for the drawing")?;
        // The object stays `drag`'s, which closes it once the step is over.
        let object = if answers {
            drag.object.get()
        } else {
            HANDLE::default()
        };
        if !object.is_invalid() {
            self.set_synchronization(object)
                .context("join the resize")?;
        }
        // SAFETY: live objects; slot 40 is `PresentCompositionTextures`.
        let committed = unsafe {
            self.visual
                .SetContent(&self.drag[index].texture)
                .and_then(|()| {
                    let present: PresentTextures = method(&self.present, 40);
                    let queues = [self.queue.as_raw()];
                    present(self.present.as_raw(), queues.as_ptr(), 1).ok()
                })
                .and_then(|()| self.composition.Commit())
        };
        if !object.is_invalid() {
            let _ = self.set_synchronization(HANDLE::default());
            drag.close_object();
        }
        committed.context("commit the frame")?;
        if let Some(old) = self.shown.replace(index).filter(|old| *old != index) {
            let mut value = 0;
            // SAFETY: a live texture and out-pointer.
            let fence = unsafe {
                self.drag[old]
                    .texture
                    .GetAvailableFence::<ID3D12Fence>(&mut value)
            }
            .context("follow the replaced frame")?;
            self.drag[old].free = Some((fence, value));
        }
        if answers {
            drag.drawn.set(true);
        }
        Ok(())
    }

    /// Back to the manager's surface, which has just been presented to. The
    /// commit can overtake that present, so let the compositor take it first.
    fn show_surface(&mut self) -> eros::Result<()> {
        // SAFETY: live objects.
        unsafe {
            DCompositionWaitForCompositorClock(None, BUFFER_WAIT_MS);
            DCompositionWaitForCompositorClock(None, BUFFER_WAIT_MS);
            self.visual
                .SetContent(&self.content)
                .context("show the surface")?;
            self.composition.Commit().context("commit the surface")?;
        }
        self.shown = None;
        Ok(())
    }
}

impl Drop for State {
    fn drop(&mut self) {
        // SAFETY: a live visual; an empty one lets the compositor release
        // whatever it shows.
        unsafe {
            let _ = self.visual.SetContent(None::<&IUnknown>);
            let _ = self.composition.Commit();
        }
        self.drop_rest();
        self.drop_drag();
        if self.drain() {
            // SAFETY: the GPU is idle, so nothing waits on the semaphore.
            unsafe {
                self.placebo
                    .device()
                    .destroy_semaphore(self.semaphore, None);
            }
        }
    }
}

/// `have`, or enough steps more to hold `need`.
const fn grown(have: u32, need: u32) -> u32 {
    if need <= have {
        have
    } else {
        need.next_multiple_of(GROWTH)
    }
}

/// The size of the monitor most of the window is on.
fn monitor_size(hwnd: HWND) -> (u32, u32) {
    let mut info = MONITORINFO {
        cbSize: size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    // SAFETY: a live window and a valid out-pointer with its size set.
    let known =
        unsafe { GetMonitorInfoW(MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST), &mut info) };
    if !known.as_bool() {
        return (1, 1);
    }
    let area = info.rcMonitor;
    (
        u32::try_from(area.right - area.left).unwrap_or(1).max(1),
        u32::try_from(area.bottom - area.top).unwrap_or(1).max(1),
    )
}

/// The composition swapchain on one window.
pub struct Composition {
    state: RefCell<State>,
    drag: Rc<Drag>,
    hwnd: HWND,
    surface: Arc<dyn Surface>,
    display: Rc<crate::settings::Display>,
    width: u32,
    height: u32,
    /// What the buffers are encoded for, and so what the interface is graded to.
    hdr: bool,
    failed: Cell<bool>,
}

impl Composition {
    /// # Errors
    ///
    /// This Windows build or driver cannot do it. The window is as it was.
    pub fn new(
        placebo: &Rc<Placebo>,
        surface: &Arc<dyn Surface>,
        gpu_surface: &Arc<dyn GpuSurface>,
        width: u32,
        height: u32,
        display: &Rc<crate::settings::Display>,
    ) -> eros::Result<Self> {
        known_build()?;
        let window = gpu_surface
            .window_handle()
            .map_err(|error| eros::error!("window handle: {error}"))?;
        let RawWindowHandle::Win32(window) = window.as_raw() else {
            eros::bail!("the window is not a Win32 one");
        };
        let hwnd = HWND(window.hwnd.get() as *mut c_void);
        let mut state = State::new(placebo, hwnd)?;
        let hdr = wants_hdr(display);
        // Made now, so that a driver that refuses them is found out here.
        state.ensure_rest(Shape { width, height, hdr })?;
        let drag = Drag::install(hwnd, surface)?;
        super::display::watch(hwnd.0 as usize, Arc::clone(surface));
        info!(target: "ui", "presenting through the composition swapchain");
        Ok(Self {
            state: RefCell::new(state),
            drag,
            hwnd,
            surface: Arc::clone(surface),
            display: Rc::clone(display),
            width,
            height,
            hdr,
            failed: Cell::new(false),
        })
    }

    /// Whether the chain has stopped working and must be replaced.
    pub const fn failed(&self) -> bool {
        self.failed.get()
    }

    fn fail(&self, error: &eros::ErrorUnion) {
        warn!(target: "ui", "composition swapchain: {error:?}");
        self.failed.set(true);
        self.surface.request_redraw();
    }

    pub const fn hdr(&self) -> bool {
        self.hdr
    }

    /// Follows the HDR setting and the display the window is on. The next frame
    /// finds its buffers are the wrong kind and replaces them.
    pub fn apply_display(&mut self) {
        let want = wants_hdr(&self.display);
        if want != self.hdr {
            self.hdr = want;
            info!(
                target: "ui",
                "display: presenting in {}",
                if want { "HDR" } else { "SDR" }
            );
        }
    }

    pub const fn configure(&mut self, ui: (u32, u32)) -> (u32, u32) {
        (self.width, self.height) = ui;
        ui
    }

    pub fn begin(&self) -> Option<Acquired> {
        if self.failed.get() {
            return None;
        }
        let shape = Shape {
            width: self.width.max(1),
            height: self.height.max(1),
            hdr: self.hdr,
        };
        if self.drag.awaited.get().is_none() {
            // DWM takes no commit of ours while it holds a step back.
            self.drag.complete(self.hwnd);
        }
        let acquired = self.state.borrow_mut().acquire(
            shape,
            self.drag.active.get(),
            self.drag.awaited.get().is_some(),
        );
        let texture = match acquired {
            Ok(Some(texture)) => texture,
            Ok(None) => {
                // The interface was drawn and still has to be shown.
                self.surface.request_redraw();
                return None;
            }
            Err(error) => {
                self.fail(&error);
                return None;
            }
        };
        let depth = if shape.hdr { 10 } else { 8 };
        let color_space = if shape.hdr {
            pl::pl_color_space {
                primaries: pl::pl_color_primaries::PL_COLOR_PRIM_BT_2020,
                transfer: pl::pl_color_transfer::PL_COLOR_TRC_PQ,
                hdr: pl::pl_hdr_metadata {
                    max_luma: super::display::max_nits(),
                    ..Default::default()
                },
            }
        } else {
            pl::pl_color_space {
                primaries: pl::pl_color_primaries::PL_COLOR_PRIM_BT_709,
                transfer: pl::pl_color_transfer::PL_COLOR_TRC_SRGB,
                ..Default::default()
            }
        };
        let source = pl::pl_swapchain_frame {
            fbo: texture,
            flipped: false,
            color_repr: pl::pl_color_repr {
                sys: pl::pl_color_system::PL_COLOR_SYSTEM_RGB,
                levels: pl::pl_color_levels::PL_COLOR_LEVELS_FULL,
                alpha: pl::pl_alpha_mode::PL_ALPHA_NONE,
                bits: pl::pl_bit_encoding {
                    sample_depth: depth,
                    color_depth: depth,
                    bit_shift: 0,
                },
                ..Default::default()
            },
            color_space,
        };
        let mut frame = pl::pl_frame::default();
        // SAFETY: `source` describes a live texture; the frame borrows only that.
        unsafe { pl::pl_frame_from_swapchain(&mut frame, &source) };
        // A drag's buffer is larger than the window, which clips it.
        frame.crop = pl::pl_rect2df {
            x0: 0.0,
            y0: 0.0,
            x1: shape.width as f32,
            y1: shape.height as f32,
        };
        Some(Acquired {
            frame,
            width: shape.width,
            height: shape.height,
        })
    }

    pub fn end(&self, width: u32, height: u32, scale: f64) -> bool {
        self.surface
            .pre_present_frame(Size::<i32, Device>::new(width as i32, height as i32), scale);
        let shown = self
            .state
            .borrow_mut()
            .show(&self.drag, (self.width, self.height));
        match shown {
            Ok(()) => true,
            Err(error) => {
                self.fail(&error);
                false
            }
        }
    }
}

impl Drop for Composition {
    fn drop(&mut self) {
        super::display::unwatch(self.hwnd.0 as usize);
        self.drag.remove(self.hwnd);
    }
}

#[cfg(test)]
mod tests {
    use super::GROWTH;
    use super::grown;

    #[test]
    fn drag_buffers_grow_in_steps_and_never_shrink() {
        assert_eq!(grown(2560, 900), 2560);
        assert_eq!(grown(2560, 2560), 2560);
        assert_eq!(grown(2560, 2561), 2560 + GROWTH);
        assert_eq!(grown(2560, 4096), super::CLEAN_WIDTH);
    }
}
