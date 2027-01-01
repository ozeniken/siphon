//! What Home shows beside the channels: the running recordings and the
//! notifications.

use std::rc::Rc;

use siphon_shared::riffle::LogEntry;
use siphon_shared::riffle::LogLevel;
use siphon_shared::riffle::PipelineState;
use siphon_shared::riffle::PipelineView;
use siphon_shared::riffle::QualityRef;
use siphon_shared::riffle::Request;
use siphon_shared::riffle::StreamKey;
use zgui::prelude::*;
use zgui::reactive::LocalStorage;
use zgui::reactive::RwSignal;
use zgui::reactive::Signal;
use zgui::reactive::UnsyncCallback;
use zgui_ui::prelude::*;

use super::ViewState;
use super::channels::AvatarOfProps;
use super::channels::channel_named;
use super::channels::fallback_hue;
use super::channels::find_channel;
use super::channels::name_signal;
use super::colors::chat_css_color;
use super::enter;
use super::home::ListThumbProps;
use super::log_line;
use super::recording::Coverage;
use super::recording::SavedPiece;
use super::top_bar::conn_label;
use crate::format::format_ago;
use crate::format::format_bytes;
use crate::riffle::UiState;
use crate::shared::Shared;

#[component]
#[allow(
    clippy::needless_pass_by_value,
    clippy::redundant_clone,
    clippy::too_many_lines
)]
pub(super) fn RecordingsPanel(state: UiState, view: ViewState) -> impl IntoView {
    let pipelines = state.pipelines;
    let config = state.config;
    let toasts = use_toaster();
    let record_once: Rc<dyn Fn()> = {
        let channels = state.channels;
        let state = state.clone();
        let settings = state.settings;
        let login_draft = view.once_login;
        let quality_draft = view.once_quality;
        Rc::new(move || {
            let typed = login_draft.get_untracked();
            let name = typed.trim().trim_start_matches('@');
            if name.is_empty() {
                return;
            }
            let Some(channel) = channel_named(channels, name) else {
                if let Some(toasts) = &toasts {
                    toasts.push(Toast::new(format!("{name} is not one of your channels")));
                }
                return;
            };
            // A typed quality (a variant id, or a height token) wins; an
            // empty field falls back to the preferred-quality setting,
            // whose height token the daemon resolves at or below its cap.
            let typed = quality_draft.get_untracked().trim().to_owned();
            let quality = if typed.is_empty() {
                settings.get_untracked().preferred_quality.quality_ref()
            } else {
                Some(QualityRef::exact(&typed))
            };
            state.record_once(channel, quality);
            login_draft.set(String::new());
        })
    };
    let portrait = Binding::controlled(
        Signal::derive_local(move || config.with(|config| config.record_dual_format)),
        {
            let intents = Rc::clone(&view.intents);
            move |on: bool| {
                intents.send(Request::SetRecordDualFormat(on));
            }
        },
    );
    let login_draft = view.once_login;
    let quality_draft = view.once_quality;
    let row_state = state.clone();
    let row_view = view.clone();
    let starting_state = state.clone();
    let asked = state.record_asked;

    view! {
        column(class = "right-tab-panel") {
            ScrollArea(class = "scrollable") {
                column(class = "list") {
                    for pipeline in move || recordings(&pipelines.get()), key = |pipeline: &RwSignal<PipelineView, LocalStorage>| {
                        // The broadcast too: a streamer who starts over has two.
                        pipeline.with_untracked(|pipeline| pipeline.key.clone())
                    } {
                        RecordingRow(
                            state = row_state.clone(),
                            view = row_view.clone(),
                            pipeline = pipeline
                        )
                    }
                    for id in move || asked.get(), key = |id: &u64| *id {
                        StartingRow(state = starting_state.clone(), id = id)
                    }
                    if move || recordings(&pipelines.get()).is_empty() && asked.get().is_empty() {
                        text(class = "empty-row") {
                            "Nothing is recording. Press Record on a live channel, or turn on Record when live in its settings. The Watch page plays what was recorded before."
                        }
                    }
                }
                ListThumb()
            }
            row(class = "adhoc-record-form") {
                Input(
                    value = login_draft,
                    placeholder = "Record a channel once",
                    class = "adhoc-input",
                    on:key_down = enter(&record_once)
                )
                Input(
                    value = quality_draft,
                    placeholder = "Quality",
                    class = "adhoc-quality-input",
                    on:key_down = enter(&record_once)
                )
                row(class = "adhoc-portrait") {
                    Switch(size = SwitchSize::Sm, checked = portrait)
                    text(class = "adhoc-portrait__text") {"Portrait also"}
                }
                control(
                    class = "btn",
                    tabindex = Focus::Sequential,
                    on:click = move |_| record_once()
                ) {"Record"}
            }
        }
    }
}

/// A recording that was asked for and does not run yet.
#[component]
#[allow(clippy::needless_pass_by_value)]
fn StartingRow(state: UiState, id: u64) -> impl IntoView {
    let name = name_signal(state.channels, id);
    view! {
        column(class = "recording") {
            row(class = "rec-row") {
                AvatarOf(state = state, id = id, name = name, class = "avatar rec-avatar")
                column(class = "rec-main") {
                    text(class = "rec-title") {{move || name.get()}}
                }
                row(class = "rec-status writing") {
                    text {"Recording"}
                }
            }
        }
    }
}

#[component]
#[allow(
    clippy::needless_pass_by_value,
    clippy::redundant_clone,
    clippy::too_many_lines
)]
fn RecordingRow(
    state: UiState,
    view: ViewState,
    pipeline: RwSignal<PipelineView, LocalStorage>,
) -> impl IntoView {
    let key = pipeline.get_untracked().key;
    let channels = state.channels;
    let id = key.channel;
    let edge_color = Signal::derive_local(move || {
        find_channel(channels, id).map_or_else(
            || format!("oklch(0.549 0.140 {:.1})", fallback_hue(id)),
            |row| row.with(|channel| chat_css_color(channel.chat_color)),
        )
    });
    let name = name_signal(channels, id);
    let title =
        Signal::derive_local(move || pipeline.with(|pipeline| pipeline.title.trim().to_owned()));
    let active = Signal::derive_local(move || {
        pipeline.with(|pipeline| {
            pipeline.recording || pipeline.disk.as_ref().is_some_and(|disk| disk.active)
        })
    });
    let failed = Signal::derive_local(move || {
        pipeline.with(|pipeline| {
            pipeline
                .disk
                .as_ref()
                .and_then(|disk| disk.last_error.clone())
                .or_else(|| pipeline.last_error.clone())
                .or_else(|| {
                    (pipeline.state == PipelineState::Failed).then(|| "pipeline failed".to_owned())
                })
        })
    });
    let has_disk = Signal::derive_local(move || pipeline.with(|pipeline| pipeline.disk.is_some()));
    let status_text = Signal::derive_local(move || {
        if failed.get().is_some() {
            "Failed".to_owned()
        } else if active.get() {
            "Recording".to_owned()
        } else if has_disk.get() {
            "Complete".to_owned()
        } else {
            "Stopped".to_owned()
        }
    });
    let quality = Signal::derive_local(move || {
        pipeline.with(|pipeline| {
            pipeline
                .key
                .quality
                .as_ref()
                .map(ToString::to_string)
                .or_else(|| pipeline.variant.clone())
                .unwrap_or_else(|| "best".to_owned())
        })
    });
    let coverage = Signal::derive_local(move || pipeline.with(Coverage::of));
    let size = Signal::derive_local(move || {
        let bytes = pipeline.with(|pipeline| pipeline.disk.as_ref().map_or(0, |disk| disk.bytes));
        format_bytes(bytes)
    });
    let stop_key = key.clone();
    let stop = UnsyncCallback::new({
        let intents = Rc::clone(&view.intents);
        move |()| {
            intents.send(Request::PipelineStop {
                key: stop_key.clone(),
                force: false,
            });
        }
    });

    view! {
        column(
            class = "recording",
            var:--channel-color = move || Some(edge_color.get())
        ) {
            row(class = "rec-row") {
                AvatarOf(state = state, id = id, name = name, class = "avatar rec-avatar")
                column(class = "rec-main") {
                    text(class = "rec-title") {{move || name.get()}}
                    if move || !title.get().is_empty() {
                        text(class = "rec-meta") {{move || title.get()}}
                    }
                    if move || failed.get().is_some() {
                        text(class = "rec-error") {{move || failed.get().unwrap_or_default()}}
                    }
                }
                row(
                    class = "rec-status",
                    class:writing = move || active.get() && failed.get().is_none(),
                    class:done = move || !active.get() && has_disk.get() && failed.get().is_none(),
                    class:failed = move || failed.get().is_some(),
                    class:idle = move || !active.get() && !has_disk.get() && failed.get().is_none()
                ) {
                    text {{move || status_text.get()}}
                }
                if move || active.get() {
                    control(
                        class = "rec-stop-btn",
                        tabindex = Focus::Sequential,
                        a11y:label = "Stop recording",
                        on:click = move |_| stop.run(())
                    ) {"Stop"}
                }
            }
            column(class = "rec-body") {
                box(
                    class = "rec-line",
                    a11y:label = move || coverage.with(Coverage::saved_text)
                ) {
                    for piece in move || coverage.with(Coverage::pieces), key = |piece: &SavedPiece| piece.clone() {
                        box(class = "rec-piece", style:left = Some(piece.left), style:width = Some(piece.width)) {}
                    }
                }
                row(class = "rec-facts now") {
                    text {{move || coverage.with(Coverage::recording_at)}}
                    spacer()
                    text {{move || coverage.with(Coverage::stream_at)}}
                }
                row(class = "rec-facts") {
                    text {{move || coverage.with(Coverage::saved_text)}}
                    spacer()
                    text {{move || format!("{} · {}", size.get(), quality.get())}}
                }
                text(
                    class = "rec-facts",
                    class:missing = move || coverage.with(Coverage::is_incomplete)
                ) {{move || coverage.with(Coverage::gaps)}}
            }
        }
    }
}

#[component]
#[allow(
    clippy::needless_pass_by_value,
    clippy::redundant_clone,
    clippy::too_many_lines
)]
pub(super) fn NotificationsPanel(state: UiState, view: ViewState) -> impl IntoView {
    let notices = state.notices;
    let logs = state.logs;
    let channels = state.channels;
    let conn = state.conn;
    let pipelines = state.pipelines;
    let notice_count = Signal::derive_local(move || notices.get().len());
    let logs_note = Signal::derive_local(move || {
        let conn = conn.get();
        let pipelines = pipelines.get();
        let count = pipelines.len();
        let writing = pipelines
            .iter()
            .filter(|pipeline| pipeline.with(is_recorded))
            .count();
        format!(
            "{} · {count} pipeline{} · {writing} writing",
            conn_label(conn),
            if count == 1 { "" } else { "s" }
        )
    });
    let now = view.now;

    view! {
        column(class = "right-tab-panel") {
            ScrollArea(class = "scrollable") {
                column(class = "merged-body") {
                    row(class = "merged-subhead") {
                        text {"Notifications"}
                        spacer()
                        text(class = "head-note") {{move || format!("{} recent", notice_count.get())}}
                    }
                    if move || notices.get().is_empty() {
                        text(class = "notif-empty") {"No notifications yet."}
                    }
                    for note in move || (*notices.get()).clone().into_iter().rev().collect::<Vec<_>>(), key = |note: &crate::riffle::Notice| note.id {
                        NotificationRow(note = note, now = now)
                    }
                    row(class = "merged-subhead") {
                        text {"Logs"}
                        spacer()
                        text(class = "head-note") {{move || logs_note.get()}}
                    }
                    column(class = "utility-body") {
                        if move || logs.with(Vec::is_empty) {
                            text(class = "empty-row") {"No log lines yet."}
                        }
                        for entry in move || logs.with(|logs| logs.iter().rev().cloned().collect::<Vec<_>>()), key = |entry: &Shared<LogEntry>| (entry.seq, entry.at_ms) {
                            text(
                                class = "log-line",
                                class:warn = entry.level == LogLevel::Error
                            ) {{log_line(channels, &entry)}}
                        }
                    }
                }
                ListThumb()
            }
        }
    }
}

#[component]
#[allow(clippy::needless_pass_by_value)]
fn NotificationRow(note: crate::riffle::Notice, now: RwSignal<i64, LocalStorage>) -> impl IntoView {
    let is_live = note.summary.ends_with("is LIVE");
    let is_changed = note.summary.contains(" changed");
    let icon_class = if is_live {
        "notif-icon live"
    } else {
        "notif-icon"
    };
    let glyph = if is_changed { "✎" } else { "●" };
    let summary = note.summary;
    let body = RwSignal::new_local(note.body);
    let at = note.at_ms;
    view! {
        row(class = "notif-row") {
            box(class = icon_class) {
                text {{glyph}}
            }
            column(class = "notif-text") {
                text(class = "notif-summary") {{summary}}
                if move || !body.get().is_empty() {
                    text(class = "notif-body") {{move || body.get()}}
                }
            }
            text(class = "notif-time") {{move || format_ago(at, now.get())}}
        }
    }
}

const fn is_recorded(pipeline: &PipelineView) -> bool {
    pipeline.recording || pipeline.disk.is_some()
}

/// How many recordings are running.
pub(super) fn recording_count(pipelines: &[RwSignal<PipelineView, LocalStorage>]) -> usize {
    pipelines
        .iter()
        .filter(|pipeline| pipeline.with(is_recorded))
        .count()
}

/// The pipelines of a channel that are being recorded.
pub(super) fn recording_keys(
    pipelines: &[RwSignal<PipelineView, LocalStorage>],
    channel: u64,
) -> Vec<StreamKey> {
    pipelines
        .iter()
        .filter_map(|pipeline| {
            pipeline.with(|pipeline| {
                (pipeline.key.channel == channel && pipeline.recording)
                    .then(|| pipeline.key.clone())
            })
        })
        .collect()
}

fn recordings(
    pipelines: &[RwSignal<PipelineView, LocalStorage>],
) -> Vec<RwSignal<PipelineView, LocalStorage>> {
    pipelines
        .iter()
        .filter(|pipeline| pipeline.with_untracked(is_recorded))
        .copied()
        .collect()
}

/// The first failure that belongs to a pipeline: the disk recorder's, the
/// stream's, or a scheduler that gave up.
pub(super) fn pipeline_error(pipeline: &PipelineView) -> Option<String> {
    pipeline
        .disk
        .as_ref()
        .and_then(|disk| disk.last_error.clone())
        .or_else(|| pipeline.last_error.clone())
        .or_else(|| (pipeline.state == PipelineState::Failed).then(|| "pipeline failed".to_owned()))
}
