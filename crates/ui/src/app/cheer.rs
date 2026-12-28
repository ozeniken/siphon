//! The menu that adds cheermotes to a message: an amount, and which cheermote
//! stands for it.

use siphon_shared::riffle::CheermoteView;
use siphon_shared::riffle::MAX_CHEERMOTE;
use siphon_shared::riffle::Request;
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

use super::ActiveRoom;
use super::ICON_BITS;
use super::ICON_CHEVRON;
use super::ViewState;
use super::display_name_for;
use super::format_balance;
use super::on_enter;
use super::tray::Tray;
use crate::riffle::UiState;

/// The amounts Twitch offers.
const AMOUNTS: [u32; 5] = [1, 100, 1_000, 5_000, 10_000];

/// The picture of a cheermote that stands for this many Bits.
fn picture(cheermote: &CheermoteView, bits: u32) -> Option<u128> {
    let reached = cheermote.tiers.iter().rev().find(|(from, _)| *from <= bits);
    reached.or_else(|| cheermote.tiers.first())?.1
}

/// The message with one more cheermote at its end.
fn with_cheer(text: &str, prefix: &str, bits: u32) -> String {
    let text = text.trim_end();
    let space = if text.is_empty() { "" } else { " " };
    format!("{text}{space}{prefix}{bits} ")
}

/// The Bits button in the message box, and the menu it opens. `write` puts a
/// text in the box.
#[component]
#[allow(clippy::needless_pass_by_value)]
pub(super) fn CheerMenu(
    state: UiState,
    view: ViewState,
    room: ActiveRoom,
    write: UnsyncCallback<String>,
) -> impl IntoView {
    let open = RwSignal::new_local(false);
    let state = StoredValue::new_local(state);
    let view = StoredValue::new_local(view);
    view! {
        Popover(open = open) {
            PopoverTrigger(variant = ButtonVariant::Ghost, class = "box-btn", a11y:label = "Cheer with Bits") {
                vector(class = "icon", prop:svg = ICON_BITS)
            }
            PopoverContent(class = "chat-menu", placement = Placement::new(Side::Top, Align::Center), offset = 10.0) {
                CheerPages(state = state.get_value(), view = view.get_value(), room = room, write = write, open = open)
            }
        }
    }
}

/// The menu's content, made anew each time it opens.
#[component]
#[allow(clippy::needless_pass_by_value)]
fn CheerPages(
    state: UiState,
    view: ViewState,
    room: ActiveRoom,
    write: UnsyncCallback<String>,
    open: RwSignal<bool, LocalStorage>,
) -> impl IntoView {
    let active = room.active;
    let all = state.cheers;
    let bits = state.bits;
    let channels = state.channels;
    let settings = state.settings;
    let images = state.emotes.paths;
    let tray = view.wall.tray;
    let draft = view.wall.chat_draft;
    let themes_open = RwSignal::new_local(false);
    let amount = RwSignal::new_local(String::new());
    if let Some(channel) = active.get_untracked()
        && !all.with_untracked(|all| matches!(all.get(&channel), Some(Ok(_))))
    {
        view.intents.send(Request::GetCheers { channel });
    }
    let offered = Signal::derive_local(move || {
        let channel = active.get()?;
        all.with(|all| all.get(&channel)?.as_ref().ok().cloned())
    });
    let note = Signal::derive_local(move || {
        let channel = active.get()?;
        all.with(|all| match all.get(&channel) {
            None => Some("Loading cheermotes…".to_owned()),
            Some(Err(why)) => Some(why.clone()),
            Some(Ok(cheers)) if !cheers.enabled => {
                Some("This channel doesn't take Bits.".to_owned())
            }
            Some(Ok(_)) => None,
        })
    });
    // The chosen cheermote, or the first global one where it isn't offered.
    let theme = Signal::derive_local(move || {
        let cheermotes = offered.get()?.cheermotes;
        let wanted = settings.with(|settings| settings.cheermote.clone());
        let named = |name: &str| {
            cheermotes
                .iter()
                .find(|cheermote| cheermote.prefix.eq_ignore_ascii_case(name))
        };
        wanted
            .and_then(|wanted| named(&wanted))
            .or_else(|| named("Cheer"))
            .or_else(|| cheermotes.first())
            .cloned()
    });
    let path = move |image: Option<u128>| images.with(|map| map.get(&image?).cloned());
    let name = Signal::derive_local(move || {
        active
            .get()
            .map_or_else(String::new, |id| display_name_for(&channels.get(), id))
    });
    let tray_state = StoredValue::new_local(state);
    let add = UnsyncCallback::new(move |bits: u32| {
        let (Some(channel), Some(theme)) = (active.get_untracked(), theme.get_untracked()) else {
            return;
        };
        if tray.tray.with_untracked(|tray| *tray != Some(Tray::Cheer)) {
            tray_state.with_value(|state| tray.open(state, channel, Tray::Cheer));
        }
        write.run(draft.with_untracked(|text| with_cheer(text, &theme.prefix, bits)));
        open.set(false);
    });
    let typed = Signal::derive_local(move || {
        let digits: String = amount.get().chars().filter(char::is_ascii_digit).collect();
        digits
            .parse()
            .ok()
            .filter(|bits| (1..=MAX_CHEERMOTE).contains(bits))
    });
    let add_typed = move || {
        if let Some(bits) = typed.get_untracked() {
            add.run(bits);
        }
    };

    view! {
        column(class = "cheer-menu") {
            if move || note.get().is_some() {
                text(class = "chat-menu-note") {{move || note.get().unwrap_or_default()}}
            } else {
            if move || themes_open.get() {
                row(class = "chat-menu-top") {
                    control(
                        class = "card-btn rewards-back",
                        tabindex = Focus::Sequential,
                        a11y:label = "Back",
                        on:click = move |_| themes_open.set(false)
                    ) {
                        vector(class = "icon", prop:svg = ICON_CHEVRON)
                    }
                    text(class = "chat-menu-title") {"Cheermote theme"}
                }
                row(class = "cheer-themes") {
                    for cheermote in move || offered.get().map_or_default(|cheers| cheers.cheermotes), key = |cheermote: &CheermoteView| (cheermote.prefix.clone(), picture(cheermote, 100)) {
                        CheerTheme(
                            name = cheermote.prefix.clone(),
                            picture = Signal::derive_local(move || path(picture(&cheermote, 100))),
                            theme = theme,
                            pick = UnsyncCallback::new(move |prefix: String| {
                                crate::settings::update(settings, |settings| settings.cheermote = Some(prefix));
                                themes_open.set(false);
                            })
                        )
                    }
                }
            } else {
                text(class = "chat-menu-title") {{move || format!("Cheer for {}", name.get())}}
                text(class = "chat-menu-label") {{move || bits.get().map_or_else(
                    || "Choose an amount to add to your message.".to_owned(),
                    |bits| format!("You have {} Bits. Choose an amount to add to your message.", format_balance(bits))
                )}}
                row(class = "cheer-amounts") {
                    for bits in move || AMOUNTS, key = |bits: &u32| *bits {
                        control(
                            class = "cheer-amount",
                            tabindex = Focus::Sequential,
                            a11y:label = format!("Add {bits} Bits"),
                            on:click = move |_| add.run(bits)
                        ) {
                            image(src = move || path(theme.with(|theme| picture(theme.as_ref()?, bits))))
                            text {{format_balance(u64::from(bits))}}
                        }
                    }
                }
                row(class = "cheer-other") {
                    Input(
                        value = amount,
                        placeholder = "Other amount",
                        class = "cheer-input",
                        on:key_down = move |ev: &mut EventCx<'_, events::KeyDown>| on_enter(ev, add_typed)
                    )
                    control(
                        class = "btn",
                        class:disabled = move || typed.get().is_none(),
                        tabindex = Focus::Sequential,
                        on:click = move |_| add_typed()
                    ) {"Add"}
                }
                control(
                    class = "cheer-theme-row",
                    tabindex = Focus::Sequential,
                    on:click = move |_| themes_open.set(true)
                ) {
                    image(src = move || path(theme.with(|theme| picture(theme.as_ref()?, 100))))
                    text(class = "chat-menu-label") {"Cheermote theme"}
                    spacer()
                    text {{move || theme.get().map_or_else(String::new, |theme| theme.prefix)}}
                }
            }
            }
        }
    }
}

#[component]
#[allow(clippy::needless_pass_by_value)]
fn CheerTheme(
    name: String,
    picture: Signal<Option<String>, LocalStorage>,
    theme: Signal<Option<CheermoteView>, LocalStorage>,
    pick: UnsyncCallback<String>,
) -> impl IntoView {
    let own = name.clone();
    let chosen = name.clone();
    view! {
        control(
            class = "cheer-theme",
            class:picked = move || theme.with(|theme| theme.as_ref().is_some_and(|theme| theme.prefix == own)),
            tabindex = Focus::Sequential,
            on:click = move |_| pick.run(chosen.clone())
        ) {
            image(src = move || picture.get())
            text(class = "cheer-theme-name") {{name}}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_amount_shows_the_highest_tier_it_reaches() {
        let cheermote = CheermoteView {
            prefix: "Cheer".to_owned(),
            tiers: vec![(1, Some(1)), (100, Some(2)), (1_000, None)],
        };
        assert_eq!(picture(&cheermote, 99), Some(1));
        assert_eq!(picture(&cheermote, 100), Some(2));
        assert_eq!(picture(&cheermote, 5_000), None);
    }

    #[test]
    fn a_cheermote_goes_to_the_end_of_the_message() {
        assert_eq!(with_cheer("", "Cheer", 100), "Cheer100 ");
        assert_eq!(with_cheer("gg ", "Kappa", 1), "gg Kappa1 ");
    }
}
