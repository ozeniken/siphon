//! Emotes for the message box: the picker, and the list that completes `:code`
//! and `@name` while typing.

use std::cmp::Reverse;
use std::collections::HashSet;
use std::ops::Range;
use std::rc::Rc;

use siphon_shared::riffle::ChatRoomView;
use siphon_shared::riffle::EmoteGroup;
use siphon_shared::riffle::EmoteScope;
use siphon_shared::riffle::ListedEmote;
use zgui::prelude::*;
use zgui::reactive::LocalStorage;
use zgui::reactive::RwSignal;
use zgui::reactive::Signal;
use zgui::reactive::UnsyncCallback;
use zgui_ui::prelude::*;

use super::hover::Hover;
use super::hover::Named;
use crate::avatar::PictureKind;
use crate::avatar::cached;
use crate::riffle::UiState;

/// Entries the completion list shows.
const SUGGESTIONS: usize = 8;
/// Emotes beside each other in the picker.
const COLUMNS: usize = 7;
/// The height of a row in the picker, in CSS pixels.
const ROW_HEIGHT: f32 = 42.0;

/// What the word at the caret asks to be completed to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Wanted {
    Emote,
    Name,
}

/// The word being completed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Query {
    wanted: Wanted,
    /// Where it is in the box, with its `:` or `@`.
    pub range: Range<usize>,
    /// What follows the `:` or `@`.
    text: String,
}

/// The query of the word that ends at the caret. An emote takes two letters, so
/// that `:D` and `:)` stay what they are.
pub(super) fn query_at(draft: &str, caret: usize) -> Option<Query> {
    let before = draft.get(..caret)?;
    let start = before.rfind(char::is_whitespace).map_or(0, |at| {
        at + before[at..].chars().next().map_or(1, char::len_utf8)
    });
    let word = &before[start..];
    let (wanted, text) = if let Some(text) = word.strip_prefix(':') {
        (text.chars().count() >= 2).then_some((Wanted::Emote, text))?
    } else {
        (Wanted::Name, word.strip_prefix('@')?)
    };
    Some(Query {
        wanted,
        range: start..caret,
        text: text.to_owned(),
    })
}

/// One entry of the completion list.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(super) struct Suggestion {
    /// What goes in the box.
    pub text: String,
    pub image: Option<u128>,
}

impl Suggestion {
    /// Whether the box already holds it.
    pub(super) fn is_typed(&self, query: &Query) -> bool {
        query.wanted == Wanted::Name && self.text[1..].eq_ignore_ascii_case(&query.text)
    }
}

/// What a query may become, the best first.
pub(super) fn suggestions(
    query: &Query,
    groups: &[EmoteGroup],
    room: &ChatRoomView,
) -> Vec<Suggestion> {
    match query.wanted {
        Wanted::Emote => find_emotes(groups, &query.text)
            .into_iter()
            .take(SUGGESTIONS)
            .map(|emote| Suggestion {
                text: emote.code.clone(),
                image: emote.image,
            })
            .collect(),
        Wanted::Name => {
            let wanted = query.text.to_lowercase();
            let mut seen = HashSet::new();
            room.recent
                .iter()
                .rev()
                .map(|msg| &msg.sender)
                .filter(|sender| {
                    sender.id != 0
                        && (sender.login.starts_with(&wanted)
                            || sender.display_name.to_lowercase().starts_with(&wanted))
                        && seen.insert(sender.id)
                })
                .take(SUGGESTIONS)
                .map(|sender| Suggestion {
                    text: format!("@{}", sender.display_name),
                    image: None,
                })
                .collect()
        }
    }
}

/// The emotes whose code holds `text`, each code once: the ones that start with
/// it first, and the shorter before the longer.
fn find_emotes<'a>(groups: &'a [EmoteGroup], text: &str) -> Vec<&'a ListedEmote> {
    let wanted = text.to_lowercase();
    let mut seen = HashSet::new();
    let mut found: Vec<(Reverse<bool>, usize, &ListedEmote)> = groups
        .iter()
        .flat_map(|group| &group.emotes)
        .filter_map(|emote| {
            let at = emote.code.to_lowercase().find(&wanted)?;
            seen.insert(emote.code.as_str())
                .then_some((Reverse(at == 0), emote.code.len(), emote))
        })
        .collect();
    found.sort_by_key(|(starts, length, _)| (*starts, *length));
    found.into_iter().map(|(_, _, emote)| emote).collect()
}

/// One row of the picker.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum PickerRow {
    Title(String),
    Emotes(Vec<(String, Option<u128>)>),
}

/// The picker's rows: every group under its title, or what a search finds.
fn picker_rows(groups: &[EmoteGroup], search: &str) -> Vec<PickerRow> {
    let lines = |emotes: &[&ListedEmote]| -> Vec<PickerRow> {
        emotes
            .chunks(COLUMNS)
            .map(|line| {
                let line = line.iter().map(|emote| (emote.code.clone(), emote.image));
                PickerRow::Emotes(line.collect())
            })
            .collect()
    };
    let search = search.trim();
    if !search.is_empty() {
        return lines(&find_emotes(groups, search));
    }
    let mut rows = Vec::new();
    for group in groups {
        let whose = match group.scope {
            EmoteScope::Own => "Yours",
            EmoteScope::Channel => "This channel",
            EmoteScope::Global => "Everywhere",
        };
        rows.push(PickerRow::Title(format!(
            "{whose} · {}",
            group.provider.name()
        )));
        rows.extend(lines(&group.emotes.iter().collect::<Vec<_>>()));
    }
    rows
}

/// The emotes of the room in the dock.
#[component]
#[allow(clippy::needless_pass_by_value)]
pub(super) fn EmotePicker(
    state: UiState,
    groups: Signal<Rc<Vec<EmoteGroup>>, LocalStorage>,
    /// Told the code of an emote that was picked.
    pick: UnsyncCallback<String>,
) -> impl IntoView {
    let search = RwSignal::new_local(String::new());
    let rows = Signal::derive_local(move || {
        groups.with(|groups| search.with(|search| picker_rows(groups, search)))
    });
    let empty = Signal::derive_local(move || rows.with(Vec::is_empty));
    let row = move |row: PickerRow| {
        let state = state.clone();
        let (title, emotes) = match row {
            PickerRow::Title(title) => (Some(title), Vec::new()),
            PickerRow::Emotes(emotes) => (None, emotes),
        };
        let titled = title.is_some();
        view! {
            row(class = "picker-row", class:picker-title = move || titled) {
                if move || titled {
                    text {{title.clone().unwrap_or_default()}}
                }
                for emote in move || emotes.clone(), key = |emote: &(String, Option<u128>)| emote.clone() {
                    EmoteCell(state = state.clone(), code = emote.0.clone(), image = emote.1, pick = pick)
                }
            }
        }
    };
    view! {
        column(class = "picker") {
            Input(
                value = search,
                placeholder = "Search emotes",
                label = "Search emotes",
                class = "picker-search"
            )
            if move || empty.get() {
                text(class = "picker-empty") {{move || if search.with(String::is_empty) {
                    "No emotes here yet."
                } else {
                    "No emote has that name."
                }}}
            }
            KeyedVirtualList(
                items = rows,
                key = PickerRow::clone,
                row = row,
                estimate = ROW_HEIGHT,
                label = "Emotes",
                class = "picker-list"
            )
        }
    }
}

/// One emote in the picker.
#[component]
#[allow(clippy::needless_pass_by_value)]
fn EmoteCell(
    state: UiState,
    code: String,
    image: Option<u128>,
    pick: UnsyncCallback<String>,
) -> impl IntoView {
    let source = picture(&state, image);
    let missing = {
        let source = source.clone();
        move || source().is_none()
    };
    let (enter, leave) = Hover::over(Named {
        image,
        name: code.clone(),
        size: (0, 0),
    });
    let short: String = code.chars().take(4).collect();
    let picked = code.clone();
    view! {
        control(
            class = "picker-emote",
            tabindex = Focus::Sequential,
            a11y:label = code,
            on:pointer_enter = enter,
            on:pointer_leave = leave,
            on:click = move |_| pick.run(picked.clone())
        ) {
            image(src = source)
            text(class = "chat-emote-fallback", class:hidden = move || !missing()) {{short}}
        }
    }
}

/// Where an emote's picture is. The ones already in this client's cache skip
/// the shared table, which every new picture changes.
pub(super) fn picture(
    state: &UiState,
    image: Option<u128>,
) -> impl Fn() -> Option<String> + Clone + 'static {
    let here = image.and_then(|id| cached(PictureKind::Emote, id));
    if let Some(id) = image
        && here.is_none()
    {
        state.ensure_emote(id);
    }
    let paths = state.emotes.paths;
    move || {
        here.clone()
            .or_else(|| paths.with(|paths| paths.get(&image?).cloned()))
    }
}

#[cfg(test)]
mod tests {
    use siphon_shared::riffle::EmoteProvider;

    use super::*;

    fn group(scope: EmoteScope, codes: &[&str]) -> EmoteGroup {
        EmoteGroup {
            provider: EmoteProvider::SevenTv,
            scope,
            emotes: codes
                .iter()
                .map(|code| ListedEmote {
                    code: (*code).to_owned(),
                    image: None,
                })
                .collect(),
        }
    }

    #[test]
    fn the_word_at_the_caret_is_completed() {
        let query =
            |draft: &str, caret| query_at(draft, caret).map(|query| (query.range, query.text));
        assert_eq!(query("hi :pog", 7), Some((3..7, "pog".to_owned())));
        assert_eq!(query("hi :pog there", 7), Some((3..7, "pog".to_owned())));
        assert_eq!(query("hi :pog there", 13), None);
        assert_eq!(query("@", 1), Some((0..1, String::new())));
        assert_eq!(query("\u{3000}@a", 5), Some((3..5, "a".to_owned())));
        for face in [":D", ":", "a:pog", "x@y"] {
            assert_eq!(query(face, face.len()), None, "{face}");
        }
    }

    #[test]
    fn emotes_that_start_with_the_word_come_first_and_once() {
        let groups = [
            group(EmoteScope::Own, &["PogChamp", "Pog"]),
            group(EmoteScope::Global, &["wePog", "Pog", "Kappa"]),
        ];
        let codes: Vec<&str> = find_emotes(&groups, "pog")
            .iter()
            .map(|emote| emote.code.as_str())
            .collect();
        assert_eq!(codes, ["Pog", "PogChamp", "wePog"]);
    }

    #[test]
    fn the_picker_titles_each_group_until_a_search() {
        let many: Vec<String> = (0..=COLUMNS).map(|number| format!("e{number}")).collect();
        let many: Vec<&str> = many.iter().map(String::as_str).collect();
        let groups = [
            group(EmoteScope::Channel, &many),
            group(EmoteScope::Global, &["Kappa"]),
        ];
        let rows = picker_rows(&groups, "");
        assert_eq!(rows.len(), 5);
        assert_eq!(rows[0], PickerRow::Title("This channel · 7TV".to_owned()));
        assert_eq!(rows[3], PickerRow::Title("Everywhere · 7TV".to_owned()));
        assert_eq!(picker_rows(&groups, " kap ").len(), 1);
        assert_eq!(picker_rows(&groups, "nothing").len(), 0);
    }
}
