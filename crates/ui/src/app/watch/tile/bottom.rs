//! The row of controls at the bottom of a tile.

use zgui::prelude::*;
use zgui::reactive::LocalStorage;
use zgui::reactive::Signal;
use zgui_ui::prelude::*;

use super::COMPACT;
use super::MUTABLE;
use super::TileUi;
use super::Toggle;
use crate::app::icons::ICON_FS_COMPRESS;
use crate::app::icons::ICON_FS_EXPAND;
use crate::app::icons::ICON_PAUSE;
use crate::app::icons::ICON_PLAY;
use crate::app::icons::ICON_SPEAKER;
use crate::app::icons::ICON_SPEAKER_MUTED;
use crate::app::mini::ICON_MINI;
use crate::app::player_menu::PlayerMenuProps;
use crate::app::watch::readout::Playback;
use crate::app::watch::readout::Readout;
use crate::app::watch::readout::lag_label;

const ICON_SKIP: &str = r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24"><path d="M5 5l11 7-11 7z" fill="currentColor"/><path d="M19 5v14" stroke="currentColor" stroke-width="2.4" stroke-linecap="round" fill="none"/></svg>"#;
const ICON_CATCH_UP: &str = r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24"><path d="M3 5l9 7-9 7zM12 5l9 7-9 7z" fill="currentColor"/></svg>"#;

/// How many seconds behind live a stream can be kept. 0 is as close as it gets.
const LIVE_TARGETS: [u8; 9] = [0, 2, 3, 5, 8, 10, 15, 20, 30];

fn target_label(seconds: u8) -> String {
    if seconds == 0 {
        "As little as possible".to_owned()
    } else {
        format!("{seconds} seconds")
    }
}

/// The controls of a stream.
#[component]
pub(super) fn TileControls(tile: TileUi, readout: Signal<Readout, LocalStorage>) -> impl IntoView {
    let TileUi {
        id,
        state,
        view,
        offline,
        playback,
        playing,
        paused,
        place,
        alone,
        main,
        mini_on,
        menu_open,
        clicked,
        ..
    } = tile;
    let recorded = tile.recorded();
    // None too while a recording that can't be played is all there is to show.
    let recorded_from =
        Signal::derive_local(move || playback.with(|playback| playback.recorded_from_ms));
    let behind = Signal::derive_local(move || playback.with(Playback::behind_ms));
    let has_lag = Signal::derive_local(move || playback.with(|playback| playback.lag_ms.is_some()));
    let compact = Signal::derive_local(move || place.get().width < COMPACT);
    let mutable = Signal::derive_local(move || place.get().width >= MUTABLE);
    let (sound, seek_live) = view.with_value(|view| (view.wall.sound.clone(), view.seek_live));
    let (all_muted, gain, solo) = (sound.muted, sound.gain, sound.solo);
    let muted = Signal::derive_local(move || {
        all_muted.with(|muted| muted.get(&id).copied().unwrap_or(false))
    });
    let volume = Signal::derive_local(move || {
        if muted.get() {
            0.0
        } else {
            f64::from(gain.with(|gain| gain.get(&id).copied().unwrap_or(1.0))).min(1.0)
        }
    });
    let volume_binding =
        Binding::controlled(volume, move |value: f64| sound.set_volume(id, value as f32));
    let soloed = Signal::derive_local(move || solo.with(|solo| solo.contains_key(&id)));
    // Whether this video alone has the screen.
    let window = tile.window.get_value();
    let fills = Signal::derive_local(move || window.fullscreen().get().is_some() && alone.get());

    view! {
        row(class = "tile-controls") {
            if move || !offline.get() {
                control(
                    class = "icon-btn",
                    tabindex = Focus::Sequential,
                    a11y:label = move || if paused.get() { "Play" } else { "Pause" },
                    on:click = move |_| tile.change(|wall| wall.toggle_paused(id))
                ) {
                    if move || paused.get() {
                        vector(class = "icon", prop:svg = ICON_PLAY)
                    } else {
                        vector(class = "icon", prop:svg = ICON_PAUSE)
                    }
                }
            }
            if move || mutable.get() {
                control(
                    class = "icon-btn",
                    tabindex = Focus::Sequential,
                    a11y:label = move || if muted.get() { "Unmute" } else { "Mute" },
                    on:click = move |_| tile.change(|wall| wall.sound.toggle_mute(id))
                ) {
                    if move || muted.get() || volume.get() <= 0.0 {
                        vector(class = "icon", prop:svg = ICON_SPEAKER_MUTED)
                    } else {
                        vector(class = "icon", prop:svg = ICON_SPEAKER)
                    }
                }
            }
            Slider(
                value = volume_binding,
                min = 0.0,
                max = 1.0,
                step = 0.05,
                label = "Volume",
                class = "tile-volume"
            )
            if move || !alone.get() {
                control(
                    class = "text-btn tile-solo",
                    class:on = move || soloed.get(),
                    class:clicked = move || clicked.get() == Some(Toggle::Solo),
                    tabindex = Focus::Sequential,
                    a11y:label = move || if soloed.get() { "Hear every stream" } else { "Hear only this stream" },
                    on:pointer_leave = move |_| clicked.set(None),
                    on:click = move |_| tile.toggle(Toggle::Solo)
                ) {"Solo"}
            }
            if move || recorded_from.get().is_some() {
                text(class = "tile-behind") {
                    {move || {
                        let start_ms = recorded_from.get().unwrap_or_default();
                        readout.get().time_label(start_ms)
                    }}
                }
            }
            if move || playing.get() && !recorded.get() && !paused.get() && behind.get().is_none() {
                row(class = "tile-live") {
                    box(class = "tile-live__dot") {}
                    text(class = "tile-live__word") {"LIVE"}
                }
            }
            if move || playing.get() && has_lag.get() {
                LagMenu(tile = tile, readout = readout)
            }
            if move || !recorded.get() && (behind.get().is_some() || paused.get()) {
                control(
                    class = "text-btn tile-skip",
                    tabindex = Focus::Sequential,
                    a11y:label = "Skip to live",
                    on:click = move |_| seek_live.run(id)
                ) {
                    if move || compact.get() {
                        vector(class = "icon", prop:svg = ICON_SKIP)
                    } else {
                        text {"Skip to live"}
                    }
                }
            }
            spacer()
            if move || !offline.get() && !recorded.get() {
                CatchUpButton(tile = tile, readout = readout, compact = compact)
            }
            if move || !offline.get() {
                PlayerMenu(id = id, state = state.get_value(), view = view.get_value(), alone = alone, main = main, open = menu_open)
            }
            if move || !mini_on.get() {
                control(
                    class = "icon-btn tile-extra",
                    tabindex = Focus::Sequential,
                    a11y:label = "Mini player",
                    on:click = move |_| tile.toggle_mini()
                ) {
                    vector(class = "icon", prop:svg = ICON_MINI)
                }
            }
            control(
                class = "icon-btn",
                tabindex = Focus::Sequential,
                a11y:label = move || if fills.get() { "Leave full screen" } else { "Full screen" },
                on:click = move |_| tile.toggle_fill()
            ) {
                if move || fills.get() {
                    vector(class = "icon", prop:svg = ICON_FS_COMPRESS)
                } else {
                    vector(class = "icon", prop:svg = ICON_FS_EXPAND)
                }
            }
        }
    }
}

/// How far behind live a stream is. A right-click picks how far it is kept.
#[component]
fn LagMenu(tile: TileUi, readout: Signal<Readout, LocalStorage>) -> impl IntoView {
    let id = tile.id;
    let target_open = tile.target_open;
    let wall = tile.view.with_value(|view| view.wall.clone());
    let settings = wall.settings;
    let live_target =
        Signal::derive_local(move || settings.with(|settings| settings.channel(id).live_target));
    let target_choice = Binding::controlled(
        Signal::derive_local(move || live_target.get().unwrap_or(0).to_string()),
        move |seconds: String| {
            let seconds = seconds.parse().ok().filter(|seconds| *seconds > 0);
            wall.set_live_target(id, seconds);
        },
    );

    view! {
        ContextMenu(open = target_open) {
            ContextMenuTrigger(class = "text-btn tile-behind tile-lag", class:on = move || live_target.get().is_some()) {
                text {{move || readout.get().lag_ms.map_or_else(String::new, lag_label)}}
            }
            ContextMenuContent {
                MenuLabel {"Stay behind live by"}
                MenuRadioGroup(value = target_choice, label = "Stay behind live by") {
                    for seconds in move || LIVE_TARGETS, key = |seconds: &u8| *seconds {
                        MenuRadioItem(value = seconds.to_string()) {{target_label(seconds)}}
                    }
                }
            }
        }
    }
}

/// Keeps a stream at the live edge, and says when it gets there.
#[component]
fn CatchUpButton(
    tile: TileUi,
    readout: Signal<Readout, LocalStorage>,
    /// Whether there is room for an icon only.
    compact: Signal<bool, LocalStorage>,
) -> impl IntoView {
    let clicked = tile.clicked;
    let catching_up = tile.view.with_value(|view| view.wall.catching_up(tile.id));

    view! {
        Tooltip {
            TooltipTrigger {
                control(
                    class = "text-btn tile-catch-up",
                    class:on = move || catching_up.get(),
                    class:clicked = move || clicked.get() == Some(Toggle::CatchUp),
                    tabindex = Focus::Sequential,
                    a11y:label = "Catch up: play faster to stay at the live edge",
                    on:pointer_leave = move |_| clicked.set(None),
                    on:click = move |_| tile.toggle(Toggle::CatchUp)
                ) {
                    if move || compact.get() {
                        vector(class = "icon", prop:svg = ICON_CATCH_UP)
                    } else {
                        text {{move || readout.get().catch_up_label(catching_up.get())}}
                    }
                }
            }
            TooltipContent {{move || readout.get().catch_up_hint()}}
        }
    }
}
