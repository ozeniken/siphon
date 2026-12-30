//! Chat: rooms over Twitch IRC (WebSocket), harness-owned like Hermes —
//! `App.chat` is the state, handlers are `impl App` blocks here, and the app
//! loop arms one more read beside the Hermes ones. See `notes/chat.md`.
//!
//! The daemon owns the joins (the UI owns the wall and sends its desired
//! set); message rows are published as `Update::ChatRow` keyed by
//! `(channel, id)`, so an enrich republish or a deletion replaces in place.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::collections::HashSet;
use std::collections::VecDeque;
use std::iter;
use std::num::NonZeroU16;
use std::num::NonZeroU32;
use std::num::NonZeroU64;
use std::rc::Rc;
use std::time::Duration;
use std::time::Instant;

use emote::Provider;
use image::ImageKey;
use image::TwitchEmoteId;
use link::Link;
use link::Open;
use siphon_shared::riffle::AutomaticReward;
use siphon_shared::riffle::BetResult;
use siphon_shared::riffle::ChatBadge;
use siphon_shared::riffle::ChatColor;
use siphon_shared::riffle::ChatKind;
use siphon_shared::riffle::ChatMessageView;
use siphon_shared::riffle::ChatRoomStatus;
use siphon_shared::riffle::ChatRoomView;
use siphon_shared::riffle::ChatRow;
use siphon_shared::riffle::ChatSegment;
use siphon_shared::riffle::ChatUserView;
use siphon_shared::riffle::Delivery;
use siphon_shared::riffle::EmoteSource;
use siphon_shared::riffle::FollowersOnly;
use siphon_shared::riffle::HypeTrainView;
use siphon_shared::riffle::IdentityView;
use siphon_shared::riffle::MessageEffect;
use siphon_shared::riffle::MessageId;
use siphon_shared::riffle::ModeratedUser;
use siphon_shared::riffle::ModerationAction;
use siphon_shared::riffle::ModerationView;
use siphon_shared::riffle::OwnBan;
use siphon_shared::riffle::OwnStanding;
use siphon_shared::riffle::PinnedChatView;
use siphon_shared::riffle::PollView;
use siphon_shared::riffle::PredictionStatus;
use siphon_shared::riffle::PredictionView;
use siphon_shared::riffle::RaidView;
use siphon_shared::riffle::RedemptionView;
use siphon_shared::riffle::ReplyRef;
use siphon_shared::riffle::Response;
use siphon_shared::riffle::RewardId;
use siphon_shared::riffle::RoomModes;
use siphon_shared::riffle::RpcError;
use siphon_shared::riffle::SendAs;
use siphon_shared::riffle::SharedSource;
use siphon_shared::riffle::Update;
use siphon_shared::riffle::YourBet;
use siphon_shared::riffle::parse_uuid;
use sonic_rs::JsonContainerTrait as _;
use sonic_rs::JsonValueTrait as _;

use crate::app::App;
use crate::app::JobDone;
use crate::chat::outbox::Via;
use crate::constants::CHAT_JOIN_TIMEOUT;
use crate::constants::CHAT_JOIN_TIMEOUT_MAX;
use crate::constants::CHAT_RING_CAP;
use crate::constants::CHAT_ROOM_LIMIT;
use crate::constants::CHAT_SNAPSHOT_RECENT;
use crate::constants::CHAT_WELCOME_TIMEOUT;
use crate::constants::MAX_MESSAGE_CHARS;
use crate::http::ws::WsStream;
use crate::picture::PictureCache;
use crate::spending::Bet;
use crate::utils::Generation;
use crate::utils::NanoId;

mod address;
mod blocks;
pub mod bttv;
pub mod cosmetics;
pub mod emote;
pub mod events;
pub mod irc;
mod join;
pub use join::Joined;
mod link;
mod live;
pub mod outbox;
mod preload;
mod sets;
mod standing;
pub use sets::SetAnswer;
pub use sets::SetKey;
pub mod image;
pub mod twitch_art;

/// The emote image cache: downloaded once under `emotes/img/`, served by
/// content id like avatars.
pub static EMOTE_CACHE: PictureCache = PictureCache::new("emotes/img");

/// The chat endpoint to connect to. `SIPHON_CHAT_URL` points the daemon at
/// servermock (or any stand-in), like `SIPHON_HERMES_URL` for Hermes.
pub fn url() -> String {
    std::env::var("SIPHON_CHAT_URL").unwrap_or_else(|_| crate::constants::CHAT_URL.to_owned())
}

/// The chat subsystem's state, owned by `App` as one field.
pub struct ChatState {
    /// Whether the global badges and cheermotes are loaded or loading.
    art_requested: bool,
    blocks: blocks::Blocks,
    cosmetics: cosmetics::Cosmetics,
    /// The pictures behind an Emote Party message.
    party: [ImageKey; 5],
    /// The IRC socket.
    pub socket: Link<Irc>,
    /// Desired rooms only, by channel id.
    pub rooms: HashMap<u64, Room>,
    /// Each connection's desired set (slot index -> channel ids).
    pub conn_rooms: HashMap<usize, HashSet<u64>>,
    /// The content id and size of each picture, once downloaded.
    pub images: HashMap<ImageKey, emote::CachedImage>,
    /// Image downloads in flight, and whether anything on screen waits for
    /// one.
    pub images_pending: HashMap<ImageKey, bool>,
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
}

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
    fn next_due(&self) -> Option<Instant> {
        self.queue.front()?;
        Some(
            self.last
                .map_or_else(Instant::now, |at| at + crate::constants::CHAT_SEND_SPACING),
        )
    }
}

impl ChatState {
    pub fn new(account_login: Option<String>, account_id: Option<NonZeroU64>) -> Self {
        Self {
            art_requested: false,
            blocks: blocks::Blocks::default(),
            cosmetics: cosmetics::Cosmetics::default(),
            party: party_pictures(),
            socket: Link::new(Duration::from_secs(15)),
            rooms: HashMap::new(),
            conn_rooms: HashMap::new(),
            images: HashMap::new(),
            images_pending: HashMap::new(),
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
        }
    }

    /// The union of every connection's desired set.
    fn desired(&self) -> HashSet<u64> {
        self.conn_rooms.values().flatten().copied().collect()
    }
}

/// The protocol state of one live IRC socket.
#[derive(Default)]
pub struct Irc {
    /// `001` arrived, so `JOIN`s may go out.
    welcomed: bool,
    /// Rooms a `JOIN` has been sent for on this socket.
    joined: HashMap<u64, Join>,
}

/// The last `JOIN` sent for a room.
struct Join {
    /// The login it named: a channel removed from the config still has to be
    /// parted.
    login: String,
    /// The unanswered ones before it.
    unanswered: u32,
    /// When to send another, if the room is still joining by then.
    retry_at: Instant,
}

impl Join {
    fn new(login: String, unanswered: u32, now: Instant) -> Self {
        let wait = CHAT_JOIN_TIMEOUT
            .saturating_mul(1 << unanswered.min(10))
            .min(CHAT_JOIN_TIMEOUT_MAX);
        Self {
            login,
            unanswered,
            retry_at: now + wait,
        }
    }
}

/// The name, color and badges Twitch shows on our own messages in one room.
#[derive(Debug, Clone)]
struct OwnLook {
    display_name: Option<String>,
    color: Option<ChatColor>,
    badges: Vec<ChatBadge>,
}

/// One room's daemon-side state. `ChatMsg` keeps the raw text and Twitch
/// ranges verbatim so a late-arriving emote set can re-segment the ring.
pub struct Room {
    pub status: ChatRoomStatus,
    pub ring: VecDeque<RingRow>,
    pub messages: HashMap<MessageId, ChatMsg>,
    pub modes: RoomModes,
    /// Own role in this room, from `USERSTATE` (pin-menu gating).
    pub own_mod: bool,
    pub own_vip: bool,
    standing: OwnStanding,
    /// When Twitch was last asked for it.
    standing_asked: Instant,
    /// The text last sent here, as Twitch got it.
    last_sent: String,
    outbox: outbox::Outbox,
    /// How our own messages look here, from `USERSTATE`: Twitch never sends
    /// them back to us.
    own_look: Option<OwnLook>,
    own_ban: Option<OwnBan>,
    /// The other channels in this room's shared chat, by name.
    shared_with: Vec<String>,
    /// The first messages of the threads followed here.
    followed: HashSet<MessageId>,
    pinned: Option<Pin>,
    /// The title and price of the custom rewards redeemed with a message here,
    /// by their id.
    redeemed: HashMap<u128, (String, u64)>,
    pub prediction: Option<PredictionView>,
    pub poll: Option<PollView>,
    raid: Option<RaidView>,
    train: Option<HypeTrainView>,
    moved: Moved,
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
struct Moved {
    pin: bool,
    prediction: bool,
    poll: bool,
    train: bool,
    shared: bool,
    own_ban: bool,
}

/// A room's pinned message. It is rendered when it is published, since its
/// pictures may land later.
#[derive(Debug, Clone)]
pub struct Pin {
    id: String,
    message: ChatMsg,
    by_display_name: String,
    ends_at_ms: Option<i64>,
}

impl Room {
    fn new(status: ChatRoomStatus) -> Self {
        Self {
            status,
            ring: VecDeque::new(),
            messages: HashMap::new(),
            modes: RoomModes::default(),
            own_mod: false,
            own_vip: false,
            standing: OwnStanding::default(),
            standing_asked: Instant::now(),
            last_sent: String::new(),
            outbox: outbox::Outbox::default(),
            own_look: None,
            own_ban: None,
            shared_with: Vec::new(),
            followed: HashSet::new(),
            pinned: None,
            redeemed: HashMap::new(),
            prediction: None,
            poll: None,
            raid: None,
            train: None,
            moved: Moved::default(),
            emotes: emote::RoomEmotes::default(),
        }
    }

    fn followed_list(&self) -> Vec<MessageId> {
        let mut followed: Vec<MessageId> = self.followed.iter().cloned().collect();
        followed.sort_unstable();
        followed
    }

    /// Adds a message at the end of the ring, or replaces it in place.
    fn insert(&mut self, msg: ChatMsg) {
        if !self.messages.contains_key(&msg.id) {
            self.ring.push_back(RingRow::Message(msg.id.clone()));
        }
        self.messages.insert(msg.id.clone(), msg);
        self.evict();
    }

    /// A message has another name from now on. Its row stays where it is.
    fn rename(&mut self, from: &MessageId, to: &MessageId) {
        for row in &mut self.ring {
            if matches!(row, RingRow::Message(id) if id == from) {
                *row = RingRow::Message(to.clone());
            }
        }
    }

    /// Adds a row that is not a message at the end of the ring.
    fn push(&mut self, row: RingRow) {
        self.ring.push_back(row);
        self.evict();
    }

    /// The messages in the ring, oldest first.
    fn ring_messages(&self) -> impl Iterator<Item = &ChatMsg> {
        self.ring.iter().filter_map(|row| match row {
            RingRow::Message(id) => self.messages.get(id),
            RingRow::Moderation(_) | RingRow::Redemption(_) => None,
        })
    }

    fn redemptions(&self) -> impl Iterator<Item = &RedemptionView> {
        self.ring.iter().filter_map(|row| match row {
            RingRow::Redemption(redemption) => Some(&**redemption),
            RingRow::Message(_) | RingRow::Moderation(_) => None,
        })
    }

    fn row_at_ms(&self, row: &RingRow) -> i64 {
        match row {
            RingRow::Message(id) => self.messages[id].sent_at_ms,
            RingRow::Moderation(moderation) => moderation.at_ms,
            RingRow::Redemption(redemption) => redemption.at_ms,
        }
    }

    /// What a reply to this message quotes. The target is the direct parent's
    /// room-local id: never a thread root, never one Twitch has not named, and
    /// never a shared-chat `source-id`.
    fn reply_to(&self, parent_id: &MessageId) -> Result<ReplyRef, RpcError> {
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

    /// Adds a message from the history where its time puts it.
    fn insert_past(&mut self, msg: ChatMsg) {
        // Our own messages stand in the ring without Twitch's id.
        let echoed = |own: &ChatMsg| {
            own.id.is_local()
                && own.sender.id == msg.sender.id
                && same_words(&own.text, &msg.text)
                && own.sent_at_ms.abs_diff(msg.sent_at_ms) < 30_000
        };
        if self.messages.contains_key(&msg.id) || self.messages.values().any(echoed) {
            return;
        }
        let at = self
            .ring
            .iter()
            .rposition(|row| self.row_at_ms(row) <= msg.sent_at_ms)
            .map_or(0, |before| before + 1);
        self.ring.insert(at, RingRow::Message(msg.id.clone()));
        self.messages.insert(msg.id.clone(), msg);
        self.evict();
    }

    fn evict(&mut self) {
        while self.ring.len() > CHAT_RING_CAP {
            if let Some(RingRow::Message(evicted)) = self.ring.pop_front() {
                self.messages.remove(&evicted);
            }
        }
    }
}

/// The daemon-internal form of one message.
#[derive(Debug, Clone)]
pub struct ChatMsg {
    pub id: MessageId,
    pub sender: ChatUserView,
    pub sent_at_ms: i64,
    pub kind: ChatKind,
    pub text: String,
    /// Twitch emote ranges as `(byte_start, byte_end, emote_id)`.
    pub twitch: Vec<(usize, usize, TwitchEmoteId)>,
    pub reply: Option<ReplyRef>,
    pub bits: Option<u32>,
    pub first_msg: bool,
    pub deleted: bool,
    pub delivery: Delivery,
    pub source: Option<SharedSource>,
}

impl ChatMsg {
    /// The badge and cheermote pictures this message draws.
    fn art<'a>(
        &'a self,
        room: &'a emote::RoomEmotes,
        global: &'a emote::GlobalEmotes,
        party: &'a [ImageKey],
    ) -> impl Iterator<Item = &'a ImageKey> {
        let badges = self.sender.badges.iter().filter_map(|badge| {
            twitch_art::badge(&room.twitch, &global.twitch, &badge.set, &badge.version)
                .map(|badge| &badge.image)
        });
        let cheers = self
            .bits
            .is_some()
            .then(|| self.text.split_whitespace())
            .into_iter()
            .flatten()
            .filter_map(|token| {
                twitch_art::cheer(&room.twitch, &global.twitch, token).map(|(image, _)| image)
            });
        let falling = match &self.kind {
            ChatKind::Effect {
                effect: MessageEffect::EmoteParty,
                ..
            } => party,
            _ => &[],
        };
        badges.chain(cheers).chain(falling)
    }

    /// The big picture of the emote the chatter paid to enlarge, and its code.
    fn giant(&self) -> Option<(ImageKey, &str)> {
        let (start, end, id) = self
            .twitch
            .last()
            .filter(|_| self.kind == ChatKind::GiantEmote)?;
        Some((ImageKey::giant(id), self.text.get(*start..*end)?))
    }

    /// A message with nothing but what every kind of row has.
    const fn plain(
        id: MessageId,
        sender: ChatUserView,
        sent_at_ms: i64,
        kind: ChatKind,
        text: String,
    ) -> Self {
        Self {
            id,
            sender,
            sent_at_ms,
            kind,
            text,
            twitch: Vec::new(),
            reply: None,
            bits: None,
            first_msg: false,
            deleted: false,
            delivery: Delivery::Sent,
            source: None,
        }
    }
}

/// Reads a cached emote picture's size from its header, unless the file or its
/// format cannot be read.
async fn measure_emote(id: u128) -> emote::CachedImage {
    let bytes = match EMOTE_CACHE.path_for(id) {
        Some(path) => compio::fs::read(path).await.ok(),
        None => None,
    };
    let size = bytes
        .as_deref()
        .and_then(crate::picture::dimensions)
        .and_then(|(width, height)| Some((NonZeroU16::new(width)?, NonZeroU16::new(height)?)));
    emote::CachedImage { id, size }
}

impl App {
    /// Whether chat is signed in: a TV access token and an account to `NICK`
    /// as. Without them it can only be read.
    pub(crate) const fn chat_ready(&self) -> bool {
        self.login_state.access.is_some() && self.chat.account_login.is_some()
    }

    /// One channel's login, from the config or the tracked detail.
    fn room_login(&self, channel: u64) -> Option<&str> {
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

    /// The room whose `JOIN` named `#login` on this socket.
    fn joined_as(&self, login: &str) -> Option<u64> {
        let login = login.trim_start_matches('#');
        let joined = &self.chat.socket.open()?.state.joined;
        joined
            .iter()
            .find(|(_, join)| join.login.eq_ignore_ascii_case(login))
            .map(|(&channel, _)| channel)
    }

    /// The snapshot's chat rooms: every desired room, recent ring last 100.
    pub(crate) fn chat_snapshot_rooms(&self) -> Vec<ChatRoomView> {
        let mut rooms: Vec<ChatRoomView> = Vec::with_capacity(self.chat.rooms.len());
        for (&channel, room) in &self.chat.rooms {
            let recent: Vec<ChatRow> = room
                .ring
                .iter()
                .skip(room.ring.len().saturating_sub(CHAT_SNAPSHOT_RECENT))
                .filter_map(|row| self.row_view(channel, room, row))
                .collect();
            rooms.push(ChatRoomView {
                channel,
                status: room.status.clone(),
                room_state: room.modes,
                own_mod: room.own_mod,
                own_vip: room.own_vip,
                own_standing: room.standing,
                own_ban: room.own_ban,
                shared_with: room.shared_with.clone(),
                followed: room.followed_list(),
                points_icon: self.points_icon(room),
                pinned: self.pin_view(channel, room),
                prediction: self.shown_prediction(room),
                poll: room.poll.clone(),
                raid: room.raid.clone(),
                train: room.train.clone(),
                recent,
            });
        }
        rooms.sort_by_key(|view| view.channel);
        rooms
    }

    fn row_view(&self, channel: u64, room: &Room, row: &RingRow) -> Option<ChatRow> {
        Some(match row {
            RingRow::Message(id) => {
                ChatRow::Message(self.view_of(channel, room, room.messages.get(id)?))
            }
            RingRow::Moderation(moderation) => {
                ChatRow::Moderation(self.moderation_view(moderation))
            }
            RingRow::Redemption(redemption) => {
                ChatRow::Redemption(self.redemption_view(redemption))
            }
        })
    }

    /// One redemption as the UI draws it.
    fn redemption_view(&self, redemption: &RedemptionView) -> RedemptionView {
        let mut view = redemption.clone();
        self.dress(&mut view.user);
        view.user.blocked = self.is_blocked(view.channel, view.user.id);
        view
    }

    /// Publishes the redemptions of the chatters that `of` picks.
    fn republish_redemptions(&self, of: impl Fn(NonZeroU64) -> bool) {
        for room in self.chat.rooms.values() {
            for redemption in room.redemptions() {
                if redemption.user.id.is_some_and(&of) {
                    let view = self.redemption_view(redemption);
                    self.bus
                        .publish(Update::ChatRow(Box::new(ChatRow::Redemption(view))));
                }
            }
        }
    }

    /// One message as the UI draws it, with the pictures that have landed so
    /// far.
    fn view_of(&self, channel: u64, room: &Room, msg: &ChatMsg) -> ChatMessageView {
        let images = &self.chat.images;
        let global = &self.chat.globals;
        let mut sender = msg.sender.clone();
        for badge in &mut sender.badges {
            let Some(art) = twitch_art::badge(
                &room.emotes.twitch,
                &global.twitch,
                &badge.set,
                &badge.version,
            ) else {
                continue;
            };
            badge.image = images.get(&art.image).map(|image| image.id);
            badge.title.clone_from(&art.title);
        }
        let mut segments = emote::build_segments(
            &msg.text,
            &msg.twitch,
            msg.reply
                .as_ref()
                .map(|reply| reply.sender_display_name.as_str()),
            images,
            &room.emotes,
            global,
            msg.sender
                .id
                .and_then(|id| self.chat.personal.for_owner(id.get())),
            self.config.chat_third_party_emotes,
        );
        if msg.bits.is_some() {
            segments =
                twitch_art::apply_cheers(segments, &room.emotes.twitch, &global.twitch, images);
        }
        if let Some((key, code)) = msg.giant() {
            enlarge(&mut segments, code, images.get(&key));
        }
        let mut kind = msg.kind.clone();
        if let ChatKind::Effect {
            effect: MessageEffect::EmoteParty,
            falling,
        } = &mut kind
        {
            *falling = self
                .chat
                .party
                .iter()
                .filter_map(|key| Some(images.get(key)?.id))
                .collect();
        }
        if let ChatKind::Redeemed {
            reward,
            title,
            cost,
        } = &mut kind
        {
            let seen = match reward {
                RewardId::Custom(id) => room.redeemed.get(id),
                RewardId::Automatic(_) => None,
            };
            (*title, *cost) = seen.map_or_else(
                || self.reward_label(channel, *reward),
                |(title, cost)| (Some(title.clone()), Some(*cost)),
            );
        }
        self.dress(&mut sender);
        sender.blocked = self.is_blocked(channel, sender.id);
        let mut reply = msg.reply.clone();
        if let Some(reply) = &mut reply {
            reply.sender_blocked = self.is_blocked(channel, reply.sender);
        }
        ChatMessageView {
            channel,
            id: msg.id.clone(),
            sender,
            sent_at_ms: msg.sent_at_ms,
            kind,
            text: msg.text.clone(),
            segments,
            reply,
            bits: msg.bits,
            first_msg: msg.first_msg,
            deleted: msg.deleted,
            delivery: msg.delivery,
            source: msg.source.clone(),
            mention: self.is_mention(room, msg),
        }
    }

    /// Whether a message is for the signed-in account.
    fn is_mention(&self, room: &Room, msg: &ChatMsg) -> bool {
        let Some(login) = self.chat.account_login.as_deref() else {
            return false;
        };
        // A row without a sender is not a message.
        if msg.sender.id.is_none() || msg.sender.id == self.chat.account_id {
            return false;
        }
        msg.text
            .split(|c: char| !c.is_alphanumeric() && c != '_')
            .any(|word| word.eq_ignore_ascii_case(login))
            || msg.reply.as_ref().is_some_and(|reply| {
                (reply.sender.is_some() && reply.sender == self.chat.account_id)
                    || room.followed.contains(reply.root())
            })
    }

    /// The room's pin card. The room's own copy of the message says more than
    /// the pin's does: badges, emotes, whether it was deleted.
    fn pin_view(&self, channel: u64, room: &Room) -> Option<PinnedChatView> {
        let pin = room.pinned.as_ref()?;
        let msg = room.messages.get(&pin.message.id).unwrap_or(&pin.message);
        Some(PinnedChatView {
            pin_id: pin.id.clone(),
            message: self.view_of(channel, room, msg),
            pinned_by_display_name: pin.by_display_name.clone(),
            ends_at_ms: pin.ends_at_ms,
        })
    }

    /// Hands `found` each picture a message draws, until it returns
    /// true.
    fn draws(&self, room: &Room, msg: &ChatMsg, mut found: impl FnMut(&ImageKey) -> bool) -> bool {
        msg.twitch
            .iter()
            .any(|(_, _, id)| found(&ImageKey::TwitchEmote(id.clone())))
            || msg.giant().is_some_and(|(key, _)| found(&key))
            || msg
                .art(&room.emotes, &self.chat.globals, &self.chat.party)
                .any(&mut found)
            || (self.config.chat_third_party_emotes && {
                let owner = msg.sender.id;
                let personal = owner.and_then(|id| self.chat.personal.for_owner(id.get()));
                msg.text.split_whitespace().any(|token| {
                    emote::resolve_third_party(token, &room.emotes, &self.chat.globals, personal)
                        .is_some_and(|def| found(&def.image))
                })
            })
    }

    /// Requests every picture a message of this room draws.
    fn kick_message_images(&mut self, channel: u64, msg: &ChatMsg) {
        let Some(room) = self.chat.rooms.get(&channel) else {
            return;
        };
        let mut images: Vec<ImageKey> = Vec::new();
        self.draws(room, msg, |image| {
            images.push(image.clone());
            false
        });
        for image in &images {
            self.kick_emote_image(image);
        }
    }

    fn room_ids(&self) -> Vec<u64> {
        self.chat.rooms.keys().copied().collect()
    }

    /// Publishes one message of the room, and the pin card when it shows it.
    fn publish_chat_message(&self, channel: u64, id: &MessageId) {
        let Some(room) = self.chat.rooms.get(&channel) else {
            return;
        };
        let Some(msg) = room.messages.get(id) else {
            return;
        };
        self.bus.publish(Update::ChatRow(Box::new(ChatRow::Message(
            self.view_of(channel, room, msg),
        ))));
        if room
            .pinned
            .as_ref()
            .is_some_and(|pin| pin.message.id == *id)
        {
            self.publish_pinned(channel);
        }
    }

    /// The channel's own points icon, once downloaded.
    fn points_icon(&self, room: &Room) -> Option<u128> {
        let icon = room.emotes.twitch.points_icon.as_ref()?;
        self.chat.images.get(icon).map(|image| image.id)
    }

    fn publish_room_state(&self, channel: u64) {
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
            shared_with: room.shared_with.clone(),
            followed: room.followed_list(),
            points_icon: self.points_icon(room),
        });
    }

    /// Sets one connection's desired rooms. Rooms gaining their first
    /// watcher are created (and their join-side tasks started); rooms losing
    /// their last watcher are parted and dropped.
    pub(crate) async fn handle_chat_set_rooms(&mut self, conn_id: usize, channels: &[u64]) {
        let before = self.chat.desired();
        let wanted: HashSet<u64> = channels.iter().copied().collect();
        if wanted.is_empty() {
            self.chat.conn_rooms.remove(&conn_id);
        } else {
            self.chat.conn_rooms.insert(conn_id, wanted);
        }
        let after = self.chat.desired();
        // Sorted so the room-limit cut is deterministic.
        let mut gained: Vec<u64> = after.difference(&before).copied().collect();
        gained.sort_unstable();
        if !gained.is_empty() {
            self.read_blocks();
        }
        for (index, channel) in gained.iter().enumerate() {
            if self.room_login(*channel).is_none() {
                tracing::info!(target: "chat", "room {channel} has no known login, not joining");
                continue;
            }
            let over_limit = after.len() > CHAT_ROOM_LIMIT && index >= CHAT_ROOM_LIMIT;
            let status = if over_limit {
                tracing::info!(target: "chat", "room {channel} is past the {CHAT_ROOM_LIMIT}-room limit");
                ChatRoomStatus::Failed("chat room limit".to_owned())
            } else {
                ChatRoomStatus::Joining
            };
            self.chat.rooms.insert(*channel, Room::new(status));
            self.publish_room_state(*channel);
            if !over_limit {
                self.load_global_art();
            }
            if self.config.chat_third_party_emotes && !over_limit {
                self.start_room_emote_loads(*channel);
            }
            if !over_limit {
                self.register_topic(crate::hermes::Topic::PinnedChatUpdates(*channel))
                    .await;
                self.register_topic(crate::hermes::Topic::PredictionsChannel(*channel))
                    .await;
                self.register_topic(crate::hermes::Topic::Polls(*channel))
                    .await;
                self.register_topic(crate::hermes::Topic::PointsChannel(*channel))
                    .await;
                self.register_topic(crate::hermes::Topic::Raid(*channel))
                    .await;
                self.register_topic(crate::hermes::Topic::HypeTrain(*channel))
                    .await;
                self.register_topic(crate::hermes::Topic::SharedChat(*channel))
                    .await;
                if let Some(topic) = self.held_topic(*channel) {
                    self.register_topic(topic).await;
                }
                self.start_join_query(*channel);
                self.spawn_points_context(*channel);
            }
        }
        let mut lost: Vec<u64> = before.difference(&after).copied().collect();
        lost.sort_unstable();
        for channel in lost {
            self.chat_drop_room(channel);
        }
    }

    /// Drops one connection's desired set (its slot is going away).
    pub(crate) fn chat_conn_closed(&mut self, conn_id: usize) {
        let Some(wanted) = self.chat.conn_rooms.remove(&conn_id) else {
            return;
        };
        let still = self.chat.desired();
        for channel in wanted {
            if !still.contains(&channel) {
                self.chat_drop_room(channel);
            }
        }
    }

    /// What tells of the account's own messages that `AutoMod` holds in a room.
    fn held_topic(&self, channel: u64) -> Option<crate::hermes::Topic> {
        let account = self.chat.account_id?.get();
        Some(crate::hermes::Topic::HeldMessages { account, channel })
    }

    /// Drops a room's state. The next maintain pass parts it.
    fn chat_drop_room(&mut self, channel: u64) {
        if self.chat.rooms.remove(&channel).is_some() {
            self.chat.set_loads.forget_room(channel);
            self.unregister_topic(crate::hermes::Topic::PinnedChatUpdates(channel));
            self.unregister_topic(crate::hermes::Topic::PredictionsChannel(channel));
            self.unregister_topic(crate::hermes::Topic::Polls(channel));
            self.unregister_topic(crate::hermes::Topic::PointsChannel(channel));
            self.unregister_topic(crate::hermes::Topic::Raid(channel));
            self.unregister_topic(crate::hermes::Topic::HypeTrain(channel));
            self.unregister_topic(crate::hermes::Topic::SharedChat(channel));
            if let Some(topic) = self.held_topic(channel) {
                self.unregister_topic(topic);
            }
        }
    }

    /// Called on every loop pass: keeps each chat socket in step with the open
    /// rooms and its deadlines, and retries failed emote set loads.
    pub(crate) async fn chat_maintain(&mut self) {
        self.chat_irc_maintain().await;
        self.chat_events_maintain().await;
        self.chat_bttv_maintain().await;
        self.ask_standings(Instant::now());
        if self.third_party_wanted() {
            self.retry_set_loads(Instant::now());
        }
    }

    /// Whether the third-party providers have anything to serve.
    fn third_party_wanted(&self) -> bool {
        self.config.chat_third_party_emotes && !self.chat.rooms.is_empty()
    }

    /// When [`Self::chat_maintain`] next has something to do.
    pub(crate) fn chat_deadline(&self) -> Option<Instant> {
        let irc = !self.chat.rooms.is_empty();
        let third_party = self.third_party_wanted();
        let irc = irc.then(|| match self.chat.socket.open() {
            Some(open) if !open.state.welcomed => Some(open.since + CHAT_WELCOME_TIMEOUT),
            // Only a live socket can flush queued sends.
            Some(open) => iter::once(open.check_at())
                .chain(self.chat.send_gate.next_due())
                .chain(self.answer_deadline())
                .chain(self.unanswered_joins(open).map(|(_, join)| join.retry_at))
                .min(),
            None => self.chat.socket.retry_at(),
        });
        let events = third_party.then(|| {
            let open = self.chat.events.open();
            open.map(Open::deadline)
                .or_else(|| self.chat.events.retry_at())
        });
        let bttv = third_party.then(|| {
            let bttv = &self.chat.bttv;
            bttv.socket.open().map_or_else(
                || bttv.socket.retry_at(),
                |open| {
                    iter::once(open.check_at())
                        .chain(bttv.next_broadcast())
                        .min()
                },
            )
        });
        let sets = third_party.then(|| self.chat.set_loads.next_retry());
        [irc, events, bttv, sets]
            .into_iter()
            .flatten()
            .flatten()
            .chain(self.standing_deadline())
            .min()
    }

    async fn chat_irc_maintain(&mut self) {
        let now = Instant::now();
        if self.chat.rooms.is_empty() {
            if !self.chat.socket.is_down() {
                self.chat.socket.shut().await;
            }
            return;
        }
        if let Some(generation) = self.chat.socket.begin(now) {
            self.start_chat_connect(generation);
            return;
        }
        let Some(open) = self.chat.socket.open_mut() else {
            return;
        };
        if !open.state.welcomed {
            if now >= open.since + CHAT_WELCOME_TIMEOUT {
                self.chat_disconnect("chat-no-welcome").await;
            }
            return;
        }
        if open.dead(now) {
            self.chat_disconnect("chat-idle").await;
            return;
        }
        self.expire_answers(now);
        let Some(open) = self.chat.socket.open_mut() else {
            return;
        };
        // Twitch pings only every few minutes, so a quiet room looks like a
        // dead connection until something asks for an answer.
        if open.take_ping(now) && !self.chat_send_line("PING :siphon").await {
            return;
        }
        self.chat_sync_joins(now).await;
        self.chat_flush_sends().await;
    }

    /// Sends one IRC line. False when that failed, which drops the socket.
    async fn chat_send_line(&mut self, line: &str) -> bool {
        let Some(socket) = self.chat.socket.socket_mut() else {
            return false;
        };
        let Err(error) = socket.send_text(line).await else {
            return true;
        };
        tracing::info!(target: "chat", "send failed: {error}");
        self.chat_disconnect("chat-send-failed").await;
        false
    }

    /// The `JOIN`s Twitch has not answered yet.
    fn unanswered_joins<'a>(
        &'a self,
        open: &'a Open<Irc>,
    ) -> impl Iterator<Item = (u64, &'a Join)> {
        open.state
            .joined
            .iter()
            .map(|(&channel, join)| (channel, join))
            .filter(|(channel, _)| {
                self.chat
                    .rooms
                    .get(channel)
                    .is_some_and(|room| room.status == ChatRoomStatus::Joining)
            })
    }

    /// The joined rooms whose channel has another login by now.
    fn renamed_joins(&self, open: &Open<Irc>) -> Vec<u64> {
        let renamed = |(&channel, join): (&u64, &Join)| {
            let login = self.room_login(channel)?;
            (self.chat.rooms.contains_key(&channel) && login != join.login).then_some(channel)
        };
        open.state.joined.iter().filter_map(renamed).collect()
    }

    /// Sends the `PART`s and `JOIN`s that bring the live socket to the open
    /// rooms. A renamed channel's room is left for the new one. A room whose
    /// `JOIN` went unanswered is parted and joined again: Twitch may ignore
    /// a second `JOIN` for a room it thinks we are in.
    async fn chat_sync_joins(&mut self, now: Instant) {
        let Some(open) = self.chat.socket.open() else {
            return;
        };
        let renamed = self.renamed_joins(open);
        let overdue: BTreeMap<u64, (String, u32)> = self
            .unanswered_joins(open)
            .filter(|(_, join)| now >= join.retry_at)
            .map(|(channel, join)| (channel, (join.login.clone(), join.unanswered + 1)))
            .collect();
        let parts: BTreeMap<u64, String> = open
            .state
            .joined
            .iter()
            .filter(|(channel, _)| {
                !self.chat.rooms.contains_key(channel)
                    || overdue.contains_key(channel)
                    || renamed.contains(channel)
            })
            .map(|(&channel, join)| (channel, join.login.clone()))
            .collect();
        let mut joins: BTreeMap<u64, (String, u32)> = self
            .chat
            .rooms
            .iter()
            .filter(|(channel, room)| {
                !open.state.joined.contains_key(channel)
                    && !matches!(room.status, ChatRoomStatus::Failed(_))
            })
            .map(|(&channel, _)| channel)
            .chain(renamed.iter().copied())
            .filter_map(|channel| Some((channel, (self.room_login(channel)?.to_owned(), 0))))
            .collect();
        for (channel, (login, unanswered)) in overdue {
            tracing::info!(target: "chat", "JOIN #{login} unanswered ({unanswered}); joining again");
            joins.entry(channel).or_insert((login, unanswered));
        }
        for channel in renamed {
            tracing::info!(target: "chat", "room {channel} has another login; joining it again");
            // Joining again, so that an unanswered `JOIN` is noticed.
            if let Some(room) = self.chat.rooms.get_mut(&channel) {
                room.status = ChatRoomStatus::Joining;
            }
            self.publish_room_state(channel);
        }
        for (channel, login) in parts {
            if !self.chat_send_line(&format!("PART #{login}")).await {
                return;
            }
            if let Some(open) = self.chat.socket.open_mut() {
                open.state.joined.remove(&channel);
            }
        }
        for (channel, (login, unanswered)) in joins {
            if !self.chat_send_line(&format!("JOIN #{login}")).await {
                return;
            }
            if let Some(open) = self.chat.socket.open_mut() {
                let join = Join::new(login, unanswered, now);
                open.state.joined.insert(channel, join);
            }
        }
    }

    /// Starts one IRC connect: handshake, then `PASS`/`NICK`/`CAP REQ` on
    /// the live socket (inside the job, so a slow greeting never stalls the
    /// loop's read arm).
    fn start_chat_connect(&self, generation: Generation) {
        let login = self
            .login_state
            .access
            .as_ref()
            .zip(self.chat.account_login.as_ref())
            .map(|(token, nick)| [format!("PASS oauth:{token}"), format!("NICK {nick}")]);
        // Twitch lets anyone read under a name of this shape.
        let login = login
            .into_iter()
            .flatten()
            .chain(
                (!self.chat_ready())
                    .then(|| format!("NICK justinfan{}", rand::random_range(10_000..100_000))),
            )
            .chain(iter::once(
                "CAP REQ :twitch.tv/commands twitch.tv/tags".to_owned(),
            ));
        let endpoint = url();
        self.spawn_job(async move {
            tracing::info!(target: "chat", "connecting to {endpoint}");
            let greet = async {
                let mut socket = WsStream::connect(&endpoint).await?;
                for line in login {
                    socket.send_text(&line).await?;
                }
                Ok::<_, crate::http::Error>(socket)
            };
            let socket = greet
                .await
                .inspect_err(|error| tracing::info!(target: "chat", "connect failed: {error}"))
                .ok();
            JobDone::ChatConnectFinished(generation, socket.map(Box::new))
        });
    }

    /// Applies a finished connect attempt.
    pub(crate) fn complete_chat_connect(
        &mut self,
        generation: Generation,
        socket: Option<Box<WsStream>>,
    ) {
        let landed = self.chat.socket.land(generation, socket, Irc::default());
        if landed.is_some() {
            tracing::info!(target: "chat", "connected, waiting for 001");
        }
    }

    /// Drops the chat socket and backs off; joined rooms fall back to
    /// `Joining` (they rejoin on the next welcome).
    pub(crate) async fn chat_disconnect(&mut self, cause: &'static str) {
        tracing::info!(target: "chat", cause, "chat disconnect");
        self.chat.socket.drop_and_retry().await;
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

    /// Asks again for every room's pin, poll, prediction and history: events
    /// about them were lost.
    pub(crate) fn chat_requery_rooms(&mut self) {
        for channel in self.room_ids() {
            self.start_join_query(channel);
        }
        self.read_blocks();
    }

    /// A sign-in landed: adopt the login, and reconnect the socket so the
    /// new token is the one `PASS` carries.
    pub(crate) async fn chat_on_login(&mut self) {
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
        self.chat.socket.shut().await;
        self.lose_answers();
        let rooms: Vec<u64> = self
            .chat
            .rooms
            .iter()
            .filter(|(_, room)| !matches!(room.status, ChatRoomStatus::Failed(_)))
            .map(|(&channel, _)| channel)
            .collect();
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
        // Own bets, timeouts and bans ride OAuth-gated user topics.
        if let Some(account_id) = self.chat.account_id.map(NonZeroU64::get) {
            self.register_topic(crate::hermes::Topic::PredictionsUser(account_id))
                .await;
            self.register_topic(crate::hermes::Topic::ChatUser(account_id))
                .await;
            for channel in rooms {
                if let Some(topic) = self.held_topic(channel) {
                    self.register_topic(topic).await;
                }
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
    pub(crate) async fn chat_on_logout(&mut self) {
        self.chat.socket.shut().await;
        for channel in self.room_ids() {
            if let Some(topic) = self.held_topic(channel) {
                self.unregister_topic(topic);
            }
        }
        if let Some(account_id) = self.chat.account_id.map(NonZeroU64::get) {
            self.unregister_topic(crate::hermes::Topic::PredictionsUser(account_id));
            self.unregister_topic(crate::hermes::Topic::ChatUser(account_id));
            self.chat.personal.remove_owner(account_id);
        }
        self.chat.account_login = None;
        self.chat.account_id = None;
        self.own_emotes.clear();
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
                // signed out; only the own bet belongs to the signed-out
                // session.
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
            self.publish_room_state(channel);
            if bet_cleared {
                self.publish_prediction(channel);
            }
        }
    }

    /// Kicks one emote image download (deduped against the landed map and
    /// the in-flight set).
    pub(crate) fn kick_emote_image(&mut self, image: &ImageKey) {
        if self.chat.images.contains_key(image)
            || self
                .chat
                .images_pending
                .insert(image.clone(), true)
                .is_some()
        {
            return;
        }
        self.fetch_image(image);
    }

    fn fetch_image(&self, image: &ImageKey) {
        let client = Rc::clone(&self.client);
        let image = image.clone();
        self.spawn_job(async move {
            let cap = siphon_shared::riffle::MAX_EMOTE_IMAGE;
            let image_url = image.to_string();
            let mut cached = EMOTE_CACHE.ensure(&client, &image_url, cap).await;
            if cached.is_none()
                && let Some(still) = emote::still_url(&image_url)
            {
                cached = EMOTE_CACHE.ensure(&client, &still, cap).await;
            }
            let cached = match cached {
                Some(id) => Some(measure_emote(id).await),
                None => None,
            };
            JobDone::EmoteImageCached(image, cached)
        });
    }

    /// An emote image landed: record it and republish every ring message
    /// that references it, so the text fallback becomes the image segment.
    pub(crate) fn on_emote_image_cached(
        &mut self,
        key: &ImageKey,
        cached: Option<emote::CachedImage>,
    ) {
        let awaited = self.chat.images_pending.remove(key) == Some(true);
        if let Some(image) = cached {
            self.chat.images.insert(key.clone(), image);
        }
        self.on_preloaded(key);
        self.on_reward_picture(key);
        self.on_identity_picture(key);
        self.on_cheer_picture(key);
        self.on_own_emote_picture(key);
        if !awaited || cached.is_none() {
            return;
        }
        for (&channel, room) in &self.chat.rooms {
            if room.emotes.twitch.points_icon.as_ref() == Some(key) {
                self.publish_room_state(channel);
            }
            for msg in room.ring_messages() {
                if self.shows(room, msg, key) {
                    self.publish_chat_message(channel, &msg.id);
                }
            }
            if let Some(pin) = &room.pinned
                && !room.messages.contains_key(&pin.message.id)
                && self.shows(room, &pin.message, key)
            {
                self.publish_pinned(channel);
            }
        }
        self.republish_redemptions(|user| self.chat.cosmetics.wears(user.get(), key));
    }

    /// Whether a message, its sender's paint and badge included, shows
    /// `image`.
    fn shows(&self, room: &Room, msg: &ChatMsg, image: &ImageKey) -> bool {
        msg.sender
            .id
            .is_some_and(|user| self.chat.cosmetics.wears(user.get(), image))
            || self.draws(room, msg, |own| own == image)
    }

    /// Loads Twitch's global badges and cheermotes once; a room's own come
    /// with its join query. The third-party switch leaves them alone.
    #[allow(
        clippy::large_futures,
        reason = "a cold set-loading job; the future is awaited once in a detached job"
    )]
    fn load_global_art(&mut self) {
        if !self.chat.art_requested {
            self.chat.art_requested = true;
            let client = Rc::clone(&self.client);
            self.spawn_job(async move {
                JobDone::ChatGlobalArtLoaded(twitch_art::load_global(&client).await.map(Box::new))
            });
        }
    }

    /// The global badges and cheermotes landed. Failing, the next room to join
    /// asks again.
    pub(crate) fn on_global_art_loaded(&mut self, art: Option<Box<twitch_art::TwitchArt>>) {
        match art {
            Some(art) => self.on_chat_art_loaded(None, *art),
            None => self.chat.art_requested = false,
        }
    }

    /// Badges and cheermotes landed, global (`None`) or one room's.
    pub(crate) fn on_chat_art_loaded(&mut self, channel: Option<u64>, art: twitch_art::TwitchArt) {
        let channels: Vec<u64> = if let Some(channel) = channel {
            let Some(room) = self.chat.rooms.get_mut(&channel) else {
                return;
            };
            room.emotes.twitch = art;
            vec![channel]
        } else {
            self.chat.globals.twitch = art;
            self.room_ids()
        };
        for channel in channels {
            let icon = self
                .chat
                .rooms
                .get(&channel)
                .and_then(|room| room.emotes.twitch.points_icon.clone());
            if let Some(icon) = icon {
                self.kick_emote_image(&icon);
                self.publish_room_state(channel);
            }
            self.republish_room_messages(channel, None);
        }
    }

    /// Requests the pictures a room's messages draw and republishes them, so
    /// that what has landed since is drawn. `only_sender` restricts it to one
    /// chatter's messages (personal set changes).
    fn republish_room_messages(&mut self, channel: u64, only_sender: Option<u64>) {
        if !self.config.chat_third_party_emotes && only_sender.is_some() {
            return;
        }
        let Some(room) = self.chat.rooms.get(&channel) else {
            return;
        };
        let of_sender = |msg: &ChatMsg| {
            only_sender.is_none_or(|owner| msg.sender.id.is_some_and(|id| id.get() == owner))
        };
        // The pin's message has often left the room, or was never in it.
        let pin = room.pinned.as_ref().map(|pin| &pin.message);
        let pin = pin.filter(|msg| of_sender(msg) && !room.messages.contains_key(&msg.id));
        let mut images: HashSet<ImageKey> = HashSet::new();
        let mut ids: Vec<MessageId> = Vec::new();
        for msg in room.ring_messages() {
            if of_sender(msg) {
                ids.push(msg.id.clone());
                self.draws(room, msg, |image| {
                    images.insert(image.clone());
                    false
                });
            }
        }
        if let Some(msg) = pin {
            self.draws(room, msg, |image| {
                images.insert(image.clone());
                false
            });
        }
        let pin = pin.is_some();
        for image in &images {
            self.kick_emote_image(image);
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
    fn republish_owner_messages(&mut self, owner: u64) {
        for channel in self.room_ids() {
            self.republish_room_messages(channel, Some(owner));
        }
    }

    /// The third-party toggle moved (config already updated by the caller):
    /// turning on starts the loads; either way the rings re-segment.
    pub(crate) fn chat_third_party_toggled(&mut self, on: bool) {
        if on {
            self.ensure_global_emotes();
            self.discover_own_seven_tv_personal();
            for channel in self.room_ids() {
                self.start_room_emote_loads(channel);
            }
            // Chatters on screen were not looked up while it was off.
            let senders: HashSet<NonZeroU64> = self
                .chat
                .rooms
                .values()
                .flat_map(|room| room.messages.values())
                .filter_map(|msg| msg.sender.id)
                .chain(
                    self.chat
                        .rooms
                        .values()
                        .flat_map(Room::redemptions)
                        .filter_map(|redemption| redemption.user.id),
                )
                .collect();
            for sender in senders {
                self.want_cosmetic(sender);
            }
        } else {
            self.chat.set_loads.clear();
            self.chat.globals_requested = false;
        }
        for channel in self.room_ids() {
            self.publish_emotes_changed(channel);
            self.republish_room_messages(channel, None);
        }
    }

    /// Gives a chatter the effects FFZ grants their login, if it grants any.
    fn note_ffz_supporter(&mut self, chatter: &ChatUserView) {
        let Some(owner) = chatter.id.map(NonZeroU64::get) else {
            return;
        };
        if self.chat.personal.has_ffz_personal(owner) {
            return;
        }
        let Some(map) = self.chat.globals.ffz_supporters.get(&chatter.login) else {
            return;
        };
        let map = map.clone();
        if self.config.chat_third_party_emotes {
            for def in map.values() {
                self.kick_emote_image(&def.image);
            }
        }
        self.chat.personal.set_ffz_personal(owner, map);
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
        self.kick_message_images(channel, &msg);
        self.insert_chat_msg(channel, msg);
        self.publish_chat_message(channel, &id);
    }

    /// Inserts one message into a room ring (evicting past the cap).
    fn insert_chat_msg(&mut self, channel: u64, msg: ChatMsg) {
        self.note_ffz_supporter(&msg.sender);
        if let Some(sender) = msg.sender.id {
            self.want_cosmetic(sender);
        }
        if let Some(room) = self.chat.rooms.get_mut(&channel) {
            room.insert(msg);
        }
    }

    /// Whether the current token was granted `chat:edit` (sending needs it;
    /// a token minted before it existed must be told to log in again).
    pub(crate) fn chat_can_send(&self) -> bool {
        self.login_state
            .scopes
            .iter()
            .any(|scope| scope == "chat:edit")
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
            room.followed.insert(thread);
        } else {
            room.followed.remove(&thread);
        }
        self.publish_room_state(channel);
        Ok(Response::Ack)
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
            && room.followed.insert(reply.root().clone())
        {
            self.publish_room_state(channel);
        }
        self.kick_message_images(channel, &own);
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
        let query = format!(
            "mutation {{ sendPinnedChatMessage(input: {{channelID: {}, messageText: {}}}) {{ __typename }} }}",
            gql_quote(&channel.to_string()),
            gql_quote(text),
        );
        let auth = self.chat_mutation_auth()?;
        self.spawn_pin_mutation(channel, auth, "sendPinnedChatMessage", query);
        Ok(Response::Ack)
    }

    /// A message of the signed-in account, as it looks in this room.
    fn own_message(&self, room: &Room, nonce: u128, kind: ChatKind, text: String) -> ChatMsg {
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
    async fn chat_flush_sends(&mut self) {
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
        self.chat_send_line(&send.line).await;
    }

    fn publish_pinned(&self, channel: u64) {
        let pinned = self
            .chat
            .rooms
            .get(&channel)
            .and_then(|room| self.pin_view(channel, room));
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
                self.kick_message_images(channel, &pin.message);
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

    /// The signed-in TV identity for chat's GQL calls, when there is one.
    /// Snapshot reads work without it (web client id, no Authorization);
    /// only mutations and the own-bet snapshot need the TV token.
    fn chat_gql_auth(&mut self) -> Option<ChatGqlAuth> {
        let access = self.login_state.access.clone()?;
        let device_id = self.ensure_device_id();
        let session_id = self.ensure_session_id();
        Some(ChatGqlAuth {
            access,
            device_id,
            session_id,
        })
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
        for msg in history {
            room.insert_past(msg);
        }
        self.republish_room_messages(channel, None);
    }

    /// The pin as the join query found it.
    fn on_chat_pin_snapshot(&mut self, channel: u64, pin: Option<Pin>) {
        if let Some(pin) = &pin {
            self.kick_message_images(channel, &pin.message);
        }
        if let Some(room) = self.chat.rooms.get_mut(&channel)
            && !room.moved.pin
            && (room.pinned.is_some() || pin.is_some())
        {
            room.pinned = pin;
            self.publish_pinned(channel);
        }
    }

    /// The signed-in TV identity, which every mutation needs.
    fn chat_mutation_auth(&mut self) -> Result<ChatGqlAuth, RpcError> {
        self.chat_gql_auth()
            .ok_or_else(|| RpcError::BadRequest("chat needs a sign-in first".to_owned()))
    }

    /// Runs one pin mutation job. The result lands as `JobDone` so the
    /// loop stays the only place state changes.
    fn spawn_pin_mutation(
        &self,
        channel: u64,
        auth: ChatGqlAuth,
        field: &'static str,
        query: String,
    ) {
        let client = Rc::clone(&self.client);
        self.spawn_job(async move {
            let result = run_gql_mutation(&client, &auth, field, &query).await;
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
        let duration = pin_duration(duration_secs)?;
        if !self.chat.rooms.contains_key(&channel) {
            return Err(RpcError::BadRequest("not in that chat room".to_owned()));
        }
        let query = format!(
            "mutation {{ pinChatMessage(input: {{channelID: {}, messageID: {}, type: MOD{duration}}}) {{ __typename }} }}",
            gql_quote(&channel.to_string()),
            gql_quote(&message_id.to_string()),
        );
        self.spawn_pin_mutation(channel, auth, "pinChatMessage", query);
        Ok(Response::Ack)
    }

    /// Re-times the room's current pin.
    pub(crate) fn handle_chat_pin_set_duration(
        &mut self,
        channel: u64,
        duration_secs: Option<u32>,
    ) -> Result<Response, RpcError> {
        let auth = self.chat_mutation_auth()?;
        let duration = pin_duration(duration_secs)?;
        let pin_id = self.current_pin_id(channel)?;
        let query = format!(
            "mutation {{ updatePinnedChatMessage(input: {{id: {}{duration}}}) {{ __typename }} }}",
            gql_quote(&pin_id),
        );
        self.spawn_pin_mutation(channel, auth, "updatePinnedChatMessage", query);
        Ok(Response::Ack)
    }

    /// Unpins the room's current pinned message.
    pub(crate) fn handle_chat_unpin(&mut self, channel: u64) -> Result<Response, RpcError> {
        let auth = self.chat_mutation_auth()?;
        let pin_id = self.current_pin_id(channel)?;
        let query = format!(
            "mutation {{ unpinChatMessage(input: {{id: {}, reason: UNPIN}}) {{ __typename }} }}",
            gql_quote(&pin_id),
        );
        self.spawn_pin_mutation(channel, auth, "unpinChatMessage", query);
        Ok(Response::Ack)
    }

    /// The channel's prediction with the bets Twitch has yet to answer.
    fn shown_prediction(&self, room: &Room) -> Option<PredictionView> {
        let mut prediction = room.prediction.clone()?;
        self.watchpoints.spending.put_bets_on(&mut prediction);
        Some(prediction)
    }

    pub(crate) fn publish_prediction(&self, channel: u64) {
        let room = self.chat.rooms.get(&channel);
        let prediction = room.and_then(|room| self.shown_prediction(room));
        self.bus.publish(Update::ChatPrediction {
            channel,
            prediction,
        });
    }

    fn publish_poll(&self, channel: u64) {
        let poll = self
            .chat
            .rooms
            .get(&channel)
            .and_then(|room| room.poll.clone());
        self.bus.publish(Update::ChatPoll { channel, poll });
    }

    /// One Hermes prediction-channel payload: whole-object upsert, keeping
    /// the own bet the user topic merged in.
    pub(crate) fn on_prediction_event(&mut self, channel: u64, pubsub: &sonic_rs::Value) {
        let Some(mut view) = prediction_from_value(&pubsub["data"]["event"]) else {
            return;
        };
        if let Some(room) = self.chat.rooms.get_mut(&channel) {
            if let Some(existing) = &room.prediction
                && existing.id == view.id
            {
                view.your_bet.clone_from(&existing.your_bet);
            }
            room.prediction = Some(view);
            room.moved.prediction = true;
        }
        self.publish_prediction(channel);
    }

    /// One own-bet payload (`predictions-user-v1`): merge into the room's
    /// current prediction when it is the same event.
    pub(crate) fn on_prediction_user(&mut self, pubsub: &sonic_rs::Value) {
        use sonic_rs::JsonValueTrait as _;

        let prediction = &pubsub["data"]["prediction"];
        let Some(channel) = prediction["channel_id"]
            .as_str()
            .and_then(|text| text.parse::<u64>().ok())
            .or_else(|| prediction["channel_id"].as_u64())
        else {
            return;
        };
        let Some(event_id) = prediction["event_id"].as_str() else {
            return;
        };
        let result = &prediction["result"];
        let bet = YourBet {
            outcome_id: prediction["outcome_id"]
                .as_str()
                .unwrap_or_default()
                .to_owned(),
            points: prediction["points"].as_u64().unwrap_or(0),
            points_won: result["points_won"].as_u64(),
            result: result["type"].as_str().and_then(bet_result),
        };
        let changed = if let Some(room) = self.chat.rooms.get_mut(&channel)
            && room
                .prediction
                .as_ref()
                .is_some_and(|current| current.id == event_id)
        {
            if let Some(current) = room.prediction.as_mut() {
                current.your_bet = Some(bet);
            }
            self.watchpoints.spending.prediction_has_one(event_id);
            true
        } else {
            false
        };
        if changed {
            self.publish_prediction(channel);
        }
    }

    /// One Hermes channel-points payload; only redemptions make a chat row.
    pub(crate) fn on_redemption(&mut self, channel: u64, pubsub: &sonic_rs::Value) {
        if let Some((reward, label)) = redeemed_with_message(pubsub) {
            // The message itself comes over IRC, before or after this.
            if let Some(room) = self.chat.rooms.get_mut(&channel)
                && room.redeemed.insert(reward, label.clone()) != Some(label)
            {
                self.republish_redeemed(channel);
            }
            return;
        }
        let Some(redemption) = redemption_from_hermes(channel, pubsub) else {
            return;
        };
        if let Some(user) = redemption.user.id {
            self.want_cosmetic(user);
        }
        let Some(room) = self.chat.rooms.get_mut(&channel) else {
            return;
        };
        // Hermes can send one twice.
        if room.redemptions().any(|known| known.id == redemption.id) {
            return;
        }
        room.push(RingRow::Redemption(Box::new(redemption.clone())));
        let view = self.redemption_view(&redemption);
        self.bus
            .publish(Update::ChatRow(Box::new(ChatRow::Redemption(view))));
    }

    /// Publishes the messages sent with a reward again: what is known of the
    /// rewards changed.
    pub(crate) fn republish_redeemed(&self, channel: u64) {
        let Some(room) = self.chat.rooms.get(&channel) else {
            return;
        };
        let redeemed: Vec<MessageId> = room
            .ring_messages()
            .filter(|msg| matches!(msg.kind, ChatKind::Redeemed { .. }))
            .map(|msg| msg.id.clone())
            .collect();
        for id in redeemed {
            self.publish_chat_message(channel, &id);
        }
    }

    /// One Hermes poll payload: whole-object upsert (display-only in v1).
    pub(crate) fn on_poll_event(&mut self, channel: u64, pubsub: &sonic_rs::Value) {
        let view = poll_from_value(&pubsub["poll"])
            .or_else(|| poll_from_value(&pubsub["data"]["poll"]))
            .or_else(|| poll_from_value(pubsub));
        let Some(view) = view else {
            return;
        };
        if let Some(room) = self.chat.rooms.get_mut(&channel) {
            room.poll = Some(view);
            room.moved.poll = true;
        }
        self.publish_poll(channel);
    }

    /// The poll as the join query found it.
    fn on_chat_poll_snapshot(&mut self, channel: u64, poll: Option<PollView>) {
        if let Some(room) = self.chat.rooms.get_mut(&channel)
            && !room.moved.poll
            && room.poll != poll
        {
            room.poll = poll;
            self.publish_poll(channel);
        }
    }

    /// Reads the channel's prediction again after a bet, for the bet itself.
    pub(crate) fn start_prediction_snapshot(&mut self, channel: u64) {
        let auth = self.chat_gql_auth();
        let client = Rc::clone(&self.client);
        self.spawn_job(async move {
            let prediction = fetch_prediction_snapshot(&client, auth.as_ref(), channel).await;
            JobDone::ChatPredictionSnapshot(channel, prediction)
        });
    }

    /// The prediction as the join query found it.
    fn on_chat_prediction_found(&mut self, channel: u64, mut found: Option<PredictionView>) {
        let Some(room) = self.chat.rooms.get_mut(&channel) else {
            return;
        };
        let known = room.prediction.as_ref();
        // The query lists running predictions only, and a result stays up.
        let result_up = found.is_none()
            && known.is_some_and(|known| {
                matches!(
                    known.status,
                    PredictionStatus::Resolved | PredictionStatus::Canceled
                )
            });
        if room.moved.prediction || result_up {
            self.on_chat_prediction_snapshot(channel, found.map(Box::new));
            return;
        }
        if let (Some(found), Some(known)) = (&mut found, known)
            && found.id == known.id
            && found.your_bet.is_none()
        {
            found.your_bet.clone_from(&known.your_bet);
        }
        if room.prediction != found {
            room.prediction = found;
            self.publish_prediction(channel);
        }
    }

    /// A prediction snapshot landed: adopt it unless Hermes already moved
    /// a prediction into the room.
    pub(crate) fn on_chat_prediction_snapshot(
        &mut self,
        channel: u64,
        prediction: Option<Box<PredictionView>>,
    ) {
        let Some(prediction) = prediction else {
            return;
        };
        let changed = if let Some(room) = self.chat.rooms.get_mut(&channel) {
            match room.prediction.as_mut() {
                None => {
                    room.prediction = Some(*prediction);
                    true
                }
                // Post-bet refresh: Hermes carries the live totals, but the
                // snapshot is where `self.prediction` lives, so merge the
                // own bet into the same prediction.
                Some(existing) if existing.id == prediction.id => {
                    if prediction.your_bet.is_some() && existing.your_bet != prediction.your_bet {
                        existing.your_bet.clone_from(&prediction.your_bet);
                        true
                    } else {
                        false
                    }
                }
                Some(_) => false,
            }
        } else {
            false
        };
        if changed {
            self.publish_prediction(channel);
        }
    }

    /// Places a channel-points bet (`makePrediction` on the TV identity;
    /// live-probed 2026-12-15). The user topic confirms it afterwards.
    pub(crate) fn handle_prediction_bet(
        &mut self,
        channel: u64,
        prediction_id: &str,
        outcome_id: &str,
        points: u64,
    ) -> Result<Response, RpcError> {
        let auth = self.chat_mutation_auth()?;
        if points == 0 {
            return Err(RpcError::BadRequest(
                "bet must be over zero points".to_owned(),
            ));
        }
        let live = self
            .chat
            .rooms
            .get(&channel)
            .and_then(|room| room.prediction.as_ref())
            .is_some_and(|prediction| {
                prediction.id == prediction_id && prediction.status == PredictionStatus::Active
            });
        if !live {
            return Err(RpcError::BadRequest(
                "that prediction is not accepting bets".to_owned(),
            ));
        }
        let transaction = rand::random::<u128>();
        let transaction_id = format!("{}-{}", NanoId::random(), NanoId::random());
        let query = format!(
            "mutation {{ makePrediction(input: {{eventID: {}, outcomeID: {}, points: {points}, transactionID: {}}}) {{ __typename error }} }}",
            gql_quote(prediction_id),
            gql_quote(outcome_id),
            gql_quote(&transaction_id),
        );
        let client = Rc::clone(&self.client);
        self.spawn_job(async move {
            let result = run_gql_mutation(&client, &auth, "makePrediction", &query)
                .await
                .map_err(|error| bet_refusal(&error).map_or(error, str::to_owned));
            JobDone::ChatPredictionBetDone(channel, transaction, result)
        });
        let bet = Bet {
            prediction: prediction_id.to_owned(),
            outcome: outcome_id.to_owned(),
            points,
        };
        self.spend(channel, transaction, points, Some(bet));
        Ok(Response::Ack)
    }

    /// Connects/reconnects the BTTV live-updates socket and keeps its joins
    /// in step with the open rooms.
    async fn chat_bttv_maintain(&mut self) {
        let now = Instant::now();
        if !self.third_party_wanted() {
            if !self.chat.bttv.socket.is_down() {
                self.chat.bttv.socket.shut().await;
            }
            return;
        }
        if let Some(generation) = self.chat.bttv.socket.begin(now) {
            let connect = connect_updates("BTTV live updates", bttv::url());
            self.spawn_job(
                async move { JobDone::ChatBttvConnectFinished(generation, connect.await) },
            );
            return;
        }
        let Some(open) = self.chat.bttv.socket.open_mut() else {
            return;
        };
        if open.dead(now) {
            self.chat_bttv_disconnect("bttv-idle").await;
            return;
        }
        // The server has no heartbeat of its own, so a half-open connection
        // looks like a quiet room until something asks for an answer.
        if open.take_ping(now)
            && let Err(error) = open.socket.ping().await
        {
            tracing::info!(target: "chat", "BTTV ping failed: {error}");
            self.chat_bttv_disconnect("bttv-send-failed").await;
            return;
        }
        self.chat_bttv_sync_joins().await;
        self.chat_bttv_flush_lookups().await;
    }

    /// Sends one BTTV frame. False when that failed, which drops the socket.
    async fn chat_bttv_send(&mut self, frame: &str) -> bool {
        let Some(socket) = self.chat.bttv.socket.socket_mut() else {
            return false;
        };
        let Err(error) = socket.send_text(frame).await else {
            return true;
        };
        tracing::info!(target: "chat", "BTTV send failed: {error}");
        self.chat_bttv_disconnect("bttv-send-failed").await;
        false
    }

    /// Sends one queued `broadcast_me` when the BTTV server's five-second
    /// budget allows, so `lookup_user` announces that chatter's personal
    /// emotes to us.
    async fn chat_bttv_flush_lookups(&mut self) {
        if self
            .chat
            .bttv
            .next_broadcast()
            .is_none_or(|due| Instant::now() < due)
        {
            return;
        }
        while let Some((channel, twitch_id)) = self.chat.bttv.lookup_queue.pop_front() {
            if !self.chat.rooms.contains_key(&channel) {
                self.chat.bttv.forget_lookup(twitch_id);
                continue;
            }
            let joined = self
                .chat
                .bttv
                .socket
                .open()
                .is_some_and(|open| open.state.contains(&channel));
            if joined
                && self
                    .chat_bttv_send(&bttv::broadcast_frame(channel, twitch_id))
                    .await
            {
                self.chat.bttv.last_broadcast = Some(Instant::now());
            } else {
                self.chat.bttv.lookup_queue.push_front((channel, twitch_id));
            }
            return;
        }
    }

    pub(crate) fn complete_chat_bttv_connect(
        &mut self,
        generation: Generation,
        socket: Option<Box<WsStream>>,
    ) {
        let landed = self
            .chat
            .bttv
            .socket
            .land(generation, socket, HashSet::new());
        let Some(open) = landed else {
            return;
        };
        let reconnected = open.attempt > 0;
        self.chat.bttv.last_broadcast = None;
        tracing::info!(target: "chat", "BTTV live updates connected");
        if reconnected {
            // The docs advise a refetch after a reconnect because events
            // during the gap may have been missed.
            for channel in self.room_ids() {
                self.refresh_set(SetKey::Room(channel, Provider::Bttv));
            }
        }
    }

    pub(crate) async fn chat_bttv_disconnect(&mut self, cause: &'static str) {
        tracing::info!(target: "chat", cause, "BTTV live updates disconnect");
        self.chat.bttv.socket.drop_and_retry().await;
    }

    async fn chat_bttv_sync_joins(&mut self) {
        let Some(open) = self.chat.bttv.socket.open() else {
            return;
        };
        let rooms: BTreeSet<u64> = self.chat.rooms.keys().copied().collect();
        let joined: BTreeSet<u64> = open.state.iter().copied().collect();
        for &channel in joined.difference(&rooms) {
            if !self.chat_bttv_send(&bttv::part_frame(channel)).await {
                return;
            }
            if let Some(open) = self.chat.bttv.socket.open_mut() {
                open.state.remove(&channel);
            }
        }
        let account_id = self.chat.account_id;
        for &channel in rooms.difference(&joined) {
            if !self.chat_bttv_send(&bttv::join_frame(channel)).await {
                return;
            }
            if let Some(open) = self.chat.bttv.socket.open_mut() {
                open.state.insert(channel);
            }
            if let Some(account_id) = account_id {
                self.chat.bttv.request_lookup(channel, account_id);
            }
        }
    }

    pub(crate) fn handle_chat_bttv_text(&mut self, text: &str) {
        match bttv::parse_frame(text) {
            Some(bttv::Frame::ChannelChanged(channel)) => {
                if self.chat.rooms.contains_key(&channel) {
                    self.refresh_set(SetKey::Room(channel, Provider::Bttv));
                }
            }
            Some(bttv::Frame::UserLookup(lookup)) => {
                let bttv::UserLookup { twitch_id, emotes } = *lookup;
                tracing::info!(
                    target: "chat",
                    "BTTV user lookup for {twitch_id}: {} personal emote(s)",
                    emotes.len()
                );
                if self.chat.personal.set_bttv_personal(twitch_id, emotes) {
                    self.republish_owner_messages(twitch_id);
                }
            }
            Some(bttv::Frame::Other) => {}
            None => {
                tracing::info!(target: "chat", "unparseable BTTV frame: {text}");
            }
        }
    }

    /// The 7TV `EventAPI` socket's desired subscriptions: entitlement events
    /// for each room plus `emote_set.update` for each known channel/personal
    /// set. A set can come up more than once.
    fn desired_event_subs(&self) -> impl Iterator<Item = events::EventSub> {
        let channels = self.chat.rooms.keys().copied();
        let room_sets = self.chat.rooms.values();
        let room_sets = room_sets.filter_map(|room| room.emotes.seven_tv_set_id.as_ref());
        let sets = room_sets.chain(self.chat.personal.by_set.keys()).cloned();
        channels
            .map(events::EventSub::Entitlements)
            .chain(sets.map(events::EventSub::Set))
            .filter(|_| self.config.chat_third_party_emotes)
    }

    /// Whether [`Self::desired_event_subs`] has `sub`.
    fn wants_event_sub(&self, sub: &events::EventSub) -> bool {
        let rooms = &self.chat.rooms;
        self.config.chat_third_party_emotes
            && match sub {
                events::EventSub::Entitlements(channel) => rooms.contains_key(channel),
                events::EventSub::Set(id) => {
                    self.chat.personal.has_set(id)
                        || rooms
                            .values()
                            .any(|room| room.emotes.seven_tv_set_id.as_ref() == Some(id))
                }
            }
    }

    /// Connects/reconnects the 7TV `EventAPI` socket, enforces its deadlines,
    /// and keeps its subscriptions in step with the desired ones.
    async fn chat_events_maintain(&mut self) {
        let now = Instant::now();
        if !self.third_party_wanted() {
            if !self.chat.events.is_down() {
                self.chat.events.shut().await;
            }
            return;
        }
        if let Some(generation) = self.chat.events.begin(now) {
            let connect = connect_updates("7TV EventAPI", events::url());
            self.spawn_job(
                async move { JobDone::ChatEventsConnectFinished(generation, connect.await) },
            );
            return;
        }
        let Some(open) = self.chat.events.open() else {
            return;
        };
        if now >= open.deadline() {
            self.chat_events_disconnect("events-idle").await;
        } else if open.state.welcomed {
            self.chat_events_sync_subs().await;
        }
    }

    pub(crate) fn complete_chat_events_connect(
        &mut self,
        generation: Generation,
        socket: Option<Box<WsStream>>,
    ) {
        let landed = self
            .chat
            .events
            .land(generation, socket, events::Session::new());
        if landed.is_some() {
            tracing::info!(target: "chat", "7TV EventAPI connected, waiting for HELLO");
        }
    }

    pub(crate) async fn chat_events_disconnect(&mut self, cause: &'static str) {
        tracing::info!(target: "chat", cause, "7TV EventAPI disconnect");
        self.chat.events.drop_and_retry().await;
    }

    /// Sends one `EventAPI` frame. False when that failed, which drops the
    /// socket.
    async fn chat_events_send(&mut self, frame: &str) -> bool {
        let Some(socket) = self.chat.events.socket_mut() else {
            return false;
        };
        let Err(error) = socket.send_text(frame).await else {
            return true;
        };
        tracing::info!(target: "chat", "7TV EventAPI send failed: {error}");
        self.chat_events_disconnect("events-send-failed").await;
        false
    }

    async fn chat_events_sync_subs(&mut self) {
        let Some(open) = self.chat.events.open() else {
            return;
        };
        let subscribed = &open.state.subscribed;
        let mut to_sub: Vec<events::EventSub> = self
            .desired_event_subs()
            .filter(|sub| !subscribed.contains(sub))
            .collect();
        let mut to_unsub: Vec<events::EventSub> = subscribed
            .iter()
            .filter(|sub| !self.wants_event_sub(sub))
            .cloned()
            .collect();
        to_sub.sort();
        to_sub.dedup();
        to_unsub.sort();
        for sub in to_unsub {
            if !self.chat_events_send(&sub.unsubscribe_frame()).await {
                return;
            }
            if let Some(open) = self.chat.events.open_mut() {
                open.state.subscribed.remove(&sub);
            }
        }
        for sub in to_sub {
            if !self.chat_events_send(&sub.subscribe_frame()).await {
                return;
            }
            if let Some(open) = self.chat.events.open_mut() {
                open.state.subscribed.insert(sub);
            }
        }
    }

    /// Handles one 7TV `EventAPI` text frame.
    pub(crate) async fn handle_chat_events_text(&mut self, text: &str) {
        let Some(frame) = events::parse_frame(text) else {
            tracing::info!(target: "chat", "unparseable 7TV EventAPI frame: {text}");
            return;
        };
        match frame {
            events::Frame::Hello { heartbeat } => {
                if let Some(open) = self.chat.events.open_mut() {
                    open.state = events::Session {
                        welcomed: true,
                        heartbeat,
                        subscribed: HashSet::new(),
                    };
                }
                tracing::info!(
                    target: "chat",
                    "7TV EventAPI welcomed (heartbeat {:?})",
                    heartbeat
                );
                self.chat_events_sync_subs().await;
                self.refresh_all_seven_tv_sets();
            }
            events::Frame::Heartbeat | events::Frame::Ack | events::Frame::Other => {}
            events::Frame::Reconnect => self.chat_events_disconnect("events-reconnect").await,
            events::Frame::Error(message) => {
                tracing::info!(target: "chat", "7TV EventAPI error: {message}");
            }
            events::Frame::EndOfStream => self.chat_events_disconnect("events-eos").await,
            events::Frame::Dispatch(dispatch) => self.handle_seven_tv_dispatch(dispatch),
        }
    }

    /// Re-fetches every known 7TV channel and personal set (after a welcome:
    /// a fresh session may have missed dispatches while disconnected).
    fn refresh_all_seven_tv_sets(&mut self) {
        for channel in self.room_ids() {
            self.refresh_set(SetKey::Room(channel, Provider::SevenTv));
        }
        let personal: Vec<Rc<str>> = self.chat.personal.by_set.keys().cloned().collect();
        for set_id in personal {
            self.refresh_set(SetKey::Personal(set_id.to_string()));
        }
    }

    fn handle_seven_tv_dispatch(&mut self, dispatch: events::Dispatch) {
        match dispatch {
            events::Dispatch::EmoteSetUpdate { set_id } => {
                // Several rooms may have the same set active.
                let rooms: Vec<u64> = self
                    .chat
                    .rooms
                    .iter()
                    .filter(|(_, room)| {
                        room.emotes.seven_tv_set_id.as_deref() == Some(set_id.as_str())
                    })
                    .map(|(&channel, _)| channel)
                    .collect();
                for channel in rooms {
                    self.refresh_set(SetKey::Room(channel, Provider::SevenTv));
                }
                if self.chat.personal.has_set(&set_id) {
                    self.refresh_set(SetKey::Personal(set_id));
                }
            }
            events::Dispatch::EntitlementCreated { set_id, twitch_ids } => {
                for owner in twitch_ids {
                    self.entitle(owner, &set_id);
                }
            }
            events::Dispatch::EntitlementDeleted { set_id, twitch_ids } => {
                for owner in twitch_ids {
                    if let Some(owner) = self.chat.personal.remove_entitlement(owner, &set_id) {
                        tracing::info!(
                            target: "chat",
                            "7TV personal emote set {set_id} removed from {owner}"
                        );
                        self.republish_owner_messages(owner);
                    }
                }
            }
            events::Dispatch::Other(kind) => {
                tracing::debug!(target: "chat", "7TV EventAPI ignored dispatch {kind}");
            }
        }
    }

    /// Gives a chatter a 7TV personal set, and loads it unless that is done or
    /// under way.
    fn entitle(&mut self, owner: u64, set_id: &str) {
        let (affected, needs_load) = self.chat.personal.add_entitlement(owner, set_id);
        for owner in affected {
            self.republish_owner_messages(owner);
        }
        let key = SetKey::Personal(set_id.to_owned());
        if needs_load && !self.chat.set_loads.running(&key) {
            self.refresh_set(key);
        }
    }

    /// Fetches our own 7TV account's personal emote set ids (if the account
    /// has a 7TV user with `flags & 4`).
    fn discover_own_seven_tv_personal(&self) {
        let Some(owner) = self.chat.account_id.map(NonZeroU64::get) else {
            return;
        };
        if !self.config.chat_third_party_emotes {
            return;
        }
        let client = Rc::clone(&self.client);
        self.spawn_job(async move {
            let ids = emote::fetch_seven_tv_personal_set_ids(&client, owner).await;
            JobDone::ChatSevenTvOwnSetsDiscovered(owner, ids)
        });
    }

    pub(crate) fn on_seven_tv_own_sets_discovered(&mut self, owner: u64, ids: Option<Vec<String>>) {
        let Some(ids) = ids else {
            return;
        };
        for set_id in ids {
            self.entitle(owner, &set_id);
        }
    }

    /// Handles one text frame: many CRLF lines, in order.
    pub(crate) async fn handle_chat_text(&mut self, text: &str) {
        for line in irc::split_frames(text) {
            let Some(parsed) = irc::parse_line(line) else {
                continue;
            };
            self.handle_irc_line(&parsed).await;
        }
    }

    async fn handle_irc_line(&mut self, line: &irc::IrcLine<'_>) {
        match line.command {
            "PING" => {
                let arg = line.trailing.unwrap_or("tmi.twitch.tv");
                self.chat_send_line(&format!("PONG :{arg}")).await;
            }
            "001" => {
                if let Some(open) = self.chat.socket.open_mut() {
                    open.state.welcomed = true;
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
                self.chat_disconnect("chat-reconnect").await;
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

    fn mark_joined(&mut self, channel: u64) {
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
            .tag("source-room")
            .map(|login| SharedSource {
                channel_login: login.to_owned(),
            })
            .or_else(|| {
                line.tag("source-room-id")
                    .and_then(|raw| raw.parse::<u64>().ok())
                    .and_then(|source_id| self.room_login(source_id))
                    .map(|login| SharedSource {
                        channel_login: login.to_owned(),
                    })
            });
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
        self.kick_message_images(channel, &msg);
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
        let mut deleted: Vec<MessageId> = Vec::new();
        for msg in room.messages.values_mut() {
            if !msg.deleted && target.is_none_or(|user| msg.sender.id == Some(user)) {
                msg.deleted = true;
                deleted.push(msg.id.clone());
            }
        }
        for id in deleted {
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
        let view = self.moderation_view(&moderation);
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

/// Makes the last emote called `code` a large one, with the big picture once
/// that is here.
fn enlarge(segments: &mut [ChatSegment], code: &str, big: Option<&emote::CachedImage>) {
    for segment in segments.iter_mut().rev() {
        if let ChatSegment::Emote { picture, .. } = segment
            && picture.code == code
        {
            let picture = big.map_or_else(
                || picture.clone(),
                |big| big.picture(code, EmoteSource::Twitch),
            );
            *segment = ChatSegment::GiantEmote(picture);
            return;
        }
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

/// What falls behind an Emote Party message: Twitch's own choice.
fn party_pictures() -> [ImageKey; 5] {
    let emote = |id| ImageKey::TwitchEmote(TwitchEmoteId::Number(id));
    let gem = |bits| {
        ImageKey::from(format!(
            "https://d3aqoihi2n8ty8.cloudfront.net/actions/cheer/dark/static/{bits}/2.png"
        ))
    };
    [
        emote(81_273),
        emote(62_835),
        emote(58_127),
        gem(5_000),
        gem(10_000),
    ]
}

/// Quotes one GraphQL string literal (mutations here use inline literals,
/// so no input-type names are needed).
fn gql_quote(value: &str) -> String {
    sonic_rs::to_string(&sonic_rs::json!(value)).unwrap_or_else(|_| "\"\"".to_owned())
}

/// An epoch timestamp (Hermes seconds, sometimes already ms) as ms.
fn epoch_ms(value: &sonic_rs::Value) -> Option<i64> {
    let raw = value
        .as_i64()
        .or_else(|| value.as_str().and_then(|text| text.parse().ok()))?;
    Some(if raw < 10_000_000_000 {
        raw * 1000
    } else {
        raw
    })
}

/// An ISO timestamp as ms epoch.
fn iso_ms(value: &sonic_rs::Value) -> Option<i64> {
    value.as_str().and_then(crate::time::parse_iso_ms)
}

/// The duration argument of a pin mutation, empty for a pin without one.
fn pin_duration(duration: Option<u32>) -> Result<String, RpcError> {
    match duration {
        None => Ok(String::new()),
        Some(secs @ 30..=1800) => Ok(format!(", durationSeconds: {secs}")),
        Some(_) => Err(RpcError::BadRequest(
            "pin duration must be 30..=1800 seconds".to_owned(),
        )),
    }
}

/// Connects one provider's live-updates socket.
async fn connect_updates(name: &'static str, endpoint: String) -> Option<Box<WsStream>> {
    tracing::info!(target: "chat", "connecting to {name} at {endpoint}");
    WsStream::connect(&endpoint)
        .await
        .inspect_err(|error| tracing::info!(target: "chat", "{name} connect failed: {error}"))
        .ok()
        .map(Box::new)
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

/// Parses one sender object: `camelCase` from GQL, `snake_case` from Hermes.
/// Their badges differ, so the caller decodes those.
fn pinned_user(value: &sonic_rs::Value, badges: Vec<ChatBadge>) -> ChatUserView {
    let login = value["login"].as_str().unwrap_or_default().to_owned();
    ChatUserView {
        seven_tv: None,
        id: value["id"]
            .as_str()
            .and_then(|text| text.parse().ok())
            .or_else(|| value["id"].as_u64().and_then(NonZeroU64::new)),
        display_name: value["displayName"]
            .as_str()
            .or_else(|| value["display_name"].as_str())
            .unwrap_or(&login)
            .to_owned(),
        login,
        color: value["chatColor"]
            .as_str()
            .or_else(|| value["chat_color"].as_str())
            .and_then(irc::parse_color),
        badges,
        blocked: false,
    }
}

/// Hermes badges: `[{id: "moderator", version: "1"}]`.
fn hermes_badges(value: &sonic_rs::Value) -> Vec<ChatBadge> {
    value.as_array().map_or_else(Vec::new, |list| {
        list.iter()
            .filter_map(|badge| {
                badge["id"].as_str().map(|set| ChatBadge {
                    image: None,
                    title: None,
                    set: set.to_owned(),
                    version: badge["version"].as_str().unwrap_or_default().to_owned(),
                })
            })
            .collect()
    })
}

/// GQL snapshot badges: `[{id: <base64 "set;version">, version}]`.
fn snapshot_badges(value: &sonic_rs::Value) -> Vec<ChatBadge> {
    value.as_array().map_or_else(Vec::new, |list| {
        list.iter()
            .filter_map(|badge| {
                let raw = badge["id"].as_str()?;
                let decoded = crate::utils::base64_decode(raw)
                    .and_then(|bytes| String::from_utf8(bytes).ok());
                Some(
                    match decoded.and_then(|text| {
                        // The decoded form is `set;version;` — a trailing
                        // separator the split simply runs past.
                        let mut parts = text.split(';');
                        let set = parts.next()?;
                        let version = parts.next().unwrap_or_default();
                        Some((set.to_owned(), version.to_owned()))
                    }) {
                        Some((set, version)) => ChatBadge {
                            set,
                            version,
                            title: None,
                            image: None,
                        },
                        None => ChatBadge {
                            image: None,
                            title: None,
                            set: raw.to_owned(),
                            version: badge["version"].as_str().unwrap_or_default().to_owned(),
                        },
                    },
                )
            })
            .collect()
    })
}

/// Twitch emote ranges from a message content's fragments, by sequential
/// search (fragments arrive in text order; emote fragments carry the id
/// under one of a few spellings across surfaces).
fn fragment_twitch_ranges(content: &sonic_rs::Value) -> Vec<(usize, usize, TwitchEmoteId)> {
    let mut ranges = Vec::new();
    let Some(text) = content["text"].as_str() else {
        return ranges;
    };
    let Some(fragments) = content["fragments"].as_array() else {
        return ranges;
    };
    let mut cursor = 0usize;
    for fragment in fragments {
        let Some(fragment_text) = fragment["text"].as_str() else {
            continue;
        };
        let emote_id = fragment["emote"]["id"]
            .as_str()
            .or_else(|| fragment["emoteId"].as_str())
            .or_else(|| fragment["emoteID"].as_str())
            .or_else(|| fragment["emote_id"].as_str())
            // The join query's shape.
            .or_else(|| fragment["content"]["emoteID"].as_str());
        let Some(emote_id) = emote_id else {
            if let Some(pos) = text[cursor..].find(fragment_text) {
                cursor += pos + fragment_text.len();
            }
            continue;
        };
        if let Some(pos) = text[cursor..].find(fragment_text) {
            let start = cursor + pos;
            ranges.push((start, start + fragment_text.len(), emote_id.into()));
            cursor = start + fragment_text.len();
        }
    }
    ranges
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
        by_display_name: data["pinned_by"]["display_name"]
            .as_str()
            .unwrap_or_default()
            .to_owned(),
        ends_at_ms: time("ends_at"),
    })
}

/// The TV identity chat's GQL calls use when signed in.
struct ChatGqlAuth {
    access: String,
    device_id: u128,
    session_id: u128,
}

/// One chat GQL POST: authed with the TV identity when there is one, else
/// anonymous on the web client id (the snapshots work both ways; the pinned
/// and prediction cards must show while signed out).
async fn post_chat_gql(
    client: &crate::http::Client,
    auth: Option<&ChatGqlAuth>,
    body: &sonic_rs::Value,
) -> Result<(u16, sonic_rs::Value), String> {
    if let Some(auth) = auth {
        return crate::watchpoints::post_authed(
            client,
            &auth.access,
            auth.device_id,
            auth.session_id,
            body,
            crate::http::Replay::Safe,
        )
        .await;
    }
    let bytes = sonic_rs::to_vec(body).map_err(|error| error.to_string())?;
    let raw = crate::gql::post_anonymous(client, &bytes)
        .await
        .map_err(|error| error.to_string())?;
    let value = sonic_rs::from_slice(&raw).map_err(|error| error.to_string())?;
    Ok((200, value))
}

/// Reads one message of a GQL answer.
fn message_from_gql(message: &sonic_rs::Value) -> Option<ChatMsg> {
    let content = &message["content"];
    let sender = &message["sender"];
    Some(ChatMsg {
        twitch: fragment_twitch_ranges(content),
        ..ChatMsg::plain(
            MessageId::from_twitch(message["id"].as_str()?),
            pinned_user(sender, snapshot_badges(&sender["displayBadges"])),
            iso_ms(&message["sentAt"]).unwrap_or(0),
            ChatKind::Normal,
            content["text"].as_str()?.to_owned(),
        )
    })
}

/// The current pin, from the join query's `channel`.
fn pin_from_gql(channel_value: &sonic_rs::Value) -> Option<Pin> {
    let node = &channel_value["pinnedChatMessages"]["edges"][0]["node"];
    Some(Pin {
        id: node["id"].as_str()?.to_owned(),
        message: message_from_gql(&node["pinnedMessage"])?,
        by_display_name: node["pinnedBy"]["displayName"]
            .as_str()
            .unwrap_or_default()
            .to_owned(),
        ends_at_ms: iso_ms(&node["endsAt"]),
    })
}

/// Why Twitch did not take a bet, when it says.
fn bet_refusal(error: &str) -> Option<&'static str> {
    Some(match error.strip_prefix("makePrediction: ")? {
        "NOT_ENOUGH_POINTS" => "You don't have enough points.",
        "EVENT_NOT_ACTIVE" | "NOT_FOUND" => "This prediction is closed.",
        "MULTIPLE_OUTCOMES" => "You already bet on the other outcome.",
        "MUST_ACCEPT_TOS" => "Accept the prediction terms on Twitch's website first.",
        "REGION_LOCKED" => "Predictions are not available in your region.",
        "RATE_LIMITED" => "Too many bets. Try again in a moment.",
        _ => return None,
    })
}

/// Runs one GQL mutation and reports its typed refusal, if any.
async fn run_gql_mutation(
    client: &crate::http::Client,
    auth: &ChatGqlAuth,
    field: &str,
    query: &str,
) -> Result<(), String> {
    let body = sonic_rs::json!({ "query": query });
    let (status, value) = crate::watchpoints::post_authed(
        client,
        &auth.access,
        auth.device_id,
        auth.session_id,
        &body,
        crate::http::Replay::Never,
    )
    .await?;
    if status != 200 {
        return Err(format!("{field} returned {status}"));
    }
    if let Some(errors) = value["errors"].as_array()
        && let Some(first) = errors.first()
    {
        let detail = first["message"].as_str().unwrap_or("refused");
        return Err(format!("{field}: {detail}"));
    }
    let payload = &value["data"][field];
    if payload.is_null() {
        return Err(format!("{field} was refused"));
    }
    if !payload["error"].is_null() {
        let detail = payload["error"]
            .as_str()
            .or_else(|| payload["error"]["code"].as_str())
            .or_else(|| payload["error"]["message"].as_str())
            .unwrap_or("refused");
        return Err(format!("{field}: {detail}"));
    }
    Ok(())
}

/// One numeric field under any of its spellings (snake/camel), as `u64`.
fn num_any(value: &sonic_rs::Value, keys: &[&str]) -> u64 {
    keys.iter()
        .find_map(|key| {
            value[*key]
                .as_u64()
                .or_else(|| value[*key].as_str().and_then(|text| text.parse().ok()))
        })
        .unwrap_or(0)
}

/// One timestamp field as ms epoch (Hermes seconds or GQL ISO, either key).
fn ts_any(value: &sonic_rs::Value, snake: &str, camel: &str) -> Option<i64> {
    epoch_ms(&value[snake])
        .or_else(|| epoch_ms(&value[camel]))
        .or_else(|| iso_ms(&value[snake]))
        .or_else(|| iso_ms(&value[camel]))
}

fn prediction_status(text: &str) -> PredictionStatus {
    match text {
        "LOCKED" => PredictionStatus::Locked,
        "RESOLVE_PENDING" => PredictionStatus::ResolvePending,
        "RESOLVED" => PredictionStatus::Resolved,
        "CANCEL_PENDING" => PredictionStatus::CancelPending,
        "CANCELED" => PredictionStatus::Canceled,
        _ => PredictionStatus::Active,
    }
}

fn bet_result(text: &str) -> Option<BetResult> {
    match text {
        "WIN" => Some(BetResult::Won),
        "LOSE" => Some(BetResult::Lost),
        "REFUND" => Some(BetResult::Refunded),
        _ => None,
    }
}

const fn outcome_color(text: &str) -> siphon_shared::riffle::OutcomeColor {
    use siphon_shared::riffle::OutcomeColor;

    if text.eq_ignore_ascii_case("blue") {
        OutcomeColor::Blue
    } else if text.eq_ignore_ascii_case("pink") {
        OutcomeColor::Pink
    } else {
        OutcomeColor::Other
    }
}

/// Builds a prediction view from a Hermes event object (`snake_case`, the shape
/// captured live 2026-12-15) or a GQL one (`camelCase`). Only GQL says what we
/// bet; for a Hermes one the caller merges that in.
fn prediction_from_value(event: &sonic_rs::Value) -> Option<PredictionView> {
    use siphon_shared::riffle::PredictionOutcomeView;
    use siphon_shared::riffle::TopPredictor;

    let text = |value: &sonic_rs::Value| value.as_str().unwrap_or_default().to_owned();
    let started = ts_any(event, "created_at", "createdAt").unwrap_or(0);
    let window = num_any(
        event,
        &["prediction_window_seconds", "predictionWindowSeconds"],
    );
    let locks_at_ms = ts_any(event, "locked_at", "lockedAt").or_else(|| {
        (window > 0 && started > 0).then(|| started + i64::try_from(window).unwrap_or(0) * 1000)
    });
    let top_predictors = |outcome: &sonic_rs::Value| {
        let list = outcome["top_predictors"]
            .as_array()
            .or_else(|| outcome["topPredictors"].as_array());
        list.into_iter()
            .flat_map(|list| list.iter())
            .map(|predictor| TopPredictor {
                display_name: predictor["user_display_name"]
                    .as_str()
                    .or_else(|| predictor["user"]["displayName"].as_str())
                    .unwrap_or_default()
                    .to_owned(),
                points: predictor["points"].as_u64().unwrap_or(0),
                points_won: predictor["result"]["points_won"]
                    .as_u64()
                    .or_else(|| predictor["pointsWon"].as_u64()),
            })
            .collect()
    };
    let outcomes = event["outcomes"].as_array().map_or_else(Vec::new, |list| {
        list.iter()
            .filter_map(|outcome| {
                Some(PredictionOutcomeView {
                    id: outcome["id"].as_str()?.to_owned(),
                    title: text(&outcome["title"]),
                    color: outcome_color(outcome["color"].as_str().unwrap_or_default()),
                    points: num_any(outcome, &["total_points", "totalPoints"]),
                    users: num_any(outcome, &["total_users", "totalUsers"]),
                    top_predictors: top_predictors(outcome),
                })
            })
            .collect()
    });
    let bet = &event["self"]["prediction"];
    let your_bet = (!bet.is_null()).then(|| YourBet {
        outcome_id: text(&bet["outcome"]["id"]),
        points: bet["points"].as_u64().unwrap_or(0),
        points_won: bet["pointsWon"].as_u64(),
        result: bet["result"]
            .as_str()
            .or_else(|| bet["result"]["type"].as_str())
            .and_then(bet_result),
    });
    Some(PredictionView {
        id: event["id"].as_str()?.to_owned(),
        title: text(&event["title"]),
        status: prediction_status(event["status"].as_str().unwrap_or_default()),
        outcomes,
        winning_outcome_id: event["winning_outcome_id"]
            .as_str()
            .or_else(|| event["winningOutcome"]["id"].as_str())
            .map(str::to_owned),
        locks_at_ms,
        your_bet,
    })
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
                .map(str::to_owned),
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

/// The custom reward of a `reward-redeemed` push that came with a message: its
/// id, title and price. The message is the chat row then.
fn redeemed_with_message(pubsub: &sonic_rs::Value) -> Option<(u128, (String, u64))> {
    if pubsub["type"].as_str() != Some("reward-redeemed") {
        return None;
    }
    let redemption = &pubsub["data"]["redemption"];
    let reward = &redemption["reward"];
    if reward["is_user_input_required"].as_bool() != Some(true)
        && redemption["user_input"].as_str().is_none_or(str::is_empty)
    {
        return None;
    }
    let id = parse_uuid(reward["id"].as_str()?)?;
    let title = reward["title"].as_str()?.to_owned();
    Some((id, (title, reward["cost"].as_u64().unwrap_or(0))))
}

/// Reads a `reward-redeemed` push.
fn redemption_from_hermes(channel: u64, pubsub: &sonic_rs::Value) -> Option<RedemptionView> {
    if pubsub["type"].as_str() != Some("reward-redeemed") {
        return None;
    }
    let redemption = &pubsub["data"]["redemption"];
    let user = &redemption["user"];
    let reward = &redemption["reward"];
    let login = user["login"].as_str()?.to_owned();
    Some(RedemptionView {
        channel,
        id: parse_uuid(redemption["id"].as_str()?)?,
        at_ms: iso_ms(&redemption["redeemed_at"]).unwrap_or_else(crate::time::now_ms),
        user: ChatUserView {
            seven_tv: None,
            id: user["id"].as_str().and_then(|id| id.parse().ok()),
            display_name: user["display_name"].as_str().unwrap_or(&login).to_owned(),
            login,
            color: None,
            badges: Vec::new(),
            blocked: false,
        },
        reward: RewardId::Custom(parse_uuid(reward["id"].as_str()?)?),
        title: reward["title"].as_str()?.to_owned(),
        cost: reward["cost"].as_u64().unwrap_or(0),
    })
}

/// Builds a poll view from any of the spellings the polls topic and GQL use.
fn poll_from_value(value: &sonic_rs::Value) -> Option<PollView> {
    use siphon_shared::riffle::PollChoiceView;

    let choices = value["choices"].as_array()?;
    let choices: Vec<PollChoiceView> = choices
        .iter()
        .filter_map(|choice| {
            let id = choice["id"]
                .as_str()
                .map(str::to_owned)
                .or_else(|| choice["id"].as_i64().map(|n| n.to_string()))?;
            // GQL nests the counts under `votes`.
            let votes = &choice["votes"];
            Some(PollChoiceView {
                id,
                title: choice["title"].as_str().unwrap_or_default().to_owned(),
                votes_total: num_any(choice, &["total_votes", "totalVotes", "votes"])
                    .max(num_any(votes, &["total"])),
            })
        })
        .collect();
    let summed: u64 = choices.iter().map(|choice| choice.votes_total).sum();
    let total =
        num_any(value, &["total_votes", "totalVotes"]).max(num_any(&value["votes"], &["total"]));
    Some(PollView {
        id: value["id"].as_str()?.to_owned(),
        title: value["title"].as_str().unwrap_or_default().to_owned(),
        active: value["status"].as_str().or_else(|| value["state"].as_str()) == Some("ACTIVE"),
        choices,
        total_votes: if total > 0 { total } else { summed },
    })
}

/// The prediction snapshot fields, asked for both lists.
const PREDICTION_FIELDS: &str = "id title status predictionWindowSeconds createdAt lockedAt endedAt winningOutcome { id } outcomes { id title color totalPoints totalUsers topPredictors { points pointsWon predictedAt user { id displayName } outcome { id } } } self { prediction { id points pointsWon result predictedAt outcome { id } isResultAcknowledged } }";

/// Fetches the channel's active (else locked) prediction, with our bet on it.
async fn fetch_prediction_snapshot(
    client: &crate::http::Client,
    auth: Option<&ChatGqlAuth>,
    channel: u64,
) -> Option<Box<PredictionView>> {
    let query = format!(
        "query PredictionSnapshot($id: ID!) {{ channel(id: $id) {{ activePredictionEvents {{ {PREDICTION_FIELDS} }} lockedPredictionEvents {{ {PREDICTION_FIELDS} }} }} }}"
    );
    let body = sonic_rs::json!({
        "operationName": "PredictionSnapshot",
        "variables": { "id": channel.to_string() },
        "query": query,
    });
    let (status, value) = post_chat_gql(client, auth, &body).await.ok()?;
    if status != 200 {
        tracing::info!(target: "chat", "prediction snapshot for {channel} returned {status}");
        return None;
    }
    prediction_from_channel(&value["data"]["channel"]).map(Box::new)
}

/// The active (else locked) prediction of a GQL `channel`.
fn prediction_from_channel(channel_value: &sonic_rs::Value) -> Option<PredictionView> {
    let node = channel_value["activePredictionEvents"]
        .as_array()
        .and_then(|list| list.first())
        .or_else(|| {
            channel_value["lockedPredictionEvents"]
                .as_array()
                .and_then(|list| list.first())
        })?;
    prediction_from_value(node)
}

/// What is put after a message to make it differ from the one before: a space
/// and a character that shows nothing. Chatterino does the same.
const REPEAT_MARK: [char; 2] = [' ', '\u{e0000}'];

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
fn same_words(left: &str, right: &str) -> bool {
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

/// Serves one emote image by content id, from the emote cache.
pub async fn get_emote_image(id: u128) -> Result<Response, RpcError> {
    EMOTE_CACHE
        .read(id, siphon_shared::riffle::MAX_EMOTE_IMAGE)
        .await
        .map(Response::EmoteImage)
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroU16;

    use siphon_shared::riffle::Uuid;

    use super::*;
    use crate::chat::outbox::Paid;
    use crate::chat::outbox::Unsent;

    fn has_badge(user: &ChatUserView, set: &str) -> bool {
        user.badges.iter().any(|badge| badge.set == set)
    }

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

    #[test]
    fn unanswered_joins_wait_longer_up_to_the_limit() {
        let now = Instant::now();
        let waits: Vec<u64> = [0, 1, 2, 3, 4, 5, u32::MAX]
            .into_iter()
            .map(|unanswered| (Join::new(String::new(), unanswered, now).retry_at - now).as_secs())
            .collect();
        assert_eq!(waits, [10, 20, 40, 80, 160, 300, 300]);
    }

    /// The lines the client sent, one per frame. They are all short.
    #[cfg(not(miri))]
    async fn sent_lines(server: &mut compio::net::TcpStream) -> Vec<String> {
        use compio::io::AsyncRead as _;

        let compio::buf::BufResult(read, bytes) = server.read(Vec::with_capacity(4096)).await;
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
            let generation = app.chat.socket.begin(Instant::now()).expect("due");
            let (socket, mut server) = crate::http::ws::test_loopback().await;
            app.complete_chat_connect(generation, Some(Box::new(socket)));
            app.handle_chat_text(":tmi.twitch.tv 001 me :Welcome").await;

            let now = Instant::now();
            app.chat_sync_joins(now).await;
            assert_eq!(sent_lines(&mut server).await, ["JOIN #nas", "JOIN #sunny"]);
            app.handle_chat_text(":me!me@me.tmi.twitch.tv JOIN #nas")
                .await;
            let due = now + CHAT_JOIN_TIMEOUT;
            assert_eq!(app.chat_deadline(), Some(due), "the loop wakes for it");

            app.chat_sync_joins(due).await;
            assert_eq!(
                sent_lines(&mut server).await,
                ["PART #sunny", "JOIN #sunny"]
            );
            assert_eq!(
                app.chat.socket.open().expect("open").state.joined[&2].retry_at,
                due + CHAT_JOIN_TIMEOUT * 2
            );

            app.handle_chat_text("@id=m1;user-id=7 :a!a@a.tmi.twitch.tv PRIVMSG #sunny :hi")
                .await;
            assert_eq!(app.chat.rooms[&2].status, ChatRoomStatus::Joined);
            assert!(app.chat_deadline().expect("quiet check") > due + CHAT_JOIN_TIMEOUT * 2);
        });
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
            let generation = app.chat.socket.begin(Instant::now()).expect("due");
            let (socket, _server) = crate::http::ws::test_loopback().await;
            app.complete_chat_connect(generation, Some(Box::new(socket)));
            app.handle_chat_text(":tmi.twitch.tv 001 me :Welcome").await;
            app.chat_sync_joins(Instant::now()).await;
            app.handle_chat_text(
                "@badges=subscriber/6;color=#008000;display-name=Me;mod=0 \
                 :tmi.twitch.tv USERSTATE #nas",
            )
            .await;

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
            )
            .await;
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
            )
            .await;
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

    /// An app that is in the chat of `nas`, with the other end of its socket.
    #[cfg(not(miri))]
    async fn chatting() -> (App, compio::net::TcpStream) {
        let mut app = crate::app::tests::app();
        app.config.chat_third_party_emotes = false;
        app.config.channels.push(siphon_shared::riffle::Channel {
            login: "nas".to_owned(),
            id: 1,
            ..Default::default()
        });
        app.chat.rooms.insert(1, Room::new(ChatRoomStatus::Joined));
        let generation = app.chat.socket.begin(Instant::now()).expect("due");
        let (socket, server) = crate::http::ws::test_loopback().await;
        app.complete_chat_connect(generation, Some(Box::new(socket)));
        app.handle_chat_text(":tmi.twitch.tv 001 me :Welcome").await;
        app.chat_sync_joins(Instant::now()).await;
        (app, server)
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
                app.handle_chat_text(&privmsg(id, user, tags, text)).await;
                let room = &app.chat.rooms[&1];
                assert_eq!(
                    app.is_mention(room, &room.messages[&MessageId::from_twitch(id)]),
                    mention,
                    "{text}"
                );
            }
        });
    }

    /// Signs the account in, with the right to chat.
    #[cfg(not(miri))]
    const PLAIN: SendAs = SendAs::Chat { reply_to: None };

    fn may_send(app: &mut App) {
        app.login_state.access = Some("token".to_owned());
        app.login_state.scopes = vec!["chat:edit".to_owned()];
        app.chat.account_login = Some("me".to_owned());
        app.chat.account_id = NonZeroU64::new(9);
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
                app.chat_maintain().await;
            }
            assert_eq!(deliveries(&app), vec![Delivery::Sent; 4], "shown at once");
            let second = NanoId::new(2);
            app.handle_chat_text(&format!(
                "@id=x;client-nonce={second} :tmi.twitch.tv USERSTATE #nas\r\n\
                 @msg-id=slow_on :tmi.twitch.tv NOTICE #nas :Slow mode.\r\n\
                 @msg-id=msg_slowmode :tmi.twitch.tv NOTICE #nas :Slow down."
            ))
            .await;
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
            app.handle_chat_text("@msg-id=msg_rejected :tmi.twitch.tv NOTICE #nas :Checking.")
                .await;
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
            ))
            .await;
            app.handle_chat_send(1, 1, "hello", &PLAIN).expect("queued");
            let newest = app.chat.rooms[&1]
                .ring_messages()
                .last()
                .expect("a message");
            assert_eq!(newest.sent_at_ms, i64::MAX, "never above what is there");
            app.chat_maintain().await;
            app.chat_disconnect("test").await;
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
                app.chat_flush_sends().await;
            }
            let notice = "@msg-id=msg_rejected :tmi.twitch.tv NOTICE #nas :Being checked.";
            app.handle_chat_text(notice).await;
            held(&mut app, "a", "PENDING");
            held(&mut app, "b", "PENDING");
            app.handle_chat_text(notice).await;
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
            app.handle_chat_text(&echo("x", "")).await;
            assert_eq!(delivery(&app, 2), Some(Delivery::Sent));
            held(&mut app, "a", "ALLOWED");
            app.handle_chat_text(&echo("a", ";msg-id=highlighted-message"))
                .await;
            app.handle_chat_text(&echo("b", ";msg-id=highlighted-message"))
                .await;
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
            let generation = app.chat.socket.begin(Instant::now()).expect("due");
            let (socket, mut server) = crate::http::ws::test_loopback().await;
            app.complete_chat_connect(generation, Some(Box::new(socket)));
            app.handle_chat_text(":tmi.twitch.tv 001 me :Welcome").await;
            app.chat_sync_joins(Instant::now()).await;
            assert_eq!(sent_lines(&mut server).await, ["JOIN #nas"]);
            app.handle_chat_text(":me!me@me.tmi.twitch.tv JOIN #nas")
                .await;

            app.config.channels[0].login = "nas2".to_owned();
            // The room's id says whose line it is, whatever the login.
            app.handle_chat_text(
                "@id=m1;room-id=1;user-id=7 :a!a@a.tmi.twitch.tv PRIVMSG #nas2 :hi",
            )
            .await;
            assert_eq!(app.chat.rooms[&1].ring.len(), 1);

            app.chat_sync_joins(Instant::now()).await;
            assert_eq!(sent_lines(&mut server).await, ["PART #nas", "JOIN #nas2"]);
            assert_eq!(app.chat.rooms[&1].status, ChatRoomStatus::Joining);
            app.handle_chat_text(":me!me@me.tmi.twitch.tv JOIN #nas2")
                .await;
            assert_eq!(app.chat.rooms[&1].status, ChatRoomStatus::Joined);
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

    fn message(id: MessageId, sent_at_ms: i64, text: &str) -> ChatMsg {
        let sender = pinned_user(&sonic_rs::json!({ "id": "1", "login": "a" }), Vec::new());
        ChatMsg::plain(id, sender, sent_at_ms, ChatKind::Normal, text.to_owned())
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
    fn the_last_emote_of_that_name_is_the_large_one() {
        let small = emote::CachedImage {
            id: 1,
            size: NonZeroU16::new(56).zip(NonZeroU16::new(56)),
        };
        let big = emote::CachedImage {
            id: 2,
            size: NonZeroU16::new(112).zip(NonZeroU16::new(112)),
        };
        let emote = |code: &str| ChatSegment::Emote {
            picture: small.picture(code, EmoteSource::Twitch),
            zero_width: false,
        };
        let mut segments = [emote("Kappa"), emote("Kappa"), emote("Other")];
        enlarge(&mut segments, "Kappa", Some(&big));
        assert_eq!(
            segments,
            [
                emote("Kappa"),
                ChatSegment::GiantEmote(big.picture("Kappa", EmoteSource::Twitch)),
                emote("Other"),
            ]
        );
        enlarge(&mut segments, "Other", None);
        assert_eq!(
            segments[2],
            ChatSegment::GiantEmote(small.picture("Other", EmoteSource::Twitch))
        );
    }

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
        assert_eq!(pinned.message.sender.login, "fossabot");
        assert_eq!(pinned.message.sender.display_name, "Fossabot");
        assert_eq!(
            pinned.message.sender.color,
            Some(ChatColor::Twitch(0x19_76D2))
        );
        // Hermes timestamps are seconds; the protocol carries ms.
        assert_eq!(pinned.ends_at_ms, Some(1_797_321_286_000));
    }

    #[test]
    fn a_redemption_becomes_a_chat_row() {
        let value: sonic_rs::Value = sonic_rs::from_str(
            r#"{"type":"reward-redeemed","data":{"redemption":{"id":"13deef86-ab10-41d0-b646-e1f40a097c97",
                "user":{"id":"7","login":"someone","display_name":"Someone"},
                "reward":{"id":"ca02135e-92b1-43f2-8ede-0d7ac3baea9e","title":"chopped","cost":10},
                "redeemed_at":"2026-12-22T16:00:00.000Z"}}}"#,
        )
        .expect("the fixture is JSON");
        let view = redemption_from_hermes(5, &value).expect("the redemption parses");
        assert_eq!(view.channel, 5);
        assert_eq!(
            Uuid(view.id).to_string(),
            "13deef86-ab10-41d0-b646-e1f40a097c97"
        );
        assert_eq!(view.user.id, NonZeroU64::new(7));
        assert_eq!(
            view.reward,
            RewardId::Custom(0xca02_135e_92b1_43f2_8ede_0d7a_c3ba_ea9e)
        );
        assert_eq!((view.title.as_str(), view.cost), ("chopped", 10));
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
    fn a_reward_with_a_message_adds_no_row_of_its_own() {
        let push = |extra: &str| {
            let text = format!(
                r#"{{"type":"reward-redeemed","data":{{"redemption":{{"id":"r1",
                    "reward":{{"id":"00000000-0000-4000-8000-000000000002","title":"Speak",
                               "cost":50}}{extra}}}}}}}"#
            );
            redeemed_with_message(&sonic_rs::from_str(&text).expect("the fixture is JSON"))
        };
        assert_eq!(
            push(r#","user_input":"hi""#),
            Some((0x4000_8000_0000_0000_0002, ("Speak".to_owned(), 50)))
        );
        assert_eq!(push(""), None);
    }

    #[test]
    fn a_gql_poll_reads_its_nested_counts() {
        let value: sonic_rs::Value = sonic_rs::from_str(
            r#"{"id":"p","title":"t","status":"ACTIVE","durationSeconds":60,
                "choices":[{"id":"a","title":"x","totalVoters":2,
                            "votes":{"total":5,"communityPoints":3}}],
                "votes":{"total":5},"settings":{"multichoice":{"isEnabled":true}}}"#,
        )
        .expect("the fixture is JSON");
        let poll = poll_from_value(&value).expect("the poll parses");
        assert_eq!(poll.total_votes, 5);
        assert_eq!(poll.choices[0].votes_total, 5);
    }

    #[test]
    fn snapshot_badges_decode_their_base64_set() {
        let value: sonic_rs::Value =
            sonic_rs::from_str(r#"[{"id":"cGFydG5lcjsxOw==","version":"1"}]"#).expect("fixture");
        let badges = snapshot_badges(&value);
        assert_eq!(
            badges,
            [ChatBadge {
                image: None,
                title: None,
                set: "partner".to_owned(),
                version: "1".to_owned()
            }]
        );
    }

    #[test]
    fn fragment_ranges_find_emote_fragments_in_order() {
        let content: sonic_rs::Value = sonic_rs::from_str(
            r#"{"text":"a Kappa b PogU c","fragments":[{"text":"a "},{"text":"Kappa","emote":{"id":"25"}},{"text":" b "},{"text":"PogU","content":{"__typename":"Emote","emoteID":"303"}}]}"#,
        )
        .expect("fixture");
        assert_eq!(
            fragment_twitch_ranges(&content),
            [(2, 7, "25".into()), (10, 14, "303".into())]
        );
    }

    #[test]
    fn a_hermes_prediction_event_builds_the_card() {
        // Trimmed from the live capture on pooshy1k (2026-12-15), LOCKED.
        let event: sonic_rs::Value = sonic_rs::from_str(
            r#"{"id":"5215da76-edfc-4051-9873-35634bc62a84","channel_id":"906639435",
              "created_at":"2026-12-15T07:30:42.036186233Z","locked_at":"2026-12-15T07:35:42.163060805Z",
              "ended_at":null,"winning_outcome_id":null,"prediction_window_seconds":300,
              "status":"LOCKED","title":"test 2",
              "outcomes":[
                {"id":"8ead6df5-12c6-4fdd-ad3e-d1b6c1f66406","color":"BLUE","title":"yes","total_points":10,"total_users":1,
                 "top_predictors":[{"points":10,"result":{"type":"REFUND","points_won":null,"is_acknowledged":false},"user_display_name":"snyozeniken"}]},
                {"id":"918f3c03-0c2a-4d44-b0ae-d175c244201c","color":"PINK","title":"no","total_points":0,"total_users":0,"top_predictors":[]}
              ]}"#,
        )
        .expect("fixture");
        let view = prediction_from_value(&event).expect("prediction");
        assert_eq!(view.title, "test 2");
        assert_eq!(view.status, PredictionStatus::Locked);
        assert_eq!(view.outcomes.len(), 2);
        assert_eq!(
            view.outcomes[0].color,
            siphon_shared::riffle::OutcomeColor::Blue
        );
        assert_eq!(view.outcomes[0].points, 10);
        assert_eq!(view.outcomes[0].top_predictors.len(), 1);
        assert_eq!(
            view.outcomes[0].top_predictors[0].display_name,
            "snyozeniken"
        );
        assert!(view.locks_at_ms.is_some());
        assert!(view.your_bet.is_none(), "the user topic owns that merge");
    }

    #[cfg(not(miri))]
    #[test]
    fn a_bet_shows_before_twitch_answers() {
        compio::runtime::Runtime::new().unwrap().block_on(async {
            let (mut app, _server) = chatting().await;
            let raw = sonic_rs::json!({ "data": { "event": {
                "id": "p", "title": "?", "status": "ACTIVE", "outcomes": []
            } } });
            app.on_prediction_event(1, &raw);
            app.set_balance(1, 500);
            let shown = |app: &App| {
                let prediction = app.shown_prediction(&app.chat.rooms[&1]);
                let points = prediction
                    .and_then(|p| p.your_bet)
                    .map_or(0, |bet| bet.points);
                let balance = app.watchpoints.balance(1).expect("set");
                (points, app.watchpoints.spending.left(1, balance))
            };
            let bet = |points| {
                Some(Bet {
                    prediction: "p".to_owned(),
                    outcome: "yes".to_owned(),
                    points,
                })
            };
            app.spend(1, 1, 100, bet(100));
            app.spend(1, 2, 50, bet(50));
            assert_eq!(shown(&app), (150, 350));
            app.not_spent(2);
            assert_eq!(shown(&app), (100, 400));

            // Twitch's own word comes before its answer.
            app.on_prediction_user(&sonic_rs::json!({ "data": { "prediction": {
                "channel_id": "1", "event_id": "p", "outcome_id": "yes", "points": 100
            } } }));
            assert_eq!(shown(&app), (100, 400));
            app.spent(1, None);
            assert_eq!(shown(&app), (100, 400));

            app.spend(1, 3, 10, bet(10));
            app.spent(3, None);
            assert_eq!(shown(&app), (110, 390));
        });
    }

    #[test]
    fn a_gql_prediction_carries_our_bet() {
        let node: sonic_rs::Value = sonic_rs::from_str(
            r#"{"id":"p","title":"t","status":"ACTIVE","predictionWindowSeconds":60,
              "createdAt":"2026-12-15T07:30:42Z","winningOutcome":{"id":"a"},
              "outcomes":[{"id":"a","title":"yes","color":"BLUE","totalPoints":10,"totalUsers":1,
                "topPredictors":[{"points":10,"pointsWon":20,"user":{"id":"1","displayName":"Ann"}}]}],
              "self":{"prediction":{"points":5,"pointsWon":null,"result":null,"outcome":{"id":"a"}}}}"#,
        )
        .expect("fixture");
        let view = prediction_from_value(&node).expect("prediction");
        assert_eq!(view.winning_outcome_id.as_deref(), Some("a"));
        assert_eq!(view.outcomes[0].points, 10);
        let top = &view.outcomes[0].top_predictors[0];
        assert_eq!(
            (top.display_name.as_str(), top.points_won),
            ("Ann", Some(20))
        );
        let bet = view.your_bet.expect("our bet");
        assert_eq!((bet.outcome_id.as_str(), bet.points), ("a", 5));
    }

    #[test]
    fn a_poll_payload_builds_display_only() {
        let poll: sonic_rs::Value = sonic_rs::from_str(
            r#"{"id":"p1","title":"this or that","status":"ACTIVE","duration_seconds":60,"multi_choice":false,
              "choices":[{"id":"c1","title":"this","total_votes":7,"votes_bits":2,"votes_channel_points":5,"voters":4},
                          {"id":"c2","title":"that","total_votes":3,"votes_bits":0,"votes_channel_points":3,"voters":3}]}"#,
        )
        .expect("fixture");
        let view = poll_from_value(&poll).expect("poll");
        assert_eq!(view.choices.len(), 2);
        assert_eq!(view.total_votes, 10);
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
                recipient: Some("Viewer".to_owned()),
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
