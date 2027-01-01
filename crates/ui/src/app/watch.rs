//! The Watch page: the wall of videos with everything about a stream on its own
//! picture, and the chat dock beside it.

use std::cell::RefCell;
use std::rc::Rc;
use std::time::Duration;

use zgui::prelude::*;
use zgui::reactive::LocalStorage;
use zgui::reactive::RenderEffect;
use zgui::reactive::RwSignal;
use zgui::reactive::Signal;
use zgui::reactive::StoredValue;
use zgui::reactive::UnsyncCallback;
use zgui::runtime::use_window;
use zgui_ui_primitives::Side;

use super::ViewState;
use super::icons::ICON_CHAT;
use super::icons::ICON_FS_COMPRESS;
use super::mini::MiniPlayer;
use super::vods::VodPageProps;
use super::wall::Browse;
use super::wall::Wall;
use crate::riffle::UiState;

mod add_stream;
mod bar;
mod dock;
mod drag;
mod full_screen;
mod keys;
mod picker;
mod readout;
mod seek_bar;
mod streams;
mod tile;

#[cfg(test)]
mod tests;

use self::add_stream::AddStreamProps;
pub(super) use self::bar::ChannelsButtonProps;
pub(super) use self::bar::WallActionsProps;
use self::dock::ChatColumnProps;
use self::dock::count_unread;
use self::dock::join_chats;
use self::drag::DragGhostProps;
pub(super) use self::full_screen::leave_fullscreen;
pub(super) use self::keys::clicked_control_key;
pub(super) use self::keys::player_key;
pub(super) use self::keys::search_key;
use self::picker::StreamPickerProps;
pub(super) use self::readout::Playback;
pub(super) use self::readout::Readout;
use self::streams::Arrangement;
use self::streams::Streams;
use self::streams::members_of;
use self::tile::WallTileProps;

/// How long the pointer rests before the controls hide.
const CONTROLS_REST: Duration = Duration::from_millis(2500);

#[component]
#[allow(clippy::needless_pass_by_value)]
pub(super) fn WatchView(state: UiState, view: ViewState) -> impl IntoView {
    let window = use_window();
    let wall = view.wall.clone();
    let streams = Streams::of(state.channels, &wall);
    let shown = wall.chat.shown;
    let dock_effect = RenderEffect::new(move |_: Option<()>| shown.set(streams.chat.get()));
    let _dock_effect = StoredValue::new_local(dock_effect);
    let page = NodeRef::new();
    let arranged = Arrangement::follow(&wall, streams, page, &window);
    let wake_controls = hide_rested_controls(&wall);
    join_chats(&state, &view, streams);
    count_unread(&state, &wall, streams.chat);

    let drag = wall.controls.drag;
    let area = wall.controls.area;
    let mini_on = wall.screen.mini.on();
    let chat_open = wall.chat.open;
    let immersive = Signal::derive_local({
        let window = window.clone();
        move || window.fullscreen().get().is_some()
    });
    let strip = Signal::derive_local(move || immersive.get() && !chat_open.get());
    let adding = RwSignal::new_local(false);
    let leave = UnsyncCallback::new({
        let wall = wall.clone();
        move |()| leave_fullscreen(&window, &wall)
    });
    let dock_state = state.clone();
    let dock_view = view.clone();
    let state = StoredValue::new_local(state);
    let view = StoredValue::new_local(view);
    let wall = StoredValue::new_local(wall);

    view! {
        row(
            class = "watch-wrap",
            node_ref = page,
            class:picking = move || streams.empty.get() && streams.rooms.get().is_empty(),
            on:pointer_move = move |_| wake_controls()
        ) {
            column(class = "video-col") {
                if move || streams.browsing.get().is_some() {
                    if move || mini_on.get() {
                        { mini_ended(wall.with_value(|wall| wall.screen.mini.clone())) }
                    } else {
                        for page in move || streams.browsing.get(), key = |page: &Browse| *page {
                            { match page {
                                Browse::Channels => AnyView::new(view! {
                                    StreamPicker(state = state.get_value(), view = view.get_value())
                                }),
                                Browse::Vods(channel) => AnyView::new(view! {
                                    VodPage(state = state.get_value(), view = view.get_value(), channel = channel)
                                }),
                            } }
                        }
                    }
                } else {
                    box(class = "wall-wrap", node_ref = area) {
                        box(class = "wall-grid", class:dragging = move || drag.get().is_some(), a11y:label = "Streams") {
                            for id in move || streams.tiles.get(), key = |id: &u64| *id {
                                WallTile(
                                    id = id,
                                    state = state.get_value(),
                                    view = view.get_value(),
                                    places = arranged.places,
                                    focus = streams.focus
                                )
                            }
                        }
                        DragGhost(state = state.get_value(), wall = wall.get_value())
                        if move || strip.get() {
                            WallStrip(
                                state = state.get_value(),
                                view = view.get_value(),
                                members = streams.members,
                                arranged = arranged,
                                adding = adding,
                                leave = leave
                            )
                        }
                    }
                }
            }
            ChatColumn(
                state = dock_state,
                view = dock_view,
                streams = streams,
                width = arranged.chat_width,
                adding = adding,
                immersive = immersive,
                leave = leave
            )
        }
    }
}

/// Hides the controls once the pointer has rested, for as long as the caller is mounted.
/// What it gives back shows them again when the pointer moves.
fn hide_rested_controls(wall: &Wall) -> impl Fn() + use<> {
    let (idle, keys_used) = (wall.controls.idle, wall.controls.keys_used);
    let timers = Timers::current();
    let waiting: Rc<RefCell<Option<zgui::view::TimeoutHandle>>> = Rc::default();
    let wait: Rc<dyn Fn()> = Rc::new({
        let waiting = Rc::clone(&waiting);
        move || {
            *waiting.borrow_mut() = None;
            if let Some(timers) = &timers {
                let handle = timers.set_timeout(CONTROLS_REST, move || {
                    idle.set(true);
                    keys_used.set(false);
                });
                *waiting.borrow_mut() = Some(handle);
            }
        }
    });
    // Whatever shows the controls, a key included, starts the wait over.
    let shown_effect = RenderEffect::new({
        let wait = Rc::clone(&wait);
        let playback = wall.tiles.playback;
        move |_previous: Option<()>| {
            keys_used.track();
            playback.track();
            if keys_used.get_untracked() && waiting.borrow().is_none() {
                wait();
            }
        }
    });
    let _shown_effect = StoredValue::new_local(shown_effect);
    move || {
        idle.set(false);
        wait();
    }
}

/// The buttons for the whole wall in full screen without the chat, at the right edge.
#[component]
#[allow(clippy::needless_pass_by_value)]
fn WallStrip(
    state: UiState,
    view: ViewState,
    members: Signal<Vec<u64>, LocalStorage>,
    arranged: Arrangement,
    /// Whether the list for another stream is open.
    adding: RwSignal<bool, LocalStorage>,
    /// Leaves full screen.
    leave: UnsyncCallback<()>,
) -> impl IntoView {
    let chat_open = view.wall.chat.open;
    view! {
        column(
            class = "wall-strip",
            class:open = move || adding.get(),
            style:top = move || arranged.strip_middle().map(|middle| format!("{:.0}px", middle - 53.0))
        ) {
            control(
                class = "icon-btn",
                tabindex = Focus::Sequential,
                a11y:label = "Show chat",
                on:click = move |_| chat_open.set(true)
            ) {
                vector(class = "icon", prop:svg = ICON_CHAT)
            }
            AddStream(state = state, view = view, members = members, open = adding, side = Side::Left, class = "strip-add")
            control(
                class = "icon-btn",
                tabindex = Focus::Sequential,
                a11y:label = "Leave full screen",
                on:click = move |_| leave.run(())
            ) {
                vector(class = "icon", prop:svg = ICON_FS_COMPRESS)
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
