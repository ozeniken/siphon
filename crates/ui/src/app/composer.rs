//! The box chat messages are typed in, and what it remembers.

use std::collections::VecDeque;
use std::rc::Rc;

use siphon_shared::riffle::ChatRoomStatus;
use siphon_shared::riffle::OwnBan;
use siphon_shared::riffle::Request;
use zgui::prelude::*;
use zgui::reactive::LocalStorage;
use zgui::reactive::RenderEffect;
use zgui::reactive::RwSignal;
use zgui::reactive::Signal;
use zgui::reactive::StoredValue;
use zgui::reactive::UnsyncCallback;
use zgui::vocab::Key;
use zgui::vocab::NamedKey;
use zgui_ui::prelude::*;

use super::ActiveRoom;
use super::CHAT_ANSWER;
use super::ChatPointsProps;
use super::SentChat;
use super::ViewState;
use super::cheer::CheerMenuProps;
use super::identity::IdentityMenuProps;
use super::tray::TraySignals;
use super::tray::TrayStripProps;
use super::truncate;
use crate::highlights::countdown;
use crate::riffle::Redemption;
use crate::riffle::UiState;

/// Sent messages kept for the Up key.
const HISTORY: usize = 50;

/// The messages sent from this window, oldest first, and where Up and Down are
/// in them.
#[derive(Default)]
pub(super) struct SentHistory {
    entries: VecDeque<String>,
    /// The entry in the box, or `None` while something else is written there.
    at: Option<usize>,
    /// What was being written before the first Up.
    draft: String,
}

impl SentHistory {
    fn push(&mut self, text: &str) {
        self.at = None;
        self.draft.clear();
        if self.entries.back().is_some_and(|last| last == text) {
            return;
        }
        if self.entries.len() == HISTORY {
            self.entries.pop_front();
        }
        self.entries.push_back(text.to_owned());
    }

    /// The text to show for Up, given what is in the box now.
    fn older(&mut self, shown: &str) -> Option<String> {
        let here = self.here(shown);
        let next = match here {
            Some(at) => at.checked_sub(1)?,
            None => self.entries.len().checked_sub(1)?,
        };
        if here.is_none() {
            shown.clone_into(&mut self.draft);
        }
        self.at = Some(next);
        self.entries.get(next).cloned()
    }

    /// The text to show for Down: a newer message, or at the end what was
    /// being written.
    fn newer(&mut self, shown: &str) -> Option<String> {
        let next = self.here(shown)? + 1;
        if let Some(entry) = self.entries.get(next) {
            self.at = Some(next);
            return Some(entry.clone());
        }
        self.at = None;
        Some(std::mem::take(&mut self.draft))
    }

    /// The entry in the box. One that was edited counts as something new.
    fn here(&self, shown: &str) -> Option<usize> {
        self.at
            .filter(|&at| self.entries.get(at).is_some_and(|entry| entry == shown))
    }
}

/// The message box of the room in the dock, with the lines above it that say
/// what it is about to do or why it cannot.
#[component]
#[allow(clippy::needless_pass_by_value, clippy::too_many_lines)]
pub(super) fn ChatComposer(
    state: UiState,
    view: ViewState,
    room: ActiveRoom,
    active: Signal<Option<u64>, LocalStorage>,
    /// The dock's clock, which ticks every second.
    now: RwSignal<i64, LocalStorage>,
) -> impl IntoView {
    let wall = view.wall.clone();
    let intents = Rc::clone(&view.intents);
    let field = NodeRef::new();
    let auth = state.auth;
    let chat_edit = Signal::derive_local(move || auth.with(|auth| auth.chat_edit));
    let needs_chat_login =
        Signal::derive_local(move || auth.with(|auth| auth.account.is_some() && !auth.chat_edit));
    let status = Signal::derive_local(move || room.with(|room| room.status.clone()));
    let own_ban = Signal::derive_local(move || {
        room.with(|room| room.own_ban)
            .flatten()
            .filter(|ban| match ban {
                OwnBan::Banned => true,
                OwnBan::Timeout { until_ms } => *until_ms > now.get(),
            })
    });
    let disabled = Signal::derive_local(move || {
        status.get() != Some(ChatRoomStatus::Joined) || !chat_edit.get() || own_ban.get().is_some()
    });
    let tray = wall.tray;
    let (wall_draft, wall_reply) = (wall.chat_draft, wall.reply_draft);
    let trays = TraySignals::new(tray, &state, room, now);
    let send_chat: Rc<dyn Fn(bool)> = {
        let wall = wall.clone();
        let state = state.clone();
        Rc::new(move |keep| {
            let Some(channel) = active.get_untracked() else {
                return;
            };
            if tray.tray.with_untracked(Option::is_some) {
                // The daemon answers a cheer or a redemption by itself.
                let ready = !disabled.get_untracked()
                    && trays.progress.get_untracked() != Some(Redemption::Waiting);
                if ready
                    && let Some(Ok(request)) = trays.request.get_untracked()
                    && intents.send(request)
                {
                    match tray.tray.get_untracked().and_then(|tray| tray.reward()) {
                        Some(reward) => state.redemption_sent(channel, reward),
                        None => state.cheer_sent(channel),
                    }
                }
                return;
            }
            let draft = wall.chat_draft.get_untracked();
            let text = draft.trim();
            if text.is_empty() || disabled.get_untracked() {
                return;
            }
            let reply = wall.reply_draft.get_untracked();
            state.clear_chat_notice(channel);
            intents.send(Request::ChatSend {
                channel,
                text: text.to_owned(),
                reply_to: reply.as_ref().map(|reply| reply.parent_id.clone()),
            });
            wall.sent_history.borrow_mut().push(text);
            if keep {
                return;
            }
            *wall.sent_chat.borrow_mut() = Some(SentChat {
                channel,
                text: text.to_owned(),
                reply,
                at: std::time::Instant::now(),
            });
            wall.chat_draft.set(String::new());
            wall.reply_draft.set(None);
        })
    };
    // What was paid for is out, so the box is for plain messages again. A
    // refused one stays as it was written.
    let paid_effect = RenderEffect::new(move |waited: Option<bool>| {
        let progress = trays.progress.get();
        if waited == Some(true) && matches!(progress, Some(Redemption::Done(_))) {
            tray.tray.set(None);
            wall_draft.set(String::new());
        }
        progress == Some(Redemption::Waiting)
    });
    let _paid_effect = StoredValue::new_local(paid_effect);
    // A tray and a reply are two uses of the one box: the later one stands.
    let one_use = RenderEffect::new(move |before: Option<(bool, bool)>| {
        let now = (
            tray.tray.with(Option::is_some),
            wall_reply.with(Option::is_some),
        );
        if now == (true, true) {
            if before.is_some_and(|before| before.0) {
                tray.tray.set(None);
            } else {
                wall_reply.set(None);
            }
        }
        // What was chosen elsewhere goes on in the box.
        if now.0 && before.is_some_and(|before| !before.0) {
            field.focus();
        }
        now
    });
    let _one_use = StoredValue::new_local(one_use);
    // A refused message goes back into the composer, unless something else is
    // being written there by now.
    let refused_effect = RenderEffect::new({
        let wall = wall.clone();
        let notices = state.chat_notices;
        move |_previous: Option<()>| {
            let notices = notices.get();
            let mut sent = wall.sent_chat.borrow_mut();
            if !sent
                .as_ref()
                .is_some_and(|sent| notices.contains_key(&sent.channel))
            {
                return;
            }
            // Any chat action raises a notice, so this one may be about
            // something else.
            if let Some(sent) = sent.take()
                && sent.at.elapsed() < CHAT_ANSWER
                && active.get_untracked() == Some(sent.channel)
                && wall.chat_draft.with_untracked(String::is_empty)
            {
                wall.chat_draft.set(sent.text);
                wall.reply_draft.set(sent.reply);
            }
        }
    });
    let _refused_effect = StoredValue::new_local(refused_effect);
    let placeholder = Signal::derive_local(move || {
        match own_ban.get() {
            Some(OwnBan::Banned) => return "You are banned from this chat".to_owned(),
            Some(OwnBan::Timeout { until_ms }) => {
                return format!("Timed out for {}", countdown(until_ms, now.get()));
            }
            None => {}
        }
        match status.get() {
            Some(ChatRoomStatus::Joined) if !chat_edit.get() => "Log in again to send chat",
            Some(ChatRoomStatus::Joined) if tray.tray.with(Option::is_some) => "Your message",
            Some(ChatRoomStatus::Joined) | None => "Send a message",
            Some(ChatRoomStatus::Joining) => "Joining chat…",
            Some(ChatRoomStatus::Failed(_)) => "Chat unavailable",
            Some(ChatRoomStatus::SignedOut) => "Sign in to chat",
        }
        .to_owned()
    });
    let notice = Signal::derive_local({
        let notices = state.chat_notices;
        move || {
            let id = active.get()?;
            notices.get().get(&id).cloned()
        }
    });
    let reply_draft = wall.reply_draft;
    let draft = wall.chat_draft;
    let history = Rc::clone(&wall.sent_history);
    let key_send = Rc::clone(&send_chat);
    let on_key = move |ev: &mut EventCx<'_, events::KeyDown>| {
        let modifiers = ev.modifiers;
        let recalled = match &ev.key {
            Key::Named(NamedKey::Enter) if !modifiers.shift() => {
                key_send(modifiers.control() || modifiers.meta());
                ev.prevent_default();
                return;
            }
            Key::Named(NamedKey::ArrowUp) if modifiers.is_empty() => {
                draft.with_untracked(|shown| history.borrow_mut().older(shown))
            }
            Key::Named(NamedKey::ArrowDown) if modifiers.is_empty() => {
                draft.with_untracked(|shown| history.borrow_mut().newer(shown))
            }
            _ => return,
        };
        if let Some(text) = recalled {
            write(field, draft, text);
        }
        ev.prevent_default();
    };

    let write_cheer = UnsyncCallback::new(move |text: String| {
        write(field, draft, text);
        field.focus();
    });
    let blocked = Signal::derive_local(move || {
        disabled.get() || trays.waiting() || matches!(trays.request.get(), Some(Err(_)))
    });
    let strip_state = state.clone();

    view! {
        if move || tray.tray.with(Option::is_some) {
            TrayStrip(state = strip_state.clone(), room = room, ui = tray, signals = trays)
        }
        if move || reply_draft.get().is_some() {
            row(class = "chat-reply-strip") {
                text(class = "chat-reply-label") {{move || reply_draft.get().map_or_else(String::new, |draft| {
                    format!("Replying to {}: {}", draft.sender_display_name, truncate(&draft.body, 48))
                })}}
                control(
                    class = "chat-reply-clear",
                    tabindex = Focus::Sequential,
                    a11y:label = "Cancel reply",
                    on:click = move |_| reply_draft.set(None)
                ) {"Clear"}
            }
        }
        if move || needs_chat_login.get() {
            text(class = "composer-notice") {"Chat sending needs a fresh sign-in (chat:edit)."}
        }
        if move || notice.get().is_some() {
            text(class = "composer-notice") {{move || notice.get().unwrap_or_default()}}
        }
        column(class = "chat-composer") {
            row(class = "message-box", class:disabled = disabled) {
                IdentityMenu(state = state.clone(), view = view.clone(), room = room)
                Input(
                    node_ref = field,
                    value = draft,
                    placeholder = placeholder,
                    disabled = disabled,
                    class = "message-input",
                    on:key_down = on_key
                )
                CheerMenu(state = state.clone(), view = view.clone(), room = room, write = write_cheer)
            }
            row(class = "composer-row") {
                ChatPoints(state = state, view = view, room = room)
                spacer()
                control(
                    class = "chat-send",
                    class:disabled = blocked,
                    tabindex = Focus::Sequential,
                    on:click = move |_| send_chat(false)
                ) {{move || if tray.tray.with(Option::is_some) { trays.action() } else { "Chat".to_owned() }}}
            }
        }
    }
}

/// Puts `text` in the box with the caret after it.
fn write(field: NodeRef, draft: RwSignal<String, LocalStorage>, text: String) {
    field.set_value(&text);
    field.set_selection(text.len()..text.len());
    draft.set(text);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn up_and_down_walk_the_sent_messages() {
        let mut history = SentHistory::default();
        assert_eq!(history.older("new"), None);
        for text in ["one", "two", "two", "three"] {
            history.push(text);
        }
        let mut shown = "new".to_owned();
        for expected in ["three", "two", "one"] {
            shown = history.older(&shown).expect("an older message");
            assert_eq!(shown, expected);
        }
        assert_eq!(history.older(&shown), None, "the oldest stays");
        for expected in ["two", "three", "new"] {
            shown = history.newer(&shown).expect("a newer message");
            assert_eq!(shown, expected);
        }
        assert_eq!(history.newer(&shown), None);
    }

    #[test]
    fn an_edited_message_is_a_new_draft() {
        let mut history = SentHistory::default();
        history.push("one");
        history.push("two");
        assert_eq!(history.older("").as_deref(), Some("two"));
        assert_eq!(history.newer("two!"), None, "nothing is newer than it");
        assert_eq!(history.older("two!").as_deref(), Some("two"));
        assert_eq!(history.newer("two").as_deref(), Some("two!"));
    }

    #[test]
    fn the_history_is_bounded() {
        let mut history = SentHistory::default();
        for number in 0..HISTORY + 5 {
            history.push(&number.to_string());
        }
        assert_eq!(history.entries.len(), HISTORY);
        assert_eq!(history.entries[0], "5");
    }
}
