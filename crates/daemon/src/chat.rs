//! Chat: rooms over Twitch IRC (WebSocket), harness-owned like Hermes —
//! `App.chat` is the state, handlers are `impl App` blocks here, and the app
//! loop arms one more read beside the Hermes ones. See `notes/chat.md`.
//!
//! The daemon owns the joins (the UI owns the wall and sends its desired
//! set); message rows are published as `Update::ChatRow` keyed by
//! `(channel, id)`, so an enrich republish or a deletion replaces in place.
use std::num::NonZeroU64;
use std::time::Duration;
use std::time::Instant;

use history::Event;
use siphon_shared::few::FewMap;
use siphon_shared::riffle::ChatRoomStatus;
use siphon_shared::riffle::MessageId;
use siphon_shared::riffle::OwnStanding;
use siphon_shared::riffle::RpcError;
use sonic_rs::JsonValueTrait as _;

use crate::app::App;
use crate::link::Link;
use crate::own_emotes::OwnEmotes;
use crate::query::Auth;
mod address;
mod art;
mod blocks;
pub mod bttv;
pub mod cosmetics;
pub mod emote;
pub mod events;
pub mod history;
pub mod image;
pub mod irc;
mod join;
mod lines;
mod live;
mod message;
pub mod outbox;
pub mod past;
mod pins;
pub mod poll;
mod predictions;
mod preload;
mod redemptions;
mod room;
mod rooms;
mod send;
mod sets;
mod socket;
mod standing;
pub mod twitch_art;
mod value;
mod view;

pub use join::Joined;
pub use live::Sharer;
pub use sets::SetAnswer;
pub use sets::SetKey;

pub use self::message::ChatMsg;
use self::room::Room;
use self::send::SendGate;
use self::socket::Irc;

/// The chat subsystem's state, owned by `App` as one field.
pub struct ChatState {
    art: art::Art,
    blocks: blocks::Blocks,
    cosmetics: cosmetics::Cosmetics,
    /// The IRC socket.
    pub socket: Link<Irc>,
    /// Desired rooms only, by channel id.
    pub rooms: FewMap<u64, Room>,
    /// Pictures of listed emotes to download before somebody uses them.
    preload: preload::Preload,
    /// The global third-party sets, loaded once for every room.
    pub globals: emote::GlobalEmotes,
    /// Whether the global sets have been asked for.
    globals_requested: bool,
    /// Emote set loads that are running or have to be tried again.
    set_loads: sets::SetLoads,
    /// The signed-in account's login (the IRC `NICK`), from `config.account`.
    pub account_login: Option<String>,
    /// The signed-in account's user id, for `own` flags.
    pub account_id: Option<NonZeroU64>,
    /// Outbound spacing + queue for `PRIVMSG` sends.
    pub send_gate: SendGate,
    /// Chatters' 7TV personal emote sets (sender-scoped resolution).
    pub personal: emote::PersonalEmotes,
    /// The 7TV `EventAPI` socket.
    pub events: Link<events::Session>,
    /// The BTTV live-updates socket and its queued lookups.
    pub bttv: bttv::ChatBttv,
    sharers: live::Sharers,
}

impl ChatState {
    pub fn new(account_login: Option<String>, account_id: Option<NonZeroU64>) -> Self {
        Self {
            art: art::Art::new(),
            blocks: blocks::Blocks::default(),
            cosmetics: cosmetics::Cosmetics::default(),
            socket: Link::new(Duration::from_secs(15)),
            rooms: FewMap::new(),
            preload: preload::Preload::default(),
            globals: emote::GlobalEmotes::default(),
            globals_requested: false,
            set_loads: sets::SetLoads::default(),
            account_login,
            account_id,
            send_gate: SendGate::default(),
            personal: emote::PersonalEmotes::new(account_id),
            events: Link::new(Duration::from_secs(60)),
            bttv: bttv::ChatBttv::new(),
            sharers: live::Sharers::default(),
        }
    }
}

impl App {
    /// Whether chat is signed in: a TV access token and an account to `NICK`
    /// as. Without them it can only be read.
    pub(crate) const fn chat_ready(&self) -> bool {
        self.login_state.access.is_some() && self.chat.account_login.is_some()
    }

    /// Called on every loop pass: keeps each chat socket in step with the open
    /// rooms and its deadlines, and retries failed emote set loads.
    pub(crate) fn chat_maintain(&mut self) {
        self.chat_irc_maintain();
        self.chat_events_maintain();
        self.chat_bttv_maintain();
        if self.third_party_wanted() {
            self.retry_set_loads(Instant::now());
        }
    }

    /// Whether the third-party providers have anything to serve.
    const fn third_party_wanted(&self) -> bool {
        self.config.chat_third_party_emotes && !self.chat.rooms.is_empty()
    }

    /// When [`Self::chat_maintain`] next has something to do.
    pub(crate) fn chat_deadline(&self) -> Option<Instant> {
        let irc = &self.chat.socket;
        let bttv = &self.chat.bttv;
        let joins = irc.open().into_iter().flat_map(|open| {
            let joins = self.unanswered_joins(open);
            joins.map(|join| join.retry_at)
        });
        // Only a welcomed socket can flush queued sends.
        let sends = [self.chat.send_gate.next_due(), self.answer_deadline()];
        let sends = sends.into_iter().flatten().chain(joins);
        let irc = irc
            .deadline()
            .into_iter()
            .chain(sends.filter(|_| irc.welcomed()))
            .filter(|_| !self.chat.rooms.is_empty());
        let broadcast = bttv.next_broadcast().filter(|_| bttv.socket.welcomed());
        let third_party = [
            self.chat.events.deadline(),
            bttv.socket.deadline(),
            broadcast,
            self.chat.set_loads.next_retry(),
        ];
        let third_party = third_party
            .into_iter()
            .flatten()
            .filter(|_| self.third_party_wanted());
        irc.chain(third_party).min()
    }

    /// A sign-in landed: adopt the login, and reconnect the socket so the
    /// new token is the one `PASS` carries.
    pub(crate) fn chat_on_login(&mut self) {
        self.chat.account_login = self
            .config
            .account
            .as_ref()
            .map(|account| account.login.clone());
        self.chat.account_id = self
            .config
            .account
            .as_ref()
            .and_then(|account| NonZeroU64::new(account.user_id));
        self.chat.personal.own = self.chat.account_id;
        self.chat.socket.shut();
        self.lose_answers();
        let rooms = self.joined_rooms();
        for &channel in &rooms {
            if let Some(room) = self.chat.rooms.get_mut(&channel) {
                room.status = ChatRoomStatus::Joining;
            }
            self.publish_room_state(channel);
        }
        // Rooms that existed while signed out had no token to fetch their
        // history with; ask again now.
        if self.login_state.access.is_some() {
            for &channel in &rooms {
                self.start_join_query(channel);
            }
        }
        self.read_blocks();
        // Our own 7TV personal emote set (if the account has one) is public:
        // fetch it once rather than waiting for an entitlement event that
        // only a 7TV extension presence would trigger.
        self.discover_own_seven_tv_personal();
        // Our own BTTV personal emotes come from a `lookup_user` broadcast.
        if self.config.chat_third_party_emotes
            && let Some(owner) = self.chat.account_id
        {
            for channel in self.room_ids() {
                self.chat.bttv.request_lookup(channel, owner);
            }
        }
    }

    /// Sign-out teardown: the socket closes, rooms are joined again without an account.
    pub(crate) fn chat_on_logout(&mut self) {
        self.chat.socket.shut();
        if let Some(account_id) = self.chat.account_id {
            self.chat.personal.remove_owner(account_id.get());
        }
        self.chat.account_login = None;
        self.chat.account_id = None;
        self.own_emotes = OwnEmotes::default();
        self.chat.personal.own = None;
        // Queued sends belong to the signed-out session: drop them rather
        // than flush them on some later sign-in.
        self.chat.send_gate = SendGate::default();
        self.chat.bttv.reset_lookups();
        for channel in self.room_ids() {
            let mut bet_cleared = false;
            if let Some(room) = self.chat.rooms.get_mut(&channel) {
                if !matches!(room.status, ChatRoomStatus::Failed(_)) {
                    room.status = ChatRoomStatus::Joining;
                }
                room.ring.clear();
                room.messages.clear();
                room.outbox.clear();
                // Pins, predictions and polls come from public Hermes topics
                // and unauthenticated snapshots, so they stay visible while
                // signed out; only the own bet and votes belong to the
                // signed-out session.
                if let Some(prediction) = room.prediction.as_mut() {
                    // One that Twitch had not answered goes too.
                    prediction.your_bet = None;
                    bet_cleared = true;
                }
                room.own_mod = false;
                room.own_vip = false;
                room.standing = OwnStanding::default();
                room.own_look = None;
                room.own_ban = None;
                room.followed.clear();
            }
            // Its rows are gone, so it starts over.
            self.record(|| Event::Closed(channel));
            self.record(|| Event::Opened(channel));
            self.record_around(channel);
            self.publish_room_state(channel);
            self.forget_poll_votes(channel);
            if bet_cleared {
                self.publish_prediction(channel);
            }
        }
    }

    /// The signed-in TV identity, which every mutation needs.
    fn chat_mutation_auth(&mut self) -> Result<Auth, RpcError> {
        self.auth()
            .ok_or_else(|| RpcError::BadRequest("chat needs a sign-in first".to_owned()))
    }
}

/// Runs one mutation and says why Twitch refused it, if it did.
async fn change(
    client: &crate::http::Client,
    auth: &Auth,
    field: &str,
    body: &sonic_rs::Value,
) -> Result<(), String> {
    let data = auth.change(client, body).await;
    let data = data.map_err(|error| error.about(field))?;
    let answer = &data[field];
    if answer.is_null() {
        return Err(format!("{field} was refused"));
    }
    let error = &answer["error"];
    if error.is_null() {
        return Ok(());
    }
    let code = error["code"].as_str().unwrap_or("refused");
    Err(format!("{field}: {code}"))
}

#[cfg(test)]
pub mod tests {
    use siphon_shared::riffle::ChatKind;
    use siphon_shared::riffle::ChatUserView;
    use siphon_shared::riffle::SendAs;

    use super::message::pinned_user;
    use super::*;
    use crate::link::Step;
    use crate::utils::Generation;

    pub fn has_badge(user: &ChatUserView, set: &str) -> bool {
        user.badges.iter().any(|badge| badge.set == set)
    }

    /// Starts a connect attempt without connecting.
    #[cfg(not(miri))]
    pub fn irc_attempt(app: &mut App) -> Generation {
        let Step::Connect(generation) = app.chat.socket.step(true, Instant::now()) else {
            panic!("an attempt is due");
        };
        generation
    }

    /// The lines the client has queued, one per frame. They are all short.
    #[cfg(not(miri))]
    pub async fn sent_lines(app: &mut App, server: &mut compio::net::TcpStream) -> Vec<String> {
        use compio::io::AsyncRead as _;

        let open = app.chat.socket.open_mut().expect("open");
        open.socket.flush().await;
        let sent = server.read(Vec::with_capacity(4096)).await;
        let compio::buf::BufResult(read, bytes) = sent;
        let mut bytes = &bytes[..read.expect("read")];
        let mut lines = Vec::new();
        while let [_, len, a, b, c, d, rest @ ..] = bytes {
            let (payload, next) = rest.split_at(usize::from(len & 0x7F));
            let mask = [a, b, c, d];
            let line = payload.iter().zip(mask.iter().cycle());
            lines.push(line.map(|(byte, mask)| char::from(byte ^ **mask)).collect());
            bytes = next;
        }
        lines
    }

    /// An app that is in the chat of `nas`, with the other end of its socket.
    #[cfg(not(miri))]
    pub async fn chatting() -> (App, compio::net::TcpStream) {
        let mut app = crate::app::tests::app();
        app.config.chat_third_party_emotes = false;
        app.config.channels.push(siphon_shared::riffle::Channel {
            login: "nas".to_owned(),
            id: 1,
            ..Default::default()
        });
        app.chat.rooms.insert(1, Room::new(ChatRoomStatus::Joined));
        let generation = irc_attempt(&mut app);
        let (socket, server) = crate::http::ws::test_loopback().await;
        app.complete_chat_connect(generation, Some(Box::new(socket)));
        app.handle_chat_text(":tmi.twitch.tv 001 me :Welcome");
        app.chat_sync_joins(Instant::now());
        (app, server)
    }

    /// Signs the account in, with the right to chat.
    pub fn may_send(app: &mut App) {
        app.login_state.access = Some("token".to_owned());
        app.login_state.scopes = vec!["chat:edit".to_owned()];
        app.chat.account_login = Some("me".to_owned());
        app.chat.account_id = NonZeroU64::new(9);
    }

    pub fn message(id: MessageId, sent_at_ms: i64, text: &str) -> ChatMsg {
        let sender = pinned_user(&sonic_rs::json!({ "id": "1", "login": "a" }), Vec::new());
        ChatMsg::plain(id, sender, sent_at_ms, ChatKind::Normal, text.to_owned())
    }

    /// An ordinary message, to nobody.
    #[cfg(not(miri))]
    pub const PLAIN: SendAs = SendAs::Chat { reply_to: None };
}
