//! Custom rewards that were redeemed in a room.

use std::num::NonZeroU64;

use siphon_shared::riffle::ChatKind;
use siphon_shared::riffle::ChatRow;
use siphon_shared::riffle::ChatUserView;
use siphon_shared::riffle::RedemptionView;
use siphon_shared::riffle::RewardId;
use siphon_shared::riffle::Update;
use siphon_shared::riffle::parse_uuid;
use sonic_rs::JsonValueTrait as _;

use super::history::Event;
use super::room::RingRow;
use super::value::iso_ms;
use crate::app::App;

impl App {
    /// Publishes the redemptions of the chatters that `of` picks.
    pub(super) fn republish_redemptions(&self, of: impl Fn(NonZeroU64) -> bool) {
        for room in self.chat.rooms.values() {
            for redemption in room.redemptions() {
                if redemption.user.id.is_some_and(&of) {
                    let view = self.viewer().redemption_view(redemption);
                    self.bus
                        .publish(Update::ChatRow(Box::new(ChatRow::Redemption(view))));
                }
            }
        }
    }

    /// One Hermes channel-points payload; only redemptions make a chat row.
    pub(crate) fn on_redemption(&mut self, channel: u64, pubsub: &sonic_rs::Value) {
        if let Some((reward, label)) = redeemed_with_message(pubsub) {
            // The message itself comes over IRC, before or after this.
            if let Some(room) = self.chat.rooms.get_mut(&channel)
                && room.learn_reward(reward, label)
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
        self.record(|| Event::Redemption(Box::new(redemption.clone())));
        let view = self.viewer().redemption_view(&redemption);
        self.bus
            .publish(Update::ChatRow(Box::new(ChatRow::Redemption(view))));
    }

    /// Publishes the messages sent with a reward again: what is known of the
    /// rewards changed.
    pub(crate) fn republish_redeemed(&self, channel: u64) {
        let Some(room) = self.chat.rooms.get(&channel) else {
            return;
        };
        for msg in room.ring_messages() {
            if let ChatKind::Redeemed { reward, .. } = msg.kind {
                self.record_label(channel, reward);
                self.publish_chat_message(channel, &msg.id);
            }
        }
    }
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

#[cfg(test)]
mod tests {
    use siphon_shared::riffle::Uuid;

    use super::*;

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
}
