//! The Drops tab of Home: how far along each drop is, and claiming it.

use std::rc::Rc;

use siphon_shared::riffle::DropGoal;
use siphon_shared::riffle::DropState;
use siphon_shared::riffle::DropView;
use siphon_shared::riffle::Request;
use zgui::prelude::*;
use zgui_ui::prelude::*;

use super::Focus;
use super::UiState;
use super::ViewState;
use super::home::ListThumbProps;
use crate::format::format_uptime;
use crate::notify::open_browser;

/// Whether the drop has a Claim button.
const fn claimable(drop: &DropView) -> bool {
    matches!(drop.state, DropState::Claimable | DropState::Refused(_))
}

/// The tab's name, with how many drops wait to be claimed.
pub(super) fn tab_label(drops: Option<&[DropView]>) -> String {
    match drops.map_or(0, ready_count) {
        0 => "Drops".to_owned(),
        ready => format!("Drops ({ready})"),
    }
}

/// How many drops can be claimed now.
pub(super) fn ready_count(drops: &[DropView]) -> usize {
    drops.iter().filter(|drop| claimable(drop)).count()
}

fn progress(drop: &DropView) -> String {
    let done = drop.progress.min(drop.goal.amount());
    match drop.goal {
        DropGoal::Minutes(minutes) => format!("{done} of {minutes} min"),
        DropGoal::Subs(subs) => format!("{done} of {subs} subs"),
    }
}

fn percent(drop: &DropView) -> String {
    let share = f64::from(drop.progress) / f64::from(drop.goal.amount().max(1));
    format!("{:.0}%", share.min(1.0) * 100.0)
}

fn ends(at_ms: i64, now_ms: i64) -> String {
    if at_ms <= now_ms {
        "ended".to_owned()
    } else {
        format!("ends in {}", format_uptime(at_ms - now_ms))
    }
}

fn from(drop: &DropView) -> String {
    match &drop.game {
        Some(game) if *game != drop.campaign => format!("{game} · {}", drop.campaign),
        _ => drop.campaign.clone(),
    }
}

#[component]
#[allow(clippy::needless_pass_by_value, clippy::redundant_clone)]
pub(super) fn DropsPanel(state: UiState, view: ViewState) -> impl IntoView {
    let drops = state.drops;
    let auth = state.auth;
    let row_state = state.clone();
    let row_view = view.clone();
    let empty = Signal::derive_local(move || {
        if auth.with(|auth| auth.account.is_none()) {
            return Some("Log in to see your drops.");
        }
        drops.with(|drops| match drops.as_deref() {
            None => Some("Drops have not loaded yet."),
            Some([]) => Some(
                "No drops in progress. Watch or record a channel that has drops, and they show up here.",
            ),
            Some(_) => None,
        })
    });

    view! {
        column(class = "right-tab-panel") {
            ScrollArea(class = "scrollable") {
                column(class = "list") {
                    for drop in move || drops.get().as_ref().clone().unwrap_or_default(), key = |drop: &DropView| drop.clone() {
                        DropRow(state = row_state.clone(), view = row_view.clone(), drop = drop)
                    }
                    if move || empty.get().is_some() {
                        text(class = "empty-row") {{move || empty.get().unwrap_or_default()}}
                    }
                }
                ListThumb()
            }
        }
    }
}

/// One drop as it stands: a change replaces the row.
#[component]
#[allow(clippy::needless_pass_by_value)]
fn DropRow(state: UiState, view: ViewState, drop: DropView) -> impl IntoView {
    let paths = state.pictures;
    let id = drop.id;
    let picture = drop.picture;
    let picture = Signal::derive_local(move || paths.path(picture?));
    let can_claim = claimable(&drop);
    let status = match &drop.state {
        DropState::Locked => "Locked".to_owned(),
        // Said at once. A refusal takes its place.
        DropState::Claiming => "Claimed".to_owned(),
        DropState::InProgress => percent(&drop),
        DropState::Claimable | DropState::Refused(_) => String::new(),
    };
    let refused = match &drop.state {
        DropState::Refused(reason) => reason.clone(),
        _ => String::new(),
    };
    let has_refused = !refused.is_empty();
    let locked = drop.state == DropState::Locked;
    let width = percent(&drop);
    let progress = progress(&drop);
    let ends_at = drop.ends_at_ms;
    let now = view.now;
    let ends = move || ends_at.map_or_else(String::new, |at| ends(at, now.get()));
    let link = drop.link_url.clone().unwrap_or_default();
    let has_link = !link.is_empty();
    let source = from(&drop);
    let name = drop.name;
    let intents = Rc::clone(&view.intents);

    view! {
        column(class = "recording drop", class:locked = locked) {
            row(class = "rec-row") {
                box(class = "drop-picture") {
                    if move || picture.get().is_some() {
                        image(class = "drop-img", src = move || picture.get())
                    }
                }
                column(class = "rec-main") {
                    text(class = "rec-title") {{name}}
                    text(class = "rec-meta") {{source}}
                    if move || has_refused {
                        text(class = "rec-error") {{refused.clone()}}
                    }
                }
                if move || can_claim {
                    control(
                        class = "rec-stop-btn drop-claim",
                        tabindex = Focus::Sequential,
                        a11y:label = "Claim this drop",
                        on:click = {
                            let intents = Rc::clone(&intents);
                            move |_| {
                                intents.send(Request::ClaimDrop { id });
                            }
                        }
                    ) {"Claim"}
                } else {
                    text(class = "rec-status idle") {{status.clone()}}
                }
            }
            column(class = "rec-body") {
                box(class = "rec-line", a11y:label = progress.clone()) {
                    box(class = "rec-piece", style:width = Some(width)) {}
                }
                row(class = "rec-facts") {
                    text {{progress}}
                    spacer()
                    text {{ends}}
                }
                if move || has_link {
                    row(class = "rec-facts missing") {
                        text {"Needs your game account linked"}
                        spacer()
                        control(
                            class = "rec-stop-btn",
                            tabindex = Focus::Sequential,
                            on:click = {
                                let link = link.clone();
                                move |_| open_browser(&link)
                            }
                        ) {"Link account"}
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn drop(progress: u32, state: DropState) -> DropView {
        DropView {
            id: 1,
            name: "Hat".to_owned(),
            campaign: "Winter".to_owned(),
            game: Some("Rust".to_owned()),
            picture: None,
            progress,
            goal: DropGoal::Minutes(60),
            state,
            ends_at_ms: None,
            link_url: None,
        }
    }

    #[test]
    fn the_tab_counts_what_can_be_claimed() {
        assert_eq!(tab_label(None), "Drops");
        let drops = [
            drop(60, DropState::Claimable),
            drop(60, DropState::Refused("no".to_owned())),
            drop(60, DropState::Claiming),
            drop(12, DropState::InProgress),
        ];
        assert_eq!(tab_label(Some(&drops)), "Drops (2)");
    }

    #[test]
    fn progress_never_passes_the_goal() {
        let over = drop(75, DropState::Claimable);
        assert_eq!(progress(&over), "60 of 60 min");
        assert_eq!(percent(&over), "100%");
        assert_eq!(percent(&drop(12, DropState::InProgress)), "20%");
    }

    #[test]
    fn a_campaign_named_after_its_game_is_named_once() {
        let mut named = drop(0, DropState::InProgress);
        assert_eq!(from(&named), "Rust · Winter");
        named.campaign = "Rust".to_owned();
        assert_eq!(from(&named), "Rust");
    }
}
