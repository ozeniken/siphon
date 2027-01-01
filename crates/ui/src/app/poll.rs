//! The poll under the bar above the chat: its choices, and a vote for one.

use std::rc::Rc;

use siphon_shared::riffle::PollView;
use siphon_shared::riffle::Request;
use zgui::prelude::*;
use zgui::reactive::LocalStorage;
use zgui::reactive::RwSignal;
use zgui::reactive::Signal;
use zgui::reactive::StoredValue;

use super::ViewState;
use super::chat::ActiveRoom;
use super::chat::format_balance;
use super::chat_cards::percent;
use crate::riffle::UiState;

/// What the button under the choices does now.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Ballot {
    label: String,
    /// The choice it votes for, and what that costs. `None` while it can't.
    vote: Option<(String, Option<u64>)>,
}

/// `None` when there is no vote left to give.
fn ballot(
    poll: &PollView,
    picked: Option<&str>,
    signed_in: bool,
    balance: Option<u64>,
) -> Option<Ballot> {
    let blocked = |label: String| Some(Ballot { label, vote: None });
    if !poll.active {
        return None;
    }
    if !signed_in {
        return blocked("Sign in to vote".to_owned());
    }
    let cost = if poll.your_votes.is_empty() {
        None
    } else {
        Some(poll.extra_vote_cost?)
    };
    if let (Some(cost), Some(balance)) = (cost, balance)
        && balance < cost
    {
        let short = format_balance(cost - balance);
        return blocked(format!("{short} points short of another vote"));
    }
    Some(Ballot {
        label: cost.map_or_else(
            || "Vote".to_owned(),
            |cost| format!("Vote again for {} points", format_balance(cost)),
        ),
        vote: picked
            .filter(|choice| poll.can_vote_for(choice))
            .map(|choice| (choice.to_owned(), cost)),
    })
}

/// How many votes a choice has, and its share of them all.
fn tally(votes: u64, total: u64) -> String {
    let unit = if votes == 1 { "vote" } else { "votes" };
    format!(
        "{} {unit} · {}%",
        format_balance(votes),
        percent(votes, total)
    )
}

#[component]
#[allow(clippy::needless_pass_by_value, clippy::redundant_clone)]
pub(super) fn ChatPoll(state: UiState, view: ViewState, room: ActiveRoom) -> impl IntoView {
    let pick = view.wall.room.poll_pick;
    let intents = Rc::clone(&view.intents);
    let auth = state.auth;
    let channels = state.channels;
    let poll = Signal::derive_local(move || room.with(|room| room.poll.clone()).flatten());
    let choice_ids = Signal::derive_local(move || {
        poll.get().map_or_else(Vec::new, |poll| {
            poll.choices.into_iter().map(|choice| choice.id).collect()
        })
    });
    let balance = Signal::derive_local(move || {
        let id = room.with(|room| room.channel)?;
        channels
            .get()
            .iter()
            .find(|row| row.with(|channel| channel.id) == id)?
            .with(|channel| channel.points.and_then(|points| points.balance))
    });
    let ballot = Signal::derive_local(move || {
        let poll = poll.get()?;
        let picked = pick
            .get()
            .filter(|(of, _)| *of == poll.id)
            .map(|(_, choice)| choice);
        ballot(
            &poll,
            picked.as_deref(),
            auth.with(|auth| auth.account.is_some()),
            balance.get(),
        )
    });
    let vote = move |_: &mut EventCx<'_, events::Click>| {
        let (Some(channel), Some(poll), Some(ballot)) = (
            room.with_untracked(|room| room.channel),
            poll.get_untracked(),
            ballot.get_untracked(),
        ) else {
            return;
        };
        if let Some((choice_id, points)) = ballot.vote {
            intents.send(Request::PollVote {
                channel,
                poll_id: poll.id,
                choice_id,
                points,
            });
            pick.set(None);
        }
    };

    view! {
        column(class = "chat-poll") {
            for choice_id in move || choice_ids.get(), key = |id: &String| id.clone() {
                PollChoice(poll = poll, pick = pick, choice_id = choice_id.clone())
            }
            if move || ballot.get().is_some() {
                row(class = "poll-actions") {
                    control(
                        class = "chat-send",
                        class:disabled = move || ballot.get().is_none_or(|ballot| ballot.vote.is_none()),
                        tabindex = Focus::Sequential,
                        a11y:label = move || ballot.get().map_or_else(String::new, |ballot| ballot.label),
                        on:click = vote.clone()
                    ) {{move || ballot.get().map_or_else(String::new, |ballot| ballot.label)}}
                }
            }
        }
    }
}

#[component]
#[allow(clippy::needless_pass_by_value, clippy::redundant_clone)]
fn PollChoice(
    poll: Signal<Option<PollView>, LocalStorage>,
    pick: RwSignal<Option<(String, String)>, LocalStorage>,
    choice_id: String,
) -> impl IntoView {
    let choice_id = StoredValue::new_local(choice_id);
    let choice = Signal::derive_local(move || {
        let poll = poll.get()?;
        let id = choice_id.get_value();
        poll.choices.into_iter().find(|choice| choice.id == id)
    });
    let title =
        Signal::derive_local(move || choice.get().map_or_else(String::new, |choice| choice.title));
    let total = Signal::derive_local(move || poll.get().map_or(0, |poll| poll.total_votes));
    let open = Signal::derive_local(move || {
        poll.get()
            .is_some_and(|poll| choice_id.with_value(|id| poll.can_vote_for(id)))
    });
    let picked = Signal::derive_local(move || {
        open.get()
            && pick.with(|pick| {
                pick.as_ref()
                    .is_some_and(|(_, choice)| choice_id.with_value(|id| id == choice))
            })
    });
    let yours = Signal::derive_local(move || {
        let poll = poll.get()?;
        let id = choice_id.get_value();
        let vote = poll
            .your_votes
            .into_iter()
            .find(|vote| vote.choice_id == id)?;
        Some(match vote.votes {
            1 => "Voted".to_owned(),
            votes => format!("Voted {votes}×"),
        })
    });
    let won = Signal::derive_local(move || {
        poll.get().is_some_and(|poll| {
            let most = poll.choices.iter().map(|choice| choice.votes_total).max();
            !poll.active
                && poll.total_votes > 0
                && choice.get().map(|choice| choice.votes_total) == most
        })
    });

    view! {
        control(
            class = "chat-outcome poll-choice",
            class:picked = move || picked.get(),
            class:open = move || open.get(),
            class:winner = move || won.get(),
            tabindex = Focus::Sequential,
            a11y:label = move || title.get(),
            on:click = move |_| {
                if open.get_untracked()
                    && let Some(poll) = poll.get_untracked()
                {
                    pick.set(Some((poll.id, choice_id.get_value())));
                }
            }
        ) {
            row(class = "outcome-head") {
                text(class = "poll-title") {{move || title.get()}}
                if move || yours.get().is_some() {
                    text(class = "poll-yours") {{move || yours.get().unwrap_or_default()}}
                }
                text(class = "outcome-stats") {{move || {
                    choice.get().map_or_else(String::new, |choice| tally(choice.votes_total, total.get()))
                }}}
            }
            box(class = "outcome-track") {
                box(
                    class = "outcome-fill",
                    style:width = move || Some(format!(
                        "{}%",
                        choice.get().map_or(0, |choice| percent(choice.votes_total, total.get()))
                    ))
                ) {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use siphon_shared::riffle::PollChoiceView;
    use siphon_shared::riffle::PollVote;

    use super::*;

    fn poll() -> PollView {
        PollView {
            id: "p".to_owned(),
            title: "Which?".to_owned(),
            active: true,
            choices: ["a", "b"]
                .map(|id| PollChoiceView {
                    id: id.to_owned(),
                    title: id.to_owned(),
                    votes_total: 1,
                })
                .into(),
            total_votes: 2,
            ends_at_ms: None,
            multi_choice: false,
            extra_vote_cost: Some(500),
            your_votes: Vec::new(),
        }
    }

    #[test]
    fn the_first_vote_is_free_and_the_next_names_its_price() {
        let mut poll = poll();
        let first = ballot(&poll, Some("a"), true, Some(0)).expect("a ballot");
        assert_eq!(first.vote, Some(("a".to_owned(), None)));
        assert_eq!(ballot(&poll, None, true, None).expect("one").vote, None);
        assert_eq!(
            ballot(&poll, Some("a"), false, None).expect("one").vote,
            None
        );

        poll.your_votes = vec![PollVote {
            choice_id: "a".to_owned(),
            votes: 1,
        }];
        let again = ballot(&poll, Some("a"), true, Some(500)).expect("a ballot");
        assert_eq!(again.vote, Some(("a".to_owned(), Some(500))));
        assert!(again.label.contains("500"));
        let short = ballot(&poll, Some("a"), true, Some(499)).expect("a ballot");
        assert_eq!(short.vote, None);
        // One choice only.
        let other = ballot(&poll, Some("b"), true, Some(500)).expect("a ballot");
        assert_eq!(other.vote, None);

        poll.extra_vote_cost = None;
        assert_eq!(ballot(&poll, Some("a"), true, None), None);
        poll.your_votes.clear();
        poll.active = false;
        assert_eq!(ballot(&poll, Some("a"), true, None), None);
    }
}
