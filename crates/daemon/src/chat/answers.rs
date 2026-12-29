//! What Twitch says to the messages sent from here.
//!
//! It answers each one in turn: a `USERSTATE` for one it took, a `NOTICE` for
//! one it refused, and nothing at all for some it drops. A `NOTICE` does not
//! say which message it is about, so they are matched in the order sent.

use std::collections::VecDeque;
use std::time::Instant;

use siphon_shared::riffle::Delivery;
use siphon_shared::riffle::MessageId;

use crate::app::App;
use crate::chat::irc;
use crate::constants::CHAT_ANSWER_TIMEOUT;
use crate::utils::NanoId;

/// The messages sent to one room that Twitch has not answered, oldest first.
#[derive(Default)]
pub struct Unanswered(VecDeque<(u128, Instant)>);

impl Unanswered {
    pub fn sent(&mut self, nonce: u128, now: Instant) {
        self.0.push_back((nonce, now));
    }

    /// The message a refusal is about.
    fn refused(&mut self) -> Option<u128> {
        self.0.pop_front().map(|(nonce, _)| nonce)
    }

    /// Twitch took a message: the one with this nonce, or else the oldest.
    fn taken(&mut self, nonce: Option<&str>) {
        let at = nonce.map_or(Some(0), |nonce| {
            self.0
                .iter()
                .position(|&(sent, _)| *NanoId::new(sent).to_string() == *nonce)
        });
        if let Some(at) = at {
            self.0.remove(at);
        }
    }

    /// The messages whose answer is overdue.
    fn overdue(&mut self, now: Instant) -> Vec<u128> {
        let due = self
            .0
            .iter()
            .take_while(|(_, at)| now >= *at + CHAT_ANSWER_TIMEOUT)
            .count();
        self.0.drain(..due).map(|(nonce, _)| nonce).collect()
    }

    fn next_due(&self) -> Option<Instant> {
        self.0.front().map(|(_, at)| *at + CHAT_ANSWER_TIMEOUT)
    }

    pub fn clear(&mut self) {
        self.0.clear();
    }
}

/// Whether a `NOTICE` refuses a message. Others tell of a change to the room.
fn refuses(msg_id: &str) -> bool {
    msg_id.starts_with("msg_") || matches!(msg_id, "tos_ban" | "unrecognized_cmd" | "no_permission")
}

impl App {
    /// A `USERSTATE`: Twitch sends one for a message it took, with an `id`, and
    /// one for a join.
    pub(super) fn on_message_taken(&mut self, channel: u64, line: &irc::IrcLine<'_>) {
        if line.tag("id").is_some()
            && let Some(room) = self.chat.rooms.get_mut(&channel)
        {
            room.unanswered.taken(line.tag("client-nonce"));
        }
    }

    pub(super) fn on_message_refused(&mut self, channel: u64, msg_id: &str, reason: &str) {
        if !refuses(msg_id) {
            return;
        }
        let room = self.chat.rooms.get_mut(&channel);
        let Some(nonce) = room.and_then(|room| room.unanswered.refused()) else {
            return;
        };
        // AutoMod holds this one, and it may still appear.
        if msg_id != "msg_rejected" {
            self.set_delivery(channel, nonce, Delivery::Refused(reason.to_owned()));
        }
    }

    /// The connection is gone, and the answers with it.
    pub(super) fn lose_answers(&mut self) {
        for channel in self.room_ids() {
            let Some(room) = self.chat.rooms.get_mut(&channel) else {
                continue;
            };
            for (nonce, _) in std::mem::take(&mut room.unanswered.0) {
                self.set_delivery(channel, nonce, Delivery::Unconfirmed);
            }
        }
    }

    pub(super) fn expire_answers(&mut self, now: Instant) {
        for channel in self.room_ids() {
            let Some(room) = self.chat.rooms.get_mut(&channel) else {
                continue;
            };
            for nonce in room.unanswered.overdue(now) {
                self.set_delivery(channel, nonce, Delivery::Unconfirmed);
            }
        }
    }

    pub(super) fn answer_deadline(&self) -> Option<Instant> {
        let rooms = self.chat.rooms.values();
        rooms.filter_map(|room| room.unanswered.next_due()).min()
    }

    fn set_delivery(&mut self, channel: u64, nonce: u128, delivery: Delivery) {
        let id = MessageId::Local(nonce);
        let room = self.chat.rooms.get_mut(&channel);
        if let Some(msg) = room.and_then(|room| room.messages.get_mut(&id)) {
            msg.delivery = delivery;
            self.publish_chat_message(channel, &id);
        }
    }
}
