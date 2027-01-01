//! The list the chat's rows are in: it stays at the newest one until the
//! reader scrolls up, and then keeps what they read where it is.
//!
//! Two rules keep it still. Only the reader ends the following, never a
//! change of the content (see [`Follow`]). And every row is a whole number of
//! device pixels tall (see [`Row`]), so a row that comes or goes moves the
//! others by exactly its height.
//!
//! Only the rows around what shows are built (see [`Rows`]): a chat is often
//! opened just to look at it, and all of its rows take many frames to build.

use std::collections::HashMap;
use std::collections::HashSet;
use std::hash::Hash;
use std::ops::Range;
use std::rc::Rc;
use std::time::Duration;
use std::time::Instant;

use zgui::component;
use zgui::geom::DevicePx;
use zgui::geom::Point;
use zgui::prelude::*;
use zgui::reactive::LocalStorage;
use zgui::reactive::Memo;
use zgui::reactive::RenderEffect;
use zgui::reactive::RwSignal;
use zgui::reactive::Signal;
use zgui::reactive::StoredValue;
use zgui::reactive::on_cleanup_local;
use zgui::view;
use zgui::vocab::ScrollDelta;
use zgui_ui::prelude::*;
use zgui_ui::virtualize::MeasuredWindow;
use zgui_ui::virtualize::measured_window;

/// How far off the end still counts as at it, in device pixels.
const SLACK: f32 = 40.0;
/// How long after the wheel turned the list may still be moving because of it.
const WHEEL: Duration = Duration::from_millis(300);
/// How many rows are built beyond each edge of what shows.
const OVERSCAN: usize = 8;
/// How tall a row counts as until it is built, in CSS pixels.
const ESTIMATE: f32 = 30.0;
/// The tallest box that stands in for rows, in device pixels.
const GAP: f32 = 512.0;

/// Where the list is, in device pixels.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
struct Place {
    offset: f32,
    content: f32,
    port: f32,
}

impl Place {
    /// How much there is below what shows.
    fn below(self) -> f32 {
        (self.content - self.port - self.offset).max(0.0)
    }

    fn same_size(self, other: Self) -> bool {
        (self.content - other.content).abs() < 0.5 && (self.port - other.port).abs() < 0.5
    }
}

/// Tells the reader's scrolling from everything else that moves the list.
///
/// Anchoring is off while the list follows, so then only the reader moves it
/// up while its size stays the same.
#[derive(Debug, Default)]
struct Follow {
    last: Place,
    wheel: Option<Instant>,
}

impl Follow {
    /// The wheel turned up over the list. Whether that ends the following: a
    /// list with nothing to scroll has no other place to be.
    fn wheel_up(&mut self, now: Instant) -> bool {
        self.wheel = Some(now);
        self.last.content - self.last.port > 0.5
    }

    /// Whether the list follows the newest row, now that it is at `place`.
    fn moved(&mut self, following: bool, place: Place, now: Instant) -> bool {
        let last = std::mem::replace(&mut self.last, place);
        let resized = !place.same_size(last);
        let up = place.offset < last.offset - 0.5;
        if following {
            return resized || !up || place.below() < 1.0;
        }
        // Scrolled back, or a list that has shrunk to what the reader sees.
        let down = !resized && place.offset > last.offset;
        down && place.below() <= SLACK || place.below() < 1.0 && !self.turning(now)
    }

    /// Whether the list follows from here when rows come. A nudge does not
    /// leave the newest row for good.
    fn arrived(&self, following: bool, now: Instant) -> bool {
        following || self.last.below() <= SLACK && !self.turning(now)
    }

    /// Whether the wheel may still be moving the list.
    fn turning(&self, now: Instant) -> bool {
        self.wheel.is_some_and(|at| now.duration_since(at) < WHEEL)
    }
}

/// Which rows are built, by how tall the others are.
struct Rows<K> {
    ids: Vec<K>,
    /// The rows that were built once, in device pixels.
    heights: HashMap<K, f32>,
    /// Which list the rows are of.
    of: Option<u64>,
    place: Place,
    /// The ids changed after `place` was laid out.
    stale: bool,
    /// The row at the top of what shows, and how far into it that is.
    top: Option<(K, f32)>,
    built: Option<Range<usize>>,
}

impl<K> Default for Rows<K> {
    fn default() -> Self {
        Self {
            ids: Vec::new(),
            heights: HashMap::new(),
            of: None,
            place: Place::default(),
            stale: false,
            top: None,
            built: None,
        }
    }
}

impl<K: Clone + Eq + Hash> Rows<K> {
    /// The rows to build for a list at `place`, or at its end when it follows.
    fn window(
        &mut self,
        ids: &[K],
        of: Option<u64>,
        place: Place,
        following: bool,
        scale: f32,
    ) -> MeasuredWindow {
        // Another list starts at its end.
        let following = std::mem::replace(&mut self.of, of) != of || following;
        if self.place != place {
            self.place = place;
            self.stale = false;
        }
        if self.ids != ids {
            ids.clone_into(&mut self.ids);
            let there: HashSet<&K> = ids.iter().collect();
            self.heights.retain(|id, _| there.contains(id));
            self.stale = true;
            self.built = None;
        }
        let heights: Vec<f32> = ids
            .iter()
            .map(|id| {
                let known = self.heights.get(id).copied();
                known.unwrap_or_else(|| (ESTIMATE * scale).round())
            })
            .collect();
        // Rows went or came since the layout: what the reader sees is what tells
        // where the list will be.
        let held = self
            .top
            .as_ref()
            .filter(|_| self.stale)
            .and_then(|(id, into)| {
                let at = ids.iter().position(|other| other == id)?;
                Some(heights[..at].iter().sum::<f32>() + into)
            });
        let offset = if following {
            (heights.iter().sum::<f32>() - place.port).max(0.0)
        } else {
            held.unwrap_or(place.offset)
        };
        let mut start = 0.0;
        self.top = ids.iter().zip(&heights).find_map(|(id, height)| {
            let into = offset - start;
            start += height;
            (start > offset).then(|| (id.clone(), into))
        });
        let window = measured_window(&heights, place.port, offset, OVERSCAN, self.built.take());
        self.built = Some(window.indices());
        window
    }
}

/// The rows of `items` in a scroll area, after `children`. `id` names a row
/// for as long as it is there, and `version` changes when it has to be drawn
/// again.
#[component]
#[allow(clippy::needless_pass_by_value, clippy::too_many_arguments)]
pub(super) fn ChatList<T, K, V, R, RV>(
    /// A memo, because every change of it is looked through several times.
    items: Memo<Vec<T>>,
    id: fn(&T) -> K,
    version: fn(&T) -> V,
    row: R,
    /// Which list this is: another one starts at its newest row.
    of: Signal<Option<u64>, LocalStorage>,
    /// Whether it stays at the newest row. Set it to go there.
    following: RwSignal<bool, LocalStorage>,
    /// Told whether the reader is away from the newest row.
    away: RwSignal<bool, LocalStorage>,
    children: Children,
) -> impl IntoView
where
    T: Clone + Send + Sync + 'static,
    K: Clone + Eq + Hash + 'static,
    V: Clone + Eq + Hash + 'static,
    R: Fn(T) -> RV + 'static,
    RV: IntoView + 'static,
{
    let row = Rc::new(row);
    let built: Built<K, T> = StoredValue::new_local(HashMap::new());
    let follow = StoredValue::new_local(Follow::default());
    // Changed items reach the rows that are already there.
    let changes = RenderEffect::new(move |_| {
        items.with(|items| {
            for item in items {
                let shown = built.with_value(|built| built.get(&id(item)).copied());
                if let Some(shown) = shown
                    && shown.with_untracked(|shown| version(shown) != version(item))
                {
                    shown.set(item.clone());
                }
            }
        });
    });
    let _changes = StoredValue::new_local(changes);
    let list = NodeRef::new();
    let place = RwSignal::new_local(Place::default());
    let rows = StoredValue::new_local(Rows::<K>::default());
    let resized = RwSignal::new_local(());
    let window = Memo::new(move |_| {
        resized.track();
        let (of, place, following) = (of.get(), place.get(), following.get());
        let ids: Vec<K> = items.with(|items| items.iter().map(id).collect());
        rows.try_update_value(|rows| rows.window(&ids, of, place, following, scale(list)))
            .unwrap_or_default()
    });
    let shown = move || {
        let window = window.get();
        items.with(|items| {
            let end = window.end().min(items.len());
            items[window.first.min(end)..end].to_vec()
        })
    };
    view! {
        ScrollArea(
            class = "chat-messages",
            class:following = move || following.get(),
            on:wheel = move |ev: &mut EventCx<'_, events::Wheel>| {
                let up = match ev.delta {
                    ScrollDelta::Lines { y, .. } => y < 0.0,
                    ScrollDelta::Pixels(by) => by.height.0 < 0.0,
                    _ => false,
                };
                if up
                    && follow.try_update_value(|follow| follow.wheel_up(Instant::now())) == Some(true)
                {
                    following.set(false);
                }
            }
        ) {
            column(class = "chat-msg-list", node_ref = list) {
                { keep_following(items, of, following, away, follow, resized, place) }
                {children.into_view_once()}
                Gap(height = Signal::derive_local(move || window.get().lead), list = list)
                for item in shown, key = move |item: &T| id(item) {
                    Row(
                        id = id(&item),
                        item = item,
                        version = version,
                        built = built,
                        list = list,
                        rows = rows,
                        resized = resized,
                        row = Rc::clone(&row)
                    )
                }
                Gap(height = Signal::derive_local(move || window.get().trail), list = list)
            }
        }
    }
}

/// The room of the rows that are not built, `height` device pixels of it.
///
/// It is many small boxes, because one tall box is not a whole number of
/// device pixels: its height in CSS pixels has too few digits for that. The
/// list would then shift by a pixel now and again (see [`Row`]).
#[component]
#[allow(clippy::needless_pass_by_value)]
fn Gap(height: Signal<f32, LocalStorage>, list: NodeRef) -> impl IntoView {
    let boxes = move || {
        let whole = std::iter::repeat_n(GAP, (height.get() / GAP) as usize);
        let rest = height.get() % GAP;
        let all: Vec<_> = whole.chain([rest]).enumerate().collect();
        all
    };
    view! {
        for gap in boxes, key = |(at, height): &(usize, f32)| (*at, height.to_bits()) {
            box(class = "chat-gap", style:height = move || Some(format!("{}px", gap.1 / scale(list))))
        }
    }
}

/// How many device pixels one CSS pixel is.
fn scale(node: NodeRef) -> f32 {
    let scale = node.scale();
    if scale > 0.0 { scale } else { 1.0 }
}

/// The rows that are there, by id.
type Built<K, T> = StoredValue<HashMap<K, RwSignal<T, LocalStorage>>, LocalStorage>;

/// Moves the scroll area it is in to its end, for as long as it follows.
fn keep_following<T: Send + Sync + 'static>(
    items: Memo<Vec<T>>,
    of: Signal<Option<u64>, LocalStorage>,
    following: RwSignal<bool, LocalStorage>,
    away: RwSignal<bool, LocalStorage>,
    follow: StoredValue<Follow, LocalStorage>,
    // Told that a row is not as tall as it was.
    resized: RwSignal<(), LocalStorage>,
    // Told where the list is after each layout.
    at: RwSignal<Place, LocalStorage>,
) -> impl IntoView {
    let context = ScrollAreaContext::current();
    let to_end = move || {
        if let Some(context) = context {
            // Cut to the real end when it is carried out, after the layout.
            context.viewport().scroll_to(
                ScrollTarget::Offset(Point::new(DevicePx(0.0), DevicePx(f32::MAX))),
                ScrollBehavior::Instant,
            );
        }
    };
    // In the flush that changes the rows, so a new one is first drawn at the end.
    let arriving = RenderEffect::new(move |before: Option<Option<u64>>| {
        items.track();
        let of = of.get();
        let was = following.get_untracked();
        let now = before != Some(of)
            || follow
                .try_with_value(|follow| follow.arrived(was, Instant::now()))
                .unwrap_or(was);
        if now != was {
            following.set(now);
        }
        if now {
            to_end();
        }
        of
    });
    // Somebody asked to go there.
    let asked = RenderEffect::new(move |_| {
        if following.get() {
            to_end();
        }
    });
    // A row got taller, as when its pictures arrive. Without this the list goes
    // there only once it is told of its new length, a layout later, and that is
    // more of them than ZGUI does in one frame.
    let growing = RenderEffect::new(move |_| {
        resized.track();
        if following.get_untracked() {
            to_end();
        }
    });
    // And after a layout, for a list that got taller.
    let moving = RenderEffect::new(move |_| {
        let Some(context) = context else {
            return;
        };
        let position = context.position();
        let place = Place {
            offset: position.offset.y.0,
            content: position.content_size.height.0,
            port: position.scrollport.height.0,
        };
        if at.get_untracked() != place {
            at.set(place);
        }
        let was = following.get_untracked();
        let now = follow
            .try_update_value(|follow| follow.moved(was, place, Instant::now()))
            .unwrap_or(was);
        if now != was {
            following.set(now);
        }
        let far = !now && place.below() > SLACK;
        if away.get_untracked() != far {
            away.set(far);
        }
        if now && place.below() > 0.0 {
            to_end();
        }
    });
    let _effects = StoredValue::new_local((arriving, asked, growing, moving));
    view! {
        box(a11y:hidden = true)
    }
}

/// One row, in a box of whole device pixels.
///
/// Layout rounds an edge from its distance to the top of the list. Heights
/// with fractions would make rows round up or down by turns as others come
/// and go above them, and that is a jitter of a pixel.
#[component]
#[allow(clippy::needless_pass_by_value, clippy::too_many_arguments)]
fn Row<T, K, V, R, RV>(
    id: K,
    item: T,
    version: fn(&T) -> V,
    built: Built<K, T>,
    /// What the rows are in. A row's own nodes have no scale before a layout.
    list: NodeRef,
    rows: StoredValue<Rows<K>, LocalStorage>,
    /// Told that a row is not as tall as it was.
    resized: RwSignal<(), LocalStorage>,
    row: Rc<R>,
) -> impl IntoView
where
    T: Clone + 'static,
    K: Clone + Eq + Hash + 'static,
    V: Clone + Eq + Hash + 'static,
    R: Fn(T) -> RV + 'static,
    RV: IntoView + 'static,
{
    let shown = RwSignal::new_local(item);
    built.update_value(|built| {
        built.insert(id.clone(), shown);
    });
    let content = NodeRef::new();
    let size = content.observe_border_size();
    // Nothing until it is measured, which is in the frame that builds it: rows
    // below it are never at a fraction, not even for one pass of the layout.
    let known = rows.with_value(|rows| rows.heights.get(&id).copied());
    let height = RwSignal::new_local(known.unwrap_or(0.0));
    let measuring = RenderEffect::new({
        let id = id.clone();
        move |_| {
            let Some(size) = size.get() else {
                return;
            };
            let now = size.height.0.round();
            // One pixel more or less is how its place was rounded.
            if (now - height.get_untracked()).abs() > 1.0 {
                height.set(now);
                rows.update_value(|rows| {
                    rows.heights.insert(id.clone(), now);
                });
                resized.set(());
            }
        }
    });
    let _measuring = StoredValue::new_local(measuring);
    on_cleanup_local(move || {
        built.try_update_value(|built| {
            // The same row, built again, can be there before this one goes.
            if built.get(&id) == Some(&shown) {
                built.remove(&id);
            }
        });
    });
    let height = move || Some(format!("{}px", height.get() / scale(list)));
    view! {
        box(class = "chat-row", style:height = height) {
            column(class = "chat-row-content", node_ref = content) {
                for item in move || [shown.get()], key = move |item: &T| version(item) {
                    {row(item)}
                }
            }
        }
    }
}

#[cfg(test)]
mod tests;
