//! Redeeming rewards for channel points or Bits, and the account's Bits.
//!
//! Every query and mutation is Twitch's own, named by its hash; see
//! `notes/points-and-drops.md`. Rewards are read when a window asks for them,
//! then again whenever Twitch says the streamer changed one.

use std::collections::HashMap;
use std::collections::HashSet;
use std::rc::Rc;

use futures_util::future::try_join;
use siphon_shared::riffle::AutomaticReward;
use siphon_shared::riffle::Currency;
use siphon_shared::riffle::EmoteModifier;
use siphon_shared::riffle::LogLevel;
use siphon_shared::riffle::LogSource;
use siphon_shared::riffle::MessageEffect;
use siphon_shared::riffle::RewardEmoteView;
use siphon_shared::riffle::RewardId;
use siphon_shared::riffle::RewardState;
use siphon_shared::riffle::RewardView;
use siphon_shared::riffle::RewardsView;
use siphon_shared::riffle::SendAs;
use siphon_shared::riffle::Update;
use siphon_shared::riffle::Uuid;
use siphon_shared::riffle::parse_uuid;
use sonic_rs::JsonContainerTrait as _;
use sonic_rs::JsonValueTrait as _;
use sonic_rs::Value;
use sonic_rs::json;

use crate::app::App;
use crate::app::JobDone;
use crate::chat::image::ImageKey;
use crate::chat::image::TwitchEmoteId;
use crate::chat::outbox::Paid;
use crate::chat::outbox::Unsent;
use crate::http::Client;
use crate::http::Replay;
use crate::persisted::Auth;
use crate::persisted::Operation;
use crate::utils::Generation;
use crate::watchpoints::answer_data;
use crate::watchpoints::num_field;
use crate::watchpoints::points_context_query;
use crate::watchpoints::str_field;

const BITS_BALANCE: Operation = Operation::new(
    "RewardCenter_BitsBalance",
    "7fdcc9a5931b57016fcf5a70a9d8341b0946f02441c8f96c33c1ecd43af0098a",
);
/// Whether the account is subscribed, which the rewards themselves leave out.
const VIEWER: Operation = Operation::new(
    "CommunityPointsRewardRedemptionContext",
    "8ecb83029a1353ef763d232bd24d88bbec23bcacfdae409e2e2c3298fe8617cc",
);
const REDEEM_CUSTOM: Operation = Operation::new(
    "RedeemCustomReward",
    "d56249a7adb4978898ea3412e196688d4ac3cea1c0c2dfd65561d229ea5dcc42",
);
const SEND_HIGHLIGHTED: Operation = Operation::new(
    "SendHighlightedChatMessage",
    "bb187d763156dc5c25c6457e1b32da6c5033cb7504854e6d33a8b876d10444b6",
);
const SEND_IN_SUB_MODE: Operation = Operation::new(
    "SendSubsOnlyMessage",
    "08e752771e552c90915d2cafcdf3d7454ddb7936bac479c8df1e15f9434ca33a",
);
const UNLOCK_RANDOM: Operation = Operation::new(
    "UnlockRandomSubscriberEmote",
    "f548e89966b21d0094f3dc35233232eb6ec76d63e02594c8a494407712a85350",
);
const UNLOCK_CHOSEN: Operation = Operation::new(
    "UnlockChosenSubscriberEmote",
    "1106d2d730a63370bb95f2b27ab098d64efb4482cc2e1551210fc0fce09c3062",
);
const UNLOCK_MODIFIED: Operation = Operation::new(
    "UnlockModifiedEmote",
    "30e8cc29b1d6d96809f5e35f5e7a550ae8bf5d26966a9637d919477ffd0bfc52",
);
const SEND_GIANT_EMOTE: Operation = Operation::new(
    "SendGigantifiedChatEmote",
    "d2ded7f1509a13ba0ae84b6e5be694a0ebe9fe8011d606afd1417a4cc0752458",
);
const SEND_EFFECT: Operation = Operation::new(
    "SendAnimatedChatMessage",
    "8d3f422b38452c2d1c2c51700c042ab9c69abf49ffa633d0afab264f2f08fea2",
);

/// Twitch's purple, for a reward without a color of its own.
const DEFAULT_COLOR: u32 = 0x0091_46ff;

#[derive(Default)]
pub struct Rewards {
    channels: HashMap<u64, Channel>,
    redeeming: HashSet<(u64, RewardId)>,
    pub bits: Option<u64>,
}

/// One channel somebody asked about.
#[derive(Default)]
struct Channel {
    reading: bool,
    /// Something changed while the list was being read.
    stale: bool,
    list: RewardList,
}

/// What a channel offers. The views' pictures stay empty here; they are filled
/// in as the list is published.
#[derive(Debug, Default)]
pub struct RewardList {
    rewards: Vec<Reward>,
    emotes: Vec<RewardEmoteView>,
}

#[derive(Debug)]
struct Reward {
    view: RewardView,
    /// The price in points Twitch lists, also for one paid with Bits.
    points: Option<u64>,
    picture: Option<String>,
}

/// One read of a channel's rewards.
#[derive(Debug)]
pub struct RewardsRead {
    list: RewardList,
    balance: Option<u64>,
    bits: Option<u64>,
}

/// What a reward needs from the person who redeems it.
#[derive(Debug, Clone, PartialEq, Eq)]
enum RewardInput {
    Text(String),
    /// The id of the emote to unlock.
    Emote(String),
    GiantEmote {
        /// The emote's id.
        emote: String,
        /// Can be empty.
        text: String,
    },
    Effect {
        effect: MessageEffect,
        text: String,
    },
}

/// What Twitch answered to a redemption.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Redeemed {
    balance: Option<u64>,
    /// The emote Twitch picked.
    emote: Option<String>,
}

/// What names an emote's picture, the same as in a chat message.
fn emote_picture(emote: &RewardEmoteView) -> ImageKey {
    ImageKey::TwitchEmote(TwitchEmoteId::from(emote.id.as_str()))
}

async fn read_bits(client: &Client, auth: &Auth) -> Result<Option<u64>, String> {
    let (status, value) = auth
        .post(client, &BITS_BALANCE.body(&json!({})), Replay::Safe)
        .await?;
    let data = answer_data("the Bits balance", status, &value)?;
    Ok(num_field(&data["currentUser"], &["bitsBalance"]))
}

async fn read_rewards(
    client: &Client,
    auth: &Auth,
    channel: u64,
    login: &str,
) -> Result<RewardsRead, String> {
    let context_query = points_context_query(login);
    let viewer_query = VIEWER.body(&json!({ "channelLogin": login }));
    let (context, viewer) = Box::pin(try_join(
        auth.post(client, &context_query, Replay::Safe),
        auth.post(client, &viewer_query, Replay::Safe),
    ))
    .await?;
    let context = answer_data("the rewards", context.0, &context.1)?;
    let viewer = answer_data("the subscription", viewer.0, &viewer.1)?;
    let community = &context["community"];
    if num_field(community, &["id"]) != Some(channel) {
        return Err(format!("Twitch does not know {login} as this channel"));
    }
    let subscribed = !viewer["community"]["self"]["subscriptionBenefit"].is_null();
    Ok(RewardsRead {
        list: parse_rewards(&community["channel"], subscribed, crate::time::now_ms()),
        balance: num_field(
            &community["channel"]["self"]["communityPoints"],
            &["balance"],
        ),
        bits: num_field(&viewer["currentUser"], &["bitsBalance"]),
    })
}

/// The rewards of a `ChannelPointsContext` answer's channel: the ones for
/// points, cheapest first, then the ones for Bits.
fn parse_rewards(channel: &Value, subscribed: bool, now_ms: i64) -> RewardList {
    let settings = &channel["communityPointsSettings"];
    if settings["isEnabled"].as_bool() == Some(false) {
        return RewardList::default();
    }
    let redeemed = &channel["self"]["communityPoints"]["userRedemptions"];
    let times_redeemed = |id: Option<&str>| {
        array(redeemed)
            .find(|entry| id.is_some() && entry["reward"]["id"].as_str() == id)
            .and_then(|entry| num_field(entry, &["userRedemptionsCurrentStream"]))
            .unwrap_or_default()
    };

    let mut rewards = Vec::new();
    for (automatic, raw) in array(&settings["automaticRewards"])
        .map(|raw| (true, raw))
        .chain(array(&settings["customRewards"]).map(|raw| (false, raw)))
    {
        if raw["isEnabled"].as_bool() == Some(false) {
            continue;
        }
        let currency = if raw["pricingType"].as_str() == Some("BITS") {
            Currency::Bits
        } else {
            Currency::Points
        };
        let raw_id = str_field(raw, &["id"]);
        let (id, title) = if automatic {
            if subscribed && raw["isHiddenForSubs"].as_bool() == Some(true) {
                continue;
            }
            let Some((id, title)) = raw["type"].as_str().and_then(automatic_reward) else {
                continue;
            };
            (RewardId::Automatic(id), title)
        } else {
            let (Some(id), Some(title)) = (raw_id.and_then(parse_uuid), str_field(raw, &["title"]))
            else {
                continue;
            };
            (RewardId::Custom(id), title)
        };
        let prices: &[&str] = match currency {
            Currency::Points => &["cost", "defaultCost"],
            Currency::Bits => &["bitsCost", "defaultBitsCost"],
        };
        let price = |field: &&str| num_field(raw, &[field]).filter(|cost| *cost > 0);
        let Some(cost) = prices.iter().find_map(price) else {
            continue;
        };
        rewards.push(Reward {
            view: RewardView {
                id,
                title: title.to_owned(),
                prompt: str_field(raw, &["prompt"]).map(str::to_owned),
                cost,
                currency,
                color: str_field(raw, &["backgroundColor"])
                    .or_else(|| str_field(raw, &["defaultBackgroundColor"]))
                    .and_then(|color| u32::from_str_radix(color.strip_prefix('#')?, 16).ok())
                    .unwrap_or(DEFAULT_COLOR),
                image: None,
                needs_text: match id {
                    RewardId::Custom(_) => raw["isUserInputRequired"].as_bool() == Some(true),
                    RewardId::Automatic(kind) => matches!(
                        kind,
                        AutomaticReward::HighlightMessage | AutomaticReward::SubModeMessage
                    ),
                },
                state: reward_state(raw, subscribed, times_redeemed(raw_id), now_ms),
            },
            points: num_field(raw, &["cost"]),
            picture: str_field(&raw["image"], &["url2x", "url"])
                .or_else(|| str_field(&raw["defaultImage"], &["url2x", "url"]))
                .map(str::to_owned),
        });
    }
    rewards.sort_by_key(|reward| (reward.view.currency == Currency::Bits, reward.view.cost));

    let offers_emotes = rewards.iter().any(|reward| {
        matches!(
            reward.view.id,
            RewardId::Automatic(AutomaticReward::ChooseEmote | AutomaticReward::ModifyEmote)
        )
    });
    let emotes = if offers_emotes {
        array(&settings["emoteVariants"])
            .filter_map(parse_emote)
            .collect()
    } else {
        Vec::new()
    };
    RewardList { rewards, emotes }
}

pub fn array(value: &Value) -> impl Iterator<Item = &Value> {
    value.as_array().into_iter().flatten()
}

const HIGHLIGHT: &str = "Highlight My Message";
const PAST_SUB_MODE: &str = "Send a Message in Sub-Only Mode";

fn automatic_reward(kind: &str) -> Option<(AutomaticReward, &'static str)> {
    Some(match kind {
        "SEND_HIGHLIGHTED_MESSAGE" => (AutomaticReward::HighlightMessage, HIGHLIGHT),
        "SINGLE_MESSAGE_BYPASS_SUB_MODE" => (AutomaticReward::SubModeMessage, PAST_SUB_MODE),
        "RANDOM_SUB_EMOTE_UNLOCK" => (AutomaticReward::RandomEmote, "Unlock a Random Sub Emote"),
        "CHOSEN_SUB_EMOTE_UNLOCK" => (AutomaticReward::ChooseEmote, "Choose an Emote to Unlock"),
        "CHOSEN_MODIFIED_SUB_EMOTE_UNLOCK" => {
            (AutomaticReward::ModifyEmote, "Modify a Single Emote")
        }
        "SEND_GIGANTIFIED_EMOTE" => (AutomaticReward::GiantEmote, "Gigantify an Emote"),
        "SEND_ANIMATED_MESSAGE" => (AutomaticReward::MessageEffect, "Message Effects"),
        _ => return None,
    })
}

/// What Twitch calls a message effect.
const EFFECTS: [(&str, MessageEffect); 3] = [
    ("simmer", MessageEffect::EmoteParty),
    ("rainbow-eclipse", MessageEffect::RainbowEclipse),
    ("cosmic-abyss", MessageEffect::CosmicAbyss),
];

/// The effect that a chat message's `animation-id` names.
pub fn message_effect(id: &str) -> Option<MessageEffect> {
    let (_, effect) = EFFECTS.iter().find(|(name, _)| *name == id)?;
    Some(*effect)
}

fn reward_state(raw: &Value, subscribed: bool, redeemed: u64, now_ms: i64) -> RewardState {
    let enabled = |setting: &str| raw[setting]["isEnabled"].as_bool() == Some(true);
    let limit = |setting: &str, field: &str| {
        enabled(setting)
            .then(|| num_field(&raw[setting], &[field]))
            .flatten()
    };
    let sold = num_field(raw, &["redemptionsRedeemedCurrentStream"]).unwrap_or_default();
    // Twitch's page ignores the time while the cooldown setting is off.
    let cooldown = str_field(raw, &["cooldownExpiresAt"])
        .and_then(crate::time::parse_iso_ms)
        .filter(|until_ms| enabled("globalCooldownSetting") && *until_ms > now_ms);
    if raw["isSubOnly"].as_bool() == Some(true) && !subscribed {
        RewardState::SubscribersOnly
    } else if raw["isPaused"].as_bool() == Some(true) {
        RewardState::Paused
    } else if limit("maxPerUserPerStreamSetting", "maxPerUserPerStream")
        .is_some_and(|limit| redeemed >= limit)
    {
        RewardState::LimitReached
    } else if limit("maxPerStreamSetting", "maxPerStream").is_some_and(|limit| sold >= limit) {
        RewardState::SoldOut
    } else if let Some(until_ms) = cooldown {
        RewardState::Cooldown { until_ms }
    } else if raw["isInStock"].as_bool() == Some(false) {
        RewardState::SoldOut
    } else {
        RewardState::Available
    }
}

fn parse_emote(raw: &Value) -> Option<RewardEmoteView> {
    let modified = array(&raw["modifications"])
        .filter_map(|change| {
            let modifier = match change["modifier"]["id"].as_str()? {
                "MOD_BW" => EmoteModifier::Greyscale,
                "MOD_HF" => EmoteModifier::Flipped,
                "MOD_SG" => EmoteModifier::Sunglasses,
                "MOD_SQ" => EmoteModifier::Squished,
                "MOD_TK" => EmoteModifier::Thinking,
                _ => return None,
            };
            Some((modifier, str_field(change, &["id"])?.to_owned()))
        })
        .collect();
    Some(RewardEmoteView {
        id: str_field(raw, &["id"])?.to_owned(),
        name: str_field(&raw["emote"], &["token"])?.to_owned(),
        image: None,
        unlockable: raw["isUnlockable"].as_bool() == Some(true),
        modified,
    })
}

/// The mutation that redeems a reward: its body, and the field that answers.
/// `Err` says what is missing.
fn redemption(
    channel: u64,
    reward: &Reward,
    input: Option<&RewardInput>,
    transaction: u128,
) -> Result<(Value, &'static str), &'static str> {
    let Reward {
        view: reward,
        points,
        ..
    } = reward;
    let (operation, field) = mutation(reward.id);
    let mut fields = json!({
        "channelID": channel.to_string(),
        "transactionID": format!("{transaction:032x}"),
    });
    let price = match reward.currency {
        Currency::Points => "cost",
        Currency::Bits => "bitsCost",
    };
    fields[price] = json!(reward.cost);
    match (reward.id, input) {
        (RewardId::Custom(id), input) => {
            // Twitch compares the title, prompt and price with its own, and
            // refuses the redemption when the streamer has changed them.
            fields["pricingType"] = json!(match reward.currency {
                Currency::Points => "POINTS",
                Currency::Bits => "BITS",
            });
            fields["cost"] = json!(points);
            fields["prompt"] = json!(reward.prompt);
            fields["rewardID"] = json!(Uuid(id).to_string());
            fields["title"] = json!(reward.title);
            if reward.needs_text {
                let Some(RewardInput::Text(text)) = input else {
                    return Err(NO_MESSAGE);
                };
                fields["textInput"] = json!(message(text)?);
            }
        }
        (
            RewardId::Automatic(
                AutomaticReward::HighlightMessage | AutomaticReward::SubModeMessage,
            ),
            input,
        ) => {
            let Some(RewardInput::Text(text)) = input else {
                return Err(NO_MESSAGE);
            };
            fields["message"] = json!(message(text)?);
        }
        (RewardId::Automatic(AutomaticReward::RandomEmote), _) => {}
        (
            RewardId::Automatic(AutomaticReward::ChooseEmote | AutomaticReward::ModifyEmote),
            input,
        ) => {
            let Some(RewardInput::Emote(emote)) = input else {
                return Err(NO_EMOTE);
            };
            fields["emoteID"] = json!(emote);
        }
        (RewardId::Automatic(AutomaticReward::GiantEmote), input) => {
            let Some(RewardInput::GiantEmote { emote, text }) = input else {
                return Err(NO_EMOTE);
            };
            fields["emoteID"] = json!(emote);
            fields["message"] = json!(text.trim());
        }
        (RewardId::Automatic(AutomaticReward::MessageEffect), input) => {
            let Some(RewardInput::Effect { effect, text }) = input else {
                return Err("Choose an effect first.");
            };
            let (id, _) = EFFECTS
                .iter()
                .find(|(_, known)| known == effect)
                .ok_or("Choose an effect first.")?;
            fields["animationID"] = json!(id);
            fields["message"] = json!(message(text)?);
        }
    }
    Ok((operation.body(&json!({ "input": fields })), field))
}

const NO_MESSAGE: &str = "Write a message for this reward first.";
const NO_EMOTE: &str = "Choose an emote first.";

fn message(text: &str) -> Result<&str, &'static str> {
    let text = text.trim();
    if text.is_empty() {
        Err(NO_MESSAGE)
    } else {
        Ok(text)
    }
}

/// The operation that redeems a reward, and the field of its answer.
const fn mutation(reward: RewardId) -> (&'static Operation, &'static str) {
    match reward {
        RewardId::Custom(_) => (&REDEEM_CUSTOM, "redeemCommunityPointsCustomReward"),
        RewardId::Automatic(kind) => match kind {
            AutomaticReward::HighlightMessage => (&SEND_HIGHLIGHTED, "sendHighlightedChatMessage"),
            AutomaticReward::SubModeMessage => {
                (&SEND_IN_SUB_MODE, "sendChatMessageThroughSubscriberMode")
            }
            AutomaticReward::RandomEmote => (&UNLOCK_RANDOM, "unlockRandomSubscriberEmote"),
            AutomaticReward::ChooseEmote => (&UNLOCK_CHOSEN, "unlockChosenSubscriberEmote"),
            AutomaticReward::ModifyEmote => {
                (&UNLOCK_MODIFIED, "unlockChosenModifiedSubscriberEmote")
            }
            AutomaticReward::GiantEmote => (&SEND_GIANT_EMOTE, "sendGigantifiedChatEmote"),
            AutomaticReward::MessageEffect => (&SEND_EFFECT, "sendAnimatedChatMessage"),
        },
    }
}

async fn redeem(
    client: &Client,
    auth: &Auth,
    body: &Value,
    field: &str,
) -> Result<Redeemed, Unsent> {
    // Never sent twice, and an answer that is lost may still have cost points.
    let (status, value) = auth
        .post(client, body, Replay::Never)
        .await
        .map_err(|error| {
            tracing::info!(target: "rewards", "no answer to a redemption: {error}");
            Unsent::Unknown(
                "Twitch did not answer, so this may be paid already. Check your balance before \
                 you try again."
                    .to_owned(),
            )
        })?;
    let data = answer_data("The redemption", status, &value).map_err(Unsent::Refused)?;
    parse_redeemed(data, field)
}

fn parse_redeemed(data: &Value, field: &str) -> Result<Redeemed, Unsent> {
    let answer = &data[field];
    if !answer.is_object() {
        return Err(Unsent::Refused("Twitch refused this reward.".to_owned()));
    }
    let error = &answer["error"];
    if !error.is_null() {
        let code = str_field(error, &["code"]).unwrap_or("UNKNOWN");
        tracing::info!(target: "rewards", "{field} was refused: {code}");
        return Err(if code == "AUTOMOD_HELD" {
            Unsent::Held
        } else {
            Unsent::Refused(refusal(code).to_owned())
        });
    }
    Ok(Redeemed {
        balance: num_field(answer, &["balance"]),
        emote: str_field(&answer["emote"], &["token"]).map(str::to_owned),
    })
}

/// Why Twitch refused, over the error codes of all these mutations.
fn refusal(code: &str) -> &'static str {
    match code {
        "NOT_ENOUGH_POINTS" | "INSUFFICIENT_POINTS" => "You don't have enough points.",
        "PROPERTIES_MISMATCH" | "REWARD_COST_MISMATCH" => {
            "The streamer just changed this reward. Look at it again first."
        }
        "GLOBAL_COOLDOWN" | "REWARD_GLOBAL_COOLDOWN" => "This reward is on cooldown.",
        "MAX_PER_STREAM" | "REWARD_MAX_PER_STREAM" => "This reward is sold out for this stream.",
        "MAX_PER_USER_PER_STREAM" | "REWARD_MAX_PER_USER_PER_STREAM" => {
            "You have redeemed this as often as you can in one stream."
        }
        "STREAM_NOT_LIVE" => "This reward only works while the channel is live.",
        "DISABLED" | "REWARD_DISABLED" | "NOT_FOUND" => "This reward is no longer available.",
        "USER_BANNED" | "USER_SUSPENDED" => "You are banned from this channel.",
        "USER_TIMED_OUT" => "You are timed out in this channel.",
        "USER_HAS_CHAT_CONSEQUENCE" | "RESTRICTED_SUSPICIOUS_USER" | "REWARD_FORBIDDEN" => {
            "Your account can't redeem this reward right now."
        }
        "CHANNEL_SETTINGS" | "MESSAGE_REJECTED" => {
            "The channel's moderation settings don't allow this message."
        }
        "MESSAGE_IS_COMMAND" => "A command can't be sent with a reward.",
        "MSG_DUPLICATE" => "You just sent the same message.",
        "SLOW_MODE" => "Chat is in slow mode. Wait a moment.",
        "EMOTE_ONLY" => "Chat only takes emotes right now.",
        "SUBS_ONLY" => "Chat is for subscribers right now.",
        "FOLLOWERS_ONLY" | "FOLLOWERS_ONLY_ZERO" => "Chat is for followers right now.",
        "VERIFIED_ACCOUNT" => "Chat is for verified accounts right now.",
        "EMOTE_ALREADY_ENTITLED" => "You can already use this emote.",
        "INVALID_EMOTE" => "You can't use this emote here.",
        "NO_EMOTES_AVAILABLE" => "This channel has no emote left to unlock.",
        "DUPLICATE_TRANSACTION" | "TRANSACTION_ALREADY_COMMITTED" | "TRANSACTION_IN_PROGRESS" => {
            "Twitch is already working on this redemption. Check your balance before you try again."
        }
        _ => "Twitch refused this reward.",
    }
}

impl App {
    /// The account is another one, or none.
    pub(crate) fn reset_rewards(&mut self) {
        for (channel, reward) in std::mem::take(&mut self.rewards).redeeming {
            self.bus.publish(Update::RewardRedeemed {
                channel,
                reward,
                result: Err("You signed out before Twitch answered.".to_owned()),
            });
        }
        self.bus.publish(Update::Bits(None));
    }

    pub(crate) fn spawn_bits_read(&mut self) {
        let Some(auth) = self.auth() else {
            return;
        };
        let client = Rc::clone(&self.client);
        let epoch = self.watchpoints.epoch();
        self.spawn_job(async move { JobDone::BitsRead(epoch, read_bits(&client, &auth).await) });
    }

    pub(crate) fn on_bits_read(&mut self, epoch: Generation, result: Result<Option<u64>, String>) {
        if epoch != self.watchpoints.epoch() {
            return;
        }
        match result {
            Ok(bits) => self.set_bits(bits),
            Err(error) => tracing::info!(target: "rewards", "no Bits balance: {error}"),
        }
    }

    /// A `user-bits-updates-v1` push.
    pub(crate) fn on_bits_push(&mut self, pubsub: &Value) {
        if str_field(pubsub, &["type", "message_type"]) == Some("balance_update") {
            self.set_bits(num_field(&pubsub["data"], &["balance"]));
        }
    }

    pub(crate) fn set_bits(&mut self, bits: Option<u64>) {
        if bits.is_some() && self.rewards.bits != bits {
            self.rewards.bits = bits;
            self.bus.publish(Update::Bits(bits));
        }
    }

    /// Reads a channel's rewards, and once more when that is asked for while
    /// they are being read.
    pub(crate) fn read_rewards(&mut self, channel: u64) {
        let login = self
            .channels_state
            .by_id
            .get(&channel)
            .map(|detail| detail.login.clone());
        let (Some(login), Some(auth)) = (login, self.auth()) else {
            self.bus.publish(Update::Rewards {
                channel,
                rewards: Err("Sign in to Twitch to use channel points.".to_owned()),
            });
            return;
        };
        let entry = self.rewards.channels.entry(channel).or_default();
        if entry.reading {
            entry.stale = true;
            return;
        }
        entry.reading = true;
        entry.stale = false;
        let client = Rc::clone(&self.client);
        let epoch = self.watchpoints.epoch();
        self.spawn_job(async move {
            let result = Box::pin(read_rewards(&client, &auth, channel, &login)).await;
            JobDone::RewardsRead(epoch, channel, result)
        });
    }

    pub(crate) fn on_rewards_read(
        &mut self,
        epoch: Generation,
        channel: u64,
        result: Result<RewardsRead, String>,
    ) {
        if epoch != self.watchpoints.epoch() {
            return;
        }
        let Some(entry) = self.rewards.channels.get_mut(&channel) else {
            return;
        };
        entry.reading = false;
        let stale = entry.stale;
        match result {
            Ok(read) => {
                for reward in &read.list.rewards {
                    if let Some(url) = &reward.picture {
                        self.kick_emote_image(&ImageKey::from(url.as_str()));
                    }
                }
                for emote in &read.list.emotes {
                    self.kick_emote_image(&emote_picture(emote));
                }
                if let Some(entry) = self.rewards.channels.get_mut(&channel) {
                    entry.list = read.list;
                }
                if let Some(balance) = read.balance {
                    self.set_balance(channel, balance);
                }
                self.set_bits(read.bits);
                self.publish_rewards(channel);
                self.republish_redeemed(channel);
            }
            Err(error) => {
                tracing::info!(target: "rewards", "no rewards for {channel}: {error}");
                self.bus.publish(Update::Rewards {
                    channel,
                    rewards: Err("The rewards could not be loaded.".to_owned()),
                });
            }
        }
        if stale {
            self.read_rewards(channel);
        }
    }

    /// What a reward in this channel is called and its price in points, as far
    /// as its list says.
    pub(crate) fn reward_label(
        &self,
        channel: u64,
        reward: RewardId,
    ) -> (Option<String>, Option<u64>) {
        let listed = self.listed_reward(channel, reward);
        let title = match reward {
            RewardId::Automatic(AutomaticReward::HighlightMessage) => Some(HIGHLIGHT),
            RewardId::Automatic(AutomaticReward::SubModeMessage) => Some(PAST_SUB_MODE),
            _ => listed.map(|reward| reward.view.title.as_str()),
        };
        let cost = listed
            .filter(|reward| reward.view.currency == Currency::Points)
            .map(|reward| reward.view.cost);
        (title.map(str::to_owned), cost)
    }

    /// Reads what a channel's rewards cost, once, for the messages sent with
    /// them.
    pub(crate) fn want_reward_labels(&mut self, channel: u64) {
        if self.auth().is_some() && !self.rewards.channels.contains_key(&channel) {
            self.read_rewards(channel);
        }
    }

    fn publish_rewards(&self, channel: u64) {
        let Some(entry) = self.rewards.channels.get(&channel) else {
            return;
        };
        let picture = |key: &ImageKey| self.chat.images.get(key).map(|image| image.id);
        let rewards = entry
            .list
            .rewards
            .iter()
            .map(|reward| RewardView {
                image: reward
                    .picture
                    .as_deref()
                    .and_then(|url| picture(&ImageKey::from(url))),
                ..reward.view.clone()
            })
            .collect();
        let emotes = entry
            .list
            .emotes
            .iter()
            .map(|emote| RewardEmoteView {
                image: picture(&emote_picture(emote)),
                ..emote.clone()
            })
            .collect();
        self.bus.publish(Update::Rewards {
            channel,
            rewards: Ok(RewardsView { rewards, emotes }),
        });
    }

    /// A picture landed: the lists that show it get it.
    pub(crate) fn on_reward_picture(&self, key: &ImageKey) {
        for (&channel, entry) in &self.rewards.channels {
            let shown = entry
                .list
                .rewards
                .iter()
                .filter_map(|reward| reward.picture.as_deref())
                .any(|url| ImageKey::from(url) == *key)
                || entry
                    .list
                    .emotes
                    .iter()
                    .any(|emote| emote_picture(emote) == *key);
            if shown {
                self.publish_rewards(channel);
            }
        }
    }

    /// A `community-points-channel-v1` push. Only what changes the list of a
    /// channel somebody has looked at matters here.
    pub(crate) fn on_reward_push(&mut self, channel: u64, pubsub: &Value) {
        let changed = matches!(
            pubsub["type"].as_str(),
            Some(
                "custom-reward-created"
                    | "custom-reward-updated"
                    | "custom-reward-deleted"
                    | "automatic-reward-updated"
            )
        );
        if !changed || !self.rewards.channels.contains_key(&channel) {
            return;
        }
        if self.chat.rooms.contains_key(&channel) {
            self.read_rewards(channel);
        } else {
            self.rewards.channels.remove(&channel);
        }
    }

    /// Spends channel points on a reward that takes no message. Whatever comes
    /// of it is one [`Update::RewardRedeemed`].
    pub(crate) fn redeem_reward(
        &mut self,
        channel: u64,
        reward: RewardId,
        cost: u64,
        emote: Option<String>,
    ) {
        if !self.rewards.redeeming.insert((channel, reward)) {
            // The one under way answers for both.
            return;
        }
        let input = emote.map(RewardInput::Emote);
        let epoch = self.watchpoints.epoch();
        let transaction = rand::random();
        let started = self
            .redemption_job(channel, reward, cost, input.as_ref(), transaction)
            .map(|job| {
                self.spawn_job(async move {
                    let result = job.await.map_err(Unsent::reason);
                    JobDone::RewardRedeemed(epoch, channel, reward, transaction, result)
                });
            });
        if let Err(error) = started {
            self.finish_redeeming(channel, reward, Err(error));
        }
    }

    /// Spends points or Bits on a chat message. What comes of it is the
    /// message's [`siphon_shared::riffle::Delivery`].
    pub(crate) fn start_paid_message(
        &mut self,
        channel: u64,
        nonce: u128,
        text: &str,
        how: &SendAs,
    ) -> Result<(), String> {
        let text = text.to_owned();
        let (reward, cost, input) = match how {
            SendAs::Reward { reward, cost } => (*reward, *cost, RewardInput::Text(text)),
            SendAs::GiantEmote { id, cost, .. } => (
                RewardId::Automatic(AutomaticReward::GiantEmote),
                *cost,
                RewardInput::GiantEmote {
                    emote: id.clone(),
                    text,
                },
            ),
            SendAs::Effect { effect, cost } => (
                RewardId::Automatic(AutomaticReward::MessageEffect),
                *cost,
                RewardInput::Effect {
                    effect: *effect,
                    text,
                },
            ),
            SendAs::Chat { .. } | SendAs::Cheer { .. } => {
                return Err("This message has no reward.".to_owned());
            }
        };
        let epoch = self.watchpoints.epoch();
        let job = self.redemption_job(channel, reward, cost, Some(&input), nonce)?;
        self.spawn_job(async move {
            let result = job.await.map(|redeemed| Paid {
                points: redeemed.balance,
                bits: None,
            });
            JobDone::MessagePaid(epoch, channel, nonce, Some(reward), result)
        });
        Ok(())
    }

    /// What redeems a reward, or why it cannot be tried. Twitch runs one
    /// `transaction` once at most. Its points show as spent from here on.
    fn redemption_job(
        &mut self,
        channel: u64,
        reward: RewardId,
        cost: u64,
        input: Option<&RewardInput>,
        transaction: u128,
    ) -> Result<impl Future<Output = Result<Redeemed, Unsent>> + use<>, String> {
        let auth = self
            .auth()
            .ok_or("Sign in to Twitch to use channel points.")?;
        let listed = self
            .listed_reward(channel, reward)
            .ok_or("This reward is no longer available.")?;
        if listed.view.cost != cost {
            return Err(refusal("REWARD_COST_MISMATCH").to_owned());
        }
        let (body, field) = redemption(channel, listed, input, transaction)?;
        if listed.view.currency == Currency::Points {
            self.spend(channel, transaction, cost, None);
        }
        let client = Rc::clone(&self.client);
        Ok(async move { redeem(&client, &auth, &body, field).await })
    }

    fn listed_reward(&self, channel: u64, reward: RewardId) -> Option<&Reward> {
        let mut rewards = self.rewards.channels.get(&channel)?.list.rewards.iter();
        rewards.find(|known| known.view.id == reward)
    }

    /// Notes in the event log what points or Bits went to: this reward, or a
    /// cheer.
    pub(crate) fn log_payment(&self, channel: u64, reward: Option<RewardId>) {
        let name = self.channel_name(channel);
        let Some(reward) = reward else {
            let line = format!("cheered on {name}");
            self.bus.log(LogLevel::Info, LogSource::Cheers, line);
            return;
        };
        let title = self
            .listed_reward(channel, reward)
            .map_or("a reward", |known| known.view.title.as_str());
        let line = format!("redeemed {title} on {name}");
        self.bus.log(LogLevel::Info, LogSource::Rewards, line);
    }

    pub(crate) fn on_reward_redeemed(
        &mut self,
        epoch: Generation,
        channel: u64,
        reward: RewardId,
        transaction: u128,
        result: Result<Redeemed, String>,
    ) {
        if epoch != self.watchpoints.epoch() {
            return;
        }
        if let Ok(redeemed) = &result {
            self.spent(transaction, redeemed.balance);
            self.log_payment(channel, Some(reward));
        } else {
            self.not_spent(transaction);
        }
        let redeemed = result.is_ok();
        self.finish_redeeming(channel, reward, result.map(|redeemed| redeemed.emote));
        if redeemed {
            self.reread_own_emotes(channel);
        }
        // The balances, and whether it can be redeemed again, are Twitch's to say.
        self.read_rewards(channel);
    }

    fn finish_redeeming(
        &mut self,
        channel: u64,
        reward: RewardId,
        result: Result<Option<String>, String>,
    ) {
        self.rewards.redeeming.remove(&(channel, reward));
        self.bus.publish(Update::RewardRedeemed {
            channel,
            reward,
            result,
        });
    }

    pub(crate) fn channel_name(&self, channel: u64) -> String {
        self.channels_state
            .by_id
            .get(&channel)
            .map_or_else(|| channel.to_string(), |detail| detail.login.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SETTINGS: &str = r##"{
      "self": {"communityPoints": {"balance": 900, "userRedemptions": [
        {"reward": {"id": "07911f94-d679-4011-9232-a5ce473cc3be"}, "userRedemptionsCurrentStream": 2}
      ]}},
      "communityPointsSettings": {
        "isEnabled": true,
        "automaticRewards": [
          {"id": "7:SEND_HIGHLIGHTED_MESSAGE", "type": "SEND_HIGHLIGHTED_MESSAGE", "cost": null,
           "defaultCost": 100, "defaultBackgroundColor": "#FF6905", "isEnabled": true,
           "isInStock": true, "pricingType": "POINTS"},
          {"id": "7:SINGLE_MESSAGE_BYPASS_SUB_MODE", "type": "SINGLE_MESSAGE_BYPASS_SUB_MODE",
           "cost": 350, "defaultCost": 80, "isEnabled": true, "isHiddenForSubs": true,
           "isInStock": true, "pricingType": "POINTS"},
          {"id": "7:CHOSEN_SUB_EMOTE_UNLOCK", "type": "CHOSEN_SUB_EMOTE_UNLOCK", "defaultCost": 480,
           "isEnabled": false, "isInStock": true, "pricingType": "POINTS"},
          {"id": "7:CELEBRATION", "type": "CELEBRATION", "defaultCost": 0, "isEnabled": true,
           "isInStock": true, "pricingType": "BITS", "bitsCost": 40},
          {"id": "7:SEND_ANIMATED_MESSAGE", "type": "SEND_ANIMATED_MESSAGE", "cost": null,
           "defaultCost": 0, "defaultBitsCost": 20, "bitsCost": 0, "isEnabled": true,
           "isInStock": true, "pricingType": "BITS"}
        ],
        "customRewards": [
          {"id": "07911f94-d679-4011-9232-a5ce473cc3be", "title": "Ice Spice", "cost": 75000,
           "prompt": null, "backgroundColor": "#00F593", "isEnabled": true, "isInStock": true,
           "isPaused": false, "isSubOnly": false, "isUserInputRequired": false,
           "maxPerUserPerStreamSetting": {"isEnabled": true, "maxPerUserPerStream": 2},
           "image": null, "defaultImage": {"url2x": "https://example.com/2.png"},
           "pricingType": "POINTS"},
          {"id": "17911f94-d679-4011-9232-a5ce473cc3be", "title": "TTS", "cost": 10,
           "prompt": "Say it", "backgroundColor": "#00F593", "isEnabled": true, "isInStock": true,
           "isPaused": true, "isSubOnly": true, "isUserInputRequired": true,
           "pricingType": "POINTS"}
        ],
        "emoteVariants": [
          {"id": "25", "isUnlockable": true, "emote": {"id": "25", "token": "Kappa"},
           "modifications": [{"id": "25_HF", "modifier": {"id": "MOD_HF"}},
                             {"id": "25_XX", "modifier": {"id": "MOD_XX"}}]}
        ]
      }
    }"##;

    fn value(text: &str) -> Value {
        sonic_rs::from_str(text).unwrap()
    }

    fn list(subscribed: bool) -> RewardList {
        parse_rewards(&value(SETTINGS), subscribed, 1_000)
    }

    fn reward(id: RewardId, currency: Currency) -> Reward {
        Reward {
            view: RewardView {
                id,
                title: "TTS".to_owned(),
                prompt: Some("Say it".to_owned()),
                cost: 10,
                currency,
                color: 0,
                image: None,
                needs_text: true,
                state: RewardState::Available,
            },
            points: Some(10),
            picture: None,
        }
    }

    #[test]
    fn rewards_for_points_come_first_and_cheapest_first() {
        let list = list(false);
        let shown: Vec<_> = list
            .rewards
            .iter()
            .map(|reward| (reward.view.title.as_str(), reward.view.cost))
            .collect();
        assert_eq!(
            shown,
            [
                ("TTS", 10),
                ("Highlight My Message", 100),
                ("Send a Message in Sub-Only Mode", 350),
                ("Ice Spice", 75_000),
                ("Message Effects", 20),
            ]
        );
        // No emote reward is on, so the emotes are not worth fetching.
        assert_eq!(list.emotes.len(), 0);
        let spice = &list.rewards[3];
        assert_eq!(spice.view.color, 0x00_f593);
        assert_eq!(spice.picture.as_deref(), Some("https://example.com/2.png"));
    }

    #[test]
    fn a_subscription_changes_what_is_offered() {
        let kinds = |subscribed| -> Vec<_> {
            list(subscribed)
                .rewards
                .iter()
                .map(|reward| (reward.view.cost, reward.view.state))
                .collect()
        };
        assert!(kinds(false).contains(&(10, RewardState::SubscribersOnly)));
        assert!(kinds(true).contains(&(10, RewardState::Paused)));
        assert!(kinds(true).iter().all(|(cost, _)| *cost != 350));
    }

    #[test]
    fn a_reward_redeemed_too_often_says_so() {
        assert_eq!(list(false).rewards[3].view.state, RewardState::LimitReached);
    }

    #[test]
    fn a_cooldown_counts_only_while_it_lasts() {
        let raw = value(
            r#"{"cooldownExpiresAt": "1970-01-01T00:00:05Z", "isInStock": false,
                "globalCooldownSetting": {"isEnabled": true}}"#,
        );
        assert_eq!(
            reward_state(&raw, false, 0, 4_000),
            RewardState::Cooldown { until_ms: 5_000 }
        );
        assert_eq!(reward_state(&raw, false, 0, 6_000), RewardState::SoldOut);

        let off = value(
            r#"{"cooldownExpiresAt": "1970-01-01T00:00:05Z", "isInStock": true,
                "globalCooldownSetting": {"isEnabled": false}}"#,
        );
        assert_eq!(reward_state(&off, false, 0, 4_000), RewardState::Available);
    }

    #[test]
    fn a_reward_sells_out_at_its_limit_for_the_stream() {
        let at = |sold: u64| {
            value(&format!(
                r#"{{"isInStock": true, "redemptionsRedeemedCurrentStream": {sold},
                    "maxPerStreamSetting": {{"isEnabled": true, "maxPerStream": 3}}}}"#
            ))
        };
        assert_eq!(reward_state(&at(2), false, 0, 0), RewardState::Available);
        assert_eq!(reward_state(&at(3), false, 0, 0), RewardState::SoldOut);
    }

    #[test]
    fn an_emote_keeps_the_changes_siphon_can_name() {
        let settings = value(SETTINGS);
        let emote = parse_emote(&settings["communityPointsSettings"]["emoteVariants"][0]).unwrap();
        assert_eq!(emote.name, "Kappa");
        assert_eq!(
            emote.modified,
            [(EmoteModifier::Flipped, "25_HF".to_owned())]
        );
    }

    #[test]
    fn a_uuid_reads_back_as_it_was_spelled() {
        let text = "07911f94-d679-4011-9232-a5ce473cc3be";
        assert_eq!(
            parse_uuid(text).map(|id| Uuid(id).to_string()).as_deref(),
            Some(text)
        );
        assert_eq!(parse_uuid("7:CELEBRATION"), None);
    }

    #[test]
    fn a_custom_reward_is_redeemed_as_twitchs_page_does_it() {
        let id = parse_uuid("07911f94-d679-4011-9232-a5ce473cc3be").unwrap();
        let reward = reward(RewardId::Custom(id), Currency::Points);
        assert!(redemption(7, &reward, Some(&RewardInput::Text("  ".to_owned())), 1).is_err());
        let (body, field) = redemption(
            7,
            &reward,
            Some(&RewardInput::Text(" hello ".to_owned())),
            1,
        )
        .unwrap();
        assert_eq!(field, "redeemCommunityPointsCustomReward");
        assert_eq!(body["operationName"].as_str(), Some("RedeemCustomReward"));
        assert_eq!(
            body["variables"]["input"],
            json!({
                "channelID": "7",
                "cost": 10,
                "pricingType": "POINTS",
                "prompt": "Say it",
                "rewardID": "07911f94-d679-4011-9232-a5ce473cc3be",
                "title": "TTS",
                "transactionID": "00000000000000000000000000000001",
                "textInput": "hello",
            })
        );
    }

    #[test]
    fn an_emote_reward_names_the_emote() {
        let reward = reward(
            RewardId::Automatic(AutomaticReward::ModifyEmote),
            Currency::Points,
        );
        assert!(redemption(7, &reward, None, 1).is_err());
        let (body, field) =
            redemption(7, &reward, Some(&RewardInput::Emote("25_HF".to_owned())), 1).unwrap();
        assert_eq!(field, "unlockChosenModifiedSubscriberEmote");
        assert_eq!(
            body["variables"]["input"]["emoteID"].as_str(),
            Some("25_HF")
        );
    }

    #[test]
    fn a_power_up_is_paid_with_bits() {
        let id = RewardId::Automatic(AutomaticReward::MessageEffect);
        let reward = reward(id, Currency::Bits);
        let input = RewardInput::Effect {
            effect: MessageEffect::CosmicAbyss,
            text: "wow".to_owned(),
        };
        let (body, field) = redemption(7, &reward, Some(&input), 1).unwrap();
        assert_eq!(field, "sendAnimatedChatMessage");
        assert_eq!(
            body["variables"]["input"],
            json!({
                "channelID": "7",
                "transactionID": "00000000000000000000000000000001",
                "bitsCost": 10,
                "animationID": "cosmic-abyss",
                "message": "wow",
            })
        );
        assert_eq!(message_effect("simmer"), Some(MessageEffect::EmoteParty));
        assert_eq!(message_effect("new-one"), None);
    }

    #[test]
    fn only_an_answer_without_an_error_counts_as_redeemed() {
        let field = "unlockRandomSubscriberEmote";
        let parse = |text: &str| parse_redeemed(&value(text), field);
        assert_eq!(
            parse(
                r#"{"unlockRandomSubscriberEmote":
                    {"balance": 580, "emote": {"id": "25", "token": "Kappa"}, "error": null}}"#
            ),
            Ok(Redeemed {
                balance: Some(580),
                emote: Some("Kappa".to_owned()),
            })
        );
        assert_eq!(
            parse(
                r#"{"unlockRandomSubscriberEmote":
                    {"balance": null, "emote": null, "error": {"code": "INSUFFICIENT_POINTS"}}}"#
            ),
            Err(Unsent::Refused("You don't have enough points.".to_owned()))
        );
        // Twitch answers null when it will not run the mutation at all.
        assert!(parse(r#"{"unlockRandomSubscriberEmote": null}"#).is_err());
    }

    #[cfg(not(miri))]
    mod app {
        use super::*;
        use crate::app::tests::app;

        fn outcomes(app: &App) -> Vec<Result<Option<String>, String>> {
            app.bus
                .take_pending()
                .into_iter()
                .filter_map(|broadcast| match broadcast.update {
                    Update::RewardRedeemed { result, .. } => Some(result),
                    _ => None,
                })
                .collect()
        }

        #[test]
        fn a_redemption_that_cannot_start_is_answered() {
            let mut app = app();
            app.redeem_reward(7, RewardId::Custom(1), 10, None);
            assert!(matches!(outcomes(&app).as_slice(), [Err(_)]));
            assert!(app.rewards.redeeming.is_empty());
        }

        #[test]
        fn signing_out_answers_a_redemption_under_way() {
            let mut app = app();
            app.rewards.redeeming.insert((7, RewardId::Custom(1)));
            app.rewards.bits = Some(5);
            app.reset_rewards();
            assert!(matches!(outcomes(&app).as_slice(), [Err(_)]));
            assert_eq!(app.rewards.bits, None);
        }

        #[test]
        fn a_bits_push_moves_the_balance() {
            let mut app = app();
            app.on_bits_push(&value(
                r#"{"type": "balance_update", "data": {"user_id": "1", "balance": 42}}"#,
            ));
            assert_eq!(app.rewards.bits, Some(42));
        }
    }
}
