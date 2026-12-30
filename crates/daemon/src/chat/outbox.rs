//! The messages sent from here, until it is known what became of them.
//!
//! Every one takes the same way: it is shown at once, and what Twitch says
//! changes its [`Delivery`]. Only how Twitch says it depends on how the
//! message was submitted:
//!
//! - **IRC** answers in turn: a `USERSTATE` for a message it took, a `NOTICE`
//!   for one it refused, and nothing at all for some it drops. A `NOTICE` does
//!   not say which message it is about, so they are matched in the order sent.
//!   Twitch never echoes such a message.
//! - **A mutation** (cheers, and messages sent with a reward) answers for its
//!   own message, and the message comes back over IRC like anybody else's.
//!
//! Whatever `AutoMod` keeps back is then told on
//! `user-moderation-notifications.<account>.<channel>`.

use std::collections::VecDeque;
use std::time::Instant;

use siphon_shared::riffle::ChatKind;
use siphon_shared::riffle::Delivery;
use siphon_shared::riffle::MessageId;
use siphon_shared::riffle::RewardId;
use siphon_shared::riffle::Update;
use sonic_rs::JsonValueTrait as _;

use super::message::ChatMsg;
use super::room::Room;
use super::send::same_words;
use crate::app::App;
use crate::chat::history::Event;
use crate::chat::irc;
use crate::constants::CHAT_ANSWER_TIMEOUT;
use crate::utils::Generation;
use crate::utils::NanoId;

/// How a message was submitted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Via {
    Irc,
    Mutation,
}

#[derive(Debug, PartialEq, Eq)]
enum Stage {
    /// Twitch has not answered.
    Waiting,
    /// Twitch took it, and may still send it back.
    Taken { since: Instant },
    /// `id` is missing until the push names it. `noticed` is whether IRC has
    /// had its say about it too: the two come in either order.
    Held {
        id: Option<MessageId>,
        noticed: bool,
    },
    /// The answer is overdue, but may still come.
    Lost,
}

#[derive(Debug)]
struct Outgoing {
    nonce: u128,
    via: Via,
    sent: Instant,
    stage: Stage,
}

/// The messages sent to one room, oldest first.
#[derive(Default)]
pub struct Outbox(VecDeque<Outgoing>);

/// Why something paid for did not go through.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Unsent {
    /// `AutoMod` holds it.
    Held,
    Refused(String),
    /// Nobody here can tell whether it did.
    Unknown(String),
}

impl Unsent {
    pub fn reason(self) -> String {
        match self {
            Self::Held => "A moderator has to approve this first.".to_owned(),
            Self::Refused(why) | Self::Unknown(why) => why,
        }
    }
}

/// What is left after a message was paid for, as far as Twitch says.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Paid {
    pub points: Option<u64>,
    pub bits: Option<u64>,
}

/// What a moderator made of a held message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Verdict {
    Pending,
    Allowed,
    Denied,
}

impl Outbox {
    pub fn sent(&mut self, nonce: u128, via: Via, now: Instant) {
        self.0.push_back(Outgoing {
            nonce,
            via,
            sent: now,
            stage: Stage::Waiting,
        });
    }

    fn remove(&mut self, at: impl FnMut(&Outgoing) -> bool) -> Option<Outgoing> {
        let at = self.0.iter().position(at)?;
        self.0.remove(at)
    }

    /// The message a refusal over IRC is about.
    fn refused(&mut self) -> Option<u128> {
        self.remove(|out| out.via == Via::Irc && out.stage == Stage::Waiting)
            .map(|out| out.nonce)
    }

    /// IRC says that `AutoMod` holds a message. Returns it, unless that is
    /// already known.
    fn noticed(&mut self) -> Option<u128> {
        for out in self.0.iter_mut().filter(|out| out.via == Via::Irc) {
            match &mut out.stage {
                Stage::Held { noticed: true, .. } | Stage::Taken { .. } | Stage::Lost => {}
                Stage::Held { noticed, .. } => {
                    *noticed = true;
                    return None;
                }
                Stage::Waiting => {
                    out.stage = Stage::Held {
                        id: None,
                        noticed: true,
                    };
                    return Some(out.nonce);
                }
            }
        }
        None
    }

    /// IRC took a message: the one with this nonce, or else the oldest. It is
    /// not coming back, so that is all there is to say about it.
    fn taken(&mut self, nonce: Option<&str>) -> Option<Outgoing> {
        self.remove(|out| {
            out.via == Via::Irc
                && nonce.map_or(out.stage == Stage::Waiting, |nonce| {
                    *NanoId::new(out.nonce).to_string() == *nonce
                })
        })
    }

    /// A mutation took its message.
    fn paid(&mut self, nonce: u128, now: Instant) {
        if let Some(out) = self.0.iter_mut().find(|out| out.nonce == nonce)
            && out.stage == Stage::Waiting
        {
            out.stage = Stage::Taken { since: now };
        }
    }

    /// A mutation says that `AutoMod` holds its message. Returns whether that is
    /// news.
    fn held(&mut self, nonce: u128) -> bool {
        let out = self.0.iter_mut().find(|out| out.nonce == nonce);
        out.is_some_and(|out| {
            let news = out.stage == Stage::Waiting;
            if news {
                out.stage = Stage::Held {
                    id: None,
                    noticed: true,
                };
            }
            news
        })
    }

    /// The push names a held message, but not which one it is here: one that is
    /// known to be held, or else the oldest that Twitch may be speaking of.
    fn name_held(&mut self, id: MessageId, now: Instant) -> Option<u128> {
        let known = |out: &Outgoing| matches!(&out.stage, Stage::Held { id: Some(known), .. } if *known == id);
        if self.0.iter().any(known) {
            return None;
        }
        let nameless = |out: &Outgoing| matches!(out.stage, Stage::Held { id: None, .. });
        let fresh = |out: &Outgoing| match out.stage {
            Stage::Waiting => true,
            Stage::Taken { since } => now < since + CHAT_ANSWER_TIMEOUT,
            Stage::Held { .. } | Stage::Lost => false,
        };
        let at = self.0.iter().position(nameless);
        let at = at.or_else(|| self.0.iter().position(fresh))?;
        let out = self.0.get_mut(at)?;
        let noticed = matches!(out.stage, Stage::Held { noticed: true, .. });
        out.stage = Stage::Held {
            id: Some(id),
            noticed,
        };
        Some(out.nonce)
    }

    /// A moderator decided on the held message `id`.
    fn decided(&mut self, id: &MessageId, allowed: bool, now: Instant) -> Option<(u128, Via)> {
        let mut out = self
            .remove(|out| matches!(&out.stage, Stage::Held { id: Some(held), .. } if held == id))?;
        let decided = (out.nonce, out.via);
        if allowed {
            out.stage = Stage::Taken { since: now };
            self.0.push_back(out);
        }
        Some(decided)
    }

    /// The message sent from here that came back as `echo`. `own` is its row.
    fn echoed<'a>(
        &mut self,
        echo: &ChatMsg,
        nonce: Option<&str>,
        own: impl Fn(u128) -> Option<&'a ChatMsg>,
        now: Instant,
    ) -> Option<u128> {
        let named = |out: &Outgoing| {
            nonce.is_some_and(|nonce| *NanoId::new(out.nonce).to_string() == *nonce)
                || matches!(&out.stage, Stage::Held { id: Some(id), .. } if *id == echo.id)
        };
        // Somebody can write the same on Twitch's site meanwhile, so one that
        // was taken is not waited for long.
        let expected = |out: &Outgoing| match out.stage {
            Stage::Waiting | Stage::Lost => out.via == Via::Mutation,
            Stage::Taken { since } => now < since + CHAT_ANSWER_TIMEOUT,
            Stage::Held { .. } => true,
        };
        self.remove(named)
            .or_else(|| {
                self.remove(|out| {
                    expected(out) && own(out.nonce).is_some_and(|own| same_message(own, echo))
                })
            })
            .map(|out| out.nonce)
    }

    /// Gives up on the answers to messages submitted this way.
    fn lose(&mut self, via: Via, overdue: impl Fn(Instant) -> bool) -> Vec<u128> {
        let mut lost = Vec::new();
        for out in &mut self.0 {
            if out.via == via && out.stage == Stage::Waiting && overdue(out.sent) {
                out.stage = Stage::Lost;
                lost.push(out.nonce);
            }
        }
        lost
    }

    /// When the next answer is overdue. A mutation always answers by itself.
    fn next_due(&self) -> Option<Instant> {
        let mut waiting = self.0.iter();
        waiting
            .find(|out| out.via == Via::Irc && out.stage == Stage::Waiting)
            .map(|out| out.sent + CHAT_ANSWER_TIMEOUT)
    }

    pub fn clear(&mut self) {
        self.0.clear();
    }
}

/// Whether `echo` is Twitch's copy of `own`.
fn same_message(own: &ChatMsg, echo: &ChatMsg) -> bool {
    let kind = match (&own.kind, &echo.kind) {
        (ChatKind::Redeemed { reward: own, .. }, ChatKind::Redeemed { reward: echo, .. }) => {
            own == echo
        }
        // Where Twitch puts the emote is its own business.
        (ChatKind::GiantEmote, ChatKind::GiantEmote) => return true,
        (own, echo) => std::mem::discriminant(own) == std::mem::discriminant(echo),
    };
    kind && own.bits.is_some() == echo.bits.is_some() && same_words(&own.text, &echo.text)
}

/// Whether a `NOTICE` refuses a message. Others tell of a change to the room.
fn refuses(msg_id: &str) -> bool {
    msg_id.starts_with("msg_") || matches!(msg_id, "tos_ban" | "unrecognized_cmd" | "no_permission")
}

/// One `user-moderation-notifications` payload: a message of the account that
/// `AutoMod` holds, or what a moderator made of it.
fn verdict(pubsub: &sonic_rs::Value) -> Option<(MessageId, Verdict)> {
    if pubsub["type"].as_str() != Some("automod_caught_message") {
        return None;
    }
    let data = &pubsub["data"];
    let verdict = match data["status"].as_str()? {
        "PENDING" => Verdict::Pending,
        "ALLOWED" | "APPROVED" => Verdict::Allowed,
        // Nobody looked at it in time, for the last two.
        "DENIED" | "EXPIRED" | "INVALID" => Verdict::Denied,
        _ => return None,
    };
    Some((
        MessageId::from_twitch(data["message_id"].as_str()?),
        verdict,
    ))
}

impl Room {
    /// Starts to wait for what Twitch says to a message. Those that have left
    /// the chat meanwhile are of no interest any more.
    pub(super) fn expect_answer(&mut self, nonce: u128, via: Via, now: Instant) {
        let messages = &self.messages;
        let shown = |out: &Outgoing| messages.contains_key(&MessageId::Local(out.nonce));
        self.outbox.0.retain(shown);
        self.outbox.sent(nonce, via, now);
    }
}

impl App {
    /// A `USERSTATE`: Twitch sends one for a message it took, with an `id`, and
    /// one for a join.
    pub(super) fn on_message_taken(&mut self, channel: u64, line: &irc::IrcLine<'_>) {
        if line.tag("id").is_some()
            && let Some(room) = self.chat.rooms.get_mut(&channel)
            && let Some(out) = room.outbox.taken(line.tag("client-nonce"))
            && out.stage != Stage::Waiting
        {
            self.set_delivery(channel, out.nonce, Delivery::Sent);
        }
    }

    pub(super) fn on_message_refused(&mut self, channel: u64, msg_id: &str) {
        if !refuses(msg_id) {
            return;
        }
        let Some(room) = self.chat.rooms.get_mut(&channel) else {
            return;
        };
        let (nonce, delivery) = if msg_id == "msg_rejected" {
            (room.outbox.noticed(), Delivery::Held)
        } else {
            (room.outbox.refused(), Delivery::Refused)
        };
        if let Some(nonce) = nonce {
            self.set_delivery(channel, nonce, delivery);
        }
    }

    /// Twitch answered to a message that was paid for: with this reward, or a
    /// cheer.
    pub(crate) fn on_message_paid(
        &mut self,
        epoch: Generation,
        channel: u64,
        nonce: u128,
        reward: Option<RewardId>,
        result: Result<Paid, Unsent>,
    ) {
        if epoch != self.watchpoints.epoch() {
            return;
        }
        match &result {
            Ok(left) => self.spent(nonce, left.points),
            Err(_) => self.not_spent(nonce),
        }
        match result {
            Ok(left) => {
                self.set_bits(left.bits);
                self.log_payment(channel, reward);
                if let Some(room) = self.chat.rooms.get_mut(&channel) {
                    room.outbox.paid(nonce, Instant::now());
                }
            }
            Err(Unsent::Held) => {
                let room = self.chat.rooms.get_mut(&channel);
                if room.is_some_and(|room| room.outbox.held(nonce)) {
                    self.set_delivery(channel, nonce, Delivery::Held);
                }
            }
            Err(Unsent::Refused(why)) => {
                self.refuse_paid(channel, nonce, Delivery::Refused, why);
            }
            Err(Unsent::Unknown(why)) => {
                self.refuse_paid(channel, nonce, Delivery::Unconfirmed, why);
            }
        }
        if reward.is_some() {
            // The balances, and whether it can be redeemed again, are Twitch's
            // to say.
            self.read_rewards(channel);
        }
    }

    fn refuse_paid(&mut self, channel: u64, nonce: u128, delivery: Delivery, why: String) {
        let Some(room) = self.chat.rooms.get_mut(&channel) else {
            return;
        };
        // One that is in the chat already went through, whatever this says.
        let Some(out) = room.outbox.0.iter_mut().find(|out| out.nonce == nonce) else {
            return;
        };
        out.stage = Stage::Lost;
        if delivery == Delivery::Refused {
            room.outbox.remove(|out| out.nonce == nonce);
        }
        self.set_delivery(channel, nonce, delivery);
        self.bus.publish(Update::ChatNotice {
            channel,
            message: why,
        });
    }

    /// One Hermes payload about a message of the account that `AutoMod` holds.
    pub(crate) fn on_held_message(&mut self, channel: u64, pubsub: &sonic_rs::Value) {
        let Some((id, verdict)) = verdict(pubsub) else {
            return;
        };
        let now = Instant::now();
        let Some(room) = self.chat.rooms.get_mut(&channel) else {
            return;
        };
        if verdict == Verdict::Pending {
            if let Some(nonce) = room.outbox.name_held(id, now) {
                self.set_delivery(channel, nonce, Delivery::Held);
            }
            return;
        }
        let allowed = verdict == Verdict::Allowed;
        let Some((nonce, via)) = room.outbox.decided(&id, allowed, now) else {
            return;
        };
        let delivery = if allowed {
            Delivery::Sent
        } else {
            Delivery::Refused
        };
        self.set_delivery(channel, nonce, delivery);
        if via == Via::Mutation {
            // Whether it cost anything after all is Twitch's to say.
            self.read_rewards(channel);
        }
    }

    /// Puts Twitch's own copy of a message sent from here in the place of
    /// ours. Returns the message when it is not one.
    pub(super) fn take_echo(
        &mut self,
        channel: u64,
        mut echo: ChatMsg,
        nonce: Option<&str>,
    ) -> Option<ChatMsg> {
        if echo.sender.id.is_none() || echo.sender.id != self.chat.account_id {
            return Some(echo);
        }
        let Some(room) = self.chat.rooms.get_mut(&channel) else {
            return Some(echo);
        };
        let messages = &room.messages;
        let own = |nonce| messages.get(&MessageId::Local(nonce));
        let Some(nonce) = room.outbox.echoed(&echo, nonce, own, Instant::now()) else {
            return Some(echo);
        };
        let Some(own) = room.messages.remove(&MessageId::Local(nonce)) else {
            return Some(echo);
        };
        // It stays where it was, among the rows around it.
        echo.sent_at_ms = own.sent_at_ms;
        let id = echo.id.clone();
        room.rename(&own.id, &id);
        room.messages.insert(id.clone(), echo.clone());
        self.record(|| Event::Became {
            room: channel,
            was: own.id,
            msg: Box::new(echo),
        });
        if let Some(room) = self.chat.rooms.get(&channel)
            && let Some(msg) = room.messages.get(&id)
        {
            self.bus.publish(Update::ChatEchoed {
                nonce,
                message: Box::new(self.viewer().view_of(channel, room, msg)),
            });
        }
        None
    }

    /// The connection is gone, and the answers with it.
    pub(super) fn lose_answers(&mut self) {
        self.give_up(Via::Irc, |_sent| true);
    }

    /// The account is another one, or none, so nobody hears the answers.
    pub(crate) fn lose_payments(&mut self) {
        self.give_up(Via::Mutation, |_sent| true);
    }

    pub(super) fn expire_answers(&mut self, now: Instant) {
        self.give_up(Via::Irc, |sent| now >= sent + CHAT_ANSWER_TIMEOUT);
    }

    fn give_up(&mut self, via: Via, overdue: impl Fn(Instant) -> bool) {
        for channel in self.room_ids() {
            let Some(room) = self.chat.rooms.get_mut(&channel) else {
                continue;
            };
            for nonce in room.outbox.lose(via, &overdue) {
                self.set_delivery(channel, nonce, Delivery::Unconfirmed);
            }
        }
    }

    pub(super) fn answer_deadline(&self) -> Option<Instant> {
        let rooms = self.chat.rooms.values();
        rooms.filter_map(|room| room.outbox.next_due()).min()
    }

    fn set_delivery(&mut self, channel: u64, nonce: u128, delivery: Delivery) {
        let id = MessageId::Local(nonce);
        let room = self.chat.rooms.get_mut(&channel);
        if let Some(msg) = room.and_then(|room| room.messages.get_mut(&id)) {
            msg.delivery = delivery;
            self.record(|| Event::Delivered(channel, id.clone(), delivery));
            self.publish_chat_message(channel, &id);
        }
    }
}
