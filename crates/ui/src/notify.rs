//! OS notifications.
//!
//! Two threads reach this module, for different halves of one decision. The
//! daemon publishes stream transitions; [`decide`] turns one into a toast's
//! text (or nothing) from the client's switches, word filter and mute window,
//! and both consumers call it: the window pushes the result into its
//! notification center, and the worker spawned by [`spawn_worker`] raises the
//! OS toast. Daemon `impossible:` log entries toast through the same worker
//! ([`decide_impossible`]): a state Twitch is not supposed to produce is
//! worth interrupting for, on top of the log-panel entry it already gets.
//!
//! The toast cannot live on the window thread. A window hidden in the tray
//! draws no frames, and the reactive task that drains daemon events is only
//! polled by a frame's flush — so a toast raised there waits for the window to
//! be shown again, which is exactly when nobody needs one. The worker thread
//! above is fed clones of the same `StreamEvent`s by the RPC worker, before
//! the events queue can fill behind a hidden window.
//!
//! The image is a local file this client cached from the avatar's content id,
//! so nothing is downloaded here.

#[cfg(windows)]
use siphon_shared::few::FewMap;
use siphon_shared::riffle::ChatMessageView;
use siphon_shared::riffle::LogEntry;
use siphon_shared::riffle::LogLevel;
use siphon_shared::riffle::StreamEvent;
use siphon_shared::riffle::StreamEventKind;
use siphon_shared::riffle::UpdateView;
use siphon_shared::settings::ClientSettings;
#[cfg(windows)]
use siphon_shared::settings::OpenIn;

#[cfg(windows)]
use crate::tray::TrayAction;

/// How many undecided transitions the worker may hold. Live edges are rare
/// and a burst is a channel flapping, so a full queue drops the newest rather
/// than delaying the RPC worker: a toast is best-effort, the state update
/// behind it is not.
#[cfg(windows)]
const WORKER_QUEUE: usize = 64;

/// Whether the post-stream mute is still running at `now_ms`.
fn is_muted(muted_at: i64, now_ms: i64, secs: u64) -> bool {
    let window = i64::try_from(secs).unwrap_or(i64::MAX).saturating_mul(1000);
    now_ms.saturating_sub(muted_at) < window
}

/// Whether `title` contains one of `words`, whatever the case of either.
fn is_filtered(title: &str, words: &[String]) -> bool {
    let title = title.to_lowercase();
    words
        .iter()
        .any(|word| !word.is_empty() && title.contains(&word.to_lowercase()))
}

/// The toast one transition becomes, or `None` when this client does not want
/// one for it: the per-channel switches, the global title switch, the word
/// filter and the mute window after a stream-down all live here, so the
/// window's notification center and the OS toast agree by construction.
///
/// `muted_at` is when the channel last went offline, as each consumer tracks
/// it from the same event stream; `None` has never been seen to go offline.
pub fn decide(
    settings: &ClientSettings,
    event: &StreamEvent,
    muted_at: Option<i64>,
) -> Option<(String, String)> {
    let prefs = settings.channel(event.view.id);
    let policy = &settings.notifications;
    match event.kind {
        StreamEventKind::Offline => None,
        StreamEventKind::Live => {
            if !prefs.notify_live {
                return None;
            }
            let body = match (event.view.game.as_deref(), event.view.title.as_deref()) {
                (Some(game), Some(title)) => format!("{title} · {game}"),
                (Some(game), None) => game.to_owned(),
                (None, Some(title)) => title.to_owned(),
                (None, None) => String::new(),
            };
            Some((format!("[{}] is LIVE", event.view.display_name), body))
        }
        StreamEventKind::Title | StreamEventKind::Game => {
            // Title churn mid-broadcast is noise, and so is the minutes
            // after a stream ends; a restream is a `Live` event and always
            // gets through.
            if !policy.title_changes || !prefs.notify_titles || event.view.live {
                return None;
            }
            if muted_at
                .is_some_and(|at| is_muted(at, event.at_ms, policy.mute_after_stream_down_secs))
            {
                return None;
            }
            let is_title = event.kind == StreamEventKind::Title;
            let (what, value) = if is_title {
                ("title", event.view.title.clone().unwrap_or_default())
            } else {
                ("game", event.view.game.clone().unwrap_or_default())
            };
            if is_title && is_filtered(&value, &policy.filtered_words) {
                return None;
            }
            let body = event
                .previous
                .clone()
                .filter(|old| !old.is_empty())
                .map_or_else(|| value.clone(), |old| format!("{old} → {value}"));
            Some((
                format!("[{}] {what} changed", event.view.display_name),
                body,
            ))
        }
    }
}

/// One thing the toast worker may raise an OS toast for: a stream
/// transition the window also records in its notification center, or a
/// daemon `impossible:` log entry, which the window only files in its log
/// panel — the toast is how it interrupts when the window is in the tray.
// The fields are read only by the Windows toast thread (`spawn_worker`);
// on other platforms the channel type exists but carries nothing.
#[allow(dead_code)]
pub enum NotifyEvent {
    Stream(StreamEvent),
    Impossible(LogEntry),
    Update(UpdateView),
    Mention {
        message: Box<ChatMessageView>,
        room: Room,
    },
}

/// The channel whose chat a mention is in.
#[derive(Clone)]
#[allow(dead_code)]
pub struct Room {
    pub login: String,
    pub display_name: String,
}

/// How old a mention may be to notify. A room's history comes in when it is
/// opened, with mentions somebody has seen elsewhere.
const MENTION_AGE_MS: i64 = 60_000;

/// The notification a chat message becomes, or `None` when it is not a new
/// mention.
pub fn decide_mention(
    settings: &ClientSettings,
    message: &ChatMessageView,
    channel: &str,
    now_ms: i64,
) -> Option<(String, String)> {
    let hidden = message.deleted || settings.chat.hide_blocked && message.sender.blocked;
    let wanted = message.mention && !hidden && settings.notifications.mentions;
    (wanted && now_ms - message.sent_at_ms < MENTION_AGE_MS).then(|| {
        (
            format!("[{channel}] {}", message.sender.display_name),
            message.text.clone(),
        )
    })
}

/// The notification a new version becomes.
pub fn update_notice(offer: &UpdateView) -> (String, String) {
    let body = if offer.installer {
        "Open Siphon to install it."
    } else {
        "Open Siphon to get to its release page."
    };
    (format!("Siphon {} is out", offer.version), body.to_owned())
}

/// Whether the person is in this program right now: the window shows a mention
/// itself.
#[cfg(windows)]
fn in_front() -> bool {
    use windows_sys::Win32::UI::WindowsAndMessaging::GetForegroundWindow;
    use windows_sys::Win32::UI::WindowsAndMessaging::GetWindowThreadProcessId;

    let mut process = 0;
    // SAFETY: both only read; a window that closed in between, or none at all,
    // leaves the process id at zero.
    unsafe {
        GetWindowThreadProcessId(GetForegroundWindow(), &raw mut process);
    }
    process == std::process::id()
}

/// Whether a daemon log entry is an `impossible:` — an error-level line
/// carrying the prefix both impossible helpers (`hermes` and `gql`) stamp.
pub fn is_impossible(entry: &LogEntry) -> bool {
    entry.level == LogLevel::Error && entry.message.starts_with("impossible:")
}

/// Starts the toast thread and returns the sender the RPC worker clones
/// transitions into. `None` when the thread could not start: the window's
/// notification center still records every transition, only the OS toast is
/// lost.
///
/// Settings are re-read from `ui.json` per transition rather than shared with
/// the window's signal: the file is written on every switch change, it is
/// small, and transitions are rare. The mute window is this thread's own,
/// fed by the same `Offline` events the window sees.
#[cfg(windows)]
pub fn spawn_worker() -> Option<kanal::Sender<NotifyEvent>> {
    let (tx, rx) = kanal::bounded::<NotifyEvent>(WORKER_QUEUE);
    let started = std::thread::Builder::new()
        .name("notify".to_owned())
        .spawn(move || {
            let apartment = init_apartment();
            let mut muted: FewMap<u64, i64> = FewMap::new();
            // The daemon repeats its offer, also after a restart, and a version
            // gets one notification.
            let offered_path = siphon_shared::riffle::state_dir(crate::service::APP_ID)
                .join("update-notified.json");
            let mut offered = siphon_shared::store::read::<String>(&offered_path)
                .ok()
                .flatten();
            while let Ok(event) = rx.recv() {
                match event {
                    NotifyEvent::Stream(event) => {
                        if event.kind == StreamEventKind::Offline {
                            muted.insert(event.view.id, event.at_ms);
                            continue;
                        }
                        let settings = siphon_shared::settings::load(crate::service::APP_ID);
                        let Some((summary, body)) =
                            decide(&settings, &event, muted.get(&event.view.id).copied())
                        else {
                            continue;
                        };
                        let image = event.view.avatar.and_then(crate::pictures::file);
                        show(
                            &summary,
                            &body,
                            settings.notifications.sound && settings.channel(event.view.id).sound,
                            image.as_deref(),
                            Some(Click::Channel {
                                login: event.view.login,
                                action: TrayAction::Watch(event.view.id),
                            }),
                        );
                    }
                    NotifyEvent::Mention { message, room } => {
                        let settings = siphon_shared::settings::load(crate::service::APP_ID);
                        let now = crate::format::now_ms();
                        if !in_front()
                            && let Some((summary, body)) =
                                decide_mention(&settings, &message, &room.display_name, now)
                        {
                            show(
                                &summary,
                                &body,
                                settings.notifications.sound
                                    && settings.channel(message.channel).sound,
                                None,
                                Some(Click::Channel {
                                    login: room.login,
                                    action: TrayAction::Chat(message.channel),
                                }),
                            );
                        }
                    }
                    NotifyEvent::Update(offer) => {
                        if offered.as_ref() == Some(&offer.version) {
                            continue;
                        }
                        let settings = siphon_shared::settings::load(crate::service::APP_ID);
                        let (summary, body) = update_notice(&offer);
                        show(
                            &summary,
                            &body,
                            settings.notifications.sound,
                            None,
                            Some(Click::Window),
                        );
                        if let Err(error) =
                            siphon_shared::store::write(&offered_path, &offer.version)
                        {
                            tracing::warn!(target: "notify", "could not save the version: {error}");
                        }
                        offered = Some(offer.version);
                    }
                    NotifyEvent::Impossible(entry) => {
                        let settings = siphon_shared::settings::load(crate::service::APP_ID);
                        // No other switch: nobody asked for these.
                        show(
                            "Siphon: impossible state",
                            &entry.message,
                            settings.notifications.sound,
                            None,
                            None,
                        );
                    }
                }
            }
            if apartment {
                // SAFETY: paired with the successful `CoInitializeEx` above on
                // this thread; COM is uninitialized exactly once, here.
                unsafe {
                    windows_sys::Win32::System::Com::CoUninitialize();
                }
            }
        });
    match started {
        Ok(_) => Some(tx),
        Err(error) => {
            tracing::warn!(target: "notify", "could not start the notification thread: {error}");
            None
        }
    }
}

/// Puts this thread in an MTA so its WinRT calls can create their objects:
/// `tauri-winrt-notification` initializes no apartment of its own, and the
/// window thread's initialization does not carry to a thread this process
/// spawned itself. Returns whether the thread now owns an initialization the
/// caller must release.
#[cfg(windows)]
fn init_apartment() -> bool {
    use windows_sys::Win32::System::Com::COINIT_MULTITHREADED;
    use windows_sys::Win32::System::Com::CoInitializeEx;

    // SAFETY: a null reserved parameter and an MTA request are the documented
    // call; the result is checked before anything assumes an apartment.
    let result = unsafe { CoInitializeEx(std::ptr::null(), COINIT_MULTITHREADED as u32) };
    // S_OK (0) and S_FALSE (1, already initialized here) both leave this
    // thread owning one initialization. RPC_E_CHANGED_MODE (0x8001_0106) means
    // the thread already runs an incompatible apartment — impossible on a
    // thread spawned for this alone, but a toast beats a silent failure, so
    // the caller still tries and lets `show` report what happens.
    match result {
        0 | 1 => true,
        code => {
            tracing::warn!(target: "notify", "CoInitializeEx(MTA) returned {code:#010x}");
            false
        }
    }
}

/// `AppUserModelId` the toasts are shown under; registered per user on startup
/// so the banner shows this app instead of the PowerShell fallback.
#[cfg(windows)]
const AUMID: &str = if siphon_shared::riffle::DEBUG_ID {
    "twitch-siphon-dev"
} else {
    "twitch-siphon"
};

/// The tray's icon, written to disk for the toast registration.
#[cfg(windows)]
static ICON_PNG: &[u8] = include_bytes!("../icons/icon.png");

/// Registers the per-user AUMID so Windows attributes the toast to us.
#[cfg(windows)]
pub fn register_aumid() {
    let icon_path = std::env::temp_dir().join(format!("{AUMID}-icon.png"));
    if let Err(error) = std::fs::write(&icon_path, ICON_PNG) {
        tracing::info!(target: "notify", "failed to write notification icon: {error}");
        return;
    }
    let result = winreg::RegKey::predef(winreg::enums::HKEY_CURRENT_USER)
        .create_subkey(format!("Software\\Classes\\AppUserModelId\\{AUMID}"))
        .and_then(|(key, _)| {
            key.set_value("DisplayName", &siphon_shared::riffle::APP_NAME)?;
            key.set_value("IconUri", &icon_path.as_os_str())
        });
    if let Err(error) = result {
        tracing::info!(target: "notify", "failed to register aumid: {error}");
    }
}

/// What a click on a toast opens.
#[cfg(windows)]
enum Click {
    Channel {
        /// The channel's page, when it opens on Twitch.
        login: String,
        /// What the window does, when it opens in Siphon.
        action: TrayAction,
    },
    /// Siphon's window, as it was.
    Window,
}

#[cfg(windows)]
impl Click {
    /// Goes where the settings say now: a toast can wait for its click.
    fn open(&self) {
        let Self::Channel { login, action } = self else {
            crate::tray::dispatch(TrayAction::Show);
            return;
        };
        let settings = siphon_shared::settings::load(crate::service::APP_ID);
        match settings.notifications.open_in {
            OpenIn::Twitch => open_url(&format!("https://www.twitch.tv/{login}")),
            OpenIn::Siphon => crate::tray::dispatch(*action),
        }
    }
}

/// Shows one toast. `image` is a local path.
#[cfg(windows)]
fn show(summary: &str, body: &str, sound: bool, image: Option<&str>, click: Option<Click>) {
    use tauri_winrt_notification::Duration;
    use tauri_winrt_notification::Sound;
    use tauri_winrt_notification::Toast;

    tracing::info!(target: "notify", "showing notification: {summary} | {body}");
    let mut toast = Toast::new(AUMID)
        .title(summary)
        .text2(body)
        .duration(Duration::Long)
        .sound(if sound { Some(Sound::Default) } else { None });
    if let Some(image) = image {
        toast = toast.image(std::path::Path::new(image), "");
    }
    if let Some(click) = click {
        toast = toast.add_button("Open", "open").on_activated(move |_| {
            click.open();
            Ok(())
        });
    }
    if let Err(error) = toast.show() {
        tracing::warn!(target: "notify", "failed to show notification: {error}");
    }
}

#[cfg(windows)]
fn open_url(url: &str) {
    if !shell_open(url) {
        tracing::warn!(target: "notify", "the shell could not open the browser");
    }
}

/// Text as the NUL-terminated UTF-16 the Windows API takes.
#[cfg(windows)]
pub fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Opens a file or an address with whatever the shell associates with it, and
/// returns whether it could.
///
/// `ShellExecute`, not `cmd /C start`: spawning cmd allocates a console that
/// flashes on screen for a beat (conhost), and cmd would also split a URL
/// containing `&`.
#[cfg(windows)]
pub fn shell_open(target: &str) -> bool {
    use windows_sys::Win32::UI::Shell::ShellExecuteW;
    use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

    let operation = wide("open");
    let file = wide(target);
    // SAFETY: both strings are nul-terminated and outlive the call; the
    // shell resolves `open` itself and needs no owning window.
    let result = unsafe {
        ShellExecuteW(
            core::ptr::null_mut(),
            operation.as_ptr(),
            file.as_ptr(),
            core::ptr::null(),
            core::ptr::null(),
            SW_SHOWNORMAL,
        )
    };
    // ShellExecute returns a value <= 32 when it fails.
    result as isize > 32
}

/// Opens a folder in the file manager. Best effort.
pub fn open_folder(folder: &std::path::Path) {
    #[cfg(windows)]
    let opened = shell_open(&folder.to_string_lossy());
    #[cfg(not(windows))]
    let opened = std::process::Command::new(if cfg!(target_os = "macos") {
        "open"
    } else {
        "xdg-open"
    })
    .arg(folder)
    .spawn()
    .is_ok();
    if !opened {
        tracing::warn!(target: "ui", "could not open {folder:?}");
    }
}

/// Opens a page in the default browser of this machine, even when the daemon
/// that named it is remote. Best effort.
pub fn open_browser(url: &str) {
    #[cfg(windows)]
    open_url(url);
    #[cfg(target_os = "linux")]
    {
        let _ = std::process::Command::new("xdg-open").arg(url).spawn();
    }
    #[cfg(target_os = "macos")]
    {
        let _ = std::process::Command::new("open").arg(url).spawn();
    }
    #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
    let _ = url;
    tracing::info!(target: "notify", "opening {url} in the browser");
}

#[cfg(test)]
mod tests {
    use siphon_shared::riffle::ChannelView;
    use siphon_shared::settings::ChannelPrefs;

    use super::*;

    fn view(live: bool) -> Box<ChannelView> {
        Box::new(ChannelView {
            id: 7,
            followed: true,
            login: "someone".to_owned(),
            display_name: "Someone".to_owned(),
            chat_color: siphon_shared::riffle::ChatColor::Twitch(0x00ff_ffff),
            avatar: None,
            live,
            title: Some("new title".to_owned()),
            game: Some("Some Game".to_owned()),
            viewers: None,
            collaboration_viewers: None,
            stream_start_ms: None,
            last_live_ms: None,
            stream_id: None,
            error: None,
            missing: false,
            record: false,
            points: None,
        })
    }

    fn event(kind: StreamEventKind, live: bool) -> StreamEvent {
        StreamEvent {
            kind,
            at_ms: 1_000_000,
            previous: Some("old title".to_owned()),
            view: view(live),
        }
    }

    #[test]
    fn a_live_edge_notifies_unless_the_channel_opted_out() {
        let settings = ClientSettings::default();
        let shown = decide(&settings, &event(StreamEventKind::Live, true), None)
            .expect("a live edge with defaults on");
        assert_eq!(shown.0, "[Someone] is LIVE");
        assert_eq!(shown.1, "new title · Some Game");

        let mut opted_out = ClientSettings::default();
        opted_out.set_channel(
            7,
            ChannelPrefs {
                notify_live: false,
                ..ChannelPrefs::default()
            },
        );
        assert!(
            decide(&opted_out, &event(StreamEventKind::Live, true), None).is_none(),
            "the per-channel live switch silences the edge"
        );
    }

    #[test]
    fn a_title_change_while_live_is_not_a_toast() {
        let settings = ClientSettings::default();
        assert!(
            decide(&settings, &event(StreamEventKind::Title, true), None).is_none(),
            "mid-broadcast title churn stays quiet by policy"
        );
        let shown = decide(&settings, &event(StreamEventKind::Title, false), None)
            .expect("an offline retitle with defaults on");
        assert_eq!(shown.0, "[Someone] title changed");
        assert_eq!(shown.1, "old title → new title");
    }

    #[test]
    fn the_mute_window_and_the_word_filter_hold_title_toasts_back() {
        let settings = ClientSettings::default();
        let retitle = event(StreamEventKind::Title, false);
        assert!(
            decide(&settings, &retitle, Some(retitle.at_ms - 1_000)).is_none(),
            "one second after stream-down is inside the mute window"
        );
        assert!(
            decide(&settings, &retitle, Some(retitle.at_ms - 3_600_000)).is_some(),
            "an hour after stream-down the mute has expired"
        );

        let mut filtered = ClientSettings::default();
        filtered.notifications.filtered_words = vec!["new title".to_owned()];
        assert!(
            decide(&filtered, &retitle, None).is_none(),
            "a title carrying a filtered word is not notified"
        );
    }

    #[test]
    fn a_filtered_word_matches_in_any_case_and_script() {
        let words = ["розыгрыш".to_owned(), "über".to_owned()];
        assert!(is_filtered("Большой РОЗЫГРЫШ сегодня", &words));
        assert!(is_filtered("ÜBER drops", &words));
        assert!(!is_filtered("just chatting", &words));
        assert!(!is_filtered("anything", &[String::new()]));
    }

    #[test]
    fn offline_is_never_a_toast() {
        let settings = ClientSettings::default();
        assert!(decide(&settings, &event(StreamEventKind::Offline, false), None).is_none());
    }

    fn log_entry(level: LogLevel, message: &str) -> LogEntry {
        LogEntry {
            seq: 1,
            at_ms: 1_000_000,
            level,
            source: siphon_shared::riffle::LogSource::Hermes,
            message: message.to_owned(),
            channel: None,
            stream_id: None,
        }
    }

    #[test]
    fn every_impossible_toasts_but_nothing_else_does() {
        let impossible = "impossible: reconnect message without a url";
        assert!(is_impossible(&log_entry(LogLevel::Error, impossible)));
        // The prefix alone is not enough, nor is the level alone: both
        // daemon impossible helpers stamp error + prefix together.
        assert!(!is_impossible(&log_entry(LogLevel::Info, impossible)));
        assert!(!is_impossible(&log_entry(
            LogLevel::Error,
            "disconnected from Twitch"
        )));
    }
}
