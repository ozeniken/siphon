//! The two ranked lists that say which channels earn first.
//!
//! The lists are a preview: they live in the window and nothing reads them yet.
//! The daemon still picks the two credited channels by itself.

use std::rc::Rc;

use siphon_shared::riffle::ChannelView;
use siphon_shared::riffle::Request;
use zgui::prelude::*;
use zgui::reactive::LocalStorage;
use zgui::reactive::RwSignal;
use zgui::reactive::Signal;
use zgui_ui::prelude::*;

use super::ChannelAvatarProps;
use super::ICON_DOWN;
use super::ICON_GRIP;
use super::ICON_UP;
use super::ListThumbProps;
use super::ViewState;
use super::channel_display_name;
use super::format_balance;
use crate::riffle::UiState;

/// Row height in `.prio-row`, which a drag divides its travel by.
const ROW_HEIGHT: f32 = 44.0;

/// What a list ranks channels for.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Earning {
    Streaks,
    Points,
}

/// Where a channel stands in one list.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Zone {
    /// At this position, counted from zero.
    Ranked(usize),
    Any,
    Never,
}

/// One list. A channel in neither part is one of "any of these", so a newly
/// followed channel needs no entry.
#[derive(Clone, Default, PartialEq, Eq, Debug)]
pub(super) struct Order {
    ranked: Vec<u64>,
    never: Vec<u64>,
}

impl Order {
    pub(super) fn zone(&self, id: u64) -> Zone {
        match self.ranked.iter().position(|&ranked| ranked == id) {
            Some(at) => Zone::Ranked(at),
            None if self.never.contains(&id) => Zone::Never,
            None => Zone::Any,
        }
    }

    /// Puts a channel at a position of the ranking, or at its end.
    fn rank(&mut self, id: u64, at: usize) {
        self.allow(id);
        self.ranked.insert(at.min(self.ranked.len()), id);
    }

    fn allow(&mut self, id: u64) {
        self.ranked.retain(|&ranked| ranked != id);
        self.never.retain(|&never| never != id);
    }

    fn never(&mut self, id: u64) {
        self.allow(id);
        self.never.push(id);
    }
}

/// A row on its way to another position.
#[derive(Clone, Copy)]
struct Drag {
    from: usize,
    to: usize,
    /// Where the pointer took hold.
    start: f32,
}

/// The position a drag points at after moving `travel` pixels.
fn drop_position(from: usize, travel: f32, count: usize) -> usize {
    #[allow(clippy::cast_possible_truncation)]
    let rows = (travel / ROW_HEIGHT).round() as isize;
    from.saturating_add_signed(rows)
        .min(count.saturating_sub(1))
}

/// The page's state, which lasts as long as the window.
#[derive(Clone, Copy)]
pub(super) struct Priorities {
    pub(super) streaks: RwSignal<Order, LocalStorage>,
    pub(super) points: RwSignal<Order, LocalStorage>,
    watched_first: RwSignal<bool, LocalStorage>,
    /// The list a window too narrow for both shows.
    shown: RwSignal<Earning, LocalStorage>,
}

impl Priorities {
    pub(super) fn new() -> Self {
        Self {
            streaks: RwSignal::new_local(Order::default()),
            points: RwSignal::new_local(Order::default()),
            watched_first: RwSignal::new_local(true),
            shown: RwSignal::new_local(Earning::Streaks),
        }
    }
}

type Row = RwSignal<ChannelView, LocalStorage>;

/// The channels of the "any of these" part, in the order they would be tried.
fn unranked(channels: &[Row], order: &Order, earning: Earning) -> Vec<Row> {
    let mut rows = channels
        .iter()
        .filter(|row| order.zone(row.with(|channel| channel.id)) == Zone::Any)
        .copied()
        .collect::<Vec<_>>();
    rows.sort_by_key(|row| {
        row.with(|channel| match earning {
            Earning::Streaks => std::cmp::Reverse(streak(channel)),
            Earning::Points => std::cmp::Reverse(u32::from(channel.live)),
        })
    });
    rows
}

fn listed(channels: &[Row], ids: &[u64]) -> Vec<Row> {
    ids.iter()
        .filter_map(|&id| {
            channels
                .iter()
                .find(|row| row.with_untracked(|channel| channel.id == id))
                .copied()
        })
        .collect()
}

fn streak(channel: &ChannelView) -> u32 {
    channel
        .points
        .and_then(|points| points.streak_value)
        .unwrap_or_default()
}

#[component]
#[allow(clippy::needless_pass_by_value, clippy::redundant_clone)]
pub(super) fn PrioritiesPage(state: UiState, view: ViewState) -> impl IntoView {
    let channels = state.channels;
    let config = state.config;
    let priorities = view.settings.priorities;
    let shown = priorities.shown;
    let narrow = view.narrow;
    let active = Signal::derive_local(move || config.with(|config| config.watchpoints_active));
    let credited = Signal::derive_local(move || {
        if !active.get() {
            return Vec::new();
        }
        channels
            .get()
            .iter()
            .filter(|row| row.with(|c| c.points.is_some_and(|points| points.credited)))
            .copied()
            .collect::<Vec<_>>()
    });
    let earn = Binding::controlled(active, {
        let intents = Rc::clone(&view.intents);
        move |on: bool| {
            intents.send(Request::SetWatchpointsActive(on));
        }
    });
    let earning_state = state.clone();
    let streak_state = state.clone();
    let points_state = state.clone();

    view! {
        column(class = "settings-page prio-page") {
            row(class = "panel earning") {
                column(class = "earning__label") {
                    text(class = "earning__title") {"Earning now"}
                    text(class = "s-sub") {"Twitch counts two channels at a time."}
                }
                if move || credited.get().is_empty() {
                    text(class = "s-sub") {{move || if active.get() { "No channel" } else { "Off" }}}
                }
                for channel in move || credited.get(), key = |channel: &Row| channel.with_untracked(|c| c.id) {
                    row(class = "earning__slot") {
                        ChannelAvatar(state = earning_state.clone(), channel = channel)
                        text(class = "ch-name") {{move || channel.with(channel_display_name)}}
                    }
                }
                spacer()
                text(class = "earning__switch") {"Earn points and streaks"}
                Switch(checked = earn, a11y:label = "Earn points and streaks")
            }
            row(class = "settings-notice") {
                text(class = "tag tag-planned") {"Preview"}
                text(class = "settings-notice__text") {
                    "Siphon does not use these lists yet, and closing the window clears them."
                }
            }
            if move || narrow.get() {
                row(class = "right-tabs", a11y:role = Role::TabList, a11y:label = "Priority list") {
                    control(
                        class = "right-tab-btn",
                        class:on = move || shown.get() == Earning::Streaks,
                        tabindex = Focus::Sequential,
                        a11y:role = Role::Tab,
                        on:click = move |_| shown.set(Earning::Streaks)
                    ) {"Watch streaks"}
                    control(
                        class = "right-tab-btn",
                        class:on = move || shown.get() == Earning::Points,
                        tabindex = Focus::Sequential,
                        a11y:role = Role::Tab,
                        on:click = move |_| shown.set(Earning::Points)
                    ) {"Channel points"}
                }
            }
            row(class = "prio-lists") {
                if move || !narrow.get() || shown.get() == Earning::Streaks {
                    PriorityList(
                        state = streak_state.clone(),
                        priorities = priorities,
                        earning = Earning::Streaks
                    )
                }
                if move || !narrow.get() || shown.get() == Earning::Points {
                    PriorityList(
                        state = points_state.clone(),
                        priorities = priorities,
                        earning = Earning::Points
                    )
                }
            }
        }
    }
}

#[component]
#[allow(
    clippy::needless_pass_by_value,
    clippy::redundant_clone,
    clippy::too_many_lines
)]
fn PriorityList(state: UiState, priorities: Priorities, earning: Earning) -> impl IntoView {
    let channels = state.channels;
    let (order, title, sub, any) = match earning {
        Earning::Streaks => (
            priorities.streaks,
            "Watch streaks",
            "These go first. A streak needs a few minutes per stream.",
            "Then any of these, longest streak first",
        ),
        Earning::Points => (
            priorities.points,
            "Channel points",
            "These fill the places that streaks leave free.",
            "Then any of these that are live",
        ),
    };
    let drag = RwSignal::new_local(None::<Drag>);
    let ranked_empty = Signal::derive_local(move || order.with(|order| order.ranked.is_empty()));
    let any_empty = Signal::derive_local(move || {
        channels
            .get()
            .iter()
            .all(|row| order.with(|order| order.zone(row.with(|c| c.id)) != Zone::Any))
    });
    let never_empty = Signal::derive_local(move || order.with(|order| order.never.is_empty()));
    let ranked_state = state.clone();
    let any_state = state.clone();
    let never_state = state.clone();

    view! {
        column(class = "panel prio-list") {
            column(class = "prio-head") {
                text(class = "panel-title") {{title}}
                text(class = "s-sub") {{sub}}
            }
            ScrollArea(class = "scrollable") {
                column(class = "list") {
                    if move || earning == Earning::Points {
                        row(class = "prio-watched") {
                            text(class = "s-label") {"Channels I am watching go first"}
                            Switch(size = SwitchSize::Sm, checked = priorities.watched_first)
                        }
                    }
                    text(class = "prio-zone") {"In this order"}
                    if move || ranked_empty.get() {
                        text(class = "prio-empty") {"No channel ranked. Press Rank on one below."}
                    }
                    for channel in move || order.with(|order| listed(&channels.get(), &order.ranked)),
                        key = |channel: &Row| channel.with_untracked(|c| c.id)
                    {
                        PriorityRow(
                            state = ranked_state.clone(),
                            order = order,
                            drag = drag,
                            earning = earning,
                            channel = channel
                        )
                    }
                    text(class = "prio-zone") {{any}}
                    if move || any_empty.get() {
                        text(class = "prio-empty") {"None"}
                    }
                    for channel in move || order.with(|order| unranked(&channels.get(), order, earning)),
                        key = |channel: &Row| channel.with_untracked(|c| c.id)
                    {
                        PriorityRow(
                            state = any_state.clone(),
                            order = order,
                            drag = drag,
                            earning = earning,
                            channel = channel
                        )
                    }
                    if move || !never_empty.get() {
                        text(class = "prio-zone") {"Never"}
                    }
                    for channel in move || order.with(|order| listed(&channels.get(), &order.never)),
                        key = |channel: &Row| channel.with_untracked(|c| c.id)
                    {
                        PriorityRow(
                            state = never_state.clone(),
                            order = order,
                            drag = drag,
                            earning = earning,
                            channel = channel
                        )
                    }
                }
                ListThumb()
            }
        }
    }
}

#[component]
#[allow(clippy::needless_pass_by_value, clippy::too_many_lines)]
fn PriorityRow(
    state: UiState,
    order: RwSignal<Order, LocalStorage>,
    drag: RwSignal<Option<Drag>, LocalStorage>,
    earning: Earning,
    channel: Row,
) -> impl IntoView {
    let id = channel.with_untracked(|c| c.id);
    let name = Signal::derive_local(move || channel.with(channel_display_name));
    let live = Signal::derive_local(move || channel.with(|c| c.live));
    let zone = Signal::derive_local(move || order.with(|order| order.zone(id)));
    let position = Signal::derive_local(move || match zone.get() {
        Zone::Ranked(at) => Some(at),
        Zone::Any | Zone::Never => None,
    });
    let count = Signal::derive_local(move || order.with(|order| order.ranked.len()));
    let sub = Signal::derive_local(move || {
        channel.with(|channel| match earning {
            Earning::Streaks => match streak(channel) {
                0 => "No streak".to_owned(),
                streak => format!("Streak {streak}"),
            },
            Earning::Points => channel
                .points
                .and_then(|points| points.balance)
                .map_or_else(String::new, |balance| {
                    format!("{} pts", format_balance(balance))
                }),
        })
    });
    let first = Signal::derive_local(move || position.get() == Some(0));
    let last = Signal::derive_local(move || position.get().is_some_and(|at| at + 1 == count.get()));
    let dragged = Signal::derive_local(move || {
        drag.get()
            .is_some_and(|drag| Some(drag.from) == position.get())
    });
    let drop_above = Signal::derive_local(move || {
        drag.get()
            .is_some_and(|drag| drag.to < drag.from && Some(drag.to) == position.get())
    });
    let drop_below = Signal::derive_local(move || {
        drag.get()
            .is_some_and(|drag| drag.to > drag.from && Some(drag.to) == position.get())
    });
    let step = move |up: bool| {
        if let Zone::Ranked(at) = zone.get_untracked() {
            let to = if up { at.saturating_sub(1) } else { at + 1 };
            order.update(|order| order.rank(id, to));
        }
    };

    view! {
        row(
            class = "prio-row",
            class:dragged = move || dragged.get(),
            class:drop-above = move || drop_above.get(),
            class:drop-below = move || drop_below.get()
        ) {
            if move || position.get().is_some() {
                control(
                    class = "prio-grip",
                    a11y:label = move || format!("Drag {}", name.get()),
                    on:pointer_down = move |ev| {
                        if let Zone::Ranked(from) = zone.get_untracked() {
                            ev.capture_pointer();
                            drag.set(Some(Drag { from, to: from, start: ev.position.y.0 }));
                        }
                    },
                    on:pointer_move = move |ev| {
                        if let Some(held) = drag.get_untracked() {
                            let travel = ev.position.y.0 - held.start;
                            let to = drop_position(held.from, travel, count.get_untracked());
                            if to != held.to {
                                drag.set(Some(Drag { to, ..held }));
                            }
                        }
                    },
                    on:pointer_up = move |ev| {
                        ev.release_pointer();
                        if let Some(held) = drag.get_untracked() {
                            drag.set(None);
                            if held.to != held.from {
                                order.update(|order| order.rank(id, held.to));
                            }
                        }
                    },
                    on:pointer_cancel = move |ev| {
                        ev.release_pointer();
                        drag.set(None);
                    }
                ) {
                    vector(class = "icon", prop:svg = ICON_GRIP)
                }
                text(class = "prio-rank") {
                    {move || position.get().map_or_else(String::new, |at| (at + 1).to_string())}
                }
            }
            ChannelAvatar(state = state, channel = channel)
            column(class = "ch-main") {
                row(class = "ch-name-line") {
                    box(
                        class = "status-ball",
                        class:is-live = move || live.get(),
                        a11y:label = move || if live.get() { "Live" } else { "Offline" }
                    ) {}
                    text(class = "ch-name") {{move || name.get()}}
                }
                if move || !sub.get().is_empty() {
                    text(class = "ch-meta") {{move || sub.get()}}
                }
            }
            if move || position.get().is_some() {
                control(
                    class = "icon-btn",
                    class:disabled = move || first.get(),
                    tabindex = Focus::Sequential,
                    a11y:label = move || format!("Move {} up", name.get()),
                    on:click = move |_| step(true)
                ) {
                    vector(class = "icon", prop:svg = ICON_UP)
                }
                control(
                    class = "icon-btn",
                    class:disabled = move || last.get(),
                    tabindex = Focus::Sequential,
                    a11y:label = move || format!("Move {} down", name.get()),
                    on:click = move |_| step(false)
                ) {
                    vector(class = "icon", prop:svg = ICON_DOWN)
                }
                control(
                    class = "btn btn-small",
                    tabindex = Focus::Sequential,
                    a11y:label = move || format!("Unrank {}", name.get()),
                    on:click = move |_| order.update(|order| order.allow(id))
                ) {"Unrank"}
            }
            if move || zone.get() == Zone::Any {
                control(
                    class = "btn btn-small",
                    tabindex = Focus::Sequential,
                    a11y:label = move || format!("Rank {}", name.get()),
                    on:click = move |_| order.update(|order| order.rank(id, usize::MAX))
                ) {"Rank"}
                control(
                    class = "btn btn-small",
                    tabindex = Focus::Sequential,
                    a11y:label = move || format!("Never use {}", name.get()),
                    on:click = move |_| order.update(|order| order.never(id))
                ) {"Never"}
            }
            if move || zone.get() == Zone::Never {
                control(
                    class = "btn btn-small",
                    tabindex = Focus::Sequential,
                    a11y:label = move || format!("Allow {}", name.get()),
                    on:click = move |_| order.update(|order| order.allow(id))
                ) {"Allow"}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_channel_stands_in_one_place_only() {
        let mut order = Order::default();
        assert_eq!(order.zone(1), Zone::Any);
        order.rank(1, usize::MAX);
        order.rank(2, usize::MAX);
        order.rank(3, 0);
        assert_eq!(order.ranked, [3, 1, 2]);
        order.rank(3, 2);
        assert_eq!(order.ranked, [1, 2, 3]);
        order.never(2);
        assert_eq!(order.ranked, [1, 3]);
        assert_eq!(order.zone(2), Zone::Never);
        order.rank(2, 1);
        assert_eq!(order.zone(2), Zone::Ranked(1));
        order.allow(2);
        assert_eq!(order.zone(2), Zone::Any);
    }

    #[test]
    fn a_drag_stays_inside_the_ranking() {
        assert_eq!(drop_position(1, 10.0, 4), 1);
        assert_eq!(drop_position(1, ROW_HEIGHT * 1.6, 4), 3);
        assert_eq!(drop_position(1, -900.0, 4), 0);
        assert_eq!(drop_position(1, 900.0, 4), 3);
    }
}
