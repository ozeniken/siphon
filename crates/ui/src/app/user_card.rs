//! The card about somebody in the chat: clicking a name opens it over the
//! messages.

use siphon_shared::riffle::UserCardView;
use zgui::prelude::*;
use zgui::reactive::LocalStorage;
use zgui::reactive::RenderEffect;
use zgui::reactive::Signal;
use zgui::reactive::StoredValue;
use zgui::reactive::UnsyncCallback;
use zgui::reactive::on_cleanup_local;

use super::ViewState;
use super::channels::initials;
use super::chat_items::ChatSenderProps;
use super::chat_search::FoundListProps;
use super::icons::ICON_CLOSE;
use crate::format::format_date_ms;
use crate::format::now_ms;
use crate::riffle::Findings;
use crate::riffle::UiState;
use crate::user_card::Whom;

/// How long ago a day was, in its largest unit.
fn ago(at_ms: i64, now_ms: i64) -> String {
    let days = now_ms.saturating_sub(at_ms) / 86_400_000;
    let (count, unit) = match days {
        ..1 => return "today".to_owned(),
        1..31 => (days, "day"),
        31..365 => (days * 12 / 365, "month"),
        _ => (days * 100 / 36_525, "year"),
    };
    let count = count.max(1);
    let plural = if count == 1 { "" } else { "s" };
    format!("{count} {unit}{plural} ago")
}

/// How long somebody has subscribed, and how. `None` if they never have.
fn subscribed(card: &UserCardView) -> Option<String> {
    let months = match card.months {
        0 => String::new(),
        1 => " for 1 month".to_owned(),
        months => format!(" for {months} months"),
    };
    let Some(sub) = card.subscription else {
        return (card.months > 0).then(|| format!("Was subscribed{months}"));
    };
    let how = if sub.prime {
        "Prime".to_owned()
    } else {
        format!("Tier {}", sub.tier)
    };
    let gift = if sub.gift { ", a gift" } else { "" };
    Some(format!("Subscribed{months}, {how}{gift}"))
}

/// What is known of somebody in the chat of `channel`, a line each.
fn facts(card: &UserCardView, channel: u64, now_ms: i64) -> Vec<String> {
    let made = card.created_at_ms.map(|at| {
        let ago = ago(at, now_ms);
        format!("Account made {} ({ago})", format_date_ms(at))
    });
    // Nobody subscribes to their own channel.
    let subscribed = (card.id.get() != channel)
        .then(|| subscribed(card))
        .flatten();
    made.into_iter().chain(subscribed).collect()
}

/// The card, while one is open. It closes when the dock turns to another chat.
#[component]
#[allow(clippy::needless_pass_by_value)]
pub(super) fn UserCardPanel(
    state: UiState,
    view: ViewState,
    /// The channel whose chat the dock shows.
    channel: Signal<Option<u64>, LocalStorage>,
) -> impl IntoView {
    let card = state.user_card;
    let turned = RenderEffect::new(move |before: Option<Option<u64>>| {
        let now = channel.get();
        if before.is_some_and(|before| before != now) {
            card.close();
        }
        now
    });
    let _turned = StoredValue::new_local(turned);
    on_cleanup_local(move || card.close());
    let state = StoredValue::new_local(state);
    let view = StoredValue::new_local(view);
    view! {
        for whom in move || card.whom.get(), key = |whom: &Whom| (whom.channel, whom.login.clone()) {
            UserCardBody(state = state.get_value(), view = view.get_value(), whom = whom)
        }
    }
}

#[component]
#[allow(clippy::needless_pass_by_value)]
fn UserCardBody(state: UiState, view: ViewState, whom: Whom) -> impl IntoView {
    let card = state.user_card;
    let images = state.pictures;
    let Whom {
        channel,
        login,
        display_name,
        look,
    } = whom;
    let found = Signal::derive_local(move || card.read.get()?.ok());
    let failure = Signal::derive_local(move || card.read.get()?.err());
    let picture = Signal::derive_local(move || images.path(found.get()?.picture?));
    let lines = move || -> Vec<(usize, String)> {
        let lines = found
            .get()
            .map_or_else(Vec::new, |card| facts(&card, channel, now_ms()));
        lines.into_iter().enumerate().collect()
    };
    let findings = card.said.with_value(|said| said.findings);
    let config = state.config;
    let nothing = Signal::derive_local(move || {
        if !config.with(|config| config.save_chat) {
            return Some("Siphon is not saving chat. Turn on “Save chat” in Settings.".to_owned());
        }
        if let Some(failure) = findings.with(|findings| findings.failure.clone()) {
            return Some(failure);
        }
        // Without an id nothing was asked.
        let asked = findings.with(|findings| findings.loading) || found.get().is_some();
        let none = asked && findings.with(|findings| findings.rows.is_empty() && !findings.loading);
        none.then(|| "No saved messages".to_owned())
    });
    let rows = Signal::derive_local(move || findings.with(|findings| findings.rows.to_vec()));
    let any = Signal::derive_local(move || findings.with(|findings| !findings.rows.is_empty()));
    let more = Signal::derive_local(move || findings.with(Findings::more));
    let letters = initials(&display_name);
    let page = format!("https://www.twitch.tv/{login}");
    // A name in other letters than the login says nothing about it.
    let other_login = (!display_name.eq_ignore_ascii_case(&login)).then(|| format!("@{login}"));
    let named = other_login.is_some();
    let row_state = StoredValue::new_local(state.clone());
    let row_view = StoredValue::new_local(view);
    let name = look.map_or_else(
        || {
            AnyView::new(view! {
                text(class = "chat-sender") {{display_name}}
            })
        },
        |look| {
            AnyView::new(view! {
                ChatSender(state = state, sender = look, opens = None, images = images)
            })
        },
    );

    view! {
        column(class = "user-card") {
            row(class = "user-card-head") {
                box(class = "avatar user-card-picture") {
                    if move || picture.get().is_some() {
                        image(class = "avatar-img", src = move || picture.get())
                    } else {
                        text {{letters.clone()}}
                    }
                }
                column(class = "user-card-names") {
                    box(class = "user-card-name") {
                        {name}
                    }
                    if move || named {
                        text(class = "user-card-login") {{other_login.clone().unwrap_or_default()}}
                    }
                }
                control(
                    class = "card-btn",
                    tabindex = Focus::Sequential,
                    a11y:label = "Open their page on Twitch",
                    on:click = move |_| crate::notify::open_browser(&page)
                ) {"Twitch"}
                control(
                    class = "card-btn user-card-close",
                    tabindex = Focus::Sequential,
                    a11y:label = "Close",
                    on:click = move |_| card.close()
                ) {
                    vector(class = "icon", prop:svg = ICON_CLOSE)
                }
            }
            column(class = "user-card-facts") {
                if move || card.read.with(Option::is_none) {
                    text {"Asking Twitch…"}
                }
                for line in lines, key = Clone::clone {
                    text {{line.1}}
                }
                if move || failure.get().is_some() {
                    text {{move || failure.get().unwrap_or_default()}}
                }
            }
            if move || nothing.get().is_some() {
                text(class = "user-card-nothing") {{move || nothing.get().unwrap_or_default()}}
            }
            if move || any.get() {
                FoundList(
                    state = row_state.get_value(),
                    view = row_view.get_value(),
                    rows = rows,
                    named = Signal::derive_local(|| false),
                    more = more,
                    older = UnsyncCallback::new(move |()| card.ask_older()),
                    from = None
                )
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroU64;

    use siphon_shared::riffle::UserSubscription;

    use super::*;

    const DAY: i64 = 86_400_000;

    fn card(months: u32, subscription: Option<UserSubscription>) -> UserCardView {
        UserCardView {
            id: NonZeroU64::new(7).expect("an id"),
            login: "ann".to_owned(),
            display_name: "Ann".to_owned(),
            picture: None,
            created_at_ms: Some(0),
            months,
            subscription,
        }
    }

    #[test]
    fn a_day_is_told_in_its_largest_unit() {
        let ago = |days: i64| ago(0, days * DAY);
        assert_eq!(ago(0), "today");
        assert_eq!(ago(1), "1 day ago");
        assert_eq!(ago(30), "30 days ago");
        assert_eq!(ago(31), "1 month ago");
        assert_eq!(ago(364), "11 months ago");
        assert_eq!(ago(365), "1 year ago");
        assert_eq!(ago(3653), "10 years ago");
        // Their clock runs ahead of ours.
        assert_eq!(super::ago(DAY, 0), "today");
    }

    #[test]
    fn the_card_says_only_what_is_known() {
        let made = "Account made 1970-01-01 (2 years ago)";
        let gift = Some(UserSubscription {
            tier: 2,
            prime: false,
            gift: true,
        });
        let facts = |card, channel| facts(&card, channel, 800 * DAY);
        assert_eq!(
            facts(card(14, gift), 1),
            [made, "Subscribed for 14 months, Tier 2, a gift"]
        );
        assert_eq!(
            facts(card(1, None), 1),
            [made, "Was subscribed for 1 month"]
        );
        assert_eq!(facts(card(0, None), 1), [made]);
        // The streamer.
        assert_eq!(facts(card(14, gift), 7), [made]);
    }
}
