//! The video preset in a stream's settings menu: its row and its page.
//!
//! The auxiliary streams of a wall share one preset and all others another, so
//! what a menu sets depends on whose menu it is.

use std::rc::Rc;

use siphon_shared::settings::PresetRef;
use zgui::prelude::*;
use zgui::reactive::LocalStorage;
use zgui::reactive::Signal;
use zgui::reactive::StoredValue;
use zgui::reactive::UnsyncCallback;

use super::player_menu::MenuChoiceProps;
use super::player_menu::MenuPageProps;
use super::player_menu::MenuRowProps;
use super::settings_page::preset_options;
use crate::riffle::UiState;

/// What the row and the page are called.
const fn title(main: bool) -> &'static str {
    if main {
        "Preset"
    } else {
        "Preset for auxiliary streams"
    }
}

/// The preset in use, on the menu's first page.
#[component]
#[allow(clippy::needless_pass_by_value)]
pub(super) fn PresetRow(
    state: UiState,
    /// Whether the menu is of a stream that is not auxiliary.
    main: Signal<bool, LocalStorage>,
    /// Opens the page.
    open: UnsyncCallback<()>,
) -> impl IntoView {
    let settings = state.settings;
    let value = Signal::derive_local(move || {
        settings.with(|settings| settings.preset(main.get()).label().to_owned())
    });
    view! {
        MenuRow(
            label = Signal::derive_local(move || title(main.get()).to_owned()),
            value = value,
            open = open
        )
    }
}

/// Every preset to choose from, and what is wrong with the chosen one.
#[component]
#[allow(clippy::needless_pass_by_value)]
pub(super) fn PresetPage(
    state: UiState,
    /// Whether the menu is of a stream that is not auxiliary.
    main: Signal<bool, LocalStorage>,
    back: UnsyncCallback<()>,
) -> impl IntoView {
    let settings = state.settings;
    let library = StoredValue::new_local(Rc::clone(&state.presets));
    let chosen =
        Signal::derive_local(move || settings.with(|settings| settings.preset(main.get()).clone()));
    let options = move || library.with_value(|library| preset_options(library, &chosen.get()));
    let problems = move || library.with_value(|library| library.problems(&chosen.get()));
    let choose = move |name: String| {
        UnsyncCallback::new(move |()| {
            let picked = PresetRef::from(name.clone());
            let main = main.get_untracked();
            crate::settings::update(settings, |settings| settings.set_preset(main, picked));
        })
    };
    view! {
        MenuPage(
            title = Signal::derive_local(move || title(main.get()).to_owned()),
            back = back
        ) {
            // Over the choices: the menu grows upwards, and the choices have to
            // stay under the pointer.
            for problem in problems, key = |problem: &String| problem.clone() {
                text(class = "menu-note s-problem") {{problem}}
            }
            for option in options, key = |option: &(String, String)| option.clone() {
                MenuChoice(
                    label = option.1,
                    chosen = {
                        let name = option.0.clone();
                        Signal::derive_local(move || chosen.with(|chosen| chosen.name() == name))
                    },
                    choose = choose(option.0)
                )
            }
        }
    }
}
