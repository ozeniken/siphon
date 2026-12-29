//! 7TV name paints and badges, looked up per chatter from the v4 GQL.

use std::collections::BTreeSet;
use std::collections::HashMap;
use std::fmt::Write as _;
use std::num::NonZeroU64;
use std::rc::Rc;
use std::time::Duration;
use std::time::Instant;

use siphon_shared::riffle::ChatUserView;
use siphon_shared::riffle::MessageId;
use siphon_shared::riffle::SevenTvStyle;
use sonic_rs::JsonContainerTrait as _;
use sonic_rs::JsonValueTrait as _;
use sonic_rs::Value;

use crate::app::App;
use crate::app::JobDone;
use crate::chat::image::ImageKey;

/// Chatters asked about in one request.
const BATCH: usize = 25;
/// Chatters remembered before the cache starts over.
const CAP: usize = 4096;
/// The pause after a request failed.
const COOLDOWN: Duration = Duration::from_secs(60);
const SELECTION: &str = "style { activePaint { data { layers { ty { __typename ... on PaintLayerTypeLinearGradient { angle repeating stops { at color { hex } } } ... on PaintLayerTypeRadialGradient { repeating shape stops { at color { hex } } } ... on PaintLayerTypeImage { images { url mime scale frameCount } } } } shadows { color { hex } offsetX offsetY blur } } } activeBadge { name description images { url mime scale } } }";

/// What one chatter wears.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Cosmetic {
    badge: Option<ImageKey>,
    badge_title: Option<String>,
    /// A gradient name paint, as CSS.
    paint: Option<String>,
    /// An image name paint's picture, animated where the paint is.
    picture: Option<ImageKey>,
    /// The paint's drop shadows as a CSS `text-shadow`.
    shadow: Option<String>,
}

impl Cosmetic {
    fn pictures(&self) -> impl Iterator<Item = &ImageKey> {
        self.badge.iter().chain(&self.picture)
    }
}

#[derive(Debug, Default)]
pub struct Cosmetics {
    /// `None` for a chatter who wears nothing.
    known: HashMap<u64, Option<Cosmetic>>,
    queue: BTreeSet<u64>,
    in_flight: bool,
    /// No request goes out before this, after one failed.
    resume_at: Option<Instant>,
}

impl Cosmetics {
    fn get(&self, user: u64) -> Option<&Cosmetic> {
        self.known.get(&user)?.as_ref()
    }

    /// Whether a chatter's badge or paint is `image`.
    pub fn wears(&self, user: u64, image: &ImageKey) -> bool {
        self.get(user)
            .is_some_and(|cosmetic| cosmetic.pictures().any(|own| own == image))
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
        "PaintLayerTypeRadialGradient" => css.push_str(match ty["shape"].as_str() {
            Some("ELLIPSE") => "radial-gradient(ellipse",
            _ => "radial-gradient(circle",
        }),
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

/// An image layer's smallest `WebP`, which already stands taller than a line of
/// chat: the one with the most frames, since stills are listed beside it.
fn picture(layer: &Value) -> Option<ImageKey> {
    layer["ty"]["images"]
        .as_array()?
        .iter()
        .filter(|image| {
            image["mime"].as_str() == Some("image/webp") && image["scale"].as_u64() == Some(1)
        })
        .max_by_key(|image| image["frameCount"].as_u64())
        .and_then(|image| image["url"].as_str())
        .map(ImageKey::from)
}

/// Reads one `userByConnection` answer.
fn parse(user: &Value) -> Option<Cosmetic> {
    let style = &user["style"];
    let data = &style["activePaint"]["data"];
    // Every paint 7TV lists has one layer.
    let layer = data["layers"].as_array().and_then(|layers| layers.first());
    let paint = layer.and_then(gradient);
    let picture = layer.and_then(picture);
    let shadow = (paint.is_some() || picture.is_some()).then(|| {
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
    let shadow = shadow.flatten();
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
        .map(ImageKey::from);
    let badge_title = ["description", "name"]
        .into_iter()
        .find_map(|key| {
            style["activeBadge"][key]
                .as_str()
                .filter(|title| !title.is_empty())
        })
        .map(str::to_owned);
    (badge.is_some() || paint.is_some() || picture.is_some()).then_some(Cosmetic {
        badge,
        badge_title,
        paint,
        picture,
        shadow,
    })
}

/// `None` when the request failed.
async fn fetch(
    client: &crate::http::Client,
    users: &[u64],
) -> Option<Vec<(u64, Option<Cosmetic>)>> {
    let mut query = "{ users {".to_owned();
    for user in users {
        let _ = write!(
            query,
            " u{user}: userByConnection(platform: TWITCH, platformId: \"{user}\") {{ {SELECTION} }}"
        );
    }
    query.push_str(" } }");
    let data = super::emote::fetch_seven_tv_gql(client, &query, sonic_rs::json!({})).await?;
    Some(
        users
            .iter()
            .map(|&user| (user, parse(&data["users"][format!("u{user}").as_str()])))
            .collect(),
    )
}

impl App {
    /// Notes a chatter to look up, unless already known.
    pub(super) fn want_cosmetic(&mut self, user: NonZeroU64) {
        let user = user.get();
        if !self.config.chat_third_party_emotes || self.chat.cosmetics.known.contains_key(&user) {
            return;
        }
        self.chat.cosmetics.queue.insert(user);
        self.start_cosmetics();
    }

    /// One request at a time, so chatters arriving meanwhile share the next.
    fn start_cosmetics(&mut self) {
        let cosmetics = &mut self.chat.cosmetics;
        if cosmetics.in_flight
            || cosmetics.queue.is_empty()
            || cosmetics.resume_at.is_some_and(|at| Instant::now() < at)
        {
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
    pub(crate) fn on_chat_cosmetics(&mut self, landed: Option<Vec<(u64, Option<Cosmetic>)>>) {
        let cosmetics = &mut self.chat.cosmetics;
        cosmetics.in_flight = false;
        let Some(landed) = landed else {
            // Each chatter is asked about again when they next speak.
            cosmetics.queue.clear();
            cosmetics.resume_at = Some(Instant::now() + COOLDOWN);
            return;
        };
        if cosmetics.known.len() >= CAP {
            cosmetics.known.clear();
        }
        let dressed: Vec<u64> = landed
            .iter()
            .filter_map(|(user, cosmetic)| cosmetic.is_some().then_some(*user))
            .collect();
        cosmetics.known.extend(landed);
        let pictures: Vec<ImageKey> = dressed
            .iter()
            .filter_map(|&user| self.chat.cosmetics.get(user))
            .flat_map(Cosmetic::pictures)
            .cloned()
            .collect();
        for picture in &pictures {
            self.kick_emote_image(picture);
        }
        let of = |user: NonZeroU64| dressed.contains(&user.get());
        self.republish_redemptions(of);
        let mut redraw: Vec<(u64, MessageId)> = Vec::new();
        for (&channel, room) in &self.chat.rooms {
            redraw.extend(
                room.ring_messages()
                    .filter(|msg| msg.sender.id.is_some_and(of))
                    .map(|msg| (channel, msg.id.clone())),
            );
        }
        for (channel, id) in redraw {
            self.publish_chat_message(channel, &id);
        }
        self.start_cosmetics();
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
                "activeBadge":{"name":"Sub","description":"7TV Subscriber","images":[{"url":"b","mime":"image/webp","scale":2}]}}}"##,
        )
        .expect("the fixture is JSON");
        assert_eq!(
            parse(&user),
            Some(Cosmetic {
                badge: Some("b".into()),
                badge_title: Some("7TV Subscriber".to_owned()),
                picture: None,
                paint: Some("linear-gradient(90deg, #ff0000 0.00%, #0000ff 100.00%)".to_owned()),
                shadow: Some("1px 2px 3px #000000".to_owned()),
            })
        );
        assert_eq!(parse(&Value::default()), None);
        let animated: Value = sonic_rs::from_str(
            r#"{"style":{"activePaint":{"data":{"layers":[{"ty":{
                "__typename":"PaintLayerTypeImage","images":[
                {"url":"still","mime":"image/webp","scale":1,"frameCount":1},
                {"url":"moving","mime":"image/webp","scale":1,"frameCount":24},
                {"url":"big","mime":"image/webp","scale":4,"frameCount":24}]}}],"shadows":[]}}}}"#,
        )
        .expect("the fixture is JSON");
        assert_eq!(
            parse(&animated).and_then(|cosmetic| cosmetic.picture),
            Some("moving".into())
        );
    }
}
