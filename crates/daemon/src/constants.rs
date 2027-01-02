//! Every tunable and architectural constant, in one place.
//!
//! Format-local values (`INDEX_MAGIC`, `INDEX_VERSION`) stay in `disk/index.rs` because
//! they describe the on-disk format, which mirrors `index.hexpat`.

// The endpoint accessors read their `OnceLock` in a dev build, so they cannot be
// `const fn`; in a release build their body is only the constant.
#![allow(clippy::missing_const_for_fn)]

use std::time::Duration;

pub const PLAYER_VERSION: &str = "1.58.0-rc.2";

pub const TWITCH_GQL_ENDPOINT: &str = "https://gql.twitch.tv/gql";
pub const TWITCH_OAUTH_ENDPOINT: &str = "https://id.twitch.tv/oauth2/validate";
pub const TWITCH_HLS_BASE: &str = "https://usher.ttvnw.net/api/v2/channel/hls";
/// Hermes pubsub. `SIPHON_HERMES_URL` overrides it; `--debug` does not, because
/// the mock's socket is on its own port.
pub const HERMES_URL: &str = "wss://hermes.twitch.tv/v1?clientId=kimne78kx3ncx6brgo4mv6wki5h1ko";
/// Twitch IRC over WebSocket. `SIPHON_CHAT_URL` overrides it in dev, exactly
/// like `SIPHON_HERMES_URL`, so servermock can stand in.
pub const CHAT_URL: &str = "wss://irc-ws.chat.twitch.tv:443";

/// How long a chat socket may take to say `001` after connecting.
pub const CHAT_WELCOME_TIMEOUT: Duration = Duration::from_secs(10);
/// How long a quiet chat server keeps its connection: it is asked for an answer
/// after a minute, and has half a minute for it.
pub const CHAT_PATIENCE: Duration = Duration::from_secs(90);
/// How long a room's first `JOIN` may go unanswered before it is sent again.
/// Every further one waits twice as long, up to [`CHAT_JOIN_TIMEOUT_MAX`].
pub const CHAT_JOIN_TIMEOUT: Duration = Duration::from_secs(10);
pub const CHAT_JOIN_TIMEOUT_MAX: Duration = Duration::from_mins(5);
/// The longest chat message Twitch takes.
pub const MAX_MESSAGE_CHARS: usize = 500;
/// Messages kept per chat room ring.
pub const CHAT_RING_CAP: usize = 200;
/// Ring messages a snapshot carries per room.
pub const CHAT_SNAPSHOT_RECENT: usize = 100;
/// Concurrent rooms Twitch allows one account; past this the extras stay
/// `Failed` and the daemon logs (the wall caps far below it).
pub const CHAT_ROOM_LIMIT: usize = 100;
/// Send spacing: Twitch allows 20 messages per 30 s, so one send per 1.5 s
/// stays inside it with the whole window to spare.
pub const CHAT_SEND_SPACING: Duration = Duration::from_millis(1500);
/// Sends queued behind the gate: past this a new send is refused outright
/// rather than queued without bound.
pub const CHAT_SEND_QUEUE_CAP: usize = 10;

/// How long Twitch has to answer a sent message before it counts as
/// unconfirmed: it drops some without a word.
pub const CHAT_ANSWER_TIMEOUT: Duration = Duration::from_secs(10);

pub const DEFAULT_CLIENT_ID: &str = "kimne78kx3ncx6brgo4mv6wki5h1ko";

/// The Nintendo Switch app's client id: the device-flow login identity
/// whose tokens carry no integrity (Kasada) gate on the claim mutations.
/// (Android TV's `kd1unb4b3q4t58fwlpcbzcbnm76a8fp` is a passport-login
/// client, not an OAuth device client — the device endpoint answers
/// `invalid client` for it.) See `notes/points-and-drops.md` (Auth).
pub const TV_CLIENT_ID: &str = "ue6666qo983tsx6so1t0vnawi233wa";
/// The `SmartTV` user agent measured working with the TV client: playback
/// tokens and points calls ride the user-bound TV identity.
pub const TV_USER_AGENT: &str = "Mozilla/5.0 (Linux; Android 7.1; Smart Box C1) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/108.0.0.0 Safari/537.36";
/// Scopes the TV enrollment requests: the set a working TV token was
/// issued with (measured), space-delimited for the device endpoint.
pub const TV_SCOPES: &str = "channel_read chat:edit chat:read user_blocks_edit user_blocks_read user_follows_edit user_read";
pub const TWITCH_DEVICE_ENDPOINT: &str = "https://id.twitch.tv/oauth2/device";
/// Takes no client secret: this is a public-client device flow. Polls and
/// refreshes carry the session headers in `auth.rs` instead.
pub const TWITCH_TOKEN_ENDPOINT: &str = "https://id.twitch.tv/oauth2/token";

/// Admin connections the app loop may have queued before the listener drops
/// one. A connection that cannot be served promptly is better refused than
/// queued; the listener logs and drops on overflow.
pub const ACCEPT_QUEUE: usize = 64;

/// The variants the mock offers.
#[cfg(test)]
pub const DEBUG_VARIANT_ID: &str = "1080p";
#[cfg(test)]
pub const DEBUG_PORTRAIT_VARIANT_ID: &str = "1080p-portrait";

/// Downloader tasks pulling from the fetch queue: one per segment in flight.
///
/// Twitch sends a prefetched segment as it is made, so each live stream keeps one
/// or two of them busy all the time. A wall holds 32 streams.
pub const DOWNLOAD_TASKS: usize = 96;

/// A consumer whose queue holds this many segments is more than ~40 s behind the
/// live edge and gets dropped. The viewer's lane registers as lossy and drops
/// the individual message instead, so this only bites a strict consumer.
pub const MAX_CONSUMER_LAG: usize = 20;

/// How much of a broadcast before its newest segment stays in memory. A viewer at
/// the live edge plays a few seconds behind it; older segments are downloaded
/// again when somebody wants them (`segment_data.rs`).
pub const EDGE_KEPT_MS: u64 = 8_000;

/// Bytes per slot: `188 * 1024`.
///
/// 188 is the mpegts packet size, so a slot boundary never splits a packet; 1024
/// packets also makes it 4 KiB page aligned (`47` pages), so the one-time zeroing
/// maps to whole pages.
pub const SLOT_SIZE: usize = 192_512;

/// Slots per arena (one `u32` free bitmap).
pub const SLOTS_PER_ARENA: usize = 32;

pub const ARENA_ALIGN: usize = 4096;

pub const ARENA_BYTES: usize = SLOTS_PER_ARENA * SLOT_SIZE;

/// Slots one spool — one segment — may hold.
///
/// Twitch caps a source at 8 Mbps, so a 10 s DVR segment is ~10.6 MB and these 64
/// slots are 12.3 MB: room for a spike, but small enough that one segment cannot
/// pin the pool. It is a size limit, not a window: a segment past it fails.
/// Arenas themselves are allocated on demand with no cap.
pub const SEGMENT_SLOTS_MAX: usize = 64;

/// Slots one DVR chunk spool may hold.
///
/// A chunk is up to ~12 s, so 192 slots (37 MB) hold a 24 Mbps source, twice the
/// highest bitrate Twitch serves; a chunk that does not fit is a hole in the
/// archive. These spools have their own arena, so this never competes with live
/// segments.
pub const DVR_SLOTS_MAX: usize = 192;

/// Attempts per segment before giving up.
pub const DOWNLOAD_RETRIES: u32 = 4;

/// Per resolved address.
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// How long one address may stay unanswered before the next is tried beside it
/// (RFC 8305's connection attempt delay).
pub const CONNECT_STAGGER: Duration = Duration::from_millis(250);
pub const IO_TIMEOUT: Duration = Duration::from_secs(15);

/// Socket read staging size: bigger than the socket queue buys no syscalls, and
/// this lands in the measured 64–128 KiB sweet spot.
pub const READ_BUFFER: usize = 64 * 1024;

/// Plaintext bytes encrypted per TLS record.
pub const TLS_WRITE_CHUNK: usize = 16 * 1024;

/// Scratch for one encoded/encrypted record: plaintext plus record overhead.
pub const TLS_OUT_BUFFER: usize = TLS_WRITE_CHUNK + 2 * 1024;

/// Cap on a response head before the request is considered broken.
pub const MAX_HEAD_BYTES: usize = 64 * 1024;

pub const MAX_REDIRECTS: usize = 3;

/// Response headers parsed per response.
pub const MAX_HEADERS: usize = 64;

/// Longest accepted chunk-size / trailer line.
pub const MAX_CHUNK_LINE: usize = 256;

pub const POOL_MAX_IDLE: usize = 64;
pub const POOL_MAX_IDLE_PER_HOST: usize = 16;
pub const POOL_IDLE_AGE: Duration = Duration::from_secs(30);

/// Cap on a media playlist body.
pub const MAX_MANIFEST: usize = 1024 * 1024;

/// Cap on a VOD/DVR playlist body. These cover the whole broadcast, so a long
/// stream can be several megabytes.
pub const MAX_VOD_MANIFEST: usize = 8 * 1024 * 1024;

/// Cap on a GQL / OAuth JSON body.
pub const MAX_JSON: usize = 256 * 1024;

/// Cap on one downloaded installer.
pub const MAX_UPDATE: usize = 256 * 1024 * 1024;

/// The mock edge `--debug <base>` replays instead of Twitch, set once at
/// startup. Dev builds only: a release binary has no such flag and no such
/// state, and the accessors below are their Twitch constants.
#[cfg(debug_assertions)]
static EDGE: std::sync::OnceLock<Edge> = std::sync::OnceLock::new();

#[cfg(debug_assertions)]
struct Edge {
    base: String,
    gql: String,
    hls: String,
    validate: String,
    device: String,
    token: String,
}

#[must_use]
pub fn gql_endpoint() -> &'static str {
    #[cfg(debug_assertions)]
    if let Some(edge) = EDGE.get() {
        return &edge.gql;
    }
    TWITCH_GQL_ENDPOINT
}

#[must_use]
pub fn hls_base() -> &'static str {
    #[cfg(debug_assertions)]
    if let Some(edge) = EDGE.get() {
        return &edge.hls;
    }
    TWITCH_HLS_BASE
}

#[must_use]
pub fn public_endpoint() -> &'static str {
    #[cfg(debug_assertions)]
    if let Some(edge) = EDGE.get() {
        return &edge.validate;
    }
    TWITCH_OAUTH_ENDPOINT
}

#[must_use]
pub fn device_endpoint() -> &'static str {
    #[cfg(debug_assertions)]
    if let Some(edge) = EDGE.get() {
        return &edge.device;
    }
    TWITCH_DEVICE_ENDPOINT
}

#[must_use]
pub fn token_endpoint() -> &'static str {
    #[cfg(debug_assertions)]
    if let Some(edge) = EDGE.get() {
        return &edge.token;
    }
    TWITCH_TOKEN_ENDPOINT
}

/// The base `--debug` named, for the paths that are not one endpoint: the mock's
/// playlists and the archive route the registry recognizes. `None` when the flag
/// was not given.
#[cfg(debug_assertions)]
#[must_use]
pub fn mock_base() -> Option<&'static str> {
    EDGE.get().map(|edge| edge.base.as_str())
}

/// Points GQL, usher and OAuth at `base`. Called once, from `main`. Hermes is
/// not derived from it: the mock's socket is on its own port, so
/// `SIPHON_HERMES_URL` names that.
#[cfg(debug_assertions)]
pub fn use_edge(base: &str) {
    let base = base.trim_end_matches('/');
    let _ = EDGE.set(Edge {
        base: base.to_owned(),
        gql: format!("{base}/gql"),
        hls: format!("{base}/api/v2/channel/hls"),
        validate: format!("{base}/oauth2/validate"),
        device: format!("{base}/oauth2/device"),
        token: format!("{base}/oauth2/token"),
    });
}

/// Event-log lines a snapshot carries.
pub const LOG_CAP: usize = 512;

/// Manifest poll bounds while the playlist is at the live edge.
pub const EDGE_POLL_MIN: Duration = Duration::from_millis(200);
pub const EDGE_POLL_MAX: Duration = Duration::from_secs(5);
pub const EDGE_CATCHUP_POLL: Duration = Duration::from_millis(100);

/// Scheduler restart backoff after a failed poll.
pub const SCHEDULER_BACKOFF_MIN: Duration = Duration::from_millis(200);
pub const SCHEDULER_BACKOFF_MAX: Duration = Duration::from_secs(5);
/// How long a playlist may keep answering 403/404/410 before the broadcast
/// counts as over. Long enough to ride out an edge that briefly lost it.
pub const PLAYLIST_GONE_AFTER: Duration = Duration::from_secs(30);

/// How long after its playlist ended a broadcast that the master still names is
/// taken for the old one. Longer than a recording goes on asking.
pub const BROADCAST_ENDED_FOR: Duration = Duration::from_secs(90);
/// How often, and how many times, a recording asks again for a channel whose
/// master is not ready: it names the broadcast that ended, or has no video yet.
pub const RESOLVE_RETRY: Duration = Duration::from_secs(5);
pub const RESOLVE_ATTEMPTS: u32 = 12;

/// How long a Hermes connection may take to say `welcome`.
pub const HERMES_WELCOME_TIMEOUT: Duration = Duration::from_secs(10);
/// Missed keepalives before the socket is considered dead.
pub const HERMES_KEEPALIVE_MISSES: u32 = 2;
/// Longest reconnect backoff.
pub const HERMES_MAX_RECONNECT_DELAY: Duration = Duration::from_secs(15);
/// How long a websocket's connect may take, from the lookup to the upgrade. A
/// healthy one takes well under a second.
pub const SOCKET_CONNECT_TIMEOUT: Duration = Duration::from_secs(20);
/// How long a connection must stay up before a later failure resets the
/// backoff. Shorter than this and it is treated as a flapping connection.
pub const SOCKET_STABLE_UP: Duration = Duration::from_secs(30);

/// How often a failed GQL baseline is retried while Hermes is not healthy.
pub const HERMES_BASELINE_RETRY: Duration = Duration::from_secs(60);
/// Delays before re-asking GQL for a broadcast `stream-up` announced but
/// GQL had not caught up with yet. Bounded: the announcement itself does not
/// wait on these (it already happened, ID-less), they only backfill the
/// broadcast id/title/start into the row — and measure the metadata lag.
pub const HERMES_LIVE_RETRY_DELAYS: &[Duration] = &[
    Duration::from_secs(5),
    Duration::from_secs(10),
    Duration::from_secs(20),
    Duration::from_secs(40),
    Duration::from_secs(80),
    Duration::from_secs(120),
];
/// How long after a socket closes its `recoveryUrl` may still resume the
/// session (the official client uses 60s, then falls back to a fresh one).
pub const HERMES_RECOVERY_WINDOW: Duration = Duration::from_secs(60);
/// Envelope ids remembered for cross-socket dedupe during a make-before-break
/// swap (the official client caches 1000).
pub const HERMES_ENVELOPE_CACHE: usize = 1000;
/// Counter flush cadence while a UI is connected.
pub const TELEMETRY_INTERVAL: Duration = Duration::from_secs(1);

/// Update check cadence, request timeout and the release feed.
pub const UPDATE_CHECK_INTERVAL: Duration = Duration::from_hours(6);
/// The waits after failed checks. The cadence goes on after the last one.
pub const UPDATE_CHECK_RETRIES: [Duration; 3] = [
    Duration::from_mins(15),
    Duration::from_mins(30),
    Duration::from_hours(1),
];
pub const UPDATE_TIMEOUT: Duration = Duration::from_secs(15);
/// How often a download that breaks off goes on, and the first wait before it.
pub const UPDATE_DOWNLOAD_ATTEMPTS: u32 = 8;
pub const UPDATE_DOWNLOAD_RETRY: Duration = Duration::from_secs(2);
pub const RELEASES_URL: &str = "https://api.github.com/repos/ozeniken/siphon/releases/latest";
/// The release pages. The newest one answers at `/latest`, and GitHub does not
/// count requests here against the limit of its API.
pub const RELEASES_PAGE: &str = "https://github.com/ozeniken/siphon/releases";

/// How often the QUIC verifier's trust snapshot is re-read from `peers.json`
/// and `pairing.json`. The verifier itself never touches a file, so this is
/// what bounds how long an operator's edit — or a revocation — takes to apply.
pub const TRUST_REFRESH: Duration = Duration::from_secs(1);
