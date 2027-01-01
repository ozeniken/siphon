//! The pointer and the keyboard on the videos.

use std::cell::Cell;
use std::rc::Rc;

use zgui::prelude::*;
use zgui::reactive::LocalStorage;
use zgui::reactive::RwSignal;

/// What dragging a tile onto another does.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(in crate::app) enum DragAction {
    /// They trade places.
    Swap,
    /// They play in sync, with the groups they are in, or stop if they do already.
    Sync,
}

/// A tile being dragged, and the one under the pointer.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(in crate::app) struct TileDrag {
    pub(in crate::app) id: u64,
    pub(in crate::app) action: DragAction,
    pub(in crate::app) over: Option<u64>,
}

#[derive(Clone)]
pub(in crate::app) struct Controls {
    /// Set once the pointer rested for a moment: the controls on the videos
    /// hide.
    pub(in crate::app) idle: RwSignal<bool, LocalStorage>,
    /// Whether a key was used last: the focused stream shows its controls then,
    /// wherever the pointer is.
    pub(in crate::app) keys_used: RwSignal<bool, LocalStorage>,
    /// The stream under the pointer.
    pub(in crate::app) pointed: RwSignal<Option<u64>, LocalStorage>,
    /// The tile being dragged onto another.
    pub(in crate::app) drag: RwSignal<Option<TileDrag>, LocalStorage>,
    /// Where the pointer is during that, in the window.
    pub(in crate::app) drag_at: RwSignal<(f32, f32), LocalStorage>,
    /// The window's content without the menus that open over it.
    pub(in crate::app) page: NodeRef,
    /// What holds every video and its controls.
    pub(in crate::app) area: NodeRef,
    /// Whether the keyboard moved to where it is by Tab, rather than by a click.
    pub(in crate::app) tabbed: Rc<Cell<bool>>,
}

impl Controls {
    pub(super) fn new() -> Self {
        Self {
            idle: RwSignal::new_local(false),
            keys_used: RwSignal::new_local(false),
            pointed: RwSignal::new_local(None),
            drag: RwSignal::new_local(None),
            drag_at: RwSignal::new_local((0.0, 0.0)),
            page: NodeRef::new(),
            area: NodeRef::new(),
            tabbed: Rc::default(),
        }
    }
}
