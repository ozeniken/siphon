//! The two ranked lists that say which channels earn first.
//!
//! The daemon owns both lists and picks the credited channels from them. A move
//! is shown at once, and the daemon's answer then says the same.

use std::cell::RefCell;
use std::rc::Rc;
use std::time::Duration;

use siphon_shared::riffle::ChannelView;
use siphon_shared::riffle::Config;
use siphon_shared::riffle::Priorities;
use siphon_shared::riffle::Request;
use siphon_shared::riffle::ranked;
use zgui::geom::DevicePx;
use zgui::geom::Point;
use zgui::prelude::*;
use zgui::reactive::LocalStorage;
use zgui::reactive::RwSignal;
use zgui::reactive::Signal;
use zgui::view::IntervalHandle;
use zgui::vocab::Key;
use zgui::vocab::NamedKey;
use zgui_ui::prelude::*;

use super::ChannelAvatarProps;
use super::ICON_GRIP;
use super::ListThumbProps;
use super::ViewState;
use super::channel_display_name;
use super::format_balance;
use super::settings_page::Place;
use crate::riffle::IntentSender;
use crate::riffle::UiState;

/// Row height in `.prio-row`, which a drag divides its travel by.
const ROW_HEIGHT: f32 = 44.0;

/// How close to the edge of the list a held row starts to scroll it, and how
/// far each tick scrolls.
const SCROLL_EDGE: f32 = 36.0;
const SCROLL_STEP: f32 = 7.0;
const SCROLL_TICK: Duration = Duration::from_millis(16);

/// What a list ranks channels for.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Earning {
    Streaks,
    Points,
}

impl Earning {
    const fn list(self, priorities: &Priorities) -> &Vec<u64> {
        match self {
            Self::Streaks => &priorities.streaks,
            Self::Points => &priorities.points,
        }
    }

    /// Every followed channel, in the order of this list.
    fn order(self, config: &Config) -> Vec<u64> {
        ranked(self.list(&config.priorities), &followed(config))
    }
}

/// `order` with one channel moved to a position.
fn moved(mut order: Vec<u64>, id: u64, at: usize) -> Vec<u64> {
    order.retain(|&other| other != id);
    order.insert(at.min(order.len()), id);
    order
}

/// Changes the lists here and in the daemon.
fn set_priorities(
    config: RwSignal<Config, LocalStorage>,
    intents: &IntentSender,
    change: impl FnOnce(&mut Priorities),
) {
    config.update(|config| change(&mut config.priorities));
    intents.send(Request::SetPriorities(
        config.with_untracked(|config| config.priorities.clone()),
    ));
}

/// The followed channels, in the order they were added.
fn followed(config: &Config) -> Vec<u64> {
    config.channels.iter().map(|channel| channel.id).collect()
}

/// A row being dragged. Lengths are in CSS pixels.
#[derive(Clone, Copy)]
struct Drag {
    id: u64,
    from: usize,
    /// Where the pointer took hold, and where it is.
    start: f32,
    pointer: f32,
    /// The list's scroll offset when the pointer took hold, and now.
    scroll_start: f32,
    scroll: f32,
}

impl Drag {
    /// How far the row is from its own place, kept inside the list.
    fn travel(&self, count: usize) -> f32 {
        #[allow(clippy::cast_precision_loss)]
        let rows = |rows: usize| rows as f32 * ROW_HEIGHT;
        let below = count.saturating_sub(self.from + 1);
        (self.pointer - self.start + self.scroll - self.scroll_start)
            .clamp(-rows(self.from), rows(below))
    }

    /// The position the row would take if it were let go now.
    fn to(&self, count: usize) -> usize {
        #[allow(clippy::cast_possible_truncation)]
        let rows = (self.travel(count) / ROW_HEIGHT).round() as isize;
        self.from.saturating_add_signed(rows)
    }

    /// How far the row at `at` moves to show the order this drag would make.
    fn shift(&self, at: usize, count: usize) -> f32 {
        let to = self.to(count);
        if at == self.from {
            self.travel(count)
        } else if (self.from..=to).contains(&at) {
            -ROW_HEIGHT
        } else if (to..self.from).contains(&at) {
            ROW_HEIGHT
        } else {
            0.0
        }
    }
}

type Row = RwSignal<ChannelView, LocalStorage>;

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
    let shown = view.settings.earning;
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
    let claim_drops = Binding::controlled(
        Signal::derive_local(move || config.with(|config| config.claim_drops)),
        {
            let intents = Rc::clone(&view.intents);
            move |on: bool| {
                intents.send(Request::SetClaimDrops(on));
            }
        },
    );
    let streak_intents = Rc::clone(&view.intents);
    let points_intents = Rc::clone(&view.intents);
    let earning_state = state.clone();
    let streak_state = state.clone();
    let points_state = state.clone();

    view! {
        column(class = "settings-page prio-page") {
            row(class = "panel earning") {
                column(class = "earning__label") {
                    row(class = "earning__title-line") {
                        text(class = "earning__title") {"Earning now"}
                        {Place::Daemon.tag()}
                    }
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
                column(class = "earning__switches") {
                    row(class = "earning__switch") {
                        text {"Earn points and streaks"}
                        Switch(size = SwitchSize::Sm, checked = earn, a11y:label = "Earn points and streaks")
                    }
                    row(class = "earning__switch") {
                        text {"Claim finished drops"}
                        Switch(size = SwitchSize::Sm, checked = claim_drops, a11y:label = "Claim finished drops")
                    }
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
                        intents = Rc::clone(&streak_intents),
                        earning = Earning::Streaks
                    )
                }
                if move || !narrow.get() || shown.get() == Earning::Points {
                    PriorityList(
                        state = points_state.clone(),
                        intents = Rc::clone(&points_intents),
                        earning = Earning::Points
                    )
                }
            }
        }
    }
}

#[component]
#[allow(clippy::needless_pass_by_value)]
fn PriorityList(state: UiState, intents: Rc<IntentSender>, earning: Earning) -> impl IntoView {
    let config = state.config;
    let watched_first = Binding::controlled(
        Signal::derive_local(move || config.with(|config| config.priorities.watched_first)),
        {
            let intents = Rc::clone(&intents);
            move |on: bool| set_priorities(config, &intents, |lists| lists.watched_first = on)
        },
    );
    let (title, sub) = match earning {
        Earning::Streaks => (
            "Watch streaks",
            "These go first. A streak needs a few minutes per stream.",
        ),
        Earning::Points => (
            "Channel points",
            "These fill the places that streaks leave free.",
        ),
    };

    view! {
        column(class = "panel prio-list") {
            column(class = "prio-head") {
                text(class = "panel-title") {{title}}
                text(class = "s-sub") {{sub}}
            }
            if move || earning == Earning::Points {
                row(class = "prio-watched") {
                    text(class = "s-label") {"Channels I am watching go first"}
                    Switch(size = SwitchSize::Sm, checked = watched_first, a11y:label = "Channels I am watching go first")
                }
            }
            ScrollArea(class = "scrollable") {
                PriorityRows(state = state, intents = intents, earning = earning)
                ListThumb()
            }
        }
    }
}

/// The rows of one list, inside its scroll area.
#[component]
#[allow(clippy::needless_pass_by_value)]
fn PriorityRows(state: UiState, intents: Rc<IntentSender>, earning: Earning) -> impl IntoView {
    let channels = state.channels;
    let config = state.config;
    let drag = RwSignal::new_local(None::<Drag>);
    let ids = Signal::derive_local(move || config.with(|config| earning.order(config)));
    let rows = Signal::derive_local(move || {
        let channels = channels.get();
        ids.get()
            .iter()
            .filter_map(|&id| {
                channels
                    .iter()
                    .find(|row| row.with_untracked(|channel| channel.id == id))
                    .copied()
            })
            .collect::<Vec<_>>()
    });
    // Scrolls the list while a row is held near its edge.
    let scroller = Rc::new(RefCell::new(None::<IntervalHandle>));
    let empty = Signal::derive_local(move || rows.get().is_empty());

    view! {
        column(class = "list prio-rows", class:dragging = move || drag.get().is_some()) {
            if move || empty.get() {
                text(class = "empty-row") {"No channels yet. Add one under Home."}
            }
            for channel in move || rows.get(), key = |channel: &Row| channel.with_untracked(|c| c.id) {
                PriorityRow(
                    state = state.clone(),
                    intents = Rc::clone(&intents),
                    ids = ids,
                    drag = drag,
                    scroller = Rc::clone(&scroller),
                    earning = earning,
                    channel = channel
                )
            }
        }
    }
}

/// The scroll offset of the area this runs in, in CSS pixels.
fn scroll_offset(area: Option<ScrollAreaContext>) -> f32 {
    area.map_or(0.0, |area| {
        area.position().offset.y.0 / area.viewport().scale().max(1.0)
    })
}

/// One tick of a held row: scrolls when it is near an edge, and keeps the row
/// under the pointer whatever scrolled the list.
fn follow_scroll(area: Option<ScrollAreaContext>, drag: RwSignal<Option<Drag>, LocalStorage>) {
    let (Some(area), Some(held)) = (area, drag.get_untracked()) else {
        return;
    };
    let scale = area.viewport().scale().max(1.0);
    let offset = scroll_offset(Some(area));
    if let Some(bounds) = area.viewport().window_bounds() {
        let top = bounds.origin.y.0 / scale;
        let bottom = top + bounds.size.height.0 / scale;
        let step = if held.pointer < top + SCROLL_EDGE {
            -SCROLL_STEP
        } else if held.pointer > bottom - SCROLL_EDGE {
            SCROLL_STEP
        } else {
            0.0
        };
        if step != 0.0 {
            area.viewport().scroll_to(
                ScrollTarget::By(Point::new(DevicePx(0.0), DevicePx(step * scale))),
                ScrollBehavior::Instant,
            );
        }
    }
    if (offset - held.scroll).abs() > f32::EPSILON {
        drag.set(Some(Drag {
            scroll: offset,
            ..held
        }));
    }
}

#[component]
#[allow(clippy::needless_pass_by_value, clippy::too_many_lines)]
fn PriorityRow(
    state: UiState,
    intents: Rc<IntentSender>,
    ids: Signal<Vec<u64>, LocalStorage>,
    drag: RwSignal<Option<Drag>, LocalStorage>,
    scroller: Rc<RefCell<Option<IntervalHandle>>>,
    earning: Earning,
    channel: Row,
) -> impl IntoView {
    let area = ScrollAreaContext::current();
    let timers = Timers::current();
    let id = channel.with_untracked(|c| c.id);
    let config = state.config;
    let name = Signal::derive_local(move || channel.with(channel_display_name));
    let live = Signal::derive_local(move || channel.with(|c| c.live));
    let position =
        Signal::derive_local(move || ids.with(|ids| ids.iter().position(|&other| other == id)));
    let count = Signal::derive_local(move || ids.with(Vec::len));
    let sub = Signal::derive_local(move || {
        channel.with(|channel| match earning {
            Earning::Streaks => match streak(channel) {
                // Also what a streak not read yet looks like.
                0 => String::new(),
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
    let held = Signal::derive_local(move || drag.get().is_some_and(|drag| drag.id == id));
    let shift = Signal::derive_local(move || {
        let held = drag.get()?;
        let shift = held.shift(position.get()?, count.get());
        (shift != 0.0).then(|| format!("translateY({shift:.1}px)"))
    });
    // The number the row would have if the drag ended now.
    let number = Signal::derive_local(move || {
        let at = position.get().unwrap_or_default();
        let count = count.get();
        let at = drag.get().map_or(at, |held| match held.shift(at, count) {
            _ if at == held.from => held.to(count),
            shift if shift < 0.0 => at.saturating_sub(1),
            shift if shift > 0.0 => at + 1,
            _ => at,
        });
        (at + 1).to_string()
    });
    let put = {
        let intents = Rc::clone(&intents);
        move |at: usize| {
            let order = moved(ids.get_untracked(), id, at);
            set_priorities(config, &intents, |lists| match earning {
                Earning::Streaks => lists.streaks = order,
                Earning::Points => lists.points = order,
            });
        }
    };
    let step = put.clone();
    let let_go = {
        let scroller = Rc::clone(&scroller);
        move || {
            scroller.borrow_mut().take();
            drag.set(None);
        }
    };
    let cancel = let_go.clone();

    view! {
        control(
            class = "prio-row",
            class:held = move || held.get(),
            style:transform = move || shift.get(),
            tabindex = Focus::Sequential,
            a11y:label = move || format!("{}, number {}", name.get(), number.get()),
            on:key_down = move |ev| {
                let Some(at) = position.get_untracked() else { return };
                match ev.key {
                    Key::Named(NamedKey::ArrowUp) if at > 0 => step(at - 1),
                    Key::Named(NamedKey::ArrowDown) if at + 1 < count.get_untracked() => step(at + 1),
                    _ => return,
                }
                ev.prevent_default();
            },
            on:pointer_down = move |ev| {
                let Some(from) = position.get_untracked() else { return };
                ev.capture_pointer();
                let pointer = ev.position.y.0;
                let scroll = scroll_offset(area);
                drag.set(Some(Drag {
                    id,
                    from,
                    start: pointer,
                    pointer,
                    scroll_start: scroll,
                    scroll,
                }));
                *scroller.borrow_mut() = timers
                    .as_ref()
                    .map(|timers| timers.set_interval(SCROLL_TICK, move || follow_scroll(area, drag)));
            },
            on:pointer_move = move |ev| {
                if let Some(held) = drag.get_untracked() {
                    drag.set(Some(Drag { pointer: ev.position.y.0, ..held }));
                }
            },
            on:pointer_up = move |ev| {
                ev.release_pointer();
                let ended = drag.get_untracked();
                let_go();
                if let Some(held) = ended {
                    let to = held.to(count.get_untracked());
                    if to != held.from {
                        put(to);
                    }
                }
            },
            on:pointer_cancel = move |ev| {
                ev.release_pointer();
                cancel();
            }
        ) {
            vector(class = "icon prio-grip", prop:svg = ICON_GRIP)
            text(class = "prio-rank") {{move || number.get()}}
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
        }
    }
}

/// Where a channel stands in one list, counted from one.
pub(super) fn standing(earning: Earning, config: &Config, id: u64) -> usize {
    earning
        .order(config)
        .iter()
        .position(|&other| other == id)
        .map_or(0, |at| at + 1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_moved_channel_takes_the_place_it_was_dropped_on() {
        assert_eq!(moved(vec![1, 2, 3], 3, 0), [3, 1, 2]);
        assert_eq!(moved(vec![1, 2, 3], 1, 1), [2, 1, 3]);
        assert_eq!(moved(vec![1, 2, 3], 1, 9), [2, 3, 1]);
    }

    fn drag(from: usize, travel: f32) -> Drag {
        Drag {
            id: 1,
            from,
            start: 100.0,
            pointer: 100.0 + travel,
            scroll_start: 0.0,
            scroll: 0.0,
        }
    }

    #[test]
    fn a_drag_stays_inside_the_list() {
        assert_eq!(drag(1, 10.0).to(4), 1);
        assert_eq!(drag(1, ROW_HEIGHT * 1.6).to(4), 3);
        assert_eq!(drag(1, -900.0).to(4), 0);
        assert_eq!(drag(1, 900.0).to(4), 3);
        let scrolled = Drag {
            scroll: ROW_HEIGHT,
            ..drag(1, ROW_HEIGHT)
        };
        assert_eq!(scrolled.to(4), 3, "scrolling moves the row too");
    }

    #[test]
    fn rows_make_room_for_the_held_one() {
        let shifts = |drag: Drag| {
            (0..4)
                .map(|at| (drag.shift(at, 4) / ROW_HEIGHT).round())
                .collect::<Vec<_>>()
        };
        assert_eq!(shifts(drag(0, ROW_HEIGHT * 2.0)), [2.0, -1.0, -1.0, 0.0]);
        assert_eq!(shifts(drag(3, -ROW_HEIGHT * 2.0)), [0.0, 1.0, 1.0, -2.0]);
    }
}
