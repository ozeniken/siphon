//! The cards above a chat: the pinned message and the prediction.

use std::rc::Rc;

use siphon_shared::riffle::BetResult;
use siphon_shared::riffle::ChatMessageView;
use siphon_shared::riffle::Request;
use zgui::prelude::*;
use zgui::reactive::LocalStorage;
use zgui::reactive::Memo;
use zgui::reactive::RenderEffect;
use zgui::reactive::RwSignal;
use zgui::reactive::Signal;
use zgui::reactive::StoredValue;
use zgui_ui::prelude::*;

use super::ViewState;
use super::chat::ActiveRoom;
use super::chat_text::ChatSegmentsProps;
use super::icons::ICON_CHEVRON_DOWN;
use super::icons::ICON_CHEVRON_LEFT;
use super::icons::ICON_CHEVRON_RIGHT;
use super::icons::ICON_CHEVRON_UP;
use super::poll::ChatPollProps;
use super::raid::ChatRaidProps;
use crate::highlights::Card;
use crate::highlights::current;
use crate::highlights::neighbour;
use crate::riffle::UiState;
use crate::shared::Shared;

/// `part` of `total` in whole percent.
pub(super) fn percent(part: u64, total: u64) -> u32 {
    part.checked_mul(100)
        .and_then(|scaled| scaled.checked_div(total))
        .and_then(|percent| u32::try_from(percent).ok())
        .unwrap_or(0)
}

#[component]
#[allow(clippy::needless_pass_by_value, clippy::redundant_clone)]
fn ChatPinCard(
    state: UiState,
    view: ViewState,
    room: ActiveRoom,
    account_id: Signal<Option<u64>, LocalStorage>,
) -> impl IntoView {
    let hidden_pin = view.wall.room.hidden_pin;
    let pinned = Memo::new(move |_| {
        room.with(|room| {
            let pinned = room.pinned.as_ref()?;
            let hidden = hidden_pin.with(|hidden| hidden.as_ref() == Some(&pinned.message.id));
            (!hidden).then(|| pinned.message.clone())
        })
        .flatten()
    });
    // A new card for each change: the body draws the message's pieces once.
    let shown = move || {
        pinned
            .get()
            .map(Shared::new)
            .into_iter()
            .collect::<Vec<_>>()
    };

    view! {
        for _pin in shown, key = |pin: &Shared<ChatMessageView>| pin.clone() {
            ChatPinCardBody(state = state.clone(), view = view.clone(), room = room, account_id = account_id)
        }
    }
}

#[component]
#[allow(clippy::needless_pass_by_value, clippy::redundant_clone)]
fn ChatPinCardBody(
    state: UiState,
    view: ViewState,
    room: ActiveRoom,
    account_id: Signal<Option<u64>, LocalStorage>,
) -> impl IntoView {
    let hidden_pin = view.wall.room.hidden_pin;
    let intents = Rc::clone(&view.intents);
    let pinned = Signal::derive_local(move || room.with(|room| room.pinned.clone()).flatten());
    let can_pin = Signal::derive_local(move || {
        let account = account_id.get();
        room.with(|room| room.own_mod || account == Some(room.channel)) == Some(true)
    });
    let segments = Signal::derive_local({
        move || {
            pinned
                .get()
                .map_or_else(Vec::new, |pinned| pinned.message.segments)
        }
    });
    let images = state.pictures;
    view! {
        column(class = "chat-pin-card") {
            row(class = "pin-body") {
                text(class = "pin-sender") {{move || pinned.get().map_or_else(String::new, |pinned| {
                    pinned.message.sender.display_name.clone()
                })}}
                ChatSegments(segments = segments, images = images, names = None)
            }
            row(class = "pin-head") {
                if move || can_pin.get() {
                    control(
                        class = "card-btn",
                        tabindex = Focus::Sequential,
                        a11y:label = "Unpin",
                        on:click = {
                            let intents = Rc::clone(&intents);
                            move |_| {
                                if let Some(channel) = room.with_untracked(|room| room.channel) {
                                    intents.send(Request::ChatUnpin { channel });
                                }
                            }
                        }
                    ) {"Unpin"}
                    control(
                        class = "card-btn",
                        tabindex = Focus::Sequential,
                        a11y:label = "Pin for 15 minutes",
                        on:click = {
                            let intents = Rc::clone(&intents);
                            move |_| {
                                if let Some(channel) = room.with_untracked(|room| room.channel) {
                                    intents.send(Request::ChatPinSetDuration {
                                        channel,
                                        duration_secs: Some(900),
                                    });
                                }
                            }
                        }
                    ) {"15m"}
                }
                control(
                    class = "card-btn",
                    tabindex = Focus::Sequential,
                    a11y:label = "Dismiss pinned message",
                    on:click = move |_| hidden_pin.set(pinned.get_untracked().map(|pinned| pinned.message.id))
                ) {"Dismiss"}
            }
        }
    }
}

#[component]
#[allow(clippy::needless_pass_by_value, clippy::redundant_clone)]
fn ChatPredictionCard(state: UiState, view: ViewState, room: ActiveRoom) -> impl IntoView {
    let prediction =
        Signal::derive_local(move || room.with(|room| room.prediction.clone()).flatten());
    let signed_in = Signal::derive_local({
        let auth = state.auth;
        move || auth.with(|auth| auth.account.is_some())
    });
    let body_state = state.clone();
    let body_view = view.clone();

    view! {
        if move || prediction.get().is_some() {
            ChatPredictionCardBody(
                state = body_state.clone(),
                view = body_view.clone(),
                room = room,
                signed_in = signed_in
            )
        }
    }
}

#[component]
#[allow(clippy::needless_pass_by_value, clippy::redundant_clone)]
fn ChatPredictionCardBody(
    state: UiState,
    view: ViewState,
    room: ActiveRoom,
    signed_in: Signal<bool, LocalStorage>,
) -> impl IntoView {
    let wall = view.wall.clone();
    let bet_outcome_sig = wall.room.bet_outcome;
    let prediction =
        Signal::derive_local(move || room.with(|room| room.prediction.clone()).flatten());
    let outcome_ids = Signal::derive_local({
        move || {
            prediction.get().map_or_else(Vec::new, |prediction| {
                prediction
                    .outcomes
                    .iter()
                    .map(|outcome| outcome.id.clone())
                    .collect()
            })
        }
    });
    let row_view = view.clone();
    let bet_state = state.clone();
    let bet_view = view.clone();

    view! {
        column(class = "chat-prediction") {
            if move || !signed_in.get()
                && prediction.get().is_some_and(|prediction| {
                    prediction.status == siphon_shared::riffle::PredictionStatus::Active
                })
            {
                text(class = "bet-balance") {"Sign in to bet"}
            }
            for outcome_id in move || outcome_ids.get(), key = |id: &String| id.clone() {
                ChatOutcomeRow(
                    view = row_view.clone(),
                    room = room,
                    outcome_id = outcome_id.clone(),
                    signed_in = signed_in
                )
            }
            if move || prediction.get().is_some_and(|prediction| prediction.your_bet.is_some()) {
                text(class = "your-bet") {{move || {
                    let Some(prediction) = prediction.get() else {
                        return String::new();
                    };
                    let Some(bet) = &prediction.your_bet else {
                        return String::new();
                    };
                    let title = prediction.outcomes.iter().find(|outcome| outcome.id == bet.outcome_id).map_or_else(|| "?".to_owned(), |outcome| outcome.title.clone());
                    let outcome_text = match (&bet.result, bet.points_won) {
                        (Some(BetResult::Won), Some(won)) => format!(" · won {won}"),
                        (Some(BetResult::Won), None) => " · won".to_owned(),
                        (Some(BetResult::Lost), _) => " · lost".to_owned(),
                        (Some(BetResult::Refunded), _) => " · refunded".to_owned(),
                        (None, _) => String::new(),
                    };
                    format!("Your pick: {title} · {} pts{outcome_text}", bet.points)
                }}}
            }
            if move || bet_outcome_sig.get().is_some_and(|(chosen, _)| {
                prediction.get().is_some_and(|prediction| {
                    prediction.id == chosen
                        && prediction.status == siphon_shared::riffle::PredictionStatus::Active
                })
            }) {
                ChatBetForm(state = bet_state.clone(), view = bet_view.clone(), room = room)
            }
        }
    }
}

#[component]
#[allow(clippy::needless_pass_by_value, clippy::redundant_clone)]
fn ChatBetForm(state: UiState, view: ViewState, room: ActiveRoom) -> impl IntoView {
    let wall = view.wall.clone();
    let intents = Rc::clone(&view.intents);
    // The points of the channel whose prediction this is.
    let channels = state.channels;
    let balance = Signal::derive_local(move || {
        let id = room.with(|room| room.channel)?;
        channels
            .get()
            .iter()
            .find(|row| row.with(|channel| channel.id) == id)?
            .with(|channel| channel.points?.balance)
    });
    let bet_amount_sig = wall.room.bet_amount;
    let place = {
        let wall = wall.clone();
        move |_: &mut EventCx<'_, events::Click>| {
            let Some((prediction_id, outcome_id)) = wall.room.bet_outcome.get_untracked() else {
                return;
            };
            let Some(channel) = room.with_untracked(|room| room.channel) else {
                return;
            };
            let Ok(points) = wall.room.bet_amount.get_untracked().trim().parse::<u64>() else {
                return;
            };
            state.clear_chat_notice(channel);
            intents.send(Request::PredictionPlaceBet {
                channel,
                prediction_id,
                outcome_id,
                points,
            });
            wall.room.bet_outcome.set(None);
            wall.room.bet_amount.set(String::new());
        }
    };

    view! {
        row(class = "bet-form") {
            Input(
                value = bet_amount_sig,
                placeholder = "Points",
                class = "bet-amount"
            )
            for amount in move || ["10", "100", "1000"].into_iter().collect::<Vec<_>>(), key = |amount: &&str| *amount {
                control(
                    class = "card-btn",
                    tabindex = Focus::Sequential,
                    a11y:label = move || format!("Bet {amount} points"),
                    on:click = move |_| bet_amount_sig.set(amount.to_owned())
                ) {{(*amount).to_owned()}}
            }
            control(
                class = "chat-send",
                tabindex = Focus::Sequential,
                a11y:label = "Place bet",
                on:click = place
            ) {"Bet"}
            text(class = "bet-balance") {{move || balance.get().map_or_else(String::new, |balance| format!("of {balance}"))}}
        }
    }
}

#[component]
#[allow(clippy::needless_pass_by_value, clippy::redundant_clone)]
fn ChatOutcomeRow(
    view: ViewState,
    room: ActiveRoom,
    outcome_id: String,
    signed_in: Signal<bool, LocalStorage>,
) -> impl IntoView {
    let wall = view.wall.clone();
    let outcome = Signal::derive_local({
        let outcome_id = outcome_id.clone();
        move || {
            room.with(|room| room.prediction.clone())
                .flatten()
                .and_then(|prediction| {
                    prediction
                        .outcomes
                        .into_iter()
                        .find(|outcome| outcome.id == outcome_id)
                })
        }
    });
    let totals = Signal::derive_local({
        let outcome_id = outcome_id.clone();
        move || {
            let prediction = room.with(|room| room.prediction.clone()).flatten()?;
            let total: u64 = prediction
                .outcomes
                .iter()
                .map(|outcome| outcome.points)
                .sum();
            let outcome = prediction
                .outcomes
                .iter()
                .find(|outcome| outcome.id == outcome_id)?;
            let pct = percent(outcome.points, total);
            Some((outcome.points, outcome.users, pct))
        }
    });
    let picked = Signal::derive_local({
        let outcome_id = outcome_id.clone();
        move || {
            room.with(|room| room.prediction.clone())
                .flatten()
                .and_then(|prediction| prediction.your_bet)
                .is_some_and(|bet| bet.outcome_id == outcome_id)
        }
    });
    let pick = {
        let wall = wall.clone();
        let outcome_id = outcome_id.clone();
        move |_: &mut EventCx<'_, events::Click>| {
            use siphon_shared::riffle::PredictionStatus;
            if !signed_in.get_untracked() {
                return;
            }
            if let Some(prediction) = room
                .with_untracked(|room| room.prediction.clone())
                .flatten()
                && prediction.status == PredictionStatus::Active
            {
                wall.room
                    .bet_outcome
                    .set(Some((prediction.id, outcome_id.clone())));
            }
        }
    };

    view! {
        column(
            class = "chat-outcome",
            class:winner = move || {
                room.with(|room| room.prediction.clone()).flatten().is_some_and(|prediction| {
                    prediction.winning_outcome_id.as_deref() == Some(outcome_id.as_str())
                })
            }
        ) {
            row(class = "outcome-head") {
                control(
                    class = "outcome-btn",
                    class:picked = move || picked.get(),
                    class:disabled = move || !signed_in.get(),
                    tabindex = Focus::Sequential,
                    a11y:label = move || outcome.get().map_or_else(String::new, |outcome| outcome.title),
                    on:click = pick
                ) {
                    text {{move || outcome.get().map_or_else(String::new, |outcome| outcome.title)}}
                }
                spacer()
                text(class = "outcome-stats") {{move || totals.get().map_or_else(String::new, |(points, users, pct)| {
                    format!("{points} pts · {users} · {pct}%")
                })}}
            }
            box(class = "outcome-track") {
                box(
                    class = "outcome-fill",
                    style:width = move || Some(format!("{}%", totals.get().map_or(0, |totals| totals.2)))
                ) {}
            }
            if move || outcome.get().is_some_and(|outcome| !outcome.top_predictors.is_empty()) {
                text(class = "outcome-top") {{move || outcome.get().and_then(|outcome| outcome.top_predictors.first().map(|top| {
                    format!("top: {} · {}", top.display_name, top.points)
                })).unwrap_or_default()}}
            }
        }
    }
}

/// The bar above the chat: one card at a time of what the room has, a chevron
/// on each side to go through them, and the card's own content underneath
/// unless that is hidden.
#[component]
pub(super) fn ChatHighlights(
    state: UiState,
    view: ViewState,
    room: ActiveRoom,
    account_id: Signal<Option<u64>, LocalStorage>,
    now: RwSignal<i64, LocalStorage>,
) -> impl IntoView {
    let wall = view.wall.clone();
    let settings = wall.settings;
    let hidden =
        Signal::derive_local(move || settings.with(|settings| settings.chat.bar_collapsed));
    let hidden_pin = wall.room.hidden_pin;
    let bet_outcome = wall.room.bet_outcome;
    let poll_pick = wall.room.poll_pick;
    let voting = move || {
        poll_pick.with_untracked(|pick| {
            pick.as_ref().is_some_and(|(picked, _)| {
                room.with_untracked(|room| {
                    room.poll
                        .as_ref()
                        .is_some_and(|poll| poll.active && poll.id == *picked)
                })
                .unwrap_or_default()
            })
        })
    };
    let chosen = RwSignal::new_local(None::<Card>);
    let cards = Signal::derive_local(move || {
        room.with(|room| hidden_pin.with(|pin| Card::of_room(room, pin.as_ref(), || now.get())))
            .unwrap_or_default()
    });
    let card = Signal::derive_local(move || cards.with(|cards| current(cards, chosen.get())));
    let open = Signal::derive_local(move || card.get().filter(|_| !hidden.get()));
    // What has just started comes to the front, but not over a bet or a
    // vote being placed.
    let arrivals = RenderEffect::new(move |previous: Option<(Option<u64>, Vec<Card>)>| {
        let channel = room.active.get();
        let cards = cards.get();
        match previous {
            Some((before, had)) if before == channel => {
                if bet_outcome.with_untracked(Option::is_none)
                    && !voting()
                    && let Some(new) = cards.iter().find(|card| !had.contains(card))
                {
                    chosen.set(Some(*new));
                }
            }
            _ => chosen.set(None),
        }
        (channel, cards)
    });
    let _arrivals = StoredValue::new_local(arrivals);
    let go = move |forward: bool| {
        let next = cards.with_untracked(|cards| {
            neighbour(cards, current(cards, chosen.get_untracked())?, forward)
        });
        chosen.set(next);
    };

    view! {
        column(class = "chat-highlights", class:hidden = move || card.get().is_none()) {
            row(class = "highlight-bar") {
                control(
                    class = "highlight-btn",
                    class:hidden = move || cards.with(|cards| cards.len() < 2),
                    tabindex = Focus::Sequential,
                    a11y:label = "Previous card",
                    on:click = move |_| go(false)
                ) {
                    vector(class = "icon", prop:svg = ICON_CHEVRON_LEFT)
                }
                text(class = "highlight-title") {{move || card.get().and_then(|card| {
                    room.with(|room| card.title(room))
                }).unwrap_or_default()}}
                text(class = "highlight-status") {{move || card.get().and_then(|card| {
                    room.with(|room| card.status(room, || now.get()))
                }).unwrap_or_default()}}
                control(
                    class = "highlight-btn",
                    class:hidden = move || cards.with(|cards| cards.len() < 2),
                    tabindex = Focus::Sequential,
                    a11y:label = "Next card",
                    on:click = move |_| go(true)
                ) {
                    vector(class = "icon", prop:svg = ICON_CHEVRON_RIGHT)
                }
                control(
                    class = "highlight-btn",
                    tabindex = Focus::Sequential,
                    a11y:label = move || if hidden.get() { "Show the card" } else { "Hide the card" },
                    on:click = move |_| crate::settings::update(settings, |settings| {
                        settings.chat.bar_collapsed = !settings.chat.bar_collapsed;
                    })
                ) {
                    if move || hidden.get() {
                        vector(class = "icon", prop:svg = ICON_CHEVRON_DOWN)
                    } else {
                        vector(class = "icon", prop:svg = ICON_CHEVRON_UP)
                    }
                }
            }
            if move || open.get().is_some() {
                ChatCardBody(state = state.clone(), view = view.clone(), room = room, account_id = account_id, open = open)
            }
        }
    }
}

/// What the card in the bar shows under its title.
#[component]
#[allow(clippy::needless_pass_by_value, clippy::redundant_clone)]
fn ChatCardBody(
    state: UiState,
    view: ViewState,
    room: ActiveRoom,
    account_id: Signal<Option<u64>, LocalStorage>,
    open: Signal<Option<Card>, LocalStorage>,
) -> impl IntoView {
    let pin_state = state.clone();
    let pin_view = view.clone();
    let poll_state = state.clone();
    let poll_view = view.clone();
    let raid_state = state.clone();
    let raid_view = view.clone();
    let note = Signal::derive_local(move || {
        let card = open.get()?;
        room.with(|room| card.note(room)).flatten()
    });

    view! {
        column(class = "highlight-body") {
            if move || note.get().is_some() {
                text(class = "highlight-note") {{move || note.get().unwrap_or_default()}}
            }
            if move || open.get() == Some(Card::Pin) {
                ChatPinCard(state = pin_state.clone(), view = pin_view.clone(), room = room, account_id = account_id)
            }
            if move || open.get() == Some(Card::Prediction) {
                ChatPredictionCard(state = state.clone(), view = view.clone(), room = room)
            }
            if move || open.get() == Some(Card::Raid) {
                ChatRaid(state = raid_state.clone(), view = raid_view.clone(), room = room)
            }
            if move || open.get() == Some(Card::Poll) {
                ChatPoll(state = poll_state.clone(), view = poll_view.clone(), room = room)
            }
            if move || open.get() == Some(Card::HypeTrain) {
                box(class = "hype-track") {
                    box(
                        class = "hype-fill",
                        style:width = move || room.with(|room| {
                            let train = room.train.as_ref()?;
                            Some(format!("{}%", percent(train.progress, train.goal).min(100)))
                        }).flatten()
                    ) {}
                }
            }
        }
    }
}
