//! Composing a message's emotes. The daemon sends emotes and modifiers in the
//! order typed; how they stack and which effects they carry is decided here.

use siphon_shared::riffle::ChatSegment;
use siphon_shared::riffle::EmotePicture;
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
    },
}

impl Piece {
    const fn emote(base: EmotePicture) -> Self {
        Self::Emote {
            base,
            effects: 0,
            overlays: Vec::new(),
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
    for segment in segments {
        match &segment {
            ChatSegment::Modifier {
                code,
                effects,
                before: true,
                ..
            } => {
                waiting.push_str(code);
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
                });
                waiting.clear();
                waiting_effects = 0;
                continue;
            }
            _ => flush(&mut pieces, &mut waiting, &mut waiting_effects),
        }
        match segment {
            ChatSegment::Emote {
                picture,
                zero_width,
            } => {
                if zero_width && let Some((_, overlays)) = target(&mut pieces) {
                    overlays.push(picture);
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
                if let Some((applied, overlays)) = target(&mut pieces) {
                    *applied |= effects & !FFZ_EFFECT_HIDDEN;
                    if effects & FFZ_EFFECT_HIDDEN == 0 {
                        overlays.extend(picture);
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

/// The trailing emote a stacked picture or modifier lands on, dropping the
/// space typed between the two.
fn target(pieces: &mut Vec<Piece>) -> Option<(&mut u32, &mut Vec<EmotePicture>)> {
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
            effects, overlays, ..
        } => Some((effects, overlays)),
        Piece::Plain(_) => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn picture(image: u128) -> EmotePicture {
        EmotePicture {
            image,
            code: format!("e{image}"),
            width: 56,
            height: 56,
            animated: false,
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
}
