//! The emotes somebody can type in a room, and their pictures, downloaded
//! before anybody uses one.

use std::collections::VecDeque;

use siphon_shared::few::Few as _;
use siphon_shared::riffle::ChatKind;
use siphon_shared::riffle::EmoteGroup;
use siphon_shared::riffle::EmoteScope;
use siphon_shared::riffle::ListedEmote;
use siphon_shared::riffle::PictureId;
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
    running: Vec<PictureId>,
}

impl App {
    /// Downloads these pictures. Every room shares them.
    pub(crate) fn preload(&mut self, pictures: impl IntoIterator<Item = ImageKey>) {
        for picture in pictures {
            self.know_picture(&picture);
            self.chat.preload.queue.push_back(picture);
        }
        self.run_preloads();
    }

    fn run_preloads(&mut self) {
        while self.chat.preload.running.len() < AT_ONCE {
            let Some(image) = self.chat.preload.queue.pop_front() else {
                return;
            };
            if self.want_picture(&image) {
                self.chat.preload.running.push(image.id());
            }
        }
    }

    /// A picture is here, or could not be had.
    pub(crate) fn on_preloaded(&mut self, image: PictureId) {
        if self.chat.preload.running.drop_item(&image) {
            self.run_preloads();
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
                emotes: Self::listed(&sets),
            })
            .filter(|group| !group.emotes.is_empty())
            .collect();
        Ok(Response::ChatEmotes(groups))
    }

    fn listed(sets: &[&EmoteMap]) -> Vec<ListedEmote> {
        let mut emotes: Vec<ListedEmote> = sets
            .iter()
            .flat_map(|set| set.iter())
            .map(|(code, emote)| ListedEmote {
                code: code.to_string(),
                image: emote.image.id(),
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
                now,
                ChatKind::EmoteChange { provider, added },
                named(codes),
            );
        }
    }
}

/// The first few codes, and how many more there are.
fn named(codes: &[String]) -> String {
    let text = codes[..codes.len().min(NAMED)].join(" ");
    match codes.len().checked_sub(NAMED) {
        None | Some(0) => text,
        Some(more) => format!("{text} and {more} more"),
    }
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
