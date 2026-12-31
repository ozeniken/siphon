//! The card about somebody in a chat, which is open or not.

use std::num::NonZeroU64;
use std::rc::Rc;

use siphon_shared::riffle::ChatAuthor;
use siphon_shared::riffle::ChatQuery;
use siphon_shared::riffle::ChatUserView;
use siphon_shared::riffle::Request;
use siphon_shared::riffle::UserCardView;
use zgui::prelude::*;
use zgui::reactive::LocalStorage;
use zgui::reactive::RwSignal;
use zgui::reactive::StoredValue;

use crate::riffle::ChatSearch;
use crate::riffle::IntentSender;

/// Whom a card is about, as far as the chat says it.
#[derive(Clone, PartialEq, Eq)]
pub struct Whom {
    /// The channel in whose chat they were clicked.
    pub channel: u64,
    pub login: String,
    pub display_name: String,
    /// How their name looks there. `None` for somebody who was only named.
    pub look: Option<ChatUserView>,
}

impl Whom {
    /// The writer of a message.
    pub fn sender(channel: u64, sender: &ChatUserView) -> Self {
        Self {
            channel,
            login: sender.login.clone(),
            display_name: sender.display_name.clone(),
            look: Some(sender.clone()),
        }
    }
}

/// The one card there is.
#[derive(Clone, Copy)]
pub struct UserCard {
    pub whom: RwSignal<Option<Whom>, LocalStorage>,
    /// What Twitch says about them, or why that could not be read. `None` until
    /// it is here.
    pub read: RwSignal<Option<Result<Rc<UserCardView>, String>>, LocalStorage>,
    /// What they said in that channel.
    pub said: StoredValue<ChatSearch, LocalStorage>,
    intents: StoredValue<IntentSender, LocalStorage>,
}

impl UserCard {
    pub fn new(intents: IntentSender) -> Self {
        Self {
            whom: RwSignal::new_local(None),
            read: RwSignal::new_local(None),
            said: StoredValue::new_local(ChatSearch::new()),
            intents: StoredValue::new_local(intents),
        }
    }

    /// Opens the card about `whom`. One that is open about them stays as it is.
    pub fn open(self, whom: Whom) {
        if self.is_about(whom.channel, &whom.login) {
            return;
        }
        let request = Request::GetUserCard {
            channel: whom.channel,
            login: whom.login.clone(),
        };
        let (channel, id) = (whom.channel, whom.look.as_ref().and_then(|look| look.id));
        self.read.set(None);
        self.said.with_value(ChatSearch::clear);
        self.whom.set(Some(whom));
        self.intents.with_value(|intents| intents.send(request));
        if let Some(id) = id {
            self.ask_said(channel, id);
        }
    }

    pub fn close(self) {
        if self.whom.with_untracked(Option::is_some) {
            self.whom.set(None);
        }
    }

    /// Asks for the page of messages before the ones that are here.
    pub fn ask_older(self) {
        self.said
            .with_value(|said| self.intents.with_value(|intents| said.ask_older(intents)));
    }

    /// What was asked about somebody. The card can be about another by now.
    pub fn answer(self, channel: u64, login: &str, read: Result<Box<UserCardView>, String>) {
        if !self.is_about(channel, login) {
            return;
        }
        // Somebody who was only named is known by their id from here on.
        if let Ok(card) = &read {
            self.ask_said(channel, card.id);
        }
        self.read.set(Some(read.map(|card| Rc::new(*card))));
    }

    fn is_about(self, channel: u64, login: &str) -> bool {
        self.whom.with_untracked(|open| {
            open.as_ref()
                .is_some_and(|open| open.channel == channel && open.login == login)
        })
    }

    fn ask_said(self, channel: u64, id: NonZeroU64) {
        let query = ChatQuery {
            channel: Some(channel),
            from: Some(ChatAuthor::Id(id)),
            text: String::new(),
            before: None,
        };
        self.said
            .with_value(|said| self.intents.with_value(|intents| said.ask(query, intents)));
    }
}
