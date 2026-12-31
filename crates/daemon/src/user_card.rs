//! Who somebody in a chat is: what their account says, and how long they have
//! subscribed to that channel.
//!
//! One read of Twitch's own query for each card that is opened. What they said
//! comes from the saved chat (`chat/history/search.rs`).

use std::num::NonZeroU64;
use std::rc::Rc;

use siphon_shared::riffle::Response;
use siphon_shared::riffle::RpcError;
use siphon_shared::riffle::UserCardView;
use siphon_shared::riffle::UserSubscription;
use sonic_rs::JsonValueTrait as _;
use sonic_rs::Value;
use sonic_rs::json;

use crate::app::App;
use crate::app::Asker;
use crate::app::JobDone;
use crate::chat::image::ImageKey;
use crate::query;
use crate::query::GqlError;
use crate::query::Operation;
use crate::time::parse_iso_ms;
use crate::watchpoints::as_u32;
use crate::watchpoints::num_field;
use crate::watchpoints::str_field;

const READ: Operation = Operation::new(
    "ViewerCardHeader",
    "18d1a553b18e5530fa7810d2328ca5e4353891033e1e89ecfe9c3e6e6aaf6090",
);

/// A card, and the picture its id stands for.
pub type Card = (UserCardView, Option<ImageKey>);

/// The subscription somebody has now. Twitch does not say it to somebody who is
/// not signed in.
fn parse_subscription(sub: &Value) -> Option<UserSubscription> {
    sub.is_object().then(|| UserSubscription {
        // "1000" is Tier 1.
        tier: num_field(sub, &["tier"]).map_or(1, |tier| as_u32(tier / 1000).max(1)),
        prime: sub["purchasedWithPrime"].as_bool() == Some(true),
        gift: sub["gift"]["isGift"].as_bool() == Some(true),
    })
}

/// Reads Twitch's answer. It can refuse the subscription and still give the account,
/// so an error in it only counts when there is no account.
fn parse(answer: &Value) -> Result<Card, RpcError> {
    let user = &answer["data"]["user"];
    let id = num_field(user, &["id"]).and_then(NonZeroU64::new);
    let login = str_field(user, &["login"]);
    let (Some(id), Some(login)) = (id, login) else {
        return Err(match query::answer_data(answer) {
            Ok(_) => RpcError::NotFound,
            Err(error) => failed(&error),
        });
    };
    let picture = str_field(user, &["profileImageURL"]).map(ImageKey::from);
    let card = UserCardView {
        id,
        login: login.to_owned(),
        display_name: str_field(user, &["displayName"])
            .unwrap_or(login)
            .to_owned(),
        picture: picture.as_ref().map(ImageKey::id),
        created_at_ms: str_field(user, &["createdAt"]).and_then(parse_iso_ms),
        months: num_field(&user["relationship"]["cumulativeTenure"], &["months"]).map_or(0, as_u32),
        subscription: parse_subscription(&user["relationship"]["subscriptionBenefit"]),
    };
    Ok((card, picture))
}

fn failed(error: &GqlError) -> RpcError {
    RpcError::Failed(error.about("the user card"))
}

impl App {
    /// Reads who `login` is, and how long they subscribed to `channel`.
    pub(crate) fn get_user_card(&mut self, asker: Asker, channel: u64, login: &str) {
        let auth = self.auth();
        let client = Rc::clone(&self.client);
        let body = READ.body(&json!({
            "targetLogin": login,
            "channelID": channel.to_string(),
            "hasChannelID": true,
        }));
        self.spawn_job(async move {
            let answer = query::ask(&client, auth.as_ref(), &body).await;
            let card = answer
                .map_err(|error| failed(&error))
                .and_then(|answer| parse(&answer));
            JobDone::UserCardRead(asker, card)
        });
    }

    /// What a window is told of a card that was read.
    pub(crate) fn user_card_answer(
        &mut self,
        card: Result<Card, RpcError>,
    ) -> Result<Response, RpcError> {
        let (card, picture) = card?;
        if let Some(picture) = &picture {
            self.know_picture(picture);
        }
        Ok(Response::UserCard(Box::new(card)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(relationship: &str, errors: &str) -> Result<Card, RpcError> {
        let answer = format!(
            r#"{{"data": {{"user": {{"id": "7", "login": "ann", "displayName": "Ann",
                "profileImageURL": "https://a.tv/p.png", "createdAt": "1970-01-01T00:00:01Z",
                "relationship": {relationship}}}}}{errors}}}"#
        );
        parse(&sonic_rs::from_str(&answer).expect("json"))
    }

    #[test]
    fn a_card_says_who_somebody_is_and_how_long_they_subscribed() {
        let (card, picture) = read(
            r#"{"cumulativeTenure": {"months": 14, "daysRemaining": 3},
                "subscriptionBenefit": {"tier": "3000", "purchasedWithPrime": false,
                    "gift": {"isGift": true}}}"#,
            "",
        )
        .expect("a card");
        assert_eq!((card.id.get(), &*card.login), (7, "ann"));
        assert_eq!(card.created_at_ms, Some(1000));
        assert_eq!(card.picture, picture.map(|picture| picture.id()));
        let subscription = UserSubscription {
            tier: 3,
            prime: false,
            gift: true,
        };
        assert_eq!((card.months, card.subscription), (14, Some(subscription)));
    }

    #[test]
    fn a_refused_subscription_leaves_the_account() {
        let subscribed = |relationship: &str, errors: &str| {
            let (card, _) = read(relationship, errors).expect("a card");
            (card.months, card.subscription)
        };
        let nothing = r#"{"cumulativeTenure": null, "subscriptionBenefit": null}"#;
        assert_eq!(subscribed(nothing, ""), (0, None));
        // Twitch refuses only that part to somebody who is not signed in.
        let refused = r#", "errors": [{"message": "failed integrity check"}]"#;
        assert_eq!(subscribed("null", refused), (0, None));
    }

    #[test]
    fn nobody_by_that_name_is_not_a_failure_of_twitch() {
        let parse = |text: &str| parse(&sonic_rs::from_str(text).expect("json")).map(|_| ());
        assert_eq!(
            parse(r#"{"data": {"user": null}}"#),
            Err(RpcError::NotFound)
        );
        let refused = parse(r#"{"errors": [{"message": "PersistedQueryNotFound"}]}"#);
        assert!(matches!(refused, Err(RpcError::Failed(_))));
    }
}
