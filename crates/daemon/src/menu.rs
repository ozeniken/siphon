//! What a channel's menus show for the signed-in account: its rewards,
//! cheermotes, badges and emotes. Each is read when a window asks for it.

use std::rc::Rc;

use siphon_shared::riffle::Update;

use crate::app::App;
use crate::app::JobDone;
use crate::chat::image::ImageKey;
use crate::http::Client;
use crate::query::Auth;
use crate::utils::Generation;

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

    /// What the ids of the pictures in it stand for.
    fn pictures(&self) -> &[ImageKey];

    /// It as the windows get it.
    fn view(&self, channel: u64) -> Update;
}

struct Kept<T> {
    channel: u64,
    menu: T,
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
        self.0.push(Kept { channel, menu });
    }

    pub fn take(&mut self, channel: u64) -> Option<T> {
        let at = self.0.iter().position(|kept| kept.channel == channel)?;
        Some(self.0.swap_remove(at).menu)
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

    /// Keeps a menu that was just read, and sends it. The windows ask for the
    /// pictures they draw.
    pub(crate) fn keep_menu<T: Menu>(&mut self, channel: u64, menu: T) {
        for picture in menu.pictures() {
            self.know_picture(picture);
        }
        self.bus.publish(menu.view(channel));
        T::menus(self).insert(channel, menu);
    }
}
