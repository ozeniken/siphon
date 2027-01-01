//! One chat room as the daemon keeps it: its messages, and what is going on in it.

use std::collections::HashMap;
use std::collections::VecDeque;
use std::num::NonZeroU64;

use siphon_shared::riffle::ChatBadge;
use siphon_shared::riffle::ChatColor;
use siphon_shared::riffle::ChatRoomStatus;
use siphon_shared::riffle::HypeTrainView;
use siphon_shared::riffle::MessageId;
use siphon_shared::riffle::ModerationView;
use siphon_shared::riffle::OwnBan;
use siphon_shared::riffle::OwnStanding;
use siphon_shared::riffle::PollView;
use siphon_shared::riffle::PredictionView;
use siphon_shared::riffle::RaidView;
use siphon_shared::riffle::RedemptionView;
use siphon_shared::riffle::ReplyRef;
use siphon_shared::riffle::RoomModes;
use siphon_shared::riffle::RpcError;

use super::emote;
use super::message::ChatMsg;
use super::outbox;
use super::pins::Pin;
use super::pins::PinAsked;
use super::send::same_words;
use crate::constants::CHAT_RING_CAP;

/// The name, color and badges Twitch shows on our own messages in one room.
#[derive(Debug, Clone)]
pub(super) struct OwnLook {
    pub(super) display_name: Option<String>,
    pub(super) color: Option<ChatColor>,
    pub(super) badges: Vec<ChatBadge>,
}

/// One room's daemon-side state. `ChatMsg` keeps the raw text and Twitch
/// ranges verbatim so a late-arriving emote set can re-segment the ring.
pub struct Room {
    /// The connections that have it open.
    pub(super) windows: Vec<usize>,
    pub status: ChatRoomStatus,
    pub ring: VecDeque<RingRow>,
    pub messages: HashMap<MessageId, ChatMsg>,
    pub modes: RoomModes,
    /// Own role in this room, from `USERSTATE` (pin-menu gating).
    pub own_mod: bool,
    pub own_vip: bool,
    pub(super) standing: OwnStanding,
    /// The text last sent here, as Twitch got it.
    pub(super) last_sent: String,
    pub(super) outbox: outbox::Outbox,
    /// How our own messages look here, from `USERSTATE`: Twitch never sends
    /// them back to us.
    pub(super) own_look: Option<OwnLook>,
    pub(super) own_ban: Option<OwnBan>,
    /// The other channels in this room's shared chat.
    pub(super) shared_with: Vec<u64>,
    /// The first messages of the threads followed here.
    pub(super) followed: Vec<MessageId>,
    pub(super) pinned: Option<Pin>,
    pub(super) pin_asked: Option<PinAsked>,
    /// The title and price of the custom rewards redeemed with a message here,
    /// by their id.
    pub(super) redeemed: Vec<(u128, (String, u64))>,
    pub prediction: Option<PredictionView>,
    pub poll: Option<PollView>,
    /// A vote in the poll is on its way.
    /// The vote that Twitch has yet to answer: its ID and the choice.
    pub(super) voting: Option<(u128, String)>,
    pub(super) raid: Option<RaidView>,
    pub(super) train: Option<HypeTrainView>,
    pub(super) moved: Moved,
    pub emotes: emote::RoomEmotes,
}

/// One row of a room's ring. A message can still change, so it is in
/// [`Room::messages`].
pub enum RingRow {
    Message(MessageId),
    Moderation(ModerationView),
    Redemption(Box<RedemptionView>),
}

/// What Hermes has changed since the room was last queried. The query's answer
/// is older than that, so it leaves those alone.
#[derive(Default)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "each part of the room moves on its own"
)]
pub(super) struct Moved {
    pub(super) pin: bool,
    pub(super) prediction: bool,
    pub(super) poll: bool,
    pub(super) train: bool,
    pub(super) shared: bool,
    pub(super) own_ban: bool,
    pub(super) standing: bool,
}

impl Room {
    pub(super) fn new(status: ChatRoomStatus) -> Self {
        Self {
            windows: Vec::new(),
            status,
            ring: VecDeque::new(),
            messages: HashMap::new(),
            modes: RoomModes::default(),
            own_mod: false,
            own_vip: false,
            standing: OwnStanding::default(),
            last_sent: String::new(),
            outbox: outbox::Outbox::default(),
            own_look: None,
            own_ban: None,
            shared_with: Vec::new(),
            followed: Vec::new(),
            pinned: None,
            pin_asked: None,
            redeemed: Vec::new(),
            prediction: None,
            poll: None,
            voting: None,
            raid: None,
            train: None,
            moved: Moved::default(),
            emotes: emote::RoomEmotes::default(),
        }
    }

    /// What a custom reward is called and costs, if one was redeemed here.
    pub(super) fn known_reward(&self, reward: u128) -> Option<&(String, u64)> {
        let mut known = self.redeemed.iter();
        known.find_map(|(id, label)| (*id == reward).then_some(label))
    }

    /// Notes what a custom reward is called and costs. False when that was
    /// known.
    pub(super) fn learn_reward(&mut self, reward: u128, label: (String, u64)) -> bool {
        let known = self.redeemed.iter_mut().find(|(id, _)| *id == reward);
        let Some((_, known)) = known else {
            self.redeemed.push((reward, label));
            return true;
        };
        let changed = *known != label;
        *known = label;
        changed
    }

    pub(super) fn followed_list(&self) -> Vec<MessageId> {
        let mut followed = self.followed.clone();
        followed.sort_unstable();
        followed
    }

    /// Adds a message at the end of the ring, or replaces it in place.
    pub(super) fn insert(&mut self, msg: ChatMsg) {
        if !self.messages.contains_key(&msg.id) {
            self.ring.push_back(RingRow::Message(msg.id.clone()));
        }
        self.messages.insert(msg.id.clone(), msg);
        self.evict();
    }

    /// A message has another name from now on. Its row stays where it is.
    pub(super) fn rename(&mut self, from: &MessageId, to: &MessageId) {
        for row in &mut self.ring {
            if matches!(row, RingRow::Message(id) if id == from) {
                *row = RingRow::Message(to.clone());
            }
        }
    }

    /// Adds a row that is not a message at the end of the ring.
    pub(super) fn push(&mut self, row: RingRow) {
        self.ring.push_back(row);
        self.evict();
    }

    /// The messages in the ring, oldest first.
    pub(super) fn ring_messages(&self) -> impl Iterator<Item = &ChatMsg> {
        self.ring.iter().filter_map(|row| match row {
            RingRow::Message(id) => self.messages.get(id),
            RingRow::Moderation(_) | RingRow::Redemption(_) => None,
        })
    }

    pub(super) fn redemptions(&self) -> impl Iterator<Item = &RedemptionView> {
        self.ring.iter().filter_map(|row| match row {
            RingRow::Redemption(redemption) => Some(&**redemption),
            RingRow::Message(_) | RingRow::Moderation(_) => None,
        })
    }

    pub(super) fn row_at_ms(&self, row: &RingRow) -> i64 {
        match row {
            RingRow::Message(id) => self.messages[id].sent_at_ms,
            RingRow::Moderation(moderation) => moderation.at_ms,
            RingRow::Redemption(redemption) => redemption.at_ms,
        }
    }

    /// What a reply to this message quotes. The target is the direct parent's
    /// room-local id: never a thread root, never one Twitch has not named, and
    /// never a shared-chat `source-id`.
    pub(super) fn reply_to(&self, parent_id: &MessageId) -> Result<ReplyRef, RpcError> {
        let refuse = |why: &str| RpcError::BadRequest(why.to_owned());
        if parent_id.is_local() {
            return Err(refuse("cannot reply to a message sent from here"));
        }
        let parent = self
            .messages
            .get(parent_id)
            .ok_or_else(|| refuse("that message is no longer in the room"))?;
        if parent.deleted {
            return Err(refuse("that message was deleted"));
        }
        let thread = parent.reply.as_ref();
        Ok(ReplyRef {
            parent_id: parent_id.clone(),
            thread_root_id: thread
                .and_then(|reply| reply.thread_root_id.clone())
                .or_else(|| Some(parent.id.clone())),
            sender: parent.sender.id,
            sender_display_name: parent.sender.display_name.clone(),
            body: parent.text.clone(),
            sender_blocked: false,
        })
    }

    /// Adds a message from the history where its time puts it. Returns whether
    /// it is in the room now and was not before.
    pub(super) fn insert_past(&mut self, msg: ChatMsg) -> bool {
        // Our own messages stand in the ring without Twitch's id.
        let echoed = |own: &ChatMsg| {
            own.id.is_local()
                && own.sender.id == msg.sender.id
                && same_words(&own.text, &msg.text)
                && own.sent_at_ms.abs_diff(msg.sent_at_ms) < 30_000
        };
        if self.messages.contains_key(&msg.id) || self.messages.values().any(echoed) {
            return false;
        }
        let at = self
            .ring
            .iter()
            .rposition(|row| self.row_at_ms(row) <= msg.sent_at_ms)
            .map_or(0, |before| before + 1);
        let id = msg.id.clone();
        self.ring.insert(at, RingRow::Message(id.clone()));
        self.messages.insert(id.clone(), msg);
        self.evict();
        self.messages.contains_key(&id)
    }

    /// Marks what a chatter said as deleted, or with `None` what everybody did.
    /// Returns what that changed.
    pub(super) fn take_down(&mut self, target: Option<NonZeroU64>) -> Vec<MessageId> {
        let mut deleted = Vec::new();
        for msg in self.messages.values_mut() {
            if !msg.deleted && target.is_none_or(|user| msg.sender.id == Some(user)) {
                msg.deleted = true;
                deleted.push(msg.id.clone());
            }
        }
        deleted
    }

    fn evict(&mut self) {
        while self.ring.len() > CHAT_RING_CAP {
            if let Some(RingRow::Message(evicted)) = self.ring.pop_front() {
                self.messages.remove(&evicted);
            }
        }
    }
}

#[cfg(test)]
mod tests {

    use super::*;
    use crate::chat::tests::message;

    #[test]
    fn history_takes_its_place_by_time() {
        let id = |name: char| MessageId::Twitch(u128::from(u32::from(name)));
        let mut room = Room::new(ChatRoomStatus::Joined);
        room.insert(message(id('b'), 20, "b"));
        room.insert(message(MessageId::Local(1), 40_000, "mine"));
        for past in [
            message(id('a'), 10, "a"),
            message(id('b'), 20, "b"),
            message(id('c'), 30, "c"),
            // Twitch's copy of what was sent from here.
            message(id('d'), 40_500, "mine"),
            message(id('e'), 90_000, "mine"),
        ] {
            room.insert_past(past);
        }
        let ring: Vec<&MessageId> = room.ring_messages().map(|msg| &msg.id).collect();
        assert_eq!(
            ring,
            [&id('a'), &id('b'), &id('c'), &MessageId::Local(1), &id('e')]
        );
        assert_eq!(room.messages.len(), 5);
    }

    #[test]
    fn a_full_room_drops_its_oldest_message() {
        let mut room = Room::new(ChatRoomStatus::Joined);
        for at in 0..=i64::try_from(CHAT_RING_CAP).expect("small") {
            room.insert(message(
                MessageId::Twitch(at.unsigned_abs().into()),
                at,
                "x",
            ));
        }
        room.insert_past(message(MessageId::Other("older".into()), -1, "x"));
        assert_eq!(room.ring.len(), CHAT_RING_CAP);
        assert_eq!(room.messages.len(), CHAT_RING_CAP);
        assert_eq!(
            room.ring_messages().next().map(|msg| &msg.id),
            Some(&MessageId::Twitch(1))
        );
    }
}
