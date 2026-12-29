//! The channel's rewards, which open over the message box from the points
//! under it.

use std::cell::Cell;
use std::collections::HashMap;
use std::collections::HashSet;
use std::rc::Rc;
use std::time::Duration;

use siphon_shared::riffle::AutomaticReward;
use siphon_shared::riffle::Currency;
use siphon_shared::riffle::EmoteModifier;
use siphon_shared::riffle::EmoteSetView;
use siphon_shared::riffle::MessageEffect;
use siphon_shared::riffle::OwnEmoteView;
use siphon_shared::riffle::Request;
use siphon_shared::riffle::RewardEmoteView;
use siphon_shared::riffle::RewardId;
use siphon_shared::riffle::RewardInput;
use siphon_shared::riffle::RewardState;
use siphon_shared::riffle::RewardView;
use zgui::prelude::*;
use zgui::reactive::LocalStorage;
use zgui::reactive::RenderEffect;
use zgui::reactive::RwSignal;
use zgui::reactive::Signal;
use zgui::reactive::StoredValue;
use zgui::reactive::UnsyncCallback;
use zgui::reactive::on_cleanup_local;
use zgui::view::Timers;
use zgui_ui::prelude::*;

use super::ActiveRoom;
use super::ICON_CHEVRON;
use super::ICON_CLOSE;
use super::ViewState;
use super::find_channel;
use super::format_balance;
use super::tray::Tray;
use crate::format::format_duration_ms;
use crate::riffle::Redemption;
use crate::riffle::UiState;

/// The most emotes offered at once to gigantify. The rest are found by name.
const EMOTES_SHOWN: usize = 120;
/// How long the panel says that a reward was redeemed.
const NEWS: Duration = Duration::from_secs(4);
/// The same, when it also names the emote Twitch picked.
const EMOTE_NEWS: Duration = Duration::from_secs(8);

/// What the account has to spend, as far as is known.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct Purse {
    pub points: Option<u64>,
    pub bits: Option<u64>,
}

/// What the rewards panel shows. It belongs to the room in the dock.
#[derive(Clone, Copy)]
pub(super) struct RewardsUi {
    pub open: RwSignal<bool, LocalStorage>,
    /// The reward being looked at, before anything is spent on it.
    chosen: RwSignal<Option<RewardId>, LocalStorage>,
    /// The id of the emote to unlock.
    emote: RwSignal<Option<String>, LocalStorage>,
    modifier: RwSignal<Option<EmoteModifier>, LocalStorage>,
}

impl RewardsUi {
    pub fn new() -> Self {
        Self {
            open: RwSignal::new_local(false),
            chosen: RwSignal::new_local(None),
            emote: RwSignal::new_local(None),
            modifier: RwSignal::new_local(None),
        }
    }

    pub fn close(self) {
        self.open.set(false);
        self.choose(None);
    }

    fn choose(self, reward: Option<RewardId>) {
        self.chosen.set(reward);
        self.emote.set(None);
        self.modifier.set(None);
    }
}

/// Why a reward can't be redeemed right now, in a few words. `None` when
/// Twitch should be asked.
pub(super) fn blocked(
    reward: &RewardView,
    purse: Purse,
    subs_only: bool,
    now_ms: i64,
) -> Option<String> {
    let state = match reward.state {
        RewardState::Available => None,
        RewardState::Paused => Some("Paused".to_owned()),
        RewardState::SoldOut => Some("Sold out".to_owned()),
        RewardState::LimitReached => Some("Limit reached".to_owned()),
        RewardState::SubscribersOnly => Some("Subscribers only".to_owned()),
        RewardState::Cooldown { until_ms } => u64::try_from(until_ms - now_ms)
            .ok()
            .filter(|left_ms| *left_ms > 0)
            .map(|left_ms| format!("Ready in {}", format_duration_ms(left_ms))),
    };
    state
        .or_else(|| {
            (reward.id == RewardId::Automatic(AutomaticReward::SubModeMessage) && !subs_only)
                .then(|| "Chat is open".to_owned())
        })
        .or_else(|| {
            let (balance, unit) = match reward.currency {
                Currency::Points => (purse.points, ""),
                Currency::Bits => (purse.bits, "Bits "),
            };
            let missing = reward.cost.checked_sub(balance?).filter(|left| *left > 0)?;
            Some(format!("{} {unit}short", format_balance(missing)))
        })
}

/// A price as it is written on a reward. Points go without their unit.
pub(super) fn price(cost: u64, currency: Currency) -> String {
    match currency {
        Currency::Points => format_balance(cost),
        Currency::Bits => format!("{} Bits", format_balance(cost)),
    }
}

pub(super) const fn effect_name(effect: MessageEffect) -> &'static str {
    match effect {
        MessageEffect::EmoteParty => "Emote Party",
        MessageEffect::RainbowEclipse => "Rainbow Eclipse",
        MessageEffect::CosmicAbyss => "Cosmic Abyss",
    }
}

/// The class that draws a message with this effect.
pub(super) const fn effect_class(effect: MessageEffect) -> &'static str {
    match effect {
        MessageEffect::EmoteParty => "effect-party",
        MessageEffect::RainbowEclipse => "effect-rainbow",
        MessageEffect::CosmicAbyss => "effect-cosmic",
    }
}

/// The emotes whose name holds `search`, those of `channel` first, each once.
fn found_emotes(sets: &[EmoteSetView], channel: u64, search: &str) -> Vec<OwnEmoteView> {
    let search = search.trim().to_lowercase();
    let own = |set: &&EmoteSetView| {
        set.owner
            .as_ref()
            .is_some_and(|owner| owner.channel == channel)
    };
    let mut seen = HashSet::new();
    sets.iter()
        .filter(own)
        .chain(sets.iter().filter(|set| !own(set)))
        .flat_map(|set| &set.emotes)
        .filter(|emote| search.is_empty() || emote.name.to_lowercase().contains(&search))
        .filter(|emote| seen.insert(&emote.id))
        .take(EMOTES_SHOWN)
        .cloned()
        .collect()
}

/// What redeeming a reward sends along, or what is still missing for it. The
/// rewards that take a message are sent from the message box instead.
fn reward_input(
    reward: &RewardView,
    emote: Option<&RewardEmoteView>,
    modifier: Option<EmoteModifier>,
) -> Result<Option<RewardInput>, &'static str> {
    match reward.id {
        RewardId::Automatic(AutomaticReward::ChooseEmote) => emote
            .map(|emote| Some(RewardInput::Emote(emote.id.clone())))
            .ok_or("Choose an emote"),
        RewardId::Automatic(AutomaticReward::ModifyEmote) => {
            let emote = emote.ok_or("Choose an emote")?;
            emote
                .modified
                .iter()
                .find(|(own, _)| Some(*own) == modifier)
                .map(|(_, id)| Some(RewardInput::Emote(id.clone())))
                .ok_or("Choose how to change it")
        }
        _ => Ok(None),
    }
}

const fn modifier_name(modifier: EmoteModifier) -> &'static str {
    match modifier {
        EmoteModifier::Greyscale => "Greyscale",
        EmoteModifier::Flipped => "Flipped",
        EmoteModifier::Sunglasses => "Sunglasses",
        EmoteModifier::Squished => "Squished",
        EmoteModifier::Thinking => "Thinking",
    }
}

/// A reward's picture on its color.
#[component]
pub(super) fn RewardArt(
    images: RwSignal<Rc<HashMap<u128, String>>, LocalStorage>,
    color: Signal<u32, LocalStorage>,
    image: Signal<Option<u128>, LocalStorage>,
) -> impl IntoView {
    let path = Signal::derive_local(move || {
        let id = image.get()?;
        images.with(|map| map.get(&id).cloned())
    });
    view! {
        box(class = "reward-art", style:background-color = move || Some(format!("#{:06x}", color.get()))) {
            if move || path.get().is_some() {
                image(src = move || path.get())
            }
        }
    }
}

#[component]
#[allow(clippy::needless_pass_by_value, clippy::redundant_clone)]
pub(super) fn RewardsPanel(state: UiState, view: ViewState, room: ActiveRoom) -> impl IntoView {
    let ui = view.wall.rewards;
    let channels = state.channels;
    let all = state.rewards;
    let now = view.now;
    let active = room.active;
    let intents = Rc::clone(&view.intents);

    // Read again on every opening, and after a new connection to the daemon.
    let read = RenderEffect::new(move |before: Option<Option<u64>>| {
        let channel = active.get();
        let missing = channel.is_some_and(|channel| !all.with(|all| all.contains_key(&channel)));
        if let Some(channel) = channel
            && (missing || before != Some(Some(channel)))
        {
            intents.send(Request::GetRewards { channel });
        }
        channel
    });
    let _read = StoredValue::new_local(read);

    let bits = state.bits;
    let purse = Signal::derive_local(move || Purse {
        points: active
            .get()
            .and_then(|channel| find_channel(channels, channel))
            .and_then(|row| row.with(|channel| channel.points))
            .and_then(|points| points.balance),
        bits: bits.get(),
    });
    let subs_only = Signal::derive_local(move || {
        room.with(|room| room.room_state.subs_only)
            .unwrap_or_default()
    });
    let failure = Signal::derive_local(move || {
        let channel = active.get()?;
        all.with(|all| all.get(&channel)?.as_ref().err().cloned())
    });
    let ids = Signal::derive_local(move || {
        let channel = active.get()?;
        all.with(|all| {
            let rewards = &all.get(&channel)?.as_ref().ok()?.rewards;
            Some(rewards.iter().map(|reward| reward.id).collect::<Vec<_>>())
        })
    });
    let find = move |id: RewardId| {
        let channel = active.get()?;
        all.with(|all| {
            let rewards = &all.get(&channel)?.as_ref().ok()?.rewards;
            rewards.iter().find(|reward| reward.id == id).cloned()
        })
    };
    let chosen = Signal::derive_local(move || find(ui.chosen.get()?));
    let tray = view.wall.tray;
    let tile_state = StoredValue::new_local(state.clone());
    // One that takes only a message goes straight to the message box.
    let look = UnsyncCallback::new(move |reward: RewardView| {
        let why = blocked(
            &reward,
            purse.get_untracked(),
            subs_only.get_untracked(),
            now.get_untracked(),
        );
        if let Some(channel) = active.get_untracked()
            && reward.needs_text
            && why.is_none()
        {
            tile_state.with_value(|state| tray.open(state, channel, Tray::Reward(reward.id)));
            ui.close();
        } else {
            ui.choose(Some(reward.id));
        }
    });
    let detail_state = StoredValue::new_local(state);
    let detail_view = StoredValue::new_local(view);

    view! {
        column(class = "rewards") {
            row(class = "rewards-head") {
                if move || chosen.get().is_some() {
                    control(
                        class = "card-btn rewards-back",
                        tabindex = Focus::Sequential,
                        a11y:label = "Back to all rewards",
                        on:click = move |_| ui.choose(None)
                    ) {
                        vector(class = "icon", prop:svg = ICON_CHEVRON)
                    }
                }
                text(class = "rewards-title") {"Rewards"}
                spacer()
                control(
                    class = "card-btn",
                    tabindex = Focus::Sequential,
                    a11y:label = "Close rewards",
                    on:click = move |_| ui.close()
                ) {
                    vector(class = "icon", prop:svg = ICON_CLOSE)
                }
            }
            if move || chosen.get().is_none() {
                ScrollArea(class = "rewards-scroll") {
                    if move || failure.get().is_some() {
                        text(class = "rewards-empty") {{move || failure.get().unwrap_or_default()}}
                    }
                    if move || failure.get().is_none() && ids.get().is_none() {
                        text(class = "rewards-empty") {"Loading rewards…"}
                    }
                    if move || ids.get().is_some_and(|ids| ids.is_empty()) {
                        text(class = "rewards-empty") {"This channel has no rewards."}
                    }
                    row(class = "rewards-grid") {
                        for id in move || ids.get().unwrap_or_default(), key = |id: &RewardId| *id {
                            RewardTile(
                                state = tile_state.get_value(),
                                reward = Signal::derive_local(move || find(id)),
                                blocked = Signal::derive_local(move || {
                                    blocked(&find(id)?, purse.get(), subs_only.get(), now.get())
                                }),
                                look = look
                            )
                        }
                    }
                }
            } else {
                RewardDetail(
                    state = detail_state.get_value(),
                    view = detail_view.get_value(),
                    room = room,
                    reward = chosen,
                    blocked = Signal::derive_local(move || {
                        blocked(&chosen.get()?, purse.get(), subs_only.get(), now.get())
                    })
                )
            }
        }
    }
}

#[component]
#[allow(clippy::needless_pass_by_value)]
fn RewardTile(
    state: UiState,
    reward: Signal<Option<RewardView>, LocalStorage>,
    blocked: Signal<Option<String>, LocalStorage>,
    look: UnsyncCallback<RewardView>,
) -> impl IntoView {
    let images = state.emotes.paths;
    let title =
        Signal::derive_local(move || reward.get().map_or_else(String::new, |reward| reward.title));
    let cost = Signal::derive_local(move || {
        reward
            .get()
            .map_or_else(String::new, |reward| price(reward.cost, reward.currency))
    });
    // Points are the panel's own unit; Bits say so.
    let unit = Signal::derive_local(move || match reward.get().map(|reward| reward.currency) {
        Some(Currency::Points) => " points",
        _ => "",
    });
    view! {
        control(
            class = "reward",
            class:blocked = move || blocked.get().is_some(),
            tabindex = Focus::Sequential,
            a11y:label = move || format!(
                "{}, {}{}{}",
                title.get(),
                cost.get(),
                unit.get(),
                blocked.get().map_or_else(String::new, |why| format!(", {why}"))
            ),
            on:click = move |_| if let Some(reward) = reward.get_untracked() {
                look.run(reward);
            }
        ) {
            RewardArt(
                images = images,
                color = Signal::derive_local(move || reward.get().map_or(0, |reward| reward.color)),
                image = Signal::derive_local(move || reward.get()?.image)
            )
            text(class = "reward-cost") {{move || cost.get()}}
            box(class = "reward-name") {
                text {{move || title.get()}}
            }
            if move || blocked.get().is_some() {
                text(class = "reward-why") {{move || blocked.get().unwrap_or_default()}}
            }
        }
    }
}

#[component]
#[allow(clippy::needless_pass_by_value, clippy::redundant_clone)]
fn RewardDetail(
    state: UiState,
    view: ViewState,
    room: ActiveRoom,
    reward: Signal<Option<RewardView>, LocalStorage>,
    blocked: Signal<Option<String>, LocalStorage>,
) -> impl IntoView {
    let ui = view.wall.rewards;
    let active = room.active;
    let all = state.rewards;
    let redemptions = state.redemptions;
    let intents = Rc::clone(&view.intents);

    let progress = Signal::derive_local(move || {
        let key = (active.get()?, reward.get()?.id);
        redemptions.with(|redemptions| redemptions.get(&key).cloned())
    });
    // How it went is news for a moment only, and none the next time the reward
    // is opened. A refusal stays while the reward is open.
    let open = Rc::new(Cell::new(None));
    let news_effect = RenderEffect::new({
        let state = state.clone();
        let open = Rc::clone(&open);
        let timers = Timers::current();
        let timer = StoredValue::new_local(None);
        move |before: Option<Option<Redemption>>| {
            let key = active.get().zip(reward.get().map(|reward| reward.id));
            let now = progress.get();
            let last = open.replace(key);
            if last == key && before.as_ref() == Some(&now) {
                return now;
            }
            if let Some((channel, reward)) = last.filter(|_| last != key) {
                state.forget_redemption(channel, reward);
            }
            timer.set_value(match (&now, key, &timers) {
                (Some(Redemption::Done(emote)), Some((channel, reward)), Some(timers)) => {
                    let state = state.clone();
                    // An emote's name takes longer to read.
                    let rest = if emote.is_some() { EMOTE_NEWS } else { NEWS };
                    let forget = move || state.forget_redemption(channel, reward);
                    Some(timers.set_timeout(rest, forget))
                }
                _ => None,
            });
            now
        }
    });
    let _news_effect = StoredValue::new_local(news_effect);
    on_cleanup_local({
        let state = state.clone();
        move || {
            if let Some((channel, reward)) = open.get() {
                state.forget_redemption(channel, reward);
            }
        }
    });
    let kind = Signal::derive_local(move || match reward.get()?.id {
        RewardId::Automatic(kind) => Some(kind),
        RewardId::Custom(_) => None,
    });
    let emotes = Signal::derive_local(move || {
        let kind = kind.get();
        let channel = active.get();
        all.with(|all| {
            let Some(Ok(offered)) = channel.and_then(|channel| all.get(&channel)) else {
                return Vec::new();
            };
            offered
                .emotes
                .iter()
                .filter(|emote| match kind {
                    Some(AutomaticReward::ChooseEmote) => emote.unlockable,
                    Some(AutomaticReward::ModifyEmote) => !emote.modified.is_empty(),
                    _ => false,
                })
                .cloned()
                .collect()
        })
    });
    let picks_emote = Signal::derive_local(move || {
        matches!(
            kind.get(),
            Some(AutomaticReward::ChooseEmote | AutomaticReward::ModifyEmote)
        )
    });
    let emote = Signal::derive_local(move || {
        let id = ui.emote.get()?;
        emotes.get().into_iter().find(|emote| emote.id == id)
    });
    let input = Signal::derive_local(move || {
        reward
            .get()
            .map(|reward| reward_input(&reward, emote.get().as_ref(), ui.modifier.get()))
    });
    let waiting = Signal::derive_local(move || matches!(progress.get(), Some(Redemption::Waiting)));
    let ready = Signal::derive_local(move || {
        !waiting.get() && blocked.get().is_none() && matches!(input.get(), Some(Ok(_)))
    });
    let action = Signal::derive_local(move || {
        if waiting.get() {
            return "Redeeming…".to_owned();
        }
        if let Some(why) = blocked.get() {
            return why;
        }
        match input.get() {
            Some(Err(missing)) => missing.to_owned(),
            _ => reward.get().map_or_else(String::new, |reward| {
                format!("Redeem for {}", price(reward.cost, reward.currency))
            }),
        }
    });
    let redeem: Rc<dyn Fn()> = {
        let state = state.clone();
        Rc::new(move || {
            if !ready.get_untracked() {
                return;
            }
            let (Some(channel), Some(reward), Some(Ok(input))) = (
                active.get_untracked(),
                reward.get_untracked(),
                input.get_untracked(),
            ) else {
                return;
            };
            if intents.send(Request::RedeemReward {
                channel,
                reward: reward.id,
                cost: reward.cost,
                input,
            }) {
                state.redemption_sent(channel, reward.id);
            }
        })
    };
    let images = state.emotes.paths;
    let emote_state = StoredValue::new_local(state);
    let emote_view = StoredValue::new_local(view);
    // These go on in the message box.
    let picked_here = Signal::derive_local(move || {
        !matches!(
            kind.get(),
            Some(AutomaticReward::GiantEmote | AutomaticReward::MessageEffect)
        )
    });

    view! {
        column(class = "reward-detail") {
            row(class = "reward-top") {
                RewardArt(
                    images = images,
                    color = Signal::derive_local(move || reward.get().map_or(0, |reward| reward.color)),
                    image = Signal::derive_local(move || reward.get()?.image)
                )
                column(class = "reward-about") {
                    text(class = "reward-heading") {{move || reward.get().map_or_else(String::new, |reward| reward.title)}}
                    if move || reward.get().is_some_and(|reward| reward.prompt.is_some_and(|prompt| !prompt.is_empty())) {
                        text(class = "reward-prompt") {{move || reward.get().and_then(|reward| reward.prompt).unwrap_or_default()}}
                    }
                }
            }
            if move || kind.get() == Some(AutomaticReward::GiantEmote) {
                GiantEmotes(state = emote_state.get_value(), view = emote_view.get_value(), room = room, blocked = blocked)
            }
            if move || kind.get() == Some(AutomaticReward::MessageEffect) {
                MessageEffects(state = emote_state.get_value(), view = emote_view.get_value(), room = room, blocked = blocked)
            }
            if move || picks_emote.get() && emotes.get().is_empty() {
                text(class = "rewards-empty") {"This channel has no emote left to unlock."}
            }
            if move || picks_emote.get() {
                ScrollArea(class = "reward-emotes") {
                    row(class = "reward-emote-grid") {
                        for id in move || emotes.get().into_iter().map(|emote| emote.id).collect::<Vec<_>>(), key = |id: &String| id.clone() {
                            RewardEmote(state = emote_state.get_value(), emotes = emotes, id = id.clone(), ui = ui)
                        }
                    }
                }
            }
            if move || kind.get() == Some(AutomaticReward::ModifyEmote) && emote.get().is_some() {
                row(class = "reward-modifiers") {
                    for modifier in move || emote.get().map_or_else(Vec::new, |emote| {
                        emote.modified.iter().map(|(modifier, _)| *modifier).collect()
                    }), key = |modifier: &EmoteModifier| *modifier {
                        control(
                            class = "card-btn",
                            class:picked = move || ui.modifier.get() == Some(modifier),
                            tabindex = Focus::Sequential,
                            on:click = move |_| ui.modifier.set(Some(modifier))
                        ) {{modifier_name(modifier)}}
                    }
                }
            }
            if move || matches!(progress.get(), Some(Redemption::Refused(_))) {
                text(class = "reward-refused") {{move || match progress.get() {
                    Some(Redemption::Refused(why)) => why,
                    _ => String::new(),
                }}}
            }
            if move || matches!(progress.get(), Some(Redemption::Done(_))) {
                text(class = "reward-done") {{move || match progress.get() {
                    Some(Redemption::Done(Some(emote))) => format!("Redeemed. You can use {emote} for 24 hours."),
                    _ => "Redeemed.".to_owned(),
                }}}
            }
            if move || picked_here.get() {
                control(
                    class = "chat-send reward-redeem",
                    class:disabled = move || !ready.get(),
                    tabindex = Focus::Sequential,
                    on:click = {
                        let redeem = Rc::clone(&redeem);
                        move |_| redeem()
                    }
                ) {{move || action.get()}}
            } else {
            if move || blocked.get().is_some() {
                text(class = "reward-why") {{move || blocked.get().unwrap_or_default()}}
            }
            }
        }
    }
}

#[component]
#[allow(clippy::needless_pass_by_value)]
fn RewardEmote(
    state: UiState,
    emotes: Signal<Vec<RewardEmoteView>, LocalStorage>,
    id: String,
    ui: RewardsUi,
) -> impl IntoView {
    let images = state.emotes.paths;
    let id = StoredValue::new_local(id);
    let emote = Signal::derive_local(move || {
        emotes
            .get()
            .into_iter()
            .find(|emote| id.with_value(|id| *id == emote.id))
    });
    let name =
        Signal::derive_local(move || emote.get().map_or_else(String::new, |emote| emote.name));
    let path = Signal::derive_local(move || {
        let image = emote.get()?.image?;
        images.with(|map| map.get(&image).cloned())
    });
    view! {
        control(
            class = "reward-emote",
            class:picked = move || id.with_value(|id| ui.emote.with(|picked| picked.as_ref() == Some(id))),
            tabindex = Focus::Sequential,
            a11y:label = move || name.get(),
            on:click = move |_| {
                ui.emote.set(Some(id.get_value()));
                ui.modifier.set(None);
            }
        ) {
            if move || path.get().is_some() {
                image(src = move || path.get())
            } else {
                text(class = "reward-emote-name") {{move || name.get()}}
            }
        }
    }
}

/// The account's emotes, to choose the one that goes out large.
#[component]
#[allow(clippy::needless_pass_by_value)]
fn GiantEmotes(
    state: UiState,
    view: ViewState,
    room: ActiveRoom,
    blocked: Signal<Option<String>, LocalStorage>,
) -> impl IntoView {
    let active = room.active;
    let own = state.own_emotes;
    let images = state.emotes.paths;
    let pictures = state.emote_pictures;
    let ui = view.wall.rewards;
    let tray = view.wall.tray;
    let search = RwSignal::new_local(String::new());
    if let Some(channel) = active.get_untracked() {
        view.intents.send(Request::GetOwnEmotes { channel });
    }
    let shown = Signal::derive_local(move || {
        let channel = active.get()?;
        own.with(|own| {
            let sets = own.get(&channel)?.as_ref().ok()?;
            Some(found_emotes(sets, channel, &search.get()))
        })
    });
    let note = Signal::derive_local(move || {
        let failure = own.with(|own| own.get(&active.get()?)?.as_ref().err().cloned());
        failure.or_else(|| {
            let empty = match shown.get().map(|emotes| emotes.is_empty()) {
                None => "Loading your emotes…",
                Some(true) => "No emote by that name.",
                Some(false) => return None,
            };
            Some(empty.to_owned())
        })
    });
    let ask = RenderEffect::new({
        let state = state.clone();
        move |_previous: Option<()>| {
            if let Some(emotes) = shown.get() {
                state.want_emote_pictures(emotes.into_iter().map(|emote| emote.id));
            }
        }
    });
    let _ask = StoredValue::new_local(ask);
    let state = StoredValue::new_local(state);
    let choose = UnsyncCallback::new(move |emote: OwnEmoteView| {
        let Some(channel) = active.get_untracked() else {
            return;
        };
        if blocked.get_untracked().is_some() {
            return;
        }
        let picked = Tray::GiantEmote {
            id: emote.id,
            name: emote.name,
        };
        state.with_value(|state| tray.open(state, channel, picked));
        ui.close();
    });
    view! {
        Input(value = search, placeholder = "Search your emotes", class = "chat-input")
        if move || note.get().is_some() {
            text(class = "rewards-empty") {{move || note.get().unwrap_or_default()}}
        }
        ScrollArea(class = "reward-emotes") {
            row(class = "reward-emote-grid") {
                for emote in move || shown.get().unwrap_or_default(), key = |emote: &OwnEmoteView| emote.id.clone() {
                    OwnEmote(emote = emote, images = images, pictures = pictures, choose = choose)
                }
            }
        }
    }
}

#[component]
#[allow(clippy::needless_pass_by_value)]
fn OwnEmote(
    emote: OwnEmoteView,
    images: RwSignal<Rc<HashMap<u128, String>>, LocalStorage>,
    pictures: RwSignal<Rc<HashMap<String, u128>>, LocalStorage>,
    choose: UnsyncCallback<OwnEmoteView>,
) -> impl IntoView {
    let id = emote.id.clone();
    let name = emote.name.clone();
    let path = Signal::derive_local(move || {
        let image = pictures.with(|pictures| pictures.get(&id).copied())?;
        images.with(|map| map.get(&image).cloned())
    });
    view! {
        control(
            class = "reward-emote",
            tabindex = Focus::Sequential,
            a11y:label = name.clone(),
            on:click = move |_| choose.run(emote.clone())
        ) {
            if move || path.get().is_some() {
                image(src = move || path.get())
            } else {
                text(class = "reward-emote-name") {{name.clone()}}
            }
        }
    }
}

/// The looks a message can be sent with.
#[component]
#[allow(clippy::needless_pass_by_value)]
fn MessageEffects(
    state: UiState,
    view: ViewState,
    room: ActiveRoom,
    blocked: Signal<Option<String>, LocalStorage>,
) -> impl IntoView {
    let active = room.active;
    let ui = view.wall.rewards;
    let tray = view.wall.tray;
    let state = StoredValue::new_local(state);
    let choose = UnsyncCallback::new(move |effect: MessageEffect| {
        if let Some(channel) = active.get_untracked()
            && blocked.get_untracked().is_none()
        {
            state.with_value(|state| tray.open(state, channel, Tray::Effect(effect)));
            ui.close();
        }
    });
    view! {
        column(class = "effect-choices") {
            for effect in move || [
                MessageEffect::EmoteParty,
                MessageEffect::RainbowEclipse,
                MessageEffect::CosmicAbyss,
            ], key = |effect: &MessageEffect| *effect {
                control(
                    class = format!("effect-choice {}", effect_class(effect)),
                    tabindex = Focus::Sequential,
                    a11y:label = effect_name(effect),
                    on:click = move |_| choose.run(effect)
                ) {
                    text(class = "effect-text") {{effect_name(effect)}}
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use siphon_shared::riffle::EmoteOwner;

    use super::*;

    fn reward(id: RewardId, state: RewardState) -> RewardView {
        RewardView {
            id,
            title: "Hydrate".to_owned(),
            prompt: None,
            cost: 500,
            currency: Currency::Points,
            color: 0,
            image: None,
            needs_text: false,
            state,
        }
    }

    #[test]
    fn a_reward_says_why_it_cannot_be_redeemed() {
        let custom = |state| reward(RewardId::Custom(1), state);
        let why = |reward: &RewardView, points| {
            let purse = Purse {
                points,
                bits: Some(3),
            };
            blocked(reward, purse, false, 10_000)
        };
        assert_eq!(why(&custom(RewardState::Available), Some(500)), None);
        assert_eq!(
            why(&custom(RewardState::Available), Some(499)).as_deref(),
            Some("1 short")
        );
        // Twitch knows the balance even when the window does not.
        assert_eq!(why(&custom(RewardState::Available), None), None);
        assert_eq!(
            why(&custom(RewardState::Paused), Some(500)).as_deref(),
            Some("Paused")
        );
        let mut bits = custom(RewardState::Available);
        bits.currency = Currency::Bits;
        assert_eq!(why(&bits, Some(500)).as_deref(), Some("497 Bits short"));
        let cooldown = |until_ms| custom(RewardState::Cooldown { until_ms });
        assert!(why(&cooldown(20_000), Some(500)).is_some());
        assert_eq!(why(&cooldown(10_000), Some(500)), None);
    }

    #[test]
    fn a_message_past_sub_mode_needs_sub_mode() {
        let reward = reward(
            RewardId::Automatic(AutomaticReward::SubModeMessage),
            RewardState::Available,
        );
        assert!(blocked(&reward, Purse::default(), false, 0).is_some());
        assert_eq!(blocked(&reward, Purse::default(), true, 0), None);
    }

    #[test]
    fn redeeming_waits_for_what_the_reward_needs() {
        let custom = reward(RewardId::Custom(1), RewardState::Available);
        assert_eq!(reward_input(&custom, None, None), Ok(None));

        let emote = RewardEmoteView {
            id: "e1".to_owned(),
            name: "wave".to_owned(),
            image: None,
            unlockable: true,
            modified: vec![(EmoteModifier::Flipped, "e1_HF".to_owned())],
        };
        let choose = reward(
            RewardId::Automatic(AutomaticReward::ChooseEmote),
            RewardState::Available,
        );
        assert!(reward_input(&choose, None, None).is_err());
        assert_eq!(
            reward_input(&choose, Some(&emote), None),
            Ok(Some(RewardInput::Emote("e1".to_owned())))
        );
        let modify = reward(
            RewardId::Automatic(AutomaticReward::ModifyEmote),
            RewardState::Available,
        );
        assert!(reward_input(&modify, Some(&emote), None).is_err());
        assert_eq!(
            reward_input(&modify, Some(&emote), Some(EmoteModifier::Flipped)),
            Ok(Some(RewardInput::Emote("e1_HF".to_owned())))
        );
    }
    #[test]
    fn the_channels_own_emotes_come_first_and_each_once() {
        let set = |channel: Option<u64>, emotes: &[(&str, &str)]| EmoteSetView {
            owner: channel.map(|channel| EmoteOwner {
                channel,
                display_name: channel.to_string(),
            }),
            emotes: emotes
                .iter()
                .map(|(id, name)| OwnEmoteView {
                    id: (*id).to_owned(),
                    name: (*name).to_owned(),
                })
                .collect(),
        };
        let sets = [
            set(None, &[("25", "Kappa"), ("1", "forsenE")]),
            set(Some(7), &[("9", "xqcL"), ("9", "xqcL")]),
        ];
        let names = |search| {
            found_emotes(&sets, 7, search)
                .into_iter()
                .map(|emote| emote.name)
                .collect::<Vec<_>>()
        };
        assert_eq!(names(""), ["xqcL", "Kappa", "forsenE"]);
        assert_eq!(names(" KAP "), ["Kappa"]);
    }
}
