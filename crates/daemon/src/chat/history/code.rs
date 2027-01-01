//! How what chat is made of becomes numbers and bytes in the database, and back.
//!
//! The numbers are part of the file format: add to them, never change one.

use std::num::NonZeroU32;

use diesel::QueryResult;
use siphon_shared::riffle::AutomaticReward;
use siphon_shared::riffle::ChatColor;
use siphon_shared::riffle::ChatKind;
use siphon_shared::riffle::Delivery;
use siphon_shared::riffle::EmoteProvider;
use siphon_shared::riffle::FollowersOnly;
use siphon_shared::riffle::GiftRecipient;
use siphon_shared::riffle::MessageEffect;
use siphon_shared::riffle::MessageId;
use siphon_shared::riffle::RewardId;

use super::replay::user;
use crate::chat::image::ImageKey;
use crate::chat::image::TwitchEmoteId;

/// A point in time that no two events share: milliseconds since the unix epoch,
/// and a count within one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Moment(pub i64);

impl Moment {
    const COUNT_BITS: u32 = 10;

    /// The first moment of a millisecond.
    pub const fn at_ms(ms: i64) -> Self {
        Self(ms << Self::COUNT_BITS)
    }

    /// The last moment of a millisecond.
    pub const fn end_of_ms(ms: i64) -> Self {
        Self(Self::at_ms(ms + 1).0 - 1)
    }

    pub const fn ms(self) -> i64 {
        self.0 >> Self::COUNT_BITS
    }

    /// The moment of the next event, `ms` being the clock. It can be behind.
    pub fn next(self, ms: i64) -> Self {
        Self(Self::at_ms(ms).0.max(self.0 + 1))
    }
}

/// `message.flags`.
pub const FIRST: i64 = 1;
/// Made here, so its `uuid` is not one of Twitch's.
pub const LOCAL: i64 = 1 << 1;
/// Names the account that was signed in, or answers it.
pub const MENTION: i64 = 1 << 2;
/// From Twitch's history: it stood among the others by the time it was sent.
pub const PAST: i64 = 1 << 3;
/// Never in the chat itself, only pinned over it.
pub const ASIDE: i64 = 1 << 4;

/// An error for a value that this version does not know.
pub fn unknown(what: &str) -> diesel::result::Error {
    diesel::result::Error::DeserializationError(
        format!("unknown {what} in the chat history").into(),
    )
}

pub fn read_u128(bytes: &[u8]) -> QueryResult<u128> {
    bytes
        .try_into()
        .map(u128::from_be_bytes)
        .map_err(|_| unknown("id"))
}

/// The uuid a message is stored under, and whether it is one of Twitch's. One
/// that is not a UUID is stored as its hash.
pub fn uuid(id: &MessageId) -> ([u8; 16], bool) {
    let (uuid, local) = match id {
        MessageId::Twitch(uuid) => (*uuid, false),
        MessageId::Local(nonce) => (*nonce, true),
        MessageId::Other(text) => (xxhash_rust::xxh3::xxh3_128(text.as_bytes()), true),
    };
    (uuid.to_be_bytes(), local)
}

pub fn read_uuid(bytes: &[u8], local: bool) -> QueryResult<MessageId> {
    let id = read_u128(bytes)?;
    Ok(if local {
        MessageId::Local(id)
    } else {
        MessageId::Twitch(id)
    })
}

/// How a provider writes the id in a picture's URL.
#[derive(Clone, Copy)]
enum Spelling {
    Number,
    /// 26 digits of Crockford's base 32, for 16 bytes.
    Ulid,
    /// 24 hex digits, for 12 bytes.
    ObjectId,
}

/// The URLs that say no more than an id, by `image.source`.
const URLS: [(i64, &str, &str, Spelling); 8] = [
    (10, "https://cdn.7tv.app/emote/", "/2x.webp", Spelling::Ulid),
    (
        11,
        "https://cdn.7tv.app/emote/",
        "/2x_static.webp",
        Spelling::Ulid,
    ),
    (12, "https://cdn.7tv.app/emote/", "/1x.webp", Spelling::Ulid),
    (13, "https://cdn.7tv.app/badge/", "/2x.webp", Spelling::Ulid),
    (
        20,
        "https://cdn.betterttv.net/emote/",
        "/2x.webp",
        Spelling::ObjectId,
    ),
    (
        30,
        "https://cdn.frankerfacez.com/emote/",
        "/2",
        Spelling::Number,
    ),
    (
        31,
        "https://cdn.frankerfacez.com/emote/",
        "/animated/2",
        Spelling::Number,
    ),
    (
        32,
        "https://cdn.frankerfacez.com/emote/",
        "/1",
        Spelling::Number,
    ),
];
const TWITCH_NUMBER: i64 = 0;
const TWITCH_V2: i64 = 1;
const TWITCH_OTHER: i64 = 2;
const TWITCH_BADGE: i64 = 3;
const URL: i64 = 99;

const CROCKFORD: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";

impl Spelling {
    fn read(self, id: &str) -> Option<u128> {
        match self {
            Self::Number => id.parse::<u64>().ok().map(u128::from),
            Self::Ulid => {
                if id.len() != 26 || id.as_bytes()[0] > b'7' {
                    return None;
                }
                let mut value: u128 = 0;
                for byte in id.bytes() {
                    let digit = CROCKFORD.iter().position(|&known| known == byte)?;
                    value = value << 5 | u128::try_from(digit).ok()?;
                }
                Some(value)
            }
            Self::ObjectId if id.len() == 24 => u128::from_str_radix(id, 16).ok(),
            Self::ObjectId => None,
        }
    }

    fn write(self, id: u128) -> String {
        match self {
            Self::Number => id.to_string(),
            Self::Ulid => {
                let digits = (0..26).rev().map(|at| (id >> (at * 5)) & 31);
                digits
                    .filter_map(|digit| CROCKFORD.get(usize::try_from(digit).ok()?))
                    .map(|&digit| char::from(digit))
                    .collect()
            }
            Self::ObjectId => format!("{id:024x}"),
        }
    }
}

/// `image.source`, `image.key` and `image.text`.
pub type StoredImage = (i64, Vec<u8>, Option<String>);

pub fn image(image: &ImageKey) -> StoredImage {
    let known = |source, id: u128| (source, id.to_be_bytes().to_vec(), None);
    let spelled = |source, text: &str| {
        let hash = xxhash_rust::xxh3::xxh3_128(text.as_bytes());
        (source, hash.to_be_bytes().to_vec(), Some(text.to_owned()))
    };
    match image {
        ImageKey::TwitchEmote(TwitchEmoteId::Number(id)) => known(TWITCH_NUMBER, u128::from(*id)),
        ImageKey::TwitchEmote(TwitchEmoteId::V2(id)) => known(TWITCH_V2, *id),
        ImageKey::TwitchEmote(TwitchEmoteId::Other(id)) => spelled(TWITCH_OTHER, id),
        ImageKey::TwitchBadge(id) => known(TWITCH_BADGE, *id),
        ImageKey::Url(url) => URLS
            .iter()
            .find_map(|&(source, before, after, spelling)| {
                let id = url.strip_prefix(before)?.strip_suffix(after)?;
                let value = spelling.read(id)?;
                // Only what comes back as it was spelled.
                (spelling.write(value) == id).then(|| known(source, value))
            })
            .unwrap_or_else(|| spelled(URL, url)),
    }
}

pub fn read_image((source, key, text): &StoredImage) -> QueryResult<ImageKey> {
    let id = read_u128(key)?;
    let text = || text.as_deref().ok_or_else(|| unknown("picture"));
    Ok(match *source {
        TWITCH_NUMBER => {
            let id = id.try_into().map_err(|_| unknown("picture"))?;
            ImageKey::TwitchEmote(TwitchEmoteId::Number(id))
        }
        TWITCH_V2 => ImageKey::TwitchEmote(TwitchEmoteId::V2(id)),
        TWITCH_OTHER => ImageKey::TwitchEmote(TwitchEmoteId::Other(text()?.into())),
        TWITCH_BADGE => ImageKey::TwitchBadge(id),
        URL => text()?.into(),
        source => URLS
            .iter()
            .find(|known| known.0 == source)
            .map(|(_, before, after, spelling)| {
                format!("{before}{}{after}", spelling.write(id))
                    .as_str()
                    .into()
            })
            .ok_or_else(|| unknown("picture"))?,
    })
}

pub const fn provider(provider: EmoteProvider) -> i64 {
    match provider {
        EmoteProvider::SevenTv => 0,
        EmoteProvider::Bttv => 1,
        EmoteProvider::Ffz => 2,
    }
}

pub fn read_provider(code: i64) -> QueryResult<EmoteProvider> {
    EmoteProvider::ALL
        .into_iter()
        .find(|known| provider(*known) == code)
        .ok_or_else(|| unknown("provider"))
}

/// Chat has only Twitch's own colors.
pub const fn color(color: ChatColor) -> Option<i64> {
    match color {
        ChatColor::Twitch(rgb) => Some(rgb as i64),
        ChatColor::Generated { .. } => None,
    }
}

pub fn read_color(rgb: i64) -> QueryResult<ChatColor> {
    u32::try_from(rgb)
        .map(ChatColor::Twitch)
        .map_err(|_| unknown("color"))
}

const DELIVERIES: [Delivery; 4] = [
    Delivery::Sent,
    Delivery::Held,
    Delivery::Refused,
    Delivery::Unconfirmed,
];

pub const fn delivery(delivery: Delivery) -> i64 {
    match delivery {
        Delivery::Sent => 0,
        Delivery::Held => 1,
        Delivery::Refused => 2,
        Delivery::Unconfirmed => 3,
    }
}

pub fn read_delivery(code: i64) -> QueryResult<Delivery> {
    DELIVERIES
        .into_iter()
        .find(|known| delivery(*known) == code)
        .ok_or_else(|| unknown("delivery"))
}

pub fn followers(mode: FollowersOnly) -> Option<i64> {
    match mode {
        FollowersOnly::Off => None,
        FollowersOnly::Any => Some(0),
        FollowersOnly::Minutes(minutes) => Some(minutes.get().into()),
    }
}

pub fn read_followers(minutes: Option<i64>) -> QueryResult<FollowersOnly> {
    let Some(minutes) = minutes else {
        return Ok(FollowersOnly::Off);
    };
    let minutes = u32::try_from(minutes).map_err(|_| unknown("room mode"))?;
    Ok(NonZeroU32::new(minutes).map_or(FollowersOnly::Any, FollowersOnly::Minutes))
}

const REWARDS: [AutomaticReward; 7] = [
    AutomaticReward::HighlightMessage,
    AutomaticReward::SubModeMessage,
    AutomaticReward::RandomEmote,
    AutomaticReward::ChooseEmote,
    AutomaticReward::ModifyEmote,
    AutomaticReward::GiantEmote,
    AutomaticReward::MessageEffect,
];

/// `reward.uuid` and `reward.automatic`.
pub const fn reward(reward: RewardId) -> (Option<[u8; 16]>, Option<i64>) {
    let automatic = match reward {
        RewardId::Custom(id) => return (Some(id.to_be_bytes()), None),
        RewardId::Automatic(automatic) => automatic,
    };
    let code = match automatic {
        AutomaticReward::HighlightMessage => 0,
        AutomaticReward::SubModeMessage => 1,
        AutomaticReward::RandomEmote => 2,
        AutomaticReward::ChooseEmote => 3,
        AutomaticReward::ModifyEmote => 4,
        AutomaticReward::GiantEmote => 5,
        AutomaticReward::MessageEffect => 6,
    };
    (None, Some(code))
}

pub fn read_reward(uuid: Option<&[u8]>, automatic: Option<i64>) -> QueryResult<RewardId> {
    if let Some(uuid) = uuid {
        return read_u128(uuid).map(RewardId::Custom);
    }
    REWARDS
        .into_iter()
        .map(RewardId::Automatic)
        .find(|known| reward(*known).1 == automatic)
        .ok_or_else(|| unknown("reward"))
}

const EFFECTS: [MessageEffect; 3] = [
    MessageEffect::EmoteParty,
    MessageEffect::RainbowEclipse,
    MessageEffect::CosmicAbyss,
];

const fn effect(effect: MessageEffect) -> i64 {
    match effect {
        MessageEffect::EmoteParty => 0,
        MessageEffect::RainbowEclipse => 1,
        MessageEffect::CosmicAbyss => 2,
    }
}

/// `message.kind` and `message.detail`. The words of a notice and the reward are
/// in tables of their own.
pub const fn kind(kind: &ChatKind) -> (i64, Option<i64>) {
    match kind {
        ChatKind::Normal => (0, None),
        ChatKind::Action => (1, None),
        ChatKind::Announcement { color } => (2, self::color(*color)),
        ChatKind::Notice(_) => (3, None),
        ChatKind::Gift { .. } => (4, None),
        ChatKind::Redeemed { .. } => (5, None),
        ChatKind::GiantEmote => (6, None),
        ChatKind::Effect { effect, .. } => (7, Some(self::effect(*effect))),
        ChatKind::EmoteChange { provider, added } => {
            (8, Some(self::provider(*provider) << 1 | *added as i64))
        }
    }
}

/// What Twitch said, and the id and the name of who got a gift.
pub type StoredNotice = (String, Option<i64>, Option<String>);

/// The kind a message was stored as. `notice` and `reward` read the tables that
/// only some have a row in.
pub fn read_kind(
    kind: i64,
    detail: Option<i64>,
    notice: impl FnOnce() -> QueryResult<StoredNotice>,
    reward: impl FnOnce() -> QueryResult<RewardId>,
) -> QueryResult<ChatKind> {
    let detail = || detail.ok_or_else(|| unknown("kind of message"));
    Ok(match kind {
        0 => ChatKind::Normal,
        1 => ChatKind::Action,
        2 => ChatKind::Announcement {
            color: read_color(detail()?)?,
        },
        3 => ChatKind::Notice(notice()?.0),
        4 => {
            let (text, id, name) = notice()?;
            let recipient = name.map(|display_name| GiftRecipient {
                id: user(id),
                display_name,
            });
            ChatKind::Gift { text, recipient }
        }
        5 => ChatKind::Redeemed {
            reward: reward()?,
            title: None,
            cost: None,
        },
        6 => ChatKind::GiantEmote,
        7 => {
            let code = detail()?;
            let known = EFFECTS.into_iter().find(|known| effect(*known) == code);
            ChatKind::Effect {
                effect: known.ok_or_else(|| unknown("message effect"))?,
                falling: Vec::new(),
            }
        }
        8 => {
            let code = detail()?;
            ChatKind::EmoteChange {
                provider: read_provider(code >> 1)?,
                added: code & 1 == 1,
            }
        }
        _ => return Err(unknown("kind of message")),
    })
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroU64;

    use super::*;

    #[test]
    fn moments_only_go_forward() {
        let first = Moment(0).next(5);
        assert_eq!((first.ms(), first), (5, Moment::at_ms(5)));
        let second = first.next(5);
        assert!(second > first && second <= Moment::end_of_ms(5));
        assert!(second.next(3) > second);
    }

    #[test]
    fn a_picture_is_stored_by_its_id_and_comes_back_as_it_was() {
        for (url, source) in [
            (
                "https://cdn.7tv.app/emote/01F6MZGCNG000255K4X1K7NTHR/2x.webp",
                10,
            ),
            (
                "https://cdn.7tv.app/badge/01F6MZGCNG000255K4X1K7NTHR/2x.webp",
                13,
            ),
            (
                "https://cdn.betterttv.net/emote/61f013ba06fd6a9f5be219f3/2x.webp",
                20,
            ),
            ("https://cdn.frankerfacez.com/emote/720508/2", 30),
            ("https://cdn.frankerfacez.com/emote/9/animated/2", 31),
        ] {
            let key = ImageKey::from(url);
            let stored = image(&key);
            assert_eq!(
                (stored.0, stored.1.len(), &stored.2),
                (source, 16, &None),
                "{url}"
            );
            assert_eq!(read_image(&stored).expect("known"), key);
        }
        for key in [
            ImageKey::from("https://cdn.7tv.app/emote/01f6mzgcng000255k4x1k7nthr/2x.webp"),
            ImageKey::from("https://cdn.7tv.app/emote/E1/2x.webp"),
            ImageKey::from("https://cdn.betterttv.net/emote/61F013BA06FD6A9F5BE219F3/2x.webp"),
            ImageKey::from("https://cdn.frankerfacez.com/emote/09/2"),
            ImageKey::from("https://example.com/a.png"),
            ImageKey::TwitchEmote("25".into()),
            ImageKey::TwitchEmote("emotesv2_00fd6a9f5be219f3a1b2c3d4e5f60718".into()),
            ImageKey::TwitchEmote("25_HF".into()),
            ImageKey::TwitchBadge(7),
        ] {
            let stored = image(&key);
            assert_eq!(stored.1.len(), 16);
            assert_eq!(read_image(&stored).expect("known"), key);
        }
    }

    #[test]
    fn every_kind_of_message_reads_back() {
        let id = RewardId::Automatic(AutomaticReward::ModifyEmote);
        let mut kinds = vec![
            ChatKind::Normal,
            ChatKind::Action,
            ChatKind::Announcement {
                color: ChatColor::Twitch(0x00_d6d6),
            },
            ChatKind::Notice("words".to_owned()),
            ChatKind::Gift {
                text: "words".to_owned(),
                recipient: Some(GiftRecipient {
                    id: NonZeroU64::new(5),
                    display_name: "bo".to_owned(),
                }),
            },
            ChatKind::Redeemed {
                reward: id,
                title: None,
                cost: None,
            },
            ChatKind::GiantEmote,
        ];
        kinds.extend(EFFECTS.map(|effect| ChatKind::Effect {
            effect,
            falling: Vec::new(),
        }));
        for provider in EmoteProvider::ALL {
            kinds.extend([true, false].map(|added| ChatKind::EmoteChange { provider, added }));
        }
        for known in kinds {
            let (code, detail) = kind(&known);
            let notice = || Ok(("words".to_owned(), Some(5), Some("bo".to_owned())));
            assert_eq!(
                read_kind(code, detail, notice, || Ok(id)).expect("known"),
                known
            );
        }
    }

    #[test]
    fn every_reward_mode_and_delivery_reads_back() {
        for known in REWARDS
            .map(RewardId::Automatic)
            .into_iter()
            .chain([RewardId::Custom(5)])
        {
            let (uuid, automatic) = reward(known);
            let uuid = uuid.as_ref().map(<[u8; 16]>::as_slice);
            assert_eq!(read_reward(uuid, automatic).expect("known"), known);
        }
        for known in DELIVERIES {
            assert_eq!(read_delivery(delivery(known)).expect("known"), known);
        }
        let ten = NonZeroU32::new(10).expect("ten");
        for known in [
            FollowersOnly::Off,
            FollowersOnly::Any,
            FollowersOnly::Minutes(ten),
        ] {
            assert_eq!(read_followers(followers(known)).expect("known"), known);
        }
    }
}
