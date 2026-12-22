//! 7TV name paints and badges, looked up per chatter from the v4 GQL.

use std::collections::BTreeSet;
use std::collections::HashMap;
use std::fmt::Write as _;
use std::rc::Rc;

use siphon_shared::riffle::ChatMessageView;
use siphon_shared::riffle::SevenTvStyle;
use sonic_rs::JsonContainerTrait as _;
use sonic_rs::JsonValueTrait as _;
use sonic_rs::Value;

use crate::app::App;
use crate::app::JobDone;

/// Chatters asked about in one request.
const BATCH: usize = 25;
/// Chatters remembered before the cache starts over.
const CAP: usize = 4096;
const SELECTION: &str = "style { activePaint { data { layers { ty { __typename ... on PaintLayerTypeLinearGradient { angle repeating stops { at color { hex } } } ... on PaintLayerTypeRadialGradient { repeating stops { at color { hex } } } } } shadows { color { hex } offsetX offsetY blur } } } activeBadge { images { url mime scale } } }";

/// What one chatter wears.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Cosmetic {
    /// The badge's picture URL.
    badge: Option<String>,
    /// The name paint as a CSS gradient. Image paints have none: ZGUI cannot
    /// cut a picture to text.
    paint: Option<String>,
    /// The paint's drop shadows as a CSS `text-shadow`.
    shadow: Option<String>,
}

#[derive(Debug, Default)]
pub struct Cosmetics {
    /// `None` for a chatter who wears nothing, or could not be asked about.
    known: HashMap<u64, Option<Cosmetic>>,
    queue: BTreeSet<u64>,
    in_flight: bool,
}

impl Cosmetics {
    fn get(&self, user: u64) -> Option<&Cosmetic> {
        self.known.get(&user)?.as_ref()
    }

    /// The badge picture a chatter wears.
    pub fn badge_url(&self, user: u64) -> Option<&str> {
        self.get(user)?.badge.as_deref()
    }
}

fn number(value: &Value) -> f64 {
    value.as_f64().unwrap_or(0.0)
}

fn gradient(layer: &Value) -> Option<String> {
    let ty = &layer["ty"];
    let mut css = String::new();
    if ty["repeating"].as_bool().unwrap_or(false) {
        css.push_str("repeating-");
    }
    match ty["__typename"].as_str()? {
        "PaintLayerTypeLinearGradient" => {
            let _ = write!(css, "linear-gradient({}deg", number(&ty["angle"]));
        }
        "PaintLayerTypeRadialGradient" => css.push_str("radial-gradient(circle"),
        _ => return None,
    }
    let stops: Vec<(f64, &str)> = ty["stops"]
        .as_array()?
        .iter()
        .filter_map(|stop| Some((number(&stop["at"]), stop["color"]["hex"].as_str()?)))
        .collect();
    let &(_, first) = stops.first()?;
    for (at, color) in &stops {
        let _ = write!(css, ", {color} {:.2}%", at * 100.0);
    }
    // A gradient needs two stops.
    if stops.len() == 1 {
        let _ = write!(css, ", {first} 100%");
    }
    css.push(')');
    Some(css)
}

/// Reads one `userByConnection` answer.
fn parse(user: &Value) -> Option<Cosmetic> {
    let style = &user["style"];
    let data = &style["activePaint"]["data"];
    let paint = data["layers"]
        .as_array()
        .and_then(|layers| layers.iter().find_map(gradient));
    let shadow = paint.as_ref().and_then(|_| {
        let shadows: Vec<String> = data["shadows"]
            .as_array()?
            .iter()
            .filter_map(|shadow| {
                Some(format!(
                    "{}px {}px {}px {}",
                    number(&shadow["offsetX"]),
                    number(&shadow["offsetY"]),
                    number(&shadow["blur"]),
                    shadow["color"]["hex"].as_str()?
                ))
            })
            .collect();
        (!shadows.is_empty()).then(|| shadows.join(", "))
    });
    let badge = style["activeBadge"]["images"]
        .as_array()
        .and_then(|images| {
            images
                .iter()
                .find(|image| {
                    image["mime"].as_str() == Some("image/webp")
                        && image["scale"].as_u64() == Some(2)
                })
                .and_then(|image| image["url"].as_str())
        })
        .map(str::to_owned);
    (badge.is_some() || paint.is_some()).then_some(Cosmetic {
        badge,
        paint,
        shadow,
    })
}

#[allow(clippy::future_not_send, reason = "compio tasks are !Send by design")]
async fn fetch(client: &crate::http::Client, users: &[u64]) -> Vec<(u64, Option<Cosmetic>)> {
    let mut query = "{ users {".to_owned();
    for user in users {
        let _ = write!(
            query,
            " u{user}: userByConnection(platform: TWITCH, platformId: \"{user}\") {{ {SELECTION} }}"
        );
    }
    query.push_str(" } }");
    let data = super::emote::fetch_seven_tv_gql(client, &query, sonic_rs::json!({})).await;
    users
        .iter()
        .map(|&user| {
            let cosmetic = data
                .as_ref()
                .and_then(|data| parse(&data["users"][format!("u{user}").as_str()]));
            (user, cosmetic)
        })
        .collect()
}

impl App {
    /// Notes a chatter to look up, unless already known.
    pub(super) fn want_cosmetic(&mut self, user: u64) {
        if user == 0
            || !self.config.chat_third_party_emotes
            || self.chat.cosmetics.known.contains_key(&user)
        {
            return;
        }
        self.chat.cosmetics.queue.insert(user);
        self.start_cosmetics();
    }

    /// One request at a time, so chatters arriving meanwhile share the next.
    fn start_cosmetics(&mut self) {
        let cosmetics = &mut self.chat.cosmetics;
        if cosmetics.in_flight || cosmetics.queue.is_empty() {
            return;
        }
        cosmetics.in_flight = true;
        let users: Vec<u64> = std::iter::from_fn(|| cosmetics.queue.pop_first())
            .take(BATCH)
            .collect();
        let client = Rc::clone(&self.client);
        self.spawn_job(async move { JobDone::ChatCosmetics(fetch(&client, &users).await) });
    }

    /// A batch landed: redraw what its chatters said.
    pub(crate) fn on_chat_cosmetics(&mut self, landed: Vec<(u64, Option<Cosmetic>)>) {
        let cosmetics = &mut self.chat.cosmetics;
        cosmetics.in_flight = false;
        if cosmetics.known.len() >= CAP {
            cosmetics.known.clear();
        }
        let dressed: Vec<u64> = landed
            .iter()
            .filter_map(|(user, cosmetic)| cosmetic.is_some().then_some(*user))
            .collect();
        cosmetics.known.extend(landed);
        let badges: Vec<String> = dressed
            .iter()
            .filter_map(|&user| self.chat.cosmetics.badge_url(user).map(str::to_owned))
            .collect();
        for url in badges {
            self.kick_emote_image(&url);
        }
        let mut redraw: Vec<(u64, String)> = Vec::new();
        for (&channel, room) in &self.chat.rooms {
            redraw.extend(
                room.ring
                    .iter()
                    .filter(|id| {
                        room.messages
                            .get(*id)
                            .is_some_and(|msg| dressed.contains(&msg.sender.id))
                    })
                    .map(|id| (channel, id.clone())),
            );
        }
        for (channel, id) in redraw {
            self.publish_chat_message(channel, &id);
        }
        self.start_cosmetics();
    }

    /// Puts the sender's paint and badge on an outgoing view.
    pub(super) fn dress(&self, view: &mut ChatMessageView) {
        let Some(cosmetic) = self.chat.cosmetics.get(view.sender.id) else {
            return;
        };
        view.sender.seven_tv = Some(Box::new(SevenTvStyle {
            badge: cosmetic
                .badge
                .as_ref()
                .and_then(|url| self.chat.images.get(url))
                .map(|image| image.id),
            paint: cosmetic.paint.clone(),
            shadow: cosmetic.shadow.clone(),
        }));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_paint_becomes_css() {
        let user: Value = sonic_rs::from_str(
            r##"{"style":{"activePaint":{"data":{"layers":[{"ty":{
                "__typename":"PaintLayerTypeLinearGradient","angle":90,"repeating":false,
                "stops":[{"at":0,"color":{"hex":"#ff0000"}},{"at":1,"color":{"hex":"#0000ff"}}]}}],
                "shadows":[{"color":{"hex":"#000000"},"offsetX":1,"offsetY":2,"blur":3}]}},
                "activeBadge":{"images":[{"url":"b","mime":"image/webp","scale":2}]}}}"##,
        )
        .expect("the fixture is JSON");
        assert_eq!(
            parse(&user),
            Some(Cosmetic {
                badge: Some("b".to_owned()),
                paint: Some("linear-gradient(90deg, #ff0000 0.00%, #0000ff 100.00%)".to_owned()),
                shadow: Some("1px 2px 3px #000000".to_owned()),
            })
        );
        assert_eq!(parse(&Value::default()), None);
    }
}
