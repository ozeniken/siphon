//! Where each stream is drawn, and what the watch tick says about it.

use std::cell::Cell;
use std::cell::RefCell;
use std::num::NonZeroU16;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::PoisonError;

use siphon_shared::few::FewMap;
use zgui::geom::Device;
use zgui::geom::DevicePx;
use zgui::geom::Rect;
use zgui::prelude::*;
use zgui::reactive::LocalStorage;
use zgui::reactive::RwSignal;

use crate::app::watch::Playback;
use crate::app::watch::Readout;
use crate::chain::StandIn;
use crate::renderer::VideoRect;

/// The tiles, by channel id.
#[derive(Clone)]
pub(in crate::app) struct Tiles {
    /// The surface node of each (created at tile mount).
    surfaces: Rc<RefCell<FewMap<u64, NodeRef>>>,
    /// Where the renderer draws each picture on screen.
    pub(in crate::app) rects: Arc<Mutex<FewMap<u64, VideoRect>>>,
    /// The width of each stream's video over its height, once it is known.
    pub(in crate::app) shapes: RwSignal<FewMap<u64, f32>, LocalStorage>,
    /// How high each stream is drawn, in device pixels, for its quality.
    pub(in crate::app) heights: Rc<RefCell<FewMap<u64, Option<NonZeroU16>>>>,
    /// More than one stream is drawn.
    pub(in crate::app) several: Rc<Cell<bool>>,
    /// What each stream's controls show (see
    /// [`WatchContext::report`](crate::app::engine::WatchContext::report)).
    pub(in crate::app) playback: RwSignal<Rc<FewMap<u64, Playback>>, LocalStorage>,
    /// The numbers in them that change with every frame.
    pub(in crate::app) readouts: RwSignal<FewMap<u64, Readout>, LocalStorage>,
    /// Whether the graphics card stopped answering, and the videos stand still.
    pub(in crate::app) gpu_stuck: RwSignal<bool, LocalStorage>,
    /// Whether resizes are out of sync, or were.
    pub(in crate::app) stand_in: RwSignal<StandIn, LocalStorage>,
}

/// A tile's box as the renderer takes it.
/// A tile's box as the renderer takes it.
pub(in crate::app) const fn video_rect(bounds: Rect<DevicePx, Device>) -> VideoRect {
    (
        bounds.origin.x.0,
        bounds.origin.y.0,
        bounds.size.width.0,
        bounds.size.height.0,
    )
}

impl Tiles {
    pub(super) fn new(rects: Arc<Mutex<FewMap<u64, VideoRect>>>) -> Self {
        Self {
            surfaces: Rc::default(),
            rects,
            shapes: RwSignal::new_local(FewMap::new()),
            heights: Rc::default(),
            several: Rc::default(),
            playback: RwSignal::new_local(Rc::new(FewMap::new())),
            readouts: RwSignal::new_local(FewMap::new()),
            gpu_stuck: RwSignal::new_local(false),
            stand_in: RwSignal::new_local(StandIn::No),
        }
    }

    /// A fresh surface node for one tile mount: the tick publishes each
    /// tile's bounds from these for the renderer's per-tile video
    /// passes. Fresh per mount, never shared with the previous mount:
    /// sharing one handle let the old tile's disposal unbind the new
    /// tile's element (measured: the first tile's surface unbound
    /// when a second tile was added, rect gone, tile black while its
    /// decoder kept putting frames).
    pub(in crate::app) fn surface_for(&self, id: u64) -> NodeRef {
        let node = NodeRef::new();
        self.surfaces.borrow_mut().insert(id, node);
        node
    }

    /// Moves the picture of a stream that is on screen.
    pub(in crate::app) fn move_picture(&self, id: u64, bounds: Rect<DevicePx, Device>) {
        let mut rects = self.rects.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(rect) = rects.get_mut(&id) {
            *rect = video_rect(bounds);
        }
    }

    /// Every created tile surface, for the tick's rect publishing.
    pub(in crate::app) fn surfaces(&self) -> Vec<(u64, NodeRef)> {
        self.surfaces
            .borrow()
            .iter()
            .map(|(id, node)| (*id, *node))
            .collect()
    }

    /// The tile at a point of the window, in CSS pixels.
    pub(in crate::app) fn at(&self, (x, y): (f32, f32)) -> Option<u64> {
        self.surfaces().into_iter().find_map(|(id, node)| {
            let area = node.window_bounds()?;
            let (x, y) = (x * node.scale(), y * node.scale());
            let inside = (area.origin.x.0..area.origin.x.0 + area.size.width.0).contains(&x)
                && (area.origin.y.0..area.origin.y.0 + area.size.height.0).contains(&y);
            inside.then_some(id)
        })
    }

    /// Takes how high streams are drawn.
    pub(in crate::app) fn note_heights(
        &self,
        drawn: impl IntoIterator<Item = (u64, Option<NonZeroU16>)>,
    ) {
        self.heights.borrow_mut().extend(drawn);
    }

    /// The height a stream's quality goes by. One without a tile yet gets a small
    /// one, so it is not fetched in full first.
    pub(in crate::app) fn height_of(&self, id: u64) -> Option<NonZeroU16> {
        let heights = self.heights.borrow();
        heights
            .get(&id)
            .copied()
            .unwrap_or_else(|| heights.values().flatten().min().copied())
    }
}
