//! Serializable state shared by the Siphon backend and its UI.
//!
//! Every type in this module crosses the RPC, so the two sides cannot drift:
//! the daemon builds these values and the UI renders them. Behavior (config
//! files, GQL, Hermes, pipelines) stays in the daemon; this crate only owns
//! the shape and the frame codec.

use std::num::NonZeroU16;
use std::num::NonZeroU32;
use std::num::NonZeroU64;

use serde::Deserialize;
use serde::Serialize;

use crate::settings::PreferredQuality;

/// Monotonic protocol revision. Both sides refuse a mismatch before decoding
/// anything else, so a stale UI gets a typed error instead of a panic.
pub const PROTOCOL_VERSION: u16 = 54; // Arbitrary until release.

/// First field of `Hello`; a cheap guard against a client that connected to
/// the wrong endpoint or some unrelated local service.
pub const MAGIC: u32 = 0x5349_5048; // "SIPH"

/// Largest accepted frame. Rejected before allocating the payload.
pub const MAX_FRAME: usize = 1024 * 1024;

/// Largest avatar [`Request::GetAvatar`] will return.
///
/// Well under [`MAX_FRAME`]: the payload is one `Vec<u8>`, and an oversized
/// picture has to fail as *that picture* rather than as a frame that takes the
/// whole connection down. Twitch's profile pictures are tens of kilobytes.
pub const MAX_AVATAR: usize = 512 * 1024;

/// Largest emote image [`Request::GetEmoteImage`] will return. Large animated
/// emotes come close to it; it has to stay under [`MAX_FRAME`].
pub const MAX_EMOTE_IMAGE: usize = 960 * 1024;

/// Largest stream preview [`Request::GetPreview`] will return. They are tens of
/// kilobytes.
pub const MAX_PREVIEW: usize = 512 * 1024;

/// What quality a request asks for: an exact variant id, or a height cap.
///
/// Keeping them distinct matters: an exact id that happens to look like
/// a height (`720p`) is still an exact id and wins by name, while a
/// height cap resolves to the best rendition at or below it.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum QualityRef {
    /// An exact Twitch `STABLE-VARIANT-ID`.
    Exact(Box<str>),
    /// A height cap in pixels (the preferred-quality setting).
    Height(NonZeroU16),
}

impl QualityRef {
    /// An exact variant id, from user-typed text.
    #[must_use]
    pub fn exact(text: &str) -> Self {
        Self::Exact(text.into())
    }
}

impl std::fmt::Display for QualityRef {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Exact(id) => formatter.write_str(id),
            Self::Height(height) => write!(formatter, "{height}p"),
        }
    }
}

/// Identity of one pipeline: a Twitch channel id and an optional
/// `STABLE-VARIANT-ID`. `None` means the monitor's best variant.
///
/// The id, not the login: the daemon already holds `config.channels[].id`, and
/// a login is a name the Channels list can resolve, not an identity. The UI
/// resolves the login for display from its channel list.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct StreamKey {
    /// Twitch channel id. Display and attribution; it is not the identity of a
    /// broadcast, so a restream reuses it.
    pub channel: u64,
    /// Twitch's `BROADCAST-ID`. This *is* the identity: a streamer who ends and
    /// restarts is a different stream, and a lane watching the old one must not
    /// silently inherit the new one. `None` means "not resolved yet".
    pub stream_id: Option<NonZeroU64>,
    /// What quality was asked for: an exact `STABLE-VARIANT-ID`
    /// (`chunked`, `720p60`, `audio_only`, ...), a height cap, or the
    /// default (best) rendition when `None`.
    pub quality: Option<QualityRef>,
    pub origin: Origin,
}

/// Where a lane's media comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Origin {
    /// Twitch, as the broadcast goes on.
    Live,
    /// The daemon's own disk: see [`RecordingView::key`].
    Recording,
    /// What Twitch kept of a past broadcast: see [`VodView::key`].
    Vod,
}

impl StreamKey {
    /// A key for a request that has not resolved its broadcast yet.
    #[must_use]
    pub const fn new(channel: u64, quality: Option<QualityRef>) -> Self {
        Self {
            channel,
            stream_id: None,
            quality,
            origin: Origin::Live,
        }
    }

    /// Whether it is a past broadcast: one with an end, that nothing is added to.
    #[must_use]
    pub const fn is_past(&self) -> bool {
        !matches!(self.origin, Origin::Live)
    }

    /// The same key, pinned to the broadcast it turned out to be.
    #[must_use]
    pub fn with_stream(self, stream_id: NonZeroU64) -> Self {
        Self {
            stream_id: Some(stream_id),
            ..self
        }
    }
}

/// How a request names a channel the daemon may not know yet.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[allow(variant_size_differences, reason = "a login is text")]
pub enum ChannelRef {
    Id(u64),
    /// What somebody typed.
    Login(String),
}

/// One recording on the daemon's disk that nothing writes any more.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct RecordingView {
    /// The broadcast that was recorded.
    pub stream_id: NonZeroU64,
    /// The `STABLE-VARIANT-ID` it was recorded in.
    pub variant: Box<str>,
    /// Whose broadcast it was. A recording made before Siphon wrote that down
    /// does not say.
    pub source: Option<RecordedChannel>,
    /// When what it holds was on air, in milliseconds since the Unix epoch.
    pub recorded_at_ms: i64,
    /// Its first and its last moment, in broadcast milliseconds.
    pub start_ms: u64,
    pub end_ms: u64,
    pub bytes: u64,
}

/// The channel of a recording, as it was then.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct RecordedChannel {
    pub id: u64,
    pub login: String,
    pub title: String,
}

impl RecordingView {
    /// What a lane that plays this recording is opened with. The daemon finds it
    /// by the broadcast and the variant; the channel is 0, which Twitch gives to
    /// nobody, when the recording does not name one.
    #[must_use]
    pub fn key(&self) -> StreamKey {
        StreamKey {
            channel: self.source.as_ref().map_or(0, |source| source.id),
            stream_id: Some(self.stream_id),
            quality: Some(QualityRef::Exact(self.variant.clone())),
            origin: Origin::Recording,
        }
    }
}

/// One past broadcast that Twitch still has.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct VodView {
    pub channel: u64,
    pub stream_id: NonZeroU64,
    pub title: String,
    pub game: Option<String>,
    pub started_at_ms: i64,
    /// `None` when Siphon did not see it end.
    pub length_ms: Option<u64>,
    pub views: Option<u64>,
    pub access: VodAccess,
}

/// Who Twitch shows a VOD to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum VodAccess {
    Public,
    /// The signed-in account may not watch it.
    Restricted,
    /// It is not on the channel's page. Siphon knows of it because it saw the
    /// broadcast.
    Private,
}

impl VodView {
    /// What a lane that plays this VOD is opened with, in one of
    /// [`VodDetail::qualities`].
    #[must_use]
    pub const fn key(&self, quality: Option<QualityRef>) -> StreamKey {
        StreamKey {
            channel: self.channel,
            stream_id: Some(self.stream_id),
            quality,
            origin: Origin::Vod,
        }
    }
}

/// What playing a VOD needs, which is only known once it is opened.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VodDetail {
    /// Best first.
    pub qualities: Vec<QualityView>,
    /// Whether it is offered without a picture too, as [`AUDIO_ONLY`].
    pub audio_only: bool,
    /// When its first moment was on air, in milliseconds since the Unix epoch.
    pub started_at_ms: i64,
    pub end_ms: u64,
}

/// Where a lane is playing.
///
/// Externally tagged, not `#[serde(tag = ...)]`: an internally tagged enum is
/// deserialized through `deserialize_any`, which postcard refuses
/// (`WontImplement`), so a tagged version makes every `StreamOpen`/
/// `StreamUpdate`/`StreamSeek` undecodable on the wire.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PlaybackPosition {
    /// The live edge. Never faster than the source, so this is where a viewer
    /// that has caught up sits.
    Live,
    /// An absolute point, in milliseconds since the start of the broadcast.
    Absolute { pts_ms: u64 },
}

/// What a lane is doing, sent when it changes and as a drift correction every
/// five seconds. The daemon predicts the playhead from this; it is the whole of
/// the flow control.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct StreamPlayback {
    pub position: PlaybackPosition,
    /// `0.25..=4.0`. Above 1.0 is catch-up; the client stalls when it runs dry.
    pub rate: f32,
    /// How far ahead of the playhead the client may be pushed. This is the
    /// client's RAM, clamped to `1_000..=120_000` by the daemon.
    pub buffer_ms: u32,
    /// The daemon may serve a lower quality than the key asks for while the
    /// connection cannot carry that one, or while `lines` needs no more.
    pub adaptive: bool,
    /// How many lines of picture are of use, for a stream drawn small. `None`
    /// is all of them.
    pub lines: Option<NonZeroU16>,
    /// The stream the person is watching, as opposed to one beside it: it is
    /// lowered last and raised first.
    pub focused: bool,
}

/// One codec's configuration record, sent once and reliably before any object.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum VideoCodec {
    H264,
    H265,
    Av1,
}

/// Video configuration. `extradata` is the raw `avcC` / `hvcC` / `av1C` record,
/// which is bit-for-bit what `avcodec_open2` takes, so the daemon never models
/// parameter sets and a new codec needs no new message.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VideoConfig {
    pub codec: VideoCodec,
    pub extradata: Vec<u8>,
    pub timescale: u32,
    pub width: u32,
    pub height: u32,
    /// Broadcast-ms origin of the container video clock: container
    /// pts ticks convert to broadcast ms as
    /// `ticks * 1000 / timescale + origin_ms`. The client adds it
    /// when reporting consumed position for flow control (its own
    /// frame pts are container-based; the daemon's playhead is
    /// broadcast-based). `None` until the producer's anchor is known.
    pub origin_ms: Option<i64>,
}

/// Audio configuration: raw AAC, no ADTS, with the `AudioSpecificConfig` in
/// `extradata`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AudioConfig {
    pub extradata: Vec<u8>,
    pub timescale: u32,
    pub sample_rate: u32,
    pub channels: u8,
    /// [`VideoConfig::origin_ms`] for a stream that has no picture to carry it.
    pub origin_ms: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StreamConfig {
    pub video: Option<VideoConfig>,
    pub audio: Option<AudioConfig>,
}

impl StreamConfig {
    /// The origin of the clock that playback is measured on: the picture's, or
    /// the sound's where that is all there is.
    #[must_use]
    pub fn origin_ms(&self) -> Option<i64> {
        self.video.as_ref().map_or_else(
            || self.audio.as_ref().and_then(|audio| audio.origin_ms),
            |video| video.origin_ms,
        )
    }

    /// Replaces what [`origin_ms`](Self::origin_ms) returns.
    pub const fn set_origin_ms(&mut self, origin_ms: Option<i64>) {
        if let Some(video) = &mut self.video {
            video.origin_ms = origin_ms;
        } else if let Some(audio) = &mut self.audio {
            audio.origin_ms = origin_ms;
        }
    }

    /// Whether there is sound and no picture.
    #[must_use]
    pub const fn is_sound_only(&self) -> bool {
        self.video.is_none() && self.audio.is_some()
    }
}

/// Where the daemon actually started.
///
/// The client discards decoded frames until its own target. `trimmed` is true
/// when the request had to be clamped forward because it fell outside the
/// retained window.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct StreamStarted {
    pub start_pts_ms: u64,
    pub start_sequence: u64,
    pub trimmed: bool,
}

/// One attached lane, for the UI's rows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum LaneState {
    Attached,
    /// Feeding, but the client's buffer is full.
    Paused,
    /// The window no longer holds the position.
    Starved,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LaneView {
    pub key: StreamKey,
    pub state: LaneState,
    /// Where the client says it is.
    pub position_ms: u64,
    /// Where the daemon thinks it is, after rate and elapsed time.
    pub playhead_ms: u64,
    /// How far ahead of the playhead the daemon has pushed.
    pub buffered_ahead_ms: u64,
    pub dropped_video: u32,
    /// True while the picture is smeared and waiting for the next IDR.
    pub recovering: bool,
    /// The `STABLE-VARIANT-ID` served instead of what `key` asks for. Only an
    /// adaptive lane has one.
    pub lowered: Option<Box<str>>,
    /// Whether that is because the connection is too slow, and not because the
    /// client needs no more lines.
    pub slow: bool,
}

/// One followed channel.
///
/// `record` is the per-channel monitor: true starts a recording pipeline on
/// `stream-up`. Only what makes the daemon *do* something is here; the
/// notification switches belong to the client and live in its own settings file
/// (`siphon_shared::settings`).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Channel {
    pub login: String,
    pub id: u64,
    pub display_name: Option<String>,
    pub record: bool,
    pub presence: Presence,
    pub rules: ChannelRules,
}

/// How the daemon treats one channel where that differs from the others. `None`
/// follows the setting for all channels.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ChannelRules {
    /// The quality "record when live" records.
    pub quality: Option<PreferredQuality>,
    /// Also record the other orientation of a dual-format broadcast.
    pub vertical_copy: Option<bool>,
    pub keep: Option<Keep>,
    /// Where this channel's recordings go instead of [`Config::record_dir`].
    pub folder: Option<String>,
    pub claim_chests: bool,
}

impl Default for ChannelRules {
    fn default() -> Self {
        Self {
            quality: None,
            vertical_copy: None,
            keep: None,
            folder: None,
            claim_chests: true,
        }
    }
}

/// How long a finished recording stays on disk.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Keep {
    #[default]
    Forever,
    Week,
    TwoWeeks,
    Month,
    ThreeMonths,
}

impl Keep {
    pub const ALL: [Self; 5] = [
        Self::Forever,
        Self::Week,
        Self::TwoWeeks,
        Self::Month,
        Self::ThreeMonths,
    ];

    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Forever => "Forever",
            Self::Week => "7 days",
            Self::TwoWeeks => "14 days",
            Self::Month => "30 days",
            Self::ThreeMonths => "90 days",
        }
    }

    /// `None` keeps it for good.
    #[must_use]
    pub const fn days(self) -> Option<u64> {
        match self {
            Self::Forever => None,
            Self::Week => Some(7),
            Self::TwoWeeks => Some(14),
            Self::Month => Some(30),
            Self::ThreeMonths => Some(90),
        }
    }
}

/// How channels are recorded unless their [`ChannelRules`] say otherwise.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct RecordingRules {
    /// The quality "record when live" records. "Record once" names its own.
    pub quality: PreferredQuality,
    pub keep: Keep,
    /// Recording stops while its disk has less than this free; `0` never does.
    pub min_free_gb: u32,
}

/// Which channels earn first, as channel ids.
///
/// Due streaks go first, then whatever is being watched, then points. A followed
/// channel that a list lacks comes after the ones it has, in the order the
/// channels were added.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Priorities {
    pub streaks: Vec<u64>,
    pub points: Vec<u64>,
}

/// `order`, with the followed channels it lacks at its end and without those no
/// longer followed.
#[must_use]
pub fn ranked(order: &[u64], followed: &[u64]) -> Vec<u64> {
    let known = order.iter().filter(|id| followed.contains(id));
    let new = followed.iter().filter(|id| !order.contains(id));
    known.chain(new).copied().collect()
}

/// Whether Twitch still knows a followed channel. Siphon never removes one by
/// itself: a banned or deleted channel can come back.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Presence {
    #[default]
    Found,
    /// Twitch stopped returning it, and the user has not said what to do.
    Missing,
    /// The user keeps it, so they are not asked again until it was back.
    Kept,
}

/// Reads what [`ser_opt_u128_id`] writes. A JSON file may also carry a plain
/// number.
fn de_opt_u128_id<'de, D>(deserializer: D) -> Result<Option<u128>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Id {
        Hex(String),
        Number(u64),
    }
    if !deserializer.is_human_readable() {
        return Option::deserialize(deserializer);
    }
    Option::<Id>::deserialize(deserializer)?
        .map(|id| match id {
            Id::Number(id) => Ok(u128::from(id)),
            Id::Hex(text) => {
                let text = text.trim();
                u128::from_str_radix(text.strip_prefix("0x").unwrap_or(text), 16)
                    .map_err(|_| serde::de::Error::custom("the id is not a 128-bit hex string"))
            }
        })
        .transpose()
}

/// Writes an optional `u128` id: as the integer itself on the wire, as
/// zero-padded hex in human-readable formats (the JSON config files
/// existing installs already carry).
#[allow(
    clippy::ref_option,
    reason = "serde's serialize_with passes &Option<T> by convention"
)]
fn ser_opt_u128_id<S>(id: &Option<u128>, serializer: S) -> Result<S::Ok, S::Error>
where
    S: serde::Serializer,
{
    match id {
        Some(id) if serializer.is_human_readable() => {
            serializer.serialize_some(&format!("{id:032x}"))
        }
        Some(id) => serializer.serialize_some(id),
        None => serializer.serialize_none(),
    }
}

/// Reads an optional ms-epoch timestamp. Older config files wrote `0` for
/// "none".
fn de_opt_i64_zero_none<'de, D>(deserializer: D) -> Result<Option<i64>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(Option::<i64>::deserialize(deserializer)?.filter(|at| *at != 0))
}

/// Who this daemon is acting as, cached from the token.
///
/// Not a credential: the token itself is in `auth.json` and is authoritative.
/// The id is here because a few queries need the authenticated user's id, and
/// reading it out of the token would be a request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Account {
    pub login: String,
    pub user_id: u64,
    /// The avatar cache content id, resolved at enrollment; `None` until
    /// the account's picture has been fetched (or after an upgrade whose
    /// older files never recorded one).
    #[serde(
        default,
        deserialize_with = "de_opt_u128_id",
        serialize_with = "ser_opt_u128_id"
    )]
    pub avatar: Option<u128>,
}

/// Where a TV device-flow login currently stands. This is state, not a
/// request/response pair: a UI reconnecting mid-flow resumes showing the
/// code from the snapshot alone.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum LoginPhase {
    /// No login in progress.
    #[default]
    Idle,
    /// Waiting for the user to approve the code in their browser.
    Pending {
        /// The code the user types at the verification page, verbatim.
        user_code: String,
        /// Where the user approves the code.
        verification_uri: String,
        /// When the code stops being usable, ms since the unix epoch.
        expires_at_ms: i64,
    },
    /// Approved; the daemon is exchanging and storing the credential.
    Authorizing,
    /// The attempt failed; the string is the user-readable reason.
    Failed(String),
}

/// The daemon's login state as the UI renders it.
///
/// Who is signed in (the same identity the config caches, mirrored here
/// so the row follows the credential rather than the file), where an
/// enrollment stands, and whether the stored credential stopped working
/// and wants a fresh login.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct AuthView {
    pub account: Option<Account>,
    pub phase: LoginPhase,
    /// The TV credential was rejected (revoked, rotated elsewhere, or
    /// expired): signed out until the user logs in again. Fires once per
    /// transition into this state, never per retry.
    pub login_again: bool,
    /// The current TV token was granted `chat:edit`, so chat sending can
    /// work. Existing tokens enrolled before the scope was requested answer
    /// false; the dock then asks for a fresh sign-in instead of offering a
    /// composer that can never send.
    pub chat_edit: bool,
}

/// One watch-streak attempt's persisted progress.
///
/// Heartbeats sent toward counting this channel's streak on one
/// broadcast, the round/rest state machine over them (rounds of 15
/// events, 30 min rests, at most 3 rounds), and the last streak stamp
/// Twitch confirmed, against which a newer stamp restarts the attempt
/// instead of settling it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct StreakAttempt {
    pub channel_id: u64,
    /// The broadcast this attempt belongs to; a different live broadcast
    /// restarts it. `None` before the first heartbeat names one.
    pub broadcast_id: Option<u64>,
    /// Minute-watched events sent in the current round.
    pub events_in_round: u32,
    /// Rounds already completed on this broadcast (0-based count).
    pub round: u32,
    /// Ms epoch until which this channel rests; `None` = not resting.
    #[serde(default, deserialize_with = "de_opt_i64_zero_none")]
    pub rest_until_ms: Option<i64>,
    /// Ms epoch of the last heartbeat sent for this attempt.
    #[serde(default, deserialize_with = "de_opt_i64_zero_none")]
    pub last_event_ms: Option<i64>,
    /// The last streak value Twitch confirmed for this channel.
    pub last_value: u32,
    /// Its `achievedAt`, ms epoch; `None` = never confirmed.
    #[serde(default, deserialize_with = "de_opt_i64_zero_none")]
    pub last_achieved_ms: Option<i64>,
}

/// Persisted watchpoints state.
///
/// Streak attempts in flight and bonus claim ids already redeemed (a
/// claim is one-shot; the id set is what stops a catch-up read from
/// claiming the same chest twice).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct WatchpointsState {
    pub attempts: Vec<StreakAttempt>,
    pub claimed: Vec<String>,
}

/// How the admin surface may be reached beyond the local pipe/socket.
///
/// `listen` is empty by default: a local install has no network surface at all.
/// A non-empty vector is the whole gate — a remote client gets the full intent
/// set, because the operator of a remote daemon is the same person as this one.
/// There is deliberately no per-intent capability list.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Network {
    /// `host:port` addresses to bind the Riffle listener on.
    pub listen: Vec<String>,
}

/// The persisted daemon configuration.
///
/// Only what makes the daemon act belongs here. What the client shows and says
/// — the notification switches, the word filter, the channel order — is in the
/// client's own settings file, so two clients on one daemon can differ.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
#[allow(clippy::struct_excessive_bools)]
pub struct Config {
    pub version: u64,
    pub channels: Vec<Channel>,
    /// Where complete broadcasts are recorded, one directory per broadcast.
    /// `None` (or empty) disables recording; the daemon otherwise reports that
    /// recording needs a directory.
    pub record_dir: Option<String>,
    /// Record both orientations of a dual-format broadcast. A single-format
    /// broadcast is always recorded, whichever orientation it carries, so this
    /// only ever adds a second recording: it never changes *what* is recorded
    /// as the primary.
    pub record_dual_format: bool,
    pub recording: RecordingRules,
    pub priorities: Priorities,
    /// Resolve third-party (7TV/BTTV/FFZ) emote codes into images in chat.
    /// The daemon resolves segments for every client, so this is daemon
    /// config rather than a client preference. Off still renders Twitch
    /// emote ranges; it only drops the third-party segments.
    pub chat_third_party_emotes: bool,
    /// Who this daemon is acting as, cached from the token.
    pub account: Option<Account>,
    /// How the admin surface may be reached beyond the local pipe/socket.
    pub network: Network,
    /// One stable device id per install, sent as `X-Device-Id` on authed
    /// points/playback requests. Generated on first load when absent.
    #[serde(
        default,
        deserialize_with = "de_opt_u128_id",
        serialize_with = "ser_opt_u128_id"
    )]
    pub device_id: Option<u128>,
    /// Watch-streak attempts and redeemed claim ids (see
    /// [`WatchpointsState`]).
    pub watchpoints: WatchpointsState,
    /// Send minute-watched heartbeats for channels nobody watches, work streak
    /// attempts, and claim bonus chests on the user's behalf. Off still reads
    /// the streak list and points balance for display, and still sends the
    /// minutes of the streams a window plays. Drops have their own switch.
    pub watchpoints_active: bool,
    /// Claim each drop as soon as it is finished. Off leaves them to
    /// [`Request::ClaimDrop`].
    pub claim_drops: bool,
}

impl Config {
    /// Current on-disk schema.
    pub const VERSION: u64 = 9;
}

impl Default for Config {
    fn default() -> Self {
        Self {
            version: Self::VERSION,
            channels: Vec::new(),
            record_dir: None,
            record_dual_format: false,
            recording: RecordingRules::default(),
            priorities: Priorities::default(),
            chat_third_party_emotes: true,
            account: None,
            network: Network::default(),
            device_id: None,
            watchpoints: WatchpointsState::default(),
            watchpoints_active: true,
            claim_drops: true,
        }
    }
}

/// Hermes connection health as the UI header renders it. Three static states,
/// so the UI picks a string off the enum without an allocation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum ConnHealth {
    Connected,
    #[default]
    Connecting,
    NoChannels,
}

/// The color a channel's switches and chevron take.
///
/// Two producers, one value: Twitch's `chatColor` is `#RRGGBB`, and a channel
/// that never picked one gets a generated color. The generated one is authored
/// in OKLCH because the palette is — its chromas reach outside sRGB, so packing
/// it down to RGB would change the color the design asks for. Either way the
/// UI only needs the CSS text, which `Display` is; a string on the wire would
/// put an unvalidated value straight into a style property, and cost more than
/// this does.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ChatColor {
    /// Twitch's `chatColor`, packed as `0xRRGGBB`.
    Twitch(u32),
    /// The generated fallback, in thousandths so the type stays `Eq`.
    Generated {
        lightness_milli: u16,
        chroma_milli: u16,
        hue: u16,
    },
}

impl std::fmt::Display for ChatColor {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Twitch(rgb) => write!(formatter, "#{:06x}", rgb & 0x00ff_ffff),
            Self::Generated {
                lightness_milli,
                chroma_milli,
                hue,
            } => write!(
                formatter,
                "oklch(0.{lightness_milli:03} 0.{chroma_milli:03} {hue})"
            ),
        }
    }
}

/// One channel row, as the UI renders it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "each one is a fact of its own about the channel"
)]
pub struct ChannelView {
    pub id: u64,
    /// Whether it is one of the user's channels. A channel somebody only opened
    /// with [`Request::VisitChannel`] is not.
    pub followed: bool,
    pub login: String,
    pub display_name: String,
    /// Twitch's chat color for the channel's switches, with a generated
    /// fallback when Twitch reports none.
    pub chat_color: ChatColor,
    /// The avatar's content id: the 128-bit xxh3 hash of the image bytes,
    /// never a path. `None` until the daemon has the picture.
    ///
    /// A path would only work for a client on the daemon's own machine: the
    /// client fetches the bytes with [`Request::GetAvatar`] and caches them in
    /// its own directory, which is also what makes two channels with the same
    /// picture share one file.
    pub avatar: Option<u128>,
    pub live: bool,
    pub title: Option<String>,
    pub game: Option<String>,
    pub viewers: Option<u32>,
    pub collaboration_viewers: Option<u32>,
    /// The broadcast's real start, from `stream.createdAt`: milliseconds since
    /// the unix epoch, `None` while offline. An uptime or a duration reads
    /// this, never [`Self::last_live_ms`].
    pub stream_start_ms: Option<i64>,
    /// When this channel was last seen live — an *ordering key*, not a start.
    ///
    /// Twitch's `lastBroadcast.startedAt`, and the name is a misnomer: while
    /// live it is roughly the broadcast's start, reported a few seconds after
    /// the real one; while offline it is when that broadcast *ended*. The
    /// accurate start is [`Self::stream_start_ms`] (`stream.createdAt`), so
    /// anything user-visible — an uptime, a duration — reads that one.
    ///
    /// `stream-down` writes the local end time first, so the row never shows
    /// the start of a stream that just stopped, and the next baseline poll
    /// replaces it with Twitch's end time a few seconds off.
    pub last_live_ms: Option<i64>,
    /// Twitch's `BROADCAST-ID` for the active stream; `None` while offline.
    pub stream_id: Option<NonZeroU64>,
    /// The last failure this channel itself hit (a GQL refresh, not the
    /// connection): the row draws a warning when it is set. Pipeline and disk
    /// failures are carried by their own entities and merged in the UI.
    pub error: Option<String>,
    /// Twitch no longer returns this channel: the row offers to remove or keep
    /// it.
    pub missing: bool,
    pub record: bool,
    /// Watchpoints standing for this channel, when the daemon has any:
    /// its streak count, whether the streak needs progress today,
    /// whether this channel currently holds a credited slot, and
    /// whether a bonus chest is waiting to be claimed on it.
    pub points: Option<PointsChannelView>,
}

/// Per-channel points/streak standing, as far as the daemon knows it.
/// Only present when something worth showing exists.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PointsChannelView {
    /// Confirmed streak count from Twitch's streak list.
    pub streak_value: Option<u32>,
    /// This channel currently holds one of the two credited slots.
    pub credited: bool,
    /// A bonus chest is available to claim on this channel.
    pub claim_available: bool,
    /// The account's points on this channel, when the daemon has read them.
    pub balance: Option<u64>,
}

/// What Twitch calls one channel-points reward.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[allow(variant_size_differences, reason = "a UUID is 16 bytes")]
pub enum RewardId {
    /// One the streamer made: Twitch's UUID.
    Custom(u128),
    Automatic(AutomaticReward),
}

/// The rewards every channel has, of which a streamer sets only the price.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum AutomaticReward {
    HighlightMessage,
    /// One message in a chat that only subscribers can write in.
    SubModeMessage,
    RandomEmote,
    ChooseEmote,
    ModifyEmote,
    /// A message whose last emote is drawn large. Paid with Bits.
    GiantEmote,
    /// A message drawn with a [`MessageEffect`]. Paid with Bits.
    MessageEffect,
}

/// What a reward is paid with.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Currency {
    Points,
    Bits,
}

/// A look a chatter can buy for one message.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum MessageEffect {
    EmoteParty,
    RainbowEclipse,
    CosmicAbyss,
}

/// Whether a reward can be redeemed, as far as Twitch's list says. Twitch
/// decides when one is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum RewardState {
    Available,
    /// The streamer is not taking redemptions right now.
    Paused,
    /// Redeemed as often as one stream allows.
    SoldOut,
    /// Redeemed as often as this account may in one stream.
    LimitReached,
    /// Nobody can redeem it until then: milliseconds since the unix epoch.
    Cooldown {
        until_ms: i64,
    },
    SubscribersOnly,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RewardView {
    pub id: RewardId,
    pub title: String,
    /// What the streamer says about it.
    pub prompt: Option<String>,
    pub cost: u64,
    pub currency: Currency,
    /// `0xRRGGBB`.
    pub color: u32,
    /// Fetched like an emote's picture.
    pub image: Option<u128>,
    /// Redeeming it takes a message and nothing else.
    pub needs_text: bool,
    pub state: RewardState,
}

/// A look a [`AutomaticReward::ModifyEmote`] can give an emote.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum EmoteModifier {
    Greyscale,
    Flipped,
    Sunglasses,
    Squished,
    Thinking,
}

/// One of the channel's emotes, as the emote rewards offer it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RewardEmoteView {
    pub id: String,
    pub name: String,
    /// Fetched like any emote's picture.
    pub image: Option<u128>,
    /// [`AutomaticReward::ChooseEmote`] can unlock it as it is.
    pub unlockable: bool,
    /// The emote ids of its modified versions.
    pub modified: Vec<(EmoteModifier, String)>,
}

/// What a channel offers for its points, and for Bits.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RewardsView {
    pub rewards: Vec<RewardView>,
    /// Empty unless one of the emote rewards is on.
    pub emotes: Vec<RewardEmoteView>,
}

/// What Twitch calls one badge.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct BadgeId {
    pub set: String,
    pub version: String,
}

/// The badges to choose from in one place, and the chosen one.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BadgeChoices {
    pub offered: Vec<ChatBadge>,
    pub chosen: Option<BadgeId>,
}

/// How the account looks in one channel's chat, and what it can change.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IdentityView {
    pub login: String,
    pub display_name: String,
    pub color: Option<ChatColor>,
    /// The badges Twitch draws before the name here.
    pub worn: Vec<ChatBadge>,
    /// Worn in every channel without a badge of its own.
    pub global: BadgeChoices,
    /// This channel's badges. A chosen one replaces the global badge here.
    pub channel: BadgeChoices,
}

/// One change to how the account looks. A badge that is `None` is taken off.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum IdentityChange {
    Color(ChatColor),
    GlobalBadge(Option<BadgeId>),
    ChannelBadge(Option<BadgeId>),
}

/// The cheermotes to choose from in one channel.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheersView {
    /// The channel takes Bits.
    pub enabled: bool,
    /// The fewest Bits one message can cheer.
    pub message_minimum: u32,
    /// The fewest Bits one cheermote can stand for.
    pub cheermote_minimum: u32,
    pub cheermotes: Vec<CheermoteView>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheermoteView {
    /// Written before the amount: `Cheer` in `Cheer100`.
    pub prefix: String,
    /// The amount each picture is shown from, lowest first. A picture is
    /// fetched like an emote's.
    pub tiers: Vec<(u32, Option<u128>)>,
}

/// The most Bits one cheermote can stand for.
pub const MAX_CHEERMOTE: u32 = 100_000;

impl CheersView {
    /// The Bits of every cheermote in `text`, in order.
    pub fn amounts<'a>(&'a self, text: &'a str) -> impl Iterator<Item = u32> + 'a {
        text.split_whitespace().filter_map(|word| {
            let prefix = word.trim_end_matches(|c: char| c.is_ascii_digit());
            let bits = word[prefix.len()..].parse().ok().filter(|bits| *bits > 0)?;
            self.cheermotes
                .iter()
                .any(|cheermote| cheermote.prefix.eq_ignore_ascii_case(prefix))
                .then_some(bits)
        })
    }

    /// The Bits that sending `text` costs, or why it cannot be sent.
    ///
    /// # Errors
    /// Says in a few words what is wrong with it.
    pub fn price(&self, text: &str) -> Result<u32, String> {
        let mut total = 0_u32;
        for bits in self.amounts(text) {
            if bits < self.cheermote_minimum {
                return Err(format!(
                    "A cheermote takes at least {} Bits here",
                    self.cheermote_minimum
                ));
            }
            if bits > MAX_CHEERMOTE {
                return Err("One cheermote takes at most 100,000 Bits".to_owned());
            }
            total = total.saturating_add(bits);
        }
        if total == 0 {
            Err("Choose an amount".to_owned())
        } else if total < self.message_minimum {
            Err(format!(
                "This channel takes cheers from {} Bits",
                self.message_minimum
            ))
        } else {
            Ok(total)
        }
    }
}

/// One set of Twitch emotes the account can use.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EmoteSetView {
    /// The channel it belongs to. `None` for Twitch's own.
    pub owner: Option<EmoteOwner>,
    pub emotes: Vec<OwnEmoteView>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EmoteOwner {
    pub channel: u64,
    pub display_name: String,
}

/// An emote the account can use. [`Request::GetEmotePictures`] asks for its
/// picture.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OwnEmoteView {
    pub id: String,
    pub name: String,
}

/// Lifecycle of a pipeline's scheduler.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PipelineState {
    Starting,
    Live,
    Failed,
}

/// Twitch's `STABLE-VARIANT-ID` for the sound without a picture.
pub const AUDIO_ONLY: &str = "audio_only";

/// One quality a broadcast is offered in.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QualityView {
    /// Twitch's `STABLE-VARIANT-ID`, for [`QualityRef::Exact`].
    pub id: Box<str>,
    pub height: NonZeroU16,
    /// Bits per second, as Twitch claims it.
    pub bandwidth: Option<u32>,
    /// The broadcaster's own encode, not one Twitch made from it.
    pub source: bool,
}

/// One running (or last-known) pipeline.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PipelineView {
    pub key: StreamKey,
    pub title: String,
    pub variant: Option<String>,
    /// What a viewer of this broadcast can pick between, best first.
    pub qualities: Vec<QualityView>,
    /// Whether it is offered without a picture too, as [`AUDIO_ONLY`].
    pub audio_only: bool,
    pub state: PipelineState,
    pub recording: bool,
    pub live_edge_ms: Option<u64>,
    pub last_error: Option<String>,
    /// The recorder behind this pipeline, when one is attached.
    pub disk: Option<DiskView>,
}

/// Live counters from the recorder behind one pipeline.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiskView {
    pub active: bool,
    pub bytes: u64,
    pub position_ms: u64,
    pub last_error: Option<String>,
    /// The parts of the broadcast that are on disk, in order and apart. What
    /// lies between two of them is missing, at least so far: the archive
    /// playlist can still fill it.
    pub saved: Vec<SavedSpan>,
}

/// One unbroken stretch of a recorded broadcast, in milliseconds since the
/// broadcast began.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedSpan {
    pub start_ms: u64,
    pub end_ms: u64,
}

/// Why a stream event was published.
///
/// These are edges, not state: `Update::ChannelUpsert` carries an entity and is
/// coalesced per channel, so it can drop the transition a notification is made
/// of. A client applies its own switches and word filter to these.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum StreamEventKind {
    Live,
    Offline,
    Title,
    Game,
}

/// One transition of one channel, with the row as it stood at that moment.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StreamEvent {
    pub kind: StreamEventKind,
    /// Milliseconds since the unix epoch.
    pub at_ms: i64,
    /// What the value was before a `Title` or `Game` event: the old title, or
    /// the old game name. Empty when there was none.
    pub previous: Option<String>,
    /// The channel as it stood when the event was raised.
    pub view: Box<ChannelView>,
}

/// Severity of one event in the daemon's log ring.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum LogLevel {
    Info,
    Error,
}

/// Subsystem that produced a log line.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum LogSource {
    App,
    Auth,
    Channel,
    Cheers,
    Drops,
    Gql,
    Hermes,
    Recording,
    Rewards,
    Variant,
    Watchpoints,
}

impl std::fmt::Display for LogSource {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::App => "app",
            Self::Auth => "auth",
            Self::Channel => "channel",
            Self::Cheers => "cheers",
            Self::Drops => "drops",
            Self::Gql => "gql",
            Self::Hermes => "hermes",
            Self::Recording => "recording",
            Self::Rewards => "rewards",
            Self::Variant => "variant",
            Self::Watchpoints => "watchpoints",
        })
    }
}

/// One line of the daemon's event log.
///
/// The stream identity is carried beside the message rather than folded into
/// it, so the Logs tab can show and filter it: a stream event without the
/// broadcast id and Twitch's `createdAt` is a line nobody can correlate with
/// the recording on disk.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LogEntry {
    /// Monotonic within one daemon process; the UI drops anything it has seen.
    pub seq: u64,
    /// Milliseconds since the unix epoch.
    pub at_ms: i64,
    pub level: LogLevel,
    pub source: LogSource,
    pub message: String,
    /// The channel it is about, unless the message names it.
    pub channel: Option<u64>,
    pub stream_id: Option<NonZeroU64>,
}

/// An update offer rendered by the UI.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UpdateView {
    pub version: String,
    /// Release page, for builds with no installer.
    pub page_url: String,
    /// True when `ApplyUpdate` downloads and runs the installer.
    pub installer: bool,
}

/// One badge on a chat sender, as `{set}-{version}` from the IRC `badges`
/// tag (for example `subscriber/12`, `moderator/1`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatBadge {
    pub set: String,
    pub version: String,
    /// What Twitch calls it, once known.
    pub title: Option<String>,
    /// The badge's picture, once downloaded; fetched like an emote's.
    pub image: Option<u128>,
}

/// A chatter's 7TV cosmetics. The paint and shadow are CSS values.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SevenTvStyle {
    pub badge: Option<u128>,
    pub badge_title: Option<String>,
    pub paint: Option<String>,
    /// The picture of an image paint.
    pub image: Option<u128>,
    pub shadow: Option<String>,
}

/// A chat sender as the UI renders them: identity, chosen color, badges.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatUserView {
    /// `None` when Twitch did not say.
    pub id: Option<NonZeroU64>,
    pub login: String,
    pub display_name: String,
    /// Twitch's `color` tag, packed as `0xRRGGBB`; `None` when the sender
    /// never picked one (the UI falls back to a dim grey).
    pub color: Option<ChatColor>,
    pub badges: Vec<ChatBadge>,
    /// The sender's 7TV cosmetics.
    pub seven_tv: Option<Box<SevenTvStyle>>,
    /// The signed-in account has blocked them, and does not moderate this chat.
    pub blocked: bool,
}

/// What kind of row a chat message is.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ChatKind {
    /// An ordinary `PRIVMSG`.
    Normal,
    /// An `/me` action (`PRIVMSG` with the `ACTION` wrapper).
    Action,
    /// An announcement, with its accent.
    Announcement { color: ChatColor },
    /// An event Twitch words itself (a sub, a raid, a watch streak). The row's
    /// text is only what the chatter attached.
    Notice(String),
    /// Subs someone gave away, in Twitch's words. A gift to the community comes
    /// first as a whole, without a recipient, and then once for each person.
    Gift {
        text: String,
        recipient: Option<String>,
    },
    /// A message sent with a channel-points reward. The title and the points
    /// are missing until they are known.
    Redeemed {
        reward: RewardId,
        title: Option<String>,
        cost: Option<u64>,
    },
    /// A message whose last Twitch emote is drawn large.
    GiantEmote,
    Effect {
        effect: MessageEffect,
        /// The pictures that fall behind an [`MessageEffect::EmoteParty`].
        falling: Vec<u128>,
    },
    /// Emotes the channel added or removed. The row's text is their codes, and
    /// it has no sender.
    EmoteChange {
        provider: EmoteProvider,
        added: bool,
    },
}

impl ChatKind {
    /// What a typed message is sent as, and its text: `/me` makes an action.
    #[must_use]
    pub fn of_typed(text: &str) -> (Self, &str) {
        match text.strip_prefix("/me ") {
            Some(rest) if !rest.trim().is_empty() => (Self::Action, rest),
            _ => (Self::Normal, text),
        }
    }
}

/// What names one chat message.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[allow(variant_size_differences, reason = "a UUID is 16 bytes")]
pub enum MessageId {
    /// Twitch's own, a UUID. `Display` spells it as Twitch does.
    Twitch(u128),
    /// Made here: a message sent from here, by its nonce, because Twitch never
    /// echoes our own `PRIVMSG`, or a line nobody wrote.
    Local(u128),
    /// One of Twitch's that is not a lower-case, hyphenated UUID.
    Other(Box<str>),
}

impl MessageId {
    /// Reads the id Twitch gave a message.
    #[must_use]
    pub fn from_twitch(text: &str) -> Self {
        parse_uuid(text).map_or_else(|| Self::Other(text.into()), Self::Twitch)
    }

    /// Twitch does not know this one, so it can be neither answered nor pinned.
    #[must_use]
    pub const fn is_local(&self) -> bool {
        matches!(self, Self::Local(_))
    }
}

impl std::fmt::Display for MessageId {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Twitch(id) => Uuid(*id).fmt(formatter),
            Self::Local(nonce) => write!(formatter, "local:{nonce:x}"),
            Self::Other(text) => formatter.write_str(text),
        }
    }
}

/// Reads a lower-case, hyphenated UUID, the only spelling [`Uuid`] gives
/// back.
#[must_use]
pub fn parse_uuid(text: &str) -> Option<u128> {
    let bytes = text.as_bytes();
    if bytes.len() != 36 {
        return None;
    }
    let mut id = 0;
    for (at, &byte) in bytes.iter().enumerate() {
        let digit = match (at, byte) {
            (8 | 13 | 18 | 23, b'-') => continue,
            (8 | 13 | 18 | 23, _) => return None,
            (_, b'0'..=b'9') => byte - b'0',
            (_, b'a'..=b'f') => byte - b'a' + 10,
            _ => return None,
        };
        id = (id << 4) | u128::from(digit);
    }
    Some(id)
}

/// Writes a UUID in lower case with hyphens.
pub struct Uuid(pub u128);

impl std::fmt::Display for Uuid {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let id = self.0;
        write!(
            formatter,
            "{:08x}-{:04x}-{:04x}-{:04x}-{:012x}",
            id >> 96,
            (id >> 80) & 0xffff,
            (id >> 64) & 0xffff,
            (id >> 48) & 0xffff,
            id & 0xffff_ffff_ffff
        )
    }
}

/// FFZ modifier-effect flags (`modifier_flags` in the FFZ API).
///
/// Carried in [`ChatSegment::Modifier`]'s `effects`. `HIDDEN` means the
/// modifier's own picture is not drawn over its target; the rest describe
/// how the UI presents the target.
pub const FFZ_EFFECT_HIDDEN: u32 = 1;
pub const FFZ_EFFECT_FLIP_X: u32 = 2;
pub const FFZ_EFFECT_FLIP_Y: u32 = 4;
pub const FFZ_EFFECT_GROW_X: u32 = 8;
pub const FFZ_EFFECT_SLIDE: u32 = 16;
pub const FFZ_EFFECT_APPEAR: u32 = 32;
pub const FFZ_EFFECT_LEAVE: u32 = 64;
pub const FFZ_EFFECT_ROTATE: u32 = 128;
pub const FFZ_EFFECT_GREYSCALE: u32 = 512;
pub const FFZ_EFFECT_SEPIA: u32 = 1024;
pub const FFZ_EFFECT_RAINBOW: u32 = 2048;
pub const FFZ_EFFECT_HYPER_RED: u32 = 4096;
pub const FFZ_EFFECT_SHAKE: u32 = 8192;
pub const FFZ_EFFECT_CURSED: u32 = 16384;
pub const FFZ_EFFECT_JAM: u32 = 32768;
pub const FFZ_EFFECT_BOUNCE: u32 = 65536;
// BTTV's effects that FFZ has no flag for, above FFZ's own bits. Its other
// modifiers use the FFZ flag with the same meaning.
pub const BTTV_EFFECT_ROTATE_LEFT: u32 = 1 << 20;
pub const BTTV_EFFECT_ROTATE_RIGHT: u32 = 1 << 21;
pub const BTTV_EFFECT_PARTY: u32 = 1 << 22;
pub const BTTV_EFFECT_ZERO_SPACE: u32 = 1 << 23;

/// One picture of an emote: what to fetch and how much room it takes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EmotePicture {
    /// The content id the UI fetches like an avatar.
    pub image: u128,
    /// The code as typed (`Kappa`, a 7TV name), for fallback text and tips.
    pub code: String,
    /// The picture's width and height in pixels, when the daemon could read
    /// them.
    pub size: Option<(NonZeroU16, NonZeroU16)>,
    pub source: EmoteSource,
}

/// One inline piece of a chat message, in display order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[allow(
    variant_size_differences,
    reason = "segments are the message body; a boxed text run would allocate per run"
)]
pub enum ChatSegment {
    /// Plain text (also the fallback while an emote image is in flight).
    Text(String),
    /// An emote, from any provider.
    Emote {
        picture: EmotePicture,
        /// Meant to be drawn over the emote before it.
        zero_width: bool,
    },
    /// A modifier: FFZ's (`ffzW`, `ffzX`, …) act on the emote before them,
    /// BTTV's (`w!`, `h!`, …) on the emote after.
    Modifier {
        code: String,
        /// Bitmask (see `FFZ_EFFECT_*`), `HIDDEN` included.
        effects: u32,
        /// The modifier's own picture, once downloaded: drawn over the
        /// target unless hidden, or alone when there is no target.
        picture: Option<EmotePicture>,
        /// Typed before its target.
        before: bool,
    },
    /// The enlarged emote of a [`ChatKind::GiantEmote`] message.
    GiantEmote(EmotePicture),
    /// A cheer token in a message that carried bits: its cheermote, then the
    /// amount.
    Cheer { picture: EmotePicture, bits: u32 },
    /// An `@name` mention in the text.
    Mention { login: String, display_name: String },
    /// A link, as typed. One without a scheme is meant for `https`.
    Link { address: String },
}

/// The message a reply answers, resolved by the daemon (ring copy when the
/// parent is still there, the IRC tag snapshot otherwise).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplyRef {
    /// The **direct parent's** room-local id: replying names this message,
    /// never the thread root.
    pub parent_id: MessageId,
    /// The thread root's id, when Twitch named one.
    pub thread_root_id: Option<MessageId>,
    /// Who wrote the parent.
    pub sender: Option<NonZeroU64>,
    pub sender_display_name: String,
    /// As [`ChatUserView::blocked`].
    pub sender_blocked: bool,
    pub body: String,
}

impl ReplyRef {
    /// The first message of the thread this answers in.
    #[must_use]
    pub fn root(&self) -> &MessageId {
        self.thread_root_id.as_ref().unwrap_or(&self.parent_id)
    }
}

/// The other channel that a shared-chat message was sent in.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SharedSource {
    pub display_name: String,
    /// Its profile picture, fetched like an emote; `None` until downloaded.
    pub picture: Option<u128>,
}

/// How a message leaves the message box. All of them are shown, held, refused
/// and confirmed the same way; see [`Delivery`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum SendAs {
    /// An ordinary message. `reply_to` is the direct parent's room-local id: a
    /// reply to a reply still names that reply.
    Chat {
        reply_to: Option<MessageId>,
    },
    /// With cheermotes in it. `bits` is the price the person agreed to, as
    /// `cost` is below: another one refuses the message.
    Cheer {
        bits: u32,
    },
    /// With a reward that takes nothing but a message.
    Reward {
        reward: RewardId,
        cost: u64,
    },
    /// With one Twitch emote, large, after the words. There can be none.
    GiantEmote {
        id: String,
        name: String,
        cost: u64,
    },
    Effect {
        effect: MessageEffect,
        cost: u64,
    },
}

impl SendAs {
    /// The reward it spends points or Bits on. A cheer is none.
    #[must_use]
    pub const fn reward(&self) -> Option<RewardId> {
        match self {
            Self::Chat { .. } | Self::Cheer { .. } => None,
            Self::Reward { reward, .. } => Some(*reward),
            Self::GiantEmote { .. } => Some(RewardId::Automatic(AutomaticReward::GiantEmote)),
            Self::Effect { .. } => Some(RewardId::Automatic(AutomaticReward::MessageEffect)),
        }
    }

    #[must_use]
    pub const fn bits(&self) -> Option<u32> {
        match self {
            Self::Cheer { bits } => Some(*bits),
            _ => None,
        }
    }

    /// The chat row it makes of a typed text, before Twitch has seen it.
    #[must_use]
    pub fn shown(&self, text: &str) -> (ChatKind, String) {
        match self {
            Self::Chat { .. } => {
                let (kind, text) = ChatKind::of_typed(text);
                (kind, text.to_owned())
            }
            Self::Cheer { .. } => (ChatKind::Normal, text.to_owned()),
            Self::Reward { reward, .. } => (
                ChatKind::Redeemed {
                    reward: *reward,
                    title: None,
                    cost: None,
                },
                text.to_owned(),
            ),
            Self::GiantEmote { name, .. } => (
                ChatKind::GiantEmote,
                format!("{text} {name}").trim_start().to_owned(),
            ),
            Self::Effect { effect, .. } => (
                ChatKind::Effect {
                    effect: *effect,
                    falling: Vec::new(),
                },
                text.to_owned(),
            ),
        }
    }
}

/// What became of a message sent from here. One from anybody else is `Sent`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Delivery {
    /// Also while Twitch has not answered yet: it takes nearly every message.
    #[default]
    Sent,
    /// `AutoMod` keeps it back until a moderator allows or denies it.
    Held,
    /// The reason goes to the composer, as [`Update::ChatNotice`].
    Refused,
    /// The answer never came, so nobody here can tell.
    Unconfirmed,
}

/// One chat message as the UI renders it. `text` is the raw body (search and
/// copy read it); `segments` is the display form.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatMessageView {
    pub channel: u64,
    pub id: MessageId,
    pub sender: ChatUserView,
    /// Milliseconds since the unix epoch (`tmi-sent-ts`).
    pub sent_at_ms: i64,
    pub kind: ChatKind,
    /// The raw text as received, wrapper stripped for actions.
    pub text: String,
    pub segments: Vec<ChatSegment>,
    pub reply: Option<ReplyRef>,
    pub bits: Option<u32>,
    pub first_msg: bool,
    /// Deleted by a moderator (`CLEARMSG`/`CLEARCHAT`): rendered as a dimmed
    /// placeholder, never silently vanished.
    pub deleted: bool,
    pub delivery: Delivery,
    pub source: Option<SharedSource>,
    /// It names the signed-in account, or answers it, or is new in a thread
    /// that is followed.
    pub mention: bool,
}

/// What a moderator did to the chat.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ModerationAction {
    /// The whole chat was cleared.
    Clear,
    Timeout {
        user: ModeratedUser,
        seconds: NonZeroU32,
    },
    Ban(ModeratedUser),
}

/// Whom a timeout or ban hit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModeratedUser {
    pub id: NonZeroU64,
    pub display_name: String,
    /// As [`ChatUserView::blocked`].
    pub blocked: bool,
}

/// A timeout, a ban or a cleared chat, as a row of the chat.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModerationView {
    pub channel: u64,
    /// Milliseconds since the unix epoch.
    pub at_ms: i64,
    pub action: ModerationAction,
}

/// A channel-points reward someone redeemed, as a row of the chat. One that
/// takes a message is followed by that message.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RedemptionView {
    pub channel: u64,
    /// Twitch's id of this redemption.
    pub id: u128,
    /// Milliseconds since the unix epoch.
    pub at_ms: i64,
    pub user: ChatUserView,
    pub reward: RewardId,
    pub title: String,
    pub cost: u64,
}

/// One row of a chat.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[allow(
    variant_size_differences,
    clippy::large_enum_variant,
    reason = "nearly every row is a message"
)]
pub enum ChatRow {
    Message(ChatMessageView),
    Moderation(ModerationView),
    Redemption(RedemptionView),
}

/// What tells the rows of one chat apart.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum ChatRowId {
    Message(MessageId),
    /// When, and whom it hit.
    Moderation(i64, Option<NonZeroU64>),
    Redemption(u128),
}

impl ModerationView {
    #[must_use]
    pub const fn id(&self) -> ChatRowId {
        let user = match &self.action {
            ModerationAction::Clear => None,
            ModerationAction::Timeout { user, .. } | ModerationAction::Ban(user) => Some(user.id),
        };
        ChatRowId::Moderation(self.at_ms, user)
    }
}

impl ChatRow {
    #[must_use]
    pub fn id(&self) -> ChatRowId {
        match self {
            Self::Message(message) => ChatRowId::Message(message.id.clone()),
            Self::Moderation(moderation) => moderation.id(),
            Self::Redemption(redemption) => ChatRowId::Redemption(redemption.id),
        }
    }

    #[must_use]
    pub const fn channel(&self) -> u64 {
        match self {
            Self::Message(message) => message.channel,
            Self::Moderation(moderation) => moderation.channel,
            Self::Redemption(redemption) => redemption.channel,
        }
    }

    /// Milliseconds since the unix epoch.
    #[must_use]
    pub const fn at_ms(&self) -> i64 {
        match self {
            Self::Message(message) => message.sent_at_ms,
            Self::Moderation(moderation) => moderation.at_ms,
            Self::Redemption(redemption) => redemption.at_ms,
        }
    }

    #[must_use]
    pub const fn message(&self) -> Option<&ChatMessageView> {
        match self {
            Self::Message(message) => Some(message),
            Self::Moderation(_) | Self::Redemption(_) => None,
        }
    }
}

/// The channel's pinned message, from the Hermes pin topic (seeded by the
/// `GetPinnedChat` GQL snapshot on join).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PinnedChatView {
    /// The pin's own id (distinct from the pinned message's id).
    pub pin_id: String,
    pub message: ChatMessageView,
    pub pinned_by_display_name: String,
    /// When the pin expires; `None` for an until-stream-end pin.
    pub ends_at_ms: Option<i64>,
}

/// A prediction's lifecycle state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PredictionStatus {
    Active,
    Locked,
    ResolvePending,
    Resolved,
    CancelPending,
    Canceled,
}

/// An outcome's color (`BLUE`/`PINK`/other on the wire).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum OutcomeColor {
    Blue,
    Pink,
    Other,
}

/// One of an outcome's leading bettors.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TopPredictor {
    pub display_name: String,
    pub points: u64,
    /// Points won, once the prediction resolved.
    pub points_won: Option<u64>,
}

/// How a bet ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum BetResult {
    Won,
    Lost,
    Refunded,
}

/// The signed-in account's own bet on a prediction.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct YourBet {
    pub outcome_id: String,
    pub points: u64,
    /// Points won; `None` while pending (lost bets report `Some(0)`).
    pub points_won: Option<u64>,
    /// Once settled.
    pub result: Option<BetResult>,
}

/// One prediction outcome with its totals.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PredictionOutcomeView {
    pub id: String,
    pub title: String,
    pub color: OutcomeColor,
    pub points: u64,
    pub users: u64,
    pub top_predictors: Vec<TopPredictor>,
}

/// The channel's live (or last) prediction, whole-object upserted.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PredictionView {
    pub id: String,
    pub title: String,
    pub status: PredictionStatus,
    pub outcomes: Vec<PredictionOutcomeView>,
    pub winning_outcome_id: Option<String>,
    pub locks_at_ms: Option<i64>,
    pub your_bet: Option<YourBet>,
}

/// One poll choice with its vote tallies.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PollChoiceView {
    pub id: String,
    pub title: String,
    pub votes_total: u64,
}

/// How often the signed-in account has voted for one choice.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PollVote {
    pub choice_id: String,
    pub votes: u64,
}

/// The channel's live (or last) poll.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PollView {
    pub id: String,
    pub title: String,
    /// It still takes votes.
    pub active: bool,
    pub choices: Vec<PollChoiceView>,
    pub total_votes: u64,
    /// When it stops taking votes, or stopped.
    pub ends_at_ms: Option<i64>,
    /// Votes after the first may go to another choice.
    pub multi_choice: bool,
    /// The channel points each vote after the first costs, where the streamer
    /// allows more than one.
    pub extra_vote_cost: Option<u64>,
    pub your_votes: Vec<PollVote>,
}

impl PollView {
    /// Whether the signed-in account's next vote may be for this choice.
    #[must_use]
    pub fn can_vote_for(&self, choice_id: &str) -> bool {
        self.active
            && (self.your_votes.is_empty()
                || self.extra_vote_cost.is_some()
                    && (self.multi_choice
                        || self
                            .your_votes
                            .iter()
                            .any(|vote| vote.choice_id == choice_id)))
    }
}

/// A raid leaving the channel.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RaidView {
    pub id: String,
    /// The channel being raided.
    pub target: u64,
    pub target_login: String,
    pub target_display_name: String,
    pub viewers: u32,
    /// When it leaves, or left. The streamer can send it off early.
    pub goes_at_ms: i64,
    pub gone: bool,
}

/// A running hype train.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HypeTrainView {
    pub level: u64,
    /// Points towards `goal`, the end of this level.
    pub progress: u64,
    pub goal: u64,
    /// When it ends unless someone keeps it going.
    pub expires_at_ms: i64,
    pub golden_kappa: bool,
}

/// What keeps the signed-in account from chatting in a room.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum OwnBan {
    Timeout { until_ms: i64 },
    Banned,
}

/// Who a room's followers-only mode keeps out.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum FollowersOnly {
    #[default]
    Off,
    /// Any follower may chat.
    Any,
    /// Only who has followed for this long.
    Minutes(NonZeroU32),
}

impl FollowersOnly {
    #[must_use]
    pub const fn is_on(self) -> bool {
        !matches!(self, Self::Off)
    }
}

/// Whether the signed-in account follows a channel.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Followed {
    #[default]
    Unknown,
    No,
    /// Since this time, in milliseconds.
    Since(i64),
}

/// What the signed-in account is to a room's channel.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OwnStanding {
    pub followed: Followed,
    /// `None` until Twitch has said.
    pub subscribed: Option<bool>,
}

impl OwnStanding {
    /// Whether a followers-only mode keeps the account out. Not while it is
    /// unknown whether it follows: Twitch says why it refuses a message.
    #[must_use]
    pub fn too_new_for(self, mode: FollowersOnly, now_ms: i64) -> bool {
        let minutes = match mode {
            FollowersOnly::Off => return false,
            FollowersOnly::Any => 0,
            FollowersOnly::Minutes(minutes) => minutes.get(),
        };
        match self.followed {
            Followed::Unknown => false,
            Followed::No => true,
            Followed::Since(at_ms) => now_ms < at_ms + i64::from(minutes) * 60_000,
        }
    }
}

/// A room's `ROOMSTATE` modes, as the composer hints read them.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoomModes {
    pub slow_seconds: Option<u32>,
    pub emote_only: bool,
    pub followers_only: FollowersOnly,
    pub subs_only: bool,
    pub r9k: bool,
}

/// Whose emote it is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum EmoteSource {
    Twitch,
    ThirdParty(EmoteProvider),
}

/// A third party that has emotes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum EmoteProvider {
    SevenTv,
    Bttv,
    Ffz,
}

impl EmoteProvider {
    /// In rising priority, for a code more than one has.
    pub const ALL: [Self; 3] = [Self::SevenTv, Self::Bttv, Self::Ffz];

    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::SevenTv => "7TV",
            Self::Bttv => "BTTV",
            Self::Ffz => "FFZ",
        }
    }
}

/// Who an emote group belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum EmoteScope {
    /// The signed-in account, which can use it in every chat.
    Own,
    Channel,
    Global,
}

/// One emote somebody can type.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListedEmote {
    pub code: String,
    /// Fetched like any emote's picture; `None` until the daemon has it.
    pub image: Option<u128>,
}

/// Emotes that belong together, by code.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EmoteGroup {
    pub provider: EmoteProvider,
    pub scope: EmoteScope,
    pub emotes: Vec<ListedEmote>,
}

/// One joined (or joining, or unavailable) chat room.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ChatRoomStatus {
    Joining,
    Joined,
    /// The room could not be joined; the string is the reason.
    Failed(String),
}

/// One chat room as a snapshot carries it: status, modes, the pin/prediction/
/// poll cards, and the recent ring (last 100) for a reconnecting UI.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatRoomView {
    pub channel: u64,
    pub status: ChatRoomStatus,
    pub room_state: RoomModes,
    /// The signed-in account is a moderator here (`USERSTATE`): gates the
    /// pin menu.
    pub own_mod: bool,
    /// The signed-in account is a VIP here (`USERSTATE`).
    pub own_vip: bool,
    pub own_standing: OwnStanding,
    /// A timeout stays here after it has run out.
    pub own_ban: Option<OwnBan>,
    /// The other channels in this room's shared chat, by name.
    pub shared_with: Vec<String>,
    /// The first messages of the threads followed here.
    pub followed: Vec<MessageId>,
    /// The channel's own points icon, fetched like an emote's picture.
    pub points_icon: Option<u128>,
    pub pinned: Option<PinnedChatView>,
    pub prediction: Option<PredictionView>,
    pub poll: Option<PollView>,
    /// Stays here after the raid has left.
    pub raid: Option<RaidView>,
    /// Can outlive its `expires_at_ms`.
    pub train: Option<HypeTrainView>,
    pub recent: Vec<ChatRow>,
}

/// Everything the UI needs for one frame. Built on demand from app state.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Snapshot {
    pub config: Config,
    pub conn: ConnHealth,
    pub channels: Vec<ChannelView>,
    pub pending: Vec<String>,
    pub pipelines: Vec<PipelineView>,
    /// The lanes attached on *this* connection. Lanes are per connection, so
    /// this is never the daemon's whole set.
    pub lanes: Vec<LaneView>,
    pub logs: Vec<LogEntry>,
    pub error: Option<String>,
    pub update: Option<UpdateView>,
    /// The login state.
    pub auth: AuthView,
    /// The chat rooms the daemon has joined (or is joining), with each
    /// one's recent ring, so a reconnected UI resyncs without replays.
    pub chat_rooms: Vec<ChatRoomView>,
    /// The account's Bits, once read.
    pub bits: Option<u64>,
    /// The account's unclaimed drops, or `None` before they were first read.
    pub drops: Option<Vec<DropView>>,
}

/// One drop the account has not claimed yet.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct DropView {
    pub id: u128,
    /// What the drop gives.
    pub name: String,
    pub campaign: String,
    pub game: Option<String>,
    /// The picture's content id, fetched with [`Request::GetAvatar`].
    pub picture: Option<u128>,
    /// How much of `goal` is done.
    pub progress: u32,
    pub goal: DropGoal,
    pub state: DropState,
    pub ends_at_ms: Option<i64>,
    /// Where to link the game account this drop needs, while it is not linked.
    pub link_url: Option<String>,
}

/// What a drop asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum DropGoal {
    Minutes(u32),
    Subs(u32),
}

impl DropGoal {
    #[must_use]
    pub const fn amount(self) -> u32 {
        match self {
            Self::Minutes(amount) | Self::Subs(amount) => amount,
        }
    }
}

/// Where a drop stands.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum DropState {
    /// Another drop of the campaign has to be claimed first.
    Locked,
    InProgress,
    Claimable,
    Claiming,
    /// Twitch turned the claim down, for this reason. It can be tried again.
    Refused(String),
}

/// One entity-level change after a snapshot. Values are complete entities,
/// so applying an update twice is harmless and coalescing by entity is safe.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[allow(
    variant_size_differences,
    clippy::large_enum_variant,
    reason = "entity payloads are the wire format; boxing the pin/prediction cards would leak Box<Option<..>> into every consumer"
)]
pub enum Update {
    Config(Config),
    Conn(ConnHealth),
    ChannelUpsert(Box<ChannelView>),
    ChannelRemove(u64),
    Pending(Vec<String>),
    PipelineUpsert(PipelineView),
    PipelineRemove(StreamKey),
    /// One lane, for the connection that owns it. Written straight to that
    /// connection's outbound queue, never published on the bus: the bus
    /// broadcasts the same bytes to every client, and a lane is per connection.
    Lane(LaneView),
    /// The lane was closed. Sent only to the connection that owned it.
    LaneRemove(StreamKey),
    /// The codec configuration of one lane, sent once per (re)configuration
    /// before any access unit under it is offered: a live open sends it with
    /// the first segment, a discontinuity or a new init segment re-sends it
    /// (possibly unchanged, which is itself the signal to flush and reopen).
    /// Per connection, like `Lane`: the producer encodes it straight into the
    /// owning connection's outbound queue, ahead of that segment's objects
    /// on the pipe. On QUIC the control stream and the datagrams can still
    /// overtake each other, so the client buffers a lane's access units
    /// until its config has arrived. `lane` is the number the objects'
    /// headers carry, which is also the binding from `lane` to `key` — no
    /// other message names it.
    ///
    /// `seamless` says that a stream goes on in another quality: `lane` is a
    /// new number, its objects continue the timeline of the old one's, and
    /// nothing is flushed. They can start before the old lane's last ones, so
    /// the client skips what it has already shown.
    StreamConfig {
        key: StreamKey,
        lane: u16,
        config: StreamConfig,
        seamless: bool,
    },
    /// Append-only: never coalesced, because the transition is the value.
    StreamEvent(Box<StreamEvent>),
    Log(LogEntry),
    Error(Option<String>),
    Update(Option<UpdateView>),
    /// The login state moved: enrollment started/progressed/finished, or
    /// the credential stopped working.
    Auth(AuthView),
    /// The account's unclaimed drops, whole (see [`Snapshot::drops`]).
    Drops(Option<Vec<DropView>>),
    /// One row of one room, upserted by its channel and [`ChatRow::id`]: an
    /// enrich republish or a deletion replaces the row in place.
    ChatRow(Box<ChatRow>),
    /// A message sent from here came back from Twitch. It takes the place of
    /// the row that [`MessageId::Local`] with this nonce names.
    ChatEchoed {
        nonce: u128,
        message: Box<ChatMessageView>,
    },
    /// A room's pinned message moved (`None` = unpinned).
    ChatPin {
        channel: u64,
        pinned: Option<PinnedChatView>,
    },
    /// A room's prediction moved (`None` = no prediction).
    ChatPrediction {
        channel: u64,
        prediction: Option<PredictionView>,
    },
    /// A room's poll moved (`None` = no poll).
    ChatPoll {
        channel: u64,
        poll: Option<PollView>,
    },
    /// A room's raid moved (`None` = called off).
    ChatRaid {
        channel: u64,
        raid: Option<RaidView>,
    },
    /// A room's hype train moved (`None` = over).
    ChatHypeTrain {
        channel: u64,
        train: Option<HypeTrainView>,
    },
    /// A room's join status or `ROOMSTATE` modes moved.
    ChatRoomState {
        channel: u64,
        status: ChatRoomStatus,
        room_state: RoomModes,
        own_mod: bool,
        own_vip: bool,
        own_standing: OwnStanding,
        own_ban: Option<OwnBan>,
        shared_with: Vec<String>,
        followed: Vec<MessageId>,
        points_icon: Option<u128>,
    },
    /// A room's emotes changed, or more of their pictures arrived: what
    /// [`Request::GetChatEmotes`] answered is out of date.
    ChatEmotesChanged {
        channel: u64,
    },
    /// A refused chat send (`NOTICE` `msg-id`): the composer's status line.
    /// Append-only, like a log line.
    ChatNotice {
        channel: u64,
        message: String,
    },
    /// The account's Bits (`None` = signed out).
    Bits(Option<u64>),
    /// The rewards of a channel somebody asked for with
    /// [`Request::GetRewards`], or why they could not be read.
    Rewards {
        channel: u64,
        rewards: Result<RewardsView, String>,
    },
    /// A [`Request::RedeemReward`] is over. The error is for the person to
    /// read.
    RewardRedeemed {
        channel: u64,
        reward: RewardId,
        /// The name of the emote it unlocked, when Twitch chose one.
        result: Result<Option<String>, String>,
    },
    /// How the account looks in a channel somebody asked for with
    /// [`Request::GetIdentity`], or why it could not be read.
    Identity {
        channel: u64,
        identity: Result<Box<IdentityView>, String>,
    },
    /// A [`Request::ChangeIdentity`] is over. The error is for the person to
    /// read.
    IdentityChanged {
        channel: u64,
        result: Result<(), String>,
    },
    /// Whether the account follows a channel on Twitch, for a
    /// [`Request::GetFollow`] and after every change. `None` when that is not
    /// known, or when the account cannot follow the channel.
    Follow {
        channel: u64,
        following: Option<bool>,
    },
    /// A [`Request::SetFollow`] is over. The error is for the person to read.
    FollowChanged {
        channel: u64,
        result: Result<(), String>,
    },
    /// The cheermotes of a channel somebody asked for with
    /// [`Request::GetCheers`], or why they could not be read.
    Cheers {
        channel: u64,
        cheers: Result<CheersView, String>,
    },
    /// The Twitch emotes the account can use in a channel somebody asked for
    /// with [`Request::GetOwnEmotes`], or why they could not be read.
    OwnEmotes {
        channel: u64,
        sets: Result<Vec<EmoteSetView>, String>,
    },
    /// The pictures of these Twitch emotes landed: id and content id.
    EmotePictures(Vec<(String, u128)>),
}

/// A UI request. Intents return an ack; the resulting state arrives as an
/// `Update`. Queries return their result in the `Response`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum Request {
    /// Follow the channel somebody typed the name of. Every other request names
    /// a channel by its id.
    AddLogin {
        login: String,
    },
    /// Follow a channel again. The client's per-channel switches live in its own
    /// settings, so an undone removal restores them without the daemon knowing.
    AddChannel(u64),
    RemoveChannel(u64),
    /// Open a channel to watch or chat, without following it. Answered with
    /// [`Response::Channel`]. It stays open for this connection until
    /// [`Self::LeaveChannel`], or until the connection ends.
    VisitChannel(ChannelRef),
    LeaveChannel(u64),
    /// Keep a channel that is [`Presence::Missing`].
    KeepChannel(u64),
    /// Point new recordings at this directory; `None` disables recording.
    /// Recordings already running keep writing where they started.
    SetRecordDir(Option<String>),
    /// Record both orientations of dual-format broadcasts.
    SetRecordDualFormat(bool),
    /// Turn the per-channel recording monitor on or off.
    SetRecord {
        channel: u64,
        record: bool,
    },
    SetRecordingRules(RecordingRules),
    SetChannelRules {
        channel: u64,
        rules: ChannelRules,
    },
    SetPriorities(Priorities),
    ClearError,
    /// Start a TV device-flow login. Progress arrives as `Update::Auth`;
    /// starting one while another runs is a no-op in the daemon.
    LoginStart,
    /// Abandon a login in progress. Stored credentials are untouched.
    LoginCancel,
    /// Sign out: clears the stored credential(s) and the cached account.
    Logout,
    /// Claim the bonus chest waiting on this channel, if any. The daemon
    /// resolves the claim id (context catch-up when none is known) and
    /// reports the outcome as log lines and a balance update.
    ClaimPoints {
        channel: u64,
    },
    /// Claim one finished drop. The outcome arrives as [`Update::Drops`].
    ClaimDrop {
        id: u128,
    },
    /// Read a channel's rewards. They arrive as [`Update::Rewards`], again
    /// whenever the streamer changes one.
    GetRewards {
        channel: u64,
    },
    /// Spend channel points on a reward that takes no message. The outcome is
    /// [`Update::RewardRedeemed`], also when it is refused here.
    RedeemReward {
        channel: u64,
        reward: RewardId,
        /// The price the person agreed to. Another one refuses the request.
        cost: u64,
        /// The id of the emote to unlock, for a reward that asks for one.
        emote: Option<String>,
    },
    /// Read how the account looks in a channel's chat. It arrives as
    /// [`Update::Identity`].
    GetIdentity {
        channel: u64,
    },
    /// Change how the account looks. The outcome is
    /// [`Update::IdentityChanged`], after a new [`Update::Identity`].
    ChangeIdentity {
        channel: u64,
        change: IdentityChange,
    },
    /// Read whether the account follows a channel on Twitch. It arrives as
    /// [`Update::Follow`].
    GetFollow {
        channel: u64,
    },
    /// Follow one channel on Twitch, or unfollow it. Only ever sent for a click
    /// on that channel's button. The outcome is [`Update::FollowChanged`].
    SetFollow {
        channel: u64,
        follow: bool,
    },
    /// Read a channel's cheermotes. They arrive as [`Update::Cheers`].
    GetCheers {
        channel: u64,
    },
    /// Read the Twitch emotes the account can use in a channel. They arrive
    /// as [`Update::OwnEmotes`].
    GetOwnEmotes {
        channel: u64,
    },
    /// Download the pictures of these Twitch emotes. They arrive as
    /// [`Update::EmotePictures`].
    GetEmotePictures {
        ids: Vec<String>,
    },
    ApplyUpdate,
    /// Stop serving; `force` also disconnects the viewers. The recording
    /// monitor (if any) stays desired.
    PipelineStop {
        key: StreamKey,
        force: bool,
    },
    /// Record this stream only; nothing is persisted and it ends at
    /// `stream-down`.
    RecordOnce {
        channel: u64,
        quality: Option<QualityRef>,
    },
    /// Attach a lane on this connection and set its initial position, rate and
    /// buffer. Re-opening a key already attached here is idempotent: it only
    /// updates the lane. A recording's answer is [`Response::StreamStarted`].
    StreamOpen {
        key: StreamKey,
        playback: StreamPlayback,
    },
    /// The periodic correction: sent on change and as a 5 s heartbeat.
    StreamUpdate {
        key: StreamKey,
        playback: StreamPlayback,
    },
    /// Close a lane and release its claim on the pipeline.
    StreamClose {
        key: StreamKey,
    },
    /// Ask for a position. The daemon aligns to the GOP's keyframe, so the
    /// answer is [`Response::StreamStarted`], not this position verbatim.
    StreamSeek {
        key: StreamKey,
        target: PlaybackPosition,
    },
    /// Asks for [`Response::Recordings`].
    GetRecordings,
    /// The past broadcasts of a channel that Twitch still has, for
    /// [`Response::Vods`].
    GetVods {
        channel: u64,
    },
    /// What one of them can be played in, for [`Response::Vod`].
    OpenVod {
        channel: u64,
        stream_id: NonZeroU64,
    },
    /// A picture of one of them, for [`Response::Preview`].
    GetVodPicture {
        channel: u64,
        stream_id: NonZeroU64,
    },
    /// The chat of a past broadcast as it was at one moment of it, for
    /// [`Response::PastChat`]. A VOD's and a recording's are the same.
    GetPastChat {
        channel: u64,
        stream_id: NonZeroU64,
        /// The moment, in broadcast milliseconds and since the Unix epoch.
        position_ms: u64,
        at_ms: i64,
    },
    GetSnapshot,
    /// Fetch one avatar's bytes by content id (see
    /// [`ChannelView::avatar`]).
    ///
    /// There is no size hint: the daemon has no image encoder, so it serves the
    /// picture exactly as Twitch did and the client scales it where it draws.
    GetAvatar {
        id: u128,
    },
    /// Set this connection's desired chat rooms (its wall members). The
    /// daemon unions every connection's set and joins the union; idempotent
    /// and self-healing on reconnect.
    ChatSetRooms(Vec<u64>),
    /// Send one chat message. The window already shows it, as
    /// [`MessageId::Local`] with this nonce.
    ChatSend {
        channel: u64,
        nonce: u128,
        text: String,
        how: SendAs,
    },
    /// Pin one message in a room (moderator/broadcaster, server-enforced).
    ChatPin {
        channel: u64,
        message_id: MessageId,
        duration_secs: Option<u32>,
    },
    /// Re-time the room's current pin.
    ChatPinSetDuration {
        channel: u64,
        duration_secs: Option<u32>,
    },
    /// Unpin the room's current pinned message.
    ChatUnpin {
        channel: u64,
    },
    /// Place a channel-points bet on a prediction outcome.
    PredictionPlaceBet {
        channel: u64,
        prediction_id: String,
        outcome_id: String,
        points: u64,
    },
    /// Vote in a room's poll. The first vote is free; `points` is what the
    /// person was shown for another one, and the daemon spends nothing else.
    PollVote {
        channel: u64,
        poll_id: String,
        choice_id: String,
        points: Option<u64>,
    },
    /// Tell Twitch that the account goes along with a room's raid, or no longer
    /// does. Opening the raided channel is the window's own doing.
    RaidJoin {
        channel: u64,
        raid_id: String,
        join: bool,
    },
    /// Resolve third-party emotes in chat (see
    /// [`Config::chat_third_party_emotes`]).
    SetThirdPartyEmotes(bool),
    /// Send watch heartbeats and claim bonus chests (see
    /// [`Config::watchpoints_active`]).
    SetWatchpointsActive(bool),
    /// Claim finished drops without being asked (see [`Config::claim_drops`]).
    SetClaimDrops(bool),
    /// The third-party emotes that can be typed in a room, for
    /// [`Response::ChatEmotes`].
    GetChatEmotes {
        channel: u64,
    },
    /// Count new replies in a thread as mentions, or stop. `root` is the
    /// thread's first message. Answering in a thread follows it too.
    ChatFollowThread {
        channel: u64,
        root: MessageId,
        follow: bool,
    },
    /// Fetch one emote's bytes by content id (see
    /// [`ChatSegment::Emote`]); at most [`MAX_EMOTE_IMAGE`].
    GetEmoteImage {
        id: u128,
    },
    /// Fetch the picture of what a live channel shows right now. Twitch takes a
    /// new one about every five minutes; [`RpcError::NotFound`] while it has none.
    GetPreview {
        channel: u64,
    },
}

/// A successful query result. Intents answer `Ack`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum Response {
    Ack,
    Snapshot(Box<Snapshot>),
    /// The recordings that can be played, the newest first.
    Recordings(Vec<RecordingView>),
    /// A channel's VODs, the newest first.
    Vods(Vec<VodView>),
    Vod(VodDetail),
    /// The newest rows at that moment. `None` when neither Siphon nor Twitch has
    /// the chat of that broadcast.
    PastChat(Option<Box<ChatRoomView>>),
    /// The position the daemon will start serving a [`Request::StreamSeek`], or
    /// a recording's [`Request::StreamOpen`], from; the client discards decoded frames before its own target.
    StreamStarted(StreamStarted),
    /// The image bytes for a [`Request::GetAvatar`], at most [`MAX_AVATAR`].
    Avatar(Vec<u8>),
    /// The image bytes for a [`Request::GetEmoteImage`], at most
    /// [`MAX_EMOTE_IMAGE`].
    EmoteImage(Vec<u8>),
    ChatEmotes(Vec<EmoteGroup>),
    /// The channel a [`Request::VisitChannel`] opened.
    Channel(Box<ChannelView>),
    /// The JPEG for a [`Request::GetPreview`], at most [`MAX_PREVIEW`].
    Preview(Vec<u8>),
}

/// Typed failure. The UI renders the message; the daemon never sends a raw
/// panic or a decode error through the frame.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum RpcError {
    /// The request could not be applied (bad login, unknown channel, ...).
    BadRequest(String),
    /// No such channel/pipeline.
    NotFound,
    /// This connection cannot carry media: a QUIC peer that did not advertise
    /// DATAGRAM. (The local pipe carries media on the control connection, so it
    /// is never this.)
    NoMediaCarrier(String),
    /// The backend hit an expected failure (config save, update download, ...).
    Failed(String),
    /// The connection ended before the request completed.
    Disconnected,
}

impl std::fmt::Display for RpcError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::BadRequest(message) | Self::Failed(message) => write!(formatter, "{message}"),
            Self::NotFound => formatter.write_str("not found"),
            Self::NoMediaCarrier(message) => formatter.write_str(message),
            Self::Disconnected => formatter.write_str("backend disconnected"),
        }
    }
}

impl std::error::Error for RpcError {}

/// The first exchange on a connection.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[allow(
    variant_size_differences,
    reason = "the Request payload dwarfs PairConfirm now that its code is a Sas; boxing it is a separate change"
)]
pub enum ClientMessage {
    Hello {
        magic: u32,
        protocol: u16,
        app_version: String,
    },
    /// The answer to a pairing challenge, sent instead of `Hello` on a
    /// connection the daemon admitted only because a pairing window was open.
    ///
    /// `sas` is the short authentication string this client derived from the
    /// handshake (see `riffle::quic::Session::sas`). The daemon compares it
    /// with its own; a match proves both sides saw the same TLS transcript, so
    /// an active man in the middle cannot get past it. On a match the
    /// connection becomes a normal one and `Welcome` and the snapshot follow;
    /// a mismatch closes it. Any other message on a provisional connection is a
    /// protocol error.
    PairConfirm {
        sas: crate::riffle::quic::Sas,
        /// What the daemon records in `peers.json`. Display only.
        name: String,
    },
    Request {
        id: u64,
        request: Request,
    },
}

/// Everything the backend sends.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[allow(
    variant_size_differences,
    clippy::large_enum_variant,
    reason = "the Update arm carries whole entities by design; boxing it would churn every construction site for one enum"
)]
pub enum ServerMessage {
    Welcome {
        protocol: u16,
        server_version: String,
    },
    /// The hello was refused before any state was sent. The client reports
    /// the reason instead of guessing at a decode error.
    Rejected(String),
    /// The full state, sent once after `Welcome` and on `GetSnapshot`.
    Snapshot(Box<Snapshot>),
    Update(Update),
    Response {
        id: u64,
        result: Result<Response, RpcError>,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_legacy_hex_avatar_id_reads_as_u128() {
        let legacy: Account = sonic_rs::from_slice(
            br#"{"login":"alice","userId":7,"avatar":"4d66c2cf3c5383c8341af79f30529c3a"}"#,
        )
        .expect("parse legacy account");
        assert_eq!(
            legacy.avatar,
            Some(0x4d66_c2cf_3c53_83c8_341a_f79f_3052_9c3a)
        );
        let numeric: Account =
            sonic_rs::from_slice(br#"{"login":"alice","userId":7,"avatar":12345}"#)
                .expect("parse numeric account");
        assert_eq!(numeric.avatar, Some(12345));
    }

    #[test]
    fn a_u128_avatar_id_round_trips_through_json() {
        let account = Account {
            login: "alice".to_owned(),
            user_id: 7,
            avatar: Some(u128::MAX),
        };
        let json = sonic_rs::to_string_pretty(&account).expect("serialize");
        let back: Account = sonic_rs::from_slice(json.as_bytes()).expect("parse");
        assert_eq!(back, account);
    }

    #[test]
    fn a_u128_avatar_id_round_trips_over_postcard() {
        let account = Account {
            login: "alice".to_owned(),
            user_id: 7,
            avatar: Some(u128::MAX),
        };
        let bytes = postcard::to_allocvec(&account).expect("encode");
        let back: Account = postcard::from_bytes(&bytes).expect("decode");
        assert_eq!(back, account);
    }

    #[test]
    fn legacy_zero_streak_timestamps_read_as_none() {
        let attempt: StreakAttempt = sonic_rs::from_slice(
            br#"{"channelId":7,"restUntilMs":0,"lastEventMs":123,"lastAchievedMs":0}"#,
        )
        .expect("parse legacy attempt");
        assert_eq!(attempt.rest_until_ms, None);
        assert_eq!(attempt.last_event_ms, Some(123));
        assert_eq!(attempt.last_achieved_ms, None);

        let bytes = postcard::to_allocvec(&attempt).expect("encode");
        let back: StreakAttempt = postcard::from_bytes(&bytes).expect("decode");
        assert_eq!(back, attempt);
    }

    #[test]
    fn a_message_id_is_spelled_back_as_twitch_spelled_it() {
        for text in [
            "033d267c-203a-4345-8c31-2f14271814a4",
            "033D267C-203A-4345-8C31-2F14271814A4",
            "033d267c203a43458c312f14271814a4",
            "033d267c-203a-4345-8c31-2f14271814a+",
            "root",
        ] {
            assert_eq!(MessageId::from_twitch(text).to_string(), text);
        }
        assert_eq!(
            MessageId::from_twitch("00000000-0000-0000-0000-0000000000ff"),
            MessageId::Twitch(255)
        );
    }

    #[test]
    fn chat_views_round_trip_through_postcard() {
        let message = ChatMessageView {
            channel: 7,
            id: MessageId::from_twitch("033d267c-203a-4345-8c31-2f14271814a4"),
            sender: ChatUserView {
                seven_tv: None,
                id: NonZeroU64::new(42),
                login: "alice".to_owned(),
                display_name: "Alice".to_owned(),
                color: Some(ChatColor::Twitch(0xff_0000)),
                badges: vec![ChatBadge {
                    image: None,
                    title: Some("Moderator".to_owned()),
                    set: "moderator".to_owned(),
                    version: "1".to_owned(),
                }],
                blocked: false,
            },
            sent_at_ms: 1_797_000_000_000,
            kind: ChatKind::Action,
            text: "hi Kappa".to_owned(),
            segments: vec![
                ChatSegment::Text("hi ".to_owned()),
                ChatSegment::Emote {
                    picture: EmotePicture {
                        image: 9,
                        code: "Kappa".to_owned(),
                        size: NonZeroU16::new(56).map(|side| (side, side)),
                        source: EmoteSource::Twitch,
                    },
                    zero_width: false,
                },
                ChatSegment::Modifier {
                    code: "ffzW".to_owned(),
                    effects: FFZ_EFFECT_HIDDEN | FFZ_EFFECT_GROW_X,
                    picture: None,
                    before: false,
                },
                ChatSegment::Mention {
                    login: "bob".to_owned(),
                    display_name: "Bob".to_owned(),
                },
                ChatSegment::Link {
                    address: "example.com/a".to_owned(),
                },
            ],
            reply: Some(ReplyRef {
                parent_id: MessageId::Local(5),
                thread_root_id: Some(MessageId::from_twitch("root")),
                sender: NonZeroU64::new(43),
                sender_display_name: "Bob".to_owned(),
                body: "parent".to_owned(),
                sender_blocked: false,
            }),
            bits: Some(100),
            first_msg: true,
            deleted: false,
            delivery: Delivery::Refused,
            source: Some(SharedSource {
                display_name: "Other".to_owned(),
                picture: Some(7),
            }),
            mention: true,
        };
        let bytes = postcard::to_allocvec(&message).expect("encode");
        let back: ChatMessageView = postcard::from_bytes(&bytes).expect("decode");
        assert_eq!(back, message);

        let room = ChatRoomView {
            channel: 7,
            status: ChatRoomStatus::Joined,
            room_state: RoomModes {
                slow_seconds: Some(30),
                emote_only: true,
                followers_only: FollowersOnly::Any,
                subs_only: false,
                r9k: false,
            },
            own_mod: true,
            own_vip: false,
            own_standing: OwnStanding::default(),
            own_ban: Some(OwnBan::Timeout { until_ms: 5 }),
            shared_with: vec!["Other".to_owned()],
            followed: vec![MessageId::from_twitch("root")],
            points_icon: None,
            pinned: Some(PinnedChatView {
                pin_id: "pin".to_owned(),
                message: message.clone(),
                pinned_by_display_name: "Mod".to_owned(),
                ends_at_ms: Some(2),
            }),
            prediction: Some(PredictionView {
                id: "pred".to_owned(),
                title: "P".to_owned(),
                status: PredictionStatus::Locked,
                outcomes: vec![PredictionOutcomeView {
                    id: "o1".to_owned(),
                    title: "yes".to_owned(),
                    color: OutcomeColor::Blue,
                    points: 10,
                    users: 2,
                    top_predictors: vec![TopPredictor {
                        display_name: "a".to_owned(),
                        points: 5,
                        points_won: None,
                    }],
                }],
                winning_outcome_id: None,
                locks_at_ms: Some(2),
                your_bet: Some(YourBet {
                    outcome_id: "o1".to_owned(),
                    points: 10,
                    points_won: None,
                    result: Some(BetResult::Refunded),
                }),
            }),
            poll: Some(PollView {
                id: "poll".to_owned(),
                title: "Q".to_owned(),
                active: true,
                choices: vec![PollChoiceView {
                    id: "c1".to_owned(),
                    title: "A".to_owned(),
                    votes_total: 1,
                }],
                total_votes: 1,
                ends_at_ms: Some(5),
                multi_choice: true,
                extra_vote_cost: Some(500),
                your_votes: vec![PollVote {
                    choice_id: "c1".to_owned(),
                    votes: 1,
                }],
            }),
            raid: Some(RaidView {
                id: "raid".to_owned(),
                target: 8,
                target_login: "other".to_owned(),
                target_display_name: "Other".to_owned(),
                viewers: 3,
                goes_at_ms: 4,
                gone: false,
            }),
            train: Some(HypeTrainView {
                level: 2,
                progress: 10,
                goal: 20,
                expires_at_ms: 6,
                golden_kappa: false,
            }),
            recent: vec![
                ChatRow::Message(message),
                ChatRow::Moderation(ModerationView {
                    channel: 7,
                    at_ms: 1,
                    action: ModerationAction::Timeout {
                        user: ModeratedUser {
                            id: NonZeroU64::MIN,
                            display_name: "Bob".to_owned(),
                            blocked: false,
                        },
                        seconds: NonZeroU32::MIN,
                    },
                }),
            ],
        };
        let snapshot = Snapshot {
            chat_rooms: vec![room],
            ..Snapshot::default()
        };
        let bytes = postcard::to_allocvec(&snapshot).expect("snapshot encode");
        let back: Snapshot = postcard::from_bytes(&bytes).expect("snapshot decode");
        assert_eq!(back.chat_rooms, snapshot.chat_rooms);
    }
}
