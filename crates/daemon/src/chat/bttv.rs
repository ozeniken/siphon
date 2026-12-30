//! `BetterTTV` live emote updates (`wss://sockets.betterttv.net/ws`) wire
//! types and pure parsers. The socket lifecycle lives in `chat.rs` beside
//! the 7TV `EventAPI` socket.
//!
//! BTTV only announces channel emote changes; the docs say the events miss
//! some edits, so a channel event triggers a refetch of that channel's set.

use std::collections::HashSet;
use std::collections::VecDeque;
use std::num::NonZeroU64;
use std::time::Duration;
use std::time::Instant;

use sonic_rs::JsonValueTrait as _;
use sonic_rs::Value;
use sonic_rs::json;

use super::emote;
use super::emote::EmoteMap;
use crate::constants::CHAT_PATIENCE;
use crate::link;
use crate::link::Link;
use crate::link::Peer;
use crate::link::Ping;

pub const SOCKET_URL: &str = "wss://sockets.betterttv.net/ws";

pub fn url() -> String {
    std::env::var("SIPHON_BTTV_EVENT_URL").unwrap_or_else(|_| SOCKET_URL.to_owned())
}

/// One parsed server frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Frame {
    /// An emote was added, updated or removed in this Twitch channel.
    ChannelChanged(u64),
    /// A user's BTTV features were announced: personal emotes keyed by code.
    UserLookup(Box<UserLookup>),
    Other,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UserLookup {
    pub twitch_id: u64,
    pub emotes: EmoteMap,
}

/// Parses one JSON text frame from the BTTV socket.
#[must_use]
pub fn parse_frame(text: &str) -> Option<Frame> {
    let value: Value = sonic_rs::from_str(text).ok()?;
    let name = value["name"].as_str()?;
    if name == "lookup_user" {
        let data = &value["data"];
        let twitch_id = data["providerId"]
            .as_str()
            .and_then(|id| id.parse::<u64>().ok())
            .or_else(|| data["providerId"].as_u64())?;
        return Some(Frame::UserLookup(Box::new(UserLookup {
            twitch_id,
            emotes: emote::parse_bttv_list(&data["emotes"]),
        })));
    }
    if !matches!(name, "emote_create" | "emote_update" | "emote_delete") {
        return Some(Frame::Other);
    }
    let channel = value["data"]["channel"].as_str()?;
    let channel = channel.strip_prefix("twitch:")?.parse::<u64>().ok()?;
    Some(Frame::ChannelChanged(channel))
}

#[must_use]
pub fn join_frame(channel: u64) -> String {
    sonic_rs::to_string(&json!({
        "name": "join_channel",
        "data": { "name": format!("twitch:{channel}") },
    }))
    .unwrap_or_default()
}

/// Asks BTTV to announce one user's features (including personal emotes) to
/// everyone in `channel`; the server answers with `lookup_user`.
#[must_use]
pub fn broadcast_frame(channel: u64, twitch_id: u64) -> String {
    sonic_rs::to_string(&json!({
        "name": "broadcast_me",
        "data": {
            "provider": "twitch",
            "providerId": twitch_id.to_string(),
            "channel": format!("twitch:{channel}"),
        },
    }))
    .unwrap_or_default()
}

#[must_use]
pub fn part_frame(channel: u64) -> String {
    sonic_rs::to_string(&json!({
        "name": "part_channel",
        "data": { "name": format!("twitch:{channel}") },
    }))
    .unwrap_or_default()
}

/// The protocol state of one live socket.
#[derive(Default)]
pub struct Session {
    pub joined: Vec<u64>,
}

impl link::Session for Session {
    const PEER: Peer = Peer::Bttv;
    /// The server has no heartbeat of its own.
    const PING: Option<Ping> = Some(Ping::Frame);
    const WELCOME: Option<Duration> = None;

    fn patience(&self) -> Duration {
        CHAT_PATIENCE
    }
}

pub struct ChatBttv {
    pub socket: Link<Session>,
    /// Queued `(channel, twitch user)` announcements waiting for the
    /// server's one-per-five-seconds `broadcast_me` budget.
    pub lookup_queue: VecDeque<(u64, u64)>,
    /// Users already announced (or queued) recently, bounded FIFO.
    lookup_known: HashSet<u64>,
    lookup_order: VecDeque<u64>,
    pub last_broadcast: Option<Instant>,
}

impl ChatBttv {
    /// The server accepts one `broadcast_me` per connection every 5 s and
    /// silently drops extras; keep a small margin.
    const BROADCAST_INTERVAL: Duration = Duration::from_millis(5_100);
    pub const MAX_KNOWN: usize = 2_048;
    /// Queue and known-user caps so a busy wall cannot grow them unbounded.
    pub const MAX_QUEUE: usize = 256;

    #[must_use]
    pub fn new() -> Self {
        Self {
            socket: Link::new(Duration::from_secs(60)),
            lookup_queue: VecDeque::new(),
            lookup_known: HashSet::new(),
            lookup_order: VecDeque::new(),
            last_broadcast: None,
        }
    }

    /// When the next queued announcement may go out.
    pub fn next_broadcast(&self) -> Option<Instant> {
        self.lookup_queue.front()?;
        Some(
            self.last_broadcast
                .map_or_else(Instant::now, |last| last + Self::BROADCAST_INTERVAL),
        )
    }

    /// Queues a user announcement if this user has not been looked up yet.
    pub fn request_lookup(&mut self, channel: u64, twitch_id: NonZeroU64) {
        let twitch_id = twitch_id.get();
        if self.lookup_known.contains(&twitch_id) || self.lookup_queue.len() >= Self::MAX_QUEUE {
            return;
        }
        self.lookup_known.insert(twitch_id);
        self.lookup_order.push_back(twitch_id);
        while self.lookup_order.len() > Self::MAX_KNOWN {
            if let Some(old) = self.lookup_order.pop_front() {
                self.lookup_known.remove(&old);
            }
        }
        self.lookup_queue.push_back((channel, twitch_id));
    }

    /// Lets a user whose queued announcement was dropped be asked for again.
    pub fn forget_lookup(&mut self, twitch_id: u64) {
        if self.lookup_known.remove(&twitch_id) {
            self.lookup_order.retain(|id| *id != twitch_id);
        }
    }

    /// Clears the announcement history (sign-out/sign-in): personal emotes
    /// are re-discovered for the new session.
    pub fn reset_lookups(&mut self) {
        self.lookup_queue.clear();
        self.lookup_known.clear();
        self.lookup_order.clear();
        self.last_broadcast = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_channel_emote_events() {
        for name in ["emote_create", "emote_update", "emote_delete"] {
            let frame = parse_frame(&format!(
                r#"{{"name":"{name}","data":{{"channel":"twitch:936171791","emote":{{"id":"x","code":"y"}}}}}}"#
            ));
            assert_eq!(frame, Some(Frame::ChannelChanged(936_171_791)));
        }
        let lookup = parse_frame(
            r#"{"name":"lookup_user","data":{"name":"vasp","providerId":"38974721",
                "channel":"twitch:91067577","pro":true,"emotes":[
                    {"id":"61f013ba06fd6a9f5be219f3","code":"COPIUM",
                     "imageType":"png","animated":false}
                ]}}"#,
        )
        .expect("lookup frame");
        let Frame::UserLookup(lookup) = lookup else {
            panic!("expected lookup_user, got {lookup:?}");
        };
        let UserLookup { twitch_id, emotes } = *lookup;
        assert_eq!(twitch_id, 38_974_721);
        assert_eq!(
            emotes["COPIUM"].image,
            "https://cdn.betterttv.net/emote/61f013ba06fd6a9f5be219f3/2x.webp".into()
        );
        assert_eq!(
            parse_frame(r#"{"name":"lookup_user","data":{"providerId":"1","channel":"twitch:2"}}"#)
                .map(|frame| matches!(frame, Frame::UserLookup(_))),
            Some(true)
        );
        assert_eq!(
            parse_frame(r#"{"name":"user_update","data":{"providerId":"1"}}"#),
            Some(Frame::Other)
        );
        assert_eq!(
            parse_frame(r#"{"name":"emote_create","data":{"channel":"kick:1"}}"#),
            None
        );
    }

    #[test]
    fn a_dropped_announcement_can_be_queued_again() {
        let mut bttv = ChatBttv::new();
        let chatter = NonZeroU64::new(7).expect("an id");
        bttv.request_lookup(1, chatter);
        bttv.request_lookup(2, chatter);
        assert_eq!(bttv.lookup_queue.len(), 1, "asked for once");
        bttv.lookup_queue.clear();
        bttv.forget_lookup(7);
        bttv.request_lookup(2, chatter);
        assert_eq!(bttv.lookup_queue, [(2, 7)]);
    }

    #[test]
    fn join_and_part_frames_match_the_wire_shape() {
        let frame: Value = sonic_rs::from_str(&join_frame(42)).expect("json");
        assert_eq!(frame["name"].as_str(), Some("join_channel"));
        assert_eq!(frame["data"]["name"].as_str(), Some("twitch:42"));
        let frame: Value = sonic_rs::from_str(&part_frame(42)).expect("json");
        assert_eq!(frame["name"].as_str(), Some("part_channel"));
        assert_eq!(frame["data"]["name"].as_str(), Some("twitch:42"));

        let frame: Value = sonic_rs::from_str(&broadcast_frame(42, 99)).expect("json");
        assert_eq!(frame["name"].as_str(), Some("broadcast_me"));
        assert_eq!(frame["data"]["provider"].as_str(), Some("twitch"));
        assert_eq!(frame["data"]["providerId"].as_str(), Some("99"));
        assert_eq!(frame["data"]["channel"].as_str(), Some("twitch:42"));
    }
}
