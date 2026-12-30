//! The pictures that chat draws: badges and cheermotes, and what they change in the
//! messages that are here already.

use std::collections::HashSet;
use std::num::NonZeroU64;
use std::rc::Rc;

use super::history::Event;
use super::history::Scope;
use super::image::ImageKey;
use super::image::TwitchEmoteId;
use super::room::Room;
use super::twitch_art;
use crate::app::App;
use crate::app::JobDone;

/// What chat keeps about the pictures every room shares.
pub(super) struct Art {
    /// Whether the global badges and cheermotes are loaded or loading.
    requested: bool,
    /// The pictures behind an Emote Party message.
    pub(super) party: [ImageKey; 5],
}

impl Art {
    pub(super) fn new() -> Self {
        Self {
            requested: false,
            party: party_pictures(),
        }
    }
}

impl App {
    /// Something in a chat draws this picture: downloads it, and keeps it with
    /// the saved chat.
    pub(crate) fn draw_picture(&mut self, picture: &ImageKey) {
        self.record_picture(picture);
        self.want_picture(picture);
    }

    /// Loads Twitch's global badges and cheermotes once; a room's own come
    /// with its join query. The third-party switch leaves them alone.
    #[allow(
        clippy::large_futures,
        reason = "a cold set-loading job; the future is awaited once in a detached job"
    )]
    pub(super) fn load_global_art(&mut self) {
        if !self.chat.art.requested {
            self.chat.art.requested = true;
            let client = Rc::clone(&self.client);
            self.spawn_job(async move {
                JobDone::ChatGlobalArtLoaded(twitch_art::load_global(&client).await.map(Box::new))
            });
        }
    }

    /// The global badges and cheermotes landed. Failing, the next room to join
    /// asks again.
    pub(crate) fn on_global_art_loaded(&mut self, art: Option<Box<twitch_art::TwitchArt>>) {
        match art {
            Some(art) => self.on_chat_art_loaded(None, *art),
            None => self.chat.art.requested = false,
        }
    }

    /// Badges and cheermotes landed, global (`None`) or one room's.
    pub(crate) fn on_chat_art_loaded(&mut self, channel: Option<u64>, art: twitch_art::TwitchArt) {
        let channels: Vec<u64> = if let Some(channel) = channel {
            let Some(room) = self.chat.rooms.get_mut(&channel) else {
                return;
            };
            room.emotes.twitch = art;
            let art = Box::new(room.emotes.twitch.clone());
            self.record(|| Event::Art(Scope::Room(channel), art));
            vec![channel]
        } else {
            self.chat.globals.twitch = art;
            self.record(|| {
                let art = Box::new(self.chat.globals.twitch.clone());
                Event::Art(Scope::Everywhere, art)
            });
            self.room_ids()
        };
        for channel in channels {
            let icon = self
                .chat
                .rooms
                .get(&channel)
                .and_then(|room| room.emotes.twitch.points_icon.clone());
            if let Some(icon) = icon {
                self.draw_picture(&icon);
                self.publish_room_state(channel);
            }
            self.republish_messages(channel, |_| true);
        }
    }

    /// The third-party toggle moved (config already updated by the caller):
    /// turning on starts the loads; either way the rings re-segment.
    pub(crate) fn chat_third_party_toggled(&mut self, on: bool) {
        if on {
            self.ensure_global_emotes();
            self.discover_own_seven_tv_personal();
            for channel in self.room_ids() {
                self.start_room_emote_loads(channel);
            }
            // Chatters on screen were not looked up while it was off.
            let senders: HashSet<NonZeroU64> = self
                .chat
                .rooms
                .values()
                .flat_map(|room| room.messages.values())
                .filter_map(|msg| msg.sender.id)
                .chain(
                    self.chat
                        .rooms
                        .values()
                        .flat_map(Room::redemptions)
                        .filter_map(|redemption| redemption.user.id),
                )
                .collect();
            for sender in senders {
                self.want_cosmetic(sender);
            }
        } else {
            self.chat.set_loads.clear();
            self.chat.globals_requested = false;
        }
        for channel in self.room_ids() {
            self.publish_emotes_changed(channel);
            self.republish_messages(channel, |_| true);
        }
    }
}

/// What falls behind an Emote Party message: Twitch's own choice.
fn party_pictures() -> [ImageKey; 5] {
    let emote = |id| ImageKey::TwitchEmote(TwitchEmoteId::Number(id));
    let gem = |bits| {
        ImageKey::from(format!(
            "https://d3aqoihi2n8ty8.cloudfront.net/actions/cheer/dark/static/{bits}/2.png"
        ))
    };
    [
        emote(81_273),
        emote(62_835),
        emote(58_127),
        gem(5_000),
        gem(10_000),
    ]
}
