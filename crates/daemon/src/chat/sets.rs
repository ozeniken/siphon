//! Which third-party emote sets are being fetched, and what a fetched one
//! changes. The fetching and parsing is in `emote.rs`.

use std::collections::HashMap;
use std::collections::HashSet;
use std::num::NonZeroU64;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;
use std::time::Instant;

use siphon_shared::riffle::ChatUserView;

use super::emote::EmoteSet;
use super::emote::Provider;
use super::emote::Replaced;
use crate::app::App;
use crate::app::JobDone;

/// One provider set the daemon keeps.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum SetKey {
    Global(Provider),
    Room(u64, Provider),
    /// A chatter's 7TV personal set, by its id.
    Personal(String),
}

/// Where a load starts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Source {
    /// The disk copy when there is one, and then the network: it may have
    /// changed since.
    Disk,
    Network,
}

/// How a load went.
#[derive(Debug)]
pub enum SetAnswer {
    /// The disk copy. The provider has not been asked yet.
    Stored(EmoteSet),
    Fetched(EmoteSet),
    Failed,
}

#[derive(Debug)]
enum Load {
    /// `again` when the set changed while it was being fetched.
    Running {
        attempt: u32,
        again: bool,
    },
    Failed {
        retry_at: Instant,
        attempt: u32,
    },
}

/// The loads that are running or have to be tried again.
#[derive(Debug, Default)]
pub struct SetLoads(HashMap<SetKey, Load>);

impl SetLoads {
    const FIRST_RETRY: Duration = Duration::from_secs(15);
    const LONGEST_RETRY: Duration = Duration::from_secs(600);

    /// Notes a load of `key`. False when one is running, which then runs once
    /// more.
    fn begin(&mut self, key: &SetKey) -> bool {
        let attempt = match self.0.get_mut(key) {
            Some(Load::Running { again, .. }) => {
                *again = true;
                return false;
            }
            Some(Load::Failed { attempt, .. }) => *attempt,
            None => 0,
        };
        self.0.insert(
            key.clone(),
            Load::Running {
                attempt,
                again: false,
            },
        );
        true
    }

    /// Notes a finished load. Whether another has to follow at once.
    fn finish(&mut self, key: &SetKey, failed: bool, now: Instant) -> bool {
        let Some(Load::Running { attempt, again }) = self.0.remove(key) else {
            return false;
        };
        if failed && !again {
            let wait = Self::FIRST_RETRY
                .saturating_mul(1 << attempt.min(10))
                .min(Self::LONGEST_RETRY);
            self.0.insert(
                key.clone(),
                Load::Failed {
                    retry_at: now + wait,
                    attempt: attempt + 1,
                },
            );
        }
        again
    }

    pub fn running(&self, key: &SetKey) -> bool {
        matches!(self.0.get(key), Some(Load::Running { .. }))
    }

    fn due(&self, now: Instant) -> Vec<SetKey> {
        self.0
            .iter()
            .filter(|(_, load)| matches!(load, Load::Failed { retry_at, .. } if *retry_at <= now))
            .map(|(key, _)| key.clone())
            .collect()
    }

    pub fn next_retry(&self) -> Option<Instant> {
        self.0
            .values()
            .filter_map(|load| match load {
                Load::Failed { retry_at, .. } => Some(*retry_at),
                Load::Running { .. } => None,
            })
            .min()
    }

    pub fn forget_room(&mut self, channel: u64) {
        self.0
            .retain(|key, _| !matches!(key, SetKey::Room(id, _) if *id == channel));
    }

    pub fn clear(&mut self) {
        self.0.clear();
    }
}

impl App {
    /// Loads every global set, unless that was already asked for.
    pub(super) fn ensure_global_emotes(&mut self) {
        if !std::mem::replace(&mut self.chat.globals_requested, true) {
            for provider in Provider::ALL {
                self.load_set(SetKey::Global(provider), Source::Disk);
            }
        }
    }

    pub(super) fn start_room_emote_loads(&mut self, channel: u64) {
        self.ensure_global_emotes();
        for provider in Provider::ALL {
            self.load_set(SetKey::Room(channel, provider), Source::Disk);
        }
    }

    /// Fetches a set that changed at its provider.
    pub(super) fn refresh_set(&mut self, key: SetKey) {
        self.load_set(key, Source::Network);
    }

    /// Fetches again what could not be fetched.
    pub(super) fn retry_set_loads(&mut self, now: Instant) {
        for key in self.chat.set_loads.due(now) {
            if self.wants_set(&key) {
                self.load_set(key, Source::Network);
            } else {
                self.chat.set_loads.0.remove(&key);
            }
        }
    }

    /// Each set has its own job, so that one slow provider holds back nothing.
    fn load_set(&mut self, key: SetKey, from: Source) {
        if !self.chat.set_loads.begin(&key) {
            return;
        }
        let client = Rc::clone(&self.client);
        self.spawn_job(async move {
            let stored = match from {
                Source::Disk => super::emote::stored_set(&key).await,
                Source::Network => None,
            };
            let answer = match stored {
                Some(set) => SetAnswer::Stored(set),
                None => Box::pin(super::emote::fetch_set(&client, &key))
                    .await
                    .map_or(SetAnswer::Failed, SetAnswer::Fetched),
            };
            JobDone::ChatEmoteSet(key, answer)
        });
    }

    /// A set load landed: adopt it and redraw what it changes.
    pub(crate) fn on_emote_set(&mut self, key: SetKey, answer: SetAnswer) {
        let failed = matches!(answer, SetAnswer::Failed);
        let stored = matches!(answer, SetAnswer::Stored(_));
        let again = self.chat.set_loads.finish(&key, failed, Instant::now());
        match answer {
            SetAnswer::Stored(set) | SetAnswer::Fetched(set) => {
                // One for everybody who writes in a chat, and half have none.
                if !set.emotes.is_empty() || !matches!(key, SetKey::Personal(_)) {
                    tracing::info!(target: "chat", "emote set {key:?}: {} emotes", set.emotes.len());
                }
                self.adopt_set(&key, set, !stored);
            }
            SetAnswer::Failed => {
                tracing::info!(target: "chat", "emote set {key:?} unavailable, trying again later");
            }
        }
        if again || (stored && self.wants_set(&key)) {
            self.load_set(key, Source::Network);
        }
    }

    /// Whether anything still uses the set: its room may have closed, or the
    /// personal set may have been taken away.
    fn wants_set(&self, key: &SetKey) -> bool {
        self.config.chat_third_party_emotes
            && match key {
                SetKey::Global(_) => true,
                SetKey::Room(channel, _) => self.chat.rooms.contains_key(channel),
                SetKey::Personal(id) => self.chat.personal.has_set(id),
            }
    }

    /// Sends the messages of a room that have one of these codes in them again,
    /// and says that its list of emotes changed.
    fn republish_codes(&mut self, channel: u64, codes: &HashSet<Arc<str>>) {
        if codes.is_empty() {
            return;
        }
        self.republish_messages(channel, |msg| {
            msg.text.split_whitespace().any(|word| codes.contains(word))
        });
        self.publish_emotes_changed(channel);
    }

    fn adopt_set(&mut self, key: &SetKey, set: EmoteSet, fetched: bool) {
        self.preload(set.emotes.values().map(|emote| emote.image.clone()));
        match key {
            SetKey::Global(provider) => {
                if *provider == Provider::Ffz {
                    self.chat.globals.ffz_supporters = set.supporters;
                    // Messages that arrived before the list did.
                    let senders: Vec<ChatUserView> = self
                        .chat
                        .rooms
                        .values()
                        .flat_map(|room| room.messages.values())
                        .map(|msg| msg.sender.clone())
                        .collect();
                    for sender in &senders {
                        if let Some(owner) = self.note_ffz_supporter(sender) {
                            self.republish_owner_messages(owner);
                        }
                    }
                }
                let sets = &mut self.chat.globals.sets;
                let Replaced { redrawn, .. } = sets.replace(*provider, set.emotes, fetched);
                self.record_global_emotes(*provider);
                for channel in self.room_ids() {
                    self.republish_codes(channel, &redrawn);
                }
            }
            SetKey::Room(channel, provider) => {
                let Some(room) = self.chat.rooms.get_mut(channel) else {
                    return;
                };
                if *provider == Provider::SevenTv {
                    room.emotes.seven_tv_set_id = set.seven_tv_id;
                }
                let sets = &mut room.emotes.sets;
                let Replaced { redrawn, told } = sets.replace(*provider, set.emotes, fetched);
                self.record_room_emotes(*channel, *provider);
                self.republish_codes(*channel, &redrawn);
                self.tell_emote_change(*channel, *provider, &told);
            }
            SetKey::Personal(id) => {
                for owner in self.chat.personal.set_loaded(id, set.emotes) {
                    self.record_personal(owner);
                    self.republish_owner_messages(owner);
                    if NonZeroU64::new(owner) == self.chat.account_id {
                        for channel in self.room_ids() {
                            self.publish_emotes_changed(channel);
                        }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_failed_load_is_retried_later_each_time() {
        let mut loads = SetLoads::default();
        let key = SetKey::Room(1, Provider::Ffz);
        let now = Instant::now();
        for wait in [15, 30, 60] {
            assert!(loads.begin(&key));
            assert!(!loads.finish(&key, true, now));
            assert_eq!(loads.next_retry(), Some(now + Duration::from_secs(wait)));
            assert_eq!(loads.due(now), []);
            assert_eq!(
                loads.due(now + Duration::from_secs(wait)),
                [SetKey::Room(1, Provider::Ffz)]
            );
        }
        assert!(loads.begin(&key));
        assert!(!loads.finish(&key, false, now));
        assert_eq!(loads.next_retry(), None);
    }

    #[test]
    fn a_change_during_a_load_loads_once_more() {
        let mut loads = SetLoads::default();
        let key = SetKey::Personal("a".to_owned());
        assert!(loads.begin(&key));
        assert!(!loads.begin(&key));
        assert!(!loads.begin(&key));
        assert!(loads.finish(&key, false, Instant::now()));
        assert!(loads.begin(&key));
        assert!(!loads.finish(&key, false, Instant::now()));
    }
}
