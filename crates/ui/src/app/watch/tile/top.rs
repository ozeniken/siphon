//! What a stream is, and the buttons for the stream as a whole.

use std::rc::Rc;

use siphon_shared::riffle::ChannelView;
use siphon_shared::riffle::Request;
use zgui::prelude::*;
use zgui::reactive::LocalStorage;
use zgui::reactive::RwSignal;
use zgui::reactive::Signal;
use zgui::reactive::StoredValue;

use super::COMPACT;
use super::ChannelRow;
use super::TINY;
use super::TileUi;
use super::Toggle;
use crate::app::ViewState;
use crate::app::channels::ChannelAvatarProps;
use crate::app::channels::channel_display_name;
use crate::app::channels::find_channel;
use crate::app::channels::name_signal;
use crate::app::follow::FollowButtonProps;
use crate::app::icons::ICON_CLOSE;
use crate::app::mini::ICON_MINI_LEAVE;
use crate::app::vods::PastBroadcast;
use crate::app::vods::PastInfoProps;
use crate::format::format_ago;
use crate::format::format_count;
use crate::format::format_uptime;
use crate::riffle::UiState;

const ICON_PRIMARY: &str = r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24"><path d="M12 3.5l2.6 5.4 5.9.8-4.3 4.1 1 5.9-5.2-2.8-5.2 2.8 1-5.9L3.5 9.7l5.9-.8z" stroke="currentColor" stroke-width="1.8" stroke-linejoin="round" fill="none"/></svg>"#;

/// The top of a tile.
#[component]
pub(super) fn TileTop(tile: TileUi, channel: ChannelRow) -> impl IntoView {
    let TileUi {
        id,
        state,
        view,
        name,
        place,
        alone,
        mini_on,
        clicked,
        ..
    } = tile;
    let recorded = tile.recorded();
    let primary = tile.primary();
    let (past, now, remove_stream) =
        view.with_value(|view| (view.wall.past.playing, view.now, view.remove_stream));
    let compact = Signal::derive_local(move || place.get().width < COMPACT);
    let tiny = Signal::derive_local(move || place.get().width < TINY);

    view! {
        row(class = "tile-top") {
            for past in move || past.get(), key = |past: &PastBroadcast| past.key(None) {
                PastInfo(state = state.get_value(), now = now, past = past)
            }
            for channel in move || channel.get().filter(|_| !recorded.get()), key = move |_: &RwSignal<ChannelView, LocalStorage>| id {
                StreamInfo(state = state.get_value(), now = now, channel = channel)
            }
            if move || !recorded.get() && (!compact.get() || mini_on.get() && !tiny.get()) {
                row(class = "tile-actions", on:pointer_down = move |ev: &mut EventCx<'_, events::PointerDown>| tile.hold(ev)) {
                    StreamActions(id = id, state = state.get_value(), view = view.get_value())
                }
            }
            if move || !alone.get() && !recorded.get() {
                control(
                    class = "text-btn tile-primary",
                    class:on = move || primary.get(),
                    class:clicked = move || clicked.get() == Some(Toggle::Primary),
                    tabindex = Focus::Sequential,
                    a11y:label = move || if primary.get() {
                        format!("Make {} the same size as the others", name.get())
                    } else {
                        format!("Make {} primary, larger than the others", name.get())
                    },
                    on:pointer_leave = move |_| clicked.set(None),
                    on:click = move |_| tile.toggle(Toggle::Primary)
                ) {
                    vector(class = "icon", prop:svg = ICON_PRIMARY)
                    if move || !compact.get() {
                        text {"Primary"}
                    }
                }
            }
            if move || mini_on.get() {
                control(
                    class = "icon-btn",
                    tabindex = Focus::Sequential,
                    a11y:label = "Back to the full window",
                    on:pointer_down = move |ev: &mut EventCx<'_, events::PointerDown>| tile.hold(ev),
                    on:click = move |_| tile.toggle_mini()
                ) {
                    vector(class = "icon", prop:svg = ICON_MINI_LEAVE)
                }
            }
            control(
                class = "icon-btn",
                tabindex = Focus::Sequential,
                a11y:label = move || if recorded.get() {
                    "Close this past broadcast".to_owned()
                } else {
                    format!("Stop watching {}", name.get())
                },
                on:pointer_down = move |ev: &mut EventCx<'_, events::PointerDown>| tile.hold(ev),
                on:click = move |_| remove_stream.run(id)
            ) {
                vector(class = "icon icon-close", prop:svg = ICON_CLOSE)
            }
        }
    }
}

/// What a stream is, at the top of its picture.
#[component]
#[allow(clippy::needless_pass_by_value)]
fn StreamInfo(
    state: UiState,
    now: RwSignal<i64, LocalStorage>,
    channel: RwSignal<ChannelView, LocalStorage>,
) -> impl IntoView {
    view! {
        ChannelAvatar(state = state, channel = channel)
        column(class = "stream-info") {
            box(class = "stream-title") {
                text {{move || channel.with(|channel| {
                    channel.title.clone().unwrap_or_else(|| "No title".to_owned())
                })}}
            }
            box(class = "stream-meta") {
                text(class = "stream-name") {{move || channel.with(channel_display_name)}}
                text {{move || channel.with(|channel| stream_facts(channel, now.get()))}}
            }
        }
    }
}

/// What the selected stream's channel can be told: follow it on Twitch, or keep it
/// in the list.
#[component]
#[allow(clippy::needless_pass_by_value)]
fn StreamActions(id: u64, state: UiState, view: ViewState) -> impl IntoView {
    let channels = state.channels;
    let intents = StoredValue::new_local(Rc::clone(&view.intents));
    let unlisted = Signal::derive_local(move || {
        find_channel(channels, id).is_some_and(|row| row.with(|channel| !channel.followed))
    });
    view! {
        if move || unlisted.get() {
            control(
                class = "btn",
                tabindex = Focus::Sequential,
                a11y:label = "Add this channel to your channels",
                on:click = move |_| intents.with_value(|intents| {
                    intents.send(Request::AddChannel(id));
                })
            ) {"Add to channels"}
        }
        FollowButton(id = id, state = state, view = view, name = name_signal(channels, id))
    }
}

/// The game, viewers and uptime of a live channel, each after a dot, or since
/// when an offline one is.
fn stream_facts(channel: &ChannelView, now_ms: i64) -> String {
    if !channel.live {
        return channel.last_live_ms.map_or_else(
            || " · offline".to_owned(),
            |at| format!(" · offline · last live {}", format_ago(at, now_ms)),
        );
    }
    let game = channel.game.clone();
    let viewers = channel
        .viewers
        .map(|viewers| format!("{} viewers", format_count(viewers)));
    let uptime = channel
        .stream_start_ms
        .map(|start| format!("up {}", format_uptime(now_ms - start)));
    [game, viewers, uptime]
        .into_iter()
        .flatten()
        .filter(|fact| !fact.is_empty())
        .fold(String::new(), |line, fact| line + " · " + &fact)
}
