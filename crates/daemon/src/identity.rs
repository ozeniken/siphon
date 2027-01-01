//! How the account looks in chat: its color, and the badges it wears.
//!
//! Twitch keeps one badge for every channel, and lets a channel's own badge
//! take its place there. Every query and mutation is Twitch's own, named by
//! its hash; see `notes/points-and-drops.md`.

use std::collections::VecDeque;
use std::mem::discriminant;
use std::rc::Rc;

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
use crate::menu::ChannelRead;
use crate::menu::Menu;
use crate::menu::Menus;
use crate::query::Auth;
use crate::query::Operation;
use crate::rewards::array;
use crate::utils::Generation;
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

#[derive(Default)]
pub struct Identities {
    channels: Menus<Identity>,
    /// The changes Twitch has not answered, each with the channel whose menu it
    /// was made in. The first is on its way; all of them show already.
    changes: VecDeque<(u64, IdentityChange)>,
}

/// How the account looks in one channel, and the pictures in it.
#[derive(Debug)]
pub struct Identity {
    view: IdentityView,
    pictures: Vec<ImageKey>,
}

/// The badge the account chose to wear here. A channel's own badge goes before
/// the one for every channel.
fn chosen(view: &IdentityView) -> Option<BadgeId> {
    let own = view.channel.chosen.as_ref();
    own.or(view.global.chosen.as_ref()).cloned()
}

/// Makes a change before Twitch has.
fn apply(view: &mut IdentityView, change: &IdentityChange) {
    let before = chosen(view);
    match change {
        IdentityChange::Color(color) => view.color = Some(*color),
        IdentityChange::GlobalBadge(badge) => view.global.chosen.clone_from(badge),
        IdentityChange::ChannelBadge(badge) => view.channel.chosen.clone_from(badge),
    }
    let after = chosen(view);
    if before == after {
        return;
    }
    view.worn.retain(|badge| Some(id_of(badge)) != before);
    let mut offered = view.channel.offered.iter().chain(&view.global.offered);
    if let Some(badge) = offered.find(|badge| Some(id_of(badge)) == after)
        && !view.worn.contains(badge)
    {
        view.worn.push(badge.clone());
    }
}

/// Collects the pictures of the badges it reads.
#[derive(Default)]
struct Badges(Vec<ImageKey>);

impl Badges {
    fn one(&mut self, raw: &Value) -> Option<ChatBadge> {
        let set = str_field(raw, &["setID"])?.to_owned();
        let picture = str_field(raw, &["image2x", "image1x"]).map(ImageKey::badge);
        let badge = ChatBadge {
            set,
            version: str_field(raw, &["version"]).unwrap_or_default().to_owned(),
            title: str_field(raw, &["title"]).map(str::to_owned),
            image: picture.as_ref().map(ImageKey::id),
        };
        self.0.extend(picture);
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

impl ChannelRead for Identity {
    const FAILED: &'static str = "Your badges could not be loaded.";
    const NAME: &'static str = "chat identity";
    const SIGNED_OUT: &'static str = "Sign in to Twitch to change how you look in chat.";

    async fn read(client: &Client, auth: &Auth, _: u64, login: &str) -> Result<Self, String> {
        let variables = json!({ "channelLogin": login });
        let queries = [
            ("the badges", BADGES.body(&variables)),
            ("the chat identity", LOOK.body(&variables)),
        ];
        let [badges, look] = auth.read_all(client, queries).await?;
        parse(&badges, &look).ok_or_else(|| "Twitch did not name the account".to_owned())
    }

    fn done(epoch: Generation, channel: u64, result: Result<Self, String>) -> JobDone {
        JobDone::IdentityRead(epoch, channel, result)
    }

    fn failed(channel: u64, why: String) -> Update {
        Update::Identity {
            channel,
            identity: Err(why),
        }
    }

    fn keep(self, app: &mut App, channel: u64) {
        app.set_own_look(channel, &self.view);
        app.keep_menu(channel, self);
    }
}

impl Menu for Identity {
    fn menus(app: &mut App) -> &mut Menus<Self> {
        &mut app.identities.channels
    }

    fn pictures(&self) -> &[ImageKey] {
        &self.pictures
    }

    fn view(&self, channel: u64) -> Update {
        Update::Identity {
            channel,
            identity: Ok(Box::new(self.view.clone())),
        }
    }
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
    let data = auth.change(client, body).await.map_err(|error| {
        tracing::info!(target: "chat", "{}", error.about(field));
        if error.unanswered() {
            "Twitch did not answer. Try again."
        } else {
            "Twitch refused this change."
        }
        .to_owned()
    })?;
    parse_change(&data, field)
}

impl App {
    /// The account is another one, or none.
    pub(crate) fn reset_identities(&mut self) {
        if let Some((channel, _)) = std::mem::take(&mut self.identities).changes.pop_front() {
            self.bus.publish(Update::IdentityChanged {
                channel,
                result: Err("You signed out before Twitch answered.".to_owned()),
            });
        }
    }

    pub(crate) fn on_identity_read(
        &mut self,
        epoch: Generation,
        channel: u64,
        result: Result<Identity, String>,
    ) {
        // The read after a change knows more than one that began before it.
        if self.identities.changes.is_empty() {
            self.finish_read(epoch, channel, result);
        }
    }

    /// Changes how the account looks: at once in the windows, and on Twitch after
    /// the changes before it. Whatever comes of it is one
    /// [`Update::IdentityChanged`].
    pub(crate) fn change_identity(&mut self, channel: u64, wanted: IdentityChange) {
        if self.channel_auth(channel).is_none() {
            self.bus.publish(Update::IdentityChanged {
                channel,
                result: Err(Identity::SIGNED_OUT.to_owned()),
            });
            return;
        }
        if let Some(mut identity) = self.identities.channels.take(channel) {
            apply(&mut identity.view, &wanted);
            identity.keep(self, channel);
        }
        let changes = &mut self.identities.changes;
        // Only the last choice counts of those that wait.
        let mut at = 0;
        changes.retain(|(other, change)| {
            at += 1;
            at == 1 || *other != channel || discriminant(change) != discriminant(&wanted)
        });
        changes.push_back((channel, wanted));
        if changes.len() == 1 {
            self.send_identity_change();
        }
    }

    /// Sends the first change that waits.
    fn send_identity_change(&mut self) {
        while let Some((channel, wanted)) = self.identities.changes.front() {
            let channel = *channel;
            let (body, field) = mutation(channel, wanted);
            if let Some((login, auth)) = self.channel_auth(channel) {
                let client = Rc::clone(&self.client);
                let epoch = self.watchpoints.epoch();
                self.spawn_job(async move {
                    let result = change(&client, &auth, &body, field).await;
                    let identity = Identity::read(&client, &auth, channel, &login).await;
                    JobDone::IdentityChanged(epoch, channel, result, identity)
                });
                return;
            }
            self.identities.changes.pop_front();
            self.bus.publish(Update::IdentityChanged {
                channel,
                result: Err(Identity::SIGNED_OUT.to_owned()),
            });
        }
    }

    /// What Twitch has now takes the place of what was shown, under the changes
    /// that still wait.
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
        self.identities.changes.pop_front();
        // The color and the global badge count in every channel.
        self.identities.channels.clear();
        let identity = identity.map(|mut identity| {
            let waiting = self.identities.changes.iter();
            for (_, change) in waiting.filter(|(other, _)| *other == channel) {
                apply(&mut identity.view, change);
            }
            identity
        });
        self.finish_read(epoch, channel, identity);
        self.bus
            .publish(Update::IdentityChanged { channel, result });
        self.send_identity_change();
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
        let picture = ImageKey::from("u/t");
        assert_eq!(view.worn[0].image, Some(picture.id()));
        assert!(identity.pictures.contains(&picture));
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
        app.change_identity(7, IdentityChange::GlobalBadge(None));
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
        assert!(app.identities.changes.is_empty());
    }

    fn look() -> IdentityView {
        let drawn = |set: &str| ChatBadge {
            set: set.to_owned(),
            version: "1".to_owned(),
            title: None,
            image: None,
        };
        IdentityView {
            login: "me".to_owned(),
            display_name: "Me".to_owned(),
            color: None,
            worn: vec![drawn("moderator"), drawn("turbo")],
            global: BadgeChoices {
                offered: vec![drawn("turbo"), drawn("premium")],
                chosen: Some(badge("turbo", "1")),
            },
            channel: BadgeChoices {
                offered: vec![drawn("subscriber")],
                chosen: None,
            },
        }
    }

    #[test]
    fn a_change_shows_as_twitch_would_make_it() {
        let mut view = look();
        let worn = |view: &IdentityView| {
            let sets = view.worn.iter().map(|badge| badge.set.clone());
            sets.collect::<Vec<_>>().join(" ")
        };
        let here = |badge| IdentityChange::ChannelBadge(badge);
        let global = |badge| IdentityChange::GlobalBadge(badge);
        apply(&mut view, &here(Some(badge("subscriber", "1"))));
        assert_eq!(worn(&view), "moderator subscriber");
        apply(&mut view, &global(Some(badge("premium", "1"))));
        assert_eq!(worn(&view), "moderator subscriber", "its own goes first");
        apply(&mut view, &here(None));
        assert_eq!(worn(&view), "moderator premium");
        apply(&mut view, &global(None));
        assert_eq!(worn(&view), "moderator");
    }

    #[cfg(not(miri))]
    #[test]
    fn a_change_shows_at_once_and_a_refusal_takes_it_back() {
        crate::app::tests::run(async {
            let mut app = crate::app::tests::following("one", false);
            app.login_state.access = Some("token".to_owned());
            app.config.account = Some(siphon_shared::riffle::Account {
                login: "me".to_owned(),
                user_id: 9,
                avatar: None,
            });
            let identity = || Identity {
                view: look(),
                pictures: Vec::new(),
            };
            let epoch = app.watchpoints.epoch();
            app.on_identity_read(epoch, 1, Ok(identity()));
            let color = |app: &App| app.identities.channels.get(1).unwrap().view.color;
            let (red, green) = (ChatColor::Twitch(0xff_0000), ChatColor::Twitch(0x00_ff00));
            let blue = ChatColor::Twitch(0x00_00ff);
            for wanted in [red, green, blue] {
                app.change_identity(1, IdentityChange::Color(wanted));
                assert_eq!(color(&app), Some(wanted));
            }
            assert_eq!(app.identities.changes.len(), 2, "green is not asked for");

            app.on_identity_read(epoch, 1, Ok(identity()));
            assert_eq!(color(&app), Some(blue), "an old read does not count");
            app.on_identity_changed(epoch, 1, Ok(()), Ok(identity()));
            assert_eq!(color(&app), Some(blue), "the last one still waits");
            app.on_identity_changed(epoch, 1, Err("no".to_owned()), Ok(identity()));
            assert_eq!(color(&app), None);
        });
    }
}
