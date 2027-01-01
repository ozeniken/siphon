//! One stream on the wall.

use std::rc::Rc;

use siphon_shared::few::FewMap;
use siphon_shared::riffle::ChannelView;
use siphon_shared::riffle::SilentPart;
use zgui::prelude::*;
use zgui::reactive::LocalStorage;
use zgui::reactive::RenderEffect;
use zgui::reactive::RwSignal;
use zgui::reactive::Signal;
use zgui::reactive::StoredValue;
use zgui::runtime::use_window;

use super::drag::PictureDrag;
use super::drag::left_out;
use super::full_screen::leave_fullscreen;
use super::full_screen::toggle_fill;
use super::full_screen::toggle_mini;
use super::readout::Playback;
use super::readout::Readout;
use super::seek_bar::SeekBarProps;
use crate::app::ViewState;
use crate::app::channels::ChannelAvatarProps;
use crate::app::channels::find_channel;
use crate::app::channels::hue_signal;
use crate::app::channels::name_signal;
use crate::app::channels::offline_signal;
use crate::app::channels::tile_gradient;
use crate::app::layout::Place;
use crate::app::mini::MiniPlayer;
use crate::app::vods::What;
use crate::app::vods::past_name;
use crate::app::wall::Wall;
use crate::riffle::UiState;

mod bottom;
mod top;

use self::bottom::TileControlsProps;
use self::top::TileTopProps;

/// The channel of a tile, while it is known.
type ChannelRow = Signal<Option<RwSignal<ChannelView, LocalStorage>>, LocalStorage>;

/// The controls on a video that are filled while they are on.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Toggle {
    Primary,
    Solo,
    CatchUp,
}

/// One stream as the parts of its tile see it.
#[derive(Clone, Copy)]
struct TileUi {
    id: u64,
    state: StoredValue<UiState, LocalStorage>,
    view: StoredValue<ViewState, LocalStorage>,
    window: StoredValue<WindowHandle, LocalStorage>,
    name: Signal<String, LocalStorage>,
    offline: Signal<bool, LocalStorage>,
    playback: Signal<Playback, LocalStorage>,
    playing: Signal<bool, LocalStorage>,
    paused: Signal<bool, LocalStorage>,
    place: Signal<Place, LocalStorage>,
    /// Whether no other stream has a tile.
    alone: Signal<bool, LocalStorage>,
    /// Whether it is no auxiliary stream.
    main: Signal<bool, LocalStorage>,
    mini_on: RwSignal<bool, LocalStorage>,
    /// Whether its settings are open.
    menu_open: RwSignal<bool, LocalStorage>,
    /// Whether the menu of the time behind live is.
    target_open: RwSignal<bool, LocalStorage>,
    /// The button that was clicked and that the pointer is still on. Once it is off it
    /// shows no highlight for the pointer, which would look like it is half on.
    clicked: RwSignal<Option<Toggle>, LocalStorage>,
}

impl TileUi {
    fn new(
        id: u64,
        state: UiState,
        view: ViewState,
        places: RwSignal<FewMap<u64, Place>, LocalStorage>,
    ) -> Self {
        let channels = state.channels;
        let wall = &view.wall;
        let past = wall.past.playing;
        let live_name = name_signal(channels, id);
        let name = Signal::derive_local(move || {
            past.get()
                .map_or_else(|| live_name.get(), |past| past_name(channels, &past))
        });
        let channel_offline = offline_signal(channels, id);
        let offline =
            Signal::derive_local(move || past.with(Option::is_none) && channel_offline.get());
        let all_playback = wall.tiles.playback;
        let playback = Signal::derive_local(move || {
            all_playback.with(|playback| playback.get(&id).cloned().unwrap_or_default())
        });
        let all_paused = wall.paused;
        let all_primary = wall.primary;
        let main = Signal::derive_local(move || {
            all_primary.with(|all| all.contains(&id))
                || places.with(|places| {
                    all_primary.with(|all| !places.keys().any(|other| all.contains(other)))
                })
        });
        Self {
            id,
            name,
            offline,
            playback,
            playing: Signal::derive_local(move || playback.with(|playback| playback.playing)),
            paused: Signal::derive_local(move || all_paused.with(|paused| paused.contains(&id))),
            place: Signal::derive_local(move || {
                places.with(|places| places.get(&id).copied().unwrap_or_default())
            }),
            alone: Signal::derive_local(move || places.with(|places| places.len() < 2)),
            main,
            mini_on: wall.screen.mini.on(),
            menu_open: RwSignal::new_local(false),
            target_open: RwSignal::new_local(false),
            clicked: RwSignal::new_local(None),
            state: StoredValue::new_local(state),
            view: StoredValue::new_local(view),
            window: StoredValue::new_local(use_window()),
        }
    }

    /// Changes the wall for a click on this tile. An event in the frame that takes the
    /// tile away does nothing.
    fn change(self, change: impl FnOnce(&Wall)) {
        self.view.try_with_value(|view| change(&view.wall));
    }

    /// The same for one of the buttons that stay filled while they are on.
    fn toggle(self, toggle: Toggle) {
        self.clicked.set(Some(toggle));
        self.change(|wall| match toggle {
            Toggle::Primary => wall.toggle_primary(&self.channels(), self.id),
            Toggle::Solo => wall.sound.toggle_solo(self.id),
            Toggle::CatchUp => wall.toggle_catch_up(self.id),
        });
    }

    /// Whether a past broadcast plays in it.
    fn recorded(self) -> Signal<bool, LocalStorage> {
        let past = self.view.with_value(|view| view.wall.past.playing);
        Signal::derive_local(move || past.with(Option::is_some))
    }

    fn primary(self) -> Signal<bool, LocalStorage> {
        let all = self.view.with_value(|view| view.wall.primary);
        Signal::derive_local(move || all.with(|all| all.contains(&self.id)))
    }

    fn channels(self) -> Rc<Vec<RwSignal<ChannelView, LocalStorage>>> {
        self.state
            .with_value(|state| state.channels)
            .get_untracked()
    }

    /// Has this video fill the screen, or goes back out of that.
    fn toggle_fill(self) {
        self.window.with_value(|window| {
            self.change(|wall| {
                if window.fullscreen().get_untracked().is_some() && self.alone.get_untracked() {
                    leave_fullscreen(window, wall);
                } else {
                    toggle_fill(window, wall, self.id);
                }
            });
        });
    }

    fn toggle_mini(self) {
        self.window
            .with_value(|window| self.change(|wall| toggle_mini(window, wall, self.id)));
    }

    /// Keeps a press on a control from moving the mini player, as one on the picture
    /// does.
    fn hold(self, ev: &EventCx<'_, events::PointerDown>) {
        if self.mini_on.get_untracked() {
            ev.stop_propagation();
        }
    }
}

/// One stream on the wall: its picture, and its own controls over it while the
/// pointer is there.
#[component]
#[allow(clippy::needless_pass_by_value)]
pub(super) fn WallTile(
    id: u64,
    state: UiState,
    view: ViewState,
    places: RwSignal<FewMap<u64, Place>, LocalStorage>,
    /// The stream the keys are for.
    focus: Signal<Option<u64>, LocalStorage>,
) -> impl IntoView {
    let wall = view.wall.clone();
    let tile = TileUi::new(id, state, view, places);
    let (place, playing, offline) = (tile.place, tile.playing, tile.offline);
    let channels = tile.state.with_value(|state| state.channels);
    let channel = Signal::derive_local(move || find_channel(channels, id));
    let hovered = RwSignal::new_local(false);
    let shown = controls_shown(tile, &wall, hovered, focus);
    // Hidden controls keep their last numbers instead of being laid out again
    // for each frame.
    let readouts = wall.tiles.readouts;
    let readout = Signal::derive_local(move || {
        let of = |readouts: &FewMap<u64, Readout>| readouts.get(&id).copied().unwrap_or_default();
        if shown.get() {
            readouts.with(of)
        } else {
            readouts.with_untracked(of)
        }
    });
    let dimmed = left_out(&wall, id);
    let (pointed, idle) = (wall.controls.pointed, wall.controls.idle);
    // The pointer can still move over a tile in the frame that takes it away, so its
    // handlers may find this gone.
    let mini = StoredValue::new_local(wall.screen.mini.clone());
    let window = use_window();
    let wall = StoredValue::new_local(wall);

    view! {
        column(
            class = "wall-tile",
            class:playing = move || playing.get(),
            class:shown = move || shown.get(),
            class:compact = move || place.get().width < COMPACT,
            class:snug = move || place.get().width < 480.0,
            class:tiny = move || place.get().width < TINY,
            class:mite = move || place.get().width < 290.0,
            style:left = move || Some(format!("{:.0}px", place.get().x)),
            style:top = move || Some(format!("{:.0}px", place.get().y)),
            style:width = move || Some(format!("{:.0}px", place.get().width)),
            style:height = move || Some(format!("{:.0}px", place.get().height)),
            on:pointer_enter = move |_| {
                hovered.set(true);
                pointed.set(Some(id));
                idle.set(false);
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
                mini.try_with_value(|mini| mini.drag(ev, &window));
            },
            on:pointer_up = move |_| {
                mini.try_with_value(MiniPlayer::release);
            },
            on:pointer_cancel = move |_| {
                mini.try_with_value(MiniPlayer::release);
            }
        ) {
            TilePicture(tile = tile, channel = channel, wall = wall)
            TileTop(tile = tile, channel = channel)
            column(class = "tile-bottom", on:pointer_down = move |ev: &mut EventCx<'_, events::PointerDown>| tile.hold(ev)) {
                if move || !offline.get() {
                    SeekBar(
                        id = id,
                        view = tile.view.get_value(),
                        silent = silent_parts(tile),
                        playback = tile.playback,
                        readout = readout,
                        paused = tile.paused
                    )
                }
                TileControls(tile = tile, readout = readout)
            }
            if move || dimmed.get() {
                box(class = "tile-drop") {}
            }
        }
    }
}

/// The narrower the picture, the fewer and smaller the controls, so that the whole row
/// always fits. A tile narrower than these has icons in place of words, no buttons for
/// its channel, and no mute button.
const COMPACT: f32 = 600.0;
const TINY: f32 = 380.0;
const MUTABLE: f32 = 235.0;

/// Whether the controls on a tile show.
fn controls_shown(
    tile: TileUi,
    wall: &Wall,
    hovered: RwSignal<bool, LocalStorage>,
    focus: Signal<Option<u64>, LocalStorage>,
) -> Signal<bool, LocalStorage> {
    let (idle, keys) = (wall.controls.idle, wall.controls.keys_used);
    let drag = wall.controls.drag;
    Signal::derive_local(move || {
        if drag.get().is_some() {
            return false;
        }
        let held = tile.menu_open.get() || tile.target_open.get() || tile.paused.get();
        held && !tile.offline.get()
            || !idle.get() && (hovered.get() || (keys.get() && focus.get() == Some(tile.id)))
    })
}

/// The parts of the VOD in a tile that have no sound.
fn silent_parts(tile: TileUi) -> Signal<Vec<SilentPart>, LocalStorage> {
    let past = tile.view.with_value(|view| view.wall.past.playing);
    let known_silent = tile.state.with_value(|state| state.vods.silent);
    Signal::derive_local(move || {
        // A recording of the same broadcast has its own sound.
        let vod = past.with(|past| match &past.as_ref()?.what {
            What::Vod(vod, _) => Some(vod.stream_id),
            What::Recording(_) => None,
        });
        known_silent
            .get()
            .filter(|silent| Some(silent.stream_id) == vod)
            .map_or_else(Vec::new, |silent| silent.parts)
    })
}

/// The picture of a stream, or what stands in for it until there is one. It can be
/// dragged onto another.
#[component]
fn TilePicture(
    tile: TileUi,
    channel: ChannelRow,
    wall: StoredValue<Wall, LocalStorage>,
) -> impl IntoView {
    let TileUi {
        id,
        name,
        offline,
        playback,
        playing,
        alone,
        ..
    } = tile;
    let has_picture = Signal::derive_local(move || playback.with(Playback::has_picture));
    let failure = Signal::derive_local(move || playback.with(|playback| playback.failure.clone()));
    // Where the renderer draws the video. The tick says it too, but the picture
    // has to move in the frame that moves the tile.
    let surface = wall.with_value(|wall| wall.tiles.surface_for(id));
    let bounds = surface.observe_border_box();
    let moved = RenderEffect::new({
        let wall = wall.get_value();
        move |_previous: Option<()>| {
            if let Some(bounds) = bounds.get() {
                wall.tiles.move_picture(id, bounds);
            }
        }
    });
    let _moved = StoredValue::new_local(moved);
    let preview = preview_of(tile);
    let hue = hue_signal(tile.state.with_value(|state| state.channels), id);
    let background = Signal::derive_local(move || {
        // The decoded frame is under this box, which paints nothing then. The
        // blur is see-through at the tile's edges, where the color would show.
        if has_picture.get() || preview.get().is_some() {
            "none".to_owned()
        } else {
            tile_gradient(hue.get())
        }
    });
    let drag = PictureDrag::new(id, tile.state, wall);

    view! {
        box(
            class = "wall-body",
            a11y:label = move || name.get(),
            on:pointer_down = move |ev: &mut EventCx<'_, events::PointerDown>| {
                drag.press(ev, alone.get_untracked());
            },
            on:pointer_move = move |ev: &mut EventCx<'_, events::PointerMove>| drag.follow(ev),
            on:pointer_up = move |ev: &mut EventCx<'_, events::PointerUp>| drag.release(ev),
            on:pointer_cancel = move |ev: &mut EventCx<'_, events::PointerCancel>| drag.cancel(ev),
            on:double_click = move |_| {
                if tile.mini_on.get_untracked() {
                    tile.toggle_mini();
                } else if alone.get_untracked() {
                    tile.toggle_fill();
                } else {
                    tile.change(|wall| wall.enlarge(&tile.channels(), id));
                }
            }
        ) {
            box(
                class = "wall-video",
                class:playing = move || has_picture.get(),
                node_ref = surface,
                style:background-image = move || Some(background.get())
            ) {
                if move || playing.get() && !has_picture.get() {
                    column(class = "tile-sound") {
                        for channel in move || channel.get(), key = move |_: &RwSignal<ChannelView, LocalStorage>| id {
                            ChannelAvatar(state = tile.state.get_value(), channel = channel)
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
                        format!("{} is offline. The stream starts here when it goes live.", name.get())
                    } else {
                        format!("Starting {}…", name.get())
                    }}}
                }
            }
        }
    }
}

/// Twitch's preview of a live stream that has no picture yet. The channel may be opened
/// from a list that shows no previews, so the tile asks for its own.
fn preview_of(tile: TileUi) -> Signal<Option<String>, LocalStorage> {
    let id = tile.id;
    let recorded = tile.recorded();
    let loading =
        Signal::derive_local(move || !tile.playing.get() && !tile.offline.get() && !recorded.get());
    let (previews, conn) = tile
        .state
        .with_value(|state| (state.previews.clone(), state.conn));
    let refresh = RenderEffect::new({
        let previews = previews.clone();
        let intents = tile.view.with_value(|view| Rc::clone(&view.intents));
        move |_previous: Option<()>| {
            conn.track();
            if loading.get() {
                previews.refresh(&[id], &intents);
            }
        }
    });
    let _refresh = StoredValue::new_local(refresh);
    Signal::derive_local(move || {
        if loading.get() {
            previews.source(id)
        } else {
            None
        }
    })
}
