//! System tray icon with an Open/Quit menu; left-click shows the window
//! without opening the menu.
//!
//! A raw `Shell_NotifyIconW` icon on a hidden window, owned by a
//! thread of its own: the window is created there and its messages are
//! pumped there, so the modal menu `TrackPopupMenuEx` runs can block
//! nothing but that thread — never the rendering one. A click's action is
//! posted to the UI thread (`zgui::reactive::Ui`) and carried out there,
//! where the window handles live; the wake that post raises flushes even a
//! tray-hidden window, so showing it from the tray does not wait for a
//! frame the hidden window will never be handed.
//! Notifications stay on WinRT toasts, never on the legacy `NIF_INFO`
//! balloon this same struct could show.
//! The `Tray` value must stay alive for the icon to remain: dropping it
//! closes the tray window on its thread and joins that thread, and `Tray`
//! always owns one — absence of a tray is
//! `Option<Tray>::None` at the call site, never a flag inside `Tray`.

use std::cell::Cell;
use std::cell::RefCell;
use std::rc::Rc;
use std::sync::OnceLock;
use std::sync::atomic::AtomicIsize;
use std::sync::atomic::Ordering;

use windows_sys::Win32::Foundation::GetLastError;
use windows_sys::Win32::Foundation::HWND;
use windows_sys::Win32::Foundation::LPARAM;
use windows_sys::Win32::Foundation::LRESULT;
use windows_sys::Win32::Foundation::POINT;
use windows_sys::Win32::Foundation::WPARAM;
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Threading::GetCurrentThreadId;
use windows_sys::Win32::UI::Shell::DefSubclassProc;
use windows_sys::Win32::UI::Shell::NIF_ICON;
use windows_sys::Win32::UI::Shell::NIF_MESSAGE;
use windows_sys::Win32::UI::Shell::NIF_SHOWTIP;
use windows_sys::Win32::UI::Shell::NIF_TIP;
use windows_sys::Win32::UI::Shell::NIM_ADD;
use windows_sys::Win32::UI::Shell::NIM_DELETE;
use windows_sys::Win32::UI::Shell::NIM_MODIFY;
use windows_sys::Win32::UI::Shell::NIM_SETVERSION;
use windows_sys::Win32::UI::Shell::NIN_SELECT;
use windows_sys::Win32::UI::Shell::NOTIFYICON_VERSION_4;
use windows_sys::Win32::UI::Shell::NOTIFYICONDATAW;
use windows_sys::Win32::UI::Shell::SetWindowSubclass;
use windows_sys::Win32::UI::Shell::Shell_NotifyIconW;
use windows_sys::Win32::UI::WindowsAndMessaging::AppendMenuW;
use windows_sys::Win32::UI::WindowsAndMessaging::CreateIconFromResourceEx;
use windows_sys::Win32::UI::WindowsAndMessaging::CreatePopupMenu;
use windows_sys::Win32::UI::WindowsAndMessaging::CreateWindowExW;
use windows_sys::Win32::UI::WindowsAndMessaging::DefWindowProcW;
use windows_sys::Win32::UI::WindowsAndMessaging::DestroyIcon;
use windows_sys::Win32::UI::WindowsAndMessaging::DestroyMenu;
use windows_sys::Win32::UI::WindowsAndMessaging::DestroyWindow;
use windows_sys::Win32::UI::WindowsAndMessaging::DispatchMessageW;
use windows_sys::Win32::UI::WindowsAndMessaging::EnumThreadWindows;
use windows_sys::Win32::UI::WindowsAndMessaging::GetClassNameW;
use windows_sys::Win32::UI::WindowsAndMessaging::GetCursorPos;
use windows_sys::Win32::UI::WindowsAndMessaging::GetMessageW;
use windows_sys::Win32::UI::WindowsAndMessaging::GetSystemMetrics;
use windows_sys::Win32::UI::WindowsAndMessaging::HICON;
use windows_sys::Win32::UI::WindowsAndMessaging::HMENU;
use windows_sys::Win32::UI::WindowsAndMessaging::ICON_BIG;
use windows_sys::Win32::UI::WindowsAndMessaging::ICON_SMALL;
use windows_sys::Win32::UI::WindowsAndMessaging::IsIconic;
use windows_sys::Win32::UI::WindowsAndMessaging::KillTimer;
use windows_sys::Win32::UI::WindowsAndMessaging::LR_DEFAULTCOLOR;
use windows_sys::Win32::UI::WindowsAndMessaging::MF_STRING;
use windows_sys::Win32::UI::WindowsAndMessaging::MSG;
use windows_sys::Win32::UI::WindowsAndMessaging::PostMessageW;
use windows_sys::Win32::UI::WindowsAndMessaging::PostQuitMessage;
use windows_sys::Win32::UI::WindowsAndMessaging::RegisterClassW;
use windows_sys::Win32::UI::WindowsAndMessaging::RegisterWindowMessageW;
use windows_sys::Win32::UI::WindowsAndMessaging::SM_CXICON;
use windows_sys::Win32::UI::WindowsAndMessaging::SM_CXSMICON;
use windows_sys::Win32::UI::WindowsAndMessaging::SM_CYICON;
use windows_sys::Win32::UI::WindowsAndMessaging::SM_CYSMICON;
use windows_sys::Win32::UI::WindowsAndMessaging::SW_RESTORE;
use windows_sys::Win32::UI::WindowsAndMessaging::SendMessageW;
use windows_sys::Win32::UI::WindowsAndMessaging::SetForegroundWindow;
use windows_sys::Win32::UI::WindowsAndMessaging::SetTimer;
use windows_sys::Win32::UI::WindowsAndMessaging::ShowWindow;
use windows_sys::Win32::UI::WindowsAndMessaging::TPM_BOTTOMALIGN;
use windows_sys::Win32::UI::WindowsAndMessaging::TPM_LEFTALIGN;
use windows_sys::Win32::UI::WindowsAndMessaging::TPM_RETURNCMD;
use windows_sys::Win32::UI::WindowsAndMessaging::TrackPopupMenuEx;
use windows_sys::Win32::UI::WindowsAndMessaging::TranslateMessage;
use windows_sys::Win32::UI::WindowsAndMessaging::WM_APP;
use windows_sys::Win32::UI::WindowsAndMessaging::WM_CLOSE;
use windows_sys::Win32::UI::WindowsAndMessaging::WM_CONTEXTMENU;
use windows_sys::Win32::UI::WindowsAndMessaging::WM_DESTROY;
use windows_sys::Win32::UI::WindowsAndMessaging::WM_ENDSESSION;
use windows_sys::Win32::UI::WindowsAndMessaging::WM_SETICON;
use windows_sys::Win32::UI::WindowsAndMessaging::WM_TIMER;
use windows_sys::Win32::UI::WindowsAndMessaging::WNDCLASSW;
use windows_sys::Win32::UI::WindowsAndMessaging::WS_EX_TOOLWINDOW;
use windows_sys::Win32::UI::WindowsAndMessaging::WS_POPUP;
use windows_sys::core::BOOL;

use crate::notify::shell_open;
use crate::notify::wide;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum TrayAction {
    Show,
    /// A click on a notification: shows the window, with this channel's stream.
    Watch(u64),
    /// The same for a chat message, with this channel's chat.
    Chat(u64),
    /// Not a click: time to look what a window in the tray still needs.
    Look,
    Restart,
    Quit,
}

/// Bundled `.ico`; the directory inside it names every image and its size.
static ICON_ICO: &[u8] = include_bytes!("../icons/icon.ico");

/// Header of an `.ico`: reserved, type, image count.
const ICONDIR_SIZE: usize = 6;
/// One `.ico` directory entry. It is two bytes longer than the entry of a
/// *resource group* directory, which names images by resource id instead.
const ICONDIRENTRY_SIZE: usize = 16;
/// The size the notification area asks for on a normal display; the shell
/// scales it down for the tray.
const TRAY_ICON: i32 = 32;

const TRAY_ID: u32 = 1;
/// Callback message the shell posts to the tray window on tray input.
const WM_TRAY: u32 = WM_APP + 1;
/// Posted by dropping [`Tray`]: takes the icon and the window down. `WM_CLOSE`
/// is not used for it, because other programs send that one too.
const WM_TEARDOWN: u32 = WM_APP + 2;
/// Keyboard activation of the icon; `windows-sys` omits this `shellapi.h`
/// `NIN_*` value (`WM_USER + 1`), so it is spelled out here.
const NIN_KEYSELECT: u32 = 1025;
/// The timer that tries again to add an icon the taskbar did not take, and its
/// period in milliseconds.
const RETRY_TIMER: usize = 1;
const RETRY_PERIOD: u32 = 2_000;
const MENU_OPEN: i32 = 1001;
const MENU_RESTART: i32 = 1002;
const MENU_LICENSES: i32 = 1003;
const MENU_QUIT: i32 = 1004;

/// The file `nix/notices.nix` generates and the installer stages beside the
/// executables. Nothing is embedded: a dev build has no such file, and only a
/// payload that ships copies has to carry the notices.
const NOTICES: &str = "THIRD-PARTY-NOTICES.txt";

const TOOLTIP: &str = siphon_shared::riffle::APP_NAME;

/// Owns the tray thread. Held alive for the app lifetime; dropping asks
/// the thread to close its window and joins it.
pub struct Tray {
    hwnd: HWND,
    thread: Option<std::thread::JoinHandle<()>>,
}

/// Starts the tray thread and waits until its window exists, so a failure is
/// reported at startup.
pub fn build() -> eros::Result<Tray> {
    let (ready_tx, ready_rx) = kanal::bounded::<Result<isize, String>>(1);
    let thread = std::thread::Builder::new()
        .name("tray".to_owned())
        .spawn(move || run(&ready_tx))
        .map_err(|error| eros::error!("could not start the tray thread: {error}"))?;
    match ready_rx.recv() {
        Ok(Ok(hwnd)) => Ok(Tray {
            hwnd: hwnd as HWND,
            thread: Some(thread),
        }),
        Ok(Err(message)) => {
            let _ = thread.join();
            eros::bail!("{message}")
        }
        Err(error) => {
            let _ = thread.join();
            eros::bail!("tray thread ended before it was ready: {error}")
        }
    }
}

impl Drop for Tray {
    fn drop(&mut self) {
        // SAFETY: the posted message carries no pointers; the tray
        // thread owns the window and tears it (and the icon) down on
        // `WM_TEARDOWN`, in its own procedure. A window already gone
        // makes the post simply fail.
        unsafe { PostMessageW(self.hwnd, WM_TEARDOWN, 0, 0) };
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// The tray thread: window, icon and pump live here for its whole life,
/// so nothing the shell does on this thread — above all the modal menu —
/// can stall the rendering one.
fn run(ready: &kanal::Sender<Result<isize, String>>) {
    let hwnd = match create_window() {
        Ok(hwnd) => hwnd,
        Err(error) => {
            let _ = ready.send(Err(error.to_string()));
            return;
        }
    };
    let icon = match load_icon() {
        Ok(icon) => icon,
        Err(error) => {
            // SAFETY: window created above, on this thread, and not yet
            // pumped; destroying it here is its owner's call.
            unsafe { DestroyWindow(hwnd) };
            let _ = ready.send(Err(error.to_string()));
            return;
        }
    };
    ICON.set(icon);
    place_icon(hwnd);
    // Posted to from another thread by `show`, which may not touch a window.
    TRAY_HWND.store(hwnd as isize, Ordering::Release);
    if ready.send(Ok(hwnd as isize)).is_err() {
        // The caller is gone; tear down here rather than pump for nobody.
        remove_icon(hwnd);
        // SAFETY: our window, destroyed by its owning thread. Its
        // procedure posts the quit this thread never pumps; harmless.
        unsafe { DestroyWindow(hwnd) };
        TRAY_HWND.store(0, Ordering::Release);
        return;
    }
    pump();
    TRAY_HWND.store(0, Ordering::Release);
}

/// Removes the icon from the tray and destroys its handle. Runs on the
/// tray thread, which owns both.
fn remove_icon(hwnd: HWND) {
    let nid: NOTIFYICONDATAW = NOTIFYICONDATAW {
        cbSize: size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: TRAY_ID,
        ..Default::default()
    };
    // SAFETY: populated with the id from `add_icon`; the shell stops
    // tracking the icon.
    unsafe { Shell_NotifyIconW(NIM_DELETE, &nid) };
    // SAFETY: created by `load_icon` on this thread, and `ICON` was its owner.
    unsafe { DestroyIcon(ICON.replace(core::ptr::null_mut())) };
}

/// The tray thread's message loop, until `WM_QUIT`.
fn pump() {
    // SAFETY: a zeroed `MSG` is the documented starting value;
    // `GetMessageW` fills it for the call.
    let mut msg: MSG = unsafe { std::mem::zeroed() };
    loop {
        // SAFETY: `msg` points at storage the call owns for its duration;
        // 0 (`WM_QUIT`) and -1 (error) both end the pump.
        let got = unsafe { GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) };
        if got <= 0 {
            break;
        }
        // SAFETY: `msg` was just filled by `GetMessageW` from this
        // thread's queue.
        unsafe { TranslateMessage(&msg) };
        // SAFETY: dispatching a message this thread retrieved. Our
        // window's procedure handles tray input; the rest is default.
        unsafe { DispatchMessageW(&msg) };
    }
}

/// What a tray click does.
type Handler = Rc<dyn Fn(TrayAction)>;

thread_local! {
    /// What a tray click does, installed and read on the UI thread alone:
    /// the closure holds that thread's window handles, which are bound to
    /// it. The tray thread reaches it only through a closure posted to
    /// that thread, never by calling it.
    static HANDLER: RefCell<Option<Handler>> = const { RefCell::new(None) };
}

/// The UI thread, for posting a click's action to it from the tray thread.
/// Taken where the handler is installed; the queue behind it is this
/// process's one UI thread for its whole life.
static UI_HANDLE: OnceLock<zgui::reactive::Ui> = OnceLock::new();

/// Installs what a tray click does. Called from the window's component, the
/// first place a window handle exists — which is also the first place a
/// handle to this UI thread can be taken.
pub fn set_action_handler(handler: impl Fn(TrayAction) + 'static) {
    let _ = UI_HANDLE.set(zgui::reactive::ui());
    HANDLER.with(|slot| *slot.borrow_mut() = Some(Rc::new(handler)));
    guard_event_target();
}

/// Lets go of the handler, as the window closes for good. It holds the streams that
/// play and the graphics device. A thread's own values are only dropped as the
/// process ends, and closing the device then crashes in NVIDIA's driver.
pub fn drop_action_handler() {
    // Out of the slot first, as dropping it runs a lot of code.
    let handler = HANDLER.with(|slot| slot.borrow_mut().take());
    drop(handler);
}

/// The window class winit gives the hidden window its event loop runs on.
const EVENT_TARGET_CLASS: &str = "Winit Thread Event Target";

/// Makes a close request to winit's event window quit the app.
///
/// That window never shows, but it carries `WS_VISIBLE`, so while the main
/// window is hidden it is the one `taskkill` picks. winit leaves `WM_CLOSE` to
/// the default procedure, which destroys the window, and with it every later
/// post to this thread: the tray's Open and Quit would stop working.
fn guard_event_target() {
    // SAFETY: only reads the calling thread's id.
    let thread = unsafe { GetCurrentThreadId() };
    // SAFETY: the callback has the signature the call wants and takes no data.
    unsafe { EnumThreadWindows(thread, Some(guard_window), 0) };
}

/// Subclasses the window when it is winit's event window.
unsafe extern "system" fn guard_window(hwnd: HWND, _: LPARAM) -> BOOL {
    let mut name = [0u16; 64];
    // SAFETY: the buffer is live and its length is the one passed.
    let length = unsafe { GetClassNameW(hwnd, name.as_mut_ptr(), name.len() as i32) };
    let name = &name[..usize::try_from(length).unwrap_or(0)];
    if name.iter().copied().eq(EVENT_TARGET_CLASS.encode_utf16()) {
        // SAFETY: a window of the calling thread, and a procedure that lives as
        // long as the program.
        if unsafe { SetWindowSubclass(hwnd, Some(event_target_proc), 1, 0) } == 0 {
            tracing::warn!(target: "tray", "could not guard the event window");
        }
    }
    1
}

unsafe extern "system" fn event_target_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _: usize,
    _: usize,
) -> LRESULT {
    if msg == WM_CLOSE {
        dispatch(TrayAction::Quit);
        return 0;
    }
    // SAFETY: called from the subclass procedure of this very window.
    unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) }
}

/// Posts a click's action from the thread it came in on to the UI thread, where
/// the handles it needs live. The post's wake flushes there even while
/// the window is hidden in the tray, so showing it from here does not
/// wait for a frame.
pub fn dispatch(action: TrayAction) {
    if let Some(ui) = UI_HANDLE.get() {
        ui.post(move || dispatch_local(action));
    }
}

/// Sends [`TrayAction::Look`] every `period`, for as long as `wanted` says so. A
/// hidden window's own timers wait for a frame it is not given.
pub fn look_while(
    first: std::time::Duration,
    period: std::time::Duration,
    wanted: impl Fn() -> bool + Send + 'static,
) {
    let started = std::thread::Builder::new()
        .name("tray look".to_owned())
        .spawn(move || {
            std::thread::sleep(first);
            while wanted() {
                dispatch(TrayAction::Look);
                std::thread::sleep(period);
            }
        });
    if let Err(error) = started {
        tracing::warn!(target: "tray", "could not start the tray's timer: {error}");
    }
}

/// Brings the window back from the taskbar, on the UI thread. winit focuses no
/// minimized window, and ZGUI has no call to undo its `minimize`.
pub fn restore_minimized() {
    // SAFETY: only reads the calling thread's id.
    let thread = unsafe { GetCurrentThreadId() };
    // SAFETY: the callback has the signature the call wants and takes no data.
    unsafe { EnumThreadWindows(thread, Some(restore_window), 0) };
}

unsafe extern "system" fn restore_window(hwnd: HWND, _: LPARAM) -> BOOL {
    // SAFETY: a window of the calling thread.
    if unsafe { IsIconic(hwnd) } != 0 {
        // SAFETY: as above. One that was maximized is maximized again.
        unsafe { ShowWindow(hwnd, SW_RESTORE) };
    }
    1
}

/// Runs the installed handler, if there is one, on the UI thread. Cloned
/// out first, so a handler that tears anything down cannot pull the
/// closure out from under itself.
fn dispatch_local(action: TrayAction) {
    let handler = HANDLER.with(|slot| slot.borrow().clone());
    if let Some(handler) = handler {
        handler(action);
    }
}

/// The tray window, for posting to it from another thread. Zero until the
/// tray exists.
static TRAY_HWND: AtomicIsize = AtomicIsize::new(0);

/// Asks the window to show itself from another thread.
///
/// A second launch of the program arrives on a listener thread, and posting a
/// message is the only way such a thread may reach a window. It raises the
/// same message a tray click does, so there is one path to being shown.
pub fn show() {
    let hwnd = TRAY_HWND.load(Ordering::Acquire) as HWND;
    if hwnd.is_null() {
        return;
    }
    // SAFETY: the posted message carries no pointers. The window may already
    // be gone, in which case the post fails and nothing happens.
    unsafe { PostMessageW(hwnd, WM_TRAY, 0, NIN_SELECT as LPARAM) };
}

thread_local! {
    /// The icon, on the tray thread: kept to add it again after Explorer
    /// restarts.
    static ICON: Cell<HICON> = const { Cell::new(core::ptr::null_mut()) };
}

/// `TaskbarCreated` broadcast id; the icon is re-added when it arrives.
static TASKBAR_CREATED: OnceLock<u32> = OnceLock::new();

fn taskbar_created() -> u32 {
    *TASKBAR_CREATED.get_or_init(|| {
        let name = wide("TaskbarCreated");
        // SAFETY: registering a well-formed message name; the pointer is
        // only read for the duration of the call.
        unsafe { RegisterWindowMessageW(name.as_ptr()) }
    })
}

fn write_tip(tip: &mut [u16; 128], text: &str) {
    let encoded: Vec<u16> = text.encode_utf16().collect();
    let len = encoded.len().min(tip.len() - 1);
    tip[..len].copy_from_slice(&encoded[..len]);
}

/// The bundled `.ico` image closest to `cx` by `cy`, as `(offset, size)`.
///
/// The file's own directory answers this: each entry carries the image's width
/// and height as one byte (zero meaning 256), its length, and its offset into
/// the file. `LookupIconIdFromDirectoryEx` is not the answer even though it is
/// the call the shell offers: it parses a resource *group* directory, whose
/// entries are two bytes shorter and hold a resource id where a file entry
/// holds an offset, so what it returns is an id and not a position in these
/// bytes.
fn best_image(data: &[u8], cx: u32, cy: u32) -> Option<(usize, usize)> {
    if data.get(0..2)? != [0, 0] || data.get(2..4)? != [1, 0] {
        return None;
    }
    let count = usize::from(u16::from_le_bytes([*data.get(4)?, *data.get(5)?]));
    let directory = ICONDIR_SIZE.checked_add(count.checked_mul(ICONDIRENTRY_SIZE)?)?;
    if count == 0 || directory > data.len() {
        return None;
    }
    let mut best: Option<(u64, bool, usize, usize)> = None;
    for index in 0..count {
        let start = ICONDIR_SIZE + index * ICONDIRENTRY_SIZE;
        let entry = data.get(start..start + ICONDIRENTRY_SIZE)?;
        // A zero dimension is how the format writes 256.
        let extent = |value: u8| if value == 0 { 256 } else { u32::from(value) };
        let width = extent(entry[0]);
        let height = extent(entry[1]);
        let size = u32::from_le_bytes(entry[8..12].try_into().ok()?) as usize;
        let offset = u32::from_le_bytes(entry[12..16].try_into().ok()?) as usize;
        if size == 0
            || offset < directory
            || offset.checked_add(size).is_none_or(|end| end > data.len())
        {
            return None;
        }
        let upscale = width < cx || height < cy;
        let distance = u64::from(width.abs_diff(cx)) + u64::from(height.abs_diff(cy));
        let better = best.is_none_or(|(nearest, upscaled, ..)| {
            // Closest first; at the same distance the larger image, so the slot
            // is filled by scaling a picture down, never up.
            distance < nearest || (distance == nearest && upscaled && !upscale)
        });
        if better {
            best = Some((distance, upscale, offset, size));
        }
    }
    best.map(|(_, _, offset, size)| (offset, size))
}

/// Loads the bundled `.ico` at the size the notification area shows.
pub fn load_icon() -> eros::Result<HICON> {
    let icon = icon_at(TRAY_ICON, TRAY_ICON);
    eros::ensure!(!icon.is_null(), "bundled icon.ico could not be loaded");
    Ok(icon)
}

/// Gives the window its own icon, on the window's thread.
///
/// The taskbar button shows the executable's icon without this, but the
/// taskbar's window preview asks the window, and shows the generic icon when it
/// has none.
pub fn set_window_icon(hwnd: HWND) {
    /// The small and the large icon. The window keeps the handles without owning
    /// them, so they stay for the life of the program.
    static ICONS: OnceLock<[isize; 2]> = OnceLock::new();
    let icons = ICONS.get_or_init(|| {
        [(SM_CXSMICON, SM_CYSMICON), (SM_CXICON, SM_CYICON)].map(|(cx, cy)| {
            // SAFETY: both calls only read a system metric.
            let (cx, cy) = unsafe { (GetSystemMetrics(cx), GetSystemMetrics(cy)) };
            icon_at(cx, cy) as isize
        })
    });
    for (kind, &icon) in [ICON_SMALL, ICON_BIG].into_iter().zip(icons) {
        if icon == 0 {
            tracing::warn!(target: "tray", "bundled icon.ico could not be loaded for the window");
            continue;
        }
        // SAFETY: a live window of the calling thread, and an icon that is never
        // destroyed.
        unsafe { SendMessageW(hwnd, WM_SETICON, kind as WPARAM, icon) };
    }
}

/// Creates an `HICON` from the bundled `.ico`, at the size closest to `cx` by
/// `cy`.
///
/// The image is created at its own size (`0, 0`): the directory already picked
/// the one that matches, and the call's own scaling then has nothing to do.
fn icon_at(cx: i32, cy: i32) -> HICON {
    let request = |value: i32| u32::try_from(value).unwrap_or(0);
    let Some((offset, size)) = best_image(ICON_ICO, request(cx), request(cy)) else {
        return std::ptr::null_mut();
    };
    let Some(bytes) = ICON_ICO.get(offset..offset + size) else {
        return std::ptr::null_mut();
    };
    // The call wants the bits DWORD-aligned, and an `.ico` image begins wherever
    // its directory says: a heap buffer is aligned where the embedded bytes are
    // not. The copy happens once per icon, which is setup.
    let mut bits = Vec::with_capacity(size);
    bits.extend_from_slice(bytes);
    // SAFETY: `bits` is exactly one image the validated directory names, which
    // is the resource slice the call reads, and the call copies whatever it
    // needs before it returns.
    unsafe {
        CreateIconFromResourceEx(
            bits.as_ptr(),
            u32::try_from(bits.len()).unwrap_or(0),
            1,
            0x0003_0000,
            0,
            0,
            LR_DEFAULTCOLOR,
        )
    }
}

fn base_nid(hwnd: HWND, icon: HICON) -> NOTIFYICONDATAW {
    let mut nid: NOTIFYICONDATAW = NOTIFYICONDATAW {
        cbSize: size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: TRAY_ID,
        uFlags: NIF_MESSAGE | NIF_ICON | NIF_TIP | NIF_SHOWTIP,
        uCallbackMessage: WM_TRAY,
        hIcon: icon,
        ..Default::default()
    };
    write_tip(&mut nid.szTip, TOOLTIP);
    nid
}

/// Adds the icon and opts into version 4 event behavior. Returns whether the
/// taskbar has it.
fn add_icon(hwnd: HWND) -> bool {
    let mut nid = base_nid(hwnd, ICON.get());
    // SAFETY: `nid` is fully populated with our live window, icon, tooltip,
    // and callback message; the shell only reads it for this call.
    let added = unsafe { Shell_NotifyIconW(NIM_ADD, &nid) } != 0;
    // An add that timed out may still have gone through, and then only a
    // modify succeeds.
    // SAFETY: as above.
    if !added && unsafe { Shell_NotifyIconW(NIM_MODIFY, &nid) } == 0 {
        return false;
    }
    nid.Anonymous.uVersion = NOTIFYICON_VERSION_4;
    // SAFETY: same populated struct; the call only reads the id and the
    // version member.
    unsafe { Shell_NotifyIconW(NIM_SETVERSION, &nid) };
    true
}

/// Adds the icon now, or keeps trying while there is no taskbar to take it, as
/// at sign-in.
fn place_icon(hwnd: HWND) {
    if add_icon(hwnd) {
        // SAFETY: our own window; a timer that is not running is an error this
        // ignores.
        unsafe { KillTimer(hwnd, RETRY_TIMER) };
    } else {
        tracing::warn!(target: "tray", "the taskbar did not take the icon, retrying");
        // SAFETY: our own window, and no callback: the timer posts `WM_TIMER`.
        // Setting it again only restarts it.
        unsafe { SetTimer(hwnd, RETRY_TIMER, RETRY_PERIOD, None) };
    }
}

fn show_menu(hwnd: HWND) {
    // SAFETY: creating an empty popup menu; the handle is only null-checked.
    let menu: HMENU = unsafe { CreatePopupMenu() };
    if menu.is_null() {
        return;
    }
    for (id, label) in [
        (MENU_OPEN, "Open"),
        (MENU_RESTART, "Restart service"),
        (MENU_LICENSES, "Third-party licenses"),
        (MENU_QUIT, "Quit"),
    ] {
        let label = wide(label);
        // SAFETY: appending a string item to a live menu with a nul-terminated
        // label that outlives the call.
        unsafe { AppendMenuW(menu, MF_STRING, id as usize, label.as_ptr()) };
    }
    let mut point = POINT { x: 0, y: 0 };
    // SAFETY: reading the cursor position into a struct we own.
    unsafe { GetCursorPos(&mut point) };
    // SAFETY: our own window; foreground status lets the menu take
    // input and dismiss.
    unsafe { SetForegroundWindow(hwnd) };
    // SAFETY: modal menu tracking on our window with no clip rect; returns
    // the picked command id.
    let picked = unsafe {
        TrackPopupMenuEx(
            menu,
            TPM_LEFTALIGN | TPM_BOTTOMALIGN | TPM_RETURNCMD,
            point.x,
            point.y,
            hwnd,
            core::ptr::null(),
        )
    };
    // SAFETY: destroying the menu created above, exactly once.
    unsafe { DestroyMenu(menu) };
    if picked == MENU_OPEN {
        dispatch(TrayAction::Show);
    } else if picked == MENU_RESTART {
        dispatch(TrayAction::Restart);
    } else if picked == MENU_LICENSES {
        open_notices();
    } else if picked == MENU_QUIT {
        dispatch(TrayAction::Quit);
    }
}

/// Hands the notices beside the executable to the shell's default text
/// viewer. The file is part of the package, so a missing one only happens in a
/// dev build, and that is a log line rather than an error to the user.
fn open_notices() {
    let Ok(exe) = std::env::current_exe() else {
        tracing::warn!(target: "tray", "cannot resolve the executable path");
        return;
    };
    let Some(directory) = exe.parent() else {
        tracing::warn!(target: "tray", "{} has no parent directory", exe.display());
        return;
    };
    let path = directory.join(NOTICES);
    if !path.exists() {
        tracing::warn!(
            target: "tray",
            "no {NOTICES} beside {}; only a packaged build ships one",
            exe.display()
        );
        return;
    }
    if !shell_open(&path.to_string_lossy()) {
        tracing::warn!(target: "tray", "the shell could not open {}", path.display());
    }
}

/// Creates the hidden window the shell posts tray input to.
///
/// A top-level window, not a message-only one: `TaskbarCreated` is broadcast,
/// and message-only windows receive no broadcasts.
fn create_window() -> eros::Result<HWND> {
    // SAFETY: null name queries the current module handle.
    let instance = unsafe { GetModuleHandleW(core::ptr::null()) };
    if instance.is_null() {
        eros::bail!("GetModuleHandleW failed");
    }
    let class = wide("SiphonTray");
    // SAFETY: zero is valid for every class field left unset; the
    // procedure and name below are filled in before registering.
    let mut wc: WNDCLASSW = unsafe { core::mem::zeroed() };
    wc.lpfnWndProc = Some(wnd_proc);
    wc.hInstance = instance;
    wc.lpszClassName = class.as_ptr();
    // SAFETY: registering the class described above; the name is copied
    // by the call, so the local stays valid.
    if unsafe { RegisterClassW(&wc) } == 0 {
        // SAFETY: reading the calling thread's last error after a failed
        // registration.
        let error = unsafe { GetLastError() };
        eros::bail!("RegisterClassW failed ({error})");
    }
    // SAFETY: the class is registered above; a window that is never shown
    // needs no title, geometry, or menu.
    let hwnd = unsafe {
        CreateWindowExW(
            WS_EX_TOOLWINDOW,
            class.as_ptr(),
            core::ptr::null(),
            WS_POPUP,
            0,
            0,
            0,
            0,
            core::ptr::null_mut(),
            core::ptr::null_mut(),
            instance,
            core::ptr::null(),
        )
    };
    if hwnd.is_null() {
        eros::bail!("CreateWindowExW failed");
    }
    Ok(hwnd)
}

/// Routes shell callbacks to tray actions; Explorer restarts re-add the
/// icon. Runs on the tray thread that pumps this window.
unsafe extern "system" fn wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if msg == WM_CLOSE || (msg == WM_ENDSESSION && wparam != 0) {
        // Nobody can close this window by hand, so another program (taskkill,
        // an installer through the Restart Manager) or the end of the session
        // is asking the whole app to exit. Destroying only this window would
        // take the icon away and leave a hidden Siphon nothing can reach.
        dispatch(TrayAction::Quit);
        return 0;
    }
    if msg == WM_TEARDOWN {
        // The `Tray` value went away: the window comes down on the thread
        // that owns it, icon first. Destroying it sends `WM_DESTROY`.
        remove_icon(hwnd);
        // SAFETY: our own window, created by `create_window` on this thread.
        unsafe { DestroyWindow(hwnd) };
        return 0;
    }
    if msg == WM_DESTROY {
        // SAFETY: ending this thread's message loop.
        unsafe { PostQuitMessage(0) };
        return 0;
    }
    if msg == WM_TRAY {
        // Version 4 carries the icon id in the high word of `lparam`,
        // so only the low word names the event. The raw button messages
        // arrive as well, and acting on both would do everything twice.
        match (lparam as u32) & 0xFFFF {
            NIN_SELECT | NIN_KEYSELECT => dispatch(TrayAction::Show),
            WM_CONTEXTMENU => show_menu(hwnd),
            _ => {}
        }
        return 0;
    }
    if msg == taskbar_created() || (msg == WM_TIMER && wparam == RETRY_TIMER) {
        place_icon(hwnd);
        return 0;
    }
    // SAFETY: default handling for every message not processed above.
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

#[cfg(test)]
mod tests {
    use super::ICON_ICO;
    use super::best_image;

    #[test]
    fn rejects_truncated_directory() {
        assert!(best_image(&ICON_ICO[..10], 32, 32).is_none());
    }

    /// The chosen bounds are one whole image, and it is the image that calls
    /// itself that size. The bundle stores PNG images; an icon that is
    /// regenerated with uncompressed entries stacks the colour rows over the AND
    /// mask, so the DIB's height is twice the icon's.
    #[test]
    fn picks_the_image_nearest_the_requested_size() {
        for request in [16, 24, 32, 48, 64, 256] {
            let (offset, size) = best_image(ICON_ICO, request, request).expect("an image");
            assert_eq!(
                dimensions(&ICON_ICO[offset..offset + size]),
                (request, request)
            );
        }
    }

    fn dimensions(image: &[u8]) -> (u32, u32) {
        if image.starts_with(b"\x89PNG\r\n\x1a\n") {
            let width = u32::from_be_bytes(image[16..20].try_into().expect("width"));
            let height = u32::from_be_bytes(image[20..24].try_into().expect("height"));
            return (width, height);
        }
        let width = u32::from_le_bytes(image[4..8].try_into().expect("width"));
        let height = u32::from_le_bytes(image[8..12].try_into().expect("height"));
        (width, height / 2)
    }
}
