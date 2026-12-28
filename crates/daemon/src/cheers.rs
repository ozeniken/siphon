//! Cheering: a channel's cheermotes, and spending Bits on a message with some.
//!
//! Every query and mutation is Twitch's own, named by its hash; see
//! `notes/points-and-drops.md`.

use std::collections::HashMap;
use std::collections::HashSet;
use std::rc::Rc;

use futures_util::future::try_join;
use siphon_shared::riffle::CheermoteView;
use siphon_shared::riffle::CheersView;
use siphon_shared::riffle::LogLevel;
use siphon_shared::riffle::LogSource;
use siphon_shared::riffle::Update;
use sonic_rs::JsonValueTrait as _;
use sonic_rs::Value;
use sonic_rs::json;

use crate::app::App;
use crate::app::JobDone;
use crate::chat::image::ImageKey;
use crate::constants::MAX_MESSAGE_CHARS;
use crate::http::Client;
use crate::http::Replay;
use crate::persisted::Auth;
use crate::persisted::Operation;
use crate::rewards::array;
use crate::utils::Generation;
use crate::watchpoints::answer_data;
use crate::watchpoints::as_u32;
use crate::watchpoints::num_field;
use crate::watchpoints::str_field;

const GLOBAL: Operation = Operation::new(
    "BitsConfigContext_Global",
    "6a265b86f3be1c8d11bdcf32c183e106028c6171e985cc2584d15f7840f5fee6",
);
const CHANNEL: Operation = Operation::new(
    "BitsConfigContext_Channel",
    "4e257d956a186f9b36f8d93258ca39ae6e1e1a59d8ec0995053123731aa5c2a3",
);
const SEND: Operation = Operation::new(
    "ChatInput_SendCheer",
    "57b0d6bd979e516ae3767f6586e7f23666d612d3a65af1d5436dba130c9426fd",
);

/// Pictures that land before a list is sent again, so that a hundred of them
/// don't send it a hundred times.
const PICTURES_PER_UPDATE: usize = 25;

#[derive(Default)]
pub struct Cheers {
    channels: HashMap<u64, CheerList>,
    sending: HashSet<u64>,
}

/// What one channel offers. The view's pictures stay empty here; they are
/// filled in as it is published.
#[derive(Debug, Default)]
pub struct CheerList {
    view: CheersView,
    /// The picture of each cheermote's tiers, in the view's order.
    pictures: Vec<Vec<ImageKey>>,
    /// Pictures that landed since the list was last sent.
    landed: usize,
}

impl CheerList {
    /// Adds the cheermotes a chatter can choose, but for those already there. Twitch's page leaves out
    /// those without a tier to show, which are old ones and other sites'.
    fn add(&mut self, groups: &Value) {
        for group in array(groups) {
            let Some(template) = str_field(group, &["templateURL"]) else {
                continue;
            };
            for node in array(&group["nodes"]) {
                let Some(prefix) = str_field(node, &["prefix"]) else {
                    continue;
                };
                let mut tiers: Vec<u32> = array(&node["tiers"])
                    .filter(|tier| tier["canShowInBitsCard"].as_bool() == Some(true))
                    .filter_map(|tier| num_field(tier, &["bits"]).map(as_u32))
                    .collect();
                let known = |listed: &CheermoteView| listed.prefix.eq_ignore_ascii_case(prefix);
                if tiers.is_empty()
                    || node["type"].as_str() == Some("DISPLAY_ONLY")
                    || self.view.cheermotes.iter().any(known)
                {
                    continue;
                }
                tiers.sort_unstable();
                tiers.dedup();
                self.pictures.push(
                    tiers
                        .iter()
                        .map(|&tier| crate::chat::twitch_art::cheer_picture(template, prefix, tier))
                        .collect(),
                );
                self.view.cheermotes.push(CheermoteView {
                    prefix: prefix.to_owned(),
                    tiers: tiers.into_iter().map(|tier| (tier, None)).collect(),
                });
            }
        }
    }
}

/// Reads the `data` of [`GLOBAL`] and [`CHANNEL`]. The channel's own
/// cheermotes come first, as on Twitch.
fn parse(global: &Value, channel: &Value) -> CheerList {
    let cheer = &channel["channel"]["cheer"];
    let minimum = |field: &str| num_field(&cheer["settings"], &[field]).map_or(1, as_u32);
    let mut list = CheerList {
        view: CheersView {
            enabled: cheer["isBitsEnabled"].as_bool() == Some(true),
            message_minimum: minimum("cheerMinimumBits"),
            cheermote_minimum: minimum("emoteMinimumBits"),
            cheermotes: Vec::new(),
        },
        ..CheerList::default()
    };
    list.add(&cheer["cheerGroups"]);
    list.add(&global["cheerConfig"]["groups"]);
    list
}

async fn read(client: &Client, auth: &Auth, login: &str) -> Result<CheerList, String> {
    let everywhere = json!({});
    let here = json!({ "login": login });
    let (global, channel) = Box::pin(try_join(
        auth.read(client, "the cheermotes", &GLOBAL, &everywhere),
        auth.read(client, "the channel's cheermotes", &CHANNEL, &here),
    ))
    .await?;
    Ok(parse(&global, &channel))
}

/// The mutation that sends a cheer.
fn mutation(channel: u64, text: &str, bits: u32, transaction: u128) -> Value {
    SEND.body(&json!({ "input": {
        "id": format!("{transaction:032x}"),
        "targetID": channel.to_string(),
        "bits": bits,
        "content": text,
        "isAutoModEnabled": true,
        "shouldCheerAnyway": false,
        "imageID": null,
    } }))
}

async fn send(client: &Client, auth: &Auth, body: &Value) -> Result<Option<u64>, String> {
    // Never sent twice, and an answer that is lost may still have cost Bits.
    let (status, value) = auth
        .post(client, body, Replay::Never)
        .await
        .map_err(|error| {
            tracing::info!(target: "cheers", "no answer to a cheer: {error}");
            "Twitch did not answer, so the Bits may be spent. Check your Bits before you try \
             again."
                .to_owned()
        })?;
    parse_sent(answer_data("The cheer", status, &value)?)
}

fn parse_sent(data: &Value) -> Result<Option<u64>, String> {
    let answer = &data["sendCheer"];
    if !answer.is_object() {
        return Err("Twitch refused this cheer.".to_owned());
    }
    let error = &answer["validationError"];
    if !error.is_null() {
        let code = str_field(error, &["code"]).unwrap_or("UNKNOWN");
        tracing::info!(target: "cheers", "a cheer was refused: {code}");
        return Err(refusal(code).to_owned());
    }
    Ok(num_field(&answer["currentUser"], &["bitsBalance"]))
}

fn refusal(code: &str) -> &'static str {
    match code {
        "INSUFFICIENT_BALANCE" => "You don't have enough Bits.",
        "AMOUNT_BELOW_MIN_BITS" | "EMOTE_AMOUNT_BELOW_MIN_BITS" => {
            "This channel takes only bigger cheers."
        }
        "TOO_LARGE_CHEER" | "TOO_LARGE_BITS_EMOTE" => "That is more Bits than one cheer can have.",
        "AUTO_MOD_MESSAGE" | "CHANNEL_BLOCKED_TERMS" => {
            "The channel's moderation settings don't allow this message."
        }
        "AUTO_MOD_PENDING" => "A moderator has to approve this message first.",
        "CHANNEL_INELIGIBLE" => "This channel can't take Bits.",
        "MESSAGE_LENGTH_EXCEEDED" => "The message is too long.",
        "REQUEST_THROTTLED" => "Too many cheers at once. Wait a moment.",
        "USER_BANNED" => "You are banned from this channel.",
        "USER_INELIGIBLE" | "USER_SUSPENDED" => "Your account can't cheer here.",
        _ => "Twitch refused this cheer.",
    }
}

impl App {
    /// The account is another one, or none.
    pub(crate) fn reset_cheers(&mut self) {
        for channel in std::mem::take(&mut self.cheers).sending {
            self.bus.publish(Update::CheerSent {
                channel,
                result: Err("You signed out before Twitch answered.".to_owned()),
            });
        }
    }

    pub(crate) fn read_cheers(&mut self, channel: u64) {
        let Some((login, auth)) = self.channel_auth(channel) else {
            self.bus.publish(Update::Cheers {
                channel,
                cheers: Err("Sign in to Twitch to cheer.".to_owned()),
            });
            return;
        };
        let client = Rc::clone(&self.client);
        let epoch = self.watchpoints.epoch();
        self.spawn_job(async move {
            JobDone::CheersRead(epoch, channel, read(&client, &auth, &login).await)
        });
    }

    pub(crate) fn on_cheers_read(
        &mut self,
        epoch: Generation,
        channel: u64,
        result: Result<CheerList, String>,
    ) {
        if epoch != self.watchpoints.epoch() {
            return;
        }
        match result {
            Ok(list) => {
                for picture in list.pictures.iter().flatten() {
                    self.kick_emote_image(picture);
                }
                self.cheers.channels.insert(channel, list);
                self.publish_cheers(channel);
            }
            Err(error) => {
                tracing::info!(target: "cheers", "no cheermotes for {channel}: {error}");
                self.bus.publish(Update::Cheers {
                    channel,
                    cheers: Err("The cheermotes could not be loaded.".to_owned()),
                });
            }
        }
    }

    fn publish_cheers(&mut self, channel: u64) {
        let Some(list) = self.cheers.channels.get_mut(&channel) else {
            return;
        };
        list.landed = 0;
        let mut view = list.view.clone();
        for (cheermote, pictures) in view.cheermotes.iter_mut().zip(&list.pictures) {
            for ((_, image), key) in cheermote.tiers.iter_mut().zip(pictures) {
                *image = self.chat.images.get(key).map(|image| image.id);
            }
        }
        self.bus.publish(Update::Cheers {
            channel,
            cheers: Ok(view),
        });
    }

    /// A picture landed, or will not.
    pub(crate) fn on_cheer_picture(&mut self, key: &ImageKey) {
        let mut due = Vec::new();
        for (&channel, list) in &mut self.cheers.channels {
            if !list.pictures.iter().flatten().any(|picture| picture == key) {
                continue;
            }
            list.landed += 1;
            let waiting = list
                .pictures
                .iter()
                .flatten()
                .any(|picture| self.chat.images_pending.contains_key(picture));
            if !waiting || list.landed >= PICTURES_PER_UPDATE {
                due.push(channel);
            }
        }
        for channel in due {
            self.publish_cheers(channel);
        }
    }

    /// Spends Bits. Whatever comes of it is one [`Update::CheerSent`].
    pub(crate) fn send_cheer(&mut self, channel: u64, text: &str, bits: u32) {
        if self.cheers.sending.contains(&channel) {
            // The one under way answers for both.
            return;
        }
        match self.start_cheer(channel, text.trim(), bits) {
            Ok(()) => {
                self.cheers.sending.insert(channel);
            }
            Err(error) => self.bus.publish(Update::CheerSent {
                channel,
                result: Err(error),
            }),
        }
    }

    fn start_cheer(&mut self, channel: u64, text: &str, bits: u32) -> Result<(), String> {
        let auth = self.auth().ok_or("Sign in to Twitch to cheer.")?;
        let list = self.cheers.channels.get(&channel);
        let list = list.ok_or("Open the cheer menu again first.")?;
        if list.view.price(text)? != bits {
            return Err("The cheer changed. Look at its Bits again first.".to_owned());
        }
        if text.chars().count() > MAX_MESSAGE_CHARS {
            return Err(refusal("MESSAGE_LENGTH_EXCEEDED").to_owned());
        }
        let body = mutation(channel, text, bits, rand::random());
        let client = Rc::clone(&self.client);
        let epoch = self.watchpoints.epoch();
        self.spawn_job(async move {
            JobDone::CheerSent(epoch, channel, send(&client, &auth, &body).await)
        });
        Ok(())
    }

    pub(crate) fn on_cheer_sent(
        &mut self,
        epoch: Generation,
        channel: u64,
        result: Result<Option<u64>, String>,
    ) {
        if epoch != self.watchpoints.epoch() {
            return;
        }
        self.cheers.sending.remove(&channel);
        if let Ok(left) = result {
            self.set_bits(left);
            let name = self.channel_name(channel);
            self.bus.log(
                LogLevel::Info,
                LogSource::Cheers,
                format!("cheered on {name}"),
            );
        }
        self.bus.publish(Update::CheerSent {
            channel,
            result: result.map(drop),
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn value(text: &str) -> Value {
        sonic_rs::from_str(text).unwrap()
    }

    fn list() -> CheerList {
        let global = value(
            r#"{"cheerConfig": {"groups": [{"templateURL": "c/PREFIX/TIER.EXTENSION", "nodes": [
                {"prefix": "Cheer", "type": "DEFAULT", "tiers": [
                    {"bits": 100, "canShowInBitsCard": true},
                    {"bits": 1, "canShowInBitsCard": true},
                    {"bits": 100000, "canShowInBitsCard": false}]},
                {"prefix": "Anon", "type": "DISPLAY_ONLY", "tiers": [
                    {"bits": 1, "canShowInBitsCard": false}]}]}]}}"#,
        );
        let channel = value(
            r#"{"channel": {"cheer": {"isBitsEnabled": true,
                "settings": {"cheerMinimumBits": 200, "emoteMinimumBits": 5},
                "cheerGroups": [{"templateURL": "o/PREFIX/TIER.EXTENSION", "nodes": [
                    {"prefix": "Own", "type": "CUSTOM", "tiers": [
                        {"bits": 1, "canShowInBitsCard": true}]}]}]}}}"#,
        );
        parse(&global, &channel)
    }

    #[test]
    fn the_channels_own_cheermotes_come_first() {
        let list = list();
        let prefixes: Vec<_> = list
            .view
            .cheermotes
            .iter()
            .map(|cheermote| cheermote.prefix.as_str())
            .collect();
        assert_eq!(prefixes, ["Own", "Cheer"]);
        assert_eq!(list.view.cheermotes[1].tiers, [(1, None), (100, None)]);
        assert_eq!(list.pictures[1][1], "c/cheer/100.gif".into());
    }

    #[test]
    fn a_cheer_costs_what_its_cheermotes_add_up_to() {
        let view = list().view;
        assert_eq!(view.price("gg cheer100 own150 !"), Ok(250));
        assert_eq!(
            view.price("Cheer100"),
            Err("This channel takes cheers from 200 Bits".to_owned())
        );
        assert!(view.price("cheer300 cheer4").is_err());
        assert!(view.price("cheer100001").is_err());
        for nothing in ["hello", "anon500", "cheer", "500", "cheer100x"] {
            assert_eq!(view.price(nothing), Err("Choose an amount".to_owned()));
        }
    }

    #[test]
    fn only_an_answer_without_an_error_counts_as_sent() {
        assert_eq!(
            parse_sent(&value(
                r#"{"sendCheer": {"currentUser": {"bitsBalance": 12}, "validationError": null}}"#
            )),
            Ok(Some(12))
        );
        assert_eq!(
            parse_sent(&value(
                r#"{"sendCheer": {"validationError": {"code": "INSUFFICIENT_BALANCE"}}}"#
            )),
            Err("You don't have enough Bits.".to_owned())
        );
        assert!(parse_sent(&value(r#"{"sendCheer": null}"#)).is_err());
    }

    #[cfg(not(miri))]
    #[test]
    fn a_cheer_that_cannot_start_is_answered() {
        let mut app = crate::app::tests::app();
        app.send_cheer(7, "cheer100", 100);
        let answered = app.bus.take_pending().into_iter().any(|broadcast| {
            matches!(
                broadcast.update,
                Update::CheerSent {
                    channel: 7,
                    result: Err(_)
                }
            )
        });
        assert!(answered);
        assert!(app.cheers.sending.is_empty());
    }
}
