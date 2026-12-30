//! 7TV `EventAPI` (`wss://events.7tv.io/v3`) wire types and pure parsers, and what the app
//! does with the socket: its lifecycle, subscriptions and dispatches.
//!
//! The protocol shapes are opcodes, subscription frames, and the dispatches chat cares about (`emote_set.update` for live
//! channel/personal emote changes, `entitlement.create/delete` for chatters'
//! personal emote sets).
use std::collections::HashSet;
use std::num::NonZeroU64;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;
use std::time::Instant;

use sonic_rs::JsonContainerTrait as _;
use sonic_rs::JsonValueTrait as _;
use sonic_rs::Value;
use sonic_rs::json;

use super::emote;
use super::emote::Provider;
use super::sets::SetKey;
use crate::app::App;
use crate::app::JobDone;
use crate::http::ws::WsStream;
use crate::link;
use crate::link::Peer;
use crate::link::Side;
use crate::link::Step;
use crate::utils::Generation;

/// 7TV's public `EventAPI` WebSocket. `SIPHON_7TV_EVENT_URL` overrides it in
/// dev, like the other endpoint overrides.
pub const EVENT_API_URL: &str = "wss://events.7tv.io/v3";

pub fn url() -> String {
    std::env::var("SIPHON_7TV_EVENT_URL").unwrap_or_else(|_| EVENT_API_URL.to_owned())
}

/// How long the socket may take to send its HELLO after connecting.
pub const EVENTS_WELCOME_TIMEOUT: Duration = Duration::from_secs(10);
/// Before HELLO names the real interval, use this heartbeat assumption.
pub const EVENTS_DEFAULT_HEARTBEAT: Duration = Duration::from_secs(15);

/// One `EventAPI` subscription key; the socket's subscribed set is diffed
/// against the desired set on every maintain pass.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum EventSub {
    /// `entitlement.*` conditioned on a Twitch channel: chatters' personal
    /// emote entitlements arrive on presence updates.
    Entitlements(u64),
    /// `emote_set.update` by object id: a channel's active 7TV set or a
    /// personal emote set.
    Set(Arc<str>),
}

impl EventSub {
    fn type_and_condition(&self) -> (&'static str, Value) {
        match self {
            Self::Entitlements(channel) => (
                "entitlement.*",
                json!({
                    "ctx": "channel",
                    "platform": "TWITCH",
                    "id": channel.to_string(),
                }),
            ),
            Self::Set(set_id) => ("emote_set.update", json!({ "object_id": &**set_id })),
        }
    }

    fn frame(&self, op: u16) -> String {
        let (kind, condition) = self.type_and_condition();
        sonic_rs::to_string(&json!({
            "op": op,
            "d": { "type": kind, "condition": condition },
        }))
        .unwrap_or_default()
    }

    #[must_use]
    pub fn subscribe_frame(&self) -> String {
        self.frame(35)
    }

    #[must_use]
    pub fn unsubscribe_frame(&self) -> String {
        self.frame(36)
    }
}

/// The protocol state of one live `EventAPI` socket.
pub struct Session {
    pub heartbeat: Duration,
    pub subscribed: HashSet<EventSub>,
}

impl Session {
    pub fn new() -> Self {
        Self {
            heartbeat: EVENTS_DEFAULT_HEARTBEAT,
            subscribed: HashSet::new(),
        }
    }
}

impl link::Session for Session {
    const PEER: Peer = Peer::SevenTv;
    const WELCOME: Option<Duration> = Some(EVENTS_WELCOME_TIMEOUT);

    /// Three missed heartbeats.
    fn patience(&self) -> Duration {
        self.heartbeat.saturating_mul(3)
    }
}

/// One parsed server frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Frame {
    Hello { heartbeat: Duration },
    Heartbeat,
    Reconnect,
    Ack,
    Error(String),
    EndOfStream,
    Dispatch(Dispatch),
    Other,
}

/// The dispatches chat acts on; everything else is ignored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Dispatch {
    /// `emote_set.update`: refetch that set whole.
    EmoteSetUpdate {
        set_id: String,
    },
    /// `entitlement.create` of kind `EMOTE_SET`.
    EntitlementCreated {
        set_id: String,
        twitch_ids: Vec<u64>,
    },
    /// `entitlement.delete` of kind `EMOTE_SET`.
    EntitlementDeleted {
        set_id: String,
        twitch_ids: Vec<u64>,
    },
    Other(String),
}

/// Parses one JSON text frame from the `EventAPI` socket.
#[must_use]
pub fn parse_frame(text: &str) -> Option<Frame> {
    let value: Value = sonic_rs::from_str(text).ok()?;
    let op = value["op"].as_u64()?;
    let data = &value["d"];
    Some(match op {
        0 => {
            let kind = data["type"].as_str().unwrap_or_default();
            Frame::Dispatch(parse_dispatch(kind, &data["body"]))
        }
        1 => {
            let heartbeat_ms = data["heartbeat_interval"].as_u64().unwrap_or(15_000);
            Frame::Hello {
                heartbeat: Duration::from_millis(heartbeat_ms.max(1_000)),
            }
        }
        2 => Frame::Heartbeat,
        4 => Frame::Reconnect,
        5 => Frame::Ack,
        6 => Frame::Error(
            data["message"]
                .as_str()
                .unwrap_or("unspecified EventAPI error")
                .to_owned(),
        ),
        7 => Frame::EndOfStream,
        _ => Frame::Other,
    })
}

/// Parses one dispatch payload (`d.type` + `d.body`).
#[must_use]
pub fn parse_dispatch(kind: &str, body: &Value) -> Dispatch {
    match kind {
        "emote_set.update" => match body["id"].as_str() {
            Some(set_id) if !set_id.is_empty() => Dispatch::EmoteSetUpdate {
                set_id: set_id.to_owned(),
            },
            _ => Dispatch::Other(kind.to_owned()),
        },
        "entitlement.create" | "entitlement.delete" => {
            let object = &body["object"];
            if object["kind"].as_str() != Some("EMOTE_SET") {
                return Dispatch::Other(kind.to_owned());
            }
            let Some(set_id) = object["ref_id"].as_str().filter(|id| !id.is_empty()) else {
                return Dispatch::Other(kind.to_owned());
            };
            let mut twitch_ids: Vec<u64> =
                object["user"]["connections"]
                    .as_array()
                    .map_or_else(Vec::new, |connections| {
                        connections
                            .iter()
                            .filter(|conn| conn["platform"].as_str() == Some("TWITCH"))
                            .filter_map(|conn| {
                                conn["id"]
                                    .as_str()
                                    .and_then(|id| id.parse::<u64>().ok())
                                    .or_else(|| conn["id"].as_u64())
                            })
                            .collect()
                    });
            twitch_ids.sort_unstable();
            twitch_ids.dedup();
            if twitch_ids.is_empty() {
                return Dispatch::Other(kind.to_owned());
            }
            if kind == "entitlement.create" {
                Dispatch::EntitlementCreated {
                    set_id: set_id.to_owned(),
                    twitch_ids,
                }
            } else {
                Dispatch::EntitlementDeleted {
                    set_id: set_id.to_owned(),
                    twitch_ids,
                }
            }
        }
        _ => Dispatch::Other(kind.to_owned()),
    }
}

impl App {
    /// The 7TV `EventAPI` socket's desired subscriptions: entitlement events
    /// for each room plus `emote_set.update` for each known channel/personal
    /// set. A set can come up more than once.
    fn desired_event_subs(&self) -> impl Iterator<Item = EventSub> {
        let channels = self.chat.rooms.keys().copied();
        let room_sets = self.chat.rooms.values();
        let room_sets = room_sets.filter_map(|room| room.emotes.seven_tv_set_id.as_ref());
        let sets = room_sets.chain(self.chat.personal.by_set.keys()).cloned();
        channels
            .map(EventSub::Entitlements)
            .chain(sets.map(EventSub::Set))
            .filter(|_| self.config.chat_third_party_emotes)
    }

    /// Whether [`Self::desired_event_subs`] has `sub`.
    fn wants_event_sub(&self, sub: &EventSub) -> bool {
        let rooms = &self.chat.rooms;
        self.config.chat_third_party_emotes
            && match sub {
                EventSub::Entitlements(channel) => rooms.contains_key(channel),
                EventSub::Set(id) => {
                    self.chat.personal.has_set(id)
                        || rooms
                            .values()
                            .any(|room| room.emotes.seven_tv_set_id.as_ref() == Some(id))
                }
            }
    }

    /// Keeps the 7TV `EventAPI` socket going and its subscriptions in step with
    /// the desired ones.
    pub(super) fn chat_events_maintain(&mut self) {
        let wanted = self.third_party_wanted();
        match self.chat.events.step(wanted, Instant::now()) {
            Step::Connect(generation) => self.connect(Peer::SevenTv, generation, url()),
            Step::Wait | Step::Lost => {}
            Step::Ready => self.chat_events_sync_subs(),
        }
    }

    fn chat_events_sync_subs(&mut self) {
        let Some(open) = self.chat.events.open() else {
            return;
        };
        let subscribed = &open.state.subscribed;
        let mut to_sub: Vec<EventSub> = self
            .desired_event_subs()
            .filter(|sub| !subscribed.contains(sub))
            .collect();
        let mut to_unsub: Vec<EventSub> = subscribed
            .iter()
            .filter(|sub| !self.wants_event_sub(sub))
            .cloned()
            .collect();
        to_sub.sort();
        to_sub.dedup();
        to_unsub.sort();
        let Some(open) = self.chat.events.open_mut() else {
            return;
        };
        for sub in to_unsub {
            open.socket.send_text(&sub.unsubscribe_frame());
            open.state.subscribed.remove(&sub);
        }
        for sub in to_sub {
            open.socket.send_text(&sub.subscribe_frame());
            open.state.subscribed.insert(sub);
        }
    }

    pub(crate) fn complete_chat_events_connect(
        &mut self,
        generation: Generation,
        socket: Option<Box<WsStream>>,
    ) {
        let session = Session::new();
        self.chat.events.land(generation, socket, session);
    }

    /// Handles one 7TV `EventAPI` text frame.
    pub(crate) fn handle_chat_events_text(&mut self, text: &str) {
        let Some(frame) = parse_frame(text) else {
            tracing::info!(target: "chat", "unparseable 7TV EventAPI frame: {text}");
            return;
        };
        match frame {
            Frame::Hello { heartbeat } => {
                if let Some(open) = self.chat.events.open_mut() {
                    open.state = Session {
                        heartbeat,
                        subscribed: HashSet::new(),
                    };
                }
                self.chat.events.welcome(Side::Current);
                tracing::info!(
                    target: "chat",
                    "7TV EventAPI welcomed (heartbeat {:?})",
                    heartbeat
                );
                self.chat_events_sync_subs();
                self.refresh_all_seven_tv_sets();
            }
            Frame::Heartbeat | Frame::Ack | Frame::Other => {}
            Frame::Reconnect => self.chat.events.lose("asked to reconnect"),
            Frame::Error(message) => {
                tracing::info!(target: "chat", "7TV EventAPI error: {message}");
            }
            Frame::EndOfStream => self.chat.events.lose("the server ended the stream"),
            Frame::Dispatch(dispatch) => self.handle_seven_tv_dispatch(dispatch),
        }
    }

    /// Re-fetches every known 7TV channel and personal set (after a welcome:
    /// a fresh session may have missed dispatches while disconnected).
    fn refresh_all_seven_tv_sets(&mut self) {
        for channel in self.room_ids() {
            self.refresh_set(SetKey::Room(channel, Provider::SevenTv));
        }
        let personal: Vec<Arc<str>> = self.chat.personal.by_set.keys().cloned().collect();
        for set_id in personal {
            self.refresh_set(SetKey::Personal(set_id.to_string()));
        }
    }

    fn handle_seven_tv_dispatch(&mut self, dispatch: Dispatch) {
        match dispatch {
            Dispatch::EmoteSetUpdate { set_id } => {
                // Several rooms may have the same set active.
                let rooms: Vec<u64> = self
                    .chat
                    .rooms
                    .iter()
                    .filter(|(_, room)| {
                        room.emotes.seven_tv_set_id.as_deref() == Some(set_id.as_str())
                    })
                    .map(|(&channel, _)| channel)
                    .collect();
                for channel in rooms {
                    self.refresh_set(SetKey::Room(channel, Provider::SevenTv));
                }
                if self.chat.personal.has_set(&set_id) {
                    self.refresh_set(SetKey::Personal(set_id));
                }
            }
            Dispatch::EntitlementCreated { set_id, twitch_ids } => {
                for owner in twitch_ids {
                    self.entitle(owner, &set_id);
                }
            }
            Dispatch::EntitlementDeleted { set_id, twitch_ids } => {
                for owner in twitch_ids {
                    if let Some(owner) = self.chat.personal.remove_entitlement(owner, &set_id) {
                        tracing::info!(
                            target: "chat",
                            "7TV personal emote set {set_id} removed from {owner}"
                        );
                        self.record_personal(owner);
                        self.republish_owner_messages(owner);
                    }
                }
            }
            Dispatch::Other(kind) => {
                tracing::debug!(target: "chat", "7TV EventAPI ignored dispatch {kind}");
            }
        }
    }

    /// Gives a chatter a 7TV personal set, and loads it unless that is done or
    /// under way.
    fn entitle(&mut self, owner: u64, set_id: &str) {
        let (affected, needs_load) = self.chat.personal.add_entitlement(owner, set_id);
        for owner in affected {
            self.republish_owner_messages(owner);
        }
        // Someone else's set, which is here already.
        if !needs_load {
            self.record_personal(owner);
        }
        let key = SetKey::Personal(set_id.to_owned());
        if needs_load && !self.chat.set_loads.running(&key) {
            self.refresh_set(key);
        }
    }

    /// Fetches our own 7TV account's personal emote set ids (if the account
    /// has a 7TV user with `flags & 4`).
    pub(super) fn discover_own_seven_tv_personal(&self) {
        let Some(owner) = self.chat.account_id.map(NonZeroU64::get) else {
            return;
        };
        if !self.config.chat_third_party_emotes {
            return;
        }
        let client = Rc::clone(&self.client);
        self.spawn_job(async move {
            let ids = emote::fetch_seven_tv_personal_set_ids(&client, owner).await;
            JobDone::ChatSevenTvOwnSetsDiscovered(owner, ids)
        });
    }

    pub(crate) fn on_seven_tv_own_sets_discovered(&mut self, owner: u64, ids: Option<Vec<String>>) {
        let Some(ids) = ids else {
            return;
        };
        for set_id in ids {
            self.entitle(owner, &set_id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_hello_and_heartbeat() {
        let hello = parse_frame(
            r#"{"op":1,"d":{"heartbeat_interval":48275,"session_id":"01ABC","subscription_limit":500},"t":1,"s":0}"#,
        )
        .expect("hello");
        assert_eq!(
            hello,
            Frame::Hello {
                heartbeat: Duration::from_millis(48_275),
            }
        );
        assert_eq!(
            parse_frame(r#"{"op":2,"d":{"count":0},"t":1,"s":1}"#),
            Some(Frame::Heartbeat)
        );
        assert_eq!(parse_frame(r#"{"op":4}"#), Some(Frame::Reconnect));
        assert_eq!(
            parse_frame(r#"{"op":5,"d":{"command":"SUBSCRIBE"}}"#),
            Some(Frame::Ack)
        );
    }

    #[test]
    fn parses_entitlement_create_for_personal_sets() {
        // Shape from the 7TV EventAPI docs / extension handler: body.object
        // with kind EMOTE_SET, ref_id = personal set id, user connections.
        let frame = parse_frame(
            r#"{"op":0,"d":{"type":"entitlement.create","body":{"object":{
                "id":"01ENT","kind":"EMOTE_SET","ref_id":"01SET",
                "user":{"id":"01USER","connections":[
                    {"platform":"DISCORD","id":"123"},
                    {"platform":"TWITCH","id":"936171791","username":"yugi2x"}
                ]}}}},"t":1,"s":2}"#,
        )
        .expect("frame");
        assert_eq!(
            frame,
            Frame::Dispatch(Dispatch::EntitlementCreated {
                set_id: "01SET".to_owned(),
                twitch_ids: vec![936_171_791],
            })
        );

        let delete = parse_dispatch(
            "entitlement.delete",
            &sonic_rs::from_str(
                r#"{"object":{"kind":"EMOTE_SET","ref_id":"01SET",
                    "user":{"connections":[{"platform":"TWITCH","id":"42"}]}}}"#,
            )
            .expect("json"),
        );
        assert_eq!(
            delete,
            Dispatch::EntitlementDeleted {
                set_id: "01SET".to_owned(),
                twitch_ids: vec![42],
            }
        );

        // Non-EMOTE_SET entitlements (PAINT, BADGE) are ignored.
        let paint = parse_dispatch(
            "entitlement.create",
            &sonic_rs::from_str(
                r#"{"object":{"kind":"PAINT","ref_id":"01PAINT",
                    "user":{"connections":[{"platform":"TWITCH","id":"42"}]}}}"#,
            )
            .expect("json"),
        );
        assert!(matches!(paint, Dispatch::Other(_)));
    }

    #[test]
    fn parses_emote_set_update_by_id() {
        let frame = parse_frame(
            r#"{"op":0,"d":{"type":"emote_set.update","body":{"id":"01SET",
                "pushed":[{"key":"emotes","value":{"id":"E1","name":"x"}}]}},"t":1,"s":3}"#,
        )
        .expect("frame");
        assert_eq!(
            frame,
            Frame::Dispatch(Dispatch::EmoteSetUpdate {
                set_id: "01SET".to_owned(),
            })
        );
    }

    #[test]
    fn subscription_frames_match_the_wire_shape() {
        let sub = EventSub::Entitlements(936_171_791);
        let frame: Value = sonic_rs::from_str(&sub.subscribe_frame()).expect("json");
        assert_eq!(frame["op"].as_u64(), Some(35));
        assert_eq!(frame["d"]["type"].as_str(), Some("entitlement.*"));
        assert_eq!(frame["d"]["condition"]["ctx"].as_str(), Some("channel"));
        assert_eq!(frame["d"]["condition"]["platform"].as_str(), Some("TWITCH"));
        assert_eq!(frame["d"]["condition"]["id"].as_str(), Some("936171791"));

        let set = EventSub::Set("01SET".into());
        let frame: Value = sonic_rs::from_str(&set.unsubscribe_frame()).expect("json");
        assert_eq!(frame["op"].as_u64(), Some(36));
        assert_eq!(frame["d"]["type"].as_str(), Some("emote_set.update"));
        assert_eq!(frame["d"]["condition"]["object_id"].as_str(), Some("01SET"));
    }
}
