//! The page of a stream's settings menu that saves a clip of it as a file: of a
//! live one, a recording or a VOD.

use std::ops::Range;
use std::rc::Rc;
use std::time::Duration;

use siphon_shared::riffle::StreamKey;
use zgui::prelude::*;
use zgui::reactive::LocalStorage;
use zgui::reactive::RenderEffect;
use zgui::reactive::RwSignal;
use zgui::reactive::Signal;
use zgui::reactive::StoredValue;
use zgui::reactive::UnsyncCallback;
use zgui_ui::prelude::*;

use super::ViewState;
use super::channels::display_name_for;
use super::player_menu::MenuPageProps;
use super::vods::PastBroadcast;
use super::vods::What;
use super::vods::past_name;
use crate::format::format_bytes;
use crate::format::format_date_ms;
use crate::format::format_duration_ms;
use crate::format::now_ms;
use crate::part::Cut;
use crate::part::Saving;
use crate::riffle::UiState;

/// What the page starts with: this much before the picture on screen.
const JUST_NOW_MS: u64 = 30_000;

/// How far back the buttons go, in seconds.
const BACK: [(u64, &str); 4] = [(30, "30 s"), (60, "1 min"), (120, "2 min"), (300, "5 min")];

/// The part being picked, as typed. It stays while the menu is closed to look for
/// the right moment.
#[derive(Clone, Copy)]
pub(super) struct Picked {
    /// What it is of, whatever the quality.
    of: RwSignal<Option<StreamKey>, LocalStorage>,
    from: RwSignal<String, LocalStorage>,
    to: RwSignal<String, LocalStorage>,
}

impl Picked {
    pub(super) fn new() -> Self {
        Self {
            of: RwSignal::new_local(None),
            from: RwSignal::new_local(String::new()),
            to: RwSignal::new_local(String::new()),
        }
    }

    /// Starts with `part` of what `key` names, unless one of it is picked already.
    fn show(self, key: &StreamKey, part: &Range<u64>) {
        let of = Some(StreamKey {
            quality: None,
            ..key.clone()
        });
        if self.of.with_untracked(|known| *known != of) {
            self.of.set(of);
            self.pick(part);
        }
    }

    fn pick(self, part: &Range<u64>) {
        self.from.set(format_duration_ms(part.start));
        self.to.set(whole_second(part.end));
    }
}

/// `ms` as it is typed, up to the end of its second: what is on screen is in it.
fn whole_second(ms: u64) -> String {
    format_duration_ms(ms.div_ceil(1_000) * 1_000)
}

/// A moment as it is typed: `1:02:03`, `2:03` or `3`.
fn typed_ms(typed: &str) -> Option<u64> {
    let mut parts = typed.trim().split(':');
    let mut secs: u64 = 0;
    for part in parts.by_ref().take(3) {
        let digits = !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit());
        let part: u64 = part.parse().ok().filter(|_| digits)?;
        secs = secs.checked_mul(60)?.checked_add(part)?;
    }
    parts.next().is_none().then_some(())?;
    secs.checked_mul(1_000)
}

/// The part between two typed moments, within what there is. Or what is wrong with
/// them.
fn picked_part(has: &Range<u64>, from: &str, to: &str) -> Result<(u64, u64), &'static str> {
    let (Some(from), Some(to)) = (typed_ms(from), typed_ms(to)) else {
        return Err("Type a time like 1:02:03.");
    };
    // What is typed has no milliseconds: the last second goes to the end.
    let to = if to >= has.end / 1_000 * 1_000 {
        has.end
    } else {
        to
    };
    let from = from.max(has.start);
    if from >= has.end {
        Err("There is nothing that late yet.")
    } else if to <= from {
        Err("The clip ends before it begins.")
    } else {
        Ok((from, to))
    }
}

/// About how large `part_ms` of something is that has `bytes` in all.
fn part_bytes(has: &Range<u64>, bytes: u64, part_ms: u64) -> u64 {
    let whole_ms = u128::from(has.end - has.start).max(1);
    let bytes = u128::from(bytes) * u128::from(part_ms) / whole_ms;
    u64::try_from(bytes).unwrap_or(u64::MAX)
}

#[component]
#[allow(clippy::needless_pass_by_value)]
pub(super) fn SavePage(
    /// The stream's channel.
    id: u64,
    state: UiState,
    view: ViewState,
    back: UnsyncCallback<()>,
) -> impl IntoView {
    let picked = view.wall.past.part;
    let saving = state.saving;
    let channels = state.channels;
    let readouts = view.wall.tiles.readouts;
    let past: Option<PastBroadcast> = view.wall.past.playing.get_untracked();
    let size = past.as_ref().and_then(|past| match &past.what {
        What::Recording(recording) => Some(recording.bytes),
        What::Vod(..) => None,
    });
    let past = StoredValue::new_local(past);
    // What there is of it. A live stream has more all the time.
    let has = Signal::derive_local(move || {
        past.with_value(|past| past.as_ref().map(|past| past.start_ms..past.end_ms))
            .unwrap_or_else(|| {
                let edge = readouts.with(|readouts| readouts.get(&id)?.edge_ms);
                0..edge.unwrap_or(0)
            })
    });
    let at = move || {
        let at = readouts.with_untracked(|readouts| readouts.get(&id)?.position_ms);
        at.unwrap_or_else(|| has.get_untracked().end)
    };
    // There is less than that at the beginning: then what comes next is in it too.
    let just_now = move |back_ms: u64| {
        let start = has.with_untracked(|has| has.start);
        let from = at().saturating_sub(back_ms).max(start);
        from..at().max(from + JUST_NOW_MS.min(back_ms))
    };
    let wall = StoredValue::new_local(view.wall.clone());
    let key = move || wall.with_value(|wall| wall.stream_key(id));
    picked.show(&key(), &just_now(JUST_NOW_MS));

    let clip = Signal::derive_local(move || {
        let (from, to) = (picked.from.get(), picked.to.get());
        has.with(|has| picked_part(has, &from, &to))
    });
    let percent = Signal::derive_local(move || match saving.get() {
        Some(Saving::Percent(percent)) => Some(percent),
        _ => None,
    });
    let note = move || match clip.get() {
        Ok((from, to)) => {
            let size = size.map_or_else(String::new, |bytes| {
                let bytes = has.with(|has| part_bytes(has, bytes, to - from));
                format!(", about {}", format_bytes(bytes))
            });
            format!(
                "{} long{size}. It goes to the Siphon folder in this computer's videos.",
                format_duration_ms(to - from)
            )
        }
        Err(problem) => problem.to_owned(),
    };
    let intents = StoredValue::new_local(Rc::clone(&view.intents));
    let save = move |_: &mut EventCx<'_, events::Click>| {
        let Ok((from_ms, to_ms)) = clip.get_untracked() else {
            return;
        };
        if percent.get_untracked().is_some() {
            return;
        }
        let (name, aired_at_ms) = past.with_value(|past| {
            past.as_ref().map_or_else(
                || (display_name_for(&channels.get_untracked(), id), now_ms()),
                |past| (past_name(channels, past), past.on_air_ms(past.start_ms)),
            )
        });
        let cut = Cut {
            key: key(),
            from_ms,
            to_ms,
            name: format!("{name} {}", format_date_ms(aired_at_ms)),
        };
        if intents.with_value(|intents| intents.save_part(cut)) {
            saving.set(Some(Saving::Percent(0)));
        }
    };
    let cancel = move |_: &mut EventCx<'_, events::Click>| {
        intents.with_value(|intents| intents.stop_saving());
    };

    view! {
        MenuPage(title = "Save a clip", back = back) {
            row(class = "part-back") {
                text(class = "menu-label") {"Last"}
                for last in move || BACK, key = |last: &(u64, &str)| last.0 {
                    control(
                        class = "btn",
                        tabindex = Focus::Sequential,
                        a11y:label = format!("The last {}", last.1),
                        on:click = move |_| picked.pick(&just_now(last.0 * 1_000))
                    ) {{last.1}}
                }
            }
            row(class = "part-moment") {
                text(class = "menu-label") {"From"}
                Input(value = picked.from, placeholder = "0:00", class = "part-time")
                control(
                    class = "btn",
                    tabindex = Focus::Sequential,
                    a11y:label = "Begin the clip at the moment on screen",
                    on:click = move |_| picked.from.set(format_duration_ms(at()))
                ) {"Now"}
            }
            row(class = "part-moment") {
                text(class = "menu-label") {"To"}
                Input(value = picked.to, placeholder = "0:00", class = "part-time")
                control(
                    class = "btn",
                    tabindex = Focus::Sequential,
                    a11y:label = "End the clip at the moment on screen",
                    on:click = move |_| picked.to.set(whole_second(at()))
                ) {"Now"}
            }
            text(class = "menu-note", class:s-problem = move || clip.with(Result::is_err)) {{note}}
            row(class = "part-save") {
                if move || percent.get().is_none() {
                    control(
                        class = "btn btn-dark",
                        class:disabled = move || clip.with(Result::is_err),
                        tabindex = Focus::Sequential,
                        on:click = save
                    ) {"Save as MP4"}
                }
                if move || percent.get().is_some() {
                    text(class = "menu-label") {{move || format!("Saving, {}%", percent.get().unwrap_or_default())}}
                    control(
                        class = "btn",
                        tabindex = Focus::Sequential,
                        on:click = cancel
                    ) {"Cancel"}
                }
            }
        }
    }
}

/// Says when a part is saved, or why it is not. Lives as long as what it returns.
pub(super) fn tell_when_saved(state: &UiState) -> RenderEffect<()> {
    let saving = state.saving;
    let toasts = use_toaster();
    RenderEffect::new(move |_: Option<()>| {
        let toast = match saving.get() {
            None | Some(Saving::Percent(_)) => return,
            Some(Saving::Saved(path)) => {
                let name = path.file_name().unwrap_or_default().to_string_lossy();
                Toast::new(format!("Saved {name}")).action("Show", move || {
                    if let Some(folder) = path.parent() {
                        crate::notify::open_folder(folder);
                    }
                })
            }
            Some(Saving::Failed(Some(reason))) => {
                Toast::new(format!("The clip is not saved. {reason}"))
            }
            Some(Saving::Failed(None)) => Toast::new("The clip is not saved."),
        };
        saving.set(None);
        if let Some(toasts) = &toasts {
            toasts.push(toast.duration(Duration::from_secs(10)));
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_moment_is_typed_as_it_is_shown() {
        for ms in [0, 9_000, 62_000, 3_723_000, 36_000_000] {
            assert_eq!(typed_ms(&format_duration_ms(ms)), Some(ms));
        }
        assert_eq!(typed_ms(" 90 "), Some(90_000));
        for wrong in ["", ":", "1:", "a", "+1", "1:2:3:4", "99999999999999999999"] {
            assert_eq!(typed_ms(wrong), None, "{wrong}");
        }
    }

    #[test]
    fn a_part_stays_within_what_there_is() {
        let has = 10_400..70_900;
        let part = |from, to| picked_part(&has, from, to);
        assert_eq!(part("0:10", "1:10"), Ok((10_400, 70_900)), "all of it");
        assert_eq!(part("0:20", "0:30"), Ok((20_000, 30_000)));
        assert_eq!(part("0:20", "9:00"), Ok((20_000, 70_900)));
        assert!(part("0:30", "0:30").is_err());
        assert!(part("2:00", "3:00").is_err());
        assert!(part("", "0:30").is_err());
        assert_eq!(part_bytes(&has, 6_050, 10_000), 1_000);
        assert_eq!(whole_second(61_001), format_duration_ms(62_000));
    }
}
