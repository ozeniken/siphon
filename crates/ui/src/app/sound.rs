//! Where the sound goes: the choice of an output device, in Settings and in a
//! stream's menu.
//!
//! It is one choice for every stream. The players do the rest
//! (`decode/player.rs`), and play on the system's default device while the chosen
//! one is not connected.

use std::cell::Cell;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::PoisonError;
use std::time::Duration;
use std::time::Instant;

use siphon_shared::settings::ClientSettings;
use siphon_shared::settings::SoundOutput;
use zgui::prelude::*;
use zgui::reactive::LocalStorage;
use zgui::reactive::RwSignal;
use zgui::reactive::Signal;
use zgui::reactive::UnsyncCallback;
use zgui::reactive::on_cleanup_local;
use zgui_ui::prelude::*;

use super::player_menu::MenuChoiceProps;
use super::player_menu::MenuPageProps;
use super::player_menu::MenuRowProps;

/// What no choice is called.
const SYSTEM_DEFAULT: &str = "System default";

/// How often the list is read again while it is on screen.
const LOOK_AGAIN: Duration = Duration::from_secs(2);

/// The output devices of this PC. They are read on a thread, because a driver
/// can take its time, and only while something shows them.
#[derive(Clone)]
pub(super) struct Outputs {
    list: RwSignal<Vec<SoundOutput>, LocalStorage>,
    arrived: Arc<Mutex<Option<Vec<SoundOutput>>>>,
    /// How many places show the list.
    shown: Rc<Cell<u32>>,
    looking: Rc<Cell<bool>>,
    look_at: Rc<Cell<Option<Instant>>>,
}

impl Outputs {
    pub(super) fn new() -> Self {
        Self {
            list: RwSignal::new_local(Vec::new()),
            arrived: Arc::default(),
            shown: Rc::default(),
            looking: Rc::default(),
            look_at: Rc::default(),
        }
    }

    /// Keeps the list up to date until the component that calls this is gone.
    fn show(&self) {
        self.shown.set(self.shown.get() + 1);
        self.look_at.set(None);
        let shown = Rc::clone(&self.shown);
        on_cleanup_local(move || shown.set(shown.get().saturating_sub(1)));
    }

    /// Called on every tick: takes a list that arrived, and asks for the next.
    pub(super) fn refresh(&self) {
        let arrived = self
            .arrived
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(list) = arrived {
            self.looking.set(false);
            if self.list.with_untracked(|old| *old != list) {
                self.list.set(list);
            }
        }
        let now = Instant::now();
        let due = self.look_at.get().is_none_or(|at| at <= now);
        if self.shown.get() == 0 || self.looking.get() || !due {
            return;
        }
        self.look_at.set(Some(now + LOOK_AGAIN));
        let arrived = Arc::clone(&self.arrived);
        let look = move || {
            let list = crate::decode::sound_outputs();
            *arrived.lock().unwrap_or_else(PoisonError::into_inner) = Some(list);
        };
        let thread = std::thread::Builder::new().name("siphon-outputs".to_owned());
        self.looking.set(thread.spawn(look).is_ok());
    }

    /// Everything to choose from, with its label. A chosen device that is not
    /// connected stays in the list.
    fn options(&self, chosen: Option<&SoundOutput>) -> Vec<(Option<SoundOutput>, String)> {
        self.list.with(|list| options(list, chosen))
    }
}

fn options(
    list: &[SoundOutput],
    chosen: Option<&SoundOutput>,
) -> Vec<(Option<SoundOutput>, String)> {
    let connected = list
        .iter()
        .map(|output| (Some(output.clone()), output.name.clone()));
    let missing = chosen
        // Nothing is missing from a list that is not here yet.
        .filter(|chosen| !list.is_empty() && list.iter().all(|output| output.id != chosen.id));
    let unread = chosen.filter(|_| list.is_empty());
    std::iter::once((None, SYSTEM_DEFAULT.to_owned()))
        .chain(connected)
        .chain(unread.map(|output| (Some(output.clone()), output.name.clone())))
        .chain(missing.map(|output| {
            let label = format!("{} (not connected)", output.name);
            (Some(output.clone()), label)
        }))
        .collect()
}

/// A device's place in a select, which has only texts. The default has one too:
/// a select takes an empty text for no choice, and then shows another option.
fn value_of(output: Option<&SoundOutput>) -> String {
    output.map_or_else(|| "system-default".to_owned(), |output| output.id.clone())
}

fn chosen_in(
    settings: RwSignal<ClientSettings, LocalStorage>,
) -> Signal<Option<SoundOutput>, LocalStorage> {
    Signal::derive_local(move || settings.with(|settings| settings.sound_output.clone()))
}

/// The choice in Settings.
#[component]
#[allow(clippy::needless_pass_by_value)]
pub(super) fn SoundSelect(
    settings: RwSignal<ClientSettings, LocalStorage>,
    outputs: Outputs,
) -> impl IntoView {
    outputs.show();
    let chosen = chosen_in(settings);
    let options = Signal::derive_local(move || outputs.options(chosen.get().as_ref()));
    let value = Binding::controlled(
        Signal::derive_local(move || chosen.with(|chosen| value_of(chosen.as_ref()))),
        move |picked: String| {
            let picked = options
                .get_untracked()
                .into_iter()
                .find(|(output, _)| value_of(output.as_ref()) == picked);
            if let Some((output, _)) = picked {
                crate::settings::update(settings, |settings| settings.sound_output = output);
            }
        },
    );
    view! {
        row(class = "setting-row last") {
            column(class = "s-label") {
                text(class = "s-label__name") {"Sound output"}
                text(class = "s-sub") {"Where streams are heard."}
            }
            NativeSelect(value = value, class = "setting-select", a11y:label = "Sound output") {
                for option in move || options.get(), key = |option: &(Option<SoundOutput>, String)| option.clone() {
                    NativeSelectOption(value = value_of(option.0.as_ref())) {{option.1}}
                }
            }
        }
    }
}

/// The device in use, on the first page of a stream's menu.
#[component]
pub(super) fn SoundRow(
    settings: RwSignal<ClientSettings, LocalStorage>,
    /// Opens the page.
    open: UnsyncCallback<()>,
) -> impl IntoView {
    let chosen = chosen_in(settings);
    let value = Signal::derive_local(move || {
        chosen
            .get()
            .map_or_else(|| SYSTEM_DEFAULT.to_owned(), |output| output.name)
    });
    view! {
        MenuRow(label = "Sound output", value = value, open = open)
    }
}

/// Every device to choose from.
#[component]
#[allow(clippy::needless_pass_by_value)]
pub(super) fn SoundPage(
    settings: RwSignal<ClientSettings, LocalStorage>,
    outputs: Outputs,
    back: UnsyncCallback<()>,
) -> impl IntoView {
    outputs.show();
    let chosen = chosen_in(settings);
    let options = move || outputs.options(chosen.get().as_ref());
    let choose = move |output: Option<SoundOutput>| {
        UnsyncCallback::new(move |()| {
            crate::settings::update(settings, |settings| {
                settings.sound_output.clone_from(&output);
            });
        })
    };
    view! {
        MenuPage(title = "Sound output", back = back) {
            for option in options, key = |option: &(Option<SoundOutput>, String)| option.clone() {
                MenuChoice(
                    label = option.1,
                    chosen = {
                        let own = value_of(option.0.as_ref());
                        Signal::derive_local(move || chosen.with(|chosen| value_of(chosen.as_ref()) == own))
                    },
                    choose = choose(option.0)
                )
            }
            text(class = "menu-note") {"For every stream."}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn output(id: &str, name: &str) -> SoundOutput {
        SoundOutput {
            id: id.to_owned(),
            name: name.to_owned(),
        }
    }

    #[test]
    fn the_default_is_a_choice_of_its_own() {
        assert!(!value_of(None).is_empty());
    }

    #[test]
    fn a_chosen_device_stays_in_the_list() {
        let list = [output("a", "Speakers"), output("b", "Headphones")];
        let labels = |list: &[SoundOutput], chosen: Option<&SoundOutput>| -> Vec<String> {
            let options = options(list, chosen);
            options.into_iter().map(|(_, label)| label).collect()
        };
        let connected = ["System default", "Speakers", "Headphones"];
        assert_eq!(labels(&list, None), connected);
        assert_eq!(labels(&list, Some(&list[1])), connected);
        let gone = output("c", "TV");
        assert_eq!(labels(&list, Some(&gone))[3], "TV (not connected)");
        assert_eq!(labels(&[], Some(&gone)), ["System default", "TV"]);
    }
}
