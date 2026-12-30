//! Channel points that are spent, as far as the user is concerned, before
//! Twitch has said so: redemptions, messages sent with a reward, and bets.
//!
//! What Twitch last said stays as it is. What is on its way is taken off the
//! balance, and put on the prediction, only where they are shown, so a refusal
//! has nothing to undo.

use siphon_shared::riffle::PredictionView;
use siphon_shared::riffle::YourBet;

use crate::app::App;

#[derive(Debug, Default)]
pub struct Spending(Vec<Spent>);

#[derive(Debug)]
struct Spent {
    /// The transaction ID Twitch knows it by.
    id: u128,
    channel: u64,
    /// Zero once Twitch's balance has them.
    points: u64,
    /// `None` once Twitch's prediction has it.
    bet: Option<Bet>,
}

#[derive(Debug, Clone)]
pub struct Bet {
    pub prediction: String,
    pub outcome: String,
    pub points: u64,
}

impl Bet {
    fn put_on(self, prediction: &mut PredictionView) {
        if prediction.id != self.prediction {
            return;
        }
        // Twitch takes bets on one outcome only, and adds them up.
        let before = prediction.your_bet.as_ref();
        let before = before.filter(|bet| bet.outcome_id == self.outcome);
        prediction.your_bet = Some(YourBet {
            points: self.points + before.map_or(0, |bet| bet.points),
            outcome_id: self.outcome,
            points_won: None,
            result: None,
        });
    }
}

impl Spending {
    pub fn left(&self, channel: u64, balance: u64) -> u64 {
        let spent = self.0.iter().filter(|spent| spent.channel == channel);
        balance.saturating_sub(spent.map(|spent| spent.points).sum())
    }

    pub fn put_bets_on(&self, prediction: &mut PredictionView) {
        for bet in self.0.iter().filter_map(|spent| spent.bet.clone()) {
            bet.put_on(prediction);
        }
    }

    /// Twitch sent a balance with the oldest of these taken off it.
    pub fn balance_has_one(&mut self, channel: u64) {
        let mut all = self.0.iter_mut();
        if let Some(spent) = all.find(|spent| spent.channel == channel && spent.points > 0) {
            spent.points = 0;
        }
    }

    /// Twitch sent the account's bet with the oldest of these in it.
    pub fn prediction_has_one(&mut self, prediction: &str) {
        let bets = self.0.iter_mut().map(|spent| &mut spent.bet);
        for bet in bets {
            if bet.as_ref().is_some_and(|bet| bet.prediction == prediction) {
                *bet = None;
                return;
            }
        }
    }

    fn take(&mut self, id: u128) -> Option<Spent> {
        let at = self.0.iter().position(|spent| spent.id == id)?;
        Some(self.0.remove(at))
    }
}

impl App {
    /// Shows these points as spent until [`Self::spent`] or [`Self::not_spent`].
    pub(crate) fn spend(&mut self, channel: u64, id: u128, points: u64, bet: Option<Bet>) {
        let is_bet = bet.is_some();
        self.watchpoints.spending.0.push(Spent {
            id,
            channel,
            points,
            bet,
        });
        self.sync_points_detail(channel);
        if is_bet {
            self.publish_prediction(channel);
        }
    }

    /// Twitch took them, and this is the balance when it said.
    pub(crate) fn spent(&mut self, id: u128, balance: Option<u64>) {
        let Some(spent) = self.watchpoints.spending.take(id) else {
            return;
        };
        let known = self.watchpoints.balance(spent.channel);
        if let Some(left) = balance.or_else(|| Some(known?.saturating_sub(spent.points))) {
            self.set_balance(spent.channel, left);
        }
        self.sync_points_detail(spent.channel);
        if let Some(bet) = spent.bet {
            let room = self.chat.rooms.get_mut(&spent.channel);
            if let Some(prediction) = room.and_then(|room| room.prediction.as_mut()) {
                bet.put_on(prediction);
            }
            self.publish_prediction(spent.channel);
        }
    }

    /// Twitch did not take them, or nobody knows.
    pub(crate) fn not_spent(&mut self, id: u128) {
        let Some(spent) = self.watchpoints.spending.take(id) else {
            return;
        };
        self.sync_points_detail(spent.channel);
        if spent.bet.is_some() {
            self.publish_prediction(spent.channel);
        }
    }
}

#[cfg(test)]
mod tests {
    use siphon_shared::riffle::PredictionStatus;

    use super::*;

    fn bet(outcome: &str, points: u64) -> Bet {
        Bet {
            prediction: "p".to_owned(),
            outcome: outcome.to_owned(),
            points,
        }
    }

    fn spending(all: &[(u128, u64, u64)]) -> Spending {
        let spent = |&(id, channel, points): &(u128, u64, u64)| Spent {
            id,
            channel,
            points,
            bet: Some(bet("yes", points)),
        };
        Spending(all.iter().map(spent).collect())
    }

    fn prediction(your_bet: Option<YourBet>) -> PredictionView {
        PredictionView {
            id: "p".to_owned(),
            title: String::new(),
            status: PredictionStatus::Active,
            outcomes: Vec::new(),
            winning_outcome_id: None,
            locks_at_ms: None,
            your_bet,
        }
    }

    #[test]
    fn points_on_their_way_are_off_the_balance_once() {
        let mut spending = spending(&[(1, 7, 100), (2, 7, 30), (3, 8, 5)]);
        assert_eq!(spending.left(7, 1000), 870);
        assert_eq!(spending.left(7, 50), 0);
        spending.balance_has_one(7);
        assert_eq!(spending.left(7, 900), 870);
        assert!(spending.take(1).is_some());
        assert!(spending.take(1).is_none());
        assert_eq!(spending.left(7, 900), 870);
        assert_eq!(spending.left(8, 10), 5);
    }

    #[test]
    fn a_bet_on_its_way_adds_to_the_one_twitch_knows() {
        let known = YourBet {
            outcome_id: "yes".to_owned(),
            points: 50,
            points_won: None,
            result: None,
        };
        let mut spending = spending(&[(1, 7, 100), (2, 7, 30)]);
        let mut shown = prediction(Some(known.clone()));
        spending.put_bets_on(&mut shown);
        assert_eq!(shown.your_bet.map(|bet| bet.points), Some(180));

        spending.prediction_has_one("another");
        spending.prediction_has_one("p");
        assert!(spending.take(2).is_some());
        let mut shown = prediction(Some(known.clone()));
        spending.put_bets_on(&mut shown);
        assert_eq!(shown.your_bet, Some(known));
    }
}
