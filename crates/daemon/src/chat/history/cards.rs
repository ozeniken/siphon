//! The cards over a chat in the database: predictions, polls, raids and hype
//! trains. The numbers here are part of the file format, as in `code.rs`.

use diesel::prelude::*;
use diesel::sqlite::SqliteConnection;
use siphon_shared::riffle::BetResult;
use siphon_shared::riffle::HypeTrainView;
use siphon_shared::riffle::MessageId;
use siphon_shared::riffle::OutcomeColor;
use siphon_shared::riffle::PollChoiceView;
use siphon_shared::riffle::PollView;
use siphon_shared::riffle::PollVote;
use siphon_shared::riffle::PredictionOutcomeView;
use siphon_shared::riffle::PredictionStatus;
use siphon_shared::riffle::PredictionView;
use siphon_shared::riffle::RaidView;
use siphon_shared::riffle::TopPredictor;
use siphon_shared::riffle::YourBet;

use super::code;
use super::code::Moment;
use super::replay::id;
use super::replay::user;
use super::schema::ballot;
use super::schema::ballot_shown;
use super::schema::ballot_state;
use super::schema::choice;
use super::schema::choice_count;
use super::schema::choice_leader;
use super::schema::choice_stake;
use super::schema::hype_train;
use super::schema::raid;
use super::write;
use super::write::Writer;
use super::write::int;

/// `ballot.kind`.
pub const PREDICTION: i64 = 0;
pub const POLL: i64 = 1;

/// `ballot_state.status` of a prediction, by its place here. A poll is active
/// (0) or not (1).
const STATUSES: [PredictionStatus; 6] = [
    PredictionStatus::Active,
    PredictionStatus::Locked,
    PredictionStatus::ResolvePending,
    PredictionStatus::Resolved,
    PredictionStatus::CancelPending,
    PredictionStatus::Canceled,
];

/// `choice_stake.result`, by its place here.
const RESULTS: [BetResult; 3] = [BetResult::Won, BetResult::Lost, BetResult::Refunded];

/// The place of a value in one of the lists above.
fn place<T: PartialEq>(list: &[T], value: &T) -> i64 {
    let place = list.iter().position(|known| known == value);
    place.and_then(|place| place.try_into().ok()).unwrap_or(-1)
}

fn read_place<T: Copy>(list: &[T], place: i64) -> QueryResult<T> {
    let place = usize::try_from(place).ok();
    place
        .and_then(|place| list.get(place).copied())
        .ok_or_else(|| code::unknown("state of a card"))
}

fn pack(id: &str) -> Vec<u8> {
    code::uuid(&MessageId::from_twitch(id)).0.to_vec()
}

fn unpack(uuid: &[u8]) -> QueryResult<String> {
    code::read_uuid(uuid, false).map(|id| id.to_string())
}

/// A prediction or a poll, which are stored alike.
pub struct Ballot {
    uuid: Vec<u8>,
    several: bool,
    vote_cost: Option<i64>,
    title: String,
    status: i64,
    ends: Option<i64>,
    total: i64,
    winner: Option<Vec<u8>>,
    choices: Vec<Choice>,
}

struct Choice {
    uuid: Vec<u8>,
    color: Option<i64>,
    title: String,
    points: i64,
    votes: i64,
    leaders: Vec<Leader>,
    stake: Stake,
}

/// Points, points won, who, and what they were called.
type Leader = (i64, Option<i64>, Option<i64>, String);

/// How much, points won, and the result.
type Stake = (Option<i64>, Option<i64>, Option<i64>);

impl From<&PredictionView> for Ballot {
    fn from(view: &PredictionView) -> Self {
        let bet = view.your_bet.as_ref();
        let choices = view.outcomes.iter().map(|outcome| Choice {
            uuid: pack(&outcome.id),
            color: match outcome.color {
                OutcomeColor::Blue => Some(0),
                OutcomeColor::Pink => Some(1),
                OutcomeColor::Other => None,
            },
            title: outcome.title.clone(),
            points: int(outcome.points),
            votes: int(outcome.users),
            leaders: outcome
                .top_predictors
                .iter()
                .map(|top| {
                    let won = top.points_won.map(int);
                    (
                        int(top.points),
                        won,
                        top.id.map(write::user),
                        top.display_name.clone(),
                    )
                })
                .collect(),
            stake: bet.filter(|bet| bet.outcome_id == outcome.id).map_or_else(
                Stake::default,
                |bet| {
                    let result = bet.result.map(|result| place(&RESULTS, &result));
                    (Some(int(bet.points)), bet.points_won.map(int), result)
                },
            ),
        });
        Self {
            uuid: pack(&view.id),
            several: false,
            vote_cost: None,
            title: view.title.clone(),
            status: place(&STATUSES, &view.status),
            ends: view.locks_at_ms,
            total: 0,
            winner: view.winning_outcome_id.as_deref().map(pack),
            choices: choices.collect(),
        }
    }
}

impl From<&PollView> for Ballot {
    fn from(view: &PollView) -> Self {
        let choices = view.choices.iter().map(|choice| {
            let mut own = view.your_votes.iter();
            let own = own.find(|vote| vote.choice_id == choice.id);
            Choice {
                uuid: pack(&choice.id),
                color: None,
                title: choice.title.clone(),
                points: 0,
                votes: int(choice.votes_total),
                leaders: Vec::new(),
                stake: (own.map(|vote| int(vote.votes)), None, None),
            }
        });
        Self {
            uuid: pack(&view.id),
            several: view.multi_choice,
            vote_cost: view.extra_vote_cost.map(int),
            title: view.title.clone(),
            status: i64::from(!view.active),
            ends: view.ends_at_ms,
            total: int(view.total_votes),
            winner: None,
            choices: choices.collect(),
        }
    }
}

impl Writer {
    /// Takes down what a room showed.
    pub fn close_cards(&mut self, at: Moment, room: i64) -> QueryResult<()> {
        diesel::update(ballot_shown::table)
            .filter(ballot_shown::room.eq(room))
            .filter(ballot_shown::until.is_null())
            .set(ballot_shown::until.eq(at.0))
            .execute(&mut self.db)?;
        self.end_raid(at, room)?;
        self.end_hype_train(at, room)
    }

    /// This is the room's prediction or poll from now on, or none is.
    pub fn ballot(
        &mut self,
        at: Moment,
        room: u64,
        kind: i64,
        now: Option<Ballot>,
    ) -> QueryResult<()> {
        let room = int(room);
        let shown: Option<i64> = ballot_shown::table
            .filter(ballot_shown::room.eq(room))
            .filter(ballot_shown::kind.eq(kind))
            .filter(ballot_shown::until.is_null())
            .select(ballot_shown::ballot)
            .first(&mut self.db)
            .optional()?;
        let id = match &now {
            Some(now) => Some(self.ballot_row(room, kind, now)?),
            None => None,
        };
        if shown != id {
            diesel::update(ballot_shown::table)
                .filter(ballot_shown::room.eq(room))
                .filter(ballot_shown::kind.eq(kind))
                .filter(ballot_shown::until.is_null())
                .set(ballot_shown::until.eq(at.0))
                .execute(&mut self.db)?;
            if let Some(id) = id {
                diesel::insert_into(ballot_shown::table)
                    .values((
                        ballot_shown::room.eq(room),
                        ballot_shown::kind.eq(kind),
                        ballot_shown::since.eq(at.0),
                        ballot_shown::ballot.eq(id),
                    ))
                    .execute(&mut self.db)?;
            }
        }
        match (id, now) {
            (Some(id), Some(now)) => self.ballot_state(at, id, now),
            _ => Ok(()),
        }
    }

    fn ballot_row(&mut self, room: i64, kind: i64, now: &Ballot) -> QueryResult<i64> {
        let known = ballot::table
            .filter(ballot::room.eq(room))
            .filter(ballot::uuid.eq(&now.uuid))
            .select(ballot::id)
            .first(&mut self.db)
            .optional()?;
        known.map_or_else(
            || {
                diesel::insert_into(ballot::table)
                    .values((
                        ballot::room.eq(room),
                        ballot::kind.eq(kind),
                        ballot::uuid.eq(&now.uuid),
                        ballot::several.eq(i64::from(now.several)),
                        ballot::vote_cost.eq(now.vote_cost),
                        ballot::title.eq(&now.title),
                    ))
                    .returning(ballot::id)
                    .get_result(&mut self.db)
            },
            Ok,
        )
    }

    /// Writes what changed about a prediction or a poll.
    fn ballot_state(&mut self, at: Moment, id: i64, now: Ballot) -> QueryResult<()> {
        type State = (i64, Option<i64>, i64, Option<i64>);

        let mut winner = None;
        for (position, choice) in (0_i64..).zip(now.choices) {
            let wins = now.winner.as_ref() == Some(&choice.uuid);
            let row = self.choice(at, id, position, choice)?;
            if wins {
                winner = Some(row);
            }
        }
        let state: State = (now.status, now.ends, now.total, winner);
        let before: Option<State> = ballot_state::table
            .filter(ballot_state::ballot.eq(id))
            .order(ballot_state::since.desc())
            .select((
                ballot_state::status,
                ballot_state::ends,
                ballot_state::total,
                ballot_state::winner,
            ))
            .first(&mut self.db)
            .optional()?;
        if before != Some(state) {
            diesel::insert_into(ballot_state::table)
                .values((
                    ballot_state::ballot.eq(id),
                    ballot_state::since.eq(at.0),
                    ballot_state::status.eq(state.0),
                    ballot_state::ends.eq(state.1),
                    ballot_state::total.eq(state.2),
                    ballot_state::winner.eq(state.3),
                ))
                .execute(&mut self.db)?;
        }
        Ok(())
    }

    /// Writes what changed about a choice, and returns its row.
    fn choice(&mut self, at: Moment, of: i64, position: i64, now: Choice) -> QueryResult<i64> {
        let known = choice::table
            .filter(choice::ballot.eq(of))
            .filter(choice::uuid.eq(&now.uuid))
            .select(choice::id)
            .first(&mut self.db)
            .optional()?;
        let id: i64 = match known {
            Some(id) => id,
            None => diesel::insert_into(choice::table)
                .values((
                    choice::ballot.eq(of),
                    choice::position.eq(position),
                    choice::uuid.eq(&now.uuid),
                    choice::color.eq(now.color),
                    choice::title.eq(&now.title),
                ))
                .returning(choice::id)
                .get_result(&mut self.db)?,
        };
        // The newest of each, so what is written down is what changed.
        let latest = Moment(i64::MAX);
        if count_at(&mut self.db, id, latest)? != (now.points, now.votes) {
            diesel::insert_into(choice_count::table)
                .values((
                    choice_count::choice.eq(id),
                    choice_count::since.eq(at.0),
                    choice_count::points.eq(now.points),
                    choice_count::votes.eq(now.votes),
                ))
                .execute(&mut self.db)?;
        }
        if leaders_at(&mut self.db, id, latest)? != now.leaders {
            for (position, (points, won, chatter, name)) in (0_i64..).zip(now.leaders) {
                diesel::insert_into(choice_leader::table)
                    .values((
                        choice_leader::choice.eq(id),
                        choice_leader::since.eq(at.0),
                        choice_leader::position.eq(position),
                        choice_leader::points.eq(points),
                        choice_leader::won.eq(won),
                        choice_leader::chatter.eq(chatter),
                        choice_leader::name.eq(name),
                    ))
                    .execute(&mut self.db)?;
            }
        }
        if stake_at(&mut self.db, id, latest)? != now.stake {
            diesel::insert_into(choice_stake::table)
                .values((
                    choice_stake::choice.eq(id),
                    choice_stake::since.eq(at.0),
                    choice_stake::amount.eq(now.stake.0),
                    choice_stake::won.eq(now.stake.1),
                    choice_stake::result.eq(now.stake.2),
                ))
                .execute(&mut self.db)?;
        }
        Ok(id)
    }

    fn end_raid(&mut self, at: Moment, room: i64) -> QueryResult<()> {
        diesel::update(raid::table)
            .filter(raid::room.eq(room))
            .filter(raid::until.is_null())
            .set(raid::until.eq(at.0))
            .execute(&mut self.db)
            .map(drop)
    }

    pub fn raid(&mut self, at: Moment, room: u64, now: Option<&RaidView>) -> QueryResult<()> {
        if raid_at(&mut self.db, room, self.last)?.as_ref() == now {
            return Ok(());
        }
        self.end_raid(at, int(room))?;
        let Some(now) = now else {
            return Ok(());
        };
        diesel::insert_into(raid::table)
            .values((
                raid::room.eq(int(room)),
                raid::since.eq(at.0),
                raid::target.eq(int(now.target)),
                raid::uuid.eq(pack(&now.id)),
                raid::viewers.eq(i64::from(now.viewers)),
                raid::goes.eq(now.goes_at_ms),
                raid::gone.eq(i64::from(now.gone)),
                raid::name.eq(&now.target_display_name),
            ))
            .execute(&mut self.db)
            .map(drop)
    }

    fn end_hype_train(&mut self, at: Moment, room: i64) -> QueryResult<()> {
        diesel::update(hype_train::table)
            .filter(hype_train::room.eq(room))
            .filter(hype_train::until.is_null())
            .set(hype_train::until.eq(at.0))
            .execute(&mut self.db)
            .map(drop)
    }

    pub fn hype_train(
        &mut self,
        at: Moment,
        room: u64,
        now: Option<&HypeTrainView>,
    ) -> QueryResult<()> {
        if hype_train_at(&mut self.db, room, self.last)?.as_ref() == now {
            return Ok(());
        }
        self.end_hype_train(at, int(room))?;
        let Some(now) = now else {
            return Ok(());
        };
        diesel::insert_into(hype_train::table)
            .values((
                hype_train::room.eq(int(room)),
                hype_train::since.eq(at.0),
                hype_train::level.eq(int(now.level)),
                hype_train::progress.eq(int(now.progress)),
                hype_train::goal.eq(int(now.goal)),
                hype_train::expires.eq(now.expires_at_ms),
                hype_train::golden.eq(i64::from(now.golden_kappa)),
            ))
            .execute(&mut self.db)
            .map(drop)
    }
}

/// The points on a choice, and the votes for it.
fn count_at(db: &mut SqliteConnection, of: i64, at: Moment) -> QueryResult<(i64, i64)> {
    choice_count::table
        .filter(choice_count::choice.eq(of))
        .filter(choice_count::since.le(at.0))
        .order(choice_count::since.desc())
        .select((choice_count::points, choice_count::votes))
        .first(db)
        .optional()
        .map(Option::unwrap_or_default)
}

fn leaders_at(db: &mut SqliteConnection, of: i64, at: Moment) -> QueryResult<Vec<Leader>> {
    let since: Option<i64> = choice_leader::table
        .filter(choice_leader::choice.eq(of))
        .filter(choice_leader::since.le(at.0))
        .select(diesel::dsl::max(choice_leader::since))
        .first(db)?;
    let Some(since) = since else {
        return Ok(Vec::new());
    };
    choice_leader::table
        .filter(choice_leader::choice.eq(of))
        .filter(choice_leader::since.eq(since))
        .order(choice_leader::position)
        .select((
            choice_leader::points,
            choice_leader::won,
            choice_leader::chatter,
            choice_leader::name,
        ))
        .load(db)
}

fn stake_at(db: &mut SqliteConnection, of: i64, at: Moment) -> QueryResult<Stake> {
    choice_stake::table
        .filter(choice_stake::choice.eq(of))
        .filter(choice_stake::since.le(at.0))
        .order(choice_stake::since.desc())
        .select((
            choice_stake::amount,
            choice_stake::won,
            choice_stake::result,
        ))
        .first(db)
        .optional()
        .map(Option::unwrap_or_default)
}

/// What a room showed of one kind.
fn ballot_at(
    db: &mut SqliteConnection,
    room: u64,
    kind: i64,
    at: Moment,
) -> QueryResult<Option<Ballot>> {
    type Row = (i64, Vec<u8>, i64, Option<i64>, String);

    let shown: Option<Row> = ballot_shown::table
        .inner_join(ballot::table)
        .filter(ballot_shown::room.eq(int(room)))
        .filter(ballot_shown::kind.eq(kind))
        .filter(ballot_shown::since.le(at.0))
        .filter(
            ballot_shown::until
                .is_null()
                .or(ballot_shown::until.gt(at.0)),
        )
        .select((
            ballot::id,
            ballot::uuid,
            ballot::several,
            ballot::vote_cost,
            ballot::title,
        ))
        .first(db)
        .optional()?;
    let Some((row, uuid, several, vote_cost, title)) = shown else {
        return Ok(None);
    };
    let (status, ends, total, winner): (i64, Option<i64>, i64, Option<i64>) = ballot_state::table
        .filter(ballot_state::ballot.eq(row))
        .filter(ballot_state::since.le(at.0))
        .order(ballot_state::since.desc())
        .select((
            ballot_state::status,
            ballot_state::ends,
            ballot_state::total,
            ballot_state::winner,
        ))
        .first(db)?;
    let rows: Vec<(i64, Vec<u8>, Option<i64>, String)> = choice::table
        .filter(choice::ballot.eq(row))
        .order(choice::position)
        .select((choice::id, choice::uuid, choice::color, choice::title))
        .load(db)?;
    let mut ballot = Ballot {
        uuid,
        several: several != 0,
        vote_cost,
        title,
        status,
        ends,
        total,
        winner: None,
        choices: Vec::with_capacity(rows.len()),
    };
    for (row, uuid, color, title) in rows {
        if winner == Some(row) {
            ballot.winner = Some(uuid.clone());
        }
        let (points, votes) = count_at(db, row, at)?;
        ballot.choices.push(Choice {
            uuid,
            color,
            title,
            points,
            votes,
            leaders: leaders_at(db, row, at)?,
            stake: stake_at(db, row, at)?,
        });
    }
    Ok(Some(ballot))
}

pub fn prediction_at(
    db: &mut SqliteConnection,
    room: u64,
    at: Moment,
) -> QueryResult<Option<PredictionView>> {
    let Some(ballot) = ballot_at(db, room, PREDICTION, at)? else {
        return Ok(None);
    };
    let mut your_bet = None;
    let mut outcomes = Vec::with_capacity(ballot.choices.len());
    for choice in ballot.choices {
        let outcome = PredictionOutcomeView {
            id: unpack(&choice.uuid)?,
            title: choice.title,
            color: match choice.color {
                Some(0) => OutcomeColor::Blue,
                Some(_) => OutcomeColor::Pink,
                None => OutcomeColor::Other,
            },
            points: id(choice.points),
            users: id(choice.votes),
            top_predictors: choice
                .leaders
                .into_iter()
                .map(|(points, won, chatter, display_name)| TopPredictor {
                    id: user(chatter),
                    display_name,
                    points: id(points),
                    points_won: won.map(id),
                })
                .collect(),
        };
        if let (Some(points), won, result) = choice.stake {
            your_bet = Some(YourBet {
                outcome_id: outcome.id.clone(),
                points: id(points),
                points_won: won.map(id),
                result: result
                    .map(|result| read_place(&RESULTS, result))
                    .transpose()?,
            });
        }
        outcomes.push(outcome);
    }
    Ok(Some(PredictionView {
        id: unpack(&ballot.uuid)?,
        title: ballot.title,
        status: read_place(&STATUSES, ballot.status)?,
        outcomes,
        winning_outcome_id: ballot.winner.as_deref().map(unpack).transpose()?,
        locks_at_ms: ballot.ends,
        your_bet,
    }))
}

pub fn poll_at(db: &mut SqliteConnection, room: u64, at: Moment) -> QueryResult<Option<PollView>> {
    let Some(ballot) = ballot_at(db, room, POLL, at)? else {
        return Ok(None);
    };
    let mut your_votes = Vec::new();
    let mut choices = Vec::with_capacity(ballot.choices.len());
    for choice in ballot.choices {
        let choice_id = unpack(&choice.uuid)?;
        if let (Some(votes), ..) = choice.stake {
            your_votes.push(PollVote {
                choice_id: choice_id.clone(),
                votes: id(votes),
            });
        }
        choices.push(PollChoiceView {
            id: choice_id,
            title: choice.title,
            votes_total: id(choice.votes),
        });
    }
    Ok(Some(PollView {
        id: unpack(&ballot.uuid)?,
        title: ballot.title,
        active: ballot.status == 0,
        choices,
        total_votes: id(ballot.total),
        ends_at_ms: ballot.ends,
        multi_choice: ballot.several,
        extra_vote_cost: ballot.vote_cost.map(id),
        your_votes,
    }))
}

pub fn raid_at(db: &mut SqliteConnection, room: u64, at: Moment) -> QueryResult<Option<RaidView>> {
    type Row = (i64, Vec<u8>, i64, i64, i64, String);

    let shown: Option<Row> = raid::table
        .filter(raid::room.eq(int(room)))
        .filter(raid::since.le(at.0))
        .filter(raid::until.is_null().or(raid::until.gt(at.0)))
        .select((
            raid::target,
            raid::uuid,
            raid::viewers,
            raid::goes,
            raid::gone,
            raid::name,
        ))
        .first(db)
        .optional()?;
    shown
        .map(
            |(target, uuid, viewers, goes_at_ms, gone, target_display_name)| {
                Ok(RaidView {
                    id: unpack(&uuid)?,
                    target: id(target),
                    target_display_name,
                    viewers: viewers.try_into().unwrap_or(u32::MAX),
                    goes_at_ms,
                    gone: gone != 0,
                })
            },
        )
        .transpose()
}

pub fn hype_train_at(
    db: &mut SqliteConnection,
    room: u64,
    at: Moment,
) -> QueryResult<Option<HypeTrainView>> {
    let shown: Option<(i64, i64, i64, i64, i64)> = hype_train::table
        .filter(hype_train::room.eq(int(room)))
        .filter(hype_train::since.le(at.0))
        .filter(hype_train::until.is_null().or(hype_train::until.gt(at.0)))
        .select((
            hype_train::level,
            hype_train::progress,
            hype_train::goal,
            hype_train::expires,
            hype_train::golden,
        ))
        .first(db)
        .optional()?;
    Ok(shown.map(
        |(level, progress, goal, expires_at_ms, golden)| HypeTrainView {
            level: id(level),
            progress: id(progress),
            goal: id(goal),
            expires_at_ms,
            golden_kappa: golden != 0,
        },
    ))
}
