//! The Twitch emotes the account can use.
//!
//! An account can have thousands, so the list names them without pictures, and
//! a window asks for the pictures it is about to draw.

use std::collections::HashMap;
use std::collections::VecDeque;
use std::rc::Rc;
use std::time::Duration;
use std::time::Instant;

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
use crate::menu::ChannelRead;
use crate::persisted::Auth;
use crate::persisted::Operation;
use crate::rewards::array;
use crate::utils::Generation;
use crate::watchpoints::num_field;
use crate::watchpoints::push_fields;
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
/// How long a list waits to be read again after points were spent, so that
/// Twitch has added the emote they bought.
const REREAD_DELAY: Duration = Duration::from_secs(2);
/// How long a granted emote is added to lists that are read after it. Twitch
/// may still answer with one from before the grant.
const GRANT_SETTLES: Duration = Duration::from_secs(60);

#[derive(Default)]
pub struct OwnEmotes {
    reading: Vec<u64>,
    /// The pictures a window waits for, with the emote's id as Twitch spells
    /// it.
    wanted: HashMap<ImageKey, String>,
    landed: Vec<(String, u128)>,
    /// What each emote's name stands for, by the channel it was asked for:
    /// Twitch does not send our own messages back with their emotes marked.
    names: HashMap<u64, HashMap<Box<str>, TwitchEmoteId>>,
    /// The lists as the windows have them, by the same channels.
    lists: HashMap<u64, Vec<EmoteSetView>>,
    /// What Twitch granted lately, oldest first.
    granted: Vec<(Instant, Vec<EmoteSetView>)>,
    /// The channels whose list has to be read again, one at a time.
    stale: VecDeque<u64>,
    rereading: bool,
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

    /// Marks every list as out of date, `first` before the others.
    fn mark_stale(&mut self, first: u64) {
        self.stale = self.lists.keys().copied().collect();
        self.stale
            .make_contiguous()
            .sort_unstable_by_key(|channel| *channel != first);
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

impl ChannelRead for Vec<EmoteSetView> {
    const FAILED: &'static str = "Your emotes could not be loaded.";
    const NAME: &'static str = "emotes";
    const SIGNED_OUT: &'static str = "Sign in to Twitch to use its emotes.";

    async fn read(client: &Client, auth: &Auth, channel: u64, _: &str) -> Result<Self, String> {
        read(client, auth, channel).await
    }

    fn done(epoch: Generation, channel: u64, result: Result<Self, String>) -> JobDone {
        JobDone::OwnEmotesRead(epoch, channel, result)
    }

    fn failed(channel: u64, why: String) -> Update {
        Update::OwnEmotes {
            channel,
            sets: Err(why),
        }
    }

    fn keep(self, app: &mut App, channel: u64) {
        app.keep_own_emotes(channel, self);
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
        let mut emotes = Vec::new();
        for emote in array(&node["emotes"]) {
            let (Some(id), Some(token)) = (str_field(emote, &["id"]), str_field(emote, &["token"]))
            else {
                continue;
            };
            let name = typed(token);
            emotes.push(OwnEmoteView {
                id: id.to_owned(),
                name: name.to_owned(),
            });
            // Twitch's page also makes the modified emotes' ids and names from
            // the emote they change.
            for modifier in array(&emote["modifiers"]) {
                if let Some(code) = str_field(modifier, &["code"]) {
                    emotes.push(OwnEmoteView {
                        id: format!("{id}_{code}"),
                        name: format!("{name}_{code}"),
                    });
                }
            }
        }
        if emotes.is_empty() {
            continue;
        }
        sets.push(EmoteSetView {
            owner: parse_owner(&node["owner"]),
            emotes,
        });
    }
    let more = page["pageInfo"]["hasNextPage"].as_bool() == Some(true);
    Ok(last.filter(|_| more).map(str::to_owned))
}

fn parse_owner(owner: &Value) -> Option<EmoteOwner> {
    num_field(owner, &["id"]).map(|channel| EmoteOwner {
        channel,
        display_name: str_field(owner, &["displayName", "login"])
            .unwrap_or_default()
            .to_owned(),
    })
}

/// The emotes that a `user-emote-entitlements-v1` push adds. Twitch's page
/// knows no other action than a grant.
fn parse_grant(pubsub: &Value) -> Vec<EmoteSetView> {
    let fields = push_fields(pubsub);
    if str_field(fields, &["action"]) != Some("GRANT") {
        return Vec::new();
    }
    array(&fields["emoteSets"])
        .map(|set| EmoteSetView {
            owner: parse_owner(&set["owner"]),
            emotes: array(&set["emotes"])
                .filter_map(|emote| {
                    Some(OwnEmoteView {
                        id: str_field(emote, &["id"])?.to_owned(),
                        name: typed(str_field(emote, &["token"])?).to_owned(),
                    })
                })
                .collect(),
        })
        .filter(|set| !set.emotes.is_empty())
        .collect()
}

/// Adds granted emotes to a list. One takes the place of an emote with the same
/// name, and goes with its owner's others. Returns whether the list changed.
fn add_granted(sets: &mut Vec<EmoteSetView>, granted: &[EmoteSetView]) -> bool {
    let mut changed = false;
    for grant in granted {
        for emote in &grant.emotes {
            if sets.iter().any(|set| set.emotes.contains(emote)) {
                continue;
            }
            changed = true;
            for set in sets.iter_mut() {
                set.emotes.retain(|old| old.name != emote.name);
            }
            let owner = |set: &EmoteSetView| set.owner.as_ref().map(|owner| owner.channel);
            if let Some(set) = sets.iter_mut().find(|set| owner(set) == owner(grant)) {
                set.emotes.push(emote.clone());
            } else {
                sets.push(EmoteSetView {
                    owner: grant.owner.clone(),
                    emotes: vec![emote.clone()],
                });
            }
        }
    }
    changed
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
        if !self.own_emotes.reading.contains(&channel)
            && self.start_read::<Vec<EmoteSetView>>(channel)
        {
            self.own_emotes.reading.push(channel);
        }
    }

    pub(crate) fn on_own_emotes_read(
        &mut self,
        epoch: Generation,
        channel: u64,
        result: Result<Vec<EmoteSetView>, String>,
    ) {
        if epoch == self.watchpoints.epoch() {
            self.own_emotes
                .reading
                .retain(|reading| *reading != channel);
            self.finish_read(epoch, channel, result);
        }
    }

    /// Keeps a channel's list, with what was granted while it was read, and
    /// sends it to the windows.
    fn keep_own_emotes(&mut self, channel: u64, mut sets: Vec<EmoteSetView>) {
        self.own_emotes
            .granted
            .retain(|(at, _)| at.elapsed() < GRANT_SETTLES);
        for (_, granted) in &self.own_emotes.granted {
            add_granted(&mut sets, granted);
        }
        let emotes = || sets.iter().flat_map(|set| &set.emotes);
        let id = |emote: &OwnEmoteView| TwitchEmoteId::from(emote.id.as_str());
        let names = emotes().map(|emote| (emote.name.as_str().into(), id(emote)));
        self.own_emotes.names.insert(channel, names.collect());
        self.preload(emotes().map(|emote| ImageKey::TwitchEmote(id(emote))));
        self.own_emotes.lists.insert(channel, sets.clone());
        self.bus.publish(Update::OwnEmotes {
            channel,
            sets: Ok(sets),
        });
    }

    /// A `user-emote-entitlements-v1` push: Twitch gave the account emotes. It
    /// can use them in every chat, so they go on every list.
    pub(crate) fn on_emote_grant(&mut self, pubsub: &Value) {
        let granted = parse_grant(pubsub);
        if granted.is_empty() {
            return;
        }
        let lists = self.own_emotes.lists.iter();
        let changed: Vec<_> = lists
            .filter_map(|(channel, sets)| {
                let mut sets = sets.clone();
                add_granted(&mut sets, &granted).then_some((*channel, sets))
            })
            .collect();
        self.own_emotes.granted.push((Instant::now(), granted));
        for (channel, sets) in changed {
            self.keep_own_emotes(channel, sets);
        }
    }

    /// Points were spent on `channel`, here or on Twitch's site. They may have
    /// unlocked an emote, and Twitch lets the account use it in every chat, so
    /// all the lists that were read are read again.
    pub(crate) fn reread_own_emotes(&mut self, channel: u64) {
        self.own_emotes.mark_stale(channel);
        if !self.own_emotes.rereading {
            self.reread_next();
        }
    }

    fn reread_next(&mut self) {
        let next = self.auth().zip(self.own_emotes.stale.pop_front());
        self.own_emotes.rereading = next.is_some();
        let Some((auth, channel)) = next else {
            return;
        };
        let client = Rc::clone(&self.client);
        let epoch = self.watchpoints.epoch();
        self.spawn_job(async move {
            compio::time::sleep(REREAD_DELAY).await;
            JobDone::OwnEmotesReread(epoch, channel, read(&client, &auth, channel).await)
        });
    }

    pub(crate) fn on_own_emotes_reread(
        &mut self,
        epoch: Generation,
        channel: u64,
        result: Result<Vec<EmoteSetView>, String>,
    ) {
        if epoch != self.watchpoints.epoch() {
            return;
        }
        match result {
            Ok(sets) => self.keep_own_emotes(channel, sets),
            // The windows keep the list they have.
            Err(error) => {
                tracing::info!(target: "chat", "no new emotes for {channel}: {error}");
            }
        }
        self.reread_next();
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
    fn modified_emotes_follow_the_emote_they_change() {
        let page: Value = sonic_rs::from_str(
            r#"{"channel": {"self": {"availableEmoteSetsPaginated": {
                "edges": [{"cursor": "a", "node": {"owner": null, "emotes": [
                    {"id": "emotesv2_1", "token": "sevenHi",
                     "modifiers": [{"code": "BW", "name": "Greyscale"}, {"code": "HF"}]},
                    {"id": "25", "token": "Kappa", "modifiers": null}]}}]}}}}"#,
        )
        .unwrap();
        let mut sets = Vec::new();
        parse_page(&page, &mut sets).unwrap();
        let emotes: Vec<_> = sets[0]
            .emotes
            .iter()
            .map(|emote| (emote.id.as_str(), emote.name.as_str()))
            .collect();
        assert_eq!(
            emotes,
            [
                ("emotesv2_1", "sevenHi"),
                ("emotesv2_1_BW", "sevenHi_BW"),
                ("emotesv2_1_HF", "sevenHi_HF"),
                ("25", "Kappa"),
            ]
        );
    }

    #[test]
    fn spent_points_make_every_list_stale() {
        let mut own = OwnEmotes::default();
        own.mark_stale(2);
        assert!(own.stale.is_empty());
        for channel in [1, 2, 3] {
            own.lists.insert(channel, Vec::new());
        }
        own.mark_stale(2);
        assert_eq!(own.stale.len(), 3);
        assert_eq!(own.stale[0], 2);
        own.mark_stale(3);
        assert_eq!(own.stale.len(), 3);
        assert_eq!(own.stale[0], 3);
    }

    /// A grant of one emote, in the shape Twitch's page reads.
    fn grant(action: &str, id: &str, token: &str) -> Value {
        json!({
            "type": "user-emote-entitlements",
            "data": {
                "action": action,
                "emoteSets": [{
                    "id": "300",
                    "owner": { "id": "7", "login": "seven", "displayName": "Seven" },
                    "emotes": [{ "id": id, "token": token, "assetType": "STATIC" }],
                }],
            },
        })
    }

    fn set(channel: Option<u64>, emotes: &[(&str, &str)]) -> EmoteSetView {
        EmoteSetView {
            owner: channel.map(|channel| EmoteOwner {
                channel,
                display_name: "Seven".to_owned(),
            }),
            emotes: emotes
                .iter()
                .map(|(id, name)| OwnEmoteView {
                    id: (*id).to_owned(),
                    name: (*name).to_owned(),
                })
                .collect(),
        }
    }

    #[test]
    fn a_granted_emote_joins_its_owners_and_replaces_its_namesake() {
        let granted = parse_grant(&grant("GRANT", "2_BW", "sevenHi_BW"));
        assert_eq!(granted, [set(Some(7), &[("2_BW", "sevenHi_BW")])]);
        assert_eq!(parse_grant(&grant("REVOKE", "2", "sevenHi")), []);

        let mut sets = vec![set(None, &[("25", "Kappa")])];
        assert!(add_granted(&mut sets, &granted));
        assert_eq!(sets[1], granted[0]);
        assert!(!add_granted(&mut sets, &granted));

        let newer = parse_grant(&grant("GRANT", "3_BW", "sevenHi_BW"));
        assert!(add_granted(&mut sets, &newer));
        assert_eq!(sets.len(), 2);
        assert_eq!(sets[1], newer[0]);
    }

    #[cfg(not(miri))]
    #[compio::test]
    async fn a_grant_reaches_every_list_and_outlasts_an_old_answer() {
        let mut app = crate::app::tests::app();
        let epoch = app.watchpoints.epoch();
        for channel in [7, 8] {
            app.on_own_emotes_read(epoch, channel, Ok(Vec::new()));
        }
        app.on_emote_grant(&grant("GRANT", "2_BW", "sevenHi_BW"));
        for channel in [7, 8] {
            assert_eq!(app.own_emotes.ranges(channel, "sevenHi_BW").len(), 1);
        }
        app.on_own_emotes_reread(epoch, 7, Ok(Vec::new()));
        assert_eq!(app.own_emotes.ranges(7, "sevenHi_BW").len(), 1);
    }

    #[cfg(not(miri))]
    #[test]
    fn a_failed_reread_keeps_the_list() {
        let mut app = crate::app::tests::app();
        let epoch = app.watchpoints.epoch();
        app.on_own_emotes_reread(epoch, 7, Ok(Vec::new()));
        app.on_own_emotes_reread(epoch, 7, Err("offline".to_owned()));
        assert!(app.own_emotes.lists.contains_key(&7));
        let lists: Vec<_> = app
            .bus
            .take_pending()
            .into_iter()
            .filter_map(|broadcast| match broadcast.update {
                Update::OwnEmotes { channel, sets } => Some((channel, sets.is_ok())),
                _ => None,
            })
            .collect();
        assert_eq!(lists, [(7, true)]);
    }

    /// The answer to a read that a sign-out overtook is thrown away, which used
    /// to leave the channel marked as being read for good.
    #[cfg(not(miri))]
    #[compio::test]
    async fn signing_out_forgets_the_reads_under_way() {
        let mut app = crate::app::tests::app();
        app.own_emotes.reading.push(7);
        app.own_emotes.rereading = true;
        app.chat_on_logout().await;
        assert_eq!(app.own_emotes.reading, [] as [u64; 0]);
        assert!(!app.own_emotes.rereading);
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
