//! The one query a room makes when it is joined: its badges and cheermotes,
//! poll, pin, predictions and, signed in, its recent messages.

use std::rc::Rc;

use siphon_shared::riffle::PinnedChatView;
use siphon_shared::riffle::PollView;
use siphon_shared::riffle::PredictionView;
use sonic_rs::JsonContainerTrait as _;
use sonic_rs::JsonValueTrait as _;

use super::ChatGqlAuth;
use super::ChatMsg;
use super::PREDICTION_FIELDS;
use super::twitch_art;
use super::twitch_art::TwitchArt;
use crate::app::App;
use crate::app::JobDone;

/// `{PREDICTION}` stands for [`PREDICTION_FIELDS`]. History has its own alias
/// so that a refusal nulls it alone.
const QUERY: &str = "query SiphonChatJoin($channelID: ID!, $history: Boolean!) { user(id: $channelID) { broadcastBadges { setID version imageURL(size: DOUBLE) } cheer { cheerGroups { templateURL nodes { prefix tiers { bits } } } } channel { communityPointsSettings { image { url: url2x } } } viewablePoll { id title status startedAt endedAt durationSeconds choices { id title totalVoters votes { total communityPoints } } votes { total } settings { multichoice { isEnabled } } } } channel(id: $channelID) { pinnedChatMessages(first: 1) { edges { node { id type startsAt updatedAt endsAt pinnedMessage { id sentAt content { text fragments { text } } sender { id login displayName chatColor displayBadges { id version } } } pinnedBy { id login displayName } } } } activePredictionEvents { {PREDICTION} } lockedPredictionEvents { {PREDICTION} } } history: channel(id: $channelID) @include(if: $history) { recentChatMessages { id sentAt sender { id login displayName chatColor displayBadges { id version } } content { text fragments { text content { __typename ... on Emote { emoteID: id } } } } } } }";

/// What the join query answered.
pub struct Joined {
    art: Option<TwitchArt>,
    poll: Option<Box<PollView>>,
    pinned: Option<Box<PinnedChatView>>,
    prediction: Option<Box<PredictionView>>,
    /// Absent signed out: Twitch refuses anonymous callers.
    history: Option<Result<Vec<ChatMsg>, String>>,
}

#[allow(clippy::future_not_send, reason = "compio tasks are !Send by design")]
async fn post(
    client: &crate::http::Client,
    auth: Option<&ChatGqlAuth>,
    channel: u64,
) -> Result<sonic_rs::Value, String> {
    let body = sonic_rs::json!({
        "operationName": "SiphonChatJoin",
        "variables": { "channelID": channel.to_string(), "history": auth.is_some() },
        "query": QUERY.replace("{PREDICTION}", PREDICTION_FIELDS),
    });
    let (status, value) = super::post_chat_gql(client, auth, &body).await?;
    if status != 200 {
        return Err(format!("returned {status}"));
    }
    Ok(value)
}

#[allow(clippy::future_not_send, reason = "compio tasks are !Send by design")]
async fn fetch(
    client: &crate::http::Client,
    auth: Option<&ChatGqlAuth>,
    channel: u64,
) -> Result<Joined, String> {
    let (value, signed_in) = match post(client, auth, channel).await {
        Ok(value) => (value, auth.is_some()),
        // A token Twitch no longer takes must not hide the public parts.
        Err(error) if auth.is_some() => {
            tracing::info!(target: "chat", "join query for {channel} {error}; asking signed out");
            (post(client, None, channel).await?, false)
        }
        Err(error) => return Err(error),
    };
    let data = &value["data"];
    let history = signed_in.then(|| history(&value));
    Ok(Joined {
        art: (!data["user"].is_null()).then(|| twitch_art::parse(data)),
        poll: super::poll_from_value(&data["user"]["viewablePoll"]).map(Box::new),
        pinned: super::pin_from_gql(channel, &data["channel"]),
        prediction: super::prediction_from_channel(&data["channel"]),
        history,
    })
}

/// The room's recent messages, oldest first.
fn history(value: &sonic_rs::Value) -> Result<Vec<ChatMsg>, String> {
    let Some(messages) = value["data"]["history"]["recentChatMessages"].as_array() else {
        return Err(value["errors"][0]["message"]
            .as_str()
            .unwrap_or("no messages in the reply")
            .to_owned());
    };
    let mut history: Vec<ChatMsg> = messages.iter().filter_map(super::history_msg).collect();
    history.sort_by_key(|msg| msg.sent_at_ms);
    Ok(history)
}

impl App {
    /// Asks for everything a newly joined room starts with.
    pub(super) fn start_join_query(&mut self, channel: u64) {
        let auth = self.chat_gql_auth();
        let client = Rc::clone(&self.client);
        self.spawn_job(async move {
            let joined = fetch(&client, auth.as_ref(), channel).await;
            JobDone::ChatJoined(channel, joined.map(Box::new))
        });
    }

    /// The join query landed. Art and history go first, so that the pin can
    /// take its message from the room.
    pub(crate) fn on_chat_joined(&mut self, channel: u64, joined: Result<Box<Joined>, String>) {
        let joined = match joined {
            Ok(joined) => *joined,
            Err(error) => {
                tracing::info!(target: "chat", "join query for {channel} {error}");
                return;
            }
        };
        if let Some(art) = joined.art {
            self.on_chat_art_loaded(Some(channel), art);
        }
        if let Some(history) = joined.history {
            self.on_chat_history(channel, history);
        }
        self.on_chat_pin_snapshot(channel, joined.pinned);
        self.on_chat_prediction_snapshot(channel, joined.prediction);
        self.on_chat_poll_snapshot(channel, joined.poll);
    }
}
