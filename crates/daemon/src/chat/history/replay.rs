//! Reads a room back as it was at a moment.
//!
//! The rows since then are put through the code that the live chat goes
//! through: a [`Room`] takes them in one by one, and a [`Viewer`] looks at what
//! that leaves. So a moment is drawn the way it was, without this knowing how.

use std::collections::BTreeMap;
use std::collections::HashMap;
use std::collections::HashSet;
use std::num::NonZeroU32;
use std::num::NonZeroU64;

use diesel::dsl::max;
use diesel::prelude::*;
use diesel::sqlite::SqliteConnection;
use siphon_shared::riffle::ChatBadge;
use siphon_shared::riffle::ChatKind;
use siphon_shared::riffle::ChatMessageView;
use siphon_shared::riffle::ChatRoomSnapshot;
use siphon_shared::riffle::ChatRoomStatus;
use siphon_shared::riffle::ChatRoomView;
use siphon_shared::riffle::ChatRow;
use siphon_shared::riffle::ChatUserView;
use siphon_shared::riffle::Delivery;
use siphon_shared::riffle::MessageId;
use siphon_shared::riffle::ModeratedUser;
use siphon_shared::riffle::ModerationAction;
use siphon_shared::riffle::ModerationView;
use siphon_shared::riffle::OwnStanding;
use siphon_shared::riffle::RedemptionView;
use siphon_shared::riffle::ReplyRef;
use siphon_shared::riffle::RewardId;
use siphon_shared::riffle::RoomModes;

use super::Pictures;
use super::Scope;
use super::cards;
use super::code;
use super::code::Moment;
use super::schema::badge;
use super::schema::badge_art;
use super::schema::channel;
use super::schema::cheermote;
use super::schema::cosmetic;
use super::schema::emote;
use super::schema::image;
use super::schema::look;
use super::schema::look_badge;
use super::schema::message;
use super::schema::message_deletion;
use super::schema::message_delivery;
use super::schema::message_emote;
use super::schema::message_notice;
use super::schema::message_reply;
use super::schema::message_reward;
use super::schema::moderation;
use super::schema::paint;
use super::schema::paint_badge;
use super::schema::picture;
use super::schema::pin;
use super::schema::quote;
use super::schema::recall;
use super::schema::redemption;
use super::schema::reward;
use super::schema::reward_label;
use super::schema::room_state;
use super::schema::scope_badge;
use super::schema::scope_cheermote;
use super::schema::scope_emote;
use super::schema::shared_chat;
use super::schema::visit;
use super::write::find_scope;
use super::write::int;
use crate::chat::ChatState;
use crate::chat::Sharer;
use crate::chat::cosmetics::Cosmetic;
use crate::chat::emote::EmoteDef;
use crate::chat::emote::EmoteMap;
use crate::chat::emote::Provider;
use crate::chat::emote::ProviderSets;
use crate::chat::image::ImageKey;
use crate::chat::message::ChatMsg;
use crate::chat::pins::Pin;
use crate::chat::room::RingRow;
use crate::chat::room::Room;
use crate::chat::twitch_art::Badge;
use crate::chat::twitch_art::TwitchArt;
use crate::chat::view::Viewer;
use crate::constants::CHAT_RING_CAP;
use crate::constants::CHAT_SNAPSHOT_RECENT;
use crate::rewards::Rewards;

pub const fn id(stored: i64) -> u64 {
    stored.cast_unsigned()
}

pub fn user(stored: Option<i64>) -> Option<NonZeroU64> {
    stored.and_then(|user| NonZeroU64::new(id(user)))
}

/// A room as the window would have been sent it at `at_ms`, or `None` when it
/// was not open.
pub fn room_at(
    db: &mut SqliteConnection,
    pictures: Pictures,
    room: u64,
    at_ms: i64,
    third_party: bool,
) -> QueryResult<Option<ChatRoomSnapshot>> {
    let at = Moment::end_of_ms(at_ms);
    let visit: Option<(i64, Option<i64>)> = visit::table
        .filter(visit::room.eq(int(room)))
        .filter(visit::opened.le(at.0))
        .order(visit::opened.desc())
        .select((visit::opened, visit::closed))
        .first(db)
        .optional()?;
    let Some((opened, None)) = visit.map(|(opened, closed)| {
        let over = closed.filter(|closed| *closed <= at.0);
        (opened, over)
    }) else {
        return Ok(None);
    };
    let mut reader = Reader::new(db, at, room);
    let state = reader.state(opened)?;
    reader.restore(pictures, &state)?;
    reader.view(&state, third_party).map(Some)
}

/// Something that added a row to the room, by the moment it did.
enum Entry {
    Message { row: i64, past: bool },
    Moderation(ModerationView),
    Redemption(Box<RedemptionView>),
}

pub struct Reader<'a> {
    db: &'a mut SqliteConnection,
    at: Moment,
    room: u64,
    /// Which messages were for the account that was signed in.
    mentions: HashMap<MessageId, bool>,
    /// The names of the only emotes, badges and cheermotes that are read, when
    /// not all are.
    only: Option<Vec<String>>,
}

impl<'a> Reader<'a> {
    pub fn new(db: &'a mut SqliteConnection, at: Moment, room: u64) -> Self {
        Self {
            db,
            at,
            room,
            mentions: HashMap::new(),
            only: None,
        }
    }

    /// One message without the chat around it, as it was drawn at that moment, but
    /// with what became of it since.
    pub fn alone(
        &mut self,
        row: i64,
        pictures: Pictures,
        third_party: bool,
    ) -> QueryResult<ChatMessageView> {
        let then = std::mem::replace(&mut self.at, Moment(i64::MAX));
        let mut msg = self.message(row, row)?;
        msg.deleted |= self.taken_down(row, &msg)?;
        self.at = then;

        let mut names: Vec<String> = msg.text.split_whitespace().map(str::to_owned).collect();
        names.extend(msg.sender.badges.iter().map(|badge| badge.set.clone()));
        if msg.bits.is_some() {
            // `Cheer100` is of the cheermote `cheer`.
            let prefixes = msg.text.split_whitespace().map(|word| {
                let prefix = word.trim_end_matches(|digit: char| digit.is_ascii_digit());
                prefix.to_lowercase()
            });
            names.extend(prefixes);
        }
        names.sort_unstable();
        names.dedup();
        self.only = Some(names);

        let id = msg.id.clone();
        let mut room = Room::new(ChatRoomStatus::Joined);
        room.insert(msg);
        let state = self.around(room)?;
        self.restore(pictures, &state)?;
        let viewer = Viewer {
            chat: &state,
            third_party,
            rewards: &Rewards::default(),
        };
        let room = &state.rooms[&self.room];
        let mut view = viewer.view_of(self.room, room, &room.messages[&id]);
        self.complete(&mut view)?;
        Ok(view)
    }

    /// Whether a timeout, a ban or a cleared chat took a message down: the first
    /// one since, while the message was still in the room.
    fn taken_down(&mut self, row: i64, msg: &ChatMsg) -> QueryResult<bool> {
        let here = int(self.room);
        let sender = msg.sender.id.map(|sender| int(sender.get()));
        let hit: Option<i64> = moderation::table
            .filter(moderation::room.eq(here))
            .filter(moderation::id.gt(row))
            .filter(
                moderation::chatter
                    .is_null()
                    .or(moderation::chatter.is(sender)),
            )
            .order(moderation::id)
            .select(moderation::id)
            .first(self.db)
            .optional()?;
        let Some(hit) = hit else {
            return Ok(false);
        };
        let left: Option<i64> = visit::table
            .filter(visit::room.eq(here))
            .filter(visit::closed.between(row, hit))
            .select(visit::opened)
            .first(self.db)
            .optional()?;
        if left.is_some() {
            return Ok(false);
        }
        let cap = i64::try_from(CHAT_RING_CAP).unwrap_or(i64::MAX);
        let pushed_out: Option<i64> = message::table
            .filter(message::room.eq(here))
            .filter(message::id.gt(row).and(message::id.lt(hit)))
            .order(message::id)
            .select(message::id)
            .offset(cap - 1)
            .first(self.db)
            .optional()?;
        Ok(pushed_out.is_none())
    }

    /// The chat at that moment.
    fn state(&mut self, opened: i64) -> QueryResult<ChatState> {
        let mut room = self.modes(opened)?;
        for (_, entry) in self.entries(opened)? {
            match entry {
                Entry::Message { row, past: false } => room.insert(self.message(row, row)?),
                Entry::Message { row, past: true } => {
                    room.insert_past(self.message(row, row)?);
                }
                Entry::Moderation(row) => {
                    room.take_down(match &row.action {
                        ModerationAction::Clear => None,
                        ModerationAction::Timeout { user, .. } | ModerationAction::Ban(user) => {
                            Some(user.id)
                        }
                    });
                    room.push(RingRow::Moderation(row));
                }
                Entry::Redemption(row) => room.push(RingRow::Redemption(row)),
            }
        }
        room.pinned = self.pin()?;
        self.around(room)
    }

    /// Puts a room among what its messages are drawn with.
    fn around(&mut self, mut room: Room) -> QueryResult<ChatState> {
        let mut state = ChatState::new(None, None);
        room.emotes.sets = self.sets(Scope::Room(self.room))?;
        let icon = room.emotes.twitch.points_icon.take();
        room.emotes.twitch = self.art(Scope::Room(self.room))?;
        room.emotes.twitch.points_icon = icon;
        state.globals.sets = self.sets(Scope::Everywhere)?;
        state.globals.twitch = self.art(Scope::Everywhere)?;

        let pinned = room.pinned.as_ref().map(|pin| &pin.message);
        let messages = || room.messages.values().chain(pinned);
        let mut chatters: Vec<u64> = messages()
            .filter_map(|msg| msg.sender.id)
            .chain(room.redemptions().filter_map(|redeemed| redeemed.user.id))
            .map(NonZeroU64::get)
            .collect();
        chatters.sort_unstable();
        chatters.dedup();
        for chatter in chatters {
            let emotes = self.personal(chatter)?;
            if !emotes.is_empty() {
                state.personal.merged.insert(chatter, emotes);
            }
            let worn = self.cosmetic(chatter)?;
            state.cosmetics.known.insert(chatter, worn);
        }
        let mut sources: Vec<u64> = messages()
            .filter_map(|msg| msg.source)
            .chain(room.shared_with.iter().copied())
            .collect();
        sources.sort_unstable();
        sources.dedup();
        for source in sources {
            if let Some(sharer) = self.sharer(source)? {
                state.sharers.known.insert(source, sharer);
            }
        }
        state.rooms.insert(self.room, room);
        Ok(state)
    }

    /// A room with nothing in it but its state.
    fn modes(&mut self, opened: i64) -> QueryResult<Room> {
        type Row = (i64, Option<i64>, Option<i64>, i64, i64, i64, Option<i64>);

        let state: Option<Row> = room_state::table
            .filter(room_state::room.eq(int(self.room)))
            .filter(room_state::since.between(opened, self.at.0))
            .order(room_state::since.desc())
            .select((
                room_state::joined,
                room_state::slow,
                room_state::followers,
                room_state::emote_only,
                room_state::subs_only,
                room_state::unique_only,
                room_state::points_icon,
            ))
            .first(self.db)
            .optional()?;
        let Some((joined, slow, followers, emote_only, subs_only, unique_only, icon)) = state
        else {
            return Ok(Room::new(ChatRoomStatus::Joining));
        };
        let mut room = Room::new(if joined == 0 {
            ChatRoomStatus::Joining
        } else {
            ChatRoomStatus::Joined
        });
        room.modes = RoomModes {
            slow_seconds: slow.and_then(|seconds| seconds.try_into().ok()),
            followers_only: code::read_followers(followers)?,
            emote_only: emote_only != 0,
            subs_only: subs_only != 0,
            r9k: unique_only != 0,
        };
        room.emotes.twitch.points_icon = self.maybe_image(icon)?;
        let partners: Vec<i64> = shared_chat::table
            .filter(shared_chat::room.eq(int(self.room)))
            .filter(shared_chat::since.le(self.at.0))
            .filter(
                shared_chat::until
                    .is_null()
                    .or(shared_chat::until.gt(self.at.0)),
            )
            .order(shared_chat::position)
            .select(shared_chat::partner)
            .load(self.db)?;
        room.shared_with = partners.into_iter().map(id).collect();
        Ok(room)
    }

    /// Everything that is needed to fill the room, in the order it came.
    fn entries(&mut self, opened: i64) -> QueryResult<BTreeMap<i64, Entry>> {
        type Moderated = (i64, i64, Option<i64>, Option<i64>, Option<String>);

        let from = self.reach(opened)?;
        let here = int(self.room);
        let mut entries = BTreeMap::new();

        let messages: Vec<(i64, i64)> = message::table
            .filter(message::room.eq(here))
            .filter(message::id.between(from, self.at.0))
            .select((message::id, message::flags))
            .load(self.db)?;
        for (row, flags) in messages {
            if flags & code::ASIDE == 0 {
                let past = flags & code::PAST != 0;
                entries.insert(row, Entry::Message { row, past });
            }
        }
        let recalled: Vec<(i64, i64)> = recall::table
            .filter(recall::room.eq(here))
            .filter(recall::id.between(from, self.at.0))
            .select((recall::id, recall::message))
            .load(self.db)?;
        for (at, row) in recalled {
            entries.insert(at, Entry::Message { row, past: true });
        }

        let moderated: Vec<Moderated> = moderation::table
            .filter(moderation::room.eq(here))
            .filter(moderation::id.between(from, self.at.0))
            .select((
                moderation::id,
                moderation::lag,
                moderation::chatter,
                moderation::seconds,
                moderation::name,
            ))
            .load(self.db)?;
        for (at, lag, chatter, seconds, name) in moderated {
            let hit = user(chatter).map(|id| ModeratedUser {
                id,
                display_name: name.unwrap_or_default(),
                blocked: false,
            });
            let seconds = seconds.and_then(|seconds| NonZeroU32::new(seconds.try_into().ok()?));
            let action = match (hit, seconds) {
                (None, _) => ModerationAction::Clear,
                (Some(user), Some(seconds)) => ModerationAction::Timeout { user, seconds },
                (Some(user), None) => ModerationAction::Ban(user),
            };
            let row = ModerationView {
                channel: self.room,
                at_ms: Moment(at).ms() - lag,
                action,
            };
            entries.insert(at, Entry::Moderation(row));
        }

        let redeemed: Vec<(i64, i64, Vec<u8>, i64, i64)> = redemption::table
            .filter(redemption::room.eq(here))
            .filter(redemption::id.between(from, self.at.0))
            .select((
                redemption::id,
                redemption::lag,
                redemption::uuid,
                redemption::look,
                redemption::reward,
            ))
            .load(self.db)?;
        for (at, lag, uuid, look, reward) in redeemed {
            // What it cost then: the price can have changed since.
            let (title, cost) = self.label(reward, Moment(at))?;
            let row = RedemptionView {
                channel: self.room,
                id: code::read_u128(&uuid)?,
                user: self.look(look)?,
                reward: self.reward(reward)?,
                title: title.unwrap_or_default(),
                cost: cost.unwrap_or_default(),
                at_ms: Moment(at).ms() - lag,
            };
            entries.insert(at, Entry::Redemption(Box::new(row)));
        }
        Ok(entries)
    }

    /// How far back to start: a room holds only so many rows, and once that
    /// many were added at its end, nothing of what was there before is left.
    fn reach(&mut self, opened: i64) -> QueryResult<i64> {
        let cap = i64::try_from(CHAT_RING_CAP).unwrap_or(i64::MAX);
        let here = int(self.room);
        let at = self.at.0;
        let mut newest: Vec<i64> = message::table
            .filter(message::room.eq(here))
            .filter(message::id.between(opened, at))
            // Neither from Twitch's history nor aside: at the end.
            .filter(message::flags.lt(code::PAST))
            .order(message::id.desc())
            .select(message::id)
            .limit(cap)
            .load(self.db)?;
        newest.extend(
            moderation::table
                .filter(moderation::room.eq(here))
                .filter(moderation::id.between(opened, at))
                .order(moderation::id.desc())
                .select(moderation::id)
                .limit(cap)
                .load::<i64>(self.db)?,
        );
        newest.extend(
            redemption::table
                .filter(redemption::room.eq(here))
                .filter(redemption::id.between(opened, at))
                .order(redemption::id.desc())
                .select(redemption::id)
                .limit(cap)
                .load::<i64>(self.db)?,
        );
        newest.sort_unstable_by(|a, b| b.cmp(a));
        Ok(newest.get(CHAT_RING_CAP - 1).copied().unwrap_or(opened))
    }

    /// One message, as it was at that moment. `came` is when it got into the
    /// room.
    fn message(&mut self, row: i64, came: i64) -> QueryResult<ChatMsg> {
        #[derive(Queryable)]
        struct Stored {
            uuid: Vec<u8>,
            lag: i64,
            look: Option<i64>,
            flags: i64,
            kind: i64,
            detail: Option<i64>,
            bits: Option<i64>,
            source: Option<i64>,
            text: String,
        }

        let stored: Stored = message::table
            .find(row)
            .select((
                message::uuid,
                message::lag,
                message::look,
                message::flags,
                message::kind,
                message::detail,
                message::bits,
                message::source,
                message::text,
            ))
            .first(self.db)?;
        let sender = match stored.look {
            Some(look) => self.look(look)?,
            None => nobody(),
        };
        let kind = {
            let db = std::cell::RefCell::new(&mut *self.db);
            code::read_kind(
                stored.kind,
                stored.detail,
                || {
                    message_notice::table
                        .find(row)
                        .select((
                            message_notice::words,
                            message_notice::recipient,
                            message_notice::name,
                        ))
                        .first(&mut **db.borrow_mut())
                },
                || {
                    let (uuid, automatic): (Option<Vec<u8>>, Option<i64>) = message_reward::table
                        .inner_join(reward::table)
                        .filter(message_reward::message.eq(row))
                        .select((reward::uuid, reward::automatic))
                        .first(&mut **db.borrow_mut())?;
                    code::read_reward(uuid.as_deref(), automatic)
                },
            )?
        };
        let id = code::read_uuid(&stored.uuid, stored.flags & code::LOCAL != 0)?;
        self.mentions
            .insert(id.clone(), stored.flags & code::MENTION != 0);

        let drawn: Vec<(i64, i64, code::StoredImage)> = message_emote::table
            .inner_join(image::table)
            .filter(message_emote::message.eq(row))
            .order(message_emote::start)
            .select((
                message_emote::start,
                message_emote::length,
                (image::source, image::key, image::text),
            ))
            .load(self.db)?;
        let mut twitch = Vec::with_capacity(drawn.len());
        for (start, length, stored) in drawn {
            let ImageKey::TwitchEmote(emote) = code::read_image(&stored)? else {
                return Err(code::unknown("emote"));
            };
            let start = usize::try_from(start).map_err(|_| code::unknown("emote"))?;
            let length = usize::try_from(length).map_err(|_| code::unknown("emote"))?;
            twitch.push((start, start + length, emote));
        }
        let deleted: Option<i64> = message_deletion::table
            .find(row)
            .select(message_deletion::at)
            .first(self.db)
            .optional()?;
        let delivery: Option<i64> = message_delivery::table
            .filter(message_delivery::message.eq(row))
            .filter(message_delivery::since.le(self.at.0))
            .order(message_delivery::since.desc())
            .select(message_delivery::delivery)
            .first(self.db)
            .optional()?;
        Ok(ChatMsg {
            twitch,
            reply: self.reply(row)?,
            bits: stored.bits.and_then(|bits| bits.try_into().ok()),
            first_msg: stored.flags & code::FIRST != 0,
            deleted: deleted.is_some_and(|deleted| (came..=self.at.0).contains(&deleted)),
            delivery: delivery.map_or(Ok(Delivery::Sent), code::read_delivery)?,
            source: stored.source.map(self::id),
            ..ChatMsg::plain(id, sender, Moment(row).ms() - stored.lag, kind, stored.text)
        })
    }

    fn reply(&mut self, row: i64) -> QueryResult<Option<ReplyRef>> {
        type Row = (Option<i64>, Option<i64>, Option<Vec<u8>>);

        let reply: Option<Row> = message_reply::table
            .find(row)
            .select((
                message_reply::parent,
                message_reply::quote,
                message_reply::thread,
            ))
            .first(self.db)
            .optional()?;
        let Some((parent, quoted, thread)) = reply else {
            return Ok(None);
        };
        let (uuid, chatter, name, text): (Vec<u8>, Option<i64>, String, String) =
            if let Some(parent) = parent {
                let (uuid, look, text): (Vec<u8>, Option<i64>, String) = message::table
                    .find(parent)
                    .select((message::uuid, message::look, message::text))
                    .first(self.db)?;
                let by: Option<(Option<i64>, String)> = match look {
                    Some(look) => look::table
                        .find(look)
                        .select((look::chatter, look::name))
                        .first(self.db)
                        .optional()?,
                    None => None,
                };
                let (chatter, name) = by.unwrap_or_default();
                (uuid, chatter, name, text)
            } else {
                quote::table
                    .find(quoted.unwrap_or_default())
                    .select((quote::uuid, quote::chatter, quote::name, quote::text))
                    .first(self.db)?
            };
        Ok(Some(ReplyRef {
            parent_id: code::read_uuid(&uuid, false)?,
            thread_root_id: thread
                .map(|thread| code::read_uuid(&thread, false))
                .transpose()?,
            sender: user(chatter),
            sender_display_name: name,
            body: text,
            sender_blocked: false,
        }))
    }

    fn look(&mut self, row: i64) -> QueryResult<ChatUserView> {
        let (chatter, color, name, login): (Option<i64>, Option<i64>, String, Option<String>) =
            look::table
                .find(row)
                .select((look::chatter, look::color, look::name, look::login))
                .first(self.db)?;
        let worn: Vec<(String, String)> = look_badge::table
            .inner_join(badge::table)
            .filter(look_badge::look.eq(row))
            .order(look_badge::position)
            .select((badge::name, badge::version))
            .load(self.db)?;
        Ok(ChatUserView {
            seven_tv: None,
            id: user(chatter),
            login: login.unwrap_or_else(|| name.to_lowercase()),
            display_name: name,
            color: color.map(code::read_color).transpose()?,
            badges: worn
                .into_iter()
                .map(|(set, version)| ChatBadge {
                    set,
                    version,
                    title: None,
                    image: None,
                })
                .collect(),
            blocked: false,
        })
    }

    fn pin(&mut self) -> QueryResult<Option<Pin>> {
        type Row = (i64, i64, Vec<u8>, Option<i64>, Option<i64>, String);

        let pinned: Option<Row> = pin::table
            .filter(pin::room.eq(int(self.room)))
            .filter(pin::id.le(self.at.0))
            .filter(pin::until.is_null().or(pin::until.gt(self.at.0)))
            .order(pin::id.desc())
            .select((
                pin::id,
                pin::message,
                pin::uuid,
                pin::ends,
                pin::pinner,
                pin::name,
            ))
            .first(self.db)
            .optional()?;
        pinned
            .map(|(at, message, uuid, ends_at_ms, by, by_display_name)| {
                Ok(Pin {
                    id: code::read_uuid(&uuid, false)?.to_string(),
                    message: self.message(message, at)?,
                    by: user(by),
                    by_display_name,
                    ends_at_ms,
                })
            })
            .transpose()
    }

    fn image(&mut self, row: i64) -> QueryResult<ImageKey> {
        let stored: code::StoredImage = image::table
            .find(row)
            .select((image::source, image::key, image::text))
            .first(self.db)?;
        code::read_image(&stored)
    }

    fn maybe_image(&mut self, row: Option<i64>) -> QueryResult<Option<ImageKey>> {
        row.map(|row| self.image(row)).transpose()
    }

    /// The emotes that held in a scope, by provider.
    fn emotes(&mut self, of: Scope) -> QueryResult<[EmoteMap; Provider::ALL.len()]> {
        type Row = (code::StoredImage, String, i64, i64, i64, i64);

        let mut emotes: [EmoteMap; Provider::ALL.len()] = Default::default();
        let Some(of) = find_scope(self.db, of)? else {
            return Ok(emotes);
        };
        let mut held = scope_emote::table
            .inner_join(emote::table.inner_join(image::table))
            .filter(scope_emote::scope.eq(of))
            .filter(scope_emote::since.le(self.at.0))
            .filter(
                scope_emote::until
                    .is_null()
                    .or(scope_emote::until.gt(self.at.0)),
            )
            .select((
                (image::source, image::key, image::text),
                emote::code,
                emote::provider,
                emote::animated,
                emote::zero_width,
                emote::effects,
            ))
            .into_boxed();
        if let Some(only) = &self.only {
            held = held.filter(emote::code.eq_any(only));
        }
        let held: Vec<Row> = held.load(self.db)?;
        for (stored, name, provider, animated, zero_width, effects) in held {
            let provider = code::read_provider(provider)?;
            emotes[provider as usize].insert(
                name.into(),
                EmoteDef {
                    provider,
                    image: code::read_image(&stored)?,
                    animated: animated != 0,
                    zero_width: zero_width != 0,
                    modifier_flags: effects.try_into().map_err(|_| code::unknown("effect"))?,
                },
            );
        }
        Ok(emotes)
    }

    fn sets(&mut self, of: Scope) -> QueryResult<ProviderSets> {
        let mut sets = ProviderSets::default();
        for (provider, emotes) in Provider::ALL.into_iter().zip(self.emotes(of)?) {
            sets.replace(provider, emotes, false);
        }
        Ok(sets)
    }

    /// A chatter's own emotes. 7TV's go before BTTV's, and those before FFZ's.
    fn personal(&mut self, chatter: u64) -> QueryResult<EmoteMap> {
        let emotes = self.emotes(Scope::Chatter(chatter))?;
        Ok(emotes.into_iter().rev().flatten().collect())
    }

    /// Twitch's badges and cheermotes in a scope.
    fn art(&mut self, of: Scope) -> QueryResult<TwitchArt> {
        type Drawn = (String, String, Option<String>, code::StoredImage);

        let mut art = TwitchArt::default();
        let Some(of) = find_scope(self.db, of)? else {
            return Ok(art);
        };
        let mut badges = scope_badge::table
            .inner_join(
                badge_art::table
                    .inner_join(badge::table)
                    .inner_join(image::table),
            )
            .filter(scope_badge::scope.eq(of))
            .filter(scope_badge::since.le(self.at.0))
            .filter(
                scope_badge::until
                    .is_null()
                    .or(scope_badge::until.gt(self.at.0)),
            )
            .select((
                badge::name,
                badge::version,
                badge_art::title,
                (image::source, image::key, image::text),
            ))
            .into_boxed();
        if let Some(only) = &self.only {
            badges = badges.filter(badge::name.eq_any(only));
        }
        let badges: Vec<Drawn> = badges.load(self.db)?;
        for (name, version, title, stored) in badges {
            let image = code::read_image(&stored)?;
            let versions = art.badges.entry(name).or_default();
            versions.insert(version, Badge { image, title });
        }
        let mut cheers = scope_cheermote::table
            .inner_join(cheermote::table.inner_join(image::table))
            .filter(scope_cheermote::scope.eq(of))
            .filter(scope_cheermote::since.le(self.at.0))
            .filter(
                scope_cheermote::until
                    .is_null()
                    .or(scope_cheermote::until.gt(self.at.0)),
            )
            .select((
                cheermote::prefix,
                cheermote::bits,
                (image::source, image::key, image::text),
            ))
            .into_boxed();
        if let Some(only) = &self.only {
            cheers = cheers.filter(cheermote::prefix.eq_any(only));
        }
        let cheers: Vec<(String, i64, code::StoredImage)> = cheers.load(self.db)?;
        for (prefix, bits, stored) in cheers {
            let bits = bits.try_into().map_err(|_| code::unknown("cheermote"))?;
            let tiers = art.cheers.entry(prefix).or_default();
            tiers.insert(bits, code::read_image(&stored)?);
        }
        Ok(art)
    }

    /// The 7TV paint and badge a chatter wore.
    fn cosmetic(&mut self, chatter: u64) -> QueryResult<Option<Cosmetic>> {
        let worn: Option<(Option<i64>, Option<i64>)> = cosmetic::table
            .filter(cosmetic::chatter.eq(int(chatter)))
            .filter(cosmetic::since.le(self.at.0))
            .order(cosmetic::since.desc())
            .select((cosmetic::paint, cosmetic::badge))
            .first(self.db)
            .optional()?;
        let (painted, badged) = worn.unwrap_or_default();
        if painted.is_none() && badged.is_none() {
            return Ok(None);
        }
        let mut worn = Cosmetic::default();
        if let Some(painted) = painted {
            let (drawn, gradient, shadow): (Option<i64>, Option<String>, Option<String>) =
                paint::table
                    .find(painted)
                    .select((paint::image, paint::gradient, paint::shadow))
                    .first(self.db)?;
            worn.picture = self.maybe_image(drawn)?;
            worn.paint = gradient;
            worn.shadow = shadow;
        }
        if let Some(badged) = badged {
            let (drawn, title): (Option<i64>, Option<String>) = paint_badge::table
                .find(badged)
                .select((paint_badge::image, paint_badge::title))
                .first(self.db)?;
            worn.badge = self.maybe_image(drawn)?;
            worn.badge_title = title;
        }
        Ok(Some(worn))
    }

    /// A channel of a shared chat, by the name it had.
    fn sharer(&mut self, source: u64) -> QueryResult<Option<Sharer>> {
        let known: Option<(String, Option<i64>)> = channel::table
            .filter(channel::id.eq(int(source)))
            .filter(channel::since.le(self.at.0))
            .order(channel::since.desc())
            .select((channel::name, channel::picture))
            .first(self.db)
            .optional()?;
        known
            .map(|(name, drawn)| {
                Ok(Sharer {
                    id: source,
                    name,
                    picture: self.maybe_image(drawn)?,
                })
            })
            .transpose()
    }

    fn reward(&mut self, row: i64) -> QueryResult<RewardId> {
        let (uuid, automatic): (Option<Vec<u8>>, Option<i64>) = reward::table
            .find(row)
            .select((reward::uuid, reward::automatic))
            .first(self.db)?;
        code::read_reward(uuid.as_deref(), automatic)
    }

    /// What a reward was called and cost.
    fn label(&mut self, row: i64, at: Moment) -> QueryResult<(Option<String>, Option<u64>)> {
        let since: Option<i64> = reward_label::table
            .filter(reward_label::reward.eq(row))
            .filter(reward_label::since.le(at.0))
            .select(max(reward_label::since))
            .first(self.db)?;
        let Some(since) = since else {
            return Ok((None, None));
        };
        let (title, cost): (Option<String>, Option<i64>) = reward_label::table
            .find((row, since))
            .select((reward_label::title, reward_label::cost))
            .first(self.db)?;
        Ok((title, cost.map(id)))
    }

    /// Puts back the pictures the chat draws that the cache has dropped.
    fn restore(&mut self, pictures: Pictures, state: &ChatState) -> QueryResult<()> {
        let mut drawn: HashSet<ImageKey> = HashSet::new();
        let viewer = Viewer {
            chat: state,
            third_party: true,
            rewards: &Rewards::default(),
        };
        for room in state.rooms.values() {
            let pinned = room.pinned.as_ref().map(|pin| &pin.message);
            for msg in room.ring_messages().chain(pinned) {
                drawn.extend(viewer.draws(room, msg));
            }
            drawn.extend(room.emotes.twitch.points_icon.clone());
        }
        let worn = state.cosmetics.known.values().flatten();
        drawn.extend(worn.flat_map(Cosmetic::pictures).cloned());
        for key in drawn.iter().filter(|key| !(pictures.has)(key.id())) {
            let (source, stored, _) = code::image(key);
            let bytes: Option<Vec<u8>> = image::table
                .inner_join(picture::table)
                .filter(image::source.eq(source))
                .filter(image::key.eq(stored))
                .select(picture::bytes)
                .first(self.db)
                .optional()?;
            if let Some(bytes) = bytes {
                (pictures.write)(key.id(), &bytes);
            }
        }
        Ok(())
    }

    /// Fills in what a room does not know of a message.
    fn complete(&mut self, msg: &mut ChatMessageView) -> QueryResult<()> {
        msg.mention = self.mentions.get(&msg.id) == Some(&true);
        if let ChatKind::Redeemed {
            reward,
            title,
            cost,
        } = &mut msg.kind
        {
            (*title, *cost) = self.reward_label(*reward)?;
        }
        Ok(())
    }

    fn view(&mut self, state: &ChatState, third_party: bool) -> QueryResult<ChatRoomSnapshot> {
        let viewer = Viewer {
            chat: state,
            third_party,
            rewards: &Rewards::default(),
        };
        let room = &state.rooms[&self.room];
        let mut recent: Vec<ChatRow> = room
            .ring
            .iter()
            .skip(room.ring.len().saturating_sub(CHAT_SNAPSHOT_RECENT))
            .filter_map(|row| viewer.row_view(self.room, room, row))
            .collect();
        let mut pinned = viewer.pin_view(self.room, room);
        let messages = recent.iter_mut().filter_map(|row| match row {
            ChatRow::Message(msg) => Some(msg),
            ChatRow::Moderation(_) | ChatRow::Redemption(_) => None,
        });
        for msg in messages.chain(pinned.as_mut().map(|pin| &mut pin.message)) {
            self.complete(msg)?;
        }
        let view = ChatRoomView {
            channel: self.room,
            status: room.status.clone(),
            room_state: room.modes,
            own_mod: false,
            own_vip: false,
            own_standing: OwnStanding::default(),
            own_ban: None,
            shared_with: viewer.sharer_names(room),
            followed: Vec::new(),
            points_icon: room.emotes.twitch.points_icon.as_ref().map(ImageKey::id),
            pinned,
            prediction: cards::prediction_at(self.db, self.room, self.at)?,
            poll: cards::poll_at(self.db, self.room, self.at)?,
            raid: cards::raid_at(self.db, self.room, self.at)?,
            train: cards::hype_train_at(self.db, self.room, self.at)?,
        };
        Ok(ChatRoomSnapshot { view, recent })
    }

    /// What a reward was called and cost at that moment.
    fn reward_label(&mut self, id: RewardId) -> QueryResult<(Option<String>, Option<u64>)> {
        let (uuid, automatic) = code::reward(id);
        let row: Option<i64> = reward::table
            .filter(reward::room.eq(int(self.room)))
            .filter(reward::uuid.is(uuid.as_ref().map(<[u8; 16]>::as_slice)))
            .filter(reward::automatic.is(automatic))
            .select(reward::id)
            .first(self.db)
            .optional()?;
        row.map_or(Ok((None, None)), |row| self.label(row, self.at))
    }
}

/// The sender of a line that nobody wrote.
const fn nobody() -> ChatUserView {
    ChatUserView {
        seven_tv: None,
        id: None,
        login: String::new(),
        display_name: String::new(),
        color: None,
        badges: Vec::new(),
        blocked: false,
    }
}
