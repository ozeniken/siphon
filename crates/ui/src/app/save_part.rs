//! The page of a recording's settings menu that saves a part of it as a file.

use std::rc::Rc;
use std::time::Duration;

use siphon_shared::riffle::RecordingView;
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
use super::player_menu::MenuPageProps;
use super::recordings::recording_name;
use super::vods::What;
use crate::format::format_bytes;
use crate::format::format_date_ms;
use crate::format::format_duration_ms;
use crate::part::Cut;
use crate::part::Saving;
use crate::riffle::UiState;

/// The part being picked, as typed. It stays while the menu is closed to look for
/// the right moment.
#[derive(Clone, Copy)]
pub(super) struct Picked {
    /// The recording it is of.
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

    /// Starts with all of `recording`, unless a part of it is picked already.
    fn show(self, recording: &RecordingView) {
        let key = Some(recording.key());
        if self.of.with_untracked(|of| *of != key) {
            self.of.set(key);
            self.from.set(format_duration_ms(recording.start_ms));
            self.to.set(format_duration_ms(recording.end_ms));
        }
    }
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

/// The part between two typed moments, within what `recording` has. Or what is
/// wrong with them.
fn picked_part(
    recording: &RecordingView,
    from: &str,
    to: &str,
) -> Result<(u64, u64), &'static str> {
    let (Some(from), Some(to)) = (typed_ms(from), typed_ms(to)) else {
        return Err("Type a time like 1:02:03.");
    };
    // What is typed has no milliseconds: the last second goes to the end.
    let to = if to >= recording.end_ms / 1_000 * 1_000 {
        recording.end_ms
    } else {
        to
    };
    let from = from.max(recording.start_ms);
    if from >= recording.end_ms {
        Err("The recording ends before that.")
    } else if to <= from {
        Err("The part ends before it begins.")
    } else {
        Ok((from, to))
    }
}

/// About how large a part of `recording` is.
fn part_bytes(recording: &RecordingView, length_ms: u64) -> u64 {
    let whole_ms = u128::from(recording.end_ms - recording.start_ms).max(1);
    let bytes = u128::from(recording.bytes) * u128::from(length_ms) / whole_ms;
    u64::try_from(bytes).unwrap_or(u64::MAX)
}

/// The recording that plays.
pub(super) fn played_recording(view: &ViewState) -> Option<Rc<RecordingView>> {
    view.wall.past.with(|past| match &past.as_ref()?.what {
        What::Recording(recording) => Some(Rc::clone(recording)),
        What::Vod(..) => None,
    })
}

#[component]
#[allow(clippy::needless_pass_by_value)]
pub(super) fn SavePage(
    state: UiState,
    view: ViewState,
    recording: Rc<RecordingView>,
    back: UnsyncCallback<()>,
) -> impl IntoView {
    let picked = view.wall.part;
    picked.show(&recording);
    let saving = state.saving;
    let channels = state.channels;
    let at = Rc::clone(&view.wall.past_at);
    let here = move |moment: RwSignal<String, LocalStorage>| {
        let at = Rc::clone(&at);
        move |_: &mut EventCx<'_, events::Click>| moment.set(format_duration_ms(at.get()))
    };
    let (from_here, to_here) = (here(picked.from), here(picked.to));
    let shown = StoredValue::new_local(recording);
    let part = Signal::derive_local(move || {
        let (from, to) = (picked.from.get(), picked.to.get());
        shown.with_value(|recording| picked_part(recording, &from, &to))
    });
    let percent = Signal::derive_local(move || match saving.get() {
        Some(Saving::Percent(percent)) => Some(percent),
        _ => None,
    });
    let note = move || match part.get() {
        Ok((from, to)) => format!(
            "{} long, about {}. It goes to the Siphon folder in this computer's videos.",
            format_duration_ms(to - from),
            format_bytes(shown.with_value(|recording| part_bytes(recording, to - from)))
        ),
        Err(problem) => problem.to_owned(),
    };
    let intents = StoredValue::new_local(Rc::clone(&view.intents));
    let save = move |_: &mut EventCx<'_, events::Click>| {
        let Ok((from_ms, to_ms)) = part.get_untracked() else {
            return;
        };
        if percent.get_untracked().is_some() {
            return;
        }
        let cut = shown.with_value(|recording| Cut {
            key: recording.key(),
            from_ms,
            to_ms,
            name: format!(
                "{} {}",
                recording_name(channels, recording),
                format_date_ms(recording.recorded_at_ms)
            ),
        });
        if intents.with_value(|intents| intents.save_part(cut)) {
            saving.set(Some(Saving::Percent(0)));
        }
    };
    let cancel = move |_: &mut EventCx<'_, events::Click>| {
        intents.with_value(|intents| intents.stop_saving());
    };

    view! {
        MenuPage(title = "Save a part", back = back) {
            row(class = "part-moment") {
                text(class = "menu-label") {"From"}
                Input(value = picked.from, placeholder = "0:00", class = "part-time")
                control(
                    class = "btn",
                    tabindex = Focus::Sequential,
                    a11y:label = "Begin the part at the moment on screen",
                    on:click = from_here
                ) {"Now"}
            }
            row(class = "part-moment") {
                text(class = "menu-label") {"To"}
                Input(value = picked.to, placeholder = "0:00", class = "part-time")
                control(
                    class = "btn",
                    tabindex = Focus::Sequential,
                    a11y:label = "End the part at the moment on screen",
                    on:click = to_here
                ) {"Now"}
            }
            text(class = "menu-note", class:s-problem = move || part.get().is_err()) {{note}}
            row(class = "part-save") {
                if move || percent.get().is_none() {
                    control(
                        class = "btn btn-dark",
                        class:disabled = move || part.get().is_err(),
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
                Toast::new(format!("The part is not saved. {reason}"))
            }
            Some(Saving::Failed(None)) => Toast::new("The part is not saved."),
        };
        saving.set(None);
        if let Some(toasts) = &toasts {
            toasts.push(toast.duration(Duration::from_secs(10)));
        }
    })
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroU64;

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
    fn a_part_stays_within_the_recording() {
        let recording = RecordingView {
            stream_id: NonZeroU64::MIN,
            variant: "chunked".into(),
            source: None,
            recorded_at_ms: 0,
            start_ms: 10_400,
            end_ms: 70_900,
            bytes: 6_050,
            kept: None,
        };
        let part = |from, to| picked_part(&recording, from, to);
        assert_eq!(part("0:10", "1:10"), Ok((10_400, 70_900)), "all of it");
        assert_eq!(part("0:20", "0:30"), Ok((20_000, 30_000)));
        assert_eq!(part("0:20", "9:00"), Ok((20_000, 70_900)));
        assert!(part("0:30", "0:30").is_err());
        assert!(part("2:00", "3:00").is_err());
        assert!(part("", "0:30").is_err());
        assert_eq!(part_bytes(&recording, 10_000), 1_000);
    }
}
