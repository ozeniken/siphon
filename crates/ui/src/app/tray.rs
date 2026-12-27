//! What the message box is used for instead of a plain message: a cheer, or a
//! reward that takes a message. The strip above the box says what it is, what
//! it costs and what is wrong with it.

use std::collections::HashMap;
use std::rc::Rc;

use siphon_shared::riffle::AutomaticReward;
use siphon_shared::riffle::CheersView;
use siphon_shared::riffle::Currency;
use siphon_shared::riffle::MessageEffect;
use siphon_shared::riffle::Request;
use siphon_shared::riffle::RewardId;
use siphon_shared::riffle::RewardInput;
use siphon_shared::riffle::RewardView;
use zgui::prelude::*;
use zgui::reactive::LocalStorage;
use zgui::reactive::RwSignal;
use zgui::reactive::Signal;

use super::ActiveRoom;
use super::ICON_BITS;
use super::ICON_CLOSE;
use super::find_channel;
use super::format_balance;
use super::rewards::Purse;
use super::rewards::RewardArtProps;
use super::rewards::blocked;
use super::rewards::effect_name;
use super::rewards::price;
use crate::riffle::Redemption;
use crate::riffle::UiState;

/// The longest message Twitch takes.
const MAX_MESSAGE: usize = 500;

/// What sending the message box does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Tray {
    Cheer,
    /// A reward that takes nothing but a message.
    Reward(RewardId),
    GiantEmote {
        id: String,
        name: String,
    },
    Effect(MessageEffect),
}

impl Tray {
    /// The reward it redeems. A cheer is none.
    pub const fn reward(&self) -> Option<RewardId> {
        match self {
            Self::Cheer => None,
            Self::Reward(id) => Some(*id),
            Self::GiantEmote { .. } => Some(RewardId::Automatic(AutomaticReward::GiantEmote)),
            Self::Effect(_) => Some(RewardId::Automatic(AutomaticReward::MessageEffect)),
        }
    }

    /// What the daemon is asked to do, or what is wrong with the message.
    fn request(
        &self,
        channel: u64,
        offer: &Offer,
        text: &str,
        now_ms: i64,
    ) -> Result<Request, String> {
        let text = text.trim();
        if text.chars().count() > MAX_MESSAGE {
            return Err("The message is too long".to_owned());
        }
        if text.starts_with(['/', '.']) {
            return Err("A command can't be sent this way".to_owned());
        }
        if *self == Self::Cheer {
            let cheers = offer.cheers.as_ref().ok_or("Loading cheermotes…")?;
            let bits = cheers.price(text)?;
            if let Some(have) = offer.purse.bits.filter(|have| *have < u64::from(bits)) {
                return Err(format!("You have {} Bits", format_balance(have)));
            }
            return Ok(Request::SendCheer {
                channel,
                text: text.to_owned(),
                bits,
            });
        }
        let reward = offer
            .reward
            .as_ref()
            .ok_or("This reward is no longer available")?;
        if let Some(why) = blocked(reward, offer.purse, offer.subs_only, now_ms) {
            return Err(why);
        }
        let text = text.to_owned();
        if text.is_empty() && !matches!(self, Self::GiantEmote { .. }) {
            return Err("Write a message".to_owned());
        }
        Ok(Request::RedeemReward {
            channel,
            reward: reward.id,
            cost: reward.cost,
            input: Some(match self {
                Self::GiantEmote { id, .. } => RewardInput::GiantEmote {
                    emote: id.clone(),
                    text,
                },
                Self::Effect(effect) => RewardInput::Effect {
                    effect: *effect,
                    text,
                },
                Self::Cheer | Self::Reward(_) => RewardInput::Text(text),
            }),
        })
    }
}

/// What a tray is checked against.
#[derive(Clone, Default, PartialEq, Eq)]
struct Offer {
    reward: Option<RewardView>,
    cheers: Option<CheersView>,
    purse: Purse,
    subs_only: bool,
}

/// `text` without the cheermotes in it.
pub(super) fn without_cheers(cheers: &CheersView, text: &str) -> String {
    text.split_whitespace()
        .filter(|word| cheers.amounts(word).next().is_none())
        .collect::<Vec<_>>()
        .join(" ")
}

/// The tray of the room in the dock and how sending it is going.
#[derive(Clone, Copy)]
pub(super) struct TrayUi {
    pub tray: RwSignal<Option<Tray>, LocalStorage>,
    draft: RwSignal<String, LocalStorage>,
}

impl TrayUi {
    pub fn new(draft: RwSignal<String, LocalStorage>) -> Self {
        Self {
            tray: RwSignal::new_local(None),
            draft,
        }
    }

    /// Puts the message box to this use. What an earlier one came to is
    /// forgotten.
    pub fn open(self, state: &UiState, channel: u64, tray: Tray) {
        match tray.reward() {
            Some(reward) => state.forget_redemption(channel, reward),
            None => state.forget_cheer(channel),
        }
        self.tray.set(Some(tray));
    }

    /// The dock shows another room: what was written for this one goes too.
    pub fn leave(self) {
        if self.tray.with_untracked(Option::is_some) {
            self.tray.set(None);
            self.draft.set(String::new());
        }
    }

    /// Back to plain messages. The text stays, but for its cheermotes.
    fn cancel(self, state: &UiState, channel: Option<u64>) {
        if self.tray.with_untracked(|tray| *tray == Some(Tray::Cheer)) {
            let text = state.cheers.with_untracked(|all| {
                let cheers = all.get(&channel?)?.as_ref().ok()?;
                Some(without_cheers(cheers, &self.draft.get_untracked()))
            });
            if let Some(text) = text {
                self.draft.set(text);
            }
        }
        self.tray.set(None);
    }
}

/// What the message box needs to know of its tray.
#[derive(Clone, Copy)]
pub(super) struct TraySignals {
    /// What sending does now, or what is wrong. `None` without a tray.
    pub request: Signal<Option<Result<Request, String>>, LocalStorage>,
    pub progress: Signal<Option<Redemption>, LocalStorage>,
    offer: Signal<Offer, LocalStorage>,
}

impl TraySignals {
    pub fn new(
        ui: TrayUi,
        state: &UiState,
        room: ActiveRoom,
        now: RwSignal<i64, LocalStorage>,
    ) -> Self {
        let active = room.active;
        let (rewards, cheers, bits, channels) =
            (state.rewards, state.cheers, state.bits, state.channels);
        let offer = Signal::derive_local(move || {
            let (Some(channel), Some(tray)) = (active.get(), ui.tray.get()) else {
                return Offer::default();
            };
            let reward = rewards.with(|all| {
                let offered = &all.get(&channel)?.as_ref().ok()?.rewards;
                let id = tray.reward()?;
                offered.iter().find(|reward| reward.id == id).cloned()
            });
            Offer {
                reward,
                cheers: cheers.with(|all| all.get(&channel)?.as_ref().ok().cloned()),
                purse: Purse {
                    points: find_channel(channels, channel)
                        .and_then(|row| row.with(|channel| channel.points)?.balance),
                    bits: bits.get(),
                },
                subs_only: room
                    .with(|room| room.room_state.subs_only)
                    .unwrap_or_default(),
            }
        });
        let request = Signal::derive_local(move || {
            let tray = ui.tray.get()?;
            Some(tray.request(active.get()?, &offer.get(), &ui.draft.get(), now.get()))
        });
        let (redemptions, sent) = (state.redemptions, state.sent_cheers);
        let progress = Signal::derive_local(move || {
            let channel = active.get()?;
            ui.tray.get()?.reward().map_or_else(
                || sent.with(|all| all.get(&channel).cloned()),
                |reward| redemptions.with(|all| all.get(&(channel, reward)).cloned()),
            )
        });
        Self {
            request,
            progress,
            offer,
        }
    }

    pub fn waiting(self) -> bool {
        self.progress.get() == Some(Redemption::Waiting)
    }

    /// What the button beside the box says while a tray is open.
    pub fn action(self) -> String {
        if self.waiting() {
            return "Sending…".to_owned();
        }
        match self.request.get() {
            Some(Ok(Request::SendCheer { bits, .. })) => {
                format!("Cheer {}", format_balance(u64::from(bits)))
            }
            _ => self.offer.get().reward.map_or_else(
                || "Cheer".to_owned(),
                |reward| match reward.currency {
                    Currency::Points => "Redeem".to_owned(),
                    Currency::Bits => "Send".to_owned(),
                },
            ),
        }
    }
}

#[component]
#[allow(clippy::needless_pass_by_value)]
pub(super) fn TrayStrip(
    state: UiState,
    room: ActiveRoom,
    ui: TrayUi,
    signals: TraySignals,
) -> impl IntoView {
    let images = state.emotes.paths;
    let pictures = state.emote_pictures;
    let offer = signals.offer;
    let active = room.active;
    let reward = Signal::derive_local(move || offer.with(|offer| offer.reward.clone()));
    let title = Signal::derive_local(move || match ui.tray.get() {
        Some(Tray::Cheer) => match signals.request.get() {
            Some(Ok(Request::SendCheer { bits, .. })) => {
                format!("Cheering {} Bits", format_balance(u64::from(bits)))
            }
            _ => "Cheer".to_owned(),
        },
        Some(Tray::GiantEmote { name, .. }) => format!("Gigantify {name}"),
        Some(Tray::Effect(effect)) => effect_name(effect).to_owned(),
        _ => reward.get().map_or_else(String::new, |reward| reward.title),
    });
    let cost = Signal::derive_local(move || {
        reward
            .get()
            .map_or_else(String::new, |reward| price(reward.cost, reward.currency))
    });
    // A refusal says more than what is missing from the next try.
    let problem = Signal::derive_local(move || match signals.progress.get() {
        Some(Redemption::Refused(why)) => Some(why),
        Some(Redemption::Waiting) => None,
        _ => signals.request.get()?.err(),
    });
    let refused = Signal::derive_local(move || {
        matches!(signals.progress.get(), Some(Redemption::Refused(_)))
    });
    let prompt = Signal::derive_local(move || {
        reward
            .get()
            .and_then(|reward| reward.prompt)
            .filter(|prompt| !prompt.is_empty())
    });
    let giant = Signal::derive_local(move || {
        let Some(Tray::GiantEmote { id, .. }) = ui.tray.get() else {
            return None;
        };
        let image = pictures.with(|all: &Rc<HashMap<String, u128>>| all.get(&id).copied())?;
        images.with(|map| map.get(&image).cloned())
    });
    view! {
        row(class = "tray", a11y:label = move || title.get()) {
            if move || giant.get().is_some() {
                image(class = "tray-giant", src = move || giant.get())
            } else {
            if move || reward.get().is_some() {
                RewardArt(
                    images = images,
                    color = Signal::derive_local(move || reward.get().map_or(0, |reward| reward.color)),
                    image = Signal::derive_local(move || reward.get()?.image)
                )
            } else {
                vector(class = "tray-bits", prop:svg = ICON_BITS)
            }
            }
            column(class = "tray-about") {
                row(class = "tray-line") {
                    text(class = "tray-title") {{move || title.get()}}
                    text(class = "tray-cost") {{move || cost.get()}}
                }
                if move || prompt.get().is_some() {
                    text(class = "tray-note") {{move || prompt.get().unwrap_or_default()}}
                }
                if move || problem.get().is_some() {
                    text(class = "tray-problem", class:refused = move || refused.get()) {{move || problem.get().unwrap_or_default()}}
                }
            }
            control(
                class = "card-btn",
                tabindex = Focus::Sequential,
                a11y:label = "Cancel",
                on:click = move |_| ui.cancel(&state, active.get_untracked())
            ) {
                vector(class = "icon", prop:svg = ICON_CLOSE)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use siphon_shared::riffle::CheermoteView;
    use siphon_shared::riffle::RewardState;

    use super::*;

    fn offer() -> Offer {
        Offer {
            reward: Some(RewardView {
                id: RewardId::Automatic(AutomaticReward::MessageEffect),
                title: "Message Effects".to_owned(),
                prompt: None,
                cost: 20,
                currency: Currency::Bits,
                color: 0,
                image: None,
                needs_text: true,
                state: RewardState::Available,
            }),
            cheers: Some(CheersView {
                enabled: true,
                message_minimum: 1,
                cheermote_minimum: 1,
                cheermotes: vec![CheermoteView {
                    prefix: "Cheer".to_owned(),
                    tiers: vec![(1, None)],
                }],
            }),
            purse: Purse {
                points: Some(0),
                bits: Some(150),
            },
            subs_only: false,
        }
    }

    #[test]
    fn a_cheer_names_its_price() {
        let ask = |text: &str| Tray::Cheer.request(7, &offer(), text, 0);
        assert!(matches!(
            ask(" gg cheer100 Cheer50 "),
            Ok(Request::SendCheer { channel: 7, text, bits: 150 }) if text == "gg cheer100 Cheer50"
        ));
        assert_eq!(ask("cheer151").unwrap_err(), "You have 150 Bits");
        assert_eq!(ask("gg").unwrap_err(), "Choose an amount");
        assert!(ask("/me cheer100").is_err());
        assert!(ask(&format!("cheer1 {}", "x".repeat(500))).is_err());
    }

    #[test]
    fn a_reward_needs_a_message_and_a_giant_emote_does_not() {
        let effect = Tray::Effect(MessageEffect::CosmicAbyss);
        assert_eq!(
            effect.request(7, &offer(), " ", 0).unwrap_err(),
            "Write a message"
        );
        assert!(matches!(
            effect.request(7, &offer(), "hi", 0),
            Ok(Request::RedeemReward {
                cost: 20,
                input: Some(RewardInput::Effect {
                    effect: MessageEffect::CosmicAbyss,
                    ..
                }),
                ..
            })
        ));
        let giant = Tray::GiantEmote {
            id: "25".to_owned(),
            name: "Kappa".to_owned(),
        };
        assert!(giant.request(7, &offer(), "", 0).is_ok());
        let poor = Offer {
            purse: Purse {
                points: Some(500),
                bits: Some(5),
            },
            ..offer()
        };
        assert_eq!(giant.request(7, &poor, "", 0).unwrap_err(), "15 Bits short");
    }

    #[test]
    fn leaving_a_cheer_keeps_the_words() {
        let cheers = offer().cheers.unwrap();
        assert_eq!(
            without_cheers(&cheers, "Cheer100 well played cheer5"),
            "well played"
        );
    }
}
