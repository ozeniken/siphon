//! The Twitch emotes the account can use.
//!
//! An account can have thousands, so the list names them without pictures, and
//! a window asks for the pictures it is about to draw.

use std::collections::HashMap;
use std::collections::HashSet;
use std::rc::Rc;

use siphon_shared::riffle::EmoteOwner;
use siphon_shared::riffle::EmoteSetView;
use siphon_shared::riffle::OwnEmoteView;
use siphon_shared::riffle::Update;
use sonic_rs::JsonValueTrait as _;
use sonic_rs::Value;
use sonic_rs::json;

use crate::app::App;
use crate::app::JobDone;
use crate::chat::image::ImageKey;
use crate::chat::image::TwitchEmoteId;
use crate::http::Client;
use crate::persisted::Auth;
use crate::persisted::Operation;
use crate::rewards::array;
use crate::utils::Generation;
use crate::watchpoints::num_field;
use crate::watchpoints::str_field;

const AVAILABLE: Operation = Operation::new(
    "AvailableEmotesForChannelPaginated",
    "88dc9274a9361cd2314c345b0fc86a67157db41cd91ea401de6078ad2ff0dcf6",
);
/// Emote sets per page, as Twitch's page asks for them.
const PAGE: u32 = 350;
/// No account has this many pages; an answer that never ends stops here.
const MAX_PAGES: usize = 20;
/// The most text one list may hold, so that it fits a control frame. That is
/// over 15,000 emotes.
const MAX_TEXT: usize = 900 * 1024;
/// Pictures sent to the windows at once.
const PICTURES_PER_UPDATE: usize = 32;

#[derive(Default)]
pub struct OwnEmotes {
    reading: HashSet<u64>,
    /// The pictures a window waits for, with the emote's id as Twitch spells
    /// it.
    wanted: HashMap<ImageKey, String>,
    landed: Vec<(String, u128)>,
    /// What each emote's name stands for, by the channel it was asked for:
    /// Twitch does not send our own messages back with their emotes marked.
    names: HashMap<u64, HashMap<Box<str>, TwitchEmoteId>>,
}

impl OwnEmotes {
    /// Where the account's emotes are in a text it sends to `channel`.
    pub fn ranges(&self, channel: u64, text: &str) -> Vec<(usize, usize, TwitchEmoteId)> {
        let Some(names) = self.names.get(&channel) else {
            return Vec::new();
        };
        text.split_whitespace()
            .filter_map(|word| {
                let start = word.as_ptr().addr() - text.as_ptr().addr();
                Some((start, start + word.len(), names.get(word)?.clone()))
            })
            .collect()
    }

    pub fn clear(&mut self) {
        self.names.clear();
    }
}

/// How to type one of Twitch's faces, which it names by a pattern.
fn typed(name: &str) -> &str {
    match name {
        r"[oO](_|\.)[oO]" => "O_o",
        r"\&gt\;\(" => ">(",
        r"\&lt\;3" => "<3",
        r"\:-?(o|O)" => ":O",
        r"\:-?(p|P)" => ":P",
        r"\:-?[\\/]" => ":/",
        r"\:-?[z|Z|\|]" => ":Z",
        r"\:-?\(" => ":(",
        r"\:-?\)" => ":)",
        r"\:-?D" => ":D",
        r"\;-?(p|P)" => ";P",
        r"\;-?\)" => ";)",
        r"R-?\)" => "R)",
        r"B-?\)" => "B)",
        name => name,
    }
}

async fn read(client: &Client, auth: &Auth, channel: u64) -> Result<Vec<EmoteSetView>, String> {
    let mut sets = Vec::new();
    let mut cursor: Option<String> = None;
    for _ in 0..MAX_PAGES {
        let variables = json!({
            "channelID": channel.to_string(),
            "withOwner": true,
            "pageLimit": PAGE,
            "cursor": cursor,
        });
        let data = Box::pin(auth.read(client, "the account's emotes", &AVAILABLE, &variables));
        cursor = parse_page(&data.await?, &mut sets)?;
        if cursor.is_none() {
            break;
        }
    }
    Ok(trim(sets))
}

/// Adds one page's sets to `sets` and returns where the next page starts.
fn parse_page(data: &Value, sets: &mut Vec<EmoteSetView>) -> Result<Option<String>, String> {
    let page = &data["channel"]["self"]["availableEmoteSetsPaginated"];
    if !page.is_object() {
        return Err("Twitch named no emotes".to_owned());
    }
    let mut last = None;
    for edge in array(&page["edges"]) {
        last = str_field(edge, &["cursor"]).or(last);
        let node = &edge["node"];
        let owner = &node["owner"];
        let emotes: Vec<_> = array(&node["emotes"])
            .filter_map(|emote| {
                Some(OwnEmoteView {
                    id: str_field(emote, &["id"])?.to_owned(),
                    name: typed(str_field(emote, &["token"])?).to_owned(),
                })
            })
            .collect();
        if emotes.is_empty() {
            continue;
        }
        sets.push(EmoteSetView {
            owner: num_field(owner, &["id"]).map(|channel| EmoteOwner {
                channel,
                display_name: str_field(owner, &["displayName", "login"])
                    .unwrap_or_default()
                    .to_owned(),
            }),
            emotes,
        });
    }
    let more = page["pageInfo"]["hasNextPage"].as_bool() == Some(true);
    Ok(last.filter(|_| more).map(str::to_owned))
}

/// Leaves out the emotes that would make the list too long to send.
fn trim(mut sets: Vec<EmoteSetView>) -> Vec<EmoteSetView> {
    let mut left = MAX_TEXT;
    let mut dropped = 0;
    for set in &mut sets {
        set.emotes.retain(|emote| {
            // Eight bytes cover the lengths, and an owner's share.
            let fits = left.checked_sub(emote.id.len() + emote.name.len() + 8);
            left = fits.unwrap_or(0);
            dropped += usize::from(fits.is_none());
            fits.is_some()
        });
    }
    if dropped > 0 {
        tracing::warn!(target: "chat", "the account has {dropped} emotes too many to list");
    }
    sets
}

impl App {
    pub(crate) fn read_own_emotes(&mut self, channel: u64) {
        let Some(auth) = self.auth() else {
            self.bus.publish(Update::OwnEmotes {
                channel,
                sets: Err("Sign in to Twitch to use its emotes.".to_owned()),
            });
            return;
        };
        if !self.own_emotes.reading.insert(channel) {
            return;
        }
        let client = Rc::clone(&self.client);
        let epoch = self.watchpoints.epoch();
        self.spawn_job(async move {
            JobDone::OwnEmotesRead(epoch, channel, read(&client, &auth, channel).await)
        });
    }

    pub(crate) fn on_own_emotes_read(
        &mut self,
        epoch: Generation,
        channel: u64,
        result: Result<Vec<EmoteSetView>, String>,
    ) {
        if epoch != self.watchpoints.epoch() {
            return;
        }
        self.own_emotes.reading.remove(&channel);
        if let Ok(sets) = &result {
            let emotes = || sets.iter().flat_map(|set| &set.emotes);
            let id = |emote: &OwnEmoteView| TwitchEmoteId::from(emote.id.as_str());
            let names = emotes().map(|emote| (emote.name.as_str().into(), id(emote)));
            self.own_emotes.names.insert(channel, names.collect());
            self.preload(emotes().map(|emote| ImageKey::TwitchEmote(id(emote))));
        }
        self.bus.publish(Update::OwnEmotes {
            channel,
            sets: result.map_err(|error| {
                tracing::info!(target: "chat", "no emotes for {channel}: {error}");
                "Your emotes could not be loaded.".to_owned()
            }),
        });
    }

    /// Downloads the pictures of these emotes. The ones already here are
    /// answered right away.
    pub(crate) fn want_emote_pictures(&mut self, ids: Vec<String>) {
        for id in ids {
            let key = ImageKey::TwitchEmote(TwitchEmoteId::from(id.as_str()));
            if let Some(image) = self.chat.images.get(&key) {
                self.own_emotes.landed.push((id, image.id));
            } else {
                self.kick_emote_image(&key);
                self.own_emotes.wanted.insert(key, id);
            }
        }
        self.publish_emote_pictures();
    }

    /// A picture landed, or will not.
    pub(crate) fn on_own_emote_picture(&mut self, key: &ImageKey) {
        let Some(id) = self.own_emotes.wanted.remove(key) else {
            return;
        };
        if let Some(image) = self.chat.images.get(key) {
            self.own_emotes.landed.push((id, image.id));
        }
        if self.own_emotes.wanted.is_empty() || self.own_emotes.landed.len() >= PICTURES_PER_UPDATE
        {
            self.publish_emote_pictures();
        }
    }

    fn publish_emote_pictures(&mut self) {
        let landed = std::mem::take(&mut self.own_emotes.landed);
        if !landed.is_empty() {
            self.bus.publish(Update::EmotePictures(landed));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_page_names_its_sets_and_where_the_next_begins() {
        let page = |more: bool| -> Value {
            sonic_rs::from_str(&format!(
                r#"{{"channel": {{"self": {{"availableEmoteSetsPaginated": {{
                    "edges": [
                        {{"cursor": "a", "node": {{"owner": null,
                            "emotes": [{{"id": "25", "token": "Kappa"}}, null]}}}},
                        {{"cursor": "b", "node": {{"owner": {{"id": "7", "displayName": "Seven"}},
                            "emotes": [{{"id": "emotesv2_1", "token": "sevenHi"}}]}}}},
                        {{"cursor": "c", "node": {{"owner": null, "emotes": []}}}}],
                    "pageInfo": {{"hasNextPage": {more}}}}}}}}}}}"#
            ))
            .unwrap()
        };
        let mut sets = Vec::new();
        let next = parse_page(&page(true), &mut sets).unwrap();
        assert_eq!(next.as_deref(), Some("c"));
        assert_eq!(sets.len(), 2);
        assert_eq!(sets[0].owner, None);
        assert_eq!(sets[0].emotes[0].name, "Kappa");
        assert_eq!(sets[1].owner.as_ref().map(|owner| owner.channel), Some(7));
        assert_eq!(parse_page(&page(false), &mut Vec::new()), Ok(None));
        assert!(parse_page(&json!({ "channel": null }), &mut Vec::new()).is_err());
    }

    #[test]
    fn own_emotes_are_found_in_a_text() {
        let mut own = OwnEmotes::default();
        own.names.insert(
            1,
            HashMap::from([("Kappa".into(), TwitchEmoteId::Number(25))]),
        );
        let kappa = TwitchEmoteId::Number(25);
        assert_eq!(
            own.ranges(1, "é Kappa Kappas  Kappa"),
            [(3, 8, kappa.clone()), (17, 22, kappa)]
        );
        assert_eq!(own.ranges(2, "Kappa"), []);
        assert_eq!(typed(r"\:-?\)"), ":)");
    }

    #[test]
    fn a_list_too_long_for_a_frame_is_cut() {
        let emotes = vec![
            OwnEmoteView {
                id: "x".repeat(41),
                name: "y".repeat(20),
            };
            20_000
        ];
        let sets = trim(vec![EmoteSetView {
            owner: None,
            emotes,
        }]);
        let text: usize = sets[0]
            .emotes
            .iter()
            .map(|emote| emote.id.len() + emote.name.len() + 8)
            .sum();
        assert!(sets[0].emotes.len() > 10_000);
        assert!(text <= MAX_TEXT);
        const { assert!(MAX_TEXT < siphon_shared::riffle::MAX_FRAME) };
    }
}
