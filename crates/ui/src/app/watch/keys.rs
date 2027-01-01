//! The keys of the Watch page.

use std::time::Duration;

use siphon_shared::settings::PresetRef;
use zgui::prelude::*;
use zgui::view::focused_node;
use zgui::vocab::Key;
use zgui::vocab::NamedKey;
use zgui_ui::prelude::*;

use super::full_screen::toggle_fill;
use super::full_screen::toggle_mini;
use super::full_screen::toggle_wall_fullscreen;
use crate::app::ViewState;
use crate::app::channels::is_live;
use crate::app::engine::subject;
use crate::app::settings_page::preset_options;
use crate::app::wall::Wall;
use crate::app::wall::shown_tiles;
use crate::riffle::UiState;

/// What the arrow keys seek by, and what J and L do.
const ARROW_SEEK_MS: i64 = 5_000;

const LONG_SEEK_MS: i64 = 10_000;

/// What the up and down keys change the volume by.
const VOLUME_STEP: f32 = 0.05;

/// Whether the keyboard is in a control inside `part` because that was clicked.
fn clicked_control(part: NodeRef, wall: &Wall) -> bool {
    !wall.controls.tabbed.get()
        && focused_node()
            .get_untracked()
            .is_some_and(|node| part.contains(node))
}

/// Whether a key is the player's before the control that has the keyboard sees it.
///
/// A click leaves the keyboard in what was clicked, and Space would press that again
/// and the arrows move a clicked slider. Somebody who got there with Tab means the
/// control, and an open menu keeps its keys.
pub(in crate::app) fn clicked_control_key(key: &Key, wall: &Wall) -> bool {
    match key {
        Key::Named(NamedKey::Space) => {
            clicked_control(wall.controls.page, wall) && !focus_is_text_entry()
        }
        Key::Named(
            NamedKey::ArrowLeft
            | NamedKey::ArrowRight
            | NamedKey::ArrowUp
            | NamedKey::ArrowDown
            | NamedKey::End,
        ) => clicked_control(wall.controls.area, wall),
        _ => false,
    }
}

/// The player's keys, for the stream under the pointer or else the first primary
/// one. A control that uses a key itself,
/// such as a slider, does not let it get here, unless it was clicked: see
/// [`clicked_control_key`]. Tells whether the key did something.
pub(in crate::app) fn player_key(
    ev: &EventCx<'_, events::KeyDown>,
    window: &WindowHandle,
    state: &UiState,
    view: &ViewState,
    toasts: Option<&ToastQueue>,
) -> bool {
    let modifiers = ev.modifiers;
    if focus_is_text_entry() || modifiers.control() || modifiers.alt() || modifiers.meta() {
        return false;
    }
    let wall = &view.wall;
    let channels = state.channels.get_untracked();
    let members: Vec<(u64, bool)> = wall
        .members(&channels)
        .into_iter()
        .map(|id| (id, is_live(&channels, id)))
        .collect();
    if wall.browse.with_untracked(Option::is_some) {
        return false;
    }
    let shown = wall.past.playing.with_untracked(|past| {
        past.as_ref().map_or_else(
            || shown_tiles(&members, wall.chat.active.get_untracked()),
            |past| vec![past.channel()],
        )
    });
    let shown = wall.on_screen(&shown);
    let pointed = wall.controls.pointed.get_untracked();
    let Some(id) = wall
        .primary
        .with_untracked(|primary| subject(&shown, pointed, primary))
    else {
        return false;
    };
    let volume = |by: f32| {
        wall.sound
            .set_volume(id, (wall.sound.gain_for(id) + by).clamp(0.0, 1.0));
    };
    match &ev.key {
        // Space on a button reached with Tab presses it.
        Key::Named(NamedKey::Space)
            if clicked_control(wall.controls.page, wall)
                || focused_node().get_untracked().is_none() =>
        {
            if !ev.repeat {
                wall.toggle_paused(id);
            }
        }
        Key::Named(NamedKey::ArrowLeft) => view.seek_by.run((id, -ARROW_SEEK_MS)),
        Key::Named(NamedKey::ArrowRight) => view.seek_by.run((id, ARROW_SEEK_MS)),
        Key::Named(NamedKey::ArrowUp) => volume(VOLUME_STEP),
        Key::Named(NamedKey::ArrowDown) => volume(-VOLUME_STEP),
        Key::Named(NamedKey::End) => view.seek_live.run(id),
        Key::Character(key) if !modifiers.shift() => match key.to_lowercase().as_str() {
            "j" => view.seek_by.run((id, -LONG_SEEK_MS)),
            "l" => view.seek_by.run((id, LONG_SEEK_MS)),
            "k" if ev.repeat => {}
            "k" => wall.toggle_paused(id),
            "m" => wall.sound.toggle_mute(id),
            "f" => toggle_fill(window, wall, id),
            "i" => toggle_mini(window, wall, id),
            _ => return false,
        },
        Key::Character(key) if key.eq_ignore_ascii_case("p") => {
            next_preset(state, !wall.auxiliary(&shown).contains(&id), toasts);
        }
        Key::Character(key) if key.eq_ignore_ascii_case("f") => {
            toggle_wall_fullscreen(window, wall);
        }
        _ => return false,
    }
    wall.controls.keys_used.set(true);
    wall.controls.idle.set(false);
    ev.prevent_default();
    true
}

/// Ctrl+F opens the search in the saved chat, also while something is typed, and
/// brings the chat out for it. Tells whether it was that.
pub(in crate::app) fn search_key(
    ev: &EventCx<'_, events::KeyDown>,
    window: &WindowHandle,
    wall: &Wall,
) -> bool {
    let modifiers = ev.modifiers;
    let only_control =
        modifiers.control() && !(modifiers.shift() || modifiers.alt() || modifiers.meta());
    let is_f = matches!(&ev.key, Key::Character(key) if key.eq_ignore_ascii_case("f"));
    if !(only_control && is_f) || wall.screen.mini.on().get_untracked() {
        return false;
    }
    if window.fullscreen().get_untracked().is_some() {
        wall.chat.open.set(true);
    } else {
        wall.chat.closed.set(false);
    }
    wall.chat.searching.set(true);
    wall.chat.search_again.notify();
    ev.prevent_default();
    true
}

/// Gives the auxiliary streams, or all others for `main`, the next preset of the
/// list, and says which.
fn next_preset(state: &UiState, main: bool, toasts: Option<&ToastQueue>) {
    let chosen = state
        .settings
        .with_untracked(|settings| settings.preset(main).clone());
    let options = preset_options(&state.presets, &chosen);
    let at = options.iter().position(|(name, _)| name == chosen.name());
    let next = at.map_or(0, |at| (at + 1) % options.len());
    let Some((name, label)) = options.into_iter().nth(next) else {
        return;
    };
    crate::settings::update(state.settings, |settings| {
        settings.set_preset(main, PresetRef::from(name));
    });
    if let Some(toasts) = toasts {
        toasts.push(Toast::new(label).duration(Duration::from_secs(2)));
    }
}
