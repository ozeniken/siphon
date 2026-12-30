//! One chat message, and reading one out of what Hermes and GQL send.

use std::num::NonZeroU64;

use siphon_shared::riffle::ChatBadge;
use siphon_shared::riffle::ChatKind;
use siphon_shared::riffle::ChatSegment;
use siphon_shared::riffle::ChatUserView;
use siphon_shared::riffle::Delivery;
use siphon_shared::riffle::EmoteSource;
use siphon_shared::riffle::MessageEffect;
use siphon_shared::riffle::MessageId;
use siphon_shared::riffle::ReplyRef;
use sonic_rs::JsonContainerTrait as _;
use sonic_rs::JsonValueTrait as _;

use super::emote;
use super::image::ImageKey;
use super::image::TwitchEmoteId;
use super::irc;
use super::twitch_art;
use super::value::iso_ms;

/// The daemon-internal form of one message.
#[derive(Debug, Clone)]
pub struct ChatMsg {
    pub id: MessageId,
    pub sender: ChatUserView,
    pub sent_at_ms: i64,
    pub kind: ChatKind,
    pub text: String,
    /// Twitch emote ranges as `(byte_start, byte_end, emote_id)`.
    pub twitch: Vec<(usize, usize, TwitchEmoteId)>,
    pub reply: Option<ReplyRef>,
    pub bits: Option<u32>,
    pub first_msg: bool,
    pub deleted: bool,
    pub delivery: Delivery,
    /// The other channel it was sent in, when it came through a shared chat.
    pub source: Option<u64>,
}

impl ChatMsg {
    /// The badge and cheermote pictures this message draws.
    pub(super) fn art<'a>(
        &'a self,
        room: &'a emote::RoomEmotes,
        global: &'a emote::GlobalEmotes,
        party: &'a [ImageKey],
    ) -> impl Iterator<Item = &'a ImageKey> {
        let badges = self.sender.badges.iter().filter_map(|badge| {
            twitch_art::badge(&room.twitch, &global.twitch, &badge.set, &badge.version)
                .map(|badge| &badge.image)
        });
        let cheers = self
            .bits
            .is_some()
            .then(|| self.text.split_whitespace())
            .into_iter()
            .flatten()
            .filter_map(|token| {
                twitch_art::cheer(&room.twitch, &global.twitch, token).map(|(image, _)| image)
            });
        let falling = match &self.kind {
            ChatKind::Effect {
                effect: MessageEffect::EmoteParty,
                ..
            } => party,
            _ => &[],
        };
        badges.chain(cheers).chain(falling)
    }

    /// The big picture of the emote the chatter paid to enlarge, and its code.
    pub(super) fn giant(&self) -> Option<(ImageKey, &str)> {
        let (start, end, id) = self
            .twitch
            .last()
            .filter(|_| self.kind == ChatKind::GiantEmote)?;
        Some((ImageKey::giant(id), self.text.get(*start..*end)?))
    }

    /// A message with nothing but what every kind of row has.
    pub(super) const fn plain(
        id: MessageId,
        sender: ChatUserView,
        sent_at_ms: i64,
        kind: ChatKind,
        text: String,
    ) -> Self {
        Self {
            id,
            sender,
            sent_at_ms,
            kind,
            text,
            twitch: Vec::new(),
            reply: None,
            bits: None,
            first_msg: false,
            deleted: false,
            delivery: Delivery::Sent,
            source: None,
        }
    }
}

/// Makes the last emote called `code` a large one, with the big picture.
pub(super) fn enlarge(segments: &mut [ChatSegment], code: &str, big: &ImageKey) {
    for segment in segments.iter_mut().rev() {
        if let ChatSegment::Emote { picture, .. } = segment
            && picture.code == code
        {
            *segment = ChatSegment::GiantEmote(emote::picture(big, code, EmoteSource::Twitch));
            return;
        }
    }
}

/// Parses one sender object: `camelCase` from GQL, `snake_case` from Hermes.
/// Their badges differ, so the caller decodes those.
pub(super) fn pinned_user(value: &sonic_rs::Value, badges: Vec<ChatBadge>) -> ChatUserView {
    let login = value["login"].as_str().unwrap_or_default().to_owned();
    ChatUserView {
        seven_tv: None,
        id: value["id"]
            .as_str()
            .and_then(|text| text.parse().ok())
            .or_else(|| value["id"].as_u64().and_then(NonZeroU64::new)),
        display_name: value["displayName"]
            .as_str()
            .or_else(|| value["display_name"].as_str())
            .unwrap_or(&login)
            .to_owned(),
        login,
        color: value["chatColor"]
            .as_str()
            .or_else(|| value["chat_color"].as_str())
            .and_then(irc::parse_color),
        badges,
        blocked: false,
    }
}

/// Hermes badges: `[{id: "moderator", version: "1"}]`.
pub(super) fn hermes_badges(value: &sonic_rs::Value) -> Vec<ChatBadge> {
    value.as_array().map_or_else(Vec::new, |list| {
        list.iter()
            .filter_map(|badge| {
                badge["id"].as_str().map(|set| ChatBadge {
                    image: None,
                    title: None,
                    set: set.to_owned(),
                    version: badge["version"].as_str().unwrap_or_default().to_owned(),
                })
            })
            .collect()
    })
}

/// GQL snapshot badges: `[{id: <base64 "set;version">, version}]`.
fn snapshot_badges(value: &sonic_rs::Value) -> Vec<ChatBadge> {
    value.as_array().map_or_else(Vec::new, |list| {
        list.iter()
            .filter_map(|badge| {
                let raw = badge["id"].as_str()?;
                let decoded = crate::utils::base64_decode(raw)
                    .and_then(|bytes| String::from_utf8(bytes).ok());
                Some(
                    match decoded.and_then(|text| {
                        // The decoded form is `set;version;` — a trailing
                        // separator the split simply runs past.
                        let mut parts = text.split(';');
                        let set = parts.next()?;
                        let version = parts.next().unwrap_or_default();
                        Some((set.to_owned(), version.to_owned()))
                    }) {
                        Some((set, version)) => ChatBadge {
                            set,
                            version,
                            title: None,
                            image: None,
                        },
                        None => ChatBadge {
                            image: None,
                            title: None,
                            set: raw.to_owned(),
                            version: badge["version"].as_str().unwrap_or_default().to_owned(),
                        },
                    },
                )
            })
            .collect()
    })
}

/// Twitch emote ranges from a message content's fragments, by sequential
/// search (fragments arrive in text order; emote fragments carry the id
/// under one of a few spellings across surfaces).
pub(super) fn fragment_twitch_ranges(
    content: &sonic_rs::Value,
) -> Vec<(usize, usize, TwitchEmoteId)> {
    let mut ranges = Vec::new();
    let Some(text) = content["text"].as_str() else {
        return ranges;
    };
    let Some(fragments) = content["fragments"].as_array() else {
        return ranges;
    };
    let mut cursor = 0usize;
    for fragment in fragments {
        let Some(fragment_text) = fragment["text"].as_str() else {
            continue;
        };
        let emote_id = fragment["emote"]["id"]
            .as_str()
            .or_else(|| fragment["emoteId"].as_str())
            .or_else(|| fragment["emoteID"].as_str())
            .or_else(|| fragment["emote_id"].as_str())
            // The join query's shape.
            .or_else(|| fragment["content"]["emoteID"].as_str());
        let Some(emote_id) = emote_id else {
            if let Some(pos) = text[cursor..].find(fragment_text) {
                cursor += pos + fragment_text.len();
            }
            continue;
        };
        if let Some(pos) = text[cursor..].find(fragment_text) {
            let start = cursor + pos;
            ranges.push((start, start + fragment_text.len(), emote_id.into()));
            cursor = start + fragment_text.len();
        }
    }
    ranges
}

/// Reads one message of a GQL answer.
pub(super) fn message_from_gql(message: &sonic_rs::Value) -> Option<ChatMsg> {
    let content = &message["content"];
    let sender = &message["sender"];
    Some(ChatMsg {
        twitch: fragment_twitch_ranges(content),
        ..ChatMsg::plain(
            MessageId::from_twitch(message["id"].as_str()?),
            pinned_user(sender, snapshot_badges(&sender["displayBadges"])),
            iso_ms(&message["sentAt"]).unwrap_or(0),
            ChatKind::Normal,
            content["text"].as_str()?.to_owned(),
        )
    })
}

#[cfg(test)]
mod tests {

    use super::*;

    #[test]
    fn the_last_emote_of_that_name_is_the_large_one() {
        let small = ImageKey::from("small");
        let big = ImageKey::from("big");
        let emote = |code: &str| ChatSegment::Emote {
            picture: emote::picture(&small, code, EmoteSource::Twitch),
            zero_width: false,
        };
        let mut segments = [emote("Kappa"), emote("Kappa"), emote("Other")];
        enlarge(&mut segments, "Kappa", &big);
        assert_eq!(
            segments,
            [
                emote("Kappa"),
                ChatSegment::GiantEmote(emote::picture(&big, "Kappa", EmoteSource::Twitch)),
                emote("Other"),
            ]
        );
    }

    #[test]
    fn snapshot_badges_decode_their_base64_set() {
        let value: sonic_rs::Value =
            sonic_rs::from_str(r#"[{"id":"cGFydG5lcjsxOw==","version":"1"}]"#).expect("fixture");
        let badges = snapshot_badges(&value);
        assert_eq!(
            badges,
            [ChatBadge {
                image: None,
                title: None,
                set: "partner".to_owned(),
                version: "1".to_owned()
            }]
        );
    }

    #[test]
    fn fragment_ranges_find_emote_fragments_in_order() {
        let content: sonic_rs::Value = sonic_rs::from_str(
            r#"{"text":"a Kappa b PogU c","fragments":[{"text":"a "},{"text":"Kappa","emote":{"id":"25"}},{"text":" b "},{"text":"PogU","content":{"__typename":"Emote","emoteID":"303"}}]}"#,
        )
        .expect("fixture");
        assert_eq!(
            fragment_twitch_ranges(&content),
            [(2, 7, "25".into()), (10, 14, "303".into())]
        );
    }
}
