//! A room's prediction, and betting on one.

use std::rc::Rc;

use siphon_shared::riffle::BetResult;
use siphon_shared::riffle::PredictionStatus;
use siphon_shared::riffle::PredictionView;
use siphon_shared::riffle::Response;
use siphon_shared::riffle::RpcError;
use siphon_shared::riffle::Update;
use siphon_shared::riffle::YourBet;
use sonic_rs::JsonContainerTrait as _;
use sonic_rs::JsonValueTrait as _;
use sonic_rs::json;

use super::change;
use super::room::Room;
use super::value::num_any;
use super::value::ts_any;
use super::value::user_id;
use crate::app::App;
use crate::app::JobDone;
use crate::query::Operation;
use crate::spending::Bet;
use crate::utils::NanoId;

const MAKE_PREDICTION: Operation = Operation::new(
    "MakePrediction",
    "b44682ecc88358817009f20e69d75081b1e58825bb40aa53d5dbadcc17c881d8",
);

impl App {
    /// The channel's prediction with the bets Twitch has yet to answer.
    pub(super) fn shown_prediction(&self, room: &Room) -> Option<PredictionView> {
        let mut prediction = room.prediction.clone()?;
        self.watchpoints.spending.put_bets_on(&mut prediction);
        Some(prediction)
    }

    pub(crate) fn publish_prediction(&self, channel: u64) {
        let room = self.chat.rooms.get(&channel);
        let prediction = room.and_then(|room| self.shown_prediction(room));
        self.bus.publish(Update::ChatPrediction {
            channel,
            prediction,
        });
        self.record_prediction(channel);
    }

    /// One Hermes prediction-channel payload: whole-object upsert, keeping
    /// the own bet the user topic merged in.
    pub(crate) fn on_prediction_event(&mut self, channel: u64, pubsub: &sonic_rs::Value) {
        let Some(mut view) = prediction_from_value(&pubsub["data"]["event"]) else {
            return;
        };
        if let Some(room) = self.chat.rooms.get_mut(&channel) {
            if let Some(existing) = &room.prediction
                && existing.id == view.id
            {
                view.your_bet.clone_from(&existing.your_bet);
            }
            room.prediction = Some(view);
            room.moved.prediction = true;
        }
        self.publish_prediction(channel);
    }

    /// One own-bet payload (`predictions-user-v1`): merge into the room's
    /// current prediction when it is the same event.
    pub(crate) fn on_prediction_user(&mut self, pubsub: &sonic_rs::Value) {
        use sonic_rs::JsonValueTrait as _;

        let prediction = &pubsub["data"]["prediction"];
        let Some(channel) = prediction["channel_id"]
            .as_str()
            .and_then(|text| text.parse::<u64>().ok())
            .or_else(|| prediction["channel_id"].as_u64())
        else {
            return;
        };
        let Some(event_id) = prediction["event_id"].as_str() else {
            return;
        };
        let result = &prediction["result"];
        let bet = YourBet {
            outcome_id: prediction["outcome_id"]
                .as_str()
                .unwrap_or_default()
                .to_owned(),
            points: prediction["points"].as_u64().unwrap_or(0),
            points_won: result["points_won"].as_u64(),
            result: result["type"].as_str().and_then(bet_result),
        };
        let changed = if let Some(room) = self.chat.rooms.get_mut(&channel)
            && room
                .prediction
                .as_ref()
                .is_some_and(|current| current.id == event_id)
        {
            if let Some(current) = room.prediction.as_mut() {
                current.your_bet = Some(bet);
            }
            self.watchpoints.spending.prediction_has_one(event_id);
            true
        } else {
            false
        };
        if changed {
            self.publish_prediction(channel);
        }
    }

    /// The prediction as the join query found it.
    pub(super) fn on_chat_prediction_found(
        &mut self,
        channel: u64,
        mut found: Option<PredictionView>,
    ) {
        let Some(room) = self.chat.rooms.get_mut(&channel) else {
            return;
        };
        let known = room.prediction.as_ref();
        // The query lists running predictions only, and a result stays up.
        let result_up = found.is_none()
            && known.is_some_and(|known| {
                matches!(
                    known.status,
                    PredictionStatus::Resolved | PredictionStatus::Canceled
                )
            });
        if room.moved.prediction || result_up {
            self.on_chat_prediction_snapshot(channel, found.map(Box::new));
            return;
        }
        if let (Some(found), Some(known)) = (&mut found, known)
            && found.id == known.id
            && found.your_bet.is_none()
        {
            found.your_bet.clone_from(&known.your_bet);
        }
        if room.prediction != found {
            room.prediction = found;
            self.publish_prediction(channel);
        }
    }

    /// A prediction snapshot landed: adopt it unless Hermes already moved
    /// a prediction into the room.
    fn on_chat_prediction_snapshot(
        &mut self,
        channel: u64,
        prediction: Option<Box<PredictionView>>,
    ) {
        let Some(prediction) = prediction else {
            return;
        };
        let changed = if let Some(room) = self.chat.rooms.get_mut(&channel) {
            match room.prediction.as_mut() {
                None => {
                    room.prediction = Some(*prediction);
                    true
                }
                // Post-bet refresh: Hermes carries the live totals, but the
                // snapshot is where `self.prediction` lives, so merge the
                // own bet into the same prediction.
                Some(existing) if existing.id == prediction.id => {
                    if prediction.your_bet.is_some() && existing.your_bet != prediction.your_bet {
                        existing.your_bet.clone_from(&prediction.your_bet);
                        true
                    } else {
                        false
                    }
                }
                Some(_) => false,
            }
        } else {
            false
        };
        if changed {
            self.publish_prediction(channel);
        }
    }

    /// Places a channel-points bet (`makePrediction` on the TV identity;
    /// live-probed 2026-12-15). The user topic confirms it afterwards.
    pub(crate) fn handle_prediction_bet(
        &mut self,
        channel: u64,
        prediction_id: &str,
        outcome_id: &str,
        points: u64,
    ) -> Result<Response, RpcError> {
        let auth = self.chat_mutation_auth()?;
        if points == 0 {
            return Err(RpcError::BadRequest(
                "bet must be over zero points".to_owned(),
            ));
        }
        let live = self
            .chat
            .rooms
            .get(&channel)
            .and_then(|room| room.prediction.as_ref())
            .is_some_and(|prediction| {
                prediction.id == prediction_id && prediction.status == PredictionStatus::Active
            });
        if !live {
            return Err(RpcError::BadRequest(
                "that prediction is not accepting bets".to_owned(),
            ));
        }
        let transaction = rand::random::<u128>();
        let transaction_id = format!("{}-{}", NanoId::random(), NanoId::random());
        let body = MAKE_PREDICTION.body(&json!({ "input": {
            "eventID": prediction_id,
            "outcomeID": outcome_id,
            "points": points,
            "transactionID": transaction_id,
        } }));
        let client = Rc::clone(&self.client);
        self.spawn_job(async move {
            let result = change(&client, &auth, "makePrediction", &body)
                .await
                .map_err(|error| bet_refusal(&error).map_or(error, str::to_owned));
            JobDone::ChatPredictionBetDone(channel, transaction, result)
        });
        let bet = Bet {
            prediction: prediction_id.to_owned(),
            outcome: outcome_id.to_owned(),
            points,
        };
        self.spend(channel, transaction, points, Some(bet));
        Ok(Response::Ack)
    }
}

/// Why Twitch did not take a bet, when it says.
fn bet_refusal(error: &str) -> Option<&'static str> {
    Some(match error.strip_prefix("makePrediction: ")? {
        "NOT_ENOUGH_POINTS" => "You don't have enough points.",
        "EVENT_NOT_ACTIVE" | "NOT_FOUND" => "This prediction is closed.",
        "MULTIPLE_OUTCOMES" => "You already bet on the other outcome.",
        "MUST_ACCEPT_TOS" => "Accept the prediction terms on Twitch's website first.",
        "REGION_LOCKED" => "Predictions are not available in your region.",
        "RATE_LIMITED" => "Too many bets. Try again in a moment.",
        _ => return None,
    })
}

fn prediction_status(text: &str) -> PredictionStatus {
    match text {
        "LOCKED" => PredictionStatus::Locked,
        "RESOLVE_PENDING" => PredictionStatus::ResolvePending,
        "RESOLVED" => PredictionStatus::Resolved,
        "CANCEL_PENDING" => PredictionStatus::CancelPending,
        "CANCELED" => PredictionStatus::Canceled,
        _ => PredictionStatus::Active,
    }
}

fn bet_result(text: &str) -> Option<BetResult> {
    match text {
        "WIN" => Some(BetResult::Won),
        "LOSE" => Some(BetResult::Lost),
        "REFUND" => Some(BetResult::Refunded),
        _ => None,
    }
}

const fn outcome_color(text: &str) -> siphon_shared::riffle::OutcomeColor {
    use siphon_shared::riffle::OutcomeColor;

    if text.eq_ignore_ascii_case("blue") {
        OutcomeColor::Blue
    } else if text.eq_ignore_ascii_case("pink") {
        OutcomeColor::Pink
    } else {
        OutcomeColor::Other
    }
}

/// Builds a prediction view from a Hermes event object (`snake_case`, the shape
/// captured live 2026-12-15) or a GQL one (`camelCase`). Only GQL says what we
/// bet; for a Hermes one the caller merges that in.
fn prediction_from_value(event: &sonic_rs::Value) -> Option<PredictionView> {
    use siphon_shared::riffle::PredictionOutcomeView;
    use siphon_shared::riffle::TopPredictor;

    let text = |value: &sonic_rs::Value| value.as_str().unwrap_or_default().to_owned();
    let started = ts_any(event, "created_at", "createdAt").unwrap_or(0);
    let window = num_any(
        event,
        &["prediction_window_seconds", "predictionWindowSeconds"],
    );
    let locks_at_ms = ts_any(event, "locked_at", "lockedAt").or_else(|| {
        (window > 0 && started > 0).then(|| started + i64::try_from(window).unwrap_or(0) * 1000)
    });
    let top_predictors = |outcome: &sonic_rs::Value| {
        let list = outcome["top_predictors"]
            .as_array()
            .or_else(|| outcome["topPredictors"].as_array());
        list.into_iter()
            .flat_map(|list| list.iter())
            .map(|predictor| TopPredictor {
                id: user_id(&predictor["user_id"]).or_else(|| user_id(&predictor["user"]["id"])),
                display_name: predictor["user_display_name"]
                    .as_str()
                    .or_else(|| predictor["user"]["displayName"].as_str())
                    .unwrap_or_default()
                    .to_owned(),
                points: predictor["points"].as_u64().unwrap_or(0),
                points_won: predictor["result"]["points_won"]
                    .as_u64()
                    .or_else(|| predictor["pointsWon"].as_u64()),
            })
            .collect()
    };
    let outcomes = event["outcomes"].as_array().map_or_else(Vec::new, |list| {
        list.iter()
            .filter_map(|outcome| {
                Some(PredictionOutcomeView {
                    id: outcome["id"].as_str()?.to_owned(),
                    title: text(&outcome["title"]),
                    color: outcome_color(outcome["color"].as_str().unwrap_or_default()),
                    points: num_any(outcome, &["total_points", "totalPoints"]),
                    users: num_any(outcome, &["total_users", "totalUsers"]),
                    top_predictors: top_predictors(outcome),
                })
            })
            .collect()
    });
    let bet = &event["self"]["prediction"];
    let your_bet = (!bet.is_null()).then(|| YourBet {
        outcome_id: text(&bet["outcome"]["id"]),
        points: bet["points"].as_u64().unwrap_or(0),
        points_won: bet["pointsWon"].as_u64(),
        result: bet["result"]
            .as_str()
            .or_else(|| bet["result"]["type"].as_str())
            .and_then(bet_result),
    });
    Some(PredictionView {
        id: event["id"].as_str()?.to_owned(),
        title: text(&event["title"]),
        status: prediction_status(event["status"].as_str().unwrap_or_default()),
        outcomes,
        winning_outcome_id: event["winning_outcome_id"]
            .as_str()
            .or_else(|| event["winningOutcome"]["id"].as_str())
            .map(str::to_owned),
        locks_at_ms,
        your_bet,
    })
}

/// The active (else locked) prediction of a GQL `channel`.
pub(super) fn prediction_from_channel(channel_value: &sonic_rs::Value) -> Option<PredictionView> {
    let node = channel_value["activePredictionEvents"]
        .as_array()
        .and_then(|list| list.first())
        .or_else(|| {
            channel_value["lockedPredictionEvents"]
                .as_array()
                .and_then(|list| list.first())
        })?;
    prediction_from_value(node)
}

#[cfg(test)]
mod tests {

    use std::num::NonZeroU64;

    use super::*;
    use crate::chat::tests::chatting;

    #[test]
    fn a_hermes_prediction_event_builds_the_card() {
        // Trimmed from the live capture on pooshy1k (2026-12-15), LOCKED.
        let event: sonic_rs::Value = sonic_rs::from_str(
            r#"{"id":"5215da76-edfc-4051-9873-35634bc62a84","channel_id":"906639435",
              "created_at":"2026-12-15T07:30:42.036186233Z","locked_at":"2026-12-15T07:35:42.163060805Z",
              "ended_at":null,"winning_outcome_id":null,"prediction_window_seconds":300,
              "status":"LOCKED","title":"test 2",
              "outcomes":[
                {"id":"8ead6df5-12c6-4fdd-ad3e-d1b6c1f66406","color":"BLUE","title":"yes","total_points":10,"total_users":1,
                 "top_predictors":[{"points":10,"result":{"type":"REFUND","points_won":null,"is_acknowledged":false},"user_display_name":"snyozeniken"}]},
                {"id":"918f3c03-0c2a-4d44-b0ae-d175c244201c","color":"PINK","title":"no","total_points":0,"total_users":0,"top_predictors":[]}
              ]}"#,
        )
        .expect("fixture");
        let view = prediction_from_value(&event).expect("prediction");
        assert_eq!(view.title, "test 2");
        assert_eq!(view.status, PredictionStatus::Locked);
        assert_eq!(view.outcomes.len(), 2);
        assert_eq!(
            view.outcomes[0].color,
            siphon_shared::riffle::OutcomeColor::Blue
        );
        assert_eq!(view.outcomes[0].points, 10);
        assert_eq!(view.outcomes[0].top_predictors.len(), 1);
        assert_eq!(
            view.outcomes[0].top_predictors[0].display_name,
            "snyozeniken"
        );
        assert!(view.locks_at_ms.is_some());
        assert!(view.your_bet.is_none(), "the user topic owns that merge");
    }

    #[cfg(not(miri))]
    #[test]
    fn a_bet_shows_before_twitch_answers() {
        compio::runtime::Runtime::new().unwrap().block_on(async {
            let (mut app, _server) = chatting().await;
            let raw = sonic_rs::json!({ "data": { "event": {
                "id": "p", "title": "?", "status": "ACTIVE", "outcomes": []
            } } });
            app.on_prediction_event(1, &raw);
            app.set_balance(1, 500);
            let shown = |app: &App| {
                let prediction = app.shown_prediction(&app.chat.rooms[&1]);
                let points = prediction
                    .and_then(|p| p.your_bet)
                    .map_or(0, |bet| bet.points);
                let balance = app.watchpoints.balance(1).expect("set");
                (points, app.watchpoints.spending.left(1, balance))
            };
            let bet = |points| {
                Some(Bet {
                    prediction: "p".to_owned(),
                    outcome: "yes".to_owned(),
                    points,
                })
            };
            app.spend(1, 1, 100, bet(100));
            app.spend(1, 2, 50, bet(50));
            assert_eq!(shown(&app), (150, 350));
            app.not_spent(2);
            assert_eq!(shown(&app), (100, 400));

            // Twitch's own word comes before its answer.
            app.on_prediction_user(&sonic_rs::json!({ "data": { "prediction": {
                "channel_id": "1", "event_id": "p", "outcome_id": "yes", "points": 100
            } } }));
            assert_eq!(shown(&app), (100, 400));
            app.spent(1, None);
            assert_eq!(shown(&app), (100, 400));

            app.spend(1, 3, 10, bet(10));
            app.spent(3, None);
            assert_eq!(shown(&app), (110, 390));
        });
    }

    #[test]
    fn a_gql_prediction_carries_our_bet() {
        let node: sonic_rs::Value = sonic_rs::from_str(
            r#"{"id":"p","title":"t","status":"ACTIVE","predictionWindowSeconds":60,
              "createdAt":"2026-12-15T07:30:42Z","winningOutcome":{"id":"a"},
              "outcomes":[{"id":"a","title":"yes","color":"BLUE","totalPoints":10,"totalUsers":1,
                "topPredictors":[{"points":10,"pointsWon":20,"user":{"id":"1","displayName":"Ann"}}]}],
              "self":{"prediction":{"points":5,"pointsWon":null,"result":null,"outcome":{"id":"a"}}}}"#,
        )
        .expect("fixture");
        let view = prediction_from_value(&node).expect("prediction");
        assert_eq!(view.winning_outcome_id.as_deref(), Some("a"));
        assert_eq!(view.outcomes[0].points, 10);
        let top = &view.outcomes[0].top_predictors[0];
        assert_eq!(
            (top.id, top.display_name.as_str(), top.points_won),
            (NonZeroU64::new(1), "Ann", Some(20))
        );
        let bet = view.your_bet.expect("our bet");
        assert_eq!((bet.outcome_id.as_str(), bet.points), ("a", 5));
    }
}
