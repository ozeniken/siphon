//! A room's pinned message, and pinning one.

use std::num::NonZeroU64;
use std::rc::Rc;

use siphon_shared::riffle::ChatKind;
use siphon_shared::riffle::MessageId;
use siphon_shared::riffle::Response;
use siphon_shared::riffle::RpcError;
use siphon_shared::riffle::Update;
use sonic_rs::JsonValueTrait as _;
use sonic_rs::json;

use super::change;
use super::message::ChatMsg;
use super::message::fragment_twitch_ranges;
use super::message::hermes_badges;
use super::message::message_from_gql;
use super::message::pinned_user;
use super::room::Room;
use super::value::epoch_ms;
use super::value::iso_ms;
use super::value::user_id;
use crate::app::App;
use crate::app::JobDone;
use crate::constants::MAX_MESSAGE_CHARS;
use crate::query::Auth;
use crate::query::Operation;

const PIN: Operation = Operation::new(
    "PinChatMessage",
    "214191369c21f1ad67ac074795d53832329c70e4088c979040c9f86334a7d736",
);

const SEND_PINNED: Operation = Operation::new(
    "SendPinnedChatMessage",
    "3fbdef44bc463479eebaad86f182df0a96288449ed92cb68bebe09ffb9a4a719",
);

const UPDATE_PIN: Operation = Operation::new(
    "UpdatePinnedChatMessage",
    "e69a15a7aaa412857a066fc98f52e74ccefd5b82429c7d2bf747559ab78f6af9",
);

const UNPIN: Operation = Operation::new(
    "unpinChatMessage",
    "86409b9c86510bdc9f2c6d8e58fdc4041963c001de53577160ab649e03334511",
);

/// A room's pinned message. It is rendered when it is published, since its
/// pictures may land later.
#[derive(Debug, Clone)]
pub struct Pin {
    pub(super) id: String,
    pub(super) message: ChatMsg,
    /// Who pinned it.
    pub(super) by: Option<NonZeroU64>,
    pub(super) by_display_name: String,
    pub(super) ends_at_ms: Option<i64>,
}

/// What the account asked Twitch to do with the pin. It is shown as done until
/// Twitch says what is pinned.
#[derive(Debug)]
pub struct PinAsked {
    id: u128,
    change: PinChange,
    /// What is pinned then.
    pin: Option<Pin>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PinChange {
    /// A message is pinned. Only Twitch's push says under which id.
    New,
    /// The pin there is gets another time, or goes.
    Same,
}

impl Room {
    /// The pin to show.
    pub(super) fn shown_pin(&self) -> Option<&Pin> {
        let asked = self.pin_asked.as_ref().map(|asked| asked.pin.as_ref());
        asked.unwrap_or(self.pinned.as_ref())
    }
}

impl App {
    /// Sends the pin to the windows, and keeps it as what Twitch said.
    pub(super) fn publish_pinned(&self, channel: u64) {
        self.show_pin(channel);
        self.record_pin(channel);
    }

    fn show_pin(&self, channel: u64) {
        let pinned = self
            .chat
            .rooms
            .get(&channel)
            .and_then(|room| self.viewer().pin_view(channel, room));
        self.bus.publish(Update::ChatPin { channel, pinned });
    }

    /// One Hermes pin-topic payload: upsert the pin, re-time it, or clear
    /// it. The payload carries the whole object on `pin-message`.
    pub(crate) fn on_pinned_chat(&mut self, channel: u64, pubsub: &sonic_rs::Value) {
        use sonic_rs::JsonValueTrait as _;

        let data = &pubsub["data"];
        match pubsub["type"].as_str() {
            Some("pin-message") => {
                let Some(pin) = pin_from_hermes(data) else {
                    return;
                };
                self.want_message_pictures(channel, &pin.message);
                if let Some(room) = self.chat.rooms.get_mut(&channel) {
                    room.pinned = Some(pin);
                    room.pin_asked = None;
                    room.moved.pin = true;
                }
                self.publish_pinned(channel);
            }
            Some("update-message") => {
                let pin_id = data["id"].as_str().unwrap_or_default().to_owned();
                let changed = if let Some(room) = self.chat.rooms.get_mut(&channel)
                    && let Some(pinned) = room.pinned.as_mut()
                    && pinned.id == pin_id
                {
                    let ends = epoch_ms(&data["ends_at"]);
                    if let Some(ends) = ends {
                        pinned.ends_at_ms = Some(ends);
                        room.pin_asked
                            .take_if(|asked| asked.change == PinChange::Same);
                    }
                    ends.is_some()
                } else {
                    false
                };
                if changed {
                    self.publish_pinned(channel);
                }
            }
            Some("unpin-message") => {
                let Some(room) = self.chat.rooms.get_mut(&channel) else {
                    return;
                };
                room.moved.pin = true;
                // A new pin can take the place of this one, and comes after it.
                let same = |asked: &mut PinAsked| asked.change == PinChange::Same;
                let asked = room.pin_asked.take_if(same).is_some();
                if room.pinned.take().is_some() || asked {
                    self.publish_pinned(channel);
                }
            }
            _ => {}
        }
    }

    /// The pin as the join query found it.
    pub(super) fn on_chat_pin_snapshot(&mut self, channel: u64, pin: Option<Pin>) {
        if let Some(pin) = &pin {
            self.want_message_pictures(channel, &pin.message);
        }
        if let Some(room) = self.chat.rooms.get_mut(&channel)
            && !room.moved.pin
            && (room.shown_pin().is_some() || room.pinned.is_some() || pin.is_some())
        {
            room.pinned = pin;
            room.pin_asked = None;
            self.publish_pinned(channel);
        }
    }

    /// Runs one pin mutation job, and shows `pin` as what comes of it. The
    /// result lands as `JobDone` so the loop stays the only place state changes.
    fn spawn_pin_mutation(
        &mut self,
        channel: u64,
        (change_kind, pin): (PinChange, Option<Pin>),
        auth: Auth,
        operation: &Operation,
        field: &'static str,
        input: &sonic_rs::Value,
    ) {
        let body = operation.body(&json!({ "input": input }));
        let client = Rc::clone(&self.client);
        let id = rand::random();
        if let Some(room) = self.chat.rooms.get_mut(&channel) {
            // A snapshot that was asked for earlier does not know of this.
            room.moved.pin = true;
            room.pin_asked = Some(PinAsked {
                id,
                change: change_kind,
                pin,
            });
            self.show_pin(channel);
        }
        self.spawn_job(async move {
            let result = change(&client, &auth, field, &body).await;
            JobDone::ChatPinActionDone(channel, id, result)
        });
    }

    /// Twitch answered a pin mutation. Its push can have come before.
    pub(crate) fn on_pin_action_done(
        &mut self,
        channel: u64,
        id: u128,
        result: Result<(), String>,
    ) {
        if let Some(room) = self.chat.rooms.get_mut(&channel)
            && let Some(asked) = room.pin_asked.take_if(|asked| asked.id == id)
        {
            match (&result, asked.change) {
                (Ok(()), PinChange::New) => room.pin_asked = Some(asked),
                (Ok(()), PinChange::Same) => {
                    room.pinned = asked.pin;
                    self.publish_pinned(channel);
                }
                (Err(_), _) => self.show_pin(channel),
            }
        }
        if let Err(error) = result {
            self.chat_notice(channel, "pin action", error);
        }
    }

    /// The pin there is now, to change it. While one that was just made has no
    /// id yet, there is none to name.
    fn current_pin(&self, channel: u64) -> Result<Pin, RpcError> {
        let room = self.chat.rooms.get(&channel);
        if room.is_some_and(|room| room.pin_asked.is_some()) {
            return Err(RpcError::BadRequest(
                "Twitch is still working on the last pin".to_owned(),
            ));
        }
        room.and_then(|room| room.pinned.clone())
            .ok_or_else(|| RpcError::BadRequest("nothing is pinned in that room".to_owned()))
    }

    /// A pin of `message` by the account, as it looks before Twitch names it.
    fn own_pin(&self, room: &Room, message: ChatMsg, duration: Option<u32>) -> Pin {
        let look = room.own_look.as_ref();
        let name = look.and_then(|look| look.display_name.clone());
        Pin {
            id: String::new(),
            message,
            by: self.chat.account_id,
            by_display_name: name
                .or_else(|| self.chat.account_login.clone())
                .unwrap_or_default(),
            ends_at_ms: duration.map(ends_at),
        }
    }

    /// Pins one message in a room (server-enforced role checks).
    pub(crate) fn handle_chat_pin(
        &mut self,
        channel: u64,
        message_id: &MessageId,
        duration_secs: Option<u32>,
    ) -> Result<Response, RpcError> {
        let auth = self.chat_mutation_auth()?;
        let Some(room) = self.chat.rooms.get(&channel) else {
            return Err(RpcError::BadRequest("not in that chat room".to_owned()));
        };
        let message = room.messages.get(message_id).cloned();
        let shown = message.map_or_else(
            || room.shown_pin().cloned(),
            |message| Some(self.own_pin(room, message, duration_secs)),
        );
        let input = timed_pin(
            json!({
                "channelID": channel.to_string(),
                "messageID": message_id.to_string(),
                "type": "MOD",
            }),
            duration_secs,
        )?;
        let shown = (PinChange::New, shown);
        self.spawn_pin_mutation(channel, shown, auth, &PIN, "pinChatMessage", &input);
        Ok(Response::Ack)
    }

    /// Sends a message of the account that is pinned from the start.
    pub(super) fn send_pinned(&mut self, channel: u64, text: &str) -> Result<Response, RpcError> {
        if text.is_empty() || text.chars().count() > MAX_MESSAGE_CHARS {
            return Err(RpcError::BadRequest(
                "pinned message text is invalid".to_owned(),
            ));
        }
        let input = json!({ "channelID": channel.to_string(), "messageText": text });
        let auth = self.chat_mutation_auth()?;
        let pin = self.chat.rooms.get(&channel).map(|room| {
            let nonce = rand::random();
            let message = ChatMsg {
                twitch: self.own_emotes.ranges(channel, text),
                ..self.own_message(room, nonce, ChatKind::Normal, text.to_owned())
            };
            self.own_pin(room, message, None)
        });
        if let Some(pin) = &pin {
            self.want_message_pictures(channel, &pin.message);
        }
        let shown = (PinChange::New, pin);
        self.spawn_pin_mutation(
            channel,
            shown,
            auth,
            &SEND_PINNED,
            "sendPinnedChatMessage",
            &input,
        );
        Ok(Response::Ack)
    }

    /// Re-times the room's current pin.
    pub(crate) fn handle_chat_pin_set_duration(
        &mut self,
        channel: u64,
        duration_secs: Option<u32>,
    ) -> Result<Response, RpcError> {
        let auth = self.chat_mutation_auth()?;
        let mut pin = self.current_pin(channel)?;
        let input = timed_pin(json!({ "id": pin.id }), duration_secs)?;
        pin.ends_at_ms = duration_secs.map(ends_at);
        self.spawn_pin_mutation(
            channel,
            (PinChange::Same, Some(pin)),
            auth,
            &UPDATE_PIN,
            "updatePinnedChatMessage",
            &input,
        );
        Ok(Response::Ack)
    }

    /// Unpins the room's current pinned message.
    pub(crate) fn handle_chat_unpin(&mut self, channel: u64) -> Result<Response, RpcError> {
        let auth = self.chat_mutation_auth()?;
        let pin = self.current_pin(channel)?;
        let input = json!({ "id": pin.id, "reason": "UNPIN" });
        let shown = (PinChange::Same, None);
        self.spawn_pin_mutation(channel, shown, auth, &UNPIN, "unpinChatMessage", &input);
        Ok(Response::Ack)
    }
}

/// When a pin made now ends.
fn ends_at(secs: u32) -> i64 {
    crate::time::now_ms() + i64::from(secs) * 1000
}

/// Puts how long a pin stays on the input of its mutation. One without a time
/// stays until the stream ends.
fn timed_pin(
    mut input: sonic_rs::Value,
    duration: Option<u32>,
) -> Result<sonic_rs::Value, RpcError> {
    match duration {
        None => {}
        Some(secs @ 30..=1800) => input["durationSeconds"] = json!(secs),
        Some(_) => {
            return Err(RpcError::BadRequest(
                "pin duration must be 30..=1800 seconds".to_owned(),
            ));
        }
    }
    Ok(input)
}

/// Reads one Hermes `pin-message` payload's `data`.
fn pin_from_hermes(data: &sonic_rs::Value) -> Option<Pin> {
    let message = &data["message"];
    let content = &message["content"];
    // The pin's timestamps ride on the message object in this payload.
    let time = |key: &str| epoch_ms(&message[key]).or_else(|| epoch_ms(&data[key]));
    Some(Pin {
        id: data["id"].as_str()?.to_owned(),
        message: ChatMsg {
            twitch: fragment_twitch_ranges(content),
            ..ChatMsg::plain(
                MessageId::from_twitch(message["id"].as_str()?),
                pinned_user(
                    &message["sender"],
                    hermes_badges(&message["sender"]["badges"]),
                ),
                epoch_ms(&message["sent_at"]).unwrap_or(0),
                ChatKind::Normal,
                content["text"].as_str()?.to_owned(),
            )
        },
        by: user_id(&data["pinned_by"]["id"]),
        by_display_name: data["pinned_by"]["display_name"]
            .as_str()
            .unwrap_or_default()
            .to_owned(),
        ends_at_ms: time("ends_at"),
    })
}

/// The current pin, from the join query's `channel`.
pub(super) fn pin_from_gql(channel_value: &sonic_rs::Value) -> Option<Pin> {
    let node = &channel_value["pinnedChatMessages"]["edges"][0]["node"];
    Some(Pin {
        id: node["id"].as_str()?.to_owned(),
        message: message_from_gql(&node["pinnedMessage"])?,
        by: user_id(&node["pinnedBy"]["id"]),
        by_display_name: node["pinnedBy"]["displayName"]
            .as_str()
            .unwrap_or_default()
            .to_owned(),
        ends_at_ms: iso_ms(&node["endsAt"]),
    })
}

#[cfg(test)]
mod tests {
    use siphon_shared::riffle::ChatColor;
    use siphon_shared::riffle::ChatRoomStatus;

    use super::*;
    use crate::app::tests::following;
    use crate::app::tests::run;

    /// A room with a pin that Twitch sent.
    fn room_with_a_pin() -> App {
        let mut app = following("one", false);
        app.login_state.access = Some("token".to_owned());
        app.config.account = Some(siphon_shared::riffle::Account {
            login: "me".to_owned(),
            user_id: 9,
            avatar: None,
        });
        app.chat.account_login = Some("me".to_owned());
        app.chat.account_id = NonZeroU64::new(9);
        let room = Room::new(ChatRoomStatus::Joined);
        app.chat.rooms.insert(1, room);
        pushed(&mut app, "first");
        let id = MessageId::from_twitch("033d267c-203a-4345-8c31-2f14271814a4");
        let pin = app.chat.rooms[&1].pinned.clone().expect("pin");
        let message = ChatMsg {
            id: id.clone(),
            ..pin.message
        };
        let room = app.chat.rooms.get_mut(&1).expect("room");
        room.messages.insert(id, message);
        app
    }

    fn pushed(app: &mut App, id: &str) {
        let push = json!({
            "type": "pin-message",
            "data": {
                "id": id,
                "message": {
                    "id": "5e8a453c-285f-4a84-a152-142e35bb8e28",
                    "sender": { "id": "2", "login": "two", "display_name": "Two" },
                    "content": { "text": id, "fragments": [] },
                },
            },
        });
        app.on_pinned_chat(1, &push);
    }

    /// Answers the last change of the pin.
    fn answer(app: &mut App, result: Result<(), String>) {
        let asked = app.chat.rooms[&1].pin_asked.as_ref().expect("a change");
        app.on_pin_action_done(1, asked.id, result);
    }

    fn shown(app: &App) -> Option<&Pin> {
        app.chat.rooms[&1].shown_pin()
    }

    #[test]
    fn an_unpin_shows_at_once_and_a_refusal_takes_it_back() {
        run(async {
            let mut app = room_with_a_pin();
            app.handle_chat_unpin(1).expect("sent");
            assert!(shown(&app).is_none());
            assert!(app.handle_chat_unpin(1).is_err(), "one at a time");
            answer(&mut app, Err("no".to_owned()));
            assert_eq!(shown(&app).map(|pin| &pin.id[..]), Some("first"));

            app.handle_chat_pin_set_duration(1, Some(900))
                .expect("sent");
            assert!(shown(&app).is_some_and(|pin| pin.ends_at_ms.is_some()));
            answer(&mut app, Ok(()));
            assert!(shown(&app).is_some_and(|pin| pin.ends_at_ms.is_some()));

            app.handle_chat_unpin(1).expect("sent");
            answer(&mut app, Ok(()));
            assert!(shown(&app).is_none());
            assert!(app.chat.rooms[&1].pinned.is_none());
        });
    }

    #[test]
    fn a_new_pin_shows_at_once_until_twitch_names_it() {
        run(async {
            let mut app = room_with_a_pin();
            let id = MessageId::from_twitch("033d267c-203a-4345-8c31-2f14271814a4");
            app.handle_chat_pin(1, &id, None).expect("sent");
            assert!(shown(&app).is_some_and(|pin| pin.message.id == id));
            answer(&mut app, Ok(()));
            assert!(shown(&app).is_some_and(|pin| pin.message.id == id));
            app.on_pinned_chat(1, &json!({ "type": "unpin-message", "data": {} }));
            assert!(shown(&app).is_some_and(|pin| pin.message.id == id));
            pushed(&mut app, "second");
            assert_eq!(shown(&app).map(|pin| &pin.id[..]), Some("second"));
            assert!(app.chat.rooms[&1].pin_asked.is_none());

            app.handle_chat_pin(1, &id, None).expect("sent");
            let asked = app.chat.rooms[&1].pin_asked.as_ref().expect("asked").id;
            pushed(&mut app, "third");
            app.on_pin_action_done(1, asked, Err("late".to_owned()));
            assert_eq!(shown(&app).map(|pin| &pin.id[..]), Some("third"));
        });
    }

    #[test]
    fn a_hermes_pin_payload_builds_the_card() {
        // The shape captured live on pooshy1k (2026-12-15).
        let data: sonic_rs::Value = sonic_rs::from_str(
            r##"{"id":"5e8a453c-285f-4a84-a152-142e35bb8e28",
                "pinned_by":{"id":"112206400","login":"ozeniken","display_name":"ozeniken"},
                "message":{"id":"033d267c-203a-4345-8c31-2f14271814a4",
                  "sender":{"id":"237719657","login":"fossabot","display_name":"Fossabot",
                    "badges":[{"id":"moderator","version":"1"}],"chat_color":"#1976D2"},
                  "content":{"text":"Check Out Pooshy's Spotify - https://open.spotify.com/artist/7J3hNDwvWAxyRFp4AMagf7",
                    "fragments":[{"text":"Check Out Pooshy's Spotify - "},{"text":"https://open.spotify.com/artist/7J3hNDwvWAxyRFp4AMagf7","link":{"host":"open.spotify.com"}}]},
                  "type":"MOD","starts_at":1797320086,"updated_at":1797320086,"ends_at":1797321286,"sent_at":1797320047}}"##,
        )
        .expect("fixture");
        let pinned = pin_from_hermes(&data).expect("pin");
        assert_eq!(pinned.id, "5e8a453c-285f-4a84-a152-142e35bb8e28");
        assert_eq!(
            pinned.message.id,
            MessageId::from_twitch("033d267c-203a-4345-8c31-2f14271814a4")
        );
        assert_eq!(pinned.by, NonZeroU64::new(112_206_400));
        assert_eq!(pinned.message.sender.login, "fossabot");
        assert_eq!(pinned.message.sender.display_name, "Fossabot");
        assert_eq!(
            pinned.message.sender.color,
            Some(ChatColor::Twitch(0x19_76D2))
        );
        // Hermes timestamps are seconds; the protocol carries ms.
        assert_eq!(pinned.ends_at_ms, Some(1_797_321_286_000));
    }
}
