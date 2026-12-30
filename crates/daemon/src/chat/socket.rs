//! The IRC socket: connecting it, and keeping its joined rooms in step with the open
//! ones.

use std::time::Duration;
use std::time::Instant;

use siphon_shared::riffle::ChatRoomStatus;

use crate::app::App;
use crate::constants::CHAT_JOIN_TIMEOUT;
use crate::constants::CHAT_JOIN_TIMEOUT_MAX;
use crate::constants::CHAT_PATIENCE;
use crate::constants::CHAT_WELCOME_TIMEOUT;
use crate::http::ws::WsStream;
use crate::link;
use crate::link::Landed;
use crate::link::Open;
use crate::link::Peer;
use crate::link::Ping;
use crate::link::Step;
use crate::utils::Generation;

/// The chat endpoint to connect to. `SIPHON_CHAT_URL` points the daemon at
/// servermock (or any stand-in), like `SIPHON_HERMES_URL` for Hermes.
pub fn url() -> String {
    std::env::var("SIPHON_CHAT_URL").unwrap_or_else(|_| crate::constants::CHAT_URL.to_owned())
}

/// The protocol state of one live IRC socket.
#[derive(Default)]
pub struct Irc {
    /// Rooms a `JOIN` has been sent for on this socket.
    pub(super) joined: Vec<Join>,
}

impl link::Session for Irc {
    const PEER: Peer = Peer::Irc;
    /// Twitch pings only every few minutes, so a quiet room looks like a dead
    /// connection until something asks for an answer.
    const PING: Option<Ping> = Some(Ping::Text("PING :siphon"));
    /// The welcome is `001`; `JOIN`s may go out after it.
    const WELCOME: Option<Duration> = Some(CHAT_WELCOME_TIMEOUT);

    fn patience(&self) -> Duration {
        CHAT_PATIENCE
    }
}

/// The last `JOIN` sent for a room.
pub(super) struct Join {
    channel: u64,
    /// The login it named: a channel removed from the config still has to be
    /// parted.
    login: String,
    /// The unanswered ones before it.
    unanswered: u32,
    /// When to send another, if the room is still joining by then.
    pub(super) retry_at: Instant,
}

impl Join {
    fn new(channel: u64, login: String, unanswered: u32, now: Instant) -> Self {
        let wait = CHAT_JOIN_TIMEOUT
            .saturating_mul(1 << unanswered.min(10))
            .min(CHAT_JOIN_TIMEOUT_MAX);
        Self {
            channel,
            login,
            unanswered,
            retry_at: now + wait,
        }
    }
}

impl App {
    /// The room whose `JOIN` named `#login` on this socket.
    pub(super) fn joined_as(&self, login: &str) -> Option<u64> {
        let login = login.trim_start_matches('#');
        let joined = &self.chat.socket.open()?.state.joined;
        joined
            .iter()
            .find(|join| join.login.eq_ignore_ascii_case(login))
            .map(|join| join.channel)
    }

    pub(super) fn chat_irc_maintain(&mut self) {
        let now = Instant::now();
        let wanted = !self.chat.rooms.is_empty();
        match self.chat.socket.step(wanted, now) {
            Step::Connect(generation) => self.connect(Peer::Irc, generation, url()),
            Step::Lost => self.chat_lost(),
            Step::Wait => {}
            Step::Ready => {
                self.expire_answers(now);
                self.chat_sync_joins(now);
                self.chat_flush_sends();
            }
        }
    }

    /// The `JOIN`s Twitch has not answered yet.
    pub(super) fn unanswered_joins<'a>(
        &'a self,
        open: &'a Open<Irc>,
    ) -> impl Iterator<Item = &'a Join> {
        open.state.joined.iter().filter(|join| {
            let room = self.chat.rooms.get(&join.channel);
            room.is_some_and(|room| room.status == ChatRoomStatus::Joining)
        })
    }

    /// Sends the `PART`s and `JOIN`s that bring the live socket to the open
    /// rooms. A renamed channel's room is left for the new one. A room whose
    /// `JOIN` went unanswered is parted and joined again: Twitch may ignore
    /// a second `JOIN` for a room it thinks we are in.
    pub(super) fn chat_sync_joins(&mut self, now: Instant) {
        let Some(open) = self.chat.socket.open() else {
            return;
        };
        let joined = &open.state.joined;
        let mut parts = Vec::new();
        let mut renamed = Vec::new();
        let mut joins: Vec<(u64, String, u32)> = Vec::new();
        for (&channel, room) in &self.chat.rooms {
            let is_joined = joined.iter().any(|join| join.channel == channel);
            if !is_joined
                && !matches!(room.status, ChatRoomStatus::Failed(_))
                && let Some(login) = self.room_login(channel)
            {
                joins.push((channel, login.to_owned(), 0));
            }
        }
        for join in joined {
            let Join { channel, login, .. } = join;
            let room = self.chat.rooms.get(channel);
            let new_login = self.room_login(*channel).filter(|new| new != login);
            if room.is_none() {
                parts.push(*channel);
            } else if let Some(new) = new_login {
                tracing::info!(target: "chat", "room {channel} has another login; joining it again");
                parts.push(*channel);
                renamed.push(*channel);
                joins.push((*channel, new.to_owned(), 0));
            } else if room.is_some_and(|room| room.status == ChatRoomStatus::Joining)
                && now >= join.retry_at
            {
                let unanswered = join.unanswered + 1;
                tracing::info!(target: "chat", "JOIN #{login} unanswered ({unanswered}); joining again");
                parts.push(*channel);
                joins.push((*channel, login.clone(), unanswered));
            }
        }
        for channel in renamed {
            // Joining again, so that an unanswered `JOIN` is noticed.
            if let Some(room) = self.chat.rooms.get_mut(&channel) {
                room.status = ChatRoomStatus::Joining;
            }
            self.publish_room_state(channel);
        }
        let Some(open) = self.chat.socket.open_mut() else {
            return;
        };
        for left in open
            .state
            .joined
            .extract_if(.., |join| parts.contains(&join.channel))
        {
            open.socket.send_text(&format!("PART #{}", left.login));
        }
        joins.sort_unstable();
        for (channel, login, unanswered) in joins {
            open.socket.send_text(&format!("JOIN #{login}"));
            let join = Join::new(channel, login, unanswered, now);
            open.state.joined.push(join);
        }
    }

    /// Takes in a finished connect, and signs in on it.
    pub(crate) fn complete_chat_connect(
        &mut self,
        generation: Generation,
        socket: Option<Box<WsStream>>,
    ) {
        let landed = self.chat.socket.land(generation, socket, Irc::default());
        if landed != Landed::Current {
            return;
        }
        let account = self.chat.account_login.as_ref();
        if let Some((token, nick)) = self.login_state.access.as_ref().zip(account) {
            self.chat.socket.send(&format!("PASS oauth:{token}"));
            self.chat.socket.send(&format!("NICK {nick}"));
        } else {
            // Twitch lets anyone read under a name of this shape.
            let guest = rand::random_range(10_000..100_000);
            self.chat.socket.send(&format!("NICK justinfan{guest}"));
        }
        self.chat
            .socket
            .send("CAP REQ :twitch.tv/commands twitch.tv/tags");
    }

    pub(crate) fn chat_disconnect(&mut self, cause: &'static str) {
        self.chat.socket.lose(cause);
        self.chat_lost();
    }

    /// The chat socket is gone; joined rooms fall back to `Joining` (they rejoin
    /// on the next welcome).
    fn chat_lost(&mut self) {
        self.lose_answers();
        for channel in self.room_ids() {
            if let Some(room) = self.chat.rooms.get_mut(&channel)
                && room.status == ChatRoomStatus::Joined
            {
                room.status = ChatRoomStatus::Joining;
                self.publish_room_state(channel);
            }
        }
    }

    pub(super) fn mark_joined(&mut self, channel: u64) {
        let changed = self
            .chat
            .rooms
            .get(&channel)
            .is_some_and(|room| room.status != ChatRoomStatus::Joined);
        if changed {
            if let Some(room) = self.chat.rooms.get_mut(&channel) {
                room.status = ChatRoomStatus::Joined;
            }
            self.publish_room_state(channel);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::room::Room;
    use super::*;
    use crate::chat::tests::irc_attempt;
    use crate::chat::tests::sent_lines;

    #[test]
    fn unanswered_joins_wait_longer_up_to_the_limit() {
        let now = Instant::now();
        let waits: Vec<u64> = [0, 1, 2, 3, 4, 5, u32::MAX]
            .into_iter()
            .map(|unanswered| {
                (Join::new(1, String::new(), unanswered, now).retry_at - now).as_secs()
            })
            .collect();
        assert_eq!(waits, [10, 20, 40, 80, 160, 300, 300]);
    }

    /// One room stayed on "joining" for good while another on the same socket
    /// worked.
    #[cfg(not(miri))]
    #[test]
    fn a_room_whose_join_goes_unanswered_is_joined_again() {
        compio::runtime::Runtime::new().unwrap().block_on(async {
            let mut app = crate::app::tests::app();
            app.config.chat_third_party_emotes = false;
            for (id, login) in [(1, "nas"), (2, "sunny")] {
                app.config.channels.push(siphon_shared::riffle::Channel {
                    rules: siphon_shared::riffle::ChannelRules::default(),
                    login: login.to_owned(),
                    id,
                    display_name: None,
                    record: false,
                    presence: siphon_shared::riffle::Presence::Found,
                });
                app.chat
                    .rooms
                    .insert(id, Room::new(ChatRoomStatus::Joining));
            }
            app.login_state.access = Some("token".to_owned());
            app.chat.account_login = Some("me".to_owned());
            let generation = irc_attempt(&mut app);
            let (socket, mut server) = crate::http::ws::test_loopback().await;
            app.complete_chat_connect(generation, Some(Box::new(socket)));
            app.handle_chat_text(":tmi.twitch.tv 001 me :Welcome");

            let greeting = sent_lines(&mut app, &mut server).await;
            assert_eq!(greeting[..2], ["PASS oauth:token", "NICK me"]);
            let now = Instant::now();
            app.chat_sync_joins(now);
            assert_eq!(
                sent_lines(&mut app, &mut server).await,
                ["JOIN #nas", "JOIN #sunny"]
            );
            app.handle_chat_text(":me!me@me.tmi.twitch.tv JOIN #nas");
            let due = now + CHAT_JOIN_TIMEOUT;
            assert_eq!(app.chat_deadline(), Some(due), "the loop wakes for it");

            app.chat_sync_joins(due);
            assert_eq!(
                sent_lines(&mut app, &mut server).await,
                ["PART #sunny", "JOIN #sunny"]
            );
            assert_eq!(
                app.chat.socket.open().expect("open").state.joined[1].retry_at,
                due + CHAT_JOIN_TIMEOUT * 2
            );

            app.handle_chat_text("@id=m1;user-id=7 :a!a@a.tmi.twitch.tv PRIVMSG #sunny :hi");
            assert_eq!(app.chat.rooms[&2].status, ChatRoomStatus::Joined);
            assert!(app.chat_deadline().expect("quiet check") > due + CHAT_JOIN_TIMEOUT * 2);
        });
    }

    #[test]
    fn a_renamed_channels_room_is_joined_under_the_new_login() {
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
            app.chat.account_login = Some("me".to_owned());
            let generation = irc_attempt(&mut app);
            let (socket, mut server) = crate::http::ws::test_loopback().await;
            app.complete_chat_connect(generation, Some(Box::new(socket)));
            app.handle_chat_text(":tmi.twitch.tv 001 me :Welcome");
            let greeting = sent_lines(&mut app, &mut server).await;
            assert_eq!(greeting[..2], ["PASS oauth:token", "NICK me"]);
            app.chat_sync_joins(Instant::now());
            assert_eq!(sent_lines(&mut app, &mut server).await, ["JOIN #nas"]);
            app.handle_chat_text(":me!me@me.tmi.twitch.tv JOIN #nas");

            app.config.channels[0].login = "nas2".to_owned();
            // The room's id says whose line it is, whatever the login.
            app.handle_chat_text(
                "@id=m1;room-id=1;user-id=7 :a!a@a.tmi.twitch.tv PRIVMSG #nas2 :hi",
            );
            assert_eq!(app.chat.rooms[&1].ring.len(), 1);

            app.chat_sync_joins(Instant::now());
            assert_eq!(
                sent_lines(&mut app, &mut server).await,
                ["PART #nas", "JOIN #nas2"]
            );
            assert_eq!(app.chat.rooms[&1].status, ChatRoomStatus::Joining);
            app.handle_chat_text(":me!me@me.tmi.twitch.tv JOIN #nas2");
            assert_eq!(app.chat.rooms[&1].status, ChatRoomStatus::Joined);
        });
    }
}
