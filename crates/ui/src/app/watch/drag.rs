//! Dragging a stream onto another: they trade places, or play in sync.

use siphon_shared::riffle::ChannelView;
use zgui::prelude::*;
use zgui::reactive::LocalStorage;
use zgui::reactive::RwSignal;
use zgui::reactive::Signal;
use zgui::reactive::StoredValue;

use crate::app::channels::ChannelAvatarProps;
use crate::app::channels::channel_display_name;
use crate::app::channels::find_channel;
use crate::app::sync;
use crate::app::sync::Link;
use crate::app::wall::DragAction;
use crate::app::wall::TileDrag;
use crate::app::wall::Wall;
use crate::riffle::UiState;

/// How far the pointer goes with the button down before that is a drag.
const DRAG_SLOP: f32 = 6.0;

/// The button, and where it went down.
type Press = (PointerButton, (f32, f32));

/// A press on one stream's picture, until it becomes a drag or a click.
///
/// The pointer can still move over a tile in the frame that takes it away, so the
/// handlers may find these gone.
#[derive(Clone, Copy)]
pub(super) struct PictureDrag {
    id: u64,
    state: StoredValue<UiState, LocalStorage>,
    wall: StoredValue<Wall, LocalStorage>,
    pressed: StoredValue<Option<Press>, LocalStorage>,
    was_dragged: StoredValue<bool, LocalStorage>,
    /// What is dragged, for the whole wall.
    drag: RwSignal<Option<TileDrag>, LocalStorage>,
    at: RwSignal<(f32, f32), LocalStorage>,
}

impl PictureDrag {
    pub(super) fn new(
        id: u64,
        state: StoredValue<UiState, LocalStorage>,
        wall: StoredValue<Wall, LocalStorage>,
    ) -> Self {
        let (drag, at) = wall.with_value(|wall| (wall.controls.drag, wall.controls.drag_at));
        Self {
            id,
            state,
            wall,
            pressed: StoredValue::new_local(None),
            was_dragged: StoredValue::new_local(false),
            drag,
            at,
        }
    }

    /// Takes a press of either button. `alone` is a picture with no other to drag it
    /// onto.
    pub(super) fn press(self, ev: &mut EventCx<'_, events::PointerDown>, alone: bool) {
        // A press of the other button ends a drag.
        if self
            .pressed
            .get_value()
            .is_some_and(|(button, _)| ev.button != Some(button))
        {
            ev.release_pointer();
            self.pressed.set_value(None);
            self.drag.set(None);
            return;
        }
        self.was_dragged.set_value(false);
        let button = ev.button.filter(|button| {
            ev.primary && matches!(button, PointerButton::Primary | PointerButton::Secondary)
        });
        if let Some(button) = button.filter(|_| !alone) {
            self.pressed
                .set_value(Some((button, (ev.position.x.0, ev.position.y.0))));
            // At once: a fast drag is past the tile by its first move.
            ev.capture_pointer();
        }
    }

    pub(super) fn follow(self, ev: &EventCx<'_, events::PointerMove>) {
        let at = (ev.position.x.0, ev.position.y.0);
        let Some((button, from)) = self.pressed.try_get_value().flatten() else {
            return;
        };
        if !self.was_dragged.get_value() {
            if (at.0 - from.0).hypot(at.1 - from.1) < DRAG_SLOP {
                return;
            }
            self.was_dragged.set_value(true);
        }
        self.at.set(at);
        let over = self
            .wall
            .with_value(|wall| wall.tiles.at(at))
            .filter(|over| *over != self.id);
        let action = if button == PointerButton::Secondary {
            DragAction::Sync
        } else {
            DragAction::Swap
        };
        let drag = Some(TileDrag {
            id: self.id,
            action,
            over,
        });
        if self.drag.get_untracked() != drag {
            self.drag.set(drag);
        }
    }

    pub(super) fn release(self, ev: &mut EventCx<'_, events::PointerUp>) {
        if self.pressed.try_get_value().flatten().is_none() {
            return;
        }
        ev.release_pointer();
        self.pressed.set_value(None);
        if !self.was_dragged.get_value() {
            return;
        }
        let drag = self.drag.get_untracked();
        self.drag.set(None);
        let Some((action, over)) = drag.and_then(|drag| Some((drag.action, drag.over?))) else {
            return;
        };
        self.wall.with_value(|wall| match action {
            DragAction::Swap => {
                let channels = self.state.with_value(|state| state.channels);
                wall.swap(&channels.get_untracked(), self.id, over);
            }
            DragAction::Sync => wall.link_sync(self.id, over),
        });
    }

    pub(super) fn cancel(self, ev: &mut EventCx<'_, events::PointerCancel>) {
        if self.pressed.try_get_value().flatten().is_none() {
            return;
        }
        ev.release_pointer();
        self.pressed.set_value(None);
        if self.was_dragged.get_value() {
            self.drag.set(None);
        }
    }
}

/// Whether a tile is dragged over another, and the stream `id` has no part in it.
pub(super) fn left_out(wall: &Wall, id: u64) -> Signal<bool, LocalStorage> {
    let drag = wall.controls.drag;
    let groups = wall.sync.groups;
    Signal::derive_local(move || {
        let Some((drag, over)) = drag.get().and_then(|drag| Some((drag, drag.over?))) else {
            return false;
        };
        match drag.action {
            DragAction::Swap => drag.id != id && over != id,
            DragAction::Sync => {
                groups.with(|groups| !sync::linked(groups, drag.id, over).contains(&id))
            }
        }
    })
}

/// What stands beside the pointer during a drag: the stream, and what letting go of it
/// does.
#[component]
#[allow(clippy::needless_pass_by_value)]
pub(super) fn DragGhost(state: UiState, wall: Wall) -> impl IntoView {
    let channels = state.channels;
    let drag = wall.controls.drag;
    let at = wall.controls.drag_at;
    let area = wall.controls.area;
    let groups = wall.sync.groups;
    let place = Signal::derive_local(move || {
        let (x, y) = at.get();
        let origin = area.window_bounds().map_or((0.0, 0.0), |bounds| {
            let scale = area.scale().max(0.1);
            (bounds.origin.x.0 / scale, bounds.origin.y.0 / scale)
        });
        (x - origin.0 + 12.0, y - origin.1 + 12.0)
    });
    let dragged = Signal::derive_local(move || {
        let drag = drag.get()?;
        find_channel(channels, drag.id)
    });
    let label = Signal::derive_local(move || {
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
    let color = Signal::derive_local(move || {
        let drag = drag.get().filter(|drag| drag.action == DragAction::Sync)?;
        match groups.with(|groups| Some(sync::link_of(groups, drag.id, drag.over?)))? {
            Link::Joins(color) => Some(sync::SYNC_COLORS[color].1.to_owned()),
            Link::Leaves | Link::NoColor => None,
        }
    });

    let state = StoredValue::new_local(state);

    view! {
        for channel in move || dragged.get(), key = |channel: &RwSignal<ChannelView, LocalStorage>| channel.with_untracked(|channel| channel.id) {
            row(
                class = "drag-ghost",
                style:left = move || Some(format!("{:.0}px", place.get().0)),
                style:top = move || Some(format!("{:.0}px", place.get().1))
            ) {
                ChannelAvatar(state = state.get_value(), channel = channel)
                if move || color.get().is_some() {
                    box(class = "menu-dot", style:background-color = move || color.get()) {}
                }
                text {{move || label.get()}}
            }
        }
    }
}
