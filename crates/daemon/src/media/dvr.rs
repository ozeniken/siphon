//! DVR/VOD playlist discovery and parsing.
//!
//! The live playlist only contains the recent window; the whole broadcast is
//! exposed as a separate DVR playlist. Finding that playlist is a port of
//! twitch-dlp's `getM3u8.ts`:
//!
//! 1. The channel, read by its id, gives the broadcast id and start time.
//! 2. If the broadcast already has a public archive, `PlaybackAccessToken` plus
//!    usher's `/vod/v2/` endpoint yields a master playlist. Only its media
//!    playlist URLs are kept; the master's playback signature does not reach
//!    them. Which one to use is decided later, from the live variant: the two
//!    masters do not agree on `STABLE-VARIANT-ID` (a portrait source is `1920p`
//!    live and `1080p-portrait` archived), so `RESOLUTION` is the key. That
//!    lets the master be fetched without waiting for the live pick.
//! 3. Otherwise Twitch's private DVR path is probed on each VOD domain:
//!    `sha1("{login}_{stream_id}_{start}")[..20]_…/{rendition}/index-dvr.m3u8`,
//!    where the source rendition's directory is `chunked` and every other one is
//!    named after its id.
//!
//! Discovery and refresh run in a background task, in parallel with the live
//! scheduler, so a seek never has to fetch a playlist first.

use std::cell::Cell;
use std::num::NonZeroU16;
use std::num::NonZeroU64;
use std::rc::Rc;
use std::time::Duration;
use std::time::Instant;

use sonic_rs::JsonValueTrait;
use sonic_rs::pointer;
use thiserror::Error;
use tracing::debug;

use crate::constants::MAX_VOD_MANIFEST;
use crate::gql;
use crate::http::Client;
use crate::http::StatusCode;
use crate::http::timeout;
use crate::media::SegmentMeta;
use crate::playlist::Event;
use crate::playlist::InitMap;
use crate::playlist::Playlist;
use crate::query;
use crate::query::Auth;
use crate::query::GqlError;
use crate::query::Operation;
use crate::sha1;
use crate::spool::ConsumerWake;
use crate::time::parse_iso_ms;
use crate::utils::Generation;
use crate::utils::attribute;
use crate::utils::base64_encode;
use crate::utils::hex;
use crate::utils::query_string;
use crate::utils::random_id;
use crate::variant::PLAYBACK_TOKEN;
use crate::variant::Variant;
use crate::variant::VariantKind;
use crate::variant::parse_resolution;
use crate::variant::unavailable_media;
use crate::watch::Watch;

const RECENT_BROADCASTS: Operation = Operation::new(
    "FFZ_RecentBroadcasts",
    "a92c0ad34fdba9b3f5e6125dce4b0acc9373f2b2c06c74c92187749d12f73d4c",
);

/// Twitch's VOD edge hosts. A private DVR lives on exactly one of them.
pub const VOD_DOMAINS: [&str; 12] = [
    "https://ds0h3roq6wcgc.cloudfront.net",
    "https://d2nvs31859zcd8.cloudfront.net",
    "https://d2aba1wr3818hz.cloudfront.net",
    "https://d3c27h4odz752x.cloudfront.net",
    "https://dgeft87wbj63p.cloudfront.net",
    "https://d1m7jfoe9zdc1j.cloudfront.net",
    "https://d3vd9lfkzbru3h.cloudfront.net",
    "https://ddacn6pr5v0tl.cloudfront.net",
    "https://d3aqoihi2n8ty8.cloudfront.net",
    "https://d3fi1amfgojobc.cloudfront.net",
    "https://d2vi6trrdongqn.cloudfront.net",
    "https://d3stzm2eumvgb4.cloudfront.net",
];

/// How often the DVR playlist is re-fetched while something reads the archive.
/// New segments are published about every ten seconds, so refreshing faster only
/// adds load.
const REFRESH: Duration = Duration::from_secs(10);
/// How often it is re-fetched while nobody does. The playlist lists the whole
/// broadcast, so it is large, and all a viewer at the live edge needs from it is
/// where the archive begins. A rewind fetches it at once.
const IDLE_REFRESH: Duration = Duration::from_mins(5);
/// How long a rewind waits for the newest playlist.
const PATIENCE: Duration = Duration::from_secs(3);
/// When to look for the DVR playlist, from the moment the DVR is spawned. The
/// object is not ephemeral - it stays up after the broadcast, and the archive
/// master points at it - so there is nothing to poll: a broadcast that was
/// already live answers at once, and a fresh one needs its first chunk to close.
/// Chunks are whole live segments and at least `TARGETDURATION` long, so nothing
/// can exist for ~10 s; measured on a fresh broadcast, the playlist was
/// published 26.7 s after the broadcast started, hence 30 s and a 45 s retry.
/// The two-minute probe covers the public archive's slower publish (its media
/// playlist can take up to a minute to appear) when every earlier probe ran
/// before either path answered — a recording armed at stream-up must not give
/// up on the head of the broadcast for want of a fourth look.
const DISCOVERY_PROBES: [Duration; 4] = [
    Duration::ZERO,
    Duration::from_secs(30),
    Duration::from_secs(45),
    Duration::from_secs(120),
];
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DvrChunk {
    pub meta: SegmentMeta,
    pub url: String,
    /// The `EXT-X-MAP` in effect, shared with the snapshot it came from. It is
    /// the map itself rather than an index into [`DvrTimeline::maps`], so a
    /// chunk held across a refresh cannot point at another snapshot's map.
    pub map: Option<Rc<InitMap>>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DvrTimeline {
    /// Sorted by `start_ms`.
    pub segments: Vec<DvrChunk>,
    /// The distinct `EXT-X-MAP` objects referenced by the segments.
    pub maps: Vec<Rc<InitMap>>,
    /// End of the newest segment, in broadcast milliseconds.
    pub end_ms: u64,
    /// The playlist published `#EXT-X-ENDLIST`: no more chunks will appear.
    pub ended: bool,
}

impl DvrTimeline {
    /// Parse a media playlist. `base_url` resolves relative segment URIs.
    #[must_use]
    pub fn parse(base_url: &str, text: &str) -> Self {
        let mut timeline = Self::default();
        let mut current_map = None;

        for event in Playlist::new(text).flatten() {
            match event {
                Event::Ended => timeline.ended = true,
                Event::Init(init) => {
                    let uri = resolve_url(base_url, &init.uri);
                    let wanted = InitMap {
                        uri,
                        byterange: init.byterange,
                    };
                    let map = timeline
                        .maps
                        .iter()
                        .find(|map| ***map == wanted)
                        .cloned()
                        .unwrap_or_else(|| {
                            let map = Rc::new(wanted);
                            timeline.maps.push(Rc::clone(&map));
                            map
                        });
                    current_map = Some(map);
                }
                Event::Media(media) => {
                    let url = resolve_url(base_url, media.uri);
                    timeline.end_ms = media.meta.end_ms().get();
                    timeline.segments.push(DvrChunk {
                        meta: media.meta,
                        url,
                        map: current_map.clone(),
                    });
                }
                _ => {}
            }
        }
        timeline
    }

    /// `pdt - elapsed` for the segment at `index`, the broadcast's wall-clock
    /// origin. Both sources should agree on this constant.
    #[must_use]
    pub fn origin_ms(&self, index: usize) -> Option<i64> {
        let segment = self.segments.get(index)?;
        let pdt = segment.meta.pdt_ms?;
        Some(pdt.as_i64() - i64::try_from(segment.meta.start_ms.get()).ok()?)
    }
}

/// The live variant being recorded or watched.
///
/// Its `STABLE-VARIANT-ID` is *not* what the archive master publishes: the same
/// portrait source is `1920p` live and `1080p-portrait` in the archive, and a
/// landscape source can be `chunked` there. `RESOLUTION` is the only field both
/// masters agree on, so it is what the archive is really matched by.
#[derive(Clone, Debug)]
struct LiveVariant {
    id: Box<str>,
    res: Option<(NonZeroU16, NonZeroU16)>,
    /// The landscape source, which the private DVR calls `chunked` whatever its
    /// live id is. A portrait source keeps its own directory.
    landscape_source: bool,
}

impl LiveVariant {
    fn new(variant: &Variant) -> Self {
        Self {
            id: variant.id.clone(),
            res: variant.res,
            landscape_source: variant.source && variant.kind == VariantKind::Landscape,
        }
    }

    /// The rendition's directory inside a private DVR.
    fn private_dir(&self) -> &str {
        if self.landscape_source {
            "chunked"
        } else {
            &self.id
        }
    }
}

/// What the DVR knows about its playlist.
#[derive(Default)]
enum DvrSource {
    /// A probe may still find it.
    #[default]
    Undiscovered,
    /// Every probe came back empty: this broadcast has no DVR to use.
    Absent,
    /// The playlist's URL is known; no timeline has been parsed from it yet.
    Found,
    /// The newest timeline.
    Ready(Rc<DvrTimeline>),
}

/// The discovered DVR playlist shared by the refresh task, the media lane and
/// the disk output.
pub struct Dvr {
    variant: LiveVariant,
    /// The mock edge's playlist, which needs no discovery.
    fixed_url: Option<String>,
    source: Watch<DvrSource>,
    /// Set when the daemon drops the stream: the refresh task exits instead of
    /// polling a playlist nobody consumes.
    stop: Cell<bool>,
    /// How many [`Following`] there are.
    followers: Cell<usize>,
    /// When the playlist was last asked for, whatever came of it.
    refreshed: Cell<Option<Instant>>,
    /// What the refresh task sleeps on: a first follower, or the stop.
    refresh: Rc<ConsumerWake>,
}

/// Something that reads the archive. The playlist is kept fresh while one lives.
pub struct Following(Rc<Dvr>);

impl Drop for Following {
    fn drop(&mut self) {
        self.0.followers.update(|followers| followers - 1);
    }
}

impl Dvr {
    /// The DVR of `variant`'s broadcast. `url` is supplied in debug mode;
    /// otherwise the background task discovers it from the channel.
    #[must_use]
    pub fn new(variant: &Variant, url: Option<String>) -> Rc<Self> {
        let source = if url.is_some() {
            DvrSource::Found
        } else {
            DvrSource::Undiscovered
        };
        Self::with_source(variant, url, source)
    }

    /// A DVR that is known not to exist.
    #[cfg(test)]
    pub fn absent(variant: &Variant) -> Rc<Self> {
        Self::with_source(variant, None, DvrSource::Absent)
    }

    fn with_source(variant: &Variant, fixed_url: Option<String>, source: DvrSource) -> Rc<Self> {
        Rc::new(Self {
            variant: LiveVariant::new(variant),
            fixed_url,
            source: Watch::new(source),
            stop: Cell::new(false),
            followers: Cell::new(0),
            refreshed: Cell::new(None),
            refresh: ConsumerWake::new(),
        })
    }

    /// Ask the discovery/refresh task to exit.
    pub fn stop(&self) {
        self.stop.set(true);
        self.refresh.wake();
    }

    /// Keeps the playlist fresh for as long as the caller holds the result.
    #[must_use]
    pub fn follow(self: &Rc<Self>) -> Following {
        self.followers.update(|followers| followers + 1);
        self.refresh.wake();
        Following(Rc::clone(self))
    }

    /// When the refresh task asks again.
    fn refresh_at(&self) -> Option<Instant> {
        let every = if self.followers.get() > 0 {
            REFRESH
        } else {
            IDLE_REFRESH
        };
        self.refreshed.get().map(|at| at + every)
    }

    fn is_fresh(&self) -> bool {
        self.refreshed
            .get()
            .is_some_and(|at| at.elapsed() < REFRESH)
    }

    /// Whether the timeline is as good as it gets for `target_ms`: it goes past
    /// it, or was only just fetched.
    #[must_use]
    pub fn covers(&self, target_ms: u64) -> bool {
        match &*self.source.borrow() {
            DvrSource::Ready(timeline) => {
                timeline.ended || target_ms < timeline.end_ms || self.is_fresh()
            }
            DvrSource::Undiscovered | DvrSource::Absent | DvrSource::Found => true,
        }
    }

    /// Subscribe to source and timeline changes, and to every refresh that
    /// brought none.
    pub fn subscribe(&self, wake: &Rc<ConsumerWake>) {
        self.source.subscribe(wake);
    }

    /// Current change counter, for a watcher that does not need the value.
    #[must_use]
    pub const fn generation(&self) -> Generation {
        self.source.generation()
    }

    /// Whether the playlist's URL is known.
    #[must_use]
    pub fn is_found(&self) -> bool {
        matches!(
            *self.source.borrow(),
            DvrSource::Found | DvrSource::Ready(_)
        )
    }

    /// Whether discovery ended without finding a playlist.
    #[must_use]
    pub fn is_absent(&self) -> bool {
        matches!(*self.source.borrow(), DvrSource::Absent)
    }

    fn set_source(&self, source: DvrSource) {
        *self.source.borrow_mut() = source;
        self.source.changed();
    }

    /// The current timeline snapshot. The refresh task replaces the `Rc` instead
    /// of mutating it, so a reader can hold one without blocking the refresh.
    #[must_use]
    pub fn snapshot(&self) -> Option<Rc<DvrTimeline>> {
        match &*self.source.borrow() {
            DvrSource::Ready(timeline) => Some(Rc::clone(timeline)),
            _ => None,
        }
    }

    /// Replace the timeline. A refresh that brought nothing new is not a change:
    /// the disk output counts changes as progress.
    pub(crate) fn set_timeline(&self, timeline: DvrTimeline) {
        self.refreshed.set(Some(Instant::now()));
        if self.snapshot().is_some_and(|current| *current == timeline) {
            self.source.wake();
            return;
        }
        debug!(segments = timeline.segments.len(), "dvr: playlist updated");
        self.set_source(DvrSource::Ready(Rc::new(timeline)));
    }

    /// The chunk that holds `position_ms`, or the first one after it.
    #[must_use]
    pub fn chunk_at(&self, position_ms: u64) -> Option<DvrChunk> {
        let timeline = self.snapshot()?;
        let segments = &timeline.segments;
        let index = segments.partition_point(|segment| segment.meta.end_ms().get() <= position_ms);
        segments.get(index).cloned()
    }

    /// [`Self::chunk_at`], after a refresh where the timeline stops short of the
    /// position. Only a [`Following`] makes that refresh come soon.
    pub async fn newest_chunk_at(&self, position_ms: u64) -> Option<DvrChunk> {
        let wake = ConsumerWake::new();
        self.subscribe(&wake);
        let covered = async {
            while !self.covers(position_ms) {
                wake.wait().await;
            }
        };
        let _ = timeout(PATIENCE, covered).await;
        self.chunk_at(position_ms)
    }
}

/// Whose broadcast to look for.
pub struct Owner {
    pub channel: u64,
    /// The login the broadcast was found under: the private DVR's path names it.
    pub login: String,
}

/// Discover the DVR playlist and keep it fresh while something reads it,
/// independently of the live scheduler. A failed discovery is retried; a failed refresh keeps the last
/// good timeline.
pub fn spawn(client: Rc<Client>, owner: Option<Owner>, dvr: Rc<Dvr>) {
    compio::runtime::spawn(async move {
        let url = match (&dvr.fixed_url, &owner) {
            (Some(url), _) => Some(url.clone()),
            (None, Some(owner)) => probe(&client, owner, &dvr).await,
            (None, None) => None,
        };
        let Some(url) = url else {
            if !dvr.stop.get() {
                debug!("dvr: no playlist after the last probe; giving up");
                dvr.set_source(DvrSource::Absent);
            }
            return;
        };
        while !dvr.stop.get() {
            if let Some(text) = fetch_text(&client, &url, MAX_VOD_MANIFEST).await {
                dvr.set_timeline(DvrTimeline::parse(&url, &text));
            } else {
                debug!("dvr: playlist refresh failed");
                dvr.refreshed.set(Some(Instant::now()));
                dvr.source.wake();
            }
            while !dvr.stop.get()
                && let Some(wait) = dvr
                    .refresh_at()
                    .and_then(|at| at.checked_duration_since(Instant::now()))
            {
                let _ = timeout(wait, dvr.refresh.wait()).await;
            }
        }
        debug!("dvr: stopped");
    })
    .detach();
}

/// Look for the playlist at each of [`DISCOVERY_PROBES`]. `None` when none of
/// them found one, or the DVR was stopped.
async fn probe(client: &Client, owner: &Owner, dvr: &Dvr) -> Option<String> {
    let spawned = Instant::now();
    for probe in DISCOVERY_PROBES {
        // Waiting for a probe is not a retry: the outcome cannot change before
        // the DVR's first chunk exists.
        while !dvr.stop.get()
            && let Some(wait) = (spawned + probe).checked_duration_since(Instant::now())
        {
            let _ = timeout(wait, dvr.refresh.wait()).await;
        }
        if dvr.stop.get() {
            return None;
        }
        if let Some(url) = discover(client, owner, &dvr.variant).await {
            debug!("dvr: playlist discovered");
            dvr.set_source(DvrSource::Found);
            return Some(url);
        }
        debug!(?probe, "dvr: no playlist found");
    }
    None
}

struct DvrVariant {
    /// The archive master's `STABLE-VARIANT-ID`, tried first but often different
    /// from the live one.
    id: Option<String>,
    /// `RESOLUTION`, which both masters publish identically.
    res: Option<(NonZeroU16, NonZeroU16)>,
    url: String,
}

/// Match the live variant in the archive master: by `STABLE-VARIANT-ID` first,
/// then by `RESOLUTION`. `None` means the master has no variant of this
/// orientation, and then there is no archive to use.
///
/// There is deliberately no "first variant" fallback. On a dual-format
/// broadcast Twitch filters the whole portrait group out of the archive master
/// (`com.amazon.ivs.unavailable-media`, `FR_DUALFORMAT_INCOMPATIBLE`), so a
/// recording of the portrait stream would otherwise be handed the landscape
/// archive and splice it in.
///
/// The id alone is not enough. For the same broadcast Twitch published
/// `STABLE-VARIANT-ID="1920p"` (1080x1920) live and `"1080p-portrait"`
/// (1080x1920) in the archive, and the source appears as `"chunked"` there. A
/// dual-orientation broadcast has both orientations in the archive, so falling
/// back to the first variant would silently pick the wrong one; the resolution
/// is what the two masters agree on.
fn choose_variant<'a>(variants: &'a [DvrVariant], live: &LiveVariant) -> Option<&'a DvrVariant> {
    variants
        .iter()
        .find(|variant| variant.id.as_deref() == Some(&*live.id))
        .or_else(|| {
            let res = live.res?;
            variants.iter().find(|variant| variant.res == Some(res))
        })
}

/// The URL of `live`'s DVR playlist, if the broadcast has published one.
async fn discover(client: &Client, owner: &Owner, live: &LiveVariant) -> Option<String> {
    let channel = gql::fetch_by_id(client, None, owner.channel).await?;
    let (stream_id, created_ms) = channel.stream_id.zip(channel.stream_start)?;

    if let Some(variants) = public_vod(client, owner, created_ms).await {
        let chosen = choose_variant(&variants, live);
        debug!(
            live_variant = &*live.id,
            live_res = ?live.res,
            archive_variant = ?chosen.map(|chosen| chosen.id.as_deref()),
            "dvr: matched the live variant against the archive master"
        );
        if let Some(chosen) = chosen {
            return Some(chosen.url.clone());
        }
    }

    private_dvr(
        client,
        &owner.login,
        stream_id,
        created_ms.div_euclid(1_000),
        live.private_dir(),
    )
    .await
}

/// Public VOD: the current broadcast's archive master, fetched through usher.
///
/// The whole master (and its signature) is only used to enumerate the media
/// playlists; their URLs are unsigned and stable.
async fn public_vod(
    client: &Client,
    owner: &Owner,
    stream_created_ms: i64,
) -> Option<Vec<DvrVariant>> {
    let data = ask(
        client,
        &RECENT_BROADCASTS,
        &sonic_rs::json!({ "id": owner.channel.to_string(), "type": "ARCHIVE", "sort": "TIME", "limit": 1 }),
    )
    .await?;

    let broadcast = data.pointer(pointer!["user", "videos", "edges", 0, "node"])?;
    if broadcast.is_null() {
        return None;
    }
    let broadcast_id = broadcast.pointer(pointer!["id"])?.as_str()?.to_owned();
    let broadcast_created = broadcast.pointer(pointer!["createdAt"])?.as_str()?;
    if stream_created_ms > parse_iso_ms(broadcast_created)? {
        return None;
    }

    let master = vod_master(client, None, &owner.login, &broadcast_id)
        .await
        .inspect_err(|error| debug!(%error, "dvr: no archive master"))
        .ok()?;
    let variants = parse_master(&master);
    (!variants.is_empty()).then_some(variants)
}

/// Why Twitch gives no master for a VOD.
#[derive(Debug, Error)]
pub enum VodError {
    #[error("the token: {0}")]
    Token(#[from] GqlError),
    #[error("http: {0}")]
    Http(#[from] crate::http::Error),
    /// Only subscribers may watch it, or nobody in this country.
    #[error("Twitch does not let this account watch it")]
    Restricted,
    #[error("it is gone from Twitch")]
    Gone,
    #[error("Twitch answered {0}")]
    Status(StatusCode),
}

/// The master of the VOD with this id, of the channel with this login.
pub async fn vod_master(
    client: &Client,
    auth: Option<&Auth>,
    login: &str,
    video_id: &str,
) -> Result<String, VodError> {
    let body = PLAYBACK_TOKEN.body(&sonic_rs::json!({
        "isLive": false,
        "login": "",
        "isVod": true,
        "vodID": video_id,
        "playerType": "site",
        "platform": "web"
    }));
    let data = query::answer_data(&query::ask(client, auth, &body).await?)?;
    let token = &data["videoPlaybackAccessToken"];
    let (Some(value), Some(signature)) = (token["value"].as_str(), token["signature"].as_str())
    else {
        return Err(VodError::Gone);
    };
    let session_id = random_id();
    let acmb = base64_encode(
        format!(
            "{{\"AppVersion\":\"5a991ac6-7509-43f9-a4cb-3cc978734936\",\"ClientApp\":\"twilight\",\"URL\":\"https://www.twitch.tv/{login}\"}}"
        )
        .as_bytes(),
    );

    let params = [
        ("acmb", acmb.as_str()),
        // Without this the audio-only DVR is withheld (`FR_AUDIO_DISALLOWED` in
        // com.amazon.ivs.unavailable-media), so a recording of `-q audio_only`
        // would have no archive to fill from.
        ("allow_audio_only", "true"),
        ("allow_source", "true"),
        ("browser_family", "chrome"),
        ("browser_version", "157.0"),
        ("cdm", "wv"),
        ("enable_score", "true"),
        ("include_unavailable", "true"),
        ("lang", "en"),
        // Without this the archive master hides every second orientation: on a
        // dual-format broadcast the portrait variants are listed in
        // `com.amazon.ivs.unavailable-media` as `FR_DUALFORMAT_INCOMPATIBLE` and
        // nothing else in the master refers to them. With it the master is the
        // same set the live one publishes.
        ("multigroup_video", "true"),
        ("os_name", "Windows"),
        ("os_version", "NT 10.0"),
        ("p", "3642389"),
        ("platform", "web"),
        ("play_session_id", session_id.as_str()),
        ("player_backend", "mediaplayer"),
        ("player_version", "1.59.0-rc.1"),
        ("playlist_include_framerate", "true"),
        ("reassignments_supported", "true"),
        ("sig", signature),
        ("supported_codecs", "av1,h265,h264"),
        ("token", value),
        ("transcode_mode", "cbr_v1"),
    ];

    let url = format!(
        "https://usher.ttvnw.net/vod/v2/{video_id}.m3u8?{}",
        query_string(&params)
    );
    let mut response = client.get(&url).await?;
    if response.status == StatusCode::FORBIDDEN {
        return Err(VodError::Restricted);
    }
    if response.status == StatusCode::NOT_FOUND {
        return Err(VodError::Gone);
    }
    if !response.status.is_success() {
        return Err(VodError::Status(response.status));
    }
    let master = response.body.read_to_end(MAX_VOD_MANIFEST).await?;
    String::from_utf8(master).map_err(|_| VodError::Gone)
}

/// Parse the media playlists out of a VOD master. The v2 endpoint publishes
/// `STABLE-VARIANT-ID` values that do **not** always match the live master's, so
/// the resolution is kept as the real matching key.
fn parse_master(text: &str) -> Vec<DvrVariant> {
    crate::variant::log_unavailable_media(&unavailable_media(text), "archive");

    let mut variants = Vec::new();
    let mut stream_inf = None;

    for line in text.lines() {
        let line = line.trim();
        if let Some(attributes) = line.strip_prefix("#EXT-X-STREAM-INF:") {
            stream_inf = Some(attributes);
        } else if !line.is_empty()
            && !line.starts_with('#')
            && let Some(attributes) = stream_inf.take()
        {
            variants.push(DvrVariant {
                id: attribute(attributes, "STABLE-VARIANT-ID").map(str::to_owned),
                res: attribute(attributes, "RESOLUTION").and_then(parse_resolution),
                url: line.to_owned(),
            });
        }
    }

    variants
}

/// Private DVR: probe the SHA-1 path for a few start-time offsets on every
/// domain, exactly like `getM3u8.ts`.
async fn private_dvr(
    client: &Client,
    login: &str,
    stream_id: NonZeroU64,
    start_secs: i64,
    rendition: &str,
) -> Option<String> {
    for offset in [0i64, -1, 1] {
        let (hash, vod_path) = dvr_path(login, stream_id, start_secs, offset);
        for domain in VOD_DOMAINS {
            let url = format!("{domain}/{hash}_{vod_path}/{rendition}/index-dvr.m3u8");
            if let Ok(response) = client.head(&url).await
                && response.status.is_success()
            {
                return Some(url);
            }
        }
    }
    None
}

/// Twitch's private DVR object name: the first 20 hex digits of the SHA-1 of
/// `{login}_{stream_id}_{start}`, plus the unhashed path.
pub fn dvr_path(
    login: &str,
    stream_id: NonZeroU64,
    start_secs: i64,
    offset: i64,
) -> (String, String) {
    let vod_path = format!("{login}_{stream_id}_{}", start_secs + offset);
    let hash = hex(&sha1::digest(vod_path.as_bytes())[..10]);
    (hash, vod_path)
}

/// One query as the signed-out web client: its `data`.
async fn ask(
    client: &Client,
    operation: &Operation,
    variables: &sonic_rs::Value,
) -> Option<sonic_rs::Value> {
    let answer = query::ask(client, None, &operation.body(variables)).await;
    answer.ok()?.pointer(pointer!["data"]).cloned()
}

pub async fn fetch_text(client: &Client, url: &str, limit: usize) -> Option<String> {
    let mut response = client.get(url).await.ok()?;
    if !response.status.is_success() {
        return None;
    }
    let body = response.body.read_to_end(limit).await.ok()?;
    String::from_utf8(body).ok()
}

#[must_use]
pub fn resolve_url(base_url: &str, uri: &str) -> String {
    if uri.starts_with("http://") || uri.starts_with("https://") {
        return uri.to_owned();
    }

    let origin_len = base_url.find("://").map_or(0, |index| index + 3);
    let path_start = base_url[origin_len..]
        .find('/')
        .map_or(base_url.len(), |index| origin_len + index);
    let origin = &base_url[..path_start];

    if let Some(absolute) = uri.strip_prefix('/') {
        return format!("{origin}/{absolute}");
    }

    let path_end = base_url.find('?').unwrap_or(base_url.len());
    let directory = base_url[..path_end]
        .rfind('/')
        .map_or(origin, |slash| &base_url[..slash]);
    format!("{directory}/{uri}")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn res(width: u16, height: u16) -> Option<(NonZeroU16, NonZeroU16)> {
        NonZeroU16::new(width).zip(NonZeroU16::new(height))
    }

    fn live(id: &str, res: Option<(NonZeroU16, NonZeroU16)>) -> LiveVariant {
        LiveVariant {
            id: id.into(),
            res,
            landscape_source: false,
        }
    }

    const DVR: &str = "\
#EXTM3U
#EXT-X-VERSION:3
#EXT-X-TARGETDURATION:12
#EXT-X-PLAYLIST-TYPE:EVENT
#EXT-X-MEDIA-SEQUENCE:0
#EXT-X-TWITCH-ELAPSED-SECS:0.000
#EXT-X-TWITCH-TOTAL-SECS:30.000
#EXTINF:10.000,
dvr/0.ts
#EXTINF:10.000,
dvr/1.ts
#EXTINF:10.000,
dvr/2.ts
";

    #[test]
    fn matches_the_live_variant_in_the_archive_master() {
        const MASTER: &str = "\
#EXTM3U
#EXT-X-STREAM-INF:BANDWIDTH=9073552,STABLE-VARIANT-ID=\"1440p60\"
https://cdn/1440p60/index-dvr.m3u8
#EXT-X-STREAM-INF:BANDWIDTH=4188640,STABLE-VARIANT-ID=\"chunked\"
https://cdn/chunked/index-dvr.m3u8
#EXT-X-STREAM-INF:BANDWIDTH=3100000,STABLE-VARIANT-ID=\"720p60\"
https://cdn/720p60/index-dvr.m3u8
#EXT-X-STREAM-INF:BANDWIDTH=218080,STABLE-VARIANT-ID=\"audio_only\"
https://cdn/audio_only/index-dvr.m3u8
";

        let variants = parse_master(MASTER);
        assert_eq!(
            variants
                .iter()
                .map(|variant| variant.id.as_deref())
                .collect::<Vec<_>>(),
            [
                Some("1440p60"),
                Some("chunked"),
                Some("720p60"),
                Some("audio_only")
            ]
        );
        assert_eq!(
            choose_variant(&variants, &live("720p60", None)).map(|variant| variant.url.as_str()),
            Some("https://cdn/720p60/index-dvr.m3u8")
        );
        // No id and no resolution: refuse rather than record another
        // orientation's archive.
        assert!(choose_variant(&variants, &live("480p30", None)).is_none());
        // A live resolution the archive does not have is refused the same way.
        assert!(choose_variant(&variants, &live("1080p60", res(1080, 1920))).is_none());
    }

    /// Twitch does not keep `STABLE-VARIANT-ID` in sync between the live master
    /// and the archive master: for the same broadcast the portrait source was
    /// `1920p` live and `1080p-portrait` in the archive. The archive master a
    /// dual-orientation broadcast publishes has both, so matching the id alone
    /// would fall through to the first (landscape) variant and quietly record
    /// the wrong track.
    #[test]
    fn matches_a_renamed_portrait_variant_by_resolution() {
        const MASTER: &str = "\
#EXTM3U
#EXT-X-STREAM-INF:BANDWIDTH=6389220,RESOLUTION=1920x1080,STABLE-VARIANT-ID=\"chunked\"
https://cdn/chunked/index-dvr.m3u8
#EXT-X-STREAM-INF:BANDWIDTH=3228115,RESOLUTION=1080x1920,STABLE-VARIANT-ID=\"1080p-portrait\"
https://cdn/1080p-portrait/index-dvr.m3u8
";
        let variants = parse_master(MASTER);
        assert_eq!(variants[0].res, res(1920, 1080));
        assert_eq!(variants[1].res, res(1080, 1920));
        assert_eq!(
            choose_variant(&variants, &live("1920p", res(1080, 1920)))
                .map(|variant| variant.id.as_deref()),
            Some(Some("1080p-portrait"))
        );
    }

    // Miri cannot call into AWS-LC.
    #[cfg(not(miri))]
    #[test]
    fn builds_the_private_dvr_path() {
        let id = NonZeroU64::new(123).expect("nonzero");
        let (hash, path) = dvr_path("sunnys", id, 1_794_119_852, 0);
        assert_eq!(hash, "22de0f875bc867cf4d8f");
        assert_eq!(path, "sunnys_123_1794119852");

        let (hash, path) = dvr_path("sunnys", id, 1_794_119_852, -1);
        assert_eq!(path, "sunnys_123_1794119851");
        assert_eq!(hash, hex(&sha1::digest(path.as_bytes())[..10]));
    }

    #[test]
    fn parses_positions_and_resolves_urls() {
        let timeline = DvrTimeline::parse("http://127.0.0.2:8000/index-dvr.m3u8", DVR);
        assert_eq!(timeline.segments.len(), 3);
        assert_eq!(timeline.end_ms, 30_000);
        assert_eq!(
            timeline.segments[1].meta.start_ms,
            crate::media::BroadcastMs::new(10_000)
        );
        assert_eq!(timeline.segments[1].url, "http://127.0.0.2:8000/dvr/1.ts");
    }

    #[test]
    fn the_playlist_is_asked_for_slowly_until_something_reads_the_archive() {
        let dvr = Dvr::new(
            &crate::variant::debug_variant("mock"),
            Some("mock".to_owned()),
        );
        assert!(dvr.refresh_at().is_none(), "the first one is due at once");
        dvr.set_timeline(DvrTimeline::parse("http://host/index-dvr.m3u8", DVR));
        let at = dvr.refreshed.get().expect("just set");
        assert_eq!(dvr.refresh_at(), Some(at + IDLE_REFRESH));
        let (one, two) = (dvr.follow(), dvr.follow());
        assert!(dvr.refresh.take_signal(), "the refresh task looks again");
        drop(one);
        assert_eq!(dvr.refresh_at(), Some(at + REFRESH));
        drop(two);
        assert_eq!(dvr.refresh_at(), Some(at + IDLE_REFRESH));
    }

    /// A viewer at the live edge leaves the playlist minutes old, and a rewind to
    /// a part it does not list yet must not fail for that.
    #[cfg(not(miri))]
    #[test]
    fn a_rewind_past_an_old_playlist_waits_for_the_new_one() {
        compio::runtime::Runtime::new().unwrap().block_on(async {
            let dvr = Dvr::new(
                &crate::variant::debug_variant("mock"),
                Some("mock".to_owned()),
            );
            let url = "http://host/index-dvr.m3u8";
            dvr.set_timeline(DvrTimeline::parse(url, DVR));
            let old = Instant::now().checked_sub(IDLE_REFRESH / 2);
            dvr.refreshed.set(old);
            assert!(dvr.covers(29_000));
            assert!(!dvr.covers(35_000));

            let longer = format!("{DVR}#EXTINF:10.000,\ndvr/3.ts\n");
            let (chunk, ()) = futures_util::join!(dvr.newest_chunk_at(35_000), async {
                compio::time::sleep(Duration::from_millis(10)).await;
                dvr.set_timeline(DvrTimeline::parse(url, &longer));
            });
            assert_eq!(chunk.expect("listed").url, "http://host/dvr/3.ts");
            // Nothing newer to wait for.
            assert!(dvr.newest_chunk_at(45_000).await.is_none());
        });
    }

    #[test]
    fn tracks_map_changes() {
        const MAPS: &str = "\
#EXTM3U
#EXT-X-MAP:URI=\"init-a.mp4\"
#EXTINF:10.000,
0.ts
#EXT-X-MAP:URI=\"init-b.mp4\",BYTERANGE=\"100@5\"
#EXTINF:10.000,
1.ts
";
        let timeline = DvrTimeline::parse("http://host/index-dvr.m3u8", MAPS);
        assert_eq!(timeline.maps.len(), 2);
        assert_eq!(timeline.maps[0].uri, "http://host/init-a.mp4");
        assert_eq!(timeline.maps[1].byterange, Some((5, 100)));
        assert!(Rc::ptr_eq(
            timeline.segments[0].map.as_ref().expect("map"),
            &timeline.maps[0]
        ));
        assert!(Rc::ptr_eq(
            timeline.segments[1].map.as_ref().expect("map"),
            &timeline.maps[1]
        ));
    }

    /// The private DVR has one directory per rendition; only the landscape source
    /// is called `chunked`. Handing its playlist to any other rendition would
    /// splice the source, or the other orientation, into the recording.
    #[test]
    fn a_private_dvr_is_probed_at_the_live_renditions_own_directory() {
        let variant = |id: &str, kind, source| Variant {
            score: None,
            url: "".into(),
            id: id.into(),
            kind,
            res: None,
            source,
            bandwidth: None,
        };
        let dir = |variant| LiveVariant::new(&variant).private_dir().to_owned();
        assert_eq!(
            dir(variant("1080p60", VariantKind::Landscape, true)),
            "chunked"
        );
        assert_eq!(
            dir(variant("720p60", VariantKind::Landscape, false)),
            "720p60"
        );
        assert_eq!(
            dir(variant("1080p60-portrait", VariantKind::Portrait, true)),
            "1080p60-portrait"
        );
    }

    #[test]
    fn chunks_are_found_by_time_and_an_unchanged_refresh_is_not_a_change() {
        const URL: &str = "http://127.0.0.2:8000/index-dvr.m3u8";
        let dvr = Dvr::new(
            &crate::variant::debug_variant("http://127.0.0.2:8000"),
            Some(URL.to_owned()),
        );
        assert!(dvr.is_found() && dvr.snapshot().is_none());
        dvr.set_timeline(DvrTimeline::parse(URL, DVR));
        let start = |position| {
            dvr.chunk_at(position)
                .map(|chunk| chunk.meta.start_ms.get())
        };
        assert_eq!(start(0), Some(0));
        assert_eq!(start(15_000), Some(10_000));
        assert_eq!(start(20_000), Some(20_000));
        assert_eq!(
            start(30_000),
            None,
            "past the published end is the live edge"
        );

        let seen = dvr.generation();
        dvr.set_timeline(DvrTimeline::parse(URL, DVR));
        assert_eq!(dvr.generation(), seen);
        dvr.set_timeline(DvrTimeline::parse(URL, &format!("{DVR}#EXT-X-ENDLIST\n")));
        assert_ne!(dvr.generation(), seen);
    }

    #[test]
    fn resolves_absolute_and_root_relative_urls() {
        assert_eq!(
            resolve_url("http://host/a/index.m3u8", "https://cdn/x.ts"),
            "https://cdn/x.ts"
        );
        assert_eq!(
            resolve_url("http://host/a/index.m3u8", "/x.ts"),
            "http://host/x.ts"
        );
    }
}
