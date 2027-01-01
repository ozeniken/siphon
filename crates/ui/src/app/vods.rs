//! Past broadcasts: the page with everything there is of one channel, and what
//! plays when one is picked, which can be a recording of Siphon's own or what
//! Twitch kept.

use std::num::NonZeroU64;
use std::rc::Rc;

use siphon_shared::places::Places;
use siphon_shared::places::Watched;
use siphon_shared::riffle::ChannelView;
use siphon_shared::riffle::ConnHealth;
use siphon_shared::riffle::QualityRef;
use siphon_shared::riffle::QualityView;
use siphon_shared::riffle::RecordingView;
use siphon_shared::riffle::StreamKey;
use siphon_shared::riffle::VodAccess;
use siphon_shared::riffle::VodDetail;
use siphon_shared::riffle::VodView;
use zgui::prelude::*;
use zgui::reactive::LocalStorage;
use zgui::reactive::Memo;
use zgui::reactive::RenderEffect;
use zgui::reactive::RwSignal;
use zgui::reactive::Signal;
use zgui::reactive::StoredValue;
use zgui::reactive::UnsyncCallback;
use zgui_ui::prelude::*;

use super::HoverCardProps;
use super::ViewState;
use super::channels::AvatarOfProps;
use super::channels::ChannelAvatarProps;
use super::channels::find_channel;
use super::channels::name_signal;
use super::channels::tile_gradient;
use super::chat::ActiveRoom;
use super::chat_items::ChatItem;
use super::chat_items::ChatItemViewProps;
use super::chat_list::ChatListProps;
use super::engine::WatchContext;
use super::hover::Hover;
use super::icons::ICON_CHEVRON_LEFT;
use super::recordings::keep_recordings_listed;
use super::recordings::quality_label;
use super::recordings::recording_facts;
use super::user_card::UserCardPanelProps;
use super::wall::Browse;
use crate::format::format_ago;
use crate::format::format_bytes;
use crate::format::format_count;
use crate::format::format_duration_ms;
use crate::riffle::Jump;
use crate::riffle::JumpStep;
use crate::riffle::UiState;
use crate::riffle::VodList;
use crate::riffle::VodOpening;

/// How many cards the page gets, and how many more with each press.
const PAGE: usize = 24;

/// A past broadcast that plays in place of the wall.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct PastBroadcast {
    pub what: What,
    /// The broadcast milliseconds it has.
    pub start_ms: u64,
    pub end_ms: u64,
    /// When the broadcast's first moment was on air, in milliseconds since the
    /// Unix epoch.
    began_at_ms: i64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum What {
    Recording(Rc<RecordingView>),
    Vod(Rc<VodView>, Rc<VodDetail>),
}

impl PastBroadcast {
    pub(super) fn recording(recording: Rc<RecordingView>) -> Self {
        Self {
            start_ms: recording.start_ms,
            end_ms: recording.end_ms,
            began_at_ms: recording
                .recorded_at_ms
                .saturating_sub_unsigned(recording.start_ms),
            what: What::Recording(recording),
        }
    }

    pub(super) fn vod(vod: Rc<VodView>, detail: Rc<VodDetail>) -> Self {
        Self {
            start_ms: 0,
            end_ms: detail.end_ms,
            began_at_ms: detail.started_at_ms,
            what: What::Vod(vod, detail),
        }
    }

    /// What its lane is opened with. A recording has one quality.
    pub(super) fn key(&self, quality: Option<QualityRef>) -> StreamKey {
        match &self.what {
            What::Recording(recording) => recording.key(),
            What::Vod(vod, _) => vod.key(quality),
        }
    }

    pub(super) fn channel(&self) -> u64 {
        match &self.what {
            What::Recording(recording) => recording.key().channel,
            What::Vod(vod, _) => vod.channel,
        }
    }

    pub(super) fn stream_id(&self) -> NonZeroU64 {
        match &self.what {
            What::Recording(recording) => recording.stream_id,
            What::Vod(vod, _) => vod.stream_id,
        }
    }

    /// Where it starts to play: where it was left, unless that was the end.
    pub(super) fn resumes_at(&self, places: &Places) -> u64 {
        match places.watched(self.stream_id(), self.start_ms, self.end_ms) {
            Some(Watched::Part(after_ms)) => self.start_ms + after_ms,
            Some(Watched::All) | None => self.start_ms,
        }
    }

    /// When a moment of it was on air, in milliseconds since the Unix epoch.
    pub(super) const fn on_air_ms(&self, position_ms: u64) -> i64 {
        self.began_at_ms.saturating_add_unsigned(position_ms)
    }

    /// Where a moment that was on air is in it, or the start of it when it was
    /// earlier.
    pub(super) fn position_ms(&self, at_ms: i64) -> u64 {
        let position_ms = at_ms.saturating_sub(self.began_at_ms);
        u64::try_from(position_ms).map_or(self.start_ms, |position| position.max(self.start_ms))
    }

    /// The qualities to pick between, best first.
    pub(super) fn qualities(&self) -> Vec<QualityView> {
        match &self.what {
            What::Recording(_) => Vec::new(),
            What::Vod(_, detail) => detail.qualities.clone(),
        }
    }

    pub(super) fn audio_only(&self) -> bool {
        matches!(&self.what, What::Vod(_, detail) if detail.audio_only)
    }

    pub(super) const fn is_vod(&self) -> bool {
        matches!(self.what, What::Vod(..))
    }
}

/// How far apart Twitch's start and length of a VOD can be from what was on air.
const VOD_SLACK_MS: i64 = 60_000;

/// The recording that has a moment of a channel.
fn recording_with(recordings: &[RecordingView], channel: u64, at_ms: i64) -> Option<PastBroadcast> {
    recordings
        .iter()
        .filter(|recording| recording.key().channel == channel)
        .map(|recording| PastBroadcast::recording(Rc::new(recording.clone())))
        .find(|past| (past.on_air_ms(past.start_ms)..=past.on_air_ms(past.end_ms)).contains(&at_ms))
}

/// The VOD that has a moment of its channel.
fn vod_with(vods: &[Rc<VodView>], at_ms: i64) -> Option<Rc<VodView>> {
    let vod = vods
        .iter()
        .filter(|vod| vod.started_at_ms <= at_ms.saturating_add(VOD_SLACK_MS))
        .max_by_key(|vod| vod.started_at_ms)?;
    let end_ms = vod
        .length_ms
        .map(|length| vod.started_at_ms.saturating_add_unsigned(length));
    end_ms
        .is_none_or(|end| at_ms <= end.saturating_add(VOD_SLACK_MS))
        .then(|| Rc::clone(vod))
}

/// The jump that this broadcast's VOD was opened for.
pub(super) fn opened_for(
    jump: RwSignal<Option<Jump>, LocalStorage>,
    stream_id: NonZeroU64,
) -> Option<Jump> {
    jump.get_untracked()
        .filter(|jump| jump.step == JumpStep::Opening(stream_id))
}

/// Finds what has the moment somebody wants to see, once the lists are here, and
/// plays it: a recording, or else a VOD.
pub(super) fn follow_jump(
    state: &UiState,
    watch: &Rc<WatchContext>,
    play_vod: UnsyncCallback<Rc<VodView>>,
) -> RenderEffect<()> {
    let watch = Rc::clone(watch);
    let recordings = state.recordings;
    let lists = state.vods.lists;
    let jump = state.vods.jump;
    RenderEffect::new(move |_previous: Option<()>| {
        let Some(wanted) = jump.get().filter(|jump| jump.step == JumpStep::Looking) else {
            return;
        };
        let Jump { channel, at_ms, .. } = wanted;
        let known = recordings.get();
        let recorded = known
            .as_ref()
            .and_then(|list| recording_with(list, channel, at_ms));
        if let Some(past) = recorded {
            jump.set(None);
            let from_ms = past.position_ms(at_ms);
            watch.play(past, Some(from_ms));
            return;
        }
        let Some(list) = lists.with(|lists| lists.get(&channel).cloned()) else {
            return;
        };
        if known.is_none() || list.loading {
            return;
        }
        let vod = vod_with(list.vods.as_ref().map_or(&[][..], |vods| vods), at_ms);
        let step = vod.as_ref().map_or_else(
            || {
                let nothing = || "No recording or VOD has this moment.".to_owned();
                JumpStep::Failed(list.failure.unwrap_or_else(nothing))
            },
            |vod| JumpStep::Opening(vod.stream_id),
        );
        jump.set(Some(Jump { step, ..wanted }));
        if let Some(vod) = vod {
            play_vod.run(vod);
        }
    })
}

/// When a VOD was on air, how long it is, how often it was watched and its game.
pub(super) fn vod_facts(vod: &VodView, now_ms: i64) -> String {
    let views = vod.views.map(|views| {
        format!(
            "{} views",
            format_count(views.try_into().unwrap_or(u32::MAX))
        )
    });
    [
        Some(format_ago(vod.started_at_ms, now_ms)),
        vod.length_ms.map(format_duration_ms),
        views,
        vod.game.clone().filter(|game| !game.is_empty()),
    ]
    .into_iter()
    .flatten()
    .collect::<Vec<_>>()
    .join(" · ")
}

/// One card of the page.
#[derive(Clone, PartialEq, Eq, Hash)]
enum Card {
    Vod(Rc<VodView>),
    Recording(Rc<RecordingView>),
}

impl Card {
    fn at_ms(&self) -> i64 {
        match self {
            Self::Vod(vod) => vod.started_at_ms,
            Self::Recording(recording) => recording
                .recorded_at_ms
                .saturating_sub_unsigned(recording.start_ms),
        }
    }

    fn stream_id(&self) -> NonZeroU64 {
        match self {
            Self::Vod(vod) => vod.stream_id,
            Self::Recording(recording) => recording.stream_id,
        }
    }

    fn title(&self) -> String {
        let title = match self {
            Self::Vod(vod) => vod.title.trim(),
            Self::Recording(recording) => recording
                .source
                .as_ref()
                .map_or("", |source| source.title.trim()),
        };
        if title.is_empty() { "No title" } else { title }.to_owned()
    }

    fn facts(&self, now_ms: i64) -> String {
        match self {
            Self::Vod(vod) => {
                // The length is on the picture.
                let without_length = VodView {
                    length_ms: None,
                    ..(**vod).clone()
                };
                vod_facts(&without_length, now_ms)
            }
            Self::Recording(recording) => [
                format_ago(self.at_ms(), now_ms),
                format_bytes(recording.bytes),
                quality_label(&recording.variant).to_owned(),
            ]
            .join(" · "),
        }
    }

    fn length_ms(&self) -> Option<u64> {
        match self {
            Self::Vod(vod) => vod.length_ms,
            Self::Recording(recording) => Some(recording.end_ms - recording.start_ms),
        }
    }

    fn watched(&self, places: &Places) -> Option<Watched> {
        let (start_ms, end_ms) = match self {
            Self::Vod(vod) => (0, vod.length_ms.unwrap_or(u64::MAX)),
            Self::Recording(recording) => (recording.start_ms, recording.end_ms),
        };
        places.watched(self.stream_id(), start_ms, end_ms)
    }

    /// What sets it apart from a VOD everybody can watch.
    fn mark(&self) -> Option<&'static str> {
        match self {
            Self::Vod(vod) => match vod.access {
                VodAccess::Public => None,
                VodAccess::Restricted => Some("Subscribers"),
                VodAccess::Private => Some("Private"),
            },
            Self::Recording(_) => Some("Recorded"),
        }
    }
}

/// How long a broadcast is, and how much of that was watched.
fn length_label(length_ms: Option<u64>, watched: Option<Watched>) -> Option<String> {
    let length = length_ms.map(format_duration_ms);
    let (watched, between) = match watched {
        Some(Watched::Part(after_ms)) => (format_duration_ms(after_ms), " / "),
        Some(Watched::All) => ("Watched".to_owned(), " · "),
        None => return length,
    };
    Some(match length {
        Some(length) => [&watched, between, &length].concat(),
        None => watched,
    })
}

/// How much of a broadcast was watched, in percent.
fn percent_watched(length_ms: Option<u64>, watched: Option<Watched>) -> Option<f64> {
    match watched? {
        Watched::Part(after_ms) => Some(after_ms as f64 * 100.0 / length_ms? as f64),
        Watched::All => Some(100.0),
    }
}

/// Everything of a channel, the newest first.
fn cards(channel: u64, vods: Option<&[Rc<VodView>]>, recordings: &[RecordingView]) -> Vec<Card> {
    let recorded = recordings
        .iter()
        .filter(|recording| recording.key().channel == channel)
        .map(|recording| Card::Recording(Rc::new(recording.clone())));
    let vods = vods.unwrap_or_default().iter().cloned().map(Card::Vod);
    let mut cards: Vec<Card> = vods.chain(recorded).collect();
    cards.sort_by_key(|card| std::cmp::Reverse(card.at_ms()));
    cards
}

/// The page with the past broadcasts of one channel.
#[component]
#[allow(clippy::needless_pass_by_value, clippy::redundant_clone)]
pub(super) fn VodPage(state: UiState, view: ViewState, channel: u64) -> impl IntoView {
    let channels = state.channels;
    let name = name_signal(channels, channel);
    let known = Signal::derive_local(move || find_channel(channels, channel));
    let browse = view.wall.browse;
    let lists = state.vods.lists;
    let recordings = state.recordings;
    let opening = state.vods.opening;
    let most = RwSignal::new_local(PAGE);
    let vods = StoredValue::new_local(state.vods.clone());
    let intents = StoredValue::new_local(Rc::clone(&view.intents));
    let ask = move || {
        vods.with_value(|vods| intents.with_value(|intents| vods.ask(channel, intents)));
    };
    // Again after a connection was lost: the answer is too.
    let conn = state.conn;
    let asked = RenderEffect::new(move |previous: Option<bool>| {
        let connected = conn.with(|conn| *conn == ConnHealth::Connected);
        if connected && previous != Some(true) || previous.is_none() {
            ask();
        }
        connected
    });
    let _asked = StoredValue::new_local(asked);
    let _listed = StoredValue::new_local(keep_recordings_listed(&state, &view));
    let list = Signal::derive_local(move || lists.with(|lists| lists.get(&channel).cloned()));
    let all = Signal::derive_local(move || {
        let vods = list.with(|list| list.as_ref()?.vods.clone());
        recordings.with(|recordings| {
            let recordings = recordings.as_deref().map_or(&[][..], |list| list);
            cards(channel, vods.as_ref().map(|vods| &vods[..]), recordings)
        })
    });
    let shown = Signal::derive_local(move || {
        all.with(|all| all.iter().take(most.get()).cloned().collect::<Vec<_>>())
    });
    let read = move |of: fn(&VodList) -> bool| {
        Signal::derive_local(move || list.with(|list| list.as_ref().is_some_and(of)))
    };
    let loading = read(|list| list.loading && list.vods.is_none());
    let listed = read(|list| list.vods.is_some());
    let failure = Signal::derive_local(move || list.with(|list| list.as_ref()?.failure.clone()));
    let refused = Signal::derive_local(move || {
        opening.with(|opening| match opening {
            Some(VodOpening::Failed(vod, reason)) if vod.channel == channel => {
                Some(format!("{}: {reason}", vod.title))
            }
            _ => None,
        })
    });
    let state = StoredValue::new_local(state);
    let view = StoredValue::new_local(view);

    view! {
        ScrollArea(class = "live-picker") {
            column(class = "live-picker-body") {
                row(class = "vods-head") {
                    control(
                        class = "icon-btn",
                        tabindex = Focus::Sequential,
                        a11y:label = "Back to all channels",
                        on:click = move |_| browse.set(Some(Browse::Channels))
                    ) {
                        vector(class = "icon", prop:svg = ICON_CHEVRON_LEFT)
                    }
                    for row in move || known.get(), key = move |_: &RwSignal<ChannelView, LocalStorage>| channel {
                        ChannelAvatar(state = state.get_value(), channel = row)
                    }
                    text(class = "live-picker-title") {{move || format!("{}'s VODs", name.get())}}
                }
                if move || refused.get().is_some() {
                    text(class = "vods-problem") {{move || refused.get().unwrap_or_default()}}
                }
                if move || failure.get().is_some() {
                    row(class = "vods-failed") {
                        text(class = "vods-problem") {{move || failure.get().unwrap_or_default()}}
                        control(
                            class = "btn",
                            tabindex = Focus::Sequential,
                            on:click = move |_| ask()
                        ) {"Try again"}
                    }
                }
                if move || loading.get() {
                    text(class = "live-picker-empty") {"Getting the VODs…"}
                }
                if move || listed.get() && all.with(Vec::is_empty) {
                    text(class = "live-picker-empty") {
                        {move || format!("Twitch has no VODs of {}.", name.get())}
                    }
                }
                row(class = "live-picker-grid") {
                    for card in move || shown.get(), key = |card: &Card| card.clone() {
                        VodCard(state = state.get_value(), view = view.get_value(), card = card)
                    }
                }
                if move || all.with(Vec::len) > most.get() {
                    control(
                        class = "past-more",
                        tabindex = Focus::Sequential,
                        on:click = move |_| most.update(|most| *most += PAGE)
                    ) {"Show more"}
                }
                if move || listed.get() {
                    text(class = "vods-note") {"Private VODs are here for broadcasts that Siphon saw live."}
                }
            }
        }
    }
}

#[component]
#[allow(clippy::needless_pass_by_value, clippy::redundant_clone)]
fn VodCard(state: UiState, view: ViewState, card: Card) -> impl IntoView {
    let now = view.now;
    let stream_id = card.stream_id();
    let opening = state.vods.opening;
    let waiting = Signal::derive_local(move || {
        opening.with(|opening| {
            matches!(opening, Some(VodOpening::Waiting(vod)) if vod.stream_id == stream_id)
        })
    });
    let hue = {
        let channels = state.channels;
        let channel = match &card {
            Card::Vod(vod) => vod.channel,
            Card::Recording(recording) => recording.key().channel,
        };
        super::channels::hue_signal(channels, channel)
    };
    let is_vod = matches!(card, Card::Vod(_));
    let title = card.title();
    let places = view.wall.past.places;
    let watched = {
        let card = card.clone();
        Signal::derive_local(move || places.with(|places| card.watched(places)))
    };
    let label = {
        let title = title.clone();
        move || match watched.get() {
            Some(Watched::Part(after_ms)) => {
                format!("Play {title} from {}", format_duration_ms(after_ms))
            }
            Some(Watched::All) | None => format!("Play {title}"),
        }
    };
    let mark = card.mark();
    let length_ms = card.length_ms();
    let length = Signal::derive_local(move || length_label(length_ms, watched.get()));
    let percent = Signal::derive_local(move || percent_watched(length_ms, watched.get()));
    let pictures = state.pictures;
    let picture = match &card {
        Card::Vod(vod) => vod.picture,
        Card::Recording(_) => None,
    };
    let picture = Signal::derive_local(move || pictures.path(picture?));
    let play = {
        let card = card.clone();
        let play_vod = view.play_vod;
        let play_recording = view.play_recording;
        move |_: &mut EventCx<'_, events::Click>| match &card {
            Card::Vod(vod) => play_vod.run(Rc::clone(vod)),
            Card::Recording(recording) => play_recording.run(Rc::clone(recording)),
        }
    };

    view! {
        control(
            class = "pick",
            tabindex = Focus::Sequential,
            a11y:label = label,
            on:click = play
        ) {
            box(
                class = "pick-art",
                style:background-image = move || Some(tile_gradient(hue.get()))
            ) {
                if move || picture.get().is_some() {
                    image(class = "pick-preview", src = move || picture.get())
                }
                if move || length.get().is_some() {
                    text(class = "pick-viewers") {{move || length.get().unwrap_or_default()}}
                }
                if move || percent.get().is_some() {
                    box(class = "vod-watched") {
                        box(
                            class = "vod-watched__part",
                            style:width = move || percent.get().map(|percent| format!("{percent:.1}%"))
                        ) {}
                    }
                }
                if move || mark.is_some() {
                    text(class = "vod-mark") {{mark.unwrap_or_default()}}
                }
                if move || is_vod && waiting.get() {
                    text(class = "vod-opening") {"Opening…"}
                }
            }
            column(class = "pick-text") {
                box(class = "pick-name") {
                    text {{title}}
                }
                box(class = "pick-line") {
                    text {{move || card.facts(now.get())}}
                }
            }
        }
    }
}

/// What plays, at the top of its picture.
#[component]
#[allow(clippy::needless_pass_by_value, clippy::redundant_clone)]
pub(super) fn PastInfo(
    state: UiState,
    now: RwSignal<i64, LocalStorage>,
    past: PastBroadcast,
) -> impl IntoView {
    let channels = state.channels;
    let id = past.channel();
    let title = match &past.what {
        What::Recording(recording) => recording
            .source
            .as_ref()
            .map_or("", |source| source.title.trim()),
        What::Vod(vod, _) => vod.title.trim(),
    };
    let title = match (&past.what, title) {
        (What::Recording(_), "") => "Recording",
        (What::Vod(..), "") => "VOD",
        (_, title) => title,
    }
    .to_owned();
    let shown = StoredValue::new_local(past);
    let name = Signal::derive_local(move || shown.with_value(|past| past_name(channels, past)));
    let facts = move || {
        shown.with_value(|past| match &past.what {
            What::Recording(recording) => {
                format!(" · recorded {}", recording_facts(recording, now.get()))
            }
            What::Vod(vod, _) => format!(" · VOD · {}", vod_facts(vod, now.get())),
        })
    };
    view! {
        AvatarOf(state = state, id = id, name = name)
        column(class = "stream-info") {
            box(class = "stream-title") {
                text {{title}}
            }
            box(class = "stream-meta") {
                text(class = "stream-name") {{move || name.get()}}
                text {{facts}}
            }
        }
    }
}

/// Whose broadcast it is.
pub(super) fn past_name(channels: super::recordings::Channels, past: &PastBroadcast) -> String {
    match &past.what {
        What::Recording(recording) => super::recordings::recording_name(channels, recording),
        What::Vod(vod, _) => super::recordings::channel_name(channels, vod.channel, ""),
    }
}

/// The chat of the past broadcast that plays, or of the live stream that is behind,
/// at the moment that is on screen.
#[component]
#[allow(clippy::needless_pass_by_value, clippy::redundant_clone)]
pub(super) fn PastChatBody(state: UiState, view: ViewState) -> impl IntoView {
    let past = view.wall.past.playing;
    let rewound = view.wall.chat.rewound;
    let broadcast = Signal::derive_local(move || {
        let past = past.with(|past| Some((past.as_ref()?.channel(), past.as_ref()?.stream_id())));
        past.or_else(|| rewound.get())
    });
    let chat = state.vods.chat.clone();
    let missing = chat.missing;
    let room = ActiveRoom {
        rooms: chat.rooms,
        active: Signal::derive_local(move || Some(broadcast.get()?.0)),
    };
    let settings = state.settings;
    let account_id = Signal::derive_local({
        let auth = state.auth;
        move || auth.with(|auth| auth.account.as_ref().map(|account| account.user_id))
    });
    let prefs = Memo::new(move |_| settings.with(|settings| settings.chat));
    let show_ts =
        Signal::derive_local(move || settings.with(|settings| settings.chat.show_timestamps));
    let images = state.pictures;
    let points_icon = room.points_icon(images);
    let items = room.items(prefs, account_id);
    let of = Signal::derive_local(move || Some(broadcast.get()?.1.get()));
    let following = RwSignal::new_local(true);
    let away = RwSignal::new_local(false);
    let hover = Hover::new();
    provide_local_context(hover);
    let dock = NodeRef::new();
    let waiting = Signal::derive_local(move || room.with(|_| ()).is_none() && !missing.get());
    let quiet = Signal::derive_local(move || {
        room.rows(<[_]>::is_empty).unwrap_or_default() && !missing.get()
    });
    let list_state = state.clone();

    view! {
        column(class = "chat-body past-chat", node_ref = dock) {
            UserCardPanel(state = state.clone(), view = view.clone(), channel = room.active)
            box(class = "chat-scroll") {
                ChatList(
                    items = items,
                    id = ChatItem::id,
                    version = ChatItem::clone,
                    row = move |item: ChatItem| view! {
                        ChatItemView(
                            state = list_state.clone(),
                            view = view.clone(),
                            item = item,
                            images = images,
                            show_ts = show_ts,
                            points_icon = points_icon
                        )
                    },
                    of = of,
                    following = following,
                    away = away
                ) {
                    if move || waiting.get() {
                        text(class = "chat-empty") {"Getting the chat…"}
                    }
                    if move || missing.get() {
                        text(class = "chat-empty") {"Neither Siphon nor Twitch has the chat of this broadcast."}
                    }
                    if move || quiet.get() {
                        text(class = "chat-empty") {"Nobody has said anything yet."}
                    }
                }
                control(
                    class = "chat-newest",
                    class:hidden = move || !away.get(),
                    tabindex = Focus::Sequential,
                    on:click = move |_| following.set(true)
                ) {"Go to this moment"}
            }
            HoverCard(state = state, hover = hover, dock = dock)
        }
    }
}

#[cfg(test)]
mod tests {
    use siphon_shared::riffle::RecordedChannel;

    use super::*;

    fn vod(stream_id: u64, started_at_ms: i64) -> Rc<VodView> {
        Rc::new(VodView {
            channel: 7,
            stream_id: NonZeroU64::new(stream_id).expect("an id"),
            title: "A title".to_owned(),
            game: Some("Chess".to_owned()),
            started_at_ms,
            length_ms: Some(3_600_000),
            views: Some(1_200),
            access: VodAccess::Public,
            picture: None,
        })
    }

    fn recording(channel: u64, recorded_at_ms: i64) -> RecordingView {
        RecordingView {
            stream_id: NonZeroU64::MIN,
            variant: "chunked".into(),
            source: Some(RecordedChannel {
                id: channel,
                login: String::new(),
                title: String::new(),
            }),
            recorded_at_ms,
            start_ms: 60_000,
            end_ms: 120_000,
            bytes: 0,
        }
    }

    #[test]
    fn a_page_has_the_vods_and_the_recordings_of_its_channel() {
        let vods = [vod(3, 300_000), vod(2, 100_000)];
        let recordings = [recording(7, 260_000), recording(8, 260_000)];
        let ids: Vec<u64> = cards(7, Some(&vods), &recordings)
            .iter()
            .map(|card| card.stream_id().get())
            .collect();
        assert_eq!(ids, [3, 1, 2]);
    }

    #[test]
    fn a_moment_of_a_broadcast_has_a_time() {
        let recorded = PastBroadcast::recording(Rc::new(recording(7, 1_060_000)));
        assert_eq!(recorded.on_air_ms(60_000), 1_060_000);
        assert_eq!(recorded.on_air_ms(61_000), 1_061_000);
        let detail = VodDetail {
            qualities: Vec::new(),
            audio_only: false,
            started_at_ms: 5_000,
            end_ms: 9_000,
        };
        let vod = PastBroadcast::vod(vod(3, 4_000), Rc::new(detail));
        assert_eq!(vod.on_air_ms(1_000), 6_000);
        assert_eq!(vod.position_ms(6_000), 1_000);
        assert_eq!(vod.position_ms(4_000), 0, "before it began");
        assert_eq!(recorded.position_ms(1_000_000), 60_000);
    }

    #[test]
    fn a_moment_is_found_in_what_was_on_air_then() {
        const HOUR: i64 = 3_600_000;
        // An hour each.
        let vods = [vod(3, 10 * HOUR), vod(2, 5 * HOUR)];
        let at = |at_ms| vod_with(&vods, at_ms).map(|vod| vod.stream_id.get());
        assert_eq!(at(5 * HOUR + 1), Some(2));
        assert_eq!(at(10 * HOUR + 1), Some(3));
        assert_eq!(at(10 * HOUR - 1_000), Some(3), "Twitch says it began later");
        assert_eq!(at(6 * HOUR + 1_000), Some(2), "or ended earlier");
        assert_eq!(at(8 * HOUR), None);
        assert_eq!(at(HOUR), None);

        let recordings = [recording(8, 260_000), recording(7, 260_000)];
        let recorded = |at_ms| recording_with(&recordings, 7, at_ms).map(|past| past.channel());
        assert_eq!(recorded(260_000), Some(7));
        assert_eq!(recorded(319_000), Some(7));
        assert_eq!(recorded(321_000), None);
        assert_eq!(recorded(259_000), None);
    }

    #[test]
    fn a_past_broadcast_goes_on_where_it_was_left() {
        let recorded = recording(7, 1_060_000);
        let past = PastBroadcast::recording(Rc::new(recorded.clone()));
        let mut places = Places::default();
        assert_eq!(past.resumes_at(&places), 60_000);
        places.note(past.stream_id(), 60_000, 80_000);
        assert_eq!(past.resumes_at(&places), 80_000);
        let watched = Card::Recording(Rc::new(recorded)).watched(&places);
        assert_eq!(watched, Some(Watched::Part(20_000)));
        places.note(past.stream_id(), 60_000, 119_000);
        assert_eq!(past.resumes_at(&places), 60_000, "it was at its end");
    }

    #[test]
    fn a_card_says_how_much_was_watched() {
        let part = Some(Watched::Part(900_000));
        let hour = Some(3_600_000);
        assert_eq!(length_label(hour, None).as_deref(), Some("1:00:00"));
        assert_eq!(length_label(hour, part).as_deref(), Some("15:00 / 1:00:00"));
        assert_eq!(length_label(None, part).as_deref(), Some("15:00"));
        assert_eq!(length_label(None, None), None);
        let all = length_label(hour, Some(Watched::All));
        assert_eq!(all.as_deref(), Some("Watched · 1:00:00"));
        assert_eq!(percent_watched(hour, part), Some(25.0));
        assert_eq!(percent_watched(None, part), None);
        assert_eq!(percent_watched(hour, Some(Watched::All)), Some(100.0));
    }

    #[test]
    fn a_vod_says_when_how_long_and_how_often() {
        assert_eq!(
            vod_facts(&vod(3, 0), 3 * 3_600_000),
            "3h ago · 1:00:00 · 1.2k views · Chess"
        );
    }
}
