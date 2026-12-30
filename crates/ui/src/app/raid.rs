//! Going along with a raid: the button on its card, and the move to the raided
//! channel once the raid leaves.

use std::rc::Rc;

use siphon_shared::riffle::ChannelRef;
use siphon_shared::riffle::RaidView;
use siphon_shared::riffle::Request;
use zgui::prelude::*;
use zgui::reactive::LocalStorage;
use zgui::reactive::RenderEffect;
use zgui::reactive::RwSignal;
use zgui::reactive::Signal;

use super::ActiveRoom;
use super::ViewState;
use crate::riffle::Opening;
use crate::riffle::UiState;

/// The raids this window goes along with.
#[derive(Clone, Copy)]
pub(super) struct RaidsUi {
    /// Their ids, until they leave or are called off.
    joined: RwSignal<Vec<String>, LocalStorage>,
    /// The raided channel being opened, and the one it takes the place of.
    moving: RwSignal<Option<(u64, u64)>, LocalStorage>,
}

impl RaidsUi {
    pub(super) fn new() -> Self {
        Self {
            joined: RwSignal::new_local(Vec::new()),
            moving: RwSignal::new_local(None),
        }
    }
}

/// Opens the raided channel. The raiding one stays until that is on the wall,
/// so the wall is never empty.
fn follow(view: &ViewState, from: u64, target: u64) {
    view.open_channel.run(ChannelRef::Id(target));
    view.wall.raids.moving.set(Some((target, from)));
}

/// Sorts the joined raids by the raids there are: the ids still to wait for,
/// and the raid that has just left with where it came from.
fn sort_joined(joined: &[String], raids: &[(u64, RaidView)]) -> (Vec<String>, Option<(u64, u64)>) {
    let mine = |raid: &RaidView| joined.contains(&raid.id);
    let waiting = raids
        .iter()
        .filter(|(_, raid)| mine(raid) && !raid.gone)
        .map(|(_, raid)| raid.id.clone())
        .collect();
    let left = raids
        .iter()
        .find(|(_, raid)| mine(raid) && raid.gone)
        .map(|(from, raid)| (*from, raid.target));
    (waiting, left)
}

/// Moves the window along when a joined raid leaves, whichever page or chat it
/// shows by then.
pub(super) fn follow_joined(state: &UiState, view: &ViewState) -> [RenderEffect<()>; 2] {
    let RaidsUi { joined, moving } = view.wall.raids;
    let leave = RenderEffect::new({
        let rooms = state.chat_rooms;
        let view = view.clone();
        move |_previous: Option<()>| {
            let raids: Vec<(u64, RaidView)> = rooms
                .all()
                .iter()
                .filter_map(|room| Some((room.channel, room.view.with(|view| view.raid.clone())?)))
                .collect();
            let known = joined.get_untracked();
            let (waiting, left) = sort_joined(&known, &raids);
            if waiting != known {
                joined.set(waiting);
            }
            if let Some((from, target)) = left {
                follow(&view, from, target);
            }
        }
    });
    let arrive = RenderEffect::new({
        let channels = state.channels;
        let wall = view.wall.clone();
        let remove_stream = view.remove_stream;
        let opening = state.opening;
        move |_previous: Option<()>| {
            if matches!(opening.get(), Some(Opening::Failed(_))) {
                moving.set(None);
            }
            if let Some((target, from)) = moving.get()
                && wall.members(&channels.get()).contains(&target)
            {
                moving.set(None);
                remove_stream.run(from);
            }
        }
    });
    [leave, arrive]
}

#[component]
#[allow(clippy::needless_pass_by_value, clippy::redundant_clone)]
pub(super) fn ChatRaid(state: UiState, view: ViewState, room: ActiveRoom) -> impl IntoView {
    let joined = view.wall.raids.joined;
    let auth = state.auth;
    let opening = state.opening;
    let raid = Signal::derive_local(move || room.with(|room| room.raid.clone()).flatten());
    let going = Signal::derive_local(move || {
        raid.get()
            .is_some_and(|raid| joined.with(|joined| joined.contains(&raid.id)))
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
        let intents = Rc::clone(&view.intents);
        move |_: &mut EventCx<'_, events::Click>| {
            let (Some(channel), Some(raid)) = (
                room.with_untracked(|room| room.channel),
                raid.get_untracked(),
            ) else {
                return;
            };
            if raid.gone {
                follow(&view, channel, raid.target);
                return;
            }
            let join = !going.get_untracked();
            joined.update(|joined| {
                joined.retain(|id| *id != raid.id);
                if join {
                    joined.push(raid.id.clone());
                }
            });
            // Twitch counts accounts, and the window moves along without one too.
            if auth.with_untracked(|auth| auth.account.is_some()) {
                intents.send(Request::RaidJoin {
                    channel,
                    raid_id: raid.id,
                    join,
                });
            }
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
            target_login: "target".to_owned(),
            target_display_name: "Target".to_owned(),
            viewers: 1,
            goes_at_ms: 0,
            gone,
        }
    }

    #[test]
    fn a_joined_raid_is_followed_once_when_it_leaves() {
        let joined = ["a".to_owned()];
        let at = |gone| [(7, raid("a", gone)), (8, raid("b", true))];
        assert_eq!(sort_joined(&joined, &at(false)), (joined.to_vec(), None));
        let (waiting, left) = sort_joined(&joined, &at(true));
        assert_eq!(left, Some((7, 9)));
        assert_eq!(sort_joined(&waiting, &at(true)), (Vec::new(), None));
        // Called off.
        assert_eq!(sort_joined(&joined, &[]), (Vec::new(), None));
    }
}
