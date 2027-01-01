//! What is on the wall and how it is arranged. All of it is the window's own.

use std::sync::Arc;
use std::sync::Mutex;

use siphon_shared::few::Few as _;
use siphon_shared::few::FewMap;
use siphon_shared::riffle::ChannelView;
use siphon_shared::riffle::QualityRef;
use siphon_shared::riffle::StreamKey;
use siphon_shared::settings::ClientSettings;
use siphon_shared::settings::Speed;
use zgui::prelude::*;
use zgui::reactive::LocalStorage;
use zgui::reactive::RwSignal;
use zgui::reactive::Signal;

use super::catch_up::CatchUpWish;
use super::catch_up::Pace;
use super::engine::subject;
use super::layout;
use super::raid::RaidsUi;
use super::sync::SyncUi;
use super::sync::aligned_group;
use super::sync::sync_color_of;
use super::vods::PastBroadcast;
use crate::renderer::VideoRect;

mod controls;
mod dock;
mod past;
mod screen;
mod sound;
mod tiles;

use self::controls::Controls;
pub(super) use self::controls::DragAction;
pub(super) use self::controls::TileDrag;
use self::dock::ChatDock;
use self::dock::RoomUi;
use self::past::PastPlay;
use self::screen::ScreenUse;
use self::sound::Mixer;
use self::tiles::Tiles;
pub(super) use self::tiles::video_rect;

/// The largest number of streams the wall holds.
pub const WALL_CAP: usize = 32;

/// A page of the Watch tab where something to play is picked.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) enum Browse {
    /// Every channel.
    Channels,
    /// The past broadcasts of one.
    Vods(u64),
}

/// The Watch wall's local state. It is client-side: nothing here changes
/// the daemon, it decides which live streams the wall shows and how their
/// groups are arranged.
#[derive(Clone)]
pub(super) struct Wall {
    /// The channels on it, in display order.
    pub(super) order: RwSignal<Vec<u64>, LocalStorage>,
    /// The primary streams, which are larger than the others: at most
    /// [`layout::MAX_PRIMARY`], the one made primary last at the end.
    pub(super) primary: RwSignal<Vec<u64>, LocalStorage>,
    /// The page that is open over what plays. With nothing playing there is
    /// always one.
    pub(super) browse: RwSignal<Option<Browse>, LocalStorage>,
    /// The paused streams. The tick pauses their players.
    pub(super) paused: RwSignal<Vec<u64>, LocalStorage>,
    /// The streams whose catch-up is not [`CatchUpWish::Auto`].
    pub(super) catch_up: RwSignal<FewMap<u64, CatchUpWish>, LocalStorage>,
    /// The quality picked for each stream, by its id at Twitch. One without an
    /// entry is on Auto: the default watch quality, or a lower one while the
    /// connection to the daemon is too slow.
    pub(super) quality: RwSignal<FewMap<u64, Box<str>>, LocalStorage>,
    /// How many qualities each stream is lowered by, because this PC cannot keep up
    /// (see [`Strain`](super::strain::Strain)).
    pub(super) strained: RwSignal<FewMap<u64, u8>, LocalStorage>,
    pub(super) past: PastPlay,
    pub(super) chat: ChatDock,
    pub(super) room: RoomUi,
    pub(super) raids: RaidsUi,
    pub(super) sound: Mixer,
    pub(super) sync: SyncUi,
    pub(super) controls: Controls,
    pub(super) screen: ScreenUse,
    pub(super) tiles: Tiles,
    pub(super) settings: RwSignal<ClientSettings, LocalStorage>,
}

impl Wall {
    pub(super) fn new(
        settings: RwSignal<ClientSettings, LocalStorage>,
        rects: Arc<Mutex<FewMap<u64, VideoRect>>>,
    ) -> Self {
        Self {
            order: RwSignal::new_local(Vec::new()),
            primary: RwSignal::new_local(Vec::new()),
            browse: RwSignal::new_local(None),
            paused: RwSignal::new_local(Vec::new()),
            catch_up: RwSignal::new_local(FewMap::new()),
            quality: RwSignal::new_local(FewMap::new()),
            strained: RwSignal::new_local(FewMap::new()),
            past: PastPlay::new(),
            chat: ChatDock::new(),
            room: RoomUi::new(),
            raids: RaidsUi::new(),
            sound: Mixer::new(settings),
            sync: SyncUi::new(),
            controls: Controls::new(),
            screen: ScreenUse::new(settings),
            tiles: Tiles::new(rects),
            settings,
        }
    }

    /// The streams with a picture: the recording that plays, or else the live
    /// members. Read without subscribing.
    pub(super) fn shown_of(&self, live: &[u64]) -> Vec<u64> {
        self.past.playing.with_untracked(|past| {
            past.as_ref()
                .map_or_else(|| live.to_vec(), |past| vec![past.channel()])
        })
    }

    /// The wall's channels in display order, read without subscribing. An
    /// offline one stays for its chat.
    pub(super) fn members(&self, channels: &[RwSignal<ChannelView, LocalStorage>]) -> Vec<u64> {
        let known: Vec<u64> = channels
            .iter()
            .map(|row| row.with_untracked(|c| c.id))
            .collect();
        self.order.with_untracked(|order| wall_order(&known, order))
    }

    /// The members that are live: the ones with a picture.
    pub(super) fn live_members(
        &self,
        channels: &[RwSignal<ChannelView, LocalStorage>],
    ) -> Vec<u64> {
        // Every channel is read once, and not once for each member.
        let (known, live): (Vec<u64>, Vec<bool>) = channels
            .iter()
            .map(|row| row.with_untracked(|channel| (channel.id, channel.live)))
            .unzip();
        let mut members = self.order.with_untracked(|order| wall_order(&known, order));
        members.retain(|id| {
            let mut rows = known.iter().zip(&live);
            rows.any(|(known, live)| known == id && *live)
        });
        members
    }

    /// The one of `shown` that has the window to itself, in the mini player or
    /// filling the screen. Read without subscribing.
    fn alone(&self, shown: &[u64]) -> Option<u64> {
        if self.screen.mini.on().get_untracked() {
            let stream = self.screen.mini_stream.get_untracked();
            return self
                .primary
                .with_untracked(|primary| subject(shown, stream, primary));
        }
        self.screen
            .filled
            .get_untracked()
            .filter(|filled| shown.contains(filled))
    }

    /// The ones of `shown` with a tile now.
    pub(super) fn on_screen(&self, shown: &[u64]) -> Vec<u64> {
        self.alone(shown)
            .map_or_else(|| shown.to_vec(), |alone| vec![alone])
    }

    /// The one of `shown` that comes before the others, wherever the pointer is.
    pub(super) fn main_stream(&self, shown: &[u64]) -> Option<u64> {
        self.alone(shown).or_else(|| {
            self.primary
                .with_untracked(|primary| subject(shown, None, primary))
        })
    }

    pub(super) fn small_transcodes(&self) -> bool {
        self.settings
            .with_untracked(|settings| settings.small_transcodes)
    }

    /// Whether a stream may use transcodes: one of several that is not primary, when
    /// the setting allows it.
    pub(super) fn takes_transcodes(&self, id: u64) -> bool {
        self.small_transcodes()
            && self.tiles.several.get()
            && !self.primary.with_untracked(|primary| primary.contains(&id))
    }

    /// The ones of `tiles` that stand beside a primary one.
    pub(super) fn auxiliary(&self, tiles: &[u64]) -> Vec<u64> {
        self.primary
            .with_untracked(|primary| auxiliary(tiles, primary))
    }

    /// Makes a stream primary, or no longer. When there is no room for another,
    /// it takes the place of the one made primary last. `shown` are the streams with
    /// a picture.
    pub(super) fn toggle_primary(&self, channels: &[RwSignal<ChannelView, LocalStorage>], id: u64) {
        let shown = self.live_members(channels);
        let mut primary = self.primary.get_untracked();
        if primary.contains(&id) {
            primary.retain(|other| *other != id);
        } else {
            primary.retain(|other| shown.contains(other));
            if primary.len() >= layout::MAX_PRIMARY {
                self.primary.set(primary);
                self.swap_with_primary(channels, id);
                return;
            }
            primary.push(id);
        }
        self.primary.set(primary);
    }

    /// Has an auxiliary stream trade places with the stream made primary last.
    fn swap_with_primary(&self, channels: &[RwSignal<ChannelView, LocalStorage>], id: u64) {
        let shown = self.live_members(channels);
        let other = self.primary.with_untracked(|primary| {
            let mut shown_primary = primary.iter().filter(|other| shown.contains(other));
            (!primary.contains(&id))
                .then(|| shown_primary.next_back().copied())
                .flatten()
        });
        if let Some(other) = other {
            self.swap(channels, id, other);
        }
    }

    /// Makes a stream large: in the place of the one made primary last, or as the
    /// first primary one.
    pub(super) fn enlarge(&self, channels: &[RwSignal<ChannelView, LocalStorage>], id: u64) {
        let shown = self.live_members(channels);
        let primary = self.primary.get_untracked();
        if primary.contains(&id) {
            return;
        }
        if primary.iter().any(|other| shown.contains(other)) {
            self.swap_with_primary(channels, id);
        } else {
            self.toggle_primary(channels, id);
        }
    }

    /// Has two streams trade places, which makes one primary that takes the place
    /// of a primary one. If that one is the only one heard, the other is from now on.
    pub(super) fn swap(&self, channels: &[RwSignal<ChannelView, LocalStorage>], a: u64, b: u64) {
        let trade = |ids: &mut Vec<u64>| {
            for id in ids {
                if *id == a {
                    *id = b;
                } else if *id == b {
                    *id = a;
                }
            }
        };
        let mut order = self.members(channels);
        if a == b || !order.contains(&a) || !order.contains(&b) {
            return;
        }
        trade(&mut order);
        self.order.set(order);
        self.primary
            .with_untracked(|primary| self.sound.pass_solo(primary, (a, b)));
        self.primary.update(trade);
    }

    /// Opens a channel's chat, without its video.
    pub(super) fn open_chat(&self, channels: &[RwSignal<ChannelView, LocalStorage>], id: u64) {
        let open = self.chat.only.with_untracked(|chats| chats.contains(&id));
        if !open && !self.members(channels).contains(&id) {
            self.chat.only.update(|chats| chats.push(id));
        }
        self.chat.active.set(Some(id));
        self.chat.past.set(false);
        self.chat.closed.set(false);
    }

    pub(super) fn add(&self, channels: &[RwSignal<ChannelView, LocalStorage>], id: u64) {
        let members = self.members(channels);
        let live = self.live_members(channels);
        if members.contains(&id) || live.len() >= WALL_CAP {
            return;
        }
        self.chat.forget(id);
        self.sound.recall_volume(id);
        let mut order = members;
        order.push(id);
        make_room(&mut order, id, &live);
        self.order.set(order);
    }

    pub(super) fn remove(&self, channels: &[RwSignal<ChannelView, LocalStorage>], id: u64) {
        self.chat.forget(id);
        let members = self.members(channels);
        if !members.contains(&id) {
            if self.chat.active.get_untracked() == Some(id) {
                self.chat.active.set(None);
            }
            return;
        }
        let rest: Vec<u64> = members.into_iter().filter(|member| *member != id).collect();
        self.order.set(rest);
        self.primary
            .update(|primary| primary.retain(|other| *other != id));
        self.forget_stream(id);
    }

    /// Gives the place of `from` to `to`, which is then as large, as silent and as
    /// much in front as `from` was. With both on the wall, `from` only leaves it.
    pub(super) fn replace(
        &self,
        channels: &[RwSignal<ChannelView, LocalStorage>],
        from: u64,
        to: u64,
    ) {
        let mut order = self.members(channels);
        if from == to || !order.contains(&from) {
            return;
        }
        if self.chat.active.get_untracked() == Some(from) {
            self.chat.active.set(Some(to));
        }
        if order.contains(&to) {
            self.remove(channels, from);
            return;
        }
        let hand_over = |ids: &mut Vec<u64>| {
            for id in ids {
                if *id == from {
                    *id = to;
                }
            }
        };
        self.chat.forget(to);
        self.sound.recall_volume(to);
        self.sound.hand_over(from, to);
        self.screen.hand_over(from, to);
        self.primary.update(hand_over);
        hand_over(&mut order);
        self.order.set(order);
        self.forget_stream(from);
    }

    /// Drops what was set for a stream that has left the wall.
    fn forget_stream(&self, id: u64) {
        self.tiles.heights.borrow_mut().remove(&id);
        if self.screen.filled.get_untracked() == Some(id) {
            self.screen.filled.set(None);
        }
        self.set_paused(id, false);
        self.sound.forget(id);
        self.set_catch_up(id, CatchUpWish::Auto);
        self.set_sync_color(id, None);
        if self.chat.active.get_untracked() == Some(id) {
            self.chat.active.set(None);
        }
    }

    /// Puts a stream on the wall, in front if it is not there yet, and opens its
    /// chat.
    pub(super) fn promote(&self, channels: &[RwSignal<ChannelView, LocalStorage>], id: u64) {
        let mut order = self.members(channels);
        self.chat.forget(id);
        self.sound.recall_volume(id);
        if !order.contains(&id) {
            order.insert(0, id);
            make_room(&mut order, id, &self.live_members(channels));
        }
        self.order.set(order);
        self.chat.active.set(Some(id));
    }

    pub(super) fn is_paused(&self, id: u64) -> bool {
        self.paused.with_untracked(|paused| paused.contains(&id))
    }

    pub(super) fn set_paused(&self, id: u64, paused: bool) {
        if self.is_paused(id) != paused {
            self.toggle_paused(id);
        }
    }

    pub(super) fn toggle_paused(&self, id: u64) {
        self.paused.update(|paused| {
            if !paused.drop_item(&id) {
                paused.push(id);
            }
        });
    }

    /// Forgets the pauses of streams that are gone: the next broadcast plays.
    pub(super) fn keep_paused(&self, kept: impl Fn(&u64) -> bool) {
        let gone = |id: &u64| !kept(id);
        if self.paused.with_untracked(|paused| paused.iter().any(gone)) {
            self.paused.update(|paused| paused.retain(|id| !gone(id)));
        }
    }

    /// The stream a channel's tile plays: the channel in the picked quality, or
    /// in the default one. A past broadcast is the only tile there is.
    pub(super) fn stream_key(&self, id: u64) -> StreamKey {
        self.past.playing.get_untracked().map_or_else(
            || StreamKey::new(id, self.quality_of(id)),
            |past| self.past_key(&past),
        )
    }

    /// What a past broadcast is opened with.
    pub(super) fn past_key(&self, past: &PastBroadcast) -> StreamKey {
        past.key(self.quality_of(past.channel()))
    }

    fn quality_of(&self, id: u64) -> Option<QualityRef> {
        let quality = self
            .quality
            .with_untracked(|picked| picked.get(&id).cloned());
        let default = || {
            self.settings
                .with_untracked(|settings| settings.watch_quality.quality_ref())
        };
        quality.map(QualityRef::Exact).or_else(default)
    }

    /// Picks a stream's quality; `None` is Auto. The tick opens it.
    pub(super) fn set_quality(&self, id: u64, quality: Option<Box<str>>) {
        if self
            .quality
            .with_untracked(|picked| picked.get(&id) == quality.as_ref())
        {
            return;
        }
        self.quality.update(|picked| {
            match quality {
                Some(quality) => picked.insert(id, quality),
                None => picked.remove(&id),
            };
        });
    }

    /// Puts a past broadcast in the place of the streams, or takes it away. It goes
    /// on where it was left. A speed picked for what played before does not go for it.
    pub(super) fn set_past(&self, past: Option<PastBroadcast>) {
        self.past.note();
        if let Some(past) = &past {
            let at_ms = self
                .past
                .places
                .with_untracked(|places| past.resumes_at(places));
            self.past.at.set(at_ms);
        }
        let old = self.past.channel();
        for id in [old, past.as_ref().map(PastBroadcast::channel)]
            .into_iter()
            .flatten()
        {
            self.set_catch_up(id, CatchUpWish::Auto);
        }
        self.past.playing.set(past);
    }

    /// How a stream with this wish catches up, or would if it was asked to.
    pub(super) fn pace(&self, wish: CatchUpWish) -> Pace {
        match wish {
            CatchUpWish::At(speed) if speed > Speed::NORMAL => Pace::Picked(speed),
            _ => Pace::UpTo(
                self.settings
                    .with_untracked(|settings| settings.catch_up_speed),
            ),
        }
    }

    /// Plays a stream at a speed the user picked. Normal is what it is without.
    pub(super) fn pick_speed(&self, id: u64, speed: Speed) {
        let wish = if speed == Speed::NORMAL {
            CatchUpWish::Held
        } else {
            CatchUpWish::At(speed)
        };
        self.ask_catch_up(id, wish);
    }

    pub(super) fn toggle_catch_up(&self, id: u64) {
        self.ask_catch_up(id, self.catch_up_wish(id).toggled());
    }

    /// What the user wants for a stream goes for its whole sync group, which
    /// stays together.
    pub(super) fn ask_catch_up(&self, id: u64, wish: CatchUpWish) {
        self.set_catch_up(id, wish);
        let members = self.sync.groups.with_untracked(|groups| {
            sync_color_of(groups, id).map(|color| groups[color].members().to_vec())
        });
        for member in members.unwrap_or_default() {
            self.set_catch_up(member, wish);
        }
    }

    /// Ends a catch-up that is over for a stream, and for those it is lined up
    /// with: they are there with the first of them.
    pub(super) fn settle_catch_up(&self, id: u64, wish: CatchUpWish) {
        self.set_catch_up(id, wish);
        let aligned = self.sync.groups.with_untracked(|groups| {
            aligned_group(groups, id).map(|group| group.aligned().to_vec())
        });
        for member in aligned.unwrap_or_default() {
            self.set_catch_up(member, wish);
        }
    }

    /// Gives streams that were just lined up one wish. One that is held holds the
    /// others too.
    pub(super) fn level_catch_up(&self, ids: &[u64]) {
        let wishes = || ids.iter().map(|id| self.catch_up_wish(*id));
        let held = wishes().find(|wish| !wish.runs());
        let Some(wish) = held.or_else(|| wishes().max_by_key(|wish| *wish != CatchUpWish::Auto))
        else {
            return;
        };
        for id in ids {
            self.set_catch_up(*id, wish);
        }
    }

    /// How many seconds behind live the user wants a stream, or `None` for as
    /// close as it gets.
    pub(super) fn live_target(&self, id: u64) -> Option<u8> {
        self.settings
            .with_untracked(|settings| settings.channel(id).live_target)
    }

    /// Sets that, and goes there.
    pub(super) fn set_live_target(&self, id: u64, seconds: Option<u8>) {
        crate::settings::update(self.settings, |settings| {
            let mut prefs = settings.channel(id);
            prefs.live_target = seconds;
            settings.set_channel(id, prefs);
        });
        self.ask_catch_up(id, CatchUpWish::On);
    }

    pub(super) fn catch_up_wish(&self, id: u64) -> CatchUpWish {
        self.catch_up
            .with_untracked(|wishes| wishes.get(&id).copied().unwrap_or_default())
    }

    pub(super) fn set_catch_up(&self, id: u64, wish: CatchUpWish) {
        if self.catch_up_wish(id) == wish {
            return;
        }
        self.catch_up.update(|wishes| {
            if wish == CatchUpWish::Auto {
                wishes.remove(&id);
            } else {
                wishes.insert(id, wish);
            }
        });
    }

    /// Whether a stream is being kept at the live edge, for its controls.
    pub(super) fn catching_up(&self, id: u64) -> Signal<bool, LocalStorage> {
        let wishes = self.catch_up;
        Signal::derive_local(move || {
            let wish = wishes.with(|wishes| wishes.get(&id).copied().unwrap_or_default());
            wish.runs()
        })
    }
}

/// The members with a tile: the live ones, or while none is, the one whose chat
/// is open. `members` holds each with whether it is live.
pub(super) fn shown_tiles(members: &[(u64, bool)], chat: Option<u64>) -> Vec<u64> {
    let ids = |live_only: bool| -> Vec<u64> {
        members
            .iter()
            .filter(|(_, live)| *live || !live_only)
            .map(|(id, _)| *id)
            .collect()
    };
    let live = ids(true);
    if live.is_empty() {
        subject(&ids(false), chat, &[]).into_iter().collect()
    } else {
        live
    }
}

/// Takes channels off a wall that holds too many: offline ones first, never
/// `keep` before the others.
fn make_room(order: &mut Vec<u64>, keep: u64, live: &[u64]) {
    while order.len() > WALL_CAP {
        let offline = order
            .iter()
            .rposition(|id| *id != keep && !live.contains(id));
        order.remove(offline.unwrap_or(order.len() - 1));
    }
}

/// The channels of `order` that are in `known`, each once.
pub(super) fn wall_order(known: &[u64], order: &[u64]) -> Vec<u64> {
    let mut out: Vec<u64> = Vec::new();
    for id in order {
        if out.len() < WALL_CAP && known.contains(id) && !out.contains(id) {
            out.push(*id);
        }
    }
    out
}

/// The wall members whose audio should be audible right now: unmuted, and
/// either nobody is soloed or this member is soloed (DAW mixer routing). The mini
/// player and a video that fills the screen sound like what they show.
pub(super) fn audible_ids(wall: &Wall, members: &[u64]) -> Vec<u64> {
    if let Some(alone) = wall.alone(members) {
        return std::iter::once(alone)
            .filter(|id| !wall.sound.is_muted(*id))
            .collect();
    }
    wall.sound.audible(members)
}

/// The ones of `tiles` that are not primary, while another one is.
pub(super) fn auxiliary(tiles: &[u64], primary: &[u64]) -> Vec<u64> {
    if !tiles.iter().any(|id| primary.contains(id)) {
        return Vec::new();
    }
    let others = tiles.iter().filter(|id| !primary.contains(id));
    others.copied().collect()
}

/// The wall's members, then the channels with only their chat open.
pub(super) fn with_chats(mut members: Vec<u64>, chats: &[u64]) -> Vec<u64> {
    let others: Vec<u64> = chats
        .iter()
        .copied()
        .filter(|id| !members.contains(id))
        .collect();
    members.extend(others);
    members
}

#[cfg(test)]
mod tests {

    use super::*;

    #[test]
    fn the_wall_holds_only_known_channels_in_their_order() {
        let known = [1, 2, 3];
        assert_eq!(wall_order(&known, &[]), [0; 0], "nothing chosen yet");
        assert_eq!(wall_order(&known, &[3, 2, 3]), [3, 2]);
        assert_eq!(wall_order(&known, &[9, 3]), [3], "one left");
    }

    #[test]
    fn an_offline_channel_has_a_tile_only_while_nothing_is_live() {
        let wall = [(1, false), (2, true), (3, true)];
        assert_eq!(shown_tiles(&wall, Some(1)), [2, 3]);
        let ended = [(1, false), (2, false)];
        assert_eq!(shown_tiles(&ended, Some(2)), [2]);
        assert_eq!(shown_tiles(&ended, None), [1]);
        assert_eq!(shown_tiles(&[], Some(2)), [0; 0]);
    }

    #[test]
    fn a_full_wall_closes_an_offline_chat_first() {
        let cap = WALL_CAP as u64;
        let mut order: Vec<u64> = (0..=cap).collect();
        let live: Vec<u64> = (1..=cap).filter(|id| *id != 4).collect();
        make_room(&mut order, 0, &live);
        assert_eq!(order.len(), WALL_CAP);
        assert!(!order.contains(&4), "4 was offline");
        order.insert(0, 100);
        let live = order[1..].to_vec();
        make_room(&mut order, 100, &live);
        assert_eq!(order.len(), WALL_CAP);
        assert_eq!(order[0], 100);
        assert!(!order.contains(&cap), "the last one goes");
    }

    #[test]
    fn a_stream_is_auxiliary_only_beside_a_primary_one() {
        assert_eq!(auxiliary(&[1, 2, 3], &[2]), [1, 3]);
        assert_eq!(auxiliary(&[1, 2, 3], &[]), [0; 0]);
        assert_eq!(
            auxiliary(&[1, 3], &[2]),
            [0; 0],
            "the primary one is offline"
        );
        assert_eq!(with_chats(vec![1, 2], &[2, 7]), [1, 2, 7]);
    }
}
