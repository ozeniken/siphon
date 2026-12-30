//! The rooms that are open: opening and leaving them, and telling the windows what
//! changed in one.

use std::collections::HashSet;
use std::num::NonZeroU64;

use siphon_shared::few::Few as _;
use siphon_shared::riffle::ChatKind;
use siphon_shared::riffle::ChatRoomSnapshot;
use siphon_shared::riffle::ChatRoomStatus;
use siphon_shared::riffle::ChatRoomView;
use siphon_shared::riffle::ChatRow;
use siphon_shared::riffle::ChatUserView;
use siphon_shared::riffle::MessageId;
use siphon_shared::riffle::Response;
use siphon_shared::riffle::RpcError;
use siphon_shared::riffle::Update;

use super::history::Arrival;
use super::history::Event;
use super::image::ImageKey;
use super::message::ChatMsg;
use super::room::Room;
use crate::app::App;
use crate::constants::CHAT_ROOM_LIMIT;
use crate::constants::CHAT_SNAPSHOT_RECENT;
use crate::hermes::Topic;

impl App {
    /// One channel's login, from the config or the tracked detail.
    pub(crate) fn room_login(&self, channel: u64) -> Option<&str> {
        self.config
            .channels
            .iter()
            .find(|candidate| candidate.id == channel)
            .map(|candidate| candidate.login.as_str())
            .or_else(|| {
                self.channels_state
                    .by_id
                    .get(&channel)
                    .map(|detail| detail.login.as_str())
            })
    }

    /// The snapshot's chat rooms: every desired room, recent ring last 100.
    pub(crate) fn chat_snapshot_rooms(&self) -> Vec<ChatRoomSnapshot> {
        let mut rooms: Vec<ChatRoomSnapshot> = Vec::with_capacity(self.chat.rooms.len());
        for (&channel, room) in &self.chat.rooms {
            let recent: Vec<ChatRow> = room
                .ring
                .iter()
                .skip(room.ring.len().saturating_sub(CHAT_SNAPSHOT_RECENT))
                .filter_map(|row| self.viewer().row_view(channel, room, row))
                .collect();
            let view = ChatRoomView {
                channel,
                status: room.status.clone(),
                room_state: room.modes,
                own_mod: room.own_mod,
                own_vip: room.own_vip,
                own_standing: room.standing,
                own_ban: room.own_ban,
                shared_with: self.viewer().sharer_names(room),
                followed: room.followed_list(),
                points_icon: room.emotes.twitch.points_icon.as_ref().map(ImageKey::id),
                pinned: self.viewer().pin_view(channel, room),
                prediction: self.shown_prediction(room),
                poll: room.shown_poll(),
                raid: room.raid.clone(),
                train: room.train.clone(),
            };
            rooms.push(ChatRoomSnapshot { view, recent });
        }
        rooms.sort_by_key(|room| room.view.channel);
        rooms
    }

    /// Downloads every picture a message of this room draws.
    pub(super) fn want_message_pictures(&mut self, channel: u64, msg: &ChatMsg) {
        let Some(room) = self.chat.rooms.get(&channel) else {
            return;
        };
        for picture in &self.viewer().draws(room, msg) {
            self.draw_picture(picture);
        }
    }

    /// The rooms we are in or trying to join.
    pub(crate) fn joined_rooms(&self) -> Vec<u64> {
        let rooms = self.chat.rooms.iter();
        rooms
            .filter(|(_, room)| !matches!(room.status, ChatRoomStatus::Failed(_)))
            .map(|(&channel, _)| channel)
            .collect()
    }

    pub(super) fn room_ids(&self) -> Vec<u64> {
        self.chat.rooms.keys().copied().collect()
    }

    /// Publishes one message of the room, and the pin card when it shows it.
    pub(super) fn publish_chat_message(&self, channel: u64, id: &MessageId) {
        let Some(room) = self.chat.rooms.get(&channel) else {
            return;
        };
        let Some(msg) = room.messages.get(id) else {
            return;
        };
        self.bus.publish(Update::ChatRow(Box::new(ChatRow::Message(
            self.viewer().view_of(channel, room, msg),
        ))));
        if room
            .pinned
            .as_ref()
            .is_some_and(|pin| pin.message.id == *id)
        {
            self.publish_pinned(channel);
        }
    }

    pub(super) fn publish_room_state(&self, channel: u64) {
        let Some(room) = self.chat.rooms.get(&channel) else {
            return;
        };
        self.bus.publish(Update::ChatRoomState {
            channel,
            status: room.status.clone(),
            room_state: room.modes,
            own_mod: room.own_mod,
            own_vip: room.own_vip,
            own_standing: room.standing,
            own_ban: room.own_ban,
            shared_with: self.viewer().sharer_names(room),
            followed: room.followed_list(),
            points_icon: room.emotes.twitch.points_icon.as_ref().map(ImageKey::id),
        });
        self.record_room(channel);
    }

    /// Sets the rooms that one connection has open.
    pub(crate) fn handle_chat_set_rooms(&mut self, conn: usize, channels: &[u64]) {
        self.leave_rooms(conn, channels);
        let mut opened = false;
        for &channel in channels {
            if !self.chat.rooms.contains_key(&channel) {
                opened |= self.open_room(channel);
            }
            if let Some(room) = self.chat.rooms.get_mut(&channel) {
                room.windows.add(conn);
            }
        }
        if opened {
            self.read_blocks();
        }
    }

    /// Closes what one connection had open (its slot is going away).
    pub(crate) fn chat_conn_closed(&mut self, conn: usize) {
        self.leave_rooms(conn, &[]);
    }

    /// Takes a connection out of every room but the ones to `keep`. A room that
    /// nobody has open any more is dropped, and the next maintain pass parts it.
    fn leave_rooms(&mut self, conn: usize, keep: &[u64]) {
        let mut empty = Vec::new();
        for (&channel, room) in &mut self.chat.rooms {
            let left = !keep.contains(&channel) && room.windows.drop_item(&conn);
            if left && room.windows.is_empty() {
                empty.push(channel);
            }
        }
        for channel in empty {
            self.chat.rooms.remove(&channel);
            self.record(|| Event::Closed(channel));
            self.chat.set_loads.forget_room(channel);
            for topic in Topic::for_room(channel, self.chat.account_id) {
                self.unregister_topic(topic);
            }
        }
    }

    /// Creates a room and starts what it needs. False when that is not possible.
    fn open_room(&mut self, channel: u64) -> bool {
        if self.room_login(channel).is_none() {
            tracing::info!(target: "chat", "room {channel} has no known login, not joining");
            return false;
        }
        if self.joined_rooms().len() >= CHAT_ROOM_LIMIT {
            tracing::info!(target: "chat", "room {channel} is past the {CHAT_ROOM_LIMIT}-room limit");
            let status = ChatRoomStatus::Failed("chat room limit".to_owned());
            self.chat.rooms.insert(channel, Room::new(status));
            self.record(|| Event::Opened(channel));
            self.publish_room_state(channel);
            return false;
        }
        self.chat
            .rooms
            .insert(channel, Room::new(ChatRoomStatus::Joining));
        self.record(|| Event::Opened(channel));
        self.publish_room_state(channel);
        self.load_global_art();
        if self.config.chat_third_party_emotes {
            self.start_room_emote_loads(channel);
        }
        for topic in Topic::for_room(channel, self.chat.account_id) {
            self.register_topic(topic);
        }
        self.start_join_query(channel);
        self.spawn_points_context(channel);
        true
    }

    /// Asks again for every room's pin, poll, prediction and history: events
    /// about them were lost.
    pub(crate) fn chat_requery_rooms(&mut self) {
        for channel in self.room_ids() {
            self.start_join_query(channel);
        }
        self.read_blocks();
    }

    /// Sends the messages of a room that `changed` picks again.
    pub(super) fn republish_messages(&mut self, channel: u64, changed: impl Fn(&ChatMsg) -> bool) {
        let Some(room) = self.chat.rooms.get(&channel) else {
            return;
        };
        // The pin's message has often left the room, or was never in it.
        let pin = room.pinned.as_ref().map(|pin| &pin.message);
        let pin = pin.filter(|msg| changed(msg) && !room.messages.contains_key(&msg.id));
        let mut images: HashSet<ImageKey> = HashSet::new();
        let mut ids: Vec<MessageId> = Vec::new();
        for msg in room.ring_messages() {
            if changed(msg) {
                ids.push(msg.id.clone());
                images.extend(self.viewer().draws(room, msg));
            }
        }
        if let Some(msg) = pin {
            images.extend(self.viewer().draws(room, msg));
        }
        let pin = pin.is_some();
        for image in &images {
            self.draw_picture(image);
        }
        for id in ids {
            self.publish_chat_message(channel, &id);
        }
        if pin {
            self.publish_pinned(channel);
        }
    }

    /// Republishes one chatter's messages across every room (after their
    /// personal emote set loaded, changed or was revoked).
    pub(super) fn republish_owner_messages(&mut self, owner: u64) {
        if !self.config.chat_third_party_emotes {
            return;
        }
        for channel in self.room_ids() {
            self.republish_messages(channel, |msg| {
                msg.sender.id.is_some_and(|id| id.get() == owner)
            });
        }
    }

    /// Gives a chatter the effects FFZ grants their login. Returns their id if
    /// that gave them any.
    pub(super) fn note_ffz_supporter(&mut self, chatter: &ChatUserView) -> Option<u64> {
        let owner = chatter.id.map(NonZeroU64::get)?;
        if self.chat.personal.has_ffz_personal(owner) {
            return None;
        }
        let map = self.chat.globals.ffz_supporters.get(&chatter.login)?;
        let map = map.clone();
        if self.config.chat_third_party_emotes {
            for def in map.values() {
                self.draw_picture(&def.image);
            }
        }
        self.chat.personal.set_ffz_personal(owner, map);
        self.record_personal(owner);
        Some(owner)
    }

    /// Adds a row nobody wrote.
    pub(super) fn add_line(&mut self, channel: u64, sent_at_ms: i64, kind: ChatKind, text: String) {
        let nobody = ChatUserView {
            seven_tv: None,
            id: None,
            login: String::new(),
            display_name: String::new(),
            color: None,
            badges: Vec::new(),
            blocked: false,
        };
        let id = MessageId::Local(rand::random());
        let msg = ChatMsg::plain(id.clone(), nobody, sent_at_ms, kind, text);
        self.want_message_pictures(channel, &msg);
        self.insert_chat_msg(channel, msg);
        self.publish_chat_message(channel, &id);
    }

    /// Inserts one message into a room ring (evicting past the cap).
    pub(super) fn insert_chat_msg(&mut self, channel: u64, msg: ChatMsg) {
        self.note_ffz_supporter(&msg.sender);
        if let Some(sender) = msg.sender.id {
            self.want_cosmetic(sender);
        }
        let id = msg.id.clone();
        if let Some(room) = self.chat.rooms.get_mut(&channel) {
            room.insert(msg);
        }
        self.record_message(channel, &id, Arrival::Live);
    }

    /// Counts new replies in a thread as mentions, or stops.
    pub(crate) fn handle_chat_follow_thread(
        &mut self,
        channel: u64,
        thread: MessageId,
        follow: bool,
    ) -> Result<Response, RpcError> {
        let room = self
            .chat
            .rooms
            .get_mut(&channel)
            .ok_or(RpcError::NotFound)?;
        if follow {
            room.followed.add(thread);
        } else {
            room.followed.drop_item(&thread);
        }
        self.publish_room_state(channel);
        Ok(Response::Ack)
    }

    /// History landed: it goes behind what has arrived live.
    pub(crate) fn on_chat_history(&mut self, channel: u64, history: Result<Vec<ChatMsg>, String>) {
        let history = match history {
            Ok(history) => history,
            Err(error) => {
                tracing::info!(target: "chat", "no chat history for {channel}: {error}");
                return;
            }
        };
        for msg in &history {
            self.note_ffz_supporter(&msg.sender);
            if let Some(sender) = msg.sender.id {
                self.want_cosmetic(sender);
            }
        }
        let Some(room) = self.chat.rooms.get_mut(&channel) else {
            return;
        };
        tracing::info!(target: "chat", "{} history messages for {channel}", history.len());
        let mut added: Vec<MessageId> = Vec::new();
        for msg in history {
            let id = msg.id.clone();
            if room.insert_past(msg) {
                added.push(id);
            }
        }
        for id in &added {
            self.record_message(channel, id, Arrival::Past);
        }
        self.republish_messages(channel, |_| true);
    }
}

#[cfg(test)]
mod tests {

    use super::*;

    #[cfg(not(miri))]
    #[test]
    fn a_room_stays_until_the_last_window_leaves_it() {
        compio::runtime::Runtime::new().unwrap().block_on(async {
            let mut app = crate::app::tests::app();
            app.config.chat_third_party_emotes = false;
            for (id, login) in [(1, "nas"), (2, "sunny")] {
                app.config.channels.push(siphon_shared::riffle::Channel {
                    login: login.to_owned(),
                    id,
                    ..Default::default()
                });
            }
            let rooms = |app: &App| {
                let mut rooms = app.room_ids();
                rooms.sort_unstable();
                rooms
            };
            let topics = |app: &App, channel| {
                let known = &app.hermes_state.sub_ids;
                Topic::for_room(channel, None)
                    .filter(|topic| known.contains_key(topic))
                    .count()
            };
            app.handle_chat_set_rooms(1, &[1, 2, 2]);
            app.handle_chat_set_rooms(2, &[2, 3]);
            assert_eq!(rooms(&app), [1, 2], "nobody knows a login for 3");
            assert_eq!(topics(&app, 1), 7);

            app.handle_chat_set_rooms(1, &[]);
            assert_eq!(rooms(&app), [2], "the other window has it open");
            assert_eq!(topics(&app, 1), 0);
            assert_eq!(topics(&app, 2), 7);

            app.chat_conn_closed(2);
            assert_eq!(rooms(&app), [] as [u64; 0]);
            assert_eq!(topics(&app, 2), 0);
        });
    }
}
