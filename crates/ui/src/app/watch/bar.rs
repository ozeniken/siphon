//! What the Watch page has in the top bar.

use zgui::prelude::*;
use zgui::reactive::Signal;
use zgui::reactive::StoredValue;
use zgui::runtime::use_window;
use zgui_ui::prelude::*;
use zgui_ui_primitives::Align;
use zgui_ui_primitives::Placement;
use zgui_ui_primitives::Side;

use super::add_stream::AddStreamListProps;
use super::add_stream::ICON_PLUS;
use super::full_screen::toggle_wall_fullscreen;
use super::members_of;
use crate::app::ViewState;
use crate::app::icons::ICON_CHAT;
use crate::app::wall::Browse;
use crate::riffle::UiState;

const ICON_CHANNELS: &str = r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24"><path d="M4 5h7v6H4zM13 5h7v6h-7zM4 13h7v6H4zM13 13h7v6h-7z" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" fill="none"/></svg>"#;

const ICON_WALL_EXPAND: &str = r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24"><path d="M8 3H3v5M16 3h5v5M21 16v5h-5M8 21H3v-5" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" fill="none"/><path d="M7 8h4v3H7zM13 8h4v3h-4zM7 13h4v3H7zM13 13h4v3h-4z" fill="currentColor"/></svg>"#;

/// The button at the left of the top bar that opens every channel and its VODs, or
/// goes back to what plays. With nothing playing, the page itself is that list.
#[component]
#[allow(clippy::needless_pass_by_value)]
pub(in crate::app) fn ChannelsButton(state: UiState, view: ViewState) -> impl IntoView {
    let no_drag = use_window().no_drag_handler();
    let members = members_of(state.channels, &view.wall);
    let past = view.wall.past.playing;
    let browse = view.wall.browse;
    let shown =
        Signal::derive_local(move || past.with(Option::is_some) || !members.get().is_empty());
    let browsing = Signal::derive_local(move || browse.get().is_some());

    view! {
        if move || shown.get() {
            row(class = "wall-actions", on:pointer_down = no_drag) {
                Button(
                    variant = ButtonVariant::Outline,
                    class = "bar-btn",
                    a11y:label = move || if browsing.get() { "Back to what plays" } else { "All channels and their VODs" },
                    on:click = move |_| browse.update(|page| {
                        *page = if page.is_some() { None } else { Some(Browse::Channels) };
                    })
                ) {
                    vector(class = "icon", prop:svg = ICON_CHANNELS)
                    text(class = "bar-label") {{move || if browsing.get() { "Back" } else { "Channels" }}}
                }
            }
        }
    }
}

/// What is about the whole wall, in the top bar: adding a stream, the chat, and
/// full screen for all of them.
#[component]
#[allow(clippy::needless_pass_by_value)]
pub(in crate::app) fn WallActions(state: UiState, view: ViewState) -> impl IntoView {
    let window = StoredValue::new_local(use_window());
    let no_drag = window.with_value(WindowHandle::no_drag_handler);
    let members = members_of(state.channels, &view.wall);
    let past = view.wall.past.playing;
    let wall = StoredValue::new_local(view.wall.clone());
    let chat_closed = view.wall.chat.closed;
    let list_state = StoredValue::new_local(state);
    let list_view = StoredValue::new_local(view);
    // With nothing to watch, the page itself is the list.
    let live =
        Signal::derive_local(move || past.with(Option::is_none) && !members.get().is_empty());

    view! {
        if move || live.get() {
            row(class = "wall-actions", on:pointer_down = no_drag) {
                Popover {
                    PopoverTrigger(variant = ButtonVariant::Outline, class = "bar-btn", a11y:label = "Add stream") {
                        vector(class = "icon", prop:svg = ICON_PLUS)
                        text(class = "bar-label") {"Add stream"}
                    }
                    PopoverContent(class = "add-pop", placement = Placement::new(Side::Bottom, Align::End)) {
                        AddStreamList(state = list_state.get_value(), view = list_view.get_value(), members = members)
                    }
                }
                control(
                    class = "icon-btn",
                    tabindex = Focus::Sequential,
                    a11y:label = move || if chat_closed.get() { "Show chat" } else { "Hide chat" },
                    on:click = move |_| chat_closed.update(|closed| *closed = !*closed)
                ) {
                    vector(class = "icon", prop:svg = ICON_CHAT)
                }
                control(
                    class = "icon-btn",
                    tabindex = Focus::Sequential,
                    a11y:label = "Full screen with every stream",
                    on:click = move |_| wall.with_value(|wall| {
                        window.with_value(|window| toggle_wall_fullscreen(window, wall));
                    })
                ) {
                    vector(class = "icon", prop:svg = ICON_WALL_EXPAND)
                }
            }
        }
    }
}
