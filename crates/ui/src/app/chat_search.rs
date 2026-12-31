//! Finding old messages in the chat that Siphon has saved, and going to where
//! they were said.

use std::rc::Rc;
use std::time::Duration;

use siphon_shared::riffle::ChatAuthor;
use siphon_shared::riffle::ChatQuery;
use zgui::prelude::*;
use zgui::reactive::LocalStorage;
use zgui::reactive::RenderEffect;
use zgui::reactive::RwSignal;
use zgui::reactive::Signal;
use zgui::reactive::StoredValue;
use zgui_ui::prelude::*;

use super::ViewState;
use super::channels::name_signal;
use super::chat_items::ChatItem;
use super::chat_items::ChatItemViewProps;
use super::chat_rows::by_blocked;
use super::hover::Hover;
use super::hover::HoverCardProps;
use super::icons::ICON_PLAY;
use super::recordings::channel_name;
use crate::format::clock;
use crate::format::format_day;
use crate::riffle::ChatSearch;
use crate::riffle::Findings;
use crate::riffle::FoundRow;
use crate::riffle::JumpStep;
use crate::riffle::UiState;

/// How long nothing is typed before it is searched for.
const TYPED: Duration = Duration::from_millis(250);
/// How long before a message its VOD starts, so that one sees what led to it.
const LEAD_MS: i64 = 5_000;

/// What is typed, as a query. `from:name` in it is who wrote the message.
fn read_query(typed: &str, channel: Option<u64>) -> Option<ChatQuery> {
    let mut from = None;
    let mut words = Vec::new();
    for word in typed.split_whitespace() {
        let name = word
            .get(..5)
            .filter(|start| start.eq_ignore_ascii_case("from:"))
            .map(|start| word[start.len()..].trim_start_matches('@'));
        match name {
            // The name is still to come.
            Some("") => {}
            Some(name) => from = Some(ChatAuthor::Name(name.to_owned())),
            None => words.push(word),
        }
    }
    let text = words.join(" ");
    (from.is_some() || !text.is_empty()).then_some(ChatQuery {
        channel,
        from,
        text,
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
    let everywhere = RwSignal::new_local(false);
    let scope = Signal::derive_local(move || channel.get().filter(|_| !everywhere.get()));
    let findings = state.search.findings;
    let field = NodeRef::new();
    // One opens this to type.
    let focusing = RenderEffect::new(move |_previous: Option<()>| {
        if field.get().is_some() {
            field.focus();
        }
    });
    let _focusing = StoredValue::new_local(focusing);

    let search = StoredValue::new_local(state.search.clone());
    let intents = StoredValue::new_local(Rc::clone(&view.intents));
    // Dropping the timer stops it.
    let timer = StoredValue::new_local(None);
    let asking = RenderEffect::new(move |_previous: Option<()>| {
        let query = typed.with(|typed| read_query(typed, scope.get()));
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
    let rows = move || {
        let hide_blocked = hide_blocked.get();
        findings.with(|findings| {
            let rows = findings.rows.iter();
            rows.filter(|found| !(hide_blocked && by_blocked(&found.row)))
                .cloned()
                .collect::<Vec<_>>()
        })
    };
    let config = state.config;
    let saving = Signal::derive_local(move || config.with(|config| config.save_chat));
    let blank = Signal::derive_local(move || typed.with(|typed| read_query(typed, None).is_none()));
    let failure = Signal::derive_local(move || findings.with(|findings| findings.failure.clone()));
    let status = Signal::derive_local(move || {
        if !saving.get() {
            return Some("Siphon is not saving chat. Turn on “Save chat” in Settings.".to_owned());
        }
        if blank.get() {
            let hint =
                "Search the chat Siphon has saved. Add from:name for the messages of one person.";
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
    let row_view = StoredValue::new_local(view);

    view! {
        column(class = "chat-body", node_ref = dock) {
            column(class = "search-form") {
                Input(
                    value = typed,
                    node_ref = field,
                    placeholder = "Search saved chat",
                    label = "Search saved chat",
                    class = "search-input"
                )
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
                ScrollArea(class = "search-list") {
                    column(class = "found-list") {
                        for found in rows, key = |found: &FoundRow| found.clone() {
                            FoundMessageView(
                                state = row_state.get_value(),
                                view = row_view.get_value(),
                                found = found,
                                named = Signal::derive_local(move || !scoped.get())
                            )
                        }
                        if move || more.get() {
                            control(
                                class = "past-more",
                                tabindex = Focus::Sequential,
                                on:click = move |_| search.with_value(|search| {
                                    intents.with_value(|intents| search.ask_older(intents));
                                })
                            ) {"Show older"}
                        }
                    }
                }
            }
            HoverCard(state = state, hover = hover, dock = dock)
        }
    }
}

/// A message that was found, under when it was said, with a button that plays
/// what was on air then.
#[component]
#[allow(clippy::needless_pass_by_value, clippy::redundant_clone)]
pub(super) fn FoundMessageView(
    state: UiState,
    view: ViewState,
    found: FoundRow,
    /// Whether to say which channel it was in.
    named: Signal<bool, LocalStorage>,
) -> impl IntoView {
    let FoundRow {
        channel,
        sent_at_ms,
        row,
    } = found;
    let channels = state.channels;
    let now = view.now;
    let when = move || {
        let when = format!(
            "{} {}",
            format_day(sent_at_ms, now.get()),
            clock(sent_at_ms)
        );
        if named.get() {
            format!("{} · {when}", channel_name(channels, channel, ""))
        } else {
            when
        }
    };
    let jump = state.vods.jump;
    let at_ms = sent_at_ms - LEAD_MS;
    let step = Signal::derive_local(move || {
        jump.with(|jump| match jump {
            Some(jump) if (jump.channel, jump.at_ms) == (channel, at_ms) => Some(jump.step.clone()),
            _ => None,
        })
    });
    let problem = Signal::derive_local(move || match step.get() {
        Some(JumpStep::Failed(reason)) => Some(reason),
        _ => None,
    });
    let waiting = Signal::derive_local(move || step.get().is_some() && problem.get().is_none());
    let jump_to = view.jump_to;
    let hide_blocked = state
        .settings
        .with_untracked(|settings| settings.chat.hide_blocked);
    let item = ChatItem::alone(row, hide_blocked);
    let images = state.pictures;

    view! {
        column(class = "found past-chat") {
            row(class = "found-head") {
                text(class = "found-when") {{when}}
                control(
                    class = "found-watch",
                    tabindex = Focus::Sequential,
                    a11y:label = "Watch the stream at this message",
                    on:click = move |_| jump_to.run((channel, at_ms))
                ) {
                    vector(class = "icon", prop:svg = ICON_PLAY)
                    text {{move || if waiting.get() { "Opening…" } else { "Watch" }}}
                }
            }
            ChatItemView(
                state = state.clone(),
                view = view.clone(),
                item = item,
                images = images,
                show_ts = Signal::derive_local(|| false),
                points_icon = Signal::derive_local(|| None)
            )
            if move || problem.get().is_some() {
                text(class = "found-problem") {{move || problem.get().unwrap_or_default()}}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_query_is_words_and_who_wrote_them() {
        let read = |typed| {
            let query = read_query(typed, Some(7))?;
            assert_eq!((query.channel, query.before), (Some(7), None));
            let from = query.from.map(|from| match from {
                ChatAuthor::Name(name) => name,
                ChatAuthor::Id(id) => id.to_string(),
            });
            Some((from, query.text))
        };
        let some =
            |from: Option<&str>, text: &str| Some((from.map(str::to_owned), text.to_owned()));
        assert_eq!(read("  "), None);
        assert_eq!(read("from:"), None);
        assert_eq!(read("good  \"old game\""), some(None, "good \"old game\""));
        assert_eq!(read("From:@Nas hello"), some(Some("Nas"), "hello"));
        assert_eq!(read("hello from:nas"), some(Some("nas"), "hello"));
        assert_eq!(read("from: hello"), some(None, "hello"));
        assert_eq!(read("héé from"), some(None, "héé from"));
    }
}
