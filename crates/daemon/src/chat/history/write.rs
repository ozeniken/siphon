//! Writes chat to the database, one event at a time.

use std::collections::HashMap;
use std::num::NonZeroU64;

use diesel::connection::AnsiTransactionManager;
use diesel::connection::TransactionManager as _;
use diesel::prelude::*;
use diesel::sqlite::SqliteConnection;
use siphon_shared::riffle::ChatBadge;
use siphon_shared::riffle::ChatKind;
use siphon_shared::riffle::ChatUserView;
use siphon_shared::riffle::Delivery;
use siphon_shared::riffle::GiftRecipient;
use siphon_shared::riffle::MessageId;
use siphon_shared::riffle::ModerationAction;
use siphon_shared::riffle::ModerationView;
use siphon_shared::riffle::PictureId;
use siphon_shared::riffle::RedemptionView;
use siphon_shared::riffle::ReplyRef;
use siphon_shared::riffle::RewardId;

use super::Arrival;
use super::Event;
use super::RoomLook;
use super::Scope;
use super::cards;
use super::cards::Ballot;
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
use super::schema::scope;
use super::schema::scope_badge;
use super::schema::scope_cheermote;
use super::schema::scope_emote;
use super::schema::shared_chat;
use super::schema::visit;
use crate::chat::Sharer;
use crate::chat::cosmetics::Cosmetic;
use crate::chat::emote::EmoteMap;
use crate::chat::emote::Provider;
use crate::chat::image::ImageKey;
use crate::chat::message::ChatMsg;
use crate::chat::pins::Pin;
use crate::chat::twitch_art::TwitchArt;
use crate::constants::CHAT_RING_CAP;

/// The row of `scope` that stands for every room.
pub const EVERYWHERE: i64 = 1;

/// How far back a message can be that something happens to: it has to be on
/// screen, or in what Twitch sends of the past.
const REACH: usize = 2 * CHAT_RING_CAP;

/// Ids fit: Twitch's have about ten digits.
pub const fn int(id: u64) -> i64 {
    id.cast_signed()
}

pub const fn user(id: NonZeroU64) -> i64 {
    int(id.get())
}

pub struct Writer {
    pub db: SqliteConnection,
    /// The newest moment in the database.
    pub last: Moment,
    /// Reads a downloaded picture.
    pub read_picture: fn(PictureId) -> Option<Vec<u8>>,
}

impl Writer {
    /// Takes over a database that nobody writes to any more.
    pub fn new(
        mut db: SqliteConnection,
        read_picture: fn(PictureId) -> Option<Vec<u8>>,
    ) -> QueryResult<Self> {
        let last = newest(&mut db)?;
        let mut writer = Self {
            db,
            last,
            read_picture,
        };
        // Whoever wrote last did not get to say goodbye.
        writer.close_visits(last)?;
        Ok(writer)
    }

    /// Ends the visits that are still open.
    pub fn close_visits(&mut self, at: Moment) -> QueryResult<()> {
        let open: Vec<i64> = visit::table
            .filter(visit::closed.is_null())
            .select(visit::room)
            .load(&mut self.db)?;
        for room in open {
            self.close(at, room)?;
        }
        Ok(())
    }

    /// Ends the visit to a room, and what was only known during it.
    fn close(&mut self, at: Moment, room: i64) -> QueryResult<()> {
        diesel::update(visit::table)
            .filter(visit::room.eq(room))
            .filter(visit::closed.is_null())
            .set(visit::closed.eq(at.0))
            .execute(&mut self.db)?;
        diesel::update(pin::table)
            .filter(pin::room.eq(room))
            .filter(pin::until.is_null())
            .set(pin::until.eq(at.0))
            .execute(&mut self.db)?;
        diesel::update(shared_chat::table)
            .filter(shared_chat::room.eq(room))
            .filter(shared_chat::until.is_null())
            .set(shared_chat::until.eq(at.0))
            .execute(&mut self.db)?;
        self.close_cards(at, room)
    }

    /// Writes one event down, or nothing of it when that fails.
    pub fn apply_whole(&mut self, ms: i64, event: Event) -> QueryResult<()> {
        AnsiTransactionManager::begin_transaction(&mut self.db)?;
        let applied = self.apply(ms, event);
        if applied.is_ok() {
            AnsiTransactionManager::commit_transaction(&mut self.db)
        } else {
            AnsiTransactionManager::rollback_transaction(&mut self.db)?;
            applied
        }
    }

    /// Writes one event down. `ms` is the clock when it happened.
    fn apply(&mut self, ms: i64, event: Event) -> QueryResult<()> {
        let at = self.last.next(ms);
        self.last = at;
        match event {
            Event::Opened(room) => diesel::insert_into(visit::table)
                .values((visit::room.eq(int(room)), visit::opened.eq(at.0)))
                .execute(&mut self.db)
                .map(drop),
            Event::Closed(room) => self.close(at, int(room)),
            Event::Room(room, state) => self.room_state(at, room, &state),
            Event::Message {
                room,
                msg,
                mention,
                arrival,
            } => self.arrive(at, room, &msg, mention, arrival).map(drop),
            Event::Became { room, was, msg } => self.become_message(at, room, &was, &msg),
            Event::Delivered(room, id, delivery) => self.delivered(at, room, &id, delivery),
            Event::Deleted(room, id) => self.deleted(at, room, &id),
            Event::Moderation(action) => self.moderation(at, &action),
            Event::Redemption(redeemed) => self.redemption(at, &redeemed),
            Event::Label {
                room,
                reward,
                title,
                cost,
            } => self.label(at, room, reward, title, cost).map(drop),
            Event::Pinned { room, pin, mention } => self.pinned(at, room, pin.as_deref(), mention),
            Event::Prediction(room, prediction) => {
                let ballot = prediction.as_deref().map(Ballot::from);
                self.ballot(at, room, cards::PREDICTION, ballot)
            }
            Event::Poll(room, poll) => {
                self.ballot(at, room, cards::POLL, poll.as_deref().map(Ballot::from))
            }
            Event::Raid(room, raid) => self.raid(at, room, raid.as_deref()),
            Event::HypeTrain(room, train) => self.hype_train(at, room, train.as_ref()),
            Event::Emotes(of, provider, emotes) => self.emotes(at, of, provider, &emotes),
            Event::Art(of, art) => self.art(at, of, &art),
            Event::Cosmetic(chatter, worn) => self.cosmetic(at, chatter, worn.as_ref()),
            Event::Sharer(sharer) => self.sharer(at, &sharer),
            Event::SharedWith(room, partners) => self.shared_with(at, room, &partners),
            Event::Picture(key) => self.picture(&key),
        }
    }

    fn image(&mut self, key: &ImageKey) -> QueryResult<i64> {
        let (source, key, text) = code::image(key);
        let known = image::table
            .filter(image::source.eq(source).and(image::key.eq(&key)))
            .select(image::id)
            .first(&mut self.db)
            .optional()?;
        known.map_or_else(
            || {
                diesel::insert_into(image::table)
                    .values((
                        image::source.eq(source),
                        image::key.eq(&key),
                        image::text.eq(text),
                    ))
                    .returning(image::id)
                    .get_result(&mut self.db)
            },
            Ok,
        )
    }

    fn maybe_image(&mut self, key: Option<&ImageKey>) -> QueryResult<Option<i64>> {
        key.map(|key| self.image(key)).transpose()
    }

    /// Keeps the picture behind a key, unless it is there already.
    fn picture(&mut self, key: &ImageKey) -> QueryResult<()> {
        let named = self.image(key)?;
        let kept: Option<i64> = image::table
            .find(named)
            .select(image::picture)
            .first(&mut self.db)?;
        if kept.is_some() {
            return Ok(());
        }
        let Some(bytes) = (self.read_picture)(key.id()) else {
            return Ok(());
        };
        let hash = xxhash_rust::xxh3::xxh3_128(&bytes).to_be_bytes();
        let same = picture::table
            .filter(picture::hash.eq(&hash[..]))
            .select(picture::id)
            .first::<i64>(&mut self.db)
            .optional()?;
        let kept = if let Some(same) = same {
            same
        } else {
            diesel::insert_into(picture::table)
                .values((picture::hash.eq(&hash[..]), picture::bytes.eq(bytes)))
                .returning(picture::id)
                .get_result(&mut self.db)?
        };
        diesel::update(image::table.find(named))
            .set(image::picture.eq(kept))
            .execute(&mut self.db)
            .map(drop)
    }

    fn scope(&mut self, of: Scope) -> QueryResult<i64> {
        let (room, chatter) = match of {
            Scope::Everywhere => return Ok(EVERYWHERE),
            Scope::Room(id) => (Some(int(id)), None),
            Scope::Chatter(id) => (None, Some(int(id))),
        };
        if let Some(known) = find_scope(&mut self.db, of)? {
            return Ok(known);
        }
        diesel::insert_into(scope::table)
            .values((scope::room.eq(room), scope::chatter.eq(chatter)))
            .returning(scope::id)
            .get_result(&mut self.db)
    }

    /// One provider's emotes are these from now on.
    fn emotes(
        &mut self,
        at: Moment,
        of: Scope,
        provider: Provider,
        emotes: &EmoteMap,
    ) -> QueryResult<()> {
        let provider = code::provider(provider);
        let of = self.scope(of)?;
        let held: Vec<(i64, i64)> = scope_emote::table
            .inner_join(emote::table)
            .filter(scope_emote::scope.eq(of))
            .filter(scope_emote::until.is_null())
            .filter(emote::provider.eq(provider))
            .select((scope_emote::emote, scope_emote::since))
            .load(&mut self.db)?;
        let mut held: HashMap<i64, i64> = held.into_iter().collect();
        for (name, def) in emotes {
            let drawn = self.image(&def.image)?;
            let effects = i64::from(def.modifier_flags);
            let row = (
                emote::image.eq(drawn),
                emote::code.eq(&**name),
                emote::provider.eq(provider),
                emote::animated.eq(i64::from(def.animated)),
                emote::zero_width.eq(i64::from(def.zero_width)),
                emote::effects.eq(effects),
            );
            let known = emote::table
                .filter(emote::image.eq(drawn).and(emote::code.eq(&**name)))
                .filter(emote::provider.eq(provider))
                .filter(emote::animated.eq(i64::from(def.animated)))
                .filter(emote::zero_width.eq(i64::from(def.zero_width)))
                .filter(emote::effects.eq(effects))
                .select(emote::id)
                .first(&mut self.db)
                .optional()?;
            let id: i64 = match known {
                Some(id) => id,
                None => diesel::insert_into(emote::table)
                    .values(row)
                    .returning(emote::id)
                    .get_result(&mut self.db)?,
            };
            if held.remove(&id).is_none() {
                diesel::insert_into(scope_emote::table)
                    .values((
                        scope_emote::scope.eq(of),
                        scope_emote::emote.eq(id),
                        scope_emote::since.eq(at.0),
                    ))
                    .execute(&mut self.db)?;
            }
        }
        for (id, since) in held {
            diesel::update(scope_emote::table.find((of, id, since)))
                .set(scope_emote::until.eq(at.0))
                .execute(&mut self.db)?;
        }
        Ok(())
    }

    fn badge(&mut self, name: &str, version: &str) -> QueryResult<i64> {
        let known = badge::table
            .filter(badge::name.eq(name).and(badge::version.eq(version)))
            .select(badge::id)
            .first(&mut self.db)
            .optional()?;
        known.map_or_else(
            || {
                diesel::insert_into(badge::table)
                    .values((badge::name.eq(name), badge::version.eq(version)))
                    .returning(badge::id)
                    .get_result(&mut self.db)
            },
            Ok,
        )
    }

    /// Twitch's own badges and cheermotes are these from now on.
    fn art(&mut self, at: Moment, of: Scope, art: &TwitchArt) -> QueryResult<()> {
        let of = self.scope(of)?;
        let held: Vec<(i64, i64)> = scope_badge::table
            .filter(scope_badge::scope.eq(of))
            .filter(scope_badge::until.is_null())
            .select((scope_badge::art, scope_badge::since))
            .load(&mut self.db)?;
        let mut held: HashMap<i64, i64> = held.into_iter().collect();
        for (name, versions) in &art.badges {
            for (version, drawn) in versions {
                let id = self.badge_art(name, version, &drawn.image, drawn.title.as_deref())?;
                if held.remove(&id).is_none() {
                    diesel::insert_into(scope_badge::table)
                        .values((
                            scope_badge::scope.eq(of),
                            scope_badge::art.eq(id),
                            scope_badge::since.eq(at.0),
                        ))
                        .execute(&mut self.db)?;
                }
            }
        }
        for (id, since) in held {
            diesel::update(scope_badge::table.find((of, id, since)))
                .set(scope_badge::until.eq(at.0))
                .execute(&mut self.db)?;
        }

        let held: Vec<(i64, i64)> = scope_cheermote::table
            .filter(scope_cheermote::scope.eq(of))
            .filter(scope_cheermote::until.is_null())
            .select((scope_cheermote::cheermote, scope_cheermote::since))
            .load(&mut self.db)?;
        let mut held: HashMap<i64, i64> = held.into_iter().collect();
        for (prefix, tiers) in &art.cheers {
            for (bits, drawn) in tiers {
                let id = self.cheermote(prefix, i64::from(*bits), drawn)?;
                if held.remove(&id).is_none() {
                    diesel::insert_into(scope_cheermote::table)
                        .values((
                            scope_cheermote::scope.eq(of),
                            scope_cheermote::cheermote.eq(id),
                            scope_cheermote::since.eq(at.0),
                        ))
                        .execute(&mut self.db)?;
                }
            }
        }
        for (id, since) in held {
            diesel::update(scope_cheermote::table.find((of, id, since)))
                .set(scope_cheermote::until.eq(at.0))
                .execute(&mut self.db)?;
        }
        Ok(())
    }

    fn badge_art(
        &mut self,
        name: &str,
        version: &str,
        drawn: &ImageKey,
        title: Option<&str>,
    ) -> QueryResult<i64> {
        let named = self.badge(name, version)?;
        let drawn = self.image(drawn)?;
        let known = badge_art::table
            .filter(badge_art::badge.eq(named).and(badge_art::image.eq(drawn)))
            .filter(badge_art::title.is(title))
            .select(badge_art::id)
            .first(&mut self.db)
            .optional()?;
        known.map_or_else(
            || {
                diesel::insert_into(badge_art::table)
                    .values((
                        badge_art::badge.eq(named),
                        badge_art::image.eq(drawn),
                        badge_art::title.eq(title),
                    ))
                    .returning(badge_art::id)
                    .get_result(&mut self.db)
            },
            Ok,
        )
    }

    fn cheermote(&mut self, prefix: &str, bits: i64, drawn: &ImageKey) -> QueryResult<i64> {
        let drawn = self.image(drawn)?;
        let known = cheermote::table
            .filter(cheermote::image.eq(drawn).and(cheermote::bits.eq(bits)))
            .filter(cheermote::prefix.eq(prefix))
            .select(cheermote::id)
            .first(&mut self.db)
            .optional()?;
        known.map_or_else(
            || {
                diesel::insert_into(cheermote::table)
                    .values((
                        cheermote::image.eq(drawn),
                        cheermote::bits.eq(bits),
                        cheermote::prefix.eq(prefix),
                    ))
                    .returning(cheermote::id)
                    .get_result(&mut self.db)
            },
            Ok,
        )
    }

    /// The row for how a chatter looks in a room. One they had before is used
    /// again. `None` for a line nobody wrote.
    fn look(&mut self, room: u64, chatter: &ChatUserView) -> QueryResult<Option<i64>> {
        if chatter.id.is_none() && chatter.display_name.is_empty() {
            return Ok(None);
        }
        let color = chatter.color.and_then(code::color);
        let login = (chatter.login != chatter.display_name.to_lowercase())
            .then_some(chatter.login.as_str());
        let alike: Vec<i64> = look::table
            .filter(look::chatter.is(chatter.id.map(user)))
            .filter(look::room.eq(int(room)))
            .filter(look::name.eq(&chatter.display_name))
            .filter(look::login.is(login))
            .filter(look::color.is(color))
            .select(look::id)
            .order(look::id.desc())
            .load(&mut self.db)?;
        for id in alike {
            let worn: Vec<(String, String)> = look_badge::table
                .inner_join(badge::table)
                .filter(look_badge::look.eq(id))
                .order(look_badge::position)
                .select((badge::name, badge::version))
                .load(&mut self.db)?;
            let same = |(worn, badge): (&(String, String), &ChatBadge)| {
                worn.0 == badge.set && worn.1 == badge.version
            };
            if worn.len() == chatter.badges.len() && worn.iter().zip(&chatter.badges).all(same) {
                return Ok(Some(id));
            }
        }
        let id: i64 = diesel::insert_into(look::table)
            .values((
                look::room.eq(int(room)),
                look::chatter.eq(chatter.id.map(user)),
                look::color.eq(color),
                look::name.eq(&chatter.display_name),
                look::login.eq(login),
            ))
            .returning(look::id)
            .get_result(&mut self.db)?;
        for (position, worn) in (0_i64..).zip(&chatter.badges) {
            let worn = self.badge(&worn.set, &worn.version)?;
            diesel::insert_into(look_badge::table)
                .values((
                    look_badge::look.eq(id),
                    look_badge::position.eq(position),
                    look_badge::badge.eq(worn),
                ))
                .execute(&mut self.db)?;
        }
        Ok(Some(id))
    }

    fn paint(&mut self, worn: &Cosmetic) -> QueryResult<Option<i64>> {
        if worn.paint.is_none() && worn.picture.is_none() {
            return Ok(None);
        }
        let drawn = self.maybe_image(worn.picture.as_ref())?;
        let known = paint::table
            .filter(paint::image.is(drawn))
            .filter(paint::gradient.is(worn.paint.as_deref()))
            .filter(paint::shadow.is(worn.shadow.as_deref()))
            .select(paint::id)
            .first(&mut self.db)
            .optional()?;
        if known.is_some() {
            return Ok(known);
        }
        diesel::insert_into(paint::table)
            .values((
                paint::image.eq(drawn),
                paint::gradient.eq(worn.paint.as_deref()),
                paint::shadow.eq(worn.shadow.as_deref()),
            ))
            .returning(paint::id)
            .get_result(&mut self.db)
            .map(Some)
    }

    fn paint_badge(&mut self, worn: &Cosmetic) -> QueryResult<Option<i64>> {
        if worn.badge.is_none() && worn.badge_title.is_none() {
            return Ok(None);
        }
        let drawn = self.maybe_image(worn.badge.as_ref())?;
        let title = worn.badge_title.as_deref();
        let known = paint_badge::table
            .filter(paint_badge::image.is(drawn))
            .filter(paint_badge::title.is(title))
            .select(paint_badge::id)
            .first(&mut self.db)
            .optional()?;
        if known.is_some() {
            return Ok(known);
        }
        diesel::insert_into(paint_badge::table)
            .values((paint_badge::image.eq(drawn), paint_badge::title.eq(title)))
            .returning(paint_badge::id)
            .get_result(&mut self.db)
            .map(Some)
    }

    fn cosmetic(&mut self, at: Moment, chatter: u64, worn: Option<&Cosmetic>) -> QueryResult<()> {
        let (painted, badged) = match worn {
            Some(worn) => (self.paint(worn)?, self.paint_badge(worn)?),
            None => (None, None),
        };
        let before: Option<(Option<i64>, Option<i64>)> = cosmetic::table
            .filter(cosmetic::chatter.eq(int(chatter)))
            .order(cosmetic::since.desc())
            .select((cosmetic::paint, cosmetic::badge))
            .first(&mut self.db)
            .optional()?;
        if before.unwrap_or_default() == (painted, badged) {
            return Ok(());
        }
        diesel::insert_into(cosmetic::table)
            .values((
                cosmetic::chatter.eq(int(chatter)),
                cosmetic::since.eq(at.0),
                cosmetic::paint.eq(painted),
                cosmetic::badge.eq(badged),
            ))
            .execute(&mut self.db)
            .map(drop)
    }

    fn room_state(&mut self, at: Moment, room: u64, state: &RoomLook) -> QueryResult<()> {
        type Row = (i64, Option<i64>, Option<i64>, i64, i64, i64, Option<i64>);

        let icon = self.maybe_image(state.points_icon.as_ref())?;
        let modes = &state.modes;
        let row: Row = (
            i64::from(state.joined),
            modes.slow_seconds.map(i64::from),
            code::followers(modes.followers_only),
            i64::from(modes.emote_only),
            i64::from(modes.subs_only),
            i64::from(modes.r9k),
            icon,
        );
        let columns = (
            room_state::joined,
            room_state::slow,
            room_state::followers,
            room_state::emote_only,
            room_state::subs_only,
            room_state::unique_only,
            room_state::points_icon,
        );
        let opened: Option<i64> = visit::table
            .filter(visit::room.eq(int(room)))
            .select(diesel::dsl::max(visit::opened))
            .first(&mut self.db)?;
        let before: Option<Row> = room_state::table
            .filter(room_state::room.eq(int(room)))
            .filter(room_state::since.ge(opened.unwrap_or(0)))
            .order(room_state::since.desc())
            .select(columns)
            .first(&mut self.db)
            .optional()?;
        if before.as_ref() == Some(&row) {
            return Ok(());
        }
        diesel::insert_into(room_state::table)
            .values((
                room_state::room.eq(int(room)),
                room_state::since.eq(at.0),
                (
                    room_state::joined.eq(row.0),
                    room_state::slow.eq(row.1),
                    room_state::followers.eq(row.2),
                    room_state::emote_only.eq(row.3),
                    room_state::subs_only.eq(row.4),
                    room_state::unique_only.eq(row.5),
                    room_state::points_icon.eq(row.6),
                ),
            ))
            .execute(&mut self.db)
            .map(drop)
    }

    fn sharer(&mut self, at: Moment, sharer: &Sharer) -> QueryResult<()> {
        let drawn = self.maybe_image(sharer.picture.as_ref())?;
        let before: Option<(String, Option<i64>)> = channel::table
            .filter(channel::id.eq(int(sharer.id)))
            .order(channel::since.desc())
            .select((channel::name, channel::picture))
            .first(&mut self.db)
            .optional()?;
        if before.is_some_and(|before| before.0 == sharer.name && before.1 == drawn) {
            return Ok(());
        }
        diesel::insert_into(channel::table)
            .values((
                channel::id.eq(int(sharer.id)),
                channel::since.eq(at.0),
                channel::picture.eq(drawn),
                channel::name.eq(&sharer.name),
            ))
            .execute(&mut self.db)
            .map(drop)
    }

    fn shared_with(&mut self, at: Moment, room: u64, partners: &[u64]) -> QueryResult<()> {
        let open = shared_chat::table
            .filter(shared_chat::room.eq(int(room)))
            .filter(shared_chat::until.is_null());
        let before: Vec<i64> = open
            .order(shared_chat::position)
            .select(shared_chat::partner)
            .load(&mut self.db)?;
        let now: Vec<i64> = partners.iter().copied().map(int).collect();
        if before == now {
            return Ok(());
        }
        diesel::update(
            shared_chat::table
                .filter(shared_chat::room.eq(int(room)))
                .filter(shared_chat::until.is_null()),
        )
        .set(shared_chat::until.eq(at.0))
        .execute(&mut self.db)?;
        for (position, partner) in (0_i64..).zip(now) {
            diesel::insert_into(shared_chat::table)
                .values((
                    shared_chat::room.eq(int(room)),
                    shared_chat::since.eq(at.0),
                    shared_chat::position.eq(position),
                    shared_chat::partner.eq(partner),
                ))
                .execute(&mut self.db)?;
        }
        Ok(())
    }

    /// The row of a message that is or was on screen not long ago.
    fn find(&mut self, room: u64, id: &MessageId) -> QueryResult<Option<i64>> {
        let (uuid, local) = code::uuid(id);
        // No index on the uuid: it would take as much room as the messages.
        let recent: Vec<(i64, Vec<u8>, i64)> = message::table
            .filter(message::room.eq(int(room)))
            .order(message::id.desc())
            .limit(i64::try_from(REACH).unwrap_or(i64::MAX))
            .select((message::id, message::uuid, message::flags))
            .load(&mut self.db)?;
        Ok(recent
            .into_iter()
            .find(|(_, known, flags)| *known == uuid && (flags & code::LOCAL != 0) == local)
            .map(|(id, ..)| id))
    }

    fn arrive(
        &mut self,
        at: Moment,
        room: u64,
        msg: &ChatMsg,
        mention: bool,
        arrival: Arrival,
    ) -> QueryResult<i64> {
        let flag = match arrival {
            Arrival::Live => 0,
            Arrival::Past => code::PAST,
            Arrival::Aside => code::ASIDE,
        };
        // Twitch's history overlaps with what an earlier visit saved, which says
        // more: Twitch leaves out replies and rewards.
        if arrival == Arrival::Past
            && let Some(known) = self.find(room, &msg.id)?
        {
            diesel::insert_into(recall::table)
                .values((
                    recall::id.eq(at.0),
                    recall::room.eq(int(room)),
                    recall::message.eq(known),
                ))
                .execute(&mut self.db)?;
            return Ok(known);
        }
        self.insert_message(at.0, at, room, msg, mention, flag)?;
        if msg.deleted {
            self.delete(at, at.0)?;
        }
        if msg.delivery != Delivery::Sent {
            self.set_delivery(at, at.0, msg.delivery)?;
        }
        Ok(at.0)
    }

    /// Writes a message and what hangs on it, as row `id`.
    fn insert_message(
        &mut self,
        id: i64,
        at: Moment,
        room: u64,
        msg: &ChatMsg,
        mention: bool,
        arrival: i64,
    ) -> QueryResult<()> {
        let (uuid, local) = code::uuid(&msg.id);
        let look = self.look(room, &msg.sender)?;
        let (kind, detail) = code::kind(&msg.kind);
        let flags = arrival
            | if msg.first_msg { code::FIRST } else { 0 }
            | if local { code::LOCAL } else { 0 }
            | if mention { code::MENTION } else { 0 };
        diesel::insert_into(message::table)
            .values((
                message::id.eq(id),
                message::room.eq(int(room)),
                message::uuid.eq(&uuid[..]),
                message::lag.eq(at.ms() - msg.sent_at_ms),
                message::look.eq(look),
                message::flags.eq(flags),
                message::kind.eq(kind),
                message::detail.eq(detail),
                message::bits.eq(msg.bits.map(i64::from)),
                message::source.eq(msg.source.map(int)),
                message::text.eq(&msg.text),
            ))
            .execute(&mut self.db)?;
        self.insert_parts(id, room, msg)
    }

    /// Writes what hangs on a message.
    fn insert_parts(&mut self, id: i64, room: u64, msg: &ChatMsg) -> QueryResult<()> {
        for (start, end, emote) in &msg.twitch {
            let drawn = self.image(&ImageKey::TwitchEmote(emote.clone()))?;
            let size = |bytes: usize| i64::try_from(bytes).unwrap_or(i64::MAX);
            diesel::insert_or_ignore_into(message_emote::table)
                .values((
                    message_emote::message.eq(id),
                    message_emote::start.eq(size(*start)),
                    message_emote::length.eq(size(end.saturating_sub(*start))),
                    message_emote::image.eq(drawn),
                ))
                .execute(&mut self.db)?;
        }
        match &msg.kind {
            ChatKind::Notice(words) => self.notice(id, words, None)?,
            ChatKind::Gift { text, recipient } => self.notice(id, text, recipient.as_ref())?,
            ChatKind::Redeemed { reward, .. } => {
                let reward = self.reward(room, *reward)?;
                diesel::insert_into(message_reward::table)
                    .values((
                        message_reward::message.eq(id),
                        message_reward::reward.eq(reward),
                    ))
                    .execute(&mut self.db)?;
            }
            _ => {}
        }
        if let Some(reply) = &msg.reply {
            self.reply(id, room, reply)?;
        }
        Ok(())
    }

    fn notice(
        &mut self,
        id: i64,
        words: &str,
        recipient: Option<&GiftRecipient>,
    ) -> QueryResult<()> {
        diesel::insert_into(message_notice::table)
            .values((
                message_notice::message.eq(id),
                message_notice::words.eq(words),
                message_notice::recipient.eq(recipient.and_then(|person| person.id).map(user)),
                message_notice::name.eq(recipient.map(|person| &person.display_name)),
            ))
            .execute(&mut self.db)
            .map(drop)
    }

    fn reply(&mut self, id: i64, room: u64, reply: &ReplyRef) -> QueryResult<()> {
        let mut parent = self.find(room, &reply.parent_id)?;
        if let Some(row) = parent {
            // Twitch cuts what it quotes, so a parent that is no longer on
            // screen reads otherwise than its own row.
            let said: (String, Option<i64>) = message::table
                .find(row)
                .select((message::text, message::look))
                .first(&mut self.db)?;
            let by: Option<(Option<i64>, String)> = match said.1 {
                Some(by) => look::table
                    .find(by)
                    .select((look::chatter, look::name))
                    .first(&mut self.db)
                    .optional()?,
                None => None,
            };
            if said.0 != reply.body
                || by != Some((reply.sender.map(user), reply.sender_display_name.clone()))
            {
                parent = None;
            }
        }
        let quoted: Option<i64> = if parent.is_some() {
            None
        } else {
            let (uuid, _) = code::uuid(&reply.parent_id);
            diesel::insert_into(quote::table)
                .values((
                    quote::uuid.eq(&uuid[..]),
                    quote::chatter.eq(reply.sender.map(user)),
                    quote::name.eq(&reply.sender_display_name),
                    quote::text.eq(&reply.body),
                ))
                .returning(quote::id)
                .get_result(&mut self.db)
                .map(Some)?
        };
        let thread = reply.thread_root_id.as_ref().map(|root| code::uuid(root).0);
        diesel::insert_into(message_reply::table)
            .values((
                message_reply::message.eq(id),
                message_reply::parent.eq(parent),
                message_reply::quote.eq(quoted),
                message_reply::thread.eq(thread.as_ref().map(<[u8; 16]>::as_slice)),
            ))
            .execute(&mut self.db)
            .map(drop)
    }

    /// A message sent from here came back from Twitch, which knows more of it.
    /// It keeps its place.
    fn become_message(
        &mut self,
        at: Moment,
        room: u64,
        was: &MessageId,
        msg: &ChatMsg,
    ) -> QueryResult<()> {
        let Some(id) = self.find(room, was)? else {
            return Ok(());
        };
        let (uuid, local) = code::uuid(&msg.id);
        let look = self.look(room, &msg.sender)?;
        let (kind, detail) = code::kind(&msg.kind);
        diesel::update(message::table.find(id))
            .set((
                message::uuid.eq(&uuid[..]),
                message::lag.eq(Moment(id).ms() - msg.sent_at_ms),
                message::look.eq(look),
                message::flags.eq(if msg.first_msg { code::FIRST } else { 0 }
                    | if local { code::LOCAL } else { 0 }),
                message::kind.eq(kind),
                message::detail.eq(detail),
                message::bits.eq(msg.bits.map(i64::from)),
                message::source.eq(msg.source.map(int)),
                message::text.eq(&msg.text),
            ))
            .execute(&mut self.db)?;
        diesel::delete(message_emote::table.filter(message_emote::message.eq(id)))
            .execute(&mut self.db)?;
        diesel::delete(message_notice::table.find(id)).execute(&mut self.db)?;
        diesel::delete(message_reward::table.find(id)).execute(&mut self.db)?;
        diesel::delete(message_reply::table.find(id)).execute(&mut self.db)?;
        self.insert_parts(id, room, msg)?;
        // It may have been held until now.
        let told: i64 = message_delivery::table
            .filter(message_delivery::message.eq(id))
            .count()
            .get_result(&mut self.db)?;
        if told > 0 {
            self.set_delivery(at, id, Delivery::Sent)?;
        }
        Ok(())
    }

    fn delivered(
        &mut self,
        at: Moment,
        room: u64,
        id: &MessageId,
        delivery: Delivery,
    ) -> QueryResult<()> {
        if let Some(id) = self.find(room, id)? {
            self.set_delivery(at, id, delivery)?;
        }
        Ok(())
    }

    fn set_delivery(&mut self, at: Moment, id: i64, delivery: Delivery) -> QueryResult<()> {
        diesel::insert_into(message_delivery::table)
            .values((
                message_delivery::message.eq(id),
                message_delivery::since.eq(at.0),
                message_delivery::delivery.eq(code::delivery(delivery)),
            ))
            .execute(&mut self.db)
            .map(drop)
    }

    fn deleted(&mut self, at: Moment, room: u64, id: &MessageId) -> QueryResult<()> {
        if let Some(id) = self.find(room, id)? {
            self.delete(at, id)?;
        }
        Ok(())
    }

    fn delete(&mut self, at: Moment, id: i64) -> QueryResult<()> {
        diesel::insert_or_ignore_into(message_deletion::table)
            .values((
                message_deletion::message.eq(id),
                message_deletion::at.eq(at.0),
            ))
            .execute(&mut self.db)
            .map(drop)
    }

    fn moderation(&mut self, at: Moment, action: &ModerationView) -> QueryResult<()> {
        let (hit, seconds) = match &action.action {
            ModerationAction::Clear => (None, None),
            ModerationAction::Timeout { user, seconds } => {
                (Some(user), Some(i64::from(seconds.get())))
            }
            ModerationAction::Ban(user) => (Some(user), None),
        };
        diesel::insert_into(moderation::table)
            .values((
                moderation::id.eq(at.0),
                moderation::room.eq(int(action.channel)),
                moderation::lag.eq(at.ms() - action.at_ms),
                moderation::chatter.eq(hit.map(|user| int(user.id.get()))),
                moderation::seconds.eq(seconds),
                moderation::name.eq(hit.map(|user| &user.display_name)),
            ))
            .execute(&mut self.db)
            .map(drop)
    }

    fn reward(&mut self, room: u64, id: RewardId) -> QueryResult<i64> {
        let (uuid, automatic) = code::reward(id);
        let uuid = uuid.as_ref().map(<[u8; 16]>::as_slice);
        let known = reward::table
            .filter(reward::room.eq(int(room)))
            .filter(reward::uuid.is(uuid))
            .filter(reward::automatic.is(automatic))
            .select(reward::id)
            .first(&mut self.db)
            .optional()?;
        known.map_or_else(
            || {
                diesel::insert_into(reward::table)
                    .values((
                        reward::room.eq(int(room)),
                        reward::uuid.eq(uuid),
                        reward::automatic.eq(automatic),
                    ))
                    .returning(reward::id)
                    .get_result(&mut self.db)
            },
            Ok,
        )
    }

    /// What a reward is called and costs from now on. Returns the reward's row.
    fn label(
        &mut self,
        at: Moment,
        room: u64,
        id: RewardId,
        title: Option<String>,
        cost: Option<u64>,
    ) -> QueryResult<i64> {
        let id = self.reward(room, id)?;
        let now = (title, cost.map(int));
        let before: Option<(Option<String>, Option<i64>)> = reward_label::table
            .filter(reward_label::reward.eq(id))
            .order(reward_label::since.desc())
            .select((reward_label::title, reward_label::cost))
            .first(&mut self.db)
            .optional()?;
        if before.as_ref() != Some(&now) {
            diesel::insert_into(reward_label::table)
                .values((
                    reward_label::reward.eq(id),
                    reward_label::since.eq(at.0),
                    reward_label::cost.eq(now.1),
                    reward_label::title.eq(now.0),
                ))
                .execute(&mut self.db)?;
        }
        Ok(id)
    }

    fn redemption(&mut self, at: Moment, redeemed: &RedemptionView) -> QueryResult<()> {
        let room = redeemed.channel;
        let title = Some(redeemed.title.clone());
        let reward = self.label(at, room, redeemed.reward, title, Some(redeemed.cost))?;
        let Some(look) = self.look(room, &redeemed.user)? else {
            return Ok(());
        };
        diesel::insert_into(redemption::table)
            .values((
                redemption::id.eq(at.0),
                redemption::room.eq(int(room)),
                redemption::uuid.eq(&redeemed.id.to_be_bytes()[..]),
                redemption::lag.eq(at.ms() - redeemed.at_ms),
                redemption::look.eq(look),
                redemption::reward.eq(reward),
            ))
            .execute(&mut self.db)
            .map(drop)
    }

    /// This is pinned from now on, or nothing is.
    fn pinned(
        &mut self,
        at: Moment,
        room: u64,
        pinned: Option<&Pin>,
        mention: bool,
    ) -> QueryResult<()> {
        let uuid = pinned.map(|pinned| code::uuid(&MessageId::from_twitch(&pinned.id)).0);
        let before: Option<(i64, Vec<u8>, Option<i64>)> = pin::table
            .filter(pin::room.eq(int(room)))
            .filter(pin::until.is_null())
            .select((pin::id, pin::uuid, pin::ends))
            .first(&mut self.db)
            .optional()?;
        let same = match (&before, pinned, &uuid) {
            (None, None, _) => true,
            (Some((_, known, ends)), Some(pinned), Some(uuid)) => {
                known == uuid && *ends == pinned.ends_at_ms
            }
            _ => false,
        };
        if same {
            return Ok(());
        }
        if let Some((id, ..)) = before {
            diesel::update(pin::table.find(id))
                .set(pin::until.eq(at.0))
                .execute(&mut self.db)?;
        }
        let (Some(pinned), Some(uuid)) = (pinned, uuid) else {
            return Ok(());
        };
        let of = match self.find(room, &pinned.message.id)? {
            Some(known) => known,
            None => self.arrive(at, room, &pinned.message, mention, Arrival::Aside)?,
        };
        diesel::insert_into(pin::table)
            .values((
                pin::id.eq(at.0),
                pin::room.eq(int(room)),
                pin::message.eq(of),
                pin::uuid.eq(&uuid[..]),
                pin::ends.eq(pinned.ends_at_ms),
                pin::pinner.eq(pinned.by.map(user)),
                pin::name.eq(&pinned.by_display_name),
            ))
            .execute(&mut self.db)
            .map(drop)
    }
}

pub fn find_scope(db: &mut SqliteConnection, of: Scope) -> QueryResult<Option<i64>> {
    match of {
        Scope::Everywhere => Ok(Some(EVERYWHERE)),
        Scope::Room(id) => scope::table
            .filter(scope::room.eq(int(id)))
            .select(scope::id)
            .first(db)
            .optional(),
        Scope::Chatter(id) => scope::table
            .filter(scope::chatter.eq(int(id)))
            .select(scope::id)
            .first(db)
            .optional(),
    }
}

/// The newest moment that anything was written at.
fn newest(db: &mut SqliteConnection) -> QueryResult<Moment> {
    use diesel::dsl::max;

    let newest: [Option<i64>; 7] = [
        message::table.select(max(message::id)).first(db)?,
        moderation::table.select(max(moderation::id)).first(db)?,
        redemption::table.select(max(redemption::id)).first(db)?,
        recall::table.select(max(recall::id)).first(db)?,
        room_state::table.select(max(room_state::since)).first(db)?,
        visit::table.select(max(visit::opened)).first(db)?,
        visit::table.select(max(visit::closed)).first(db)?,
    ];
    Ok(Moment(newest.into_iter().flatten().max().unwrap_or(0)))
}
