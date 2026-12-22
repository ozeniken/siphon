//! Twitch's own chat pictures: badges and cheermotes, global and per channel,
//! from the web client's GQL.

use std::collections::HashMap;
use std::rc::Rc;

use siphon_shared::riffle::ChatSegment;
use sonic_rs::JsonContainerTrait as _;
use sonic_rs::JsonValueTrait as _;
use sonic_rs::Value;

use crate::chat::emote::CachedImage;
use crate::http::Client;

const GLOBAL_QUERY: &str = "query SiphonChatArt { badges { setID version imageURL(size: DOUBLE) } cheerConfig { groups { templateURL nodes { prefix tiers { bits } } } } }";
const CHANNEL_QUERY: &str = "query SiphonChannelArt($id: ID!) { user(id: $id) { broadcastBadges { setID version imageURL(size: DOUBLE) } cheer { cheerGroups { templateURL nodes { prefix tiers { bits } } } } channel { communityPointsSettings { image { url: url2x } } } } }";

/// One cheer prefix: where its pictures are and the amounts they change at.
#[derive(Debug, Clone)]
struct Cheer {
    template: String,
    tiers: Vec<u32>,
}

/// The pictures one scope (global, or one channel) defines.
#[derive(Debug, Default, Clone)]
pub struct TwitchArt {
    /// `set/version` to image URL.
    badges: HashMap<String, String>,
    /// Lower-case prefix to its cheermote.
    cheers: HashMap<String, Cheer>,
    /// The channel's own points icon, when it has set one.
    pub points_icon: Option<String>,
}

/// The URL of a badge, the channel's own over the global one.
#[must_use]
pub fn badge_url<'a>(
    room: &'a TwitchArt,
    global: &'a TwitchArt,
    set: &str,
    version: &str,
) -> Option<&'a String> {
    let key = format!("{set}/{version}");
    room.badges.get(&key).or_else(|| global.badges.get(&key))
}

/// The picture and amount of a cheer token such as `cheer100`.
#[must_use]
pub fn cheer(room: &TwitchArt, global: &TwitchArt, token: &str) -> Option<(String, u32)> {
    let split = token.rfind(|c: char| !c.is_ascii_digit())? + 1;
    let (prefix, amount) = token.split_at(split);
    let bits: u32 = amount.parse().ok().filter(|bits| *bits > 0)?;
    let prefix = prefix.to_ascii_lowercase();
    let cheer = room
        .cheers
        .get(&prefix)
        .or_else(|| global.cheers.get(&prefix))?;
    let tier = cheer
        .tiers
        .iter()
        .copied()
        .filter(|tier| *tier <= bits)
        .max()?;
    let url = cheer
        .template
        .replace("PREFIX", &prefix)
        .replace("BACKGROUND", "dark")
        .replace("ANIMATION", "animated")
        .replace("TIER", &tier.to_string())
        .replace("SCALE", "2")
        .replace("EXTENSION", "gif");
    Some((url, bits))
}

/// Turns the cheer tokens of a message that carried bits into cheer segments.
/// A token whose picture has not landed stays text.
pub fn apply_cheers(
    segments: Vec<ChatSegment>,
    room: &TwitchArt,
    global: &TwitchArt,
    images: &HashMap<String, CachedImage>,
) -> Vec<ChatSegment> {
    let mut out = Vec::with_capacity(segments.len());
    for segment in segments {
        let ChatSegment::Text(text) = segment else {
            out.push(segment);
            continue;
        };
        let mut plain = 0;
        for token in text.split_whitespace() {
            let Some((url, bits)) = cheer(room, global, token) else {
                continue;
            };
            let Some(image) = images.get(&url) else {
                continue;
            };
            // `split_whitespace` yields subslices of `text`.
            let start = token.as_ptr() as usize - text.as_ptr() as usize;
            if start > plain {
                out.push(ChatSegment::Text(text[plain..start].to_owned()));
            }
            out.push(ChatSegment::Cheer {
                picture: image.picture(token, true),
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
        .map(str::to_owned);
    let badges = data["badges"]
        .as_array()
        .or_else(|| user["broadcastBadges"].as_array());
    for badge in badges.into_iter().flat_map(|list| list.iter()) {
        if let (Some(set), Some(version), Some(url)) = (
            badge["setID"].as_str(),
            badge["version"].as_str(),
            badge["imageURL"].as_str(),
        ) {
            art.badges
                .insert(format!("{set}/{version}"), url.to_owned());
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
            let tiers = node["tiers"]
                .as_array()
                .into_iter()
                .flat_map(|list| list.iter())
                .filter_map(|tier| u32::try_from(tier["bits"].as_u64()?).ok())
                .collect();
            art.cheers.insert(
                prefix.to_ascii_lowercase(),
                Cheer {
                    template: template.to_owned(),
                    tiers,
                },
            );
        }
    }
    art
}

/// Loads the global pictures, or one channel's, through the provider disk cache.
#[allow(clippy::future_not_send, reason = "compio tasks are !Send by design")]
pub async fn load(client: &Rc<Client>, channel: Option<u64>) -> Option<TwitchArt> {
    let (key, query, variables) = channel.map_or_else(
        || {
            (
                "twitch-art-global".to_owned(),
                GLOBAL_QUERY,
                sonic_rs::json!({}),
            )
        },
        |id| {
            (
                format!("twitch-art2-{id}"),
                CHANNEL_QUERY,
                sonic_rs::json!({ "id": id.to_string() }),
            )
        },
    );
    let fetch = async {
        let body = sonic_rs::to_vec(&sonic_rs::json!({
            "query": query,
            "variables": variables,
        }))
        .ok()?;
        let bytes = crate::gql::post_anonymous(client, &body).await.ok()?;
        let value: Value = sonic_rs::from_slice(&bytes).ok()?;
        let data = value["data"].clone();
        (!data.is_null()).then_some(data)
    };
    Box::pin(crate::chat::emote::load_provider_set(&key, "Twitch", fetch))
        .await
        .map(|data| parse(&data))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn art() -> TwitchArt {
        let data: Value = sonic_rs::from_str(
            r#"{"badges":[{"setID":"vip","version":"1","imageURL":"u/vip"}],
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
            Some(("c/cheer/100.gif".to_owned(), 150))
        );
        assert_eq!(cheer(&none, &art(), "cheer"), None);
        assert_eq!(cheer(&none, &art(), "100"), None);
        assert_eq!(cheer(&none, &art(), "kappa5"), None);
        assert_eq!(
            badge_url(&none, &art(), "vip", "1").map(String::as_str),
            Some("u/vip")
        );
    }

    #[test]
    fn cheer_tokens_split_the_text_around_them() {
        let images = HashMap::from([(
            "c/cheer/1.gif".to_owned(),
            CachedImage {
                id: 7,
                width: 56,
                height: 56,
            },
        )]);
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
