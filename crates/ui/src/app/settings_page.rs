//! The Settings page: a list of sections on the left, one section on the
//! right.
//!
//! Rows marked "Planned" show where a setting will go. They have no control,
//! because nothing reads a value for them yet.

use std::rc::Rc;

use siphon_shared::riffle::ChannelView;
use siphon_shared::riffle::LoginPhase;
use siphon_shared::riffle::Request;
use siphon_shared::settings::ChannelPrefs;
use siphon_shared::settings::ClientSettings;
use siphon_shared::settings::HdrMode;
use siphon_shared::settings::PreferredQuality;
use zgui::prelude::*;
use zgui::reactive::LocalStorage;
use zgui::reactive::RwSignal;
use zgui::reactive::Signal;
use zgui_ui::prelude::*;

use super::AccountSignals;
use super::ChannelAvatarProps;
use super::ListThumbProps;
use super::ViewState;
use super::channel_display_name;
use super::click;
use super::enter;
use super::matches_filter;
use super::on_enter;
use super::priorities::Order;
use super::priorities::Priorities;
use super::priorities::PrioritiesPageProps;
use super::priorities::Zone;
use super::send;
use crate::riffle::IntentSender;
use crate::riffle::PairPhase;
use crate::riffle::UiState;

/// One section of the Settings page.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Page {
    Priorities,
    Channels,
    Recording,
    Notifications,
    Video,
    Chat,
    Connections,
}

impl Page {
    const ALL: [Self; 7] = [
        Self::Priorities,
        Self::Channels,
        Self::Recording,
        Self::Notifications,
        Self::Video,
        Self::Chat,
        Self::Connections,
    ];

    const fn label(self) -> &'static str {
        match self {
            Self::Priorities => "Priorities",
            Self::Channels => "Channels",
            Self::Recording => "Recording",
            Self::Notifications => "Notifications",
            Self::Video => "Video",
            Self::Chat => "Chat",
            Self::Connections => "Connections",
        }
    }

    /// Whether a gap separates this section from the one above it.
    const fn starts_group(self) -> bool {
        matches!(self, Self::Recording | Self::Connections)
    }
}

/// Where the Settings page stands, which lasts as long as the window.
#[derive(Clone, Copy)]
pub(super) struct SettingsView {
    page: RwSignal<Page, LocalStorage>,
    channel: RwSignal<Option<u64>, LocalStorage>,
    filter: RwSignal<String, LocalStorage>,
    pub(super) priorities: Priorities,
}

impl SettingsView {
    pub(super) fn new() -> Self {
        Self {
            page: RwSignal::new_local(Page::Priorities),
            channel: RwSignal::new_local(None),
            filter: RwSignal::new_local(String::new()),
            priorities: Priorities::new(),
        }
    }

    /// Turns to one channel's settings.
    pub(super) fn open_channel(&self, id: u64) {
        self.filter.set(String::new());
        self.channel.set(Some(id));
        self.page.set(Page::Channels);
    }
}

#[component]
#[allow(clippy::needless_pass_by_value, clippy::redundant_clone)]
pub(super) fn SettingsDesk(state: UiState, view: ViewState) -> impl IntoView {
    let page = view.settings.page;
    view! {
        row(class = "settings-view") {
            column(class = "settings-nav", a11y:role = Role::TabList, a11y:label = "Settings sections") {
                for item in move || Page::ALL.to_vec(), key = |item: &Page| item.label() {
                    control(
                        class = "settings-nav__item",
                        class:on = move || page.get() == item,
                        class:starts-group = item.starts_group(),
                        tabindex = Focus::Sequential,
                        a11y:role = Role::Tab,
                        on:click = move |_| page.set(item)
                    ) {{item.label()}}
                }
            }
            for item in move || [page.get()], key = |item: &Page| item.label() {
                SettingsSection(page = item, state = state.clone(), view = view.clone())
            }
        }
    }
}

#[component]
#[allow(clippy::needless_pass_by_value)]
fn SettingsSection(page: Page, state: UiState, view: ViewState) -> impl IntoView {
    match page {
        Page::Priorities => AnyView::new(view! { PrioritiesPage(state = state, view = view) }),
        Page::Channels => AnyView::new(view! { ChannelsPage(state = state, view = view) }),
        _ => AnyView::new(view! {
            ScrollArea(class = "scrollable settings-page") {
                column(class = "settings-body") {
                    text(class = "settings-title") {{page.label()}}
                    {match page {
                        Page::Recording => AnyView::new(view! { RecordingSettings(state = state, view = view) }),
                        Page::Notifications => AnyView::new(view! { NotificationSettings(state = state, view = view) }),
                        Page::Video => AnyView::new(video_settings(state.settings)),
                        Page::Chat => AnyView::new(view! { ChatSettings(state = state, view = view) }),
                        _ => AnyView::new(view! {
                            text(class = "settings-subhead") {"Twitch account"}
                            AccountSettings(state = state.clone(), view = view.clone())
                            text(class = "settings-subhead") {"Remote daemon"}
                            RemoteDaemon(
                                intents = Rc::clone(&view.intents),
                                phase = state.pair,
                                settings = state.settings,
                                endpoint = view.pair_endpoint,
                                key = view.pair_key,
                                code = view.pair_code
                            )
                        }),
                    }}
                }
                ListThumb()
            }
        }),
    }
}

/// How one channel differs from a channel that was just added.
fn changes(record: bool, prefs: ChannelPrefs) -> Vec<&'static str> {
    let default = ChannelPrefs::default();
    [
        (record, "Recorded"),
        (prefs.notify_live != default.notify_live, "Live alert off"),
        (
            prefs.notify_titles != default.notify_titles,
            "Title alert off",
        ),
    ]
    .into_iter()
    .filter_map(|(changed, label)| changed.then_some(label))
    .collect()
}

#[component]
#[allow(clippy::needless_pass_by_value, clippy::redundant_clone)]
fn ChannelsPage(state: UiState, view: ViewState) -> impl IntoView {
    let channels = state.channels;
    let filter = view.settings.filter;
    let chosen = view.settings.channel;
    // The channel on the right: the one picked, or the first one.
    let shown = Signal::derive_local(move || {
        let channels = channels.get();
        let picked = chosen.get();
        channels
            .iter()
            .find(|row| Some(row.with_untracked(|c| c.id)) == picked)
            .or_else(|| channels.first())
            .copied()
    });
    let list_state = state.clone();
    let detail_state = state.clone();

    view! {
        row(class = "settings-page chan-page") {
            column(class = "panel chan-list") {
                row(class = "toolbar") {
                    Input(value = filter, placeholder = "Filter channels", class = "filter-input")
                }
                ScrollArea(class = "scrollable") {
                    column(class = "list") {
                        for channel in move || {
                            let needle = filter.get().trim().to_lowercase();
                            channels
                                .get()
                                .iter()
                                .filter(|row| row.with_untracked(|c| matches_filter(c, &needle)))
                                .copied()
                                .collect::<Vec<_>>()
                        }, key = |channel: &RwSignal<ChannelView, LocalStorage>| channel.with_untracked(|c| c.id) {
                            ChannelPick(
                                state = list_state.clone(),
                                channel = channel,
                                chosen = chosen,
                                shown = shown
                            )
                        }
                    }
                    ListThumb()
                }
            }
            if move || shown.get().is_none() {
                text(class = "empty-row") {"No channels yet. Add one under Manage."}
            }
            for channel in move || shown.get().into_iter().collect::<Vec<_>>(),
                key = |channel: &RwSignal<ChannelView, LocalStorage>| channel.with_untracked(|c| c.id)
            {
                ChannelSettings(state = detail_state.clone(), view = view.clone(), channel = channel)
            }
        }
    }
}

#[component]
#[allow(clippy::needless_pass_by_value)]
fn ChannelPick(
    state: UiState,
    channel: RwSignal<ChannelView, LocalStorage>,
    chosen: RwSignal<Option<u64>, LocalStorage>,
    shown: Signal<Option<RwSignal<ChannelView, LocalStorage>>, LocalStorage>,
) -> impl IntoView {
    let id = channel.with_untracked(|c| c.id);
    let settings = state.settings;
    let sub = Signal::derive_local(move || {
        let prefs = settings.with(|settings| settings.channel(id));
        changes(channel.with(|c| c.record), prefs).join(" · ")
    });
    let on = Signal::derive_local(move || {
        shown
            .get()
            .is_some_and(|row| row.with_untracked(|c| c.id) == id)
    });
    view! {
        control(
            class = "chan-pick",
            class:on = move || on.get(),
            tabindex = Focus::Sequential,
            on:click = move |_| chosen.set(Some(id))
        ) {
            ChannelAvatar(state = state, channel = channel)
            column(class = "ch-main") {
                text(class = "ch-name") {{move || channel.with(channel_display_name)}}
                if move || !sub.get().is_empty() {
                    text(class = "ch-meta") {{move || sub.get()}}
                }
            }
        }
    }
}

/// Where a channel stands in one priority list, in words.
fn standing(order: RwSignal<Order, LocalStorage>, id: u64) -> String {
    match order.with(|order| order.zone(id)) {
        Zone::Ranked(at) => format!("Number {}", at + 1),
        Zone::Any => "Not ranked".to_owned(),
        Zone::Never => "Never".to_owned(),
    }
}

#[component]
#[allow(clippy::needless_pass_by_value, clippy::too_many_lines)]
fn ChannelSettings(
    state: UiState,
    view: ViewState,
    channel: RwSignal<ChannelView, LocalStorage>,
) -> impl IntoView {
    let id = channel.with_untracked(|c| c.id);
    let settings = state.settings;
    let page = view.settings.page;
    let priorities = view.settings.priorities;
    let prefs = Signal::derive_local(move || settings.with(|settings| settings.channel(id)));
    let recorded = Signal::derive_local(move || channel.with(|c| c.record));
    let record = Binding::controlled(recorded, {
        let intents = Rc::clone(&view.intents);
        move |on: bool| {
            intents.send(Request::SetRecord {
                channel: id,
                record: on,
            });
        }
    });
    let notify_live = Binding::controlled(Signal::derive_local(move || prefs.get().notify_live), {
        let state = state.clone();
        move |on: bool| state.set_channel_prefs(id, |prefs| prefs.notify_live = on)
    });
    let notify_titles =
        Binding::controlled(Signal::derive_local(move || prefs.get().notify_titles), {
            let state = state.clone();
            move |on: bool| state.set_channel_prefs(id, |prefs| prefs.notify_titles = on)
        });
    let unchanged = Signal::derive_local(move || changes(recorded.get(), prefs.get()).is_empty());
    let reset = {
        let state = state.clone();
        let intents = Rc::clone(&view.intents);
        move |_: &mut EventCx<'_, events::Click>| {
            if recorded.get_untracked() {
                intents.send(Request::SetRecord {
                    channel: id,
                    record: false,
                });
            }
            let default = ChannelPrefs::default();
            state.set_channel_prefs(id, |prefs| {
                prefs.notify_live = default.notify_live;
                prefs.notify_titles = default.notify_titles;
            });
        }
    };

    view! {
        column(class = "panel chan-detail") {
            row(class = "chan-head") {
                ChannelAvatar(state = state, channel = channel)
                text(class = "settings-title") {{move || channel.with(channel_display_name)}}
                text(class = "ch-login") {{move || channel.with(|c| format!("@{}", c.login))}}
                spacer()
                control(
                    class = "btn",
                    class:disabled = move || unchanged.get(),
                    tabindex = Focus::Sequential,
                    on:click = reset
                ) {"Use defaults"}
            }
            ScrollArea(class = "scrollable") {
                column(class = "chan-body") {
                    text(class = "settings-subhead") {"Priorities"}
                    row(class = "setting-row last") {
                        column(class = "s-label") {
                            text(class = "s-label__name") {
                                {move || format!("Watch streaks: {}", standing(priorities.streaks, id))}
                            }
                            text(class = "s-label__name") {
                                {move || format!("Channel points: {}", standing(priorities.points, id))}
                            }
                        }
                        control(
                            class = "btn",
                            tabindex = Focus::Sequential,
                            on:click = move |_| page.set(Page::Priorities)
                        ) {"Change order"}
                    }
                    text(class = "settings-subhead") {"Recording"}
                    SettingSwitch(name = "Record when live", sub = "", checked = record, last = false)
                    PlannedRow(name = "Quality", value = "Default: Source", last = false)
                    PlannedRow(name = "Start from", value = "Default: Beginning of stream", last = false)
                    PlannedRow(name = "Vertical copy", value = "Default: Off", last = false)
                    PlannedRow(name = "Keep", value = "Default: Forever", last = false)
                    PlannedRow(name = "Folder", value = "Default: recording directory", last = true)
                    text(class = "settings-subhead") {"Notifications"}
                    SettingSwitch(name = "Goes live", sub = "", checked = notify_live, last = false)
                    SettingSwitch(name = "Title or game changes", sub = "", checked = notify_titles, last = false)
                    PlannedRow(name = "Sound", value = "Default: On", last = true)
                    text(class = "settings-subhead") {"Points"}
                    PlannedRow(name = "Claim bonus chests", value = "Default: On", last = true)
                    text(class = "settings-subhead") {"Video"}
                    PlannedRow(name = "Preset", value = "Default: Default", last = false)
                    PlannedRow(name = "Watch quality", value = "Default: Auto", last = true)
                }
                ListThumb()
            }
        }
    }
}

#[component]
#[allow(clippy::needless_pass_by_value, clippy::too_many_lines)]
fn RecordingSettings(state: UiState, view: ViewState) -> impl IntoView {
    let settings = state.settings;
    let config = state.config;
    let dir_note = Signal::derive_local(move || {
        config.with(|config| {
            config
                .record_dir
                .clone()
                .filter(|dir| !dir.is_empty())
                .unwrap_or_else(|| "Not set".to_owned())
        })
    });
    let change_dir = {
        let config = state.config;
        let edit = view.record_dir_edit;
        let draft = view.record_dir_draft;
        move |_: &mut EventCx<'_, events::Click>| {
            let current = config.with(|config| config.record_dir.clone().unwrap_or_default());
            draft.set(current);
            edit.set(true);
        }
    };
    let save_dir: Rc<dyn Fn()> = {
        let intents = Rc::clone(&view.intents);
        let edit = view.record_dir_edit;
        let draft = view.record_dir_draft;
        Rc::new(move || {
            let path = draft.get_untracked().trim().to_owned();
            intents.send(Request::SetRecordDir((!path.is_empty()).then_some(path)));
            edit.set(false);
        })
    };
    let clear_dir: Rc<dyn Fn()> = {
        let intents = Rc::clone(&view.intents);
        let edit = view.record_dir_edit;
        Rc::new(move || {
            intents.send(Request::SetRecordDir(None));
            edit.set(false);
        })
    };
    let preferred_quality = Binding::controlled(
        Signal::derive_local(move || {
            settings.with(|settings| settings.preferred_quality.label().to_owned())
        }),
        move |label: String| {
            if let Some(quality) = PreferredQuality::from_label(&label) {
                crate::settings::update(settings, |settings| {
                    settings.preferred_quality = quality;
                });
            }
        },
    );
    let portrait = Binding::controlled(
        Signal::derive_local(move || config.with(|config| config.record_dual_format)),
        {
            let intents = Rc::clone(&view.intents);
            move |on: bool| {
                intents.send(Request::SetRecordDualFormat(on));
            }
        },
    );
    let record_dir_draft = view.record_dir_draft;
    let edit = view.record_dir_edit;

    view! {
        row(class = "setting-row") {
            column(class = "s-label") {
                text(class = "s-label__name") {"Recording directory"}
                text(class = "s-sub") {{move || dir_note.get()}}
            }
            control(class = "btn", tabindex = Focus::Sequential, on:click = change_dir) {"Change"}
        }
        if move || edit.get() {
            row(class = "setting-edit") {
                Input(
                    value = record_dir_draft,
                    placeholder = "Path for recordings",
                    class = "setting-edit__input",
                    on:key_down = enter(&save_dir)
                )
                control(
                    class = "btn btn-dark",
                    tabindex = Focus::Sequential,
                    on:click = click(&save_dir)
                ) {"Save"}
                control(
                    class = "btn",
                    tabindex = Focus::Sequential,
                    on:click = click(&clear_dir)
                ) {"Disable"}
            }
        }
        SettingSwitch(
            name = "Vertical copy",
            sub = "Also save the 9:16 picture of streams that send one.",
            checked = portrait,
            last = false
        )
        row(class = "setting-row") {
            column(class = "s-label") {
                text(class = "s-label__name") {"Quality for Record once"}
                text(class = "s-sub") {"A quality typed in the form overrides it."}
            }
            NativeSelect(value = preferred_quality, class = "setting-select", a11y:label = "Quality for Record once") {
                for option in move || PreferredQuality::OPTIONS.to_vec(), key = |option: &(PreferredQuality, &'static str)| option.1 {
                    NativeSelectOption(value = option.1) {{option.1}}
                }
            }
        }
        PlannedRow(name = "Quality for Record when live", value = "Source", last = false)
        PlannedRow(name = "Start from", value = "Beginning of stream", last = false)
        PlannedRow(name = "Keep", value = "Forever", last = false)
        PlannedRow(name = "Stop when free space is below", value = "50 GB", last = true)
    }
}

#[component]
#[allow(clippy::needless_pass_by_value)]
fn NotificationSettings(state: UiState, view: ViewState) -> impl IntoView {
    let settings = state.settings;
    let title_changes = settings_switch(
        settings,
        |settings| settings.notifications.title_changes,
        |settings, on| settings.notifications.title_changes = on,
    );
    let silent = settings_switch(
        settings,
        |settings| !settings.notifications.sound,
        |settings, on| settings.notifications.sound = !on,
    );
    let add_word: Rc<dyn Fn()> = {
        let state = state.clone();
        let draft = view.word_draft;
        Rc::new(move || {
            let word = draft.get_untracked().trim().to_owned();
            if word.is_empty() {
                return;
            }
            state.add_word(&word);
            draft.set(String::new());
        })
    };
    let word_draft = view.word_draft;
    view! {
        SettingSwitch(
            name = "Title and game changes",
            sub = "Off stops them for every channel.",
            checked = title_changes,
            last = false
        )
        SettingSwitch(
            name = "Silent notifications",
            sub = "",
            checked = silent,
            last = false
        )
        PlannedRow(name = "Ignore title changes after a stream ends", value = "10 minutes", last = true)
        text(class = "settings-subhead") {"Hidden words"}
        column(class = "word-filter") {
            text(class = "filter-sub-inline") {"Notifications containing these words are hidden."}
            row(class = "chips") {
                for entry in move || settings.with(|settings| {
                    settings.notifications.filtered_words.iter().cloned().enumerate().collect::<Vec<_>>()
                }), key = |entry: &(usize, String)| entry.clone() {
                    row(class = "chip") {
                        text(class = "chip__text") {{entry.1.clone()}}
                        control(
                            class = "chip__x",
                            tabindex = Focus::Sequential,
                            a11y:label = format!("Remove {}", entry.1),
                            on:click = {
                                let state = state.clone();
                                let word = entry.1.clone();
                                move |_| state.remove_word(&word)
                            }
                        ) {
                            text {"×"}
                        }
                    }
                }
            }
            row(class = "inline-add") {
                Input(
                    value = word_draft,
                    placeholder = "Add word",
                    class = "inline-add__input",
                    on:key_down = enter(&add_word)
                )
                control(
                    class = "btn",
                    tabindex = Focus::Sequential,
                    on:click = click(&add_word)
                ) {"Add"}
            }
        }
    }
}

fn video_settings(settings: RwSignal<ClientSettings, LocalStorage>) -> impl IntoView {
    let hdr_value = Binding::controlled(
        Signal::derive_local(move || settings.with(|settings| settings.hdr.label().to_owned())),
        move |label: String| {
            if let Some(mode) = HdrMode::from_label(&label) {
                crate::settings::update(settings, |settings| settings.hdr = mode);
            }
        },
    );
    view! {
        row(class = "setting-row") {
            column(class = "s-label") {
                text(class = "s-label__name") {"HDR"}
            }
            NativeSelect(value = hdr_value, class = "setting-select", a11y:label = "HDR") {
                for option in move || HdrMode::OPTIONS.to_vec(), key = |option: &(HdrMode, &'static str)| option.1 {
                    NativeSelectOption(value = option.1) {{option.1}}
                }
            }
        }
        PlannedRow(name = "Preset", value = "Default", last = false)
        PlannedRow(name = "Preset for small tiles", value = "Fast", last = false)
        PlannedRow(name = "Watch quality", value = "Auto", last = false)
        PlannedRow(name = "Highest quality Auto may use", value = "Source", last = false)
        PlannedRow(name = "Lowest quality Auto may use", value = "160p", last = true)
    }
}

#[component]
#[allow(clippy::needless_pass_by_value)]
fn ChatSettings(state: UiState, view: ViewState) -> impl IntoView {
    let settings = state.settings;
    let config = state.config;
    let third_party_emotes = Binding::controlled(
        Signal::derive_local(move || config.with(|config| config.chat_third_party_emotes)),
        {
            let intents = Rc::clone(&view.intents);
            move |on: bool| {
                intents.send(Request::SetThirdPartyEmotes(on));
            }
        },
    );
    let chat_timestamps = settings_switch(
        settings,
        |settings| settings.chat.show_timestamps,
        |settings, on| settings.chat.show_timestamps = on,
    );
    let seven_tv_badges = settings_switch(
        settings,
        |settings| settings.chat.seven_tv_badges,
        |settings, on| settings.chat.seven_tv_badges = on,
    );
    let seven_tv_paints = settings_switch(
        settings,
        |settings| settings.chat.seven_tv_paints,
        |settings, on| settings.chat.seven_tv_paints = on,
    );
    view! {
        SettingSwitch(
            name = "Third-party emotes",
            sub = "7TV, BTTV and FFZ.",
            checked = third_party_emotes,
            last = false
        )
        SettingSwitch(
            name = "7TV badges",
            sub = "",
            checked = seven_tv_badges,
            last = false
        )
        SettingSwitch(
            name = "7TV name paints",
            sub = "",
            checked = seven_tv_paints,
            last = false
        )
        SettingSwitch(
            name = "Timestamps",
            sub = "",
            checked = chat_timestamps,
            last = true
        )
    }
}

#[component]
#[allow(clippy::needless_pass_by_value, clippy::too_many_lines)]
fn AccountSettings(state: UiState, view: ViewState) -> impl IntoView {
    let AccountSignals {
        login: account,
        signed_in,
        phase: login_phase,
        pending,
        authorizing,
        login_again,
        login_label,
        avatar_path: account_avatar_path,
        initial: account_initial,
    } = AccountSignals::new(&state);
    let account_name = Signal::derive_local(move || match login_phase.get() {
        LoginPhase::Pending { .. } => "Waiting for approval".to_owned(),
        LoginPhase::Authorizing => "Signing in…".to_owned(),
        _ => account.get().unwrap_or_else(|| "Not signed in".to_owned()),
    });
    let account_sub = Signal::derive_local(move || match login_phase.get() {
        LoginPhase::Pending { user_code, .. } => user_code,
        LoginPhase::Failed(message) => message,
        LoginPhase::Authorizing | LoginPhase::Idle => {
            if login_again.get() {
                "Session expired. Log in again.".to_owned()
            } else if signed_in.get() {
                "Signed in".to_owned()
            } else {
                "Needed for points, streaks and sending chat.".to_owned()
            }
        }
    });
    let cancel_intents = Rc::clone(&view.intents);
    let login_intents = Rc::clone(&view.intents);
    let logout_intents = Rc::clone(&view.intents);
    view! {
        row(class = "account-row") {
            box(
                class = "account-row__avatar",
                class:signed-out = move || !signed_in.get()
            ) {
                if move || account_avatar_path.get().is_some() {
                    image(class = "avatar-img", src = move || account_avatar_path.get())
                } else {
                    text {{move || account_initial.get()}}
                }
            }
            column(class = "account-row__main") {
                text(class = "account-row__name") {
                    {move || account_name.get()}
                }
                text(class = "account-row__sub") {
                    {move || account_sub.get()}
                }
            }
            if move || pending.get() {
                control(
                    class = "btn",
                    tabindex = Focus::Sequential,
                    on:click = {
                        let phase = login_phase;
                        move |_| {
                            if let LoginPhase::Pending {
                                verification_uri,
                                ..
                            } = phase.get_untracked()
                            {
                                crate::notify::open_browser(&verification_uri);
                            }
                        }
                    }
                ) {"Open browser again"}
                control(
                    class = "btn",
                    tabindex = Focus::Sequential,
                    on:click = send(&cancel_intents, Request::LoginCancel)
                ) {"Cancel"}
            }
            if move || !pending.get() && !authorizing.get() && !signed_in.get() {
                control(
                    class = "btn",
                    tabindex = Focus::Sequential,
                    on:click = send(&login_intents, Request::LoginStart)
                ) {{move || login_label.get()}}
            }
            if move || signed_in.get() && !pending.get() && !authorizing.get() {
                control(
                    class = "btn",
                    tabindex = Focus::Sequential,
                    on:click = send(&logout_intents, Request::Logout)
                ) {"Log out"}
            }
        }
    }
}

/// A two-way binding for one of this client's own switches.
fn settings_switch(
    settings: RwSignal<ClientSettings, LocalStorage>,
    get: fn(&ClientSettings) -> bool,
    set: fn(&mut ClientSettings, bool),
) -> Binding<bool> {
    Binding::controlled(
        Signal::derive_local(move || settings.with(get)),
        move |on: bool| crate::settings::update(settings, |settings| set(settings, on)),
    )
}

/// One switch, with its name and, where the name is not enough, what it does.
#[component]
fn SettingSwitch(
    name: &'static str,
    sub: &'static str,
    checked: Binding<bool>,
    last: bool,
) -> impl IntoView {
    view! {
        row(class = "setting-row", class:last = last) {
            column(class = "s-label") {
                text(class = "s-label__name") {{name}}
                if move || !sub.is_empty() {
                    text(class = "s-sub") {{sub}}
                }
            }
            Switch(checked = checked, a11y:label = name)
        }
    }
}

/// A setting that is not built yet, with the value it will start from.
#[component]
fn PlannedRow(name: &'static str, value: &'static str, last: bool) -> impl IntoView {
    view! {
        row(class = "setting-row planned", class:last = last) {
            text(class = "s-label") {{name}}
            text(class = "planned__value") {{value}}
            text(class = "tag tag-planned") {"Planned"}
        }
    }
}

/// Pairing with a daemon on another machine.
#[component]
#[allow(
    clippy::needless_pass_by_value,
    clippy::redundant_clone,
    clippy::too_many_lines
)]
fn RemoteDaemon(
    intents: Rc<IntentSender>,
    phase: RwSignal<PairPhase, LocalStorage>,
    settings: RwSignal<ClientSettings, LocalStorage>,
    endpoint: RwSignal<String, LocalStorage>,
    key: RwSignal<String, LocalStorage>,
    code: RwSignal<String, LocalStorage>,
) -> impl IntoView {
    // The code last typed that does not parse. The attempt stays open: the
    // daemon still holds it, and a new one would show a different code.
    let rejected = RwSignal::new_local(None::<String>);
    let run: Rc<dyn Fn()> = {
        let intents = Rc::clone(&intents);
        Rc::new(move || match phase.get_untracked() {
            PairPhase::Connecting | PairPhase::Confirming => {}
            PairPhase::Code(_) => {
                let typed = code.get_untracked().trim().to_owned();
                if typed.is_empty() {
                    return;
                }
                match siphon_shared::riffle::quic::Sas::parse(&typed) {
                    Some(sas) => {
                        phase.set(PairPhase::Confirming);
                        intents.pair_confirm(sas);
                    }
                    None => {
                        rejected.set(Some(typed));
                    }
                }
            }
            PairPhase::Idle | PairPhase::Paired(_) | PairPhase::Failed(_) => {
                let address = endpoint.get_untracked().trim().to_owned();
                let key = key.get_untracked().trim().to_owned();
                if address.is_empty() || key.is_empty() {
                    return;
                }
                match siphon_shared::riffle::quic::Pin::parse(&key) {
                    Ok(pin) => {
                        phase.set(PairPhase::Connecting);
                        intents.pair_begin(address, pin);
                    }
                    Err(error) => {
                        phase.set(PairPhase::Failed(format!(
                            "that is not a daemon key: {error}"
                        )));
                    }
                }
            }
        })
    };

    let mistyped = Signal::derive_local(move || {
        matches!(phase.get(), PairPhase::Code(_))
            && rejected
                .get()
                .is_some_and(|rejected| rejected == code.get().trim())
    });
    let disabled = Signal::derive_local(move || match phase.get() {
        phase if phase.busy() => true,
        PairPhase::Code(_) => code.get().trim().is_empty(),
        _ => endpoint.get().trim().is_empty() || key.get().trim().is_empty(),
    });
    let button_label = Signal::derive_local(move || match phase.get() {
        PairPhase::Connecting => "Pairing…".to_owned(),
        PairPhase::Confirming => "Confirming…".to_owned(),
        PairPhase::Code(_) => "Confirm".to_owned(),
        _ => "Pair".to_owned(),
    });
    let status = Signal::derive_local(move || match phase.get() {
        PairPhase::Idle => settings.with(|settings| {
            if settings.active().is_local() {
                "Using the local daemon.".to_owned()
            } else {
                format!("Using {}.", settings.active().label())
            }
        }),
        PairPhase::Connecting => "Connecting to the pairing window.".to_owned(),
        PairPhase::Code(sas) if mistyped.get() => {
            format!("That is not a pairing code. Type {sas} once the terminal approves it.")
        }
        PairPhase::Code(sas) => format!(
            "Code {sas}. The daemon's terminal printed the same one. Approve it there, type it here, then Confirm."
        ),
        PairPhase::Confirming => "Sending the code.".to_owned(),
        PairPhase::Paired(label) => format!("Paired with {label}."),
        PairPhase::Failed(message) => message,
    });
    let bad =
        Signal::derive_local(move || matches!(phase.get(), PairPhase::Failed(_)) || mistyped.get());
    let good = Signal::derive_local(move || matches!(phase.get(), PairPhase::Paired(_)));

    view! {
        column(class = "remote-daemon") {
            row(class = "remote-fields") {
                Input(
                    value = endpoint,
                    placeholder = "Daemon address",
                    class = "remote-field",
                    on:key_down = {
                        let run = Rc::clone(&run);
                        move |ev| on_enter(ev, || run())
                    }
                )
                Input(
                    value = key,
                    placeholder = "Daemon key",
                    class = "remote-field",
                    on:key_down = {
                        let run = Rc::clone(&run);
                        move |ev| on_enter(ev, || run())
                    }
                )
                Input(
                    value = code,
                    placeholder = "XXX-XXX",
                    class = "remote-field remote-field--code",
                    on:key_down = {
                        let run = Rc::clone(&run);
                        move |ev| on_enter(ev, || run())
                    }
                )
                control(
                    class = "btn",
                    class:disabled = move || disabled.get(),
                    tabindex = Focus::Sequential,
                    on:click = {
                        let run = Rc::clone(&run);
                        move |_| run()
                    }
                ) {
                    text {{move || button_label.get()}}
                }
            }
            text(class = "remote-status", class:bad = bad, class:good = good) {
                {move || status.get()}
            }
            Show(when = move || settings.with(|settings| !settings.active().is_local())) {
                control(
                    class = "btn",
                    tabindex = Focus::Sequential,
                    on:click = {
                        let intents = Rc::clone(&intents);
                        move |_| {
                            crate::settings::update(settings, ClientSettings::use_local);
                            phase.set(PairPhase::Idle);
                            intents.use_local_daemon();
                        }
                    }
                ) {
                    text {"Use the local daemon"}
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_what_differs_from_a_new_channel_is_listed() {
        let default = ChannelPrefs::default();
        assert_eq!(changes(false, default), [""; 0]);
        let pinned = ChannelPrefs {
            pinned: true,
            ..default
        };
        assert_eq!(changes(false, pinned), [""; 0], "a pin is not a setting");
        let quiet = ChannelPrefs {
            notify_live: false,
            ..default
        };
        assert_eq!(changes(true, quiet), ["Recorded", "Live alert off"]);
    }
}
