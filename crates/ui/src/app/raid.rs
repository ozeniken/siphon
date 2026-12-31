//! Going along with raids: joining them, the button on their card, and the move to
//! the raided channel once a raid leaves.

use siphon_shared::riffle::ChannelRef;
use siphon_shared::riffle::ChannelView;
use siphon_shared::riffle::RaidView;
use siphon_shared::riffle::Request;
use zgui::prelude::*;
use zgui::reactive::LocalStorage;
use zgui::reactive::RenderEffect;
use zgui::reactive::RwSignal;
use zgui::reactive::Signal;

use super::ViewState;
use super::chat::ActiveRoom;
use super::wall::Wall;
use crate::riffle::Opening;
use crate::riffle::UiState;

/// The raids this window has settled on, and the moves they lead to.
#[derive(Clone, Copy)]
pub(super) struct RaidsUi {
    /// Each raid's id, and whether the window goes along. One that left or was
    /// followed stays in here, so nothing is joined twice.
    chosen: RwSignal<Vec<(String, bool)>, LocalStorage>,
    /// The moves still to make, first come first.
    moves: RwSignal<Vec<Move>, LocalStorage>,
}

/// A raided channel that takes the raiding one's place on the wall.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Move {
    from: u64,
    target: u64,
    /// Its channel is being looked up.
    asked: bool,
}

impl RaidsUi {
    pub(super) fn new() -> Self {
        Self {
            chosen: RwSignal::new_local(Vec::new()),
            moves: RwSignal::new_local(Vec::new()),
        }
    }

    /// Gives a raided channel that was looked up its place on the wall. Returns
    /// whether it was looked up for that.
    pub(super) fn found(
        self,
        wall: &Wall,
        channels: &[RwSignal<ChannelView, LocalStorage>],
        id: u64,
    ) -> bool {
        let next = self.moves.with_untracked(|moves| moves.first().copied());
        let Some(next) = next.filter(|next| next.asked && next.target == id) else {
            return false;
        };
        wall.replace(channels, next.from, id);
        self.moves.update(|moves| {
            moves.remove(0);
        });
        true
    }
}

fn goes_along(chosen: &[(String, bool)], id: &str) -> Option<bool> {
    let known = chosen.iter().find(|(raid, _)| raid == id);
    known.map(|(_, going)| *going)
}

fn choose(chosen: &mut Vec<(String, bool)>, id: &str, going: bool) {
    chosen.retain(|(raid, _)| raid != id);
    chosen.push((id.to_owned(), going));
}

/// What the window does about the raids there are.
#[derive(Debug, Default, PartialEq, Eq)]
struct Settled {
    /// The ones to join now: the raiding channel and the raid's id.
    join: Vec<(u64, String)>,
    /// The joined ones that have just left: from where to where.
    left: Vec<(u64, u64)>,
}

/// Settles the raids there are. `auto` says whose raids are joined without asking.
fn settle(
    chosen: &mut Vec<(String, bool)>,
    raids: &[(u64, RaidView)],
    auto: impl Fn(u64) -> bool,
) -> Settled {
    let mut settled = Settled::default();
    for (from, raid) in raids {
        match (goes_along(chosen, &raid.id), raid.gone) {
            (None, false) if auto(*from) => {
                choose(chosen, &raid.id, true);
                settled.join.push((*from, raid.id.clone()));
            }
            (Some(true), true) => {
                choose(chosen, &raid.id, false);
                settled.left.push((*from, raid.target));
            }
            _ => {}
        }
    }
    settled
}

/// Has Twitch count the account in a raid, or out of it. The window moves along
/// without an account too.
fn tell_twitch(state: &UiState, view: &ViewState, channel: u64, raid_id: String, join: bool) {
    if state.auth.with_untracked(|auth| auth.account.is_some()) {
        view.intents.send(Request::RaidJoin {
            channel,
            raid_id,
            join,
        });
    }
}

/// Moves the window to the raided channel.
fn follow(state: &UiState, view: &ViewState, from: u64, target: u64) {
    let members = view.wall.members(&state.channels.get_untracked());
    if members.contains(&from) {
        view.wall.raids.moves.update(|moves| {
            moves.push(Move {
                from,
                target,
                asked: false,
            });
        });
    } else {
        // Only its chat is open, which has no place to give.
        view.open_channel.run(ChannelRef::Id(target));
    }
}

/// Joins the raids of the wall's streams, and moves the window along when a
/// joined one leaves, whichever page or chat it shows by then.
pub(super) fn follow_joined(state: &UiState, view: &ViewState) -> [RenderEffect<()>; 2] {
    let RaidsUi { chosen, moves } = view.wall.raids;
    let settled = RenderEffect::new({
        let state = state.clone();
        let view = view.clone();
        move |_previous: Option<()>| {
            let raids: Vec<(u64, RaidView)> = state
                .chat_rooms
                .all()
                .iter()
                .filter_map(|room| Some((room.channel, room.view.with(|view| view.raid.clone())?)))
                .collect();
            let auto = state.settings.with(|settings| settings.join_raids);
            let order = view.wall.order.get();
            let mut now = chosen.get_untracked();
            let Settled { join, left } =
                settle(&mut now, &raids, |from| auto && order.contains(&from));
            if !join.is_empty() || !left.is_empty() {
                chosen.set(now);
            }
            for (from, id) in join {
                tell_twitch(&state, &view, from, id, true);
            }
            for (from, target) in left {
                follow(&state, &view, from, target);
            }
        }
    });
    let moved = RenderEffect::new({
        let state = state.clone();
        let wall = view.wall.clone();
        move |_previous: Option<()>| {
            let opening = state.opening.get();
            let Some(next) = moves.with(|moves| moves.first().copied()) else {
                return;
            };
            match opening {
                // One channel is looked up at a time.
                Some(Opening::Waiting(_) | Opening::Found(_)) => {}
                Some(Opening::Failed(_)) if next.asked => {
                    moves.update(|moves| {
                        moves.remove(0);
                    });
                }
                _ => {
                    let target = ChannelRef::Id(next.target);
                    if let Some(id) = state.open_already(&target) {
                        wall.replace(&state.channels.get_untracked(), next.from, id);
                        moves.update(|moves| {
                            moves.remove(0);
                        });
                    } else {
                        moves.update(|moves| moves[0].asked = true);
                        wall.chat_wanted.set(false);
                        state.visit(target);
                    }
                }
            }
        }
    });
    [settled, moved]
}

#[component]
#[allow(clippy::needless_pass_by_value, clippy::redundant_clone)]
pub(super) fn ChatRaid(state: UiState, view: ViewState, room: ActiveRoom) -> impl IntoView {
    let chosen = view.wall.raids.chosen;
    let opening = state.opening;
    let raid = Signal::derive_local(move || room.with(|room| room.raid.clone()).flatten());
    let going = Signal::derive_local(move || {
        raid.get()
            .and_then(|raid| chosen.with(|chosen| goes_along(chosen, &raid.id)))
            .unwrap_or(false)
    });
    let can_stay =
        Signal::derive_local(move || going.get() && raid.get().is_some_and(|raid| !raid.gone));
    let label = Signal::derive_local(move || {
        raid.get().map_or_else(String::new, |raid| {
            if raid.gone {
                format!("Watch {}", raid.target_display_name)
            } else {
                "Join raid".to_owned()
            }
        })
    });
    let press = {
        let view = view.clone();
        let state = state.clone();
        move |_: &mut EventCx<'_, events::Click>| {
            let (Some(channel), Some(raid)) = (
                room.with_untracked(|room| room.channel),
                raid.get_untracked(),
            ) else {
                return;
            };
            if raid.gone {
                follow(&state, &view, channel, raid.target);
                return;
            }
            let join = !going.get_untracked();
            chosen.update(|chosen| choose(chosen, &raid.id, join));
            tell_twitch(&state, &view, channel, raid.id, join);
        }
    };
    let stay = press.clone();

    view! {
        row(class = "raid-row") {
            text(class = "highlight-note") {{move || {
                raid.get().map_or_else(String::new, |raid| {
                    if can_stay.get() {
                        format!("You're going along to {}", raid.target_display_name)
                    } else {
                        match opening.get() {
                            Some(Opening::Failed(why)) if raid.gone => why,
                            _ => crate::highlights::raid_size(&raid),
                        }
                    }
                })
            }}}
            if move || can_stay.get() {
                control(
                    class = "card-btn",
                    tabindex = Focus::Sequential,
                    a11y:label = "Stay here",
                    on:click = stay.clone()
                ) {"Stay here"}
            } else {
                control(
                    class = "chat-send",
                    tabindex = Focus::Sequential,
                    a11y:label = move || label.get(),
                    on:click = press.clone()
                ) {{move || label.get()}}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn raid(id: &str, gone: bool) -> RaidView {
        RaidView {
            id: id.to_owned(),
            target: 9,
            target_display_name: "Target".to_owned(),
            viewers: 1,
            goes_at_ms: 0,
            gone,
        }
    }

    #[test]
    fn a_raid_is_joined_and_followed_once() {
        let mut chosen = Vec::new();
        let at = |gone| [(7, raid("a", gone)), (8, raid("b", false))];
        let first = settle(&mut chosen, &at(false), |from| from == 7);
        assert_eq!(first.join, [(7, "a".to_owned())]);
        let again = settle(&mut chosen, &at(false), |from| from == 7);
        assert_eq!(again, Settled::default());
        let gone = settle(&mut chosen, &at(true), |_| false);
        assert_eq!((gone.join, gone.left), (vec![], vec![(7, 9)]));
        let after = settle(&mut chosen, &at(true), |from| from == 7);
        assert_eq!(after, Settled::default());
    }

    #[test]
    fn staying_here_lasts_until_the_raid_has_left() {
        let mut chosen = Vec::new();
        settle(&mut chosen, &[(7, raid("a", false))], |_| true);
        choose(&mut chosen, "a", false);
        // Its next update, a lost connection, and its departure.
        for raids in [&[(7, raid("a", false))][..], &[], &[(7, raid("a", true))]] {
            assert_eq!(settle(&mut chosen, raids, |_| true), Settled::default());
        }
    }

    #[test]
    fn a_raid_that_had_already_left_is_not_followed() {
        let gone = [(7, raid("a", true))];
        assert_eq!(settle(&mut Vec::new(), &gone, |_| true), Settled::default());
    }
}
