//! The recordings that can be played: the list the Watch page shows them in, and
//! what a recording is called.

use std::rc::Rc;

use siphon_shared::places::Watched;
use siphon_shared::riffle::ChannelView;
use siphon_shared::riffle::ConnHealth;
use siphon_shared::riffle::RecordingView;
use siphon_shared::riffle::Request;
use zgui::prelude::*;
use zgui::reactive::LocalStorage;
use zgui::reactive::RenderEffect;
use zgui::reactive::RwSignal;
use zgui::reactive::Signal;
use zgui::reactive::StoredValue;
use zgui::reactive::UnsyncCallback;
use zgui_ui::prelude::*;

use super::ViewState;
use super::channels::AvatarOfProps;
use super::channels::channel_display_name;
use super::channels::find_channel;
use super::icons::ICON_PIN;
use super::icons::ICON_PIN_FILLED;
use super::icons::ICON_PLAY;
use super::icons::ICON_TRASH;
use super::rail::recording_count;
use super::vods::What;
use crate::format::format_ago;
use crate::format::format_bytes;
use crate::format::format_duration_ms;
use crate::riffle::UiState;

/// How many rows the list gets, and how many more with each press.
const PAGE: usize = 50;

pub(super) type Channels = RwSignal<Rc<Vec<RwSignal<ChannelView, LocalStorage>>>, LocalStorage>;

/// Whose recording it is: the channel's name today, or what it was called then,
/// or its ID where only the folder says whose it is.
pub(super) fn recording_name(channels: Channels, recording: &RecordingView) -> String {
    let Some(source) = &recording.source else {
        return "Unknown channel".to_owned();
    };
    channel_name(channels, source.id, &source.login)
}

/// A channel's name today, or else its login from then, or else its ID.
pub(super) fn channel_name(channels: Channels, id: u64, login: &str) -> String {
    find_channel(channels, id).map_or_else(
        || match login {
            "" => format!("Channel {id}"),
            login => login.to_owned(),
        },
        |channel| channel.with(channel_display_name),
    )
}

/// What a recording's quality is called.
pub(super) fn quality_label(variant: &str) -> &str {
    match variant.trim_end_matches("-portrait") {
        "chunked" => "source",
        quality => quality,
    }
}

/// When it was on air, how long it is, its size and its quality.
pub(super) fn recording_facts(recording: &RecordingView, now_ms: i64) -> String {
    [
        &format_ago(recording.recorded_at_ms, now_ms),
        &format_duration_ms(recording.end_ms - recording.start_ms),
        &format_bytes(recording.bytes),
        quality_label(&recording.variant),
    ]
    .join(" · ")
}

/// Asks for the recordings on connecting, whenever one starts or stops, and when
/// the daemon says that the list changed. Lives as long as what it returns.
pub(super) fn keep_recordings_listed(
    state: &UiState,
    view: &ViewState,
) -> RenderEffect<(bool, usize, u64)> {
    let intents = Rc::clone(&view.intents);
    let conn = state.conn;
    let pipelines = state.pipelines;
    let changed = state.recordings_changed;
    RenderEffect::new(move |previous: Option<(bool, usize, u64)>| {
        let now = (
            conn.with(|conn| *conn == ConnHealth::Connected),
            recording_count(&pipelines.get()),
            changed.get(),
        );
        if now.0 && previous != Some(now) {
            intents.send(Request::GetRecordings);
        }
        now
    })
}

/// Whether there is a recording to play.
pub(super) fn any_recorded(state: &UiState) -> Signal<bool, LocalStorage> {
    let recordings = state.recordings;
    Signal::derive_local(move || {
        recordings.with(|list| list.as_ref().is_some_and(|list| !list.is_empty()))
    })
}

/// The channels that `list` has recordings of, the one recorded last first, each
/// with how many. Those that name no channel come last, as 0.
fn recorded_channels(list: &[RecordingView]) -> Vec<(u64, usize)> {
    let mut channels: Vec<(u64, usize)> = Vec::new();
    for recording in list {
        let id = recording.key().channel;
        if let Some((_, count)) = channels.iter_mut().find(|(channel, _)| *channel == id) {
            *count += 1;
        } else {
            channels.push((id, 1));
        }
    }
    channels.sort_by_key(|(id, _)| *id == 0);
    channels
}

/// Every recording the daemon can play, newest first, of all channels or of the
/// one that is picked.
#[component]
#[allow(clippy::needless_pass_by_value, clippy::redundant_clone)]
pub(super) fn RecordingList(
    state: UiState,
    view: ViewState,
    play: UnsyncCallback<Rc<RecordingView>>,
) -> impl IntoView {
    let recordings = state.recordings;
    let channels = state.channels;
    let most = RwSignal::new_local(PAGE);
    let picked = RwSignal::new_local(None::<u64>);
    let recorded = Signal::derive_local(move || {
        recordings.with(|list| recorded_channels(list.as_deref().map_or(&[][..], |list| list)))
    });
    // Its last recording can go while a channel is picked.
    let only = Signal::derive_local(move || {
        picked.get().filter(|id| {
            recorded.with(|channels| channels.iter().any(|(channel, _)| channel == id))
        })
    });
    let shown = Signal::derive_local(move || {
        let only = only.get();
        recordings.with(|list| {
            let list = list.as_deref().map_or(&[][..], |list| list);
            let mut shown: Vec<_> = list
                .iter()
                .filter(|recording| only.is_none_or(|id| recording.key().channel == id))
                .take(most.get() + 1)
                .cloned()
                .map(Rc::new)
                .collect();
            let more = shown.len() > most.get();
            shown.truncate(most.get());
            (shown, more)
        })
    });
    let name = move |id: u64| {
        recordings.with(|list| {
            list.iter()
                .flat_map(|list| list.iter())
                .find(|recording| recording.key().channel == id)
                .map_or_else(String::new, |recording| recording_name(channels, recording))
        })
    };
    let pick = move |id: Option<u64>| {
        picked.set(id);
        most.set(PAGE);
    };
    let state = StoredValue::new_local(state);
    let view = StoredValue::new_local(view);

    view! {
        if move || recorded.with(|channels| channels.len() > 1) {
            row(class = "past-channels") {
                control(
                    class = "past-channel",
                    class:on = move || only.get().is_none(),
                    tabindex = Focus::Sequential,
                    a11y:label = "Recordings of every channel",
                    on:click = move |_| pick(None)
                ) {"All"}
                for entry in move || recorded.get(), key = |entry: &(u64, usize)| *entry {
                    control(
                        class = "past-channel",
                        class:on = move || only.get() == Some(entry.0),
                        tabindex = Focus::Sequential,
                        a11y:label = move || format!("Only recordings of {}", name(entry.0)),
                        on:click = move |_| pick(Some(entry.0))
                    ) {
                        text {{move || name(entry.0)}}
                        text(class = "head-note") {{entry.1.to_string()}}
                    }
                }
            }
        }
        row(class = "past-list") {
            for recording in move || shown.get().0, key = |recording: &Rc<RecordingView>| recording.clone() {
                PastRecording(
                    state = state.get_value(),
                    view = view.get_value(),
                    play = play,
                    recording = recording
                )
            }
        }
        if move || shown.get().1 {
            control(
                class = "past-more",
                tabindex = Focus::Sequential,
                on:click = move |_| most.update(|most| *most += PAGE)
            ) {"Show more"}
        }
    }
}

#[component]
#[allow(clippy::needless_pass_by_value, clippy::redundant_clone)]
fn PastRecording(
    state: UiState,
    view: ViewState,
    play: UnsyncCallback<Rc<RecordingView>>,
    recording: Rc<RecordingView>,
) -> impl IntoView {
    let channels = state.channels;
    let now = view.now;
    let playing_sig = view.wall.past;
    let title = recording
        .source
        .as_ref()
        .map_or_else(String::new, |source| source.title.trim().to_owned());
    let title = StoredValue::new_local(title);
    let row = StoredValue::new_local(Rc::clone(&recording));
    let name = Signal::derive_local(move || recording_name(channels, &row.get_value()));
    let places = view.wall.places;
    let facts = Signal::derive_local(move || {
        let recording = row.get_value();
        let mut facts = recording_facts(&recording, now.get());
        let (start_ms, end_ms) = (recording.start_ms, recording.end_ms);
        match places.with(|places| places.watched(recording.stream_id, start_ms, end_ms)) {
            Some(Watched::Part(after_ms)) => {
                facts = format!("{facts} · stopped at {}", format_duration_ms(after_ms));
            }
            Some(Watched::All) => facts.push_str(" · watched"),
            None => {}
        }
        if recording.kept == Some(true) {
            facts.push_str(" · kept");
        }
        facts
    });
    let key = recording.key();
    let playing = Signal::derive_local(move || {
        playing_sig.with(|playing| {
            let what = playing.as_ref().map(|playing| &playing.what);
            matches!(what, Some(What::Recording(playing)) if playing.key() == key)
        })
    });

    view! {
        row(class = "past", class:playing = move || playing.get()) {
            control(
                class = "past-open",
                tabindex = Focus::Sequential,
                a11y:label = move || format!("Play {}, {}", name.get(), facts.get()),
                on:click = move |_| play.run(row.get_value())
            ) {
                AvatarOf(state = state, id = recording.key().channel, name = name)
                column(class = "rec-main") {
                    text(class = "rec-title") {{move || name.get()}}
                    if move || title.with_value(|title| !title.is_empty()) {
                        text(class = "rec-meta") {{title.get_value()}}
                    }
                    text(class = "rec-meta") {{move || facts.get()}}
                }
                vector(class = "icon past-play", prop:svg = ICON_PLAY)
            }
            RecordingActions(view = view, recording = Rc::clone(&recording))
        }
    }
}

/// The buttons that keep a recording and that delete it.
#[component]
#[allow(clippy::needless_pass_by_value)]
pub(super) fn RecordingActions(view: ViewState, recording: Rc<RecordingView>) -> impl IntoView {
    let deleting = view.deleting;
    let intents = Rc::clone(&view.intents);
    let kept = recording.kept;
    let key = recording.key();
    let keep = UnsyncCallback::new(move |()| {
        intents.send(Request::KeepRecording {
            key: key.clone(),
            keep: kept == Some(false),
        });
    });
    view! {
        row(class = "past-actions") {
            if move || kept.is_some() {
                Tooltip {
                    TooltipTrigger {
                        control(
                            class = "icon-btn",
                            class:on = kept == Some(true),
                            tabindex = Focus::Sequential,
                            a11y:label = if kept == Some(true) { "Let this recording be cleaned up" } else { "Keep this recording" },
                            on:click = move |_| keep.run(())
                        ) {
                            vector(class = "icon", prop:svg = if kept == Some(true) { ICON_PIN_FILLED } else { ICON_PIN })
                        }
                    }
                    TooltipContent {
                        {if kept == Some(true) {
                            "Kept. Click to let it be cleaned up again."
                        } else {
                            "Keep it when its keep time runs out"
                        }}
                    }
                }
            }
            control(
                class = "icon-btn",
                tabindex = Focus::Sequential,
                a11y:label = "Delete this recording",
                on:click = move |_| deleting.set(Some(Rc::clone(&recording)))
            ) {
                vector(class = "icon", prop:svg = ICON_TRASH)
            }
        }
    }
}

/// Asks before a recording is deleted. There is one for the window.
#[component]
#[allow(clippy::needless_pass_by_value)]
pub(super) fn DeleteRecording(state: UiState, view: ViewState) -> impl IntoView {
    let channels = state.channels;
    let now = view.now;
    let deleting = view.deleting;
    let asking = Binding::controlled(
        Signal::derive_local(move || deleting.with(Option::is_some)),
        move |open: bool| {
            if !open {
                deleting.set(None);
            }
        },
    );
    let past = view.wall.past;
    let close = view.remove_stream;
    let intents = Rc::clone(&view.intents);
    let delete = UnsyncCallback::new(move |()| {
        let Some(recording) = deleting.get_untracked() else {
            return;
        };
        let key = recording.key();
        let plays =
            past.with_untracked(|past| past.as_ref().is_some_and(|past| past.key(None) == key));
        if plays {
            close.run(key.channel);
        }
        intents.send(Request::DeleteRecording { key });
    });
    let what = move || {
        deleting.get().map_or_else(String::new, |recording| {
            let source = recording.source.as_ref();
            let title = source.map_or("", |source| source.title.trim());
            let mark = if title.is_empty() { "" } else { ", " };
            format!(
                "{}{mark}{title}, {}. The files are gone for good.",
                recording_name(channels, &recording),
                recording_facts(&recording, now.get())
            )
        })
    };
    view! {
        AlertDialog(open = asking) {
            AlertDialogContent {
                AlertDialogHeader {
                    AlertDialogTitle {"Delete this recording?"}
                    AlertDialogDescription {{what}}
                }
                AlertDialogFooter {
                    AlertDialogCancel {"Don't delete"}
                    AlertDialogAction(variant = ButtonVariant::Destructive, on:click = move |_| delete.run(())) {"Delete"}
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroU64;

    use siphon_shared::riffle::RecordedChannel;

    use super::*;

    fn of_channel(id: u64) -> RecordingView {
        RecordingView {
            stream_id: NonZeroU64::MIN,
            variant: "chunked".into(),
            source: (id != 0).then(|| RecordedChannel {
                id,
                login: String::new(),
                title: String::new(),
            }),
            recorded_at_ms: 0,
            start_ms: 0,
            end_ms: 0,
            bytes: 0,
            kept: None,
        }
    }

    #[test]
    fn recordings_are_grouped_by_their_channel() {
        let list = [0, 7, 0, 9, 7].map(of_channel);
        assert_eq!(recorded_channels(&list), [(7, 2), (9, 1), (0, 2)]);
    }

    #[test]
    fn a_recording_says_when_how_long_and_how_large() {
        let recording = RecordingView {
            stream_id: NonZeroU64::MIN,
            variant: "1080p60-portrait".into(),
            source: None,
            recorded_at_ms: 0,
            start_ms: 60_000,
            end_ms: 3_720_000,
            bytes: 3 << 30,
            kept: None,
        };
        assert_eq!(
            recording_facts(&recording, 3 * 3_600_000),
            "3h ago · 1:01:00 · 3.00 GiB · 1080p60"
        );
    }
}
