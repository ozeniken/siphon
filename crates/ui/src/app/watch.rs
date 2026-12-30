//! The Watch page: the wall of videos with each stream's controls on its own
//! picture, the bar under it, and the chat dock beside it.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::time::Duration;

use siphon_shared::riffle::ChannelRef;
use siphon_shared::riffle::ChannelView;
use siphon_shared::riffle::RecordingView;
use siphon_shared::riffle::Request;
use siphon_shared::settings::PresetRef;
use zgui::prelude::*;
use zgui::reactive::LocalStorage;
use zgui::reactive::RenderEffect;
use zgui::reactive::RwSignal;
use zgui::reactive::Signal;
use zgui::reactive::StoredValue;
use zgui::runtime::use_window;
use zgui::view::focused_node;
use zgui::vocab::Key;
use zgui::vocab::NamedKey;
use zgui_ui::prelude::*;
use zgui_ui_primitives::Align;
use zgui_ui_primitives::Placement;
use zgui_ui_primitives::Side;

use super::ChannelAvatarProps;
use super::ChatDockBodyProps;
use super::ChatPillProps;
use super::ICON_CHAT;
use super::ICON_CLOSE;
use super::ICON_FS_COMPRESS;
use super::ICON_FS_EXPAND;
use super::ICON_PAUSE;
use super::ICON_PLAY;
use super::ICON_SPEAKER;
use super::ICON_SPEAKER_MUTED;
use super::PendingSeek;
use super::TILE_GAP;
use super::ViewState;
use super::WALL_CAP;
use super::Wall;
use super::WallLayout;
use super::channel_display_name;
use super::chat_hue;
use super::click;
use super::enter;
use super::find_channel;
use super::focused;
use super::follow::FollowButtonProps;
use super::grid_dims;
use super::hue_signal;
use super::is_live;
use super::mini::ICON_MINI;
use super::mini::ICON_MINI_LEAVE;
use super::mini::MiniPlayer;
use super::mini::RESTORE;
use super::name_signal;
use super::offline_signal;
use super::player_menu::PlayerMenuProps;
use super::recordings::RecordingAvatarProps;
use super::recordings::recording_facts;
use super::recordings::recording_name;
use super::seek_target;
use super::settings_page::preset_options;
use super::shown_tiles;
use super::sync::SYNC_COLORS;
use super::sync::sync_color_of;
use super::tabs::TabPill;
use super::tile_gradient;
use super::unread_since;
use super::wall_order;
use crate::format::format_ago;
use crate::format::format_count;
use crate::format::format_duration_ms;
use crate::format::format_uptime;
use crate::riffle::Opening;
use crate::riffle::UiState;
use crate::riffle::followed_rows;

/// How far behind the live edge still reads as live. Twitch lists segments in
/// steps of two seconds, so a stream that was just opened is a few behind.
const LIVE_WITHIN_MS: u64 = 12_000;

/// The same for a stream that was sought back, so one press of the left arrow
/// shows that it is behind.
const CAUGHT_UP_WITHIN_MS: u64 = 4_000;

/// How long the pointer rests before the controls hide.
const CONTROLS_REST: Duration = Duration::from_millis(2500);

/// What the arrow keys seek by, and what J and L do.
const ARROW_SEEK_MS: i64 = 5_000;
const LONG_SEEK_MS: i64 = 10_000;

/// What the up and down keys change the volume by.
const VOLUME_STEP: f32 = 0.05;

/// What one stream's controls show. Its times are in milliseconds, rounded so
/// that a playing stream changes them twice a second; [`Readout`] has the exact
/// ones.
#[derive(Clone, Default, PartialEq)]
pub(super) struct Playback {
    /// Whether it has shown a picture yet, or is heard where there is none.
    pub(super) playing: bool,
    /// Whether it plays without a picture.
    sound_only: bool,
    edge_ms: Option<u64>,
    /// How far behind live it is.
    lag_ms: Option<u64>,
    pub(super) failure: Option<String>,
    sought_back: bool,
    /// Where the recording that plays starts; `None` for a live stream.
    recorded_from_ms: Option<u64>,
}

impl Playback {
    pub(super) fn new(
        playing: bool,
        position_ms: Option<u64>,
        edge_ms: Option<u64>,
        lag_ms: Option<u64>,
        failure: Option<String>,
    ) -> Self {
        let round = |ms: u64| ms / 500 * 500;
        Self {
            playing,
            sound_only: false,
            edge_ms: edge_ms.max(position_ms).map(round),
            lag_ms: lag_ms.map(round),
            failure,
            sought_back: false,
            recorded_from_ms: None,
        }
    }

    pub(super) const fn recorded_from(mut self, start_ms: Option<u64>) -> Self {
        self.recorded_from_ms = start_ms;
        self
    }

    pub(super) const fn sound_only(mut self, sound_only: bool) -> Self {
        self.sound_only = sound_only;
        self
    }

    pub(super) const fn has_picture(&self) -> bool {
        self.playing && !self.sound_only
    }

    /// The part of the broadcast that the seek bar covers: all of it so far, or
    /// what a recording has.
    fn bar_ms(&self) -> Option<(u64, u64)> {
        Some((self.recorded_from_ms.unwrap_or(0), self.edge_ms?))
    }

    /// Notes whether its last seek went behind the live edge.
    pub(super) const fn sought_back(mut self, sought_back: bool) -> Self {
        self.sought_back = sought_back;
        self
    }

    /// How far behind the live edge it is, or `None` where that reads as live.
    fn behind_ms(&self) -> Option<u64> {
        let behind = self.lag_ms?;
        let live_within = if self.sought_back {
            CAUGHT_UP_WITHIN_MS
        } else {
            LIVE_WITHIN_MS
        };
        (behind > live_within).then_some(behind)
    }
}

/// The numbers in a stream's controls that change with every frame. They are apart
/// from [`Playback`] so that such a change only touches what shows them.
#[derive(Clone, Copy, Default, PartialEq)]
pub(super) struct Readout {
    /// How far behind live it is, to a hundredth of a second.
    lag_ms: Option<u64>,
    speed: f32,
    position_ms: Option<u64>,
    edge_ms: Option<u64>,
}

impl Readout {
    pub(super) fn new(
        lag_ms: Option<u64>,
        speed: f32,
        position_ms: Option<u64>,
        edge_ms: Option<u64>,
    ) -> Self {
        Self {
            lag_ms: lag_ms.map(|ms| ms / 10 * 10),
            speed: (speed * 100.0).round() / 100.0,
            position_ms,
            edge_ms,
        }
    }

    /// Where a stream is on its seek bar, which runs from `start_ms` to the live
    /// edge or to the end of a recording.
    fn fraction(&self, start_ms: u64) -> f64 {
        match (self.position_ms, self.edge_ms) {
            (Some(position), Some(edge)) if edge > start_ms => {
                (position.saturating_sub(start_ms) as f64 / (edge - start_ms) as f64).min(1.0)
            }
            _ => 1.0,
        }
    }

    /// How far into a recording from `start_ms` it is, and how long that is.
    fn time_label(&self, start_ms: u64) -> String {
        let since =
            |ms: Option<u64>| format_duration_ms(ms.unwrap_or(start_ms).saturating_sub(start_ms));
        format!("{} / {}", since(self.position_ms), since(self.edge_ms))
    }
}

/// A delay behind live as the controls show it: `-4.27s`, then `-02:36`.
fn lag_label(lag_ms: u64) -> String {
    if lag_ms < 60_000 {
        format!("-{}.{:02}s", lag_ms / 1000, lag_ms % 1000 / 10)
    } else {
        format!("-{}", format_duration_ms(lag_ms))
    }
}

/// Puts the window in full screen or takes it out.
///
/// On Windows a maximized window keeps the size of the work area while it is
/// full screen, which leaves the taskbar's strip uncovered. So it is restored
/// first, and maximized again on the way out.
pub(super) fn toggle_fullscreen(window: &WindowHandle, wall: &Wall) {
    if wall.mini.on().get_untracked() {
        wall.restore_maximized.set(wall.mini.restore(window));
        // Leaving full screen goes back to the size the window has now, so it
        // needs its normal one first.
        let handle = set_timeout(RESTORE, {
            let window = window.clone();
            move || window.set_fullscreen(Some(FullscreenMode::Borderless))
        });
        std::mem::forget(handle);
        return;
    }
    if window.fullscreen().get_untracked().is_some() {
        window.set_fullscreen(None);
        if wall.restore_maximized.take() {
            window.set_maximized(true);
        }
    } else {
        if cfg!(windows) && window.maximized().get_untracked() {
            wall.restore_maximized.set(true);
            window.set_maximized(false);
        }
        window.set_fullscreen(Some(FullscreenMode::Borderless));
    }
}

/// Makes the window the mini player, or gives it its size back.
fn toggle_mini(window: &WindowHandle, wall: &Wall) {
    if wall.mini.on().get_untracked() {
        wall.mini.leave(window);
    } else {
        wall.mini.enter(window, wall.restore_maximized.take());
    }
}

/// The player's keys, for the focused stream. A control that uses a key itself,
/// such as a slider, does not let it get here.
pub(super) fn player_key(
    ev: &EventCx<'_, events::KeyDown>,
    window: &WindowHandle,
    state: &UiState,
    view: &ViewState,
    toasts: Option<&ToastQueue>,
) {
    let modifiers = ev.modifiers;
    if focus_is_text_entry() || modifiers.control() || modifiers.alt() || modifiers.meta() {
        return;
    }
    let wall = &view.wall;
    let channels = state.channels.get_untracked();
    let members: Vec<(u64, bool)> = wall
        .members(&channels)
        .into_iter()
        .map(|id| (id, is_live(&channels, id)))
        .collect();
    let anchor = wall.anchor.get_untracked();
    let recorded = wall
        .recording
        .with_untracked(|recording| recording.as_ref().map(|recording| recording.key().channel));
    let Some(id) = recorded.or_else(|| focused(&shown_tiles(&members, anchor), anchor)) else {
        return;
    };
    let volume = |by: f32| wall.set_volume(id, (wall.gain_for(id) + by).clamp(0.0, 1.0));
    match &ev.key {
        // Space on a button presses it.
        Key::Named(NamedKey::Space) if focused_node().get_untracked().is_none() => {
            if !ev.repeat {
                wall.toggle_paused(id);
            }
        }
        Key::Named(NamedKey::ArrowLeft) => view.seek_by.run((id, -ARROW_SEEK_MS)),
        Key::Named(NamedKey::ArrowRight) => view.seek_by.run((id, ARROW_SEEK_MS)),
        Key::Named(NamedKey::ArrowUp) => volume(VOLUME_STEP),
        Key::Named(NamedKey::ArrowDown) => volume(-VOLUME_STEP),
        Key::Named(NamedKey::End) => view.seek_live.run(id),
        Key::Character(key) if !modifiers.shift() => match key.to_lowercase().as_str() {
            "j" => view.seek_by.run((id, -LONG_SEEK_MS)),
            "l" => view.seek_by.run((id, LONG_SEEK_MS)),
            "k" if ev.repeat => {}
            "k" => wall.toggle_paused(id),
            "m" => wall.toggle_mute(id),
            "f" => toggle_fullscreen(window, wall),
            "i" => toggle_mini(window, wall),
            _ => return,
        },
        Key::Character(key) if key.eq_ignore_ascii_case("p") => next_preset(state, toasts),
        _ => return,
    }
    wall.keys_used.set(true);
    wall.controls_idle.set(false);
    ev.prevent_default();
}

/// Gives the focused stream the next preset of the list, and says which.
fn next_preset(state: &UiState, toasts: Option<&ToastQueue>) {
    let chosen = state
        .settings
        .with_untracked(|settings| settings.preset(true).clone());
    let options = preset_options(&state.presets, &chosen);
    let at = options.iter().position(|(name, _)| name == chosen.name());
    let next = at.map_or(0, |at| (at + 1) % options.len());
    let Some((name, label)) = options.into_iter().nth(next) else {
        return;
    };
    crate::settings::update(state.settings, |settings| {
        settings.set_preset(true, PresetRef::from(name));
    });
    if let Some(toasts) = toasts {
        toasts.push(Toast::new(label).duration(Duration::from_secs(2)));
    }
}

#[component]
#[allow(
    clippy::needless_pass_by_value,
    clippy::redundant_clone,
    clippy::too_many_lines
)]
pub(super) fn WatchView(state: UiState, view: ViewState) -> impl IntoView {
    let window = use_window();
    let wall = view.wall.clone();
    let channels = state.channels;
    let timers = Timers::current();
    let anchor_sig = wall.anchor;
    let selected_sig = wall.selected;
    let active_chat_sig = wall.active_chat;

    let recording = wall.recording;
    let members = Signal::derive_local({
        move || {
            let known: Vec<u64> = channels
                .get()
                .iter()
                .map(|row| row.with_untracked(|channel| channel.id))
                .collect();
            wall_order(&known, anchor_sig.get(), &selected_sig.get())
        }
    });
    let live_tiles = Signal::derive_local(move || {
        let members: Vec<(u64, bool)> = members
            .get()
            .into_iter()
            .map(|id| {
                let row = find_channel(channels, id);
                (id, row.is_some_and(|row| row.with(|channel| channel.live)))
            })
            .collect();
        shown_tiles(&members, anchor_sig.get())
    });
    let tiles = Signal::derive_local(move || {
        recording.with(|recording| {
            recording.as_ref().map_or_else(
                || live_tiles.get(),
                |recording| vec![recording.key().channel],
            )
        })
    });
    let focus = Signal::derive_local(move || focused(&tiles.get(), anchor_sig.get()));
    // The chats of the wall's channels, which stay open behind a recording.
    let active_chat = Signal::derive_local(move || {
        let members = members.get();
        active_chat_sig
            .get()
            .filter(|id| members.contains(id))
            .or_else(|| focused(&live_tiles.get(), anchor_sig.get()))
    });
    let empty = Signal::derive_local(move || tiles.get().is_empty());
    let mini_on = wall.mini.on();
    // The mini player has room for the focused one alone.
    let tiles = Signal::derive_local(move || {
        if mini_on.get() {
            focus.get().into_iter().collect()
        } else {
            tiles.get()
        }
    });

    let wall_ref = NodeRef::new();
    let wall_size = wall_ref.observe_border_size();
    let window_size = {
        let window = window.clone();
        Signal::derive_local(move || window.size().get())
    };
    let layout = Signal::derive_local(move || {
        let count = tiles.get().len().clamp(1, WALL_CAP);
        let (cols, rows) = grid_dims(count);
        let measured = wall_size.get().map(|size| {
            let scale = wall_ref.scale();
            let scale = if scale > 0.0 { scale } else { 1.0 };
            (size.width.0 / scale, size.height.0 / scale)
        });
        // A freshly remounted Watch view has not received its border size
        // yet (and may not until the next resize); fall back to the window
        // size minus the fixed top bar, stream bar and chat dock instead of
        // collapsing every tile to the 80 px minimum.
        let (area_w, area_h) = match measured {
            Some((width, height)) if width > 1.0 && height > 1.0 => (width, height),
            _ => {
                let size = window_size.get();
                (
                    (size.width.0 - 340.0).max(0.0),
                    (size.height.0 - 108.0).max(0.0),
                )
            }
        };
        let tile_w_by_w = (cols as f32 - 1.0).mul_add(-TILE_GAP, area_w) / cols as f32;
        let tile_h_by_h = (rows as f32 - 1.0).mul_add(-TILE_GAP, area_h) / rows as f32;
        let tile_w = tile_w_by_w.min(tile_h_by_h * 16.0 / 9.0).floor().max(80.0);
        let tile_h = (tile_w * 9.0 / 16.0).floor();
        WallLayout {
            tile_w,
            tile_h,
            cols,
        }
    });

    // The controls hide once the pointer has rested, and come back with it.
    let idle_slot: Rc<RefCell<Option<zgui::view::TimeoutHandle>>> = Rc::new(RefCell::new(None));
    let arm_idle: Rc<dyn Fn()> = Rc::new({
        let wall = wall.clone();
        let slot = Rc::clone(&idle_slot);
        let timers = timers.clone();
        move || {
            *slot.borrow_mut() = None;
            if let Some(timers) = &timers {
                let wall = wall.clone();
                let handle = timers.set_timeout(CONTROLS_REST, move || {
                    wall.controls_idle.set(true);
                    wall.keys_used.set(false);
                });
                *slot.borrow_mut() = Some(handle);
            }
        }
    });
    let poke = {
        let wall = wall.clone();
        let arm_idle = Rc::clone(&arm_idle);
        move |_: &mut EventCx<'_, events::PointerMove>| {
            wall.controls_idle.set(false);
            arm_idle();
        }
    };
    // Whatever shows the controls, a key included, starts the wait over.
    let shown_effect = RenderEffect::new({
        let wall = wall.clone();
        let playback = wall.playback;
        move |_previous: Option<()>| {
            wall.keys_used.track();
            playback.track();
            if wall.keys_used.get_untracked() && idle_slot.borrow().is_none() {
                arm_idle();
            }
        }
    });
    let _shown_effect = StoredValue::new_local(shown_effect);

    // The daemon joins the union of every connection's desired rooms, so
    // this connection announces its wall members whenever they change.
    let rooms_effect = RenderEffect::new({
        let intents = Rc::clone(&view.intents);
        move |previous: Option<Vec<u64>>| {
            let members = members.get();
            if previous.as_ref() != Some(&members) {
                intents.send(Request::ChatSetRooms(members.clone()));
            }
            members
        }
    });
    let _rooms_effect = StoredValue::new_local(rooms_effect);
    // And again on every snapshot and health change, equal or not: a new
    // connection starts with no rooms, whichever daemon it reaches.
    let rejoin_effect = RenderEffect::new({
        let intents = Rc::clone(&view.intents);
        let conn = state.conn;
        move |previous: Option<()>| {
            conn.track();
            if previous.is_some() {
                intents.send(Request::ChatSetRooms(members.get_untracked()));
            }
        }
    });
    let _rejoin_effect = StoredValue::new_local(rejoin_effect);

    // Unread counts: messages arriving in a non-active channel accumulate, and
    // switching to a channel clears its count.
    let unread_effect = RenderEffect::new({
        let wall = wall.clone();
        let rooms = state.chat_rooms;
        let settings = state.settings;
        move |_previous: Option<()>| {
            let active = active_chat.get();
            let mut unread = (*wall.unread.get_untracked()).clone();
            let mut changed = false;
            let hide_blocked = settings.with_untracked(|settings| settings.chat.hide_blocked);
            let mut seen = wall.seen_messages.borrow_mut();
            for row in rooms.get().iter() {
                row.with(|room| {
                    let new = unread_since(&room.recent, seen.get(&room.channel), hide_blocked);
                    if active == Some(room.channel) {
                        changed |= unread.remove(&room.channel).is_some();
                    } else if new > 0 {
                        *unread.entry(room.channel).or_insert(0) += new;
                        changed = true;
                    }
                    if let Some(last) = room.recent.last() {
                        seen.insert(room.channel, (last.id(), last.at_ms()));
                    }
                });
            }
            drop(seen);
            if changed {
                wall.unread.set(Rc::new(unread));
            }
        }
    });
    let _unread_effect = StoredValue::new_local(unread_effect);

    let row_state = StoredValue::new_local(state.clone());
    let row_view = StoredValue::new_local(view.clone());
    let bar_state = state.clone();
    let bar_view = view.clone();
    let pick_state = StoredValue::new_local(state.clone());
    let pick_view = StoredValue::new_local(view.clone());
    let chat_pill = TabPill::new();
    let pill_state = StoredValue::new_local(state.clone());
    let pill_view = StoredValue::new_local(view.clone());
    let dock_state = state.clone();
    let dock_view = view.clone();
    let chat_closed = wall.chat_closed;
    let frame_pulse = wall.frame_pulse;

    view! {
        row(class = "watch-wrap", class:picking = move || empty.get(), class:recorded = move || recording.with(Option::is_some), on:pointer_move = poke) {
            column(class = "video-col") {
                if move || empty.get() {
                    if move || mini_on.get() {
                        { mini_ended(pick_view.with_value(|view| view.wall.mini.clone())) }
                    } else {
                        StreamPicker(state = pick_state.get_value(), view = pick_view.get_value(), members = members)
                    }
                } else {
                    box(class = "wall-wrap", node_ref = wall_ref) {
                        column(class = "wall-grid", a11y:label = "Streams") {
                            // Keyed by the whole row: any change to it remounts its
                            // tiles, which binds their surface nodes again. A tile
                            // kept across a rebuild lost its node, and its video.
                            for row_ids in move || {
                                let list = tiles.get();
                                let cols = layout.get().cols.max(1);
                                list.chunks(cols).map(<[u64]>::to_vec).collect::<Vec<_>>()
                            }, key = |row_ids: &Vec<u64>| row_ids.clone() {
                                WallRow(
                                    ids = row_ids,
                                    state = row_state.get_value(),
                                    view = row_view.get_value(),
                                    layout = layout,
                                    focus = focus
                                )
                            }
                        }
                        // The change that makes ZGUI draw the next video frame.
                        box(class = "frame-pulse", class:odd = move || frame_pulse.get()) {}
                    }
                    StreamBar(
                        state = bar_state.clone(),
                        view = bar_view.clone(),
                        members = members,
                        focus = focus
                    )
                }
            }

            column(class = "chat-dock", a11y:label = "Chat") {
                row(class = "chat-head") {
                    if move || members.get().len() < 2 {
                        text(class = "chat-title") {"Chat"}
                    } else {
                        row(class = "chat-pills", a11y:role = Role::TabList, a11y:label = "Chats") {
                            { chat_pill.mark() }
                            for id in move || members.get(), key = |id: &u64| *id {
                                ChatPill(
                                    id = id,
                                    state = pill_state.get_value(),
                                    view = pill_view.get_value(),
                                    active = active_chat,
                                    pill = chat_pill
                                )
                            }
                        }
                    }
                    control(
                        class = "icon-btn chat-hide",
                        tabindex = Focus::Sequential,
                        a11y:label = "Hide chat",
                        on:click = {
                            let wall = wall.clone();
                            move |_| {
                                chat_closed.set(true);
                                wall.chat_open.set(false);
                            }
                        }
                    ) {
                        vector(class = "icon", prop:svg = ICON_CHAT_HIDE)
                    }
                }
                ChatDockBody(
                    state = dock_state,
                    view = dock_view,
                    active = active_chat
                )
            }
        }
    }
}

#[component]
#[allow(clippy::needless_pass_by_value, clippy::redundant_clone)]
fn WallRow(
    ids: Vec<u64>,
    state: UiState,
    view: ViewState,
    layout: Signal<WallLayout, LocalStorage>,
    focus: Signal<Option<u64>, LocalStorage>,
) -> impl IntoView {
    view! {
        row(class = "wall-row") {
            for id in move || ids.clone(), key = |id: &u64| *id {
                WallTile(
                    id = id,
                    state = state.clone(),
                    view = view.clone(),
                    layout = layout,
                    focus = focus
                )
            }
        }
    }
}

/// One stream on the wall: its picture, and its own controls over it while the
/// pointer is there.
#[component]
#[allow(
    clippy::needless_pass_by_value,
    clippy::redundant_clone,
    clippy::too_many_lines
)]
fn WallTile(
    id: u64,
    state: UiState,
    view: ViewState,
    layout: Signal<WallLayout, LocalStorage>,
    focus: Signal<Option<u64>, LocalStorage>,
) -> impl IntoView {
    let window = use_window();
    let channels = state.channels;
    let wall = view.wall.clone();
    let recording = wall.recording;
    let recorded = Signal::derive_local(move || recording.with(Option::is_some));
    let live_name = name_signal(channels, id);
    let display_name = Signal::derive_local(move || {
        recording.get().map_or_else(
            || live_name.get(),
            |recording| recording_name(channels, &recording),
        )
    });
    let channel_offline = offline_signal(channels, id);
    let offline = Signal::derive_local(move || !recorded.get() && channel_offline.get());
    let hue = hue_signal(channels, id);
    let playback_sig = wall.playback;
    let playback = Signal::derive_local(move || {
        playback_sig.with(|playback| playback.get(&id).cloned().unwrap_or_default())
    });
    let playing = Signal::derive_local(move || playback.with(|playback| playback.playing));
    let has_picture = Signal::derive_local(move || playback.with(Playback::has_picture));
    let channel = Signal::derive_local(move || find_channel(channels, id));
    let failure = Signal::derive_local(move || playback.with(|playback| playback.failure.clone()));
    // None too while a recording that can't be played is all there is to show.
    let recorded_from =
        Signal::derive_local(move || playback.with(|playback| playback.recorded_from_ms));
    let behind = Signal::derive_local(move || playback.with(Playback::behind_ms));
    let has_lag = Signal::derive_local(move || playback.with(|playback| playback.lag_ms.is_some()));
    let alone = Signal::derive_local(move || layout.get().cols == 1);
    let main = Signal::derive_local(move || focus.get() == Some(id));
    // Every tile binds its own surface handle from the wall registry;
    // the tick publishes each tile's bounds for the renderer's
    // per-tile video passes.
    let surface_ref = wall.surface_for(id);
    // The channel may be opened from a list that shows no previews, so the tile
    // asks for its own.
    // It is of the live stream: no use offline, or for a recording.
    let loading = Signal::derive_local(move || !playing.get() && !offline.get() && !recorded.get());
    let previews = state.previews.clone();
    let refresh = RenderEffect::new({
        let previews = previews.clone();
        let intents = Rc::clone(&view.intents);
        let conn = state.conn;
        move |_previous: Option<()>| {
            conn.track();
            if loading.get() {
                previews.refresh(&[id], &intents);
            }
        }
    });
    let _refresh = StoredValue::new_local(refresh);
    let preview = Signal::derive_local(move || {
        if loading.get() {
            previews.source(id)
        } else {
            None
        }
    });
    let background = Signal::derive_local(move || {
        // The decoded frame is under this box, which paints nothing then. The
        // blur is see-through at the tile's edges, where the color would show.
        if has_picture.get() || preview.get().is_some() {
            "none".to_owned()
        } else {
            tile_gradient(hue.get())
        }
    });
    let groups = wall.groups;
    let group_color = Signal::derive_local(move || {
        let color = groups.with(|groups| sync_color_of(groups, id))?;
        Some(SYNC_COLORS[color].1.to_owned())
    });

    let hovered = RwSignal::new_local(false);
    let menu_open = RwSignal::new_local(false);
    let mini_on = wall.mini.on();
    let tiny = Signal::derive_local(move || layout.get().tile_w < 380.0);
    let paused_sig = wall.paused;
    let paused = Signal::derive_local(move || paused_sig.with(|paused| paused.contains(&id)));
    let shown = Signal::derive_local({
        let idle = wall.controls_idle;
        let keys = wall.keys_used;
        move || {
            (menu_open.get() && !mini_on.get() || paused.get()) && !offline.get()
                || !idle.get() && (hovered.get() || (keys.get() && focus.get() == Some(id)))
        }
    });

    let readouts = wall.readouts;
    // Hidden controls keep their last numbers instead of being laid out again
    // for each frame.
    let readout = Signal::derive_local(move || {
        let of = |readouts: &HashMap<u64, Readout>| readouts.get(&id).copied().unwrap_or_default();
        if shown.get() {
            readouts.with(of)
        } else {
            readouts.with_untracked(of)
        }
    });

    let muted_sig = wall.muted;
    let gain_sig = wall.gain;
    let muted = Signal::derive_local(move || {
        muted_sig.with(|muted| muted.get(&id).copied().unwrap_or(false))
    });
    let volume = Signal::derive_local(move || {
        if muted.get() {
            0.0
        } else {
            f64::from(gain_sig.with(|gain| gain.get(&id).copied().unwrap_or(1.0))).min(1.0)
        }
    });
    let volume_binding = Binding::controlled(volume, {
        let wall = wall.clone();
        move |value: f64| wall.set_volume(id, value as f32)
    });
    let solo_sig = wall.solo;
    let soloed = Signal::derive_local(move || solo_sig.with(|solo| solo.contains_key(&id)));
    let catching_up = wall.catching_up(id);
    let chat_shown = Signal::derive_local({
        let open = wall.chat_open;
        let closed = wall.chat_closed;
        let window = window.clone();
        move || {
            if window.fullscreen().get().is_some() {
                open.get()
            } else {
                !closed.get()
            }
        }
    });

    let start_watch = view.start_watch;
    let remove_stream = view.remove_stream;
    let seek_live = view.seek_live;
    let toggle_mute = {
        let wall = wall.clone();
        move |_: &mut EventCx<'_, events::Click>| wall.toggle_mute(id)
    };
    let toggle_paused = {
        let wall = wall.clone();
        move |_: &mut EventCx<'_, events::Click>| wall.toggle_paused(id)
    };
    // The picture has the focus after a click on it. Space there pauses, and
    // Enter picks the stream like the click.
    let body_key = {
        let wall = wall.clone();
        move |ev: &mut EventCx<'_, events::KeyDown>| {
            if matches!(ev.key, Key::Named(NamedKey::Space)) {
                if !ev.repeat {
                    wall.toggle_paused(id);
                }
                ev.prevent_default();
                ev.stop_propagation();
            }
        }
    };
    let stored_wall = StoredValue::new_local(wall.clone());
    let toggle_solo = move |_: &mut EventCx<'_, events::Click>| {
        stored_wall.with_value(|wall| wall.toggle_solo(id));
    };
    let toggle_catch_up = {
        let wall = wall.clone();
        move |_: &mut EventCx<'_, events::Click>| wall.toggle_catch_up(id)
    };
    let toggle_chat = {
        let wall = wall.clone();
        let window = window.clone();
        move |_: &mut EventCx<'_, events::Click>| {
            if window.fullscreen().get_untracked().is_some() {
                wall.chat_open.update(|open| *open = !*open);
            } else {
                wall.chat_closed.update(|closed| *closed = !*closed);
            }
        }
    };
    let fullscreen = {
        let wall = wall.clone();
        let window = window.clone();
        move || toggle_fullscreen(&window, &wall)
    };
    let fullscreen_button = fullscreen.clone();
    let mini = StoredValue::new_local(wall.mini.clone());
    let drag_window = window.clone();
    let mini_button = {
        let wall = wall.clone();
        move |_: &mut EventCx<'_, events::Click>| toggle_mini(&window, &wall)
    };
    let mini_leave = mini_button.clone();
    let picture_window = use_window();
    // A press on a control is not one on the picture, which moves the mini player.
    let hold = move |ev: &mut EventCx<'_, events::PointerDown>| {
        if mini_on.get_untracked() {
            ev.stop_propagation();
        }
    };
    let wall_pointer = wall.clone();
    let bar_view = view.clone();
    let menu_view = view.clone();
    let menu_state = state.clone();
    let sound_state = StoredValue::new_local(state.clone());

    view! {
        column(
            class = "wall-tile",
            class:playing = move || playing.get(),
            class:focused = move || !alone.get() && focus.get() == Some(id),
            class:shown = move || shown.get(),
            class:compact = move || layout.get().tile_w < 560.0,
            class:tiny = move || tiny.get(),
            style:width = move || Some(format!("{:.0}px", layout.get().tile_w)),
            style:height = move || Some(format!("{:.0}px", layout.get().tile_h)),
            on:pointer_enter = move |_| {
                hovered.set(true);
                wall_pointer.controls_idle.set(false);
            },
            on:pointer_leave = move |_| hovered.set(false),
            on:pointer_down = move |ev: &mut EventCx<'_, events::PointerDown>| {
                mini.with_value(|mini| mini.press(ev));
            },
            on:pointer_move = move |ev: &mut EventCx<'_, events::PointerMove>| {
                mini.with_value(|mini| mini.drag(ev, &drag_window));
            },
            on:pointer_up = move |_| mini.with_value(MiniPlayer::release)
        ) {
            control(
                class = "wall-body",
                tabindex = Focus::Sequential,
                a11y:label = move || format!("Focus {}", display_name.get()),
                on:click = move |_| start_watch.run(id),
                on:key_down = body_key,
                on:double_click = move |_| {
                    if mini_on.get_untracked() {
                        mini.with_value(|mini| mini.leave(&picture_window));
                    } else {
                        fullscreen();
                    }
                }
            ) {
                box(
                    class = "wall-video",
                    class:playing = move || has_picture.get(),
                    node_ref = surface_ref,
                    style:background-image = move || Some(background.get())
                ) {
                    if move || playing.get() && !has_picture.get() {
                        column(class = "tile-sound") {
                            for channel in move || channel.get(), key = move |_: &RwSignal<ChannelView, LocalStorage>| id {
                                ChannelAvatar(state = sound_state.get_value(), channel = channel)
                            }
                            text(class = "tile-note") {"Audio only"}
                        }
                    }
                    if move || preview.get().is_some() {
                        image(class = "wall-preview", src = move || preview.get())
                    }
                    if move || failure.get().is_some() {
                        text(class = "tile-note") {{move || failure.get().unwrap_or_default()}}
                    }
                    if move || !playing.get() && failure.get().is_none() {
                        text(class = "tile-note") {{move || if offline.get() {
                            format!("{} is offline. The stream starts here when it goes live.", display_name.get())
                        } else {
                            format!("Starting {}…", display_name.get())
                        }}}
                    }
                }
            }
            row(class = "tile-top") {
                if move || group_color.get().is_some() {
                    box(
                        class = "tile-group",
                        style:background-color = move || group_color.get()
                    ) {}
                }
                box(class = "tile-name") {
                    text {{move || display_name.get()}}
                }
                spacer()
                if move || mini_on.get() {
                    control(
                        class = "icon-btn",
                        tabindex = Focus::Sequential,
                        a11y:label = "Back to the full window",
                        on:pointer_down = hold,
                        on:click = mini_leave.clone()
                    ) {
                        vector(class = "icon", prop:svg = ICON_MINI_LEAVE)
                    }
                } else {
                    control(
                        class = "icon-btn",
                        tabindex = Focus::Sequential,
                        a11y:label = move || if recorded.get() {
                            "Close recording".to_owned()
                        } else {
                            format!("Stop watching {}", display_name.get())
                        },
                        on:click = move |_| remove_stream.run(id)
                    ) {
                        vector(class = "icon icon-close", prop:svg = ICON_CLOSE)
                    }
                }
            }
            column(class = "tile-bottom", on:pointer_down = hold) {
                if move || !offline.get() {
                    SeekBar(id = id, view = bar_view.clone(), playback = playback, readout = readout, paused = paused)
                }
                row(class = "tile-controls") {
                    if move || !offline.get() {
                        control(
                            class = "icon-btn",
                            tabindex = Focus::Sequential,
                            a11y:label = move || if paused.get() { "Play" } else { "Pause" },
                            on:click = toggle_paused.clone()
                        ) {
                            if move || paused.get() {
                                vector(class = "icon", prop:svg = ICON_PLAY)
                            } else {
                                vector(class = "icon", prop:svg = ICON_PAUSE)
                            }
                        }
                    }
                    control(
                        class = "icon-btn",
                        tabindex = Focus::Sequential,
                        a11y:label = move || if muted.get() { "Unmute" } else { "Mute" },
                        on:click = toggle_mute
                    ) {
                        if move || muted.get() || volume.get() <= 0.0 {
                            vector(class = "icon", prop:svg = ICON_SPEAKER_MUTED)
                        } else {
                            vector(class = "icon", prop:svg = ICON_SPEAKER)
                        }
                    }
                    Slider(
                        value = volume_binding,
                        min = 0.0,
                        max = 1.0,
                        step = 0.05,
                        label = "Volume",
                        class = "tile-volume"
                    )
                    if move || !alone.get() {
                        control(
                            class = "text-btn tile-solo",
                            class:on = move || soloed.get(),
                            tabindex = Focus::Sequential,
                            a11y:label = move || if soloed.get() { "Hear every stream" } else { "Hear only this stream" },
                            on:click = toggle_solo
                        ) {"Solo"}
                    }
                    if move || recorded_from.get().is_some() {
                        text(class = "tile-behind") {
                            {move || {
                                let start_ms = recorded_from.get().unwrap_or_default();
                                readout.get().time_label(start_ms)
                            }}
                        }
                    }
                    if move || playing.get() && !recorded.get() && !paused.get() && behind.get().is_none() {
                        row(class = "tile-live") {
                            box(class = "tile-live__dot") {}
                            text(class = "tile-live__word") {"LIVE"}
                        }
                    }
                    if move || playing.get() && has_lag.get() {
                        text(class = "tile-behind") {
                            {move || readout.get().lag_ms.map_or_else(String::new, lag_label)}
                        }
                    }
                    if move || !recorded.get() && (behind.get().is_some() || paused.get()) {
                        control(
                            class = "text-btn",
                            tabindex = Focus::Sequential,
                            on:click = move |_| seek_live.run(id)
                        ) {"Skip to live"}
                    }
                    spacer()
                    if move || !offline.get() && !recorded.get() {
                        control(
                            class = "text-btn tile-catch-up",
                            class:on = move || catching_up.get(),
                            tabindex = Focus::Sequential,
                            a11y:label = "Catch up: play faster to stay at the live edge",
                            on:click = toggle_catch_up.clone()
                        ) {
                            text {{move || if catching_up.get() {
                                format!("Catch up {:.2}×", readout.get().speed)
                            } else {
                                "Catch up".to_owned()
                            }}}
                        }
                    }
                    if move || !recorded.get() && !mini_on.get() && focus.get() == Some(id) {
                        control(
                            class = "icon-btn",
                            class:on = move || chat_shown.get(),
                            tabindex = Focus::Sequential,
                            a11y:label = move || if chat_shown.get() { "Hide chat" } else { "Show chat" },
                            on:click = toggle_chat.clone()
                        ) {
                            vector(class = "icon", prop:svg = ICON_CHAT)
                        }
                    }
                    if move || !offline.get() && !mini_on.get() {
                        PlayerMenu(id = id, state = menu_state.clone(), view = menu_view.clone(), alone = alone, main = main, tiny = tiny, open = menu_open)
                    }
                    if move || focus.get() == Some(id) && !mini_on.get() {
                        control(
                            class = "icon-btn",
                            tabindex = Focus::Sequential,
                            a11y:label = "Mini player",
                            on:click = mini_button.clone()
                        ) {
                            vector(class = "icon", prop:svg = ICON_MINI)
                        }
                    }
                    control(
                        class = "icon-btn",
                        tabindex = Focus::Sequential,
                        a11y:label = "Full screen",
                        on:click = move |_| fullscreen_button()
                    ) {
                        vector(class = "icon fs-expand", prop:svg = ICON_FS_EXPAND)
                        vector(class = "icon fs-compress", prop:svg = ICON_FS_COMPRESS)
                    }
                }
            }
        }
    }
}

/// What the mini player shows once its stream is over: the window stays small,
/// so that it does not cover what somebody is doing.
fn mini_ended(mini: MiniPlayer) -> impl IntoView {
    let window = use_window();
    let move_drag = window.move_drag_handler();
    let no_drag = window.no_drag_handler();

    view! {
        column(class = "mini-ended", on:pointer_down = move_drag) {
            text {"The stream has ended"}
            control(
                class = "btn",
                tabindex = Focus::Sequential,
                on:pointer_down = no_drag,
                on:click = move |_| mini.leave(&window)
            ) {"Open Siphon"}
        }
    }
}

/// The seek bar of one stream, from the start of its broadcast to the live
/// edge, or of a recording. A drag shows where it would land and seeks once it is let go.
#[component]
#[allow(clippy::needless_pass_by_value)]
fn SeekBar(
    id: u64,
    view: ViewState,
    playback: Signal<Playback, LocalStorage>,
    readout: Signal<Readout, LocalStorage>,
    paused: Signal<bool, LocalStorage>,
) -> impl IntoView {
    let track = NodeRef::new();
    // Where the pointer is on the bar, as a share of it.
    let pointed = RwSignal::new_local(None::<f64>);
    let dragging = RwSignal::new_local(false);
    let seek_to = view.seek_to;
    let share_at = move |x_css: f32| {
        let area = track.window_bounds()?;
        (area.size.width.0 > 0.0).then(|| {
            let x = x_css.mul_add(track.scale(), -area.origin.x.0);
            f64::from(x / area.size.width.0).clamp(0.0, 1.0)
        })
    };
    let target_ms = move |share: f64, (start_ms, end_ms): (u64, u64)| {
        start_ms + (share * end_ms.saturating_sub(start_ms) as f64) as u64
    };
    let shown = Signal::derive_local(move || {
        pointed.get().filter(|_| dragging.get()).unwrap_or_else(|| {
            // A paused stream falls behind before it no longer reads as live.
            let start_ms = playback.with(|playback| {
                playback
                    .recorded_from_ms
                    .or_else(|| (paused.get() || playback.behind_ms().is_some()).then_some(0))
            });
            start_ms.map_or(1.0, |start_ms| readout.get().fraction(start_ms))
        })
    });
    let bubble = Signal::derive_local(move || {
        let bar_ms @ (start_ms, edge_ms) = playback.with(Playback::bar_ms)?;
        let at_ms = target_ms(pointed.get()?, bar_ms);
        if playback.with(|playback| playback.recorded_from_ms.is_some()) {
            return Some(format_duration_ms(at_ms - start_ms));
        }
        Some(match seek_target(at_ms, Some(edge_ms)) {
            PendingSeek::LiveEdge => "Live".to_owned(),
            PendingSeek::Precise(at_ms) => format!(
                "{} (-{})",
                format_duration_ms(at_ms),
                format_duration_ms(edge_ms - at_ms)
            ),
        })
    });
    let percent = |share: f64| Some(format!("{:.3}%", share * 100.0));

    view! {
        box(
            class = "seek",
            class:dragging = move || dragging.get(),
            a11y:label = "Seek",
            on:pointer_down = move |ev: &mut EventCx<'_, events::PointerDown>| {
                ev.capture_pointer();
                dragging.set(true);
                pointed.set(share_at(ev.position.x.0));
            },
            on:pointer_move = move |ev: &mut EventCx<'_, events::PointerMove>| {
                pointed.set(share_at(ev.position.x.0));
            },
            on:pointer_up = move |ev: &mut EventCx<'_, events::PointerUp>| {
                ev.release_pointer();
                if !dragging.get_untracked() {
                    return;
                }
                dragging.set(false);
                let bar_ms = playback.with_untracked(Playback::bar_ms);
                if let (Some(share), Some(bar_ms)) = (share_at(ev.position.x.0), bar_ms) {
                    seek_to.run((id, target_ms(share, bar_ms)));
                }
            },
            on:pointer_cancel = move |ev: &mut EventCx<'_, events::PointerCancel>| {
                ev.release_pointer();
                dragging.set(false);
                pointed.set(None);
            },
            on:pointer_leave = move |_| if !dragging.get_untracked() {
                pointed.set(None);
            }
        ) {
            box(class = "seek__track", node_ref = track) {
                box(class = "seek__played", style:width = move || percent(shown.get())) {}
                box(class = "seek__thumb", style:left = move || percent(shown.get())) {}
                if move || bubble.get().is_some() {
                    // Kept off the ends, where the tile would cut it.
                    box(
                        class = "seek__bubble",
                        style:left = move || pointed.get().and_then(|share| percent(share.clamp(0.08, 0.92)))
                    ) {
                        text {{move || bubble.get().unwrap_or_default()}}
                    }
                }
            }
        }
    }
}

/// The bar under the video: what the focused stream is, and what is on the
/// wall.
#[component]
#[allow(clippy::needless_pass_by_value, clippy::redundant_clone)]
fn StreamBar(
    state: UiState,
    view: ViewState,
    members: Signal<Vec<u64>, LocalStorage>,
    focus: Signal<Option<u64>, LocalStorage>,
) -> impl IntoView {
    let channels = state.channels;
    let now = view.now;
    let info_state = StoredValue::new_local(state.clone());
    let info_view = StoredValue::new_local(view.clone());
    let intents = StoredValue::new_local(Rc::clone(&view.intents));
    let recording = view.wall.recording;
    let close = view.remove_stream;
    let live_focus =
        Signal::derive_local(move || focus.get().filter(|_| recording.with(Option::is_none)));
    let unlisted = Signal::derive_local(move || {
        let id = live_focus.get()?;
        find_channel(channels, id)?
            .with(|channel| !channel.followed)
            .then_some(id)
    });

    view! {
        row(class = "stream-bar") {
            for recording in move || recording.get(), key = |recording: &Rc<RecordingView>| recording.clone() {
                RecordingInfo(state = info_state.get_value(), now = now, recording = recording)
            }
            for id in move || live_focus.get().into_iter().collect::<Vec<_>>(), key = |id: &u64| *id {
                for channel in move || find_channel(channels, id).into_iter().collect::<Vec<_>>(), key = move |_| id {
                    ChannelAvatar(state = info_state.get_value(), channel = channel)
                    column(class = "stream-info") {
                        box(class = "stream-title") {
                            text {{move || channel.with(|channel| {
                                channel.title.clone().unwrap_or_else(|| "No title".to_owned())
                            })}}
                        }
                        box(class = "stream-meta") {
                            text(class = "stream-name") {{move || channel.with(channel_display_name)}}
                            text {{move || channel.with(|channel| stream_facts(channel, now.get()))}}
                        }
                    }
                }
            }
            spacer()
            for id in move || unlisted.get().into_iter().collect::<Vec<_>>(), key = |id: &u64| *id {
                control(
                    class = "btn",
                    tabindex = Focus::Sequential,
                    a11y:label = "Add this channel to your channels",
                    on:click = move |_| intents.with_value(|intents| {
                        intents.send(Request::AddChannel(id));
                    })
                ) {"Add to channels"}
            }
            for id in move || live_focus.get().into_iter().collect::<Vec<_>>(), key = |id: &u64| *id {
                FollowButton(
                    id = id,
                    state = info_state.get_value(),
                    view = info_view.get_value(),
                    name = name_signal(channels, id)
                )
            }
            if move || recording.with(Option::is_some) {
                Button(
                    variant = ButtonVariant::Outline,
                    class = "bar-btn",
                    on:click = move |_| close.run(focus.get_untracked().unwrap_or(0))
                ) {"Close recording"}
            }
            if move || recording.with(Option::is_none) {
                Popover {
                    PopoverTrigger(variant = ButtonVariant::Outline, class = "bar-btn") {"Add stream"}
                    PopoverContent(class = "add-pop", placement = Placement::new(Side::Top, Align::End)) {
                        AddStreamList(state = info_state.get_value(), view = info_view.get_value(), members = members)
                    }
                }
            }
        }
    }
}

/// What the bar says of a recording.
#[component]
#[allow(clippy::needless_pass_by_value, clippy::redundant_clone)]
fn RecordingInfo(
    state: UiState,
    now: RwSignal<i64, LocalStorage>,
    recording: Rc<RecordingView>,
) -> impl IntoView {
    let channels = state.channels;
    let title = recording
        .source
        .as_ref()
        .map(|source| source.title.trim())
        .filter(|title| !title.is_empty())
        .unwrap_or("Recording")
        .to_owned();
    let shown = StoredValue::new_local(Rc::clone(&recording));
    view! {
        RecordingAvatar(state = state, recording = recording)
        column(class = "stream-info") {
            box(class = "stream-title") {
                text {{title}}
            }
            box(class = "stream-meta") {
                text(class = "stream-name") {{move || recording_name(channels, &shown.get_value())}}
                text {{move || format!(" · recorded {}", recording_facts(&shown.get_value(), now.get()))}}
            }
        }
    }
}

/// The game, viewers and uptime of a live channel, each after a dot, or since
/// when an offline one is.
fn stream_facts(channel: &ChannelView, now_ms: i64) -> String {
    if !channel.live {
        return channel.last_live_ms.map_or_else(
            || " · offline".to_owned(),
            |at| format!(" · offline · last live {}", format_ago(at, now_ms)),
        );
    }
    let game = channel.game.clone();
    let viewers = channel
        .viewers
        .map(|viewers| format!("{} viewers", format_count(viewers)));
    let uptime = channel
        .stream_start_ms
        .map(|start| format!("up {}", format_uptime(now_ms - start)));
    [game, viewers, uptime]
        .into_iter()
        .flatten()
        .filter(|fact| !fact.is_empty())
        .fold(String::new(), |line, fact| line + " · " + &fact)
}

/// The followed channels that are live and not on the wall.
fn candidates(
    channels: RwSignal<Rc<Vec<RwSignal<ChannelView, LocalStorage>>>, LocalStorage>,
    members: Signal<Vec<u64>, LocalStorage>,
) -> Signal<Vec<u64>, LocalStorage> {
    Signal::derive_local(move || {
        let members = members.get();
        followed_rows(channels)
            .iter()
            .filter_map(|row| {
                let (id, live) = row.with(|channel| (channel.id, channel.live));
                (live && !members.contains(&id)).then_some(id)
            })
            .collect()
    })
}

/// The login in what somebody typed or pasted: a name, or a link to a channel.
fn typed_login(typed: &str) -> Option<String> {
    let typed = typed.trim().to_lowercase();
    let address = typed
        .trim_start_matches("https://")
        .trim_start_matches("http://")
        .trim_start_matches("www.")
        .trim_start_matches("m.");
    let name = address.strip_prefix("twitch.tv/").map_or(address, |path| {
        ["popout/", "embed/", "moderator/"]
            .iter()
            .find_map(|page| path.strip_prefix(page))
            .unwrap_or(path)
    });
    let name = name.split(['/', '?', '#']).next()?.trim_start_matches('@');
    (!name.is_empty()).then(|| name.to_owned())
}

/// A field that opens any channel by its name, without adding it.
#[component]
#[allow(clippy::needless_pass_by_value)]
fn OpenChannel(state: UiState, view: ViewState) -> impl IntoView {
    let draft = view.open_draft;
    let opening = state.opening;
    // Why an earlier try failed is old news.
    if matches!(opening.get_untracked(), Some(Opening::Failed(_))) {
        opening.set(None);
    }
    let open_channel = view.open_channel;
    let open: Rc<dyn Fn()> = Rc::new(move || {
        if let Some(login) = typed_login(&draft.get_untracked()) {
            open_channel.run(ChannelRef::Login(login));
        }
    });
    let status = Signal::derive_local(move || match opening.get()? {
        Opening::Waiting(ChannelRef::Login(login)) => Some(format!("Looking for {login}…")),
        Opening::Waiting(ChannelRef::Id(_)) => Some("Opening the channel…".to_owned()),
        Opening::Found(_) => None,
        Opening::Failed(failure) => Some(failure),
    });

    view! {
        column(class = "open-channel") {
            row(class = "open-channel__form") {
                Input(
                    value = draft,
                    placeholder = "Watch any channel by name",
                    class = "open-channel__input",
                    on:key_down = enter(&open)
                )
                control(
                    class = "btn",
                    tabindex = Focus::Sequential,
                    a11y:label = "Watch this channel without adding it",
                    on:click = click(&open)
                ) {"Watch"}
            }
            if move || status.get().is_some() {
                text(class = "open-channel__status") {{move || status.get().unwrap_or_default()}}
            }
        }
    }
}

/// What `Add stream` opens: one row for each live channel to put beside the
/// others.
#[component]
#[allow(clippy::needless_pass_by_value, clippy::redundant_clone)]
fn AddStreamList(
    state: UiState,
    view: ViewState,
    members: Signal<Vec<u64>, LocalStorage>,
) -> impl IntoView {
    let channels = state.channels;
    let open_state = state.clone();
    let open_view = view.clone();
    let wall = StoredValue::new_local(view.wall);
    let state = StoredValue::new_local(state);
    let live = candidates(channels, members);
    // An offline channel makes room for a live one.
    let full = Signal::derive_local(move || {
        let live = |id: &u64| {
            find_channel(channels, *id).is_some_and(|row| row.with(|channel| channel.live))
        };
        members.get().iter().filter(|id| live(id)).count() >= WALL_CAP
    });

    view! {
        column(class = "add-list") {
            if move || full.get() {
                text(class = "pop-empty") {{format!("{WALL_CAP} streams is the most that fit.")}}
            }
            if move || !full.get() {
                OpenChannel(state = open_state.clone(), view = open_view.clone())
            }
            if move || !full.get() && live.get().is_empty() {
                text(class = "pop-empty") {"No other channel of yours is live."}
            }
            for id in move || if full.get() { Vec::new() } else { live.get() }, key = |id: &u64| *id {
                for channel in move || find_channel(channels, id).into_iter().collect::<Vec<_>>(), key = move |_| id {
                    control(
                        class = "add-row",
                        tabindex = Focus::Sequential,
                        a11y:label = move || format!("Add {}", channel.with(channel_display_name)),
                        on:click = move |_| wall.with_value(|wall| wall.add(&channels.get_untracked(), id))
                    ) {
                        ChannelAvatar(state = state.get_value(), channel = channel)
                        column(class = "add-row__text") {
                            box(class = "add-row__name") {
                                text {{move || channel.with(channel_display_name)}}
                            }
                            box(class = "add-row__game") {
                                text {{move || channel.with(|channel| channel.game.clone().unwrap_or_default())}}
                            }
                        }
                        spacer()
                        text(class = "add-row__viewers") {{move || channel.with(|channel| channel.viewers).map_or_else(String::new, format_count)}}
                    }
                }
            }
        }
    }
}

/// What the page shows while nothing is being watched: the live channels.
#[component]
#[allow(clippy::needless_pass_by_value, clippy::redundant_clone)]
fn StreamPicker(
    state: UiState,
    view: ViewState,
    members: Signal<Vec<u64>, LocalStorage>,
) -> impl IntoView {
    let channels = state.channels;
    let start_watch = view.start_watch;
    let live = candidates(channels, members);
    let open_state = state.clone();
    let open_view = view.clone();
    let previews = StoredValue::new_local(state.previews.clone());
    // Previews go stale while the list is open, so the clock asks again too.
    let refresh = RenderEffect::new({
        let intents = Rc::clone(&view.intents);
        let now = view.now;
        let conn = state.conn;
        move |_previous: Option<()>| {
            now.track();
            conn.track();
            let live = live.get();
            previews.with_value(|previews| previews.refresh(&live, &intents));
        }
    });
    let _refresh = StoredValue::new_local(refresh);
    let state = StoredValue::new_local(state);

    view! {
        ScrollArea(class = "live-picker") {
            column(class = "live-picker-body") {
                text(class = "live-picker-title") {
                    {move || if live.get().is_empty() { "Nobody is live" } else { "Live now" }}
                }
                if move || live.get().is_empty() {
                    text(class = "live-picker-empty") {"Channels you added under Home show up here when they go live."}
                }
                OpenChannel(state = open_state, view = open_view)
                row(class = "live-picker-grid") {
                    for id in move || live.get(), key = |id: &u64| *id {
                        for channel in move || find_channel(channels, id).into_iter().collect::<Vec<_>>(), key = move |_| id {
                            control(
                                class = "pick",
                                tabindex = Focus::Sequential,
                                a11y:label = move || format!("Watch {}", channel.with(channel_display_name)),
                                on:click = move |_| start_watch.run(id)
                            ) {
                                box(
                                    class = "pick-art",
                                    style:background-image = move || Some(tile_gradient(channel.with(|channel| chat_hue(channel.chat_color))))
                                ) {
                                    if move || previews.with_value(|previews| previews.source(id)).is_some() {
                                        image(class = "pick-preview", src = move || previews.with_value(|previews| previews.source(id)))
                                    }
                                    if move || channel.with(|channel| channel.viewers.is_some()) {
                                        text(class = "pick-viewers") {{move || channel
                                            .with(|channel| channel.viewers)
                                            .map_or_else(String::new, |viewers| format!("{} viewers", format_count(viewers)))}}
                                    }
                                }
                                row(class = "pick-about") {
                                    ChannelAvatar(state = state.get_value(), channel = channel)
                                    column(class = "pick-text") {
                                        box(class = "pick-name") {
                                            text {{move || channel.with(channel_display_name)}}
                                        }
                                        box(class = "pick-line") {
                                            text {{move || channel.with(|channel| channel.title.clone().unwrap_or_default())}}
                                        }
                                        box(class = "pick-line") {
                                            text {{move || channel.with(|channel| channel.game.clone().unwrap_or_default())}}
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}

const ICON_CHAT_HIDE: &str = r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24"><path d="M5 6l6 6-6 6M12 6l6 6-6 6" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" fill="none"/></svg>"#;

#[cfg(test)]
mod tests {
    use super::*;

    fn at(position_ms: u64, edge_ms: u64) -> Playback {
        let lag_ms = edge_ms.saturating_sub(position_ms);
        Playback::new(true, Some(position_ms), Some(edge_ms), Some(lag_ms), None)
    }

    #[test]
    fn a_stream_a_few_seconds_behind_is_live() {
        assert_eq!(at(595_000, 600_000).behind_ms(), None);
        assert_eq!(at(540_000, 600_000).behind_ms(), Some(60_000));
        assert_eq!(at(601_000, 600_000).behind_ms(), None, "ahead of the list");
        assert_eq!(Playback::default().behind_ms(), None);
        let sought = at(590_000, 600_000).sought_back(true);
        assert_eq!(sought.behind_ms(), Some(10_000), "but not once sought back");
    }

    #[test]
    fn a_channel_is_opened_by_name_or_link() {
        for typed in [
            "Raphimow",
            " @raphimow ",
            "twitch.tv/raphimow",
            "https://www.twitch.tv/raphimow?referrer=raid",
            "https://m.twitch.tv/raphimow/videos",
            "https://www.twitch.tv/popout/raphimow/chat?popout=",
        ] {
            assert_eq!(typed_login(typed).as_deref(), Some("raphimow"), "{typed}");
        }
        assert_eq!(typed_login("  "), None);
        assert_eq!(typed_login("https://www.twitch.tv/"), None);
    }

    #[test]
    fn the_delay_shows_hundredths_under_a_minute() {
        assert_eq!(lag_label(600), "-0.60s");
        assert_eq!(lag_label(12_340), "-12.34s");
        assert_eq!(lag_label(156_000), "-02:36");
    }

    #[test]
    fn the_seek_bar_ends_at_the_live_edge() {
        let fraction = |position_ms, edge_ms| {
            Readout::new(None, 1.0, Some(position_ms), Some(edge_ms)).fraction(0)
        };
        assert!((fraction(150_000, 600_000) - 0.25).abs() < 1e-9);
        assert!((fraction(601_000, 600_000) - 1.0).abs() < 1e-9);
        assert!((fraction(0, 0) - 1.0).abs() < 1e-9);
    }

    #[test]
    fn a_recording_is_timed_from_where_it_starts() {
        let start_ms = 3_600_000;
        let at = Readout::new(None, 1.0, Some(3_690_000), Some(3_960_000));
        assert!((at.fraction(start_ms) - 0.25).abs() < 1e-9);
        assert_eq!(at.time_label(start_ms), "01:30 / 06:00");
        let opening = Readout::new(None, 1.0, None, Some(3_960_000));
        assert_eq!(opening.time_label(start_ms), "00:00 / 06:00");
    }
}
