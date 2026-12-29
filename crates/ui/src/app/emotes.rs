//! Emotes for the message box: the picker, and the list that completes `:code`
//! and `@name` while typing.

use std::cmp::Reverse;
use std::collections::HashSet;
use std::ops::Range;
use std::rc::Rc;

use siphon_shared::riffle::ChatRoomView;
use siphon_shared::riffle::EmoteGroup;
use siphon_shared::riffle::EmoteScope;
use siphon_shared::riffle::EmoteSetView;
use siphon_shared::riffle::EmoteSource;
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

/// Where an emote's picture comes from.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(super) enum Art {
    /// The picture's content id, once the daemon has it.
    Known(Option<u128>),
    /// A Twitch emote, by its id: an account can have thousands, so a picture
    /// is asked for when it is about to be drawn.
    Twitch(String),
}

/// One emote somebody can type.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(super) struct Emote {
    code: String,
    art: Art,
    source: EmoteSource,
}

/// Emotes that belong together, under a title.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Group {
    title: String,
    emotes: Vec<Emote>,
}

/// Everything the account can type in `channel`: the channel's own first, then
/// what only this account can use, then what everybody can. Where a code is
/// both, Twitch's comes first, as Twitch reads a message before anybody else.
pub(super) fn groups(
    channel: u64,
    twitch: &[EmoteSetView],
    third_party: &[EmoteGroup],
) -> Vec<Group> {
    let mut here = Group::new("This channel · Twitch".to_owned());
    let mut everywhere = Group::new("Everywhere · Twitch".to_owned());
    // Other streamers' emotes, each streamer once however many sets they have.
    let mut subscribed: Vec<(u64, Group)> = Vec::new();
    for set in twitch {
        let group = match &set.owner {
            None => &mut everywhere,
            Some(owner) if owner.channel == channel => &mut here,
            Some(owner) => {
                let at = subscribed
                    .iter()
                    .position(|(channel, _)| *channel == owner.channel)
                    .unwrap_or_else(|| {
                        let group = Group::new(owner.display_name.clone());
                        subscribed.push((owner.channel, group));
                        subscribed.len() - 1
                    });
                &mut subscribed[at].1
            }
        };
        group.emotes.extend(set.emotes.iter().map(|emote| Emote {
            code: emote.name.clone(),
            art: Art::Twitch(emote.id.clone()),
            source: EmoteSource::Twitch,
        }));
    }
    let scoped = |scope: EmoteScope, whose: &'static str| {
        let groups = third_party.iter().filter(move |group| group.scope == scope);
        groups.map(move |group| Group {
            title: format!("{whose} · {}", group.provider.name()),
            emotes: group
                .emotes
                .iter()
                .map(|emote| Emote {
                    code: emote.code.clone(),
                    art: Art::Known(emote.image),
                    source: EmoteSource::ThirdParty(group.provider),
                })
                .collect(),
        })
    };
    std::iter::once(here)
        .chain(scoped(EmoteScope::Channel, "This channel"))
        .chain(scoped(EmoteScope::Own, "Yours"))
        .chain(subscribed.into_iter().map(|(_, group)| group))
        .chain(std::iter::once(everywhere))
        .chain(scoped(EmoteScope::Global, "Everywhere"))
        .filter(|group| !group.emotes.is_empty())
        .collect()
}

impl Group {
    const fn new(title: String) -> Self {
        Self {
            title,
            emotes: Vec::new(),
        }
    }
}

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
    /// None for a name.
    pub art: Option<Art>,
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
    groups: &[Group],
    room: &ChatRoomView,
    hide_blocked: bool,
) -> Vec<Suggestion> {
    match query.wanted {
        Wanted::Emote => find_emotes(groups, &query.text)
            .into_iter()
            .take(SUGGESTIONS)
            .map(|emote| Suggestion {
                text: emote.code.clone(),
                art: Some(emote.art.clone()),
            })
            .collect(),
        Wanted::Name => {
            let wanted = query.text.to_lowercase();
            let mut seen = HashSet::new();
            room.recent
                .iter()
                .rev()
                .filter_map(|row| Some(&row.message()?.sender))
                .filter(|sender| {
                    sender.id.is_some()
                        && !(hide_blocked && sender.blocked)
                        && (sender.login.starts_with(&wanted)
                            || sender.display_name.to_lowercase().starts_with(&wanted))
                        && seen.insert(sender.id)
                })
                .take(SUGGESTIONS)
                .map(|sender| Suggestion {
                    text: format!("@{}", sender.display_name),
                    art: None,
                })
                .collect()
        }
    }
}

/// The emotes whose code holds `text`, each code once: the ones that start with
/// it first, and the shorter before the longer.
fn find_emotes<'a>(groups: &'a [Group], text: &str) -> Vec<&'a Emote> {
    let wanted = text.to_lowercase();
    let mut seen = HashSet::new();
    let mut found: Vec<(Reverse<bool>, usize, &Emote)> = groups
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
    Emotes(Vec<Emote>),
}

/// The picker's rows: every group under its title, or what a search finds.
fn picker_rows(groups: &[Group], search: &str) -> Vec<PickerRow> {
    let search = search.trim();
    if !search.is_empty() {
        let found: Vec<Emote> = find_emotes(groups, search).into_iter().cloned().collect();
        return lines(&found).collect();
    }
    groups
        .iter()
        .flat_map(|group| {
            std::iter::once(PickerRow::Title(group.title.clone())).chain(lines(&group.emotes))
        })
        .collect()
}

fn lines(emotes: &[Emote]) -> impl Iterator<Item = PickerRow> {
    emotes
        .chunks(COLUMNS)
        .map(|line| PickerRow::Emotes(line.to_vec()))
}

/// The emotes of the room in the dock.
#[component]
#[allow(clippy::needless_pass_by_value)]
pub(super) fn EmotePicker(
    state: UiState,
    groups: RwSignal<Rc<Vec<Group>>, LocalStorage>,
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
                for emote in move || emotes.clone(), key = |emote: &Emote| emote.clone() {
                    EmoteCell(state = state.clone(), emote = emote, pick = pick)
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
fn EmoteCell(state: UiState, emote: Emote, pick: UnsyncCallback<String>) -> impl IntoView {
    let Emote {
        code,
        art,
        source: whose,
    } = emote;
    let source = picture(&state, &art);
    let missing = {
        let source = source.clone();
        move || source().is_none()
    };
    let known = state.emote_pictures;
    let name = code.clone();
    let (enter, leave) = Hover::over_with(move || Named {
        image: match &art {
            Art::Known(image) => *image,
            Art::Twitch(id) => known.with_untracked(|known| known.get(id).copied()),
        },
        name: name.clone(),
        size: None,
        source: Some(whose),
        added: Vec::new(),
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
pub(super) fn picture(state: &UiState, art: &Art) -> impl Fn() -> Option<String> + Clone + 'static {
    let twitch = match art {
        Art::Twitch(id) => Some(id.clone()),
        Art::Known(_) => None,
    };
    if let Some(id) = &twitch {
        state.want_emote_pictures(std::iter::once(id.clone()));
    }
    let known = state.emote_pictures;
    let image = match art {
        Art::Known(image) => *image,
        Art::Twitch(id) => known.with_untracked(|known| known.get(id).copied()),
    };
    let here = image.and_then(|id| cached(PictureKind::Emote, id));
    if let Some(id) = image
        && here.is_none()
    {
        state.ensure_emote(id);
    }
    let paths = state.emotes.paths;
    move || {
        here.clone().or_else(|| {
            let image =
                image.or_else(|| known.with(|known| known.get(twitch.as_ref()?).copied()))?;
            paths.with(|paths| paths.get(&image).cloned())
        })
    }
}

#[cfg(test)]
mod tests {
    use siphon_shared::riffle::EmoteOwner;
    use siphon_shared::riffle::EmoteProvider;
    use siphon_shared::riffle::ListedEmote;
    use siphon_shared::riffle::OwnEmoteView;

    use super::*;

    fn group(title: &str, codes: &[&str]) -> Group {
        Group {
            title: title.to_owned(),
            emotes: codes
                .iter()
                .map(|code| Emote {
                    code: (*code).to_owned(),
                    art: Art::Known(None),
                    source: EmoteSource::Twitch,
                })
                .collect(),
        }
    }

    #[test]
    fn the_channels_emotes_come_first_and_each_streamer_once() {
        let set = |owner: Option<(u64, &str)>, name: &str| EmoteSetView {
            owner: owner.map(|(channel, display_name)| EmoteOwner {
                channel,
                display_name: display_name.to_owned(),
            }),
            emotes: vec![OwnEmoteView {
                id: "1".to_owned(),
                name: name.to_owned(),
            }],
        };
        let twitch = [
            set(None, "Kappa"),
            set(Some((2, "Nas")), "nasA"),
            set(Some((1, "Here")), "hereA"),
            set(Some((2, "Nas")), "nasB"),
        ];
        let listed = |scope| EmoteGroup {
            provider: EmoteProvider::Bttv,
            scope,
            emotes: vec![ListedEmote {
                code: "wow".to_owned(),
                image: Some(1),
            }],
        };
        let third_party = [listed(EmoteScope::Global), listed(EmoteScope::Channel)];
        let found = groups(1, &twitch, &third_party);
        let titles: Vec<(&str, usize)> = found
            .iter()
            .map(|group| (group.title.as_str(), group.emotes.len()))
            .collect();
        assert_eq!(
            titles,
            [
                ("This channel · Twitch", 1),
                ("This channel · BTTV", 1),
                ("Nas", 2),
                ("Everywhere · Twitch", 1),
                ("Everywhere · BTTV", 1),
            ]
        );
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
            group("Yours", &["PogChamp", "Pog"]),
            group("Everywhere", &["wePog", "Pog", "Kappa"]),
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
        let groups = [group("Here", &many), group("Everywhere", &["Kappa"])];
        let rows = picker_rows(&groups, "");
        assert_eq!(rows.len(), 5);
        assert_eq!(rows[0], PickerRow::Title("Here".to_owned()));
        assert_eq!(rows[3], PickerRow::Title("Everywhere".to_owned()));
        assert_eq!(picker_rows(&groups, " kap ").len(), 1);
        assert_eq!(picker_rows(&groups, "nothing").len(), 0);
    }
}
