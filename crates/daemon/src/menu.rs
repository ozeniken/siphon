//! What a channel's menus show for the signed-in account: its rewards,
//! cheermotes, badges and emotes. Each is read when a window asks for it, and
//! sent again as its pictures land.

use std::rc::Rc;

use siphon_shared::riffle::Update;

use crate::app::App;
use crate::app::JobDone;
use crate::chat::image::ImageKey;
use crate::http::Client;
use crate::persisted::Auth;
use crate::utils::Generation;

/// Pictures that land before a menu is sent again, so that a hundred of them
/// don't send it a hundred times.
const PICTURES_PER_UPDATE: usize = 25;

/// Something that is read from Twitch for one channel.
pub trait ChannelRead: Sized {
    /// What the log calls it.
    const NAME: &'static str;
    /// Told to the person when nobody is signed in.
    const SIGNED_OUT: &'static str;
    /// Told to the person when the read failed.
    const FAILED: &'static str;

    fn read(
        client: &Client,
        auth: &Auth,
        channel: u64,
        login: &str,
    ) -> impl Future<Output = Result<Self, String>>;

    /// What [`App::finish_read`] is called with once the read is over.
    fn done(epoch: Generation, channel: u64, result: Result<Self, String>) -> JobDone;

    /// Tells the windows why there is nothing to show.
    fn failed(channel: u64, why: String) -> Update;

    fn keep(self, app: &mut App, channel: u64);
}

/// Something with pictures that a window shows for one channel.
pub trait Menu: Sized {
    fn menus(app: &mut App) -> &mut Menus<Self>;

    fn pictures(&self) -> impl Iterator<Item = &ImageKey>;

    /// It as the windows get it. `picture` finds the ones that are here.
    fn view(&self, channel: u64, picture: impl Fn(&ImageKey) -> Option<u128>) -> Update;
}

struct Kept<T> {
    channel: u64,
    menu: T,
    /// Pictures that landed since it was last sent.
    landed: usize,
}

/// The menus of the few channels that somebody looked at.
pub struct Menus<T>(Vec<Kept<T>>);

impl<T> Default for Menus<T> {
    fn default() -> Self {
        Self(Vec::new())
    }
}

impl<T> Menus<T> {
    pub fn get(&self, channel: u64) -> Option<&T> {
        let kept = self.0.iter().find(|kept| kept.channel == channel)?;
        Some(&kept.menu)
    }

    pub fn insert(&mut self, channel: u64, menu: T) {
        self.remove(channel);
        self.0.push(Kept {
            channel,
            menu,
            landed: 0,
        });
    }

    pub fn remove(&mut self, channel: u64) {
        self.0.retain(|kept| kept.channel != channel);
    }

    pub fn clear(&mut self) {
        self.0.clear();
    }
}

impl App {
    /// Starts to read one channel's `T`. False when nobody is signed in, which
    /// the windows are told.
    pub(crate) fn start_read<T: ChannelRead>(&mut self, channel: u64) -> bool {
        let Some((login, auth)) = self.channel_auth(channel) else {
            self.bus
                .publish(T::failed(channel, T::SIGNED_OUT.to_owned()));
            return false;
        };
        let client = Rc::clone(&self.client);
        let epoch = self.watchpoints.epoch();
        self.spawn_job(async move {
            let result = Box::pin(T::read(&client, &auth, channel, &login)).await;
            T::done(epoch, channel, result)
        });
        true
    }

    pub(crate) fn finish_read<T: ChannelRead>(
        &mut self,
        epoch: Generation,
        channel: u64,
        result: Result<T, String>,
    ) {
        if epoch != self.watchpoints.epoch() {
            return;
        }
        match result {
            Ok(read) => read.keep(self, channel),
            Err(error) => {
                tracing::info!(target: "menu", "no {} for {channel}: {error}", T::NAME);
                self.bus.publish(T::failed(channel, T::FAILED.to_owned()));
            }
        }
    }

    /// Keeps a menu that was just read, asks for its pictures and sends it.
    pub(crate) fn keep_menu<T: Menu>(&mut self, channel: u64, menu: T) {
        for picture in menu.pictures() {
            self.kick_emote_image(picture);
        }
        self.send_menu(channel, &menu);
        T::menus(self).insert(channel, menu);
    }

    fn send_menu<T: Menu>(&self, channel: u64, menu: &T) {
        let picture = |key: &ImageKey| self.chat.images.get(key).map(|image| image.id);
        self.bus.publish(menu.view(channel, picture));
    }

    /// A picture landed, or will not: the menus that show it get it.
    pub(crate) fn on_menu_picture<T: Menu>(&mut self, key: &ImageKey) {
        let mut menus = std::mem::take(T::menus(self));
        for kept in &mut menus.0 {
            if !kept.menu.pictures().any(|picture| picture == key) {
                continue;
            }
            kept.landed += 1;
            let waiting = kept
                .menu
                .pictures()
                .any(|picture| self.chat.images_pending.contains_key(picture));
            if !waiting || kept.landed >= PICTURES_PER_UPDATE {
                kept.landed = 0;
                self.send_menu(kept.channel, &kept.menu);
            }
        }
        *T::menus(self) = menus;
    }
}

#[cfg(all(test, not(miri)))]
mod tests {
    use super::*;
    use crate::app::tests::app;
    use crate::chat::emote::CachedImage;
    use crate::cheers::CheerList;

    fn sent(app: &App) -> usize {
        let pending = app.bus.take_pending().into_iter();
        pending
            .filter(|broadcast| matches!(broadcast.update, Update::Cheers { .. }))
            .count()
    }

    #[compio::test]
    async fn a_menu_is_sent_again_once_its_pictures_are_here() {
        let mut app = app();
        let keys: [ImageKey; 2] = ["a".into(), "b".into()];
        app.keep_menu(7, CheerList::with_pictures(keys.to_vec()));
        assert_eq!(sent(&app), 1);
        assert!(
            keys.iter()
                .all(|key| app.chat.images_pending.contains_key(key))
        );

        let image = CachedImage { id: 1, size: None };
        app.on_emote_image_cached(&"other".into(), Some(image));
        app.on_emote_image_cached(&keys[0], Some(image));
        assert_eq!(sent(&app), 0, "one is still on its way");
        app.on_emote_image_cached(&keys[1], None);
        assert_eq!(sent(&app), 1, "the last one will not come");
    }
}
