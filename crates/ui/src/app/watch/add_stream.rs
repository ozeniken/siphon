//! Opening another channel beside what plays, or any channel by its name.

use std::rc::Rc;

use siphon_shared::riffle::ChannelRef;
use siphon_shared::riffle::ChannelView;
use zgui::prelude::*;
use zgui::reactive::LocalStorage;
use zgui::reactive::RwSignal;
use zgui::reactive::Signal;
use zgui::reactive::StoredValue;
use zgui_ui::prelude::*;
use zgui_ui_primitives::Align;
use zgui_ui_primitives::Placement;
use zgui_ui_primitives::Side;

use crate::app::ViewState;
use crate::app::channels::ChannelAvatarProps;
use crate::app::channels::channel_display_name;
use crate::app::channels::find_channel;
use crate::app::click;
use crate::app::enter;
use crate::app::icons::ICON_CHAT;
use crate::app::wall::WALL_CAP;
use crate::format::format_count;
use crate::riffle::Opening;
use crate::riffle::UiState;
use crate::riffle::followed_rows;

pub(super) const ICON_PLUS: &str = r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24"><path d="M12 5v14M5 12h14" stroke="currentColor" stroke-width="2" stroke-linecap="round" fill="none"/></svg>"#;

/// The plus among the buttons for the whole wall, in full screen.
#[component]
#[allow(clippy::needless_pass_by_value)]
pub(super) fn AddStream(
    state: UiState,
    view: ViewState,
    members: Signal<Vec<u64>, LocalStorage>,
    open: RwSignal<bool, LocalStorage>,
    side: Side,
    class: &'static str,
) -> impl IntoView {
    let state = StoredValue::new_local(state);
    let view = StoredValue::new_local(view);
    let align = if side == Side::Left {
        Align::Center
    } else {
        Align::End
    };
    view! {
        Popover(open = open) {
            PopoverTrigger(variant = ButtonVariant::Ghost, class = class, a11y:label = "Add stream") {
                vector(class = "icon", prop:svg = ICON_PLUS)
            }
            PopoverContent(class = "add-pop", placement = Placement::new(side, align)) {
                AddStreamList(state = state.get_value(), view = view.get_value(), members = members)
            }
        }
    }
}

/// What `Add stream` opens: one row for each live channel to put beside the
/// others, with its video or only its chat.
#[component]
#[allow(clippy::needless_pass_by_value, clippy::redundant_clone)]
pub(super) fn AddStreamList(
    state: UiState,
    view: ViewState,
    members: Signal<Vec<u64>, LocalStorage>,
) -> impl IntoView {
    let channels = state.channels;
    let open_state = state.clone();
    let open_view = view.clone();
    let wall = StoredValue::new_local(view.wall);
    let state = StoredValue::new_local(state);
    let live = candidates(channels, members);
    // An offline channel makes room for a live one.
    let full = Signal::derive_local(move || {
        let live = |id: &u64| {
            find_channel(channels, *id).is_some_and(|row| row.with(|channel| channel.live))
        };
        members.get().iter().filter(|id| live(id)).count() >= WALL_CAP
    });
    let room = Signal::derive_local(move || !full.get());

    view! {
        column(class = "add-list") {
            if move || full.get() {
                text(class = "pop-empty") {{format!("{WALL_CAP} streams is the most that fit. You can still add chats.")}}
            }
            OpenChannel(state = open_state, view = open_view, room = room)
            if move || live.get().is_empty() {
                text(class = "pop-empty") {"No other channel of yours is live."}
            }
            for id in move || live.get(), key = |id: &u64| *id {
                for channel in move || find_channel(channels, id).into_iter().collect::<Vec<_>>(), key = move |_| id {
                    row(class = "add-line") {
                    control(
                        class = "add-row",
                        class:disabled = move || full.get(),
                        tabindex = Focus::Sequential,
                        a11y:label = move || format!("Add {}", channel.with(channel_display_name)),
                        on:click = move |_| wall.with_value(|wall| wall.add(&channels.get_untracked(), id))
                    ) {
                        ChannelAvatar(state = state.get_value(), channel = channel)
                        column(class = "add-row__text") {
                            box(class = "add-row__name") {
                                text {{move || channel.with(channel_display_name)}}
                            }
                            box(class = "add-row__game") {
                                text {{move || channel.with(|channel| channel.game.clone().unwrap_or_default())}}
                            }
                        }
                        text(class = "add-row__viewers") {{move || channel.with(|channel| channel.viewers).map_or_else(String::new, format_count)}}
                    }
                    control(
                        class = "icon-btn",
                        tabindex = Focus::Sequential,
                        a11y:label = move || format!("Add only the chat of {}", channel.with(channel_display_name)),
                        on:click = move |_| wall.with_value(|wall| wall.open_chat(&channels.get_untracked(), id))
                    ) {
                        vector(class = "icon", prop:svg = ICON_CHAT)
                    }
                    }
                }
            }
        }
    }
}

/// The followed channels that are live and not on the wall.
pub(super) fn candidates(
    channels: RwSignal<Rc<Vec<RwSignal<ChannelView, LocalStorage>>>, LocalStorage>,
    members: Signal<Vec<u64>, LocalStorage>,
) -> Signal<Vec<u64>, LocalStorage> {
    Signal::derive_local(move || {
        let members = members.get();
        followed_rows(channels)
            .iter()
            .filter_map(|row| {
                let (id, live) = row.with(|channel| (channel.id, channel.live));
                (live && !members.contains(&id)).then_some(id)
            })
            .collect()
    })
}

/// A field that opens any channel by its name, without adding it: its stream, or
/// only its chat.
#[component]
#[allow(clippy::needless_pass_by_value)]
pub(super) fn OpenChannel(
    state: UiState,
    view: ViewState,
    /// Whether there is room for another video.
    room: Signal<bool, LocalStorage>,
) -> impl IntoView {
    let draft = view.open_draft;
    let opening = state.opening;
    // Why an earlier try failed is old news.
    if matches!(opening.get_untracked(), Some(Opening::Failed(_))) {
        opening.set(None);
    }
    let open_channel = view.open_channel;
    let open_chat = view.open_chat;
    let chat: Rc<dyn Fn()> = Rc::new(move || {
        if let Some(login) = typed_login(&draft.get_untracked()) {
            open_chat.run(ChannelRef::Login(login));
        }
    });
    let open: Rc<dyn Fn()> = Rc::new({
        let chat = Rc::clone(&chat);
        move || {
            if !room.get_untracked() {
                chat();
            } else if let Some(login) = typed_login(&draft.get_untracked()) {
                open_channel.run(ChannelRef::Login(login));
            }
        }
    });
    let watch = StoredValue::new_local(Rc::clone(&open));
    let status = Signal::derive_local(move || match opening.get()? {
        Opening::Waiting(ChannelRef::Login(login)) => Some(format!("Looking for {login}…")),
        Opening::Waiting(ChannelRef::Id(_)) => Some("Opening the channel…".to_owned()),
        Opening::Found(_) => None,
        Opening::Failed(failure) => Some(failure),
    });

    view! {
        column(class = "open-channel") {
            row(class = "open-channel__form") {
                Input(
                    value = draft,
                    placeholder = "Any channel by name",
                    class = "open-channel__input",
                    on:key_down = enter(&open)
                )
                if move || room.get() {
                    control(
                        class = "btn",
                        tabindex = Focus::Sequential,
                        a11y:label = "Watch this channel without adding it",
                        on:click = move |_| watch.with_value(|watch| watch())
                    ) {"Watch"}
                }
                control(
                    class = "btn",
                    tabindex = Focus::Sequential,
                    a11y:label = "Open only this channel's chat",
                    on:click = click(&chat)
                ) {"Chat"}
            }
            if move || status.get().is_some() {
                text(class = "open-channel__status") {{move || status.get().unwrap_or_default()}}
            }
        }
    }
}

/// The login in what somebody typed or pasted: a name, or a link to a channel.
fn typed_login(typed: &str) -> Option<String> {
    let typed = typed.trim().to_lowercase();
    let address = typed
        .trim_start_matches("https://")
        .trim_start_matches("http://")
        .trim_start_matches("www.")
        .trim_start_matches("m.");
    let name = address.strip_prefix("twitch.tv/").map_or(address, |path| {
        ["popout/", "embed/", "moderator/"]
            .iter()
            .find_map(|page| path.strip_prefix(page))
            .unwrap_or(path)
    });
    let name = name.split(['/', '?', '#']).next()?.trim_start_matches('@');
    (!name.is_empty()).then(|| name.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_channel_is_opened_by_name_or_link() {
        for typed in [
            "Raphimow",
            " @raphimow ",
            "twitch.tv/raphimow",
            "https://www.twitch.tv/raphimow?referrer=raid",
            "https://m.twitch.tv/raphimow/videos",
            "https://www.twitch.tv/popout/raphimow/chat?popout=",
        ] {
            assert_eq!(typed_login(typed).as_deref(), Some("raphimow"), "{typed}");
        }
        assert_eq!(typed_login("  "), None);
        assert_eq!(typed_login("https://www.twitch.tv/"), None);
    }
}
