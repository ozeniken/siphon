//! The box chat messages are typed in, and what it remembers.

use std::collections::VecDeque;
use std::ops::Range;
use std::rc::Rc;

use siphon_shared::riffle::ChatRoomStatus;
use siphon_shared::riffle::ChatRoomView;
use siphon_shared::riffle::ChatRow;
use siphon_shared::riffle::Delivery;
use siphon_shared::riffle::FollowersOnly;
use siphon_shared::riffle::MessageId;
use siphon_shared::riffle::OwnBan;
use siphon_shared::riffle::OwnStanding;
use siphon_shared::riffle::Request;
use siphon_shared::riffle::RpcError;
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
use super::ICON_EMOTE;
use super::SentChat;
use super::ViewState;
use super::cheer::CheerMenuProps;
use super::emotes;
use super::emotes::EmotePickerProps;
use super::emotes::Query;
use super::emotes::Suggestion;
use super::emotes::picture;
use super::emotes::query_at;
use super::emotes::suggestions;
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

/// A length of time as a room mode names it.
fn short_time(seconds: u32) -> String {
    let (count, unit) = [(86_400, "d"), (3600, "h"), (60, "m")]
        .into_iter()
        .find(|(size, _)| seconds >= *size && seconds.is_multiple_of(*size))
        .map_or((seconds, "s"), |(size, unit)| (seconds / size, unit));
    format!("{count}{unit}")
}

/// The room's modes in words. Who may chat is only told to an account that may
/// not; signed out, nobody can, so then it is left out too.
fn mode_names(room: &ChatRoomView, account: Option<u64>, now_ms: i64) -> Vec<String> {
    if account.is_some_and(|account| exempt(room, account)) {
        return Vec::new();
    }
    let modes = room.room_state;
    let own = if account.is_some() {
        room.own_standing
    } else {
        OwnStanding::default()
    };
    let followers = match modes.followers_only {
        mode if !own.too_new_for(mode, now_ms) => None,
        FollowersOnly::Off => None,
        FollowersOnly::Any => Some("Followers only".to_owned()),
        FollowersOnly::Minutes(minutes) => Some(format!(
            "Followers for {}",
            short_time(minutes.get().saturating_mul(60))
        )),
    };
    [
        modes
            .slow_seconds
            .map(|seconds| format!("Slow mode {}", short_time(seconds))),
        followers,
        (modes.subs_only && own.subscribed == Some(false)).then(|| "Subscribers only".to_owned()),
        modes.emote_only.then(|| "Emotes only".to_owned()),
        modes.r9k.then(|| "Unique messages only".to_owned()),
    ]
    .into_iter()
    .flatten()
    .collect()
}

/// Whether no mode holds for the account: the streamer, moderators and VIPs.
const fn exempt(room: &ChatRoomView, account: u64) -> bool {
    room.own_mod || room.own_vip || room.channel == account
}

/// When slow mode lets the account send again. Moderators, VIPs and the
/// streamer never wait.
fn slow_until(room: &ChatRoomView, account: u64) -> Option<i64> {
    let seconds = room.room_state.slow_seconds?;
    if exempt(room, account) {
        return None;
    }
    let last = room
        .recent
        .iter()
        .rev()
        .filter_map(ChatRow::message)
        .filter(|msg| !matches!(msg.delivery, Delivery::Refused))
        .find(|msg| msg.sender.id.is_some_and(|id| id.get() == account))?;
    Some(last.sent_at_ms + i64::from(seconds) * 1000)
}

/// Why a message does not even leave the window.
const BUSY: &str = "Siphon is too busy to send it right now.";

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
    let signed_out = Signal::derive_local(move || auth.with(|auth| auth.account.is_none()));
    let wait = Signal::derive_local(move || {
        let account = auth.with(|auth| auth.account.as_ref().map(|account| account.user_id))?;
        let until = room.with(|room| slow_until(room, account)).flatten()?;
        (until > now.get()).then_some(until)
    });
    let modes = Signal::derive_local(move || {
        let account = auth.with(|auth| auth.account.as_ref().map(|account| account.user_id));
        room.with(|room| mode_names(room, account, now.get()).join(" · "))
            .unwrap_or_default()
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
            if text.is_empty() || disabled.get_untracked() || wait.get_untracked().is_some() {
                return;
            }
            let reply = wall.reply_draft.get_untracked();
            state.clear_chat_notice(channel);
            let nonce = rand::random();
            let reply_to = reply.as_ref().map(|reply| reply.parent_id.clone());
            state.show_sent(channel, nonce, text, reply_to.as_ref());
            wall.chat_following.set(true);
            let queued = intents.send(Request::ChatSend {
                channel,
                nonce,
                text: text.to_owned(),
                reply_to,
            });
            wall.sent_history.borrow_mut().push(text);
            if !keep {
                *wall.sent_chat.borrow_mut() = Some(SentChat {
                    channel,
                    text: text.to_owned(),
                    reply,
                    at: std::time::Instant::now(),
                });
                wall.chat_draft.set(String::new());
                wall.reply_draft.set(None);
            }
            // Last, so that the text goes back into the empty box.
            if !queued {
                state.refuse_sent(channel, nonce, &RpcError::Failed(BUSY.to_owned()));
            }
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
    let one_use = RenderEffect::new(move |before: Option<(bool, Option<MessageId>)>| {
        let tray_open = tray.tray.with(Option::is_some);
        let parent = wall_reply.with(|reply| reply.as_ref().map(|reply| reply.parent_id.clone()));
        if tray_open && parent.is_some() {
            if before.as_ref().is_some_and(|before| before.0) {
                tray.tray.set(None);
            } else {
                wall_reply.set(None);
            }
        }
        // What was chosen elsewhere goes on in the box.
        if let Some((was_open, was_parent)) = before
            && ((tray_open && !was_open) || (parent.is_some() && parent != was_parent))
        {
            field.focus();
        }
        (tray_open, parent)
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
            _ if signed_out.get() => "Sign in to chat",
            Some(ChatRoomStatus::Joined) if !chat_edit.get() => "Log in again to send chat",
            Some(ChatRoomStatus::Joined) if tray.tray.with(Option::is_some) => "Your message",
            Some(ChatRoomStatus::Joined) | None => "Send a message",
            Some(ChatRoomStatus::Joining) => "Joining chat…",
            Some(ChatRoomStatus::Failed(_)) => "Chat unavailable",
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
    // The emotes of the room, asked for before anybody types one.
    let lists = state.chat_emotes;
    let own = state.own_emotes;
    let groups = RwSignal::new_local(Rc::new(Vec::new()));
    let list_effect = RenderEffect::new({
        let state = state.clone();
        move |was_signed_out: Option<bool>| {
            let signed_out = signed_out.get();
            let Some(channel) = active.get() else {
                return signed_out;
            };
            if status.get() == Some(ChatRoomStatus::Joined) {
                state.want_chat_emotes(channel);
                if !signed_out {
                    state.want_own_emotes(channel, was_signed_out == Some(true));
                }
            }
            let found = lists.with(|lists| {
                own.with(|own| {
                    let third_party = lists.get(&channel).map_or(&[][..], |list| list);
                    let twitch = own.get(&channel).and_then(|sets| sets.as_ref().ok());
                    emotes::groups(channel, twitch.map_or(&[][..], |sets| sets), third_party)
                })
            });
            if groups.with_untracked(|groups| **groups != found) {
                groups.set(Rc::new(found));
            }
            signed_out
        }
    });
    let _list_effect = StoredValue::new_local(list_effect);
    let query = RwSignal::new_local(None::<Query>);
    let chosen = RwSignal::new_local(0_usize);
    let query_effect = RenderEffect::new(move |_previous: Option<()>| {
        let found = draft.with(|draft| {
            let caret = field.selection().map_or(draft.len(), |caret| caret.end);
            query_at(draft, caret)
        });
        chosen.set(0);
        query.set(found);
    });
    let _query_effect = StoredValue::new_local(query_effect);
    let settings = state.settings;
    let offered = Signal::derive_local(move || {
        let Some(query) = query.get() else {
            return Vec::new();
        };
        let hide_blocked = settings.with(|settings| settings.chat.hide_blocked);
        room.with(|room| groups.with(|groups| suggestions(&query, groups, room, hide_blocked)))
            .unwrap_or_default()
    });
    let complete = move |entry: &Suggestion| {
        if let Some(query) = query.get_untracked() {
            insert(field, draft, query.range, &entry.text);
        }
    };
    let picker = wall.emote_picker;
    let rewards = wall.rewards;
    let pick = UnsyncCallback::new(move |code: String| {
        let caret = field.selection().map_or_else(
            || draft.with_untracked(String::len),
            |selection| selection.end,
        );
        insert(field, draft, caret..caret, &code);
    });
    let on_key = move |ev: &mut EventCx<'_, events::KeyDown>| {
        let modifiers = ev.modifiers;
        let entries = offered.get_untracked();
        if !entries.is_empty() && modifiers.is_empty() {
            let at = chosen.get_untracked().min(entries.len() - 1);
            let typed = query
                .get_untracked()
                .is_some_and(|query| entries[at].is_typed(&query));
            let taken = match &ev.key {
                Key::Named(NamedKey::ArrowUp) => {
                    chosen.set(at.checked_sub(1).unwrap_or(entries.len() - 1));
                    true
                }
                Key::Named(NamedKey::ArrowDown) => {
                    chosen.set((at + 1) % entries.len());
                    true
                }
                Key::Named(NamedKey::Tab) => {
                    complete(&entries[at]);
                    true
                }
                // A name that is already whole is sent.
                Key::Named(NamedKey::Enter) if !typed => {
                    complete(&entries[at]);
                    true
                }
                Key::Named(NamedKey::Escape) => {
                    query.set(None);
                    true
                }
                _ => false,
            };
            if taken {
                ev.prevent_default();
                return;
            }
        }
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

    let picker_state = state.clone();
    let list_state = StoredValue::new_local(state.clone());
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
        if move || picker.get() {
            EmotePicker(state = picker_state.clone(), groups = groups, pick = pick)
        }
        column(class = "chat-composer") {
            if move || !offered.with(Vec::is_empty) {
                column(class = "suggestions", a11y:role = Role::ListBox, a11y:label = "Suggestions") {
                    for row in move || offered.get().into_iter().enumerate().collect::<Vec<_>>(), key = |entry: &(usize, Suggestion)| entry.clone() {
                        SuggestionRow(
                            state = list_state.get_value(),
                            entry = row.1.clone(),
                            on = Signal::derive_local({
                                let index = row.0;
                                move || chosen.get() == index
                            }),
                            choose = UnsyncCallback::new({
                                let entry = row.1;
                                move |()| complete(&entry)
                            })
                        )
                    }
                }
            }
            // A notice may name the same mode, with the time left.
            if move || notice.get().is_none() && !modes.with(String::is_empty) {
                text(class = "room-modes") {{move || modes.get()}}
            }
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
                control(
                    class = "emote-btn",
                    class:open = move || picker.get(),
                    class:disabled = disabled,
                    tabindex = Focus::Sequential,
                    a11y:label = "Emotes",
                    on:click = move |_| {
                        let open = !picker.get_untracked() && !disabled.get_untracked();
                        if open {
                            rewards.close();
                        }
                        picker.set(open);
                    }
                ) {
                    vector(class = "icon", prop:svg = ICON_EMOTE)
                }
            }
            row(class = "composer-row") {
                ChatPoints(state = state, view = view, room = room)
                spacer()
                control(
                    class = "chat-send",
                    class:disabled = blocked,
                    tabindex = Focus::Sequential,
                    on:click = move |_| send_chat(false)
                ) {{move || if tray.tray.with(Option::is_some) { trays.action() } else {
                    wait.get().map_or_else(
                        || "Chat".to_owned(),
                        |until| countdown(until, now.get()),
                    )
                }}}
            }
        }
    }
}

/// One entry of the completion list.
#[component]
#[allow(clippy::needless_pass_by_value)]
fn SuggestionRow(
    state: UiState,
    entry: Suggestion,
    on: Signal<bool, LocalStorage>,
    choose: UnsyncCallback<()>,
) -> impl IntoView {
    let source = entry.art.as_ref().map(|art| picture(&state, art));
    let pictured = source.is_some();
    let source = move || source.as_ref().and_then(|source| source());
    view! {
        control(
            class = "suggestion",
            class:on = on,
            a11y:role = Role::ListBoxOption,
            on:click = move |_| choose.run(())
        ) {
            image(class = "suggestion-picture", class:hidden = move || !pictured, src = source)
            text(class = "suggestion-name") {{entry.text}}
        }
    }
}

/// Puts `word` in the box in place of `range`, set off by spaces, and the caret
/// after it.
fn insert(field: NodeRef, draft: RwSignal<String, LocalStorage>, range: Range<usize>, word: &str) {
    let (text, caret) = draft.with_untracked(|draft| inserted(draft, range, word));
    field.set_value(&text);
    field.set_selection(caret..caret);
    draft.set(text);
    field.focus();
}

fn inserted(draft: &str, range: Range<usize>, word: &str) -> (String, usize) {
    let end = range.end.min(draft.len());
    let (before, after) = (&draft[..range.start.min(end)], &draft[end..]);
    let space = if before.is_empty() || before.ends_with(char::is_whitespace) {
        ""
    } else {
        " "
    };
    let head = format!("{before}{space}{word} ");
    let after = after.strip_prefix(' ').unwrap_or(after);
    let caret = head.len();
    (head + after, caret)
}

/// Puts `text` in the box with the caret after it.
fn write(field: NodeRef, draft: RwSignal<String, LocalStorage>, text: String) {
    field.set_value(&text);
    field.set_selection(text.len()..text.len());
    draft.set(text);
}

#[cfg(test)]
mod tests {
    use siphon_shared::riffle::Followed;
    use siphon_shared::riffle::RoomModes;

    use super::*;

    #[test]
    fn a_word_is_set_off_by_one_space() {
        let put = |draft: &str, range, word| inserted(draft, range, word);
        assert_eq!(put("", 0..0, "Kappa"), ("Kappa ".to_owned(), 6));
        assert_eq!(put("hi :kap", 3..7, "Kappa"), ("hi Kappa ".to_owned(), 9));
        assert_eq!(
            put("hi there", 2..2, "Kappa"),
            ("hi Kappa there".to_owned(), 9)
        );
        assert_eq!(put("a", 9..9, "Kappa"), ("a Kappa ".to_owned(), 8));
    }

    #[test]
    fn only_the_modes_that_stop_the_account_are_told() {
        let room = |followed, subscribed| {
            let mut room = crate::riffle::empty_chat_room(1);
            room.room_state = RoomModes {
                slow_seconds: Some(90),
                emote_only: false,
                followers_only: FollowersOnly::Minutes(std::num::NonZeroU32::new(10).expect("ten")),
                subs_only: true,
                r9k: false,
            };
            room.own_standing = OwnStanding {
                followed,
                subscribed,
            };
            room
        };
        let new = room(Followed::Since(60_000), Some(false));
        let slow = "Slow mode 90s";
        assert_eq!(
            mode_names(&new, Some(2), 600_000),
            [slow, "Followers for 10m", "Subscribers only"]
        );
        assert_eq!(
            mode_names(&new, Some(2), 660_000),
            [slow, "Subscribers only"],
            "ten minutes after following"
        );
        let outside = room(Followed::No, Some(true));
        assert_eq!(
            mode_names(&outside, Some(2), 660_000),
            [slow, "Followers for 10m"]
        );
        assert_eq!(mode_names(&outside, None, 660_000), [slow], "signed out");
        assert_eq!(
            mode_names(&room(Followed::Unknown, None), Some(2), 0),
            [slow],
            "not known"
        );
        assert_eq!(
            mode_names(&outside, Some(1), 0),
            Vec::<String>::new(),
            "the streamer"
        );
    }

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
