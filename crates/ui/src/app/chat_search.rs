//! Finding old messages in the chat that Siphon has saved, and going to where
//! they were said.

use std::rc::Rc;
use std::time::Duration;

use siphon_shared::riffle::ChatAuthor;
use siphon_shared::riffle::ChatQuery;
use siphon_shared::riffle::ChatRow;
use siphon_shared::riffle::SharedSource;
use zgui::prelude::*;
use zgui::reactive::LocalStorage;
use zgui::reactive::RenderEffect;
use zgui::reactive::RwSignal;
use zgui::reactive::Signal;
use zgui::reactive::StoredValue;
use zgui::reactive::UnsyncCallback;
use zgui_ui::prelude::*;

use super::ViewState;
use super::channels::find_channel;
use super::channels::name_signal;
use super::chat_items::ChatItem;
use super::chat_items::ChatItemViewProps;
use super::chat_rows::by_blocked;
use super::hover::Hover;
use super::hover::HoverCardProps;
use super::recordings::Channels;
use super::recordings::channel_name;
use super::user_card::UserCardPanelProps;
use crate::format::format_day;
use crate::riffle::ChatSearch;
use crate::riffle::Findings;
use crate::riffle::FoundRow;
use crate::riffle::JumpStep;
use crate::riffle::UiState;
use crate::shared::Shared;

/// How long nothing is typed before it is searched for.
const TYPED: Duration = Duration::from_millis(250);
/// How long before a message its VOD starts, so that one sees what led to it.
const LEAD_MS: i64 = 5_000;

/// What is typed, as a query.
fn read_query(words: &str, from: &str, channel: Option<u64>) -> Option<ChatQuery> {
    let text = words.trim();
    let from = from.trim().trim_start_matches('@');
    (!from.is_empty() || !text.is_empty()).then(|| ChatQuery {
        channel,
        from: (!from.is_empty()).then(|| ChatAuthor::Name(from.to_owned())),
        text: text.to_owned(),
        before: None,
    })
}

/// The search in the chat dock, in place of the chat.
#[component]
#[allow(clippy::needless_pass_by_value, clippy::redundant_clone)]
pub(super) fn ChatSearchPanel(
    state: UiState,
    view: ViewState,
    /// The channel whose chat was open.
    channel: Signal<Option<u64>, LocalStorage>,
) -> impl IntoView {
    let typed = RwSignal::new_local(String::new());
    let from = RwSignal::new_local(String::new());
    let everywhere = RwSignal::new_local(false);
    let scope = Signal::derive_local(move || channel.get().filter(|_| !everywhere.get()));
    let findings = state.search.findings;
    let field = NodeRef::new();
    // One opens this to type.
    let asked_for = view.wall.chat.search_again;
    let focusing = RenderEffect::new(move |_previous: Option<()>| {
        asked_for.track();
        if field.get().is_some() {
            field.focus();
            field.select_all();
        }
    });
    let _focusing = StoredValue::new_local(focusing);

    let search = StoredValue::new_local(state.search.clone());
    let intents = StoredValue::new_local(Rc::clone(&view.intents));
    // Dropping the timer stops it.
    let timer = StoredValue::new_local(None);
    let asking = RenderEffect::new(move |_previous: Option<()>| {
        let query = typed.with(|typed| from.with(|from| read_query(typed, from, scope.get())));
        timer.set_value(None);
        let Some(query) = query else {
            search.with_value(ChatSearch::clear);
            return;
        };
        let handle = set_timeout(TYPED, move || {
            search.with_value(|search| {
                intents.with_value(|intents| search.ask(query.clone(), intents));
            });
        });
        timer.set_value(Some(handle));
    });
    let _asking = StoredValue::new_local(asking);

    let settings = state.settings;
    let hide_blocked =
        Signal::derive_local(move || settings.with(|settings| settings.chat.hide_blocked));
    let rows = Signal::derive_local(move || {
        let hide_blocked = hide_blocked.get();
        findings.with(|findings| {
            let rows = findings.rows.iter();
            rows.filter(|found| !(hide_blocked && by_blocked(&found.row)))
                .cloned()
                .collect::<Vec<_>>()
        })
    });
    let older = UnsyncCallback::new(move |()| {
        search.with_value(|search| intents.with_value(|intents| search.ask_older(intents)));
    });
    let config = state.config;
    let saving = Signal::derive_local(move || config.with(|config| config.save_chat));
    let blank = Signal::derive_local(move || {
        typed.with(|typed| from.with(|from| read_query(typed, from, None).is_none()))
    });
    let failure = Signal::derive_local(move || findings.with(|findings| findings.failure.clone()));
    let status = Signal::derive_local(move || {
        if !saving.get() {
            return Some("Siphon is not saving chat. Turn on “Save chat” in Settings.".to_owned());
        }
        if blank.get() {
            let hint =
                "Search the chat Siphon has saved. Right-click a message to watch that moment.";
            return Some(hint.to_owned());
        }
        if let Some(failure) = failure.get() {
            return Some(failure);
        }
        findings.with(
            |findings| match (findings.rows.is_empty(), findings.loading) {
                (true, true) => Some("Searching…".to_owned()),
                (true, false) => Some("No saved message has that.".to_owned()),
                (false, _) => None,
            },
        )
    });
    let more = Signal::derive_local(move || findings.with(Findings::more));
    let name = {
        let channels = state.channels;
        Signal::derive_local(move || {
            channel
                .get()
                .map_or_else(String::new, |id| name_signal(channels, id).get())
        })
    };
    let scoped = Signal::derive_local(move || scope.get().is_some());
    let hover = Hover::new();
    provide_local_context(hover);
    let dock = NodeRef::new();
    let row_state = StoredValue::new_local(state.clone());
    let searching = view.wall.chat.searching;
    let card = state.user_card;
    let row_view = StoredValue::new_local(view);

    view! {
        column(
            class = "chat-body",
            node_ref = dock,
            on:key_down = move |ev: &mut EventCx<'_, events::KeyDown>| {
                if matches!(ev.key, Key::Named(NamedKey::Escape)) {
                    ev.prevent_default();
                    ev.stop_propagation();
                    if card.whom.with_untracked(Option::is_some) {
                        card.close();
                    } else {
                        searching.set(false);
                    }
                }
            }
        ) {
            UserCardPanel(state = state.clone(), view = row_view.get_value(), channel = channel)
            column(class = "search-form") {
                row(class = "search-fields") {
                    Input(
                        value = typed,
                        node_ref = field,
                        placeholder = "Search saved chat",
                        label = "Search saved chat",
                        class = "search-input"
                    )
                    Input(
                        value = from,
                        placeholder = "From anyone",
                        label = "Only messages from this chatter",
                        class = "search-input search-from"
                    )
                }
                if move || channel.get().is_some() {
                    row(class = "past-channels") {
                        control(
                            class = "past-channel",
                            class:on = move || scoped.get(),
                            tabindex = Focus::Sequential,
                            on:click = move |_| everywhere.set(false)
                        ) {{move || name.get()}}
                        control(
                            class = "past-channel",
                            class:on = move || !scoped.get(),
                            tabindex = Focus::Sequential,
                            on:click = move |_| everywhere.set(true)
                        ) {"All channels"}
                    }
                }
            }
            if move || status.get().is_some() {
                text(class = "chat-empty") {{move || status.get().unwrap_or_default()}}
            } else {
                FoundList(
                    state = row_state.get_value(),
                    view = row_view.get_value(),
                    rows = rows,
                    named = Signal::derive_local(move || !scoped.get()),
                    more = more,
                    older = older,
                    from = Some(from)
                )
            }
            HoverCard(state = state, hover = hover, dock = dock)
        }
    }
}

/// A message that was found, with what the ones above it leave to say.
#[derive(Clone, PartialEq, Eq, Hash)]
struct Entry {
    /// The day it was said, when the message above it is of another.
    day: Option<String>,
    /// As it is drawn.
    row: Shared<ChatRow>,
    channel: u64,
    sent_at_ms: i64,
}

fn entries(found: Vec<FoundRow>, channels: Channels, named: bool, now: i64) -> Vec<Entry> {
    let mut above = None;
    found
        .into_iter()
        .map(|found| {
            let FoundRow {
                channel,
                sent_at_ms,
                row,
            } = found;
            let day = format_day(sent_at_ms, now);
            let new_day = above.replace(day.clone()).as_ref() != Some(&day);
            Entry {
                day: new_day.then_some(day),
                row: if named {
                    in_channel(row, channel, channels)
                } else {
                    row
                },
                channel,
                sent_at_ms,
            }
        })
        .collect()
}

/// A message with the picture of its channel before it, which is how a shared chat
/// says where a message came from.
fn in_channel(row: Shared<ChatRow>, channel: u64, channels: Channels) -> Shared<ChatRow> {
    let ChatRow::Message(mut msg) = (*row).clone() else {
        return row;
    };
    if msg.source.is_none() {
        msg.source = Some(SharedSource {
            display_name: channel_name(channels, channel, ""),
            picture: find_channel(channels, channel)
                .and_then(|channel| channel.with(|channel| channel.avatar)),
        });
    }
    Shared::new(ChatRow::Message(msg))
}

/// Messages that were found, drawn as in a chat, the newest first.
#[component]
#[allow(clippy::needless_pass_by_value, clippy::redundant_clone)]
pub(super) fn FoundList(
    state: UiState,
    view: ViewState,
    rows: Signal<Vec<FoundRow>, LocalStorage>,
    /// Whether to show which channel each was in.
    named: Signal<bool, LocalStorage>,
    /// Whether there are older ones.
    more: Signal<bool, LocalStorage>,
    older: UnsyncCallback<()>,
    /// Where the name of the only sender to show goes, if one can be picked.
    from: Option<RwSignal<String, LocalStorage>>,
) -> impl IntoView {
    let channels = state.channels;
    let now = view.now;
    let entries = move || entries(rows.get(), channels, named.get(), now.get_untracked());
    let row_state = StoredValue::new_local(state);
    let row_view = StoredValue::new_local(view);
    view! {
        ScrollArea(class = "found-scroll") {
            column(class = "found-list past-chat") {
                for entry in entries, key = Clone::clone {
                    FoundMessageView(
                        state = row_state.get_value(),
                        view = row_view.get_value(),
                        entry = entry,
                        from = from
                    )
                }
                if move || more.get() {
                    control(
                        class = "past-more",
                        tabindex = Focus::Sequential,
                        on:click = move |_| older.run(())
                    ) {"Show older"}
                }
            }
        }
    }
}

/// A message that was found. Its menu plays what was on air then.
#[component]
#[allow(clippy::needless_pass_by_value, clippy::redundant_clone)]
fn FoundMessageView(
    state: UiState,
    view: ViewState,
    entry: Entry,
    from: Option<RwSignal<String, LocalStorage>>,
) -> impl IntoView {
    let Entry {
        day,
        row,
        channel,
        sent_at_ms,
    } = entry;
    let jump = state.vods.jump;
    let at_ms = sent_at_ms - LEAD_MS;
    // How far opening the moment has come.
    let step = Signal::derive_local(move || {
        jump.with(|jump| match jump {
            Some(jump) if (jump.channel, jump.at_ms) == (channel, at_ms) => {
                Some(match &jump.step {
                    JumpStep::Failed(reason) => reason.clone(),
                    JumpStep::Looking | JumpStep::Opening(_) => "Opening…".to_owned(),
                })
            }
            _ => None,
        })
    });
    let jump_to = view.jump_to;
    let watch = UnsyncCallback::new(move |()| jump_to.run((channel, at_ms)));
    let (login, name, text) = row.message().map_or_else(Default::default, |msg| {
        let sender = &msg.sender;
        (
            sender.login.clone(),
            sender.display_name.clone(),
            msg.text.clone(),
        )
    });
    let only_label = StoredValue::new_local(format!("Only messages from {name}"));
    let only = UnsyncCallback::new(move |()| {
        if let Some(from) = from {
            from.set(login.clone());
        }
    });
    let clipboard = use_clipboard();
    let copy = UnsyncCallback::new(move |()| {
        clipboard.set_text(ClipboardKind::Standard, text.clone());
    });
    let hide_blocked = state
        .settings
        .with_untracked(|settings| settings.chat.hide_blocked);
    let item = ChatItem::alone(row, hide_blocked);
    let images = state.pictures;
    let new_day = day.is_some();
    let day = day.unwrap_or_default();

    view! {
        if move || new_day {
            text(class = "found-day") {{day.clone()}}
        }
        ContextMenu {
            ContextMenuTrigger(class = "found") {
                ChatItemView(
                    state = state,
                    view = view,
                    item = item,
                    images = images,
                    show_ts = Signal::derive_local(|| true),
                    points_icon = Signal::derive_local(|| None)
                )
                if move || step.get().is_some() {
                    text(class = "found-step") {{move || step.get().unwrap_or_default()}}
                }
            }
            ContextMenuContent {
                MenuItem(on_select = watch) {"Watch this moment"}
                if move || from.is_some() {
                    MenuItem(on_select = only) {{only_label.get_value()}}
                }
                MenuItem(on_select = copy) {"Copy message"}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_query_is_words_and_who_wrote_them() {
        let read = |words, from| {
            let query = read_query(words, from, Some(7))?;
            assert_eq!((query.channel, query.before), (Some(7), None));
            let from = query.from.map(|from| match from {
                ChatAuthor::Name(name) => name,
                ChatAuthor::Id(id) => id.to_string(),
            });
            Some((from, query.text))
        };
        let some =
            |from: Option<&str>, text: &str| Some((from.map(str::to_owned), text.to_owned()));
        assert_eq!(read("  ", " @"), None);
        assert_eq!(read(" \"old  game\" ", ""), some(None, "\"old  game\""));
        assert_eq!(read("hello", " @Nas "), some(Some("Nas"), "hello"));
        assert_eq!(read("", "nas"), some(Some("nas"), ""));
    }
}
