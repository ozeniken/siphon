//! A room's poll: reading it from either of Twitch's spellings, and voting.

use std::rc::Rc;

use siphon_shared::riffle::PollChoiceView;
use siphon_shared::riffle::PollView;
use siphon_shared::riffle::PollVote;
use siphon_shared::riffle::Response;
use siphon_shared::riffle::RpcError;
use siphon_shared::riffle::Update;
use siphon_shared::riffle::Uuid;
use sonic_rs::JsonValueTrait as _;
use sonic_rs::Value;
use sonic_rs::json;

use super::Room;
use super::num_any;
use super::ts_any;
use crate::app::App;
use crate::app::JobDone;
use crate::http::Replay;
use crate::persisted::Operation;
use crate::rewards::array;
use crate::utils::Generation;
use crate::watchpoints::answer_data;

const VOTE: Operation = Operation::new(
    "ChannelPollContext_VoteInPoll",
    "1280e27b0f3c7ae60b5714bd569771ea50635778473182e6e959e2dcfcc16e3c",
);

/// What the join query asks of a poll.
pub(super) const POLL_FIELDS: &str = "id title status startedAt endedAt durationSeconds choices { id title votes { total } } votes { total } settings { multichoice { isEnabled } communityPointsVotes { isEnabled cost } } self { voter { choices { pollChoice { id } votes { total } } } }";

/// Why Twitch did not take a vote.
#[derive(Debug, PartialEq, Eq)]
pub struct VoteRefused {
    reason: String,
    /// The account has already voted, somewhere Siphon did not see.
    voted_elsewhere: bool,
}

impl From<String> for VoteRefused {
    fn from(reason: String) -> Self {
        Self {
            reason,
            voted_elsewhere: false,
        }
    }
}

/// A poll that Twitch still shows. Hermes and GQL name the same things
/// differently. `None` for something else, or a poll that was taken down.
pub(super) fn poll_from_value(value: &Value) -> Option<PollView> {
    let id = |value: &Value, snake: &str| {
        value[snake]
            .as_str()
            .or_else(|| value["id"].as_str())
            .map(str::to_owned)
    };
    let status = value["status"].as_str()?;
    if !matches!(status, "ACTIVE" | "COMPLETED" | "TERMINATED") {
        return None;
    }
    let choices: Vec<PollChoiceView> = array(&value["choices"])
        .filter_map(|choice| {
            Some(PollChoiceView {
                id: id(choice, "choice_id")?,
                title: choice["title"].as_str().unwrap_or_default().to_owned(),
                votes_total: num_any(&choice["votes"], &["total"]),
            })
        })
        .collect();
    let started = ts_any(value, "started_at", "startedAt");
    let lasts = num_any(value, &["duration_seconds", "durationSeconds"]);
    let settings = &value["settings"];
    let either = |snake: &str, camel: &str| {
        let setting = if settings[snake].is_null() {
            &settings[camel]
        } else {
            &settings[snake]
        };
        let on = setting["is_enabled"]
            .as_bool()
            .or_else(|| setting["isEnabled"].as_bool());
        (on == Some(true)).then(|| num_any(setting, &["cost"]))
    };
    Some(PollView {
        id: id(value, "poll_id")?,
        title: value["title"].as_str().unwrap_or_default().to_owned(),
        active: status == "ACTIVE",
        total_votes: num_any(&value["votes"], &["total"]),
        choices,
        ends_at_ms: started
            .zip(i64::try_from(lasts).ok())
            .filter(|(_, lasts)| *lasts > 0)
            .map(|(started, lasts)| started + lasts * 1000),
        multi_choice: either("multi_choice", "multichoice").is_some(),
        extra_vote_cost: either("channel_points_votes", "communityPointsVotes")
            .filter(|cost| *cost > 0),
        your_votes: votes_of(&value["self"]["voter"]),
    })
}

/// What a `PollVoter` has voted for.
fn votes_of(voter: &Value) -> Vec<PollVote> {
    array(&voter["choices"])
        .filter_map(|choice| {
            Some(PollVote {
                choice_id: choice["pollChoice"]["id"].as_str()?.to_owned(),
                votes: num_any(&choice["votes"], &["total"]),
            })
        })
        .filter(|vote| vote.votes > 0)
        .collect()
}

/// Whether `poll` takes a vote for `choice_id` at the price the person was
/// shown.
fn check_vote(poll: &PollView, choice_id: &str, points: Option<u64>) -> Result<(), &'static str> {
    if !poll.active {
        return Err("That poll is over.");
    }
    if !poll.choices.iter().any(|choice| choice.id == choice_id) {
        return Err("That poll has no such choice.");
    }
    if poll.your_votes.is_empty() {
        return if points.is_none() {
            Ok(())
        } else {
            Err("The first vote is free.")
        };
    }
    if poll.extra_vote_cost.is_none() {
        return Err("You have already voted.");
    }
    if points != poll.extra_vote_cost {
        return Err("Another vote now costs something else, so nothing was spent.");
    }
    if !poll.can_vote_for(choice_id) {
        return Err("This poll takes votes for one choice only.");
    }
    Ok(())
}

/// The account's votes after a `voteInPoll`.
fn parse_vote(data: &Value) -> Result<Vec<PollVote>, VoteRefused> {
    let answer = &data["voteInPoll"];
    if answer.is_null() {
        return Err("Twitch did not take the vote.".to_owned().into());
    }
    if answer["error"].is_null() {
        return Ok(votes_of(&answer["voter"]));
    }
    let code = answer["error"]["code"].as_str().unwrap_or("UNKNOWN");
    let reason = match code {
        "POLL_NOT_ACTIVE" | "POLL_NOT_FOUND" => "That poll is over.",
        "TOKENS_REQUIRED" => "You have already used your free vote.",
        "INSUFFICIENT_COMMUNITY_POINTS_BALANCE" => "You don't have enough points for that.",
        "INVALID_COMMUNITY_POINTS_AMOUNT" => "The price of another vote has changed.",
        "MULTI_CHOICE_VOTE_FORBIDDEN" => "This poll takes votes for one choice only.",
        "RATE_LIMITED" => "You're voting too fast.",
        "USER_FORBIDDEN" => "You can't vote in this poll.",
        _ => {
            return Err(format!("Twitch did not take the vote ({code}).").into());
        }
    };
    Err(VoteRefused {
        reason: reason.to_owned(),
        voted_elsewhere: matches!(code, "TOKENS_REQUIRED" | "MULTI_CHOICE_VOTE_FORBIDDEN"),
    })
}

impl Room {
    /// The poll with the vote that Twitch has yet to answer.
    pub(super) fn shown_poll(&self) -> Option<PollView> {
        let mut poll = self.poll.clone()?;
        let Some((_, choice)) = &self.voting else {
            return Some(poll);
        };
        let mut votes = poll.your_votes.iter_mut();
        if let Some(vote) = votes.find(|vote| vote.choice_id == *choice) {
            vote.votes += 1;
        } else if poll.choices.iter().any(|known| known.id == *choice) {
            poll.your_votes.push(PollVote {
                choice_id: choice.clone(),
                votes: 1,
            });
        }
        Some(poll)
    }
}

impl App {
    pub(super) fn publish_poll(&self, channel: u64) {
        let room = self.chat.rooms.get(&channel);
        let poll = room.and_then(Room::shown_poll);
        self.bus.publish(Update::ChatPoll { channel, poll });
        self.record_poll(channel);
    }

    /// One Hermes poll payload. It carries the whole poll but for our own
    /// votes.
    pub(crate) fn on_poll_event(&mut self, channel: u64, pubsub: &Value) {
        let value = &pubsub["data"]["poll"];
        let Some(id) = value["poll_id"].as_str() else {
            return;
        };
        let Some(room) = self.chat.rooms.get_mut(&channel) else {
            return;
        };
        let known = room.poll.as_ref().filter(|poll| poll.id == id);
        let next = if let Some(mut poll) = poll_from_value(value) {
            if let Some(known) = known {
                // Counts only go up, so this one was overtaken on its way.
                if poll.active && poll.total_votes < known.total_votes {
                    return;
                }
                poll.your_votes.clone_from(&known.your_votes);
            }
            Some(poll)
        } else if known.is_some() {
            None
        } else {
            return;
        };
        room.poll = next;
        room.moved.poll = true;
        self.publish_poll(channel);
    }

    /// The poll as the join query found it. Only the query knows our votes.
    pub(super) fn on_chat_poll_snapshot(&mut self, channel: u64, mut found: Option<PollView>) {
        let Some(room) = self.chat.rooms.get_mut(&channel) else {
            return;
        };
        if let (Some(found), Some(known)) = (&mut found, &room.poll)
            && found.id == known.id
        {
            if found.your_votes.is_empty() {
                found.your_votes.clone_from(&known.your_votes);
            }
            if room.moved.poll {
                *found = PollView {
                    your_votes: std::mem::take(&mut found.your_votes),
                    ..known.clone()
                };
            }
        } else if room.moved.poll {
            return;
        }
        if room.poll != found {
            room.poll = found;
            self.publish_poll(channel);
        }
    }

    /// Votes in the room's poll. `points` is what the person was told this vote
    /// costs.
    pub(crate) fn vote_in_poll(
        &mut self,
        channel: u64,
        poll_id: &str,
        choice_id: &str,
        points: Option<u64>,
    ) -> Result<Response, RpcError> {
        let refuse = |why: &str| RpcError::BadRequest(why.to_owned());
        let (Some(auth), Some(account)) = (self.auth(), self.chat.account_id) else {
            return Err(refuse("Voting needs a sign-in first."));
        };
        let Some(room) = self.chat.rooms.get_mut(&channel) else {
            return Err(refuse("That chat is not open."));
        };
        let poll = room.poll.as_ref().filter(|poll| poll.id == poll_id);
        let Some(poll) = poll else {
            return Err(refuse("That poll is over."));
        };
        check_vote(poll, choice_id, points).map_err(refuse)?;
        if room.voting.is_some() {
            return Err(refuse("Twitch is still counting your last vote."));
        }
        let id = rand::random();
        room.voting = Some((id, choice_id.to_owned()));
        let body = VOTE.body(&json!({ "input": {
            "pollID": poll_id,
            "choiceID": choice_id,
            "userID": account.to_string(),
            "voteID": Uuid(id).to_string(),
            "tokens": points.map(|points| json!({ "channelPoints": points })),
        } }));
        let poll_id = poll_id.to_owned();
        let epoch = self.watchpoints.epoch();
        let client = Rc::clone(&self.client);
        self.spawn_job(async move {
            let result = match auth.post(&client, &body, Replay::Never).await {
                Ok((status, value)) => answer_data("The vote", status, &value)
                    .map_err(VoteRefused::from)
                    .and_then(parse_vote),
                Err(error) => Err(error.into()),
            };
            JobDone::PollVoted(epoch, channel, poll_id, id, result)
        });
        self.publish_poll(channel);
        if let Some(points) = points {
            self.spend(channel, id, points, None);
        }
        Ok(Response::Ack)
    }

    pub(crate) fn on_poll_voted(
        &mut self,
        epoch: Generation,
        channel: u64,
        poll_id: &str,
        id: u128,
        result: Result<Vec<PollVote>, VoteRefused>,
    ) {
        if result.is_ok() {
            self.spent(id, None);
        } else {
            self.not_spent(id);
        }
        let Some(room) = self.chat.rooms.get_mut(&channel) else {
            return;
        };
        room.voting.take_if(|(voting, _)| *voting == id);
        if epoch != self.watchpoints.epoch() {
            return;
        }
        if let Ok(votes) = &result
            && let Some(poll) = room.poll.as_mut().filter(|poll| poll.id == poll_id)
        {
            poll.your_votes.clone_from(votes);
        }
        self.publish_poll(channel);
        match result {
            Ok(_) => {}
            Err(refused) => {
                if refused.voted_elsewhere {
                    self.start_join_query(channel);
                }
                self.chat_notice(channel, "poll vote", refused.reason);
            }
        }
    }

    /// Takes our votes off a room's poll once nobody is signed in.
    pub(super) fn forget_poll_votes(&mut self, channel: u64) {
        let Some(room) = self.chat.rooms.get_mut(&channel) else {
            return;
        };
        let known = room.poll.as_mut().map(|poll| &mut poll.your_votes);
        let had_any = known.is_some_and(|votes| !std::mem::take(votes).is_empty());
        if room.voting.take().is_some() || had_any {
            self.publish_poll(channel);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::ChatRoomStatus;
    use super::*;

    fn value(text: &str) -> Value {
        sonic_rs::from_str(text).expect("the fixture is JSON")
    }

    /// As Twitch's page reads a `polls` push.
    fn push(status: &str, votes: u64) -> Value {
        value(&format!(
            r#"{{"type":"POLL_UPDATE","data":{{"poll":{{
                "poll_id":"p1","poll_type":"STANDARD","owned_by":"7","created_by":"7","title":"this or that",
                "started_at":"2026-12-27T21:20:30Z","ended_at":null,"duration_seconds":60,
                "remaining_duration_milliseconds":30000,"status":"{status}",
                "settings":{{"multi_choice":{{"is_enabled":true}},
                             "channel_points_votes":{{"is_enabled":true,"cost":500}}}},
                "choices":[
                  {{"choice_id":"c1","title":"this","votes":{{"total":{votes},"base":2,"channel_points":0}},"tokens":{{"channel_points":0}},"total_voters":2}},
                  {{"choice_id":"c2","title":"that","votes":{{"total":1,"base":1,"channel_points":0}},"tokens":{{"channel_points":0}},"total_voters":1}}],
                "votes":{{"total":{},"base":3,"channel_points":0}},"tokens":{{"channel_points":0}},"total_voters":3}}}}}}"#,
            votes + 1
        ))
    }

    fn vote(choice: &str, votes: u64) -> PollVote {
        PollVote {
            choice_id: choice.to_owned(),
            votes,
        }
    }

    #[test]
    fn a_pushed_poll_is_read() {
        let poll = poll_from_value(&push("ACTIVE", 2)["data"]["poll"]).expect("a poll");
        assert_eq!((poll.id.as_str(), poll.active), ("p1", true));
        assert_eq!((poll.choices[0].votes_total, poll.total_votes), (2, 3));
        assert_eq!(poll.ends_at_ms, Some(1_798_406_430_000 + 60_000));
        assert_eq!((poll.multi_choice, poll.extra_vote_cost), (true, Some(500)));
        assert!(poll_from_value(&push("ARCHIVED", 2)["data"]["poll"]).is_none());
    }

    #[test]
    fn a_queried_poll_carries_our_votes() {
        let poll = poll_from_value(&value(
            r#"{"id":"p","title":"t","status":"ACTIVE","startedAt":"2026-12-27T21:20:30Z","durationSeconds":60,
                "choices":[{"id":"a","title":"x","votes":{"total":5}}],"votes":{"total":5},
                "settings":{"multichoice":{"isEnabled":false},"communityPointsVotes":{"isEnabled":false,"cost":10}},
                "self":{"voter":{"choices":[{"pollChoice":{"id":"a"},"votes":{"total":2}}]}}}"#,
        ))
        .expect("a poll");
        assert_eq!((poll.total_votes, poll.choices[0].votes_total), (5, 5));
        assert_eq!((poll.multi_choice, poll.extra_vote_cost), (false, None));
        assert_eq!(poll.your_votes, [vote("a", 2)]);
    }

    #[test]
    fn a_vote_goes_out_only_at_the_price_shown() {
        let mut poll = poll_from_value(&push("ACTIVE", 2)["data"]["poll"]).expect("a poll");
        assert_eq!(check_vote(&poll, "c1", None), Ok(()));
        assert!(check_vote(&poll, "c1", Some(500)).is_err(), "it is free");
        assert!(check_vote(&poll, "c9", None).is_err());

        poll.your_votes = vec![vote("c1", 1)];
        assert!(check_vote(&poll, "c1", None).is_err());
        assert!(check_vote(&poll, "c1", Some(400)).is_err());
        assert_eq!(check_vote(&poll, "c2", Some(500)), Ok(()));
        poll.multi_choice = false;
        assert_eq!(check_vote(&poll, "c1", Some(500)), Ok(()));
        assert!(check_vote(&poll, "c2", Some(500)).is_err());
        poll.extra_vote_cost = None;
        assert!(check_vote(&poll, "c1", None).is_err());
        assert!(check_vote(&poll, "c1", Some(500)).is_err());

        poll.your_votes.clear();
        poll.active = false;
        assert!(check_vote(&poll, "c1", None).is_err());
    }

    #[test]
    fn a_vote_is_counted_or_says_why_not() {
        let answer = |text: &str| parse_vote(&value(text));
        assert_eq!(
            answer(
                r#"{"voteInPoll":{"voter":{"choices":[{"pollChoice":{"id":"c1"},"votes":{"total":1}}]},"error":null}}"#
            ),
            Ok(vec![vote("c1", 1)])
        );
        let refused = answer(r#"{"voteInPoll":{"voter":null,"error":{"code":"TOKENS_REQUIRED"}}}"#)
            .expect_err("refused");
        assert!(refused.voted_elsewhere);
        let odd =
            answer(r#"{"voteInPoll":{"voter":null,"error":{"code":"BALLOT_TOKEN_INVALID"}}}"#)
                .expect_err("refused");
        assert!(odd.reason.contains("BALLOT_TOKEN_INVALID"));
        assert!(answer(r#"{"voteInPoll":null}"#).is_err());
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn a_vote_shows_before_twitch_answers() {
        let mut app = crate::app::tests::app();
        app.chat.rooms.insert(7, Room::new(ChatRoomStatus::Joined));
        app.on_poll_event(7, &push("ACTIVE", 2));
        let epoch = app.watchpoints.epoch();
        let begin = |app: &mut App, id| {
            app.chat.rooms.get_mut(&7).expect("the room").voting = Some((id, "c1".to_owned()));
        };
        let shown = |app: &App| {
            let poll = app.chat.rooms[&7].shown_poll().expect("the poll");
            poll.your_votes
        };
        begin(&mut app, 1);
        app.on_poll_event(7, &push("ACTIVE", 3));
        assert_eq!(shown(&app), [vote("c1", 1)]);
        app.on_poll_voted(epoch, 7, "p1", 1, Ok(vec![vote("c1", 1)]));
        assert_eq!(shown(&app), [vote("c1", 1)]);

        begin(&mut app, 2);
        assert_eq!(shown(&app), [vote("c1", 2)]);
        app.on_poll_voted(epoch, 7, "p1", 2, Err("No.".to_owned().into()));
        assert_eq!(shown(&app), [vote("c1", 1)]);
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn our_votes_outlive_pushes_and_late_answers() {
        let mut app = crate::app::tests::app();
        app.chat.rooms.insert(7, Room::new(ChatRoomStatus::Joined));
        app.on_poll_event(7, &push("ACTIVE", 2));
        let epoch = app.watchpoints.epoch();
        app.on_poll_voted(epoch, 7, "p1", 1, Ok(vec![vote("c1", 1)]));
        app.on_poll_event(7, &push("ACTIVE", 4));
        app.on_poll_event(7, &push("ACTIVE", 3));
        let poll = |app: &App| app.chat.rooms[&7].poll.clone();
        let now = poll(&app).expect("the poll");
        assert_eq!((now.total_votes, now.your_votes.len()), (5, 1));

        // Asked before the vote, answered after it.
        app.on_chat_poll_snapshot(7, poll_from_value(&push("ACTIVE", 1)["data"]["poll"]));
        assert_eq!(poll(&app), Some(now));

        app.forget_poll_votes(7);
        assert_eq!(poll(&app).expect("the poll").your_votes, []);
        app.on_poll_event(7, &push("ARCHIVED", 5));
        assert_eq!(poll(&app), None);
    }
}
