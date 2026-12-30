//! What the window is sent of a chat, built from the state it is in.

use std::num::NonZeroU64;

use siphon_shared::riffle::ChatKind;
use siphon_shared::riffle::ChatMessageView;
use siphon_shared::riffle::ChatRow;
use siphon_shared::riffle::ChatUserView;
use siphon_shared::riffle::MessageEffect;
use siphon_shared::riffle::ModerationAction;
use siphon_shared::riffle::ModerationView;
use siphon_shared::riffle::PinnedChatView;
use siphon_shared::riffle::RedemptionView;
use siphon_shared::riffle::RewardId;
use siphon_shared::riffle::SevenTvStyle;
use siphon_shared::riffle::SharedSource;

use super::ChatMsg;
use super::ChatState;
use super::RingRow;
use super::Room;
use super::Sharer;
use super::emote;
use super::enlarge;
use super::image::ImageKey;
use super::twitch_art;
use crate::app::App;
use crate::rewards::Rewards;

/// Looks at a chat. The state can be the one now, or one read back from
/// `history`.
pub struct Viewer<'a> {
    pub chat: &'a ChatState,
    /// Whether third-party emotes are drawn.
    pub third_party: bool,
    pub rewards: &'a Rewards,
}

impl App {
    pub(super) const fn viewer(&self) -> Viewer<'_> {
        Viewer {
            chat: &self.chat,
            third_party: self.config.chat_third_party_emotes,
            rewards: &self.rewards,
        }
    }
}

impl Viewer<'_> {
    pub(super) fn row_view(&self, channel: u64, room: &Room, row: &RingRow) -> Option<ChatRow> {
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
    pub(super) fn redemption_view(&self, redemption: &RedemptionView) -> RedemptionView {
        let mut view = redemption.clone();
        self.dress(&mut view.user);
        view.user.blocked = self.is_blocked(view.channel, view.user.id);
        view
    }

    /// One message as the UI draws it, with the pictures that have landed so
    /// far.
    pub(super) fn view_of(&self, channel: u64, room: &Room, msg: &ChatMsg) -> ChatMessageView {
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
            self.third_party,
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
            (*title, *cost) = self.reward_label(channel, room, *reward);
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
            source: self.sharer(msg).map(|sharer| SharedSource {
                display_name: sharer.name.clone(),
                picture: sharer
                    .picture
                    .as_ref()
                    .and_then(|key| images.get(key))
                    .map(|image| image.id),
            }),
            mention: self.is_mention(room, msg),
        }
    }

    /// What a reward is called and its price in points, as far as is known.
    pub(super) fn reward_label(
        &self,
        channel: u64,
        room: &Room,
        reward: RewardId,
    ) -> (Option<String>, Option<u64>) {
        let seen = match reward {
            RewardId::Custom(id) => room.redeemed.get(&id),
            RewardId::Automatic(_) => None,
        };
        seen.map_or_else(
            || self.rewards.label(channel, reward),
            |(title, cost)| (Some(title.clone()), Some(*cost)),
        )
    }

    /// Whether a message is for the signed-in account.
    pub(super) fn is_mention(&self, room: &Room, msg: &ChatMsg) -> bool {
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
    pub(super) fn pin_view(&self, channel: u64, room: &Room) -> Option<PinnedChatView> {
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
    pub(super) fn draws(
        &self,
        room: &Room,
        msg: &ChatMsg,
        mut found: impl FnMut(&ImageKey) -> bool,
    ) -> bool {
        msg.twitch
            .iter()
            .any(|(_, _, id)| found(&ImageKey::TwitchEmote(id.clone())))
            || msg.giant().is_some_and(|(key, _)| found(&key))
            || self
                .sharer(msg)
                .and_then(|sharer| sharer.picture.as_ref())
                .is_some_and(&mut found)
            || msg
                .art(&room.emotes, &self.chat.globals, &self.chat.party)
                .any(&mut found)
            || (self.third_party && {
                let owner = msg.sender.id;
                let personal = owner.and_then(|id| self.chat.personal.for_owner(id.get()));
                msg.text.split_whitespace().any(|token| {
                    emote::resolve_third_party(token, &room.emotes, &self.chat.globals, personal)
                        .is_some_and(|def| found(&def.image))
                })
            })
    }

    /// The names of the channels a room shares its chat with, as far as they
    /// are known.
    pub fn sharer_names(&self, room: &Room) -> Vec<String> {
        let sharers = room.shared_with.iter();
        sharers
            .filter_map(|id| Some(self.chat.sharers.get(id)?.name.clone()))
            .collect()
    }

    /// The channel's own points icon, once downloaded.
    pub(super) fn points_icon(&self, room: &Room) -> Option<u128> {
        let icon = room.emotes.twitch.points_icon.as_ref()?;
        self.chat.images.get(icon).map(|image| image.id)
    }

    /// Whether a message, its sender's paint and badge included, shows
    /// `image`.
    pub(super) fn shows(&self, room: &Room, msg: &ChatMsg, image: &ImageKey) -> bool {
        msg.sender
            .id
            .is_some_and(|user| self.chat.cosmetics.wears(user.get(), image))
            || self.draws(room, msg, |own| own == image)
    }

    /// Whether to mark this chatter as blocked in a channel's chat.
    pub(super) fn is_blocked(&self, channel: u64, user: Option<NonZeroU64>) -> bool {
        user.is_some_and(|id| self.chat.blocks.users.contains(&id)) && !self.chat.moderates(channel)
    }

    /// One timeout or ban as the UI draws it.
    pub(super) fn moderation_view(&self, moderation: &ModerationView) -> ModerationView {
        let mut view = moderation.clone();
        if let ModerationAction::Timeout { user, .. } | ModerationAction::Ban(user) =
            &mut view.action
        {
            user.blocked = self.is_blocked(view.channel, Some(user.id));
        }
        view
    }

    /// Puts a chatter's paint and badge on an outgoing view.
    pub(super) fn dress(&self, chatter: &mut ChatUserView) {
        let Some(cosmetic) = chatter.id.and_then(|id| self.chat.cosmetics.get(id.get())) else {
            return;
        };
        let landed = |picture: &Option<ImageKey>| {
            picture
                .as_ref()
                .and_then(|picture| self.chat.images.get(picture))
                .map(|image| image.id)
        };
        chatter.seven_tv = Some(Box::new(SevenTvStyle {
            badge: landed(&cosmetic.badge),
            badge_title: cosmetic.badge_title.clone(),
            image: landed(&cosmetic.picture),
            paint: cosmetic.paint.clone(),
            shadow: cosmetic.shadow.clone(),
        }));
    }

    /// The other channel a message came from, once it is known who that is.
    pub(super) fn sharer(&self, msg: &ChatMsg) -> Option<&Sharer> {
        self.chat.sharers.get(&msg.source?)
    }
}
