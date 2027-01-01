//! The Home page: the list of channels.

use std::rc::Rc;
use std::time::Duration;

use siphon_shared::riffle::ChannelRules;
use siphon_shared::riffle::ChannelView;
use siphon_shared::riffle::Config;
use siphon_shared::riffle::PipelineView;
use siphon_shared::riffle::Request;
use zgui::prelude::*;
use zgui::reactive::LocalStorage;
use zgui::reactive::RwSignal;
use zgui::reactive::Signal;
use zgui::reactive::UnsyncCallback;
use zgui::vocab::Key;
use zgui::vocab::NamedKey;
use zgui_ui::prelude::*;

use super::Mode;
use super::RailTab;
use super::ViewState;
use super::channels::ChannelAvatarProps;
use super::channels::channel_display_name;
use super::chat::format_balance;
use super::click;
use super::colors::chat_css_color;
use super::drops;
use super::drops::DropsPanelProps;
use super::enter;
use super::icons::ICON_PIN;
use super::icons::ICON_PIN_FILLED;
use super::icons::ICON_PIN_SMALL;
use super::icons::ICON_PLAY;
use super::rail::NotificationsPanelProps;
use super::rail::RecordingsPanelProps;
use super::rail::pipeline_error;
use super::rail::recording_keys;
use super::settings_page;
use super::tabs::Tab;
use super::tabs::TabBarProps;
use crate::format::format_ago;
use crate::format::format_count;
use crate::format::format_uptime;
use crate::riffle::UiState;
use crate::riffle::followed_rows;

#[component]
pub(super) fn ListThumb() -> impl IntoView {
    let context = ScrollAreaContext::current();
    let element = NodeRef::new();
    let metrics = Signal::derive_local(move || {
        let position = context?.position();
        let scale = element.scale();
        let scale = if scale > 0.0 { scale } else { 1.0 };
        let extent = position.content_size.height.0 / scale;
        let viewport = position.scrollport.height.0 / scale;
        let offset = position.offset.y.0 / scale;
        (extent > viewport + 0.5).then(|| {
            let height = (viewport * viewport / extent).max(24.0);
            let top = offset / (extent - viewport) * (viewport - height);
            (top, height)
        })
    });
    view! {
        box(
            node_ref = element,
            class = "list-thumb",
            class:hidden = move || metrics.get().is_none(),
            a11y:hidden = true,
            style:top = move || metrics.get().map(|(top, _)| format!("{top:.1}px")),
            style:height = move || metrics.get().map(|(_, height)| format!("{height:.1}px")),
        )
    }
}

#[component]
#[allow(
    clippy::needless_pass_by_value,
    clippy::redundant_clone,
    clippy::too_many_lines
)]
pub(super) fn HomeView(state: UiState, view: ViewState) -> impl IntoView {
    let channels = state.channels;
    let pending = state.pending;
    let count_note = Signal::derive_local(move || {
        let list = followed_rows(channels);
        let live = list.iter().filter(|row| row.with(|c| c.live)).count();
        let total = list.len() + pending.get().len();
        format!("{live} live · {total} total")
    });
    let add_login: Rc<dyn Fn()> = {
        let intents = Rc::clone(&view.intents);
        let draft = view.draft;
        Rc::new(move || {
            let login = draft
                .get_untracked()
                .trim()
                .trim_start_matches('@')
                .to_owned();
            if login.is_empty() {
                return;
            }
            intents.send(Request::AddLogin { login });
            draft.set(String::new());
        })
    };
    let clamp_login = UnsyncCallback::new({
        let draft = view.draft;
        move |value: String| {
            if value.chars().count() > 25 {
                draft.set(value.chars().take(25).collect());
            }
        }
    });

    let filter = view.filter;
    let draft = view.draft;
    let rail_tab = view.rail_tab;
    let drops = state.drops;
    let drops_state = state.clone();
    let drops_view = view.clone();
    let row_state = state.clone();
    let row_view = view.clone();
    let recordings_state = state.clone();
    let recordings_view = view.clone();
    let notifications_state = state.clone();
    let notifications_view = view.clone();

    view! {
        column(class = "home-view") {
            column(class = "home-wrap") {
                row(class = "home-grid") {
                    column(class = "panel channels-panel") {
                        row(class = "panel-head") {
                            text(class = "panel-title") {"Channels"}
                            text(class = "head-note") {{move || count_note.get()}}
                        }
                        row(class = "toolbar") {
                            Input(
                                value = filter,
                                placeholder = "Filter channels",
                                class = "filter-input",
                                on:key_down = move |ev| {
                                    if matches!(ev.key, Key::Named(NamedKey::Escape)) {
                                        filter.set(String::new());
                                        ev.prevent_default();
                                    }
                                }
                            )
                            row(class = "add-form") {
                                Input(
                                    value = draft,
                                    placeholder = "Add channel login",
                                    class = "add-input",
                                    on_change = clamp_login,
                                    on:key_down = enter(&add_login)
                                )
                                control(
                                    class = "btn btn-dark",
                                    tabindex = Focus::Sequential,
                                    on:click = click(&add_login)
                                ) {"Add channel"}
                            }
                        }
                        ScrollArea(class = "scrollable channels") {
                            column(class = "list") {
                                for channel in move || {
                                    let needle = filter.get().trim().to_lowercase();
                                    let mut rows = followed_rows(channels);
                                    rows.retain(|row| row.with_untracked(|c| matches_filter(c, &needle)));
                                    rows
                                }, key = |channel: &RwSignal<ChannelView, LocalStorage>| channel.get_untracked().id {
                                    ChannelRow(
                                        state = row_state.clone(),
                                        view = row_view.clone(),
                                        channel = channel
                                    )
                                }
                                for login in move || {
                                    let needle = filter.get().trim().to_lowercase();
                                    (*pending.get())
                                        .iter()
                                        .filter(|login| needle.is_empty() || login.to_lowercase().contains(&needle))
                                        .cloned()
                                        .collect::<Vec<_>>()
                                }, key = |login: &String| login.clone() {
                                    row(class = "channel-row pending") {
                                        box(class = "status-ball is-offline") {}
                                        column(class = "ch-main") {
                                            text(class = "ch-name") {{login.clone()}}
                                            text(class = "ch-meta") {"resolving…"}
                                        }
                                    }
                                }
                                if move || followed_rows(channels).is_empty() && pending.get().is_empty() {
                                    text(class = "empty-row") {
                                        "No channels yet. Add a Twitch login above to follow a channel."
                                    }
                                }
                                if move || {
                                    let needle = filter.get().trim().to_lowercase();
                                    let rows = followed_rows(channels);
                                    if needle.is_empty() || (rows.is_empty() && pending.get().is_empty()) {
                                        return false;
                                    }
                                    let matched = rows.iter().any(|row| {
                                        row.with_untracked(|c| matches_filter(c, &needle))
                                    });
                                    !matched && !pending.get().iter().any(|login| login.to_lowercase().contains(&needle))
                                } {
                                    text(class = "empty-row") {
                                        {move || format!("No channels match “{}”.", filter.get().trim())}
                                    }
                                }
                            }
                            ListThumb()
                        }
                    }

                    column(class = "desk-right") {
                        TabBar(
                            class = "right-tabs",
                            tab_class = "right-tab-btn",
                            label = "Right column tabs",
                            tabs = vec![
                                Tab::new(|| "Recordings".to_owned(), rail_tab, RailTab::Recordings),
                                Tab::new(
                                    move || drops.with(|drops| drops::tab_label(drops.as_deref())),
                                    rail_tab,
                                    RailTab::Drops
                                ),
                                Tab::new(|| "Notifications".to_owned(), rail_tab, RailTab::Notifications),
                            ]
                        )
                        if move || rail_tab.get() == RailTab::Recordings {
                            RecordingsPanel(state = recordings_state.clone(), view = recordings_view.clone())
                        }
                        if move || rail_tab.get() == RailTab::Drops {
                            DropsPanel(state = drops_state.clone(), view = drops_view.clone())
                        }
                        if move || rail_tab.get() == RailTab::Notifications {
                            NotificationsPanel(state = notifications_state.clone(), view = notifications_view.clone())
                        }
                    }
                }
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
fn ChannelRow(
    state: UiState,
    view: ViewState,
    channel: RwSignal<ChannelView, LocalStorage>,
) -> impl IntoView {
    let id = channel.get_untracked().id;
    let avatar_state = state.clone();
    let display_name = Signal::derive_local(move || channel.with(channel_display_name));
    let login = Signal::derive_local(move || channel.with(|c| c.login.clone()));
    let edge_color = Signal::derive_local(move || chat_css_color(channel.with(|c| c.chat_color)));
    let live = Signal::derive_local(move || channel.with(|c| c.live));
    let recording = Signal::derive_local(move || {
        state.record_asked.with(|asked| asked.contains(&id))
            || !recording_keys(&state.pipelines.get(), id).is_empty()
    });
    let error =
        Signal::derive_local(move || channel.with(|c| channel_error(c, &state.pipelines.get())));
    let resolve_error = Signal::derive_local(move || channel.with(|c| c.error.clone()));
    let pinned = Signal::derive_local(move || state.pins.get().contains(&id));
    let title = Signal::derive_local(move || {
        if resolve_error.get().is_some() {
            return "Resolve failed".to_owned();
        }
        channel
            .with(|c| c.title.clone())
            .filter(|title| !title.is_empty())
            .unwrap_or_else(|| "No title".to_owned())
    });
    let meta = Signal::derive_local(move || {
        if let Some(error) = error.get() {
            return error;
        }
        let now = view.now.get();
        channel.with(|c| {
            let game = c
                .game
                .clone()
                .filter(|game| !game.is_empty())
                .unwrap_or_else(|| "No game".to_owned());
            if c.live {
                let mut parts = vec![game];
                if let Some(viewers) = c.viewers {
                    parts.push(format!("{} viewers", format_count(viewers)));
                }
                if let Some(balance) = c.points.and_then(|points| points.balance) {
                    parts.push(format!("{} pts", format_balance(balance)));
                }
                if let Some(points) = c.points
                    && let Some(streak) = points.streak_value
                {
                    parts.push(format!("🔥 {streak}"));
                }
                if let Some(collab) = c.collaboration_viewers {
                    parts.push(format!("Collab {}", format_count(collab)));
                }
                if let Some(start) = c.stream_start_ms {
                    parts.push(format!("up {}", format_uptime(now - start)));
                }
                parts.join(" · ")
            } else {
                let last = c
                    .last_live_ms
                    .map_or_else(|| "unknown".to_owned(), |at| format_ago(at, now));
                format!("{game} · last live {last}")
            }
        })
    });
    let status_label = Signal::derive_local(move || {
        if error.get().is_some() {
            "Error"
        } else if recording.get() {
            "Recording"
        } else if live.get() {
            "Live"
        } else {
            "Offline"
        }
    });

    // Records the stream that is live now, or stops that. Recording every
    // stream of a channel is one of its settings.
    let record = UnsyncCallback::new({
        let intents = Rc::clone(&view.intents);
        let pipelines = state.pipelines;
        let settings = state.settings;
        let asked = state.record_asked;
        let state = state.clone();
        move |()| {
            let keys = recording_keys(&pipelines.get_untracked(), id);
            if keys.is_empty() {
                // Until it runs there is nothing to stop.
                if !asked.with_untracked(|asked| asked.contains(&id)) {
                    let quality = settings.get_untracked().preferred_quality.quality_ref();
                    state.record_once(id, quality);
                }
            }
            for key in keys {
                intents.send(Request::PipelineStop { key, force: false });
            }
        }
    });

    let narrow = view.narrow;
    let toasts = use_toaster();
    let pin_select = UnsyncCallback::new({
        let state = state.clone();
        move |()| state.toggle_pin(id)
    });
    let remove_select = UnsyncCallback::new({
        let view = view.clone();
        let config = state.config;
        move |()| remove_channel(&view, config, &channel.get_untracked(), toasts)
    });
    let open_settings = UnsyncCallback::new({
        let mode = view.mode;
        let settings = view.settings;
        move |()| {
            settings.open_channel(id);
            mode.set(Mode::Settings);
        }
    });
    let start_watch = view.start_watch;
    let missing = Signal::derive_local(move || channel.with(|c| c.missing));
    let missing_remove = {
        let intents = Rc::clone(&view.intents);
        move |_: &mut EventCx<'_, events::Click>| {
            intents.send(Request::RemoveChannel(id));
        }
    };
    let missing_keep = {
        let intents = Rc::clone(&view.intents);
        move |_: &mut EventCx<'_, events::Click>| {
            intents.send(Request::KeepChannel(id));
        }
    };

    view! {
        ContextMenu {
            ContextMenuTrigger(class = "channel") {
                row(
                    class = "channel-row",
                    class:narrow = move || narrow.get(),
                    class:is-error = move || error.get().is_some(),
                    var:--channel-color = move || Some(edge_color.get()),
                ) {
                    ChannelAvatar(state = avatar_state.clone(), channel = channel, class = "avatar")
                    column(class = "ch-main") {
                        row(class = "ch-name-line") {
                            box(
                                class = "status-ball",
                                class:is-error = move || error.get().is_some(),
                                class:is-recording = move || error.get().is_none() && recording.get(),
                                class:is-live = move || error.get().is_none() && !recording.get() && live.get(),
                                a11y:label = move || status_label.get()
                            ) {}
                            text(class = "ch-name") {{move || display_name.get()}}
                            text(class = "ch-login") {{move || format!("@{}", login.get())}}
                            control(
                                class = "pin-btn",
                                class:is-pinned = move || pinned.get(),
                                tabindex = Focus::Sequential,
                                a11y:label = move || if pinned.get() { "Unpin" } else { "Pin" },
                                on:click = move |_| pin_select.run(())
                            ) {
                                if move || pinned.get() {
                                    vector(class = "icon", prop:svg = ICON_PIN_FILLED)
                                } else {
                                    vector(class = "icon", prop:svg = ICON_PIN)
                                }
                            }
                            if move || pinned.get() {
                                row(class = "tag tag-pin") {
                                    vector(class = "icon", prop:svg = ICON_PIN_SMALL)
                                    text(class = "tag__text") {"Pinned"}
                                }
                            }
                        }
                        text(
                            class = "ch-title",
                            class:err-title = move || resolve_error.get().is_some()
                        ) {{move || title.get()}}
                        text(
                            class = "ch-meta",
                            class:err-meta = move || error.get().is_some()
                        ) {{move || meta.get()}}
                    }
                    row(class = "ch-record") {
                        if move || live.get() {
                            control(
                                class = "btn record-row-btn",
                                tabindex = Focus::Sequential,
                                a11y:role = Role::Button,
                                a11y:label = move || {
                                    let action = if recording.get() { "Stop recording" } else { "Record" };
                                    format!("{action} {}", display_name.get())
                                },
                                on:click = move |_| record.run(())
                            ) {
                                box(class = "record-mark", class:stop = move || recording.get()) {}
                                text {{move || if recording.get() { "Stop" } else { "Record" }}}
                            }
                        }
                    }
                    control(
                        class = "btn",
                        tabindex = Focus::Sequential,
                        a11y:label = move || format!("Settings for {}", display_name.get()),
                        on:click = move |_| open_settings.run(())
                    ) {"Settings"}
                    if move || live.get() {
                        control(
                            class = "watch-row-btn",
                            tabindex = Focus::Sequential,
                            a11y:role = Role::Button,
                            a11y:label = move || format!("Watch {}", display_name.get()),
                            on:click = move |_| start_watch.run(id)
                        ) {
                            vector(class = "icon", prop:svg = ICON_PLAY)
                            text {"Watch"}
                        }
                    }
                    if move || !live.get() && missing.get() {
                        text(class = "row-status-word") {"offline"}
                    }
                    if move || !live.get() && !missing.get() {
                        control(
                            class = "btn row-chat-btn",
                            tabindex = Focus::Sequential,
                            a11y:label = move || format!("Open the chat of {}", display_name.get()),
                            on:click = move |_| start_watch.run(id)
                        ) {"Chat"}
                    }
                    control(
                        class = "row-remove-btn",
                        tabindex = Focus::Sequential,
                        a11y:role = Role::Button,
                        a11y:label = move || format!("Remove {}", display_name.get()),
                        on:click = move |_| remove_select.run(())
                    ) {
                        text {"×"}
                    }
                }
                if move || missing.get() {
                    row(class = "ch-missing") {
                        text(class = "ch-missing__text") {
                            "Twitch no longer finds this channel. It may be banned or deleted."
                        }
                        control(
                            class = "btn",
                            tabindex = Focus::Sequential,
                            a11y:role = Role::Button,
                            a11y:label = move || format!("Remove {}", display_name.get()),
                            on:click = missing_remove.clone()
                        ) {"Remove"}
                        control(
                            class = "btn btn-dark",
                            tabindex = Focus::Sequential,
                            a11y:role = Role::Button,
                            a11y:label = move || format!("Keep {}", display_name.get()),
                            on:click = missing_keep.clone()
                        ) {"Keep"}
                    }
                }
            }
            ContextMenuContent {
                if move || pinned.get() {
                    MenuItem(on_select = pin_select) {"Unpin"}
                } else {
                    MenuItem(on_select = pin_select) {"Pin to top"}
                }
                MenuItem(on_select = open_settings) {"Settings"}
                MenuSeparator()
                MenuItem(destructive = true, on_select = remove_select) {
                    "Remove channel"
                }
            }
        }
    }
}

/// What the daemon forgets with a removed channel.
#[derive(Clone)]
pub(super) struct Restore {
    pub(super) id: u64,
    pub(super) record: bool,
    pub(super) rules: ChannelRules,
}

/// Removes a channel and offers the undo that makes it safe.
fn remove_channel(
    view: &ViewState,
    config: RwSignal<Config, LocalStorage>,
    channel: &ChannelView,
    toasts: Option<ToastQueue>,
) {
    let id = channel.id;
    let removed = Restore {
        id,
        record: channel.record,
        rules: config.with_untracked(|config| settings_page::channel_rules(config, id)),
    };
    view.intents.send(Request::RemoveChannel(id));
    let Some(toasts) = toasts else {
        return;
    };
    let intents = Rc::clone(&view.intents);
    let restore = view.restore;
    toasts.push(
        Toast::new(format!("Removed {}", channel_display_name(channel)))
            .duration(Duration::from_secs(8))
            .action("Undo", move || {
                restore.update(|waiting| waiting.push(removed.clone()));
                intents.send(Request::AddChannel(id));
            }),
    );
}

/// Every failure the row knows about: the channel's own refresh and whatever
/// its pipelines say.
fn channel_error(
    channel: &ChannelView,
    pipelines: &[RwSignal<PipelineView, LocalStorage>],
) -> Option<String> {
    if let Some(error) = &channel.error {
        return Some(error.clone());
    }
    pipelines.iter().find_map(|pipeline| {
        pipeline.with(|pipeline| {
            if pipeline.key.channel == channel.id {
                pipeline_error(pipeline)
            } else {
                None
            }
        })
    })
}

/// Whether a channel belongs in the list under the filter box.
pub(super) fn matches_filter(channel: &ChannelView, needle: &str) -> bool {
    needle.is_empty()
        || channel.login.to_lowercase().contains(needle)
        || channel.display_name.to_lowercase().contains(needle)
}
