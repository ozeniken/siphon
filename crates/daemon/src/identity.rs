//! How the account looks in chat: its color, and the badges it wears.
//!
//! Twitch keeps one badge for every channel, and lets a channel's own badge
//! take its place there. Every query and mutation is Twitch's own, named by
//! its hash; see `notes/points-and-drops.md`.

use std::collections::HashMap;
use std::rc::Rc;

use futures_util::future::try_join;
use siphon_shared::riffle::BadgeChoices;
use siphon_shared::riffle::BadgeId;
use siphon_shared::riffle::ChatBadge;
use siphon_shared::riffle::IdentityChange;
use siphon_shared::riffle::IdentityView;
use siphon_shared::riffle::Update;
use sonic_rs::JsonValueTrait as _;
use sonic_rs::Value;
use sonic_rs::json;

use crate::app::App;
use crate::app::JobDone;
use crate::chat::image::ImageKey;
use crate::chat::irc::parse_color;
use crate::http::Client;
use crate::http::Replay;
use crate::persisted::Auth;
use crate::persisted::Operation;
use crate::rewards::array;
use crate::utils::Generation;
use crate::watchpoints::answer_data;
use crate::watchpoints::str_field;

const BADGES: Operation = Operation::new(
    "ChatSettings_Badges",
    "f30c0381c916b81bad77302c3cf986094364fa2dfc63a598804cb5ee3743225c",
);
const LOOK: Operation = Operation::new(
    "ChatSettings_CurrentUser",
    "42c75568e2564e978ed878ef8f88cb51d2df89811159b2eba6101ae7a18d8b04",
);
const SET_COLOR: Operation = Operation::new(
    "Chat_UpdateChatColorV2",
    "286a64b6873a76e112978cfb3eaa6b4e33a55b7d0cd0a1593c790f56db2b2740",
);
const WEAR_GLOBAL: Operation = Operation::new(
    "ChatSettings_SelectGlobalBadge",
    "5e1b7f0ba771ca8eb81c0fcd5b8f4ff559ec2dc71cc9256e04ec2665049fc4e5",
);
const DROP_GLOBAL: Operation = Operation::new(
    "ChatSettings_DeselectGlobalBadge",
    "550287f1adb54f7628341351cd783f4dc7ec1afc99f1ac7826da6e2432969b5b",
);
const WEAR_HERE: Operation = Operation::new(
    "ChatSettings_SelectChannelBadge",
    "c611ec7794e2c8a0f368fa8bb2bce9ff84fbd66f768d0e5dfc86440eeb18f2aa",
);
const DROP_HERE: Operation = Operation::new(
    "ChatSettings_DeselectChannelBadge",
    "ba0c75a2d924ecf9eafa78fae615c79930ebf34145a480b14084daf43ffbe484",
);

const SIGNED_OUT: &str = "Sign in to Twitch to change how you look in chat.";

#[derive(Default)]
pub struct Identities {
    channels: HashMap<u64, Identity>,
    /// The channel whose menu a change was made in, until Twitch answers.
    changing: Option<u64>,
}

/// How the account looks in one channel. The view's pictures stay empty here;
/// they are filled in as it is published.
#[derive(Debug)]
pub struct Identity {
    view: IdentityView,
    pictures: HashMap<BadgeId, ImageKey>,
}

/// Collects the badges of an answer and where their pictures are.
#[derive(Default)]
struct Badges(HashMap<BadgeId, ImageKey>);

impl Badges {
    fn one(&mut self, raw: &Value) -> Option<ChatBadge> {
        let id = BadgeId {
            set: str_field(raw, &["setID"])?.to_owned(),
            version: str_field(raw, &["version"]).unwrap_or_default().to_owned(),
        };
        let badge = ChatBadge {
            set: id.set.clone(),
            version: id.version.clone(),
            title: str_field(raw, &["title"]).map(str::to_owned),
            image: None,
        };
        if let Some(url) = str_field(raw, &["image2x", "image1x"]) {
            self.0.insert(id, ImageKey::badge(url));
        }
        Some(badge)
    }

    /// Every badge once. Twitch leaves a `null` in the list for a badge it
    /// cannot name.
    fn list(&mut self, raw: &Value) -> Vec<ChatBadge> {
        let mut badges: Vec<ChatBadge> = Vec::new();
        for badge in array(raw).filter_map(|badge| self.one(badge)) {
            if !badges.contains(&badge) {
                badges.push(badge);
            }
        }
        badges
    }

    fn choices(&mut self, raw: &Value) -> BadgeChoices {
        BadgeChoices {
            offered: self.list(&raw["availableBadges"]),
            chosen: self.one(&raw["selectedBadge"]).map(|badge| id_of(&badge)),
        }
    }
}

fn id_of(badge: &ChatBadge) -> BadgeId {
    BadgeId {
        set: badge.set.clone(),
        version: badge.version.clone(),
    }
}

/// Reads the `data` of [`BADGES`] and [`LOOK`].
fn parse(badges: &Value, look: &Value) -> Option<Identity> {
    let user = &look["currentUser"];
    let login = str_field(user, &["login"])?;
    let mut found = Badges::default();
    let view = IdentityView {
        login: login.to_owned(),
        display_name: str_field(user, &["displayName"])
            .filter(|name| !name.is_empty())
            .unwrap_or(login)
            .to_owned(),
        color: str_field(user, &["chatColor"]).and_then(parse_color),
        worn: found.list(&look["user"]["self"]["displayBadges"]),
        global: found.choices(&badges["currentUser"]),
        channel: found.choices(&badges["user"]["self"]),
    };
    Some(Identity {
        view,
        pictures: found.0,
    })
}

async fn read(client: &Client, auth: &Auth, login: &str) -> Result<Identity, String> {
    let variables = json!({ "channelLogin": login });
    let (badges, look) = Box::pin(try_join(
        auth.read(client, "the badges", &BADGES, &variables),
        auth.read(client, "the chat identity", &LOOK, &variables),
    ))
    .await?;
    parse(&badges, &look).ok_or_else(|| "Twitch did not name the account".to_owned())
}

/// The mutation of a change, and the field that answers.
fn mutation(channel: u64, change: &IdentityChange) -> (Value, &'static str) {
    let named = |badge: &BadgeId| {
        // The page sends no version for a badge that has none.
        let version = (!badge.version.is_empty()).then_some(badge.version.as_str());
        json!({ "badgeSetID": badge.set, "badgeSetVersion": version })
    };
    match change {
        IdentityChange::Color(color) => (
            SET_COLOR.body(&json!({ "input": { "color": color.to_string() } })),
            "updateChatColorV2",
        ),
        IdentityChange::GlobalBadge(Some(badge)) => (
            WEAR_GLOBAL.body(&json!({ "input": named(badge) })),
            "selectGlobalBadge",
        ),
        IdentityChange::GlobalBadge(None) => (DROP_GLOBAL.body(&json!({})), "deselectGlobalBadge"),
        IdentityChange::ChannelBadge(badge) => {
            let mut input = badge.as_ref().map_or_else(|| json!({}), named);
            input["channelID"] = json!(channel.to_string());
            let (operation, field) = if badge.is_some() {
                (&WEAR_HERE, "selectChannelBadge")
            } else {
                (&DROP_HERE, "deselectChannelBadge")
            };
            (operation.body(&json!({ "input": input })), field)
        }
    }
}

/// Whether Twitch made the change. The error is for the person to read.
fn parse_change(data: &Value, field: &str) -> Result<(), String> {
    let answer = &data[field];
    if let Some(code) = answer["error"]["code"].as_str() {
        tracing::info!(target: "chat", "{field} was refused: {code}");
        return Err(match code {
            "TURBO_ONLY_COLOR" => "Only Turbo and Prime accounts can have this color.",
            _ => "Twitch refused this color.",
        }
        .to_owned());
    }
    if answer.is_object() && answer["isSuccessful"].as_bool() != Some(false) {
        Ok(())
    } else {
        Err("Twitch refused this change.".to_owned())
    }
}

async fn change(client: &Client, auth: &Auth, body: &Value, field: &str) -> Result<(), String> {
    let answer = auth.post(client, body, Replay::Never).await;
    let (status, value) = answer.map_err(|error| {
        tracing::info!(target: "chat", "no answer to {field}: {error}");
        "Twitch did not answer. Try again.".to_owned()
    })?;
    match answer_data(field, status, &value) {
        Ok(data) => parse_change(data, field),
        Err(error) => {
            tracing::info!(target: "chat", "{error}");
            Err("Twitch refused this change.".to_owned())
        }
    }
}

impl App {
    /// The account is another one, or none.
    pub(crate) fn reset_identities(&mut self) {
        if let Some(channel) = std::mem::take(&mut self.identities).changing {
            self.bus.publish(Update::IdentityChanged {
                channel,
                result: Err("You signed out before Twitch answered.".to_owned()),
            });
        }
    }

    pub(crate) fn read_identity(&mut self, channel: u64) {
        let Some((login, auth)) = self.channel_auth(channel) else {
            self.bus.publish(Update::Identity {
                channel,
                identity: Err(SIGNED_OUT.to_owned()),
            });
            return;
        };
        let client = Rc::clone(&self.client);
        let epoch = self.watchpoints.epoch();
        self.spawn_job(async move {
            JobDone::IdentityRead(epoch, channel, read(&client, &auth, &login).await)
        });
    }

    pub(crate) fn on_identity_read(
        &mut self,
        epoch: Generation,
        channel: u64,
        result: Result<Identity, String>,
    ) {
        // The read after a change knows more than one that began before it.
        if epoch != self.watchpoints.epoch() || self.identities.changing.is_some() {
            return;
        }
        match result {
            Ok(identity) => self.take_identity(channel, identity),
            Err(error) => {
                tracing::info!(target: "chat", "no chat identity for {channel}: {error}");
                self.bus.publish(Update::Identity {
                    channel,
                    identity: Err("Your badges could not be loaded.".to_owned()),
                });
            }
        }
    }

    fn take_identity(&mut self, channel: u64, identity: Identity) {
        for picture in identity.pictures.values() {
            self.kick_emote_image(picture);
        }
        self.set_own_look(channel, &identity.view);
        self.identities.channels.insert(channel, identity);
        self.publish_identity(channel);
    }

    /// Changes how the account looks. Whatever comes of it is one
    /// [`Update::IdentityChanged`].
    pub(crate) fn change_identity(&mut self, channel: u64, wanted: &IdentityChange) {
        let refused = if self.identities.changing.is_some() {
            "Twitch is still working on the last change."
        } else if let Some((login, auth)) = self.channel_auth(channel) {
            self.identities.changing = Some(channel);
            let (body, field) = mutation(channel, wanted);
            let client = Rc::clone(&self.client);
            let epoch = self.watchpoints.epoch();
            self.spawn_job(async move {
                let result = change(&client, &auth, &body, field).await;
                let identity = read(&client, &auth, &login).await;
                JobDone::IdentityChanged(epoch, channel, result, identity)
            });
            return;
        } else {
            SIGNED_OUT
        };
        self.bus.publish(Update::IdentityChanged {
            channel,
            result: Err(refused.to_owned()),
        });
    }

    pub(crate) fn on_identity_changed(
        &mut self,
        epoch: Generation,
        channel: u64,
        result: Result<(), String>,
        identity: Result<Identity, String>,
    ) {
        if epoch != self.watchpoints.epoch() {
            return;
        }
        self.identities.changing = None;
        // The color and the global badge count in every channel.
        self.identities.channels.clear();
        self.on_identity_read(epoch, channel, identity);
        self.bus
            .publish(Update::IdentityChanged { channel, result });
    }

    fn publish_identity(&self, channel: u64) {
        let Some(identity) = self.identities.channels.get(&channel) else {
            return;
        };
        let mut view = identity.view.clone();
        let badges = view
            .worn
            .iter_mut()
            .chain(&mut view.global.offered)
            .chain(&mut view.channel.offered);
        for badge in badges {
            let picture = identity.pictures.get(&id_of(badge));
            badge.image = picture.and_then(|key| Some(self.chat.images.get(key)?.id));
        }
        self.bus.publish(Update::Identity {
            channel,
            identity: Ok(Box::new(view)),
        });
    }

    pub(crate) fn on_identity_picture(&self, key: &ImageKey) {
        for (&channel, identity) in &self.identities.channels {
            if identity.pictures.values().any(|picture| picture == key) {
                self.publish_identity(channel);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use siphon_shared::riffle::ChatColor;

    use super::*;

    fn value(text: &str) -> Value {
        sonic_rs::from_str(text).unwrap()
    }

    fn badge(set: &str, version: &str) -> BadgeId {
        BadgeId {
            set: set.to_owned(),
            version: version.to_owned(),
        }
    }

    #[test]
    fn an_identity_has_the_badges_of_both_places() {
        let turbo = r#"{"setID": "turbo", "version": "1", "title": "Turbo", "image2x": "u/t"}"#;
        let sub = r#"{"setID": "subscriber", "version": "6", "title": "6-Month Subscriber"}"#;
        let badges = value(&format!(
            r#"{{"currentUser": {{"selectedBadge": {turbo}, "availableBadges": [null, {turbo}, {turbo}]}},
                "user": {{"self": {{"selectedBadge": null, "availableBadges": [{sub}]}}}}}}"#
        ));
        let look = value(&format!(
            r##"{{"currentUser": {{"login": "someone", "displayName": "", "chatColor": "#FF69B4"}},
                "user": {{"self": {{"displayBadges": [{turbo}]}}}}}}"##
        ));
        let identity = parse(&badges, &look).unwrap();
        let view = identity.view;
        assert_eq!(view.display_name, "someone");
        assert_eq!(view.color, Some(ChatColor::Twitch(0x00ff_69b4)));
        assert_eq!(view.global.chosen, Some(badge("turbo", "1")));
        assert_eq!(view.global.offered, view.worn);
        assert_eq!(view.channel.chosen, None);
        assert_eq!(view.channel.offered[0].version, "6");
        assert_eq!(
            identity.pictures,
            HashMap::from([(badge("turbo", "1"), ImageKey::from("u/t"))])
        );
        // Twitch answers without a user when the sign-in has run out.
        assert!(parse(&badges, &value(r#"{"currentUser": null}"#)).is_none());
    }

    #[test]
    fn a_change_is_made_as_twitchs_page_makes_it() {
        let input = |change: &IdentityChange| {
            let (body, field) = mutation(7, change);
            (body["variables"]["input"].clone(), field)
        };
        assert_eq!(
            input(&IdentityChange::Color(ChatColor::Twitch(0x00_80_00))),
            (json!({ "color": "#008000" }), "updateChatColorV2")
        );
        assert_eq!(
            input(&IdentityChange::GlobalBadge(Some(badge("turbo", "")))),
            (
                json!({ "badgeSetID": "turbo", "badgeSetVersion": null }),
                "selectGlobalBadge"
            )
        );
        assert_eq!(
            input(&IdentityChange::ChannelBadge(Some(badge("bits", "100")))),
            (
                json!({ "badgeSetID": "bits", "badgeSetVersion": "100", "channelID": "7" }),
                "selectChannelBadge"
            )
        );
        assert_eq!(
            input(&IdentityChange::ChannelBadge(None)),
            (json!({ "channelID": "7" }), "deselectChannelBadge")
        );
    }

    #[test]
    fn a_refused_change_says_why() {
        let color = |text: &str| parse_change(&value(text), "updateChatColorV2");
        assert_eq!(
            color(r#"{"updateChatColorV2": {"user": {"id": "1"}, "error": null}}"#),
            Ok(())
        );
        let turbo = color(r#"{"updateChatColorV2": {"error": {"code": "TURBO_ONLY_COLOR"}}}"#);
        assert!(turbo.unwrap_err().contains("Turbo"));
        let badge = |text: &str| parse_change(&value(text), "selectChannelBadge");
        assert!(badge(r#"{"selectChannelBadge": {"isSuccessful": false}}"#).is_err());
        assert!(badge(r#"{"selectChannelBadge": null}"#).is_err());
    }

    #[cfg(not(miri))]
    #[test]
    fn a_change_that_cannot_start_is_answered() {
        let mut app = crate::app::tests::app();
        app.change_identity(7, &IdentityChange::GlobalBadge(None));
        let answered = app.bus.take_pending().into_iter().any(|broadcast| {
            matches!(
                broadcast.update,
                Update::IdentityChanged {
                    channel: 7,
                    result: Err(_)
                }
            )
        });
        assert!(answered);
        assert_eq!(app.identities.changing, None);
    }
}
