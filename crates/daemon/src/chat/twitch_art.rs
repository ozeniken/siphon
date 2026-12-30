//! Twitch's own chat pictures: badges and cheermotes, global and per channel,
//! from the web client's GQL.

use std::collections::BTreeMap;
use std::collections::HashMap;
use std::rc::Rc;

use siphon_shared::riffle::ChatSegment;
use sonic_rs::JsonContainerTrait as _;
use sonic_rs::JsonValueTrait as _;
use sonic_rs::Value;

use crate::chat::emote::CachedImage;
use crate::chat::image::ImageKey;
use crate::http::Client;
use crate::query;
use crate::query::Operation;

/// Both in one request, where Twitch's page makes two.
const GLOBAL: Operation = Operation::written(
    "SiphonChatArt",
    "query SiphonChatArt { badges { setID version title imageURL(size: DOUBLE) } cheerConfig { groups { templateURL nodes { prefix tiers { bits } } } } }",
);

/// One cheer prefix's pictures, by the amount each is shown from.
type Cheer = BTreeMap<u32, ImageKey>;

/// One version of a badge.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Badge {
    pub image: ImageKey,
    /// What Twitch calls it, such as `6-Month Subscriber`.
    pub title: Option<String>,
}

/// The pictures one scope (global, or one channel) defines.
#[derive(Debug, Default, Clone)]
pub struct TwitchArt {
    /// By set, then version.
    pub(super) badges: HashMap<String, HashMap<String, Badge>>,
    /// Lower-case prefix to its cheermote.
    pub(super) cheers: HashMap<String, Cheer>,
    /// The channel's own points icon, when it has set one.
    pub points_icon: Option<ImageKey>,
}

/// Looks a badge up, the channel's own over the global one.
#[must_use]
pub fn badge<'a>(
    room: &'a TwitchArt,
    global: &'a TwitchArt,
    set: &str,
    version: &str,
) -> Option<&'a Badge> {
    let of = |art: &'a TwitchArt| art.badges.get(set)?.get(version);
    of(room).or_else(|| of(global))
}

/// The picture and amount of a cheer token such as `cheer100`.
#[must_use]
pub fn cheer<'a>(
    room: &'a TwitchArt,
    global: &'a TwitchArt,
    token: &str,
) -> Option<(&'a ImageKey, u32)> {
    let prefix = token.trim_end_matches(|c: char| c.is_ascii_digit());
    let amount = &token[prefix.len()..];
    let bits: u32 = amount.parse().ok().filter(|bits| *bits > 0)?;
    let prefix = prefix.to_ascii_lowercase();
    let cheer = room
        .cheers
        .get(&prefix)
        .or_else(|| global.cheers.get(&prefix))?;
    let (_, image) = cheer.range(..=bits).next_back()?;
    Some((image, bits))
}

/// The picture of one cheermote tier, from its group's template.
#[must_use]
pub fn cheer_picture(template: &str, prefix: &str, tier: u32) -> ImageKey {
    template
        .replace("PREFIX", &prefix.to_ascii_lowercase())
        .replace("BACKGROUND", "dark")
        .replace("ANIMATION", "animated")
        .replace("TIER", &tier.to_string())
        .replace("SCALE", "2")
        .replace("EXTENSION", "gif")
        .into()
}

/// Turns the cheer tokens of a message that carried bits into cheer segments.
/// A token whose picture has not landed stays text.
pub fn apply_cheers(
    segments: Vec<ChatSegment>,
    room: &TwitchArt,
    global: &TwitchArt,
    images: &HashMap<ImageKey, CachedImage>,
) -> Vec<ChatSegment> {
    let mut out = Vec::with_capacity(segments.len());
    for segment in segments {
        let ChatSegment::Text(text) = segment else {
            out.push(segment);
            continue;
        };
        let mut plain = 0;
        for token in text.split_whitespace() {
            let Some((key, bits)) = cheer(room, global, token) else {
                continue;
            };
            let Some(image) = images.get(key) else {
                continue;
            };
            // `split_whitespace` yields subslices of `text`.
            let start = token.as_ptr() as usize - text.as_ptr() as usize;
            if start > plain {
                out.push(ChatSegment::Text(text[plain..start].to_owned()));
            }
            out.push(ChatSegment::Cheer {
                picture: image.picture(token, siphon_shared::riffle::EmoteSource::Twitch),
                bits,
            });
            plain = start + token.len();
        }
        if plain == 0 {
            out.push(ChatSegment::Text(text));
        } else if plain < text.len() {
            out.push(ChatSegment::Text(text[plain..].to_owned()));
        }
    }
    out
}

/// Reads either query's `data`.
#[must_use]
pub fn parse(data: &Value) -> TwitchArt {
    let mut art = TwitchArt::default();
    let user = &data["user"];
    art.points_icon = user["channel"]["communityPointsSettings"]["image"]["url"]
        .as_str()
        .map(ImageKey::from);
    let badges = data["badges"]
        .as_array()
        .or_else(|| user["broadcastBadges"].as_array());
    for badge in badges.into_iter().flat_map(|list| list.iter()) {
        if let (Some(set), Some(version), Some(url)) = (
            badge["setID"].as_str(),
            badge["version"].as_str(),
            badge["imageURL"].as_str(),
        ) {
            art.badges.entry(set.to_owned()).or_default().insert(
                version.to_owned(),
                Badge {
                    image: ImageKey::badge(url),
                    title: badge["title"]
                        .as_str()
                        .filter(|title| !title.is_empty())
                        .map(str::to_owned),
                },
            );
        }
    }
    let groups = data["cheerConfig"]["groups"]
        .as_array()
        .or_else(|| user["cheer"]["cheerGroups"].as_array());
    for group in groups.into_iter().flat_map(|list| list.iter()) {
        let (Some(template), Some(nodes)) =
            (group["templateURL"].as_str(), group["nodes"].as_array())
        else {
            continue;
        };
        for node in nodes {
            let Some(prefix) = node["prefix"].as_str() else {
                continue;
            };
            let prefix = prefix.to_ascii_lowercase();
            let tiers = node["tiers"]
                .as_array()
                .into_iter()
                .flat_map(|list| list.iter())
                .filter_map(|tier| u32::try_from(tier["bits"].as_u64()?).ok())
                .map(|tier| (tier, cheer_picture(template, &prefix, tier)))
                .collect();
            art.cheers.insert(prefix, tiers);
        }
    }
    art
}

/// Loads the global pictures through the provider disk cache.
pub async fn load_global(client: &Rc<Client>) -> Option<TwitchArt> {
    let fetch = async {
        let query = GLOBAL.body(&sonic_rs::json!({}));
        let value = query::ask(client, None, &query).await.ok()?;
        let data = value["data"].clone();
        (!data.is_null()).then_some(data)
    };
    Box::pin(crate::chat::emote::load_hourly("twitch-art-global", fetch))
        .await
        .map(|data| parse(&data))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn art() -> TwitchArt {
        let data: Value = sonic_rs::from_str(
            r#"{"badges":[{"setID":"vip","version":"1","title":"VIP","imageURL":"u/vip"}],
                "cheerConfig":{"groups":[{"templateURL":"c/PREFIX/TIER.EXTENSION",
                "nodes":[{"prefix":"Cheer","tiers":[{"bits":1},{"bits":100}]}]}]}}"#,
        )
        .expect("the fixture is JSON");
        parse(&data)
    }

    #[test]
    fn a_cheer_takes_the_highest_tier_it_reaches() {
        let none = TwitchArt::default();
        assert_eq!(
            cheer(&none, &art(), "Cheer150"),
            Some((&"c/cheer/100.gif".into(), 150))
        );
        assert_eq!(cheer(&none, &art(), "cheer"), None);
        assert_eq!(cheer(&none, &art(), "100"), None);
        assert_eq!(cheer(&none, &art(), "kappa5"), None);
        for token in ["\u{2764}", "\u{2764}5", "caf\u{e9}100"] {
            assert_eq!(cheer(&none, &art(), token), None, "{token}");
        }
        assert_eq!(
            badge(&none, &art(), "vip", "1"),
            Some(&Badge {
                image: "u/vip".into(),
                title: Some("VIP".to_owned()),
            })
        );
    }

    #[test]
    fn cheer_tokens_split_the_text_around_them() {
        let images = HashMap::from([("c/cheer/1.gif".into(), CachedImage { id: 7, size: None })]);
        let segments = apply_cheers(
            vec![ChatSegment::Text("go cheer5 now".to_owned())],
            &TwitchArt::default(),
            &art(),
            &images,
        );
        assert!(matches!(
            segments.as_slice(),
            [
                ChatSegment::Text(before),
                ChatSegment::Cheer { bits: 5, .. },
                ChatSegment::Text(after),
            ] if before == "go " && after == " now"
        ));
    }
}
