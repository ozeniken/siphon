//! One row of a chat.

use std::collections::HashSet;
use std::rc::Rc;

use siphon_shared::riffle::AutomaticReward;
use siphon_shared::riffle::ChatBadge;
use siphon_shared::riffle::ChatKind;
use siphon_shared::riffle::ChatMessageView;
use siphon_shared::riffle::ChatRow;
use siphon_shared::riffle::ChatRowId;
use siphon_shared::riffle::ChatUserView;
use siphon_shared::riffle::Delivery;
use siphon_shared::riffle::MessageId;
use siphon_shared::riffle::ModerationAction;
use siphon_shared::riffle::Request;
use siphon_shared::riffle::RewardId;
use siphon_shared::settings::ChatClientPrefs;
use zgui::prelude::*;
use zgui::reactive::LocalStorage;
use zgui::reactive::RwSignal;
use zgui::reactive::Signal;
use zgui::reactive::StoredValue;
use zgui_ui::prelude::*;

use super::ViewState;
use super::chat::ChatReplyDraft;
use super::chat::format_balance;
use super::chat_rows::Shown;
use super::chat_rows::shown;
use super::chat_text::ChatSegmentsProps;
use super::chat_text::Names;
use super::colors::sender_css_color;
use super::hover::Hover;
use super::hover::Named;
use super::icons::ICON_COPY;
use super::icons::ICON_GIFT;
use super::icons::ICON_PIN;
use super::icons::ICON_PIN_FILLED;
use super::icons::ICON_POINTS;
use super::icons::ICON_REPLY;
use super::icons::ICON_THREAD;
use super::rewards::effect_class;
use super::truncate;
use crate::chat_rooms::ChatRows;
use crate::pictures::Pictures;
use crate::riffle::UiState;
use crate::shared::Shared;
use crate::user_card::Whom;

/// Why a chat row stands out.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum Highlight {
    /// It names the signed-in account, or answers it.
    Mention,
    Announcement,
    Event,
    /// It was paid for with channel points.
    Points,
    /// The chatter's first message here.
    First,
}

/// One chat row to draw, and what the rows around it and the room make of it.
/// Two are equal when nothing about how they are drawn differs.
#[derive(Clone, PartialEq, Eq, Hash)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "four independent facts about one row"
)]
pub(super) struct ChatItem {
    row: Shared<ChatRow>,
    /// How many timeouts it stands for.
    times: u32,
    has_thread: bool,
    can_pin: bool,
    is_pinned: bool,
    highlight: Option<Highlight>,
    /// It answers somebody whose words are hidden.
    reply_blocked: bool,
}

/// What a room says about pinning its messages.
#[derive(Clone, Default, PartialEq, Eq)]
pub(super) struct Pinning {
    pub(super) allowed: bool,
    /// The message that is pinned.
    pub(super) pinned: Option<MessageId>,
}

/// What a badge reads as until its picture arrives, or `None` for a set that
/// shows nothing until then.
fn badge_chip(set: &str) -> Option<&'static str> {
    match set {
        "broadcaster" => Some("BC"),
        "moderator" => Some("MOD"),
        "vip" => Some("VIP"),
        "subscriber" => Some("SUB"),
        "founder" => Some("FND"),
        "premium" => Some("PRM"),
        "partner" => Some("PTR"),
        "bits" => Some("BITS"),
        "turbo" => Some("TURBO"),
        "bot-badge" => Some("BOT"),
        _ => None,
    }
}

/// What a badge is called: Twitch's title, or the name of its set until that is
/// known.
pub(super) fn badge_name(badge: &ChatBadge) -> String {
    badge
        .title
        .clone()
        .unwrap_or_else(|| badge.set.replace(['-', '_'], " "))
}

pub(super) fn highlight(msg: &ChatMessageView) -> Option<Highlight> {
    if msg.mention {
        return Some(Highlight::Mention);
    }
    match msg.kind {
        ChatKind::Announcement { .. } => Some(Highlight::Announcement),
        ChatKind::Gift { .. } => Some(Highlight::Event),
        ChatKind::Notice(_) if msg.sender.id.is_some() => Some(Highlight::Event),
        ChatKind::Notice(_) | ChatKind::EmoteChange { .. } => None,
        ChatKind::Redeemed { .. } => Some(Highlight::Points),
        ChatKind::Normal | ChatKind::Action | ChatKind::GiantEmote | ChatKind::Effect { .. } => {
            msg.first_msg.then_some(Highlight::First)
        }
    }
}

/// The rows of a chat to draw, with what each needs to know of the others.
pub(super) fn chat_items(
    rows: &ChatRows,
    pinning: &Pinning,
    prefs: ChatClientPrefs,
    account_id: Option<u64>,
) -> Vec<ChatItem> {
    let answered: HashSet<&MessageId> = rows
        .iter()
        .filter_map(|row| row.message()?.reply.as_ref())
        .flat_map(|reply| std::iter::once(&reply.parent_id).chain(&reply.thread_root_id))
        .collect();
    shown(rows, prefs, account_id)
        .into_iter()
        .map(|Shown { at, times }| {
            let row = rows[at].clone();
            let msg = rows[at].message();
            let reply = msg.and_then(|msg| msg.reply.as_ref());
            ChatItem {
                row,
                times,
                has_thread: msg
                    .is_some_and(|msg| msg.reply.is_some() || answered.contains(&msg.id)),
                can_pin: pinning.allowed
                    && msg.is_some_and(|msg| !msg.id.is_local() && !msg.deleted),
                is_pinned: msg.is_some_and(|msg| pinning.pinned.as_ref() == Some(&msg.id)),
                highlight: msg.and_then(highlight),
                reply_blocked: prefs.hide_blocked
                    && reply.is_some_and(|reply| reply.sender_blocked),
            }
        })
        .collect()
}

impl ChatItem {
    /// A message without the chat around it.
    pub(super) fn alone(row: Shared<ChatRow>, hide_blocked: bool) -> Self {
        let msg = row.message();
        let reply = msg.and_then(|msg| msg.reply.as_ref());
        Self {
            times: 1,
            has_thread: false,
            can_pin: false,
            is_pinned: false,
            highlight: msg.and_then(highlight),
            reply_blocked: hide_blocked && reply.is_some_and(|reply| reply.sender_blocked),
            row,
        }
    }

    /// The row it is, also after it changed.
    pub(super) fn id(&self) -> ChatRowId {
        self.row.id()
    }

    /// Whether it is in the thread that starts with `root`.
    pub(super) fn is_in_thread(&self, root: &MessageId) -> bool {
        self.row.message().is_some_and(|msg| {
            msg.id == *root
                || msg.reply.as_ref().is_some_and(|reply| {
                    reply.parent_id == *root || reply.thread_root_id.as_ref() == Some(root)
                })
        })
    }
}

/// What a moderator did, as a sentence.
fn moderation_text(action: &ModerationAction) -> String {
    let (user, seconds) = match action {
        ModerationAction::Clear => return "Chat was cleared by a moderator.".to_owned(),
        ModerationAction::Ban(user) => return format!("{} was banned.", user.display_name),
        ModerationAction::Timeout { user, seconds } => (user, seconds.get()),
    };
    let parts: Vec<String> = [
        (seconds / 86_400, "day"),
        (seconds / 3600 % 24, "hour"),
        (seconds / 60 % 60, "minute"),
        (seconds % 60, "second"),
    ]
    .into_iter()
    .filter(|(count, _)| *count > 0)
    .map(|(count, unit)| format!("{count} {unit}{}", if count == 1 { "" } else { "s" }))
    .collect();
    format!(
        "{} was timed out for {}.",
        user.display_name,
        parts.join(" ")
    )
}

/// What was redeemed, and its price with the icon of the channel's points.
#[component]
#[allow(clippy::needless_pass_by_value)]
fn RedeemedLabel(
    label: (String, Option<u64>),
    icon: Signal<Option<String>, LocalStorage>,
) -> impl IntoView {
    let (text, cost) = label;
    view! {
        text(class = "chat-redeemed") {{text}}
        if move || cost.is_some() {
            if move || icon.get().is_some() {
                image(class = "redeemed-icon", src = move || icon.get())
            } else {
                vector(class = "redeemed-icon", prop:svg = ICON_POINTS)
            }
            text(class = "redeemed-cost") {{cost.map_or_else(String::new, format_balance)}}
        }
    }
}

/// A chatter's name, in their color and 7TV paint, behind their 7TV badge.
#[component]
#[allow(clippy::needless_pass_by_value)]
pub(super) fn ChatSender(
    state: UiState,
    sender: ChatUserView,
    /// Whose card a click opens.
    opens: Option<Whom>,
    images: Pictures,
) -> impl IntoView {
    let card = state.user_card;
    let clickable = opens.is_some();
    let settings = state.settings;
    let color = Some(sender_css_color(sender.color, &sender.login));
    let name = sender.display_name;
    let style = sender.seven_tv.unwrap_or_default();
    let seven_tv_badge = style.badge;
    let seven_tv_title = style
        .badge_title
        .clone()
        .unwrap_or_else(|| "7TV badge".to_owned());
    // Plain closures: a signal made per row can be read after its row is gone.
    let show_badges = move || settings.with(|s| s.chat.seven_tv_badges);
    let paint_value = style.paint.clone();
    let paint = move || {
        settings
            .with(|s| s.chat.seven_tv_paints)
            .then(|| paint_value.clone())
            .flatten()
    };
    let picture_id = style.image;
    let picture = move || {
        settings
            .with(|s| s.chat.seven_tv_paints)
            .then(|| picture_id.and_then(|id| images.path(id)))
            .flatten()
    };
    let painted = {
        let paint = paint.clone();
        move || paint().is_some() || picture().is_some()
    };
    let shadow_value = style.shadow;
    let shadow = {
        let painted = painted.clone();
        move || painted().then(|| shadow_value.clone()).flatten()
    };
    view! {
        if move || seven_tv_badge.is_some() && show_badges() {
            ChatBadgeView(picture = seven_tv_badge, label = String::new(), name = seven_tv_title.clone(), round = false, images = images)
        }
        text(
            class = "chat-sender",
            class:opens = move || clickable,
            class:painted = painted,
            attr:text-fill-src = picture,
            style:color = move || color.clone(),
            style:background-image = paint,
            style:text-shadow = shadow,
            on:click = move |_| if let Some(whom) = &opens {
                card.open(whom.clone());
            }
        ) {{name}}
    }
}

/// What is said under a message sent from here that Twitch does not show.
const fn undelivered(delivery: Delivery) -> Option<&'static str> {
    match delivery {
        Delivery::Sent => None,
        Delivery::Held => Some("Held by AutoMod"),
        Delivery::Refused => Some("Not sent"),
        Delivery::Unconfirmed => Some("May not have been sent"),
    }
}

/// The button that copies a chat row.
/// The height of a message's buttons, in CSS pixels (`.chat-msg-actions`).
const ACTIONS_HEIGHT: f32 = 28.0;

/// Whether the list leaves no room for a message's buttons above it. Asked when
/// the pointer comes onto the message.
#[derive(Clone, Copy)]
struct ActionsPlace {
    list: Option<ScrollAreaContext>,
    message: NodeRef,
    below: RwSignal<bool, LocalStorage>,
}

impl ActionsPlace {
    fn new() -> Self {
        Self {
            list: ScrollAreaContext::current(),
            message: NodeRef::new(),
            below: RwSignal::new_local(false),
        }
    }

    fn update(self) {
        let top = |node: NodeRef| node.window_bounds().map(|bounds| bounds.origin.y.0);
        if let Some(list) = self.list
            && let (Some(list_top), Some(top)) = (top(list.viewport()), top(self.message))
        {
            let room = (top - list_top) / self.message.scale().max(1.0);
            self.below.set(room < ACTIONS_HEIGHT);
        }
    }
}

fn copy_action(copied: String) -> impl IntoView {
    let clipboard = use_clipboard();
    view! {
        control(
            class = "msg-action",
            tabindex = Focus::Sequential,
            a11y:label = "Copy message",
            on:click = move |_| clipboard.set_text(ClipboardKind::Standard, copied.clone())
        ) {
            vector(class = "icon", prop:svg = ICON_COPY)
        }
    }
}

#[component]
#[allow(clippy::needless_pass_by_value)]
pub(super) fn ChatItemView(
    state: UiState,
    view: ViewState,
    item: ChatItem,
    images: Pictures,
    show_ts: Signal<bool, LocalStorage>,
    /// The picture of the channel's points, if they have their own.
    points_icon: Signal<Option<String>, LocalStorage>,
) -> impl IntoView {
    let place = ActionsPlace::new();
    view! {
        { match (*item.row).clone() {
            ChatRow::Message(msg) => AnyView::new(view! {
                ChatMessageRow(state = state, view = view, item = item, msg = msg, images = images, show_ts = show_ts, points_icon = points_icon)
            }),
            ChatRow::Moderation(row) => {
                let mut text = moderation_text(&row.action);
                if item.times > 1 {
                    text = format!("{text} ({} times)", item.times);
                }
                let copied = text.clone();
                AnyView::new(view! {
                    column(class = "chat-msg", node_ref = place.message, on:pointer_enter = move |_| place.update()) {
                        row(class = "chat-notice") {
                            if move || show_ts.get() {
                                text(class = "chat-time") {{crate::format::clock(row.at_ms)}}
                            }
                            text(class = "chat-notice-text") {{text}}
                        }
                        row(class = "chat-msg-actions", class:below = move || place.below.get()) {
                            {copy_action(copied)}
                        }
                    }
                })
            }
            ChatRow::Redemption(row) => {
                let redeemed = format!("redeemed {}", row.title);
                let copied = format!("{} {redeemed} · {}", row.user.display_name, row.cost);
                AnyView::new(view! {
                    column(class = "chat-msg hl-points", node_ref = place.message, on:pointer_enter = move |_| place.update()) {
                        row(class = "chat-msg-line") {
                            if move || show_ts.get() {
                                text(class = "chat-time") {{crate::format::clock(row.at_ms)}}
                            }
                            ChatSender(state = state, opens = Some(Whom::sender(row.channel, &row.user)), sender = row.user, images = images)
                            RedeemedLabel(label = (redeemed, Some(row.cost)), icon = points_icon)
                        }
                        row(class = "chat-msg-actions", class:below = move || place.below.get()) {
                            {copy_action(copied)}
                        }
                    }
                })
            }
        } }
    }
}

/// One emote falling over an Emote Party message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FallingEmote {
    index: u32,
    image: u128,
    /// Where it falls, in percent of the width.
    left: u32,
    delay_ms: u32,
}

/// How many emotes fall over an Emote Party message.
const PARTY_EMOTES: u32 = 12;

/// The emotes of a party message spread over its width, in no visible order.
fn falling_emotes(images: &[u128]) -> Vec<FallingEmote> {
    (0..PARTY_EMOTES)
        .zip(images.iter().cycle())
        .map(|(index, image)| FallingEmote {
            index,
            image: *image,
            left: index * 100 / PARTY_EMOTES,
            // 7 shares no factor with 12, so neighbours start far apart.
            delay_ms: (index * 7 % PARTY_EMOTES) * 250,
        })
        .collect()
}

#[component]
#[allow(clippy::needless_pass_by_value, clippy::redundant_clone)]
fn ChatMessageRow(
    state: UiState,
    view: ViewState,
    item: ChatItem,
    msg: ChatMessageView,
    images: Pictures,
    show_ts: Signal<bool, LocalStorage>,
    /// The picture of the channel's points, if they have their own.
    points_icon: Signal<Option<String>, LocalStorage>,
) -> impl IntoView {
    let place = ActionsPlace::new();
    let reply_draft = view.wall.reply_draft;
    let open_thread = view.wall.open_thread;
    let intents = Rc::clone(&view.intents);
    let deleted = msg.deleted;
    let undelivered = undelivered(msg.delivery);
    let is_undelivered = undelivered.is_some();
    let held = msg.delivery == Delivery::Held;
    let is_local = msg.id.is_local();
    // The line above the message: what happened, in Twitch's words.
    let (headline, accent) = match &msg.kind {
        ChatKind::Announcement { color } => {
            (Some("Announcement".to_owned()), Some(color.to_string()))
        }
        ChatKind::Notice(text) | ChatKind::Gift { text, .. } => (Some(text.clone()), None),
        _ => (None, None),
    };
    // A notice with nothing attached is its headline alone.
    let has_message = headline.is_none() || !msg.text.is_empty();
    // A message that can only be read: there is no longer one to answer or pin,
    // or Twitch has not named it yet.
    let nameless = msg.sender.id.is_none();
    let fixed = deleted || is_local || !has_message || nameless;
    let has_text = has_message || headline.is_some();
    let copied = if has_message {
        msg.text.clone()
    } else {
        headline.clone().unwrap_or_default()
    };
    let is_action = msg.kind == ChatKind::Action;
    let gift = match &msg.kind {
        ChatKind::Gift { text, recipient } => Some(GiftText::new(
            text,
            &msg.sender.display_name,
            recipient.as_ref().map(|person| &*person.display_name),
        )),
        _ => None,
    };
    let is_gift = gift.is_some();
    let emotes_changed = match &msg.kind {
        ChatKind::EmoteChange { provider, added } => {
            let change = if *added { "added:" } else { "removed:" };
            Some(format!("{} emote {change}", provider.name()))
        }
        _ => None,
    };
    let changes_emotes = emotes_changed.is_some();
    // A message sent with a reward has that on a line above it.
    let redeemed_with = match &msg.kind {
        ChatKind::Redeemed { title, cost, .. } => Some((
            format!("Redeemed {}", title.as_deref().unwrap_or("a reward")),
            *cost,
        )),
        _ => None,
    };
    let is_redeemed_with = redeemed_with.is_some();
    let is_highlighted = matches!(
        msg.kind,
        ChatKind::Redeemed {
            reward: RewardId::Automatic(AutomaticReward::HighlightMessage),
            ..
        }
    );
    let (effect, falling) = match &msg.kind {
        ChatKind::Effect { effect, falling } => (effect_class(*effect), falling.clone()),
        _ => ("", Vec::new()),
    };
    let falls = !falling.is_empty();
    let falling = StoredValue::new_local(falling_emotes(&falling));
    let sender = msg.sender.clone();
    let channel = msg.channel;
    let names = Some(Names {
        channel,
        card: state.user_card,
    });
    let badges = msg.sender.badges.clone();
    let segments = msg.segments.clone();
    let segments_sig = Signal::derive_local(move || segments.clone());
    let bits = msg.bits;
    let sent = msg.sent_at_ms;
    let source = msg.source.clone();
    let from_elsewhere = source.is_some();
    let source = source.unwrap_or_default();
    // Its first letter stands in until the picture arrives.
    let source_label: String = source.display_name.chars().take(1).collect();
    let reply_text = msg.reply.as_ref().map(|reply| {
        if item.reply_blocked {
            return "Replying to somebody you blocked".to_owned();
        }
        format!(
            "Replying to @{}: {}",
            reply.sender_display_name,
            truncate(&reply.body, 64)
        )
    });
    // A badge draws its picture, or its text chip until that arrives.
    let chips: Vec<(usize, Option<u128>, String, String)> = badges
        .iter()
        .filter_map(|badge| {
            let label = badge_chip(&badge.set);
            (label.is_some() || badge.image.is_some()).then(|| {
                (
                    badge.image,
                    label.unwrap_or_default().to_owned(),
                    badge_name(badge),
                )
            })
        })
        .enumerate()
        .map(|(index, (image, label, name))| (index, image, label, name))
        .collect();
    let reply_cond = reply_text.clone();
    let headline_cond = headline.is_some();
    let thread_root = msg
        .reply
        .as_ref()
        .and_then(|reply| reply.thread_root_id.clone())
        .unwrap_or_else(|| msg.id.clone());
    view! {
        column(
            class = "chat-msg",
            node_ref = place.message,
            on:pointer_enter = move |_| place.update(),
            class:deleted = move || deleted,
            class:undelivered = move || is_undelivered,
            class:hl-mention = move || item.highlight == Some(Highlight::Mention),
            class:hl-announcement = move || item.highlight == Some(Highlight::Announcement),
            class:hl-event = move || item.highlight == Some(Highlight::Event),
            class:hl-points = move || item.highlight == Some(Highlight::Points),
            class:hl-first = move || item.highlight == Some(Highlight::First),
            style:border-left-color = move || accent.clone(),
            class:action = move || is_action
        ) {
            if move || reply_cond.is_some() {
                box(class = "chat-reply-quote") {
                    text {{reply_text.as_ref().map_or_else(String::new, Clone::clone)}}
                }
            }
            if move || is_gift {
                ChatGift(gift = gift.clone().unwrap_or_default(), sent = sent, show_ts = show_ts)
            }
            if move || headline_cond && !is_gift {
                row(class = "chat-notice") {
                    if move || show_ts.get() && !has_message {
                        text(class = "chat-time") {{crate::format::clock(sent)}}
                    }
                    text(class = "chat-notice-text") {{headline.clone().unwrap_or_default()}}
                }
            }
            if move || is_redeemed_with {
                box(class = "chat-redeemed-line") {
                    RedeemedLabel(label = redeemed_with.clone().unwrap_or_default(), icon = points_icon)
                }
            }
            box(class = format!("chat-effect {effect}"), class:highlighted = move || is_highlighted) {
            if move || falls {
                box(class = "effect-fall") {
                    for emote in move || falling.get_value(), key = |emote: &FallingEmote| emote.index {
                        image(
                            style:left = move || Some(format!("{}%", emote.left)),
                            style:animation-delay = move || Some(format!("{}ms", emote.delay_ms)),
                            src = move || images.path(emote.image)
                        )
                    }
                }
            }
            row(class = "chat-msg-line", class:hidden = move || !has_message) {
                if move || show_ts.get() {
                    text(class = "chat-time") {{crate::format::clock(sent)}}
                }
                if move || from_elsewhere {
                    ChatBadgeView(picture = source.picture, label = source_label.clone(), name = source.display_name.clone(), round = true, images = images)
                }
                for chip in move || chips.clone(), key = |chip: &(usize, Option<u128>, String, String)| chip.0 {
                    ChatBadgeView(picture = chip.1, label = chip.2.clone(), name = chip.3.clone(), round = false, images = images)
                }
                if move || !nameless {
                    ChatSender(state = state.clone(), sender = sender.clone(), opens = Some(Whom::sender(channel, &sender)), images = images)
                }
                text(class = "chat-colon", class:hidden = move || nameless) {":"}
                if move || changes_emotes {
                    text(class = "chat-redeemed") {{emotes_changed.clone().unwrap_or_default()}}
                }
                ChatSegments(segments = segments_sig, images = images, names = names)
                if move || bits.is_some() {
                    text(class = "chat-bits") {{format!("◆{}", bits.unwrap_or(0))}}
                }
            }
            }
            if move || is_undelivered {
                text(class = "chat-undelivered", class:held = move || held) {{undelivered.unwrap_or_default()}}
            }
            if move || has_text {
                row(class = "chat-msg-actions", class:below = move || place.below.get()) {
                    {copy_action(copied.clone())}
                    control(
                        class = "msg-action",
                        class:hidden = move || fixed,
                        tabindex = Focus::Sequential,
                        a11y:label = "Reply",
                        on:click = {
                            let msg = msg.clone();
                            move |_| reply_draft.set(Some(ChatReplyDraft {
                                parent_id: msg.id.clone(),
                                sender_display_name: msg.sender.display_name.clone(),
                                body: msg.text.clone(),
                            }))
                        }
                    ) {
                        vector(class = "icon", prop:svg = ICON_REPLY)
                    }
                    control(
                        class = "msg-action",
                        class:hidden = move || !item.has_thread || fixed,
                        tabindex = Focus::Sequential,
                        a11y:label = "View thread",
                        on:click = {
                            let thread_root = thread_root.clone();
                            move |_| open_thread.set(Some(thread_root.clone()))
                        }
                    ) {
                        vector(class = "icon", prop:svg = ICON_THREAD)
                    }
                    control(
                        class = "msg-action",
                        class:hidden = move || !item.is_pinned || fixed,
                        tabindex = Focus::Sequential,
                        a11y:label = "Unpin",
                        on:click = {
                            let intents = Rc::clone(&intents);
                            let channel = msg.channel;
                            move |_| {
                                intents.send(Request::ChatUnpin { channel });
                            }
                        }
                    ) {
                        vector(class = "icon", prop:svg = ICON_PIN_FILLED)
                    }
                    control(
                        class = "msg-action",
                        class:hidden = move || item.is_pinned || !item.can_pin || fixed,
                        tabindex = Focus::Sequential,
                        a11y:label = "Pin",
                        on:click = {
                            let intents = Rc::clone(&intents);
                            let msg = msg.clone();
                            move |_| {
                                intents.send(Request::ChatPin {
                                    channel: msg.channel,
                                    message_id: msg.id.clone(),
                                    duration_secs: None,
                                });
                            }
                        }
                    ) {
                        vector(class = "icon", prop:svg = ICON_PIN)
                    }
                }
            }
        }
    }
}

/// Twitch's sentence about a gifted sub, cut around the names in it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct GiftText {
    /// Empty when the sentence does not start with it, as for an anonymous
    /// gift.
    giver: String,
    middle: String,
    recipient: String,
    end: String,
    /// The gift as a whole, before the row for each person.
    whole: bool,
}

impl GiftText {
    fn new(text: &str, giver: &str, recipient: Option<&str>) -> Self {
        let (giver, rest) = text
            .strip_prefix(giver)
            .map_or(("", text), |rest| (giver, rest));
        let (middle, name, end) = recipient
            .and_then(|name| {
                let (middle, end) = rest.split_once(&format!(" to {name}"))?;
                Some((format!("{middle} to "), name, end))
            })
            .unwrap_or_else(|| (rest.to_owned(), "", ""));
        Self {
            giver: giver.to_owned(),
            middle,
            recipient: name.to_owned(),
            end: end.to_owned(),
            whole: recipient.is_none(),
        }
    }
}

/// A gifted sub, or the gift to the community that the next rows belong to.
#[component]
#[allow(clippy::needless_pass_by_value)]
fn ChatGift(gift: GiftText, sent: i64, show_ts: Signal<bool, LocalStorage>) -> impl IntoView {
    let whole = gift.whole;
    view! {
        row(class = "chat-gift", class:whole = move || whole) {
            vector(class = "icon gift-icon", prop:svg = ICON_GIFT)
            row(class = "gift-text") {
                if move || show_ts.get() {
                    text(class = "chat-time") {{crate::format::clock(sent)}}
                }
                text(class = "gift-name") {{gift.giver}}
                text {{gift.middle}}
                text(class = "gift-name") {{gift.recipient}}
                text {{gift.end}}
            }
        }
    }
}

#[component]
#[allow(clippy::needless_pass_by_value, clippy::redundant_clone)]
fn ChatBadgeView(
    picture: Option<u128>,
    label: String,
    name: String,
    /// For a channel's profile picture; Twitch's own badges are square.
    round: bool,
    images: Pictures,
) -> impl IntoView {
    let named = Named::badge(picture, name);
    let (enter, leave) = Hover::over(named.clone());
    let (chip_enter, chip_leave) = Hover::over(named);
    let source = move || picture.and_then(|id| images.path(id));
    let loaded = move || picture.is_some_and(|id| images.has(id));
    let unlabelled = label.is_empty();
    view! {
        image(
            class = "chat-badge-image",
            class:round = move || round,
            class:hidden = move || !loaded(),
            src = source,
            on:pointer_enter = enter,
            on:pointer_leave = leave
        )
        text(
            class = "chat-badge",
            class:round = move || round,
            class:hidden = move || unlabelled || loaded(),
            on:pointer_enter = chip_enter,
            on:pointer_leave = chip_leave
        ) {{label}}
    }
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroU64;

    use siphon_shared::riffle::ModeratedUser;

    use super::*;

    #[test]
    fn a_gift_is_cut_around_the_names_in_it() {
        let person = GiftText::new("A gifted a Tier 1 sub to Bee!", "A", Some("Bee"));
        assert_eq!(
            (
                &*person.giver,
                &*person.middle,
                &*person.recipient,
                &*person.end
            ),
            ("A", " gifted a Tier 1 sub to ", "Bee", "!")
        );
        let whole = GiftText::new("A is gifting 5 Tier 1 Subs!", "A", None);
        assert_eq!(
            (&*whole.giver, &*whole.middle),
            ("A", " is gifting 5 Tier 1 Subs!")
        );
        assert!(whole.whole);
        // Neither name is where it is looked for.
        let unknown = GiftText::new(
            "An anonymous user gifted a sub!",
            "AnAnonymousGifter",
            Some("B"),
        );
        assert_eq!(
            (&*unknown.giver, &*unknown.middle),
            ("", "An anonymous user gifted a sub!")
        );
    }

    #[test]
    fn a_timeout_says_how_long() {
        let bob = ModeratedUser {
            id: NonZeroU64::MIN,
            display_name: "x".to_owned(),
            blocked: false,
        };
        let timeout = |seconds: u32| ModerationAction::Timeout {
            user: bob.clone(),
            seconds: seconds.try_into().expect("not zero"),
        };
        assert_eq!(
            moderation_text(&timeout(1800)),
            "x was timed out for 30 minutes."
        );
        assert_eq!(
            moderation_text(&timeout(3601)),
            "x was timed out for 1 hour 1 second."
        );
        assert_eq!(
            moderation_text(&ModerationAction::Ban(bob)),
            "x was banned."
        );
    }
}
