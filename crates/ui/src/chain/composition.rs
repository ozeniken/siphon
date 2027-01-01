//! The Windows chain: a composition swapchain, resizing in step with the window.
//!
//! libplacebo draws into shared D3D12 textures, the buffers of a presentation
//! manager (the composition swapchain API). At rest its frames can reach
//! independent flip. In a border drag each frame of a new size is tied to a
//! DirectComposition commit, and that commit to DWM's resize object. DWM applies
//! it in the same frame as the window's new size, so neither is ever seen
//! without the other.
//!
//! Presenting from a D3D12 queue, tying a present to a commit, and the resize
//! object itself go through interfaces Microsoft does not document. They were worked out on Windows 11
//! 24H2, so [`Composition::new`] refuses every build outside [`BUILDS`] and the
//! window falls back to the Vulkan chain (`wsi.rs`). `notes/windows-present.md`
//! has the measurements behind the choices here.

use std::cell::Cell;
use std::cell::RefCell;
use std::ffi::c_void;
use std::ops::RangeInclusive;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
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
use windows::Win32::Foundation::NTSTATUS;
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
use windows::Win32::Graphics::Direct3D12::D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET;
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
use windows::Win32::Graphics::DirectComposition::IDCompositionTarget;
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
use windows::Win32::UI::WindowsAndMessaging::NCCALCSIZE_PARAMS;
use windows::Win32::UI::WindowsAndMessaging::PostMessageW;
use windows::Win32::UI::WindowsAndMessaging::RegisterWindowMessageW;
use windows::Win32::UI::WindowsAndMessaging::SIZE_MINIMIZED;
use windows::Win32::UI::WindowsAndMessaging::SWP_FRAMECHANGED;
use windows::Win32::UI::WindowsAndMessaging::SWP_NOACTIVATE;
use windows::Win32::UI::WindowsAndMessaging::SWP_NOMOVE;
use windows::Win32::UI::WindowsAndMessaging::SWP_NOSIZE;
use windows::Win32::UI::WindowsAndMessaging::SWP_NOZORDER;
use windows::Win32::UI::WindowsAndMessaging::SetWindowPos;
use windows::Win32::UI::WindowsAndMessaging::WINDOW_EX_STYLE;
use windows::Win32::UI::WindowsAndMessaging::WM_ENTERSIZEMOVE;
use windows::Win32::UI::WindowsAndMessaging::WM_EXITSIZEMOVE;
use windows::Win32::UI::WindowsAndMessaging::WM_NCCALCSIZE;
use windows::Win32::UI::WindowsAndMessaging::WM_SIZE;
use windows::Win32::UI::WindowsAndMessaging::WM_SIZING;
use windows::Win32::UI::WindowsAndMessaging::WS_CHILD;
use windows::core::GUID;
use windows::core::HRESULT;
use windows::core::IUnknown;
use windows::core::Interface;
use windows::core::PCSTR;
use windows::core::s;
use windows::core::w;
use zgui::geom::Device;
use zgui::geom::Size;
use zgui::platform::GpuSurface;
use zgui::platform::Surface;

use super::Acquired;
use super::Wait;
use super::wants_hdr;
use crate::interop;
use crate::interop::Image;
use crate::interop::Shared;
use crate::placebo::Placebo;

/// The Windows builds whose private interfaces are the ones used here: 24H2,
/// where they were measured, and 25H2, which is the same system files behind an
/// enablement package.
const BUILDS: [RangeInclusive<u32>; 2] = [26100..=26100, 26200..=26200];

/// On screen, queued and being drawn.
const BUFFERS: usize = 3;
/// Past this width DWM falls behind a resize, for reasons unknown, so a drag's
/// buffers only get wider when the window itself is.
const CLEAN_WIDTH: u32 = 4096;
/// How a drag's buffers grow once the window outgrows them.
const GROWTH: u32 = 256;
/// How long to wait for the compositor to give a buffer back.
const BUFFER_WAIT_MS: u32 = 100;
/// No buffer coming back for this long, in a drag, means the presents are stuck,
/// which once froze the display until a restart. This is time and not a count of
/// attempts: the video thread makes one at every refresh, without waiting.
const STUCK: Duration = Duration::from_millis(500);
/// How long the GPU may take over a frame before the chain is given up on.
const GPU_WAIT_MS: u32 = 2000;
/// How long the window waits for a frame of its new size. The toolkit answers
/// one resize a refresh, so this has to cover a slow display and a slow frame.
const RESIZE_WAIT: Duration = Duration::from_millis(100);

/// The composition device's `SetSynchronization(HANDLE)`, slot 3.
const DEVICE_SYNC: GUID = GUID::from_u128(0xfb4ad130_2175_48d8_9cb5_ba840543452a);
/// Another face of it, [`CHANNEL_FACE`] bytes into the object.
const DEVICE_FACE: GUID = GUID::from_u128(0x07b0bfd7_bba5_4f37_8965_b9333275ca51);
const CHANNEL_FACE: usize = 16;
/// Where the device keeps its kernel channel, and that its handle.
const CHANNEL: usize = 200;
const CHANNEL_HANDLE: usize = 8;
/// The presentation manager's `SetSyncId`, slot 3, and
/// `ExecuteCommandListsAndPresent`, slot 6.
const MANAGER_PRESENT: GUID = GUID::from_u128(0xd6ae97ae_0d90_401a_af03_2ee8c6f858ee);

type SetSynchronization = unsafe extern "system" fn(*mut c_void, HANDLE) -> HRESULT;
type SetSyncId = unsafe extern "system" fn(*mut c_void, u64);
type Synchronize = unsafe extern "system" fn(u32, *mut u64) -> NTSTATUS;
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

/// The composition device's kernel channel, which names its next commit.
struct Channel {
    handle: u32,
    synchronize: Synchronize,
}

impl Channel {
    fn open(device: &IDCompositionDesktopDevice) -> eros::Result<Self> {
        let face = query(device, DEVICE_FACE).context("the composition channel")?;
        // SAFETY: the layout of the device on `BUILDS`, which was checked, and
        // the export's signature. The object outlives the reads.
        unsafe {
            let object = face.as_raw().cast::<u8>().sub(CHANNEL_FACE);
            let channel = object.add(CHANNEL).cast::<*const u8>().read();
            eros::ensure!(!channel.is_null(), "the composition device has no channel");
            let handle = channel.add(CHANNEL_HANDLE).cast::<u32>().read();
            let win32u = GetModuleHandleW(w!("win32u.dll")).context("find win32u")?;
            let synchronize = GetProcAddress(win32u, s!("NtDCompositionSynchronize"))
                .context("win32u cannot name a commit")?;
            Ok(Self {
                handle,
                synchronize: std::mem::transmute::<unsafe extern "system" fn() -> isize, Synchronize>(
                    synchronize,
                ),
            })
        }
    }

    /// An id for the next commit, and only that one. A present that carries it
    /// reaches the screen with the commit, and the commit waits for it. There
    /// has to be a commit before the next id is asked for.
    fn next_commit(&self) -> windows::core::Result<u64> {
        let mut id = 0;
        // SAFETY: the device's own channel and a live out-pointer.
        unsafe { (self.synchronize)(self.handle, &mut id) }.ok()?;
        Ok(id)
    }
}

/// The subclass slot this chain owns on the window.
const SUBCLASS_ID: usize = 0x5152;

/// What the window procedure and the chain tell each other. Everything but the
/// flags is for the window's thread alone. Video is presented from another one, and
/// never while `stepping`.
struct Drag {
    layout: Layout,
    /// Layout synchronization only starts for a window that has a child with it
    /// enabled as well. This one is never shown.
    child: HWND,
    surface: Arc<dyn Surface>,
    /// Between `WM_ENTERSIZEMOVE` and `WM_EXITSIZEMOVE`.
    active: AtomicBool,
    /// From the first border move of a drag to its end.
    sizing: AtomicBool,
    /// From a step's `WM_SIZE` until DWM is let go of it.
    stepping: AtomicBool,
    /// The size the window waits for a frame of.
    awaited: Cell<Option<(u32, u32)>>,
    /// The size of the last step.
    size: Cell<(u32, u32)>,
    /// The resize step's object, until a commit takes it.
    object: Cell<HANDLE>,
    /// Whether the log has it that a step had no object.
    warned: Cell<bool>,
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
            active: AtomicBool::new(false),
            sizing: AtomicBool::new(false),
            stepping: AtomicBool::new(false),
            awaited: Cell::new(None),
            size: Cell::new((0, 0)),
            object: Cell::new(HANDLE::default()),
            warned: Cell::new(false),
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
        self.stepping.store(false, Ordering::Relaxed);
    }

    /// One size step of a drag: returns once a frame of the new size has been
    /// committed with the step's object, and has DWM show both right after. `synced`
    /// says whether there should be one.
    fn resized(&self, hwnd: HWND, wparam: WPARAM, lparam: LPARAM, synced: bool) -> LRESULT {
        self.complete(hwnd);
        self.stepping.store(true, Ordering::Relaxed);
        self.close_object();
        let mut object = HANDLE::default();
        // SAFETY: our window, on its own thread.
        unsafe { (self.layout.object)(hwnd, &mut object) };
        if synced && object.is_invalid() && !self.warned.replace(true) {
            warn!(target: "ui", "Windows gives no synchronization object: resizes are out of sync");
        }
        self.object.set(object);
        self.awaited.set(Some(self.size.get()));
        self.drawn.set(false);
        // SAFETY: the rest of the subclass chain; it tells the toolkit the size.
        let result = unsafe { DefSubclassProc(hwnd, WM_SIZE, wparam, lparam) };
        let started = Instant::now();
        loop {
            paint(hwnd);
            if self.drawn.get() || started.elapsed() >= RESIZE_WAIT {
                break;
            }
            // The toolkit declines a second resize inside one refresh.
            // SAFETY: a plain wait.
            unsafe { DCompositionWaitForCompositorClock(None, 20) };
        }
        self.awaited.set(None);
        self.close_object();
        if object.is_invalid() {
            // DWM holds nothing back. A release that is still on its way would end
            // the next step before its frame is there.
            self.stepping.store(false, Ordering::Relaxed);
            return result;
        }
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

/// Has Windows ask again how much of the window is client area.
fn frame_changed(hwnd: HWND) {
    // SAFETY: our window, on its own thread.
    let changed = unsafe {
        SetWindowPos(
            hwnd,
            None,
            0,
            0,
            0,
            0,
            SWP_FRAMECHANGED | SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
        )
    };
    if let Err(error) = changed {
        warn!(target: "ui", "composition swapchain: {error}");
    }
}

/// Paints the window before returning.
fn paint(hwnd: HWND) {
    // SAFETY: our window, on its own thread.
    let _ = unsafe {
        RedrawWindow(
            Some(hwnd),
            None,
            None,
            RDW_INTERNALPAINT | RDW_UPDATENOW | RDW_NOCHILDREN,
        )
    };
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
            drag.active.store(true, Ordering::Relaxed);
            drag.size.set((0, 0));
        }
        WM_EXITSIZEMOVE => {
            drag.complete(hwnd);
            drag.active.store(false, Ordering::Relaxed);
            if drag.sizing.swap(false, Ordering::Relaxed) {
                frame_changed(hwnd);
            }
            // The frame that goes back to buffers of the window's size.
            drag.surface.request_redraw();
        }
        // Windows makes no synchronization object for a window that is all client
        // area, as one without a system frame is. So in a drag the client area goes
        // on for a pixel below the window, where nothing of it is seen.
        WM_NCCALCSIZE if wparam.0 != 0 && drag.sizing.load(Ordering::Relaxed) => {
            // SAFETY: with a nonzero `wparam` this is what `lparam` points to, and
            // the next procedures only change it.
            unsafe {
                let params = lparam.0 as *mut NCCALCSIZE_PARAMS;
                let window = (*params).rgrc[0];
                let result = DefSubclassProc(hwnd, message, wparam, lparam);
                if (*params).rgrc[0] == window {
                    (*params).rgrc[0].bottom += 1;
                }
                return result;
            }
        }
        // The window has not changed size yet, so nothing is held up while the
        // first frame moves to a drag's buffers and off its display plane.
        WM_SIZING
            if drag.active.load(Ordering::Relaxed)
                && !drag.sizing.swap(true, Ordering::Relaxed) =>
        {
            drag.surface.request_redraw();
            frame_changed(hwnd);
            paint(hwnd);
        }
        WM_SIZE if drag.active.load(Ordering::Relaxed) && wparam.0 != SIZE_MINIMIZED as usize => {
            let packed = lparam.0 as u32;
            let size = (packed & 0xffff, packed >> 16);
            drag.sizing.store(true, Ordering::Relaxed);
            // A repeated size gets no new frame from the toolkit to wait for.
            let last = drag.size.replace(size);
            if last != size {
                // The first is not a step of Windows', see `WM_NCCALCSIZE`.
                return drag.resized(hwnd, wparam, lparam, last != (0, 0));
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
struct Buffer {
    target: Target,
    presented: IPresentationBuffer,
    /// Signalled while the compositor does not hold the buffer.
    available: HANDLE,
    allocator: ID3D12CommandAllocator,
    /// Empty: presenting appends its own work to a list of ours.
    list: ID3D12GraphicsCommandList,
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
    /// Signalled by the queue once the presents before a frame have run, which
    /// libplacebo waits for before it draws; `ready_semaphore` is its Vulkan side.
    ready: ID3D12Fence,
    ready_semaphore: vk::Semaphore,
    /// The frame both fences are at.
    value: u64,
    idle: ID3D12Fence,
    idle_value: u64,

    composition: IDCompositionDesktopDevice,
    channel: Channel,
    sync: IUnknown,
    visual: IDCompositionVisual2,
    _target: IDCompositionTarget,
    manager: IPresentationManager,
    manager_present: IUnknown,
    surface: IPresentationSurface,
    _surface_handle: Shared,

    buffers: Vec<Buffer>,
    /// What `buffers` were made for.
    shape: Option<Shape>,
    /// Whether that was a drag, with room to grow in.
    roomy: bool,
    acquired: Option<usize>,
    /// Since when a drag has found no free buffer.
    starved: Option<Instant>,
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
            let ready: ID3D12Fence = device
                .CreateFence(0, D3D12_FENCE_FLAG_SHARED)
                .context("create the buffer fence")?;
            let idle: ID3D12Fence = device
                .CreateFence(0, D3D12_FENCE_FLAG_NONE)
                .context("create the idle fence")?;

            let composition: IDCompositionDesktopDevice =
                DCompositionCreateDevice3(None::<&IUnknown>).context("open DirectComposition")?;
            let sync = query(&composition, DEVICE_SYNC).context("resize synchronization")?;
            let channel = Channel::open(&composition)?;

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

            let target = composition
                .CreateTargetForHwnd(hwnd, false)
                .context("create the composition target")?;
            let visual = composition.CreateVisual().context("create the visual")?;
            target.SetRoot(&visual).context("set the visual")?;
            // Read and write access.
            let handle =
                DCompositionCreateSurfaceHandle(3, None).context("create the surface handle")?;
            let surface_handle = Shared::own(handle);
            let surface = manager
                .CreatePresentationSurface(handle)
                .context("create the presentation surface")?;
            let content = composition
                .CreateSurfaceFromHandle(handle)
                .context("show the presentation surface")?;
            visual.SetContent(&content).context("set the content")?;
            // To find out here, not in a drag, if commits cannot be named.
            channel.next_commit().context("name a commit")?;
            composition.Commit().context("commit the visual")?;

            // Last, so that nothing above can leak it.
            let (rendered_handle, ready_handle) = (
                Shared::new(&device, &rendered)?,
                Shared::new(&device, &ready)?,
            );
            let semaphore = interop::import_fence(placebo, &rendered_handle)?;
            let ready_semaphore = match interop::import_fence(placebo, &ready_handle) {
                Ok(ready_semaphore) => ready_semaphore,
                Err(error) => {
                    placebo.device().destroy_semaphore(semaphore, None);
                    return Err(error);
                }
            };
            Ok(Self {
                placebo: Rc::clone(placebo),
                hwnd,
                device,
                queue,
                rendered,
                semaphore,
                ready,
                ready_semaphore,
                value: 0,
                idle,
                idle_value: 0,
                composition,
                channel,
                sync,
                visual,
                _target: target,
                manager,
                manager_present,
                surface,
                _surface_handle: surface_handle,
                buffers: Vec::new(),
                shape: None,
                roomy: false,
                acquired: None,
                starved: None,
            })
        }
    }

    fn target(&self, shape: Shape) -> eros::Result<Target> {
        let (format, vk_format) = shape.format();
        let size = (shape.width, shape.height);
        // `ALLOW_DISPLAY` is what lets a buffer reach a display plane.
        let resource = interop::shared_texture(
            &self.device,
            format,
            size,
            D3D12_HEAP_FLAG_ALLOW_DISPLAY,
            D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET,
        )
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
        // libplacebo waits for the presents before its last frame. One that is
        // stuck would hold up everything on the Vulkan device for good.
        if let Err(error) = interop::wait_fence(&self.ready, self.value, GPU_WAIT_MS) {
            warn!(target: "ui", "composition swapchain: {error}");
            // SAFETY: a live fence.
            let _ = unsafe { self.ready.Signal(self.value) };
        }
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

    /// Lets go of the buffers. The system keeps one that is still on screen until
    /// something replaces it.
    fn drop_buffers(&mut self) {
        self.shape = None;
        if self.buffers.is_empty() {
            return;
        }
        let idle = self.drain();
        for entry in std::mem::take(&mut self.buffers) {
            if !idle {
                std::mem::forget(entry);
                continue;
            }
            // SAFETY: our handle to the buffer's event, not used again.
            let _ = unsafe { CloseHandle(entry.available) };
            self.free_target(entry.target);
        }
    }

    /// Makes buffers for `need`: exactly its size, or while `sizing` the
    /// monitor's, so that a drag need not make new ones at every step. The
    /// window clips what it does not cover.
    fn ensure(&mut self, need: Shape, sizing: bool) -> eros::Result<()> {
        let shape = if sizing {
            let have = self
                .shape
                .filter(|have| self.roomy && have.hdr == need.hdr)
                .map(|have| (have.width, have.height));
            let (width, height) = have.unwrap_or_else(|| {
                let (width, height) = monitor_size(self.hwnd);
                (width.min(CLEAN_WIDTH), height)
            });
            Shape {
                width: grown(width, need.width),
                height: grown(height, need.height),
                hdr: need.hdr,
            }
        } else {
            need
        };
        self.roomy = sizing;
        if self.shape == Some(shape) {
            return Ok(());
        }
        self.drop_buffers();
        for _ in 0..BUFFERS {
            let target = self.target(shape)?;
            match self.register(&target.resource) {
                Ok((presented, available, allocator, list)) => self.buffers.push(Buffer {
                    target,
                    presented,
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
        self.shape = Some(shape);
        Ok(())
    }

    fn register(
        &self,
        resource: &ID3D12Resource,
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
                .AddBufferFromResource(resource)
                .context("register a window buffer")?;
            let available = buffer
                .GetAvailableEvent()
                .context("follow a window buffer")?;
            Ok((buffer, available, allocator, list))
        }
    }

    /// A buffer the compositor is done with, if one turns up in time.
    fn free(&self, wait: Wait) -> Option<usize> {
        // Both sides are `BUFFERS` long.
        let mut events = [HANDLE::default(); BUFFERS];
        for (event, entry) in events.iter_mut().zip(&self.buffers) {
            *event = entry.available;
        }
        let patience = match wait {
            Wait::Compositor => BUFFER_WAIT_MS,
            Wait::No => 0,
        };
        // SAFETY: the events live as long as their buffers.
        let woke = unsafe { WaitForMultipleObjects(&events, false, patience) };
        let index = woke.0.wrapping_sub(WAIT_OBJECT_0.0) as usize;
        (index < events.len()).then_some(index)
    }

    /// The next buffer to draw `shape` into, which [`Self::show`] must follow,
    /// or `None` when the compositor has not given one back.
    fn acquire(
        &mut self,
        shape: Shape,
        dragging: bool,
        sizing: bool,
        wait: Wait,
    ) -> eros::Result<Option<pl::pl_tex>> {
        self.ensure(shape, sizing)?;
        let Some(index) = self.free(wait) else {
            // Outside a drag the display may just be asleep.
            self.starved = dragging.then(|| self.starved.unwrap_or_else(Instant::now));
            eros::ensure!(
                self.starved.is_none_or(|since| since.elapsed() < STUCK),
                "the compositor stopped taking frames"
            );
            return Ok(None);
        };
        self.starved = None;
        self.value += 1;
        // The event says the compositor let go of the buffer. What the queue still
        // has to do for earlier presents has to come before the drawing as well.
        // SAFETY: a live queue and fence.
        unsafe { self.queue.Signal(&self.ready, self.value) }
            .context("order the drawing after the presents")?;
        let texture = self.buffers[index].target.texture;
        self.acquired = Some(index);
        // The whole buffer is drawn, so what it held does not matter.
        self.placebo
            .release_discarded(texture, self.ready_semaphore, self.value);
        Ok(Some(texture))
    }

    /// Shows the frame drawn into the acquired buffer.
    fn show(&mut self, drag: &Drag, size: (u32, u32), wait: Wait) -> eros::Result<()> {
        let index = self.acquired.take().context("no frame was acquired")?;
        eros::ensure!(
            self.placebo.hold_external(
                self.buffers[index].target.texture,
                self.semaphore,
                self.value
            ),
            "libplacebo did not hand the frame over"
        );
        // SAFETY: a live queue and fence.
        unsafe { self.queue.Wait(&self.rendered, self.value) }.context("wait for the frame")?;
        if wait == Wait::No {
            return self.present(index, drag.active.load(Ordering::Relaxed), 0);
        }
        // The frame the window is waiting for, or any other.
        let answers = drag.awaited.get() == Some(size);
        let object = drag.object.get();
        if answers && !object.is_invalid() {
            self.present_with(index, object)?;
            drag.close_object();
        } else {
            self.present(index, drag.active.load(Ordering::Relaxed), 0)?;
        }
        if answers {
            drag.drawn.set(true);
        }
        Ok(())
    }

    /// Presents a buffer so that it appears in the same DWM frame as the resize
    /// step `object` belongs to.
    fn present_with(&self, index: usize, object: HANDLE) -> eros::Result<()> {
        // The window waits for this frame anyway, and DWM then never has to
        // hold its own work back for a slow one.
        interop::wait_fence(&self.rendered, self.value, GPU_WAIT_MS)
            .context("wait for the drawing")?;
        self.set_synchronization(object)
            .context("join the resize")?;
        let show = || -> eros::Result<()> {
            let id = self.channel.next_commit().context("name the commit")?;
            self.present(index, true, id)?;
            // SAFETY: a live device.
            unsafe { self.composition.Commit() }.context("commit the frame")?;
            Ok(())
        };
        let shown = show();
        let _ = self.set_synchronization(HANDLE::default());
        shown
    }

    /// `commit` is the id of the commit this present belongs to, or zero.
    fn present(&self, index: usize, dragging: bool, commit: u64) -> eros::Result<()> {
        let entry = &self.buffers[index];
        // Alpha keeps the surface off a display plane, though the frames are
        // opaque. A present can get stuck when a drag starts on one, and one that
        // carries a commit's id is never let go of there.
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
                .SetBuffer(&entry.presented)
                .context("set the buffer")?;
            let manager = self.manager_present.as_raw();
            let set_id: SetSyncId = method(&self.manager_present, 3);
            let present: ExecuteAndPresent = method(&self.manager_present, 6);
            let lists = [entry.list.as_raw()];
            set_id(manager, commit);
            let presented = present(manager, self.queue.as_raw(), 1, lists.as_ptr());
            // It stays set, and is no good for the next present.
            set_id(manager, 0);
            presented.ok().context("present")?;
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
}

impl Drop for State {
    fn drop(&mut self) {
        // SAFETY: a live visual; an empty one lets the compositor release
        // whatever it shows.
        unsafe {
            let _ = self.visual.SetContent(None::<&IUnknown>);
            let _ = self.composition.Commit();
        }
        self.drop_buffers();
        if self.drain() {
            let device = self.placebo.device();
            // SAFETY: the GPU is idle, so nothing waits on the semaphores.
            unsafe {
                device.destroy_semaphore(self.semaphore, None);
                device.destroy_semaphore(self.ready_semaphore, None);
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
        state.ensure(Shape { width, height, hdr }, false)?;
        let drag = Drag::install(hwnd, surface)?;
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
        // New buffers would hold up a resize, so that waits for its end.
        if self.drag.sizing.load(Ordering::Relaxed) {
            return;
        }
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

    /// Whether a step of a resize is not on screen yet.
    pub fn is_stepping(&self) -> bool {
        self.drag.stepping.load(Ordering::Relaxed)
    }

    /// Whether a border is being dragged.
    pub fn is_resizing(&self) -> bool {
        self.drag.sizing.load(Ordering::Relaxed)
    }

    pub fn begin(&self, wait: Wait) -> Option<Acquired> {
        if self.failed.get() {
            return None;
        }
        let shape = Shape {
            width: self.width.max(1),
            height: self.height.max(1),
            hdr: self.hdr,
        };
        if wait == Wait::Compositor && self.drag.awaited.get().is_none() {
            // DWM takes no commit of ours while it holds a step back.
            self.drag.complete(self.hwnd);
        }
        let acquired = self.state.borrow_mut().acquire(
            shape,
            self.drag.active.load(Ordering::Relaxed),
            self.drag.sizing.load(Ordering::Relaxed),
            wait,
        );
        let texture = match acquired {
            Ok(Some(texture)) => texture,
            Ok(None) => {
                // The interface was drawn and still has to be shown. A picture is
                // tried again at the next refresh.
                if wait == Wait::Compositor {
                    self.surface.request_redraw();
                }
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

    pub fn end(&self, width: u32, height: u32, scale: f64, wait: Wait) -> bool {
        // What ZGUI is told of a frame it did not draw would count as its own.
        if wait == Wait::Compositor {
            self.surface
                .pre_present_frame(Size::<i32, Device>::new(width as i32, height as i32), scale);
        }
        let shown = self
            .state
            .borrow_mut()
            .show(&self.drag, (self.width, self.height), wait);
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
        self.drag.remove(self.hwnd);
    }
}

#[cfg(test)]
mod tests {
    use windows::Win32::Foundation::COLORREF;
    use windows::Win32::Graphics::Direct3D12::D3D12_DESCRIPTOR_HEAP_DESC;
    use windows::Win32::Graphics::Direct3D12::D3D12_DESCRIPTOR_HEAP_TYPE_RTV;
    use windows::Win32::Graphics::Direct3D12::ID3D12CommandList;
    use windows::Win32::Graphics::Direct3D12::ID3D12DescriptorHeap;
    use windows::Win32::Graphics::Gdi::CreateCompatibleBitmap;
    use windows::Win32::Graphics::Gdi::CreateCompatibleDC;
    use windows::Win32::Graphics::Gdi::DeleteDC;
    use windows::Win32::Graphics::Gdi::DeleteObject;
    use windows::Win32::Graphics::Gdi::GetDC;
    use windows::Win32::Graphics::Gdi::GetPixel;
    use windows::Win32::Graphics::Gdi::HDC;
    use windows::Win32::Graphics::Gdi::ReleaseDC;
    use windows::Win32::Graphics::Gdi::SelectObject;
    use windows::Win32::UI::WindowsAndMessaging::WS_POPUP;
    use windows::Win32::UI::WindowsAndMessaging::WS_VISIBLE;

    use super::*;

    const SHAPE: Shape = Shape {
        width: 200,
        height: 100,
        hdr: false,
    };

    #[link(name = "user32")]
    unsafe extern "system" {
        fn PrintWindow(window: HWND, to: HDC, flags: u32) -> i32;
    }
    /// Has `PrintWindow` ask DWM, which also knows what was composed.
    const PW_RENDERFULLCONTENT: u32 = 2;

    #[test]
    fn drag_buffers_grow_in_steps_and_never_shrink() {
        assert_eq!(grown(2560, 900), 2560);
        assert_eq!(grown(2560, 2560), 2560);
        assert_eq!(grown(2560, 2561), 2560 + GROWTH);
        assert_eq!(grown(2560, 4096), CLEAN_WIDTH);
    }

    /// The edition is not the build: a server's `dcomp.dll` of the same number
    /// does not have the private interfaces.
    fn is_server() -> bool {
        winreg::RegKey::predef(winreg::enums::HKEY_LOCAL_MACHINE)
            .open_subkey(r"SOFTWARE\Microsoft\Windows NT\CurrentVersion")
            .and_then(|key| key.get_value::<String, _>("InstallationType"))
            .is_ok_and(|kind| kind == "Server")
    }

    /// Adds a buffer of one color. Nothing of it goes through Vulkan, because the
    /// software driver in CI cannot import a window's buffer.
    fn add_buffer(state: &mut State, color: [f32; 4]) {
        let (format, _) = SHAPE.format();
        let resource = interop::shared_texture(
            &state.device,
            format,
            (SHAPE.width, SHAPE.height),
            D3D12_HEAP_FLAG_ALLOW_DISPLAY,
            D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET,
        )
        .expect("create a window buffer");
        let (presented, available, allocator, list) =
            state.register(&resource).expect("register the buffer");
        // SAFETY: recording on live objects, which outlive the wait below. The
        // texture goes from COMMON to a render target and back by itself.
        unsafe {
            let heap: ID3D12DescriptorHeap = state
                .device
                .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                    Type: D3D12_DESCRIPTOR_HEAP_TYPE_RTV,
                    NumDescriptors: 1,
                    ..Default::default()
                })
                .expect("create a descriptor heap");
            let view = heap.GetCPUDescriptorHandleForHeapStart();
            state.device.CreateRenderTargetView(&resource, None, view);
            list.Reset(&allocator, None).expect("reset the list");
            list.ClearRenderTargetView(view, &color, None);
            list.Close().expect("close the list");
            let run: ID3D12CommandList = list.cast().expect("a command list");
            state.queue.ExecuteCommandLists(&[Some(run)]);
            state.idle_value += 1;
            state
                .queue
                .Signal(&state.idle, state.idle_value)
                .expect("signal");
            interop::wait_fence(&state.idle, state.idle_value, GPU_WAIT_MS).expect("clear");
        }
        state.buffers.push(Buffer {
            target: Target {
                texture: std::ptr::null(),
                image: Image::none(),
                resource,
            },
            presented,
            available,
            allocator,
            list,
        });
    }

    /// The color in the middle of the window, as DWM composes it.
    fn shown(hwnd: HWND) -> COLORREF {
        // SAFETY: each object is released after its last use.
        unsafe {
            let screen = GetDC(None);
            let memory = CreateCompatibleDC(Some(screen));
            let bitmap = CreateCompatibleBitmap(screen, SHAPE.width as i32, SHAPE.height as i32);
            let old = SelectObject(memory, bitmap.into());
            let _ = PrintWindow(hwnd, memory, PW_RENDERFULLCONTENT);
            let color = GetPixel(memory, SHAPE.width as i32 / 2, SHAPE.height as i32 / 2);
            SelectObject(memory, old);
            let _ = DeleteObject(bitmap.into());
            let _ = DeleteDC(memory);
            ReleaseDC(None, screen);
            color
        }
    }

    fn wait_for(hwnd: HWND, color: u32) {
        let started = Instant::now();
        while shown(hwnd).0 != color {
            assert!(
                started.elapsed() < Duration::from_secs(5),
                "the window shows {:06x}, not {color:06x}",
                shown(hwnd).0
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Opens the private interfaces on this Windows and presents through them,
    /// once as a step of a resize is presented and once as at rest.
    #[test]
    fn presented_frames_reach_the_window() {
        if known_build().is_err() || is_server() {
            eprintln!("skipped: not a Windows the private interfaces are known on");
            return;
        }
        let Ok((gpu, _)) = crate::gpu::create() else {
            eprintln!("skipped: no Vulkan device");
            return;
        };
        let placebo = Rc::new(Placebo::import(&gpu).expect("import into libplacebo"));
        // SAFETY: a plain window of this thread.
        let hwnd = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("STATIC"),
                w!("Siphon test"),
                WS_POPUP | WS_VISIBLE,
                0,
                0,
                SHAPE.width as i32,
                SHAPE.height as i32,
                None,
                None,
                None,
                None,
            )
        }
        .expect("create a window");
        Layout::load().expect("resize synchronization");

        let mut state = State::new(&placebo, hwnd).expect("open the composition swapchain");
        add_buffer(&mut state, [1.0, 0.0, 0.0, 1.0]);
        add_buffer(&mut state, [0.0, 1.0, 0.0, 1.0]);
        // SAFETY: a live surface.
        unsafe {
            state
                .surface
                .SetSourceRect(&RECT {
                    left: 0,
                    top: 0,
                    right: SHAPE.width as i32,
                    bottom: SHAPE.height as i32,
                })
                .expect("set the surface size");
            state
                .surface
                .SetColorSpace(SHAPE.color_space())
                .expect("set the color space");
        }
        state
            .present_with(0, HANDLE::default())
            .expect("present with a commit");
        wait_for(hwnd, 0x0000_00ff);
        state.present(1, false, 0).expect("present");
        wait_for(hwnd, 0x0000_ff00);
        drop(state);
        // SAFETY: created above, on this thread.
        let _ = unsafe { DestroyWindow(hwnd) };
    }
}
