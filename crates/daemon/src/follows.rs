//! Following a channel on Twitch, and unfollowing it.
//!
//! This is the account's own follow on Twitch's site. It has nothing to do with
//! Siphon's list of channels. A follow is only ever one
//! [`siphon_shared::riffle::Request::SetFollow`] for one channel, which the
//! window sends for a click: nothing here follows by itself, tries again, or
//! takes a list. Every operation is Twitch's own, named by its hash; see
//! `notes/points-and-drops.md`.

use std::rc::Rc;

use siphon_shared::few::Few as _;
use siphon_shared::riffle::Followed;
use siphon_shared::riffle::Update;
use sonic_rs::JsonValueTrait as _;
use sonic_rs::Value;
use sonic_rs::json;

use crate::app::App;
use crate::app::JobDone;
use crate::http::Client;
use crate::query::Auth;
use crate::query::Operation;
use crate::time::parse_iso_ms;
use crate::utils::Generation;
use crate::watchpoints::num_field;
use crate::watchpoints::push_fields;
use crate::watchpoints::str_field;

const READ: Operation = Operation::new(
    "FollowButton_User",
    "1131e2a2138f219d96db8deda8eb06b217c0669e4fd33b8bed47623fc9764b33",
);
const FOLLOW: Operation = Operation::new(
    "FollowButton_FollowUser",
    "800e7346bdf7e5278a3c1d3f21b2b56e2639928f86815677a7126b093b2fdd08",
);
const UNFOLLOW: Operation = Operation::new(
    "FollowButton_UnfollowUser",
    "f7dae976ebf41c755ae2d758546bfd176b4eeb856656098bb40e0a672ca0d880",
);

#[derive(Default)]
pub struct Follows {
    /// The channels with a change that Twitch has not answered yet.
    changing: Vec<u64>,
    /// Moves when a change starts and when it ends, so that a read which
    /// overlapped one is known to be out of date.
    changes: Generation,
}

/// Whether the account follows `channel`, from the `data` of [`READ`]. `None`
/// when Twitch does not say, or does not let the account follow it.
fn parse(channel: u64, data: &Value) -> Option<bool> {
    let user = &data["user"];
    let own = &user["self"];
    if num_field(user, &["id"]) != Some(channel) || !own.is_object() {
        return None;
    }
    let following = own["follower"].is_object();
    (following || own["canFollow"].as_bool() == Some(true)).then_some(following)
}

/// The mutation, and the field that answers.
fn mutation(channel: u64, follow: bool) -> (Value, &'static str) {
    let target = channel.to_string();
    if follow {
        // As Twitch's page does it: its notifications start switched on.
        let input = json!({ "targetID": target, "disableNotifications": false });
        (FOLLOW.body(&json!({ "input": input })), "followUser")
    } else {
        let input = json!({ "targetID": target });
        (UNFOLLOW.body(&json!({ "input": input })), "unfollowUser")
    }
}

/// Whether Twitch made the change. The error is for the log.
fn parse_change(data: &Value, field: &str) -> Result<(), String> {
    let answer = &data[field];
    if let Some(code) = answer["error"]["code"].as_str() {
        return Err(format!("{field} was refused: {code}"));
    }
    // A follow that was made is named; an unfollow may have none to name.
    if answer.is_object() && (field != "followUser" || answer["follow"].is_object()) {
        Ok(())
    } else {
        Err(format!("{field} did nothing"))
    }
}

/// Sends one change, once. The error is for the person to read.
async fn change(client: &Client, auth: &Auth, channel: u64, follow: bool) -> Result<(), String> {
    let (body, field) = mutation(channel, follow);
    let data = auth
        .change(client, &body)
        .await
        .map_err(|error| (error.unanswered(), error.about(field)));
    let changed = data.and_then(|data| parse_change(&data, field).map_err(|error| (false, error)));
    changed.map_err(|(unanswered, error)| {
        tracing::warn!(target: "chat", "{error}");
        match (unanswered, follow) {
            (true, _) => "Twitch did not answer. Try again.",
            (false, true) => "Twitch refused the follow. You can follow on Twitch's website.",
            (false, false) => "Twitch refused the unfollow. You can unfollow on Twitch's website.",
        }
        .to_owned()
    })
}

impl App {
    /// The account is another one, or none.
    pub(crate) fn reset_follows(&mut self) {
        for channel in std::mem::take(&mut self.follows.changing) {
            self.bus.publish(Update::FollowChanged {
                channel,
                result: Err("You signed out before Twitch answered.".to_owned()),
            });
        }
    }

    pub(crate) fn read_follow(&mut self, channel: u64) {
        let Some((login, auth)) = self.channel_auth(channel) else {
            self.publish_follow(channel, None);
            return;
        };
        let client = Rc::clone(&self.client);
        let epoch = self.watchpoints.epoch();
        let changes = self.follows.changes;
        self.spawn_job(async move {
            let query = READ.body(&json!({ "login": login }));
            let result = auth.read(&client, "the follow", &query).await;
            let result = result.map(|data| parse(channel, &data));
            JobDone::FollowRead(epoch, changes, channel, result)
        });
    }

    pub(crate) fn on_follow_read(
        &mut self,
        epoch: Generation,
        changes: Generation,
        channel: u64,
        result: Result<Option<bool>, String>,
    ) {
        if epoch != self.watchpoints.epoch() || self.follows.changing.contains(&channel) {
            // The end of the change says how it is.
            return;
        }
        if changes != self.follows.changes {
            self.read_follow(channel);
            return;
        }
        let following = result.unwrap_or_else(|error| {
            tracing::info!(target: "chat", "{error}");
            None
        });
        self.publish_follow(channel, following);
    }

    /// Follows a channel on Twitch, or unfollows it. Whatever comes of it is one
    /// [`Update::FollowChanged`].
    pub(crate) fn set_follow(&mut self, channel: u64, follow: bool) {
        let refused = if self.follows.changing.contains(&channel) {
            "Twitch is still working on the last change."
        } else if let Some(auth) = self.auth() {
            self.follows.changing.push(channel);
            self.follows.changes.bump();
            let client = Rc::clone(&self.client);
            let epoch = self.watchpoints.epoch();
            self.spawn_job(async move {
                let result = change(&client, &auth, channel, follow).await;
                JobDone::FollowChanged(epoch, channel, follow, result)
            });
            // Shown as done until Twitch says otherwise.
            self.publish_follow(channel, Some(follow));
            return;
        } else {
            "Sign in to Twitch to follow a channel."
        };
        self.bus.publish(Update::FollowChanged {
            channel,
            result: Err(refused.to_owned()),
        });
    }

    pub(crate) fn on_follow_changed(
        &mut self,
        epoch: Generation,
        channel: u64,
        follow: bool,
        result: Result<(), String>,
    ) {
        if epoch != self.watchpoints.epoch() {
            return;
        }
        self.follows.changing.drop_item(&channel);
        self.follows.changes.bump();
        if result.is_ok() {
            self.set_followed(channel, follow.then(crate::time::now_ms));
        } else {
            self.publish_follow(channel, Some(!follow));
            // An answer that got lost can still have made the change.
            self.read_follow(channel);
        }
        self.bus.publish(Update::FollowChanged { channel, result });
    }

    /// One `follows` push: a follow or unfollow made anywhere.
    pub(crate) fn on_follow_push(&mut self, pubsub: &Value) {
        let fields = push_fields(pubsub);
        let at_ms = str_field(fields, &["timestamp"]).and_then(parse_iso_ms);
        let since_ms = match str_field(pubsub, &["type"]) {
            Some("user-followed") => Some(at_ms.unwrap_or_else(crate::time::now_ms)),
            Some("user-unfollowed") => None,
            _ => return,
        };
        let Some(channel) = num_field(fields, &["target_user_id"]) else {
            return;
        };
        // A read under way may be from before this. The end of a change made
        // here says how it is.
        self.follows.changes.bump();
        if !self.follows.changing.contains(&channel) {
            self.set_followed(channel, since_ms);
        }
    }

    /// The account follows a channel since then, or does not: for the button,
    /// and for a followers-only chat.
    fn set_followed(&mut self, channel: u64, since_ms: Option<i64>) {
        self.publish_follow(channel, Some(since_ms.is_some()));
        self.set_standing_followed(channel, since_ms.map_or(Followed::No, Followed::Since));
    }

    fn publish_follow(&self, channel: u64, following: Option<bool>) {
        self.bus.publish(Update::Follow { channel, following });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn value(text: &str) -> Value {
        sonic_rs::from_str(text).unwrap()
    }

    #[test]
    fn a_channel_is_followed_or_can_be_or_neither() {
        let read = |own: &str| {
            let data = value(&format!(r#"{{"user": {{"id": "7", "self": {own}}}}}"#));
            parse(7, &data)
        };
        let followed = r#"{"followedAt": "2026-01-01T00:00:00Z", "disableNotifications": false}"#;
        let own = |can: bool, follower: &str| {
            read(&format!(
                r#"{{"canFollow": {can}, "follower": {follower}}}"#
            ))
        };
        assert_eq!(own(true, followed), Some(true));
        assert_eq!(own(false, followed), Some(true));
        assert_eq!(own(true, "null"), Some(false));
        assert_eq!(own(false, "null"), None);
        // Signed out.
        assert_eq!(read("null"), None);
        assert_eq!(parse(7, &value(r#"{"user": null}"#)), None);
        // The login belongs to another channel by now.
        let other = r#"{"user": {"id": "8", "self": {"canFollow": true, "follower": null}}}"#;
        assert_eq!(parse(7, &value(other)), None);
    }

    #[test]
    fn a_change_names_one_channel() {
        let input = |follow| {
            let (body, field) = mutation(7, follow);
            (body["variables"]["input"].clone(), field)
        };
        assert_eq!(
            input(true),
            (
                json!({ "targetID": "7", "disableNotifications": false }),
                "followUser"
            )
        );
        assert_eq!(input(false), (json!({ "targetID": "7" }), "unfollowUser"));
    }

    #[test]
    fn only_a_change_that_was_made_counts() {
        let follow = |text: &str| parse_change(&value(text), "followUser");
        let made = r#"{"followUser": {"follow": {"user": {"id": "7"}}, "error": null}}"#;
        assert_eq!(follow(made), Ok(()));
        let refused = follow(r#"{"followUser": {"follow": null, "error": {"code": "NO"}}}"#);
        assert!(refused.unwrap_err().contains("NO"));
        assert!(follow(r#"{"followUser": {"follow": null, "error": null}}"#).is_err());
        assert!(follow(r#"{"followUser": null}"#).is_err());
        let unfollow = |text: &str| parse_change(&value(text), "unfollowUser");
        assert_eq!(unfollow(r#"{"unfollowUser": {"follow": null}}"#), Ok(()));
        assert!(unfollow(r#"{"unfollowUser": null}"#).is_err());
    }

    #[cfg(not(miri))]
    #[test]
    fn signed_out_nothing_is_sent_and_the_window_is_told() {
        let mut app = crate::app::tests::app();
        app.set_follow(7, true);
        app.read_follow(7);
        assert_eq!(app.follows.changing, [] as [u64; 0]);
        let updates: Vec<Update> = app
            .bus
            .take_pending()
            .into_iter()
            .map(|broadcast| broadcast.update)
            .collect();
        assert!(updates.iter().any(|update| matches!(
            update,
            Update::FollowChanged {
                channel: 7,
                result: Err(_)
            }
        )));
        assert!(updates.iter().any(|update| matches!(
            update,
            Update::Follow {
                channel: 7,
                following: None
            }
        )));
    }
}
