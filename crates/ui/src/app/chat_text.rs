//! The words and emotes of a chat message.

use siphon_shared::riffle::ChatSegment;
use siphon_shared::riffle::EmotePicture;
use siphon_shared::riffle::PictureId;
use siphon_shared::riffle::protocol::BTTV_EFFECT_PARTY;
use siphon_shared::riffle::protocol::BTTV_EFFECT_ROTATE_LEFT;
use siphon_shared::riffle::protocol::BTTV_EFFECT_ROTATE_RIGHT;
use siphon_shared::riffle::protocol::BTTV_EFFECT_ZERO_SPACE;
use siphon_shared::riffle::protocol::FFZ_EFFECT_APPEAR;
use siphon_shared::riffle::protocol::FFZ_EFFECT_BOUNCE;
use siphon_shared::riffle::protocol::FFZ_EFFECT_CURSED;
use siphon_shared::riffle::protocol::FFZ_EFFECT_FLIP_X;
use siphon_shared::riffle::protocol::FFZ_EFFECT_FLIP_Y;
use siphon_shared::riffle::protocol::FFZ_EFFECT_GREYSCALE;
use siphon_shared::riffle::protocol::FFZ_EFFECT_GROW_X;
use siphon_shared::riffle::protocol::FFZ_EFFECT_HYPER_RED;
use siphon_shared::riffle::protocol::FFZ_EFFECT_JAM;
use siphon_shared::riffle::protocol::FFZ_EFFECT_LEAVE;
use siphon_shared::riffle::protocol::FFZ_EFFECT_RAINBOW;
use siphon_shared::riffle::protocol::FFZ_EFFECT_ROTATE;
use siphon_shared::riffle::protocol::FFZ_EFFECT_SEPIA;
use siphon_shared::riffle::protocol::FFZ_EFFECT_SHAKE;
use siphon_shared::riffle::protocol::FFZ_EFFECT_SLIDE;
use zgui::prelude::*;
use zgui::reactive::LocalStorage;
use zgui::reactive::Signal;

use super::hover::Hover;
use super::hover::Named;
use crate::emote::Piece;
use crate::emote::compose;
use crate::pictures::Pictures;
use crate::pictures::Size;
use crate::user_card::UserCard;
use crate::user_card::Whom;

/// What a click on somebody's name in a message opens.
#[derive(Clone, Copy)]
pub(super) struct Names {
    /// Whose chat the message is in.
    pub(super) channel: u64,
    pub(super) card: UserCard,
}

#[component]
#[allow(clippy::needless_pass_by_value, clippy::redundant_clone)]
pub(super) fn ChatSegments(
    segments: Signal<Vec<ChatSegment>, LocalStorage>,
    images: Pictures,
    names: Option<Names>,
) -> impl IntoView {
    view! {
        box(class = "chat-segments") {
            for item in move || compose(segments.get()).into_iter().enumerate().collect::<Vec<_>>(), key = |item: &(usize, Piece)| item.0 {
                ChatPieceView(piece = item.1.clone(), images = images, names = names)
            }
        }
    }
}

/// FFZ effect transforms: horizontal/vertical flips (`ffzX`, `ffzY`) as one
/// scale so they compose. `ffzW` is a layout width (`emote_size`).
fn emote_effects_transform(effects: u32) -> Option<String> {
    // BTTV's quarter turns, outside the flips.
    let turn = if effects & BTTV_EFFECT_ROTATE_LEFT != 0 {
        "rotate(-90deg) "
    } else if effects & BTTV_EFFECT_ROTATE_RIGHT != 0 {
        "rotate(90deg) "
    } else {
        ""
    };
    let mut sx = 1.0f32;
    let mut sy = 1.0f32;
    if effects & FFZ_EFFECT_FLIP_X != 0 {
        sx = -sx;
    }
    if effects & FFZ_EFFECT_FLIP_Y != 0 {
        sy = -sy;
    }
    if (sx - 1.0).abs() < f32::EPSILON && (sy - 1.0).abs() < f32::EPSILON {
        (!turn.is_empty()).then(|| turn.trim_end().to_owned())
    } else {
        Some(format!("{turn}scale({sx}, {sy})"))
    }
}

/// FFZ effect filters (`ffzCursed`, `ffzHyper`, greyscale/sepia).
fn emote_effects_filter(effects: u32) -> Option<String> {
    if effects & FFZ_EFFECT_CURSED != 0 {
        Some("grayscale(1) brightness(0.7) contrast(2.5)".to_owned())
    } else if effects & FFZ_EFFECT_HYPER_RED != 0 {
        Some("brightness(0.2) sepia(1) brightness(2.2) contrast(3) saturate(8)".to_owned())
    } else if effects & FFZ_EFFECT_GREYSCALE != 0 {
        Some("grayscale(1)".to_owned())
    } else if effects & FFZ_EFFECT_SEPIA != 0 {
        Some("sepia(1)".to_owned())
    } else {
        None
    }
}

/// The base picture of an emote, with its effects. The wrappers are what keeps a
/// flip, a motion and a filter from replacing one another (see css.rs).
#[component]
#[allow(clippy::needless_pass_by_value, clippy::redundant_clone)]
fn ChatEmoteView(picture: EmotePicture, effects: u32, images: Pictures) -> impl IntoView {
    let EmotePicture { image, code, .. } = picture;
    let wide = effects & FFZ_EFFECT_GROW_X != 0;
    let slide = effects & FFZ_EFFECT_SLIDE != 0;
    let size = Signal::derive_local(move || emote_size(images.size(image), effects));
    // All `Copy`, so that every binding below can take them.
    let px = |length: f32| format!("{length}px");
    let width = move || size.get().map(|size| size.0);
    let height = move || size.get().map(|size| size.1);
    // A picture's own proportions beat an explicit width and height in ZGUI's
    // layout, so a stretched one has to state its ratio.
    let ratio = move || size.get().map(|size| format!("{} / {}", size.0, size.1));
    // FFZ slides a 32px-wide emote once in half a second.
    let slide_time = move || width().map(|width| format!("{}s", 0.5 * width / 32.0));
    let motion = motion_class(effects);
    let source = move || images.path(image);
    let missing = move || !images.has(image);
    view! {
        box(
            class = "fx-outer",
            class:fx-rainbow = move || effects & FFZ_EFFECT_RAINBOW != 0,
            class:fx-party = move || effects & BTTV_EFFECT_PARTY != 0,
            class:hidden = missing,
            style:width = move || width().map(px),
            style:transform = move || emote_effects_transform(effects)
        ) {
            box(class = format!("fx-body {motion}"), style:filter = move || emote_effects_filter(effects)) {
                if move || slide {
                    box(class = "fx-slide", style:width = move || width().map(px)) {
                        box(class = "fx-track", style:animation-duration = slide_time) {
                            image(class = "chat-emote fx-wide", style:width = move || width().map(px), style:aspect-ratio = ratio, src = source)
                            image(class = "chat-emote fx-wide", style:width = move || width().map(px), style:aspect-ratio = ratio, src = source)
                        }
                    }
                } else {
                    image(
                        class = "chat-emote",
                        class:fx-wide = move || wide,
                        style:width = move || width().map(px),
                        style:height = move || height().map(px),
                        style:aspect-ratio = ratio,
                        src = source
                    )
                }
            }
        }
        text(class = "chat-emote-fallback", class:hidden = move || !missing()) {{code}}
    }
}

/// A zero-width picture, centred over the base emote. Effects leave it alone, as
/// in FFZ.
#[component]
#[allow(clippy::needless_pass_by_value, clippy::redundant_clone)]
fn ChatOverlayView(picture: EmotePicture, images: Pictures) -> impl IntoView {
    let image = picture.image;
    view! {
        image(
            class = "chat-emote zw",
            class:hidden = move || !images.has(image),
            style:width = move || emote_size(images.size(image), 0).map(|(width, _)| format!("{width}px")),
            src = move || images.path(image)
        )
    }
}

/// The one motion an emote's effects ask for. FFZ applies them in this order and
/// a later one replaces an earlier one; a sliding emote does not also rotate.
const fn motion_class(effects: u32) -> &'static str {
    const fn has(effects: u32, flag: u32) -> bool {
        effects & flag != 0
    }
    if has(effects, FFZ_EFFECT_BOUNCE) {
        "fx-bounce"
    } else if has(effects, FFZ_EFFECT_JAM) {
        "fx-jam"
    } else if has(effects, FFZ_EFFECT_SHAKE) {
        "fx-shake"
    } else if has(effects, FFZ_EFFECT_ROTATE) && !has(effects, FFZ_EFFECT_SLIDE) {
        "fx-rotate"
    } else if has(effects, FFZ_EFFECT_APPEAR) && has(effects, FFZ_EFFECT_LEAVE) {
        "fx-inout"
    } else if has(effects, FFZ_EFFECT_APPEAR) {
        "fx-appear"
    } else if has(effects, FFZ_EFFECT_LEAVE) {
        "fx-leave"
    } else {
        ""
    }
}

/// The height every chat emote is drawn at (`.chat-emote` in css.rs).
const CHAT_EMOTE_HEIGHT: f32 = 26.0;

/// The widest a stretched emote gets, as FFZ limits it.
const CHAT_EMOTE_MAX_WIDTH: f32 = 128.0;

/// The widest a rotating emote gets, so that turning it stays on its line.
const CHAT_EMOTE_ROTATE_WIDTH: f32 = 30.0;

/// The layout size of an emote at chat height: doubled in width for `ffzW`,
/// shrunk when it rotates. `None` when the picture is not here or could not be
/// measured.
fn emote_size(size: Option<Size>, effects: u32) -> Option<(f32, f32)> {
    let (width, height) = size?;
    let mut size = (
        CHAT_EMOTE_HEIGHT * f32::from(width.get()) / f32::from(height.get()),
        CHAT_EMOTE_HEIGHT,
    );
    if effects & FFZ_EFFECT_GROW_X != 0 {
        size.0 = (size.0 * 2.0).min(CHAT_EMOTE_MAX_WIDTH);
    }
    let turning = FFZ_EFFECT_ROTATE | BTTV_EFFECT_ROTATE_LEFT | BTTV_EFFECT_ROTATE_RIGHT;
    if effects & turning != 0 && size.0 > CHAT_EMOTE_ROTATE_WIDTH {
        let shrink = CHAT_EMOTE_ROTATE_WIDTH / size.0;
        size = (CHAT_EMOTE_ROTATE_WIDTH, size.1 * shrink);
    }
    Some(size)
}

/// The room an emote takes with what is stacked on it: the widest of them, as
/// all share one middle.
fn stack_width(
    base: Option<Size>,
    effects: u32,
    overlays: impl Iterator<Item = Option<Size>>,
) -> Option<f32> {
    let base = emote_size(base, effects)?.0;
    let over = overlays.filter_map(|over| emote_size(over, 0));
    Some(over.fold(base, |widest, (width, _)| widest.max(width)))
}

#[component]
#[allow(clippy::needless_pass_by_value, clippy::redundant_clone)]
fn ChatPieceView(piece: Piece, images: Pictures, names: Option<Names>) -> impl IntoView {
    view! {
        { match piece {
            Piece::Plain(ChatSegment::Link { address }) => {
                let url = link_url(&address);
                view! {
                    box(class = "chat-seg") {
                        text(
                            class = "chat-link",
                            on:click = move |_| crate::notify::open_browser(&url)
                        ) {{address}}
                    }
                }
            }
            Piece::Plain(ChatSegment::GiantEmote(picture)) => {
                let image = picture.image;
                let code = picture.code;
                view! {
                    box(class = "giant-emote", a11y:label = code.clone()) {
                        if move || images.has(image) {
                            image(src = move || images.path(image))
                        } else {
                            text(class = "chat-emote-fallback") {{code.clone()}}
                        }
                    }
                }
            }
            Piece::Plain(ChatSegment::Mention { login, display_name }) if names.is_some() => {
                let label = format!("@{display_name}");
                view! {
                    box(class = "chat-seg") {
                        text(
                            class = "chat-mention opens",
                            on:click = move |_| if let Some(Names { channel, card }) = names {
                                card.open(Whom {
                                    channel,
                                    login: login.clone(),
                                    display_name: display_name.clone(),
                                    look: None,
                                });
                            }
                        ) {{label}}
                    }
                }
            }
            Piece::Plain(segment) => view! {
                box(class = "chat-seg") {
                    text(class = plain_class(&segment)) {{plain_text(&segment)}}
                }
            },
            Piece::Emote { base, effects, overlays, added } => {
                let (enter, leave) = Hover::over(Named {
                    image: Some(base.image),
                    name: base.code.clone(),
                    source: Some(base.source),
                    added,
                });
                let image = base.image;
                let over: Vec<PictureId> = overlays.iter().map(|over| over.image).collect();
                let width = move || {
                    let over = over.iter().map(|over| images.size(*over));
                    stack_width(images.size(image), effects, over)
                        .map(|width| format!("{width}px"))
                };
                view! {
                    box(
                        class = "emote-stack",
                        class:zero-space = move || effects & BTTV_EFFECT_ZERO_SPACE != 0,
                        style:width = width,
                        on:pointer_enter = enter,
                        on:pointer_leave = leave
                    ) {
                        ChatEmoteView(picture = base, effects = effects, images = images)
                        for item in move || overlays.iter().cloned().enumerate().collect::<Vec<_>>(), key = |item: &(usize, EmotePicture)| item.0 {
                            ChatOverlayView(picture = item.1.clone(), images = images)
                        }
                    }
                }
            }
        } }
    }
}

/// The page a link opens. An address typed without a scheme gets `https`, so
/// nothing but a web page can come out of this.
fn link_url(address: &str) -> String {
    let web = ["https://", "http://"].into_iter().any(|scheme| {
        address
            .get(..scheme.len())
            .is_some_and(|start| start.eq_ignore_ascii_case(scheme))
    });
    if web {
        address.to_owned()
    } else {
        format!("https://{address}")
    }
}

const fn plain_class(segment: &ChatSegment) -> &'static str {
    match segment {
        ChatSegment::Mention { .. } => "chat-mention",
        ChatSegment::Cheer { bits, .. } => match *bits {
            10_000.. => "chat-cheer red",
            5000.. => "chat-cheer blue",
            1000.. => "chat-cheer green",
            100.. => "chat-cheer purple",
            _ => "chat-cheer",
        },
        _ => "",
    }
}

/// What a segment reads as; [`compose`] leaves no emotes among the plain ones.
fn plain_text(segment: &ChatSegment) -> String {
    match segment {
        ChatSegment::Text(text) => text.clone(),
        ChatSegment::Mention { display_name, .. } => format!("@{display_name}"),
        ChatSegment::Link { address } => address.clone(),
        ChatSegment::Emote { picture, .. } | ChatSegment::GiantEmote(picture) => {
            picture.code.clone()
        }
        ChatSegment::Modifier { code, .. } => code.clone(),
        ChatSegment::Cheer { bits, .. } => bits.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroU16;

    use super::*;

    #[test]
    fn a_link_only_opens_web_pages() {
        assert_eq!(link_url("twitch.tv/a"), "https://twitch.tv/a");
        assert_eq!(link_url("HTTP://a.tv"), "HTTP://a.tv");
        assert_eq!(link_url("https://a.tv"), "https://a.tv");
        assert_eq!(link_url("file:///a"), "https://file:///a");
    }

    #[test]
    fn a_stack_is_as_wide_as_its_widest_emote() {
        let emote = |width| NonZeroU16::new(width).zip(NonZeroU16::new(32));
        let alone = std::iter::empty;
        let wide_alert = || std::iter::once(emote(96));
        assert_eq!(stack_width(emote(32), 0, alone()), Some(26.0));
        assert_eq!(stack_width(emote(32), 0, wide_alert()), Some(78.0));
        assert_eq!(
            stack_width(emote(32), FFZ_EFFECT_GROW_X, wide_alert()),
            Some(78.0)
        );
        assert_eq!(
            stack_width(emote(64), FFZ_EFFECT_GROW_X, wide_alert()),
            Some(104.0)
        );
    }

    #[test]
    fn ffz_wide_doubles_the_layout_width_up_to_the_cap() {
        let pixels = |width, height| NonZeroU16::new(width).zip(NonZeroU16::new(height));
        let width =
            |width, height, effects| emote_size(pixels(width, height), effects).map(|size| size.0);
        assert_eq!(width(56, 56, 0), Some(26.0));
        assert_eq!(width(56, 56, FFZ_EFFECT_GROW_X), Some(52.0));
        assert_eq!(
            width(600, 56, FFZ_EFFECT_GROW_X),
            Some(CHAT_EMOTE_MAX_WIDTH)
        );
        assert_eq!(emote_size(None, FFZ_EFFECT_GROW_X), None);
        assert_eq!(
            emote_size(pixels(112, 56), FFZ_EFFECT_ROTATE),
            Some((CHAT_EMOTE_ROTATE_WIDTH, 15.0))
        );
        assert_eq!(emote_effects_transform(FFZ_EFFECT_GROW_X), None);
    }

    #[test]
    fn ffz_motions_exclude_each_other_as_ffz_does() {
        assert_eq!(
            motion_class(FFZ_EFFECT_APPEAR | FFZ_EFFECT_LEAVE),
            "fx-inout"
        );
        assert_eq!(motion_class(FFZ_EFFECT_ROTATE | FFZ_EFFECT_SLIDE), "");
        assert_eq!(motion_class(FFZ_EFFECT_SHAKE | FFZ_EFFECT_JAM), "fx-jam");
    }

    #[test]
    fn ffz_effects_combine_into_transform_and_filter() {
        assert_eq!(
            emote_effects_transform(FFZ_EFFECT_FLIP_X),
            Some("scale(-1, 1)".to_owned())
        );
        assert_eq!(
            emote_effects_transform(FFZ_EFFECT_FLIP_X | FFZ_EFFECT_GROW_X),
            Some("scale(-1, 1)".to_owned())
        );
        assert_eq!(emote_effects_transform(0), None);
        assert!(
            emote_effects_filter(FFZ_EFFECT_CURSED)
                .expect("cursed filter")
                .contains("grayscale(1)")
        );
        assert!(emote_effects_filter(FFZ_EFFECT_FLIP_X).is_none());
    }
}
