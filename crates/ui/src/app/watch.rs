//! The Watch page: the wall of videos with everything about a stream on its own
//! picture, and the chat dock beside it.

use std::cell::RefCell;
use std::rc::Rc;
use std::time::Duration;

use siphon_shared::few::FewMap;
use siphon_shared::riffle::ChannelRef;
use siphon_shared::riffle::ChannelView;
use siphon_shared::riffle::Request;
use siphon_shared::riffle::SilentPart;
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

use super::ViewState;
use super::channels::ChannelAvatarProps;
use super::channels::channel_display_name;
use super::channels::find_channel;
use super::channels::hue_signal;
use super::channels::is_live;
use super::channels::name_signal;
use super::channels::offline_signal;
use super::channels::tile_gradient;
use super::chat::ChatDockBodyProps;
use super::chat::ChatPillProps;
use super::chat::unread_since;
use super::chat_search::ChatSearchPanelProps;
use super::click;
use super::colors::chat_hue;
use super::engine::seek_target;
use super::engine::subject;
use super::enter;
use super::follow::FollowButtonProps;
use super::icons::ICON_CHAT;
use super::icons::ICON_CLOSE;
use super::icons::ICON_FS_COMPRESS;
use super::icons::ICON_FS_EXPAND;
use super::icons::ICON_PAUSE;
use super::icons::ICON_PLAY;
use super::icons::ICON_SEARCH;
use super::icons::ICON_SPEAKER;
use super::icons::ICON_SPEAKER_MUTED;
use super::layout::CHAT_WIDTH;
use super::layout::Place;
use super::layout::Room;
use super::layout::Stream;
use super::layout::WIDE;
use super::layout::arrange;
use super::layout::lines;
use super::mini::ICON_MINI;
use super::mini::ICON_MINI_LEAVE;
use super::mini::MiniPlayer;
use super::player_menu::PlayerMenuProps;
use super::recordings::RecordingListProps;
use super::recordings::any_recorded;
use super::recordings::keep_recordings_listed;
use super::settings_page::preset_options;
use super::sync;
use super::sync::Link;
use super::tabs::TabPill;
use super::tile::PendingSeek;
use super::vods::PastBroadcast;
use super::vods::PastChatBodyProps;
use super::vods::PastInfoProps;
use super::vods::VodPageProps;
use super::vods::What;
use super::vods::past_name;
use super::wall::Browse;
use super::wall::DragAction;
use super::wall::TileDrag;
use super::wall::WALL_CAP;
use super::wall::Wall;
use super::wall::auxiliary;
use super::wall::shown_tiles;
use super::wall::wall_order;
use super::wall::with_chats;
use crate::chat_rooms::ChatRoom;
use crate::format::clock;
use crate::format::format_ago;
use crate::format::format_count;
use crate::format::format_duration_ms;
use crate::format::format_uptime;
use crate::format::now_ms;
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
    pub(super) fn behind_ms(&self) -> Option<u64> {
        let behind = self.lag_ms?;
        let live_within = if self.sought_back {
            CAUGHT_UP_WITHIN_MS
        } else {
            LIVE_WITHIN_MS
        };
        (behind > live_within).then_some(behind)
    }
}

/// How many seconds away being live again has to be for the time of day to say it.
const WORTH_A_CLOCK: f64 = 60.0;

/// The numbers in a stream's controls that change with every frame. They are apart
/// from [`Playback`] so that such a change only touches what shows them.
#[derive(Clone, Copy, Default, PartialEq)]
pub(super) struct Readout {
    /// How far behind live it is, to a hundredth of a second.
    lag_ms: Option<u64>,
    speed: f32,
    pub(super) position_ms: Option<u64>,
    pub(super) edge_ms: Option<u64>,
    /// When it is live again if it catches up, in whole minutes since the Unix
    /// epoch, and the seconds until then. `None` when that is soon.
    caught_up: Option<(i64, u64)>,
}

impl Readout {
    pub(super) fn new(
        lag_ms: Option<u64>,
        speed: f32,
        position_ms: Option<u64>,
        edge_ms: Option<u64>,
        seconds_to_live: Option<f64>,
    ) -> Self {
        let caught_up = seconds_to_live
            .filter(|seconds| *seconds >= WORTH_A_CLOCK)
            .map(|seconds| {
                let at_ms = now_ms() + (seconds * 1000.0) as i64;
                ((at_ms + 30_000).div_euclid(60_000), seconds as u64)
            });
        Self {
            caught_up,
            lag_ms: lag_ms.map(|ms| ms / 10 * 10),
            speed: (speed * 100.0).round() / 100.0,
            position_ms,
            edge_ms,
        }
    }

    /// The catch-up button: how fast it plays while it does, and the time of day at
    /// which it is live again.
    fn catch_up_label(&self, catching_up: bool) -> String {
        let speed = if catching_up {
            format!(" {:.2}×", self.speed)
        } else {
            String::new()
        };
        let time = self.caught_up.map_or_else(String::new, |(minute, _)| {
            format!(" ({})", clock(minute * 60_000))
        });
        format!("Catch up{speed}{time}")
    }

    /// What the button says when the pointer rests on it.
    fn catch_up_hint(&self) -> String {
        self.caught_up.map_or_else(
            || "Play faster to stay at the live edge".to_owned(),
            |(_, seconds)| format!("Live again in {}", format_duration_ms(seconds * 1000)),
        )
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

/// The controls on a video that are filled while they are on.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Toggle {
    Primary,
    Solo,
    CatchUp,
}

/// How many seconds behind live a stream can be kept. 0 is as close as it gets.
const LIVE_TARGETS: [u8; 9] = [0, 2, 3, 5, 8, 10, 15, 20, 30];

fn target_label(seconds: u8) -> String {
    if seconds == 0 {
        "As little as possible".to_owned()
    } else {
        format!("{seconds} seconds")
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
        wall.mini.once_restored({
            let window = window.clone();
            move || window.set_fullscreen(Some(FullscreenMode::Borderless))
        });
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

/// Has one video fill the screen, or gives the screen back to what had it before:
/// the whole wall, or the window.
fn toggle_fill(window: &WindowHandle, wall: &Wall, id: u64) {
    if window.fullscreen().get_untracked().is_none() {
        wall.filled.set(Some(id));
        wall.back_to_all.set(false);
        toggle_fullscreen(window, wall);
    } else if wall.filled.get_untracked() == Some(id) {
        leave_fullscreen(window, wall);
    } else {
        wall.filled.set(Some(id));
        wall.back_to_all.set(true);
    }
}

/// Goes one step out of full screen: from one video to the wall that filled the
/// screen before it, or else to the window.
pub(super) fn leave_fullscreen(window: &WindowHandle, wall: &Wall) {
    if wall.filled.get_untracked().is_some() && wall.back_to_all.take() {
        wall.filled.set(None);
    } else {
        toggle_fullscreen(window, wall);
    }
}

/// Has the whole wall fill the screen, or takes it out of full screen.
fn toggle_wall_fullscreen(window: &WindowHandle, wall: &Wall) {
    if window.fullscreen().get_untracked().is_some() && wall.filled.get_untracked().is_some() {
        wall.filled.set(None);
    } else {
        toggle_fullscreen(window, wall);
    }
}

/// Makes the window the mini player of a stream, or gives it its size back.
fn toggle_mini(window: &WindowHandle, wall: &Wall, id: u64) {
    if wall.mini.on().get_untracked() {
        wall.mini.leave(window);
    } else {
        wall.mini_stream.set(Some(id));
        wall.mini.enter(window, wall.restore_maximized.take());
    }
}

/// Whether the keyboard is in a control inside `part` because that was clicked.
fn clicked_control(part: NodeRef, wall: &Wall) -> bool {
    !wall.tabbed.get()
        && focused_node()
            .get_untracked()
            .is_some_and(|node| part.contains(node))
}

/// Whether a key is the player's before the control that has the keyboard sees it.
///
/// A click leaves the keyboard in what was clicked, and Space would press that again
/// and the arrows move a clicked slider. Somebody who got there with Tab means the
/// control, and an open menu keeps its keys.
pub(super) fn clicked_control_key(key: &Key, wall: &Wall) -> bool {
    match key {
        Key::Named(NamedKey::Space) => clicked_control(wall.page, wall) && !focus_is_text_entry(),
        Key::Named(
            NamedKey::ArrowLeft
            | NamedKey::ArrowRight
            | NamedKey::ArrowUp
            | NamedKey::ArrowDown
            | NamedKey::End,
        ) => clicked_control(wall.area, wall),
        _ => false,
    }
}

/// The player's keys, for the stream under the pointer or else the first primary
/// one. A control that uses a key itself,
/// such as a slider, does not let it get here, unless it was clicked: see
/// [`clicked_control_key`]. Tells whether the key did something.
pub(super) fn player_key(
    ev: &EventCx<'_, events::KeyDown>,
    window: &WindowHandle,
    state: &UiState,
    view: &ViewState,
    toasts: Option<&ToastQueue>,
) -> bool {
    let modifiers = ev.modifiers;
    if focus_is_text_entry() || modifiers.control() || modifiers.alt() || modifiers.meta() {
        return false;
    }
    let wall = &view.wall;
    let channels = state.channels.get_untracked();
    let members: Vec<(u64, bool)> = wall
        .members(&channels)
        .into_iter()
        .map(|id| (id, is_live(&channels, id)))
        .collect();
    if wall.browse.with_untracked(Option::is_some) {
        return false;
    }
    let shown = wall.past.with_untracked(|past| {
        past.as_ref().map_or_else(
            || shown_tiles(&members, wall.active_chat.get_untracked()),
            |past| vec![past.channel()],
        )
    });
    let shown = wall.on_screen(&shown);
    let pointed = wall.pointed.get_untracked();
    let Some(id) = wall
        .primary
        .with_untracked(|primary| subject(&shown, pointed, primary))
    else {
        return false;
    };
    let volume = |by: f32| wall.set_volume(id, (wall.gain_for(id) + by).clamp(0.0, 1.0));
    match &ev.key {
        // Space on a button reached with Tab presses it.
        Key::Named(NamedKey::Space)
            if clicked_control(wall.page, wall) || focused_node().get_untracked().is_none() =>
        {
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
            "f" => toggle_fill(window, wall, id),
            "i" => toggle_mini(window, wall, id),
            _ => return false,
        },
        Key::Character(key) if key.eq_ignore_ascii_case("p") => {
            next_preset(state, !wall.auxiliary(&shown).contains(&id), toasts);
        }
        Key::Character(key) if key.eq_ignore_ascii_case("f") => {
            toggle_wall_fullscreen(window, wall);
        }
        _ => return false,
    }
    wall.keys_used.set(true);
    wall.controls_idle.set(false);
    ev.prevent_default();
    true
}

/// Ctrl+F opens the search in the saved chat, also while something is typed, and
/// brings the chat out for it. Tells whether it was that.
pub(super) fn search_key(
    ev: &EventCx<'_, events::KeyDown>,
    window: &WindowHandle,
    wall: &Wall,
) -> bool {
    let modifiers = ev.modifiers;
    let only_control =
        modifiers.control() && !(modifiers.shift() || modifiers.alt() || modifiers.meta());
    let is_f = matches!(&ev.key, Key::Character(key) if key.eq_ignore_ascii_case("f"));
    if !(only_control && is_f) || wall.mini.on().get_untracked() {
        return false;
    }
    if window.fullscreen().get_untracked().is_some() {
        wall.chat_open.set(true);
    } else {
        wall.chat_closed.set(false);
    }
    wall.searching.set(true);
    wall.search_again.notify();
    ev.prevent_default();
    true
}

/// Gives the auxiliary streams, or all others for `main`, the next preset of the
/// list, and says which.
fn next_preset(state: &UiState, main: bool, toasts: Option<&ToastQueue>) {
    let chosen = state
        .settings
        .with_untracked(|settings| settings.preset(main).clone());
    let options = preset_options(&state.presets, &chosen);
    let at = options.iter().position(|(name, _)| name == chosen.name());
    let next = at.map_or(0, |at| (at + 1) % options.len());
    let Some((name, label)) = options.into_iter().nth(next) else {
        return;
    };
    crate::settings::update(state.settings, |settings| {
        settings.set_preset(main, PresetRef::from(name));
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
    let active_chat_sig = wall.active_chat;

    let past = wall.past;
    let browse = wall.browse;
    let members = members_of(channels, &wall);
    let chats = wall.chats;
    let rooms = Signal::derive_local(move || {
        let known = channels.get();
        let mut rooms = with_chats(members.get(), &chats.get());
        rooms.retain(|id| known.iter().any(|row| row.with_untracked(|c| c.id == *id)));
        rooms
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
        shown_tiles(&members, active_chat_sig.get())
    });
    let tiles = Signal::derive_local(move || {
        past.with(|past| {
            past.as_ref()
                .map_or_else(|| live_tiles.get(), |past| vec![past.channel()])
        })
    });
    let primary_sig = wall.primary;
    // The chats of the wall's channels, which stay open behind a past broadcast.
    let active_chat = Signal::derive_local(move || {
        let rooms = rooms.get();
        active_chat_sig
            .get()
            .filter(|id| rooms.contains(id))
            .or_else(|| primary_sig.with(|primary| subject(&live_tiles.get(), None, primary)))
            .or_else(|| rooms.first().copied())
    });
    let empty = Signal::derive_local(move || tiles.get().is_empty());
    let mini_on = wall.mini.on();
    // The mini player has no room for a page.
    let browsing = Signal::derive_local(move || {
        let page = browse.get().filter(|_| !mini_on.get());
        page.or_else(|| empty.get().then_some(Browse::Channels))
    });
    // A past broadcast has its own chat, beside those of the channels.
    let past_plays = Signal::derive_local(move || past.with(Option::is_some));
    let past_chat_on = wall.past_chat;
    let past_chat = Signal::derive_local(move || past_plays.get() && past_chat_on.get());
    let dock_chat = wall.dock_chat;
    let dock_effect = RenderEffect::new(move |_: Option<()>| dock_chat.set(active_chat.get()));
    let _dock_effect = StoredValue::new_local(dock_effect);
    // The chat of a live stream that is behind goes back with it. The live one stays
    // until the other is here.
    let keep_live_chat = wall.keep_live_chat;
    let rewound_sig = wall.rewound;
    let rewound = Signal::derive_local(move || {
        let rewound = rewound_sig.get().map(|(channel, _)| channel);
        !past_plays.get() && rewound.is_some() && rewound == active_chat.get()
    });
    let then = state.vods.chat.clone();
    let rewound_chat = Signal::derive_local(move || {
        let here = then.missing.get() || !then.rooms.all().is_empty();
        rewound.get() && !keep_live_chat.get() && here
    });
    let pill_active = Signal::derive_local(move || active_chat.get().filter(|_| !past_chat.get()));
    // The mini player has room for one alone.
    let mini_stream = wall.mini_stream;
    let filled = wall.filled;
    let tiles = Signal::derive_local(move || {
        let tiles = tiles.get();
        if mini_on.get() {
            primary_sig
                .with(|primary| subject(&tiles, mini_stream.get(), primary))
                .into_iter()
                .collect()
        } else if let Some(filled) = filled.get().filter(|id| tiles.contains(id)) {
            vec![filled]
        } else {
            tiles
        }
    });

    // The stream the keys are for.
    let pointed = wall.pointed;
    let focus = Signal::derive_local(move || {
        primary_sig.with(|primary| subject(&tiles.get(), pointed.get(), primary))
    });

    let wall_ref = wall.area;
    let page_ref = NodeRef::new();
    let page_size = page_ref.observe_border_size();
    let window_size = {
        let window = window.clone();
        Signal::derive_local(move || window.size().get())
    };
    let scale = {
        let window = window.clone();
        Signal::derive_local(move || window.scale().get())
    };
    let chat_here = {
        let (open, closed) = (wall.chat_open, wall.chat_closed);
        let window = window.clone();
        Signal::derive_local(move || {
            let immersive = window.fullscreen().get().is_some();
            !mini_on.get() && if immersive { open.get() } else { !closed.get() }
        })
    };
    let room = Signal::derive_local(move || {
        let measured = page_size.get().map(|size| {
            let scale = page_ref.scale();
            let scale = if scale > 0.0 { scale } else { 1.0 };
            (size.width.0 / scale, size.height.0 / scale)
        });
        // A freshly remounted Watch view has not received its border size
        // yet (and may not until the next resize); fall back to the window
        // size minus the fixed top bar instead of collapsing every tile.
        let (width, height) = match measured {
            Some((width, height)) if width > 1.0 && height > 1.0 => (width, height),
            _ => {
                let size = window_size.get();
                (size.width.0, (size.height.0 - 44.0).max(0.0))
            }
        };
        Room {
            width,
            height,
            chat: chat_here.get(),
        }
    });
    let chat_width = RwSignal::new_local(CHAT_WIDTH);
    let layout = RwSignal::new_local(FewMap::<u64, Place>::new());
    let shapes = wall.shapes;
    let layout_effect = RenderEffect::new({
        let wall = wall.clone();
        move |_previous: Option<()>| {
            let tiles = tiles.get();
            let primary = wall.primary.get();
            let auxiliary = auxiliary(&tiles, &primary);
            let any_primary = !auxiliary.is_empty();
            let streams: Vec<Stream> = shapes.with(|shapes| {
                tiles
                    .iter()
                    .map(|id| Stream {
                        primary: primary.contains(id),
                        shape: shapes.get(id).copied().unwrap_or(WIDE),
                    })
                    .collect()
            });
            let room = room.get();
            let (places, used) = arrange(&streams, room);
            let places: FewMap<u64, Place> = tiles.iter().copied().zip(places).collect();
            let chat = if room.chat && !places.is_empty() && browsing.get().is_none() {
                room.width - used
            } else {
                CHAT_WIDTH
            };
            if chat_width.get_untracked().to_bits() != chat.to_bits() {
                chat_width.set(chat);
            }
            let scale = scale.get();
            let mut wanted = wall.lines.borrow_mut();
            for (id, place) in &places {
                let height = place.height * scale;
                let small = auxiliary.contains(id);
                wanted.insert(*id, lines(small, any_primary, places.len(), height));
            }
            drop(wanted);
            if layout.with_untracked(|shown| *shown != places) {
                layout.set(places);
            }
        }
    });
    let _layout_effect = StoredValue::new_local(layout_effect);
    // The strip stands beside the middle of the tallest stream at the right edge,
    // clear of that one's own buttons.
    let strip_top = Signal::derive_local(move || {
        layout.with(|places| {
            let edge = places
                .values()
                .map(|place| place.x + place.width)
                .fold(0.0, f32::max);
            places
                .values()
                .filter(|place| place.x + place.width > edge - 30.0)
                .max_by(|a, b| a.height.total_cmp(&b.height).then(b.y.total_cmp(&a.y)))
                .map(|place| place.height.mul_add(0.5, place.y))
        })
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
    // this connection announces its wall's chats whenever they change.
    let joined = Signal::derive_local(move || {
        let mut joined = rooms.get();
        // A past chat is drawn with the emotes the channel has.
        let past = past.with(|past| past.as_ref().map(PastBroadcast::channel));
        joined.extend(past.filter(|id| {
            *id != 0 && !joined.contains(id) && find_channel(channels, *id).is_some()
        }));
        joined
    });
    let rooms_effect = RenderEffect::new({
        let intents = Rc::clone(&view.intents);
        move |previous: Option<Vec<u64>>| {
            let rooms = joined.get();
            if previous.as_ref() != Some(&rooms) {
                intents.send(Request::ChatSetRooms(rooms.clone()));
            }
            rooms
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
                intents.send(Request::ChatSetRooms(joined.get_untracked()));
            }
        }
    });
    let _rejoin_effect = StoredValue::new_local(rejoin_effect);

    // Unread counts: messages arriving in a non-active channel accumulate, and
    // switching to a channel clears its count.
    // An effect for each room, so that a message is no work for the others.
    let unread_effect = RenderEffect::new({
        let wall = wall.clone();
        let chat_rooms = state.chat_rooms;
        let settings = state.settings;
        move |_previous: Option<Vec<RenderEffect<()>>>| {
            let count = |room: ChatRoom| {
                let wall = wall.clone();
                RenderEffect::new(move |_previous: Option<()>| {
                    let read = active_chat.get() == Some(room.channel);
                    let hide_blocked =
                        settings.with_untracked(|settings| settings.chat.hide_blocked);
                    let new = room.rows.with(|rows| {
                        let mut seen = wall.seen_messages.borrow_mut();
                        let new = unread_since(rows, seen.get(&room.channel), hide_blocked);
                        if let Some(last) = rows.last() {
                            seen.insert(room.channel, (last.id(), last.at_ms()));
                        }
                        new
                    });
                    let known = wall
                        .unread
                        .with_untracked(|unread| unread.get(&room.channel).copied());
                    if (read && known.is_some()) || (!read && new > 0) {
                        let mut unread = (*wall.unread.get_untracked()).clone();
                        if read {
                            unread.remove(&room.channel);
                        } else {
                            unread.insert(room.channel, known.unwrap_or(0) + new);
                        }
                        wall.unread.set(Rc::new(unread));
                    }
                })
            };
            chat_rooms.all().iter().copied().map(count).collect()
        }
    });
    let _unread_effect = StoredValue::new_local(unread_effect);

    let drag = wall.drag;
    let dragged = Signal::derive_local(move || drag.get().is_some());
    let row_state = StoredValue::new_local(state.clone());
    let row_view = StoredValue::new_local(view.clone());
    let pick_state = StoredValue::new_local(state.clone());
    let pick_view = StoredValue::new_local(view.clone());
    let chat_pill = TabPill::new();
    let pill_state = StoredValue::new_local(state.clone());
    let pill_view = StoredValue::new_local(view.clone());
    let dock_state = StoredValue::new_local(state.clone());
    let dock_view = StoredValue::new_local(view.clone());
    let searching = wall.searching;
    let search_channel = Signal::derive_local(move || {
        let past = past.with(|past| past.as_ref().map(PastBroadcast::channel));
        past.filter(|_| past_chat.get())
            .or_else(|| active_chat.get())
    });
    let chat_closed = wall.chat_closed;
    let chat_open = wall.chat_open;
    let immersive = Signal::derive_local({
        let window = window.clone();
        move || window.fullscreen().get().is_some()
    });
    let strip = Signal::derive_local(move || immersive.get() && !chat_open.get());
    let leave = StoredValue::new_local({
        let wall = wall.clone();
        let window = window.clone();
        move || leave_fullscreen(&window, &wall)
    });
    let adding = RwSignal::new_local(false);
    let drag_at = wall.drag_at;
    let groups = wall.groups;
    let ghost_at = Signal::derive_local(move || {
        let (x, y) = drag_at.get();
        let origin = wall_ref.window_bounds().map_or((0.0, 0.0), |bounds| {
            let scale = wall_ref.scale().max(0.1);
            (bounds.origin.x.0 / scale, bounds.origin.y.0 / scale)
        });
        (x - origin.0 + 12.0, y - origin.1 + 12.0)
    });
    let ghost = Signal::derive_local(move || {
        let drag = drag.get()?;
        find_channel(channels, drag.id)
    });
    let ghost_label = Signal::derive_local(move || {
        let name = |id| {
            find_channel(channels, id)
                .map_or_else(String::new, |row| row.with(channel_display_name))
        };
        let Some(drag) = drag.get() else {
            return String::new();
        };
        match (drag.over, drag.action) {
            (None, _) => name(drag.id),
            (Some(over), DragAction::Swap) => format!("Swap with {}", name(over)),
            (Some(over), DragAction::Sync) => groups.with(|groups| {
                let what = match sync::link_of(groups, drag.id, over) {
                    Link::Joins(_) => "Sync with",
                    Link::Leaves => "Unsync from",
                    Link::NoColor => return "All four sync colors are in use".to_owned(),
                };
                match sync::linked(groups, drag.id, over).len() - 2 {
                    0 => format!("{what} {}", name(over)),
                    more => format!("{what} {} and {more} more", name(over)),
                }
            }),
        }
    });
    // The color that the two streams get.
    let ghost_color = Signal::derive_local(move || {
        let drag = drag.get().filter(|drag| drag.action == DragAction::Sync)?;
        match groups.with(|groups| Some(sync::link_of(groups, drag.id, drag.over?)))? {
            Link::Joins(color) => Some(sync::SYNC_COLORS[color].1.to_owned()),
            Link::Leaves | Link::NoColor => None,
        }
    });

    view! {
        row(class = "watch-wrap", node_ref = page_ref, class:picking = move || empty.get() && rooms.get().is_empty(), on:pointer_move = poke) {
            column(class = "video-col") {
                if move || browsing.get().is_some() {
                    if move || mini_on.get() {
                        { mini_ended(pick_view.with_value(|view| view.wall.mini.clone())) }
                    } else {
                        for page in move || browsing.get(), key = |page: &Browse| *page {
                            { match page {
                                Browse::Channels => AnyView::new(view! {
                                    StreamPicker(state = pick_state.get_value(), view = pick_view.get_value())
                                }),
                                Browse::Vods(channel) => AnyView::new(view! {
                                    VodPage(state = pick_state.get_value(), view = pick_view.get_value(), channel = channel)
                                }),
                            } }
                        }
                    }
                } else {
                    box(class = "wall-wrap", node_ref = wall_ref) {
                        box(class = "wall-grid", class:dragging = move || dragged.get(), a11y:label = "Streams") {
                            for id in move || tiles.get(), key = |id: &u64| *id {
                                WallTile(
                                    id = id,
                                    state = row_state.get_value(),
                                    view = row_view.get_value(),
                                    layout = layout,
                                    focus = focus
                                )
                            }
                        }
                        for channel in move || ghost.get(), key = |channel: &RwSignal<ChannelView, LocalStorage>| channel.with_untracked(|channel| channel.id) {
                            row(
                                class = "drag-ghost",
                                style:left = move || Some(format!("{:.0}px", ghost_at.get().0)),
                                style:top = move || Some(format!("{:.0}px", ghost_at.get().1))
                            ) {
                                ChannelAvatar(state = row_state.get_value(), channel = channel)
                                if move || ghost_color.get().is_some() {
                                    box(class = "menu-dot", style:background-color = move || ghost_color.get()) {}
                                }
                                text {{move || ghost_label.get()}}
                            }
                        }
                        if move || strip.get() {
                            column(
                                class = "wall-strip",
                                class:open = move || adding.get(),
                                style:top = move || strip_top.get().map(|top| format!("{:.0}px", top - 53.0))
                            ) {
                                control(
                                    class = "icon-btn",
                                    tabindex = Focus::Sequential,
                                    a11y:label = "Show chat",
                                    on:click = move |_| chat_open.set(true)
                                ) {
                                    vector(class = "icon", prop:svg = ICON_CHAT)
                                }
                                AddStream(state = pick_state.get_value(), view = pick_view.get_value(), members = members, open = adding, side = Side::Left, class = "strip-add")
                                control(
                                    class = "icon-btn",
                                    tabindex = Focus::Sequential,
                                    a11y:label = "Leave full screen",
                                    on:click = move |_| leave.with_value(|leave| leave())
                                ) {
                                    vector(class = "icon", prop:svg = ICON_FS_COMPRESS)
                                }
                            }
                        }
                    }
                }
            }

            column(class = "chat-dock", style:width = move || Some(format!("{:.0}px", chat_width.get())), a11y:label = "Chat") {
                row(class = "chat-head") {
                    if move || past_plays.get() && rooms.get().is_empty() {
                        text(class = "chat-title") {"Chat back then"}
                    } else {
                        if move || !past_plays.get() && rooms.get().len() < 2 && chats.get().is_empty() {
                            text(class = "chat-title") {"Chat"}
                        } else {
                            row(class = "chat-pills", a11y:role = Role::TabList, a11y:label = "Chats") {
                                { chat_pill.mark() }
                                if move || past_plays.get() {
                                    PastPill(shown = past_chat_on, pill = chat_pill)
                                }
                                for id in move || rooms.get(), key = |id: &u64| *id {
                                    ChatPill(
                                        id = id,
                                        state = pill_state.get_value(),
                                        view = pill_view.get_value(),
                                        active = pill_active,
                                        pill = chat_pill
                                    )
                                }
                            }
                        }
                    }
                    control(
                        class = "icon-btn chat-search-btn",
                        class:on = move || searching.get(),
                        tabindex = Focus::Sequential,
                        a11y:label = move || if searching.get() { "Close the search" } else { "Search saved chat" },
                        on:click = move |_| searching.update(|open| *open = !*open)
                    ) {
                        vector(class = "icon", prop:svg = ICON_SEARCH)
                    }
                    if move || immersive.get() {
                        AddStream(state = pick_state.get_value(), view = pick_view.get_value(), members = members, open = adding, side = Side::Bottom, class = "strip-add")
                        control(
                            class = "icon-btn",
                            tabindex = Focus::Sequential,
                            a11y:label = "Leave full screen",
                            on:click = move |_| leave.with_value(|leave| leave())
                        ) {
                            vector(class = "icon", prop:svg = ICON_FS_COMPRESS)
                        }
                    }
                    control(
                        class = "icon-btn chat-hide",
                        tabindex = Focus::Sequential,
                        a11y:label = "Hide chat",
                        on:click = {
                            move |_| {
                                if immersive.get_untracked() {
                                    chat_open.set(false);
                                } else {
                                    chat_closed.set(true);
                                }
                            }
                        }
                    ) {
                        vector(class = "icon", prop:svg = ICON_CHAT_HIDE)
                    }
                }
                if move || rewound.get() && !searching.get() {
                    row(class = "chat-moment") {
                        text {{move || if keep_live_chat.get() { "Live chat" } else { "Chat at this moment" }}}
                        control(
                            class = "chat-moment__switch",
                            tabindex = Focus::Sequential,
                            on:click = move |_| keep_live_chat.update(|keep| *keep = !*keep)
                        ) {
                            {move || if keep_live_chat.get() { "Follow the video" } else { "Show live chat" }}
                        }
                    }
                }
                if move || searching.get() {
                    ChatSearchPanel(state = dock_state.get_value(), view = dock_view.get_value(), channel = search_channel)
                } else {
                    if move || past_chat.get() || rewound_chat.get() {
                        PastChatBody(state = dock_state.get_value(), view = dock_view.get_value())
                    } else {
                        ChatDockBody(
                            state = dock_state.get_value(),
                            view = dock_view.get_value(),
                            active = active_chat
                        )
                    }
                }
            }
        }
    }
}

/// The wall's channels in display order, for a view to follow.
fn members_of(
    channels: RwSignal<Rc<Vec<RwSignal<ChannelView, LocalStorage>>>, LocalStorage>,
    wall: &Wall,
) -> Signal<Vec<u64>, LocalStorage> {
    let order = wall.order;
    Signal::derive_local(move || {
        let known: Vec<u64> = channels
            .get()
            .iter()
            .map(|row| row.with_untracked(|channel| channel.id))
            .collect();
        wall_order(&known, &order.get())
    })
}

/// How far the pointer goes with the button down before that is a drag.
const DRAG_SLOP: f32 = 6.0;

/// The tile at a point of the window, in CSS pixels.
fn tile_at(wall: &Wall, (x, y): (f32, f32)) -> Option<u64> {
    wall.tile_surfaces().into_iter().find_map(|(id, node)| {
        let area = node.window_bounds()?;
        let (x, y) = (x * node.scale(), y * node.scale());
        let inside = (area.origin.x.0..area.origin.x.0 + area.size.width.0).contains(&x)
            && (area.origin.y.0..area.origin.y.0 + area.size.height.0).contains(&y);
        inside.then_some(id)
    })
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
    layout: RwSignal<FewMap<u64, Place>, LocalStorage>,
    focus: Signal<Option<u64>, LocalStorage>,
) -> impl IntoView {
    let window = use_window();
    let channels = state.channels;
    let wall = view.wall.clone();
    let past = wall.past;
    let recorded = Signal::derive_local(move || past.with(Option::is_some));
    let known_silent = state.vods.silent;
    let silent = Signal::derive_local(move || {
        // A recording of the same broadcast has its own sound.
        let vod = past.with(|past| match &past.as_ref()?.what {
            What::Vod(vod, _) => Some(vod.stream_id),
            What::Recording(_) => None,
        });
        known_silent
            .get()
            .filter(|silent| Some(silent.stream_id) == vod)
            .map_or_else(Vec::new, |silent| silent.parts)
    });
    let live_name = name_signal(channels, id);
    let display_name = Signal::derive_local(move || {
        past.get()
            .map_or_else(|| live_name.get(), |past| past_name(channels, &past))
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
    let place = Signal::derive_local(move || {
        layout.with(|places| places.get(&id).copied().unwrap_or_default())
    });
    let alone = Signal::derive_local(move || layout.with(|places| places.len() < 2));
    let primary_sig = wall.primary;
    let primary = Signal::derive_local(move || primary_sig.with(|primary| primary.contains(&id)));
    // Whether it is no auxiliary stream.
    let main = Signal::derive_local(move || {
        primary.get()
            || layout.with(|places| {
                primary_sig.with(|primary| !places.keys().any(|other| primary.contains(other)))
            })
    });
    // Where the renderer draws the video. The tick says it too, but the picture
    // has to move in the frame that moves the tile.
    let surface_ref = wall.surface_for(id);
    let bounds = surface_ref.observe_border_box();
    let moved = RenderEffect::new({
        let wall = wall.clone();
        move |_previous: Option<()>| {
            if let Some(bounds) = bounds.get() {
                wall.move_picture(id, bounds);
            }
        }
    });
    let _moved = StoredValue::new_local(moved);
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
    let hovered = RwSignal::new_local(false);
    let pointed = wall.pointed;
    let menu_open = RwSignal::new_local(false);
    // The menu of the time behind live.
    let target_open = RwSignal::new_local(false);
    let settings = wall.settings;
    let live_target =
        Signal::derive_local(move || settings.with(|settings| settings.channel(id).live_target));
    let target_choice = Binding::controlled(
        Signal::derive_local(move || live_target.get().unwrap_or(0).to_string()),
        {
            let wall = wall.clone();
            move |seconds: String| {
                let seconds = seconds.parse().ok().filter(|seconds| *seconds > 0);
                wall.set_live_target(id, seconds);
            }
        },
    );
    let mini_on = wall.mini.on();
    // The narrower the picture, the fewer and smaller the controls, so that the
    // whole row always fits.
    let compact = Signal::derive_local(move || place.get().width < 600.0);
    let tiny = Signal::derive_local(move || place.get().width < 380.0);
    let mutable = Signal::derive_local(move || place.get().width >= 235.0);
    let paused_sig = wall.paused;
    let paused = Signal::derive_local(move || paused_sig.with(|paused| paused.contains(&id)));
    let shown = Signal::derive_local({
        let idle = wall.controls_idle;
        let keys = wall.keys_used;
        let drag = wall.drag;
        move || {
            if drag.get().is_some() {
                return false;
            }
            (menu_open.get() || target_open.get() || paused.get()) && !offline.get()
                || !idle.get() && (hovered.get() || (keys.get() && focus.get() == Some(id)))
        }
    });

    let readouts = wall.readouts;
    // Hidden controls keep their last numbers instead of being laid out again
    // for each frame.
    let readout = Signal::derive_local(move || {
        let of = |readouts: &FewMap<u64, Readout>| readouts.get(&id).copied().unwrap_or_default();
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
    let now = view.now;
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
    let stored_wall = StoredValue::new_local(wall.clone());
    // The button that was clicked and that the pointer is still on. Once it is off it
    // shows no highlight for the pointer, which would look like it is half on.
    let clicked = RwSignal::new_local(None::<Toggle>);
    let toggle_solo = move |_: &mut EventCx<'_, events::Click>| {
        clicked.set(Some(Toggle::Solo));
        stored_wall.with_value(|wall| wall.toggle_solo(id));
    };
    // Shared, because a tooltip's content is made by a closure of its own.
    let catch_up_wall = StoredValue::new_local(wall.clone());
    let toggle_catch_up = move |_: &mut EventCx<'_, events::Click>| {
        clicked.set(Some(Toggle::CatchUp));
        catch_up_wall.with_value(|wall| wall.toggle_catch_up(id));
    };
    let immersive = Signal::derive_local({
        let window = window.clone();
        move || window.fullscreen().get().is_some()
    });
    // Whether this video alone has the screen.
    let fills = Signal::derive_local(move || immersive.get() && alone.get());
    let fill = StoredValue::new_local({
        let wall = wall.clone();
        let window = window.clone();
        move || {
            if window.fullscreen().get_untracked().is_some() && alone.get_untracked() {
                leave_fullscreen(&window, &wall);
            } else {
                toggle_fill(&window, &wall, id);
            }
        }
    });
    let toggle_primary = move |_: &mut EventCx<'_, events::Click>| {
        clicked.set(Some(Toggle::Primary));
        stored_wall.with_value(|wall| wall.toggle_primary(&channels.get_untracked(), id));
    };
    // The pointer can still move over a tile in the frame that takes it away, so its
    // handlers may find these gone.
    // A press on the picture, until it becomes a drag or a click, and the button.
    let pressed = StoredValue::new_local(None::<(PointerButton, (f32, f32))>);
    let was_dragged = StoredValue::new_local(false);
    let drag_sig = wall.drag;
    let drag_at = wall.drag_at;
    let groups = wall.groups;
    // Whether a tile is dragged over another, and this one has no part in it.
    let dimmed = Signal::derive_local(move || {
        let Some((drag, over)) = drag_sig.get().and_then(|drag| Some((drag, drag.over?))) else {
            return false;
        };
        match drag.action {
            DragAction::Swap => drag.id != id && over != id,
            DragAction::Sync => {
                groups.with(|groups| !sync::linked(groups, drag.id, over).contains(&id))
            }
        }
    });
    let mini = StoredValue::new_local(wall.mini.clone());
    let drag_window = window.clone();
    let mini_button = {
        let wall = wall.clone();
        move |_: &mut EventCx<'_, events::Click>| toggle_mini(&window, &wall, id)
    };
    let mini_leave = mini_button.clone();
    let picture_window = use_window();
    let facts_state = StoredValue::new_local(state.clone());
    let facts_view = StoredValue::new_local(view.clone());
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
            class:shown = move || shown.get(),
            class:compact = move || compact.get(),
            class:snug = move || place.get().width < 480.0,
            class:tiny = move || tiny.get(),
            class:mite = move || place.get().width < 290.0,
            style:left = move || Some(format!("{:.0}px", place.get().x)),
            style:top = move || Some(format!("{:.0}px", place.get().y)),
            style:width = move || Some(format!("{:.0}px", place.get().width)),
            style:height = move || Some(format!("{:.0}px", place.get().height)),
            on:pointer_enter = move |_| {
                hovered.set(true);
                pointed.set(Some(id));
                wall_pointer.controls_idle.set(false);
            },
            on:pointer_leave = move |_| {
                hovered.set(false);
                if pointed.get_untracked() == Some(id) {
                    pointed.set(None);
                }
            },
            on:pointer_down = move |ev: &mut EventCx<'_, events::PointerDown>| {
                mini.try_with_value(|mini| mini.press(ev));
            },
            on:pointer_move = move |ev: &mut EventCx<'_, events::PointerMove>| {
                mini.try_with_value(|mini| mini.drag(ev, &drag_window));
            },
            on:pointer_up = move |_| {
                mini.try_with_value(MiniPlayer::release);
            },
            on:pointer_cancel = move |_| {
                mini.try_with_value(MiniPlayer::release);
            }
        ) {
            box(
                class = "wall-body",
                a11y:label = move || display_name.get(),
                on:pointer_down = move |ev: &mut EventCx<'_, events::PointerDown>| {
                    // A press of the other button ends a drag.
                    if pressed.get_value().is_some_and(|(button, _)| ev.button != Some(button)) {
                        ev.release_pointer();
                        pressed.set_value(None);
                        drag_sig.set(None);
                        return;
                    }
                    was_dragged.set_value(false);
                    let button = ev.button.filter(|button| {
                        ev.primary && matches!(button, PointerButton::Primary | PointerButton::Secondary)
                    });
                    if let Some(button) = button.filter(|_| !alone.get_untracked()) {
                        pressed.set_value(Some((button, (ev.position.x.0, ev.position.y.0))));
                        // At once: a fast drag is past the tile by its first move.
                        ev.capture_pointer();
                    }
                },
                on:pointer_move = move |ev: &mut EventCx<'_, events::PointerMove>| {
                    let at = (ev.position.x.0, ev.position.y.0);
                    let Some((button, from)) = pressed.try_get_value().flatten() else {
                        return;
                    };
                    if !was_dragged.get_value() {
                        if (at.0 - from.0).hypot(at.1 - from.1) < DRAG_SLOP {
                            return;
                        }
                        was_dragged.set_value(true);
                    }
                    drag_at.set(at);
                    let over = stored_wall
                        .with_value(|wall| tile_at(wall, at))
                        .filter(|over| *over != id);
                    let action = if button == PointerButton::Secondary {
                        DragAction::Sync
                    } else {
                        DragAction::Swap
                    };
                    let drag = Some(TileDrag { id, action, over });
                    if drag_sig.get_untracked() != drag {
                        drag_sig.set(drag);
                    }
                },
                on:pointer_up = move |ev: &mut EventCx<'_, events::PointerUp>| {
                    if pressed.try_get_value().flatten().is_none() {
                        return;
                    }
                    ev.release_pointer();
                    pressed.set_value(None);
                    if was_dragged.get_value() {
                        let drag = drag_sig.get_untracked();
                        drag_sig.set(None);
                        if let Some((action, over)) = drag.and_then(|drag| Some((drag.action, drag.over?))) {
                            stored_wall.with_value(|wall| match action {
                                DragAction::Swap => wall.swap(&channels.get_untracked(), id, over),
                                DragAction::Sync => wall.link_sync(id, over),
                            });
                        }
                    }
                },
                on:pointer_cancel = move |ev: &mut EventCx<'_, events::PointerCancel>| {
                    if pressed.try_get_value().flatten().is_none() {
                        return;
                    }
                    ev.release_pointer();
                    pressed.set_value(None);
                    if was_dragged.get_value() {
                        drag_sig.set(None);
                    }
                },
                on:double_click = move |_| {
                    if mini_on.get_untracked() {
                        mini.with_value(|mini| mini.leave(&picture_window));
                    } else if alone.get_untracked() {
                        fill.with_value(|fill| fill());
                    } else {
                        stored_wall.with_value(|wall| wall.enlarge(&channels.get_untracked(), id));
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
                for past in move || past.get(), key = |past: &PastBroadcast| past.key(None) {
                    PastInfo(state = facts_state.get_value(), now = now, past = past)
                }
                for channel in move || channel.get().filter(|_| !recorded.get()), key = move |_: &RwSignal<ChannelView, LocalStorage>| id {
                    StreamInfo(state = facts_state.get_value(), now = now, channel = channel)
                }
                if move || !recorded.get() && (!compact.get() || mini_on.get() && !tiny.get()) {
                    row(class = "tile-actions", on:pointer_down = hold) {
                        StreamActions(id = id, state = facts_state.get_value(), view = facts_view.get_value())
                    }
                }
                if move || !alone.get() && !recorded.get() {
                    control(
                        class = "text-btn tile-primary",
                        class:on = move || primary.get(),
                        class:clicked = move || clicked.get() == Some(Toggle::Primary),
                        tabindex = Focus::Sequential,
                        a11y:label = move || if primary.get() {
                            format!("Make {} the same size as the others", display_name.get())
                        } else {
                            format!("Make {} primary, larger than the others", display_name.get())
                        },
                        on:pointer_leave = move |_| clicked.set(None),
                        on:click = toggle_primary
                    ) {
                        vector(class = "icon", prop:svg = ICON_PRIMARY)
                        if move || !compact.get() {
                            text {"Primary"}
                        }
                    }
                }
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
                }
                control(
                    class = "icon-btn",
                    tabindex = Focus::Sequential,
                    a11y:label = move || if recorded.get() {
                        "Close this past broadcast".to_owned()
                    } else {
                        format!("Stop watching {}", display_name.get())
                    },
                    on:pointer_down = hold,
                    on:click = move |_| remove_stream.run(id)
                ) {
                    vector(class = "icon icon-close", prop:svg = ICON_CLOSE)
                }
            }
            column(class = "tile-bottom", on:pointer_down = hold) {
                if move || !offline.get() {
                    SeekBar(id = id, view = bar_view.clone(), silent = silent, playback = playback, readout = readout, paused = paused)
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
                    if move || mutable.get() {
                        control(
                            class = "icon-btn",
                            tabindex = Focus::Sequential,
                            a11y:label = move || if muted.get() { "Unmute" } else { "Mute" },
                            on:click = toggle_mute.clone()
                        ) {
                            if move || muted.get() || volume.get() <= 0.0 {
                                vector(class = "icon", prop:svg = ICON_SPEAKER_MUTED)
                            } else {
                                vector(class = "icon", prop:svg = ICON_SPEAKER)
                            }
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
                            class:clicked = move || clicked.get() == Some(Toggle::Solo),
                            tabindex = Focus::Sequential,
                            a11y:label = move || if soloed.get() { "Hear every stream" } else { "Hear only this stream" },
                            on:pointer_leave = move |_| clicked.set(None),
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
                        ContextMenu(open = target_open) {
                            ContextMenuTrigger(class = "text-btn tile-behind tile-lag", class:on = move || live_target.get().is_some()) {
                                text {{move || readout.get().lag_ms.map_or_else(String::new, lag_label)}}
                            }
                            ContextMenuContent {
                                MenuLabel {"Stay behind live by"}
                                MenuRadioGroup(value = target_choice, label = "Stay behind live by") {
                                    for seconds in move || LIVE_TARGETS, key = |seconds: &u8| *seconds {
                                        MenuRadioItem(value = seconds.to_string()) {{target_label(seconds)}}
                                    }
                                }
                            }
                        }
                    }
                    if move || !recorded.get() && (behind.get().is_some() || paused.get()) {
                        control(
                            class = "text-btn tile-skip",
                            tabindex = Focus::Sequential,
                            a11y:label = "Skip to live",
                            on:click = move |_| seek_live.run(id)
                        ) {
                            if move || compact.get() {
                                vector(class = "icon", prop:svg = ICON_SKIP)
                            } else {
                                text {"Skip to live"}
                            }
                        }
                    }
                    spacer()
                    if move || !offline.get() && !recorded.get() {
                        Tooltip {
                            TooltipTrigger {
                                control(
                                    class = "text-btn tile-catch-up",
                                    class:on = move || catching_up.get(),
                                    class:clicked = move || clicked.get() == Some(Toggle::CatchUp),
                                    tabindex = Focus::Sequential,
                                    a11y:label = "Catch up: play faster to stay at the live edge",
                                    on:pointer_leave = move |_| clicked.set(None),
                                    on:click = toggle_catch_up
                                ) {
                                    if move || compact.get() {
                                        vector(class = "icon", prop:svg = ICON_CATCH_UP)
                                    } else {
                                        text {{move || readout.get().catch_up_label(catching_up.get())}}
                                    }
                                }
                            }
                            TooltipContent {{move || readout.get().catch_up_hint()}}
                        }
                    }
                    if move || !offline.get() {
                        PlayerMenu(id = id, state = menu_state.clone(), view = menu_view.clone(), alone = alone, main = main, open = menu_open)
                    }
                    if move || !mini_on.get() {
                        control(
                            class = "icon-btn tile-extra",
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
                        a11y:label = move || if fills.get() { "Leave full screen" } else { "Full screen" },
                        on:click = move |_| fill.with_value(|fill| fill())
                    ) {
                        if move || fills.get() {
                            vector(class = "icon", prop:svg = ICON_FS_COMPRESS)
                        } else {
                            vector(class = "icon", prop:svg = ICON_FS_EXPAND)
                        }
                    }
                }
            }
            if move || dimmed.get() {
                box(class = "tile-drop") {}
            }
        }
    }
}

/// What the mini player shows once its stream is over or closed: the window stays small,
/// so that it does not cover what somebody is doing.
fn mini_ended(mini: MiniPlayer) -> impl IntoView {
    let window = use_window();
    let move_drag = window.move_drag_handler();
    let no_drag = window.no_drag_handler();

    view! {
        column(class = "mini-ended", on:pointer_down = move_drag) {
            text {"Nothing is playing"}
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
    silent: Signal<Vec<SilentPart>, LocalStorage>,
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
    // Only a VOD has them, and its bar starts with the broadcast.
    let of_bar = move |ms: u64| {
        let (_, end_ms) = playback.with(Playback::bar_ms)?;
        percent(ms as f64 / end_ms.max(1) as f64)
    };
    // They have no place before the length is known.
    let marked = Signal::derive_local(move || {
        let known = playback.with(|playback| playback.bar_ms().is_some());
        if known { silent.get() } else { Vec::new() }
    });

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
                if dragging.try_get_untracked() != Some(true) {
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
            on:pointer_leave = move |_| if dragging.try_get_untracked() == Some(false) {
                pointed.set(None);
            }
        ) {
            box(class = "seek__track", node_ref = track) {
                box(class = "seek__played", style:width = move || percent(shown.get())) {}
                for part in move || marked.get(), key = |part: &SilentPart| *part {
                    box(
                        class = "seek__silent",
                        style:left = move || of_bar(part.start_ms),
                        style:width = move || of_bar(part.end_ms - part.start_ms)
                    ) {}
                }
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

/// What a stream is, at the top of its picture.
#[component]
#[allow(clippy::needless_pass_by_value)]
fn StreamInfo(
    state: UiState,
    now: RwSignal<i64, LocalStorage>,
    channel: RwSignal<ChannelView, LocalStorage>,
) -> impl IntoView {
    view! {
        ChannelAvatar(state = state, channel = channel)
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

/// What the selected stream's channel can be told: follow it on Twitch, or keep it
/// in the list.
#[component]
#[allow(clippy::needless_pass_by_value)]
fn StreamActions(id: u64, state: UiState, view: ViewState) -> impl IntoView {
    let channels = state.channels;
    let intents = StoredValue::new_local(Rc::clone(&view.intents));
    let unlisted = Signal::derive_local(move || {
        find_channel(channels, id).is_some_and(|row| row.with(|channel| !channel.followed))
    });
    view! {
        if move || unlisted.get() {
            control(
                class = "btn",
                tabindex = Focus::Sequential,
                a11y:label = "Add this channel to your channels",
                on:click = move |_| intents.with_value(|intents| {
                    intents.send(Request::AddChannel(id));
                })
            ) {"Add to channels"}
        }
        FollowButton(id = id, state = state, view = view, name = name_signal(channels, id))
    }
}

/// The button at the left of the top bar that opens every channel and its VODs, or
/// goes back to what plays. With nothing playing, the page itself is that list.
#[component]
#[allow(clippy::needless_pass_by_value)]
pub(super) fn ChannelsButton(state: UiState, view: ViewState) -> impl IntoView {
    let no_drag = use_window().no_drag_handler();
    let members = members_of(state.channels, &view.wall);
    let past = view.wall.past;
    let browse = view.wall.browse;
    let shown =
        Signal::derive_local(move || past.with(Option::is_some) || !members.get().is_empty());
    let browsing = Signal::derive_local(move || browse.get().is_some());

    view! {
        if move || shown.get() {
            row(class = "wall-actions", on:pointer_down = no_drag) {
                Button(
                    variant = ButtonVariant::Outline,
                    class = "bar-btn",
                    a11y:label = move || if browsing.get() { "Back to what plays" } else { "All channels and their VODs" },
                    on:click = move |_| browse.update(|page| {
                        *page = if page.is_some() { None } else { Some(Browse::Channels) };
                    })
                ) {
                    vector(class = "icon", prop:svg = ICON_CHANNELS)
                    text(class = "bar-label") {{move || if browsing.get() { "Back" } else { "Channels" }}}
                }
            }
        }
    }
}

/// What is about the whole wall, in the top bar: adding a stream, the chat, and
/// full screen for all of them.
#[component]
#[allow(clippy::needless_pass_by_value)]
pub(super) fn WallActions(state: UiState, view: ViewState) -> impl IntoView {
    let window = StoredValue::new_local(use_window());
    let no_drag = window.with_value(WindowHandle::no_drag_handler);
    let members = members_of(state.channels, &view.wall);
    let past = view.wall.past;
    let wall = StoredValue::new_local(view.wall.clone());
    let chat_closed = view.wall.chat_closed;
    let list_state = StoredValue::new_local(state);
    let list_view = StoredValue::new_local(view);
    // With nothing to watch, the page itself is the list.
    let live =
        Signal::derive_local(move || past.with(Option::is_none) && !members.get().is_empty());

    view! {
        if move || live.get() {
            row(class = "wall-actions", on:pointer_down = no_drag) {
                Popover {
                    PopoverTrigger(variant = ButtonVariant::Outline, class = "bar-btn", a11y:label = "Add stream") {
                        vector(class = "icon", prop:svg = ICON_PLUS)
                        text(class = "bar-label") {"Add stream"}
                    }
                    PopoverContent(class = "add-pop", placement = Placement::new(Side::Bottom, Align::End)) {
                        AddStreamList(state = list_state.get_value(), view = list_view.get_value(), members = members)
                    }
                }
                control(
                    class = "icon-btn",
                    tabindex = Focus::Sequential,
                    a11y:label = move || if chat_closed.get() { "Show chat" } else { "Hide chat" },
                    on:click = move |_| chat_closed.update(|closed| *closed = !*closed)
                ) {
                    vector(class = "icon", prop:svg = ICON_CHAT)
                }
                control(
                    class = "icon-btn",
                    tabindex = Focus::Sequential,
                    a11y:label = "Full screen with every stream",
                    on:click = move |_| wall.with_value(|wall| {
                        window.with_value(|window| toggle_wall_fullscreen(window, wall));
                    })
                ) {
                    vector(class = "icon", prop:svg = ICON_WALL_EXPAND)
                }
            }
        }
    }
}

/// The plus among the buttons for the whole wall, in full screen.
#[component]
#[allow(clippy::needless_pass_by_value)]
fn AddStream(
    state: UiState,
    view: ViewState,
    members: Signal<Vec<u64>, LocalStorage>,
    open: RwSignal<bool, LocalStorage>,
    side: Side,
    class: &'static str,
) -> impl IntoView {
    let state = StoredValue::new_local(state);
    let view = StoredValue::new_local(view);
    let align = if side == Side::Left {
        Align::Center
    } else {
        Align::End
    };
    view! {
        Popover(open = open) {
            PopoverTrigger(variant = ButtonVariant::Ghost, class = class, a11y:label = "Add stream") {
                vector(class = "icon", prop:svg = ICON_PLUS)
            }
            PopoverContent(class = "add-pop", placement = Placement::new(side, align)) {
                AddStreamList(state = state.get_value(), view = view.get_value(), members = members)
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

/// A field that opens any channel by its name, without adding it: its stream, or
/// only its chat.
#[component]
#[allow(clippy::needless_pass_by_value)]
fn OpenChannel(
    state: UiState,
    view: ViewState,
    /// Whether there is room for another video.
    room: Signal<bool, LocalStorage>,
) -> impl IntoView {
    let draft = view.open_draft;
    let opening = state.opening;
    // Why an earlier try failed is old news.
    if matches!(opening.get_untracked(), Some(Opening::Failed(_))) {
        opening.set(None);
    }
    let open_channel = view.open_channel;
    let open_chat = view.open_chat;
    let chat: Rc<dyn Fn()> = Rc::new(move || {
        if let Some(login) = typed_login(&draft.get_untracked()) {
            open_chat.run(ChannelRef::Login(login));
        }
    });
    let open: Rc<dyn Fn()> = Rc::new({
        let chat = Rc::clone(&chat);
        move || {
            if !room.get_untracked() {
                chat();
            } else if let Some(login) = typed_login(&draft.get_untracked()) {
                open_channel.run(ChannelRef::Login(login));
            }
        }
    });
    let watch = StoredValue::new_local(Rc::clone(&open));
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
                    placeholder = "Any channel by name",
                    class = "open-channel__input",
                    on:key_down = enter(&open)
                )
                if move || room.get() {
                    control(
                        class = "btn",
                        tabindex = Focus::Sequential,
                        a11y:label = "Watch this channel without adding it",
                        on:click = move |_| watch.with_value(|watch| watch())
                    ) {"Watch"}
                }
                control(
                    class = "btn",
                    tabindex = Focus::Sequential,
                    a11y:label = "Open only this channel's chat",
                    on:click = click(&chat)
                ) {"Chat"}
            }
            if move || status.get().is_some() {
                text(class = "open-channel__status") {{move || status.get().unwrap_or_default()}}
            }
        }
    }
}

/// What `Add stream` opens: one row for each live channel to put beside the
/// others, with its video or only its chat.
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
    let room = Signal::derive_local(move || !full.get());

    view! {
        column(class = "add-list") {
            if move || full.get() {
                text(class = "pop-empty") {{format!("{WALL_CAP} streams is the most that fit. You can still add chats.")}}
            }
            OpenChannel(state = open_state, view = open_view, room = room)
            if move || live.get().is_empty() {
                text(class = "pop-empty") {"No other channel of yours is live."}
            }
            for id in move || live.get(), key = |id: &u64| *id {
                for channel in move || find_channel(channels, id).into_iter().collect::<Vec<_>>(), key = move |_| id {
                    row(class = "add-line") {
                    control(
                        class = "add-row",
                        class:disabled = move || full.get(),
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
                        text(class = "add-row__viewers") {{move || channel.with(|channel| channel.viewers).map_or_else(String::new, format_count)}}
                    }
                    control(
                        class = "icon-btn",
                        tabindex = Focus::Sequential,
                        a11y:label = move || format!("Add only the chat of {}", channel.with(channel_display_name)),
                        on:click = move |_| wall.with_value(|wall| wall.open_chat(&channels.get_untracked(), id))
                    ) {
                        vector(class = "icon", prop:svg = ICON_CHAT)
                    }
                    }
                }
            }
        }
    }
}

/// The tab with the chat of the past broadcast that plays.
#[component]
fn PastPill(shown: RwSignal<bool, LocalStorage>, pill: TabPill) -> impl IntoView {
    let node = NodeRef::new();
    pill.follow(node, Signal::derive_local(move || shown.get()));
    view! {
        row(class = "chat-tab", node_ref = node) {
            control(
                class = "chat-pill",
                class:on = move || shown.get(),
                tabindex = Focus::Sequential,
                a11y:role = Role::Tab,
                on:click = move |_| shown.set(true)
            ) {"Back then"}
        }
    }
}

/// The buttons for what there is of a channel beside its stream: its chat, and
/// the page with its past broadcasts.
#[component]
#[allow(clippy::needless_pass_by_value)]
fn ChannelOpeners(
    view: ViewState,
    id: u64,
    name: Signal<String, LocalStorage>,
    class: &'static str,
) -> impl IntoView {
    let open_chat = view.open_chat;
    let browse = view.wall.browse;
    view! {
        row(class = class) {
            control(
                class = "btn",
                tabindex = Focus::Sequential,
                a11y:label = move || format!("Open the chat of {}", name.get()),
                on:click = move |_| open_chat.run(ChannelRef::Id(id))
            ) {"Chat"}
            control(
                class = "btn",
                tabindex = Focus::Sequential,
                a11y:label = move || format!("VODs of {}", name.get()),
                on:click = move |_| browse.set(Some(Browse::Vods(id)))
            ) {"VODs"}
        }
    }
}

/// The page to pick something to watch from: every channel, the live ones first,
/// each with its chat and its VODs, and under them the recordings.
#[component]
#[allow(clippy::needless_pass_by_value, clippy::redundant_clone)]
fn StreamPicker(state: UiState, view: ViewState) -> impl IntoView {
    let channels = state.channels;
    let start_watch = view.start_watch;
    let live = candidates(channels, Signal::stored_local(Vec::new()));
    let offline = Signal::derive_local(move || {
        let rows = followed_rows(channels);
        let ids = rows
            .iter()
            .filter_map(|row| row.with(|channel| (!channel.live).then_some(channel.id)));
        ids.collect::<Vec<u64>>()
    });
    let open_state = state.clone();
    let open_view = view.clone();
    let any_recorded = any_recorded(&state);
    let _listed = StoredValue::new_local(keep_recordings_listed(&state, &view));
    let play_recording = view.play_recording;
    let now = view.now;
    let list_view = StoredValue::new_local(view.clone());
    let previews = StoredValue::new_local(state.previews.clone());
    // Previews go stale while the list is open, so the clock asks again too.
    let refresh = RenderEffect::new({
        let intents = Rc::clone(&view.intents);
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
                if move || live.get().is_empty() && offline.get().is_empty() {
                    text(class = "live-picker-empty") {"Channels you added under Home show up here."}
                }
                OpenChannel(state = open_state, view = open_view, room = Signal::stored_local(true))
                row(class = "live-picker-grid") {
                    for id in move || live.get(), key = |id: &u64| *id {
                        for channel in move || find_channel(channels, id).into_iter().collect::<Vec<_>>(), key = move |_| id {
                            column(class = "pick") {
                                control(
                                    class = "pick-watch",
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
                                ChannelOpeners(view = list_view.get_value(), id = id, name = name_signal(channels, id), class = "pick-open under-text")
                            }
                        }
                    }
                }
                if move || !offline.get().is_empty() {
                    text(class = "live-picker-title past-title") {"Offline"}
                    row(class = "offline-list") {
                        for id in move || offline.get(), key = |id: &u64| *id {
                            for channel in move || find_channel(channels, id).into_iter().collect::<Vec<_>>(), key = move |_| id {
                                row(class = "offline-channel") {
                                    ChannelAvatar(state = state.get_value(), channel = channel)
                                    column(class = "pick-text") {
                                        box(class = "pick-name") {
                                            text {{move || channel.with(channel_display_name)}}
                                        }
                                        box(class = "pick-line") {
                                            text {{move || channel.with(|channel| channel.last_live_ms).map_or_else(
                                                String::new,
                                                |at| format!("Last live {}", format_ago(at, now.get()))
                                            )}}
                                        }
                                    }
                                    ChannelOpeners(view = list_view.get_value(), id = id, name = name_signal(channels, id), class = "pick-open")
                                }
                            }
                        }
                    }
                }
                if move || any_recorded.get() {
                    text(class = "live-picker-title past-title") {"Recordings"}
                    RecordingList(state = state.get_value(), view = list_view.get_value(), play = play_recording)
                }
            }
        }
    }
}

const ICON_CHANNELS: &str = r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24"><path d="M4 5h7v6H4zM13 5h7v6h-7zM4 13h7v6H4zM13 13h7v6h-7z" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" fill="none"/></svg>"#;
const ICON_SKIP: &str = r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24"><path d="M5 5l11 7-11 7z" fill="currentColor"/><path d="M19 5v14" stroke="currentColor" stroke-width="2.4" stroke-linecap="round" fill="none"/></svg>"#;
const ICON_CATCH_UP: &str = r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24"><path d="M3 5l9 7-9 7zM12 5l9 7-9 7z" fill="currentColor"/></svg>"#;
const ICON_PRIMARY: &str = r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24"><path d="M12 3.5l2.6 5.4 5.9.8-4.3 4.1 1 5.9-5.2-2.8-5.2 2.8 1-5.9L3.5 9.7l5.9-.8z" stroke="currentColor" stroke-width="1.8" stroke-linejoin="round" fill="none"/></svg>"#;
const ICON_PLUS: &str = r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24"><path d="M12 5v14M5 12h14" stroke="currentColor" stroke-width="2" stroke-linecap="round" fill="none"/></svg>"#;
const ICON_WALL_EXPAND: &str = r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24"><path d="M8 3H3v5M16 3h5v5M21 16v5h-5M8 21H3v-5" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" fill="none"/><path d="M7 8h4v3H7zM13 8h4v3h-4zM7 13h4v3H7zM13 13h4v3h-4z" fill="currentColor"/></svg>"#;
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
            Readout::new(None, 1.0, Some(position_ms), Some(edge_ms), None).fraction(0)
        };
        assert!((fraction(150_000, 600_000) - 0.25).abs() < 1e-9);
        assert!((fraction(601_000, 600_000) - 1.0).abs() < 1e-9);
        assert!((fraction(0, 0) - 1.0).abs() < 1e-9);
    }

    #[test]
    fn the_catch_up_button_says_when_it_is_live_again() {
        let near = Readout::new(Some(5_000), 1.36, None, None, Some(20.0));
        assert_eq!(near.catch_up_label(true), "Catch up 1.36×");
        assert_eq!(near.catch_up_label(false), "Catch up");
        let far = Readout::new(Some(3_000_000), 3.2, None, None, Some(1_363.0));
        assert!(far.catch_up_label(false).starts_with("Catch up ("));
        assert_eq!(far.catch_up_hint(), "Live again in 22:43");
    }

    #[test]
    fn a_recording_is_timed_from_where_it_starts() {
        let start_ms = 3_600_000;
        let at = Readout::new(None, 1.0, Some(3_690_000), Some(3_960_000), None);
        assert!((at.fraction(start_ms) - 0.25).abs() < 1e-9);
        assert_eq!(at.time_label(start_ms), "01:30 / 06:00");
        let opening = Readout::new(None, 1.0, None, Some(3_960_000), None);
        assert_eq!(opening.time_label(start_ms), "00:00 / 06:00");
    }
}
