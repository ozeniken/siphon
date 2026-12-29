//! The recordings that can be played: the list under the running ones on Home,
//! and what a recording is called.

use std::rc::Rc;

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

use super::ChannelAvatarProps;
use super::ICON_PLAY;
use super::ViewState;
use super::channel_display_name;
use super::fallback_hue;
use super::find_channel;
use super::initials;
use super::recording_count;
use crate::format::format_ago;
use crate::format::format_bytes;
use crate::format::format_duration_ms;
use crate::riffle::UiState;

/// How many rows the list gets, and how many more with each press.
const PAGE: usize = 50;

type Channels = RwSignal<Rc<Vec<RwSignal<ChannelView, LocalStorage>>>, LocalStorage>;

/// Whose recording it is: the channel's name today, or what it was called then.
pub(super) fn recording_name(channels: Channels, recording: &RecordingView) -> String {
    let Some(source) = &recording.source else {
        return "Unknown channel".to_owned();
    };
    find_channel(channels, source.id).map_or_else(
        || source.login.clone(),
        |channel| channel.with(channel_display_name),
    )
}

/// When it was on air, how long it is, its size and its quality.
pub(super) fn recording_facts(recording: &RecordingView, now_ms: i64) -> String {
    let quality = recording.variant.trim_end_matches("-portrait");
    let quality = if quality == "chunked" {
        "source"
    } else {
        quality
    };
    [
        &format_ago(recording.recorded_at_ms, now_ms),
        &format_duration_ms(recording.end_ms - recording.start_ms),
        &format_bytes(recording.bytes),
        quality,
    ]
    .join(" · ")
}

/// The picture of a recording's channel, or the initials of its name.
#[component]
#[allow(clippy::needless_pass_by_value, clippy::redundant_clone)]
pub(super) fn RecordingAvatar(state: UiState, recording: Rc<RecordingView>) -> impl IntoView {
    let channels = state.channels;
    let id = recording.key().channel;
    let known = Signal::derive_local(move || find_channel(channels, id));
    let name = Signal::derive_local(move || recording_name(channels, &recording));
    let state = StoredValue::new_local(state);
    view! {
        for channel in move || known.get(), key = move |_: &RwSignal<ChannelView, LocalStorage>| id {
            ChannelAvatar(state = state.get_value(), channel = channel)
        }
        if move || known.get().is_none() {
            box(
                class = "avatar avatar-small",
                style:background-color = Some(format!("oklch(0.540 0.110 {:.1})", fallback_hue(id)))
            ) {
                text {{move || initials(&name.get())}}
            }
        }
    }
}

/// Every recording the daemon can play, newest first.
#[component]
#[allow(clippy::needless_pass_by_value, clippy::redundant_clone)]
pub(super) fn PastRecordings(state: UiState, view: ViewState) -> impl IntoView {
    let recordings = state.recordings;
    let most = RwSignal::new_local(PAGE);
    let count = Signal::derive_local(move || {
        recordings.with(|recordings| recordings.as_ref().map_or(0, |list| list.len()))
    });
    // What just stopped recording is one more to play.
    let ask = RenderEffect::new({
        let intents = Rc::clone(&view.intents);
        let conn = state.conn;
        let pipelines = state.pipelines;
        move |previous: Option<(bool, usize)>| {
            let now = (
                conn.with(|conn| *conn == ConnHealth::Connected),
                recording_count(&pipelines.get()),
            );
            if now.0 && previous != Some(now) {
                intents.send(Request::GetRecordings);
            }
            now
        }
    });
    let _ask = StoredValue::new_local(ask);
    let state = StoredValue::new_local(state);
    let view = StoredValue::new_local(view);

    view! {
        if move || count.get() > 0 {
            row(class = "merged-subhead past-head") {
                text {"Past recordings"}
                text(class = "head-note") {{move || count.get().to_string()}}
            }
        }
        for recording in move || recordings.with(|recordings| {
            let list = recordings.as_deref().map_or(&[][..], |list| list);
            list.iter().take(most.get()).cloned().map(Rc::new).collect::<Vec<_>>()
        }), key = |recording: &Rc<RecordingView>| recording.clone() {
            PastRecording(
                state = state.get_value(),
                view = view.get_value(),
                recording = recording
            )
        }
        if move || { count.get() > most.get() } {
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
fn PastRecording(state: UiState, view: ViewState, recording: Rc<RecordingView>) -> impl IntoView {
    let channels = state.channels;
    let now = view.now;
    let play = view.play_recording;
    let playing_sig = view.wall.recording;
    let title = recording
        .source
        .as_ref()
        .map_or_else(String::new, |source| source.title.trim().to_owned());
    let title = StoredValue::new_local(title);
    let row = StoredValue::new_local(Rc::clone(&recording));
    let name = Signal::derive_local(move || recording_name(channels, &row.get_value()));
    let facts = Signal::derive_local(move || recording_facts(&row.get_value(), now.get()));
    let playing =
        Signal::derive_local(move || playing_sig.with(|playing| *playing == Some(row.get_value())));

    view! {
        control(
            class = "past",
            class:playing = move || playing.get(),
            tabindex = Focus::Sequential,
            a11y:label = move || format!("Play {}, {}", name.get(), facts.get()),
            on:click = move |_| play.run(row.get_value())
        ) {
            RecordingAvatar(state = state, recording = recording)
            column(class = "rec-main") {
                text(class = "rec-title") {{move || name.get()}}
                if move || title.with_value(|title| !title.is_empty()) {
                    text(class = "rec-meta") {{title.get_value()}}
                }
                text(class = "rec-meta") {{move || facts.get()}}
            }
            vector(class = "icon past-play", prop:svg = ICON_PLAY)
        }
    }
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroU64;

    use super::*;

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
        };
        assert_eq!(
            recording_facts(&recording, 3 * 3_600_000),
            "3h ago · 1:01:00 · 3.00 GiB · 1080p60"
        );
    }
}
