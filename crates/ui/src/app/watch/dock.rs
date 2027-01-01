//! The chat beside the streams: its tabs, and the chat of the one picked.

use std::rc::Rc;

use siphon_shared::riffle::Request;
use zgui::prelude::*;
use zgui::reactive::LocalStorage;
use zgui::reactive::RenderEffect;
use zgui::reactive::RwSignal;
use zgui::reactive::Signal;
use zgui::reactive::StoredValue;
use zgui::reactive::UnsyncCallback;
use zgui_ui_primitives::Side;

use super::add_stream::AddStreamProps;
use super::streams::Streams;
use super::streams::needed_chats;
use crate::app::ViewState;
use crate::app::chat::ChatDockBodyProps;
use crate::app::chat::ChatPillProps;
use crate::app::chat::unread_since;
use crate::app::chat_search::ChatSearchPanelProps;
use crate::app::icons::ICON_FS_COMPRESS;
use crate::app::icons::ICON_SEARCH;
use crate::app::tabs::TabPill;
use crate::app::vods::PastBroadcast;
use crate::app::vods::PastChatBodyProps;
use crate::app::wall::Wall;
use crate::chat_rooms::ChatRoom;
use crate::riffle::UiState;

const ICON_CHAT_HIDE: &str = r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24"><path d="M5 6l6 6-6 6M12 6l6 6-6 6" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" fill="none"/></svg>"#;

/// Which chat is in the dock.
#[derive(Clone, Copy)]
pub(super) struct Chats {
    /// Whether a past broadcast plays, which has its own chat beside those of the
    /// channels.
    past_plays: Signal<bool, LocalStorage>,
    /// Whether that one is picked.
    past: Signal<bool, LocalStorage>,
    /// Whether the channel's live stream is behind, so that its chat goes back with it.
    rewound: Signal<bool, LocalStorage>,
    /// Whether the chat from then shows. The live one stays until the other is here.
    rewound_ready: Signal<bool, LocalStorage>,
}

impl Chats {
    fn of(state: &UiState, wall: &Wall, streams: Streams) -> Self {
        let playing = wall.past.playing;
        let past_plays = Signal::derive_local(move || playing.with(Option::is_some));
        let picked = wall.chat.past;
        let past = Signal::derive_local(move || past_plays.get() && picked.get());
        let behind = wall.chat.rewound;
        let rewound = Signal::derive_local(move || {
            let behind = behind.get().map(|(channel, _)| channel);
            !past_plays.get() && behind.is_some() && behind == streams.chat.get()
        });
        let keep_live = wall.chat.keep_live;
        let then = state.vods.chat.clone();
        let rewound_ready = Signal::derive_local(move || {
            let here = then.missing.get() || !then.rooms.all().is_empty();
            rewound.get() && !keep_live.get() && here
        });
        Self {
            past_plays,
            past,
            rewound,
            rewound_ready,
        }
    }
}

/// Has the daemon join the chats the page needs, for as long as the caller is mounted.
/// It joins the union of every connection's desired rooms, so this one announces its
/// own whenever they change.
pub(super) fn join_chats(state: &UiState, view: &ViewState, streams: Streams) {
    let needed = needed_chats(state.channels, &view.wall, streams.rooms);
    let rooms_effect = RenderEffect::new({
        let intents = Rc::clone(&view.intents);
        move |previous: Option<Vec<u64>>| {
            let rooms = needed.get();
            if previous.as_ref() != Some(&rooms) {
                intents.send(Request::ChatSetRooms(rooms.clone()));
            }
            rooms
        }
    });
    let _rooms_effect = StoredValue::new_local(rooms_effect);
    // And again on every snapshot and health change, equal or not: a new
    // connection starts with no rooms, whichever daemon it reaches.
    let rejoin_effect = RenderEffect::new({
        let intents = Rc::clone(&view.intents);
        let conn = state.conn;
        move |previous: Option<()>| {
            conn.track();
            if previous.is_some() {
                intents.send(Request::ChatSetRooms(needed.get_untracked()));
            }
        }
    });
    let _rejoin_effect = StoredValue::new_local(rejoin_effect);
}

/// Counts the messages that arrive in the channels whose chat is not open, for as long
/// as the caller is mounted. Opening a chat clears its count.
pub(super) fn count_unread(state: &UiState, wall: &Wall, chat: Signal<Option<u64>, LocalStorage>) {
    // An effect for each room, so that a message is no work for the others.
    let unread_effect = RenderEffect::new({
        let wall = wall.clone();
        let chat_rooms = state.chat_rooms;
        let settings = state.settings;
        move |_previous: Option<Vec<RenderEffect<()>>>| {
            let count = |room: ChatRoom| {
                let wall = wall.clone();
                RenderEffect::new(move |_previous: Option<()>| {
                    let read = chat.get() == Some(room.channel);
                    let hide_blocked =
                        settings.with_untracked(|settings| settings.chat.hide_blocked);
                    let new = room.rows.with(|rows| {
                        let mut seen = wall.chat.seen.borrow_mut();
                        let new = unread_since(rows, seen.get(&room.channel), hide_blocked);
                        if let Some(last) = rows.last() {
                            seen.insert(room.channel, (last.id(), last.at_ms()));
                        }
                        new
                    });
                    let known = wall
                        .chat
                        .unread
                        .with_untracked(|unread| unread.get(&room.channel).copied());
                    if (read && known.is_some()) || (!read && new > 0) {
                        let mut unread = (*wall.chat.unread.get_untracked()).clone();
                        if read {
                            unread.remove(&room.channel);
                        } else {
                            unread.insert(room.channel, known.unwrap_or(0) + new);
                        }
                        wall.chat.unread.set(Rc::new(unread));
                    }
                })
            };
            chat_rooms.all().iter().copied().map(count).collect()
        }
    });
    let _unread_effect = StoredValue::new_local(unread_effect);
}

/// The dock: the tabs of the chats, and the one that is picked.
#[component]
#[allow(clippy::needless_pass_by_value)]
pub(super) fn ChatColumn(
    state: UiState,
    view: ViewState,
    streams: Streams,
    width: RwSignal<f32, LocalStorage>,
    /// Whether the list for another stream is open.
    adding: RwSignal<bool, LocalStorage>,
    immersive: Signal<bool, LocalStorage>,
    /// Leaves full screen.
    leave: UnsyncCallback<()>,
) -> impl IntoView {
    let chats = Chats::of(&state, &view.wall, streams);
    let chat = view.wall.chat.clone();
    let (open, closed) = (chat.open, chat.closed);
    let (only, past_picked) = (chat.only, chat.past);
    let (searching, keep_live) = (chat.searching, chat.keep_live);
    let chat_pill = TabPill::new();
    let pill_active =
        Signal::derive_local(move || streams.chat.get().filter(|_| !chats.past.get()));
    let past = view.wall.past.playing;
    let search_channel = Signal::derive_local(move || {
        let past = past.with(|past| past.as_ref().map(PastBroadcast::channel));
        past.filter(|_| chats.past.get())
            .or_else(|| streams.chat.get())
    });
    let state = StoredValue::new_local(state);
    let view = StoredValue::new_local(view);

    view! {
        column(class = "chat-dock", style:width = move || Some(format!("{:.0}px", width.get())), a11y:label = "Chat") {
            row(class = "chat-head") {
                if move || chats.past_plays.get() && streams.rooms.get().is_empty() {
                    text(class = "chat-title") {"Chat back then"}
                } else {
                    if move || !chats.past_plays.get() && streams.rooms.get().len() < 2 && only.get().is_empty() {
                        text(class = "chat-title") {"Chat"}
                    } else {
                        row(class = "chat-pills", a11y:role = Role::TabList, a11y:label = "Chats") {
                            { chat_pill.mark() }
                            if move || chats.past_plays.get() {
                                PastPill(shown = past_picked, pill = chat_pill)
                            }
                            for id in move || streams.rooms.get(), key = |id: &u64| *id {
                                ChatPill(
                                    id = id,
                                    state = state.get_value(),
                                    view = view.get_value(),
                                    active = pill_active,
                                    pill = chat_pill
                                )
                            }
                        }
                    }
                }
                control(
                    class = "icon-btn chat-search-btn",
                    class:on = move || searching.get(),
                    tabindex = Focus::Sequential,
                    a11y:label = move || if searching.get() { "Close the search" } else { "Search saved chat" },
                    on:click = move |_| searching.update(|open| *open = !*open)
                ) {
                    vector(class = "icon", prop:svg = ICON_SEARCH)
                }
                if move || immersive.get() {
                    AddStream(state = state.get_value(), view = view.get_value(), members = streams.members, open = adding, side = Side::Bottom, class = "strip-add")
                    control(
                        class = "icon-btn",
                        tabindex = Focus::Sequential,
                        a11y:label = "Leave full screen",
                        on:click = move |_| leave.run(())
                    ) {
                        vector(class = "icon", prop:svg = ICON_FS_COMPRESS)
                    }
                }
                control(
                    class = "icon-btn chat-hide",
                    tabindex = Focus::Sequential,
                    a11y:label = "Hide chat",
                    on:click = {
                        move |_| {
                            if immersive.get_untracked() {
                                open.set(false);
                            } else {
                                closed.set(true);
                            }
                        }
                    }
                ) {
                    vector(class = "icon", prop:svg = ICON_CHAT_HIDE)
                }
            }
            if move || chats.rewound.get() && !searching.get() {
                row(class = "chat-moment") {
                    text {{move || if keep_live.get() { "Live chat" } else { "Chat at this moment" }}}
                    control(
                        class = "chat-moment__switch",
                        tabindex = Focus::Sequential,
                        on:click = move |_| keep_live.update(|keep| *keep = !*keep)
                    ) {
                        {move || if keep_live.get() { "Follow the video" } else { "Show live chat" }}
                    }
                }
            }
            if move || searching.get() {
                ChatSearchPanel(state = state.get_value(), view = view.get_value(), channel = search_channel)
            } else {
                if move || chats.past.get() || chats.rewound_ready.get() {
                    PastChatBody(state = state.get_value(), view = view.get_value())
                } else {
                    ChatDockBody(
                        state = state.get_value(),
                        view = view.get_value(),
                        active = streams.chat
                    )
                }
            }
        }
    }
}

/// The tab with the chat of the past broadcast that plays.
#[component]
fn PastPill(shown: RwSignal<bool, LocalStorage>, pill: TabPill) -> impl IntoView {
    let node = NodeRef::new();
    pill.follow(node, Signal::derive_local(move || shown.get()));
    view! {
        row(class = "chat-tab", node_ref = node) {
            control(
                class = "chat-pill",
                class:on = move || shown.get(),
                tabindex = Focus::Sequential,
                a11y:role = Role::Tab,
                on:click = move |_| shown.set(true)
            ) {"Back then"}
        }
    }
}
