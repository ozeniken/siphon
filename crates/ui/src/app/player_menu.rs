//! The settings menu on a stream's picture. Its first page has a row for each
//! setting; a row opens a page with the choices, which stays open after one is
//! made, so that several can be tried in a row.

use std::rc::Rc;

use siphon_shared::settings::PresetRef;
use zgui::prelude::*;
use zgui::reactive::LocalStorage;
use zgui::reactive::RwSignal;
use zgui::reactive::Signal;
use zgui::reactive::StoredValue;
use zgui::reactive::UnsyncCallback;
use zgui_ui::prelude::*;
use zgui_ui_primitives::Align;
use zgui_ui_primitives::Placement;
use zgui_ui_primitives::Side;

use super::ViewState;
use super::display_name_for;
use super::settings_page::preset_options;
use super::sync::SYNC_COLORS;
use super::sync::SyncStatus;
use super::sync::sync_color_of;
use crate::riffle::UiState;

/// What the menu shows.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Page {
    Main,
    Sync,
    Preset,
}

/// The gear button of one stream and the menu it opens. `open` is held by the
/// tile, which keeps its controls on screen meanwhile.
#[component]
#[allow(clippy::needless_pass_by_value)]
pub(super) fn PlayerMenu(
    id: u64,
    state: UiState,
    view: ViewState,
    /// Whether it is the only stream on the wall.
    alone: Signal<bool, LocalStorage>,
    /// Whether it is the focused stream, which has a preset of its own.
    main: Signal<bool, LocalStorage>,
    open: RwSignal<bool, LocalStorage>,
) -> impl IntoView {
    let state = StoredValue::new_local(state);
    let view = StoredValue::new_local(view);
    view! {
        Popover(open = open) {
            PopoverTrigger(variant = ButtonVariant::Ghost, class = "tile-menu-btn", a11y:label = "Settings") {
                vector(class = "icon", prop:svg = ICON_GEAR)
            }
            PopoverContent(class = "player-menu", placement = Placement::new(Side::Top, Align::End)) {
                MenuPages(id = id, state = state.get_value(), view = view.get_value(), alone = alone, main = main)
            }
        }
    }
}

/// The menu's content, made anew each time it opens: it starts on its first
/// page.
#[component]
#[allow(clippy::needless_pass_by_value)]
fn MenuPages(
    id: u64,
    state: UiState,
    view: ViewState,
    alone: Signal<bool, LocalStorage>,
    main: Signal<bool, LocalStorage>,
) -> impl IntoView {
    let page = RwSignal::new_local(Page::Main);
    let channels = state.channels;
    let wall = StoredValue::new_local(view.wall.clone());
    let groups = view.wall.groups;
    let gain_sig = view.wall.gain;
    let pan_sig = view.wall.pan;
    let volume = Signal::derive_local(move || {
        f64::from(gain_sig.with(|gain| gain.get(&id).copied().unwrap_or(1.0)))
    });
    let balance = Signal::derive_local(move || {
        f64::from(pan_sig.with(|pan| pan.get(&id).copied().unwrap_or(0.0)))
    });
    let set_volume = Binding::controlled(volume, move |value: f64| {
        wall.with_value(|wall| wall.set_volume(id, value as f32));
    });
    let set_balance = Binding::controlled(balance, move |value: f64| {
        wall.with_value(|wall| wall.set_pan(id, value as f32));
    });

    let color = Signal::derive_local(move || groups.with(|groups| sync_color_of(groups, id)));
    let status = Signal::derive_local(move || {
        groups.with(|groups| Some(groups.get(color.get()?)?.status()))
    });
    let sync_value = Signal::derive_local(move || {
        color.get().zip(status.get()).map_or_else(
            || "None".to_owned(),
            |(color, status)| {
                let name = SYNC_COLORS[color].0;
                match status {
                    SyncStatus::Alone => name.to_owned(),
                    SyncStatus::Syncing => format!("{name}, syncing"),
                    SyncStatus::Synced => format!("{name}, in sync"),
                    SyncStatus::Failed(_) => format!("{name}, not in sync"),
                }
            },
        )
    });
    let sync_note = Signal::derive_local(move || match status.get() {
        None => "Streams of the same color play their shared audio together.".to_owned(),
        Some(SyncStatus::Alone) => {
            let name = color.get().map_or("", |color| SYNC_COLORS[color].0);
            format!("Put another stream in {name} to sync them.")
        }
        Some(SyncStatus::Syncing) => "Listening to line the streams up…".to_owned(),
        Some(SyncStatus::Synced) => "In sync.".to_owned(),
        Some(SyncStatus::Failed(reason)) => format!("{reason} Siphon keeps trying."),
    });
    let others_in = move |color: usize| {
        Signal::derive_local(move || {
            let list = channels.get();
            groups.with(|groups| {
                groups[color]
                    .members()
                    .iter()
                    .filter(|member| **member != id)
                    .map(|member| display_name_for(&list, *member))
                    .collect::<Vec<_>>()
                    .join(", ")
            })
        })
    };
    let pick = move |color: Option<usize>| {
        UnsyncCallback::new(move |()| wall.with_value(|wall| wall.set_sync_color(id, color)))
    };

    let settings = state.settings;
    let library = StoredValue::new_local(Rc::clone(&state.presets));
    let preset = Signal::derive_local(move || {
        let main = main.get();
        settings.with(|settings| settings.preset(main).clone())
    });
    let preset_title = Signal::derive_local(move || {
        if main.get() {
            "Preset".to_owned()
        } else {
            "Preset for small tiles".to_owned()
        }
    });
    let presets = move || library.with_value(|library| preset_options(library, &preset.get()));
    let preset_problems = move || library.with_value(|library| library.problems(&preset.get()));
    let pick_preset = move |name: String| {
        UnsyncCallback::new(move |()| {
            let picked = PresetRef::from(name.clone());
            let main = main.get_untracked();
            crate::settings::update(settings, |settings| settings.set_preset(main, picked));
        })
    };

    view! {
        if move || page.get() == Page::Main {
            column(class = "menu-page") {
                if move || !alone.get() {
                    MenuRow(
                        label = "Audio sync",
                        value = sync_value,
                        open = UnsyncCallback::new(move |()| page.set(Page::Sync))
                    )
                }
                MenuRow(
                    label = preset_title,
                    value = Signal::derive_local(move || preset.get().label().to_owned()),
                    open = UnsyncCallback::new(move |()| page.set(Page::Preset))
                )
                row(class = "menu-slider") {
                    text(class = "menu-label") {"Volume"}
                    Slider(value = set_volume, min = 0.0, max = 1.5, step = 0.05, label = "Volume", class = "menu-fader")
                    text(class = "menu-amount") {{move || format!("{:.0}%", volume.get() * 100.0)}}
                }
                row(class = "menu-slider") {
                    text(class = "menu-label") {"Balance"}
                    Slider(value = set_balance, min = -1.0, max = 1.0, step = 0.05, label = "Balance", class = "menu-fader")
                    text(class = "menu-amount") {{move || balance_label(balance.get())}}
                }
            }
        }
        if move || page.get() == Page::Sync {
            MenuPage(title = "Audio sync", back = UnsyncCallback::new(move |()| page.set(Page::Main))) {
                MenuChoice(
                    label = "None",
                    chosen = Signal::derive_local(move || color.get().is_none()),
                    choose = pick(None)
                )
                for index in move || 0..SYNC_COLORS.len(), key = |index: &usize| *index {
                    MenuChoice(
                        label = SYNC_COLORS[index].0,
                        note = others_in(index),
                        dot = Some(SYNC_COLORS[index].1),
                        chosen = Signal::derive_local(move || color.get() == Some(index)),
                        choose = pick(Some(index))
                    )
                }
                text(class = "menu-note") {{move || sync_note.get()}}
            }
        }
        if move || page.get() == Page::Preset {
            MenuPage(title = preset_title, back = UnsyncCallback::new(move |()| page.set(Page::Main))) {
                for option in presets, key = |option: &(String, String)| option.clone() {
                    MenuChoice(
                        label = option.1,
                        chosen = {
                            let name = option.0.clone();
                            Signal::derive_local(move || preset.with(|preset| preset.name() == name))
                        },
                        choose = pick_preset(option.0)
                    )
                }
                for problem in preset_problems, key = |problem: &String| problem.clone() {
                    text(class = "menu-note s-problem") {{problem}}
                }
            }
        }
    }
}

fn balance_label(balance: f64) -> String {
    let percent = (balance * 100.0).round();
    if percent < 0.0 {
        format!("{:.0}% left", -percent)
    } else if percent > 0.0 {
        format!("{percent:.0}% right")
    } else {
        "Center".to_owned()
    }
}

/// One setting on the first page: what it is and what it is set to.
#[component]
pub(super) fn MenuRow(
    #[prop(into)] label: Signal<String, LocalStorage>,
    #[prop(into)] value: Signal<String, LocalStorage>,
    /// Opens its page.
    open: UnsyncCallback<()>,
) -> impl IntoView {
    view! {
        control(
            class = "menu-row",
            tabindex = Focus::Sequential,
            a11y:label = move || format!("{}: {}", label.get(), value.get()),
            on:click = move |_| open.run(())
        ) {
            text(class = "menu-label") {{move || label.get()}}
            box(class = "menu-value") {
                text {{move || value.get()}}
            }
            vector(class = "icon menu-next", prop:svg = ICON_NEXT)
        }
    }
}

/// The page of one setting, with the way back over its choices. It scrolls
/// when there are many.
#[component]
pub(super) fn MenuPage(
    #[prop(into)] title: Signal<String, LocalStorage>,
    back: UnsyncCallback<()>,
    children: Children,
) -> impl IntoView {
    view! {
        column(class = "menu-page") {
            control(
                class = "menu-back",
                tabindex = Focus::Sequential,
                a11y:label = "Back",
                on:click = move |_| back.run(())
            ) {
                vector(class = "icon", prop:svg = ICON_BACK)
                text {{move || title.get()}}
            }
            column(class = "menu-choices") {
                {children.into_view_once()}
            }
        }
    }
}

/// One choice on a setting's page.
#[component]
pub(super) fn MenuChoice(
    #[prop(into)] label: Signal<String, LocalStorage>,
    /// A quieter text at its end.
    #[prop(into, optional)]
    note: Option<Signal<String, LocalStorage>>,
    /// A dot of this CSS color before the label.
    #[prop(default = None)]
    dot: Option<&'static str>,
    chosen: Signal<bool, LocalStorage>,
    choose: UnsyncCallback<()>,
) -> impl IntoView {
    view! {
        control(
            class = "menu-choice",
            class:chosen = move || chosen.get(),
            tabindex = Focus::Sequential,
            on:click = move |_| choose.run(())
        ) {
            box(class = "menu-tick") {
                if move || chosen.get() {
                    vector(class = "icon", prop:svg = ICON_TICK)
                }
            }
            if move || dot.is_some() {
                box(class = "menu-dot", style:background-color = dot.map(str::to_owned)) {}
            }
            box(class = "menu-choice__label") {
                text {{move || label.get()}}
            }
            box(class = "menu-value") {
                text {{move || note.map_or_else(String::new, |note| note.get())}}
            }
        }
    }
}

const ICON_GEAR: &str = r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24"><path d="M10.3 3h3.4l.5 2.6 1.7 1 2.5-.9 1.7 3-2 1.7v2l2 1.7-1.7 3-2.5-.9-1.7 1-.5 2.6h-3.4l-.5-2.6-1.7-1-2.5.9-1.7-3 2-1.7v-2l-2-1.7 1.7-3 2.5.9 1.7-1z" transform="translate(0 .5)" stroke="currentColor" stroke-width="1.8" stroke-linejoin="round" fill="none"/><circle cx="12" cy="12" r="2.8" stroke="currentColor" stroke-width="1.8" fill="none"/></svg>"#;
const ICON_NEXT: &str = r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24"><path d="M9 6l6 6-6 6" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" fill="none"/></svg>"#;
const ICON_BACK: &str = r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24"><path d="M15 6l-6 6 6 6" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" fill="none"/></svg>"#;
const ICON_TICK: &str = r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24"><path d="M5 12.5l4.5 4.5L19 7.5" stroke="currentColor" stroke-width="2.4" stroke-linecap="round" stroke-linejoin="round" fill="none"/></svg>"#;
