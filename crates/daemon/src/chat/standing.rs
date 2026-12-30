//! Whether the account follows a room's channel or subscribes to it, which
//! decides if the room's modes keep it from chatting.

use siphon_shared::riffle::Followed;
use siphon_shared::riffle::OwnStanding;
use sonic_rs::JsonValueTrait as _;

use super::value::iso_ms;
use crate::app::App;
use crate::watchpoints::num_field;
use crate::watchpoints::push_fields;

/// Reads the join query's `standing`. `None` when Twitch did not say.
pub(super) fn parse(user: &sonic_rs::Value) -> Option<OwnStanding> {
    let own = &user["self"];
    own.is_object().then(|| OwnStanding {
        followed: iso_ms(&own["follower"]["followedAt"]).map_or(Followed::No, Followed::Since),
        subscribed: Some(!own["subscriptionBenefit"].is_null()),
    })
}

impl App {
    pub(crate) fn set_standing_followed(&mut self, channel: u64, followed: Followed) {
        self.change_room_state(channel, |room| {
            room.moved.standing = true;
            room.standing.followed = followed;
        });
    }

    /// One `user-subscribe-events-v1` push. It says that something about the
    /// subscription to a channel changed, not what, so the room is read again.
    pub(crate) fn on_subscription_push(&mut self, pubsub: &sonic_rs::Value) {
        let channel = num_field(push_fields(pubsub), &["channel_id"]);
        if let Some(channel) = channel.filter(|channel| self.chat.rooms.contains_key(channel)) {
            self.start_join_query(channel);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::ChatRoomStatus;
    use super::super::Room;
    use super::*;

    fn standing(json: &str) -> Option<OwnStanding> {
        parse(&sonic_rs::from_str(json).expect("json"))
    }

    #[test]
    fn following_and_subscribing_are_read() {
        assert_eq!(standing(r#"{"self":null}"#), None);
        assert_eq!(
            standing(r#"{"self":{"follower":null,"subscriptionBenefit":null}}"#),
            Some(OwnStanding {
                followed: Followed::No,
                subscribed: Some(false),
            })
        );
        assert_eq!(
            standing(
                r#"{"self":{"follower":{"followedAt":"1970-01-01T00:00:05Z"},"subscriptionBenefit":{"id":"1"}}}"#
            ),
            Some(OwnStanding {
                followed: Followed::Since(5000),
                subscribed: Some(true),
            })
        );
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn a_follow_made_anywhere_opens_a_followers_only_chat() {
        compio::runtime::Runtime::new().unwrap().block_on(async {
            let mut app = crate::app::tests::app();
            app.chat.rooms.insert(7, Room::new(ChatRoomStatus::Joined));
            let mut push = |kind: &str| {
                app.on_follow_push(
                    &sonic_rs::from_str(&format!(
                        r#"{{"type":"{kind}","target_user_id":"7","timestamp":"1970-01-01T00:00:05Z"}}"#
                    ))
                    .expect("json"),
                );
                app.chat.rooms[&7].standing.followed
            };
            assert_eq!(push("user-followed"), Followed::Since(5000));
            assert_eq!(push("something-else"), Followed::Since(5000));
            assert_eq!(push("user-unfollowed"), Followed::No);
        });
    }
}
