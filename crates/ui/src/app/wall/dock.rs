//! The chat beside the streams: which one it shows, and what is open in it.

use std::cell::Cell;
use std::cell::RefCell;
use std::num::NonZeroU64;
use std::rc::Rc;

use siphon_shared::few::FewMap;
use siphon_shared::riffle::ChatRowId;
use siphon_shared::riffle::MessageId;
use zgui::prelude::*;
use zgui::reactive::LocalStorage;
use zgui::reactive::RwSignal;

use crate::app::chat::ChatReplyDraft;
use crate::app::chat::SentChat;
use crate::app::composer::SentHistory;
use crate::app::rewards::RewardsUi;
use crate::app::tray::TrayUi;

/// Which chat the dock shows, and whether it is there at all.
#[derive(Clone)]
pub(in crate::app) struct ChatDock {
    /// The channel whose tab was picked.
    pub(in crate::app) active: RwSignal<Option<u64>, LocalStorage>,
    /// The channel whose chat is in the dock.
    pub(in crate::app) shown: RwSignal<Option<u64>, LocalStorage>,
    /// Channels with their chat open and no video. They are not members.
    pub(in crate::app) only: RwSignal<Vec<u64>, LocalStorage>,
    /// Whether the channel being looked up is for its chat only.
    pub(in crate::app) wanted: Rc<Cell<bool>>,
    /// The chat of the past broadcast is on top, and not one of the channels'.
    pub(in crate::app) past: RwSignal<bool, LocalStorage>,
    /// The channel in the dock and its broadcast, while its live stream is behind:
    /// its chat then goes back with it.
    pub(in crate::app) rewound: RwSignal<Option<(u64, NonZeroU64)>, LocalStorage>,
    /// The live chat is wanted all the same, until the stream is live again.
    pub(in crate::app) keep_live: RwSignal<bool, LocalStorage>,
    /// Whether the dock is open in full screen.
    pub(in crate::app) open: RwSignal<bool, LocalStorage>,
    /// Whether it is put away outside full screen.
    pub(in crate::app) closed: RwSignal<bool, LocalStorage>,
    /// Whether the list stays at its newest message.
    pub(in crate::app) following: RwSignal<bool, LocalStorage>,
    /// Whether the reader is away from it.
    pub(in crate::app) away: RwSignal<bool, LocalStorage>,
    /// Unread counts per non-active channel.
    pub(in crate::app) unread: RwSignal<Rc<FewMap<u64, u32>>, LocalStorage>,
    /// The newest message seen per channel (id and time), for the unread effect.
    pub(in crate::app) seen: Rc<RefCell<FewMap<u64, (ChatRowId, i64)>>>,
    /// Whether the search in the saved chat is open in the dock.
    pub(in crate::app) searching: RwSignal<bool, LocalStorage>,
    /// Told when the search is asked for, which may be open already.
    pub(in crate::app) search_again: Trigger,
}

impl ChatDock {
    pub(super) fn new() -> Self {
        Self {
            active: RwSignal::new_local(None),
            shown: RwSignal::new_local(None),
            only: RwSignal::new_local(Vec::new()),
            wanted: Rc::default(),
            past: RwSignal::new_local(true),
            rewound: RwSignal::new_local(None),
            keep_live: RwSignal::new_local(false),
            open: RwSignal::new_local(false),
            closed: RwSignal::new_local(false),
            following: RwSignal::new_local(true),
            away: RwSignal::new_local(false),
            unread: RwSignal::new_local(Rc::new(FewMap::new())),
            seen: Rc::default(),
            searching: RwSignal::new_local(false),
            search_again: Trigger::new(),
        }
    }

    /// Forgets that a channel's chat was open without its video.
    pub(super) fn forget(&self, id: u64) {
        if self.only.with_untracked(|only| only.contains(&id)) {
            self.only.update(|only| only.retain(|other| *other != id));
        }
    }
}

/// What somebody is doing in the room that the dock shows.
#[derive(Clone)]
pub(in crate::app) struct RoomUi {
    /// The room the dock last showed.
    of: Rc<Cell<Option<u64>>>,
    /// The composer's text.
    pub(in crate::app) draft: RwSignal<String, LocalStorage>,
    /// The reply being composed, if any.
    pub(in crate::app) reply: RwSignal<Option<ChatReplyDraft>, LocalStorage>,
    /// The message last sent, until it can no longer be refused.
    pub(in crate::app) sent: Rc<RefCell<Option<SentChat>>>,
    /// The messages Up and Down bring back.
    pub(in crate::app) history: Rc<RefCell<SentHistory>>,
    /// Whether the emote picker is open.
    pub(in crate::app) emote_picker: RwSignal<bool, LocalStorage>,
    /// What the composer sends instead of a plain message.
    pub(in crate::app) tray: TrayUi,
    /// The rewards panel.
    pub(in crate::app) rewards: RewardsUi,
    /// The thread (root message id) open in the dock panel, if any.
    pub(in crate::app) thread: RwSignal<Option<MessageId>, LocalStorage>,
    /// Pin message id hidden for yourself (client-local; a new pin shows).
    pub(in crate::app) hidden_pin: RwSignal<Option<MessageId>, LocalStorage>,
    /// The outcome a bet is being placed on: `(prediction_id, outcome_id)`.
    pub(in crate::app) bet_outcome: RwSignal<Option<(String, String)>, LocalStorage>,
    /// The bet amount being typed.
    pub(in crate::app) bet_amount: RwSignal<String, LocalStorage>,
    /// The choice a vote is about to go to: `(poll_id, choice_id)`.
    pub(in crate::app) poll_pick: RwSignal<Option<(String, String)>, LocalStorage>,
}

impl RoomUi {
    pub(super) fn new() -> Self {
        let draft = RwSignal::new_local(String::new());
        Self {
            of: Rc::default(),
            draft,
            reply: RwSignal::new_local(None),
            sent: Rc::default(),
            history: Rc::default(),
            emote_picker: RwSignal::new_local(false),
            tray: TrayUi::new(draft),
            rewards: RewardsUi::new(),
            thread: RwSignal::new_local(None),
            hidden_pin: RwSignal::new_local(None),
            bet_outcome: RwSignal::new_local(None),
            bet_amount: RwSignal::new_local(String::new()),
            poll_pick: RwSignal::new_local(None),
        }
    }

    /// Closes what belongs to one room when the dock shows another.
    pub(in crate::app) fn turn_to(&self, room: Option<u64>) {
        if self.of.replace(room) != room {
            self.reply.set(None);
            self.thread.set(None);
            self.bet_outcome.set(None);
            self.poll_pick.set(None);
            self.rewards.close();
            self.emote_picker.set(false);
            self.tray.leave();
        }
    }
}
