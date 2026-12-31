//! The Settings page: a list of sections on the left, one section on the
//! right.
//!
//! Some settings belong to the daemon and hold for every window that uses it,
//! the rest only to this window's computer. A [`Place`] tag says which. A change
//! to a daemon setting is shown at once, and the daemon's answer then says the
//! same.

use std::rc::Rc;

use siphon_shared::build::version_with_commit;
use siphon_shared::riffle::ChannelRules;
use siphon_shared::riffle::ChannelView;
use siphon_shared::riffle::Config;
use siphon_shared::riffle::Keep;
use siphon_shared::riffle::LoginPhase;
use siphon_shared::riffle::RecordingRules;
use siphon_shared::riffle::Request;
use siphon_shared::settings::ChannelPrefs;
use siphon_shared::settings::ClientSettings;
use siphon_shared::settings::HdrMode;
use siphon_shared::settings::OpenIn;
use siphon_shared::settings::PreferredQuality;
use siphon_shared::settings::PresetRef;
use siphon_shared::settings::Speed;
use zgui::prelude::*;
use zgui::reactive::LocalStorage;
use zgui::reactive::RwSignal;
use zgui::reactive::Signal;
use zgui::reactive::StoredValue;
use zgui::runtime::use_windows;
use zgui_ui::prelude::*;

use super::ViewState;
use super::channels::ChannelAvatarProps;
use super::channels::channel_display_name;
use super::click;
use super::enter;
use super::home::ListThumbProps;
use super::home::matches_filter;
use super::on_enter;
use super::priorities::Earning;
use super::priorities::PrioritiesPageProps;
use super::priorities::standing;
use super::quit;
use super::rail::recording_count;
use super::send;
use super::sound::Outputs;
use super::sound::SoundSelectProps;
use super::tabs::Tab;
use super::tabs::TabBarProps;
use super::top_bar::AccountSignals;
use crate::presets::Library;
use crate::riffle::IntentSender;
use crate::riffle::PairPhase;
use crate::riffle::UiState;
use crate::riffle::followed_rows;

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
            Self::Video => "Video and sound",
            Self::Chat => "Chat",
            Self::Connections => "Connections",
        }
    }

    /// Who keeps the settings of this section, when one place keeps them all.
    const fn place(self) -> Option<Place> {
        match self {
            Self::Notifications | Self::Video => Some(Place::ThisPc),
            Self::Priorities
            | Self::Channels
            | Self::Recording
            | Self::Chat
            | Self::Connections => None,
        }
    }

    /// Whether a gap separates this section from the one above it.
    const fn starts_group(self) -> bool {
        matches!(self, Self::Recording | Self::Connections)
    }
}

/// Who keeps a setting.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Place {
    Daemon,
    ThisPc,
}

impl Place {
    const ALL: [Self; 2] = [Self::Daemon, Self::ThisPc];

    const fn label(self) -> &'static str {
        match self {
            Self::Daemon => "Daemon",
            Self::ThisPc => "This PC",
        }
    }

    const fn meaning(self) -> &'static str {
        match self {
            Self::Daemon => "Saved by the daemon, for every window that connects to it.",
            Self::ThisPc => "Saved here, only for this window.",
        }
    }

    pub(super) fn tag(self) -> impl IntoView {
        view! { text(class = "tag tag-place") {{self.label()}} }
    }
}

/// A heading over settings that share a place.
#[component]
fn Subhead(name: &'static str, place: Place) -> impl IntoView {
    view! {
        row(class = "settings-subhead") {
            text {{name}}
            {place.tag()}
        }
    }
}

/// Where the Settings page stands, which lasts as long as the window.
#[derive(Clone, Copy)]
pub(super) struct SettingsView {
    page: RwSignal<Page, LocalStorage>,
    channel: RwSignal<Option<u64>, LocalStorage>,
    filter: RwSignal<String, LocalStorage>,
    /// The priority list a window too narrow for both shows.
    pub(super) earning: RwSignal<Earning, LocalStorage>,
}

impl SettingsView {
    pub(super) fn new() -> Self {
        Self {
            page: RwSignal::new_local(Page::Priorities),
            channel: RwSignal::new_local(None),
            filter: RwSignal::new_local(String::new()),
            earning: RwSignal::new_local(Earning::Streaks),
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
    let quit_state = state.clone();
    view! {
        row(class = "settings-view") {
            column(class = "settings-nav") {
                TabBar(
                    class = "settings-tabs",
                    tab_class = "settings-nav__item",
                    label = "Settings sections",
                    tabs = Page::ALL
                        .map(|item| {
                            Tab::new(move || item.label().to_owned(), page, item)
                                .starting_group(item.starts_group())
                        })
                        .to_vec()
                )
                spacer()
                for place in move || Place::ALL.to_vec(), key = |place: &Place| place.label() {
                    column(class = "place-key") {
                        {place.tag()}
                        text(class = "s-sub") {{place.meaning()}}
                    }
                }
                column(class = "settings-quit") {
                    {quit_button(&quit_state)}
                    text(class = "s-sub") {"Also stops the daemon on this PC and its recordings."}
                }
            }
            for item in move || [page.get()], key = |item: &Page| item.label() {
                SettingsSection(page = item, state = state.clone(), view = view.clone())
            }
        }
    }
}

/// The daemon's version, when it is from another build than this window.
fn other_build(daemon: Option<String>) -> Option<String> {
    daemon.filter(|daemon| *daemon != version_with_commit())
}

/// What a bug report has to name.
fn build_report(daemon: Option<String>) -> String {
    let window = format!("Siphon {}", version_with_commit());
    match other_build(daemon) {
        Some(daemon) => format!("{window}, daemon {daemon}"),
        None => window,
    }
}

/// The build of this window, and of the daemon where that is another one.
fn build_version(daemon: RwSignal<Option<String>, LocalStorage>) -> impl IntoView {
    let clipboard = use_clipboard();
    let copied = RwSignal::new_local(false);
    view! {
        row(class = "settings-subhead") {
            text {"Version"}
        }
        row(class = "setting-row last") {
            column(class = "s-label") {
                text(class = "s-label__name") {{format!("Siphon {}", version_with_commit())}}
                if move || other_build(daemon.get()).is_some() {
                    text(class = "s-problem") {
                        {move || format!("The daemon is another build: {}", other_build(daemon.get()).unwrap_or_default())}
                    }
                }
            }
            control(
                class = "btn",
                tabindex = Focus::Sequential,
                on:click = move |_| {
                    clipboard.set_text(ClipboardKind::Standard, build_report(daemon.get_untracked()));
                    copied.set(true);
                }
            ) {{move || if copied.get() { "Copied" } else { "Copy" }}}
        }
    }
}

/// Quits, and asks first when that would end a recording.
fn quit_button(state: &UiState) -> impl IntoView {
    let settings = state.settings;
    let pipelines = state.pipelines;
    let windows = StoredValue::new_local(use_windows());
    let asking = RwSignal::new_local(false);
    // Counted once per question, so that it does not change while it is read.
    let recordings = RwSignal::new_local(0_usize);
    let ask = move |_: &mut EventCx<'_, events::Click>| {
        // Quitting leaves a daemon on another machine running, and with it the
        // recordings this window lists.
        let count = if settings.with_untracked(|settings| settings.active().is_local()) {
            recording_count(&pipelines.get_untracked())
        } else {
            0
        };
        if count == 0 {
            windows.with_value(quit);
        } else {
            recordings.set(count);
            asking.set(true);
        }
    };
    view! {
        control(class = "btn", tabindex = Focus::Sequential, on:click = ask) {"Quit Siphon"}
        AlertDialog(open = asking) {
            AlertDialogContent {
                AlertDialogHeader {
                    AlertDialogTitle {"Quit while recording?"}
                    AlertDialogDescription {
                        {move || match recordings.get() {
                            1 => "A recording is running. Quitting stops it.".to_owned(),
                            count => format!("{count} recordings are running. Quitting stops them."),
                        }}
                    }
                }
                AlertDialogFooter {
                    AlertDialogCancel {"Keep recording"}
                    AlertDialogAction(
                        variant = ButtonVariant::Destructive,
                        on:click = move |_| windows.with_value(quit)
                    ) {"Stop and quit"}
                }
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
                    row(class = "settings-title-line") {
                        text(class = "settings-title") {{page.label()}}
                        {page.place().map_or_else(|| AnyView::new(()), |place| AnyView::new(place.tag()))}
                    }
                    {match page {
                        Page::Recording => AnyView::new(view! { RecordingSettings(state = state, view = view) }),
                        Page::Notifications => AnyView::new(view! { NotificationSettings(state = state, view = view) }),
                        Page::Video => AnyView::new(video_settings(&state, view.wall.outputs)),
                        Page::Chat => AnyView::new(view! { ChatSettings(state = state, view = view) }),
                        _ => AnyView::new(view! {
                            Subhead(name = "Twitch account", place = Place::Daemon)
                            AccountSettings(state = state.clone(), view = view.clone())
                            Subhead(name = "Remote daemon", place = Place::ThisPc)
                            RemoteDaemon(
                                intents = Rc::clone(&view.intents),
                                phase = state.pair,
                                settings = state.settings,
                                endpoint = view.pair_endpoint,
                                key = view.pair_key,
                                code = view.pair_code
                            )
                            column {{build_version(state.daemon_version)}}
                        }),
                    }}
                }
                ListThumb()
            }
        }),
    }
}

/// How one channel differs from a channel that was just added.
fn changes(record: bool, rules: &ChannelRules, prefs: ChannelPrefs) -> Vec<&'static str> {
    let default = ChannelPrefs::default();
    [
        (record, "Recorded"),
        (rules.quality.is_some(), "Own quality"),
        (rules.vertical_copy == Some(true), "Vertical copy on"),
        (rules.vertical_copy == Some(false), "Vertical copy off"),
        (rules.keep.is_some(), "Own keep time"),
        (rules.folder.is_some(), "Own folder"),
        (prefs.notify_live != default.notify_live, "Live alert off"),
        (
            prefs.notify_titles != default.notify_titles,
            "Title alert off",
        ),
        (prefs.sound != default.sound, "Silent"),
        (!rules.claim_chests, "Chests off"),
    ]
    .into_iter()
    .filter_map(|(changed, label)| changed.then_some(label))
    .collect()
}

/// The daemon's rules for one channel.
pub(super) fn channel_rules(config: &Config, id: u64) -> ChannelRules {
    config
        .channels
        .iter()
        .find(|channel| channel.id == id)
        .map_or_else(ChannelRules::default, |channel| channel.rules.clone())
}

/// Changes one channel's rules here and in the daemon.
fn set_rules(
    config: RwSignal<Config, LocalStorage>,
    intents: &IntentSender,
    id: u64,
    change: impl FnOnce(&mut ChannelRules),
) {
    let mut rules = config.with_untracked(|config| channel_rules(config, id));
    change(&mut rules);
    config.update(|config| {
        if let Some(channel) = config.channels.iter_mut().find(|channel| channel.id == id) {
            channel.rules.clone_from(&rules);
        }
    });
    intents.send(Request::SetChannelRules { channel: id, rules });
}

/// Changes the recording rules for all channels here and in the daemon.
fn set_recording(
    config: RwSignal<Config, LocalStorage>,
    intents: &IntentSender,
    change: impl FnOnce(&mut RecordingRules),
) {
    config.update(|config| change(&mut config.recording));
    intents.send(Request::SetRecordingRules(
        config.with_untracked(|config| config.recording),
    ));
}

/// What a channel's select calls following the setting for all channels.
fn default_label(value: &str) -> String {
    format!("Default ({value})")
}

fn quality_labels() -> Vec<String> {
    PreferredQuality::OPTIONS
        .iter()
        .map(|(_, label)| (*label).to_owned())
        .collect()
}

fn keep_labels() -> Vec<String> {
    Keep::ALL
        .iter()
        .map(|keep| keep.label().to_owned())
        .collect()
}

fn keep_from_label(label: &str) -> Option<Keep> {
    Keep::ALL.into_iter().find(|keep| keep.label() == label)
}

/// The amounts of free space the recording page offers, in GB. `0` never stops.
const FREE_SPACE: [u32; 7] = [0, 10, 25, 50, 100, 250, 500];

/// The mute times after a stream the notifications page offers, in seconds.
const MUTE_TIMES: [u64; 5] = [0, 300, 600, 1800, 3600];

fn free_space_label(gb: u32) -> String {
    match gb {
        0 => "Off".to_owned(),
        gb => format!("{gb} GB"),
    }
}

fn mute_label(secs: u64) -> String {
    match secs {
        0 => "Off".to_owned(),
        3600 => "1 hour".to_owned(),
        secs if secs % 60 == 0 => format!("{} minutes", secs / 60),
        secs => format!("{secs} seconds"),
    }
}

/// `offered`, with `current` in its place where the file holds another number.
fn with_current<T: Copy + Ord>(offered: &[T], current: T) -> Vec<T> {
    let mut all = offered.to_vec();
    if let Err(at) = all.binary_search(&current) {
        all.insert(at, current);
    }
    all
}

#[component]
#[allow(clippy::needless_pass_by_value, clippy::redundant_clone)]
fn ChannelsPage(state: UiState, view: ViewState) -> impl IntoView {
    let channels = state.channels;
    let filter = view.settings.filter;
    let chosen = view.settings.channel;
    // The channel on the right: the one picked, or the first one.
    let shown = Signal::derive_local(move || {
        let channels = followed_rows(channels);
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
                            let mut rows = followed_rows(channels);
                            rows.retain(|row| row.with_untracked(|c| matches_filter(c, &needle)));
                            rows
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
                text(class = "empty-row") {"No channels yet. Add one under Home."}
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
    let config = state.config;
    let sub = Signal::derive_local(move || {
        let prefs = settings.with(|settings| settings.channel(id));
        let rules = config.with(|config| channel_rules(config, id));
        changes(channel.with(|c| c.record), &rules, prefs).join(" · ")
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

#[component]
#[allow(clippy::needless_pass_by_value, clippy::too_many_lines)]
fn ChannelSettings(
    state: UiState,
    view: ViewState,
    channel: RwSignal<ChannelView, LocalStorage>,
) -> impl IntoView {
    let id = channel.with_untracked(|c| c.id);
    let config = state.config;
    let settings = state.settings;
    let page = view.settings.page;
    let rules = Signal::derive_local(move || config.with(|config| channel_rules(config, id)));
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
    let sound = Binding::controlled(Signal::derive_local(move || prefs.get().sound), {
        let state = state.clone();
        move |on: bool| state.set_channel_prefs(id, |prefs| prefs.sound = on)
    });
    let quality_default = Signal::derive_local(move || {
        default_label(config.with(|config| config.recording.quality.label()))
    });
    let quality = Binding::controlled(
        Signal::derive_local(move || {
            rules.get().quality.map_or_else(
                || quality_default.get(),
                |quality| quality.label().to_owned(),
            )
        }),
        {
            let intents = Rc::clone(&view.intents);
            move |label: String| {
                set_rules(config, &intents, id, |rules| {
                    rules.quality = PreferredQuality::from_label(&label);
                });
            }
        },
    );
    let quality_options = Signal::derive_local(move || {
        let mut options = quality_labels();
        options.insert(0, quality_default.get());
        options
    });
    let vertical_copy = Binding::controlled(
        Signal::derive_local(move || {
            rules
                .get()
                .vertical_copy
                .unwrap_or_else(|| config.with(|config| config.record_dual_format))
        }),
        {
            let intents = Rc::clone(&view.intents);
            move |on: bool| {
                // The same as every channel is no rule of its own.
                let own = on != config.with_untracked(|config| config.record_dual_format);
                set_rules(config, &intents, id, |rules| {
                    rules.vertical_copy = own.then_some(on);
                });
            }
        },
    );
    let keep_default = Signal::derive_local(move || {
        default_label(config.with(|config| config.recording.keep.label()))
    });
    let keep = Binding::controlled(
        Signal::derive_local(move || {
            rules
                .get()
                .keep
                .map_or_else(|| keep_default.get(), |keep| keep.label().to_owned())
        }),
        {
            let intents = Rc::clone(&view.intents);
            move |label: String| {
                set_rules(config, &intents, id, |rules| {
                    rules.keep = keep_from_label(&label);
                });
            }
        },
    );
    let keep_options = Signal::derive_local(move || {
        let mut options = keep_labels();
        options.insert(0, keep_default.get());
        options
    });
    let claim_chests =
        Binding::controlled(Signal::derive_local(move || rules.get().claim_chests), {
            let intents = Rc::clone(&view.intents);
            move |on: bool| set_rules(config, &intents, id, |rules| rules.claim_chests = on)
        });
    let folder_note = Signal::derive_local(move || {
        rules.get().folder.unwrap_or_else(|| {
            config
                .with(|config| config.record_dir.clone())
                .filter(|dir| !dir.is_empty())
                .map_or_else(
                    || "Default (recording directory, not set)".to_owned(),
                    |dir| default_label(&dir),
                )
        })
    });
    let folder_edit = RwSignal::new_local(false);
    let folder_draft = RwSignal::new_local(String::new());
    let change_folder = move |_: &mut EventCx<'_, events::Click>| {
        folder_draft.set(rules.get_untracked().folder.unwrap_or_default());
        folder_edit.set(true);
    };
    let save_folder: Rc<dyn Fn()> = {
        let intents = Rc::clone(&view.intents);
        Rc::new(move || {
            let folder = folder_draft.get_untracked().trim().to_owned();
            set_rules(config, &intents, id, |rules| {
                rules.folder = (!folder.is_empty()).then_some(folder);
            });
            folder_edit.set(false);
        })
    };
    let default_folder: Rc<dyn Fn()> = {
        let intents = Rc::clone(&view.intents);
        Rc::new(move || {
            set_rules(config, &intents, id, |rules| rules.folder = None);
            folder_edit.set(false);
        })
    };
    let unchanged =
        Signal::derive_local(move || changes(recorded.get(), &rules.get(), prefs.get()).is_empty());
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
            folder_edit.set(false);
            set_rules(config, &intents, id, |rules| {
                *rules = ChannelRules::default();
            });
            let default = ChannelPrefs::default();
            state.set_channel_prefs(id, |prefs| {
                prefs.notify_live = default.notify_live;
                prefs.notify_titles = default.notify_titles;
                prefs.sound = default.sound;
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
                    Subhead(name = "Priorities", place = Place::Daemon)
                    row(class = "setting-row last") {
                        column(class = "s-label") {
                            text(class = "s-label__name") {
                                {move || format!("Watch streaks: number {}", config.with(|config| standing(Earning::Streaks, config, id)))}
                            }
                            text(class = "s-label__name") {
                                {move || format!("Channel points: number {}", config.with(|config| standing(Earning::Points, config, id)))}
                            }
                        }
                        control(
                            class = "btn",
                            tabindex = Focus::Sequential,
                            on:click = move |_| page.set(Page::Priorities)
                        ) {"Change order"}
                    }
                    Subhead(name = "Recording", place = Place::Daemon)
                    SettingSwitch(name = "Record when live", sub = "", checked = record, last = false)
                    SettingSelect(name = "Quality", sub = "", value = quality, options = quality_options, last = false)
                    SettingSwitch(
                        name = "Vertical copy",
                        sub = "Also save the 9:16 picture when the stream sends one.",
                        checked = vertical_copy,
                        last = false
                    )
                    SettingSelect(
                        name = "Keep",
                        sub = "Recordings older than this are deleted.",
                        value = keep,
                        options = keep_options,
                        last = false
                    )
                    row(class = "setting-row last") {
                        column(class = "s-label") {
                            text(class = "s-label__name") {"Folder"}
                            text(class = "s-sub") {{move || folder_note.get()}}
                        }
                        control(class = "btn", tabindex = Focus::Sequential, on:click = change_folder) {"Change"}
                    }
                    if move || folder_edit.get() {
                        row(class = "setting-edit last") {
                            Input(
                                value = folder_draft,
                                placeholder = "Path for this channel",
                                class = "setting-edit__input",
                                on:key_down = enter(&save_folder)
                            )
                            control(
                                class = "btn btn-dark",
                                tabindex = Focus::Sequential,
                                on:click = click(&save_folder)
                            ) {"Save"}
                            control(
                                class = "btn",
                                tabindex = Focus::Sequential,
                                on:click = click(&default_folder)
                            ) {"Use default"}
                        }
                    }
                    Subhead(name = "Notifications", place = Place::ThisPc)
                    SettingSwitch(name = "Goes live", sub = "", checked = notify_live, last = false)
                    SettingSwitch(name = "Title or game changes", sub = "", checked = notify_titles, last = false)
                    SettingSwitch(name = "Sound", sub = "", checked = sound, last = true)
                    Subhead(name = "Points", place = Place::Daemon)
                    SettingSwitch(name = "Claim bonus chests", sub = "", checked = claim_chests, last = true)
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
    let quality = Binding::controlled(
        Signal::derive_local(move || {
            config.with(|config| config.recording.quality.label().to_owned())
        }),
        {
            let intents = Rc::clone(&view.intents);
            move |label: String| {
                if let Some(quality) = PreferredQuality::from_label(&label) {
                    set_recording(config, &intents, |rules| rules.quality = quality);
                }
            }
        },
    );
    let keep = Binding::controlled(
        Signal::derive_local(move || {
            config.with(|config| config.recording.keep.label().to_owned())
        }),
        {
            let intents = Rc::clone(&view.intents);
            move |label: String| {
                if let Some(keep) = keep_from_label(&label) {
                    set_recording(config, &intents, |rules| rules.keep = keep);
                }
            }
        },
    );
    let free_space =
        Signal::derive_local(move || config.with(|config| config.recording.min_free_gb));
    let free_spaces = Signal::derive_local(move || with_current(&FREE_SPACE, free_space.get()));
    let min_free = Binding::controlled(
        Signal::derive_local(move || free_space_label(free_space.get())),
        {
            let intents = Rc::clone(&view.intents);
            move |label: String| {
                let picked = free_spaces
                    .get_untracked()
                    .into_iter()
                    .find(|&gb| free_space_label(gb) == label);
                if let Some(gb) = picked {
                    set_recording(config, &intents, |rules| rules.min_free_gb = gb);
                }
            }
        },
    );
    let record_dir_draft = view.record_dir_draft;
    let edit = view.record_dir_edit;

    view! {
        Subhead(name = "All channels", place = Place::Daemon)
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
        SettingSelect(
            name = "Quality",
            sub = "For channels that are recorded when live.",
            value = quality,
            options = Signal::derive_local(quality_labels),
            last = false
        )
        SettingSelect(
            name = "Keep",
            sub = "Recordings older than this are deleted, except ones made before this setting existed.",
            value = keep,
            options = Signal::derive_local(keep_labels),
            last = false
        )
        SettingSelect(
            name = "Stop when free space is below",
            sub = "Stops recording that stream, and shows an error.",
            value = min_free,
            options = Signal::derive_local(move || free_spaces.get().into_iter().map(free_space_label).collect()),
            last = true
        )
        Subhead(name = "The Record button", place = Place::ThisPc)
        SettingSelect(
            name = "Quality",
            sub = "A quality typed in the Record once form overrides it.",
            value = preferred_quality,
            options = Signal::derive_local(quality_labels),
            last = true
        )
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
    let mentions = settings_switch(
        settings,
        |settings| settings.notifications.mentions,
        |settings, on| settings.notifications.mentions = on,
    );
    let silent = settings_switch(
        settings,
        |settings| !settings.notifications.sound,
        |settings, on| settings.notifications.sound = !on,
    );
    let open_in = Binding::controlled(
        Signal::derive_local(move || {
            settings.with(|settings| settings.notifications.open_in.label().to_owned())
        }),
        move |label: String| {
            if let Some(open_in) = OpenIn::from_label(&label) {
                crate::settings::update(settings, |settings| {
                    settings.notifications.open_in = open_in;
                });
            }
        },
    );
    let mute_secs = Signal::derive_local(move || {
        settings.with(|settings| settings.notifications.mute_after_stream_down_secs)
    });
    let mute_times = Signal::derive_local(move || with_current(&MUTE_TIMES, mute_secs.get()));
    let mute = Binding::controlled(
        Signal::derive_local(move || mute_label(mute_secs.get())),
        move |label: String| {
            let picked = mute_times
                .get_untracked()
                .into_iter()
                .find(|&secs| mute_label(secs) == label);
            if let Some(secs) = picked {
                crate::settings::update(settings, |settings| {
                    settings.notifications.mute_after_stream_down_secs = secs;
                });
            }
        },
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
            name = "Mentions in chat",
            sub = "When someone names you, answers you, or writes in a thread you follow. Shows a toast only while you are in another window.",
            checked = mentions,
            last = false
        )
        SettingSelect(
            name = "Open notifications in",
            sub = "Where a click on a notification takes you.",
            value = open_in,
            options = Signal::derive_local(|| {
                OpenIn::OPTIONS.iter().map(|(_, label)| (*label).to_owned()).collect()
            }),
            last = false
        )
        SettingSwitch(
            name = "Silent notifications",
            sub = "",
            checked = silent,
            last = false
        )
        SettingSelect(
            name = "Ignore title changes after a stream ends",
            sub = "",
            value = mute,
            options = Signal::derive_local(move || mute_times.get().into_iter().map(mute_label).collect()),
            last = true
        )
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

/// The options of a preset select: the built-in ones, the files, and `chosen`
/// even when its file is gone, so the select never shows another one's name.
pub(super) fn preset_options(library: &Library, chosen: &PresetRef) -> Vec<(String, String)> {
    let mut options: Vec<(String, String)> = library
        .entries()
        .into_iter()
        .map(|entry| {
            let label = entry.preset.label();
            let text = if entry.description.is_empty() {
                label.to_owned()
            } else {
                format!("{label}: {}", entry.description)
            };
            (entry.preset.name().to_owned(), text)
        })
        .collect();
    if !options.iter().any(|(name, _)| name == chosen.name()) {
        options.push((
            chosen.name().to_owned(),
            format!("{} (missing)", chosen.label()),
        ));
    }
    options
}

/// A choice of video preset, with what is wrong with the chosen file under it.
#[component]
#[allow(clippy::needless_pass_by_value)]
fn PresetSelect(
    name: &'static str,
    sub: &'static str,
    state: UiState,
    read: fn(&ClientSettings) -> &PresetRef,
    write: fn(&mut ClientSettings, PresetRef),
) -> impl IntoView {
    let settings = state.settings;
    let chosen = Signal::derive_local(move || settings.with(|settings| read(settings).clone()));
    let value = Binding::controlled(
        Signal::derive_local(move || chosen.get().name().to_owned()),
        move |picked: String| {
            crate::settings::update(settings, |settings| {
                write(settings, PresetRef::from(picked));
            });
        },
    );
    let library = Rc::clone(&state.presets);
    let options = Signal::derive_local(move || preset_options(&library, &chosen.get()));
    let library = Rc::clone(&state.presets);
    let problems = Signal::derive_local(move || library.problems(&chosen.get()));
    view! {
        row(class = "setting-row") {
            column(class = "s-label") {
                text(class = "s-label__name") {{name}}
                text(class = "s-sub") {{sub}}
                for problem in move || problems.get(), key = |problem: &String| problem.clone() {
                    text(class = "s-problem") {{problem}}
                }
            }
            NativeSelect(value = value, class = "setting-select", a11y:label = name) {
                for option in move || options.get(), key = |option: &(String, String)| option.clone() {
                    NativeSelectOption(value = option.0.clone()) {{option.1}}
                }
            }
        }
    }
}

fn video_settings(state: &UiState, outputs: Outputs) -> impl IntoView {
    let settings = state.settings;
    let hdr_value = Binding::controlled(
        Signal::derive_local(move || settings.with(|settings| settings.hdr.label().to_owned())),
        move |label: String| {
            if let Some(mode) = HdrMode::from_label(&label) {
                crate::settings::update(settings, |settings| settings.hdr = mode);
            }
        },
    );
    let library = Rc::clone(&state.presets);
    let open_folder: Rc<dyn Fn()> = Rc::new(move || {
        if let Some(folder) = library.folder() {
            crate::notify::open_folder(&folder);
        }
    });
    let toasts = use_toaster();
    let library = Rc::clone(&state.presets);
    let duplicate: Rc<dyn Fn()> = Rc::new(move || {
        let preset = settings.with_untracked(|settings| settings.video_preset.clone());
        let message = match library.duplicate(&preset) {
            Ok(copy) => {
                let message = format!("Now using {}.conf, ready to edit.", copy.name());
                crate::settings::update(settings, |settings| settings.video_preset = copy);
                message
            }
            Err(error) => format!("Could not copy the preset: {error}"),
        };
        if let Some(toasts) = toasts {
            toasts.push(Toast::new(message));
        }
    });
    let watch_quality = Binding::controlled(
        Signal::derive_local(move || {
            settings.with(|settings| settings.watch_quality.label().to_owned())
        }),
        move |label: String| {
            if let Some(quality) = PreferredQuality::from_label(&label) {
                crate::settings::update(settings, |settings| settings.watch_quality = quality);
            }
        },
    );
    let catch_up_speed = Binding::controlled(
        Signal::derive_local(move || settings.with(|settings| settings.catch_up_speed.factor())),
        move |factor: f64| {
            let speed = Speed::of(factor);
            if settings.with_untracked(|settings| settings.catch_up_speed) != speed {
                crate::settings::update(settings, |settings| settings.catch_up_speed = speed);
            }
        },
    );
    let library = Rc::clone(&state.presets);
    let hdr_now = move || match (library.hdr(), settings.with(|settings| settings.hdr)) {
        (None, _) => "",
        (Some(true), _) => "This window is in HDR now.",
        (Some(false), HdrMode::Off) => "This window is in SDR now.",
        (Some(false), _) if cfg!(windows) => {
            "This window is in SDR now, because its display is not in HDR."
        }
        (Some(false), _) => "This window is in SDR now. Siphon has HDR only on Windows.",
    };
    view! {
        row(class = "setting-row") {
            column(class = "s-label") {
                text(class = "s-label__name") {"HDR"}
                text(class = "s-sub") {{hdr_now}}
            }
            NativeSelect(value = hdr_value, class = "setting-select", a11y:label = "HDR") {
                for option in move || HdrMode::OPTIONS.to_vec(), key = |option: &(HdrMode, &'static str)| option.1 {
                    NativeSelectOption(value = option.1) {{option.1}}
                }
            }
        }
        SettingSelect(
            name = "Watch quality",
            sub = "The most a stream on Auto uses. Its player can pick another. Recordings keep their own.",
            value = watch_quality,
            options = Signal::derive_local(quality_labels),
            last = false
        )
        row(class = "setting-row") {
            column(class = "s-label") {
                text(class = "s-label__name") {"Top catch-up speed"}
                text(class = "s-sub") {"How fast a stream far behind live may play to catch up. It slows down as it gets closer."}
            }
            Slider(
                value = catch_up_speed,
                min = 1.1,
                max = Speed::FASTEST.factor(),
                step = 0.1,
                label = "Top catch-up speed",
                class = "setting-slider"
            )
            text(class = "setting-amount") {{move || settings.with(|settings| settings.catch_up_speed).to_string()}}
        }
        PresetSelect(
            name = "Preset",
            sub = "How streams are scaled and tone mapped.",
            state = state.clone(),
            read = |settings: &ClientSettings| &settings.video_preset,
            write = |settings: &mut ClientSettings, preset: PresetRef| settings.video_preset = preset,
        )
        PresetSelect(
            name = "Preset for auxiliary streams",
            sub = "The ones beside a primary stream.",
            state = state.clone(),
            read = |settings: &ClientSettings| &settings.tile_preset,
            write = |settings: &mut ClientSettings, preset: PresetRef| settings.tile_preset = preset,
        )
        row(class = "setting-row") {
            column(class = "s-label") {
                text(class = "s-label__name") {"Your own presets"}
                text(class = "s-sub") {"One .conf file each, with mpv's option names. Saving a file updates the picture."}
            }
            control(
                class = "btn",
                tabindex = Focus::Sequential,
                on:click = click(&duplicate)
            ) {"Copy this preset"}
            control(
                class = "btn",
                tabindex = Focus::Sequential,
                on:click = click(&open_folder)
            ) {"Open folder"}
        }
        SoundSelect(settings = settings, outputs = outputs)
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
    let save_chat = Binding::controlled(
        Signal::derive_local(move || config.with(|config| config.save_chat)),
        {
            let intents = Rc::clone(&view.intents);
            move |on: bool| {
                intents.send(Request::SetSaveChat(on));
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
    let collapse_timeouts = settings_switch(
        settings,
        |settings| settings.chat.collapse_timeouts,
        |settings, on| settings.chat.collapse_timeouts = on,
    );
    let hide_repeats = settings_switch(
        settings,
        |settings| settings.chat.hide_repeats,
        |settings, on| settings.chat.hide_repeats = on,
    );
    let hide_blocked = settings_switch(
        settings,
        |settings| settings.chat.hide_blocked,
        |settings, on| settings.chat.hide_blocked = on,
    );
    let emote_changes = settings_switch(
        settings,
        |settings| settings.chat.emote_changes,
        |settings, on| settings.chat.emote_changes = on,
    );
    let join_raids = settings_switch(
        settings,
        |settings| settings.join_raids,
        |settings, on| settings.join_raids = on,
    );
    view! {
        Subhead(name = "Emotes", place = Place::Daemon)
        SettingSwitch(
            name = "Third-party emotes",
            sub = "7TV, BTTV and FFZ.",
            checked = third_party_emotes,
            last = true
        )
        Subhead(name = "History", place = Place::Daemon)
        SettingSwitch(
            name = "Save chat",
            sub = "Everything said in the chats you have open, with its emotes and badges.",
            checked = save_chat,
            last = true
        )
        Subhead(name = "Look", place = Place::ThisPc)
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
        Subhead(name = "Messages", place = Place::ThisPc)
        SettingSwitch(
            name = "Hide people you've blocked on Twitch",
            sub = "Except in chats you moderate, as on Twitch.",
            checked = hide_blocked,
            last = false
        )
        SettingSwitch(
            name = "Fold repeated timeouts",
            sub = "One line for a person timed out again and again.",
            checked = collapse_timeouts,
            last = false
        )
        SettingSwitch(
            name = "Hide near-repeats",
            sub = "When one person sends almost the same message within seconds.",
            checked = hide_repeats,
            last = false
        )
        SettingSwitch(
            name = "Say when emotes change",
            sub = "A line in chat when the channel adds or removes a 7TV or BTTV emote.",
            checked = emote_changes,
            last = true
        )
        Subhead(name = "Raids", place = Place::ThisPc)
        SettingSwitch(
            name = "Join raids automatically",
            sub = "When a stream you watch raids another channel, that channel takes its place.",
            checked = join_raids,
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

/// One choice out of a few words.
#[component]
fn SettingSelect(
    name: &'static str,
    sub: &'static str,
    value: Binding<String>,
    options: Signal<Vec<String>, LocalStorage>,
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
            NativeSelect(value = value, class = "setting-select", a11y:label = name) {
                for option in move || options.get(), key = |option: &String| option.clone() {
                    NativeSelectOption(value = option.clone()) {{option}}
                }
            }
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
    fn a_report_names_the_daemon_only_when_it_is_another_build() {
        let window = format!("Siphon {}", version_with_commit());
        assert_eq!(build_report(None), window);
        assert_eq!(build_report(Some(version_with_commit())), window);
        assert_eq!(
            build_report(Some("0.5.0 (abc)".to_owned())),
            format!("{window}, daemon 0.5.0 (abc)")
        );
    }

    #[test]
    fn only_what_differs_from_a_new_channel_is_listed() {
        let default = ChannelPrefs::default();
        assert_eq!(changes(false, &ChannelRules::default(), default), [""; 0]);
        let pinned = ChannelPrefs {
            pinned: true,
            ..default
        };
        assert_eq!(
            changes(false, &ChannelRules::default(), pinned),
            [""; 0],
            "a pin is not a setting"
        );
        let quiet = ChannelPrefs {
            notify_live: false,
            ..default
        };
        let rules = ChannelRules {
            keep: Some(Keep::Month),
            ..ChannelRules::default()
        };
        assert_eq!(
            changes(true, &rules, quiet),
            ["Recorded", "Own keep time", "Live alert off"]
        );
    }

    #[test]
    fn a_number_the_list_lacks_is_still_shown() {
        assert_eq!(with_current(&[0, 300, 600], 300), [0, 300, 600]);
        assert_eq!(with_current(&[0, 300, 600], 90), [0, 90, 300, 600]);
        assert_eq!(MUTE_TIMES.map(mute_label)[4], "1 hour");
        assert_eq!(mute_label(90), "90 seconds");
    }
}
