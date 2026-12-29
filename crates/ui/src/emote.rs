//! Composing a message's emotes. The daemon sends emotes and modifiers in the
//! order typed; how they stack and which effects they carry is decided here.

use siphon_shared::riffle::ChatSegment;
use siphon_shared::riffle::EmotePicture;
use siphon_shared::riffle::EmoteProvider;
use siphon_shared::riffle::EmoteSource;
use siphon_shared::riffle::protocol::FFZ_EFFECT_HIDDEN;

/// One render unit of a message body.
#[derive(Clone)]
pub enum Piece {
    /// Text, a mention or a link.
    Plain(ChatSegment),
    /// An emote with everything that was typed onto it.
    Emote {
        base: EmotePicture,
        /// The modifiers' flags, without `Hidden`.
        effects: u32,
        /// Drawn over the base, bottom first.
        overlays: Vec<EmotePicture>,
        /// All of it by name, in the order typed.
        added: Vec<Added>,
    },
}

/// A zero-width emote or modifier typed onto an emote.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Added {
    pub code: String,
    /// Absent for BTTV's modifiers, which have none, and until it is here.
    pub image: Option<u128>,
    pub source: EmoteSource,
}

impl Added {
    fn emote(picture: &EmotePicture) -> Self {
        Self {
            code: picture.code.clone(),
            image: Some(picture.image),
            source: picture.source,
        }
    }
}

impl Piece {
    const fn emote(base: EmotePicture) -> Self {
        Self::Emote {
            base,
            effects: 0,
            overlays: Vec::new(),
            added: Vec::new(),
        }
    }
}

/// Stacks zero-width emotes and FFZ modifiers onto the emote before them, and
/// BTTV's prefix modifiers onto the emote after them. One with no emote to
/// land on is drawn as it was typed.
pub fn compose(segments: Vec<ChatSegment>) -> Vec<Piece> {
    let mut pieces = Vec::with_capacity(segments.len());
    // Prefix modifiers waiting for their emote: as typed, and their effects.
    let mut waiting = String::new();
    let mut waiting_effects = 0;
    let mut waiting_added = Vec::new();
    for segment in segments {
        match &segment {
            ChatSegment::Modifier {
                code,
                effects,
                before: true,
                ..
            } => {
                waiting.push_str(code);
                waiting_added.push(Added {
                    code: code.clone(),
                    image: None,
                    source: EmoteSource::ThirdParty(EmoteProvider::Bttv),
                });
                waiting_effects |= effects;
                continue;
            }
            ChatSegment::Text(gap) if !waiting.is_empty() && gap.trim().is_empty() => {
                waiting.push_str(gap);
                continue;
            }
            ChatSegment::Emote {
                picture,
                zero_width: false,
            } if !waiting.is_empty() => {
                pieces.push(Piece::Emote {
                    base: picture.clone(),
                    effects: waiting_effects,
                    overlays: Vec::new(),
                    added: std::mem::take(&mut waiting_added),
                });
                waiting.clear();
                waiting_effects = 0;
                continue;
            }
            _ => {
                flush(&mut pieces, &mut waiting, &mut waiting_effects);
                waiting_added.clear();
            }
        }
        match segment {
            ChatSegment::Emote {
                picture,
                zero_width,
            } => {
                if zero_width && let Some(onto) = target(&mut pieces) {
                    onto.added.push(Added::emote(&picture));
                    onto.overlays.push(picture);
                } else {
                    pieces.push(Piece::emote(picture));
                }
            }
            ChatSegment::Modifier {
                code,
                effects,
                picture,
                ..
            } => {
                if let Some(onto) = target(&mut pieces) {
                    onto.added.push(Added {
                        code,
                        image: picture.as_ref().map(|picture| picture.image),
                        source: EmoteSource::ThirdParty(EmoteProvider::Ffz),
                    });
                    *onto.effects |= effects & !FFZ_EFFECT_HIDDEN;
                    if effects & FFZ_EFFECT_HIDDEN == 0 {
                        onto.overlays.extend(picture);
                    }
                } else {
                    pieces.push(
                        picture.map_or_else(|| Piece::Plain(ChatSegment::Text(code)), Piece::emote),
                    );
                }
            }
            // The cheermote, then its amount as coloured text.
            ChatSegment::Cheer { picture, bits } => {
                pieces.push(Piece::emote(picture.clone()));
                pieces.push(Piece::Plain(ChatSegment::Cheer { picture, bits }));
            }
            plain => pieces.push(Piece::Plain(plain)),
        }
    }
    flush(&mut pieces, &mut waiting, &mut waiting_effects);
    pieces
}

/// Draws prefix modifiers that found no emote as the text they are.
fn flush(pieces: &mut Vec<Piece>, waiting: &mut String, effects: &mut u32) {
    if !waiting.is_empty() {
        pieces.push(Piece::Plain(ChatSegment::Text(std::mem::take(waiting))));
        *effects = 0;
    }
}

/// The parts of an emote piece that what follows it can change.
struct Target<'a> {
    effects: &'a mut u32,
    overlays: &'a mut Vec<EmotePicture>,
    added: &'a mut Vec<Added>,
}

/// The trailing emote a stacked picture or modifier lands on, dropping the
/// space typed between the two.
fn target(pieces: &mut Vec<Piece>) -> Option<Target<'_>> {
    if let [
        ..,
        Piece::Emote { .. },
        Piece::Plain(ChatSegment::Text(gap)),
    ] = pieces.as_slice()
        && gap.trim().is_empty()
    {
        pieces.pop();
    }
    match pieces.last_mut()? {
        Piece::Emote {
            effects,
            overlays,
            added,
            ..
        } => Some(Target {
            effects,
            overlays,
            added,
        }),
        Piece::Plain(_) => None,
    }
}

#[cfg(test)]
mod tests {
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

    use super::*;

    fn picture(image: u128) -> EmotePicture {
        EmotePicture {
            image,
            code: format!("e{image}"),
            size: None,
            source: EmoteSource::ThirdParty(EmoteProvider::SevenTv),
        }
    }

    fn emote(image: u128, zero_width: bool) -> ChatSegment {
        ChatSegment::Emote {
            picture: picture(image),
            zero_width,
        }
    }

    fn modifier(effects: u32, image: Option<u128>) -> ChatSegment {
        ChatSegment::Modifier {
            code: "mod".to_owned(),
            effects,
            picture: image.map(picture),
            before: false,
        }
    }

    fn prefix(code: &str, effects: u32) -> ChatSegment {
        ChatSegment::Modifier {
            code: code.to_owned(),
            effects,
            picture: None,
            before: true,
        }
    }

    fn space() -> ChatSegment {
        ChatSegment::Text(" ".to_owned())
    }

    /// `(base, effects, overlays)` of an emote piece, or a text piece.
    type Shape = Result<(u128, u32, Vec<u128>), String>;

    /// Each piece in the form the tests compare.
    fn shape(segments: Vec<ChatSegment>) -> Vec<Shape> {
        compose(segments)
            .into_iter()
            .map(|piece| match piece {
                Piece::Emote {
                    base,
                    effects,
                    overlays,
                    ..
                } => Ok((
                    base.image,
                    effects,
                    overlays.iter().map(|layer| layer.image).collect(),
                )),
                Piece::Plain(ChatSegment::Text(text)) => Err(text),
                Piece::Plain(_) => Err(String::new()),
            })
            .collect()
    }

    #[test]
    fn zero_width_emotes_and_modifiers_land_on_the_emote_before_them() {
        let got = shape(vec![
            emote(1, false),
            space(),
            modifier(FFZ_EFFECT_HIDDEN | 2, None),
            space(),
            emote(2, true),
            space(),
            modifier(FFZ_EFFECT_HIDDEN | 8, Some(3)),
            space(),
            modifier(4, Some(4)),
            space(),
            emote(5, false),
        ]);
        assert_eq!(
            got,
            [
                Ok((1, 2 | 8 | 4, vec![2, 4])),
                Err(" ".to_owned()),
                Ok((5, 0, vec![])),
            ]
        );
    }

    #[test]
    fn prefix_modifiers_stack_onto_the_emote_after_them() {
        let got = shape(vec![
            prefix("w!", 8),
            space(),
            prefix("h!", 2),
            space(),
            emote(1, false),
            space(),
            prefix("v!", 4),
            ChatSegment::Text(" words".to_owned()),
        ]);
        assert_eq!(
            got,
            [
                Ok((1, 8 | 2, vec![])),
                Err(" ".to_owned()),
                Err("v!".to_owned()),
                Err(" words".to_owned()),
            ]
        );
    }

    #[test]
    fn with_nothing_to_land_on_they_draw_as_themselves() {
        let got = shape(vec![
            ChatSegment::Text("hi ".to_owned()),
            emote(1, true),
            ChatSegment::Text(" no ".to_owned()),
            modifier(FFZ_EFFECT_HIDDEN | 2, Some(2)),
            ChatSegment::Text(" no ".to_owned()),
            modifier(FFZ_EFFECT_HIDDEN | 2, None),
        ]);
        assert_eq!(
            got,
            [
                Err("hi ".to_owned()),
                Ok((1, 0, vec![])),
                Err(" no ".to_owned()),
                Ok((2, 0, vec![])),
                Err(" no ".to_owned()),
                Err("mod".to_owned()),
            ]
        );
    }

    #[test]
    fn every_modifier_stacks_with_a_zero_width_emote_in_any_order() {
        const FFZ: [u32; 15] = [
            FFZ_EFFECT_FLIP_X,
            FFZ_EFFECT_FLIP_Y,
            FFZ_EFFECT_GROW_X,
            FFZ_EFFECT_SLIDE,
            FFZ_EFFECT_APPEAR,
            FFZ_EFFECT_LEAVE,
            FFZ_EFFECT_ROTATE,
            FFZ_EFFECT_GREYSCALE,
            FFZ_EFFECT_SEPIA,
            FFZ_EFFECT_RAINBOW,
            FFZ_EFFECT_HYPER_RED,
            FFZ_EFFECT_SHAKE,
            FFZ_EFFECT_CURSED,
            FFZ_EFFECT_JAM,
            FFZ_EFFECT_BOUNCE,
        ];
        let codes = |segments| match compose(segments).as_slice() {
            [
                Piece::Emote {
                    base,
                    effects,
                    overlays,
                    added,
                },
            ] => {
                assert_eq!(base.image, 1);
                assert_eq!(
                    overlays.iter().map(|over| over.image).collect::<Vec<_>>(),
                    [2]
                );
                let codes = added.iter().map(|added| added.code.clone());
                (*effects, codes.collect::<Vec<_>>())
            }
            pieces => panic!("{} pieces", pieces.len()),
        };
        for first in FFZ {
            for second in FFZ {
                let one = || modifier(FFZ_EFFECT_HIDDEN | first, Some(8));
                let two = || modifier(FFZ_EFFECT_HIDDEN | second, None);
                let over = || emote(2, true);
                for (stack, names) in [
                    ([one(), two(), over()], ["mod", "mod", "e2"]),
                    ([one(), over(), two()], ["mod", "e2", "mod"]),
                    ([over(), one(), two()], ["e2", "mod", "mod"]),
                ] {
                    let mut typed = vec![prefix("w!", FFZ_EFFECT_GROW_X), space(), emote(1, false)];
                    for segment in stack {
                        typed.extend([space(), segment]);
                    }
                    let (effects, codes) = codes(typed);
                    assert_eq!(effects, FFZ_EFFECT_GROW_X | first | second);
                    assert_eq!(codes[0], "w!");
                    assert_eq!(codes[1..], names);
                }
            }
        }
    }
}
