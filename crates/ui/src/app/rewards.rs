//! The channel's rewards, which open over the message box from the points
//! under it.

use std::collections::HashMap;
use std::rc::Rc;

use siphon_shared::riffle::AutomaticReward;
use siphon_shared::riffle::EmoteModifier;
use siphon_shared::riffle::Request;
use siphon_shared::riffle::RewardEmoteView;
use siphon_shared::riffle::RewardId;
use siphon_shared::riffle::RewardState;
use siphon_shared::riffle::RewardView;
use zgui::prelude::*;
use zgui::reactive::LocalStorage;
use zgui::reactive::RenderEffect;
use zgui::reactive::RwSignal;
use zgui::reactive::Signal;
use zgui::reactive::StoredValue;
use zgui_ui::prelude::*;

use super::ActiveRoom;
use super::ICON_CHEVRON;
use super::ICON_CLOSE;
use super::ViewState;
use super::find_channel;
use super::format_balance;
use super::on_enter;
use crate::format::format_duration_ms;
use crate::riffle::Redemption;
use crate::riffle::UiState;

/// What the rewards panel shows. It belongs to the room in the dock.
#[derive(Clone, Copy)]
pub(super) struct RewardsUi {
    pub open: RwSignal<bool, LocalStorage>,
    /// The reward being looked at, before anything is spent on it.
    chosen: RwSignal<Option<RewardId>, LocalStorage>,
    text: RwSignal<String, LocalStorage>,
    /// The id of the emote to unlock.
    emote: RwSignal<Option<String>, LocalStorage>,
    modifier: RwSignal<Option<EmoteModifier>, LocalStorage>,
}

impl RewardsUi {
    pub fn new() -> Self {
        Self {
            open: RwSignal::new_local(false),
            chosen: RwSignal::new_local(None),
            text: RwSignal::new_local(String::new()),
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
        self.text.set(String::new());
        self.emote.set(None);
        self.modifier.set(None);
    }
}

/// Why a reward can't be redeemed right now, in a few words. `None` when
/// Twitch should be asked.
fn blocked(
    reward: &RewardView,
    balance: Option<u64>,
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
            let missing = reward.cost.checked_sub(balance?).filter(|left| *left > 0)?;
            Some(format!("{} short", format_balance(missing)))
        })
}

/// What redeeming a reward sends along, or what is still missing for it.
fn reward_input(
    reward: &RewardView,
    text: &str,
    emote: Option<&RewardEmoteView>,
    modifier: Option<EmoteModifier>,
) -> Result<Option<String>, &'static str> {
    match reward.id {
        RewardId::Automatic(AutomaticReward::ChooseEmote) => emote
            .map(|emote| Some(emote.id.clone()))
            .ok_or("Choose an emote"),
        RewardId::Automatic(AutomaticReward::ModifyEmote) => {
            let emote = emote.ok_or("Choose an emote")?;
            emote
                .modified
                .iter()
                .find(|(own, _)| Some(*own) == modifier)
                .map(|(_, id)| Some(id.clone()))
                .ok_or("Choose how to change it")
        }
        _ if !reward.needs_text => Ok(None),
        _ => {
            let text = text.trim();
            if text.is_empty() {
                Err("Write a message")
            } else {
                Ok(Some(text.to_owned()))
            }
        }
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
fn RewardArt(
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
    let bits = state.bits;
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

    let balance = Signal::derive_local(move || {
        find_channel(channels, active.get()?)
            .and_then(|row| row.with(|channel| channel.points))
            .and_then(|points| points.balance)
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
    let tile_state = StoredValue::new_local(state.clone());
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
                if move || bits.get().is_some() {
                    text(class = "rewards-bits") {{move || format!("◆ {} Bits", format_balance(bits.get().unwrap_or_default()))}}
                }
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
                        text(class = "rewards-empty") {"This channel has no rewards for its points."}
                    }
                    row(class = "rewards-grid") {
                        for id in move || ids.get().unwrap_or_default(), key = |id: &RewardId| *id {
                            RewardTile(
                                state = tile_state.get_value(),
                                reward = Signal::derive_local(move || find(id)),
                                blocked = Signal::derive_local(move || {
                                    blocked(&find(id)?, balance.get(), subs_only.get(), now.get())
                                }),
                                ui = ui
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
                        blocked(&chosen.get()?, balance.get(), subs_only.get(), now.get())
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
    ui: RewardsUi,
) -> impl IntoView {
    let images = state.emotes.paths;
    let title =
        Signal::derive_local(move || reward.get().map_or_else(String::new, |reward| reward.title));
    let cost = Signal::derive_local(move || {
        reward
            .get()
            .map_or_else(String::new, |reward| format_balance(reward.cost))
    });
    view! {
        control(
            class = "reward",
            class:blocked = move || blocked.get().is_some(),
            tabindex = Focus::Sequential,
            a11y:label = move || format!(
                "{}, {} points{}",
                title.get(),
                cost.get(),
                blocked.get().map_or_else(String::new, |why| format!(", {why}"))
            ),
            on:click = move |_| ui.choose(reward.get_untracked().map(|reward| reward.id))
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
        reward.get().map(|reward| {
            reward_input(
                &reward,
                &ui.text.get(),
                emote.get().as_ref(),
                ui.modifier.get(),
            )
        })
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
                format!("Redeem for {}", format_balance(reward.cost))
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
                ui.text.set(String::new());
            }
        })
    };
    let on_key = Rc::clone(&redeem);
    let images = state.emotes.paths;
    let emote_state = StoredValue::new_local(state);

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
            if move || reward.get().is_some_and(|reward| reward.needs_text) {
                Input(
                    value = ui.text,
                    placeholder = "Your message",
                    class = "chat-input",
                    on:key_down = {
                        let redeem = Rc::clone(&on_key);
                        move |ev| on_enter(ev, || redeem())
                    }
                )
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
            control(
                class = "chat-send reward-redeem",
                class:disabled = move || !ready.get(),
                tabindex = Focus::Sequential,
                on:click = move |_| redeem()
            ) {{move || action.get()}}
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

#[cfg(test)]
mod tests {
    use super::*;

    fn reward(id: RewardId, state: RewardState) -> RewardView {
        RewardView {
            id,
            title: "Hydrate".to_owned(),
            prompt: None,
            cost: 500,
            color: 0,
            image: None,
            needs_text: false,
            state,
        }
    }

    #[test]
    fn a_reward_says_why_it_cannot_be_redeemed() {
        let custom = |state| reward(RewardId::Custom(1), state);
        let why = |reward: &RewardView, balance| blocked(reward, balance, false, 10_000);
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
        assert!(blocked(&reward, Some(500), false, 0).is_some());
        assert_eq!(blocked(&reward, Some(500), true, 0), None);
    }

    #[test]
    fn redeeming_waits_for_what_the_reward_needs() {
        let mut custom = reward(RewardId::Custom(1), RewardState::Available);
        assert_eq!(reward_input(&custom, "ignored", None, None), Ok(None));
        custom.needs_text = true;
        assert!(reward_input(&custom, "  ", None, None).is_err());
        assert_eq!(
            reward_input(&custom, " hi ", None, None),
            Ok(Some("hi".to_owned()))
        );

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
        assert!(reward_input(&choose, "", None, None).is_err());
        assert_eq!(
            reward_input(&choose, "", Some(&emote), None),
            Ok(Some("e1".to_owned()))
        );
        let modify = reward(
            RewardId::Automatic(AutomaticReward::ModifyEmote),
            RewardState::Available,
        );
        assert!(reward_input(&modify, "", Some(&emote), None).is_err());
        assert_eq!(
            reward_input(&modify, "", Some(&emote), Some(EmoteModifier::Flipped)),
            Ok(Some("e1_HF".to_owned()))
        );
    }
}
