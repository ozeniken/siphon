//! What the bar above the chat can show: one card at a time, of those the room
//! has right now.

use siphon_shared::riffle::ChatRoomView;
use siphon_shared::riffle::MessageId;
use siphon_shared::riffle::PredictionStatus;
use siphon_shared::riffle::PredictionView;
use siphon_shared::riffle::RaidView;

use crate::format::clock;
use crate::format::format_count;
use crate::format::format_duration_ms;

/// How long a raid that has left stays up.
const RAID_SHOWN_MS: i64 = 60_000;

/// One thing the bar can show. The order is the one the chevrons follow: what
/// is over soonest comes first.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Card {
    Raid,
    Prediction,
    Poll,
    HypeTrain,
    Pin,
    SharedChat,
}

impl Card {
    const ALL: [Self; 6] = [
        Self::Raid,
        Self::Prediction,
        Self::Poll,
        Self::HypeTrain,
        Self::Pin,
        Self::SharedChat,
    ];

    /// The cards `room` has. `now` is read only for a card that runs out by
    /// itself, so that nothing else follows the clock.
    pub fn of_room(
        room: &ChatRoomView,
        hidden_pin: Option<&MessageId>,
        now: impl Fn() -> i64,
    ) -> Vec<Self> {
        Self::ALL
            .into_iter()
            .filter(|card| match card {
                Self::Raid => room
                    .raid
                    .as_ref()
                    .is_some_and(|raid| raid_is_shown(raid, now())),
                Self::Prediction => room.prediction.is_some(),
                Self::Poll => room.poll.is_some(),
                Self::HypeTrain => room
                    .train
                    .as_ref()
                    .is_some_and(|train| train.expires_at_ms > now()),
                Self::Pin => room
                    .pinned
                    .as_ref()
                    .is_some_and(|pinned| hidden_pin != Some(&pinned.message.id)),
                Self::SharedChat => !room.shared_with.is_empty(),
            })
            .collect()
    }

    pub fn title(self, room: &ChatRoomView) -> String {
        match self {
            Self::Raid => room.raid.as_ref().map(|raid| {
                let verb = if raid.gone { "Raided" } else { "Raiding" };
                format!("{verb} {}", raid.target_display_name)
            }),
            Self::Prediction => room.prediction.as_ref().map(|found| found.title.clone()),
            Self::Poll => room.poll.as_ref().map(|poll| poll.title.clone()),
            Self::HypeTrain => room.train.as_ref().map(|train| {
                let name = if train.golden_kappa {
                    "Golden Kappa Train"
                } else {
                    "Hype Train"
                };
                format!("{name}, level {}", train.level)
            }),
            Self::Pin => room
                .pinned
                .as_ref()
                .map(|pinned| format!("Pinned by {}", pinned.pinned_by_display_name)),
            Self::SharedChat => Some("Shared chat".to_owned()),
        }
        .unwrap_or_default()
    }

    /// The short text beside the title. `now` is read only for a countdown.
    pub fn status(self, room: &ChatRoomView, now: impl Fn() -> i64) -> String {
        match self {
            Self::Raid => room.raid.as_ref().map(|raid| {
                if raid.gone {
                    "Left".to_owned()
                } else {
                    countdown(raid.goes_at_ms, now())
                }
            }),
            Self::Prediction => room
                .prediction
                .as_ref()
                .map(|found| prediction_status(found, now)),
            Self::Poll => room.poll.as_ref().map(|poll| {
                if !poll.active {
                    return "Ended".to_owned();
                }
                poll.ends_at_ms
                    .map_or_else(|| "Live".to_owned(), |ends| countdown(ends, now()))
            }),
            Self::HypeTrain => room
                .train
                .as_ref()
                .map(|train| countdown(train.expires_at_ms, now())),
            Self::Pin => room
                .pinned
                .as_ref()
                .and_then(|pinned| pinned.ends_at_ms)
                .map(|ends| format!("until {}", clock(ends))),
            Self::SharedChat => None,
        }
        .unwrap_or_default()
    }

    /// The line under the title, for a card that is told in one.
    pub fn note(self, room: &ChatRoomView) -> Option<String> {
        match self {
            Self::Raid => room.raid.as_ref().map(|raid| match raid.viewers {
                1 => "With 1 viewer".to_owned(),
                viewers => format!("With {} viewers", format_count(viewers)),
            }),
            Self::SharedChat => Some(format!("With {}", name_list(&room.shared_with))),
            Self::Prediction | Self::Poll | Self::HypeTrain | Self::Pin => None,
        }
    }
}

/// The card to show: the chosen one while the room has it, or else the first.
pub fn current(cards: &[Card], chosen: Option<Card>) -> Option<Card> {
    chosen
        .filter(|card| cards.contains(card))
        .or_else(|| cards.first().copied())
}

/// The card after `shown`, or before it. Past the end it starts over.
pub fn neighbour(cards: &[Card], shown: Card, forward: bool) -> Option<Card> {
    let at = cards.iter().position(|card| *card == shown)?;
    let step = if forward { 1 } else { cards.len() - 1 };
    cards.get((at + step) % cards.len()).copied()
}

fn prediction_status(prediction: &PredictionView, now: impl Fn() -> i64) -> String {
    match prediction.status {
        PredictionStatus::Active => {
            let Some(locks) = prediction.locks_at_ms else {
                return "Live".to_owned();
            };
            let now = now();
            if locks <= now {
                return "locking…".to_owned();
            }
            return format!("locks in {}", countdown(locks, now));
        }
        PredictionStatus::Locked => "Locked",
        PredictionStatus::ResolvePending => "Resolving…",
        PredictionStatus::Resolved => "Resolved",
        PredictionStatus::CancelPending => "Cancelling…",
        PredictionStatus::Canceled => "Cancelled",
    }
    .to_owned()
}

/// Whether a raid is about to leave or has just left. A streamer who closes the
/// page leaves a raid that neither goes nor is called off.
const fn raid_is_shown(raid: &RaidView, now_ms: i64) -> bool {
    now_ms - raid.goes_at_ms < RAID_SHOWN_MS
}

/// The time from `now_ms` to `at_ms`, rounded up so that it reaches zero when
/// the time does.
pub fn countdown(at_ms: i64, now_ms: i64) -> String {
    let left = u64::try_from(at_ms - now_ms).unwrap_or(0);
    format_duration_ms(left.div_ceil(1000) * 1000)
}

/// "A", "A and B", "A, B and C".
fn name_list(names: &[String]) -> String {
    match names {
        [] => String::new(),
        [only] => only.clone(),
        [first @ .., last] => format!("{} and {last}", first.join(", ")),
    }
}

#[cfg(test)]
mod tests {
    use siphon_shared::riffle::ChatRoomStatus;
    use siphon_shared::riffle::HypeTrainView;
    use siphon_shared::riffle::PollView;
    use siphon_shared::riffle::RoomModes;

    use super::*;

    fn room() -> ChatRoomView {
        ChatRoomView {
            channel: 7,
            status: ChatRoomStatus::Joined,
            room_state: RoomModes::default(),
            own_mod: false,
            own_vip: false,
            own_standing: siphon_shared::riffle::OwnStanding::default(),
            own_ban: None,
            shared_with: vec!["There".to_owned()],
            followed: Vec::new(),
            points_icon: None,
            pinned: None,
            prediction: None,
            poll: Some(PollView {
                id: "poll".to_owned(),
                title: "Which?".to_owned(),
                active: true,
                choices: Vec::new(),
                total_votes: 0,
                ends_at_ms: Some(30_000),
                multi_choice: false,
                extra_vote_cost: None,
                your_votes: Vec::new(),
            }),
            raid: Some(RaidView {
                target: 8,
                target_login: "other".to_owned(),
                target_display_name: "Other".to_owned(),
                viewers: 3,
                goes_at_ms: 90_000,
                gone: false,
            }),
            train: Some(HypeTrainView {
                level: 2,
                progress: 1,
                goal: 2,
                expires_at_ms: 120_000,
                golden_kappa: false,
            }),
            recent: Vec::new(),
        }
    }

    #[test]
    fn cards_leave_when_their_time_is_up() {
        let at = |now| Card::of_room(&room(), None, || now);
        assert_eq!(
            at(0),
            [Card::Raid, Card::Poll, Card::HypeTrain, Card::SharedChat]
        );
        assert_eq!(at(120_000), [Card::Raid, Card::Poll, Card::SharedChat]);
        // Never sent off and never called off.
        assert_eq!(at(150_000), [Card::Poll, Card::SharedChat]);
    }

    #[test]
    fn a_card_is_named_with_its_countdown() {
        let room = room();
        assert_eq!(Card::Raid.title(&room), "Raiding Other");
        assert_eq!(Card::Raid.status(&room, || 29_000), "01:01");
        assert_eq!(Card::HypeTrain.title(&room), "Hype Train, level 2");
        assert_eq!(Card::Poll.status(&room, || 0), "00:30");
        assert_eq!(Card::Raid.note(&room).as_deref(), Some("With 3 viewers"));
        assert_eq!(Card::SharedChat.note(&room).as_deref(), Some("With There"));
        assert_eq!(Card::Pin.title(&room), "", "there is none");
    }

    #[test]
    fn the_chosen_card_stays_while_the_room_has_it() {
        let cards = [Card::Raid, Card::Poll];
        assert_eq!(current(&cards, None), Some(Card::Raid));
        assert_eq!(current(&cards, Some(Card::Poll)), Some(Card::Poll));
        assert_eq!(current(&cards, Some(Card::Pin)), Some(Card::Raid));
        assert_eq!(current(&[], Some(Card::Pin)), None);
    }

    #[test]
    fn the_chevrons_go_round() {
        let cards = [Card::Raid, Card::Poll, Card::Pin];
        assert_eq!(neighbour(&cards, Card::Pin, true), Some(Card::Raid));
        assert_eq!(neighbour(&cards, Card::Raid, false), Some(Card::Pin));
        assert_eq!(neighbour(&cards, Card::Raid, true), Some(Card::Poll));
        assert_eq!(
            neighbour(&[Card::Pin], Card::Pin, false),
            Some(Card::Pin),
            "one card has nowhere to go"
        );
    }

    #[test]
    fn a_countdown_reaches_zero_when_the_time_is_up() {
        assert_eq!(countdown(61_000, 0), "01:01");
        assert_eq!(countdown(1, 0), "00:01");
        assert_eq!(countdown(0, 0), "00:00");
        assert_eq!(countdown(0, 5000), "00:00");
    }

    #[test]
    fn shared_chat_names_read_as_a_sentence() {
        let names = ["A", "B", "C"].map(str::to_owned);
        assert_eq!(name_list(&names[..1]), "A");
        assert_eq!(name_list(&names[..2]), "A and B");
        assert_eq!(name_list(&names), "A, B and C");
    }
}
