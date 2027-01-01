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
use super::value::epoch_ms;
use super::value::iso_ms;
use super::value::user_id;
use crate::app::App;
use crate::app::JobDone;
use crate::query::Auth;
use crate::query::Operation;

const PIN: Operation = Operation::new(
    "PinChatMessage",
    "214191369c21f1ad67ac074795d53832329c70e4088c979040c9f86334a7d736",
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

impl App {
    pub(super) fn publish_pinned(&self, channel: u64) {
        let pinned = self
            .chat
            .rooms
            .get(&channel)
            .and_then(|room| self.viewer().pin_view(channel, room));
        self.bus.publish(Update::ChatPin { channel, pinned });
        self.record_pin(channel);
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
                if room.pinned.take().is_some() {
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
            && (room.pinned.is_some() || pin.is_some())
        {
            room.pinned = pin;
            self.publish_pinned(channel);
        }
    }

    /// Runs one pin mutation job. The result lands as `JobDone` so the
    /// loop stays the only place state changes.
    pub(super) fn spawn_pin_mutation(
        &self,
        channel: u64,
        auth: Auth,
        operation: &Operation,
        field: &'static str,
        input: &sonic_rs::Value,
    ) {
        let body = operation.body(&json!({ "input": input }));
        let client = Rc::clone(&self.client);
        self.spawn_job(async move {
            let result = change(&client, &auth, field, &body).await;
            JobDone::ChatPinActionDone(channel, result)
        });
    }

    fn current_pin_id(&self, channel: u64) -> Result<String, RpcError> {
        self.chat
            .rooms
            .get(&channel)
            .and_then(|room| room.pinned.as_ref())
            .map(|pin| pin.id.clone())
            .ok_or_else(|| RpcError::BadRequest("nothing is pinned in that room".to_owned()))
    }

    /// Pins one message in a room (server-enforced role checks).
    pub(crate) fn handle_chat_pin(
        &mut self,
        channel: u64,
        message_id: &MessageId,
        duration_secs: Option<u32>,
    ) -> Result<Response, RpcError> {
        let auth = self.chat_mutation_auth()?;
        if !self.chat.rooms.contains_key(&channel) {
            return Err(RpcError::BadRequest("not in that chat room".to_owned()));
        }
        let input = timed_pin(
            json!({
                "channelID": channel.to_string(),
                "messageID": message_id.to_string(),
                "type": "MOD",
            }),
            duration_secs,
        )?;
        self.spawn_pin_mutation(channel, auth, &PIN, "pinChatMessage", &input);
        Ok(Response::Ack)
    }

    /// Re-times the room's current pin.
    pub(crate) fn handle_chat_pin_set_duration(
        &mut self,
        channel: u64,
        duration_secs: Option<u32>,
    ) -> Result<Response, RpcError> {
        let auth = self.chat_mutation_auth()?;
        let pin_id = self.current_pin_id(channel)?;
        let input = timed_pin(json!({ "id": pin_id }), duration_secs)?;
        self.spawn_pin_mutation(
            channel,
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
        let pin_id = self.current_pin_id(channel)?;
        let input = json!({ "id": pin_id, "reason": "UNPIN" });
        self.spawn_pin_mutation(channel, auth, &UNPIN, "unpinChatMessage", &input);
        Ok(Response::Ack)
    }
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

    use super::*;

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
