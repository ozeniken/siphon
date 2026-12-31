//! How a channel is shown: its name, its picture and its color.

use std::rc::Rc;

use siphon_shared::riffle::ChannelView;
use zgui::prelude::*;
use zgui::reactive::LocalStorage;
use zgui::reactive::RwSignal;
use zgui::reactive::Signal;
use zgui::reactive::StoredValue;

use super::colors::chat_hue;
use crate::riffle::UiState;
use crate::riffle::is_named;

/// A channel's picture, or its initials until the picture is here.
#[component]
#[allow(clippy::needless_pass_by_value)]
pub(super) fn ChannelAvatar(
    state: UiState,
    channel: RwSignal<ChannelView, LocalStorage>,
    #[prop(default = "avatar avatar-small")] class: &'static str,
) -> impl IntoView {
    let paths = state.pictures;
    let path = Signal::derive_local(move || {
        let id = channel.with(|c| c.avatar)?;
        paths.path(id)
    });
    let background = Signal::derive_local(move || {
        let hue = channel.with(|c| chat_hue(c.chat_color));
        avatar_color(hue)
    });
    view! {
        box(
            class = class,
            style:background-color = move || Some(background.get())
        ) {
            if move || path.get().is_some() {
                image(class = "avatar-img", src = move || path.get())
            } else {
                text {{move || initials(&channel.with(channel_display_name))}}
            }
        }
    }
}

/// The picture of a channel that may not be listed any more: then the initials
/// of `name`.
#[component]
#[allow(clippy::needless_pass_by_value, clippy::redundant_clone)]
pub(super) fn AvatarOf(
    state: UiState,
    id: u64,
    name: Signal<String, LocalStorage>,
    #[prop(default = "avatar avatar-small")] class: &'static str,
) -> impl IntoView {
    let channels = state.channels;
    let known = Signal::derive_local(move || find_channel(channels, id));
    let state = StoredValue::new_local(state);
    view! {
        for channel in move || known.get(), key = move |_: &RwSignal<ChannelView, LocalStorage>| id {
            ChannelAvatar(state = state.get_value(), channel = channel, class = class)
        }
        if move || known.get().is_none() {
            box(class = class, style:background-color = Some(avatar_color(fallback_hue(id)))) {
                text {{move || initials(&name.get())}}
            }
        }
    }
}

/// Whether a channel is live, read without subscribing.
pub(super) fn is_live(channels: &[RwSignal<ChannelView, LocalStorage>], id: u64) -> bool {
    channels
        .iter()
        .any(|row| row.with_untracked(|channel| channel.id == id && channel.live))
}

pub(super) fn display_name_for(
    channels: &[RwSignal<ChannelView, LocalStorage>],
    id: u64,
) -> String {
    channels
        .iter()
        .find(|row| row.with_untracked(|channel| channel.id == id))
        .map_or_else(
            || format!("#{id}"),
            |row| row.with_untracked(channel_display_name),
        )
}

/// One channel's row. Tracks the list, not the row.
pub(super) fn find_channel(
    channels: RwSignal<Rc<Vec<RwSignal<ChannelView, LocalStorage>>>, LocalStorage>,
    id: u64,
) -> Option<RwSignal<ChannelView, LocalStorage>> {
    channels
        .get()
        .iter()
        .find(|row| row.with_untracked(|channel| channel.id == id))
        .copied()
}

/// Whether a channel has no stream now.
pub(super) fn offline_signal(
    channels: RwSignal<Rc<Vec<RwSignal<ChannelView, LocalStorage>>>, LocalStorage>,
    id: u64,
) -> Signal<bool, LocalStorage> {
    Signal::derive_local(move || {
        find_channel(channels, id).is_some_and(|row| row.with(|channel| !channel.live))
    })
}

pub(super) fn name_signal(
    channels: RwSignal<Rc<Vec<RwSignal<ChannelView, LocalStorage>>>, LocalStorage>,
    id: u64,
) -> Signal<String, LocalStorage> {
    Signal::derive_local(move || {
        find_channel(channels, id)
            .map_or_else(|| format!("#{id}"), |row| row.with(channel_display_name))
    })
}

pub(super) fn hue_signal(
    channels: RwSignal<Rc<Vec<RwSignal<ChannelView, LocalStorage>>>, LocalStorage>,
    id: u64,
) -> Signal<f32, LocalStorage> {
    Signal::derive_local(move || {
        find_channel(channels, id).map_or_else(
            || fallback_hue(id),
            |row| row.with(|channel| chat_hue(channel.chat_color)),
        )
    })
}

/// What an avatar without a picture shows behind its initials.
fn avatar_color(hue: f32) -> String {
    format!("oklch(0.540 0.110 {hue:.1})")
}

/// What a tile without a picture shows behind its initials.
pub(super) fn tile_gradient(hue: f32) -> String {
    format!(
        "radial-gradient(120% 150% at 30% 15%, oklch(0.453 0.078 {hue:.1}), transparent 65%), linear-gradient(150deg, oklch(0.364 0.048 {hue:.1}), oklch(0.251 0.022 {hue:.1}))"
    )
}

pub(super) fn channel_display_name(channel: &ChannelView) -> String {
    if channel.display_name.is_empty() {
        channel.login.clone()
    } else {
        channel.display_name.clone()
    }
}

pub(super) const fn fallback_hue(id: u64) -> f32 {
    ((id.wrapping_mul(137)) % 360) as f32
}

/// The followed channel somebody typed the login or name of.
pub(super) fn channel_named(
    channels: RwSignal<Rc<Vec<RwSignal<ChannelView, LocalStorage>>>, LocalStorage>,
    name: &str,
) -> Option<u64> {
    let rows = channels.get_untracked();
    rows.iter().find_map(|row| {
        row.with_untracked(|channel| {
            (channel.followed && is_named(channel, name)).then_some(channel.id)
        })
    })
}

pub(super) fn initials(display_name: &str) -> String {
    let mut initials = display_name
        .split_whitespace()
        .filter_map(|part| part.chars().next())
        .take(2)
        .collect::<String>();
    if initials.is_empty() {
        initials = display_name.chars().take(2).collect();
    }
    initials.to_uppercase()
}
