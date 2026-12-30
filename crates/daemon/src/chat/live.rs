//! What else is going on in a room: raids, hype trains, shared chat, and the
//! signed-in account's own timeouts and bans there. Hermes tells all of it;
//! the join query says what was already under way.

use std::collections::HashSet;
use std::num::NonZeroU64;
use std::rc::Rc;

use siphon_shared::riffle::HypeTrainView;
use siphon_shared::riffle::OwnBan;
use siphon_shared::riffle::RaidView;
use siphon_shared::riffle::Response;
use siphon_shared::riffle::RpcError;
use siphon_shared::riffle::Update;
use sonic_rs::JsonContainerTrait as _;
use sonic_rs::JsonValueTrait as _;

use super::MessageId;
use super::Room;
use super::epoch_ms;
use super::image::ImageKey;
use super::irc;
use super::iso_ms;
use crate::app::App;
use crate::app::JobDone;
use crate::gql::ChannelDetail;
use crate::gql::fetch_channels;
use crate::query::Operation;
use crate::rewards::array;

const JOIN_RAID: Operation = Operation::new(
    "JoinRaid",
    "c6a332a86d1087fbbb1a8623aa01bd1313d2386e7c63be60fdb2d1901f01a4ae",
);
const LEAVE_RAID: Operation = Operation::new(
    "LeaveRaid",
    "b422736f8f5b41b2eb7156f5fe86fd21d1d983467a4b23382b1697f0edf39f96",
);

/// A channel in a shared chat.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sharer {
    id: u64,
    pub(super) name: String,
    pub(super) picture: Option<ImageKey>,
}

/// What a Hermes payload did to a card.
#[derive(Debug, PartialEq, Eq)]
enum Change<T> {
    Set(T),
    Over,
}

/// An ID that Twitch sends as text in some payloads and a number in others.
fn id(value: &sonic_rs::Value) -> Option<u64> {
    value
        .as_u64()
        .or_else(|| value.as_str().and_then(|text| text.parse().ok()))
}

/// One `raid.<channel>` payload. The topic carries raids leaving the channel.
fn raid_change(pubsub: &sonic_rs::Value, now_ms: i64) -> Option<Change<RaidView>> {
    let gone = match pubsub["type"].as_str()? {
        "raid_update_v2" => false,
        "raid_go_v2" => true,
        "raid_cancel_v2" => return Some(Change::Over),
        _ => return None,
    };
    let raid = &pubsub["raid"];
    let planned = epoch_ms(&raid["raid_created_at"])?
        + raid["force_raid_now_seconds"].as_i64().unwrap_or(0) * 1000;
    Some(Change::Set(RaidView {
        id: raid["id"].as_str()?.to_owned(),
        target: id(&raid["target_id"])?,
        target_login: raid["target_login"].as_str()?.to_owned(),
        target_display_name: raid["target_display_name"].as_str()?.to_owned(),
        viewers: raid["viewer_count"]
            .as_u64()
            .and_then(|viewers| viewers.try_into().ok())
            .unwrap_or(0),
        // The streamer can send it off early.
        goes_at_ms: if gone { planned.min(now_ms) } else { planned },
        gone,
    }))
}

/// A hype train as GQL and most Hermes payloads describe it.
pub(super) fn train_from_execution(execution: &sonic_rs::Value) -> Option<HypeTrainView> {
    let progress = &execution["progress"];
    Some(HypeTrainView {
        level: progress["level"]["value"].as_u64()?,
        progress: progress["progression"].as_u64()?,
        goal: progress["goal"].as_u64()?,
        expires_at_ms: iso_ms(&execution["expiresAt"])?,
        golden_kappa: execution["isGoldenKappaTrain"].as_bool().unwrap_or(false),
    })
}

/// One `hype-train-events-v2.<channel>` payload.
fn train_change(
    pubsub: &sonic_rs::Value,
    known: Option<&HypeTrainView>,
) -> Option<Change<HypeTrainView>> {
    let data = &pubsub["data"];
    match pubsub["type"].as_str()? {
        "hype-train-start" => train_from_execution(data).map(Change::Set),
        "hype-train-level-up" => train_from_execution(&data["hype_train"]).map(Change::Set),
        "hype-train-progression" => {
            let progress = &data["progress"];
            Some(Change::Set(HypeTrainView {
                level: progress["level"]["value"].as_u64()?,
                progress: progress["value"].as_u64()?,
                goal: progress["goal"].as_u64()?,
                expires_at_ms: iso_ms(&data["expires_at"])?,
                golden_kappa: known.is_some_and(|train| train.golden_kappa)
                    || data["variantTrainDetails"]["__typename"].as_str()
                        == Some("GoldenKappaTrainDetails"),
            }))
        }
        "hype-train-end" => Some(Change::Over),
        _ => None,
    }
}

/// The other channels in a shared chat.
pub(super) fn shared_with(session: &sonic_rs::Value, channel: u64) -> Vec<Sharer> {
    if session["status"].as_str() != Some("ACTIVE") {
        return Vec::new();
    }
    let Some(participants) = session["participants"].as_array() else {
        return Vec::new();
    };
    participants
        .iter()
        .filter(|participant| participant["status"].as_str() == Some("ACTIVE"))
        .map(|participant| &participant["channel"])
        .filter_map(|other| {
            let owner = &other["owner"];
            Some(Sharer {
                id: id(&other["id"]).filter(|id| *id != channel)?,
                name: owner["displayName"].as_str()?.to_owned(),
                picture: owner["profileImageURL"].as_str().map(ImageKey::from),
            })
        })
        .collect()
}

/// `chatRoomBanStatus` of the join query.
pub(super) fn ban_from_gql(status: &sonic_rs::Value) -> Option<OwnBan> {
    if status["isPermanent"].as_bool()? {
        return Some(OwnBan::Banned);
    }
    iso_ms(&status["expiresAt"]).map(|until_ms| OwnBan::Timeout { until_ms })
}

/// One `chatrooms-user-v1.<account>` payload: the channel, and the ban or
/// timeout now in force there.
fn own_ban_change(pubsub: &sonic_rs::Value, account: u64) -> Option<(u64, Option<OwnBan>)> {
    if pubsub["type"].as_str() != Some("user_moderation_action") {
        return None;
    }
    let data = &pubsub["data"];
    if id(&data["target_id"]) != Some(account) {
        return None;
    }
    let ban = match data["action"].as_str()? {
        "ban" => Some(OwnBan::Banned),
        "timeout" => Some(OwnBan::Timeout {
            until_ms: iso_ms(&data["expires_at"])?,
        }),
        "unban" | "untimeout" => None,
        _ => return None,
    };
    Some((id(&data["channel_id"])?, ban))
}

/// The other channels in the session of a `shared-chat-channel-v1` payload,
/// which names them by ID only. `None` for a payload without one.
fn sharing_change(pubsub: &sonic_rs::Value, channel: u64) -> Option<Vec<u64>> {
    if pubsub["type"].as_str() == Some("session-ended") {
        return Some(Vec::new());
    }
    let session = &pubsub["data"]["session"];
    if session["status"].as_str()? != "ACTIVE" {
        return Some(Vec::new());
    }
    let active = array(&session["participants"])
        .filter(|participant| participant["status"].as_str() == Some("ACTIVE"));
    Some(
        active
            .filter_map(|participant| id(&participant["channel_id"]))
            .filter(|&id| id != channel)
            .collect(),
    )
}

impl From<&ChannelDetail> for Sharer {
    fn from(channel: &ChannelDetail) -> Self {
        Self {
            id: channel.id,
            name: channel.display_name.clone(),
            picture: Some(channel.profile_image_url.as_str().into()),
        }
    }
}

impl App {
    /// One Hermes raid payload.
    pub(crate) fn on_raid(&mut self, channel: u64, pubsub: &sonic_rs::Value) {
        let Some(change) = raid_change(pubsub, crate::time::now_ms()) else {
            return;
        };
        let Some(room) = self.chat.rooms.get_mut(&channel) else {
            return;
        };
        let raid = match change {
            Change::Set(raid) => Some(raid),
            Change::Over => None,
        };
        if room.raid != raid {
            room.raid.clone_from(&raid);
            self.bus.publish(Update::ChatRaid { channel, raid });
        }
    }

    /// Counts the account in a room's raid, or out of it.
    pub(crate) fn join_raid(
        &mut self,
        channel: u64,
        raid_id: &str,
        join: bool,
    ) -> Result<Response, RpcError> {
        let refuse = |why: &str| RpcError::BadRequest(why.to_owned());
        let Some(auth) = self.auth() else {
            return Err(refuse("Twitch counts you in a raid only when signed in."));
        };
        let room = self.chat.rooms.get(&channel);
        let raid = room.and_then(|room| room.raid.as_ref());
        if raid.is_none_or(|raid| raid.id != raid_id || raid.gone) {
            return Err(refuse("That raid has left."));
        }
        let (operation, field) = if join {
            (&JOIN_RAID, "joinRaid")
        } else {
            (&LEAVE_RAID, "leaveRaid")
        };
        let body = operation.body(&sonic_rs::json!({ "input": { "raidID": raid_id } }));
        let client = Rc::clone(&self.client);
        self.spawn_job(async move {
            let result = match auth.change(&client, &body).await {
                Ok(data) if data[field].is_null() => {
                    Err("Twitch did not count you in or out of the raid.".to_owned())
                }
                Ok(_) => Ok(()),
                Err(error) => Err(error.about("The raid")),
            };
            JobDone::RaidAnswered(channel, result)
        });
        Ok(Response::Ack)
    }

    /// One Hermes hype train payload.
    pub(crate) fn on_hype_train(&mut self, channel: u64, pubsub: &sonic_rs::Value) {
        let Some(room) = self.chat.rooms.get_mut(&channel) else {
            return;
        };
        let Some(change) = train_change(pubsub, room.train.as_ref()) else {
            return;
        };
        room.moved.train = true;
        let train = match change {
            Change::Set(train) => Some(train),
            Change::Over => None,
        };
        self.set_hype_train(channel, train);
    }

    /// The hype train as the join query found it.
    pub(super) fn on_hype_train_found(&mut self, channel: u64, train: Option<HypeTrainView>) {
        if self
            .chat
            .rooms
            .get(&channel)
            .is_some_and(|room| !room.moved.train)
        {
            self.set_hype_train(channel, train);
        }
    }

    fn set_hype_train(&mut self, channel: u64, train: Option<HypeTrainView>) {
        if let Some(room) = self.chat.rooms.get_mut(&channel)
            && room.train != train
        {
            room.train.clone_from(&train);
            self.bus.publish(Update::ChatHypeTrain { channel, train });
        }
    }

    /// One Hermes shared chat payload.
    pub(crate) fn on_shared_chat(&mut self, channel: u64, pubsub: &sonic_rs::Value) {
        let Some(room) = self.chat.rooms.get_mut(&channel) else {
            return;
        };
        let Some(sharing) = sharing_change(pubsub, channel) else {
            tracing::info!(target: "chat", "a shared chat push for {channel} names no session");
            self.start_join_query(channel);
            return;
        };
        room.moved.shared = true;
        self.want_sharers(&sharing);
        self.change_room_state(channel, |room| room.shared_with = sharing);
    }

    /// The names of the channels a room shares its chat with, as far as they
    /// are known.
    pub(super) fn sharer_names(&self, room: &Room) -> Vec<String> {
        let sharers = room.shared_with.iter();
        sharers
            .filter_map(|id| Some(self.chat.sharers.get(id)?.name.clone()))
            .collect()
    }

    /// Finds out who these channels are. Asked once for each: a busy chat must
    /// not repeat a request that fails.
    pub(super) fn want_sharers(&mut self, channels: &[u64]) {
        let mut known = Vec::new();
        let mut unknown = Vec::new();
        for &channel in channels {
            if self.chat.sharers.contains_key(&channel) {
                continue;
            }
            if let Some(detail) = self.channels_state.by_id.get(&channel) {
                known.push(Sharer::from(detail));
            } else if self.chat.sharers_asked.insert(channel) {
                unknown.push(channel);
            }
        }
        if !known.is_empty() {
            self.learn_sharers(known);
        }
        if unknown.is_empty() {
            return;
        }
        let client = Rc::clone(&self.client);
        let client_id = self.client_id.clone();
        self.spawn_job(async move {
            let found = fetch_channels(&client, client_id.as_deref(), &unknown).await;
            let users = found
                .inspect_err(|error| tracing::info!(target: "chat", "who shares a chat: {error}"))
                .map_or_else(|_| Vec::new(), |found| found.users);
            JobDone::ChatSharers(users.iter().map(Sharer::from).collect())
        });
    }

    /// The shared chat as the join query found it.
    pub(super) fn on_shared_chat_found(&mut self, channel: u64, sharers: Vec<Sharer>) {
        if self
            .chat
            .rooms
            .get(&channel)
            .is_some_and(|room| !room.moved.shared)
        {
            let sharing = sharers.iter().map(|sharer| sharer.id).collect();
            self.learn_sharers(sharers);
            self.change_room_state(channel, |room| room.shared_with = sharing);
        }
    }

    /// Keeps who these channels are, for the rooms and messages that name them.
    pub(crate) fn learn_sharers(&mut self, sharers: Vec<Sharer>) {
        let mut changed: HashSet<u64> = HashSet::new();
        for sharer in sharers {
            let id = sharer.id;
            if self.chat.sharers.get(&id) != Some(&sharer) {
                self.chat.sharers.insert(id, sharer);
                changed.insert(id);
            }
        }
        if changed.is_empty() {
            return;
        }
        self.republish_shared(&changed);
        for (&channel, room) in &self.chat.rooms {
            if room.shared_with.iter().any(|id| changed.contains(id)) {
                self.publish_room_state(channel);
            }
        }
    }

    /// Draws again the messages that came from these channels.
    fn republish_shared(&mut self, sources: &HashSet<u64>) {
        let pictures: Vec<ImageKey> = sources
            .iter()
            .filter_map(|source| self.chat.sharers.get(source)?.picture.clone())
            .collect();
        for picture in &pictures {
            self.kick_emote_image(picture);
        }
        for (&channel, room) in &self.chat.rooms {
            let ids: Vec<&MessageId> = room
                .ring_messages()
                .filter(|msg| msg.source.is_some_and(|source| sources.contains(&source)))
                .map(|msg| &msg.id)
                .collect();
            for id in ids {
                self.publish_chat_message(channel, id);
            }
        }
    }

    /// One Hermes payload about the signed-in account.
    pub(crate) fn on_own_moderation(&mut self, pubsub: &sonic_rs::Value) {
        if let Some(account_id) = self.chat.account_id
            && let Some((channel, ban)) = own_ban_change(pubsub, account_id.get())
        {
            self.set_own_ban(channel, ban);
        }
    }

    /// A `CLEARCHAT` naming the signed-in account, which arrives even while
    /// Hermes is down.
    pub(super) fn note_own_clearchat(&mut self, channel: u64, line: &irc::IrcLine<'_>) {
        // In a shared chat, the timeout may be in the other channel.
        let elsewhere = line
            .tag("source-room-id")
            .is_some_and(|source| source.parse() != Ok(channel));
        let target = line
            .tag("target-user-id")
            .and_then(|raw| raw.parse::<NonZeroU64>().ok());
        if elsewhere || target.is_none() || target != self.chat.account_id {
            return;
        }
        let seconds = line
            .tag("ban-duration")
            .and_then(|raw| raw.parse::<i64>().ok());
        let sent_at_ms = line
            .tag("tmi-sent-ts")
            .and_then(|raw| raw.parse().ok())
            .unwrap_or_else(crate::time::now_ms);
        let ban = seconds.map_or(OwnBan::Banned, |seconds| OwnBan::Timeout {
            until_ms: sent_at_ms + seconds * 1000,
        });
        self.set_own_ban(channel, Some(ban));
    }

    fn set_own_ban(&mut self, channel: u64, ban: Option<OwnBan>) {
        self.change_room_state(channel, |room| {
            room.own_ban = ban;
            room.moved.own_ban = true;
        });
    }

    /// The account's ban as the join query found it.
    pub(super) fn on_own_ban_found(&mut self, channel: u64, ban: Option<OwnBan>) {
        self.change_room_state(channel, |room| {
            if !room.moved.own_ban {
                room.own_ban = ban;
            }
        });
    }

    /// Changes a room, and publishes its state if that changed.
    pub(super) fn change_room_state(&mut self, channel: u64, change: impl FnOnce(&mut Room)) {
        let Some(room) = self.chat.rooms.get_mut(&channel) else {
            return;
        };
        let before = (room.shared_with.clone(), room.own_ban, room.standing);
        change(room);
        if before != (room.shared_with.clone(), room.own_ban, room.standing) {
            self.publish_room_state(channel);
        }
    }
}

#[cfg(test)]
mod tests {
    use siphon_shared::riffle::SharedSource;

    use super::*;

    fn json(text: &str) -> sonic_rs::Value {
        sonic_rs::from_str(text).expect("json")
    }

    fn raid(kind: &str) -> sonic_rs::Value {
        json(&format!(
            r#"{{"type":"{kind}","raid":{{"id":"8648afea-1d2e-45c9-925a-69d3e5e53baf","source_id":"7","target_id":"137","target_login":"target","target_display_name":"Target","target_viewer_count":"11","force_raid_now_seconds":90,"viewer_count":22,"raid_created_at":1798405967}}}}"#
        ))
    }

    #[test]
    fn a_raid_counts_down_goes_and_can_be_called_off() {
        let created = 1_798_405_967_000;
        let view = RaidView {
            id: "8648afea-1d2e-45c9-925a-69d3e5e53baf".to_owned(),
            target: 137,
            target_login: "target".to_owned(),
            target_display_name: "Target".to_owned(),
            viewers: 22,
            goes_at_ms: created + 90_000,
            gone: false,
        };
        assert_eq!(
            raid_change(&raid("raid_update_v2"), created),
            Some(Change::Set(view.clone()))
        );
        assert_eq!(
            raid_change(&raid("raid_go_v2"), created + 20_000),
            Some(Change::Set(RaidView {
                goes_at_ms: created + 20_000,
                gone: true,
                ..view
            }))
        );
        assert_eq!(
            raid_change(&raid("raid_cancel_v2"), created),
            Some(Change::Over)
        );
        assert_eq!(raid_change(&raid("raid_something"), created), None);
    }

    #[test]
    fn a_hype_train_starts_moves_and_ends() {
        let start = json(
            r#"{"type":"hype-train-start","data":{"id":"t","expiresAt":"2026-12-27T21:20:30.394636983Z","endReason":"IN_PROGRESS","isGoldenKappaTrain":true,"progress":{"goal":1373,"progression":0,"total":0,"level":{"value":2,"goal":1373}}}}"#,
        );
        let Some(Change::Set(train)) = train_change(&start, None) else {
            panic!("a start sets the train");
        };
        assert_eq!((train.level, train.progress, train.goal), (2, 0, 1373));
        assert!(train.golden_kappa);

        let progression = json(
            r#"{"type":"hype-train-progression","data":{"id":"t","quantity":500,"progress":{"level":{"value":2,"goal":1373},"value":500,"goal":1373,"total":500,"remaining_seconds":200},"expires_at":"2026-12-27T21:20:30Z","is_boost_train":false}}"#,
        );
        let Some(Change::Set(moved)) = train_change(&progression, Some(&train)) else {
            panic!("a progression moves the train");
        };
        assert_eq!(moved.progress, 500);
        assert!(moved.golden_kappa, "it stays a Golden Kappa train");

        let end = json(r#"{"type":"hype-train-end","data":{}}"#);
        assert_eq!(train_change(&end, Some(&moved)), Some(Change::Over));
        let near = json(r#"{"type":"hype-train-approaching","data":{"goal":5}}"#);
        assert_eq!(train_change(&near, None), None);
    }

    #[test]
    fn a_shared_chat_names_the_other_active_channels() {
        let session = |status: &str| {
            json(&format!(
                r#"{{"status":"{status}","participants":[{{"status":"ACTIVE","channel":{{"id":"7","owner":{{"displayName":"Here"}}}}}},{{"status":"ACTIVE","channel":{{"id":"8","owner":{{"displayName":"There","profileImageURL":"https://p/8.png"}}}}}},{{"status":"INVITED","channel":{{"id":"9","owner":{{"displayName":"Later"}}}}}}]}}"#
            ))
        };
        let there = Sharer {
            id: 8,
            name: "There".to_owned(),
            picture: Some(ImageKey::from("https://p/8.png")),
        };
        assert_eq!(shared_with(&session("ACTIVE"), 7), [there]);
        assert_eq!(shared_with(&session("ENDED"), 7), []);
        assert_eq!(shared_with(&json("null"), 7), []);
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn a_message_from_another_channel_has_that_channels_picture() {
        compio::runtime::Runtime::new().unwrap().block_on(async {
            let mut app = crate::app::tests::app();
            app.config.channels.push(siphon_shared::riffle::Channel {
                login: "nas".to_owned(),
                id: 7,
                ..Default::default()
            });
            app.chat
                .rooms
                .insert(7, Room::new(super::super::ChatRoomStatus::Joined));
            for (id, source) in [("here", 7), ("there", 8)] {
                app.handle_chat_text(&format!(
                    "@id={id};room-id=7;source-room-id={source};user-id=42 :a!a@a.tmi.twitch.tv PRIVMSG #nas :hi"
                ))
                .await;
            }
            let sources = |app: &App| -> Vec<Option<SharedSource>> {
                app.chat_snapshot_rooms()
                    .remove(0)
                    .recent
                    .iter()
                    .map(|row| row.message().expect("a message").source.clone())
                    .collect()
            };
            let from = |picture| {
                Some(SharedSource {
                    display_name: "There".to_owned(),
                    picture,
                })
            };
            assert_eq!(sources(&app), [None, None], "nobody knows channel 8 yet");

            let picture = ImageKey::from("https://p/8.png");
            app.learn_sharers(vec![Sharer {
                id: 8,
                name: "There".to_owned(),
                picture: Some(picture.clone()),
            }]);
            assert_eq!(sources(&app), [None, from(None)]);

            let image = super::super::emote::CachedImage { id: 5, size: None };
            app.on_emote_image_cached(&picture, Some(image));
            assert_eq!(sources(&app), [None, from(Some(5))]);

            let push = |kind: &str, status: &str| {
                json(&format!(
                    r#"{{"type":"{kind}","data":{{"session":{{"session_id":"s","host_channel_id":"7","status":"{status}","participants":[{{"participant_id":"a","channel_id":"7","status":"ACTIVE"}},{{"participant_id":"b","channel_id":"8","status":"ACTIVE"}},{{"participant_id":"c","channel_id":"9","status":"INVITED"}}]}}}}}}"#
                ))
            };
            let names = |app: &App| app.chat_snapshot_rooms().remove(0).view.shared_with;
            app.on_shared_chat(7, &push("session-updated", "ACTIVE"));
            assert_eq!(names(&app), ["There"], "nobody had to be asked");
            app.on_shared_chat(7, &push("session-ended", "ENDED"));
            assert_eq!(names(&app), [""; 0]);
            assert_eq!(sources(&app), [None, from(Some(5))], "it still came from there");
        });
    }

    #[test]
    fn own_bans_and_timeouts_are_read_for_this_account_only() {
        let action = |action: &str, expires: &str| {
            json(&format!(
                r#"{{"type":"user_moderation_action","data":{{"action":"{action}","target_id":"42","channel_id":"7","reason":"","expires_at":"{expires}"}}}}"#
            ))
        };
        let timeout = action("timeout", "2026-12-27T21:20:30Z");
        assert_eq!(
            own_ban_change(&timeout, 42),
            Some((
                7,
                Some(OwnBan::Timeout {
                    until_ms: 1_798_406_430_000
                })
            ))
        );
        assert_eq!(own_ban_change(&timeout, 43), None);
        assert_eq!(
            own_ban_change(&action("ban", ""), 42),
            Some((7, Some(OwnBan::Banned)))
        );
        assert_eq!(own_ban_change(&action("unban", ""), 42), Some((7, None)));

        assert_eq!(
            ban_from_gql(&json(r#"{"isPermanent":true,"expiresAt":null}"#)),
            Some(OwnBan::Banned)
        );
        assert_eq!(ban_from_gql(&json("null")), None);
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn a_clearchat_naming_the_account_is_its_own_timeout() {
        compio::runtime::Runtime::new().unwrap().block_on(async {
            let mut app = crate::app::tests::app();
            app.chat
                .rooms
                .insert(7, Room::new(super::super::ChatRoomStatus::Joined));
            app.chat.account_id = NonZeroU64::new(42);
            for (line, ban) in [
                (
                    "@ban-duration=60;room-id=7;target-user-id=43;tmi-sent-ts=1000 :tmi.twitch.tv CLEARCHAT #nas :other",
                    None,
                ),
                (
                    "@ban-duration=60;room-id=7;source-room-id=8;target-user-id=42;tmi-sent-ts=1000 :tmi.twitch.tv CLEARCHAT #nas :me",
                    None,
                ),
                (
                    "@ban-duration=60;room-id=7;target-user-id=42;tmi-sent-ts=1000 :tmi.twitch.tv CLEARCHAT #nas :me",
                    Some(OwnBan::Timeout { until_ms: 61_000 }),
                ),
                (
                    "@room-id=7;target-user-id=42;tmi-sent-ts=2000 :tmi.twitch.tv CLEARCHAT #nas :me",
                    Some(OwnBan::Banned),
                ),
            ] {
                app.handle_chat_text(line).await;
                assert_eq!(app.chat.rooms[&7].own_ban, ban, "{line}");
            }
            // Asked before the ban, answered after it.
            app.on_own_ban_found(7, None);
            assert_eq!(app.chat.rooms[&7].own_ban, Some(OwnBan::Banned));
            app.on_own_moderation(&json(
                r#"{"type":"user_moderation_action","data":{"action":"unban","target_id":"42","channel_id":"7"}}"#,
            ));
            assert_eq!(app.chat.rooms[&7].own_ban, None);
        });
    }
}
