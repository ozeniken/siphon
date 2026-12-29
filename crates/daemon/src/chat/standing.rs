//! Whether the account follows a room's channel or subscribes to it, which
//! decides if the room's modes keep it from chatting.

use std::num::NonZeroU64;
use std::rc::Rc;
use std::time::Duration;
use std::time::Instant;

use siphon_shared::riffle::Followed;
use siphon_shared::riffle::OwnStanding;
use sonic_rs::JsonValueTrait as _;

use super::ChatRoomStatus;
use super::Room;
use super::iso_ms;
use crate::app::App;
use crate::app::JobDone;

/// What a query asks of a `user`, who is the streamer.
pub(super) const FIELDS: &str = "self { follower { followedAt } subscriptionBenefit { id } }";

/// How often it is asked again while a mode keeps the account out: Twitch does
/// not tell when somebody follows or subscribes elsewhere.
const ASK_AGAIN: Duration = Duration::from_mins(1);

/// Reads [`FIELDS`]. `None` when Twitch did not say.
pub(super) fn parse(user: &sonic_rs::Value) -> Option<OwnStanding> {
    let own = &user["self"];
    own.is_object().then(|| OwnStanding {
        followed: iso_ms(&own["follower"]["followedAt"]).map_or(Followed::No, Followed::Since),
        subscribed: Some(!own["subscriptionBenefit"].is_null()),
    })
}

impl Room {
    /// When to ask again, if a mode is on that the account may not pass.
    fn standing_due(&self, own_channel: bool) -> Option<Instant> {
        let outside = (self.modes.followers_only.is_on()
            && !matches!(self.standing.followed, Followed::Since(_)))
            || (self.modes.subs_only && self.standing.subscribed != Some(true));
        let exempt = own_channel || self.own_mod || self.own_vip;
        (outside && !exempt && self.status == ChatRoomStatus::Joined)
            .then_some(self.standing_asked + ASK_AGAIN)
    }
}

impl App {
    /// When [`Self::ask_standings`] next has something to ask.
    pub(super) fn standing_deadline(&self) -> Option<Instant> {
        self.login_state.access.as_ref()?;
        let account = self.chat.account_id?.get();
        self.chat
            .rooms
            .iter()
            .filter_map(|(&channel, room)| room.standing_due(channel == account))
            .min()
    }

    /// Asks about the rooms that are due.
    pub(super) fn ask_standings(&mut self, now: Instant) {
        let (Some(auth), Some(account)) = (self.chat_gql_auth(), self.chat.account_id) else {
            return;
        };
        let auth = Rc::new(auth);
        let mut due: Vec<u64> = Vec::new();
        for (&channel, room) in &mut self.chat.rooms {
            if room
                .standing_due(channel == account.get())
                .is_some_and(|at| at <= now)
            {
                room.standing_asked = now;
                due.push(channel);
            }
        }
        for channel in due {
            let auth = Rc::clone(&auth);
            let client = Rc::clone(&self.client);
            let body = sonic_rs::json!({
                "operationName": "SiphonChatStanding",
                "variables": { "channelID": channel.to_string() },
                "query": format!("query SiphonChatStanding($channelID: ID!) {{ user(id: $channelID) {{ {FIELDS} }} }}"),
            });
            self.spawn_job(async move {
                let standing = match super::post_chat_gql(&client, Some(&auth), &body).await {
                    Ok((_, value)) => parse(&value["data"]["user"]),
                    Err(error) => {
                        tracing::info!(target: "chat", "standing in {channel}: {error}");
                        None
                    }
                };
                JobDone::ChatStanding(channel, account, standing)
            });
        }
    }

    /// The answer about `account`, who may have signed out since.
    pub(crate) fn on_chat_standing(
        &mut self,
        channel: u64,
        account: NonZeroU64,
        standing: Option<OwnStanding>,
    ) {
        if let Some(standing) = standing
            && self.chat.account_id == Some(account)
        {
            self.change_room_state(channel, |room| room.standing = standing);
        }
    }
}

#[cfg(test)]
mod tests {
    use siphon_shared::riffle::FollowersOnly;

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
    fn it_is_asked_again_only_while_a_mode_may_keep_the_account_out() {
        let mut room = Room::new(ChatRoomStatus::Joined);
        assert!(room.standing_due(false).is_none(), "an open room");
        room.modes.followers_only = FollowersOnly::Any;
        assert!(room.standing_due(false).is_some(), "not known yet");
        assert!(room.standing_due(true).is_none(), "the own channel");
        room.standing.followed = Followed::No;
        assert!(room.standing_due(false).is_some());
        room.standing.followed = Followed::Since(5);
        assert!(room.standing_due(false).is_none());
        room.modes.subs_only = true;
        assert!(room.standing_due(false).is_some());
        room.own_vip = true;
        assert!(room.standing_due(false).is_none());
    }
}
