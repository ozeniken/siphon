//! Message -> segments: Twitch emote ranges are authoritative and
//! positional; the text between them is tokenized for third-party codes
//! (see [`resolve_third_party`] for the priority), then mentions and links. A
//! token that resolves to an emote image becomes a segment instead of text.
//! Segments keep the order typed: stacking and modifier effects are the
//! client's to apply.
//!
//! The provider parsers, fetches and disk copies live here too; `sets.rs`
//! decides when one runs. A provider that cannot be reached resolves nothing
//! until a retry reaches it.

use std::collections::HashMap;
use std::collections::HashSet;
use std::collections::VecDeque;
use std::num::NonZeroU64;
use std::path::PathBuf;
use std::sync::Arc;

use siphon_shared::few::Few as _;
use siphon_shared::riffle::ChatSegment;
use siphon_shared::riffle::EmotePicture;
pub use siphon_shared::riffle::EmoteProvider as Provider;
use siphon_shared::riffle::EmoteSource;
use siphon_shared::riffle::protocol::BTTV_EFFECT_PARTY;
use siphon_shared::riffle::protocol::BTTV_EFFECT_ROTATE_LEFT;
use siphon_shared::riffle::protocol::BTTV_EFFECT_ROTATE_RIGHT;
use siphon_shared::riffle::protocol::BTTV_EFFECT_ZERO_SPACE;
use siphon_shared::riffle::protocol::FFZ_EFFECT_CURSED;
use siphon_shared::riffle::protocol::FFZ_EFFECT_FLIP_X;
use siphon_shared::riffle::protocol::FFZ_EFFECT_FLIP_Y;
use siphon_shared::riffle::protocol::FFZ_EFFECT_GROW_X;
use siphon_shared::riffle::protocol::FFZ_EFFECT_SHAKE;
use sonic_rs::JsonContainerTrait as _;
use sonic_rs::JsonValueTrait as _;
use sonic_rs::Value;

use crate::chat::image::ImageKey;
use crate::chat::image::TwitchEmoteId;
use crate::chat::sets::SetKey;
use crate::chat::twitch_art::TwitchArt;
use crate::http::Client;
use crate::http::Replay;
use crate::query;
use crate::query::GqlError;
use crate::query::Operation;

/// Emotes by code. The merged maps hold the same emotes again, so copying an
/// entry copies no text.
pub type EmoteMap = HashMap<Arc<str>, EmoteDef>;

/// One scope's emotes from every provider, by code.
#[derive(Debug, Default)]
pub struct ProviderSets {
    sets: [EmoteMap; Provider::ALL.len()],
    /// Which of them the provider answered itself, rather than the disk.
    fetched: [bool; Provider::ALL.len()],
    /// The sets merged, so that a token costs one lookup.
    merged: EmoteMap,
}

impl ProviderSets {
    pub const fn of(&self, provider: Provider) -> &EmoteMap {
        &self.sets[provider as usize]
    }

    /// Takes a provider's new set.
    pub fn replace(&mut self, provider: Provider, emotes: EmoteMap, fetched: bool) -> Replaced {
        let slot = provider as usize;
        let known = std::mem::replace(&mut self.fetched[slot], fetched) && fetched;
        let old = std::mem::replace(&mut self.sets[slot], emotes);
        let redrawn = codes_between(&old, &self.sets[slot]);
        let told = if known {
            SetChange::between(&old, &self.sets[slot])
        } else {
            SetChange::default()
        };
        self.merged = HashMap::with_capacity(self.sets.iter().map(HashMap::len).sum());
        for set in &self.sets {
            self.merged
                .extend(set.iter().map(|(code, def)| (code.clone(), def.clone())));
        }
        Replaced { redrawn, told }
    }
}

/// What a new set changed.
#[derive(Debug, Default)]
pub struct Replaced {
    /// The codes that came, went or stand for another emote.
    pub redrawn: HashSet<Arc<str>>,
    /// What the provider changed since it last answered. Empty for a copy from
    /// the disk, which may be days old, and for the first answer after one.
    pub told: SetChange,
}

fn codes_between(old: &EmoteMap, new: &EmoteMap) -> HashSet<Arc<str>> {
    let differs = |(code, def): &(&Arc<str>, &EmoteDef)| old.get(*code) != Some(*def);
    let gone = old.keys().filter(|code| !new.contains_key(*code));
    let changed = new.iter().filter(differs).map(|(code, _)| code);
    changed.chain(gone).cloned().collect()
}

/// The codes a provider added to a set and took out of it.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct SetChange {
    pub added: Vec<String>,
    pub removed: Vec<String>,
}

impl SetChange {
    fn between(old: &EmoteMap, new: &EmoteMap) -> Self {
        let missing = |from: &EmoteMap, other: &EmoteMap| {
            let codes = from.keys().filter(|code| !other.contains_key(*code));
            let mut codes: Vec<String> = codes.map(ToString::to_string).collect();
            codes.sort_unstable();
            codes
        };
        Self {
            added: missing(new, old),
            removed: missing(old, new),
        }
    }
}

/// The emotes and pictures every room shares.
#[derive(Debug, Default)]
pub struct GlobalEmotes {
    pub sets: ProviderSets,
    /// Twitch's global badges and cheermotes.
    pub twitch: TwitchArt,
    /// FFZ's supporter effect sets, by the login that may use them.
    pub ffz_supporters: HashMap<String, EmoteMap>,
}

/// One room's emotes and pictures.
#[derive(Debug, Default)]
pub struct RoomEmotes {
    pub sets: ProviderSets,
    /// The channel's own badges and cheermotes.
    pub twitch: TwitchArt,
    /// The id of the channel's active 7TV set, for `EventAPI` subscriptions
    /// (`emote_set.update` by object id).
    pub seven_tv_set_id: Option<Arc<str>>,
}

/// One provider's answer for one set. A provider that knows no such channel
/// has answered too, with no emotes.
#[derive(Debug, Default)]
pub struct EmoteSet {
    pub emotes: EmoteMap,
    /// The set's own id, for 7TV.
    pub seven_tv_id: Option<Arc<str>>,
    /// The global FFZ set only.
    pub supporters: HashMap<String, EmoteMap>,
}

/// Resolves one code: the sender's personal emotes (only on that sender's
/// messages), then the room's, then the global ones. Within each, 7TV yields to
/// BTTV and BTTV to FFZ, except that a personal 7TV emote wins over the rest.
#[must_use]
pub fn resolve_third_party<'a>(
    code: &str,
    room: &'a RoomEmotes,
    global: &'a GlobalEmotes,
    personal: Option<&'a EmoteMap>,
) -> Option<&'a EmoteDef> {
    personal
        .and_then(|personal| personal.get(code))
        .or_else(|| room.sets.merged.get(code))
        .or_else(|| global.sets.merged.get(code))
}

/// One third-party emote, as a provider set resolves its code.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EmoteDef {
    pub provider: Provider,
    pub image: ImageKey,
    pub animated: bool,
    pub zero_width: bool,
    /// FFZ modifier flags (`modifier_flags`); zero for non-modifiers and
    /// non-FFZ providers.
    pub modifier_flags: u32,
}

/// Chatters' personal emotes, which only resolve in their own messages. The
/// oldest go first once there are too many, so a busy wall cannot grow this
/// without limit.
#[derive(Debug, Default)]
pub struct PersonalEmotes {
    /// The signed-in account, whose sets are never the ones to go.
    pub own: Option<NonZeroU64>,
    /// Twitch user id -> set ids entitled to that user.
    pub by_owner: HashMap<u64, Vec<String>>,
    /// Set id -> owning Twitch user ids.
    pub by_set: HashMap<Arc<str>, Vec<u64>>,
    /// Loaded set id -> parsed emote codes.
    pub sets: HashMap<String, EmoteMap>,
    /// Owner -> merged personal map across their loaded sets.
    pub merged: HashMap<u64, EmoteMap>,
    /// BTTV personal emotes per Twitch user (from `lookup_user` events);
    /// 7TV personal entries take precedence when both define a code.
    bttv_personal: HashMap<u64, EmoteMap>,
    bttv_order: VecDeque<u64>,
    /// FFZ supporter effects per chatter, bounded by FFZ's supporter list.
    ffz_personal: HashMap<u64, EmoteMap>,
    /// The 7TV sets, oldest first.
    order: VecDeque<String>,
}

impl PersonalEmotes {
    /// Cap on chatters with BTTV personal emotes.
    const MAX_BTTV: usize = 2_048;
    /// Cap on personal sets held at once (the `EventAPI` subscription limit
    /// is 500; room channel sets and entitlement subscriptions share it).
    pub const MAX_SETS: usize = 256;

    pub fn new(own: Option<NonZeroU64>) -> Self {
        Self {
            own,
            ..Self::default()
        }
    }

    /// Registers a set entitlement. Returns every owner whose messages need
    /// republishing (the new owner and anyone evicted), plus whether the set
    /// has not been loaded yet.
    pub fn add_entitlement(&mut self, owner: u64, set_id: &str) -> (Vec<u64>, bool) {
        let mut affected = Vec::new();
        let owners = self.by_set.entry(set_id.into()).or_default();
        if owners.is_empty() {
            self.order.push_back(set_id.to_owned());
        }
        if owners.add(owner) {
            self.by_owner
                .entry(owner)
                .or_default()
                .add(set_id.to_owned());
            self.rebuild_owner(owner);
            affected.push(owner);
        }
        while self.by_set.len() > Self::MAX_SETS {
            let Some(oldest) = self
                .order
                .iter()
                .position(|id| {
                    self.by_set.get(id.as_str()).is_none_or(|owners| {
                        !self.own.is_some_and(|own| owners.contains(&own.get()))
                    })
                })
                .and_then(|at| self.order.remove(at))
            else {
                break;
            };
            self.sets.remove(&oldest);
            for old_owner in self.by_set.remove(oldest.as_str()).unwrap_or_default() {
                if let Some(sets) = self.by_owner.get_mut(&old_owner) {
                    sets.drop_item(&oldest);
                    if sets.is_empty() {
                        self.by_owner.remove(&old_owner);
                    }
                }
                self.rebuild_owner(old_owner);
                if !affected.contains(&old_owner) {
                    affected.push(old_owner);
                }
            }
        }
        let needs_load = self.has_set(set_id) && !self.sets.contains_key(set_id);
        (affected, needs_load)
    }

    /// Removes one entitlement pair. Returns the affected owner when it
    /// actually existed.
    pub fn remove_entitlement(&mut self, owner: u64, set_id: &str) -> Option<u64> {
        let removed = self.by_set.get_mut(set_id)?.drop_item(&owner);
        if !removed {
            return None;
        }
        if let Some(sets) = self.by_owner.get_mut(&owner) {
            sets.retain(|id| id != set_id);
            if sets.is_empty() {
                self.by_owner.remove(&owner);
            }
        }
        if self.by_set.get(set_id).is_some_and(Vec::is_empty) {
            self.by_set.remove(set_id);
            self.sets.remove(set_id);
            self.order.retain(|id| id != set_id);
        }
        self.rebuild_owner(owner);
        Some(owner)
    }

    pub fn has_set(&self, set_id: &str) -> bool {
        self.by_set.contains_key(set_id)
    }

    /// Stores a freshly fetched set and rebuilds every owner's merged map.
    /// Returns the affected owners, who are none when nothing in it changed.
    pub fn set_loaded(&mut self, set_id: &str, map: EmoteMap) -> Vec<u64> {
        let Some(owners) = self.by_set.get(set_id).cloned() else {
            return Vec::new();
        };
        if self.sets.get(set_id) == Some(&map) {
            return Vec::new();
        }
        self.sets.insert(set_id.to_owned(), map);
        for owner in &owners {
            self.rebuild_owner(*owner);
        }
        owners
    }

    /// Stores (or clears) one chatter's BTTV personal emotes. Returns whether
    /// the merged resolution map changed (so callers know to republish).
    pub fn set_bttv_personal(&mut self, owner: u64, map: EmoteMap) -> bool {
        let previous = if map.is_empty() {
            self.bttv_personal.remove(&owner)
        } else {
            self.bttv_personal.insert(owner, map)
        };
        if previous.is_none() && self.bttv_personal.contains_key(&owner) {
            self.bttv_order.push_back(owner);
            if self.bttv_order.len() > Self::MAX_BTTV
                && let Some(oldest) = self.bttv_order.pop_front()
            {
                self.bttv_personal.remove(&oldest);
                self.rebuild_owner(oldest);
            }
        } else if previous.is_some() && !self.bttv_personal.contains_key(&owner) {
            self.bttv_order.retain(|id| *id != owner);
        }
        let changed = previous.as_ref() != self.bttv_personal.get(&owner);
        if changed {
            self.rebuild_owner(owner);
        }
        changed
    }

    #[must_use]
    pub fn has_ffz_personal(&self, owner: u64) -> bool {
        self.ffz_personal.contains_key(&owner)
    }

    /// Stores the FFZ supporter effects one chatter may use.
    pub fn set_ffz_personal(&mut self, owner: u64, map: EmoteMap) {
        self.ffz_personal.insert(owner, map);
        self.rebuild_owner(owner);
    }

    fn rebuild_owner(&mut self, owner: u64) {
        let mut merged = HashMap::new();
        if let Some(map) = self.ffz_personal.get(&owner) {
            merged.extend(map.iter().map(|(code, def)| (code.clone(), def.clone())));
        }
        if let Some(map) = self.bttv_personal.get(&owner) {
            merged.extend(map.iter().map(|(code, def)| (code.clone(), def.clone())));
        }
        if let Some(set_ids) = self.by_owner.get(&owner) {
            for set_id in set_ids {
                if let Some(map) = self.sets.get(set_id) {
                    merged.extend(map.iter().map(|(code, def)| (code.clone(), def.clone())));
                }
            }
        }
        if merged.is_empty() {
            self.merged.remove(&owner);
        } else {
            self.merged.insert(owner, merged);
        }
    }

    /// The signed-in account's own sets from one provider.
    pub fn own_from(&self, provider: Provider) -> Vec<&EmoteMap> {
        self.own
            .map_or_else(Vec::new, |own| self.from(own.get(), provider))
    }

    /// One chatter's sets from one provider.
    pub fn from(&self, owner: u64, provider: Provider) -> Vec<&EmoteMap> {
        match provider {
            Provider::SevenTv => {
                let ids = self.by_owner.get(&owner).into_iter().flatten();
                ids.filter_map(|id| self.sets.get(id)).collect()
            }
            Provider::Bttv => self.bttv_personal.get(&owner).into_iter().collect(),
            Provider::Ffz => self.ffz_personal.get(&owner).into_iter().collect(),
        }
    }

    /// The merged personal map for one chatter, if any.
    #[must_use]
    pub fn for_owner(&self, owner: u64) -> Option<&EmoteMap> {
        self.merged.get(&owner)
    }

    /// Drops everything one user owns (their account signed out).
    pub fn remove_owner(&mut self, owner: u64) {
        for set_id in self.by_owner.get(&owner).cloned().unwrap_or_default() {
            self.remove_entitlement(owner, &set_id);
        }
        self.ffz_personal.remove(&owner);
        self.set_bttv_personal(owner, HashMap::new());
        self.rebuild_owner(owner);
    }
}

/// What to show instead of a picture that is over the size cap, best first: the
/// animation at half the size, then its first frame. Empty when the URL names no
/// other rendition.
pub fn smaller_urls(url: &str) -> impl Iterator<Item = String> {
    let renditions = if url.starts_with("https://static-cdn.jtvnw.net/") {
        vec![("/2.0", "/1.0"), ("/default/", "/static/")]
    } else if url.starts_with("https://cdn.7tv.app/") {
        vec![("/2x.webp", "/1x.webp"), ("/2x.webp", "/2x_static.webp")]
    } else if url.starts_with("https://cdn.betterttv.net/") {
        vec![("/2x.webp", "/1x.webp"), ("/2x.webp", "/static/2x.webp")]
    } else if url.starts_with("https://cdn.frankerfacez.com/") {
        vec![("/animated/2", "/animated/1"), ("/animated/", "/")]
    } else {
        Vec::new()
    };
    renditions
        .into_iter()
        .filter(|(from, _)| url.contains(from))
        .map(|(from, to)| url.replacen(from, to, 1))
}

/// An emote's picture, as the window draws it.
pub(super) fn picture(image: &ImageKey, code: &str, source: EmoteSource) -> EmotePicture {
    EmotePicture {
        image: image.id(),
        code: code.to_owned(),
        source,
    }
}

/// Builds the display segments for one message.
///
/// `twitch` is `(byte_start, byte_end, emote_id)` ranges into `text`, sorted
/// and non-overlapping (the caller converted UTF-16 ranges already).
/// `reply_display_name` strips one leading `@Name ` web clients prepend to
/// reply bodies (the raw `text` keeps it for search).
#[must_use]
#[allow(clippy::too_many_arguments)]
pub fn build_segments(
    text: &str,
    twitch: &[(usize, usize, TwitchEmoteId)],
    reply_display_name: Option<&str>,
    room: &RoomEmotes,
    global: &GlobalEmotes,
    personal: Option<&EmoteMap>,
    third_party_on: bool,
) -> Vec<ChatSegment> {
    let mut segments: Vec<ChatSegment> = Vec::new();
    let mut cursor = 0usize;
    let mut first_run = true;
    for (start, end, id) in twitch {
        let (start, end) = (*start, *end);
        if start < cursor || end > text.len() || start > end {
            continue;
        }
        if cursor < start {
            push_text_run(
                &mut segments,
                &text[cursor..start],
                first_run.then_some(reply_display_name).flatten(),
                room,
                global,
                personal,
                third_party_on,
            );
            first_run = false;
        }
        let code = &text[start..end];
        let image = ImageKey::TwitchEmote(id.clone());
        segments.push(ChatSegment::Emote {
            picture: picture(&image, code, EmoteSource::Twitch),
            zero_width: false,
        });
        cursor = end;
    }
    if cursor < text.len() {
        push_text_run(
            &mut segments,
            &text[cursor..],
            first_run.then_some(reply_display_name).flatten(),
            room,
            global,
            personal,
            third_party_on,
        );
    }
    if segments.is_empty() {
        segments.push(ChatSegment::Text(String::new()));
    }
    segments
}

/// Appends plain text, coalescing into a trailing text segment.
fn push_text(segments: &mut Vec<ChatSegment>, text: &str) {
    if text.is_empty() {
        return;
    }
    if let Some(ChatSegment::Text(existing)) = segments.last_mut() {
        existing.push_str(text);
    } else {
        segments.push(ChatSegment::Text(text.to_owned()));
    }
}

/// Splits one text run on whitespace, classifying each token: a third-party
/// emote code when one resolves, else a mention or a link where it plainly
/// is one; everything else stays text (coalesced).
#[allow(clippy::too_many_arguments)]
fn push_text_run(
    segments: &mut Vec<ChatSegment>,
    run: &str,
    strip_mention: Option<&str>,
    room: &RoomEmotes,
    global: &GlobalEmotes,
    personal: Option<&EmoteMap>,
    third_party_on: bool,
) {
    let run = match strip_mention {
        Some(name) if !name.is_empty() => run
            .strip_prefix('@')
            .and_then(|run| run.strip_prefix(name)?.strip_prefix(' '))
            .unwrap_or(run),
        _ => run,
    };
    let mut rest = run;
    while !rest.is_empty() {
        // The whitespace separator itself is text.
        let ws_len = rest.len() - rest.trim_start().len();
        if ws_len > 0 {
            push_text(segments, &rest[..ws_len]);
            rest = &rest[ws_len..];
            continue;
        }
        let token_len = rest.find(char::is_whitespace).unwrap_or(rest.len());
        let token = &rest[..token_len];
        rest = &rest[token_len..];
        if third_party_on && let Some(effects) = bttv_modifier(token) {
            segments.push(ChatSegment::Modifier {
                code: token.to_owned(),
                effects,
                picture: None,
                before: true,
            });
            continue;
        }
        let third_party = third_party_on
            .then(|| resolve_third_party(token, room, global, personal))
            .flatten();
        if let Some(def) = third_party {
            let source = EmoteSource::ThirdParty(def.provider);
            let picture = picture(&def.image, token, source);
            // FFZ effect modifiers (`ffzX`, `ffzY`, `ffzW`, `ffzCursed`, …)
            // are told apart from emotes.
            if def.zero_width && def.modifier_flags != 0 {
                segments.push(ChatSegment::Modifier {
                    code: token.to_owned(),
                    effects: def.modifier_flags,
                    picture: Some(picture),
                    before: false,
                });
            } else {
                segments.push(ChatSegment::Emote {
                    picture,
                    zero_width: def.zero_width,
                });
            }
        } else if let Some((before, address, after)) = super::address::split(token) {
            push_text(segments, before);
            segments.push(ChatSegment::Link {
                address: address.to_owned(),
            });
            push_text(segments, after);
        } else if let Some((name, after)) = mention_parts(token) {
            segments.push(ChatSegment::Mention {
                login: name.to_lowercase(),
                display_name: name.to_owned(),
            });
            push_text(segments, after);
        } else {
            push_text(segments, token);
        }
    }
}

/// The effect of one of BTTV's prefix modifiers, which its client reads from
/// the message itself (`src/modules/chat/index.js`).
fn bttv_modifier(token: &str) -> Option<u32> {
    Some(match token {
        "w!" => FFZ_EFFECT_GROW_X,
        "h!" => FFZ_EFFECT_FLIP_X,
        "v!" => FFZ_EFFECT_FLIP_Y,
        "c!" => FFZ_EFFECT_CURSED,
        "s!" => FFZ_EFFECT_SHAKE,
        "l!" => BTTV_EFFECT_ROTATE_LEFT,
        "r!" => BTTV_EFFECT_ROTATE_RIGHT,
        "p!" => BTTV_EFFECT_PARTY,
        "z!" => BTTV_EFFECT_ZERO_SPACE,
        _ => return None,
    })
}

/// The name of an `@name` token, and the punctuation after it.
fn mention_parts(token: &str) -> Option<(&str, &str)> {
    let rest = token.strip_prefix('@')?;
    let name = rest.trim_end_matches(['.', ',', '!', '?', ':', ';']);
    if name.is_empty() || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
        return None;
    }
    Some((name, &rest[name.len()..]))
}

/// Byte cap on one provider set response (7TV sets run to megabytes).
const SET_FETCH_LIMIT: usize = 8 * 1024 * 1024;

/// 7TV v4 GraphQL (the current public API; the v3 REST API is maintenance
/// mode). Public emote reads need no auth.
const SEVEN_TV_GQL_URL: &str = "https://api.7tv.app/v4/gql";
const SEVEN_TV_SET_MAX_PAGES: usize = 8;
/// A set comes with its first page of emotes. It has 1000 slots at most today,
/// so that is all of it; `SetPage` reads the rest of a larger one. The pictures
/// are left out: they are nine tenths of the answer, and `seven_tv_picture`
/// knows where they are.
const SEVEN_TV_SETS: &str = r"
query GlobalSet($page: Int = 1) { emoteSets { global { ...Page } } }

query ChannelSet($channel: String!, $page: Int = 1) {
  users { userByConnection(platform: TWITCH, platformId: $channel) { style { activeEmoteSet { ...Page } } } }
}

query SetPage($id: Id!, $page: Int = 1) { emoteSets { emoteSet(id: $id) { ...Page } } }

fragment Page on EmoteSet {
  id
  emotes(page: $page, perPage: 1000) {
    totalCount
    items {
      alias
      flags { zeroWidth }
      emote { id defaultName imagesPending flags { animated defaultZeroWidth } }
    }
  }
}";
const SEVEN_TV_GLOBAL_SET: Operation = Operation::written("GlobalSet", SEVEN_TV_SETS);
const SEVEN_TV_CHANNEL_SET: Operation = Operation::written("ChannelSet", SEVEN_TV_SETS);
const SEVEN_TV_SET_PAGE: Operation = Operation::written("SetPage", SEVEN_TV_SETS);
const SEVEN_TV_OWN_SETS: Operation = Operation::written(
    "OwnSets",
    r"query OwnSets($platformId: String!) {
  users {
    userByConnection(platform: TWITCH, platformId: $platformId) {
      emoteSets { id kind }
      personalEmoteSet { id }
    }
  }
}",
);

/// The directory provider set payloads are cached in.
fn sets_dir() -> Option<PathBuf> {
    Some(
        dirs::data_local_dir()?
            .join(crate::config::APP_ID)
            .join("emotes")
            .join("sets"),
    )
}

fn set_path(key: &str) -> Option<PathBuf> {
    Some(sets_dir()?.join(format!("{key}.json")))
}

/// Reads one stored payload: `(fetched_at_ms, body)`.
async fn read_cached_set(key: &str) -> Option<(i64, Value)> {
    let bytes = compio::fs::read(set_path(key)?).await.ok()?;
    let wrapper: Value = sonic_rs::from_slice(&bytes).ok()?;
    let payload = wrapper["payload"].clone();
    (!payload.is_null()).then_some((wrapper["fetched_at_ms"].as_i64()?, payload))
}

/// Writes one set payload with its fetched-at stamp.
async fn write_cached_set(key: &str, body: &Value) {
    let Some(path) = set_path(key) else {
        return;
    };
    if let Some(dir) = path.parent()
        && let Err(error) = compio::fs::create_dir_all(dir).await
    {
        tracing::info!(target: "chat", "could not create emote set cache {dir:?}: {error}");
        return;
    }
    let wrapper = sonic_rs::json!({
        "fetched_at_ms": crate::time::now_ms(),
        "payload": body,
    });
    let Ok(bytes) = sonic_rs::to_vec(&wrapper) else {
        return;
    };
    if let Err(error) = compio::fs::write(&path, bytes).await.0 {
        tracing::info!(target: "chat", "could not cache emote set {key}: {error}");
    }
}

/// One JSON GET: `None` when it failed, an empty object when the provider has
/// nothing under that name.
async fn fetch_json(client: &Client, url: &str) -> Option<Value> {
    match crate::gql::fetch_bytes(client, url, SET_FETCH_LIMIT).await {
        Ok(bytes) => sonic_rs::from_slice(&bytes).ok(),
        Err(GqlError::Status(status)) if status == crate::http::StatusCode::NOT_FOUND => {
            Some(sonic_rs::json!({}))
        }
        Err(error) => {
            tracing::info!(target: "chat", "{url}: {error}");
            None
        }
    }
}

fn bttv_channel_url(channel: u64) -> String {
    format!("https://api.betterttv.net/3/cached/users/twitch/{channel}")
}

/// The name a set is stored under. Personal sets are not stored.
fn stored_name(key: &SetKey) -> Option<String> {
    let (provider, scope) = match key {
        SetKey::Global(provider) => (provider, "global".to_owned()),
        SetKey::Room(channel, provider) => (provider, channel.to_string()),
        SetKey::Personal(_) => return None,
    };
    Some(match provider {
        Provider::SevenTv => format!("7tv5-{scope}"),
        Provider::Bttv => format!("bttv-{scope}"),
        Provider::Ffz => format!("ffz-{scope}"),
    })
}

/// The set as it was when it was last fetched, from the disk.
pub(super) async fn stored_set(key: &SetKey) -> Option<EmoteSet> {
    let (_, body) = read_cached_set(&stored_name(key)?).await?;
    Some(parse_set(key, &body))
}

/// Fetches a set from its provider and stores it. `None` when that failed.
pub(super) async fn fetch_set(client: &Client, key: &SetKey) -> Option<EmoteSet> {
    let body = match key {
        SetKey::Global(Provider::SevenTv) => fetch_seven_tv_global_set(client).await,
        SetKey::Global(Provider::Bttv) => {
            fetch_json(client, "https://api.betterttv.net/3/cached/emotes/global").await
        }
        SetKey::Global(Provider::Ffz) => {
            fetch_json(client, "https://api.frankerfacez.com/v1/set/global").await
        }
        SetKey::Room(channel, Provider::SevenTv) => {
            fetch_seven_tv_channel_set(client, *channel).await
        }
        SetKey::Room(channel, Provider::Bttv) => {
            fetch_json(client, &bttv_channel_url(*channel)).await
        }
        SetKey::Room(channel, Provider::Ffz) => {
            let url = format!("https://api.frankerfacez.com/v1/room/id/{channel}");
            fetch_json(client, &url).await
        }
        SetKey::Personal(id) => fetch_seven_tv_set(client, id).await,
    }?;
    if let Some(name) = stored_name(key) {
        write_cached_set(&name, &body).await;
    }
    Some(parse_set(key, &body))
}

fn parse_set(key: &SetKey, body: &Value) -> EmoteSet {
    let emotes = match key {
        SetKey::Global(Provider::SevenTv)
        | SetKey::Room(_, Provider::SevenTv)
        | SetKey::Personal(_) => {
            return EmoteSet {
                emotes: parse_seven_tv_set(body),
                seven_tv_id: body["id"].as_str().map(Arc::from),
                supporters: HashMap::new(),
            };
        }
        SetKey::Global(Provider::Ffz) => {
            return EmoteSet {
                emotes: parse_ffz_global(body),
                seven_tv_id: None,
                supporters: parse_ffz_supporters(body),
            };
        }
        SetKey::Global(Provider::Bttv) => parse_bttv_list(body),
        SetKey::Room(_, Provider::Bttv) => parse_bttv_channel(body),
        SetKey::Room(_, Provider::Ffz) => parse_ffz_room(body),
    };
    EmoteSet {
        emotes,
        ..EmoteSet::default()
    }
}

/// A stored payload up to an hour old, else what `fetch` answers, else the
/// stored one whatever its age.
pub(super) async fn load_hourly<Fut>(key: &str, fetch: Fut) -> Option<Value>
where
    Fut: Future<Output = Option<Value>>,
{
    const TTL_MS: i64 = 3_600_000;

    let stored = read_cached_set(key).await;
    if let Some((fetched_at, body)) = &stored
        && crate::time::now_ms() - fetched_at < TTL_MS
    {
        return Some(body.clone());
    }
    if let Some(body) = fetch.await {
        write_cached_set(key, &body).await;
        return Some(body);
    }
    tracing::info!(target: "chat", "{key} unavailable; using the stored copy if there is one");
    stored.map(|(_, body)| body)
}

/// One request to 7TV's v4 GraphQL endpoint, returning the `data` payload.
pub(super) async fn ask_seven_tv(client: &Client, body: &Value) -> Option<Value> {
    let answer = query::post(
        client,
        SEVEN_TV_GQL_URL,
        &[("User-Agent", "Siphon")],
        body,
        SET_FETCH_LIMIT,
        Replay::Safe,
    );
    let data = answer
        .await
        .and_then(|answer| query::answer_data(&sonic_rs::from_slice(&answer)?));
    data.inspect_err(|error| tracing::info!(target: "chat", "7TV: {error}"))
        .ok()
}

/// Where 7TV keeps the 2x picture of an emote, moving if the emote moves.
fn seven_tv_picture(emote: &str) -> String {
    format!("https://cdn.7tv.app/emote/{emote}/2x.webp")
}

/// One emote of a set as it is stored. The set's alias, or else the emote's own
/// name, is the chat code. `None` for one whose pictures 7TV is still making.
fn stored_seven_tv_emote(item: &Value) -> Option<Value> {
    let emote = &item["emote"];
    if emote["imagesPending"].as_bool() == Some(true) {
        return None;
    }
    let code = item["alias"]
        .as_str()
        .filter(|alias| !alias.is_empty())
        .or_else(|| emote["defaultName"].as_str())?;
    let set = |flag: &Value| flag.as_bool().unwrap_or(false);
    Some(sonic_rs::json!({
        "name": code,
        "url": seven_tv_picture(emote["id"].as_str()?),
        "animated": set(&emote["flags"]["animated"]),
        "zero_width": set(&item["flags"]["zeroWidth"]) || set(&emote["flags"]["defaultZeroWidth"]),
    }))
}

/// Reads the rest of a 7TV set whose first page is here, into the compact
/// payload (`{id, emotes: [{name, url, animated, zero_width}]}`) that the disk
/// stores and `parse_seven_tv_set` reads.
async fn whole_seven_tv_set(client: &Client, first: &Value) -> Option<Value> {
    if first.is_null() {
        return Some(sonic_rs::json!({}));
    }
    let id = first["id"].as_str()?;
    let total = first["emotes"]["totalCount"].as_u64().unwrap_or(0);
    let mut items = first["emotes"]["items"].as_array()?.to_vec();
    for page in 2..=SEVEN_TV_SET_MAX_PAGES {
        if items.len() as u64 >= total {
            break;
        }
        let body = SEVEN_TV_SET_PAGE.body(&sonic_rs::json!({ "id": id, "page": page }));
        let data = ask_seven_tv(client, &body).await?;
        let more = data["emoteSets"]["emoteSet"]["emotes"]["items"].as_array()?;
        if more.is_empty() {
            break;
        }
        items.extend(more.iter().cloned());
    }
    if (items.len() as u64) < total {
        tracing::info!(target: "chat", "7TV set {id}: read {} of {total} emotes", items.len());
    }
    let emotes: Vec<Value> = items.iter().filter_map(stored_seven_tv_emote).collect();
    Some(sonic_rs::json!({ "id": id, "emotes": emotes }))
}

async fn fetch_seven_tv_set(client: &Client, id: &str) -> Option<Value> {
    let body = SEVEN_TV_SET_PAGE.body(&sonic_rs::json!({ "id": id }));
    let data = ask_seven_tv(client, &body).await?;
    whole_seven_tv_set(client, &data["emoteSets"]["emoteSet"]).await
}

async fn fetch_seven_tv_global_set(client: &Client) -> Option<Value> {
    let body = SEVEN_TV_GLOBAL_SET.body(&sonic_rs::json!({}));
    let data = ask_seven_tv(client, &body).await?;
    whole_seven_tv_set(client, &data["emoteSets"]["global"]).await
}

/// The set a Twitch channel uses; an empty one without 7TV.
async fn fetch_seven_tv_channel_set(client: &Client, channel: u64) -> Option<Value> {
    let body = SEVEN_TV_CHANNEL_SET.body(&sonic_rs::json!({ "channel": channel.to_string() }));
    let data = ask_seven_tv(client, &body).await?;
    let user = &data["users"]["userByConnection"];
    whole_seven_tv_set(client, &user["style"]["activeEmoteSet"]).await
}

/// Prefixes a CDN-relative URL (`//cdn…/x`) into an absolute one.
fn absolute_url(url: &str) -> String {
    url.strip_prefix("//")
        .map_or_else(|| url.to_owned(), |rest| format!("https://{rest}"))
}

/// Parses the normalized 7TV set payload cached/fetched by the v4 loader:
/// `{id, emotes: [{name, url, animated, zero_width}]}` keyed by code.
#[must_use]
pub fn parse_seven_tv_set(value: &Value) -> EmoteMap {
    let mut out = HashMap::new();
    let Some(emotes) = value["emotes"].as_array() else {
        return out;
    };
    for entry in emotes {
        let (Some(code), Some(url)) = (entry["name"].as_str(), entry["url"].as_str()) else {
            continue;
        };
        out.insert(
            code.into(),
            EmoteDef {
                provider: Provider::SevenTv,
                image: url.into(),
                animated: entry["animated"].as_bool().unwrap_or(false),
                zero_width: entry["zero_width"].as_bool().unwrap_or(false),
                modifier_flags: 0,
            },
        );
    }
    out
}

/// Finds a Twitch account's 7TV personal emote-set ids (v4 `kind: PERSONAL`).
/// Used for our own account at login; other chatters arrive through
/// `EventAPI` `entitlement.*` events. `None` when the account has no 7TV user.
pub async fn fetch_seven_tv_personal_set_ids(
    client: &Client,
    twitch_id: u64,
) -> Option<Vec<String>> {
    let body = SEVEN_TV_OWN_SETS.body(&sonic_rs::json!({ "platformId": twitch_id.to_string() }));
    let data = ask_seven_tv(client, &body).await?;
    let user = &data["users"]["userByConnection"];
    if user.is_null() {
        return None;
    }
    let mut ids = Vec::new();
    if let Some(sets) = user["emoteSets"].as_array() {
        for set in sets {
            if set["kind"].as_str() == Some("PERSONAL")
                && let Some(id) = set["id"].as_str()
            {
                ids.push(id.to_owned());
            }
        }
    }
    if let Some(id) = user["personalEmoteSet"]["id"].as_str() {
        ids.push(id.to_owned());
    }
    ids.sort();
    ids.dedup();
    Some(ids)
}

/// Parses a channel's BTTV emotes, its own and those shared with it.
fn parse_bttv_channel(body: &Value) -> EmoteMap {
    let mut emotes = parse_bttv_list(&body["channelEmotes"]);
    emotes.extend(parse_bttv_list(&body["sharedEmotes"]));
    emotes
}

/// Parses a BTTV emote list (`[{id, code, animated, …}]`) keyed by code.
#[must_use]
pub fn parse_bttv_list(value: &Value) -> EmoteMap {
    let mut out = HashMap::new();
    let Some(emotes) = value.as_array() else {
        return out;
    };
    for entry in emotes {
        let (Some(code), Some(id)) = (entry["code"].as_str(), entry["id"].as_str()) else {
            continue;
        };
        let animated = entry["animated"].as_bool().unwrap_or(false);
        let zero_width = entry["modifier"].as_bool() == Some(true)
            || entry["modifiers"]
                .as_array()
                .is_some_and(|list| !list.is_empty());
        out.insert(
            code.into(),
            EmoteDef {
                provider: Provider::Bttv,
                image: format!("https://cdn.betterttv.net/emote/{id}/2x.webp").into(),
                animated,
                zero_width,
                modifier_flags: 0,
            },
        );
    }
    out
}

/// Parses one FFZ emote list (`[{id, name, animated, modifier, urls}]`).
fn parse_ffz_list(value: &Value) -> EmoteMap {
    let mut out = HashMap::new();
    let Some(emotes) = value.as_array() else {
        return out;
    };
    for entry in emotes {
        let Some(code) = entry["name"].as_str() else {
            continue;
        };
        // `animated` is an object of URLs by scale, present only for an
        // animation; `urls` are its stills.
        let animation = entry["animated"]["2"]
            .as_str()
            .or_else(|| entry["animated"]["1"].as_str());
        let urls = &entry["urls"];
        let Some(url) = urls["2"].as_str().or_else(|| urls["1"].as_str()) else {
            continue;
        };
        let zero_width = entry["modifier"].as_bool() == Some(true)
            || entry["is_modifier"].as_bool() == Some(true);
        let modifier_flags = entry["modifier_flags"]
            .as_u64()
            .and_then(|flags| u32::try_from(flags).ok())
            .unwrap_or(0);
        out.insert(
            code.into(),
            EmoteDef {
                provider: Provider::Ffz,
                image: absolute_url(animation.unwrap_or(url)).into(),
                animated: animation.is_some(),
                zero_width,
                modifier_flags,
            },
        );
    }
    out
}

/// Parses the FFZ global sets: `{default_sets: [ids], sets: {id: {emoticons}}}`.
/// Only the `default_sets` ids are available to every user; sets listed under
/// the payload's `users` map are restricted to specific channels (the API
/// docs ask clients that cannot enforce that to leave them out entirely).
#[must_use]
pub fn parse_ffz_global(value: &Value) -> EmoteMap {
    let mut out = HashMap::new();
    let defaults: Vec<String> = value["default_sets"]
        .as_array()
        .map_or_else(Vec::new, |list| {
            list.iter()
                .filter_map(|id| {
                    id.as_str()
                        .map(str::to_owned)
                        .or_else(|| id.as_u64().map(|id| id.to_string()))
                })
                .collect()
        });
    if let Some(sets) = value["sets"].as_object() {
        for (id, set) in sets {
            if defaults.iter().any(|default| default == id) {
                out.extend(parse_ffz_list(&set["emoticons"]));
            }
        }
    }
    out
}

/// The sets the global payload's `users` map (`{set id: [logins]}`) restricts
/// to FFZ supporters, merged per login.
#[must_use]
pub fn parse_ffz_supporters(value: &Value) -> HashMap<String, EmoteMap> {
    let mut out: HashMap<String, EmoteMap> = HashMap::new();
    let Some(users) = value["users"].as_object() else {
        return out;
    };
    for (set_id, logins) in users {
        let (Some(set), Some(logins)) = (
            value["sets"]
                .as_object()
                .and_then(|sets| sets.iter().find(|(id, _)| *id == set_id)),
            logins.as_array(),
        ) else {
            continue;
        };
        let emotes = parse_ffz_list(&set.1["emoticons"]);
        for login in logins.iter().filter_map(|login| login.as_str()) {
            out.entry(login.to_owned())
                .or_default()
                .extend(emotes.iter().map(|(code, def)| (code.clone(), def.clone())));
        }
    }
    out
}

/// Parses an FFZ room payload (`{sets: {<id>: {emoticons: […]}}}`): every
/// set the room lists, merged by code.
#[must_use]
pub fn parse_ffz_room(value: &Value) -> EmoteMap {
    let mut out = HashMap::new();
    if let Some(sets) = value["sets"].as_object() {
        for (_, set) in sets {
            out.extend(parse_ffz_list(&set["emoticons"]));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use siphon_shared::riffle::ChatSegment;
    use siphon_shared::riffle::PictureId;

    use super::*;

    fn id(url: &str) -> PictureId {
        ImageKey::from(url).id()
    }

    #[test]
    fn an_animation_over_the_cap_falls_back_to_a_smaller_one_then_a_still() {
        for (animated, smaller, still) in [
            (
                ImageKey::TwitchEmote(TwitchEmoteId::Number(25)).to_string(),
                "https://static-cdn.jtvnw.net/emoticons/v2/25/default/light/1.0",
                "https://static-cdn.jtvnw.net/emoticons/v2/25/static/light/2.0",
            ),
            (
                "https://cdn.7tv.app/emote/A/2x.webp".to_owned(),
                "https://cdn.7tv.app/emote/A/1x.webp",
                "https://cdn.7tv.app/emote/A/2x_static.webp",
            ),
            (
                "https://cdn.betterttv.net/emote/a/2x.webp".to_owned(),
                "https://cdn.betterttv.net/emote/a/1x.webp",
                "https://cdn.betterttv.net/emote/a/static/2x.webp",
            ),
            (
                "https://cdn.frankerfacez.com/emote/9/animated/2".to_owned(),
                "https://cdn.frankerfacez.com/emote/9/animated/1",
                "https://cdn.frankerfacez.com/emote/9/2",
            ),
        ] {
            assert!(smaller_urls(&animated).eq([smaller, still]));
        }
        assert_eq!(
            smaller_urls("https://cdn.frankerfacez.com/emote/9/2").count(),
            0
        );
    }

    #[test]
    fn ffz_supporter_sets_are_merged_per_login() {
        let body: Value = sonic_rs::from_str(
            r#"{"default_sets":[1],"users":{"2":["ann"],"3":["ann","bo"]},"sets":{
                "2":{"emoticons":[{"name":"a","urls":{"2":"u/2"}}]},
                "3":{"emoticons":[{"name":"b","urls":{"2":"u/3"}}]}}}"#,
        )
        .expect("the fixture is JSON");
        let supporters = parse_ffz_supporters(&body);
        assert_eq!(supporters["ann"].len(), 2);
        assert!(supporters["bo"].contains_key("b"));
        assert!(parse_ffz_global(&body).is_empty());
    }

    #[test]
    fn an_ffz_animation_is_read_from_its_url_object() {
        let list: Value = sonic_rs::from_str(
            r#"[{"name":"wave","urls":{"2":"https://cdn.frankerfacez.com/emote/9/2"},
                "animated":{"2":"https://cdn.frankerfacez.com/emote/9/animated/2"}}]"#,
        )
        .expect("the fixture is JSON");
        let emote = &parse_ffz_list(&list)["wave"];
        assert!(emote.animated);
        assert_eq!(
            emote.image,
            "https://cdn.frankerfacez.com/emote/9/animated/2".into()
        );
    }

    fn text_of(segments: &[ChatSegment]) -> String {
        segments
            .iter()
            .map(|segment| match segment {
                ChatSegment::Text(text) => text.clone(),
                ChatSegment::Emote { picture, .. }
                | ChatSegment::GiantEmote(picture)
                | ChatSegment::Cheer { picture, .. } => picture.code.clone(),
                ChatSegment::Modifier { code, .. } => code.clone(),
                ChatSegment::Mention { display_name, .. } => format!("@{display_name}"),
                ChatSegment::Link { address } => address.clone(),
            })
            .collect()
    }

    #[test]
    fn twitch_ranges_become_emote_segments_once_the_image_lands() {
        let text = "hi Kappa bye";
        let ranges = [(3, 8, TwitchEmoteId::Number(25))];
        let segments = build_segments(
            text,
            &ranges,
            None,
            &RoomEmotes::default(),
            &GlobalEmotes::default(),
            None,
            true,
        );
        assert!(matches!(
            &segments[1],
            ChatSegment::Emote { picture, .. } if picture.code == "Kappa"
                && picture.image == ImageKey::TwitchEmote(TwitchEmoteId::Number(25)).id()
        ));
        assert_eq!(text_of(&segments), text);
    }

    #[test]
    fn a_reply_leading_mention_is_stripped_for_display() {
        let segments = build_segments(
            "@Bob hello there",
            &[],
            Some("Bob"),
            &RoomEmotes::default(),
            &GlobalEmotes::default(),
            None,
            true,
        );
        assert_eq!(text_of(&segments), "hello there");
    }

    #[test]
    fn mentions_and_links_are_classified() {
        let text = "hey @Alice, see https://Example.com/x, ok";
        let segments = build_segments(
            text,
            &[],
            None,
            &RoomEmotes::default(),
            &GlobalEmotes::default(),
            None,
            true,
        );
        assert!(segments.iter().any(|segment| matches!(
            segment,
            ChatSegment::Mention { login, .. } if login == "alice"
        )));
        assert!(segments.iter().any(|segment| matches!(
            segment,
            ChatSegment::Link { address } if address == "https://Example.com/x"
        )));
        assert_eq!(text_of(&segments), text, "nothing typed is lost");
    }

    fn def(code: &str, url: &str) -> (Arc<str>, EmoteDef) {
        let def = EmoteDef {
            provider: Provider::SevenTv,
            image: url.into(),
            animated: false,
            zero_width: false,
            modifier_flags: 0,
        };
        (code.into(), def)
    }

    fn sets(emotes: impl IntoIterator<Item = (Provider, (Arc<str>, EmoteDef))>) -> ProviderSets {
        let mut by_provider: HashMap<Provider, EmoteMap> = HashMap::new();
        for (provider, (code, def)) in emotes {
            by_provider.entry(provider).or_default().insert(code, def);
        }
        let mut sets = ProviderSets::default();
        for (provider, emotes) in by_provider {
            sets.replace(provider, emotes, false);
        }
        sets
    }

    fn room(emotes: impl IntoIterator<Item = (Provider, (Arc<str>, EmoteDef))>) -> RoomEmotes {
        RoomEmotes {
            sets: sets(emotes),
            ..RoomEmotes::default()
        }
    }

    #[test]
    fn third_party_resolution_follows_the_fixed_priority() {
        let mut room = room([
            (Provider::Ffz, def("X", "ffz-channel")),
            (Provider::Bttv, def("X", "bttv-channel")),
            (Provider::SevenTv, def("X", "7tv-channel")),
        ]);
        let mut global = GlobalEmotes {
            sets: sets([
                (Provider::Ffz, def("X", "ffz-global")),
                (Provider::Bttv, def("X", "bttv-global")),
                (Provider::SevenTv, def("X", "7tv-global")),
            ]),
            ..GlobalEmotes::default()
        };
        let personal = HashMap::from([def("X", "personal")]);
        let url = |room: &RoomEmotes, global: &GlobalEmotes, personal| {
            resolve_third_party("X", room, global, personal).map(|def| def.image.to_string())
        };
        assert_eq!(
            url(&room, &global, Some(&personal)).as_deref(),
            Some("personal")
        );
        for (provider, expected) in [
            (Provider::Ffz, "ffz-channel"),
            (Provider::Bttv, "bttv-channel"),
            (Provider::SevenTv, "7tv-channel"),
        ] {
            assert_eq!(url(&room, &global, None).as_deref(), Some(expected));
            room.sets.replace(provider, HashMap::new(), false);
        }
        for (provider, expected) in [
            (Provider::Ffz, "ffz-global"),
            (Provider::Bttv, "bttv-global"),
            (Provider::SevenTv, "7tv-global"),
        ] {
            assert_eq!(url(&room, &global, None).as_deref(), Some(expected));
            global.sets.replace(provider, HashMap::new(), false);
        }
        assert_eq!(url(&room, &global, None), None);
    }

    #[test]
    fn a_set_change_counts_from_the_providers_last_answer() {
        let set = |codes: &[&str]| -> EmoteMap {
            codes.iter().map(|code| def(code, "picture")).collect()
        };
        let mut sets = ProviderSets::default();
        let nothing = SetChange::default();
        let provider = Provider::SevenTv;
        let mut told = |codes, fetched| sets.replace(provider, set(codes), fetched).told;
        assert_eq!(told(&["old"], false), nothing);
        assert_eq!(told(&["A", "B"], true), nothing);
        assert_eq!(
            told(&["B", "D", "C"], true),
            SetChange {
                added: vec!["C".to_owned(), "D".to_owned()],
                removed: vec!["A".to_owned()],
            }
        );
    }

    /// The same set comes from the disk and then from the network, and only
    /// what differs is worth sending messages for again.
    #[test]
    fn only_codes_that_stand_for_something_else_are_redrawn() {
        let mut sets = ProviderSets::default();
        let mut redrawn = |emotes: [(&str, &str); 2]| {
            let emotes = emotes.map(|(code, url)| def(code, url)).into();
            let replaced = sets.replace(Provider::SevenTv, emotes, false);
            let mut codes: Vec<_> = replaced.redrawn.iter().map(ToString::to_string).collect();
            codes.sort_unstable();
            codes
        };
        assert_eq!(redrawn([("A", "a"), ("B", "b")]), ["A", "B"]);
        assert_eq!(redrawn([("A", "a"), ("B", "b")]), [""; 0]);
        assert_eq!(redrawn([("B", "other"), ("C", "c")]), ["A", "B", "C"]);
    }

    #[test]
    fn a_seven_tv_emote_goes_by_its_alias_and_waits_for_its_pictures() {
        let stored = |alias: &str, zero_width: bool, pending: bool| {
            let item = sonic_rs::json!({
                "alias": alias,
                "flags": { "zeroWidth": zero_width },
                "emote": {
                    "id": "E1",
                    "defaultName": "plain",
                    "imagesPending": pending,
                    "flags": { "animated": true, "defaultZeroWidth": false },
                },
            });
            let entry = stored_seven_tv_emote(&item)?;
            let set = parse_seven_tv_set(&sonic_rs::json!({ "emotes": [entry] }));
            set.into_iter().next()
        };
        let (code, def) = stored("wide", true, false).expect("an emote");
        assert_eq!(&*code, "wide");
        assert_eq!(def.image, "https://cdn.7tv.app/emote/E1/2x.webp".into());
        assert!(def.animated && def.zero_width);
        let (code, def) = stored("", false, false).expect("an emote");
        assert_eq!(&*code, "plain");
        assert!(!def.zero_width);
        assert!(stored("wide", false, true).is_none());
    }

    #[test]
    fn personal_entitlements_merge_across_owners_and_revoke_one() {
        let mut personal = PersonalEmotes::default();
        let (affected, needs_load) = personal.add_entitlement(10, "SET");
        assert_eq!(affected, vec![10]);
        assert!(needs_load);
        let (affected, needs_load) = personal.add_entitlement(20, "SET");
        assert_eq!(affected, vec![20]);
        assert!(needs_load, "asked for until it has loaded");

        let mut map = HashMap::new();
        map.extend([def("X", "https://cdn/x.webp")]);
        let owners = personal.set_loaded("SET", map);
        assert_eq!(owners.len(), 2);
        assert_eq!(personal.add_entitlement(20, "SET"), (vec![], false));
        assert_eq!(
            personal.for_owner(10).expect("owner 10")["X"].image,
            "https://cdn/x.webp".into()
        );
        assert_eq!(
            personal.for_owner(20).expect("owner 20")["X"].image,
            "https://cdn/x.webp".into()
        );

        assert_eq!(personal.remove_entitlement(10, "SET"), Some(10));
        assert!(personal.for_owner(10).is_none());
        assert!(personal.for_owner(20).is_some());
        assert!(personal.has_set("SET"));

        assert_eq!(personal.remove_entitlement(20, "SET"), Some(20));
        assert!(!personal.has_set("SET"));
        assert!(personal.for_owner(20).is_none());
    }

    #[test]
    fn personal_sets_evict_the_oldest_but_never_ours() {
        let mut personal = PersonalEmotes::new(NonZeroU64::new(1));
        for owner in 1..=u64::try_from(PersonalEmotes::MAX_SETS).expect("small") {
            personal.add_entitlement(owner, &format!("SET-{owner}"));
        }
        let (affected, _) = personal.add_entitlement(9_999, "NEW");
        assert_eq!(affected, [9_999, 2]);
        assert_eq!(personal.by_set.len(), PersonalEmotes::MAX_SETS);
        assert!(personal.has_set("SET-1"));
        assert!(!personal.has_set("SET-2"));
        assert!(!personal.by_owner.contains_key(&2));
        assert!(personal.has_set("NEW"));
    }

    #[test]
    fn third_party_tokens_become_segments_and_zero_width_stacks() {
        let mut zw = def("zw", "https://cdn/zw.webp");
        zw.1.zero_width = true;
        let room = room([
            (Provider::SevenTv, def("wide", "https://cdn/wide.webp")),
            (Provider::SevenTv, zw),
        ]);
        let segments = build_segments(
            "wide zw done",
            &[],
            None,
            &room,
            &GlobalEmotes::default(),
            None,
            true,
        );
        // Kept in the order typed, the zero-width one only marked.
        assert!(matches!(
            &segments[0],
            ChatSegment::Emote { picture, zero_width: false } if picture.image == id("https://cdn/wide.webp")
        ));
        assert!(matches!(
            &segments[2],
            ChatSegment::Emote { picture, zero_width: true } if picture.image == id("https://cdn/zw.webp")
        ));
        assert_eq!(text_of(&segments), "wide zw done");
        // Off means no third-party segments at all (Twitch ranges unaffected).
        let off = build_segments(
            "wide zw done",
            &[],
            None,
            &room,
            &GlobalEmotes::default(),
            None,
            false,
        );
        assert_eq!(off, [ChatSegment::Text("wide zw done".to_owned())]);
    }

    #[test]
    fn ffz_modifier_flags_parse_and_apply_to_the_target() {
        let body: Value = sonic_rs::from_str(
            r#"[{"id":720508,"name":"ffzX","animated":false,"modifier":true,
                "modifier_flags":3,"urls":{"1":"//cdn/ffzx/1","2":"//cdn/ffzx/2"}}]"#,
        )
        .expect("json");
        let parsed = parse_ffz_list(&body);
        assert_eq!(parsed["ffzX"].modifier_flags, 3);
        assert!(parsed["ffzX"].zero_width);

        let mut flip_x = def("ffzX", "https://cdn/ffzx.webp");
        flip_x.1.zero_width = true;
        flip_x.1.modifier_flags = 3; // Hidden | FlipX
        let mut flip_y = def("ffzY", "https://cdn/ffzy.webp");
        flip_y.1.zero_width = true;
        flip_y.1.modifier_flags = 5; // Hidden | FlipY
        let mut grow = def("ffzW", "https://cdn/ffzw.webp");
        grow.1.zero_width = true;
        grow.1.modifier_flags = 9; // Hidden | GrowX
        let room = room([
            (Provider::Ffz, def("Cat", "https://cdn/cat.webp")),
            (Provider::Ffz, flip_x),
            (Provider::Ffz, flip_y),
            (Provider::Ffz, grow),
        ]);

        // Modifiers are reported as typed, with their flags.
        let segments = build_segments(
            "Cat ffzX ffzY ffzW",
            &[],
            None,
            &room,
            &GlobalEmotes::default(),
            None,
            true,
        );
        let modifiers: Vec<(&str, u32, Option<u128>)> = segments
            .iter()
            .filter_map(|segment| match segment {
                ChatSegment::Modifier {
                    code,
                    effects,
                    picture,
                    ..
                } => Some((
                    code.as_str(),
                    *effects,
                    picture.as_ref().map(|picture| picture.image),
                )),
                _ => None,
            })
            .collect();
        assert_eq!(
            modifiers,
            [
                ("ffzX", 3, Some(id("https://cdn/ffzx.webp"))),
                ("ffzY", 5, Some(id("https://cdn/ffzy.webp"))),
                ("ffzW", 9, Some(id("https://cdn/ffzw.webp"))),
            ]
        );
        assert_eq!(text_of(&segments), "Cat ffzX ffzY ffzW");
    }

    #[test]
    fn every_modifier_is_told_on_every_providers_emote_beside_a_zero_width_one() {
        let mut wide_alert = def("WideAlert", "https://cdn/alert.webp");
        wide_alert.1.zero_width = true;
        let ffz = [("ffzX", 3), ("ffzY", 5), ("ffzW", 9), ("ffzCursed", 16385)];
        let modifiers = ffz.map(|(code, flags)| {
            let mut modifier = def(code, "https://cdn/modifier.webp");
            modifier.1.provider = Provider::Ffz;
            modifier.1.zero_width = true;
            modifier.1.modifier_flags = flags;
            (Provider::Ffz, modifier)
        });
        let bases = Provider::ALL.map(|provider| {
            let mut base = def(provider.name(), "https://cdn/base.webp");
            base.1.provider = provider;
            (provider, base)
        });
        let room = room(
            modifiers
                .into_iter()
                .chain(bases)
                .chain([(Provider::SevenTv, wide_alert)]),
        );
        let twitch = TwitchEmoteId::from("25");
        let sources = std::iter::once(("Kappa", EmoteSource::Twitch)).chain(
            Provider::ALL.map(|provider| (provider.name(), EmoteSource::ThirdParty(provider))),
        );
        for (base, source) in sources {
            let ranges = match source {
                EmoteSource::Twitch => vec![(0, base.len(), twitch.clone())],
                EmoteSource::ThirdParty(_) => Vec::new(),
            };
            for (modifier, flags) in ffz {
                for added in [[modifier, "WideAlert"], ["WideAlert", modifier]] {
                    let text = format!("{base} {} {}", added[0], added[1]);
                    let segments = build_segments(
                        &text,
                        &ranges,
                        None,
                        &room,
                        &GlobalEmotes::default(),
                        None,
                        true,
                    );
                    let ChatSegment::Emote {
                        picture,
                        zero_width: false,
                    } = &segments[0]
                    else {
                        panic!("{text}: {segments:?}");
                    };
                    assert_eq!((picture.code.as_str(), picture.source), (base, source));
                    assert_eq!(segments.len(), 5, "{text}");
                    for (segment, code) in [(&segments[2], added[0]), (&segments[4], added[1])] {
                        match segment {
                            ChatSegment::Modifier { effects, .. } => {
                                assert_eq!((code, *effects), (modifier, flags), "{text}");
                            }
                            ChatSegment::Emote {
                                zero_width: true, ..
                            } => assert_eq!(code, "WideAlert", "{text}"),
                            other => panic!("{text}: {other:?}"),
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn bttv_personal_merges_below_seven_tv_for_the_owner() {
        let mut personal = PersonalEmotes::default();
        let mut bttv = HashMap::new();
        bttv.extend([def("X", "bttv")]);
        bttv.extend([def("B", "bttv-only")]);
        assert!(personal.set_bttv_personal(7, bttv));
        assert_eq!(
            personal.for_owner(7).expect("owner")["X"].image,
            "bttv".into()
        );
        assert_eq!(
            personal.for_owner(7).expect("owner")["B"].image,
            "bttv-only".into()
        );

        personal.add_entitlement(7, "SET");
        let mut seven = HashMap::new();
        seven.extend([def("X", "7tv")]);
        personal.set_loaded("SET", seven);
        // 7TV personal wins on a code collision; BTTV-only codes stay.
        assert_eq!(
            personal.for_owner(7).expect("owner")["X"].image,
            "7tv".into()
        );
        assert_eq!(
            personal.for_owner(7).expect("owner")["B"].image,
            "bttv-only".into()
        );

        assert!(personal.set_bttv_personal(7, HashMap::new()));
        assert_eq!(
            personal.for_owner(7).expect("owner")["X"].image,
            "7tv".into()
        );
        assert!(!personal.for_owner(7).expect("owner").contains_key("B"));
    }

    #[test]
    #[ignore = "live: fetches FFZ/BTTV provider endpoints and image URLs"]
    fn live_provider_sets_parse_and_images_resolve() {
        compio::runtime::Runtime::new().unwrap().block_on(async {
            let client = Client::new();
            let ffz_global = fetch_json(&client, "https://api.frankerfacez.com/v1/set/global")
                .await
                .expect("ffz global");
            let ffz_global = parse_ffz_global(&ffz_global);
            assert!(!ffz_global.is_empty(), "no FFZ default-set emotes parsed");
            let ffz_room = fetch_json(&client, "https://api.frankerfacez.com/v1/room/id/22484632")
                .await
                .expect("ffz room");
            let ffz_room = parse_ffz_room(&ffz_room);
            assert!(!ffz_room.is_empty(), "no FFZ room emotes parsed");

            let bttv_global =
                fetch_json(&client, "https://api.betterttv.net/3/cached/emotes/global")
                    .await
                    .expect("bttv global");
            let bttv_global = parse_bttv_list(&bttv_global);
            assert!(!bttv_global.is_empty(), "no BTTV global emotes parsed");
            let bttv_user = fetch_json(&client, &bttv_channel_url(22_484_632))
                .await
                .expect("bttv channel");
            let bttv_room = parse_bttv_channel(&bttv_user);
            assert!(!bttv_room.is_empty(), "no BTTV channel emotes parsed");

            // Every resolved URL must return image bytes: one FFZ, one still
            // BTTV and one animated BTTV.
            let ffz_url = ffz_room
                .values()
                .find(|def| !def.zero_width)
                .or_else(|| ffz_room.values().next())
                .expect("ffz url")
                .image
                .to_string();
            let bttv_static = bttv_room
                .values()
                .find(|def| !def.animated && !def.zero_width)
                .expect("bttv static")
                .image
                .to_string();
            let bttv_animated = bttv_room
                .values()
                .find(|def| def.animated)
                .expect("bttv animated")
                .image
                .to_string();
            for url in [&ffz_url, &bttv_static, &bttv_animated] {
                let bytes =
                    crate::gql::fetch_bytes(&client, url, siphon_shared::riffle::MAX_PICTURE)
                        .await
                        .unwrap_or_else(|error| panic!("{url}: {error}"));
                assert!(!bytes.is_empty(), "{url} returned an empty body");
                println!("image ok: {url} ({} bytes)", bytes.len());
            }
            println!(
                "providers ok: ffz global={} ffz room={} bttv global={} bttv room={}",
                ffz_global.len(),
                ffz_room.len(),
                bttv_global.len(),
                bttv_room.len()
            );
        });
    }

    #[test]
    fn provider_fixtures_parse() {
        let seven: Value = sonic_rs::from_str(
            r#"{"id":"S","emotes":[
                {"name":"wide","url":"https://cdn.7tv.app/emote/AAA/2x_static.webp","animated":true,"zero_width":true},
                {"name":"plain","url":"https://cdn.7tv.app/emote/BBB/2x.webp","animated":false,"zero_width":false}
            ]}"#,
        )
        .expect("fixture");
        let parsed = parse_seven_tv_set(&seven);
        let wide = parsed.get("wide").expect("wide");
        assert_eq!(
            wide.image,
            "https://cdn.7tv.app/emote/AAA/2x_static.webp".into()
        );
        assert!(wide.animated && wide.zero_width);
        assert!(!parsed.get("plain").expect("plain").zero_width);

        let bttv: Value = sonic_rs::from_str(
            r#"[{"id":"e1","code":"wave","animated":false},{"id":"e2","code":"spin","animated":true,"modifier":true}]"#,
        )
        .expect("fixture");
        let parsed = parse_bttv_list(&bttv);
        assert_eq!(
            parsed.get("wave").expect("wave").image,
            "https://cdn.betterttv.net/emote/e1/2x.webp".into()
        );
        let spin = parsed.get("spin").expect("spin");
        assert_eq!(
            spin.image,
            "https://cdn.betterttv.net/emote/e2/2x.webp".into()
        );
        assert!(spin.zero_width);

        // Real FFZ shapes (2026-12-15): `emoticons`, not `emotes`; global is
        // `default_sets` + `sets`; user-restricted sets must be skipped.
        let ffz_room: Value = sonic_rs::from_str(
            r#"{"sets":{"1":{"emoticons":[{"id":9,"name":"mod","urls":{"1":"https://cdn.frankerfacez.com/emote/9/1","2":"https://cdn.frankerfacez.com/emote/9/2"},"modifier":true}]}}}"#,
        )
        .expect("fixture");
        let parsed = parse_ffz_room(&ffz_room);
        let emote = parsed.get("mod").expect("mod");
        assert_eq!(emote.image, "https://cdn.frankerfacez.com/emote/9/2".into());
        assert!(emote.zero_width);

        let ffz_global: Value = sonic_rs::from_str(
            r#"{"default_sets":[3],"sets":{
                "3":{"emoticons":[{"id":3,"name":"g","urls":{"1":"https://cdn.frankerfacez.com/emote/3/1"}}]},
                "99":{"emoticons":[{"id":4,"name":"restricted","urls":{"1":"https://cdn.frankerfacez.com/emote/4/1"}}]}
            },"users":{"99":["someone"]}}"#,
        )
        .expect("fixture");
        let parsed = parse_ffz_global(&ffz_global);
        assert_eq!(
            parsed.get("g").expect("g").image,
            "https://cdn.frankerfacez.com/emote/3/1".into()
        );
        assert!(
            !parsed.contains_key("restricted"),
            "user-restricted global sets must be skipped"
        );
    }
}
