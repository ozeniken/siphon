//! The card that names the emote or badge under the pointer and shows it
//! larger. The chat dock has one, whatever the number of pictures in it.

use std::collections::HashMap;
use std::num::NonZeroU16;
use std::rc::Rc;

use siphon_shared::riffle::EmoteProvider;
use siphon_shared::riffle::EmoteSource;
use zgui::prelude::*;
use zgui::reactive::LocalStorage;
use zgui::reactive::RwSignal;
use zgui::reactive::Signal;
use zgui::reactive::on_cleanup_local;
use zgui::reactive::use_local_context;

use crate::avatar::PictureKind;
use crate::avatar::cached;
use crate::emote::Added;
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
    /// Whose emote it is; `None` for a badge.
    pub source: Option<EmoteSource>,
    /// What was typed onto the emote, in order.
    pub added: Vec<Added>,
}

impl Named {
    pub(super) const fn badge(image: Option<u128>, name: String) -> Self {
        Self {
            image,
            name,
            size: None,
            source: None,
            added: Vec::new(),
        }
    }
}

/// The logo of whoever has the emote.
const fn logo(source: EmoteSource) -> &'static str {
    match source {
        EmoteSource::Twitch => LOGO_TWITCH,
        EmoteSource::ThirdParty(EmoteProvider::SevenTv) => LOGO_SEVEN_TV,
        EmoteSource::ThirdParty(EmoteProvider::Bttv) => LOGO_BTTV,
        EmoteSource::ThirdParty(EmoteProvider::Ffz) => LOGO_FFZ,
    }
}

const fn source_name(source: EmoteSource) -> &'static str {
    match source {
        EmoteSource::Twitch => "Twitch",
        EmoteSource::ThirdParty(provider) => provider.name(),
    }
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
    let source_of = Signal::derive_local(move || named.get()?.source);
    let added =
        Signal::derive_local(move || named.get().map_or_else(Vec::new, |named| named.added));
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
                    row(class = "hover-title") {
                        text(class = "hover-name") {{move || named.get().map_or_else(String::new, |named| named.name)}}
                        for source in move || source_of.get(), key = |source: &EmoteSource| *source {
                            { source_logo(source) }
                        }
                    }
                    for item in move || added.get().into_iter().enumerate().collect::<Vec<_>>(), key = |item: &(usize, Added)| (item.0, item.1.clone()) {
                        AddedRow(added = item.1, images = images)
                    }
                }
            }
        }
    }
}

/// One thing typed onto the emote: a plus, its picture, its name.
#[component]
#[allow(clippy::needless_pass_by_value)]
fn AddedRow(
    added: Added,
    images: RwSignal<Rc<HashMap<u128, String>>, LocalStorage>,
) -> impl IntoView {
    let image = added.image;
    let path = move || images.with(|paths| paths.get(&image?).cloned());
    view! {
        row(class = "hover-added") {
            text(class = "hover-plus") {"+"}
            image(class = "hover-added-picture", class:hidden = move || path().is_none(), src = path)
            text(class = "hover-name") {{added.code}}
            { source_logo(added.source) }
        }
    }
}

/// The logo of whoever has the emote.
fn source_logo(source: EmoteSource) -> impl IntoView {
    view! {
        vector(class = "hover-logo", a11y:label = source_name(source), prop:svg = logo(source))
    }
}

// Each from its owner's own site or font.
const LOGO_TWITCH: &str = r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24"><path fill="#a970ff" d="M11.571 4.714h1.715v5.143H11.57zm4.715 0H18v5.143h-1.714zM6 0L1.714 4.286v15.428h5.143V24l4.286-4.286h3.428L22.286 12V0zm14.571 11.143l-3.428 3.428h-3.429l-3 3v-3H6.857V1.714h13.714Z"/></svg>"##;
const LOGO_SEVEN_TV: &str = r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 128 128"><path fill="#29d8f6" d="M90.986 45.953L95.9196 37.3498L98.584 32.801L93.65 24.1978V24H67.3036L77.1712 41.2064L79.9344 45.953H90.986ZM36.6158 103.703L66.2184 52.0842L69.8692 45.7554L60.0016 28.549L57.2388 24.099H15.598L10.6642 32.7022L8 37.251L12.9338 45.8542V46.052H44.5098L19.841 89.068L16.3874 95.1992L21.3212 103.802V104H36.6158M77.862 103.703H92.9592L112.694 69.29L116.148 63.357L111.214 54.7538V54.556H96.0184L86.1508 71.7624L85.46 73.048L75.5924 55.8415L74.902 54.556L65.0344 71.7624L62.2716 76.5088L77.0728 102.318L77.862 103.703Z"/></svg>"##;
const LOGO_BTTV: &str = r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 300 300"><path fill="#D50014" d="M150 1.74C68.409 1.74 1.74 68.41 1.74 150S68.41 298.26 150 298.26h148.26V150.17h-.004c0-.057.004-.113.004-.17C298.26 68.409 231.59 1.74 150 1.74zm0 49c55.11 0 99.26 44.15 99.26 99.26 0 55.11-44.15 99.26-99.26 99.26-55.11 0-99.26-44.15-99.26-99.26 0-55.11 44.15-99.26 99.26-99.26z"/><path fill="#D50014" d="M161.388 70.076c-10.662 0-19.42 7.866-19.42 17.67 0 9.803 8.758 17.67 19.42 17.67 10.662 0 19.42-7.867 19.42-17.67 0-9.804-8.758-17.67-19.42-17.67zm45.346 24.554-.02.022-.004.002c-5.402 2.771-11.53 6.895-18.224 11.978l-.002.002-.004.002c-25.943 19.766-60.027 54.218-80.344 80.33h-.072l-1.352 1.768c-5.114 6.69-9.267 12.762-12.098 18.006l-.082.082.022.021v.002l.004.002.174.176.052-.053.102.053-.07.072c30.826 30.537 81.213 30.431 111.918-.273 30.783-30.784 30.8-81.352.04-112.152l-.005-.004zM87.837 142.216c-9.803 0-17.67 8.758-17.67 19.42 0 10.662 7.867 19.42 17.67 19.42 9.804 0 17.67-8.758 17.67-19.42 0-10.662-7.866-19.42-17.67-19.42z"/></svg>"##;
const LOGO_FFZ: &str = r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24"><path fill="#f0f0f3" d="M11.67 2.94Q11.73 2.94 11.86 2.92Q12.2 2.9 12.37 2.92Q12.66 2.92 12.87 3.01L13.15 3.16Q13.65 3.43 13.93 3.51Q14.03 3.68 14.33 3.94Q14.63 4.21 14.73 4.38Q15.07 4.91 15.22 5.25Q15.47 5.73 15.55 6.18Q15.64 6.81 16.02 7.47Q16.29 7.99 16.78 8.65Q16.91 8.96 16.97 9.37Q17.01 9.62 17.05 10.11Q17.06 10.74 17.12 11.05L17.35 11.6Q17.62 12.22 17.79 12.53Q17.86 12.68 18.04 12.62Q18.22 12.57 18.26 12.41Q18.3 12.17 18.26 11.84Q18.24 11.65 18.17 11.29Q18.03 10.67 18.05 10.36Q18.07 10.21 18.05 9.93Q18.01 9.49 18.09 9.28Q18.2 9.11 18.41 8.77Q18.66 8.35 18.81 8.16Q19.06 7.76 19.52 7.56Q19.97 7.36 20.45 7.4Q20.58 7.59 20.9 7.89L21.19 8.18Q21.38 8.48 21.87 9.03L22.14 9.34Q22.29 9.55 22.5 10.02L22.57 10.17Q22.72 10.44 22.93 10.99Q23.1 11.46 23.22 11.69Q23.28 11.84 23.41 12.17Q23.58 12.58 23.66 12.81Q23.75 13.17 23.75 13.48Q23.81 13.67 23.85 14.05L23.88 14.26Q23.98 14.6 24 14.77Q24.02 15.07 23.9 15.28Q23.75 15.62 23.43 15.95Q23.2 16.17 22.78 16.48L22.29 16.88Q21.45 17.56 20.98 17.83Q20.29 18.26 19.74 18.51Q19.59 18.59 19.33 18.78Q19 19.04 18.79 19.1Q18.72 19.16 18.58 19.29Q18.45 19.42 18.38 19.48Q18.24 19.57 18.11 19.6Q17.98 19.63 17.81 19.59Q17.71 19.57 17.49 19.5Q17.27 19.42 17.16 19.42Q16.95 19.38 16.8 19.48Q16.5 19.65 15.89 19.92Q14.65 20.73 13.15 21.05Q12.75 21.04 11.94 21.06Q11.12 21.09 10.7 21.09Q10.53 21 10.16 20.95Q9.79 20.9 9.62 20.83Q9.37 20.77 9.11 20.64Q8.96 20.54 8.65 20.35Q8.21 20.09 7.98 19.98Q7.74 19.88 7.28 19.55L7.21 19.5Q7.09 19.42 6.92 19.21Q6.68 18.97 6.52 18.87Q6.39 18.87 6.24 18.93Q6.14 18.97 5.99 19.06Q5.71 19.23 5.54 19.25Q5.31 19.29 4.85 19.29Q4.74 19.17 4.54 18.91Q4.34 18.64 4.23 18.51Q4.04 18.32 3.83 18.22L3.45 17.96Q2.67 17.47 2.36 17.14Q2 16.74 1.57 16.48Q1.32 16.27 1.09 15.95Q0.94 15.76 0.67 15.36L0.47 15.05Q-0.07 14.29 0.01 13.57L0.05 13.02Q0.09 12.43 0.1 12.13Q0.16 11.62 0.26 11.24Q0.52 10.55 1.04 9.81Q1.34 9.36 2.02 8.5Q2.33 8.06 2.73 7.84Q3.2 7.57 3.66 7.68Q4.09 7.89 4.36 8.44Q4.4 8.54 4.51 8.73Q4.7 9.03 4.72 9.22Q4.81 9.74 4.83 10.08Q4.85 10.57 4.8 10.95Q4.49 12.01 4.57 12.79Q4.57 13 4.75 13.15Q4.93 13.31 5.14 13.25Q5.29 13.21 5.4 13.06Q5.48 12.98 5.57 12.77L5.65 12.6Q5.8 12.24 6.26 11.6L6.3 11.52Q6.54 11.18 6.83 10.4Q6.98 10.02 7.06 9.83Q7.17 9.55 7.23 8.94Q7.26 8.6 7.3 8.42Q7.34 8.08 7.32 7.38Q7.3 6.56 7.36 6.16Q7.42 6.03 7.49 5.75Q7.63 5.27 7.74 5.06Q7.89 4.87 8.22 4.55Q8.56 4.23 8.7 4.05Q8.84 3.87 9.3 3.64L9.9 3.41Q10.47 3.18 10.78 3.09Q11.25 2.95 11.67 2.94Z"/></svg>"##;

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
