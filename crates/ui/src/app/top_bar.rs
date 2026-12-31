//! The bar at the top of the window, with the account in it.

use std::cell::RefCell;
use std::rc::Rc;
use std::time::Duration;

use siphon_shared::riffle::APP_NAME;
use siphon_shared::riffle::ConnHealth;
use siphon_shared::riffle::LoginPhase;
use siphon_shared::riffle::Request;
use zgui::platform::ClipboardKind;
use zgui::prelude::*;
use zgui::reactive::LocalStorage;
use zgui::reactive::RenderEffect;
use zgui::reactive::Signal;
use zgui::reactive::StoredValue;
use zgui::runtime::use_clipboard;
use zgui::runtime::use_window;
use zgui::view::TimeoutHandle;
use zgui::view::set_timeout;
use zgui_ui::prelude::*;

use super::Mode;
use super::RailTab;
use super::ViewState;
#[cfg(windows)]
use super::hide_to_tray;
use super::icons::ICON_CHECK;
use super::icons::ICON_CLOSE;
use super::icons::ICON_COPY;
use super::icons::ICON_MAXIMIZE;
use super::icons::ICON_MINIMIZE;
use super::icons::ICON_RESTORE;
use super::rail::recording_count;
use super::send;
use super::tabs::Tab;
use super::tabs::TabBarProps;
use super::watch::ChannelsButtonProps;
use super::watch::WallActionsProps;
use crate::riffle::UiState;

/// The Twitch account as the top bar and the Settings page both show it.
pub(super) struct AccountSignals {
    pub(super) login: Signal<Option<String>, LocalStorage>,
    pub(super) signed_in: Signal<bool, LocalStorage>,
    pub(super) phase: Signal<LoginPhase, LocalStorage>,
    pub(super) pending: Signal<bool, LocalStorage>,
    pub(super) authorizing: Signal<bool, LocalStorage>,
    pub(super) login_again: Signal<bool, LocalStorage>,
    pub(super) login_label: Signal<&'static str, LocalStorage>,
    pub(super) avatar_path: Signal<Option<String>, LocalStorage>,
    pub(super) initial: Signal<String, LocalStorage>,
}

impl AccountSignals {
    pub(super) fn new(state: &UiState) -> Self {
        let auth = state.auth;
        let config = state.config;
        let avatars = state.pictures;
        // The auth view is authoritative (it follows the credential); the
        // cached config account is the fallback name when a snapshot has not
        // overtaken it yet, e.g. the identity behind "log in again".
        let login = Signal::derive_local(move || {
            auth.with(|auth| auth.account.as_ref().map(|account| account.login.clone()))
                .or_else(|| {
                    config
                        .with(|config| config.account.as_ref().map(|account| account.login.clone()))
                })
        });
        let login_again = Signal::derive_local(move || auth.with(|auth| auth.login_again));
        Self {
            login,
            signed_in: Signal::derive_local(move || auth.with(|auth| auth.account.is_some())),
            phase: Signal::derive_local(move || auth.with(|auth| auth.phase.clone())),
            pending: Signal::derive_local(move || {
                auth.with(|auth| matches!(auth.phase, LoginPhase::Pending { .. }))
            }),
            authorizing: Signal::derive_local(move || {
                auth.with(|auth| matches!(auth.phase, LoginPhase::Authorizing))
            }),
            login_again,
            login_label: Signal::derive_local(move || {
                if login_again.get() {
                    "Log in again"
                } else {
                    "Log in"
                }
            }),
            avatar_path: Signal::derive_local(move || {
                let id = auth
                    .with(|auth| auth.account.as_ref().and_then(|account| account.avatar))
                    .or_else(|| {
                        config.with(|config| {
                            config.account.as_ref().and_then(|account| account.avatar)
                        })
                    })?;
                avatars.path(id)
            }),
            initial: Signal::derive_local(move || {
                login
                    .get()
                    .and_then(|login| login.chars().next())
                    .map_or_else(|| "?".to_owned(), |first| first.to_uppercase().collect())
            }),
        }
    }
}

/// How long the check mark stays on the code after it was copied.
const COPIED_REST: Duration = Duration::from_millis(1500);

/// The code to approve on Twitch. A click anywhere on it copies it.
pub(super) fn login_code(phase: Signal<LoginPhase, LocalStorage>) -> impl IntoView {
    let window = use_window();
    let clipboard = use_clipboard();
    let code = Signal::derive_local(move || match phase.get() {
        LoginPhase::Pending { user_code, .. } => user_code,
        _ => String::new(),
    });
    let copied = RwSignal::new_local(false);
    let rest = StoredValue::new_local(None::<TimeoutHandle>);
    view! {
        control(
            class = "btn login-code",
            class:copied = move || copied.get(),
            tabindex = Focus::Sequential,
            a11y:label = move || if copied.get() { "Code copied" } else { "Copy code" },
            on:pointer_down = window.no_drag_handler(),
            on:click = move |_| {
                clipboard.set_text(ClipboardKind::Standard, code.get_untracked());
                copied.set(true);
                rest.set_value(Some(set_timeout(COPIED_REST, move || copied.set(false))));
            }
        ) {
            text(class = "login-code__text") {{move || code.get()}}
            box(class = "login-code__mark") {
                vector(class = "icon login-code__copy", prop:svg = ICON_COPY)
                vector(class = "icon login-code__check", prop:svg = ICON_CHECK)
            }
        }
    }
}

#[component]
#[allow(
    clippy::needless_pass_by_value,
    clippy::redundant_clone,
    clippy::too_many_lines
)]
pub(super) fn TopBar(logo_url: String, state: UiState, view: ViewState) -> impl IntoView {
    let window = use_window();
    let move_drag = window.move_drag_handler();
    let no_drag = window.no_drag_handler();
    let conn = state.conn;
    let pipelines = state.pipelines;
    let mode = view.mode;
    let maximized = window.maximized();
    let wall_state = state.clone();
    let wall_view = view.clone();
    let page_state = state.clone();
    let page_view = view.clone();

    // The connection is shown only while there is none.
    let connecting = Signal::derive_local(move || matches!(conn.get(), ConnHealth::Connecting));
    let recordings = Signal::derive_local(move || recording_count(&pipelines.get()));
    let rail_tab = view.rail_tab;
    let settings = view.settings;
    let auth = state.auth;
    let AccountSignals {
        login: account,
        signed_in,
        phase: login_phase,
        pending,
        authorizing,
        login_label,
        avatar_path: account_avatar_path,
        initial: account_initial,
        ..
    } = AccountSignals::new(&state);
    let account_label = Signal::derive_local(move || account.get().unwrap_or_default());
    // Open the verification page once per pending code, whichever surface
    // the user is looking at; the panels' "Open browser again" covers a
    // closed tab.
    let opened_uri = Rc::new(RefCell::new(String::new()));
    let browser_effect = RenderEffect::new({
        let opened_uri = Rc::clone(&opened_uri);
        move |_previous: Option<()>| {
            if let LoginPhase::Pending {
                verification_uri, ..
            } = &auth.with(|auth| auth.phase.clone())
                && *opened_uri.borrow() != *verification_uri
            {
                opened_uri.borrow_mut().clone_from(verification_uri);
                crate::notify::open_browser(verification_uri);
            }
        }
    });
    let _browser_effect = StoredValue::new_local(browser_effect);
    let intents = Rc::clone(&view.intents);
    let cancel_intents = Rc::clone(&intents);
    let login_intents = Rc::clone(&intents);

    let minimize = {
        let window = window.clone();
        move |_: &mut EventCx<'_, events::Click>| window.minimize()
    };
    let toggle_maximize = {
        let window = window.clone();
        move |_: &mut EventCx<'_, events::Click>| window.toggle_maximized()
    };
    let close = {
        let window = window.clone();
        move |_: &mut EventCx<'_, events::Click>| {
            #[cfg(windows)]
            hide_to_tray(&window);
            #[cfg(not(windows))]
            {
                // No tray here: closing the window is quitting, so the
                // daemon goes down first (see tray Quit on Windows).
                crate::service::stop();
                window.close();
            }
        }
    };

    view! {
        row(class = "topbar", on:pointer_down = move_drag) {
            row(class = "topbar-left") {
                row(class = "brand") {
                    image(class = "logo-img", src = Some(logo_url))
                    text(class = "brand-name") {{APP_NAME}}
                }
                if move || mode.get() == Mode::Watch {
                    ChannelsButton(state = page_state.clone(), view = page_view.clone())
                }
                if move || connecting.get() {
                    row(class = "topbar-conn", a11y:label = "Connecting to the daemon or to Twitch") {
                        box(class = "status-dot") {}
                        text(class = "bar-label") {"Connecting…"}
                    }
                }
                if move || { recordings.get() > 0 } {
                    control(
                        class = "topbar-rec",
                        tabindex = Focus::Sequential,
                        a11y:label = "Show the recordings",
                        on:pointer_down = no_drag,
                        on:click = move |_| {
                            rail_tab.set(RailTab::Recordings);
                            mode.set(Mode::Home);
                        }
                    ) {
                        box(class = "topbar-rec__dot") {}
                        text {{move || recordings.get().to_string()}}
                        text(class = "bar-label") {"recording"}
                    }
                }
            }

            TabBar(
                class = "seg",
                tab_class = "seg-btn",
                label = "Mode",
                tabs = vec![
                    Tab::new(|| "Home".to_owned(), mode, Mode::Home),
                    Tab::new(|| "Watch".to_owned(), mode, Mode::Watch),
                    Tab::new(|| "Settings".to_owned(), mode, Mode::Settings),
                ]
            )

            row(class = "topbar-right") {
                if move || mode.get() == Mode::Watch {
                    WallActions(state = wall_state.clone(), view = wall_view.clone())
                }
                row(class = "account-group") {
                    if move || pending.get() {
                        {login_code(login_phase)}
                    }
                    if move || authorizing.get() {
                        text(class = "account-note") {"Signing in…"}
                    }
                    if move || signed_in.get() {
                        Tooltip {
                            TooltipTrigger {
                                control(
                                    class = "account-avatar",
                                    tabindex = Focus::Sequential,
                                    a11y:label = move || format!("Signed in as {}", account_label.get()),
                                    on:pointer_down = no_drag,
                                    on:click = move |_| {
                                        settings.open_account();
                                        mode.set(Mode::Settings);
                                    }
                                ) {
                                    if move || account_avatar_path.get().is_some() {
                                        image(class = "avatar-img", src = move || account_avatar_path.get())
                                    } else {
                                        text {{move || account_initial.get()}}
                                    }
                                }
                            }
                            TooltipContent {{move || account_label.get()}}
                        }
                    }
                    if move || pending.get() {
                        control(
                            class = "btn",
                            tabindex = Focus::Sequential,
                            on:pointer_down = no_drag,
                            on:click = send(&cancel_intents, Request::LoginCancel)
                        ) {"Cancel"}
                    }
                    if move || !pending.get() && !authorizing.get() && !signed_in.get() {
                        control(
                            class = "btn",
                            tabindex = Focus::Sequential,
                            on:pointer_down = no_drag,
                            on:click = send(&login_intents, Request::LoginStart)
                        ) {{move || login_label.get()}}
                    }
                }
                row(class = "caption-btns") {
                    control(
                        class = "caption-btn",
                        tabindex = Focus::Sequential,
                        a11y:label = "Minimize",
                        on:pointer_down = no_drag,
                        on:click = minimize
                    ) {
                        vector(class = "caption-glyph", prop:svg = ICON_MINIMIZE)
                    }
                    control(
                        class = "caption-btn",
                        class:is-maximized = move || maximized.get(),
                        tabindex = Focus::Sequential,
                        a11y:label = "Maximize",
                        on:pointer_down = no_drag,
                        on:click = toggle_maximize
                    ) {
                        vector(class = "caption-glyph glyph-max", prop:svg = ICON_MAXIMIZE)
                        vector(class = "caption-glyph glyph-restore", prop:svg = ICON_RESTORE)
                    }
                    control(
                        class = "caption-btn caption-close",
                        tabindex = Focus::Sequential,
                        a11y:label = "Close",
                        on:pointer_down = no_drag,
                        on:click = close
                    ) {
                        vector(class = "caption-glyph", prop:svg = ICON_CLOSE)
                    }
                }
            }
        }
    }
}

pub(super) const fn conn_label(conn: ConnHealth) -> &'static str {
    match conn {
        ConnHealth::Connected => "connected",
        ConnHealth::Connecting => "connecting…",
        ConnHealth::NoChannels => "no channels",
    }
}
