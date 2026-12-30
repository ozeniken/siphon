//! The list the chat's rows are in: it stays at the newest one until the
//! reader scrolls up, and then keeps what they read where it is.
//!
//! Two rules keep it still. Only the reader ends the following, never a
//! change of the content (see [`Follow`]). And every row is a whole number of
//! device pixels tall (see [`Row`]), so a row that comes or goes moves the
//! others by exactly its height.

use std::collections::HashMap;
use std::hash::Hash;
use std::rc::Rc;
use std::time::Duration;
use std::time::Instant;

use zgui::component;
use zgui::geom::DevicePx;
use zgui::geom::Point;
use zgui::prelude::*;
use zgui::reactive::LocalStorage;
use zgui::reactive::RenderEffect;
use zgui::reactive::RwSignal;
use zgui::reactive::Signal;
use zgui::reactive::StoredValue;
use zgui::reactive::on_cleanup_local;
use zgui::view;
use zgui::vocab::ScrollDelta;
use zgui_ui::prelude::*;

/// How far off the end still counts as at it, in device pixels.
const SLACK: f32 = 40.0;
/// How long after the wheel turned the list may still be moving because of it.
const WHEEL: Duration = Duration::from_millis(300);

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

/// The rows of `items` in a scroll area, after `children`. `id` names a row
/// for as long as it is there, and `version` changes when it has to be drawn
/// again.
#[component]
#[allow(clippy::needless_pass_by_value, clippy::too_many_arguments)]
pub(super) fn ChatList<T, K, V, R, RV>(
    items: Signal<Vec<T>, LocalStorage>,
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
    T: Clone + 'static,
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
            column(class = "chat-msg-list") {
                { keep_following(items, of, following, away, follow) }
                {children.into_view_once()}
                for item in move || items.get(), key = move |item: &T| id(item) {
                    Row(id = id(&item), item = item, version = version, built = built, row = Rc::clone(&row))
                }
            }
        }
    }
}

/// The rows that are there, by id.
type Built<K, T> = StoredValue<HashMap<K, RwSignal<T, LocalStorage>>, LocalStorage>;

/// Moves the scroll area it is in to its end, for as long as it follows.
fn keep_following<T: 'static>(
    items: Signal<Vec<T>, LocalStorage>,
    of: Signal<Option<u64>, LocalStorage>,
    following: RwSignal<bool, LocalStorage>,
    away: RwSignal<bool, LocalStorage>,
    follow: StoredValue<Follow, LocalStorage>,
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
    // And after a layout, for a row that got taller, or a list that did.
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
    let _effects = StoredValue::new_local((arriving, asked, moving));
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
#[allow(clippy::needless_pass_by_value)]
fn Row<T, K, V, R, RV>(
    id: K,
    item: T,
    version: fn(&T) -> V,
    built: Built<K, T>,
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
    on_cleanup_local(move || {
        built.try_update_value(|built| {
            // The same row, built again, can be there before this one goes.
            if built.get(&id) == Some(&shown) {
                built.remove(&id);
            }
        });
    });
    let content = NodeRef::new();
    let size = content.observe_border_size();
    // Nothing until it is measured, which is in the frame that builds it: rows
    // below it are never at a fraction, not even for one pass of the layout.
    let height = move || {
        let height = size.get().map_or(0.0, |size| size.height.0.round());
        let scale = content.scale();
        let scale = if scale > 0.0 { scale } else { 1.0 };
        Some(format!("{}px", height / scale))
    };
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
