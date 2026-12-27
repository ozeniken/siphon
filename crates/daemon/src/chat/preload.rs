//! The emotes somebody can type in a room, and their pictures, downloaded
//! before anybody uses one.

use std::collections::HashSet;
use std::collections::VecDeque;

use siphon_shared::riffle::ChatKind;
use siphon_shared::riffle::EmoteGroup;
use siphon_shared::riffle::EmoteScope;
use siphon_shared::riffle::ListedEmote;
use siphon_shared::riffle::Response;
use siphon_shared::riffle::RpcError;
use siphon_shared::riffle::Update;

use super::emote::EmoteMap;
use super::emote::Provider;
use super::emote::SetChange;
use super::image::ImageKey;
use crate::app::App;

/// Preloads running at once. A message's own pictures do not wait for them.
const AT_ONCE: usize = 8;

/// Codes one line about changed emotes names.
const NAMED: usize = 10;

/// The pictures waiting to be downloaded ahead, and the ones that are.
#[derive(Debug, Default)]
pub struct Preload {
    queue: VecDeque<ImageKey>,
    running: HashSet<ImageKey>,
}

impl App {
    /// Downloads the pictures of a set. Every room shares them.
    pub(super) fn preload(&mut self, emotes: &EmoteMap) {
        let images = &self.chat.images;
        self.chat.preload.queue.extend(
            emotes
                .values()
                .map(|emote| &emote.image)
                .filter(|image| !images.contains_key(image))
                .cloned(),
        );
        self.run_preloads();
    }

    fn run_preloads(&mut self) {
        while self.chat.preload.running.len() < AT_ONCE {
            let Some(image) = self.chat.preload.queue.pop_front() else {
                return;
            };
            if self.chat.images.contains_key(&image)
                || self.chat.images_pending.contains_key(&image)
            {
                continue;
            }
            self.chat.images_pending.insert(image.clone(), false);
            self.fetch_image(&image);
            self.chat.preload.running.insert(image);
        }
    }

    /// A picture landed, or could not be had. Once the last one has, the rooms'
    /// lists are worth asking for again.
    pub(super) fn on_preloaded(&mut self, image: &ImageKey) {
        if !self.chat.preload.running.remove(image) {
            return;
        }
        self.run_preloads();
        if self.chat.preload.running.is_empty() {
            for channel in self.room_ids() {
                self.publish_emotes_changed(channel);
            }
        }
    }

    pub(super) fn publish_emotes_changed(&self, channel: u64) {
        self.bus.publish(Update::ChatEmotesChanged { channel });
    }

    /// The third-party emotes that can be typed in a room, the account's own
    /// first.
    pub(crate) fn get_chat_emotes(&self, channel: u64) -> Result<Response, RpcError> {
        let room = self.chat.rooms.get(&channel).ok_or(RpcError::NotFound)?;
        if !self.config.chat_third_party_emotes {
            return Ok(Response::ChatEmotes(Vec::new()));
        }
        let own = Provider::ALL.map(|provider| {
            let own = self.chat.personal.own_from(provider);
            (EmoteScope::Own, provider, own)
        });
        let sets = [
            (EmoteScope::Channel, &room.emotes.sets),
            (EmoteScope::Global, &self.chat.globals.sets),
        ];
        let sets = sets.into_iter().flat_map(|(scope, sets)| {
            Provider::ALL.map(|provider| (scope, provider, vec![sets.of(provider)]))
        });
        let groups = own
            .into_iter()
            .chain(sets)
            .map(|(scope, provider, sets)| EmoteGroup {
                provider,
                scope,
                emotes: self.listed(&sets),
            })
            .filter(|group| !group.emotes.is_empty())
            .collect();
        Ok(Response::ChatEmotes(groups))
    }

    fn listed(&self, sets: &[&EmoteMap]) -> Vec<ListedEmote> {
        let mut emotes: Vec<ListedEmote> = sets
            .iter()
            .flat_map(|set| set.iter())
            .map(|(code, emote)| ListedEmote {
                code: code.to_string(),
                image: self.chat.images.get(&emote.image).map(|image| image.id),
            })
            .collect();
        emotes.sort_by_cached_key(|emote| emote.code.to_lowercase());
        emotes
    }

    /// Says in the chat which emotes came and went.
    pub(super) fn tell_emote_change(
        &mut self,
        channel: u64,
        provider: Provider,
        change: &SetChange,
    ) {
        let now = crate::time::now_ms();
        for (added, codes) in [(true, &change.added), (false, &change.removed)] {
            if codes.is_empty() {
                continue;
            }
            self.add_line(
                channel,
                format!("emotes:{now}:{provider:?}:{added}"),
                now,
                ChatKind::EmoteChange { provider, added },
                named(codes),
            );
        }
    }
}

/// The first few codes, and how many more there are.
fn named(codes: &[String]) -> String {
    let mut text = codes[..codes.len().min(NAMED)].join(" ");
    if let Some(more) = codes.len().checked_sub(NAMED).filter(|more| *more > 0) {
        text.push_str(&format!(" and {more} more"));
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_long_change_names_only_its_first_codes() {
        let codes: Vec<String> = (0..NAMED + 2).map(|number| format!("e{number}")).collect();
        assert_eq!(named(&codes[..2]), "e0 e1");
        assert_eq!(named(&codes), "e0 e1 e2 e3 e4 e5 e6 e7 e8 e9 and 2 more");
    }
}
