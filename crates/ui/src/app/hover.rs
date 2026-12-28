//! The card that names the emote or badge under the pointer and shows it
//! larger. The chat dock has one, whatever the number of pictures in it.

use std::num::NonZeroU16;

use zgui::prelude::*;
use zgui::reactive::LocalStorage;
use zgui::reactive::RwSignal;
use zgui::reactive::Signal;
use zgui::reactive::on_cleanup_local;
use zgui::reactive::use_local_context;

use crate::avatar::PictureKind;
use crate::avatar::cached;
use crate::riffle::UiState;

/// The picture's height on the card, in CSS pixels. Emotes arrive at up to 64.
const PICTURE_HEIGHT: f32 = 64.0;
/// The widest a picture gets on it.
const PICTURE_WIDTH: f32 = 220.0;
/// The space the card keeps from the dock's edges.
const EDGE: f32 = 8.0;
/// Half the widest card.
const HALF_CARD: f32 = 126.0;

/// What the card shows.
#[derive(Clone, PartialEq)]
pub(super) struct Named {
    pub image: Option<u128>,
    pub name: String,
    /// The picture's own size, when known.
    pub size: Option<(NonZeroU16, NonZeroU16)>,
}

#[derive(Clone)]
struct Shown {
    named: Named,
    /// Which picture asked for it.
    by: u32,
    /// Where the pointer came onto the picture, in the window.
    at: (f32, f32),
}

/// What is under the pointer, for the pictures and the card to share.
#[derive(Clone, Copy)]
pub(super) struct Hover {
    shown: RwSignal<Option<Shown>, LocalStorage>,
    asked: RwSignal<u32, LocalStorage>,
}

impl Hover {
    pub(super) fn new() -> Self {
        Self {
            shown: RwSignal::new_local(None),
            asked: RwSignal::new_local(0),
        }
    }

    /// The enter and leave handlers of one picture. Without a card around, as
    /// in a list outside the dock, they do nothing.
    pub(super) fn over(
        named: Named,
    ) -> (
        impl Fn(&mut EventCx<'_, events::PointerEnter>) + 'static,
        impl Fn(&mut EventCx<'_, events::PointerLeave>) + 'static,
    ) {
        Self::over_with(move || named.clone())
    }

    /// [`Self::over`] for a picture whose id may only be known later: `named`
    /// is asked each time the pointer comes onto it.
    pub(super) fn over_with(
        named: impl Fn() -> Named + 'static,
    ) -> (
        impl Fn(&mut EventCx<'_, events::PointerEnter>) + 'static,
        impl Fn(&mut EventCx<'_, events::PointerLeave>) + 'static,
    ) {
        let hover = use_local_context::<Self>();
        let by = hover.map_or(0, |hover| {
            hover
                .asked
                .try_update_untracked(|asked| {
                    *asked = asked.wrapping_add(1);
                    *asked
                })
                .unwrap_or_default()
        });
        let leave = move || {
            if let Some(hover) = hover
                && hover
                    .shown
                    .try_with_untracked(|shown| shown.as_ref().is_some_and(|shown| shown.by == by))
                    == Some(true)
            {
                hover.shown.set(None);
            }
        };
        // A row that goes away under the pointer is never left.
        on_cleanup_local(leave);
        (
            move |ev: &mut EventCx<'_, events::PointerEnter>| {
                if let Some(hover) = hover {
                    hover.shown.set(Some(Shown {
                        named: named(),
                        by,
                        at: (ev.position.x.0, ev.position.y.0),
                    }));
                }
            },
            move |_: &mut EventCx<'_, events::PointerLeave>| leave(),
        )
    }
}

/// The size a picture is drawn at on the card.
fn drawn(size: Option<(NonZeroU16, NonZeroU16)>) -> (f32, f32) {
    let Some((width, height)) = size else {
        return (PICTURE_HEIGHT, PICTURE_HEIGHT);
    };
    let (width, height) = (f32::from(width.get()), f32::from(height.get()));
    let scale = (PICTURE_HEIGHT / height).min(PICTURE_WIDTH / width);
    (width * scale, height * scale)
}

/// The card itself. `dock` is the element it is placed in.
#[component]
#[allow(clippy::needless_pass_by_value)]
pub(super) fn HoverCard(state: UiState, hover: Hover, dock: NodeRef) -> impl IntoView {
    let images = state.emotes.paths;
    let shown = hover.shown;
    let named = Signal::derive_local(move || shown.get().map(|shown| shown.named));
    // The picker draws a picture this client already had without putting it in
    // the shared table, so the card looks for the file too.
    let on_disk = Signal::derive_local(move || cached(PictureKind::Emote, named.get()?.image?));
    let source = Signal::derive_local(move || {
        let id = named.get()?.image?;
        images
            .with(|paths| paths.get(&id).cloned())
            .or_else(|| on_disk.get())
    });
    let size = Signal::derive_local(move || named.get().map(|named| drawn(named.size)));
    let place = Signal::derive_local(move || {
        let (x, y) = shown.get()?.at;
        let area = dock.window_bounds()?;
        let scale = dock.scale();
        let (left, width) = (area.origin.x.0 / scale, area.size.width.0 / scale);
        let bottom = (area.origin.y.0 + area.size.height.0) / scale;
        let middle = (x - left).clamp(
            HALF_CARD + EDGE,
            (width - HALF_CARD - EDGE).max(HALF_CARD + EDGE),
        );
        Some((middle, bottom - y + 18.0))
    });
    view! {
        if move || named.get().is_some() {
            box(
                class = "hover-anchor",
                style:left = move || place.get().map(|(left, _)| format!("{left}px")),
                style:bottom = move || place.get().map(|(_, bottom)| format!("{bottom}px"))
            ) {
                column(class = "hover-card") {
                    image(
                        class = "hover-picture",
                        class:hidden = move || source.get().is_none(),
                        style:width = move || size.get().map(|(width, _)| format!("{width}px")),
                        style:height = move || size.get().map(|(_, height)| format!("{height}px")),
                        src = move || source.get()
                    )
                    text(class = "hover-name") {{move || named.get().map_or_else(String::new, |named| named.name)}}
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_picture_keeps_its_shape_on_the_card() {
        let size = |width, height| NonZeroU16::new(width).zip(NonZeroU16::new(height));
        assert_eq!(drawn(size(56, 56)), (64.0, 64.0));
        assert_eq!(drawn(size(36, 36)), (64.0, 64.0));
        let (width, height) = drawn(size(384, 64));
        assert!((width - 220.0).abs() < 0.01 && height < 37.0);
        assert_eq!(drawn(None), (64.0, 64.0));
    }
}
