//! Rows of tabs, and the pill that slides to the chosen one.

use zgui::prelude::*;
use zgui::reactive::LocalStorage;
use zgui::reactive::RenderEffect;
use zgui::reactive::RwSignal;
use zgui::reactive::Signal;
use zgui::reactive::StoredValue;
use zgui::reactive::UnsyncCallback;

/// Where the pill is, in CSS pixels from the corner of its row.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Place {
    x: f32,
    y: f32,
    width: f32,
    height: f32,
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct Pill {
    place: Place,
    /// Whether it slides there. Only another tab being chosen makes it slide:
    /// when the row itself changes, it stays on its tab.
    slides: bool,
}

/// The pill of one row of tabs, for the row and its tabs to share.
#[derive(Clone, Copy)]
pub(super) struct TabPill(RwSignal<Option<Pill>, LocalStorage>);

impl TabPill {
    pub(super) fn new() -> Self {
        Self(RwSignal::new_local(None))
    }

    /// Keeps the pill on the tab `node` for as long as `on` holds. Call it from
    /// the component that draws the tab. The tab has to be a direct child of the
    /// row that the pill is in.
    pub(super) fn follow(self, node: NodeRef, on: Signal<bool, LocalStorage>) {
        let area = node.observe_border_box();
        let effect = RenderEffect::new(move |was_on: Option<bool>| {
            let on = on.get();
            if on
                && area.get().is_some()
                && let Some(bounds) = node.bounds()
            {
                let scale = node.scale();
                let place = Place {
                    x: bounds.origin.x.0 / scale,
                    y: bounds.origin.y.0 / scale,
                    width: bounds.size.width.0 / scale,
                    height: bounds.size.height.0 / scale,
                };
                let before = self.0.get_untracked();
                if before.is_none_or(|pill| pill.place != place) {
                    self.0.set(Some(Pill {
                        place,
                        slides: before.is_some() && was_on == Some(false),
                    }));
                }
            }
            on
        });
        let _effect = StoredValue::new_local(effect);
    }

    /// The pill itself, drawn under the tabs: the first child of their row.
    pub(super) fn mark(self) -> impl IntoView {
        let pill = self.0;
        let place = move || pill.get().map(|pill| pill.place);
        view! {
            if move || pill.get().is_some() {
                box(
                    class = "tab-pill",
                    class:slides = move || pill.get().is_some_and(|pill| pill.slides),
                    style:left = move || place().map(|at| format!("{}px", at.x)),
                    style:top = move || place().map(|at| format!("{}px", at.y)),
                    style:width = move || place().map(|at| format!("{}px", at.width)),
                    style:height = move || place().map(|at| format!("{}px", at.height))
                ) {}
            }
        }
    }
}

/// One tab of a [`TabBar`].
#[derive(Clone, Copy)]
pub(super) struct Tab {
    label: Signal<String, LocalStorage>,
    on: Signal<bool, LocalStorage>,
    choose: UnsyncCallback<()>,
    /// Whether a gap separates it from the tab before it.
    starts_group: bool,
}

impl Tab {
    /// The tab that sets `chosen` to `value`.
    pub(super) fn new<T: Copy + PartialEq + 'static>(
        label: impl Fn() -> String + 'static,
        chosen: RwSignal<T, LocalStorage>,
        value: T,
    ) -> Self {
        Self {
            label: Signal::derive_local(label),
            on: Signal::derive_local(move || chosen.get() == value),
            choose: UnsyncCallback::new(move |()| chosen.set(value)),
            starts_group: false,
        }
    }

    pub(super) const fn starting_group(mut self, starts: bool) -> Self {
        self.starts_group = starts;
        self
    }
}

/// A row, or with the class for it a column, of tabs.
#[component]
pub(super) fn TabBar(
    class: &'static str,
    tab_class: &'static str,
    label: &'static str,
    tabs: Vec<Tab>,
) -> impl IntoView {
    let pill = TabPill::new();
    let count = tabs.len();
    let tabs = StoredValue::new_local(tabs);
    view! {
        box(class = class, a11y:role = Role::TabList, a11y:label = label) {
            { pill.mark() }
            for index in move || (0..count).collect::<Vec<_>>(), key = |index: &usize| *index {
                TabButton(class = tab_class, tab = tabs.with_value(|tabs| tabs[index]), pill = pill)
            }
        }
    }
}

#[component]
fn TabButton(class: &'static str, tab: Tab, pill: TabPill) -> impl IntoView {
    let node = NodeRef::new();
    pill.follow(node, tab.on);
    let no_drag = use_window().no_drag_handler();
    view! {
        control(
            class = class,
            class:on = move || tab.on.get(),
            class:starts-group = tab.starts_group,
            node_ref = node,
            tabindex = Focus::Sequential,
            a11y:role = Role::Tab,
            a11y:label = move || tab.label.get(),
            on:pointer_down = no_drag,
            on:click = move |_| tab.choose.run(())
        ) {{move || tab.label.get()}}
    }
}
