//! The one query a room makes when it is joined: its badges and cheermotes,
//! poll, pin, predictions, hype train, shared chat and, signed in, its recent
//! messages, the account's own ban, and whether it follows or subscribes.

use std::num::NonZeroU64;
use std::rc::Rc;
use std::time::Instant;

use siphon_shared::riffle::HypeTrainView;
use siphon_shared::riffle::OwnBan;
use siphon_shared::riffle::OwnStanding;
use siphon_shared::riffle::PollView;
use siphon_shared::riffle::PredictionView;
use sonic_rs::JsonContainerTrait as _;
use sonic_rs::JsonValueTrait as _;

use super::ChatGqlAuth;
use super::ChatMsg;
use super::Moved;
use super::PREDICTION_FIELDS;
use super::Pin;
use super::live;
use super::standing;
use super::twitch_art;
use super::twitch_art::TwitchArt;
use crate::app::App;
use crate::app::JobDone;

/// `{PREDICTION}` stands for [`PREDICTION_FIELDS`] and `{SHARED}` for
/// [`live::SHARED_FIELDS`], `{STANDING}` for [`standing::FIELDS`]. History has its own alias
/// so that a refusal nulls it alone.
const QUERY: &str = "query SiphonChatJoin($channelID: ID!, $userID: ID!, $history: Boolean!) { user(id: $channelID) { broadcastBadges { setID version title imageURL(size: DOUBLE) } cheer { cheerGroups { templateURL nodes { prefix tiers { bits } } } } channel { communityPointsSettings { image { url: url2x } } } viewablePoll { id title status startedAt endedAt durationSeconds choices { id title totalVoters votes { total communityPoints } } votes { total } settings { multichoice { isEnabled } } } } channel(id: $channelID) { pinnedChatMessages(first: 1) { edges { node { id type startsAt updatedAt endsAt pinnedMessage { id sentAt content { text fragments { text content { __typename ... on Emote { emoteID: id } } } } sender { id login displayName chatColor displayBadges { id version } } } pinnedBy { id login displayName } } } } activePredictionEvents { {PREDICTION} } lockedPredictionEvents { {PREDICTION} } hypeTrain { execution { expiresAt isGoldenKappaTrain progress { progression goal level { value } } } } } sharedChatSession(channelID: $channelID) { {SHARED} } ban: chatRoomBanStatus(channelID: $channelID, userID: $userID) @include(if: $history) { isPermanent expiresAt } standing: user(id: $channelID) @include(if: $history) { {STANDING} } history: channel(id: $channelID) @include(if: $history) { recentChatMessages { id sentAt sender { id login displayName chatColor displayBadges { id version } } content { text fragments { text content { __typename ... on Emote { emoteID: id } } } } } } }";

/// What the join query answered. Twitch can fail one half and answer the
/// other.
pub struct Joined {
    user: Option<UserPart>,
    channel: Option<ChannelPart>,
    shared_with: Vec<live::Sharer>,
    own_ban: Option<OwnBan>,
    standing: Option<OwnStanding>,
    /// Absent signed out: Twitch refuses anonymous callers.
    history: Option<Result<Vec<ChatMsg>, String>>,
}

struct UserPart {
    art: TwitchArt,
    poll: Option<PollView>,
}

struct ChannelPart {
    pin: Option<Pin>,
    prediction: Option<PredictionView>,
    train: Option<HypeTrainView>,
}

async fn post(
    client: &crate::http::Client,
    auth: Option<&ChatGqlAuth>,
    channel: u64,
    account: Option<NonZeroU64>,
) -> Result<sonic_rs::Value, String> {
    // The query insists on a user, and answers for nobody when told 0.
    let user = account.map_or(0, NonZeroU64::get);
    let body = sonic_rs::json!({
        "operationName": "SiphonChatJoin",
        "variables": { "channelID": channel.to_string(), "userID": user.to_string(), "history": auth.is_some() },
        "query": QUERY.replace("{PREDICTION}", PREDICTION_FIELDS)
            .replace("{SHARED}", live::SHARED_FIELDS)
            .replace("{STANDING}", standing::FIELDS),
    });
    let (status, value) = super::post_chat_gql(client, auth, &body).await?;
    if status != 200 {
        return Err(format!("returned {status}"));
    }
    Ok(value)
}

async fn fetch(
    client: &crate::http::Client,
    auth: Option<&ChatGqlAuth>,
    channel: u64,
    account: Option<NonZeroU64>,
) -> Result<Joined, String> {
    let (value, signed_in) = match post(client, auth, channel, account).await {
        Ok(value) => (value, auth.is_some()),
        // A token Twitch no longer takes must not hide the public parts.
        Err(error) if auth.is_some() => {
            tracing::info!(target: "chat", "join query for {channel} {error}; asking signed out");
            (post(client, None, channel, account).await?, false)
        }
        Err(error) => return Err(error),
    };
    let data = &value["data"];
    let history = signed_in.then(|| history(&value));
    Ok(Joined {
        user: (!data["user"].is_null()).then(|| UserPart {
            art: twitch_art::parse(data),
            poll: super::poll_from_value(&data["user"]["viewablePoll"]),
        }),
        channel: (!data["channel"].is_null()).then(|| ChannelPart {
            pin: super::pin_from_gql(&data["channel"]),
            prediction: super::prediction_from_channel(&data["channel"]),
            train: live::train_from_execution(&data["channel"]["hypeTrain"]["execution"]),
        }),
        shared_with: live::shared_with(&data["sharedChatSession"], channel),
        own_ban: live::ban_from_gql(&data["ban"]),
        standing: standing::parse(&data["standing"]),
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
    let mut history: Vec<ChatMsg> = messages
        .iter()
        .filter_map(super::message_from_gql)
        // Without its time there is no place for it.
        .filter(|msg| msg.sent_at_ms > 0)
        .collect();
    history.sort_by_key(|msg| msg.sent_at_ms);
    Ok(history)
}

impl App {
    /// Asks for everything a newly joined room starts with.
    pub(super) fn start_join_query(&mut self, channel: u64) {
        if let Some(room) = self.chat.rooms.get_mut(&channel) {
            room.moved = Moved::default();
            room.standing_asked = Instant::now();
        }
        let auth = self.chat_gql_auth();
        let account = self.chat.account_id;
        let client = Rc::clone(&self.client);
        self.spawn_job(async move {
            let joined = fetch(&client, auth.as_ref(), channel, account).await;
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
        let (art, poll) = joined.user.map(|user| (user.art, user.poll)).unzip();
        if let Some(art) = art {
            self.on_chat_art_loaded(Some(channel), art);
        }
        if let Some(history) = joined.history {
            self.on_chat_history(channel, history);
        }
        if let Some(part) = joined.channel {
            self.on_chat_pin_snapshot(channel, part.pin);
            self.on_chat_prediction_found(channel, part.prediction);
            self.on_hype_train_found(channel, part.train);
        }
        self.on_shared_chat_found(channel, joined.shared_with);
        self.on_own_ban_found(channel, joined.own_ban);
        if let Some(standing) = joined.standing {
            self.change_room_state(channel, |room| room.standing = standing);
        }
        if let Some(poll) = poll {
            self.on_chat_poll_snapshot(channel, poll);
        }
    }
}
