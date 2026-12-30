//! Sending chat messages, no faster than Twitch allows.

use std::borrow::Cow;
use std::collections::VecDeque;
use std::time::Instant;

use siphon_shared::few::Few as _;
use siphon_shared::riffle::ChatKind;
use siphon_shared::riffle::ChatRoomStatus;
use siphon_shared::riffle::ChatUserView;
use siphon_shared::riffle::MessageId;
use siphon_shared::riffle::Response;
use siphon_shared::riffle::RpcError;
use siphon_shared::riffle::SendAs;
use sonic_rs::json;

use super::message::ChatMsg;
use super::room::Room;
use crate::app::App;
use crate::chat::outbox::Via;
use crate::constants::MAX_MESSAGE_CHARS;
use crate::query::Operation;
use crate::utils::NanoId;

const SEND_PINNED: Operation = Operation::new(
    "SendPinnedChatMessage",
    "3fbdef44bc463479eebaad86f182df0a96288449ed92cb68bebe09ffb9a4a719",
);

/// One queued outbound `PRIVMSG` line.
pub struct PendingSend {
    channel: u64,
    nonce: u128,
    line: String,
}

/// The send gate: Twitch's rate limit (20 messages per 30 s) enforced as
/// plain spacing, with a bounded queue. It never blocks the loop waiting:
/// sends that are not due yet sit in the queue and the maintain pass flushes
/// them when they are.
#[derive(Default)]
pub struct SendGate {
    last: Option<Instant>,
    queue: VecDeque<PendingSend>,
}

impl SendGate {
    fn due(&self, now: Instant) -> bool {
        self.last
            .is_none_or(|at| now >= at + crate::constants::CHAT_SEND_SPACING)
    }

    /// When the queued head send comes due, for the loop deadline.
    pub(super) fn next_due(&self) -> Option<Instant> {
        self.queue.front()?;
        Some(
            self.last
                .map_or_else(Instant::now, |at| at + crate::constants::CHAT_SEND_SPACING),
        )
    }
}

impl App {
    /// Whether the current token was granted `chat:edit` (sending needs it;
    /// a token minted before it existed must be told to log in again).
    pub(crate) fn chat_can_send(&self) -> bool {
        self.login_state
            .scopes
            .iter()
            .any(|scope| scope == "chat:edit")
    }

    /// Sends one chat message, however it is submitted: over IRC behind the
    /// gate, or with the mutation that pays for it. What cannot even be tried
    /// is `BadRequest`; rate-limit queueing is internal. The own message is
    /// published under a synthetic [`MessageId::Local`] with the window's
    /// nonce, which the window shows already. What Twitch says to it changes
    /// its [`Delivery`] (`chat/outbox.rs`).
    pub(crate) fn handle_chat_send(
        &mut self,
        channel: u64,
        nonce: u128,
        text: &str,
        how: &SendAs,
    ) -> Result<Response, RpcError> {
        let refuse = |why: &str| Err(RpcError::BadRequest(why.to_owned()));
        if !self.chat_ready() {
            return refuse("chat needs a sign-in first");
        }
        if !self.chat_can_send() {
            return refuse("chat sending needs a fresh sign-in (the chat:edit scope)");
        }
        let text = text.trim();
        if text.is_empty() && !matches!(how, SendAs::GiantEmote { .. }) {
            return refuse("empty message");
        }
        if text.chars().count() > MAX_MESSAGE_CHARS {
            return refuse("message is over 500 characters");
        }
        if text.contains('\r') || text.contains('\n') {
            return refuse("message contains a line break");
        }
        let Some(room) = self.chat.rooms.get(&channel) else {
            return refuse("not in that chat room");
        };
        if room.status != ChatRoomStatus::Joined {
            return refuse("chat room is not joined yet");
        }
        // `/pin <text>` is the send-and-pin GQL mutation, not an IRC form;
        // the Hermes pin topic then drives the card like any other pin.
        if let SendAs::Chat { .. } = how
            && let Some(rest) = text.strip_prefix("/pin ")
        {
            return self.send_pinned(channel, rest.trim());
        }
        let reply = match how {
            SendAs::Chat {
                reply_to: Some(parent),
            } => Some(room.reply_to(parent)?),
            _ => None,
        };
        let (kind, shown) = how.shown(text);
        let own = ChatMsg {
            reply,
            bits: how.bits(),
            twitch: self.own_emotes.ranges(channel, &shown),
            ..self.own_message(room, nonce, kind, shown)
        };
        match how {
            SendAs::Chat { reply_to } => {
                self.queue_line(channel, nonce, &own, reply_to.as_ref())?;
            }
            SendAs::Cheer { bits } => {
                self.start_cheer(channel, nonce, text, *bits)
                    .map_err(RpcError::BadRequest)?;
            }
            SendAs::Reward { .. } | SendAs::GiantEmote { .. } | SendAs::Effect { .. } => {
                self.start_paid_message(channel, nonce, text, how)
                    .map_err(RpcError::BadRequest)?;
            }
        }
        if self.config.chat_third_party_emotes
            && let Some(account_id) = self.chat.account_id
        {
            self.chat.bttv.request_lookup(channel, account_id);
        }
        if let Some(reply) = &own.reply
            && let Some(room) = self.chat.rooms.get_mut(&channel)
            && room.followed.add(reply.root().clone())
        {
            self.publish_room_state(channel);
        }
        self.want_message_pictures(channel, &own);
        let own_id = own.id.clone();
        self.insert_chat_msg(channel, own);
        if !matches!(how, SendAs::Chat { .. })
            && let Some(room) = self.chat.rooms.get_mut(&channel)
        {
            room.expect_answer(nonce, Via::Mutation, Instant::now());
        }
        self.publish_chat_message(channel, &own_id);
        Ok(Response::Ack)
    }

    fn send_pinned(&mut self, channel: u64, text: &str) -> Result<Response, RpcError> {
        if text.is_empty() || text.chars().count() > MAX_MESSAGE_CHARS {
            return Err(RpcError::BadRequest(
                "pinned message text is invalid".to_owned(),
            ));
        }
        let input = json!({ "channelID": channel.to_string(), "messageText": text });
        let auth = self.chat_mutation_auth()?;
        self.spawn_pin_mutation(channel, auth, &SEND_PINNED, "sendPinnedChatMessage", &input);
        Ok(Response::Ack)
    }

    /// A message of the signed-in account, as it looks in this room.
    pub(super) fn own_message(
        &self,
        room: &Room,
        nonce: u128,
        kind: ChatKind,
        text: String,
    ) -> ChatMsg {
        let account = self.chat.account_login.clone().unwrap_or_default();
        let (display_name, color, badges) = room.own_look.clone().map_or_else(
            || (None, None, Vec::new()),
            |look| (look.display_name, look.color, look.badges),
        );
        // Under everything that is here already, also when Twitch's clock is
        // ahead of this one.
        let newest = room.ring.back().map_or(0, |row| room.row_at_ms(row));
        ChatMsg::plain(
            MessageId::Local(nonce),
            ChatUserView {
                seven_tv: None,
                id: self.chat.account_id,
                display_name: display_name.unwrap_or_else(|| account.clone()),
                login: account,
                color,
                badges,
                blocked: false,
            },
            crate::time::now_ms().max(newest),
            kind,
            text,
        )
    }

    /// Puts an ordinary message behind the gate. It goes out on this pass of
    /// the loop, after the ones before it.
    fn queue_line(
        &mut self,
        channel: u64,
        nonce: u128,
        own: &ChatMsg,
        reply_to: Option<&MessageId>,
    ) -> Result<(), RpcError> {
        let not_here = || RpcError::BadRequest("not in that chat room".to_owned());
        if self.chat.send_gate.queue.len() >= crate::constants::CHAT_SEND_QUEUE_CAP {
            return Err(RpcError::BadRequest(
                "too many messages queued; wait a moment".to_owned(),
            ));
        }
        let login = self.room_login(channel).ok_or_else(not_here)?.to_owned();
        let room = self.chat.rooms.get_mut(&channel).ok_or_else(not_here)?;
        let outgoing = unrepeated(&own.text, &room.last_sent).into_owned();
        let body = if own.kind == ChatKind::Action {
            format!("\u{1}ACTION {outgoing}\u{1}")
        } else {
            outgoing.clone()
        };
        room.last_sent = outgoing;
        self.chat.send_gate.queue.push_back(PendingSend {
            channel,
            nonce,
            line: build_send_line(NanoId::new(nonce), &login, &body, reply_to),
        });
        Ok(())
    }

    /// Flushes gated sends that have come due.
    pub(super) fn chat_flush_sends(&mut self) {
        let now = Instant::now();
        if !self.chat.send_gate.due(now) {
            return;
        }
        let Some(send) = self.chat.send_gate.queue.pop_front() else {
            return;
        };
        self.chat.send_gate.last = Some(now);
        if let Some(room) = self.chat.rooms.get_mut(&send.channel) {
            room.expect_answer(send.nonce, Via::Irc, now);
        }
        // Part of a line that fails may have gone out, so it is not sent again:
        // the disconnect marks the message.
        self.chat.socket.send(&send.line);
    }
}

/// What is put after a message to make it differ from the one before: a space
/// and a character that shows nothing. Chatterino does the same.
pub(super) const REPEAT_MARK: [char; 2] = [' ', '\u{e0000}'];

/// The text to send so that Twitch does not refuse it as a repeat of `last`:
/// doubles its first space, or marks its end when it has none.
fn unrepeated<'a>(text: &'a str, last: &str) -> Cow<'a, str> {
    if text != last || text.chars().count() + REPEAT_MARK.len() > MAX_MESSAGE_CHARS {
        return Cow::Borrowed(text);
    }
    // The first space after a command ends its name.
    let from = if text.starts_with(['/', '.']) {
        text.find(' ').map_or(text.len(), |space| space + 1)
    } else {
        0
    };
    Cow::Owned(text[from..].find(' ').map_or_else(
        || format!("{text}{}{}", REPEAT_MARK[0], REPEAT_MARK[1]),
        |space| {
            let (before, after) = text.split_at(from + space);
            format!("{before} {after}")
        },
    ))
}

/// Whether two texts differ by nothing but what [`unrepeated`] does.
pub(super) fn same_words(left: &str, right: &str) -> bool {
    left.trim_end_matches(REPEAT_MARK)
        .split_whitespace()
        .eq(right.trim_end_matches(REPEAT_MARK).split_whitespace())
}

/// Builds one outbound `PRIVMSG` line. A reply names the direct parent's
/// room-local id in `reply-parent-msg-id` and nothing else — the body goes
/// as typed (no `@Name` prefix; the tag alone makes it a reply, and a
/// prepended mention would double-notify).
fn build_send_line(nonce: NanoId, login: &str, body: &str, reply_to: Option<&MessageId>) -> String {
    reply_to.map_or_else(
        || format!("@client-nonce={nonce} PRIVMSG #{login} :{body}"),
        |parent_id| {
            format!(
                "@client-nonce={nonce};reply-parent-msg-id={parent_id} PRIVMSG #{login} :{body}"
            )
        },
    )
}

#[cfg(test)]
mod tests {
    use siphon_shared::riffle::AutomaticReward;
    use siphon_shared::riffle::Delivery;
    use siphon_shared::riffle::RewardId;
    use siphon_shared::riffle::Update;

    use super::super::irc;
    use super::*;
    use crate::chat::outbox::Paid;
    use crate::chat::outbox::Unsent;
    use crate::chat::tests::PLAIN;
    use crate::chat::tests::chatting;
    use crate::chat::tests::may_send;

    #[test]
    fn the_send_gate_spaces_every_send() {
        let mut gate = SendGate::default();
        let now = Instant::now();
        assert!(gate.due(now));
        assert_eq!(gate.next_due(), None, "nothing is queued");
        gate.last = Some(now);
        gate.queue.push_back(PendingSend {
            channel: 1,
            nonce: 1,
            line: "PRIVMSG #x :hi".to_owned(),
        });
        let due = now + crate::constants::CHAT_SEND_SPACING;
        assert!(!gate.due(now));
        assert_eq!(gate.next_due(), Some(due));
        assert!(gate.due(due));
    }

    /// What became of the messages sent from here, oldest first.
    #[cfg(not(miri))]
    fn deliveries(app: &App) -> Vec<Delivery> {
        app.chat.rooms[&1]
            .ring_messages()
            .filter(|msg| msg.id.is_local() && matches!(msg.kind, ChatKind::Normal))
            .map(|msg| msg.delivery)
            .collect()
    }

    /// A refusal does not name the message, so it is the oldest unanswered one.
    #[cfg(not(miri))]
    #[test]
    fn a_refused_message_is_marked() {
        compio::runtime::Runtime::new().unwrap().block_on(async {
            let (mut app, _server) = chatting().await;
            may_send(&mut app);
            for (nonce, text) in [(1, "one"), (2, "two"), (3, "three"), (4, "four")] {
                app.handle_chat_send(1, nonce, text, &PLAIN)
                    .expect("queued");
                app.chat.send_gate.last = None;
                app.chat_maintain();
            }
            assert_eq!(deliveries(&app), vec![Delivery::Sent; 4], "shown at once");
            let second = NanoId::new(2);
            app.handle_chat_text(&format!(
                "@id=x;client-nonce={second} :tmi.twitch.tv USERSTATE #nas\r\n\
                 @msg-id=slow_on :tmi.twitch.tv NOTICE #nas :Slow mode.\r\n\
                 @msg-id=msg_slowmode :tmi.twitch.tv NOTICE #nas :Slow down."
            ));
            assert_eq!(
                deliveries(&app),
                [
                    Delivery::Refused,
                    Delivery::Sent,
                    Delivery::Sent,
                    Delivery::Sent
                ]
            );
            // Held by AutoMod, which may still let it through.
            app.handle_chat_text("@msg-id=msg_rejected :tmi.twitch.tv NOTICE #nas :Checking.");
            let due = app.answer_deadline().expect("one is left");
            app.expire_answers(due);
            assert_eq!(
                deliveries(&app),
                [
                    Delivery::Refused,
                    Delivery::Sent,
                    Delivery::Held,
                    Delivery::Unconfirmed
                ]
            );
            assert_eq!(app.answer_deadline(), None);
        });
    }

    #[cfg(not(miri))]
    #[test]
    fn a_message_without_an_answer_is_unconfirmed_after_a_disconnect() {
        compio::runtime::Runtime::new().unwrap().block_on(async {
            let (mut app, _server) = chatting().await;
            may_send(&mut app);
            app.handle_chat_text(&format!(
                "@id=m1;user-id=7;tmi-sent-ts={} :a!a@a.tmi.twitch.tv PRIVMSG #nas :hi",
                i64::MAX
            ));
            app.handle_chat_send(1, 1, "hello", &PLAIN).expect("queued");
            let newest = app.chat.rooms[&1]
                .ring_messages()
                .last()
                .expect("a message");
            assert_eq!(newest.sent_at_ms, i64::MAX, "never above what is there");
            app.chat_maintain();
            app.chat_disconnect("test");
            assert_eq!(deliveries(&app), [Delivery::Unconfirmed]);
        });
    }

    /// Shows a message as sent with a mutation, without sending it.
    #[cfg(not(miri))]
    fn paid(app: &mut App, nonce: u128, text: &str, how: &SendAs) {
        let room = &app.chat.rooms[&1];
        let (kind, shown) = how.shown(text);
        let msg = ChatMsg {
            bits: how.bits(),
            ..app.own_message(room, nonce, kind, shown)
        };
        app.insert_chat_msg(1, msg);
        let room = app.chat.rooms.get_mut(&1).expect("the room");
        room.expect_answer(nonce, Via::Mutation, Instant::now());
    }

    #[cfg(not(miri))]
    fn held(app: &mut App, id: &str, status: &str) {
        let push = format!(
            r#"{{"type": "automod_caught_message", "data": {{"message_id": "{id}", "status": "{status}"}}}}"#
        );
        app.on_held_message(1, &sonic_rs::from_str(&push).expect("json"));
    }

    #[cfg(not(miri))]
    fn delivery(app: &App, nonce: u128) -> Option<Delivery> {
        let messages = &app.chat.rooms[&1].messages;
        messages
            .get(&MessageId::Local(nonce))
            .map(|msg| msg.delivery)
    }

    /// The push and the `NOTICE` come in either order, and mean one message.
    #[cfg(not(miri))]
    #[test]
    fn a_held_message_waits_for_a_moderator() {
        compio::runtime::Runtime::new().unwrap().block_on(async {
            let (mut app, _server) = chatting().await;
            may_send(&mut app);
            for nonce in 1..=3 {
                app.handle_chat_send(1, nonce, &format!("no {nonce}"), &PLAIN)
                    .expect("queued");
                app.chat.send_gate.last = None;
                app.chat_flush_sends();
            }
            let notice = "@msg-id=msg_rejected :tmi.twitch.tv NOTICE #nas :Being checked.";
            app.handle_chat_text(notice);
            held(&mut app, "a", "PENDING");
            held(&mut app, "b", "PENDING");
            app.handle_chat_text(notice);
            assert_eq!(
                deliveries(&app),
                [Delivery::Held, Delivery::Held, Delivery::Sent]
            );
            held(&mut app, "b", "DENIED");
            held(&mut app, "a", "ALLOWED");
            held(&mut app, "unknown", "DENIED");
            assert_eq!(
                deliveries(&app),
                [Delivery::Sent, Delivery::Refused, Delivery::Sent]
            );
            // Nothing is told twice: the rows say it all.
            let notices = app.bus.take_pending().into_iter();
            assert!(
                notices
                    .map(|broadcast| broadcast.update)
                    .all(|update| !matches!(update, Update::ChatNotice { .. }))
            );
        });
    }

    /// A message sent with a reward or as a cheer takes the way of any other,
    /// and comes back from Twitch besides.
    #[cfg(not(miri))]
    #[test]
    fn a_paid_message_becomes_twitchs_copy_of_it() {
        compio::runtime::Runtime::new().unwrap().block_on(async {
            let (mut app, _server) = chatting().await;
            may_send(&mut app);
            let epoch = app.watchpoints.epoch();
            let highlight = RewardId::Automatic(AutomaticReward::HighlightMessage);
            let how = SendAs::Reward {
                reward: highlight,
                cost: 100,
            };
            paid(&mut app, 1, "look", &how);
            paid(&mut app, 2, "look", &how);
            paid(&mut app, 3, "cheer5 gg", &SendAs::Cheer { bits: 5 });

            app.on_message_paid(epoch, 1, 1, Some(highlight), Err(Unsent::Held));
            held(&mut app, "a", "PENDING");
            assert_eq!(delivery(&app, 1), Some(Delivery::Held));
            app.on_message_paid(epoch, 1, 2, Some(highlight), Ok(Paid::default()));
            app.on_message_paid(
                epoch,
                1,
                3,
                None,
                Err(Unsent::Refused("No Bits.".to_owned())),
            );
            assert_eq!(delivery(&app, 3), Some(Delivery::Refused));

            let echo = |id: &str, tags: &str| {
                format!("@id={id};user-id=9{tags} :me!me@me.tmi.twitch.tv PRIVMSG #nas :look")
            };
            // The same words without the reward are another message.
            app.handle_chat_text(&echo("x", ""));
            assert_eq!(delivery(&app, 2), Some(Delivery::Sent));
            held(&mut app, "a", "ALLOWED");
            app.handle_chat_text(&echo("a", ";msg-id=highlighted-message"));
            app.handle_chat_text(&echo("b", ";msg-id=highlighted-message"));
            let shown: Vec<MessageId> = app.chat.rooms[&1]
                .ring_messages()
                .map(|msg| msg.id.clone())
                .collect();
            assert_eq!(shown.len(), 4, "{shown:?}");
            let local = shown.iter().filter(|id| id.is_local()).count();
            assert_eq!(local, 1, "only the refused cheer: {shown:?}");
        });
    }

    /// Twitch takes the points for a custom reward before `AutoMod` has its say.
    #[cfg(not(miri))]
    #[test]
    fn a_paid_message_can_be_held_after_the_answer() {
        compio::runtime::Runtime::new().unwrap().block_on(async {
            let (mut app, _server) = chatting().await;
            may_send(&mut app);
            let epoch = app.watchpoints.epoch();
            let reward = RewardId::Custom(4);
            paid(&mut app, 1, "say it", &SendAs::Reward { reward, cost: 10 });
            app.on_message_paid(epoch, 1, 1, Some(reward), Ok(Paid::default()));
            assert_eq!(delivery(&app, 1), Some(Delivery::Sent));
            held(&mut app, "a", "PENDING");
            assert_eq!(delivery(&app, 1), Some(Delivery::Held));
            held(&mut app, "a", "EXPIRED");
            assert_eq!(delivery(&app, 1), Some(Delivery::Refused));
        });
    }

    #[test]
    fn a_repeated_message_differs_from_the_last() {
        assert_eq!(unrepeated("hi there you", "hi"), "hi there you");
        assert_eq!(unrepeated("hi there you", "hi there you"), "hi  there you");
        assert_eq!(unrepeated("hi", "hi"), "hi \u{e0000}");
        assert_eq!(unrepeated("hi", "hi \u{e0000}"), "hi", "it alternates");
        assert_eq!(unrepeated("/shrug", "/shrug"), "/shrug \u{e0000}");
        assert_eq!(unrepeated("/me a b", "/me a b"), "/me a  b");
        let long = "a".repeat(500);
        assert_eq!(unrepeated(&long, &long), long, "no room for a mark");
        assert!(same_words("hi there", "hi  there"));
        assert!(same_words("hi", "hi \u{e0000}"));
        assert!(!same_words("hi", "ho"));
    }

    #[test]
    fn a_reply_names_its_parent_in_a_tag() {
        let nonce = NanoId::new(1);
        let line = build_send_line(nonce, "sunnys", "hello", None);
        let plain = irc::parse_line(&line).expect("line");
        assert_eq!(plain.tag("client-nonce"), Some(&*nonce.to_string()));
        assert_eq!(plain.tag("reply-parent-msg-id"), None);

        let parent = MessageId::from_twitch("033d267c-203a-4345-8c31-2f14271814a4");
        let line = build_send_line(nonce, "sunnys", "hello there", Some(&parent));
        let reply = irc::parse_line(&line).expect("line");
        assert_eq!(reply.command, "PRIVMSG");
        assert_eq!(reply.params, ["#sunnys"]);
        assert_eq!(reply.trailing, Some("hello there"));
        assert_eq!(reply.tag("client-nonce"), Some(&*nonce.to_string()));
        assert_eq!(
            reply.tag("reply-parent-msg-id"),
            Some("033d267c-203a-4345-8c31-2f14271814a4")
        );
    }
}
