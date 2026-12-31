//! The chat beside the streams: its tabs, points and threads.

use std::rc::Rc;
use std::time::Duration;

use siphon_shared::riffle::ChatRoomStatus;
use siphon_shared::riffle::ChatRoomView;
use siphon_shared::riffle::ChatRow;
use siphon_shared::riffle::ChatRowId;
use siphon_shared::riffle::MessageId;
use siphon_shared::riffle::Request;
use siphon_shared::settings::ChatClientPrefs;
use zgui::prelude::*;
use zgui::reactive::LocalStorage;
use zgui::reactive::Memo;
use zgui::reactive::RenderEffect;
use zgui::reactive::RwSignal;
use zgui::reactive::Signal;
use zgui::reactive::StoredValue;
use zgui::reactive::UnsyncCallback;
use zgui_ui::prelude::*;

use super::Mode;
use super::RailTab;
use super::ViewState;
use super::channels::find_channel;
use super::channels::hue_signal;
use super::channels::name_signal;
use super::channels::offline_signal;
use super::chat_cards::ChatHighlightsProps;
use super::chat_items::ChatItem;
use super::chat_items::ChatItemViewProps;
use super::chat_items::Pinning;
use super::chat_items::chat_items;
use super::chat_list::ChatListProps;
use super::chat_rows::by_blocked;
use super::composer::ChatComposerProps;
use super::drops;
use super::hover::Hover;
use super::hover::HoverCardProps;
use super::icons::ICON_BITS;
use super::icons::ICON_CHEST;
use super::icons::ICON_CLOSE;
use super::icons::ICON_FOLLOW;
use super::icons::ICON_GIFT;
use super::icons::ICON_PLAY;
use super::icons::ICON_POINTS;
use super::rewards::RewardsPanelProps;
use super::tabs::TabPill;
use super::tray;
use super::user_card::UserCardPanelProps;
use crate::chat_rooms::ChatRooms;
use crate::chat_rooms::ChatRows;
use crate::pictures::Pictures;
use crate::riffle::UiState;
use crate::shared::Shared;

/// A reply being composed: the direct parent it names (server-local id),
/// shown in the composer's reply strip.
#[derive(Clone)]
pub(super) struct ChatReplyDraft {
    pub(super) parent_id: MessageId,
    pub(super) sender_display_name: String,
    pub(super) body: String,
}

/// A message handed to the daemon, kept so that a refusal can put it back in
/// the composer.
pub(super) struct SentChat {
    pub(super) channel: u64,
    pub(super) nonce: u128,
    pub(super) text: String,
    /// What the message box was used for.
    pub(super) tray: Option<tray::Tray>,
    pub(super) reply: Option<ChatReplyDraft>,
    pub(super) at: std::time::Instant,
}

/// How long the refusal of a sent message may take. It is only a notice in the
/// room, after the daemon has already shown the message there.
pub(super) const CHAT_ANSWER: Duration = Duration::from_secs(5);

#[component]
#[allow(
    clippy::needless_pass_by_value,
    clippy::redundant_clone,
    clippy::too_many_lines
)]
pub(super) fn ChatPill(
    id: u64,
    state: UiState,
    view: ViewState,
    active: Signal<Option<u64>, LocalStorage>,
    pill: TabPill,
) -> impl IntoView {
    let wall = view.wall.clone();
    let node = NodeRef::new();
    let on = Signal::derive_local(move || active.get() == Some(id));
    pill.follow(node, on);
    // More chats than fit scroll, and a stream that is opened opens its chat.
    let seen = RenderEffect::new(move |_: Option<()>| {
        if on.get() {
            node.scroll_to(ScrollTarget::IntoView, ScrollBehavior::Smooth);
        }
    });
    let _seen = StoredValue::new_local(seen);
    let channels = state.channels;
    let display_name = name_signal(channels, id);
    let hue = hue_signal(channels, id);
    let pill_color = Signal::derive_local(move || format!("oklch(0.634 0.156 {:.1})", hue.get()));
    let unread = Signal::derive_local({
        let wall = wall.clone();
        move || wall.unread.get().get(&id).copied().unwrap_or(0)
    });
    let choose = {
        let wall = wall.clone();
        move |_: &mut EventCx<'_, events::Click>| {
            wall.active_chat.set(Some(id));
            wall.past_chat.set(false);
        }
    };
    let offline = offline_signal(channels, id);
    let remove_stream = view.remove_stream;
    let chats = wall.chats;
    let chat_only = Signal::derive_local(move || chats.with(|chats| chats.contains(&id)));
    let add_wall = wall.clone();

    view! {
        row(class = "chat-tab", node_ref = node) {
            control(
                class = "chat-pill",
                class:on = move || on.get(),
                class:offline = move || offline.get(),
                tabindex = Focus::Sequential,
                a11y:role = Role::Tab,
                a11y:label = move || {
                    let state = if offline.get() { " (offline)" } else { "" };
                    format!("Chat {}{state}", display_name.get())
                },
                on:click = choose
            ) {
                box(
                    class = "pill-dot",
                    style:background-color = move || (!offline.get()).then(|| pill_color.get())
                ) {}
                text(class = "chat-pill__name") {{move || display_name.get()}}
                if move || unread.get() > 0 {
                    box(class = "unread-dot") {
                        text {{move || unread.get().to_string()}}
                    }
                }
            }
            if move || chat_only.get() && !offline.get() {
                control(
                    class = "chat-pill__close",
                    tabindex = Focus::Sequential,
                    a11y:label = move || format!("Add the video of {}", display_name.get()),
                    on:click = {
                        let wall = add_wall.clone();
                        move |_| wall.add(&channels.get_untracked(), id)
                    }
                ) {
                    vector(class = "icon", prop:svg = ICON_PLAY)
                }
            }
            // One with a picture is closed there.
            if move || offline.get() || chat_only.get() {
                control(
                    class = "chat-pill__close",
                    tabindex = Focus::Sequential,
                    a11y:label = move || format!("Close the chat of {}", display_name.get()),
                    on:click = move |_| remove_stream.run(id)
                ) {
                    vector(class = "icon", prop:svg = ICON_CLOSE)
                }
            }
        }
    }
}

/// The room the dock shows.
#[derive(Clone, Copy)]
pub(super) struct ActiveRoom {
    pub(super) rooms: ChatRooms,
    pub(super) active: Signal<Option<u64>, LocalStorage>,
}

impl ActiveRoom {
    /// Reads what the room says about itself and subscribes to that, or `None`
    /// while there is no room.
    pub(super) fn with<T>(self, read: impl FnOnce(&ChatRoomView) -> T) -> Option<T> {
        Some(self.rooms.get(self.active.get()?)?.view.with(read))
    }

    /// Reads the room's rows and subscribes to them. A busy chat has several
    /// new ones a second.
    pub(super) fn rows<T>(self, read: impl FnOnce(&ChatRows) -> T) -> Option<T> {
        let room = self.rooms.get(self.active.get()?)?;
        Some(room.rows.with(|rows| read(rows)))
    }

    /// The rows to draw.
    pub(super) fn items(
        self,
        prefs: Memo<ChatClientPrefs>,
        account_id: Signal<Option<u64>, LocalStorage>,
    ) -> Memo<Vec<ChatItem>> {
        let pinning = Memo::new(move |_| {
            let id = account_id.get();
            self.with(|room| Pinning {
                allowed: room.own_mod || id == Some(room.channel),
                pinned: room.pinned.as_ref().map(|pinned| pinned.message.id.clone()),
            })
            .unwrap_or_default()
        });
        Memo::new(move |_| {
            let id = account_id.get();
            pinning
                .with(|pinning| self.rows(|rows| chat_items(rows, pinning, prefs.get(), id)))
                .unwrap_or_default()
        })
    }

    /// The file of the channel's own points icon.
    pub(super) fn points_icon(self, images: Pictures) -> Signal<Option<String>, LocalStorage> {
        Signal::derive_local(move || {
            let id = self.with(|room| room.points_icon)??;
            images.path(id)
        })
    }

    /// [`ActiveRoom::with`] for an event handler, which subscribes to nothing.
    pub(super) fn with_untracked<T>(self, read: impl FnOnce(&ChatRoomView) -> T) -> Option<T> {
        let room = self.rooms.get_untracked(self.active.get_untracked()?)?;
        Some(room.view.with_untracked(read))
    }
}

#[component]
#[allow(clippy::needless_pass_by_value, clippy::redundant_clone)]
pub(super) fn ChatDockBody(
    state: UiState,
    view: ViewState,
    active: Signal<Option<u64>, LocalStorage>,
) -> impl IntoView {
    let wall = view.wall.clone();
    let room = ActiveRoom {
        rooms: state.chat_rooms,
        active,
    };
    let account_id = Signal::derive_local({
        let auth = state.auth;
        move || auth.with(|auth| auth.account.as_ref().map(|account| account.user_id))
    });
    let prefs = Memo::new({
        let settings = state.settings;
        move |_| settings.with(|settings| settings.chat)
    });
    let show_ts = Signal::derive_local({
        let settings = state.settings;
        move || settings.with(|settings| settings.chat.show_timestamps)
    });
    let images = state.pictures;
    let points_icon = room.points_icon(images);
    // The window's own clock ticks every 30 s, too seldom to count down by.
    let now = RwSignal::new_local(crate::format::now_ms());
    let clock = set_interval(Duration::from_secs(1), move || {
        now.set(crate::format::now_ms());
    });
    let _clock = StoredValue::new_local(clock);
    // A reply, an open thread, a chosen outcome and a poll choice each name something in one
    // room.
    let user_card = state.user_card;
    let room_effect = RenderEffect::new({
        let wall = wall.clone();
        move |_previous: Option<()>| {
            let active = active.get();
            if wall.dock_room.replace(active) != active {
                wall.reply_draft.set(None);
                wall.open_thread.set(None);
                wall.bet_outcome.set(None);
                wall.poll_pick.set(None);
                wall.rewards.close();
                wall.emote_picker.set(false);
                wall.tray.leave();
            }
        }
    });
    let _room_effect = StoredValue::new_local(room_effect);
    let status = Signal::derive_local(move || room.with(|room| room.status.clone()));
    let card_state = state.clone();
    let card_view = view.clone();
    let thread_state = state.clone();
    let thread_view = view.clone();
    let list_state = state.clone();
    let list_view = view.clone();
    let composer_state = state.clone();
    let composer_view = view.clone();
    let hover = Hover::new();
    provide_local_context(hover);
    let dock = NodeRef::new();
    let rewards_state = state.clone();
    let rewards_view = view.clone();
    let rewards_open = wall.rewards.open;
    let chat_following = wall.chat_following;
    let chat_away = wall.chat_away;
    let items = room.items(prefs, account_id);
    let list_of = Signal::derive_local(move || room.with(|room| room.channel));

    view! {
        column(class = "chat-body", node_ref = dock) {
            ChatHighlights(state = card_state, view = card_view, room = room, account_id = account_id, now = now)
            UserCardPanel(state = state.clone(), view = view.clone(), channel = active)
            // The card takes its place while it is open.
            if move || wall.open_thread.get().is_some() && user_card.whom.with(Option::is_none) {
                ChatThreadPanel(
                    state = thread_state.clone(),
                    view = thread_view.clone(),
                    room = room,
                    items = items,
                    show_ts = show_ts
                )
            }
            box(class = "chat-scroll") {
            ChatList(
                items = items,
                id = ChatItem::id,
                version = ChatItem::clone,
                row = move |item: ChatItem| view! {
                    ChatItemView(
                        state = list_state.clone(),
                        view = list_view.clone(),
                        item = item,
                        images = images,
                        show_ts = show_ts,
                        points_icon = points_icon
                    )
                },
                of = list_of,
                following = chat_following,
                away = chat_away
            ) {
                if move || status.get().is_none() {
                    text(class = "chat-empty") {"Joining chat…"}
                }
                if move || matches!(status.get(), Some(ChatRoomStatus::Failed(_))) {
                    text(class = "chat-empty") {{move || match status.get() {
                        Some(ChatRoomStatus::Failed(reason)) => format!("Chat unavailable: {reason}"),
                        _ => String::new(),
                    }}}
                }
                if move || room.rows(<[_]>::is_empty) == Some(true)
                    && status.get() == Some(ChatRoomStatus::Joined)
                {
                    text(class = "chat-empty") {"No messages yet. Say hello."}
                }
            }
            control(
                class = "chat-newest",
                class:hidden = move || !chat_away.get(),
                tabindex = Focus::Sequential,
                on:click = move |_| chat_following.set(true)
            ) {"Chat paused. Go to newest"}
            }
            if move || rewards_open.get() {
                RewardsPanel(state = rewards_state.clone(), view = rewards_view.clone(), room = room)
            }
            ChatComposer(state = composer_state, view = composer_view, room = room, active = active, now = now)
            HoverCard(state = state, hover = hover, dock = dock)
        }
    }
}

/// The account's Bits, the channel points of the room in the dock, which open
/// its rewards, the drops, and the bonus chest while one is open. The chest
/// always keeps its size; what does not fit beside it is left out from the end.
#[component]
#[allow(clippy::needless_pass_by_value)]
pub(super) fn ChatPoints(state: UiState, view: ViewState, room: ActiveRoom) -> impl IntoView {
    let channels = state.channels;
    let config = state.config;
    let images = state.pictures;
    let points = Signal::derive_local(move || {
        let id = room.active.get()?;
        find_channel(channels, id).and_then(|row| row.with(|channel| channel.points))
    });
    let balance = Signal::derive_local(move || points.get().and_then(|points| points.balance));
    let streak = Signal::derive_local(move || {
        points
            .get()
            .and_then(|points| points.streak_value)
            .filter(|days| *days > 0)
    });
    let icon = room.points_icon(images);
    let claimable = Signal::derive_local(move || {
        if !config.with(|config| config.watchpoints_active) {
            return None;
        }
        channels.get().iter().find_map(|row| {
            row.with(|channel| {
                channel
                    .points
                    .is_some_and(|points| points.claim_available)
                    .then_some(channel.id)
            })
        })
    });
    let intents = Rc::clone(&view.intents);
    let claim = UnsyncCallback::new(move |()| {
        if let Some(channel) = claimable.get_untracked() {
            intents.send(Request::ClaimPoints { channel });
        }
    });
    let rewards = view.wall.rewards;
    let emote_picker = view.wall.emote_picker;
    let bits = state.bits;
    let drops = state.drops;
    let ready = Signal::derive_local(move || {
        drops.with(|drops| drops.as_deref().map_or(0, drops::ready_count))
    });
    let mode = view.mode;
    let rail_tab = view.rail_tab;
    let bits_label = move || format!("{} Bits", format_balance(bits.get().unwrap_or_default()));
    let points_label = move || {
        let balance = balance.get().map_or_else(String::new, format_balance);
        if points.get().is_some_and(|points| points.credited) {
            format!("{balance} channel points, earning now")
        } else {
            format!("{balance} channel points")
        }
    };
    let drops_label = move || match ready.get() {
        0 => "Drops".to_owned(),
        1 => "1 drop ready to claim".to_owned(),
        ready => format!("{ready} drops ready to claim"),
    };
    let streak_label = move || format!("Watch streak: {}", streak.get().unwrap_or_default());

    view! {
        row(class = "points-bar") {
            if move || bits.get().is_some() {
                Tooltip {
                    TooltipTrigger {
                        row(class = "pb-item", a11y:label = bits_label) {
                            vector(class = "pb-bits-icon", prop:svg = ICON_BITS)
                            text(class = "pb-balance") {{move || short_balance(bits.get().unwrap_or_default())}}
                        }
                    }
                    TooltipContent {{bits_label}}
                }
            }
            if move || balance.get().is_some() {
                Tooltip {
                    TooltipTrigger {
                        control(
                            class = "pb-item pb-open",
                            class:open = move || rewards.open.get(),
                            tabindex = Focus::Sequential,
                            a11y:label = move || format!("{}, show rewards", points_label()),
                            on:click = move |_| if rewards.open.get_untracked() {
                                rewards.close();
                            } else {
                                emote_picker.set(false);
                                rewards.open.set(true);
                            }
                        ) {
                            image(
                                class = "pb-icon",
                                class:hidden = move || icon.get().is_none(),
                                src = move || icon.get()
                            )
                            vector(
                                class = "pb-points",
                                class:hidden = move || icon.get().is_some(),
                                prop:svg = ICON_POINTS
                            )
                            text(class = "pb-balance") {{move || balance.get().map_or_else(String::new, short_balance)}}
                        }
                    }
                    TooltipContent {{points_label}}
                }
            }
            if move || drops.with(|drops| drops.is_some()) {
                Tooltip {
                    TooltipTrigger {
                        control(
                            class = "pb-item pb-open",
                            tabindex = Focus::Sequential,
                            a11y:label = move || format!("{}, open them on Home", drops_label()),
                            on:click = move |_| {
                                rail_tab.set(RailTab::Drops);
                                mode.set(Mode::Home);
                            }
                        ) {
                            vector(class = "pb-points", prop:svg = ICON_GIFT)
                            if move || ready.get() > 0 {
                                text(class = "pb-balance") {{move || ready.get().to_string()}}
                            }
                        }
                    }
                    TooltipContent {{drops_label}}
                }
            }
            if move || streak.get().is_some() {
                Tooltip {
                    TooltipTrigger {
                        row(class = "pb-item", a11y:label = streak_label) {
                            text(class = "pb-streak") {{move || format!("🔥 {}", streak.get().unwrap_or_default())}}
                        }
                    }
                    TooltipContent {{streak_label}}
                }
            }
        }
        if move || claimable.get().is_some() {
            Tooltip {
                TooltipTrigger {
                    control(
                        class = "pb-claim",
                        tabindex = Focus::Sequential,
                        a11y:label = "Claim bonus points",
                        on:click = move |_| claim.run(())
                    ) {
                        vector(class = "icon", prop:svg = ICON_CHEST)
                    }
                }
                TooltipContent {"Claim bonus points"}
            }
        }
    }
}

#[component]
#[allow(clippy::needless_pass_by_value, clippy::redundant_clone)]
fn ChatThreadPanel(
    state: UiState,
    view: ViewState,
    room: ActiveRoom,
    /// The rows of the whole chat.
    items: Memo<Vec<ChatItem>>,
    show_ts: Signal<bool, LocalStorage>,
) -> impl IntoView {
    let open_thread = view.wall.open_thread;
    let intents = Rc::clone(&view.intents);
    let followed = Signal::derive_local(move || {
        open_thread.with(|root| {
            root.as_ref()
                .and_then(|root| room.with(|room| room.followed.contains(root)))
                .unwrap_or_default()
        })
    });
    let images = state.pictures;
    let thread = move || {
        let Some(first) = open_thread.get() else {
            return Vec::new();
        };
        items.with(|items| {
            let in_thread = items.iter().filter(|item| item.is_in_thread(&first));
            in_thread.cloned().collect()
        })
    };
    let points_icon = room.points_icon(images);
    let row_state = state.clone();
    let row_view = view.clone();

    view! {
        column(class = "chat-thread") {
            row(class = "thread-head") {
                text(class = "card-title") {"Thread"}
                spacer()
                control(
                    class = "card-btn thread-follow",
                    class:on = move || followed.get(),
                    tabindex = Focus::Sequential,
                    a11y:label = "Notify me of new replies",
                    on:click = move |_| {
                        if let (Some(channel), Some(root)) =
                            (room.active.get_untracked(), open_thread.get_untracked())
                        {
                            intents.send(Request::ChatFollowThread {
                                channel,
                                root,
                                follow: !followed.get_untracked(),
                            });
                        }
                    }
                ) {
                    vector(class = "icon", prop:svg = ICON_FOLLOW)
                    text {{move || if followed.get() { "Following" } else { "Follow" }}}
                }
                control(
                    class = "card-btn",
                    tabindex = Focus::Sequential,
                    a11y:label = "Close thread",
                    on:click = move |_| open_thread.set(None)
                ) {"Close"}
            }
            ScrollArea(class = "thread-scroll") {
                column(class = "chat-msg-list") {
                    for item in thread, key = ChatItem::clone {
                        ChatItemView(
                            state = row_state.clone(),
                            view = row_view.clone(),
                            item = item.clone(),
                            images = images,
                            show_ts = show_ts,
                            points_icon = points_icon
                        )
                    }
                }
            }
        }
    }
}

/// How many rows in `recent` came after the newest one seen. The ring drops
/// its oldest, so that one may be gone; then its time decides.
pub(super) fn unread_since(
    recent: &ChatRows,
    seen: Option<&(ChatRowId, i64)>,
    hide_blocked: bool,
) -> u32 {
    let counts = |row: &&Shared<ChatRow>| !(hide_blocked && by_blocked(row));
    let new = match seen {
        None => recent.iter().filter(counts).count(),
        Some((id, at)) => recent.iter().rposition(|row| row.id() == *id).map_or_else(
            || {
                let newer = recent.iter().filter(|row| row.at_ms() > *at);
                newer.filter(counts).count()
            },
            |position| recent[position + 1..].iter().filter(counts).count(),
        ),
    };
    u32::try_from(new).unwrap_or(u32::MAX)
}

/// Comma-grouped points balance: `12,340`.
pub(super) fn format_balance(amount: u64) -> String {
    let digits = amount.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (index, digit) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            out.push(',');
        }
        out.push(digit);
    }
    out
}

/// A balance short enough for the row under the message box: exact below
/// 10,000, then `62K` and `1.2M`. Rounds down, so it never shows more than
/// the account has.
fn short_balance(amount: u64) -> String {
    let (unit, suffix) = match amount {
        0..10_000 => return format_balance(amount),
        10_000..1_000_000 => return format!("{}K", amount / 1_000),
        1_000_000..1_000_000_000 => (1_000_000, 'M'),
        _ => (1_000_000_000, 'B'),
    };
    format!("{}.{}{suffix}", amount / unit, amount % unit / (unit / 10))
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroU64;

    use siphon_shared::riffle::ChatKind;
    use siphon_shared::riffle::ChatMessageView;
    use siphon_shared::riffle::ChatUserView;
    use siphon_shared::riffle::Delivery;

    use super::*;

    #[test]
    fn a_big_balance_is_shortened_and_never_rounded_up() {
        for (amount, short) in [
            (0, "0"),
            (9_999, "9,999"),
            (10_000, "10K"),
            (62_936, "62K"),
            (999_999, "999K"),
            (1_299_999, "1.2M"),
            (2_000_000_000, "2.0B"),
        ] {
            assert_eq!(short_balance(amount), short);
        }
    }

    #[test]
    fn unread_messages_are_counted_in_a_full_ring() {
        let ring = |ids: std::ops::Range<i64>| -> Vec<Shared<ChatRow>> {
            let row = |id| Shared::new(ChatRow::Message(message(id)));
            ids.map(row).collect()
        };
        assert_eq!(unread_since(&ring(0..3), None, true), 3);
        // Two more arrived and the two oldest left: the length did not change.
        let seen = (ChatRowId::Message(message(199).id), 199);
        assert_eq!(unread_since(&ring(2..202), Some(&seen), true), 2);
        assert_eq!(unread_since(&ring(0..200), Some(&seen), true), 0);
        // The message last seen has left the ring.
        let seen = (ChatRowId::Message(MessageId::Local(1)), 150);
        assert_eq!(unread_since(&ring(0..200), Some(&seen), true), 49);
    }

    fn message(sent_at_ms: i64) -> ChatMessageView {
        ChatMessageView {
            channel: 1,
            id: MessageId::Twitch(sent_at_ms.unsigned_abs().into()),
            sender: ChatUserView {
                seven_tv: None,
                id: NonZeroU64::new(1),
                login: "alice".to_owned(),
                display_name: "Alice".to_owned(),
                color: None,
                badges: Vec::new(),
                blocked: false,
            },
            sent_at_ms,
            kind: ChatKind::Normal,
            text: String::new(),
            segments: Vec::new(),
            reply: None,
            bits: None,
            first_msg: false,
            deleted: false,
            delivery: Delivery::Sent,
            source: None,
            mention: false,
        }
    }
}
