//! The settings menu on a stream's picture. Its first page has a row for each
//! setting. Sliders and the sync colors are on it; any other row opens a page with the choices, which stays open after one is
//! made, so that several can be tried in a row.

use siphon_shared::riffle::AUDIO_ONLY;
use siphon_shared::riffle::QualityView;
use siphon_shared::settings::Speed;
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
use super::catch_up::CatchUpWish;
use super::channels::display_name_for;
use super::preset_menu::PresetPageProps;
use super::preset_menu::PresetRowProps;
use super::rail::recording_keys;
use super::save_part::SavePageProps;
use super::sound::SoundPageProps;
use super::sound::SoundRowProps;
use super::sync::SYNC_COLORS;
use super::sync::SyncStatus;
use super::sync::sync_color_of;
use super::vods::PastBroadcast;
use crate::part::Saving;
use crate::riffle::UiState;

/// What the menu shows.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Page {
    Main,
    Quality,
    Speed,
    Preset,
    Sound,
    Part,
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
    /// Whether it is not an auxiliary stream: those have a preset of their own.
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
    // A recording has one quality.
    let past = view.wall.past.playing;
    let has_qualities = Signal::derive_local(move || {
        past.with(|past| past.as_ref().is_none_or(PastBroadcast::is_vod))
    });
    let part_view = StoredValue::new_local(view.clone());
    let saving = state.saving;
    let saving_value = move || match saving.get() {
        Some(Saving::Percent(percent)) => format!("{percent}%"),
        _ => String::new(),
    };
    let channels = state.channels;
    let pipelines = state.pipelines;
    let lanes = state.lanes;
    let preset_state = StoredValue::new_local(state);
    let wall = StoredValue::new_local(view.wall.clone());
    let groups = view.wall.sync.groups;
    let gain_sig = view.wall.sound.gain;
    let pan_sig = view.wall.sound.pan;
    let volume = Signal::derive_local(move || {
        f64::from(gain_sig.with(|gain| gain.get(&id).copied().unwrap_or(1.0)))
    });
    let balance = Signal::derive_local(move || {
        f64::from(pan_sig.with(|pan| pan.get(&id).copied().unwrap_or(0.0)))
    });
    let set_volume = Binding::controlled(volume, move |value: f64| {
        wall.with_value(|wall| wall.sound.set_volume(id, value as f32));
    });
    let set_balance = Binding::controlled(balance, move |value: f64| {
        wall.with_value(|wall| wall.sound.set_pan(id, value as f32));
    });

    let qualities = Signal::derive_local(move || {
        if let Some(offered) = past.with(|past| past.as_ref().map(PastBroadcast::qualities)) {
            return offered;
        }
        pipelines
            .get()
            .iter()
            .find_map(|pipeline| {
                pipeline.with(|pipeline| {
                    (pipeline.key.channel == id && !pipeline.qualities.is_empty())
                        .then(|| pipeline.qualities.clone())
                })
            })
            .unwrap_or_default()
    });
    let audio_only = Signal::derive_local(move || {
        if let Some(offered) = past.with(|past| past.as_ref().map(PastBroadcast::audio_only)) {
            return offered;
        }
        pipelines.get().iter().any(|pipeline| {
            pipeline.with(|pipeline| pipeline.key.channel == id && pipeline.audio_only)
        })
    });
    let outputs = StoredValue::new_local(view.wall.sound.outputs.clone());
    let picked = view.wall.quality;
    let settings = view.wall.settings;
    // Nothing picked means Auto.
    let automatic = Signal::derive_local(move || !picked.with(|picked| picked.contains_key(&id)));
    let sound_only = Signal::derive_local(move || {
        picked.with(|picked| {
            picked
                .get(&id)
                .is_some_and(|quality| **quality == *AUDIO_ONLY)
        })
    });
    let lowered = Signal::derive_local(move || {
        let lanes = lanes.get();
        lanes.iter().find_map(|lane| {
            lane.with(|lane| (lane.key.channel == id).then(|| lane.lowered.clone()))
        })?
    });
    let slow = Signal::derive_local(move || {
        let lanes = lanes.get();
        lanes
            .iter()
            .any(|lane| lane.with(|lane| lane.key.channel == id && lane.slow))
    });
    let playing = Signal::derive_local(move || {
        let offered = qualities.get();
        let picked = picked
            .with(|picked| picked.get(&id).cloned())
            .or_else(|| lowered.get());
        offered
            .iter()
            .find(|quality| Some(&quality.id) == picked.as_ref())
            .or_else(|| settings.with(|settings| settings.watch_quality.choose(&offered)))
            .cloned()
    });
    let quality_value = Signal::derive_local(move || {
        if sound_only.get() {
            return "Audio only".to_owned();
        }
        let name = playing.get().map(|quality| quality_name(&quality));
        match (automatic.get(), name) {
            (true, Some(name)) => format!("Auto ({})", name.trim_end_matches(" (source)")),
            (true, None) => "Auto".to_owned(),
            (false, name) => name.unwrap_or_else(|| "Best".to_owned()),
        }
    });
    let strained = view.wall.strained;
    let quality_note = Signal::derive_local(move || {
        if qualities.get().is_empty() {
            Some("Waiting for the stream…")
        } else if automatic.get() && slow.get() {
            Some("The connection to the daemon is too slow for more. It goes back up when it can.")
        } else if automatic.get()
            && lowered.get().is_some()
            && strained.with(|strained| strained.contains_key(&id))
        {
            Some("This PC can't keep up with more. It goes back up when it can.")
        } else if automatic.get() && lowered.get().is_some() {
            Some("A small picture needs no more. It gets a better one when it is larger.")
        } else if past.with(Option::is_some) || recording_keys(&pipelines.get(), id).is_empty() {
            None
        } else {
            Some("The recording keeps its own quality. Another one here is a second download.")
        }
    });
    let pick_quality = move |quality: Option<Box<str>>| {
        UnsyncCallback::new(move |()| {
            wall.with_value(|wall| wall.set_quality(id, quality.clone()));
        })
    };

    let wishes = view.wall.catch_up;
    let wish = Signal::derive_local(move || {
        wishes.with(|wishes| wishes.get(&id).copied().unwrap_or_default())
    });
    // Only a stream that is live has something to catch up with.
    let is_live = Signal::derive_local(move || past.with(Option::is_none));
    let paced = Signal::derive_local(move || {
        is_live.get() && matches!(wish.get(), CatchUpWish::Auto | CatchUpWish::On)
    });
    let speed = Signal::derive_local(move || wish.get().picked());
    let speed_value = Signal::derive_local(move || {
        if paced.get() {
            "Auto".to_owned()
        } else {
            speed_name(speed.get())
        }
    });
    let target =
        Signal::derive_local(move || settings.with(|settings| settings.channel(id).live_target));
    let speed_note = Signal::derive_local(move || {
        let top = settings.with(|settings| settings.catch_up_speed);
        match wish.get() {
            _ if !is_live.get() => None,
            CatchUpWish::Auto | CatchUpWish::On => Some(target.get().map_or_else(
                || format!("Plays up to {top} to catch up, slower the closer it gets to live. Settings has the top speed."),
                |seconds| format!("Stays {seconds} seconds behind live. Right-click the time behind live on the video to change that.")
            )),
            CatchUpWish::At(speed) if speed > Speed::NORMAL => {
                Some("Slows down to normal as it gets to live.".to_owned())
            }
            _ => None,
        }
    });
    let set_speed = Binding::controlled(
        Signal::derive_local(move || speed.get().factor()),
        move |factor: f64| wall.with_value(|wall| wall.pick_speed(id, Speed::of(factor))),
    );

    let color = Signal::derive_local(move || groups.with(|groups| sync_color_of(groups, id)));
    let status = Signal::derive_local(move || {
        groups.with(|groups| Some(groups.get(color.get()?)?.status()))
    });
    let sync_value = Signal::derive_local(move || {
        status.get().map_or("", |status| match status {
            SyncStatus::Alone => "",
            SyncStatus::Syncing => "Syncing…",
            SyncStatus::Synced => "In sync",
            SyncStatus::Failed(_) => "Not in sync",
        })
    });
    let sync_note = Signal::derive_local(move || match status.get()? {
        SyncStatus::Alone => {
            let name = color.get().map_or("", |color| SYNC_COLORS[color].0);
            Some(format!("Put another stream in {name} to sync them."))
        }
        SyncStatus::Failed(reason) => Some(format!("{reason} Siphon keeps trying.")),
        SyncStatus::Syncing | SyncStatus::Synced => None,
    });
    let others_in = move |color: usize| {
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
    };
    // What a color is and who is in it.
    let color_label = move |index: usize| {
        let (name, others) = (SYNC_COLORS[index].0, others_in(index));
        if others.is_empty() {
            name.to_owned()
        } else {
            format!("{name}: {others}")
        }
    };
    // The color it has takes it out again.
    let pick = move |index: usize| {
        let wanted = (color.get_untracked() != Some(index)).then_some(index);
        wall.with_value(|wall| wall.set_sync_color(id, wanted));
    };

    view! {
        if move || page.get() == Page::Main {
            column(class = "menu-page") {
                if move || has_qualities.get() {
                    MenuRow(
                        label = "Quality",
                        value = quality_value,
                        open = UnsyncCallback::new(move |()| page.set(Page::Quality))
                    )
                }
                MenuRow(
                    label = "Speed",
                    value = speed_value,
                    open = UnsyncCallback::new(move |()| page.set(Page::Speed))
                )
                if move || !alone.get() {
                    row(class = "menu-sync") {
                        text(class = "menu-label") {"Audio sync"}
                        box(class = "menu-value") {
                            text {{move || sync_value.get()}}
                        }
                        row(class = "menu-colors") {
                            for index in move || 0..SYNC_COLORS.len(), key = |index: &usize| *index {
                                Tooltip {
                                    TooltipTrigger {
                                        control(
                                            class = "menu-color",
                                            class:chosen = move || color.get() == Some(index),
                                            tabindex = Focus::Sequential,
                                            a11y:label = move || {
                                                let picked = if color.get() == Some(index) { ", chosen" } else { "" };
                                                format!("Audio sync {}{picked}", color_label(index))
                                            },
                                            on:click = move |_| pick(index)
                                        ) {
                                            box(class = "menu-dot", style:background-color = Some(SYNC_COLORS[index].1.to_owned())) {}
                                        }
                                    }
                                    TooltipContent {{move || color_label(index)}}
                                }
                            }
                        }
                    }
                    if move || sync_note.get().is_some() {
                        text(class = "menu-note menu-note--row") {{move || sync_note.get().unwrap_or_default()}}
                    }
                }
                PresetRow(
                    state = preset_state.get_value(),
                    main = main,
                    open = UnsyncCallback::new(move |()| page.set(Page::Preset))
                )
                SoundRow(
                    settings = settings,
                    open = UnsyncCallback::new(move |()| page.set(Page::Sound))
                )
                MenuRow(
                    label = "Save a clip",
                    value = Signal::derive_local(saving_value),
                    open = UnsyncCallback::new(move |()| page.set(Page::Part))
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
        if move || page.get() == Page::Quality {
            MenuPage(title = "Quality", back = UnsyncCallback::new(move |()| page.set(Page::Main))) {
                MenuChoice(
                    label = "Auto",
                    note = Some(Signal::derive_local(move || {
                        if automatic.get() { playing.get().map_or_default(|quality| quality_name(&quality)) } else { String::new() }
                    })),
                    chosen = automatic,
                    choose = pick_quality(None)
                )
                for quality in move || qualities.get(), key = |quality: &QualityView| quality.id.clone() {
                    MenuChoice(
                        label = quality_name(&quality),
                        note = Some(Signal::stored_local(bitrate(&quality))),
                        chosen = {
                            let own = quality.id.clone();
                            Signal::derive_local(move || !automatic.get() && !sound_only.get() && playing.get().is_some_and(|playing| playing.id == own))
                        },
                        choose = pick_quality(Some(quality.id.clone()))
                    )
                }
                if move || audio_only.get() {
                    MenuChoice(
                        label = "Audio only",
                        chosen = sound_only,
                        choose = pick_quality(Some(AUDIO_ONLY.into()))
                    )
                }
                if move || quality_note.get().is_some() {
                    text(class = "menu-note") {{move || quality_note.get().unwrap_or_default().to_owned()}}
                }
            }
        }
        if move || page.get() == Page::Speed {
            MenuPage(title = "Speed", back = UnsyncCallback::new(move |()| page.set(Page::Main))) {
                row(class = "menu-slider") {
                    Slider(value = set_speed, min = Speed::SLOWEST.factor(), max = Speed::FASTEST.factor(), step = 0.1, label = "Speed", class = "menu-fader")
                    text(class = "menu-amount") {{move || speed.get().to_string()}}
                }
                if move || is_live.get() {
                    MenuChoice(
                        label = "Auto",
                        chosen = paced,
                        choose = UnsyncCallback::new(move |()| wall.with_value(|wall| wall.ask_catch_up(id, CatchUpWish::On)))
                    )
                }
                for offered in move || SPEEDS, key = |offered: &f64| offered.to_bits() {
                    MenuChoice(
                        label = speed_name(Speed::of(offered)),
                        chosen = Signal::derive_local(move || !paced.get() && speed.get() == Speed::of(offered)),
                        choose = UnsyncCallback::new(move |()| wall.with_value(|wall| wall.pick_speed(id, Speed::of(offered))))
                    )
                }
                if move || speed_note.get().is_some() {
                    text(class = "menu-note") {{move || speed_note.get().unwrap_or_default()}}
                }
            }
        }
        if move || page.get() == Page::Sound {
            SoundPage(
                settings = settings,
                outputs = outputs.get_value(),
                back = UnsyncCallback::new(move |()| page.set(Page::Main))
            )
        }
        if move || page.get() == Page::Part {
            SavePage(
                id = id,
                state = preset_state.get_value(),
                view = part_view.get_value(),
                back = UnsyncCallback::new(move |()| page.set(Page::Main))
            )
        }
        if move || page.get() == Page::Preset {
            PresetPage(
                state = preset_state.get_value(),
                main = main,
                back = UnsyncCallback::new(move |()| page.set(Page::Main))
            )
        }
    }
}

/// The speeds to pick with one click. The slider has all others.
const SPEEDS: [f64; 7] = [0.5, 1.0, 1.5, 2.0, 3.0, 4.0, 8.0];

fn speed_name(speed: Speed) -> String {
    if speed == Speed::NORMAL {
        "Normal".to_owned()
    } else {
        speed.to_string()
    }
}

/// What a quality is called: "720p60", or "1080p60 (source)". Twitch's own id
/// says the lines and the frame rate, except for an old source's `chunked`.
fn quality_name(quality: &QualityView) -> String {
    let id = quality.id.trim_end_matches("-portrait");
    let name = if id.starts_with(|first: char| first.is_ascii_digit()) {
        id.to_owned()
    } else {
        format!("{}p", quality.height)
    };
    if quality.source {
        format!("{name} (source)")
    } else {
        name
    }
}

fn bitrate(quality: &QualityView) -> String {
    quality.bandwidth.map_or_else(String::new, |bits| {
        format!("{:.1} Mbps", f64::from(bits) / 1e6)
    })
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

#[cfg(test)]
mod tests {
    use std::num::NonZeroU16;

    use super::*;

    #[test]
    fn a_quality_is_named_by_its_lines() {
        let named = |id: &str, source| {
            quality_name(&QualityView {
                id: id.into(),
                height: NonZeroU16::new(1080).expect("height"),
                bandwidth: None,
                source,
            })
        };
        assert_eq!(named("720p60", false), "720p60");
        assert_eq!(named("1080p60", true), "1080p60 (source)");
        assert_eq!(named("chunked", true), "1080p (source)");
        assert_eq!(named("1080p60-portrait", false), "1080p60");
    }
}
