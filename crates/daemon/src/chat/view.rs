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

use super::ChatState;
use super::Sharer;
use super::emote;
use super::image::ImageKey;
use super::message::ChatMsg;
use super::message::enlarge;
use super::room::RingRow;
use super::room::Room;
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

    /// One message as the UI draws it.
    pub(super) fn view_of(&self, channel: u64, room: &Room, msg: &ChatMsg) -> ChatMessageView {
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
            badge.image = Some(art.image.id());
            badge.title.clone_from(&art.title);
        }
        let mut segments = emote::build_segments(
            &msg.text,
            &msg.twitch,
            msg.reply
                .as_ref()
                .map(|reply| reply.sender_display_name.as_str()),
            &room.emotes,
            global,
            msg.sender
                .id
                .and_then(|id| self.chat.personal.for_owner(id.get())),
            self.third_party,
        );
        if msg.bits.is_some() {
            segments = twitch_art::apply_cheers(segments, &room.emotes.twitch, &global.twitch);
        }
        if let Some((key, code)) = msg.giant() {
            enlarge(&mut segments, code, &key);
        }
        let mut kind = msg.kind.clone();
        if let ChatKind::Effect {
            effect: MessageEffect::EmoteParty,
            falling,
        } = &mut kind
        {
            *falling = self.chat.art.party.iter().map(ImageKey::id).collect();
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
                picture: sharer.picture.as_ref().map(ImageKey::id),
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
            RewardId::Custom(id) => room.known_reward(id),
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
            message: self.view_of(channel, room, msg),
            pinned_by_display_name: pin.by_display_name.clone(),
            ends_at_ms: pin.ends_at_ms,
        })
    }

    /// The pictures a message draws, but for its sender's paint and badge from
    /// 7TV.
    pub(super) fn draws(&self, room: &Room, msg: &ChatMsg) -> Vec<ImageKey> {
        let twitch = msg.twitch.iter();
        let mut pictures: Vec<ImageKey> = twitch
            .map(|(_, _, id)| ImageKey::TwitchEmote(id.clone()))
            .collect();
        pictures.extend(msg.giant().map(|(key, _)| key));
        pictures.extend(self.sharer(msg).and_then(|sharer| sharer.picture.clone()));
        let art = msg.art(&room.emotes, &self.chat.globals, &self.chat.art.party);
        pictures.extend(art.cloned());
        if self.third_party {
            let owner = msg.sender.id;
            let personal = owner.and_then(|id| self.chat.personal.for_owner(id.get()));
            pictures.extend(msg.text.split_whitespace().filter_map(|token| {
                emote::resolve_third_party(token, &room.emotes, &self.chat.globals, personal)
                    .map(|def| def.image.clone())
            }));
        }
        pictures
    }

    /// The names of the channels a room shares its chat with, as far as they
    /// are known.
    pub fn sharer_names(&self, room: &Room) -> Vec<String> {
        let sharers = room.shared_with.iter();
        sharers
            .filter_map(|id| Some(self.chat.sharers.known.get(id)?.name.clone()))
            .collect()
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
        chatter.seven_tv = Some(Box::new(SevenTvStyle {
            badge: cosmetic.badge.as_ref().map(ImageKey::id),
            badge_title: cosmetic.badge_title.clone(),
            image: cosmetic.picture.as_ref().map(ImageKey::id),
            paint: cosmetic.paint.clone(),
            shadow: cosmetic.shadow.clone(),
        }));
    }

    /// The other channel a message came from, once it is known who that is.
    pub(super) fn sharer(&self, msg: &ChatMsg) -> Option<&Sharer> {
        self.chat.sharers.known.get(&msg.source?)
    }
}
