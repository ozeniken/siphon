//! The ZGUI view: client-side top bar, the Home desk, the Watch wall, and the
//! renderer setup.

use std::cell::Cell;
#[cfg(windows)]
use std::cell::OnceCell;
use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::Mutex;
#[cfg(windows)]
use std::sync::atomic::AtomicU32;
#[cfg(windows)]
use std::sync::atomic::Ordering;
use std::time::Duration;

use siphon_shared::few::FewMap;
use siphon_shared::riffle::APP_ID;
use siphon_shared::riffle::APP_NAME;
use siphon_shared::riffle::ChannelRef;
use siphon_shared::riffle::ChannelView;
use siphon_shared::riffle::LogEntry;
use siphon_shared::riffle::RecordingView;
use siphon_shared::riffle::Request;
use siphon_shared::riffle::StreamKey;
use siphon_shared::riffle::UpdateStep;
use siphon_shared::riffle::VodView;
use zgui::prelude::*;
use zgui::reactive::LocalStorage;
use zgui::reactive::RenderEffect;
use zgui::reactive::RwSignal;
use zgui::reactive::Signal;
use zgui::reactive::StoredValue;
use zgui::reactive::UnsyncCallback;
use zgui::runtime::image::ImageBytes;
use zgui::runtime::use_window;
#[cfg(windows)]
use zgui::runtime::use_windows;
use zgui::vocab::Key;
use zgui::vocab::NamedKey;
use zgui_ui::prelude::*;
use zgui_ui_tokens::prelude::*;

use crate::chain::StandIn;
use crate::css::SHEET;
use crate::css::THEME_CSS;
use crate::riffle::IntentSender;
use crate::riffle::Opening;
use crate::riffle::UiEvent;
use crate::riffle::UiState;
use crate::settings::Display;
#[cfg(windows)]
use crate::tray::TrayAction;
use crate::window_renderer::Graphics;
use crate::window_renderer::Sources;
use crate::window_renderer::Stage;
use crate::window_renderer::WindowRenderer;
mod catch_up;
mod channels;
mod chat;
mod chat_cards;
mod chat_items;
mod chat_list;
mod chat_rows;
mod chat_search;
mod chat_text;
mod cheer;
mod colors;
mod composer;
mod drops;
mod emotes;
mod engine;
mod follow;
#[cfg(test)]
mod headless;
mod home;
mod hover;
mod icons;
mod identity;
mod layout;
mod mini;
mod player_menu;
mod poll;
mod preset_menu;
mod priorities;
mod raid;
mod rail;
mod recording;
mod recordings;
mod rewards;
mod save_part;
mod settings_page;
mod sound;
mod strain;
mod sync;
mod tabs;
mod text_size;
mod tile;
mod top_bar;
mod tray;
mod user_card;
mod vods;
mod wall;
mod watch;

use self::channels::display_name_for;
use self::engine::IDLE_TICK;
use self::engine::WatchContext;
use self::engine::arm_watch;
use self::home::HomeViewProps;
use self::home::Restore;
use self::hover::HoverCardProps;
use self::recordings::DeleteRecordingProps;
use self::settings_page::SettingsDeskProps;
use self::settings_page::SettingsView;
use self::tile::WatchState;
use self::top_bar::TopBarProps;
use self::vods::PastBroadcast;
pub use self::wall::WALL_CAP;
use self::wall::Wall;
use self::watch::Playback;
use self::watch::WatchViewProps;
use crate::riffle::Jump;
use crate::riffle::JumpStep;
use crate::riffle::VodOpening;

/// Which workspace the window shows.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Home,
    Watch,
    Settings,
}

/// Which tab the right rail of Home shows.
#[derive(Clone, Copy, PartialEq, Eq)]
enum RailTab {
    Recordings,
    Drops,
    Notifications,
}

/// The UI-only state that is not part of the RPC snapshot.
#[derive(Clone)]
struct ViewState {
    intents: Rc<IntentSender>,
    mode: RwSignal<Mode, LocalStorage>,
    rail_tab: RwSignal<RailTab, LocalStorage>,
    settings: SettingsView,
    narrow: Signal<bool, LocalStorage>,
    now: RwSignal<i64, LocalStorage>,
    filter: RwSignal<String, LocalStorage>,
    draft: RwSignal<String, LocalStorage>,
    word_draft: RwSignal<String, LocalStorage>,
    once_login: RwSignal<String, LocalStorage>,
    once_quality: RwSignal<String, LocalStorage>,
    pair_endpoint: RwSignal<String, LocalStorage>,
    pair_key: RwSignal<String, LocalStorage>,
    pair_code: RwSignal<String, LocalStorage>,
    record_dir_edit: RwSignal<bool, LocalStorage>,
    /// Channels an Undo is adding back that had recording on. The switch
    /// lives in the daemon and goes with the channel, so it is sent again
    /// once the row returns.
    restore: RwSignal<Vec<Restore>, LocalStorage>,
    record_dir_draft: RwSignal<String, LocalStorage>,
    start_watch: UnsyncCallback<u64>,
    /// Opens a channel's chat without its video. The channel is looked up like
    /// for `open_channel`.
    open_chat: UnsyncCallback<ChannelRef>,
    /// Watches a channel, in the list or not. [`UiState::opening`] says how it
    /// goes for one that has to be looked up.
    open_channel: UnsyncCallback<ChannelRef>,
    /// The name typed to open a channel.
    open_draft: RwSignal<String, LocalStorage>,
    /// Plays a recording in place of the wall.
    play_recording: UnsyncCallback<Rc<RecordingView>>,
    /// The recording that is deleted once the person says yes to it.
    deleting: RwSignal<Option<Rc<RecordingView>>, LocalStorage>,
    /// Plays a VOD in place of the wall. [`crate::riffle::Vods::opening`] says how
    /// that goes.
    play_vod: UnsyncCallback<Rc<VodView>>,
    /// Plays the recording or VOD that has a moment of a channel, from there.
    /// [`crate::riffle::Vods::jump`] says how far that is.
    jump_to: UnsyncCallback<(u64, i64)>,
    wall: Wall,
    /// Takes a stream off the wall.
    remove_stream: UnsyncCallback<u64>,
    /// Seeks a stream to the live edge.
    seek_live: UnsyncCallback<u64>,
    /// Seeks a stream by milliseconds.
    seek_by: UnsyncCallback<(u64, i64)>,
    /// Seeks a stream to a broadcast position in milliseconds.
    seek_to: UnsyncCallback<(u64, u64)>,
}

/// Writes the wall time of every frame that took more than a few milliseconds
/// to stderr, which the app log captures. `SIPHON_FRAME_LOG` turns it on; it
/// exists to measure a hitch, not to ship in a window.
struct FrameLog {
    last: Cell<Option<std::time::Instant>>,
}

impl zgui::runtime::FrameProbe for FrameLog {
    fn frame_ended(&self, window: &zgui::runtime::Window) {
        let now = std::time::Instant::now();
        let gap = self
            .last
            .get()
            .map_or(0.0, |last| (now - last).as_secs_f64() * 1000.0);
        self.last.set(Some(now));
        let Some(report) = window.last_frame_report() else {
            return;
        };
        let elapsed = report.elapsed.as_secs_f64() * 1000.0;
        let paint = report.paint_elapsed.as_secs_f64() * 1000.0;
        if gap < 30.0 && elapsed < 20.0 && paint < 20.0 {
            return;
        }
        let size = window.surface().size();
        eprintln!(
            "frame gap {gap:.1}ms {elapsed:.1}ms paint {paint:.1}ms {}x{} restyled {} animated {} timers {}",
            size.width.0, size.height.0, report.restyled, report.animated, report.timers_fired
        );
    }
}

pub fn run(events: kanal::Receiver<UiEvent>, intents: IntentSender) -> eros::Result<()> {
    let display = Display::load();
    let state = UiState::new(
        display.settings(),
        Rc::clone(display.presets()),
        intents.clone(),
    );
    let theme_css = dev_text("SIPHON_THEME_CSS", THEME_CSS);
    let dark = Signal::stored_local(Theme::dark().with_css(&theme_css));
    let sheet = dev_text("SIPHON_SHEET", SHEET);
    let fonts = fonts()?;
    let sheet = match emoji_family(&fonts) {
        Some(family) => sheet.replace(
            "UIFont, Archivo,",
            &format!("UIFont, Archivo, \"{family}\","),
        ),
        None => sheet,
    };

    let logo = ImageBytes::new(include_bytes!("../icons/icon-small.png").to_vec());
    let logo_url = logo.url();

    let window = app()
        .with_application_id(APP_ID)
        .with_title(APP_NAME)
        .with_size(1280.0, 720.0)
        .with_min_size(mini::WINDOW_MIN.0, mini::WINDOW_MIN.1)
        .with_resizable(true)
        .with_decorations(Decorations::None)
        // The window is dark whatever the desktop is, so the border Windows
        // draws around it has to be the dark one too.
        .with_theme(zgui::platform::ColorScheme::Dark)
        .with_compose_ahead(ComposeAhead::Always)
        .with_stylesheet(sheet);

    let window = if std::env::var_os("SIPHON_FRAME_LOG").is_some() {
        window.with_probe(Rc::new(FrameLog {
            last: Cell::new(None),
        }))
    } else {
        window
    };

    let window = window.with_fonts(fonts);

    // Per-stream video slots and per-tile rects the renderer reads and
    // the Watch wall writes, created here because the renderer factory
    // below captures them. The watched lanes and their hardware device
    // live here too: one device for the window's life, one player per
    // wall tile.
    let video_slot: Arc<Mutex<FewMap<StreamKey, Arc<crate::decode::VideoSlot>>>> =
        Arc::new(Mutex::new(FewMap::new()));
    let video_rect: Arc<Mutex<FewMap<u64, crate::renderer::VideoRect>>> =
        Arc::new(Mutex::new(FewMap::new()));
    let watch: Rc<RefCell<Option<WatchState>>> = Rc::new(RefCell::new(None));
    let watch_device: Rc<RefCell<Option<Arc<crate::decode::HwDevice>>>> =
        Rc::new(RefCell::new(None));

    let screen = Stage::default();
    let window = {
        // The first window's device, opened here so that a machine without one
        // is told so.
        let first = Cell::new(Some(Graphics::open()?));
        let sources = Sources {
            display: Rc::clone(&display),
            video: Arc::clone(&video_slot),
            video_rect: Arc::clone(&video_rect),
        };
        let screen = screen.clone();
        window.with_renderer(Box::new(move |surface, target| {
            let graphics = match first.take() {
                Some(graphics) => graphics,
                None => Graphics::open()
                    .map_err(|error| crate::chain::gpu_error(format!("{error:?}")))?,
            };
            WindowRenderer::new(&graphics, surface, target, sources.clone(), &screen)
                .map(|renderer| Box::new(renderer) as Box<dyn zgui::render::Renderer>)
        }))
    };

    window
        .run(move || {
            let _keep_logo = &logo;
            let logo_url = logo_url.clone();
            let state = state.clone();
            let intents = intents.clone();
            let events = events.clone();
            let video_slot = Arc::clone(&video_slot);
            let video_rect = Arc::clone(&video_rect);
            let watch = Rc::clone(&watch);
            let watch_device = Rc::clone(&watch_device);
            let screen = screen.clone();
            let dark = dark;
            view! {
                TooltipProvider(delay = Duration::from_millis(400)) {
                    ThemeProvider(scheme = ColorScheme::Dark, dark = dark) {
                        Toaster(
                            corner = ToastCorner::BottomLeft,
                            limit = 3
                        ) {
                            App(
                                state = state,
                                intents = intents,
                                events = events,
                                logo_url = logo_url,
                                video_slot = Arc::clone(&video_slot),
                                video_rect = Arc::clone(&video_rect),
                                watch = Rc::clone(&watch),
                                watch_device = Rc::clone(&watch_device),
                                screen = screen.clone(),
                            )
                        }
                    }
                }
            }
        })
        .map_err(|error| eros::error!("zgui: {error}"))
}

/// Reads a dev override for a stylesheet from `path_var`, or the compiled-in
/// text when the variable is unset or the file cannot be read.
fn dev_text(path_var: &str, fallback: &str) -> String {
    std::env::var_os(path_var)
        .and_then(|path| std::fs::read_to_string(path).ok())
        .unwrap_or_else(|| fallback.to_owned())
}

/// The first family the platform lists for emoji, or nothing when it has none.
fn emoji_family(fonts: &Fonts) -> Option<String> {
    let mut context = fonts.shaper().fonts().font_context();
    let family = context
        .collection
        .generic_families(fontique::GenericFamily::Emoji)
        .next()?;
    context.collection.family_name(family).map(str::to_owned)
}

/// Registers the shipped fonts, then any dev overrides.
fn fonts() -> eros::Result<Fonts> {
    let fonts = Fonts::system();
    fonts
        .register(
            Arc::new(include_bytes!("../fonts/Archivo-Variable.ttf").to_vec()),
            Some("UIFont"),
        )
        .map_err(|error| eros::error!("shipped UIFont: {error}"))?;
    fonts
        .register(
            Arc::new(include_bytes!(concat!(env!("OUT_DIR"), "/Chillax-Variable.ttf")).to_vec()),
            Some("BrandFont"),
        )
        .map_err(|error| eros::error!("shipped BrandFont: {error}"))?;

    for (var, family) in [
        ("SIPHON_FONT_UI", "UIFont"),
        ("SIPHON_FONT_BRAND", "BrandFont"),
    ] {
        let Some(path) = std::env::var_os(var) else {
            continue;
        };
        let bytes =
            std::fs::read(&path).map_err(|error| eros::error!("{var} ({path:?}): {error}"))?;
        let data: zgui::text::FontData = Arc::new(bytes);
        fonts
            .register(data, Some(family))
            .map_err(|error| eros::error!("{var} ({family}): {error}"))?;
    }
    Ok(fonts)
}

/// Gives back the resident pages a hidden window no longer needs.
#[cfg(windows)]
fn release_hidden_memory() {
    use windows::Win32::System::Threading::GetCurrentProcess;
    use windows::Win32::System::Threading::SetProcessWorkingSetSize;

    // SAFETY: the pseudo-handle names this process, and the two sizes ask the
    // system to remove as many pages from the working set as it can.
    unsafe {
        let _ = SetProcessWorkingSetSize(GetCurrentProcess(), usize::MAX, usize::MAX);
    }
}

#[cfg(windows)]
thread_local! {
    /// Whether the window is put away in the tray. Read and written on the UI
    /// thread alone.
    static IN_TRAY: Cell<bool> = const { Cell::new(false) };
    /// How often it was put there, to tell one [`TRAY_STAY`] from the next.
    static TRAY_STAYS: Cell<u32> = const { Cell::new(0) };
}

/// Which stay in the tray is being looked after, or zero when there is nothing
/// to look after: no graphics device and no stream. Written on the UI thread
/// alone.
#[cfg(windows)]
static TRAY_STAY: AtomicU32 = AtomicU32::new(0);

/// When a window in the tray first looks after itself, and closes the graphics
/// device and the pictures: late enough for Windows to have faded it out.
#[cfg(windows)]
const TRAY_FIRST_LOOK: Duration = Duration::from_secs(2);

/// How often it looks after its streams from then on. Often enough within a
/// segment for [`CatchUp`] to see the least media there is, or it speeds up until
/// the sound runs dry.
#[cfg(windows)]
const TRAY_LOOK: Duration = Duration::from_millis(100);

/// Opens the channel of a notification that was clicked.
#[cfg(windows)]
type TrayOpen = Box<dyn Fn(TrayAction)>;

/// Ends the app. Quit means quit: the daemon goes down with the UI instead of
/// outliving it headless.
fn quit(windows: &Windows) {
    // A look or a click that is still on its way would find the window's signals
    // gone.
    #[cfg(windows)]
    {
        TRAY_STAY.store(0, Ordering::Relaxed);
        crate::tray::drop_action_handler();
    }
    crate::service::stop();
    windows.quit();
}

/// Puts the window away; the tray icon is what brings it back.
#[cfg(windows)]
fn hide_to_tray(window: &WindowHandle) {
    IN_TRAY.set(true);
    window.set_visible(false);
    release_hidden_memory();
    if TRAY_STAY.load(Ordering::Relaxed) == 0 {
        let stay = TRAY_STAYS.get().wrapping_add(1).max(1);
        TRAY_STAYS.set(stay);
        TRAY_STAY.store(stay, Ordering::Relaxed);
        crate::tray::look_while(TRAY_FIRST_LOOK, TRAY_LOOK, move || {
            TRAY_STAY.load(Ordering::Relaxed) == stay
        });
    }
}

#[component]
#[allow(
    clippy::needless_pass_by_value,
    clippy::redundant_clone,
    clippy::too_many_lines,
    clippy::too_many_arguments,
    reason = "every argument is one reactive handle the view reads"
)]
fn App(
    state: UiState,
    intents: IntentSender,
    events: kanal::Receiver<UiEvent>,
    logo_url: String,
    video_slot: Arc<Mutex<FewMap<StreamKey, Arc<crate::decode::VideoSlot>>>>,
    video_rect: Arc<Mutex<FewMap<u64, crate::renderer::VideoRect>>>,
    watch: Rc<RefCell<Option<WatchState>>>,
    watch_device: Rc<RefCell<Option<Arc<crate::decode::HwDevice>>>>,
    screen: Stage,
) -> impl IntoView {
    let intents = Rc::new(intents);
    let error_sig = state.error;
    let offer = state.update;
    let window = use_window();

    // The tray owns the window's lifetime on Windows: closing it puts it away,
    // and a tray click is what brings it back. Linux has neither, so the close
    // is the framework's default and the process ends with the window.
    #[cfg(windows)]
    let tray_watch: Rc<OnceCell<Rc<WatchContext>>> = Rc::default();
    // Opens a notification's channel. Set below, once there is a wall.
    #[cfg(windows)]
    let tray_open: Rc<OnceCell<TrayOpen>> = Rc::default();
    #[cfg(windows)]
    {
        let windows = use_windows();
        crate::tray::set_action_handler({
            let tray_watch = Rc::clone(&tray_watch);
            let tray_open = Rc::clone(&tray_open);
            let screen = screen.clone();
            let window = window.clone();
            let windows = windows.clone();
            move |action| match action {
                TrayAction::Show | TrayAction::Watch(_) | TrayAction::Chat(_) => {
                    IN_TRAY.set(false);
                    TRAY_STAY.store(0, Ordering::Relaxed);
                    // Before the window shows, so that it has a frame sooner.
                    // The pictures first: they decode while the device opens.
                    if let Some(watch) = tray_watch.get() {
                        watch.open_pictures();
                    }
                    screen.wake();
                    window.set_visible(true);
                    crate::tray::restore_minimized();
                    window.focus();
                    if let Some(open) = tray_open.get() {
                        open(action);
                    }
                }
                TrayAction::Look => {
                    // One that was sent just before the window came back.
                    if TRAY_STAY.load(Ordering::Relaxed) == 0 {
                        return;
                    }
                    let Some(watch) = tray_watch.get() else {
                        return;
                    };
                    if !watch.tick_in_tray() {
                        TRAY_STAY.store(0, Ordering::Relaxed);
                    }
                    if !screen.is_asleep() {
                        watch.close_pictures();
                        screen.sleep();
                        release_hidden_memory();
                    }
                }
                TrayAction::Quit => quit(&windows),
                TrayAction::Restart => {
                    if let Err(error) = std::thread::Builder::new()
                        .name("service restart".to_owned())
                        .spawn(crate::service::restart)
                    {
                        tracing::error!(
                            target: "service",
                            "could not start the restart thread: {error}"
                        );
                    }
                }
            }
        });

        let close = on_close_request({
            let window = window.clone();
            move || {
                // Nobody can click the close button of a window that is put
                // away, so this one is another program asking Siphon to exit.
                if IN_TRAY.get() {
                    quit(&windows);
                } else {
                    hide_to_tray(&window);
                }
                CloseResponse::Veto
            }
        });
        std::mem::forget(close);

        if std::env::args().any(|argument| argument == "--minimized") {
            let handle = set_timeout(Duration::from_millis(50), {
                let window = window.clone();
                move || hide_to_tray(&window)
            });
            std::mem::forget(handle);
        }
    }

    zgui::reactive::spawn_detached({
        let state = state.clone();
        async move {
            loop {
                let Ok(event) = events.as_async().recv().await else {
                    break;
                };
                state.apply_event(event);
                while let Ok(Some(event)) = events.try_recv() {
                    state.apply_event(event);
                }
            }
        }
    });

    let now = RwSignal::new_local(crate::format::now_ms());
    let clock = set_interval(Duration::from_secs(30), move || {
        now.set(crate::format::now_ms());
    });
    let _clock = StoredValue::new_local(clock);

    let mode = RwSignal::new_local(Mode::Home);
    let rail_tab = RwSignal::new_local(RailTab::Recordings);
    let filter = RwSignal::new_local(String::new());
    let draft = RwSignal::new_local(String::new());
    let word_draft = RwSignal::new_local(String::new());
    let once_login = RwSignal::new_local(String::new());
    let once_quality = RwSignal::new_local(String::new());
    let pair_endpoint = RwSignal::new_local(String::new());
    let pair_key = RwSignal::new_local(String::new());
    let pair_code = RwSignal::new_local(String::new());
    let record_dir_edit = RwSignal::new_local(false);
    let restore = RwSignal::new_local(Vec::<Restore>::new());
    let restore_effect = RenderEffect::new({
        let intents = Rc::clone(&intents);
        let channels = state.channels;
        move |_previous: Option<()>| {
            let channels = channels.get();
            let mut waiting = restore.get_untracked();
            waiting.retain(|removed| {
                let id = removed.id;
                let back = channels
                    .iter()
                    .any(|row| row.with_untracked(|c| c.id == id));
                if back {
                    // First where and how to record, then to record.
                    intents.send(Request::SetChannelRules {
                        channel: id,
                        rules: removed.rules.clone(),
                    });
                    intents.send(Request::SetRecord {
                        channel: id,
                        record: removed.record,
                    });
                }
                !back
            });
            restore.set(waiting);
        }
    });
    let _restore_effect = StoredValue::new_local(restore_effect);
    let record_dir_draft = RwSignal::new_local(String::new());
    let wall = Wall::new(state.settings, video_rect);
    let gpu_stuck = wall.tiles.gpu_stuck;
    let stand_in = wall.tiles.stand_in;

    // Watching.
    // The signals and callbacks live here with the wall; `WatchContext` does
    // the work, on the tick armed below.
    let narrow = Signal::derive_local({
        let window = window.clone();
        let settings = state.settings;
        move || {
            let size = settings.with(|settings| settings.text_size);
            window.size().get().width.0 < text_size::width(1020.0, size)
        }
    });
    let immersive = Signal::derive_local({
        let window = window.clone();
        move || window.fullscreen().get().is_some()
    });

    let reset_effect = RenderEffect::new({
        let wall = wall.clone();
        move |previous: Option<bool>| {
            let now_immersive = immersive.get();
            if previous == Some(true) && !now_immersive {
                wall.screen.filled.set(None);
                wall.chat.open.set(false);
                wall.controls.idle.set(false);
            }
            now_immersive
        }
    });
    let _reset_effect = StoredValue::new_local(reset_effect);

    // Dragged to the top of the screen, the desktop would maximize it.
    let mini_on = wall.screen.mini.on();
    let snap_effect = RenderEffect::new({
        let window = window.clone();
        move |_previous: Option<()>| {
            if window.maximized().get() && mini_on.get_untracked() {
                window.set_maximized(false);
            }
        }
    });
    let _snap_effect = StoredValue::new_local(snap_effect);

    let shape_effect = RenderEffect::new({
        let window = window.clone();
        let mini = wall.screen.mini.clone();
        move |_previous: Option<()>| {
            let size = window.size().get();
            mini.resized(&window, (size.width.0, size.height.0));
        }
    });
    let _shape_effect = StoredValue::new_local(shape_effect);

    let app_ref = wall.controls.page;
    let shortcut = RenderEffect::new(move |previous: Option<Option<WindowShortcut>>| {
        drop(previous);
        app_ref.get();
        app_ref.window_shortcut()
    });
    on_cleanup_local(move || drop(shortcut));

    let watch = Rc::new(WatchContext {
        state: state.clone(),
        intents: Rc::clone(&intents),
        watch,
        video_slot,
        mode,
        wall: wall.clone(),
        device: watch_device,
        screen,
        drawn: Cell::new(0),
        strain: RefCell::default(),
    });
    #[cfg(windows)]
    let _ = tray_watch.set(Rc::clone(&watch));
    // A volume set just before the window closes, and where a VOD is then.
    on_cleanup_local({
        let wall = wall.clone();
        move || {
            wall.sound.save_volumes();
            wall.past.note();
        }
    });
    let start_watch = UnsyncCallback::new({
        let watch = Rc::clone(&watch);
        move |id: u64| watch.start(id)
    });
    let play_recording = UnsyncCallback::new({
        let watch = Rc::clone(&watch);
        move |recording: Rc<RecordingView>| watch.play(PastBroadcast::recording(recording), None)
    });
    let play_vod = UnsyncCallback::new({
        let vods = state.vods.clone();
        let intents = Rc::clone(&intents);
        move |vod: Rc<VodView>| vods.open(vod, &intents)
    });
    let vod_effect = RenderEffect::new({
        let watch = Rc::clone(&watch);
        let opening = state.vods.opening;
        let jump = state.vods.jump;
        let vods = state.vods.clone();
        move |_previous: Option<()>| match opening.get() {
            Some(VodOpening::Ready(vod, detail)) => {
                opening.set(None);
                let (playing, end_ms) = (Rc::clone(&vod), detail.end_ms);
                let past = PastBroadcast::vod(vod, detail);
                let from_ms = vods::opened_for(jump, past.stream_id())
                    .map(|jump| past.position_ms(jump.at_ms));
                // Another VOD that was picked meanwhile is wanted more.
                let opened = |jump: &Jump| matches!(jump.step, JumpStep::Opening(_));
                if jump.with_untracked(|jump| jump.as_ref().is_some_and(opened)) {
                    jump.set(None);
                }
                watch.play(past, from_ms);
                // It is asked from where that starts to play.
                vods.find_silent(&playing, end_ms);
            }
            Some(VodOpening::Failed(vod, reason)) => {
                if let Some(wanted) = vods::opened_for(jump, vod.stream_id) {
                    let step = JumpStep::Failed(reason);
                    jump.set(Some(Jump { step, ..wanted }));
                }
            }
            Some(VodOpening::Waiting(_)) | None => {}
        }
    });
    let _vod_effect = StoredValue::new_local(vod_effect);
    let silent_effect = state.vods.follow_silent(Rc::clone(&intents), {
        let past_at = Rc::clone(&wall.past.at);
        move || past_at.get()
    });
    let _silent_effect = StoredValue::new_local(silent_effect);
    let _jump_effect = StoredValue::new_local(vods::follow_jump(&state, &watch, play_vod));
    let jump_to = UnsyncCallback::new({
        let vods = state.vods.clone();
        let intents = Rc::clone(&intents);
        move |(channel, at_ms): (u64, i64)| {
            vods.ask(channel, &intents);
            intents.send(Request::GetRecordings);
            vods.jump.set(Some(Jump {
                channel,
                at_ms,
                step: JumpStep::Looking,
            }));
        }
    });
    let remove_stream = UnsyncCallback::new({
        let watch = Rc::clone(&watch);
        move |id: u64| watch.remove(id)
    });
    let open_draft = RwSignal::new_local(String::new());
    let open_channel = UnsyncCallback::new({
        let state = state.clone();
        let wall = wall.clone();
        move |channel: ChannelRef| {
            wall.chat.wanted.set(false);
            if let Some(id) = state.open_already(&channel) {
                state.opening.set(None);
                open_draft.set(String::new());
                start_watch.run(id);
            } else {
                state.visit(channel);
            }
        }
    });
    let open_chat = UnsyncCallback::new({
        let state = state.clone();
        let wall = wall.clone();
        move |channel: ChannelRef| {
            if let Some(id) = state.open_already(&channel) {
                state.opening.set(None);
                open_draft.set(String::new());
                wall.open_chat(&state.channels.get_untracked(), id);
            } else {
                wall.chat.wanted.set(true);
                state.visit(channel);
            }
        }
    });
    #[cfg(windows)]
    let _ = tray_open.set(Box::new({
        let wall = wall.clone();
        let window = window.clone();
        move |action: TrayAction| match action {
            TrayAction::Watch(id) => open_channel.run(ChannelRef::Id(id)),
            TrayAction::Chat(id) => {
                // The mini player has no chat, and full screen hides it.
                wall.screen.mini.leave(&window);
                if window.fullscreen().get_untracked().is_some() {
                    wall.chat.open.set(true);
                }
                open_chat.run(ChannelRef::Id(id));
                mode.set(Mode::Watch);
            }
            _ => {}
        }
    }));
    let opened_effect = RenderEffect::new({
        let state = state.clone();
        let wall = wall.clone();
        move |_previous: Option<()>| {
            if let Some(Opening::Found(id)) = state.opening.get() {
                let channels = state.channels.get_untracked();
                if wall.raids.found(&wall, &channels, id) {
                    state.visit_opened(id);
                    state.opening.set(None);
                    return;
                }
                if wall.chat.wanted.take() {
                    wall.open_chat(&channels, id);
                } else {
                    start_watch.run(id);
                }
                state.visit_opened(id);
                open_draft.set(String::new());
                state.opening.set(None);
            }
        }
    });
    let _opened_effect = StoredValue::new_local(opened_effect);
    let left_effect = RenderEffect::new({
        let state = state.clone();
        let (order, chats) = (wall.order, wall.chat.only);
        move |_previous: Option<()>| {
            let mut open = order.get();
            open.extend(chats.get());
            state.leave_visits(|id| open.contains(&id));
        }
    });
    let _left_effect = StoredValue::new_local(left_effect);
    let seek_live = UnsyncCallback::new({
        let watch = Rc::clone(&watch);
        move |id: u64| watch.seek_live(id)
    });
    let seek_by = UnsyncCallback::new({
        let watch = Rc::clone(&watch);
        move |(id, delta): (u64, i64)| watch.seek_by(id, delta)
    });
    let seek_to = UnsyncCallback::new({
        let watch = Rc::clone(&watch);
        move |(id, target): (u64, u64)| watch.seek_to(id, target)
    });
    let watch_timer = Rc::new(RefCell::new(None));
    arm_watch(watch, &watch_timer, std::time::Instant::now() + IDLE_TICK);
    let _watch_timer = StoredValue::new_local(watch_timer);

    let view_state = ViewState {
        intents: Rc::clone(&intents),
        mode,
        rail_tab,
        settings: SettingsView::new(),
        narrow,
        now,
        filter,
        draft,
        word_draft,
        once_login,
        once_quality,
        pair_endpoint,
        pair_key,
        pair_code,
        record_dir_edit,
        restore,
        record_dir_draft,
        start_watch,
        open_chat,
        open_channel,
        open_draft,
        play_recording,
        deleting: RwSignal::new_local(None),
        play_vod,
        jump_to,
        wall: wall.clone(),
        remove_stream,
        seek_live,
        seek_by,
        seek_to,
    };

    let _saved = StoredValue::new_local(save_part::tell_when_saved(&state));
    let _raids = StoredValue::new_local(raid::follow_joined(&state, &view_state));

    text_size::follow(state.settings);

    let maximized = window.maximized();
    let fullscreen = window.fullscreen();
    let key_window = window.clone();
    let key_state = state.clone();
    let key_view = view_state.clone();
    let first_window = window.clone();
    let first_state = state.clone();
    let first_view = view_state.clone();
    let clicked = Rc::clone(&view_state.wall.controls.tabbed);
    // Whether any video shows: the page behind it paints nothing then, so the
    // picture under the interface comes through.
    let over_video = Signal::derive_local({
        let playback = view_state.wall.tiles.playback;
        let mode = view_state.mode;
        move || {
            mode.get() == Mode::Watch
                && playback.with(|playback| playback.values().any(Playback::has_picture))
        }
    });
    let toasts = use_toaster();
    let first_toasts = toasts;
    let dismiss = Rc::clone(&intents);
    let install = UnsyncCallback::new({
        let intents = Rc::clone(&intents);
        move |()| match offer.get_untracked() {
            Some(offer) if !offer.installer => crate::notify::open_browser(&offer.page_url),
            _ => {
                intents.send(Request::ApplyUpdate);
            }
        }
    });
    let home_state = state.clone();
    let home_view = view_state.clone();
    let watch_state = state.clone();
    let watch_view = view_state.clone();
    let home_mode = view_state.mode;
    let watch_mode = view_state.mode;
    let delete_state = state.clone();
    let delete_view = view_state.clone();
    let settings_state = state.clone();
    let settings_view = view_state.clone();
    let settings_mode = view_state.mode;

    view! {
        column(
            class = "app",
            class:immersive = move || immersive.get(),
            class:mini = move || mini_on.get(),
            class:chat-open = move || view_state.wall.chat.open.get(),
            class:chat-closed = move || view_state.wall.chat.closed.get(),
            class:controls-idle = move || view_state.wall.controls.idle.get(),
            class:over-video = move || over_video.get(),
            node_ref = app_ref,
            on:pointer_down:capture = move |_| clicked.set(false),
            on:key_down:capture = move |ev: &mut EventCx<'_, events::KeyDown>| {
                if text_size::key(ev, first_state.settings, first_toasts.as_ref()) {
                    ev.stop_immediate_propagation();
                } else if matches!(ev.key, Key::Named(NamedKey::Tab)) {
                    first_view.wall.controls.tabbed.set(true);
                } else if first_view.mode.get_untracked() == Mode::Watch
                    && watch::clicked_control_key(&ev.key, &first_view.wall)
                    && watch::player_key(ev, &first_window, &first_state, &first_view, first_toasts.as_ref())
                {
                    // The handler below is on the same element.
                    ev.stop_immediate_propagation();
                }
            },
            on:key_down = move |ev: &mut EventCx<'_, events::KeyDown>| {
                if matches!(ev.key, Key::Named(NamedKey::Escape))
                    && key_window.fullscreen().get_untracked().is_some()
                {
                    watch::leave_fullscreen(&key_window, &key_view.wall);
                    ev.prevent_default();
                } else if matches!(ev.key, Key::Named(NamedKey::Escape)) && mini_on.get_untracked() {
                    key_view.wall.screen.mini.leave(&key_window);
                    ev.prevent_default();
                } else if key_view.mode.get_untracked() == Mode::Watch
                    && !watch::search_key(ev, &key_window, &key_view.wall)
                {
                    watch::player_key(ev, &key_window, &key_state, &key_view, toasts.as_ref());
                }
            }
        ) {
            TopBar(
                logo_url = logo_url,
                state = state.clone(),
                view = view_state.clone()
            )

            if move || gpu_stuck.get() {
                row(class = "error") {
                    text(class = "error__text") {
                        "The graphics card stopped answering. The videos go on when it does. If they don't, restart Siphon."
                    }
                }
            }
            if move || stand_in.get() != StandIn::No {
                row(class = "error") {
                    text(class = "error__text") {
                        {move || if stand_in.get() == StandIn::Over {
                            "Siphon's Windows swap chain stopped working for a while, and Vulkan stood in. It is back, and resizing is in sync again."
                        } else {
                            "Siphon's Windows swap chain is not working, so it switched to Vulkan. Resizing is out of sync until it is back."
                        }}
                    }
                    spacer()
                    control(
                        class = "btn",
                        tabindex = Focus::Sequential,
                        on:click = move |_| {
                            crate::chain::note_stand_in(StandIn::No);
                            stand_in.set(StandIn::No);
                        }
                    ) {"Dismiss"}
                }
            }
            if move || error_sig.get().is_some() {
                row(class = "error") {
                    text(class = "error__text") {{move || error_sig.get().unwrap_or_default()}}
                    spacer()
                    control(
                        class = "btn",
                        tabindex = Focus::Sequential,
                        on:click = send(&dismiss, Request::ClearError)
                    ) {"Dismiss"}
                }
            }

            if move || offer.get().is_some() {
                row(class = "banner") {
                    text(class = "banner__text") {
                        {move || offer.get().map_or_else(String::new, |update| match update.step {
                            UpdateStep::Offered => format!("Update to {}", update.version),
                            UpdateStep::Downloading(percent) => {
                                format!("Downloading {}: {percent}%", update.version)
                            }
                            UpdateStep::Installing => {
                                format!("Installing {}. Siphon closes and opens again.", update.version)
                            }
                        })}
                    }
                    spacer()
                    if move || offer.get().is_some_and(|offer| offer.step == UpdateStep::Offered) {
                        control(
                            class = "btn btn-dark",
                            tabindex = Focus::Sequential,
                            on:click = move |_| install.run(())
                        ) {
                            {move || if offer.get().is_some_and(|offer| offer.installer) {
                                "Install"
                            } else {
                                "Open release page"
                            }}
                        }
                    }
                }
            }

            if move || home_mode.get() == Mode::Home {
                HomeView(state = home_state.clone(), view = home_view.clone())
            }

            if move || watch_mode.get() == Mode::Watch {
                WatchView(state = watch_state.clone(), view = watch_view.clone())
            }

            if move || settings_mode.get() == Mode::Settings {
                SettingsDesk(state = settings_state.clone(), view = settings_view.clone())
            }

            DeleteRecording(state = delete_state, view = delete_view)

            Show(when = move || !maximized.get() && fullscreen.get().is_none()) {
                Grip(edge = ResizeEdge::North, class = "grip grip--n")
                Grip(edge = ResizeEdge::South, class = "grip grip--s")
                Grip(edge = ResizeEdge::West, class = "grip grip--w")
                Grip(edge = ResizeEdge::East, class = "grip grip--e")
                Grip(edge = ResizeEdge::NorthWest, class = "grip grip--nw")
                Grip(edge = ResizeEdge::NorthEast, class = "grip grip--ne")
                Grip(edge = ResizeEdge::SouthWest, class = "grip grip--sw")
                Grip(edge = ResizeEdge::SouthEast, class = "grip grip--se")
            }
        }
    }
}

/// One edge or corner the window can be resized from.
#[component]
fn Grip(
    /// Which side of the window this is.
    edge: ResizeEdge,
    /// Where it sits, and how large it is.
    class: &'static str,
) -> impl IntoView {
    let window = use_window();
    let cursor = cursor_for(edge);
    view! {
        box(
            class = class,
            on:pointer_down = window.resize_drag_handler(edge),
            on:pointer_enter = {
                let window = window.clone();
                move |_| window.set_cursor(cursor)
            },
            on:pointer_leave = move |_| window.set_cursor(CursorStyle::Default)
        ) {}
    }
}

/// What the pointer should look like over one edge.
const fn cursor_for(edge: ResizeEdge) -> CursorStyle {
    match edge {
        ResizeEdge::North | ResizeEdge::South => CursorStyle::ResizeNorthSouth,
        ResizeEdge::East | ResizeEdge::West => CursorStyle::ResizeEastWest,
        ResizeEdge::NorthWest | ResizeEdge::SouthEast => CursorStyle::ResizeNorthWestSouthEast,
        _ => CursorStyle::ResizeNorthEastSouthWest,
    }
}

/// Truncates to `n` chars with an ellipsis.
fn truncate(text: &str, n: usize) -> String {
    if text.chars().count() <= n {
        text.to_owned()
    } else {
        let mut out: String = text.chars().take(n).collect();
        out.push('…');
        out
    }
}

/// A log line, with the name the channel has now.
fn log_line(
    channels: RwSignal<Rc<Vec<RwSignal<ChannelView, LocalStorage>>>, LocalStorage>,
    entry: &LogEntry,
) -> String {
    let LogEntry {
        source,
        message,
        channel,
        ..
    } = entry;
    channel.map_or_else(
        || format!("[{source}] {message}"),
        |id| {
            format!(
                "[{source}] {}: {message}",
                display_name_for(&channels.get_untracked(), id)
            )
        },
    )
}

/// Enter in a one-line field does what the field's button does.
fn on_enter(ev: &EventCx<'_, events::KeyDown>, run: impl Fn()) {
    if matches!(ev.key, Key::Named(NamedKey::Enter)) && !ev.modifiers.shift() {
        run();
        ev.prevent_default();
    }
}

/// A key handler that runs `run` on Enter.
fn enter(run: &Rc<dyn Fn()>) -> impl Fn(&mut EventCx<'_, events::KeyDown>) + use<> {
    let run = Rc::clone(run);
    move |ev| on_enter(ev, || run())
}

/// A click handler that runs `run`.
fn click(run: &Rc<dyn Fn()>) -> impl Fn(&mut EventCx<'_, events::Click>) + use<> {
    let run = Rc::clone(run);
    move |_| run()
}

/// A click handler that sends one request.
fn send(
    intents: &Rc<IntentSender>,
    request: Request,
) -> impl Fn(&mut EventCx<'_, events::Click>) + use<> {
    let intents = Rc::clone(intents);
    move |_| {
        intents.send(request.clone());
    }
}
