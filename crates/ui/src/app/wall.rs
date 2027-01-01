//! What is on the wall and how it is arranged. All of it is the window's own.

use std::cell::Cell;
use std::cell::RefCell;
use std::num::NonZeroU16;
use std::num::NonZeroU64;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::PoisonError;
use std::time::Duration;

use siphon_shared::few::Few as _;
use siphon_shared::few::FewMap;
use siphon_shared::places::Places;
use siphon_shared::riffle::APP_ID;
use siphon_shared::riffle::ChannelView;
use siphon_shared::riffle::ChatRowId;
use siphon_shared::riffle::MessageId;
use siphon_shared::riffle::QualityRef;
use siphon_shared::riffle::StreamKey;
use siphon_shared::settings::ClientSettings;
use siphon_shared::settings::Speed;
use zgui::geom::Device;
use zgui::geom::DevicePx;
use zgui::geom::Rect;
use zgui::prelude::*;
use zgui::reactive::LocalStorage;
use zgui::reactive::RwSignal;
use zgui::reactive::Signal;

use super::catch_up::CatchUpWish;
use super::catch_up::Pace;
use super::chat::ChatReplyDraft;
use super::chat::SentChat;
use super::composer::SentHistory;
use super::engine::subject;
use super::layout;
use super::mini;
use super::raid::RaidsUi;
use super::rewards::RewardsUi;
use super::save_part::Picked;
use super::sound::Outputs;
use super::sync::SYNC_COLORS;
use super::sync::SyncGroup;
use super::sync::aligned_group;
use super::sync::sync_color_of;
use super::tray::TrayUi;
use super::vods::PastBroadcast;
use super::watch::Playback;
use super::watch::Readout;
use crate::chain::StandIn;
use crate::decode::AudioTap;
use crate::renderer::VideoRect;

/// The largest number of streams the wall holds.
pub const WALL_CAP: usize = 32;

/// How long a volume has to stay the same before it is written to disk.
const VOLUME_REST: Duration = Duration::from_millis(400);

/// How often the place in a past broadcast is written to disk while it plays.
const PLACE_EVERY: Duration = Duration::from_secs(30);

/// A page of the Watch tab where something to play is picked.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) enum Browse {
    /// Every channel.
    Channels,
    /// The past broadcasts of one.
    Vods(u64),
}

/// What dragging a tile onto another does.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum DragAction {
    /// They trade places.
    Swap,
    /// They play in sync, with the groups they are in, or stop if they do already.
    Sync,
}

/// A tile being dragged, and the one under the pointer.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct TileDrag {
    pub(super) id: u64,
    pub(super) action: DragAction,
    pub(super) over: Option<u64>,
}

/// The Watch wall's local state. It is client-side: nothing here changes
/// the daemon, it decides which live streams the wall shows and how their
/// groups are arranged.
#[derive(Clone)]
pub(super) struct Wall {
    /// The past broadcast that plays in place of the live streams, which come
    /// back once it is closed.
    pub(super) past: RwSignal<Option<PastBroadcast>, LocalStorage>,
    /// Where it is, in broadcast milliseconds: a new connection plays on from
    /// there.
    pub(super) past_at: Rc<Cell<u64>>,
    /// The part of it to save as a file.
    pub(super) part: Picked,
    /// Where each past broadcast goes on, and when that was last written down.
    pub(super) places: RwSignal<Places, LocalStorage>,
    place_noted: Rc<Cell<Option<std::time::Instant>>>,
    /// The chat from then is on top, and not one of the channels'.
    pub(super) past_chat: RwSignal<bool, LocalStorage>,
    /// The channel whose chat is in the dock.
    pub(super) dock_chat: RwSignal<Option<u64>, LocalStorage>,
    /// That channel and its broadcast, while its live stream is behind: its chat
    /// then goes back with it.
    pub(super) rewound: RwSignal<Option<(u64, NonZeroU64)>, LocalStorage>,
    /// The live chat is wanted all the same, until the stream is live again.
    pub(super) keep_live_chat: RwSignal<bool, LocalStorage>,
    /// The page that is open over what plays. With nothing playing there is
    /// always one.
    pub(super) browse: RwSignal<Option<Browse>, LocalStorage>,
    /// The channels on it, in display order.
    pub(super) order: RwSignal<Vec<u64>, LocalStorage>,
    /// The stream under the pointer.
    pub(super) pointed: RwSignal<Option<u64>, LocalStorage>,
    /// The primary streams, which are larger than the others: at most
    /// [`layout::MAX_PRIMARY`], the one made primary last at the end.
    pub(super) primary: RwSignal<Vec<u64>, LocalStorage>,
    /// Channels with their chat open and no video. They are not members.
    pub(super) chats: RwSignal<Vec<u64>, LocalStorage>,
    /// Whether the channel being looked up is for its chat only.
    pub(super) chat_wanted: Rc<Cell<bool>>,
    /// The stream whose video fills the screen, and whether all of them did
    /// before it.
    pub(super) filled: RwSignal<Option<u64>, LocalStorage>,
    pub(super) back_to_all: Rc<Cell<bool>>,
    /// The tile being dragged onto another.
    pub(super) drag: RwSignal<Option<TileDrag>, LocalStorage>,
    /// Where the pointer is during that, in the window.
    pub(super) drag_at: RwSignal<(f32, f32), LocalStorage>,
    /// How high each stream is drawn, in device pixels, for its quality.
    pub(super) heights: Rc<RefCell<FewMap<u64, Option<NonZeroU16>>>>,
    /// More than one stream is drawn.
    pub(super) several: Rc<Cell<bool>>,
    /// The audio sync groups, one for each color (see [`sync`]).
    pub(super) groups: RwSignal<[SyncGroup; SYNC_COLORS.len()], LocalStorage>,
    /// The paused streams. The tick pauses their players.
    pub(super) paused: RwSignal<Vec<u64>, LocalStorage>,
    pub(super) muted: RwSignal<FewMap<u64, bool>, LocalStorage>,
    pub(super) solo: RwSignal<FewMap<u64, bool>, LocalStorage>,
    /// The volume of each stream that is or was on the wall.
    pub(super) gain: RwSignal<FewMap<u64, f32>, LocalStorage>,
    /// The volumes set by hand that are not in the settings file yet, in the
    /// order they were set, and when the last one was.
    unsaved_volumes: Rc<RefCell<(Vec<u64>, Option<std::time::Instant>)>>,
    pub(super) pan: RwSignal<FewMap<u64, f32>, LocalStorage>,
    pub(super) active_chat: RwSignal<Option<u64>, LocalStorage>,
    pub(super) chat_open: RwSignal<bool, LocalStorage>,
    /// The composer's text.
    pub(super) chat_draft: RwSignal<String, LocalStorage>,
    /// The reply being composed, if any.
    pub(super) reply_draft: RwSignal<Option<ChatReplyDraft>, LocalStorage>,
    /// The message last sent, until it can no longer be refused.
    pub(super) sent_chat: Rc<RefCell<Option<SentChat>>>,
    /// The messages Up and Down bring back.
    pub(super) sent_history: Rc<RefCell<SentHistory>>,
    /// Whether the emote picker is open.
    pub(super) emote_picker: RwSignal<bool, LocalStorage>,
    /// The room the dock last showed: what the three fields around this one
    /// name belongs to it.
    pub(super) dock_room: Rc<Cell<Option<u64>>>,
    /// The thread (root message id) open in the dock panel, if any.
    pub(super) open_thread: RwSignal<Option<MessageId>, LocalStorage>,
    /// Pin message id hidden for yourself (client-local; a new pin shows).
    pub(super) hidden_pin: RwSignal<Option<MessageId>, LocalStorage>,
    /// Unread counts per non-active chat channel.
    pub(super) unread: RwSignal<Rc<FewMap<u64, u32>>, LocalStorage>,
    /// The newest message seen per channel (id and time), for the unread effect.
    pub(super) seen_messages: Rc<RefCell<FewMap<u64, (ChatRowId, i64)>>>,
    /// The outcome a bet is being placed on: `(prediction_id, outcome_id)`.
    pub(super) bet_outcome: RwSignal<Option<(String, String)>, LocalStorage>,
    /// The choice a vote is about to go to: `(poll_id, choice_id)`.
    pub(super) poll_pick: RwSignal<Option<(String, String)>, LocalStorage>,
    pub(super) raids: RaidsUi,
    /// The bet amount being typed.
    pub(super) bet_amount: RwSignal<String, LocalStorage>,
    /// What the composer sends instead of a plain message.
    pub(super) tray: TrayUi,
    /// The rewards panel.
    pub(super) rewards: RewardsUi,
    /// Whether the search in the saved chat is open in the dock.
    pub(super) searching: RwSignal<bool, LocalStorage>,
    /// Told when the search is asked for, which may be open already.
    pub(super) search_again: Trigger,
    /// Whether the chat dock is put away outside full screen.
    pub(super) chat_closed: RwSignal<bool, LocalStorage>,
    /// Whether the chat list stays at its newest message.
    pub(super) chat_following: RwSignal<bool, LocalStorage>,
    /// Whether the reader is away from it.
    pub(super) chat_away: RwSignal<bool, LocalStorage>,
    /// Set once the pointer rested for a moment: the controls on the videos
    /// hide.
    pub(super) controls_idle: RwSignal<bool, LocalStorage>,
    /// Whether a key was used last: the focused stream shows its controls then,
    /// wherever the pointer is.
    pub(super) keys_used: RwSignal<bool, LocalStorage>,
    /// The window's content without the menus that open over it.
    pub(super) page: NodeRef,
    /// What holds every video and its controls.
    pub(super) area: NodeRef,
    /// Whether the keyboard moved to where it is by Tab, rather than by a click.
    pub(super) tabbed: Rc<Cell<bool>>,
    /// Per-tile surface nodes, by channel id (created at tile mount).
    tile_surfaces: Rc<RefCell<FewMap<u64, NodeRef>>>,
    /// The streams whose catch-up is not [`CatchUpWish::Auto`].
    pub(super) catch_up: RwSignal<FewMap<u64, CatchUpWish>, LocalStorage>,
    /// The quality picked for each stream, by its id at Twitch. One without an
    /// entry is on Auto: the default watch quality, or a lower one while the
    /// connection to the daemon is too slow.
    pub(super) quality: RwSignal<FewMap<u64, Box<str>>, LocalStorage>,
    /// How many qualities each stream is lowered by, because this PC cannot keep up
    /// (see [`Strain`](super::strain::Strain)).
    pub(super) strained: RwSignal<FewMap<u64, u8>, LocalStorage>,
    /// What each stream's controls show, by channel id (see
    /// [`WatchContext::report`]).
    pub(super) playback: RwSignal<Rc<FewMap<u64, Playback>>, LocalStorage>,
    /// The width of each stream's video over its height, once it is known.
    pub(super) shapes: RwSignal<FewMap<u64, f32>, LocalStorage>,
    /// The numbers in them that change with every frame, by channel id.
    pub(super) readouts: RwSignal<FewMap<u64, Readout>, LocalStorage>,
    /// Where the renderer draws each picture on screen, by channel id.
    pub(super) video_rect: Arc<Mutex<FewMap<u64, VideoRect>>>,
    /// Whether the graphics card stopped answering, and the videos stand still.
    pub(super) gpu_stuck: RwSignal<bool, LocalStorage>,
    /// Whether resizes are out of sync, or were.
    pub(super) stand_in: RwSignal<StandIn, LocalStorage>,
    /// Whether leaving full screen should maximize the window again.
    pub(super) restore_maximized: Rc<Cell<bool>>,
    /// The window as a small player above all others.
    pub(super) mini: mini::MiniPlayer,
    /// The stream it shows.
    pub(super) mini_stream: RwSignal<Option<u64>, LocalStorage>,
    /// Per-stream audio output taps, for sync-group listening and delays.
    pub(super) taps: Rc<RefCell<FewMap<u64, Arc<AudioTap>>>>,
    /// The number of the last listening pass.
    pub(super) listen_seq: Rc<Cell<u64>>,
    /// The devices sound can go to.
    pub(super) outputs: Outputs,
    pub(super) settings: RwSignal<ClientSettings, LocalStorage>,
}

/// A tile's box as the renderer takes it.
pub(super) const fn video_rect(bounds: Rect<DevicePx, Device>) -> VideoRect {
    (
        bounds.origin.x.0,
        bounds.origin.y.0,
        bounds.size.width.0,
        bounds.size.height.0,
    )
}

impl Wall {
    pub(super) fn new(
        settings: RwSignal<ClientSettings, LocalStorage>,
        video_rect: Arc<Mutex<FewMap<u64, VideoRect>>>,
    ) -> Self {
        let chat_draft = RwSignal::new_local(String::new());
        Self {
            past: RwSignal::new_local(None),
            past_at: Rc::default(),
            part: Picked::new(),
            places: RwSignal::new_local(siphon_shared::places::load(APP_ID)),
            place_noted: Rc::default(),
            past_chat: RwSignal::new_local(true),
            dock_chat: RwSignal::new_local(None),
            rewound: RwSignal::new_local(None),
            keep_live_chat: RwSignal::new_local(false),
            browse: RwSignal::new_local(None),
            order: RwSignal::new_local(Vec::new()),
            pointed: RwSignal::new_local(None),
            primary: RwSignal::new_local(Vec::new()),
            chats: RwSignal::new_local(Vec::new()),
            chat_wanted: Rc::default(),
            filled: RwSignal::new_local(None),
            back_to_all: Rc::default(),
            drag: RwSignal::new_local(None),
            drag_at: RwSignal::new_local((0.0, 0.0)),
            heights: Rc::default(),
            several: Rc::default(),
            strained: RwSignal::new_local(FewMap::new()),
            groups: RwSignal::new_local(Default::default()),
            paused: RwSignal::new_local(Vec::new()),
            muted: RwSignal::new_local(FewMap::new()),
            solo: RwSignal::new_local(FewMap::new()),
            gain: RwSignal::new_local(FewMap::new()),
            unsaved_volumes: Rc::new(RefCell::new((Vec::new(), None))),
            pan: RwSignal::new_local(FewMap::new()),
            active_chat: RwSignal::new_local(None),
            chat_open: RwSignal::new_local(false),
            chat_draft,
            tray: TrayUi::new(chat_draft),
            reply_draft: RwSignal::new_local(None),
            rewards: RewardsUi::new(),
            sent_chat: Rc::new(RefCell::new(None)),
            sent_history: Rc::new(RefCell::new(SentHistory::default())),
            emote_picker: RwSignal::new_local(false),
            dock_room: Rc::new(Cell::new(None)),
            open_thread: RwSignal::new_local(None),
            hidden_pin: RwSignal::new_local(None),
            unread: RwSignal::new_local(Rc::new(FewMap::new())),
            seen_messages: Rc::new(RefCell::new(FewMap::new())),
            bet_outcome: RwSignal::new_local(None),
            poll_pick: RwSignal::new_local(None),
            raids: RaidsUi::new(),
            bet_amount: RwSignal::new_local(String::new()),
            searching: RwSignal::new_local(false),
            search_again: Trigger::new(),
            chat_closed: RwSignal::new_local(false),
            chat_following: RwSignal::new_local(true),
            chat_away: RwSignal::new_local(false),
            controls_idle: RwSignal::new_local(false),
            keys_used: RwSignal::new_local(false),
            page: NodeRef::new(),
            area: NodeRef::new(),
            tabbed: Rc::new(Cell::new(false)),
            tile_surfaces: Rc::new(RefCell::new(FewMap::new())),
            catch_up: RwSignal::new_local(FewMap::new()),
            quality: RwSignal::new_local(FewMap::new()),
            playback: RwSignal::new_local(Rc::new(FewMap::new())),
            shapes: RwSignal::new_local(FewMap::new()),
            readouts: RwSignal::new_local(FewMap::new()),
            video_rect,
            gpu_stuck: RwSignal::new_local(false),
            stand_in: RwSignal::new_local(StandIn::No),
            restore_maximized: Rc::new(Cell::new(false)),
            mini: mini::MiniPlayer::new(settings),
            mini_stream: RwSignal::new_local(None),
            taps: Rc::new(RefCell::new(FewMap::new())),
            listen_seq: Rc::new(Cell::new(0)),
            outputs: Outputs::new(),
            settings,
        }
    }

    /// A fresh surface node for one tile mount: the tick publishes each
    /// tile's bounds from these for the renderer's per-tile video
    /// passes. Fresh per mount, never shared with the previous mount:
    /// sharing one handle let the old tile's disposal unbind the new
    /// tile's element (measured: the first tile's surface unbound
    /// when a second tile was added, rect gone, tile black while its
    /// decoder kept putting frames).
    pub(super) fn surface_for(&self, id: u64) -> NodeRef {
        let node = NodeRef::new();
        self.tile_surfaces.borrow_mut().insert(id, node);
        node
    }

    /// Moves the picture of a stream that is on screen.
    pub(super) fn move_picture(&self, id: u64, bounds: Rect<DevicePx, Device>) {
        let mut rects = self
            .video_rect
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(rect) = rects.get_mut(&id) {
            *rect = video_rect(bounds);
        }
    }

    /// Every created tile surface, for the tick's rect publishing.
    pub(super) fn tile_surfaces(&self) -> Vec<(u64, NodeRef)> {
        self.tile_surfaces
            .borrow()
            .iter()
            .map(|(id, node)| (*id, *node))
            .collect()
    }

    /// The streams with a picture: the recording that plays, or else the live
    /// members. Read without subscribing.
    pub(super) fn shown_of(&self, live: &[u64]) -> Vec<u64> {
        self.past.with_untracked(|past| {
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
        if self.mini.on().get_untracked() {
            let stream = self.mini_stream.get_untracked();
            return self
                .primary
                .with_untracked(|primary| subject(shown, stream, primary));
        }
        self.filled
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

    /// The height a stream's quality goes by. One without a tile yet gets a small
    /// one, so it is not fetched in full first.
    pub(super) fn height_of(&self, id: u64) -> Option<NonZeroU16> {
        let heights = self.heights.borrow();
        heights
            .get(&id)
            .copied()
            .unwrap_or_else(|| heights.values().flatten().min().copied())
    }

    pub(super) fn small_transcodes(&self) -> bool {
        self.settings
            .with_untracked(|settings| settings.small_transcodes)
    }

    /// Whether a stream may use transcodes: one of several that is not primary, when
    /// the setting allows it.
    pub(super) fn takes_transcodes(&self, id: u64) -> bool {
        self.small_transcodes()
            && self.several.get()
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
        let heir = self.primary.with_untracked(|primary| {
            self.solo
                .with_untracked(|solo| solo_heir(primary, |id| solo.contains_key(&id), (a, b)))
        });
        if let Some((from, to)) = heir {
            self.solo.update(|solo| {
                solo.remove(&from);
                solo.insert(to, true);
            });
        }
        self.primary.update(trade);
    }

    /// Opens a channel's chat, without its video.
    pub(super) fn open_chat(&self, channels: &[RwSignal<ChannelView, LocalStorage>], id: u64) {
        let open = self.chats.with_untracked(|chats| chats.contains(&id));
        if !open && !self.members(channels).contains(&id) {
            self.chats.update(|chats| chats.push(id));
        }
        self.active_chat.set(Some(id));
        self.past_chat.set(false);
        self.chat_closed.set(false);
    }

    /// Forgets that a channel's chat was open without its video.
    fn forget_chat(&self, id: u64) {
        if self.chats.with_untracked(|chats| chats.contains(&id)) {
            self.chats
                .update(|chats| chats.retain(|other| *other != id));
        }
    }

    pub(super) fn add(&self, channels: &[RwSignal<ChannelView, LocalStorage>], id: u64) {
        let members = self.members(channels);
        let live = self.live_members(channels);
        if members.contains(&id) || live.len() >= WALL_CAP {
            return;
        }
        self.forget_chat(id);
        self.recall_volume(id);
        let mut order = members;
        order.push(id);
        make_room(&mut order, id, &live);
        self.order.set(order);
    }

    pub(super) fn remove(&self, channels: &[RwSignal<ChannelView, LocalStorage>], id: u64) {
        self.forget_chat(id);
        let members = self.members(channels);
        if !members.contains(&id) {
            if self.active_chat.get_untracked() == Some(id) {
                self.active_chat.set(None);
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
        if self.active_chat.get_untracked() == Some(from) {
            self.active_chat.set(Some(to));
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
        self.forget_chat(to);
        self.recall_volume(to);
        for map in [self.muted, self.solo] {
            if map.with_untracked(|map| map.get(&from).copied().unwrap_or(false)) {
                map.update(|map| *map.get_or_insert_with(to, || true) = true);
            }
        }
        for shown in [self.filled, self.mini_stream] {
            if shown.get_untracked() == Some(from) {
                shown.set(Some(to));
            }
        }
        self.primary.update(hand_over);
        hand_over(&mut order);
        self.order.set(order);
        self.forget_stream(from);
    }

    /// Drops what was set for a stream that has left the wall.
    fn forget_stream(&self, id: u64) {
        self.heights.borrow_mut().remove(&id);
        if self.filled.get_untracked() == Some(id) {
            self.filled.set(None);
        }
        self.muted.update(|map| {
            map.remove(&id);
        });
        self.solo.update(|map| {
            map.remove(&id);
        });
        self.set_paused(id, false);
        self.save_volumes();
        self.gain.update(|map| {
            map.remove(&id);
        });
        self.pan.update(|map| {
            map.remove(&id);
        });
        self.set_catch_up(id, CatchUpWish::Auto);
        self.set_sync_color(id, None);
        if self.active_chat.get_untracked() == Some(id) {
            self.active_chat.set(None);
        }
    }

    /// Puts a stream on the wall, in front if it is not there yet, and opens its
    /// chat.
    pub(super) fn promote(&self, channels: &[RwSignal<ChannelView, LocalStorage>], id: u64) {
        let mut order = self.members(channels);
        self.forget_chat(id);
        self.recall_volume(id);
        if !order.contains(&id) {
            order.insert(0, id);
            make_room(&mut order, id, &self.live_members(channels));
        }
        self.order.set(order);
        self.active_chat.set(Some(id));
    }

    pub(super) fn toggle_mute(&self, id: u64) {
        self.muted
            .update(|map| *map.get_or_insert_with(id, || false) ^= true);
    }

    fn is_muted(&self, id: u64) -> bool {
        self.muted
            .with_untracked(|map| map.get(&id).copied().unwrap_or(false))
    }

    /// Sets a stream's volume by hand, which also unmutes it.
    pub(super) fn set_volume(&self, id: u64, gain: f32) {
        if self.is_muted(id) {
            self.toggle_mute(id);
        }
        self.set_gain(id, gain);
        let mut unsaved = self.unsaved_volumes.borrow_mut();
        unsaved.0.retain(|other| *other != id);
        unsaved.0.push(id);
        unsaved.1 = Some(std::time::Instant::now());
    }

    /// Writes the volumes set by hand to the settings file.
    pub(super) fn save_volumes(&self) {
        let (ids, _) = std::mem::take(&mut *self.unsaved_volumes.borrow_mut());
        if ids.is_empty() {
            return;
        }
        crate::settings::update(self.settings, |settings| {
            for id in ids {
                settings.remember_volume(id, (self.gain_for(id) * 100.0).round() as u16);
            }
        });
    }

    /// The same once the slider has rested, so that a drag writes the file once.
    pub(super) fn save_rested_volumes(&self) {
        let changed = self.unsaved_volumes.borrow().1;
        if changed.is_some_and(|at| at.elapsed() >= VOLUME_REST) {
            self.save_volumes();
        }
    }

    /// Gives a stream the volume its channel had last. It keeps that one from
    /// then on, whatever is set on another stream.
    pub(super) fn recall_volume(&self, id: u64) {
        if self.gain.with_untracked(|map| map.contains_key(&id)) {
            return;
        }
        let percent = self.settings.with_untracked(|settings| settings.volume(id));
        self.set_gain(id, f32::from(percent) / 100.0);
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
        self.past.get_untracked().map_or_else(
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
        self.note_place();
        if let Some(past) = &past {
            let at_ms = self.places.with_untracked(|places| past.resumes_at(places));
            self.past_at.set(at_ms);
        }
        let old = self
            .past
            .with_untracked(|past| past.as_ref().map(PastBroadcast::channel));
        for id in [old, past.as_ref().map(PastBroadcast::channel)]
            .into_iter()
            .flatten()
        {
            self.set_catch_up(id, CatchUpWish::Auto);
        }
        self.past.set(past);
    }

    /// Writes down where the past broadcast is.
    pub(super) fn note_place(&self) {
        let of = self.past.with_untracked(|past| {
            let past = past.as_ref()?;
            Some((past.stream_id(), past.start_ms))
        });
        let Some((broadcast, start_ms)) = of else {
            return;
        };
        self.place_noted.set(Some(std::time::Instant::now()));
        let mut places = self.places.get_untracked();
        if places.note(broadcast, start_ms, self.past_at.get()) {
            if let Err(error) = siphon_shared::places::save(APP_ID, &places) {
                tracing::warn!(target: "settings", "could not save the place: {error}");
            }
            self.places.set(places);
        }
    }

    /// The same every [`PLACE_EVERY`]: nothing says that Siphon will be closed
    /// properly.
    pub(super) fn keep_place(&self) {
        let noted = self.place_noted.get();
        if noted.is_none_or(|at| at.elapsed() >= PLACE_EVERY) {
            self.note_place();
        }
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
        let members = self.groups.with_untracked(|groups| {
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
        let aligned = self.groups.with_untracked(|groups| {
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

    pub(super) fn toggle_solo(&self, id: u64) {
        let soloed = self.solo.get_untracked().get(&id).copied().unwrap_or(false);
        self.solo.update(|map| {
            if soloed {
                map.remove(&id);
            } else {
                map.insert(id, true);
            }
        });
    }

    fn set_gain(&self, id: u64, gain: f32) {
        let gain = if gain.is_finite() {
            gain.clamp(0.0, 4.0)
        } else {
            1.0
        };
        self.gain.update(|map| {
            map.insert(id, gain);
        });
    }

    pub(super) fn set_pan(&self, id: u64, pan: f32) {
        let pan = if pan.is_finite() {
            pan.clamp(-1.0, 1.0)
        } else {
            0.0
        };
        self.pan.update(|map| {
            map.insert(id, pan);
        });
    }

    pub(super) fn gain_for(&self, id: u64) -> f32 {
        self.gain.get_untracked().get(&id).copied().unwrap_or(1.0)
    }

    pub(super) fn pan_for(&self, id: u64) -> f32 {
        self.pan.get_untracked().get(&id).copied().unwrap_or(0.0)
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
            .filter(|id| !wall.is_muted(*id))
            .collect();
    }
    let muted = wall.muted.get_untracked();
    let solo = wall.solo.get_untracked();
    let any_solo = members
        .iter()
        .any(|member| solo.get(member).copied().unwrap_or(false));
    members
        .iter()
        .copied()
        .filter(|member| {
            !muted.get(member).copied().unwrap_or(false)
                && (!any_solo || solo.get(member).copied().unwrap_or(false))
        })
        .collect()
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

/// Which stream of a `pair` that trades places gives its solo to which: a primary
/// one to the one that takes its place.
fn solo_heir(
    primary: &[u64],
    soloed: impl Fn(u64) -> bool,
    (a, b): (u64, u64),
) -> Option<(u64, u64)> {
    let (from, to) = if primary.contains(&a) { (a, b) } else { (b, a) };
    let takes_place = primary.contains(&from) && !primary.contains(&to);
    (takes_place && soloed(from) && !soloed(to)).then_some((from, to))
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
    fn a_solo_goes_to_the_stream_that_takes_the_primary_place() {
        let heir = |soloed: &[u64], pair| solo_heir(&[1, 2], |id| soloed.contains(&id), pair);
        assert_eq!(heir(&[1], (5, 1)), Some((1, 5)));
        assert_eq!(heir(&[1], (1, 5)), Some((1, 5)));
        assert_eq!(heir(&[2], (5, 1)), None, "another one is heard");
        assert_eq!(heir(&[5], (5, 1)), None, "it has it already");
        assert_eq!(heir(&[1, 5], (5, 1)), None);
        assert_eq!(heir(&[1], (1, 2)), None, "both stay primary");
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
