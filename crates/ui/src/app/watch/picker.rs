//! The page to pick something to watch from.

use std::rc::Rc;

use siphon_shared::riffle::ChannelRef;
use zgui::prelude::*;
use zgui::reactive::LocalStorage;
use zgui::reactive::RenderEffect;
use zgui::reactive::Signal;
use zgui::reactive::StoredValue;
use zgui_ui::prelude::*;

use super::add_stream::OpenChannelProps;
use super::add_stream::candidates;
use crate::app::ViewState;
use crate::app::channels::ChannelAvatarProps;
use crate::app::channels::channel_display_name;
use crate::app::channels::find_channel;
use crate::app::channels::name_signal;
use crate::app::channels::tile_gradient;
use crate::app::colors::chat_hue;
use crate::app::recordings::RecordingListProps;
use crate::app::recordings::any_recorded;
use crate::app::recordings::keep_recordings_listed;
use crate::app::wall::Browse;
use crate::format::format_ago;
use crate::format::format_count;
use crate::riffle::UiState;
use crate::riffle::followed_rows;

/// The page to pick something to watch from: every channel, the live ones first,
/// each with its chat and its VODs, and under them the recordings.
#[component]
#[allow(clippy::needless_pass_by_value, clippy::redundant_clone)]
pub(super) fn StreamPicker(state: UiState, view: ViewState) -> impl IntoView {
    let channels = state.channels;
    let start_watch = view.start_watch;
    let live = candidates(channels, Signal::stored_local(Vec::new()));
    let offline = Signal::derive_local(move || {
        let rows = followed_rows(channels);
        let ids = rows
            .iter()
            .filter_map(|row| row.with(|channel| (!channel.live).then_some(channel.id)));
        ids.collect::<Vec<u64>>()
    });
    let open_state = state.clone();
    let open_view = view.clone();
    let any_recorded = any_recorded(&state);
    let _listed = StoredValue::new_local(keep_recordings_listed(&state, &view));
    let play_recording = view.play_recording;
    let now = view.now;
    let list_view = StoredValue::new_local(view.clone());
    let previews = StoredValue::new_local(state.previews.clone());
    // Previews go stale while the list is open, so the clock asks again too.
    let refresh = RenderEffect::new({
        let intents = Rc::clone(&view.intents);
        let conn = state.conn;
        move |_previous: Option<()>| {
            now.track();
            conn.track();
            let live = live.get();
            previews.with_value(|previews| previews.refresh(&live, &intents));
        }
    });
    let _refresh = StoredValue::new_local(refresh);
    let state = StoredValue::new_local(state);

    view! {
        ScrollArea(class = "live-picker") {
            column(class = "live-picker-body") {
                text(class = "live-picker-title") {
                    {move || if live.get().is_empty() { "Nobody is live" } else { "Live now" }}
                }
                if move || live.get().is_empty() && offline.get().is_empty() {
                    text(class = "live-picker-empty") {"Channels you added under Home show up here."}
                }
                OpenChannel(state = open_state, view = open_view, room = Signal::stored_local(true))
                row(class = "live-picker-grid") {
                    for id in move || live.get(), key = |id: &u64| *id {
                        for channel in move || find_channel(channels, id).into_iter().collect::<Vec<_>>(), key = move |_| id {
                            column(class = "pick") {
                                control(
                                    class = "pick-watch",
                                    tabindex = Focus::Sequential,
                                    a11y:label = move || format!("Watch {}", channel.with(channel_display_name)),
                                    on:click = move |_| start_watch.run(id)
                                ) {
                                    box(
                                        class = "pick-art",
                                        style:background-image = move || Some(tile_gradient(channel.with(|channel| chat_hue(channel.chat_color))))
                                    ) {
                                        if move || previews.with_value(|previews| previews.source(id)).is_some() {
                                            image(class = "pick-preview", src = move || previews.with_value(|previews| previews.source(id)))
                                        }
                                        if move || channel.with(|channel| channel.viewers.is_some()) {
                                            text(class = "pick-viewers") {{move || channel
                                                .with(|channel| channel.viewers)
                                                .map_or_else(String::new, |viewers| format!("{} viewers", format_count(viewers)))}}
                                        }
                                    }
                                    row(class = "pick-about") {
                                        ChannelAvatar(state = state.get_value(), channel = channel)
                                        column(class = "pick-text") {
                                            box(class = "pick-name") {
                                                text {{move || channel.with(channel_display_name)}}
                                            }
                                            box(class = "pick-line") {
                                                text {{move || channel.with(|channel| channel.title.clone().unwrap_or_default())}}
                                            }
                                            box(class = "pick-line") {
                                                text {{move || channel.with(|channel| channel.game.clone().unwrap_or_default())}}
                                            }
                                        }
                                    }
                                }
                                ChannelOpeners(view = list_view.get_value(), id = id, name = name_signal(channels, id), class = "pick-open under-text")
                            }
                        }
                    }
                }
                if move || !offline.get().is_empty() {
                    text(class = "live-picker-title past-title") {"Offline"}
                    row(class = "offline-list") {
                        for id in move || offline.get(), key = |id: &u64| *id {
                            for channel in move || find_channel(channels, id).into_iter().collect::<Vec<_>>(), key = move |_| id {
                                row(class = "offline-channel") {
                                    ChannelAvatar(state = state.get_value(), channel = channel)
                                    column(class = "pick-text") {
                                        box(class = "pick-name") {
                                            text {{move || channel.with(channel_display_name)}}
                                        }
                                        box(class = "pick-line") {
                                            text {{move || channel.with(|channel| channel.last_live_ms).map_or_else(
                                                String::new,
                                                |at| format!("Last live {}", format_ago(at, now.get()))
                                            )}}
                                        }
                                    }
                                    ChannelOpeners(view = list_view.get_value(), id = id, name = name_signal(channels, id), class = "pick-open")
                                }
                            }
                        }
                    }
                }
                if move || any_recorded.get() {
                    text(class = "live-picker-title past-title") {"Recordings"}
                    RecordingList(state = state.get_value(), view = list_view.get_value(), play = play_recording)
                }
            }
        }
    }
}

/// The buttons for what there is of a channel beside its stream: its chat, and
/// the page with its past broadcasts.
#[component]
#[allow(clippy::needless_pass_by_value)]
fn ChannelOpeners(
    view: ViewState,
    id: u64,
    name: Signal<String, LocalStorage>,
    class: &'static str,
) -> impl IntoView {
    let open_chat = view.open_chat;
    let browse = view.wall.browse;
    view! {
        row(class = class) {
            control(
                class = "btn",
                tabindex = Focus::Sequential,
                a11y:label = move || format!("Open the chat of {}", name.get()),
                on:click = move |_| open_chat.run(ChannelRef::Id(id))
            ) {"Chat"}
            control(
                class = "btn",
                tabindex = Focus::Sequential,
                a11y:label = move || format!("VODs of {}", name.get()),
                on:click = move |_| browse.set(Some(Browse::Vods(id)))
            ) {"VODs"}
        }
    }
}
