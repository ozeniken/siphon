//! What Twitch still has of a channel's past broadcasts, and playing it.
//!
//! The channel's page lists the public ones. Twitch lists the others nowhere,
//! but keeps their files, at an address made of the login, the broadcast's id
//! and when it began. So Siphon writes down every broadcast it sees
//! ([`Seen`]), and those are the private ones it can find.

use std::cell::Cell;
use std::cell::RefCell;
use std::io;
use std::num::NonZeroU16;
use std::num::NonZeroU64;
use std::path::PathBuf;
use std::rc::Rc;
use std::time::Duration;
use std::time::Instant;

use futures_util::FutureExt as _;
use futures_util::StreamExt as _;
use futures_util::future::LocalBoxFuture;
use futures_util::future::Shared;
use futures_util::future::join_all;
use serde::Deserialize;
use serde::Serialize;
use siphon_shared::few::FewMap;
use siphon_shared::riffle::AUDIO_ONLY;
use siphon_shared::riffle::SilentPart;
use siphon_shared::riffle::SilentParts;
use siphon_shared::riffle::StreamKey;
use siphon_shared::riffle::VodAccess;
use siphon_shared::riffle::VodDetail;
use siphon_shared::riffle::VodView;
use siphon_shared::store;
use sonic_rs::JsonContainerTrait as _;
use sonic_rs::JsonValueTrait as _;
use sonic_rs::Value;
use sonic_rs::json;
use tracing::debug;
use tracing::info;
use tracing::warn;

use crate::chat::image::ImageKey;
use crate::chat::past::Comments;
use crate::constants::MAX_VOD_MANIFEST;
use crate::disk::fetch_map;
use crate::gql::ChannelDetail;
use crate::http::Client;
use crate::http::StatusCode;
use crate::http::timeout;
use crate::media::dvr;
use crate::media::dvr::DvrChunk;
use crate::media::dvr::DvrTimeline;
use crate::media::dvr::VOD_DOMAINS;
use crate::media::dvr::VodError;
use crate::media::past::Past;
use crate::media::past::Piece;
use crate::media::wire::Container;
use crate::media::wire::SegmentSource;
use crate::playlist::InitMap;
use crate::query;
use crate::query::Auth;
use crate::query::GqlError;
use crate::query::Operation;
use crate::time::now_ms;
use crate::time::parse_iso_ms;
use crate::unmute;
use crate::unmute::Segment;
use crate::variant;
use crate::variant::Variant;

/// Twitch's own query for the list on a channel's page. Its next page is refused
/// without the browser's integrity token, so it is asked for as many as it gives
/// at once.
const VIDEOS: Operation = Operation::new(
    "FilterableVideoTower_Videos",
    "67004f7881e65c297936f32c75246470629557a393788fb5a69d6d9a25a8fd5f",
);
const LISTED_MAX: u32 = 100;

/// How long a broadcast is remembered. Twitch keeps VODs for 60 days at most.
const REMEMBERED_MS: i64 = 60 * 24 * 60 * 60 * 1_000;
/// Until then after a broadcast, a missing file can still appear.
const SETTLED_MS: i64 = 60 * 60 * 1_000;
/// How many private broadcasts are looked for at once, each on every domain.
const LOOKED_FOR_AT_ONCE: usize = 4;

/// How long after a broadcast an edge can still have a chunk with its sound in its
/// cache. It was about a day (`notes/vods.md`, "Muted chunks").
const CACHED_MS: i64 = 3 * 24 * 60 * 60 * 1_000;
/// How many muted chunks are looked for at once: each in up to four places while a
/// cache can have it, and in one when it is old. With more, Twitch's servers
/// answer slower and some places run out of time.
const LISTENED_TO_AT_ONCE: usize = 4;
const OLD_LISTENED_TO_AT_ONCE: usize = 8;
/// How long one question looks for them: the window gives up on an answer after ten
/// seconds.
const LISTENING: Duration = Duration::from_secs(3);

/// One chunk is at most 12 s of the best quality.
pub const MAX_CHUNK: usize = 64 * 1024 * 1024;
/// When the list is read again for the chat of a broadcast that was not in it.
const UNLISTED_AGAIN: Duration = Duration::from_secs(60);
pub const CHUNK_TIMEOUT: Duration = Duration::from_secs(30);
const CHUNK_TRIES: u32 = 3;
/// Enough of a chunk to hold its first picture's size.
const HEAD_BYTES: usize = 512 * 1024;

/// The folders a private VOD can have beside the source's, best first.
const RENDITIONS: [(&str, u16); 10] = [
    ("1440p60", 1440),
    ("1080p60", 1080),
    ("1080p30", 1080),
    ("936p60", 936),
    ("720p60", 720),
    ("720p30", 720),
    ("480p30", 480),
    ("360p30", 360),
    ("160p30", 160),
    (AUDIO_ONLY, 0),
];
/// What Twitch calls the folder of the broadcaster's own encode.
const SOURCE: &str = "chunked";

/// A broadcast that Siphon saw live.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Broadcast {
    channel: u64,
    /// The channel's name then: the address holds it.
    login: String,
    stream_id: NonZeroU64,
    started_at_ms: i64,
    #[serde(default)]
    ended_at_ms: Option<i64>,
    title: String,
    #[serde(default)]
    game: Option<String>,
    /// Where its files are, once found.
    #[serde(default)]
    folder: Option<String>,
}

/// The broadcasts Siphon saw, as they are stored.
#[derive(Default)]
struct Seen {
    broadcasts: Vec<Broadcast>,
    /// They differ from the file.
    changed: bool,
}

/// One entry of a channel's list.
#[derive(Clone)]
struct Listed {
    view: VodView,
    login: String,
    place: Place,
    picture: Option<ImageKey>,
}

#[derive(Clone)]
enum Place {
    /// On the channel's page, by the video's id.
    Page(String),
    /// Files only.
    Folder(String),
}

/// A VOD whose renditions are known.
struct Opened {
    variants: Vec<Variant>,
    /// The playlists read so far, by address.
    timelines: RefCell<FewMap<Box<str>, Rc<DvrTimeline>>>,
}

pub struct Vods {
    client: Rc<Client>,
    path: Option<PathBuf>,
    seen: RefCell<Seen>,
    saving: Cell<bool>,
    lists: RefCell<FewMap<u64, Rc<Vec<Listed>>>>,
    opened: RefCell<FewMap<NonZeroU64, Rc<Opened>>>,
    /// The chat of the VODs that play, by the video's id.
    comments: RefCell<FewMap<String, Rc<Comments>>>,
    /// The broadcasts that were not in the list when their chat was wanted, and when
    /// the list was read for them. One that goes on gets its VOD a moment after it
    /// starts, or never.
    unlisted: RefCell<FewMap<NonZeroU64, Instant>>,
}

impl Vods {
    /// `path` is the file the seen broadcasts are kept in, if they are.
    #[must_use]
    pub fn new(client: Rc<Client>, path: Option<PathBuf>) -> Rc<Self> {
        Rc::new(Self {
            client,
            path,
            seen: RefCell::default(),
            saving: Cell::new(false),
            lists: RefCell::default(),
            opened: RefCell::default(),
            unlisted: RefCell::default(),
            comments: RefCell::default(),
        })
    }

    /// Reads the broadcasts that were seen before. What was seen meanwhile stays.
    pub async fn load(self: Rc<Self>) {
        let Some(path) = &self.path else {
            return;
        };
        let stored = match store::read_async::<Vec<Broadcast>>(path).await {
            Ok(stored) => stored.unwrap_or_default(),
            Err(error) => {
                warn!(%error, "vods: cannot read the broadcasts seen before");
                return;
            }
        };
        let mut seen = self.seen.borrow_mut();
        let oldest = now_ms() - REMEMBERED_MS;
        for broadcast in stored {
            let known = |other: &Broadcast| other.stream_id == broadcast.stream_id;
            if broadcast.started_at_ms > oldest && !seen.broadcasts.iter().any(known) {
                seen.broadcasts.push(broadcast);
            }
        }
    }

    /// Stores what changed, if anything did.
    pub fn save(self: &Rc<Self>) {
        let Some(path) = self.path.clone() else {
            return;
        };
        if self.saving.get() {
            return;
        }
        self.saving.set(true);
        let vods = Rc::clone(self);
        compio::runtime::spawn(async move {
            while std::mem::take(&mut vods.seen.borrow_mut().changed) {
                let broadcasts = vods.seen.borrow().broadcasts.clone();
                if let Err(error) = store::write_async(&path, &broadcasts).await {
                    warn!(%error, "vods: cannot store the broadcasts seen");
                }
            }
            vods.saving.set(false);
        })
        .detach();
    }

    /// Writes down the broadcast a channel has right now.
    pub fn note_live(&self, channel: &ChannelDetail) {
        let Some((stream_id, started_at_ms)) = channel.stream_id.zip(channel.stream_start) else {
            return;
        };
        let title = channel.stream_title.clone().unwrap_or_default();
        let game = channel.game.as_ref().map(|game| game.display_name.clone());
        let mut seen = self.seen.borrow_mut();
        let Seen {
            broadcasts,
            changed,
        } = &mut *seen;
        if let Some(known) = broadcasts
            .iter_mut()
            .find(|known| known.stream_id == stream_id)
        {
            if known.title != title || known.game != game || known.ended_at_ms.is_some() {
                known.title = title;
                known.game = game;
                known.ended_at_ms = None;
                *changed = true;
            }
            return;
        }
        let oldest = now_ms() - REMEMBERED_MS;
        broadcasts.retain(|broadcast| broadcast.started_at_ms > oldest);
        broadcasts.push(Broadcast {
            channel: channel.id,
            login: channel.login.clone(),
            stream_id,
            started_at_ms,
            ended_at_ms: None,
            title,
            game,
            folder: None,
        });
        *changed = true;
    }

    /// A broadcast is over.
    pub fn note_ended(&self, stream_id: NonZeroU64) {
        let mut seen = self.seen.borrow_mut();
        let Seen {
            broadcasts,
            changed,
        } = &mut *seen;
        if let Some(known) = broadcasts
            .iter_mut()
            .find(|known| known.stream_id == stream_id)
        {
            known.ended_at_ms = Some(now_ms());
            *changed = true;
        }
    }

    /// The VODs of a channel, the newest first. `live` is the broadcast it has
    /// right now, which is only one of them when its page says so. With them come
    /// the pictures they name.
    pub async fn list(
        &self,
        channel: u64,
        login: &str,
        auth: Option<&Auth>,
        live: Option<NonZeroU64>,
    ) -> Result<(Vec<VodView>, Vec<ImageKey>), GqlError> {
        let listed = self.read_list(channel, login, auth, live).await?;
        let views = listed.iter().map(|listed| listed.view.clone()).collect();
        let pictures = listed.iter().filter_map(|listed| listed.picture.clone());
        Ok((views, pictures.collect()))
    }

    async fn read_list(
        &self,
        channel: u64,
        login: &str,
        auth: Option<&Auth>,
        live: Option<NonZeroU64>,
    ) -> Result<Rc<Vec<Listed>>, GqlError> {
        let mut list = self.page(channel, login, auth).await?;
        let public: Vec<NonZeroU64> = list.iter().map(|listed| listed.view.stream_id).collect();
        let missing: Vec<Broadcast> = self
            .seen
            .borrow()
            .broadcasts
            .iter()
            .filter(|seen| {
                seen.channel == channel
                    && Some(seen.stream_id) != live
                    && !public.contains(&seen.stream_id)
            })
            .cloned()
            .collect();
        let found: Vec<Option<Listed>> = futures_util::stream::iter(missing)
            .map(|broadcast| self.private(broadcast))
            .buffer_unordered(LOOKED_FOR_AT_ONCE)
            .collect()
            .await;
        list.extend(found.into_iter().flatten());
        list.sort_by_key(|listed| std::cmp::Reverse(listed.view.started_at_ms));
        let list = Rc::new(list);
        self.lists.borrow_mut().insert(channel, Rc::clone(&list));
        Ok(list)
    }

    /// The list on the channel's page.
    async fn page(
        &self,
        channel: u64,
        login: &str,
        auth: Option<&Auth>,
    ) -> Result<Vec<Listed>, GqlError> {
        let body = VIDEOS.body(&json!({
            "channelOwnerLogin": login,
            "limit": LISTED_MAX,
            "broadcastType": "ARCHIVE",
            "videoSort": "TIME",
        }));
        let ask = async |auth| query::answer_data(&query::ask(&self.client, auth, &body).await?);
        let data = match ask(auth).await {
            Err(error) if auth.is_some() => {
                info!(%error, "vods: the list was refused; asking signed out");
                ask(None).await?
            }
            answer => answer?,
        };
        let edges = data["user"]["videos"]["edges"].as_array();
        Ok(edges
            .into_iter()
            .flatten()
            .filter_map(|edge| listed(channel, login, &edge["node"]))
            .collect())
    }

    /// A broadcast that is not on the channel's page, if its files are there.
    async fn private(&self, broadcast: Broadcast) -> Option<Listed> {
        let folder = match find_folder(&self.client, &broadcast).await {
            Ok(Some(folder)) => folder,
            Ok(None) => {
                let ended = broadcast.ended_at_ms.unwrap_or(broadcast.started_at_ms);
                if ended < now_ms() - SETTLED_MS {
                    let mut seen = self.seen.borrow_mut();
                    seen.broadcasts
                        .retain(|seen| seen.stream_id != broadcast.stream_id);
                    seen.changed = true;
                }
                return None;
            }
            // It may be there: only the way to it is not.
            Err(error) => {
                debug!(%error, "vods: cannot look for a private broadcast");
                return None;
            }
        };
        if broadcast.folder.is_none() {
            let mut seen = self.seen.borrow_mut();
            for known in &mut seen.broadcasts {
                if known.stream_id == broadcast.stream_id {
                    known.folder = Some(folder.clone());
                }
            }
            seen.changed = true;
        }
        let picture = private_picture(&folder);
        Some(Listed {
            view: VodView {
                channel: broadcast.channel,
                stream_id: broadcast.stream_id,
                title: broadcast.title,
                game: broadcast.game,
                started_at_ms: broadcast.started_at_ms,
                length_ms: broadcast
                    .ended_at_ms
                    .and_then(|ended| u64::try_from(ended - broadcast.started_at_ms).ok()),
                views: None,
                access: VodAccess::Private,
                picture: picture.as_ref().map(ImageKey::id),
            },
            login: broadcast.login,
            picture,
            place: Place::Folder(folder),
        })
    }

    /// An entry of the channel's list, which is read when it was not yet.
    async fn find(
        &self,
        channel: u64,
        login: &str,
        auth: Option<&Auth>,
        stream_id: NonZeroU64,
    ) -> Result<Listed, VodError> {
        let known = self.lists.borrow().get(&channel).cloned();
        let list = match known {
            Some(list) => list,
            None => self.read_list(channel, login, auth, None).await?,
        };
        list.iter()
            .find(|listed| listed.view.stream_id == stream_id)
            .cloned()
            .ok_or(VodError::Gone)
    }

    /// Reads what one of a channel's VODs can be played in.
    pub async fn open(
        &self,
        channel: u64,
        login: &str,
        auth: Option<&Auth>,
        stream_id: NonZeroU64,
    ) -> Result<VodDetail, VodError> {
        let opened = self.read_master(channel, login, auth, stream_id).await?;
        let best = opened.variants.first().ok_or(VodError::Gone)?;
        let timeline = self.timeline(&opened, best).await.ok_or(VodError::Gone)?;
        let started_at_ms = if let Some(origin) = timeline.origin_ms(0) {
            origin
        } else {
            let listed = self.find(channel, login, auth, stream_id).await?;
            listed.view.started_at_ms
        };
        Ok(VodDetail {
            qualities: variant::qualities(&opened.variants),
            audio_only: variant::has_audio_only(&opened.variants),
            started_at_ms,
            end_ms: timeline.end_ms,
        })
    }

    async fn read_master(
        &self,
        channel: u64,
        login: &str,
        auth: Option<&Auth>,
        stream_id: NonZeroU64,
    ) -> Result<Rc<Opened>, VodError> {
        let listed = self.find(channel, login, auth, stream_id).await?;
        let variants = match &listed.place {
            Place::Page(video) => {
                let ask = |auth| dvr::vod_master(&self.client, auth, &listed.login, video);
                let master = match ask(auth).await {
                    Err(VodError::Token(error)) if auth.is_some() => {
                        info!(%error, "vods: no token; asking signed out");
                        ask(None).await?
                    }
                    answer => answer?,
                };
                variant::parse_variant_playlist(&master).0
            }
            Place::Folder(folder) => folder_variants(&self.client, folder).await,
        };
        if variants.is_empty() {
            return Err(VodError::Gone);
        }
        let opened = Rc::new(Opened {
            variants,
            timelines: RefCell::default(),
        });
        self.opened
            .borrow_mut()
            .insert(stream_id, Rc::clone(&opened));
        Ok(opened)
    }

    async fn timeline(&self, opened: &Opened, variant: &Variant) -> Option<Rc<DvrTimeline>> {
        if let Some(known) = opened.timelines.borrow().get(&variant.url) {
            return Some(Rc::clone(known));
        }
        let text = dvr::fetch_text(&self.client, &variant.url, MAX_VOD_MANIFEST).await?;
        let timeline = Rc::new(DvrTimeline::parse(&variant.url, &text));
        opened
            .timelines
            .borrow_mut()
            .insert(variant.url.clone(), Rc::clone(&timeline));
        Some(timeline)
    }

    /// A VOD's renditions, which are read when they were not yet.
    async fn opened(
        &self,
        channel: u64,
        login: &str,
        auth: Option<&Auth>,
        stream_id: NonZeroU64,
    ) -> Result<Rc<Opened>, VodError> {
        let known = self.opened.borrow().get(&stream_id).cloned();
        match known {
            Some(opened) => Ok(opened),
            None => self.read_master(channel, login, auth, stream_id).await,
        }
    }

    /// Where a VOD stays without sound: its muted chunks, except those whose sound
    /// is still somewhere. It looks through this stretch for a few seconds.
    pub async fn silent_parts(
        &self,
        channel: u64,
        login: &str,
        auth: Option<&Auth>,
        stream_id: NonZeroU64,
        (from_ms, to_ms): (u64, u64),
    ) -> Result<SilentParts, VodError> {
        let until = Instant::now() + LISTENING;
        let opened = self.opened(channel, login, auth, stream_id).await?;
        let best = opened.variants.first().ok_or(VodError::Gone)?;
        let timeline = self.timeline(&opened, best).await.ok_or(VodError::Gone)?;
        let old = timeline
            .origin_ms(0)
            .and_then(|began| began.checked_add_unsigned(timeline.end_ms))
            .is_some_and(|ended| ended < now_ms() - CACHED_MS);
        let at_once = if old {
            OLD_LISTENED_TO_AT_ONCE
        } else {
            LISTENED_TO_AT_ONCE
        };
        let first = timeline
            .segments
            .partition_point(|chunk| chunk.meta.end_ms().get() <= from_ms);
        let end = timeline
            .segments
            .partition_point(|chunk| chunk.meta.start_ms.get() < to_ms);
        let wanted = timeline.segments.get(first..end).unwrap_or_default();
        // Those that are asked for when the time is up are waited for.
        let in_time = wanted.iter().take_while(|_| Instant::now() < until);
        let checked = futures_util::stream::iter(in_time)
            .map(async |chunk| {
                let sound = unmute::has_sound(&self.client, &chunk.url, old).await;
                (chunk, sound)
            })
            .buffered(at_once);
        let mut checked = std::pin::pin!(checked);
        let mut found = SilentParts {
            parts: Vec::new(),
            looked_to_ms: to_ms,
        };
        let mut done = 0;
        while let Some((chunk, sound)) = checked.next().await {
            done += 1;
            if !sound {
                add_silent(
                    &mut found.parts,
                    chunk.meta.start_ms.get(),
                    chunk.meta.end_ms().get(),
                );
            }
        }
        if done < wanted.len()
            && let Some(last) = wanted[..done].last()
        {
            found.looked_to_ms = last.meta.end_ms().get();
        }
        Ok(found)
    }

    /// Opens the VOD `key` names, to be played.
    pub async fn play(
        &self,
        key: &StreamKey,
        login: &str,
        auth: Option<&Auth>,
    ) -> Result<Past, VodError> {
        let stream_id = key.stream_id.ok_or(VodError::Gone)?;
        let opened = self.opened(key.channel, login, auth, stream_id).await?;
        let variant = variant::choose_variant(&opened.variants, key.quality.as_ref())
            .or_else(|| opened.variants.first())
            .ok_or(VodError::Gone)?;
        let timeline = self
            .timeline(&opened, variant)
            .await
            .ok_or(VodError::Gone)?;
        let chunks = Chunks::new(Rc::clone(&self.client), &timeline);
        Past::vod(chunks, pieces(&timeline)).map_err(|_| VodError::Gone)
    }

    /// The chat Twitch has for a broadcast. `None` when it is not on the
    /// channel's page: Twitch gives a private one's to nobody.
    pub async fn comments(
        &self,
        channel: u64,
        login: &str,
        auth: Option<&Auth>,
        stream_id: NonZeroU64,
    ) -> Option<Rc<Comments>> {
        let (video, started_at_ms) = self.page_of(channel, login, auth, stream_id).await?;
        let mut comments = self.comments.borrow_mut();
        // The one that plays, and one more window's.
        if comments.len() > 1 && !comments.contains_key(&video) {
            comments.clear();
        }
        let of_this = comments.get_or_insert_with(video.clone(), || {
            Comments::new(Rc::clone(&self.client), video, started_at_ms)
        });
        Some(Rc::clone(of_this))
    }

    /// The video of a broadcast and when that starts, if the channel's page has one.
    async fn page_of(
        &self,
        channel: u64,
        login: &str,
        auth: Option<&Auth>,
        stream_id: NonZeroU64,
    ) -> Option<(String, i64)> {
        let in_list = || {
            let lists = self.lists.borrow();
            let listed = lists.get(&channel)?;
            let listed = listed
                .iter()
                .find(|listed| listed.view.stream_id == stream_id)?;
            Some((listed.place.clone(), listed.view.started_at_ms))
        };
        if in_list().is_none() {
            let now = Instant::now();
            let asked = self.unlisted.borrow().get(&stream_id).copied();
            if asked.is_some_and(|at| now.duration_since(at) < UNLISTED_AGAIN) {
                return None;
            }
            {
                let mut unlisted = self.unlisted.borrow_mut();
                unlisted.retain(|_, at| now.duration_since(*at) < UNLISTED_AGAIN);
                unlisted.insert(stream_id, now);
            }
            self.read_list(channel, login, auth, None).await.ok()?;
        }
        match in_list()? {
            (Place::Page(video), started_at_ms) => Some((video, started_at_ms)),
            (Place::Folder(_), _) => None,
        }
    }
}

/// One video of the channel's page.
fn listed(channel: u64, login: &str, node: &Value) -> Option<Listed> {
    let id = node["id"].as_str()?;
    // The placeholder of a VOD that Twitch still works on says nothing.
    let picture = node["previewThumbnailURL"]
        .as_str()
        .filter(|url| url.contains("/cf_vods/"))
        .map(ImageKey::from);
    let started_at_ms = node["publishedAt"].as_str().and_then(parse_iso_ms)?;
    // A video without its broadcast still needs an id of its own.
    let stream_id = node["broadcastIdentifier"]["id"].as_str().unwrap_or(id);
    let restricted = node["self"]["isRestricted"].as_bool() == Some(true);
    Some(Listed {
        view: VodView {
            channel,
            stream_id: stream_id.parse().ok()?,
            title: node["title"].as_str().unwrap_or_default().to_owned(),
            game: node["game"]["displayName"].as_str().map(str::to_owned),
            started_at_ms,
            length_ms: node["lengthSeconds"].as_u64().map(|secs| secs * 1_000),
            views: node["viewCount"].as_u64(),
            access: if restricted {
                VodAccess::Restricted
            } else {
                VodAccess::Public
            },
            picture: picture.as_ref().map(ImageKey::id),
        },
        login: login.to_owned(),
        place: Place::Page(id.to_owned()),
        picture,
    })
}

/// Where the files of a private broadcast are. `None` when they are gone, or
/// were never kept.
async fn find_folder(
    client: &Client,
    broadcast: &Broadcast,
) -> Result<Option<String>, crate::http::Error> {
    let there = async |folder: String| {
        let playlist = format!("{folder}/{SOURCE}/index-dvr.m3u8");
        let answer = client.head(&playlist).await?;
        Ok::<_, crate::http::Error>(answer.status.is_success().then_some(folder))
    };
    if let Some(folder) = &broadcast.folder {
        return there(folder.clone()).await;
    }
    let started = broadcast.started_at_ms.div_euclid(1_000);
    // Twitch rounds the start one way or the other.
    for offset in [0, -1, 1] {
        let (hash, path) = dvr::dvr_path(&broadcast.login, broadcast.stream_id, started, offset);
        let tries = VOD_DOMAINS.map(|domain| there(format!("{domain}/{hash}_{path}")));
        let mut failed = None;
        for answer in join_all(tries).await {
            match answer {
                Ok(Some(folder)) => return Ok(Some(folder)),
                Ok(None) => {}
                Err(error) => failed = Some(error),
            }
        }
        if let Some(error) = failed {
            return Err(error);
        }
    }
    Ok(None)
}

/// Twitch makes the pictures of a private broadcast too.
fn private_picture(folder: &str) -> Option<ImageKey> {
    let (host, path) = folder.strip_prefix("https://")?.split_once('/')?;
    let domain = host.split('.').next()?;
    Some(ImageKey::from(format!(
        "https://static-cdn.jtvnw.net/cf_vods/{domain}/{path}//thumb/thumb0-320x180.jpg"
    )))
}

/// What a private broadcast can be played in: there is no master to read, so
/// each folder is looked for.
async fn folder_variants(client: &Client, folder: &str) -> Vec<Variant> {
    let source = async {
        let url = format!("{folder}/{SOURCE}/index-dvr.m3u8");
        let (width, height) = source_size(client, &url).await?;
        Some(folder_variant(SOURCE, url, Some((width, height)), true))
    };
    let others = join_all(RENDITIONS.map(async |(name, height)| {
        let url = format!("{folder}/{name}/index-dvr.m3u8");
        let found = client.head(&url).await.ok()?.status.is_success();
        let width = NonZeroU16::new((u32::from(height) * 16 / 9).try_into().ok()?);
        found.then(|| folder_variant(name, url, width.zip(NonZeroU16::new(height)), false))
    }));
    let (source, others) = futures_util::future::join(source, others).await;
    source
        .into_iter()
        .chain(others.into_iter().flatten())
        .collect()
}

fn folder_variant(
    name: &str,
    url: String,
    res: Option<(NonZeroU16, NonZeroU16)>,
    source: bool,
) -> Variant {
    Variant {
        score: None,
        url: url.into(),
        id: name.into(),
        kind: variant::parse_kind(name, res),
        res,
        source,
        bandwidth: None,
    }
}

/// The size of the source's picture, which no name tells, read from the start of
/// its first chunk. `None` when there is no source.
async fn source_size(client: &Client, playlist: &str) -> Option<(NonZeroU16, NonZeroU16)> {
    let text = dvr::fetch_text(client, playlist, MAX_VOD_MANIFEST).await?;
    let timeline = DvrTimeline::parse(playlist, &text);
    let chunk = timeline.segments.first()?;
    let size = async {
        let init = match &chunk.map {
            Some(map) => Some(fetch_map(client, map).await.ok()?),
            None => None,
        };
        let source = if let Some(init) = init {
            SegmentSource::new(Container::Fmp4, Some(&init)).ok()?
        } else {
            let range = format!("bytes=0-{}", HEAD_BYTES - 1);
            let mut answer = client
                .get_with(&unmute::silent(&chunk.url), &[("Range", &range)])
                .await
                .ok()?;
            if answer.status != StatusCode::PARTIAL_CONTENT {
                return None;
            }
            let bytes = answer.body.read_to_end(HEAD_BYTES).await.ok()?;
            let mut source = SegmentSource::new(Container::Ts, None).ok()?;
            source.begin();
            source.push(&bytes);
            source.finish();
            source
        };
        let video = source.configs().0?;
        let side = |side: u32| NonZeroU16::new(side.try_into().ok()?);
        side(video.width).zip(side(video.height))
    };
    // It is there and plays, whatever its size.
    let usual = NonZeroU16::new(1920).zip(NonZeroU16::new(1080));
    size.await.or(usual)
}

/// Adds a chunk without sound to the stretches that those before it make.
fn add_silent(parts: &mut Vec<SilentPart>, start_ms: u64, end_ms: u64) {
    match parts.last_mut() {
        Some(last) if last.end_ms >= start_ms => last.end_ms = end_ms,
        _ => parts.push(SilentPart { start_ms, end_ms }),
    }
}

/// The chunks of a playlist, as what a lane plays.
fn pieces(timeline: &DvrTimeline) -> Vec<Piece> {
    let mut pieces: Vec<Piece> = Vec::with_capacity(timeline.segments.len());
    for chunk in &timeline.segments {
        let start_ms = chunk.meta.start_ms.get();
        let missing_ms = pieces.last().map_or(0, |last| {
            last.missing_ms + start_ms.saturating_sub(last.end_ms)
        });
        pieces.push(Piece {
            init: chunk
                .map
                .as_ref()
                .and_then(|map| timeline.maps.iter().position(|known| known == map)),
            start_ms,
            end_ms: chunk.meta.end_ms().get(),
            missing_ms,
            discontinuity: false,
        });
    }
    pieces
}

type Fetch = Shared<LocalBoxFuture<'static, Result<Rc<Vec<u8>>, Rc<str>>>>;

/// The media of a VOD that is being played. It arrives a chunk ahead, because one
/// can take longer to come than the client has buffered.
pub struct Chunks {
    client: Rc<Client>,
    media: Vec<DvrChunk>,
    maps: Vec<Rc<InitMap>>,
    held: RefCell<Vec<(usize, Fetch)>>,
}

impl Chunks {
    pub fn new(client: Rc<Client>, timeline: &DvrTimeline) -> Self {
        Self {
            client,
            media: timeline.segments.clone(),
            maps: timeline.maps.clone(),
            held: RefCell::default(),
        }
    }

    /// The download of a chunk, which is started when it was not.
    fn fetch(&self, at: usize) -> Option<Fetch> {
        let mut held = self.held.borrow_mut();
        if let Some((_, fetch)) = held.iter().find(|(held, _)| *held == at) {
            return Some(fetch.clone());
        }
        let chunk = self.media.get(at)?.clone();
        let client = Rc::clone(&self.client);
        let fetch: Fetch = async move { fetch_chunk(&client, &chunk).await }
            .boxed_local()
            .shared();
        held.push((at, fetch.clone()));
        compio::runtime::spawn(fetch.clone()).detach();
        Some(fetch)
    }

    pub async fn media(&self, at: usize) -> io::Result<Vec<u8>> {
        self.held
            .borrow_mut()
            .retain(|(held, _)| *held == at || *held == at + 1);
        let fetch = self.fetch(at).ok_or(io::ErrorKind::NotFound)?;
        self.fetch(at + 1);
        let media = fetch.await.map_err(|error| {
            // The next ask is a new try.
            self.held.borrow_mut().retain(|(held, _)| *held != at);
            io::Error::other(error.to_string())
        })?;
        Ok(media.to_vec())
    }

    pub async fn init(&self, at: usize) -> io::Result<Vec<u8>> {
        let map = self.maps.get(at).ok_or(io::ErrorKind::NotFound)?;
        fetch_map(&self.client, map).await.map_err(io::Error::other)
    }
}

async fn fetch_chunk(client: &Client, chunk: &DvrChunk) -> Result<Rc<Vec<u8>>, Rc<str>> {
    let mut wait = Duration::from_millis(500);
    let mut tries = 0;
    loop {
        tries += 1;
        let answer = timeout(CHUNK_TIMEOUT, async {
            let segment = unmute::get(client, &chunk.url, chunk.map.as_deref()).await;
            let mut response = match segment.map_err(|error| error.to_string())? {
                Segment::Whole(bytes) => return Ok(bytes),
                Segment::Arriving(response) => response,
            };
            if !response.status.is_success() {
                return Err(format!("Twitch answered {}", response.status));
            }
            let body = response.body.read_to_end(MAX_CHUNK).await;
            body.map_err(|error| error.to_string())
        });
        let error = match answer.await {
            Ok(Ok(media)) => return Ok(Rc::new(media)),
            Ok(Err(error)) => error,
            Err(error) => error.to_string(),
        };
        if tries == CHUNK_TRIES {
            return Err(error.into());
        }
        debug!(%error, "vods: a chunk did not come; asking again");
        compio::time::sleep(wait).await;
        wait *= 2;
    }
}

/// What to tell the user when a VOD does not open.
pub fn refusal(error: &VodError) -> String {
    match error {
        VodError::Restricted => "This VOD is only for the channel's subscribers.".to_owned(),
        VodError::Gone => "Twitch does not have this VOD any more.".to_owned(),
        VodError::Token(_) | VodError::Http(_) | VodError::Status(_) => {
            format!("Couldn't open this VOD: {error}")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NODE: &str = r#"{"id":"2971823171","title":"Hi","lengthSeconds":120,
        "publishedAt":"2026-12-29T22:22:48Z","viewCount":7,"game":{"displayName":"Chess"},
        "broadcastIdentifier":{"id":"320440554711"},"self":{"isRestricted":true},
        "previewThumbnailURL":"https://vod-secure.twitch.tv/_404/404_processing_320x180.png"}"#;

    #[test]
    fn silent_chunks_in_a_row_are_one_part() {
        let part = |start_ms, end_ms| SilentPart { start_ms, end_ms };
        let mut parts = Vec::new();
        for (start_ms, end_ms) in [(0, 10), (10, 20), (40, 50), (60, 70), (70, 75)] {
            add_silent(&mut parts, start_ms, end_ms);
        }
        assert_eq!(parts, [part(0, 20), part(40, 50), part(60, 75)]);
    }

    #[test]
    fn a_video_of_the_page_is_read() {
        let node: Value = sonic_rs::from_str(NODE).expect("json");
        let listed = listed(5, "someone", &node).expect("a video");
        assert_eq!(listed.view.stream_id.get(), 320_440_554_711);
        assert_eq!(listed.view.length_ms, Some(120_000));
        assert_eq!(listed.view.access, VodAccess::Restricted);
        assert_eq!(listed.view.game.as_deref(), Some("Chess"));
        assert!(listed.view.picture.is_none());
    }

    #[test]
    fn a_private_broadcast_has_a_picture() {
        assert_eq!(
            private_picture("https://d3fi1amfgojobc.cloudfront.net/1a_someone_3_4"),
            Some(ImageKey::from(
                "https://static-cdn.jtvnw.net/cf_vods/d3fi1amfgojobc/1a_someone_3_4//thumb/thumb0-320x180.jpg"
            ))
        );
    }

    #[test]
    fn a_playlist_becomes_pieces_with_its_gaps() {
        let text = "#EXTM3U\n#EXT-X-MAP:URI=\"init-0.mp4\"\n#EXTINF:10.000,\n0.mp4\n\
            #EXT-X-MAP:URI=\"init-1.mp4\"\n#EXTINF:5.000,\n1.mp4\n#EXT-X-ENDLIST\n";
        let timeline = DvrTimeline::parse("https://a/b/index-dvr.m3u8", text);
        let pieces = pieces(&timeline);
        assert_eq!(pieces.len(), 2);
        assert_eq!((pieces[1].start_ms, pieces[1].end_ms), (10_000, 15_000));
        assert_eq!((pieces[0].init, pieces[1].init), (Some(0), Some(1)));
        assert_eq!(pieces[1].missing_ms, 0);
    }

    #[test]
    fn a_broadcast_is_written_down_once_and_its_end_too() {
        let vods = Vods::new(Rc::new(Client::new()), None);
        let live = |title: &str| ChannelDetail {
            stream_id: NonZeroU64::new(9),
            stream_start: Some(now_ms()),
            stream_title: Some(title.to_owned()),
            ..crate::app::tests::channel(1, "someone")
        };
        vods.note_live(&live("one"));
        vods.note_live(&live("two"));
        {
            let seen = vods.seen.borrow();
            assert_eq!(seen.broadcasts.len(), 1);
            assert_eq!(seen.broadcasts[0].title, "two");
        }
        vods.note_ended(NonZeroU64::MIN);
        assert_eq!(vods.seen.borrow().broadcasts[0].ended_at_ms, None);
        vods.note_ended(NonZeroU64::new(9).expect("an id"));
        assert!(vods.seen.borrow().broadcasts[0].ended_at_ms.is_some());
    }
}
