//! What the lines of the IRC socket mean. `irc.rs` parses them.

use std::num::NonZeroU32;
use std::num::NonZeroU64;

use siphon_shared::riffle::AutomaticReward;
use siphon_shared::riffle::ChatColor;
use siphon_shared::riffle::ChatKind;
use siphon_shared::riffle::ChatRow;
use siphon_shared::riffle::ChatUserView;
use siphon_shared::riffle::Delivery;
use siphon_shared::riffle::FollowersOnly;
use siphon_shared::riffle::GiftRecipient;
use siphon_shared::riffle::IdentityView;
use siphon_shared::riffle::MessageId;
use siphon_shared::riffle::ModeratedUser;
use siphon_shared::riffle::ModerationAction;
use siphon_shared::riffle::ModerationView;
use siphon_shared::riffle::ReplyRef;
use siphon_shared::riffle::RewardId;
use siphon_shared::riffle::Update;
use siphon_shared::riffle::parse_uuid;

use super::history::Event;
use super::image::TwitchEmoteId;
use super::irc;
use super::message::ChatMsg;
use super::room::OwnLook;
use super::room::RingRow;
use super::send::REPEAT_MARK;
use crate::app::App;
use crate::link::Side;

impl App {
    /// Handles one text frame: many CRLF lines, in order.
    pub(crate) fn handle_chat_text(&mut self, text: &str) {
        for line in irc::split_frames(text) {
            let Some(parsed) = irc::parse_line(line) else {
                continue;
            };
            self.handle_irc_line(&parsed);
        }
    }

    fn handle_irc_line(&mut self, line: &irc::IrcLine<'_>) {
        match line.command {
            "PING" => {
                let arg = line.trailing.unwrap_or("tmi.twitch.tv");
                self.chat.socket.send(&format!("PONG :{arg}"));
            }
            "001" => {
                self.chat.socket.welcome(Side::Current);
                if let Some(open) = self.chat.socket.open_mut() {
                    open.state.joined.clear();
                }
                tracing::info!(target: "chat", "welcomed; joining rooms");
            }
            "PRIVMSG" => self.on_privmsg(line, false),
            "USERNOTICE" => self.on_privmsg(line, true),
            "CLEARMSG" => self.on_clearmsg(line),
            "CLEARCHAT" => self.on_clearchat(line),
            "ROOMSTATE" => self.on_roomstate(line),
            "USERSTATE" => self.on_userstate(line),
            "NOTICE" => self.on_notice(line),
            "RECONNECT" => {
                tracing::info!(target: "chat", "server asked for a reconnect");
                self.chat_disconnect("chat-reconnect");
            }
            "JOIN" => {
                if let Some(channel) = self.irc_channel(line) {
                    self.mark_joined(channel);
                }
            }
            "366" => {
                // `366 <nick> <#channel> :End of /NAMES list`.
                if let Some(raw) = line.params.get(1)
                    && let Some(channel) = self.joined_as(raw)
                {
                    self.mark_joined(channel);
                }
            }
            _ => {}
        }
    }

    /// The room a line is about. Only some commands carry its id.
    fn irc_channel(&self, line: &irc::IrcLine<'_>) -> Option<u64> {
        line.tag("room-id")
            .and_then(|raw| raw.parse().ok())
            .or_else(|| self.joined_as(line.params.first()?))
    }

    /// Builds the sender view from a line's tags and prefix. `USERNOTICE`
    /// lines are prefixed by `tmi.twitch.tv`, not the sender, and carry the
    /// sender in the `login` tag; `PRIVMSG` has no `login` tag and is read
    /// from the prefix.
    fn irc_sender(line: &irc::IrcLine<'_>) -> ChatUserView {
        let login = line
            .tag("login")
            .filter(|login| !login.is_empty())
            .or_else(|| line.nick())
            .unwrap_or_default()
            .to_owned();
        let display_name = line
            .tag("display-name")
            .filter(|name| !name.is_empty())
            .unwrap_or(&login)
            .to_owned();
        ChatUserView {
            seven_tv: None,
            id: line.tag("user-id").and_then(|raw| raw.parse().ok()),
            login,
            display_name,
            color: line.tag("color").and_then(irc::parse_color),
            badges: line.tag("badges").map_or_else(Vec::new, irc::parse_badges),
            blocked: false,
        }
    }

    fn on_privmsg(&mut self, line: &irc::IrcLine<'_>, notice: bool) {
        let Some(channel) = self.irc_channel(line) else {
            return;
        };
        if !self.chat.rooms.contains_key(&channel) {
            return;
        }
        // Only a joined room gets messages, whatever became of the answer.
        self.mark_joined(channel);
        let Some(id) = line.tag("id").filter(|id| !id.is_empty()) else {
            return;
        };
        let id = MessageId::from_twitch(id);
        let raw_text = line.trailing.unwrap_or_default();
        let action = raw_text
            .strip_prefix("\u{1}ACTION ")
            .and_then(|text| text.strip_suffix('\u{1}'));
        let (text, kind) = if notice {
            let Some(kind) = notice_kind(line) else {
                return;
            };
            (raw_text, kind)
        } else if let Some(kind) = redeemed_kind(line) {
            self.want_reward_labels(channel);
            (action.unwrap_or(raw_text), kind)
        } else if let Some(text) = action {
            (text, ChatKind::Action)
        } else {
            (raw_text, bought_kind(line))
        };
        let text = text.trim_end_matches(REPEAT_MARK).to_owned();
        let twitch = line
            .tag("emotes")
            .map_or_else(Vec::new, |tag| emote_ranges(tag, &text));
        let sender = Self::irc_sender(line);
        let reply = line.tag("reply-parent-msg-id").map(|parent_id| {
            let parent_id = MessageId::from_twitch(parent_id);
            let (sender, sender_display_name, body) = self
                .chat
                .rooms
                .get(&channel)
                .and_then(|room| room.messages.get(&parent_id))
                .map_or_else(
                    || {
                        (
                            line.tag("reply-parent-user-id")
                                .and_then(|raw| raw.parse().ok()),
                            line.tag("reply-parent-display-name")
                                .unwrap_or_default()
                                .to_owned(),
                            line.tag("reply-parent-msg-body")
                                .unwrap_or_default()
                                .to_owned(),
                        )
                    },
                    |parent| {
                        (
                            parent.sender.id,
                            parent.sender.display_name.clone(),
                            parent.text.clone(),
                        )
                    },
                );
            ReplyRef {
                parent_id,
                thread_root_id: line
                    .tag("reply-thread-parent-msg-id")
                    .map(MessageId::from_twitch),
                sender,
                sender_display_name,
                body,
                sender_blocked: false,
            }
        });
        let source = line
            .tag("source-room-id")
            .and_then(|raw| raw.parse::<u64>().ok())
            // In a shared chat, the room's own messages carry the tag too.
            .filter(|source| *source != channel);
        if let Some(source) = source {
            self.want_sharers(&[source]);
        }
        let msg = ChatMsg {
            id: id.clone(),
            sender,
            sent_at_ms: line
                .tag("tmi-sent-ts")
                .and_then(|raw| raw.parse().ok())
                .unwrap_or_else(crate::time::now_ms),
            kind,
            text,
            twitch,
            reply,
            bits: line.tag("bits").and_then(|raw| raw.parse().ok()),
            first_msg: line.tag("first-msg") == Some("1"),
            deleted: false,
            delivery: Delivery::Sent,
            source,
        };
        self.want_message_pictures(channel, &msg);
        if self.config.chat_third_party_emotes
            && let Some(sender) = msg.sender.id
        {
            self.chat.bttv.request_lookup(channel, sender);
        }
        if let Some(msg) = self.take_echo(channel, msg, line.tag("client-nonce")) {
            self.insert_chat_msg(channel, msg);
            self.publish_chat_message(channel, &id);
        }
    }

    fn on_clearmsg(&mut self, line: &irc::IrcLine<'_>) {
        let Some(channel) = self.irc_channel(line) else {
            return;
        };
        let Some(target) = line.tag("target-msg-id") else {
            return;
        };
        let target = MessageId::from_twitch(target);
        if let Some(room) = self.chat.rooms.get_mut(&channel)
            && let Some(msg) = room.messages.get_mut(&target)
        {
            msg.deleted = true;
            self.record(|| Event::Deleted(channel, target.clone()));
        }
        self.publish_chat_message(channel, &target);
    }

    fn on_clearchat(&mut self, line: &irc::IrcLine<'_>) {
        let Some(channel) = self.irc_channel(line) else {
            return;
        };
        // Without one, the whole chat was cleared. One that does not read must
        // not pass for that.
        let target = line.tag("target-user-id").map(str::parse::<NonZeroU64>);
        let Ok(target) = target.transpose() else {
            return;
        };
        let Some(room) = self.chat.rooms.get_mut(&channel) else {
            return;
        };
        for id in room.take_down(target) {
            self.publish_chat_message(channel, &id);
        }
        self.note_clearchat(channel, target, line);
        self.note_own_clearchat(channel, line);
    }

    /// The row saying what a `CLEARCHAT` did.
    fn note_clearchat(
        &mut self,
        channel: u64,
        target: Option<NonZeroU64>,
        line: &irc::IrcLine<'_>,
    ) {
        let Some(room) = self.chat.rooms.get_mut(&channel) else {
            return;
        };
        let user = target.map(|id| ModeratedUser {
            id,
            display_name: room
                .messages
                .values()
                .find(|msg| msg.sender.id == target)
                .map(|msg| msg.sender.display_name.clone())
                .or_else(|| line.trailing.map(str::to_owned))
                .unwrap_or_default(),
            blocked: false,
        });
        let seconds = line.tag("ban-duration").and_then(|raw| raw.parse().ok());
        let action = match (user, seconds) {
            (None, _) => ModerationAction::Clear,
            (Some(user), Some(seconds)) => ModerationAction::Timeout { user, seconds },
            (Some(user), None) => ModerationAction::Ban(user),
        };
        let moderation = ModerationView {
            channel,
            at_ms: line
                .tag("tmi-sent-ts")
                .and_then(|raw| raw.parse().ok())
                .unwrap_or_else(crate::time::now_ms),
            action,
        };
        room.push(RingRow::Moderation(moderation.clone()));
        self.record(|| Event::Moderation(moderation.clone()));
        let view = self.viewer().moderation_view(&moderation);
        self.bus
            .publish(Update::ChatRow(Box::new(ChatRow::Moderation(view))));
    }

    fn on_roomstate(&mut self, line: &irc::IrcLine<'_>) {
        let Some(channel) = self.irc_channel(line) else {
            return;
        };
        {
            let Some(room) = self.chat.rooms.get_mut(&channel) else {
                return;
            };
            if let Some(raw) = line.tag("slow") {
                room.modes.slow_seconds = raw.parse::<u32>().ok().filter(|secs| *secs > 0);
            }
            if let Some(raw) = line.tag("followers-only") {
                room.modes.followers_only = followers_only(raw);
            }
            if line.tag("emote-only").is_some() {
                room.modes.emote_only = line.tag("emote-only") == Some("1");
            }
            if line.tag("subs-only").is_some() {
                room.modes.subs_only = line.tag("subs-only") == Some("1");
            }
            if line.tag("r9k").is_some() || line.tag("r9k-v2").is_some() {
                room.modes.r9k = line.tag("r9k") == Some("1") || line.tag("r9k-v2") == Some("1");
            }
        }
        self.publish_room_state(channel);
        self.mark_joined(channel);
    }

    fn on_userstate(&mut self, line: &irc::IrcLine<'_>) {
        let Some(channel) = self.irc_channel(line) else {
            return;
        };
        let mut role_changed = false;
        if let Some(room) = self.chat.rooms.get_mut(&channel) {
            let own_mod = line.tag("mod") == Some("1");
            role_changed = room.own_mod != own_mod;
            room.own_mod = own_mod;
            room.own_vip = line.tag("vip") == Some("1");
            room.own_look = Some(OwnLook {
                display_name: line
                    .tag("display-name")
                    .filter(|name| !name.is_empty())
                    .map(str::to_owned),
                color: line.tag("color").and_then(irc::parse_color),
                badges: line.tag("badges").map_or_else(Vec::new, irc::parse_badges),
            });
        }
        if role_changed {
            // Blocked people are shown where the account moderates.
            self.republish_blocked(channel);
        }
        self.publish_room_state(channel);
        self.mark_joined(channel);
        self.on_message_taken(channel, line);
    }

    /// Twitch says how our own messages look in a room, after one of them or
    /// after a change to them. Other rooms only learn a new color.
    pub(crate) fn set_own_look(&mut self, channel: u64, identity: &IdentityView) {
        for (&id, room) in &mut self.chat.rooms {
            if id == channel {
                room.own_look = Some(OwnLook {
                    display_name: Some(identity.display_name.clone()),
                    color: identity.color,
                    badges: identity.worn.clone(),
                });
            } else if let Some(look) = &mut room.own_look {
                look.color = identity.color;
            }
        }
    }

    fn on_notice(&mut self, line: &irc::IrcLine<'_>) {
        let msg_id = line.tag("msg-id").unwrap_or_default();
        let text = notice_text(msg_id, line.trailing.unwrap_or_default());
        tracing::info!(target: "chat", "notice {msg_id}: {text}");
        let Some(channel) = self.irc_channel(line) else {
            return;
        };
        self.on_message_refused(channel, msg_id);
        // AutoMod holds the message, and its row says so.
        if msg_id == "msg_rejected" {
            return;
        }
        self.bus.publish(Update::ChatNotice {
            channel,
            message: text,
        });
    }
}

/// The kind of an ordinary message, or of one the chatter bought with Bits.
fn bought_kind(line: &irc::IrcLine<'_>) -> ChatKind {
    match line.tag("msg-id") {
        Some("gigantified-emote-message") => ChatKind::GiantEmote,
        Some("animated-message") => line
            .tag("animation-id")
            .and_then(crate::rewards::message_effect)
            .map_or(ChatKind::Normal, |effect| ChatKind::Effect {
                effect,
                falling: Vec::new(),
            }),
        _ => ChatKind::Normal,
    }
}

/// The emotes an `emotes` tag names, in text order. It counts from the text as
/// shown: for a `/me` message Twitch starts after the `ACTION` wrapper.
fn emote_ranges(tag: &str, text: &str) -> Vec<(usize, usize, TwitchEmoteId)> {
    let mut ranges: Vec<(usize, usize, TwitchEmoteId)> = irc::parse_emotes(tag)
        .into_iter()
        .filter_map(|emote| {
            let (start, end) = irc::byte_range(text, emote.start, emote.end)?;
            Some((start, end, emote.id))
        })
        .collect();
    ranges.sort_by_key(|(start, _, _)| *start);
    ranges
}

/// How a `USERNOTICE` reads, or `None` for one not to show: a shared chat
/// mirrors other rooms' subs and raids, and only announcements carry over.
fn notice_kind(line: &irc::IrcLine<'_>) -> Option<ChatKind> {
    let mut msg_id = line.tag("msg-id").unwrap_or_default();
    if msg_id == "sharedchatnotice" {
        msg_id = line.tag("source-msg-id").unwrap_or_default();
        if line.tag("source-room-id") != line.tag("room-id") && msg_id != "announcement" {
            return None;
        }
    }
    if msg_id == "announcement" {
        let color = match line.tag("msg-param-color") {
            Some("BLUE") => 0x00_d6d6,
            Some("GREEN") => 0x00_db84,
            Some("ORANGE") => 0xff_b31a,
            _ => 0x91_46ff,
        };
        return Some(ChatKind::Announcement {
            color: ChatColor::Twitch(color),
        });
    }
    let headline = line
        .tag("system-msg")
        .filter(|text| !text.is_empty())
        .unwrap_or(msg_id);
    let text = headline.to_owned();
    Some(match msg_id {
        "submysterygift" | "anonsubmysterygift" => ChatKind::Gift {
            text,
            recipient: None,
        },
        "subgift" | "anonsubgift" => ChatKind::Gift {
            text,
            recipient: line
                .tag("msg-param-recipient-display-name")
                .filter(|name| !name.is_empty())
                .map(|name| GiftRecipient {
                    id: line
                        .tag("msg-param-recipient-id")
                        .and_then(|id| id.parse().ok()),
                    display_name: name.to_owned(),
                }),
        },
        _ => ChatKind::Notice(text),
    })
}

/// The reward a chat message was sent with.
fn redeemed_kind(line: &irc::IrcLine<'_>) -> Option<ChatKind> {
    let custom = line
        .tag("custom-reward-id")
        .and_then(parse_uuid)
        .map(RewardId::Custom);
    let reward = custom.or_else(|| match line.tag("msg-id")? {
        "highlighted-message" => Some(RewardId::Automatic(AutomaticReward::HighlightMessage)),
        "skip-subs-mode-message" => Some(RewardId::Automatic(AutomaticReward::SubModeMessage)),
        _ => None,
    })?;
    Some(ChatKind::Redeemed {
        reward,
        title: None,
        cost: None,
    })
}

/// `followers-only` in minutes: `-1` is off, and `0` lets every follower in.
fn followers_only(raw: &str) -> FollowersOnly {
    raw.parse::<u32>().map_or(FollowersOnly::Off, |minutes| {
        NonZeroU32::new(minutes).map_or(FollowersOnly::Any, FollowersOnly::Minutes)
    })
}

/// A few words for a `NOTICE`, by its `msg-id`. Twitch's own sentence only
/// gives the seconds, or stands in for one that is not known here.
fn notice_text(msg_id: &str, said: &str) -> String {
    let seconds = || {
        let mut digits = said.split(|c: char| !c.is_ascii_digit());
        let count: u32 = digits.find_map(|word| word.parse().ok())?;
        Some(format!(
            "{count} second{}",
            if count == 1 { "" } else { "s" }
        ))
    };
    let words = match msg_id {
        "msg_slowmode" => {
            return seconds().map_or_else(
                || "Slow mode".to_owned(),
                |time| format!("Slow mode {time}"),
            );
        }
        "msg_timedout" => {
            return seconds().map_or_else(
                || "Timed out".to_owned(),
                |time| format!("Timed out for {time}"),
            );
        }
        "msg_ratelimit" => "Sending too fast",
        "msg_duplicate" => "Same as your last message",
        "msg_r9k" => "Unique messages only",
        "msg_emoteonly" => "Emotes only",
        "msg_followersonly" | "msg_followersonly_followed" | "msg_followersonly_zero" => {
            "Followers only"
        }
        "msg_subsonly" => "Subscribers only",
        "msg_banned" => "You are banned here",
        "msg_channel_blocked" => "Your account can't chat here",
        "msg_channel_suspended" | "tos_ban" | "msg_room_not_found" => "Channel not available",
        "msg_bad_characters" => "Too many special characters",
        "msg_rejected" => "Your message is being checked by moderators",
        "msg_rejected_mandatory" => "Blocked by the channel's moderation settings",
        "msg_requires_verified_phone_number" => "Needs a verified phone number",
        "msg_verified_email" => "Needs a verified email",
        "msg_suspended" | "no_permission" => "You don't have permission",
        "unrecognized_cmd" => "Unknown command",
        _ if !said.is_empty() => said,
        "" => "Chat notice",
        other => return format!("Chat notice ({other})"),
    };
    words.to_owned()
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use siphon_shared::riffle::ChatRoomStatus;
    use siphon_shared::riffle::MessageEffect;

    use super::super::room::Room;
    use super::*;
    use crate::chat::tests::PLAIN;
    use crate::chat::tests::chatting;
    use crate::chat::tests::has_badge;
    use crate::chat::tests::irc_attempt;

    #[test]
    fn notice_lines_are_keyed_by_msg_id() {
        let slow = "This room is in slow mode. You will be able to talk again in 9 seconds.";
        assert_eq!(notice_text("msg_slowmode", slow), "Slow mode 9 seconds");
        assert_eq!(notice_text("msg_slowmode", ""), "Slow mode");
        assert_eq!(
            notice_text("msg_timedout", "You are timed out for 1 more seconds."),
            "Timed out for 1 second"
        );
        assert_eq!(
            notice_text("slow_off", "Slow mode is off."),
            "Slow mode is off."
        );
        assert_eq!(
            notice_text("something_new", ""),
            "Chat notice (something_new)"
        );
    }

    /// Twitch never sends our own message back, so it takes its color and
    /// badges from the room's `USERSTATE`.
    #[cfg(not(miri))]
    #[test]
    fn an_own_message_has_the_color_twitch_shows() {
        compio::runtime::Runtime::new().unwrap().block_on(async {
            let mut app = crate::app::tests::app();
            app.config.chat_third_party_emotes = false;
            app.config.channels.push(siphon_shared::riffle::Channel {
                login: "nas".to_owned(),
                id: 1,
                ..Default::default()
            });
            app.chat.rooms.insert(1, Room::new(ChatRoomStatus::Joining));
            app.login_state.access = Some("token".to_owned());
            app.login_state.scopes = vec!["chat:edit".to_owned()];
            app.chat.account_login = Some("me".to_owned());
            let generation = irc_attempt(&mut app);
            let (socket, _server) = crate::http::ws::test_loopback().await;
            app.complete_chat_connect(generation, Some(Box::new(socket)));
            app.handle_chat_text(":tmi.twitch.tv 001 me :Welcome");
            app.chat_sync_joins(Instant::now());
            app.handle_chat_text(
                "@badges=subscriber/6;color=#008000;display-name=Me;mod=0 \
                 :tmi.twitch.tv USERSTATE #nas",
            );

            app.handle_chat_send(1, 5, "hello", &PLAIN).expect("queued");
            let room = &app.chat.rooms[&1];
            let own = room.ring_messages().last().expect("message");
            assert_eq!(own.sender.display_name, "Me");
            assert_eq!(own.sender.badges.len(), 1);
            assert_eq!(own.sender.color, Some(ChatColor::Twitch(0x0000_8000)));
        });
    }

    #[test]
    fn a_timeout_dims_the_messages_and_adds_a_row() {
        compio::runtime::Runtime::new().unwrap().block_on(async {
            let mut app = crate::app::tests::app();
            app.config.chat_third_party_emotes = false;
            app.chat.rooms.insert(1, Room::new(ChatRoomStatus::Joined));
            app.handle_chat_text(
                "@id=a;room-id=1;user-id=7;tmi-sent-ts=1;display-name=Bob :bob!bob@bob PRIVMSG #nas :hi\r\n\
                 @id=b;room-id=1;user-id=8;tmi-sent-ts=2 :eve!eve@eve PRIVMSG #nas :hi\r\n\
                 @room-id=1;target-user-id=7;ban-duration=600;tmi-sent-ts=3 :tmi.twitch.tv CLEARCHAT #nas :bob\r\n\
                 @room-id=1;target-user-id=7;tmi-sent-ts=4 :tmi.twitch.tv CLEARCHAT #nas :bob\r\n\
                 @room-id=1;target-user-id=;tmi-sent-ts=5 :tmi.twitch.tv CLEARCHAT #nas :bob",
            );
            let rows = app.chat_snapshot_rooms().remove(0).recent;
            let deleted = |row: &ChatRow| row.message().map(|message| message.deleted);
            assert_eq!(
                rows.iter().map(deleted).collect::<Vec<_>>(),
                [Some(true), Some(false), None, None],
                "a target that does not read clears nothing"
            );
            let bob = ModeratedUser {
                id: NonZeroU64::new(7).expect("an id"),
                display_name: "Bob".to_owned(),
                blocked: false,
            };
            let row = |at_ms, action| {
                ChatRow::Moderation(ModerationView {
                    channel: 1,
                    at_ms,
                    action,
                })
            };
            let timeout = ModerationAction::Timeout {
                user: bob.clone(),
                seconds: 600.try_into().expect("not zero"),
            };
            assert_eq!(rows[2], row(3, timeout));
            assert_eq!(rows[3], row(4, ModerationAction::Ban(bob)));

            app.handle_chat_text(
                "@room-id=1;tmi-sent-ts=6 :tmi.twitch.tv CLEARCHAT #nas",
            );
            let rows = app.chat_snapshot_rooms().remove(0).recent;
            assert_eq!(rows.iter().filter_map(deleted).filter(|gone| *gone).count(), 2);
            assert_eq!(rows[4], row(6, ModerationAction::Clear));
        });
    }

    #[test]
    fn followers_only_tells_any_follower_from_off() {
        assert_eq!(followers_only("-1"), FollowersOnly::Off);
        assert_eq!(followers_only("0"), FollowersOnly::Any);
        assert_eq!(
            followers_only("10"),
            FollowersOnly::Minutes(NonZeroU32::new(10).expect("ten"))
        );
    }

    #[cfg(not(miri))]
    #[test]
    fn a_name_a_reply_and_a_followed_thread_are_mentions() {
        compio::runtime::Runtime::new().unwrap().block_on(async {
            let (mut app, _server) = chatting().await;
            app.chat.account_login = Some("me".to_owned());
            app.chat.account_id = NonZeroU64::new(9);
            app.handle_chat_follow_thread(1, MessageId::from_twitch("root"), true)
                .expect("followed");
            let privmsg = |id: &str, user: u64, tags: &str, text: &str| {
                format!("@id={id};user-id={user}{tags} :a!a@a.tmi.twitch.tv PRIVMSG #nas :{text}")
            };
            let thread = ";reply-parent-msg-id=x;reply-parent-user-login=b";
            for (id, user, tags, text, mention) in [
                ("a", 7, "", "hello @Me!", true),
                ("b", 7, "", "some of it", false),
                ("c", 9, "", "me", false),
                (
                    "d",
                    7,
                    ";reply-parent-msg-id=x;reply-parent-user-id=9;reply-parent-user-login=me",
                    "yes",
                    true,
                ),
                ("e", 7, thread, "yes", false),
                (
                    "f",
                    7,
                    &format!("{thread};reply-thread-parent-msg-id=root"),
                    "yes",
                    true,
                ),
            ] {
                app.handle_chat_text(&privmsg(id, user, tags, text));
                let room = &app.chat.rooms[&1];
                assert_eq!(
                    app.viewer()
                        .is_mention(room, &room.messages[&MessageId::from_twitch(id)]),
                    mention,
                    "{text}"
                );
            }
        });
    }

    #[test]
    fn emote_ranges_start_at_the_shown_text() {
        // `/me \u{1f600} Kappa`: the wrapper and the emoji's second half do
        // not count.
        assert_eq!(
            emote_ranges("1902:8-12/25:2-6", "\u{1f600} Kappa Keepo"),
            [(5, 10, "25".into()), (11, 16, "1902".into())]
        );
        assert_eq!(emote_ranges("25:40-44", "short"), []);
    }

    #[test]
    fn a_message_bought_with_bits_says_what_was_bought() {
        let kind = |tags: &str| {
            let line = format!("@{tags} :a!a@a.tmi.twitch.tv PRIVMSG #b :hi");
            bought_kind(&irc::parse_line(&line).expect("the line parses"))
        };
        assert_eq!(
            kind("msg-id=gigantified-emote-message"),
            ChatKind::GiantEmote
        );
        assert!(matches!(
            kind("animation-id=rainbow-eclipse;msg-id=animated-message"),
            ChatKind::Effect {
                effect: MessageEffect::RainbowEclipse,
                ..
            }
        ));
        // An effect Twitch adds later reads as an ordinary message.
        assert_eq!(
            kind("animation-id=new;msg-id=animated-message"),
            ChatKind::Normal
        );
        assert_eq!(kind("id=1"), ChatKind::Normal);
    }

    #[test]
    fn a_message_names_the_reward_it_was_sent_with() {
        let reward = |tags: &str| {
            let raw = format!("@{tags} :a!a@a PRIVMSG #c :hi");
            let line = irc::parse_line(&raw).expect("the line parses");
            match redeemed_kind(&line)? {
                ChatKind::Redeemed { reward, .. } => Some(reward),
                _ => None,
            }
        };
        assert_eq!(
            reward("msg-id=highlighted-message"),
            Some(RewardId::Automatic(AutomaticReward::HighlightMessage))
        );
        assert_eq!(
            reward("msg-id=skip-subs-mode-message"),
            Some(RewardId::Automatic(AutomaticReward::SubModeMessage))
        );
        assert_eq!(
            reward("custom-reward-id=00000000-0000-4000-8000-000000000002"),
            Some(RewardId::Custom(0x4000_8000_0000_0000_0002))
        );
        assert_eq!(reward("id=1"), None);
    }

    #[test]
    fn gifted_subs_come_as_a_whole_and_then_by_person() {
        // Real lines, with the names and ids changed.
        let kind = |line: &str| notice_kind(&irc::parse_line(line).expect("line"));
        assert_eq!(
            kind(
                "@badges=subscriber/18;color=#05F4FE;display-name=Giver;id=8e4db93b-daed-4950-a3a7-d440991d06fe;login=giver;msg-id=submysterygift;msg-param-community-gift-id=77;msg-param-mass-gift-count=5;msg-param-origin-id=77;msg-param-sender-count=10;msg-param-sub-plan=1000;room-id=7;system-msg=Giver\\sis\\sgifting\\s5\\sTier\\s1\\sSubs\\sto\\sNas's\\scommunity!;user-id=42 :tmi.twitch.tv USERNOTICE #nas"
            ),
            Some(ChatKind::Gift {
                text: "Giver is gifting 5 Tier 1 Subs to Nas's community!".to_owned(),
                recipient: None,
            })
        );
        assert_eq!(
            kind(
                "@badges=subscriber/18;color=#05F4FE;display-name=Giver;id=076de3b7-30a1-4889-86a2-5ebe947065fb;login=giver;msg-id=subgift;msg-param-community-gift-id=77;msg-param-gift-months=1;msg-param-recipient-display-name=Viewer;msg-param-recipient-id=5;msg-param-recipient-user-name=viewer;msg-param-sub-plan=1000;room-id=7;system-msg=Giver\\sgifted\\sa\\sTier\\s1\\ssub\\sto\\sViewer!;user-id=42 :tmi.twitch.tv USERNOTICE #nas"
            ),
            Some(ChatKind::Gift {
                text: "Giver gifted a Tier 1 sub to Viewer!".to_owned(),
                recipient: Some(GiftRecipient {
                    id: NonZeroU64::new(5),
                    display_name: "Viewer".to_owned(),
                }),
            })
        );
    }

    #[test]
    fn usernotice_sender_comes_from_the_login_tag() {
        // Real USERNOTICE lines are prefixed by `tmi.twitch.tv` and name the
        // sender only in the `login` tag.
        let line = irc::parse_line(
            "@login=mocksub;display-name=MockSub;user-id=777;badges=subscriber/12;msg-id=sub :tmi.twitch.tv USERNOTICE #room :thanks",
        )
        .expect("line");
        let sender = App::irc_sender(&line);
        assert_eq!(sender.login, "mocksub");
        assert_eq!(sender.display_name, "MockSub");
        assert_eq!(sender.id, NonZeroU64::new(777));
        assert!(has_badge(&sender, "subscriber"));
    }
}
