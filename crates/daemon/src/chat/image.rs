//! What names a chat picture: Twitch's own id where it has one, so that
//! looking one up for a message on screen needs no string.

use std::fmt;
use std::sync::Arc;

use siphon_shared::riffle::PictureId;
use siphon_shared::riffle::parse_uuid;

const EMOTE_V2: &str = "emotesv2_";
const BADGES: &str = "https://static-cdn.jtvnw.net/badges/v1/";
const BADGE_SIZE: &str = "/2";

/// The id of a Twitch emote.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum TwitchEmoteId {
    Number(u64),
    /// `emotesv2_` and 32 hex digits.
    V2(u128),
    /// Any other spelling, such as a modified emote's `25_HF`.
    Other(Arc<str>),
}

impl From<&str> for TwitchEmoteId {
    fn from(id: &str) -> Self {
        let digits = |text: &str| text.bytes().all(|byte| byte.is_ascii_digit());
        if digits(id)
            && !id.starts_with('0')
            && let Ok(number) = id.parse()
        {
            return Self::Number(number);
        }
        id.strip_prefix(EMOTE_V2)
            .and_then(hex)
            .map_or_else(|| Self::Other(id.into()), Self::V2)
    }
}

impl fmt::Display for TwitchEmoteId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Number(number) => write!(f, "{number}"),
            Self::V2(id) => write!(f, "{EMOTE_V2}{id:032x}"),
            Self::Other(id) => f.write_str(id),
        }
    }
}

/// One chat picture. As text it is the URL to download it from.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum ImageKey {
    TwitchEmote(TwitchEmoteId),
    /// Badges have no numeric id, but each picture's URL has a UUID.
    TwitchBadge(u128),
    /// A picture that is only known by its URL: third-party emotes, cheers
    /// and the pictures channels and chatters upload.
    Url(Arc<str>),
}

impl ImageKey {
    /// The badge that `url` shows, or the URL itself when it is not spelled as
    /// expected.
    pub fn badge(url: &str) -> Self {
        url.strip_prefix(BADGES)
            .and_then(|rest| rest.strip_suffix(BADGE_SIZE))
            .and_then(parse_uuid)
            .map_or_else(|| Self::from(url), Self::TwitchBadge)
    }

    /// What names the picture everywhere else: a hash of its URL. Windows on
    /// other machines and the files on disk know it by this.
    pub fn id(&self) -> PictureId {
        let hash = |url: &str| xxhash_rust::xxh3::xxh3_128(url.as_bytes());
        match self {
            Self::Url(url) => hash(url),
            Self::TwitchEmote(_) | Self::TwitchBadge(_) => hash(&self.to_string()),
        }
    }

    /// The largest picture of a Twitch emote.
    pub fn giant(id: &TwitchEmoteId) -> Self {
        format!("https://static-cdn.jtvnw.net/emoticons/v2/{id}/default/light/3.0").into()
    }
}

impl From<&str> for ImageKey {
    fn from(url: &str) -> Self {
        Self::Url(url.into())
    }
}

impl From<String> for ImageKey {
    fn from(url: String) -> Self {
        Self::Url(url.into())
    }
}

impl fmt::Display for ImageKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            // `default` is the animation when the emote has one and the still
            // otherwise.
            Self::TwitchEmote(id) => write!(
                f,
                "https://static-cdn.jtvnw.net/emoticons/v2/{id}/default/light/2.0"
            ),
            Self::TwitchBadge(id) => write!(
                f,
                "{BADGES}{:08x}-{:04x}-{:04x}-{:04x}-{:012x}{BADGE_SIZE}",
                id >> 96,
                id >> 80 & 0xffff,
                id >> 64 & 0xffff,
                id >> 48 & 0xffff,
                id & 0xffff_ffff_ffff
            ),
            Self::Url(url) => f.write_str(url),
        }
    }
}

/// Reads 32 lower-case hex digits.
fn hex(text: &str) -> Option<u128> {
    let digit = |byte: u8| matches!(byte, b'0'..=b'9' | b'a'..=b'f');
    (text.len() == 32 && text.bytes().all(digit))
        .then(|| u128::from_str_radix(text, 16).ok())
        .flatten()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_emote_id_reads_back_as_it_was_spelled() {
        let v2 = "emotesv2_00fd6a9f5be219f3a1b2c3d4e5f60718";
        assert_eq!(TwitchEmoteId::from("25"), TwitchEmoteId::Number(25));
        assert!(matches!(TwitchEmoteId::from(v2), TwitchEmoteId::V2(_)));
        for id in [
            "25",
            v2,
            "25_HF",
            "025",
            "",
            "+5",
            "emotesv2_00FD6A9F5BE219F3A1B2C3D4E5F60718",
            "99999999999999999999999",
        ] {
            assert_eq!(TwitchEmoteId::from(id).to_string(), id);
        }
    }

    #[test]
    fn a_badge_is_named_by_the_uuid_in_its_url() {
        let url = "https://static-cdn.jtvnw.net/badges/v1/5527c58c-fb7d-422d-b71b-f309dcb85cc1/2";
        assert_eq!(
            ImageKey::badge(url),
            ImageKey::TwitchBadge(0x5527_c58c_fb7d_422d_b71b_f309_dcb8_5cc1)
        );
        assert_eq!(ImageKey::badge(url).to_string(), url);
        for other in ["https://example.com/a.png", &url.replace("/2", "/3")] {
            assert_eq!(ImageKey::badge(other), ImageKey::from(other));
        }
        // However it is spelled here, one URL is one picture.
        assert_eq!(ImageKey::badge(url).id(), ImageKey::from(url).id());
    }
}
