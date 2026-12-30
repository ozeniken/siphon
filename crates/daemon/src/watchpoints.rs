//! Channel points and watch streaks: the daemon-side credit loop.
//!
//! Design and measured constants live in `notes/points-and-drops.md`.
//! In short: Twitch credits at most two channels at once, a
//! `minute-watched` Spade heartbeat per credited channel (≥55 s apart,
//! slots held 60 s) is the whole earning mechanism for points and
//! streaks, and confirmation is always an authoritative read
//! (`BatchGetWatchStreaks`, `ChannelPointsContext`, Hermes pushes) —
//! never the transport's `204`. Everything here is gated on the TV
//! login (`tv_access` + account); signed out, the loop never runs and
//! the daemon behaves exactly as it did before this module existed.
//!
//! The 20 s cycle lives on the app loop like the baseline: state on
//! `App`, work as jobs, deadlines from the tick. Persisted state
//! (attempts, claimed ids, device id) rides the daemon config;
//! everything else here is runtime-only and rebuilds from reads.

use std::collections::HashMap;
use std::collections::HashSet;
use std::io::Write as _;
use std::num::NonZeroU64;
use std::rc::Rc;
use std::time::Duration;
use std::time::Instant;

use serde::Deserialize;
use serde::Serialize;
use siphon_shared::riffle::LogLevel;
use siphon_shared::riffle::LogSource;
use siphon_shared::riffle::Priorities;
use siphon_shared::riffle::Update;
use siphon_shared::riffle::ranked;
use sonic_rs::JsonContainerTrait as _;
use sonic_rs::JsonValueTrait as _;
use sonic_rs::Value;
use sonic_rs::json;

use crate::app::App;
use crate::app::JobDone;
use crate::constants;
use crate::gql::fetch_renamed;
use crate::http::Client;
use crate::http::Replay;
use crate::spending::Spending;
use crate::utils::Generation;

/// The `SmartTV` user agent measured working with the TV client: playback
/// tokens and points calls ride the user-bound TV identity.
pub const TV_USER_AGENT: &str = "Mozilla/5.0 (Linux; Android 7.1; Smart Box C1) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/108.0.0.0 Safari/537.36";
const SLOT_GATE_MS: i64 = 55_000;
const SLOT_HOLD_MS: i64 = 60_000;
const ROUND_EVENTS: u32 = 15;
const ROUND_REST_MS: i64 = 30 * 60 * 1_000;
const MAX_ROUNDS: u32 = 3;
const EXHAUSTED_REST_MS: i64 = 24 * 60 * 60 * 1_000;
const STREAK_READ_MS: i64 = 5 * 60 * 1_000;
const CONFIRM_READ_MS: i64 = 45_000;
const CONFIRM_AFTER_MS: i64 = 10 * 60 * 1_000;
/// How long after its last event an attempt still speeds the streak reads up. One
/// whose channel stays offline settles neither way, and is persisted.
const CONFIRM_UNTIL_MS: i64 = 40 * 60 * 1_000;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);
/// `ChannelPointsContext` persisted hash, as Twitch's page sent it on 2026-12-27.
const CONTEXT_HASH: &str = "33884dcfeab64eb44c2d61255145643cf69ea993e0c6c2ecb0fa46238586a111";
/// `ClaimCommunityPoints` persisted hash from the queries catalog.
const CLAIM_HASH: &str = "46aaeebe02c99afdf4fc97c7c0cba964124bf6b0af229395f1f6d1feed05b3d0";

// Twitch answers a hash it does not know with an error only at run time, and only
// once a claim is waiting, so a mangled one is refused here.
const _: () = assert!(is_sha256_hex(CONTEXT_HASH) && is_sha256_hex(CLAIM_HASH));

pub const fn is_sha256_hex(text: &str) -> bool {
    let bytes = text.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        if !matches!(bytes[index], b'0'..=b'9' | b'a'..=b'f') {
            return false;
        }
        index += 1;
    }
    bytes.len() == 64
}

/// One credited slot: when the channel last heartbeat and when the
/// reservation lapses (60 s of quiet frees it for another channel).
#[derive(Debug, Clone, Copy)]
struct Slot {
    last_event_ms: i64,
    expires_ms: i64,
}

/// One channel's last streak-list row, as Twitch reported it.
#[derive(Debug, Clone, Copy)]
pub struct StreakRow {
    pub value: u32,
    pub suspended: bool,
    pub achieved_at_ms: i64,
}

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
    pub rest_until_ms: Option<i64>,
    /// Ms epoch of the last heartbeat sent for this attempt.
    pub last_event_ms: Option<i64>,
    /// The last streak value Twitch confirmed for this channel.
    pub last_value: u32,
    /// Its `achievedAt`, ms epoch; `None` = never confirmed.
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

/// Runtime watchpoints state (the persisted half lives in
/// [`WatchpointsState`]): balance, the last streak reads, credited
/// slots and in-flight dedupe sets.
pub struct Watchpoints {
    /// Each channel has its own points.
    balances: HashMap<u64, u64>,
    pub(crate) spending: Spending,
    rows: HashMap<u64, StreakRow>,
    due: HashSet<u64>,
    slots: HashMap<u64, Slot>,
    /// Channels whose chest the user asked for, whatever their rules say, until
    /// Twitch has answered. It is shown as claimed.
    claims_asked: HashSet<u64>,
    claim_channels: HashSet<u64>,
    claim_in_flight: HashSet<String>,
    context_in_flight: HashSet<u64>,
    session_id: Option<u128>,
    /// Which sign-in all of this belongs to; a job started for an earlier one
    /// reports about another account.
    epoch: Generation,
    last_streak_read_ms: i64,
    next_cycle: Instant,
}

impl Default for Watchpoints {
    fn default() -> Self {
        Self {
            balances: HashMap::new(),
            spending: Spending::default(),
            rows: HashMap::new(),
            due: HashSet::new(),
            slots: HashMap::new(),
            claims_asked: HashSet::new(),
            claim_channels: HashSet::new(),
            claim_in_flight: HashSet::new(),
            context_in_flight: HashSet::new(),
            session_id: None,
            epoch: Generation::default(),
            last_streak_read_ms: 0,
            next_cycle: Instant::now() + Duration::from_secs(20),
        }
    }
}

impl Watchpoints {
    /// When the next cycle is due, for the loop's deadline computation.
    #[must_use]
    pub const fn next_cycle(&self) -> Instant {
        self.next_cycle
    }

    /// Which sign-in a job starting now belongs to.
    #[must_use]
    pub const fn epoch(&self) -> Generation {
        self.epoch
    }

    /// What Twitch last said.
    pub(crate) fn balance(&self, channel_id: u64) -> Option<u64> {
        self.balances.get(&channel_id).copied()
    }
}

/// Both streak-list reads from one job: every streak, and the subset
/// Twitch says needs progress today.
#[derive(Debug, Clone)]
pub struct StreaksData {
    pub all: Vec<(u64, StreakRow)>,
    pub needs_progress: Vec<(u64, StreakRow)>,
}

/// `ChannelPointsContext` for one channel: the balance and the bonus
/// claim waiting on it, if any.
#[derive(Debug, Clone)]
pub struct PointsContext {
    pub balance: u64,
    pub claim_id: Option<String>,
}

/// A settled bonus claim.
#[derive(Debug, Clone)]
pub struct ClaimOutcome {
    pub earned: u64,
    pub current: u64,
}

/// The slot gate: may another heartbeat go out on this channel yet?
fn slot_gate_open(last_event_ms: Option<i64>, now_ms: i64) -> bool {
    last_event_ms.is_none_or(|last| now_ms.saturating_sub(last) >= SLOT_GATE_MS)
}

/// The channels to send minutes for: due streaks first, then the watched channels,
/// then the ones that earn points, each list in its own order.
///
/// Twitch credits two, so while a streak is due no third channel is sent that could
/// take its place. Otherwise every watched channel is sent.
fn pick_credited(due: &[u64], watched: &[u64], points: &[u64]) -> Vec<u64> {
    let places = if due.is_empty() {
        watched.len().max(2)
    } else {
        2
    };
    let mut picked: Vec<u64> = Vec::with_capacity(places);
    for candidate in due.iter().chain(watched).chain(points) {
        if picked.len() >= places {
            break;
        }
        if !picked.contains(candidate) {
            picked.push(*candidate);
        }
    }
    picked
}

/// What a streak-list read does to one live attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Settle {
    /// Twitch's count moved past ours: the streak counted.
    Achieved,
    /// The row is suspended: the attempt is dead.
    Dead,
    /// A newer stamp than the one we settled against: restart counting.
    Restarted,
    Keep,
}

fn settle(attempt: &StreakAttempt, row: &StreakRow) -> Settle {
    if row.suspended {
        Settle::Dead
    } else if row.value > attempt.last_value {
        Settle::Achieved
    } else if row.achieved_at_ms > 0
        && attempt
            .last_achieved_ms
            .is_none_or(|last| row.achieved_at_ms > last)
    {
        Settle::Restarted
    } else {
        Settle::Keep
    }
}

/// Whether this attempt is resting between rounds of the broadcast that is on now.
/// Another broadcast restarts it, rest included.
fn resting(attempt: &StreakAttempt, broadcast_id: Option<NonZeroU64>, now_ms: i64) -> bool {
    attempt.rest_until_ms.is_some_and(|until| now_ms < until)
        && attempt.broadcast_id == broadcast_id.map(NonZeroU64::get)
}

/// Records one heartbeat on an attempt, advancing the round/rest
/// machine. Returns false while the channel is resting (the caller
/// never farms a resting channel; this is the guard, not the policy).
fn record_event(attempt: &mut StreakAttempt, broadcast_id: u64, now_ms: i64) -> bool {
    if attempt
        .broadcast_id
        .is_some_and(|live| live != broadcast_id)
    {
        // A new broadcast restarts the attempt from scratch.
        attempt.broadcast_id = Some(broadcast_id);
        attempt.events_in_round = 0;
        attempt.round = 0;
        attempt.rest_until_ms = None;
    }
    if attempt.rest_until_ms.is_some_and(|until| now_ms < until) {
        return false;
    }
    attempt.broadcast_id = Some(broadcast_id);
    attempt.events_in_round += 1;
    attempt.last_event_ms = Some(now_ms);
    if attempt.events_in_round >= ROUND_EVENTS {
        attempt.events_in_round = 0;
        attempt.round += 1;
        attempt.rest_until_ms = Some(
            now_ms
                + if attempt.round >= MAX_ROUNDS {
                    EXHAUSTED_REST_MS
                } else {
                    ROUND_REST_MS
                },
        );
    }
    true
}

/// One authed GQL POST for watchpoints: TV client id, the TV access
/// token, the stable device id and this run's session id. Returns
/// `(status, json)`; transport failures are strings. No body or header
/// here ever carries a secret worth echoing into an error. A mutation passes
/// [`Replay::Never`], so a lost answer cannot make it run twice.
pub async fn post_authed(
    client: &Client,
    access_token: &str,
    device_id: u128,
    session_id: u128,
    body: &Value,
    replay: Replay,
) -> Result<(u16, Value), String> {
    let authorization = format!("OAuth {access_token}");
    let device_header = format!("{device_id:032x}");
    let session_header = format!("{session_id:032x}");
    let headers: [(&str, &str); 5] = [
        ("Client-Id", constants::TV_CLIENT_ID),
        ("Authorization", authorization.as_str()),
        ("X-Device-Id", &device_header),
        ("User-Agent", TV_USER_AGENT),
        ("Client-Session-Id", &session_header),
    ];
    let bytes = sonic_rs::to_vec(body).map_err(|error| error.to_string())?;
    let mut response = crate::http::timeout(
        REQUEST_TIMEOUT,
        client.post_with(
            constants::gql_endpoint(),
            "application/json",
            &bytes,
            &headers,
            replay,
        ),
    )
    .await
    .map_err(|_| "points request timed out".to_owned())?
    .map_err(|error| error.to_string())?;
    let status = response.status.as_u16();
    let raw = crate::http::timeout(
        REQUEST_TIMEOUT,
        response.body.read_to_end(constants::MAX_JSON),
    )
    .await
    .map_err(|_| "points response timed out".to_owned())?
    .map_err(|error| error.to_string())?;
    Ok((
        status,
        sonic_rs::from_slice::<Value>(&raw).unwrap_or_default(),
    ))
}

/// The `data` of one answer. Twitch reports a query it refused, or a persisted hash
/// it does not know, as a 200 with `errors`; reading on would take the missing
/// fields for zeros and empty lists.
pub fn answer_data<'a>(what: &str, status: u16, value: &'a Value) -> Result<&'a Value, String> {
    if status != 200 {
        return Err(format!("{what} returned {status}"));
    }
    if let Some(error) = value["errors"].as_array().and_then(|errors| errors.first()) {
        let message = error["message"].as_str().unwrap_or("no reason given");
        return Err(format!("{what} was refused: {message}"));
    }
    let data = &value["data"];
    if data.is_object() {
        Ok(data)
    } else {
        Err(format!("{what} answered without data"))
    }
}

pub fn as_u32(value: u64) -> u32 {
    u32::try_from(value).unwrap_or(u32::MAX)
}

pub fn num_field(value: &Value, keys: &[&str]) -> Option<u64> {
    keys.iter().find_map(|key| {
        let field = &value[*key];
        field
            .as_u64()
            .or_else(|| field.as_str().and_then(|text| text.parse().ok()))
    })
}

pub fn str_field<'a>(value: &'a Value, keys: &[&str]) -> Option<&'a str> {
    keys.iter().find_map(|key| value[*key].as_str())
}

fn parse_streak_rows(rows: &Value) -> Vec<(u64, StreakRow)> {
    let Some(rows) = rows.as_array() else {
        return Vec::new();
    };
    rows.iter()
        .filter_map(|row| {
            // The id lives on the nested channel object in the
            // BatchGetWatchStreaks shape; flat fields win when present.
            let channel_id = num_field(row, &["channel_id", "channelId"])
                .filter(|id| *id != 0)
                .or_else(|| num_field(&row["channel"], &["id"]))?;
            let row = StreakRow {
                value: as_u32(num_field(row, &["value"]).unwrap_or_default()),
                suspended: row["isSuspended"].as_bool().unwrap_or(false)
                    || row["state"].as_str() == Some("SUSPENDED"),
                achieved_at_ms: row["achievedAt"]
                    .as_str()
                    .and_then(crate::time::parse_iso_ms)
                    .unwrap_or(0),
            };
            Some((channel_id, row))
        })
        .collect()
}

/// Reads both streak lists (the heartbeat loop's authoritative input).
async fn fetch_streaks(
    client: &Client,
    access: &str,
    device_id: u128,
    session_id: u128,
) -> Result<StreaksData, String> {
    let mut lists = Vec::with_capacity(2);
    for filter in ["ALL", "NEEDS_PROGRESS"] {
        let body = json!({
            "operationName": "BatchGetWatchStreaks",
            "variables": { "filter": filter },
            "query": "query BatchGetWatchStreaks($filter: WatchStreakFilter) { batchGetWatchStreaks(filter: $filter) { channel { id owner { login } stream { id createdAt } } value achievedAt isSuspended state expiresAt } }",
        });
        let (status, value) =
            post_authed(client, access, device_id, session_id, &body, Replay::Safe).await?;
        let data = answer_data("the streak read", status, &value)?;
        lists.push(parse_streak_rows(&data["batchGetWatchStreaks"]));
    }
    let mut lists = lists.into_iter();
    Ok(StreaksData {
        all: lists.next().unwrap_or_default(),
        needs_progress: lists.next().unwrap_or_default(),
    })
}

/// The fields one `minute-watched` event needs, snapshotted off the
/// channel row at spawn time (the job never borrows app state).
struct HeartbeatInput {
    channel_id: NonZeroU64,
    login: String,
    broadcast_id: NonZeroU64,
    game: String,
    game_id: Option<NonZeroU64>,
    user_id: Option<NonZeroU64>,
}

/// Sends one Spade `minute-watched` heartbeat and reports the status
/// code Twitch answered with. The code proves nothing about credit —
/// confirmation is always a later authoritative read.
async fn send_minute_watched(
    client: &Client,
    access: &str,
    device_id: u128,
    session_id: u128,
    event: &HeartbeatInput,
) -> Result<u16, String> {
    let payload = json!([{
        "event": "minute-watched",
        "properties": {
            "broadcast_id": event.broadcast_id.get().to_string(),
            "channel_id": event.channel_id.get().to_string(),
            "channel": event.login,
            "client_time": crate::time::now_iso(),
            "game": event.game,
            "game_id": event.game_id.map_or_else(String::new, |id| id.get().to_string()),
            "hidden": false,
            "is_live": true,
            "live": true,
            "logged_in": true,
            "minutes_logged": 1,
            "muted": false,
            "player": "site",
            "user_id": event.user_id.map_or_else(String::new, |id| id.get().to_string()),
        },
    }]);
    let raw = sonic_rs::to_vec(&payload).map_err(|error| error.to_string())?;
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    encoder.write_all(&raw).map_err(|error| error.to_string())?;
    let gzipped = encoder.finish().map_err(|error| error.to_string())?;
    let body = json!({
        "operationName": "SendEvents",
        "variables": {
            "input": {
                "data": crate::utils::base64_encode(&gzipped),
                "repository": "twilight",
                "encoding": "GZIP_B64",
            }
        },
        "query": "mutation SendEvents($input: SendSpadeEventsInput!) { sendSpadeEvents(input: $input) { statusCode } }",
    });
    let (status, value) =
        post_authed(client, access, device_id, session_id, &body, Replay::Never).await?;
    let data = answer_data("the heartbeat", status, &value)?;
    Ok(
        u16::try_from(num_field(&data["sendSpadeEvents"], &["statusCode"]).unwrap_or(0))
            .unwrap_or(u16::MAX),
    )
}

/// The query for one channel's points: balance, bonus chest and rewards.
pub fn points_context_query(login: &str) -> Value {
    json!({
        "operationName": "ChannelPointsContext",
        "variables": { "channelLogin": login, "includeGoalTypes": ["CREATOR", "BOOST"] },
        "extensions": { "persistedQuery": { "version": 1, "sha256Hash": CONTEXT_HASH } },
    })
}

/// Reads one channel's points context: balance plus any bonus claim
/// waiting on it. The query takes a login only: `None` when `channel` is not
/// the one that has it.
async fn fetch_points_context(
    client: &Client,
    access: &str,
    device_id: u128,
    session_id: u128,
    channel: u64,
    login: &str,
) -> Result<Option<PointsContext>, String> {
    let body = points_context_query(login);
    let (status, value) =
        post_authed(client, access, device_id, session_id, &body, Replay::Safe).await?;
    let data = answer_data("the points context", status, &value)?;
    let community = &data["community"];
    if num_field(community, &["id"]) != Some(channel) {
        return Ok(None);
    }
    let points = &community["channel"]["self"]["communityPoints"];
    Ok(Some(PointsContext {
        balance: num_field(points, &["balance"]).ok_or("the points context has no balance")?,
        claim_id: str_field(&points["availableClaim"], &["id"]).map(str::to_owned),
    }))
}

/// Claims one bonus chest by id. The response shape is
/// `{claim {id pointsEarnedTotal} currentPoints error}` — there is no
/// `status` field (a selection asking for one fails validation).
async fn claim_community_points(
    client: &Client,
    access: &str,
    device_id: u128,
    session_id: u128,
    claim_id: &str,
) -> Result<ClaimOutcome, String> {
    let body = json!({
        "operationName": "ClaimCommunityPoints",
        "variables": { "input": { "claimID": claim_id } },
        "extensions": { "persistedQuery": { "version": 1, "sha256Hash": CLAIM_HASH } },
    });
    let (status, value) =
        post_authed(client, access, device_id, session_id, &body, Replay::Never).await?;
    parse_claim(answer_data("the claim", status, &value)?)
}

/// A claim counts as settled only when the answer says what it paid and what the
/// balance is now: the id is then remembered and never claimed again.
fn parse_claim(data: &Value) -> Result<ClaimOutcome, String> {
    let settled = &data["claimCommunityPoints"];
    let error = &settled["error"];
    if !error.is_null() {
        let reason = str_field(error, &["code", "message"]).unwrap_or("no reason given");
        return Err(format!("the claim was rejected: {reason}"));
    }
    let earned = num_field(&settled["claim"], &["pointsEarnedTotal"]);
    let current = num_field(settled, &["currentPoints"]);
    let (Some(earned), Some(current)) = (earned, current) else {
        return Err("the claim answer names no claim".to_owned());
    };
    Ok(ClaimOutcome { earned, current })
}

/// What a `community-points-user-v1` push says, wherever it says it.
///
/// Twitch nests the fields under `data` and then under the thing they describe,
/// `data.balance.balance`, `data.point_gain.reason_code`, `data.claim.id`; the mock
/// edge sends them flat.
#[derive(Debug, PartialEq, Eq)]
struct PointsPush<'a> {
    kind: &'a str,
    channel_id: Option<u64>,
    balance: Option<u64>,
    reason: &'a str,
    claim_id: Option<&'a str>,
}

impl<'a> PointsPush<'a> {
    fn parse(pubsub: &'a Value) -> Self {
        let fields = push_fields(pubsub);
        let (balance, gain, claim) = (&fields["balance"], &fields["point_gain"], &fields["claim"]);
        Self {
            kind: str_field(pubsub, &["type"]).unwrap_or_default(),
            channel_id: [fields, balance, gain, claim]
                .into_iter()
                .find_map(|part| num_field(part, &["channel_id", "channelId", "channelID"]))
                .or_else(|| num_field(&fields["channel"], &["id"])),
            balance: num_field(balance, &["balance"])
                .or_else(|| num_field(fields, &["balance", "currentPoints"])),
            reason: str_field(gain, &["reason_code"])
                .or_else(|| str_field(fields, &["reason", "eventType", "event_type"]))
                .unwrap_or_default(),
            claim_id: str_field(claim, &["id"])
                .or_else(|| str_field(fields, &["claim_id", "claimId", "id"])),
        }
    }
}

/// The object a push keeps its fields in.
pub fn push_fields(pubsub: &Value) -> &Value {
    let data = &pubsub["data"];
    if data.is_object() { data } else { pubsub }
}

impl App {
    /// Whether the credit loop may run: a TV access token in hand and
    /// an account to credit. Signed out, watchpoints is inert.
    pub(crate) const fn watchpoints_ready(&self) -> bool {
        self.login_state.access.is_some() && self.config.account.is_some()
    }

    /// Whether active earning and claiming are enabled on top of a signed-in
    /// account. Reads (streak list, points balance) and the minutes of the
    /// streams a window plays keep running when off.
    const fn watchpoints_active(&self) -> bool {
        self.config.watchpoints_active && self.watchpoints_ready()
    }

    /// Applies the active-earning switch: turning it off drops the attempts and
    /// the slots of channels nobody watches, and updates the standing rows
    /// immediately.
    pub(crate) fn set_watchpoints_active(&mut self, on: bool) {
        self.config.watchpoints_active = on;
        if !on {
            let watched = self.registry.watched_channels();
            self.watchpoints
                .slots
                .retain(|channel, _| watched.contains(channel));
            self.private.watchpoints.attempts.clear();
            self.sync_all_points();
        }
    }

    /// Forgets everything known about the account so far: its points and streaks
    /// are not the next one's, and neither are its attempts. Claimed ids stay;
    /// they are unique across accounts.
    pub(crate) fn reset_watchpoints(&mut self) {
        let mut epoch = self.watchpoints.epoch;
        epoch.bump();
        self.watchpoints = Watchpoints {
            session_id: self.watchpoints.session_id,
            epoch,
            ..Watchpoints::default()
        };
        self.reset_rewards();
        self.reset_identities();
        self.reset_follows();
        self.lose_payments();
        self.own_emotes = crate::own_emotes::OwnEmotes::default();
        self.forget_blocks();
        if !self.private.watchpoints.attempts.is_empty() {
            self.private.watchpoints.attempts.clear();
            self.queue_save();
        }
        self.sync_all_points();
    }

    /// The stable per-install device id, generated (and queued for
    /// saving) on first use after a config that predates one.
    pub(crate) fn ensure_device_id(&mut self) -> u128 {
        if self.private.device_id.is_none() {
            self.private.device_id = Some(crate::config::generate_device_id());
            self.queue_save();
        }
        let device_id = self.private.device_id.unwrap_or_default();
        if device_id != 0 {
            self.registry.set_device_id(device_id);
        }
        device_id
    }

    /// This run's client session id, generated on first use.
    pub(crate) fn ensure_session_id(&mut self) -> u128 {
        if self.watchpoints.session_id.is_none() {
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |elapsed| elapsed.as_nanos());
            self.watchpoints.session_id = Some(nanos);
        }
        self.watchpoints.session_id.unwrap_or_default()
    }

    /// Credentials snapshot for one job: access token, device id and
    /// session id, cloned off the app so the job owns them.
    pub(crate) fn authed_parts(&mut self) -> Option<(String, u128, u128)> {
        if !self.watchpoints_ready() {
            return None;
        }
        let access = self.login_state.access.clone()?;
        let device_id = self.ensure_device_id();
        let session_id = self.ensure_session_id();
        Some((access, device_id, session_id))
    }

    /// The 20 s credit cycle, driven from the loop tick. Reads streaks
    /// on their cadence, recomputes credited slots by precedence
    /// (due streaks, watched, then points), and heartbeats whatever holds a slot
    /// whose gate is open, recording streak events as it goes.
    pub(crate) fn watchpoints_tick(&mut self) {
        if !self.watchpoints_ready() {
            return;
        }
        let now = Instant::now();
        if now < self.watchpoints.next_cycle {
            return;
        }
        self.watchpoints.next_cycle = now + Duration::from_secs(20);
        let now_ms = crate::time::now_ms();

        // Streak-list cadence: 5 min ordinary, 45 s while an attempt is
        // awaiting confirmation (events sent, channel since gone quiet).
        let active = self.watchpoints_active();
        let awaiting = active
            && self.private.watchpoints.attempts.iter().any(|attempt| {
                attempt.events_in_round > 0
                    && attempt.last_event_ms.is_some_and(|last| {
                        (CONFIRM_AFTER_MS..CONFIRM_UNTIL_MS).contains(&now_ms.saturating_sub(last))
                    })
            });
        let read_interval = if awaiting {
            CONFIRM_READ_MS
        } else {
            STREAK_READ_MS
        };
        if now_ms.saturating_sub(self.watchpoints.last_streak_read_ms) >= read_interval {
            self.watchpoints.last_streak_read_ms = now_ms;
            self.spawn_streaks_fetch();
        }

        // Expire slots, then pick credited channels by precedence.
        self.watchpoints
            .slots
            .retain(|_, slot| slot.expires_ms > now_ms);
        let desired = self.pick_credited(&self.registry.watched_channels(), now_ms);
        self.watchpoints
            .slots
            .retain(|channel, _| desired.contains(channel));
        // Snapshot heartbeat inputs off the rows, then mutate state and
        // spawn. Recording the event at spawn is the local count the
        // design settles attempts against later authoritative reads.
        let account_id = self
            .config
            .account
            .as_ref()
            .and_then(|account| NonZeroU64::new(account.user_id));
        let mut heartbeats: Vec<HeartbeatInput> = Vec::new();
        let mut attempts_changed = false;
        for channel_id in &desired {
            let slot_last = self
                .watchpoints
                .slots
                .get(channel_id)
                .map(|slot| slot.last_event_ms);
            if !slot_gate_open(slot_last, now_ms) {
                continue;
            }
            let Some(detail) = self.channels_state.by_id.get(channel_id) else {
                continue;
            };
            let (Some(broadcast_id), true) = (detail.stream_id, detail.live) else {
                continue;
            };
            let Some(channel) = NonZeroU64::new(*channel_id) else {
                continue;
            };
            heartbeats.push(HeartbeatInput {
                channel_id: channel,
                login: detail.login.clone(),
                broadcast_id,
                game: detail
                    .game
                    .as_ref()
                    .map_or_else(String::new, |game| game.name.clone()),
                game_id: detail
                    .game
                    .as_ref()
                    .and_then(|game| NonZeroU64::new(game.id)),
                user_id: account_id,
            });
            self.watchpoints.slots.insert(
                *channel_id,
                Slot {
                    last_event_ms: now_ms,
                    expires_ms: now_ms + SLOT_HOLD_MS,
                },
            );
            if active
                && self.watchpoints.due.contains(channel_id)
                && self.record_streak_event(*channel_id, broadcast_id.get(), now_ms)
            {
                attempts_changed = true;
            }
        }
        if attempts_changed {
            self.queue_save();
        }
        for event in heartbeats {
            self.spawn_heartbeat(event);
        }
        self.sync_all_points();
    }

    /// Whether a channel is on air with the broadcast id a heartbeat names.
    fn is_live(&self, channel_id: u64) -> bool {
        self.channels_state
            .by_id
            .get(&channel_id)
            .is_some_and(|detail| detail.live && detail.stream_id.is_some())
    }

    /// Whether a heartbeat could still move this due channel's streak. A resting
    /// or suspended one would only keep a slot from the others.
    fn can_progress(&self, channel_id: u64, now_ms: i64) -> bool {
        let suspended = self
            .watchpoints
            .rows
            .get(&channel_id)
            .is_some_and(|row| row.suspended);
        let broadcast_id = self
            .channels_state
            .by_id
            .get(&channel_id)
            .and_then(|detail| detail.stream_id);
        !suspended
            && !self.private.watchpoints.attempts.iter().any(|attempt| {
                attempt.channel_id == channel_id && resting(attempt, broadcast_id, now_ms)
            })
    }

    /// The followed channels in the order they were added.
    fn followed(&self) -> Vec<u64> {
        self.config.channels.iter().map(|c| c.id).collect()
    }

    /// The channels to send minutes for this cycle. What the user watches is
    /// reported also with earning off, as Twitch's own player does. With it on, a
    /// due streak goes before that for the few minutes it needs, and the channels
    /// that earn points come last. Both lists are the user's order.
    pub(crate) fn pick_credited(&self, watched: &[u64], now_ms: i64) -> Vec<u64> {
        let followed = self.followed();
        let priorities = &self.config.priorities;
        // From the list, because two pipelines can play one channel.
        let mut points = ranked(&priorities.points, &followed);
        points.retain(|id| self.is_live(*id));
        // One that is open without being followed has no place in the list.
        let visited = watched
            .iter()
            .filter(|id| !followed.contains(id) && self.is_live(**id));
        let watched: Vec<u64> = points
            .iter()
            .filter(|id| watched.contains(id))
            .chain(visited)
            .copied()
            .collect();
        if !self.watchpoints_active() {
            return watched;
        }
        let mut due = ranked(&priorities.streaks, &followed);
        due.retain(|id| {
            self.watchpoints.due.contains(id) && self.is_live(*id) && self.can_progress(*id, now_ms)
        });
        pick_credited(&due, &watched, &points)
    }

    /// Stores a new order and lets the next cycle start with it.
    pub(crate) fn set_priorities(&mut self, priorities: Priorities) {
        self.config.priorities = priorities;
        self.watchpoints.next_cycle = Instant::now();
    }

    /// Claims the chest waiting on this channel because the user asked, which
    /// goes before the channel's own rule.
    pub(crate) fn claim_asked(&mut self, channel_id: u64) {
        if self.config.watchpoints_active {
            self.watchpoints.claims_asked.insert(channel_id);
            self.spawn_points_context(channel_id);
            if !self.watchpoints.context_in_flight.contains(&channel_id) {
                self.watchpoints.claims_asked.remove(&channel_id);
            }
            self.sync_points_detail(channel_id);
        }
    }

    /// Whether a chest on this channel is to be claimed.
    fn claims(&self, channel_id: u64) -> bool {
        self.watchpoints.claims_asked.contains(&channel_id)
            || self
                .config
                .channels
                .iter()
                .find(|channel| channel.id == channel_id)
                .is_none_or(|channel| channel.rules.claim_chests)
    }

    /// Records one heartbeat on a channel's attempt (creating it on
    /// first sight). True when the persisted attempt actually changed.
    ///
    /// A new attempt starts from the streak Twitch already counts, because it is
    /// settled by that number going up.
    fn record_streak_event(&mut self, channel_id: u64, broadcast_id: u64, now_ms: i64) -> bool {
        let attempts = &mut self.private.watchpoints.attempts;
        let Some(attempt) = attempts
            .iter_mut()
            .find(|attempt| attempt.channel_id == channel_id)
        else {
            let row = self.watchpoints.rows.get(&channel_id);
            attempts.push(StreakAttempt {
                last_value: row.map_or(0, |row| row.value),
                last_achieved_ms: row
                    .map(|row| row.achieved_at_ms)
                    .filter(|achieved| *achieved > 0),
                channel_id,
                broadcast_id: Some(broadcast_id),
                events_in_round: 1,
                last_event_ms: Some(now_ms),
                ..StreakAttempt::default()
            });
            return true;
        };
        record_event(attempt, broadcast_id, now_ms)
    }

    fn spawn_streaks_fetch(&mut self) {
        let Some((access, device_id, session_id)) = self.authed_parts() else {
            return;
        };
        let client = Rc::clone(&self.client);
        let epoch = self.watchpoints.epoch;
        self.spawn_job(async move {
            let result = fetch_streaks(&client, &access, device_id, session_id).await;
            JobDone::StreaksFetched(epoch, result)
        });
    }

    fn spawn_heartbeat(&mut self, event: HeartbeatInput) {
        let Some((access, device_id, session_id)) = self.authed_parts() else {
            return;
        };
        let client = Rc::clone(&self.client);
        compio::runtime::spawn(async move {
            if let Err(error) =
                send_minute_watched(&client, &access, device_id, session_id, &event).await
            {
                tracing::info!(
                    target: "watchpoints",
                    "heartbeat for {} failed: {error}",
                    event.login
                );
            }
        })
        .detach();
    }

    /// Applies a streak-list read: refreshes rows and due-ness, settles
    /// attempts against the stamps (achieved/dead/restarted), drops those
    /// of channels no longer followed, persists any attempt change, and
    /// re-syncs the rows.
    pub(crate) fn on_streaks_fetched(
        &mut self,
        epoch: Generation,
        result: Result<StreaksData, String>,
    ) {
        if epoch != self.watchpoints.epoch {
            return;
        }
        let data = match result {
            Ok(data) => data,
            Err(error) => {
                // Reads failing settle nothing — attempts keep counting
                // locally and never expire on a timer (see the design).
                tracing::info!(target: "watchpoints", "streak read failed: {error}");
                return;
            }
        };
        self.watchpoints.due = data
            .needs_progress
            .iter()
            .map(|(channel_id, _)| *channel_id)
            .collect();
        self.watchpoints.rows = data.all.into_iter().chain(data.needs_progress).collect();
        let logins: HashMap<u64, String> = self
            .channels_state
            .by_id
            .iter()
            .map(|(id, detail)| (*id, detail.login.clone()))
            .collect();
        let mut attempts_changed = false;
        let mut settled: Vec<u64> = Vec::new();
        let mut achieved_logins: Vec<String> = Vec::new();
        for attempt in &mut self.private.watchpoints.attempts {
            if !self
                .config
                .channels
                .iter()
                .any(|channel| channel.id == attempt.channel_id)
            {
                settled.push(attempt.channel_id);
                continue;
            }
            let Some(row) = self.watchpoints.rows.get(&attempt.channel_id).copied() else {
                continue;
            };
            match settle(attempt, &row) {
                Settle::Achieved => {
                    settled.push(attempt.channel_id);
                    achieved_logins.push(
                        logins
                            .get(&attempt.channel_id)
                            .cloned()
                            .unwrap_or_else(|| attempt.channel_id.to_string()),
                    );
                }
                Settle::Dead => settled.push(attempt.channel_id),
                Settle::Restarted => {
                    attempt.last_value = row.value;
                    attempt.last_achieved_ms = Some(row.achieved_at_ms);
                    attempt.events_in_round = 0;
                    attempt.round = 0;
                    attempt.rest_until_ms = None;
                    attempt.broadcast_id = None;
                    attempts_changed = true;
                }
                Settle::Keep => {}
            }
        }
        if !settled.is_empty() {
            self.private
                .watchpoints
                .attempts
                .retain(|attempt| !settled.contains(&attempt.channel_id));
            attempts_changed = true;
        }
        if attempts_changed {
            self.queue_save();
        }
        for login in achieved_logins {
            self.bus.log(
                LogLevel::Info,
                LogSource::Watchpoints,
                format!("watch streak counted on {login}"),
            );
        }
        self.sync_all_points();
    }

    /// Sends one `ChannelPointsContext` catch-up for a channel (stream-up
    /// and baseline drive these; the in-flight set dedupes bursts).
    pub(crate) fn spawn_points_context(&mut self, channel_id: u64) {
        if !self.watchpoints_ready() || !self.watchpoints.context_in_flight.insert(channel_id) {
            return;
        }
        let Some(login) = self
            .channels_state
            .by_id
            .get(&channel_id)
            .map(|detail| detail.login.clone())
        else {
            self.watchpoints.context_in_flight.remove(&channel_id);
            return;
        };
        let Some((access, device_id, session_id)) = self.authed_parts() else {
            self.watchpoints.context_in_flight.remove(&channel_id);
            return;
        };
        let client = Rc::clone(&self.client);
        let epoch = self.watchpoints.epoch;
        let client_id = self.client_id.clone();
        let jobs = self.jobs_tx.clone();
        self.spawn_job(async move {
            let context = async |login: &str| {
                fetch_points_context(&client, &access, device_id, session_id, channel_id, login)
                    .await
            };
            let mut result = context(&login).await;
            if matches!(result, Ok(None))
                && let Some(user) =
                    fetch_renamed(&client, client_id.as_deref(), &jobs, channel_id, &login).await
            {
                result = context(&user.login).await;
            }
            let result = result.and_then(|context| {
                context.ok_or_else(|| format!("{login} is not channel {channel_id}"))
            });
            JobDone::PointsContextFetched(epoch, channel_id, result)
        });
    }

    /// Applies a context read: balance moves publish, an available claim
    /// enqueues its claim job, and the row re-syncs.
    pub(crate) fn on_points_context_fetched(
        &mut self,
        epoch: Generation,
        channel_id: u64,
        result: Result<PointsContext, String>,
    ) {
        if epoch != self.watchpoints.epoch {
            return;
        }
        self.watchpoints.context_in_flight.remove(&channel_id);
        let context = match result {
            Ok(context) => context,
            Err(error) => {
                self.watchpoints.claims_asked.remove(&channel_id);
                tracing::info!(
                    target: "watchpoints",
                    "points context for channel {channel_id} failed: {error}"
                );
                self.sync_points_detail(channel_id);
                return;
            }
        };
        self.set_balance(channel_id, context.balance);
        let claiming = if let Some(claim_id) = context.claim_id {
            self.watchpoints.claim_channels.insert(channel_id);
            self.enqueue_claim(channel_id, Some(claim_id.clone()));
            self.watchpoints.claim_in_flight.contains(&claim_id)
        } else {
            self.watchpoints.claim_channels.remove(&channel_id);
            false
        };
        if !claiming {
            self.watchpoints.claims_asked.remove(&channel_id);
        }
        self.sync_points_detail(channel_id);
    }

    /// Claims a bonus chest now (by id when known; a context catch-up
    /// resolves the id when not). Idempotent: the persisted claimed set
    /// and the in-flight set both refuse a second claim on the same id.
    pub(crate) fn enqueue_claim(&mut self, channel_id: u64, claim_id: Option<String>) {
        if !self.watchpoints_active() || !self.claims(channel_id) {
            return;
        }
        let Some(claim_id) = claim_id else {
            self.spawn_points_context(channel_id);
            return;
        };
        if self.private.watchpoints.claimed.contains(&claim_id)
            || !self.watchpoints.claim_in_flight.insert(claim_id.clone())
        {
            return;
        }
        let Some((access, device_id, session_id)) = self.authed_parts() else {
            self.watchpoints.claim_in_flight.remove(&claim_id);
            return;
        };
        let client = Rc::clone(&self.client);
        let epoch = self.watchpoints.epoch;
        self.spawn_job(async move {
            let result =
                claim_community_points(&client, &access, device_id, session_id, &claim_id).await;
            JobDone::ClaimFinished(epoch, channel_id, claim_id, result)
        });
    }

    /// Applies a claim outcome: balance moves publish, the claim id is
    /// persisted redeemed, and the outcome logs where the user can see it.
    pub(crate) fn on_claim_finished(
        &mut self,
        epoch: Generation,
        channel_id: u64,
        claim_id: String,
        result: Result<ClaimOutcome, String>,
    ) {
        if epoch != self.watchpoints.epoch {
            return;
        }
        self.watchpoints.claim_in_flight.remove(&claim_id);
        self.watchpoints.claims_asked.remove(&channel_id);
        let login = self
            .channels_state
            .by_id
            .get(&channel_id)
            .map_or_else(|| channel_id.to_string(), |detail| detail.login.clone());
        match result {
            Ok(outcome) => {
                self.set_balance(channel_id, outcome.current);
                let claimed = &mut self.private.watchpoints.claimed;
                if !claimed.contains(&claim_id) {
                    claimed.push(claim_id);
                    if claimed.len() > 512 {
                        claimed.drain(..claimed.len() - 512);
                    }
                }
                self.queue_save();
                self.watchpoints.claim_channels.remove(&channel_id);
                self.bus.log(
                    LogLevel::Info,
                    LogSource::Watchpoints,
                    format!("claimed +{} points on {login}", outcome.earned),
                );
            }
            Err(error) => {
                self.bus.log(
                    LogLevel::Error,
                    LogSource::Watchpoints,
                    format!("claim on {login} failed: {error}"),
                );
            }
        }
        self.sync_points_detail(channel_id);
    }

    /// A `community-points-user-v1` push: points-earned is ledger and
    /// slot evidence (a `WATCH_STREAK` reason confirms the attempt at
    /// once), points-spent moves the balance and may have unlocked an
    /// emote, and claim-available enqueues the claim.
    pub(crate) fn on_points_notification(&mut self, pubsub: &Value) {
        let PointsPush {
            kind,
            channel_id,
            balance,
            reason,
            claim_id,
        } = PointsPush::parse(pubsub);
        match kind {
            "points-earned" | "points-spent" => {
                let Some(channel_id) = channel_id else {
                    return;
                };
                if let Some(balance) = balance {
                    if kind == "points-spent" {
                        self.watchpoints.spending.balance_has_one(channel_id);
                    }
                    self.set_balance(channel_id, balance);
                }
                if kind == "points-spent" {
                    self.reread_own_emotes(channel_id);
                }
                if reason.contains("WATCH_STREAK") {
                    self.confirm_attempt(channel_id, "points-earned push");
                } else if reason == "WATCH" && self.config.watchpoints_active {
                    // Slot evidence: the channel is being credited, so
                    // hold its slot from the push rather than the send.
                    let now_ms = crate::time::now_ms();
                    self.watchpoints.slots.insert(
                        channel_id,
                        Slot {
                            last_event_ms: now_ms,
                            expires_ms: now_ms + SLOT_HOLD_MS,
                        },
                    );
                    self.sync_points_detail(channel_id);
                }
            }
            "claim-available" => {
                if let Some(channel_id) = channel_id {
                    self.watchpoints.claim_channels.insert(channel_id);
                    self.enqueue_claim(channel_id, claim_id.map(str::to_owned));
                    self.sync_points_detail(channel_id);
                } else {
                    // No channel named: a context catch-up on every
                    // live channel finds the waiting claim.
                    let live: Vec<u64> = self
                        .channels_state
                        .by_id
                        .iter()
                        .filter(|(_, detail)| detail.live)
                        .map(|(id, _)| *id)
                        .collect();
                    for channel_id in live {
                        self.spawn_points_context(channel_id);
                    }
                }
            }
            _ => {}
        }
    }

    /// A `viewer-milestones` push: the streak list updating live.
    /// `achieved` confirms the attempt immediately; `streak-recovered`
    /// after a break records the same row.
    pub(crate) fn on_milestones_notification(&mut self, pubsub: &Value) {
        let fields = push_fields(pubsub);
        let event_type = str_field(fields, &["event_type", "eventType"]).unwrap_or_default();
        if !event_type.contains("achieved") && !event_type.contains("recovered") {
            return;
        }
        let Some(channel_id) = num_field(fields, &["channel_id", "channelId", "channelID"]) else {
            return;
        };
        let value = num_field(fields, &["watch_streak_value", "watchStreakValue", "value"]);
        self.watchpoints.rows.insert(
            channel_id,
            StreakRow {
                value: value.map_or_else(
                    || {
                        self.watchpoints
                            .rows
                            .get(&channel_id)
                            .map_or(0, |row| row.value)
                    },
                    as_u32,
                ),
                suspended: false,
                achieved_at_ms: crate::time::now_ms(),
            },
        );
        self.confirm_attempt(channel_id, "viewer-milestones push");
    }

    /// Settles one channel's attempt as counted: drops it, persists,
    /// logs, and re-syncs the row. Shared by both push confirmations. The
    /// channel stops being due with it, or the next heartbeat would start
    /// another attempt at the streak it just counted.
    fn confirm_attempt(&mut self, channel_id: u64, source: &str) {
        self.watchpoints.due.remove(&channel_id);
        let before = self.private.watchpoints.attempts.len();
        self.private
            .watchpoints
            .attempts
            .retain(|attempt| attempt.channel_id != channel_id);
        if self.private.watchpoints.attempts.len() != before {
            self.queue_save();
            let login = self
                .channels_state
                .by_id
                .get(&channel_id)
                .map_or_else(|| channel_id.to_string(), |detail| detail.login.clone());
            self.bus.log(
                LogLevel::Info,
                LogSource::Watchpoints,
                format!("watch streak counted on {login} ({source})"),
            );
        }
        self.sync_points_detail(channel_id);
    }

    pub(crate) fn set_balance(&mut self, channel_id: u64, balance: u64) {
        if self.watchpoints.balances.insert(channel_id, balance) != Some(balance) {
            self.sync_points_detail(channel_id);
        }
    }

    /// Recomputes one channel's points standing onto its detail row and
    /// publishes the upsert when anything actually changed.
    pub(crate) fn sync_points_detail(&mut self, channel_id: u64) {
        let row = self.watchpoints.rows.get(&channel_id);
        let streak = row.map(|row| row.value);
        let due = self.watchpoints.due.contains(&channel_id);
        let credited = self.watchpoints.slots.contains_key(&channel_id);
        let claim = self.watchpoints.claim_channels.contains(&channel_id)
            && !self.watchpoints.claims_asked.contains(&channel_id);
        let balance = self.watchpoints.balance(channel_id);
        let balance = balance.map(|known| self.watchpoints.spending.left(channel_id, known));
        let config = self.channel_config(channel_id);
        let Some(detail) = self.channels_state.by_id.get_mut(&channel_id) else {
            return;
        };
        if detail.points_streak == streak
            && detail.points_due == due
            && detail.points_credited == credited
            && detail.points_claim == claim
            && detail.points_balance == balance
        {
            return;
        }
        detail.points_streak = streak;
        detail.points_due = due;
        detail.points_credited = credited;
        detail.points_claim = claim;
        detail.points_balance = balance;
        let view = detail.view(config.as_ref());
        self.bus.publish(Update::ChannelUpsert(Box::new(view)));
    }

    fn sync_all_points(&mut self) {
        let ids: Vec<u64> = self.config.channels.iter().map(|c| c.id).collect();
        for channel_id in ids {
            self.sync_points_detail(channel_id);
        }
    }

    /// Registers the OAuth topics for the signed-in account (once,
    /// under fresh handles). Subscribing waits for `authenticateResponse`
    /// ok — `subscribe_oauth_pending` on that path — because the server
    /// rejects OAuth topics before authentication.
    pub(crate) fn ensure_oauth_subs(&mut self) {
        let Some(user_id) = self.config.account.as_ref().map(|a| a.user_id) else {
            return;
        };
        for topic in [
            crate::hermes::Topic::CommunityPointsUser(user_id),
            crate::hermes::Topic::ViewerMilestones(user_id),
            crate::hermes::Topic::UserDrops(user_id),
            crate::hermes::Topic::UserBits(user_id),
            crate::hermes::Topic::UserEmotes(user_id),
        ] {
            self.ensure_topic(topic);
        }
        self.spawn_bits_read();
    }

    /// Sends the registered OAuth subscriptions that have not been sent
    /// on this session yet (auth gate opened).
    pub(crate) async fn subscribe_oauth_pending(&mut self) {
        let pairs: Vec<(crate::utils::NanoId, crate::hermes::Topic)> = self
            .hermes_state
            .sub_ids
            .iter()
            .filter(|(topic, entry)| topic.is_oauth() && entry.attempt == Generation::default())
            .map(|(topic, entry)| (entry.sub_id, *topic))
            .collect();
        self.subscribe(&pairs).await;
    }

    /// Drops one account's OAuth subscriptions (logout/revoke): the
    /// topics name that user, and keeping them would resubscribe
    /// another account's feeds after the next login.
    pub(crate) fn drop_oauth_subs(&mut self) {
        self.hermes_state.sub_ids.retain(|topic, _| {
            !matches!(
                topic,
                crate::hermes::Topic::CommunityPointsUser(_)
                    | crate::hermes::Topic::ViewerMilestones(_)
                    | crate::hermes::Topic::UserDrops(_)
                    | crate::hermes::Topic::UserBits(_)
                    | crate::hermes::Topic::UserEmotes(_)
            )
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn attempt(events_in_round: u32, round: u32) -> StreakAttempt {
        StreakAttempt {
            channel_id: 7,
            broadcast_id: Some(99),
            events_in_round,
            round,
            ..StreakAttempt::default()
        }
    }

    #[test]
    fn the_slot_gate_waits_for_the_full_window() {
        assert!(slot_gate_open(None, 1_000_000));
        assert!(!slot_gate_open(
            Some(1_000_000),
            1_000_000 + SLOT_GATE_MS - 1
        ));
        assert!(slot_gate_open(Some(1_000_000), 1_000_000 + SLOT_GATE_MS));
    }

    #[test]
    fn due_streaks_take_the_places_before_points() {
        assert_eq!(pick_credited(&[3], &[], &[1, 2, 4]), [3, 1]);
        assert_eq!(pick_credited(&[], &[], &[4, 5, 6]), [4, 5]);
        assert_eq!(pick_credited(&[5, 6, 7], &[], &[1]), [5, 6]);
        // A channel in both lists is credited once.
        assert_eq!(pick_credited(&[2], &[], &[2, 1]), [2, 1]);
    }

    #[test]
    fn streaks_go_first_then_watched_channels_then_points() {
        assert_eq!(pick_credited(&[3], &[4], &[1, 4]), [3, 4]);
        assert_eq!(pick_credited(&[3, 5], &[4], &[1, 4]), [3, 5]);
        assert_eq!(pick_credited(&[], &[4], &[1, 4]), [4, 1]);
        // Every watched channel is sent, except while a streak needs its place.
        assert_eq!(pick_credited(&[], &[4, 5, 6], &[1]), [4, 5, 6]);
        assert_eq!(pick_credited(&[3], &[4, 5, 6], &[1]), [3, 4]);
        assert_eq!(pick_credited(&[5], &[4, 5, 6], &[1]), [5, 4]);
    }

    #[test]
    fn ranking_keeps_the_users_order() {
        // 4 was added after the list was made; 9 is no longer followed.
        assert_eq!(ranked(&[3, 9, 1], &[1, 2, 3, 4]), [3, 1, 2, 4]);
    }

    #[test]
    fn events_advance_rounds_then_rest_then_exhaust() {
        let mut att = attempt(0, 0);
        for i in 1..ROUND_EVENTS {
            assert!(record_event(&mut att, 99, i64::from(i) * 60_000));
            assert_eq!(att.events_in_round, i);
            assert_eq!(att.round, 0);
        }
        assert!(record_event(&mut att, 99, 15 * 60_000));
        assert_eq!(att.events_in_round, 0);
        assert_eq!(att.round, 1);
        assert_eq!(att.rest_until_ms, Some(15 * 60_000 + ROUND_REST_MS));
        // Resting: events refused until the rest lapses.
        let resting_until = att.rest_until_ms.expect("resting");
        assert!(!record_event(&mut att, 99, resting_until - 1));
        // Three completed rounds exhaust the broadcast (24 h rest).
        att.events_in_round = ROUND_EVENTS - 1;
        att.round = 2;
        att.rest_until_ms = None;
        assert!(record_event(&mut att, 99, 10_000_000));
        assert_eq!(att.round, MAX_ROUNDS);
        assert_eq!(att.rest_until_ms, Some(10_000_000 + EXHAUSTED_REST_MS));
    }

    #[test]
    fn a_new_broadcast_restarts_the_attempt() {
        let mut att = attempt(9, 1);
        att.rest_until_ms = Some(i64::MAX);
        assert!(record_event(&mut att, 100, 5_000_000));
        assert_eq!(att.broadcast_id, Some(100));
        assert_eq!(att.events_in_round, 1);
        assert_eq!(att.round, 0);
        assert_eq!(att.rest_until_ms, None);
    }

    #[test]
    fn only_the_same_broadcast_keeps_an_attempt_resting() {
        let mut att = attempt(0, 1);
        att.rest_until_ms = Some(1_000);
        assert!(resting(&att, NonZeroU64::new(99), 999));
        assert!(!resting(&att, NonZeroU64::new(99), 1_000));
        assert!(!resting(&att, NonZeroU64::new(100), 999));
    }

    /// A persisted hash Twitch dropped, or any other refused query, is a 200.
    #[test]
    fn a_refused_query_is_not_an_empty_answer() {
        let answer = |json: &str| {
            let value: Value = sonic_rs::from_str(json).expect("json");
            answer_data("the read", 200, &value).map(|_| ())
        };
        assert!(answer(r#"{"data":{"ok":1}}"#).is_ok());
        assert!(answer(r#"{"data":null}"#).is_err());
        assert!(answer("null").is_err());
        let error = answer(r#"{"errors":[{"message":"PersistedQueryNotFound"}]}"#).unwrap_err();
        assert!(error.contains("PersistedQueryNotFound"), "{error}");
    }

    #[test]
    fn a_claim_settles_only_when_the_answer_names_it() {
        let claim = |json: &str| {
            let value: Value = sonic_rs::from_str(json).expect("json");
            parse_claim(&value).map(|outcome| (outcome.earned, outcome.current))
        };
        assert_eq!(
            claim(
                r#"{"claimCommunityPoints":{"claim":{"id":"c","pointsEarnedTotal":50},
                    "currentPoints":1050,"error":null}}"#
            ),
            Ok((50, 1050))
        );
        assert!(claim(r#"{"claimCommunityPoints":null}"#).is_err());
        assert!(
            claim(
                r#"{"claimCommunityPoints":{"claim":null,"currentPoints":0,
                    "error":{"code":"NOT_FOUND"}}}"#
            )
            .is_err()
        );
    }

    /// The nested shape is Twitch's, the flat one the mock edge's.
    #[test]
    fn points_pushes_parse_nested_and_flat() {
        let parse = |json: &str, expected: PointsPush<'_>| {
            let value: Value = sonic_rs::from_str(json).expect("json");
            assert_eq!(PointsPush::parse(&value), expected, "{json}");
        };
        let earned = PointsPush {
            kind: "points-earned",
            channel_id: Some(7),
            balance: Some(1_010),
            reason: "WATCH",
            claim_id: None,
        };
        parse(
            r#"{"type":"points-earned","data":{"channel_id":"7",
                "point_gain":{"channel_id":"7","total_points":10,"reason_code":"WATCH"},
                "balance":{"channel_id":"7","balance":1010}}}"#,
            earned,
        );
        parse(
            r#"{"type":"points-earned","reason":"WATCH","channel_id":7,"balance":1010}"#,
            PointsPush {
                kind: "points-earned",
                channel_id: Some(7),
                balance: Some(1_010),
                reason: "WATCH",
                claim_id: None,
            },
        );
        parse(
            r#"{"type":"claim-available","data":{"claim":{"id":"chest","channel_id":"7"}}}"#,
            PointsPush {
                kind: "claim-available",
                channel_id: Some(7),
                balance: None,
                reason: "",
                claim_id: Some("chest"),
            },
        );
    }

    #[test]
    fn settlement_follows_the_stamps() {
        let row = |value, achieved_at_ms, suspended| StreakRow {
            value,
            suspended,
            achieved_at_ms,
        };
        let att = StreakAttempt {
            last_value: 3,
            last_achieved_ms: Some(1_000),
            ..attempt(4, 0)
        };
        assert_eq!(settle(&att, &row(4, 2_000, false)), Settle::Achieved);
        assert_eq!(settle(&att, &row(3, 2_000, false)), Settle::Restarted);
        assert_eq!(settle(&att, &row(3, 1_000, false)), Settle::Keep);
        assert_eq!(settle(&att, &row(4, 2_000, true)), Settle::Dead);
    }
}
