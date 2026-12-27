//! The menu that changes how the account looks in chat: its badge everywhere,
//! its badge in this channel, and the color of its name.

use std::collections::HashMap;
use std::rc::Rc;

use siphon_shared::riffle::BadgeChoices;
use siphon_shared::riffle::BadgeId;
use siphon_shared::riffle::ChatBadge;
use siphon_shared::riffle::ChatColor;
use siphon_shared::riffle::IdentityChange;
use siphon_shared::riffle::IdentityView;
use siphon_shared::riffle::Request;
use zgui::prelude::*;
use zgui::reactive::LocalStorage;
use zgui::reactive::RenderEffect;
use zgui::reactive::RwSignal;
use zgui::reactive::Signal;
use zgui::reactive::StoredValue;
use zgui::reactive::UnsyncCallback;
use zgui_ui::prelude::*;
use zgui_ui_primitives::Align;
use zgui_ui_primitives::Placement;
use zgui_ui_primitives::Side;

use super::ActiveRoom;
use super::ViewState;
use super::badge_name;
use super::display_name_for;
use super::sender_css_color;
use crate::riffle::Redemption;
use crate::riffle::UiState;

/// The colors every account can have, in Twitch's order.
const COLORS: [(&str, u32); 15] = [
    ("Red", 0x00ff_0000),
    ("Blue", 0x0000_00ff),
    ("Green", 0x0000_8000),
    ("Firebrick", 0x00b2_2222),
    ("Coral", 0x00ff_7f50),
    ("Yellow Green", 0x009a_cd32),
    ("Orange Red", 0x00ff_4500),
    ("Sea Green", 0x002e_8b57),
    ("Goldenrod", 0x00da_a520),
    ("Chocolate", 0x00d2_691e),
    ("Cadet Blue", 0x005f_9ea0),
    ("Dodger Blue", 0x001e_90ff),
    ("Hot Pink", 0x00ff_69b4),
    ("Blue Violet", 0x008a_2be2),
    ("Spring Green", 0x0000_ff7f),
];

fn id_of(badge: &ChatBadge) -> BadgeId {
    BadgeId {
        set: badge.set.clone(),
        version: badge.version.clone(),
    }
}

/// The badge at the left end of the message box, and the menu it opens.
#[component]
#[allow(clippy::needless_pass_by_value)]
pub(super) fn IdentityMenu(state: UiState, view: ViewState, room: ActiveRoom) -> impl IntoView {
    let images = state.emotes.paths;
    let identities = state.identities;
    let auth = state.auth;
    let active = room.active;
    // The button shows the badge worn here, so it is read with the room.
    let intents = Rc::clone(&view.intents);
    let read = RenderEffect::new(move |before: Option<Option<u64>>| {
        let signed_in = auth.with(|auth| auth.account.is_some());
        let channel = active.get().filter(|_| signed_in);
        let missing = channel.filter(|id| !identities.with(|all| all.contains_key(id)));
        if let Some(channel) = missing
            && before != Some(missing)
        {
            intents.send(Request::GetIdentity { channel });
        }
        missing
    });
    let _read = StoredValue::new_local(read);
    let badge = Signal::derive_local(move || {
        let channel = active.get()?;
        let image = identities.with(|all| {
            let worn = &all.get(&channel)?.as_ref().ok()?.worn;
            worn.iter().rev().find_map(|badge| badge.image)
        })?;
        images.with(|map| map.get(&image).cloned())
    });
    let state = StoredValue::new_local(state);
    let view = StoredValue::new_local(view);
    view! {
        Popover {
            PopoverTrigger(variant = ButtonVariant::Ghost, class = "box-btn", a11y:label = "Chat identity") {
                if move || badge.get().is_some() {
                    image(class = "box-badge", src = move || badge.get())
                } else {
                    vector(class = "icon", prop:svg = ICON_PERSON)
                }
            }
            PopoverContent(class = "chat-menu", placement = Placement::new(Side::Top, Align::Start), offset = 10.0) {
                IdentityPage(state = state.get_value(), view = view.get_value(), room = room)
            }
        }
    }
}

/// The menu's content, made anew each time it opens.
#[component]
#[allow(clippy::needless_pass_by_value)]
fn IdentityPage(state: UiState, view: ViewState, room: ActiveRoom) -> impl IntoView {
    let active = room.active;
    let identities = state.identities;
    let progress = state.identity_change;
    let channels = state.channels;
    let intents = Rc::clone(&view.intents);
    if let Some(channel) = active.get_untracked() {
        // It can have changed on Twitch's page.
        intents.send(Request::GetIdentity { channel });
    }
    if progress.get_untracked() != Some(Redemption::Waiting) {
        progress.set(None);
    }
    let identity = Signal::derive_local(move || {
        let channel = active.get()?;
        identities.with(|all| all.get(&channel)?.as_ref().ok().cloned())
    });
    let failure = Signal::derive_local(move || {
        let channel = active.get()?;
        identities.with(|all| all.get(&channel)?.as_ref().err().cloned())
    });
    let waiting = Signal::derive_local(move || progress.get() == Some(Redemption::Waiting));
    let change = UnsyncCallback::new(move |change: IdentityChange| {
        let Some(channel) = active.get_untracked() else {
            return;
        };
        if !waiting.get_untracked() && intents.send(Request::ChangeIdentity { channel, change }) {
            progress.set(Some(Redemption::Waiting));
        }
    });
    let global =
        Signal::derive_local(move || identity.get().map_or_default(|identity| identity.global));
    let channel =
        Signal::derive_local(move || identity.get().map_or_default(|identity| identity.channel));
    let own = Binding::controlled(
        Signal::derive_local(move || channel.get().chosen.is_some()),
        move |on: bool| {
            let first = channel.get_untracked().offered.first().map(id_of);
            if !on || first.is_some() {
                change.run(IdentityChange::ChannelBadge(first.filter(|_| on)));
            }
        },
    );
    let name = Signal::derive_local(move || {
        active
            .get()
            .map_or_else(String::new, |id| display_name_for(&channels.get(), id))
    });
    let color = Signal::derive_local(move || {
        identity.with(|identity| match identity.as_ref()?.color? {
            ChatColor::Twitch(rgb) => Some(rgb),
            ChatColor::Generated { .. } => None,
        })
    });
    let images = state.emotes.paths;

    view! {
        column(class = "identity", class:waiting = move || waiting.get()) {
            if move || identity.get().is_none() {
                text(class = "chat-menu-note") {{move || failure.get().unwrap_or_else(|| "Loading your badges…".to_owned())}}
            } else {
                row(class = "identity-preview") {
                    for badge in move || identity.get().map_or_default(|identity| identity.worn), key = |badge: &ChatBadge| (id_of(badge), badge.image) {
                        image(class = "identity-worn", src = move || images.with(|map| map.get(&badge.image?).cloned()))
                    }
                    text(class = "chat-sender", style:color = move || identity.with(|identity| identity.as_deref().map(name_color))) {
                        {move || identity.with(|identity| identity.as_deref().map_or_else(String::new, |identity| identity.display_name.clone()))}
                    }
                }
                text(class = "chat-menu-head") {"Global badge"}
                BadgeGrid(
                    images = images,
                    choices = global,
                    optional = true,
                    pick = UnsyncCallback::new(move |badge| change.run(IdentityChange::GlobalBadge(badge)))
                )
                if move || !channel.get().offered.is_empty() {
                    text(class = "chat-menu-head") {{move || format!("Badge for {}", name.get())}}
                    row(class = "identity-own") {
                        text(class = "chat-menu-label") {"Use custom badge for this channel"}
                        Switch(size = SwitchSize::Sm, checked = own, disabled = waiting, a11y:label = "Use custom badge for this channel")
                    }
                    BadgeGrid(
                        images = images,
                        choices = channel,
                        optional = false,
                        pick = UnsyncCallback::new(move |badge| change.run(IdentityChange::ChannelBadge(badge)))
                    )
                }
                text(class = "chat-menu-head") {"Name color"}
                row(class = "identity-colors") {
                    for choice in move || COLORS, key = |color: &(&str, u32)| color.1 {
                        control(
                            class = "swatch",
                            class:picked = move || color.get() == Some(choice.1),
                            tabindex = Focus::Sequential,
                            a11y:label = choice.0,
                            style:background-color = move || Some(format!("#{:06x}", choice.1)),
                            on:click = move |_| change.run(IdentityChange::Color(ChatColor::Twitch(choice.1)))
                        ) {}
                    }
                }
                if move || matches!(progress.get(), Some(Redemption::Refused(_))) {
                    text(class = "reward-refused") {{move || match progress.get() {
                        Some(Redemption::Refused(why)) => why,
                        _ => String::new(),
                    }}}
                }
            }
        }
    }
}

fn name_color(identity: &IdentityView) -> String {
    sender_css_color(identity.color, &identity.login)
}

/// The badges of one place, to choose one of.
#[component]
#[allow(clippy::needless_pass_by_value)]
fn BadgeGrid(
    images: RwSignal<Rc<HashMap<u128, String>>, LocalStorage>,
    choices: Signal<BadgeChoices, LocalStorage>,
    /// Whether wearing none is a choice.
    optional: bool,
    pick: UnsyncCallback<Option<BadgeId>>,
) -> impl IntoView {
    let chosen = Signal::derive_local(move || choices.get().chosen);
    view! {
        row(class = "badge-grid") {
            if move || optional {
                control(
                    class = "badge-choice",
                    class:picked = move || chosen.get().is_none(),
                    tabindex = Focus::Sequential,
                    a11y:label = "No badge",
                    on:click = move |_| pick.run(None)
                ) {
                    vector(class = "icon", prop:svg = ICON_NONE)
                }
            }
            for badge in move || choices.get().offered, key = |badge: &ChatBadge| (id_of(badge), badge.image) {
                BadgeChoice(badge = badge.clone(), chosen = chosen, pick = pick, picture = Signal::derive_local(move || {
                    images.with(|map| map.get(&badge.image?).cloned())
                }))
            }
        }
    }
}

#[component]
#[allow(clippy::needless_pass_by_value)]
fn BadgeChoice(
    badge: ChatBadge,
    chosen: Signal<Option<BadgeId>, LocalStorage>,
    pick: UnsyncCallback<Option<BadgeId>>,
    picture: Signal<Option<String>, LocalStorage>,
) -> impl IntoView {
    let id = id_of(&badge);
    let title = badge_name(&badge);
    let own = id.clone();
    let label = title.clone();
    view! {
        Tooltip {
            TooltipTrigger {
                control(
                    class = "badge-choice",
                    class:picked = move || chosen.with(|chosen| chosen.as_ref() == Some(&own)),
                    tabindex = Focus::Sequential,
                    a11y:label = label.clone(),
                    on:click = move |_| pick.run(Some(id.clone()))
                ) {
                    image(src = move || picture.get())
                }
            }
            TooltipContent {{title.clone()}}
        }
    }
}

const ICON_PERSON: &str = r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24"><circle cx="12" cy="8" r="4" stroke="currentColor" stroke-width="2" fill="none"/><path d="M4 20c1-4 4-6 8-6s7 2 8 6" stroke="currentColor" stroke-width="2" stroke-linecap="round" fill="none"/></svg>"#;
const ICON_NONE: &str = r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24"><circle cx="12" cy="12" r="8" stroke="currentColor" stroke-width="2" fill="none"/><path d="M6.500 17.500L17.500 6.500" stroke="currentColor" stroke-width="2" stroke-linecap="round" fill="none"/></svg>"#;
