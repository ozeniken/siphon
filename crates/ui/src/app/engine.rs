//! The watch tick: opens, steers and closes the streams on the wall.

use std::cell::Cell;
use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;

use siphon_shared::few::FewMap;
use siphon_shared::riffle::PlaybackPosition;
use siphon_shared::riffle::Request;
use siphon_shared::riffle::StreamKey;
use siphon_shared::settings::Speed;
use zgui::prelude::*;
use zgui::reactive::LocalStorage;
use zgui::reactive::RwSignal;
use zgui::view::Timers;

use super::Mode;
use super::catch_up::CATCH_UP_AUTO_WITHIN;
use super::catch_up::CATCH_UP_ON_ITS_WAY;
use super::catch_up::CatchUpWish;
use super::channels::find_channel;
use super::strain::Sign;
use super::strain::Strain;
use super::sync::aligned_group;
use super::sync::awaits_pass;
use super::tile::FIRST_MEDIA;
use super::tile::LAG_REFRESH;
use super::tile::Look;
use super::tile::PAUSE_HOLD;
use super::tile::Pause;
use super::tile::PendingSeek;
use super::tile::RESAMPLED;
use super::tile::SEEK_ANSWER;
use super::tile::Tile;
use super::tile::WantedSeek;
use super::tile::WatchState;
use super::tile::Wish;
use super::tile::playback_at;
use super::vods::PastBroadcast;
use super::wall::Browse;
use super::wall::Wall;
use super::wall::audible_ids;
use super::wall::video_rect;
use super::watch::Playback;
use super::watch::Readout;
use crate::riffle::IntentSender;
use crate::riffle::UiState;
use crate::window_renderer::Stage;

/// Everything the watched lanes need from the window, shared by the tick and
/// the controls.
pub(super) struct WatchContext {
    pub(super) state: UiState,
    pub(super) intents: Rc<IntentSender>,
    pub(super) watch: Rc<RefCell<Option<WatchState>>>,
    pub(super) video_slot: Arc<Mutex<FewMap<StreamKey, Arc<crate::decode::VideoSlot>>>>,
    pub(super) mode: RwSignal<Mode, LocalStorage>,
    pub(super) wall: Wall,
    pub(super) device: Rc<RefCell<Option<Arc<crate::decode::HwDevice>>>>,
    pub(super) screen: Stage,
    /// How many frames had been shown at the last tick.
    pub(super) drawn: Cell<u64>,
    pub(super) strain: RefCell<Strain>,
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// How long a seek waits for the next key press, when one was just sent to the
/// daemon. Each makes that download a piece of the archive.
const SEEK_SETTLE: Duration = Duration::from_millis(250);

/// How long after a heartbeat a new speed may cause the next one.
const RATE_REST: Duration = Duration::from_millis(250);

/// How much of a stream is kept to go back in without the daemon. It is some
/// 30 MB at source quality, so the smaller streams go without.
const KEPT_BEHIND: Duration = Duration::from_secs(30);

/// A seek this close to the live edge goes to it.
const LIVE_SNAP_MS: u64 = 4_000;

/// A seek to the end of a recording leaves this much of it.
const RECORDING_TAIL_MS: u64 = 1_000;

/// How long the clock stands still at the end of a recording before it is over,
/// and how far from the end that may be.
const RECORDING_ENDED: Duration = Duration::from_millis(500);

const RECORDING_SHORT_MS: u64 = 3_000;

impl WatchContext {
    /// The hardware device every player decodes on, opened on first use.
    fn device(&self) -> Result<Arc<crate::decode::HwDevice>, String> {
        let mut cell = self.device.borrow_mut();
        if let Some(device) = &*cell {
            return Ok(Arc::clone(device));
        }
        let device =
            Arc::new(crate::decode::HwDevice::open().map_err(|failure| failure.to_string())?);
        *cell = Some(Arc::clone(&device));
        Ok(device)
    }

    /// Starts decoding one stream and asks the daemon for its lane.
    /// `main` is the stream that comes before the others.
    fn open_tile(&self, key: &StreamKey, audible: bool, main: Option<u64>) -> Result<Tile, String> {
        let device = self.device()?;
        let feed = self
            .state
            .register_feed(key)
            .ok_or_else(|| "not connected to a backend".to_owned())?;
        let output = self
            .wall
            .settings
            .with_untracked(|settings| settings.sound_output.clone());
        let player = crate::decode::Player::start(feed, key.clone(), device, audible, output)
            .map_err(|failure| {
                self.state.unregister_feed(key);
                failure.to_string()
            })?;
        lock(&self.video_slot).insert(key.clone(), Arc::clone(player.slot()));
        self.wall
            .sync
            .taps
            .borrow_mut()
            .insert(key.channel, player.tap());
        self.wall.invalidate_member(key.channel);
        let wish = self.wish(key.channel, main);
        let mut tile = Tile::new(player, key.quality.clone(), wish);
        let position = if key.is_past() {
            let pts_ms = self.wall.past.at.get();
            // Its open is answered as a seek is.
            self.state.started.borrow_mut().remove(key);
            tile.pending_seek = Some(PendingSeek::Precise(pts_ms));
            tile.player.seek_sent(Some(pts_ms));
            PlaybackPosition::Absolute { pts_ms }
        } else {
            PlaybackPosition::Live
        };
        self.intents.send(Request::StreamOpen {
            key: key.clone(),
            playback: playback_at(position, wish, 1.0),
        });
        Ok(tile)
    }

    fn wish(&self, id: u64, main: Option<u64>) -> Wish {
        Wish {
            adaptive: self.wall.past.playing.with_untracked(Option::is_none)
                && self
                    .wall
                    .quality
                    .with_untracked(|picked| !picked.contains_key(&id)),
            focused: main == Some(id),
            transcodes: self.wall.takes_transcodes(id),
            height: self.wall.tiles.height_of(id),
            less: self
                .wall
                .strained
                .with_untracked(|strained| strained.get(&id).copied().unwrap_or(0)),
            parked: false,
        }
    }

    /// Stops decoding one stream (its audio stops with it), closes its lane
    /// and unplugs the renderer slot, so the tile goes dark.
    fn close_tile(&self, key: StreamKey, mut tile: Tile) {
        tile.player.close();
        self.state.unregister_feed(&key);
        // The same channel in another quality may have put its own there.
        let tap = tile.player.tap();
        self.wall
            .sync
            .taps
            .borrow_mut()
            .retain(|_, current| !Arc::ptr_eq(current, &tap));
        self.wall.invalidate_member(key.channel);
        lock(&self.video_slot).remove(&key);
        self.intents.send(Request::StreamClose { key });
    }

    /// Watches a stream: it goes on the wall, and starts now if no
    /// tile shows it yet. An offline channel shows its chat, and the tick starts
    /// its stream once there is one. Audio routing stays with each stream's Mute
    /// and Solo toggles.
    pub(super) fn start(&self, id: u64) {
        if self.wall.past.playing.with_untracked(Option::is_some) {
            self.wall.set_past(None);
            self.wall.set_paused(id, false);
        }
        self.wall.browse.set(None);
        let channels = self.state.channels.get_untracked();
        self.wall.promote(&channels, id);
        // A video that fills the screen makes way for the one asked for.
        if self.wall.screen.filled.with_untracked(Option::is_some) {
            self.wall.screen.filled.set(Some(id));
        }
        self.wall.screen.mini_stream.set(Some(id));
        self.mode.set(Mode::Watch);
        let key = self.wall.stream_key(id);
        tracing::info!(target: "media", channel = key.channel, "watch start requested");
        let mut guard = self.watch.borrow_mut();
        let current = guard.get_or_insert_with(WatchState::new);
        if current.tile_mut(id).is_some() {
            // The tick sees to the rest.
            return;
        }
        let live = self.wall.live_members(&channels);
        if !live.contains(&id) {
            return;
        }
        if self.wall.is_paused(id) {
            // It closed while paused. The tick opens it where it was.
            self.wall.set_paused(id, false);
            return;
        }
        if !current.tiles.contains_key(&key) {
            let audible = audible_ids(&self.wall, &live).contains(&id);
            match self.open_tile(&key, audible, self.wall.main_stream(&live)) {
                Ok(tile) => {
                    current.tiles.insert(key.clone(), tile);
                }
                Err(failure) => {
                    current.fail(&key, failure);
                }
            }
        }
    }

    /// Plays a past broadcast in place of the wall, from this moment of it or else
    /// from where it was left. The tick opens it. One that plays already goes on, or
    /// goes to that moment.
    pub(super) fn play(&self, past: PastBroadcast, from_ms: Option<u64>) {
        let key = self.wall.past_key(&past);
        let playing = self.wall.past.playing.with_untracked(|playing| {
            let playing = playing.as_ref().map(|playing| self.wall.past_key(playing));
            playing.as_ref() == Some(&key)
        });
        let refused = self.state.unplayable.borrow_mut().remove(&key).is_some();
        if !playing || refused {
            tracing::info!(target: "media", broadcast = past.stream_id(), "play a past broadcast");
            let from_ms = from_ms.map(|from_ms| within(&past, from_ms));
            self.wall.chat.past.set(true);
            self.wall.set_past(Some(past));
            if let Some(from_ms) = from_ms {
                self.wall.past.at.set(from_ms);
            }
        } else if let Some(from_ms) = from_ms {
            // For a player that is not there yet, and for one that is.
            self.wall.past.at.set(within(&past, from_ms));
            self.seek_to(key.channel, from_ms);
        }
        self.wall.browse.set(None);
        self.wall.set_paused(key.channel, false);
        let mut guard = self.watch.borrow_mut();
        let current = guard.get_or_insert_with(WatchState::new);
        current.retry_at.remove(&key);
        current.failures.remove(&key.channel);
        drop(guard);
        self.mode.set(Mode::Watch);
    }

    /// Closes every tile.
    fn stop(&self) {
        // The state is taken out first, so no borrow is held while the players
        // join their threads.
        let stopped = self.watch.borrow_mut().take();
        if let Some(stopped) = stopped {
            for (key, tile) in stopped.tiles {
                self.close_tile(key, tile);
            }
        }
        *self.device.borrow_mut() = None;
        self.wall.paused.set(Vec::new());
        self.wall.tiles.playback.set(Rc::new(FewMap::new()));
    }

    /// Takes a stream off the wall, or closes the recording that plays in its
    /// place. Watching stops with the last one.
    pub(super) fn remove(&self, id: u64) {
        let channels = self.state.channels.get_untracked();
        if self.wall.past.playing.with_untracked(Option::is_some) {
            self.wall.set_paused(id, false);
            // Back to where it was picked.
            if self
                .wall
                .past
                .playing
                .with_untracked(|past| past.as_ref().is_some_and(PastBroadcast::is_vod))
            {
                self.wall.browse.set(Some(Browse::Vods(id)));
            }
            self.wall.set_past(None);
        } else {
            self.wall.remove(&channels, id);
        }
        if self.wall.members(&channels).is_empty() {
            self.stop();
        }
    }

    /// Seeks one stream to the live edge and plays it, or a recording to its
    /// end.
    pub(super) fn seek_live(&self, id: u64) {
        self.want_seek(id, |_, _| Some(PendingSeek::LiveEdge));
        if self.wall.past.playing.with_untracked(Option::is_none) {
            self.wall.set_paused(id, false);
        }
    }

    /// Pauses a recording that has played to its end.
    fn finish(&self, key: &StreamKey, tile: &mut Tile) {
        let Some(recording) = self.wall.past.playing.get_untracked() else {
            return;
        };
        let position = tile.player.position().and_then(|ms| u64::try_from(ms).ok());
        let Some(position) = position.filter(|_| {
            key.is_past()
                && tile.pause.is_none()
                && tile.wanted_seek.is_none()
                && tile.pending_seek.is_none()
        }) else {
            tile.moved = None;
            return;
        };
        let now = std::time::Instant::now();
        let since = match tile.moved {
            Some((since, at)) if at == position => since,
            _ => now,
        };
        tile.moved = Some((since, position));
        let still = now.duration_since(since) >= RECORDING_ENDED;
        if has_ended(&recording, position, still) {
            tile.finished = true;
            self.wall.set_paused(key.channel, true);
        }
    }

    /// Pauses or plays on as the wall says. It plays on from where it stopped,
    /// or from where it was sought to since, and never skips to live by itself.
    fn steer_pause(&self, key: &StreamKey, tile: &mut Tile, look: &Look) {
        let now = std::time::Instant::now();
        let paused = self.wall.is_paused(key.channel);
        match tile.pause {
            None if paused => {
                // The controller starts over when it plays on.
                tile.catch_up.hold(Speed::NORMAL);
                tile.play_at(1.0);
                tile.player.set_paused(true);
                tile.pause = Some(Pause {
                    since: now,
                    parked: false,
                });
                // It stops where the rest of its sync group goes on.
                self.wall.invalidate_member(key.channel);
            }
            Some(pause) if !paused => {
                if std::mem::take(&mut tile.finished)
                    && let Some(recording) = self.wall.past.playing.get_untracked()
                {
                    tile.wanted_seek = Some(WantedSeek {
                        target: PendingSeek::Precise(recording.start_ms),
                        due: now,
                    });
                }
                if let Some(wanted) = &mut tile.wanted_seek {
                    wanted.due = now;
                } else if pause.parked
                    && let Some(position_ms) = tile.position_ms()
                {
                    tile.wanted_seek = Some(WantedSeek {
                        target: PendingSeek::Precise(position_ms),
                        due: now,
                    });
                }
                // The seek first, so that nothing of the old place is heard.
                self.send_seek(key, tile, look);
                tile.pause = None;
                tile.player.set_paused(false);
            }
            Some(pause)
                if !pause.parked
                    && tile.wanted_seek.is_none()
                    && tile.pending_seek.is_none()
                    && now.saturating_duration_since(pause.since) >= PAUSE_HOLD =>
            {
                tile.pause = Some(Pause {
                    parked: true,
                    ..pause
                });
            }
            _ => {}
        }
    }

    /// Seeks one stream by `delta` milliseconds from where it is, or from where
    /// it was already asked to go.
    pub(super) fn seek_by(&self, id: u64, delta: i64) {
        self.want_seek(id, |position, edge| {
            Some(seek_target(position?.saturating_add_signed(delta), edge))
        });
    }

    /// Seeks one stream to a position in its broadcast.
    pub(super) fn seek_to(&self, id: u64, target_ms: u64) {
        self.want_seek(id, |_, edge| Some(seek_target(target_ms, edge)));
    }

    /// Notes where a stream should go: `target` gets where it is heading and
    /// its live edge, which a recording has none of. Nothing to seek from yet
    /// means no seek.
    fn want_seek(
        &self,
        id: u64,
        target: impl FnOnce(Option<u64>, Option<u64>) -> Option<PendingSeek>,
    ) {
        let mut guard = self.watch.borrow_mut();
        let Some((key, tile)) = guard.as_mut().and_then(|current| current.tile_mut(id)) else {
            return;
        };
        let edge = self.live_edge(key, tile, &self.listed_edges());
        let heading = tile
            .wanted_seek
            .map(|wanted| wanted.target)
            .or(tile.pending_seek);
        let position = match heading {
            Some(PendingSeek::Precise(target)) => Some(target),
            Some(PendingSeek::LiveEdge) => edge,
            None => tile.position_ms(),
        };
        let recording = self
            .wall
            .past
            .playing
            .get_untracked()
            .filter(|_| key.is_past());
        if let Some(target) = target(position, edge.filter(|_| recording.is_none())) {
            // After the end there is something to play again.
            if std::mem::take(&mut tile.finished) {
                self.wall.set_paused(id, false);
            }
            let now = std::time::Instant::now();
            let asked = tile.pending_seek.is_some()
                || tile
                    .asked_at
                    .is_some_and(|at| now.duration_since(at) < SEEK_SETTLE);
            let settle = if asked { SEEK_SETTLE } else { Duration::ZERO };
            tile.wanted_seek = Some(WantedSeek {
                target: recording.map_or(target, |recording| {
                    let target_ms = match target {
                        PendingSeek::Precise(target_ms) => target_ms,
                        PendingSeek::LiveEdge => recording.end_ms,
                    };
                    PendingSeek::Precise(within(&recording, target_ms))
                }),
                due: now + settle,
            });
            if !key.is_past() {
                let wish = self.wall.catch_up_wish(id);
                self.wall.ask_catch_up(id, wish.sought(target));
            }
            self.send_seek(key, tile, &self.look());
        }
    }

    /// The live edge the daemon reports of each channel it fetches.
    fn listed_edges(&self) -> FewMap<u64, u64> {
        let mut edges = FewMap::new();
        self.state.pipelines.with_untracked(|pipelines| {
            for pipeline in pipelines.iter() {
                pipeline.with_untracked(|pipeline| {
                    if let Some(edge_ms) = pipeline.live_edge_ms {
                        edges.get_or_insert_with(pipeline.key.channel, || edge_ms);
                    }
                });
            }
        });
        edges
    }

    /// The newest broadcast position there is to play. Media received can be
    /// ahead of what the playlist lists, which is in `edges` (see
    /// [`Self::listed_edges`]). A recording has an end instead.
    fn live_edge(&self, key: &StreamKey, tile: &Tile, edges: &FewMap<u64, u64>) -> Option<u64> {
        if key.is_past() {
            let recording = self.wall.past.playing.get_untracked()?;
            return Some(recording.end_ms);
        }
        let listed = edges.get(&key.channel).copied();
        listed.max(tile.player.newest_pts())
    }

    fn send_seek(&self, key: &StreamKey, tile: &mut Tile, look: &Look) {
        // The answer to a seek is told from what came before it by the lane's
        // configuration, so the first one must be here already.
        if tile.player.newest_pts().is_none() && tile.opened_at.elapsed() < FIRST_MEDIA {
            return;
        }
        if tile.wanted_seek.is_none() {
            tile.wanted_seek = tile.player.take_missed().map(|target| WantedSeek {
                target: PendingSeek::Precise(target),
                due: std::time::Instant::now(),
            });
        }
        let Some(wanted) = tile.wanted_seek else {
            return;
        };
        let edge = look.edges.get(&key.channel).copied();
        let here = tile.here(wanted.target, edge);
        if here.is_none() && wanted.due > std::time::Instant::now() {
            return;
        }
        let seek = wanted.target;
        tile.wanted_seek = None;
        tile.sought_back = seek != PendingSeek::LiveEdge;
        tile.arriving = false;
        if let Some(pause) = &mut tile.pause {
            pause.since = std::time::Instant::now();
            if std::mem::take(&mut pause.parked) {
                // Before the seek: the daemon must be sending again by then.
                self.heartbeat(key, tile, look);
            }
        }
        if let Some(target_ms) = here {
            // At the live edge there may be nowhere to go.
            if seek != PendingSeek::LiveEdge || tile.position_ms() != Some(target_ms) {
                tile.player.seek_here(target_ms);
                self.wall.invalidate_member(key.channel);
            }
            return;
        }
        let (discard, target) = match seek {
            PendingSeek::Precise(pts_ms) => (Some(pts_ms), PlaybackPosition::Absolute { pts_ms }),
            PendingSeek::LiveEdge => (None, PlaybackPosition::Live),
        };
        // The last seek's answer must not be taken for this one's.
        self.state.started.borrow_mut().remove(key);
        tile.pending_seek = Some(seek);
        tile.asked_at = Some(std::time::Instant::now());
        tile.player.seek_sent(discard);
        // Its delay against the rest of a sync group was measured where it was.
        self.wall.invalidate_member(key.channel);
        self.intents.send(Request::StreamSeek {
            key: key.clone(),
            target,
        });
    }

    /// What this tick sees of the wall.
    fn look(&self) -> Look {
        let live = self
            .state
            .channels
            .with_untracked(|channels| self.wall.live_members(channels));
        let shown = self.wall.shown_of(&live);
        Look {
            main: self.wall.main_stream(&shown),
            edges: self.listed_edges(),
            live,
            shown,
        }
    }

    /// One watch tick (every 250 ms idle, every 50 ms while a lane is
    /// watched; frames do not wait for it, see [`Stage`]):
    /// publishes the tile rects for the renderer, opens and closes tiles to
    /// match the wall, applies a seek's `StreamStarted`, steers catch-up,
    /// sends the playback heartbeat and refreshes what each tile's controls show.
    fn tick(&self) {
        let look = self.look();
        let shown = &look.shown;
        for id in shown {
            self.wall.sound.recall_volume(*id);
        }
        self.wall.sound.save_rested_volumes();
        self.wall.sound.outputs.refresh();
        self.publish_rects(shown);
        let gpu_stuck = crate::renderer::gpu_is_stuck();
        if self.wall.tiles.gpu_stuck.get_untracked() != gpu_stuck {
            self.wall.tiles.gpu_stuck.set(gpu_stuck);
        }
        let stand_in = crate::chain::stand_in();
        if self.wall.tiles.stand_in.get_untracked() != stand_in {
            self.wall.tiles.stand_in.set(stand_in);
        }
        self.state.presets.refresh();
        self.state
            .presets
            .set_auxiliary(self.wall.auxiliary(&self.wall.on_screen(shown)));

        // Take the state out for the tick, so no borrow of the cell is held
        // across the work below.
        let Some(mut current) = self.watch.borrow_mut().take() else {
            return;
        };
        self.reconcile(&mut current, &look);
        self.ease(&current, &look);
        let mut drawn = 0;
        for (key, tile) in &mut current.tiles {
            self.tend(key, tile, &look);
            drawn += tile.player.slot().presented_count();
        }
        self.share_speeds(&mut current);
        let moved = self.drawn.replace(drawn) != drawn;
        self.wall
            .run_sync(&self.state.channels.get_untracked(), |id| {
                let shared = self
                    .wall
                    .sync
                    .groups
                    .with_untracked(|groups| aligned_group(groups, id).is_some());
                let mut tiles = current.tiles.iter();
                tiles
                    .find(|(key, _)| key.channel == id)
                    .map(|(_, tile)| tile.is_steady(shared))
            });
        self.report(&mut current, &look, moved);
        self.screen
            .play(!current.tiles.is_empty() && self.mode.get_untracked() == Mode::Watch);
        self.screen.follow();
        *self.watch.borrow_mut() = Some(current);
    }

    /// Lowers streams that this PC cannot keep up with (see [`Strain`]).
    fn ease(&self, current: &WatchState, look: &Look) {
        let signs: Vec<Sign> = current
            .tiles
            .iter()
            .map(|(key, tile)| {
                let stats = tile.player.stats();
                Sign {
                    id: key.channel,
                    drawn: stats.video_presented,
                    late: stats.video_dropped_late,
                    steady: tile.pause.is_none() && (tile.speed - 1.0).abs() <= RESAMPLED,
                    adaptive: tile.wish.adaptive,
                    main: look.main == Some(key.channel),
                }
            })
            .collect();
        let mut strain = self.strain.borrow_mut();
        strain.allow_transcodes(self.wall.small_transcodes());
        strain.look(std::time::Instant::now(), &signs);
        let strained = self.wall.strained;
        if strained.with_untracked(|known| known != strain.less()) {
            tracing::info!(target: "media", less = ?strain.less(), "streams lowered for this PC");
            strained.set(strain.less().clone());
        }
    }

    /// What one open stream needs at every tick.
    fn tend(&self, key: &StreamKey, tile: &mut Tile, look: &Look) {
        self.finish(key, tile);
        self.steer_pause(key, tile, look);
        self.send_seek(key, tile, look);
        self.apply_seek(key, tile);
        self.steer_catch_up(key, tile, look);
        // A gap in its audio moves it against the rest of its sync group.
        let gaps = tile.audio_gaps();
        if gaps != tile.known_gaps {
            tile.known_gaps = gaps;
            self.wall.recheck_member(key.channel);
        }
        self.heartbeat(key, tile, look);
    }

    /// Every wall tile's rect, for the renderer's per-tile video passes.
    /// Outside the Watch workspace no tile is on screen, so the rects clear
    /// and the underlays rest (players keep decoding and sounding).
    fn publish_rects(&self, live: &[u64]) {
        let mut rects = FewMap::new();
        if self.mode.get_untracked() == Mode::Watch {
            for (id, node) in self.wall.tiles.surfaces() {
                if live.contains(&id)
                    && let Some(bounds) = node.window_bounds()
                {
                    rects.insert(id, video_rect(bounds));
                }
            }
        }
        *lock(&self.wall.tiles.rects) = rects;
    }

    /// Matches the players to the wall: every live member gets one, and one whose
    /// channel left the wall or whose lane ended is closed. An ended lane is opened again after
    /// [`REOPEN_DELAY`] for as long as its channel stays on the wall. A stream
    /// whose quality was changed goes on in the new one. To or from sound alone, it
    /// is opened anew before the old one closes: the daemon forgets a channel nobody
    /// watches. A paused stream keeps its quality until it plays on, and one that
    /// closed while paused stays closed until then.
    fn reconcile(&self, current: &mut WatchState, look: &Look) {
        let now = std::time::Instant::now();
        let shown = look.shown.as_slice();
        // The live streams wait behind a recording.
        let kept = |id: &u64| look.live.contains(id) || shown.contains(id);
        self.wall.keep_paused(kept);
        current.paused_at.retain(|id, _| kept(id));
        let key_of = |current: &WatchState, id: u64| {
            let paused = self.wall.is_paused(id);
            let wanted = self.wall.stream_key(id);
            let mut open = current.tiles.iter().filter(|(key, _)| key.channel == id);
            open.find(|(key, tile)| paused || tile.goes_on_as(key, &wanted))
                .map_or(wanted, |(key, _)| key.clone())
        };
        let desired: Vec<StreamKey> = shown.iter().map(|id| key_of(current, *id)).collect();
        let audible = audible_ids(&self.wall, shown);
        let auxiliary = self.wall.auxiliary(&self.wall.on_screen(shown));
        let lanes = self.state.lanes.get_untracked();

        let mut closing = Vec::new();
        for (key, tile) in &mut current.tiles {
            let has_lane = lanes
                .iter()
                .any(|lane| lane.with_untracked(|lane| lane.key == *key));
            let refused = self.state.unplayable.borrow().contains_key(key);
            let ended = tile
                .ended(has_lane, now)
                .or_else(|| refused.then_some("it could not be opened"));
            if ended.is_some() || !desired.contains(key) {
                closing.push((key.clone(), ended));
            } else if tile.saw_lane && tile.pause.is_none() && !self.wall.is_paused(key.channel) {
                let quality = self.wall.stream_key(key.channel).quality;
                if tile.quality != quality {
                    tile.quality.clone_from(&quality);
                    self.intents.send(Request::StreamQuality {
                        key: key.clone(),
                        quality,
                    });
                }
            }
        }
        let mut replaced = Vec::new();
        for (key, ended) in closing {
            if let Some(tile) = current.tiles.remove(&key) {
                if ended.is_none()
                    && !key.is_past()
                    && desired.iter().any(|other| other.channel == key.channel)
                {
                    replaced.push((key, tile));
                    continue;
                }
                // Another broadcast need not have the quality that was picked.
                if ended.is_some() && !tile.saw_lane && !key.is_past() {
                    self.wall.set_quality(key.channel, None);
                }
                if tile.pause.is_some()
                    && !key.is_past()
                    && let Some(seek) = tile.resume(now)
                {
                    current.paused_at.insert(key.channel, seek);
                }
                let failure = tile.player.error().or_else(|| ended.map(str::to_owned));
                self.close_tile(key.clone(), tile);
                if let Some(failure) = failure {
                    current.fail(&key, failure);
                }
            }
        }
        current.retry_at.retain(|_, at| *at > now);
        current.failures.retain(|id, _| shown.contains(id));

        for key in &desired {
            // It would fail again, so it waits for the person.
            if let Some(reason) = self.state.unplayable.borrow().get(key) {
                current.failures.insert(key.channel, reason.clone());
                continue;
            }
            let audible = audible.contains(&key.channel);
            if !current.tiles.contains_key(key)
                && !current.retry_at.contains_key(key)
                && !self.wall.is_paused(key.channel)
            {
                // A recording opens where it was.
                let resumed = if key.is_past() {
                    None
                } else {
                    replaced
                        .iter()
                        .find(|(old, _)| old.channel == key.channel)
                        .and_then(|(_, old)| old.resume(now))
                        .or_else(|| current.paused_at.remove(&key.channel))
                };
                match self.open_tile(key, audible && resumed.is_none(), look.main) {
                    Ok(mut tile) => {
                        tile.arriving = resumed.is_some();
                        tile.wanted_seek = resumed;
                        current.tiles.insert(key.clone(), tile);
                    }
                    Err(failure) => current.fail(key, failure),
                }
            }
            if let Some(tile) = current.tiles.get_mut(key) {
                self.wall.settings.with_untracked(|settings| {
                    tile.player.set_output(settings.sound_output.as_ref());
                });
                tile.player.set_audible(audible && !tile.arriving);
                tile.player.set_gain(self.wall.sound.gain_for(key.channel));
                tile.player.set_pan(self.wall.sound.pan_for(key.channel));
                tile.player
                    .keep_behind(if auxiliary.contains(&key.channel) {
                        Duration::ZERO
                    } else {
                        KEPT_BEHIND
                    });
            }
        }

        for (key, tile) in replaced {
            self.close_tile(key, tile);
        }
        // An open device holds video memory of its own.
        if current.tiles.is_empty() {
            *self.device.borrow_mut() = None;
        }
    }

    /// Closes the picture of every stream, which leaves its sound. For a window
    /// in the tray.
    #[cfg_attr(not(windows), allow(dead_code, reason = "only Windows has a tray"))]
    pub(super) fn close_pictures(&self) {
        if let Some(current) = &*self.watch.borrow() {
            for tile in current.tiles.values() {
                tile.player.set_picture(None);
            }
        }
        // An open device holds video memory of its own.
        *self.device.borrow_mut() = None;
    }

    /// Opens every stream's picture again.
    #[cfg_attr(not(windows), allow(dead_code, reason = "only Windows has a tray"))]
    pub(super) fn open_pictures(&self) {
        let now = std::time::Instant::now();
        let mut guard = self.watch.borrow_mut();
        let Some(current) = guard.as_mut().filter(|current| !current.tiles.is_empty()) else {
            return;
        };
        let device = match self.device() {
            Ok(device) => device,
            Err(failure) => {
                // Opened from the start they say what is wrong.
                tracing::warn!(target: "media", "the video device did not open: {failure}");
                drop(guard);
                self.stop();
                return;
            }
        };
        for tile in current.tiles.values_mut() {
            tile.player.set_picture(Some(Arc::clone(&device)));
            // A paused one has nothing left to decode. A seek to where it is
            // brings its picture.
            if tile.pause.is_some()
                && !tile.player.has_started()
                && tile.wanted_seek.is_none()
                && let Some(position_ms) = tile.position_ms()
            {
                tile.wanted_seek = Some(WantedSeek {
                    target: PendingSeek::Precise(position_ms),
                    due: now,
                });
            }
        }
        tracing::info!(target: "media", took = ?now.elapsed(), "video device opened again");
    }

    /// The tick of a window in the tray, where no frame runs the other one. The
    /// streams that are open play on as they would on screen, and those that have
    /// ended are closed. None is opened. Returns whether any is left.
    #[cfg_attr(not(windows), allow(dead_code, reason = "only Windows has a tray"))]
    pub(super) fn tick_in_tray(&self) -> bool {
        let now = std::time::Instant::now();
        let lanes = self.state.lanes.get_untracked();
        // Taken out, as the tick does.
        let Some(mut current) = self.watch.borrow_mut().take() else {
            return false;
        };
        let ended: Vec<StreamKey> = current
            .tiles
            .iter_mut()
            .filter_map(|(key, tile)| {
                let has_lane = lanes
                    .iter()
                    .any(|lane| lane.with_untracked(|lane| lane.key == *key));
                tile.ended(has_lane, now).map(|_| key.clone())
            })
            .collect();
        for key in ended {
            if let Some(tile) = current.tiles.remove(&key) {
                self.close_tile(key, tile);
            }
        }
        let look = self.look();
        for (key, tile) in &mut current.tiles {
            self.tend(key, tile, &look);
        }
        self.share_speeds(&mut current);
        self.report(&mut current, &look, false);
        let playing = !current.tiles.is_empty();
        *self.watch.borrow_mut() = Some(current);
        playing
    }

    /// Applies a seek's answer to the player (the discard target is the user's,
    /// the anchor is the daemon's start).
    fn apply_seek(&self, key: &StreamKey, tile: &mut Tile) {
        let Some(pending) = tile.pending_seek else {
            return;
        };
        let answer = self.state.started.borrow_mut().remove(key);
        let Some(answer) = answer else {
            // One that opens has no lane yet, and is not asked about here.
            let late = tile.asked_at.is_some_and(|at| at.elapsed() > SEEK_ANSWER);
            if late && tile.saw_lane {
                tile.pending_seek = None;
                tile.player.seek_refused();
            }
            return;
        };
        let Some(started) = answer else {
            tile.pending_seek = None;
            tile.player.seek_refused();
            return;
        };
        let target = match pending {
            // A start past the target answers an earlier seek, unless the
            // daemon says it had to clamp.
            PendingSeek::Precise(target) if !started.trimmed && started.start_pts_ms > target => {
                return;
            }
            PendingSeek::Precise(target) => target,
            PendingSeek::LiveEdge => started.start_pts_ms,
        };
        tile.pending_seek = None;
        tile.player.seek(target, started.start_pts_ms);
    }

    /// Tracks the daemon's live edge and one stream's playhead, and steers its
    /// tempo with [`CatchUp`].
    fn steer_catch_up(&self, key: &StreamKey, tile: &mut Tile, look: &Look) {
        if tile.pause.is_some() {
            return;
        }
        let wish = self.wall.catch_up_wish(key.channel);
        let player = &tile.player;
        // Its sync group can only line it up at normal speed.
        let waits = wish == CatchUpWish::Auto
            && self
                .wall
                .sync
                .groups
                .with_untracked(|groups| awaits_pass(groups, key.channel));
        if !key.is_past() && wish.runs() && !waits {
            // The pipeline's reported edge as it is: extrapolating it at 1x
            // between playlist updates overstates the available media and runs
            // the ring dry.
            let edge = look.edges.get(&key.channel).copied();
            let (Some(edge_ms), Some(position_ms)) = (edge, player.last_put_pts()) else {
                return;
            };
            // Unknown for a moment after a new configuration.
            let Some(newest_ms) = player.newest_pts() else {
                return;
            };
            let until = |end_ms: u64| (end_ms as f64 - position_ms as f64) / 1000.0;
            let (listed, received) = (until(edge_ms), until(newest_ms));
            let remaining = if listed > received + CATCH_UP_ON_ITS_WAY {
                listed
            } else {
                received
            };
            let now = std::time::Instant::now();
            let target = self.wall.live_target(key.channel).map(f64::from);
            let far = wish == CatchUpWish::Auto
                && remaining - target.unwrap_or(0.0) > CATCH_UP_AUTO_WITHIN;
            let seeking = tile.wanted_seek.is_some() || tile.pending_seek.is_some();
            if tile.catch_up.stays_far(now, far && !seeking) {
                self.wall.settle_catch_up(key.channel, CatchUpWish::Held);
            }
            if far {
                tile.catch_up.hold(Speed::NORMAL);
            } else {
                let pace = self.wall.pace(wish);
                // The distance from live that the controls show.
                let beyond = target.zip(tile.position_ms()).map(|(target, position_ms)| {
                    let live_ms = tile.edge.at(now, edge_ms.max(newest_ms));
                    (live_ms as f64 - position_ms as f64) / 1000.0 - target
                });
                tile.catch_up.enable();
                let underruns = tile.player.stats().underruns;
                tile.catch_up
                    .update(now, remaining, beyond, underruns, pace);
            }
            let until_live = matches!(wish, CatchUpWish::On | CatchUpWish::At(_));
            if until_live && !seeking && tile.catch_up.is_there() {
                self.wall.settle_catch_up(key.channel, CatchUpWish::Auto);
            }
        } else {
            tile.catch_up.hold(wish.picked());
        }
    }

    /// Plays every stream at the speed its catch-up asks for. Streams that a sync
    /// group lined up stay together: they play at the lowest of theirs, so that the
    /// group gets as close to live as its latest stream can.
    fn share_speeds(&self, current: &mut WatchState) {
        let groups: Vec<(Vec<u64>, bool)> = self.wall.sync.groups.with_untracked(|groups| {
            groups
                .iter()
                .filter(|group| !group.aligned().is_empty())
                .map(|group| (group.aligned().to_vec(), group.needs_pass()))
                .collect()
        });
        for (aligned, needs_pass) in groups {
            let mut tiles: Vec<(u64, &mut Tile)> = current
                .tiles
                .iter_mut()
                .filter(|(key, _)| aligned.contains(&key.channel))
                .map(|(key, tile)| (key.channel, tile))
                .collect();
            let lowest = tiles
                .iter()
                .map(|(_, tile)| tile.catch_up.offer())
                .reduce(|(speed, ramp), other| (speed.min(other.0), ramp.min(other.1)));
            let Some((mut speed, mut ramp)) = lowest else {
                continue;
            };
            if needs_pass {
                speed = speed.clamp(1.0 - RESAMPLED, 1.0 + RESAMPLED);
                ramp = f64::from(speed);
            }
            let mut changed = false;
            for (channel, tile) in &mut tiles {
                tile.catch_up.follow((speed, ramp));
                if tile.play_at(speed) {
                    tracing::debug!(target: "media", channel, speed, "catch-up speed");
                    changed |= (speed - 1.0).abs() > RESAMPLED;
                }
            }
            if changed {
                self.wall.postpone_sync(aligned[0]);
            }
        }
        for (key, tile) in &mut current.tiles {
            let alone = self
                .wall
                .sync
                .groups
                .with_untracked(|groups| aligned_group(groups, key.channel).is_none());
            let speed = tile.catch_up.current_speed;
            if alone && tile.pause.is_none() && tile.play_at(speed) {
                tracing::debug!(target: "media", channel = key.channel, speed, "catch-up speed");
                // It moves against the rest of its sync group.
                self.wall.invalidate_member(key.channel);
            }
        }
    }

    /// Reports a player's position: the daemon's flow control reads it, and
    /// without it paces against an estimate that races ahead of what is played.
    /// Every five seconds, or on a jump (a seek landed, a stall recovered), or
    /// when what the stream may be served changed.
    fn heartbeat(&self, key: &StreamKey, tile: &mut Tile, look: &Look) {
        let position = tile.player.position();
        let now = std::time::Instant::now();
        let elapsed = now.duration_since(tile.last_heartbeat);
        let wish = Wish {
            parked: tile.pause.is_some_and(|pause| pause.parked),
            ..self.wish(key.channel, look.main)
        };
        let speed = if tile.pause.is_some() {
            0.0
        } else {
            tile.speed
        };
        // The daemon keeps ahead of a stream by how fast it plays.
        let paced = tile.pause.is_some()
            || (tile.last_rate - speed).abs() <= tile.last_rate / 10.0
            || elapsed < RATE_REST;
        if elapsed < Duration::from_secs(5)
            && wish == tile.wish
            && paced
            && !jumped(tile.last_sent_ms, position, elapsed, speed)
        {
            return;
        }
        let reported = tile.position_ms().map_or(PlaybackPosition::Live, |pts_ms| {
            PlaybackPosition::Absolute { pts_ms }
        });
        self.intents.send(Request::StreamUpdate {
            key: key.clone(),
            playback: playback_at(reported, wish, tile.speed),
        });
        // The player's counters at the heartbeat cadence, beside the daemon's
        // own stream-update lines: puts vs presented (slot overwrites),
        // ring-overflow samples and underruns.
        let stats = tile.player.stats();
        tracing::debug!(
            target: "media",
            channel = key.channel,
            frames = stats.video_frames,
            presented = stats.video_presented,
            late = stats.video_dropped_late,
            seek_dropped = stats.video_dropped_seek,
            audio_pkts = stats.audio_packets,
            samples_dropped = stats.audio_samples_dropped,
            underruns = stats.underruns,
            resyncs = stats.resyncs,
            "player stats"
        );
        tile.last_heartbeat = now;
        tile.last_rate = tile.speed;
        tile.wish = wish;
        tile.last_sent_ms = position;
    }

    /// Asks for the chat at where the past broadcast is, while the chat is shown.
    fn follow_past_chat(&self, position_ms: u64) {
        let hidden = self.wall.chat.closed.get_untracked() && !self.wall.chat.open.get_untracked();
        if hidden {
            return;
        }
        let asked = self.wall.past.playing.with_untracked(|past| {
            let past = past.as_ref()?;
            let broadcast = (past.channel(), past.stream_id());
            Some((broadcast, past.on_air_ms(position_ms)))
        });
        if let Some((broadcast, at_ms)) = asked {
            let chat = &self.state.vods.chat;
            chat.follow(broadcast, Some(position_ms), at_ms, &self.intents);
        }
    }

    /// Takes the chat of a live stream that is behind to the moment on screen.
    /// `behind` has every one of them, with how far that is.
    fn follow_rewound_chat(&self, behind: &FewMap<u64, u64>) {
        let hidden = self.wall.chat.closed.get_untracked() && !self.wall.chat.open.get_untracked();
        let of = self
            .wall
            .chat
            .shown
            .get_untracked()
            .filter(|_| !hidden)
            .and_then(|id| Some((id, *behind.get(&id)?)))
            .and_then(|(id, lag_ms)| {
                let channel = find_channel(self.state.channels, id)?;
                let stream_id = channel.with_untracked(|channel| channel.stream_id)?;
                Some(((id, stream_id), lag_ms))
            });
        let broadcast = of.map(|(broadcast, _)| broadcast);
        if self.wall.chat.rewound.get_untracked() != broadcast {
            self.wall.chat.rewound.set(broadcast);
            self.wall.chat.keep_live.set(false);
        }
        let chat = &self.state.vods.chat;
        match of {
            Some((broadcast, lag_ms)) => {
                let at_ms = crate::format::now_ms().saturating_sub_unsigned(lag_ms);
                chat.follow(broadcast, None, at_ms, &self.intents);
            }
            None => chat.clear(),
        }
    }

    /// Publishes what each tile's controls show, when it changed. The readouts go
    /// with the frames, as `drawing` says one is about to be drawn: on their own
    /// they would keep the window redrawing.
    fn report(&self, current: &mut WatchState, look: &Look, drawing: bool) {
        let mut playback = FewMap::new();
        let mut readouts = FewMap::new();
        let mut behind = FewMap::new();
        let mut shapes = self.wall.tiles.shapes.get_untracked();
        let mut refresh = drawing;
        let now = std::time::Instant::now();
        for (key, tile) in &mut current.tiles {
            let id = key.channel;
            let playing = tile.player.has_started();
            if playing {
                current.failures.remove(&id);
            }
            let edge = self.live_edge(key, tile, &look.edges);
            let seeking = tile
                .wanted_seek
                .map(|wanted| wanted.target)
                .or(tile.pending_seek);
            let position = match seeking {
                Some(PendingSeek::Precise(target)) => Some(target),
                Some(PendingSeek::LiveEdge) => edge,
                None => tile.position_ms(),
            };
            let recording = self
                .wall
                .past
                .playing
                .get_untracked()
                .filter(|_| key.is_past());
            if recording.is_some()
                && let Some(position) = position
            {
                self.wall.past.at.set(position);
                self.wall.past.keep();
                self.follow_past_chat(position);
            }
            let live = edge
                .filter(|_| recording.is_none())
                .map(|edge| tile.edge.at(now, edge));
            let settled = tile
                .lag
                .is_some_and(|(since, _)| now.duration_since(since) < LAG_REFRESH);
            let lag_ms = live
                .zip(position)
                .map(|(live, position)| live.saturating_sub(position));
            if seeking.is_some() || !settled {
                tile.lag = lag_ms.map(|lag_ms| (now, lag_ms));
                refresh = true;
            }
            readouts.insert(
                id,
                Readout::new(
                    lag_ms,
                    tile.speed,
                    position,
                    edge,
                    lag_ms.map(|lag_ms| {
                        let pace = self.wall.pace(self.wall.catch_up_wish(id));
                        let target = f64::from(self.wall.live_target(id).unwrap_or(0));
                        pace.time_to_live(lag_ms as f64 / 1000.0 - target)
                    }),
                ),
            );
            let start_ms = recording.map(|recording| recording.start_ms);
            let shown = Playback::new(
                playing,
                position,
                edge,
                tile.lag.map(|(_, lag)| lag),
                tile.player.error(),
            )
            .sought_back(tile.wanted_seek.map_or(tile.sought_back, |wanted| {
                wanted.target != PendingSeek::LiveEdge
            }))
            .recorded_from(start_ms)
            .sound_only(tile.player.is_sound_only());
            if shown.behind_ms().is_some()
                && let Some(lag_ms) = lag_ms
            {
                behind.insert(id, lag_ms);
            }
            playback.insert(id, shown);
            if let Some(shape) = tile.player.shape() {
                shapes.insert(id, shape);
            }
        }
        if self
            .wall
            .tiles
            .shapes
            .with_untracked(|known| *known != shapes)
        {
            self.wall.tiles.shapes.set(shapes);
        }
        if self.wall.past.playing.with_untracked(Option::is_none) {
            self.follow_rewound_chat(&behind);
        }
        for (id, failure) in &current.failures {
            playback.get_or_insert_with(*id, Playback::default).failure = Some(failure.clone());
        }
        if self
            .wall
            .tiles
            .playback
            .with_untracked(|shown| **shown != playback)
        {
            self.wall.tiles.playback.set(Rc::new(playback));
        }
        if refresh
            && self
                .wall
                .tiles
                .readouts
                .with_untracked(|shown| *shown != readouts)
        {
            self.wall.tiles.readouts.set(readouts);
        }
    }
}

/// Where a seek to `target_ms` goes.
pub(super) fn seek_target(target_ms: u64, edge_ms: Option<u64>) -> PendingSeek {
    if edge_ms.is_some_and(|edge| target_ms.saturating_add(LIVE_SNAP_MS) >= edge) {
        PendingSeek::LiveEdge
    } else {
        PendingSeek::Precise(target_ms)
    }
}

/// Where a seek to `target_ms` goes in a recording. The end itself is the moment
/// after its last picture.
fn within(past: &PastBroadcast, target_ms: u64) -> u64 {
    let last_ms = past.end_ms.saturating_sub(RECORDING_TAIL_MS);
    target_ms.min(last_ms).max(past.start_ms)
}

/// Whether a recording at `position_ms` has nothing left to play. The media can
/// be a little shorter than the playlist said, and then the clock is `still`; one
/// without sound has a clock that runs on.
const fn has_ended(past: &PastBroadcast, position_ms: u64, still: bool) -> bool {
    let left_ms = past.end_ms.saturating_sub(position_ms);
    left_ms == 0 || still && left_ms <= RECORDING_SHORT_MS
}

/// The one of `shown` that something about a single stream is for: the one under
/// the pointer, or else the first primary one, or else the first.
pub(super) fn subject(shown: &[u64], pointed: Option<u64>, primary: &[u64]) -> Option<u64> {
    pointed
        .filter(|id| shown.contains(id))
        .or_else(|| shown.iter().find(|id| primary.contains(id)).copied())
        .or_else(|| shown.first().copied())
}

/// Whether the playhead moved more than two seconds away from where playing on
/// from the last report would have put it.
fn jumped(sent: Option<i64>, position: Option<i64>, elapsed: Duration, speed: f32) -> bool {
    let (Some(sent), Some(position)) = (sent, position) else {
        return false;
    };
    let played = (elapsed.as_secs_f64() * 1000.0 * f64::from(speed)) as i64;
    (position - sent - played).abs() > 2_000
}

/// Runs the watch tick, then arms the next one.
///
/// Each tick is timed from when the last one was due and not from its end, so that
/// what it steers by keeps its pace.
///
/// The timer only borrows the slot its handle is in. ZGUI drops a closing
/// window's timers while it holds their list, so a timer that owned a handle
/// would cancel into that list and panic.
///
/// Not the free `set_timeout`: every call of that leaves a cleanup with the
/// window, which keeps the timer's memory until the window closes.
pub(super) fn arm_watch(
    context: Rc<WatchContext>,
    slot: &Rc<RefCell<Option<zgui::view::TimeoutHandle>>>,
    due: std::time::Instant,
) {
    let Some(timers) = Timers::current() else {
        tracing::error!(target: "ui", "the watch tick has no window to run in");
        return;
    };
    let next = Rc::downgrade(slot);
    let delay = due.saturating_duration_since(std::time::Instant::now());
    let handle = timers.set_timeout(delay, move || {
        context.tick();
        let playing = context
            .watch
            .borrow()
            .as_ref()
            .is_some_and(|current| !current.tiles.is_empty());
        let every = if playing { PLAY_TICK } else { IDLE_TICK };
        if let Some(slot) = next.upgrade() {
            arm_watch(
                context,
                &slot,
                next_tick(due, every, std::time::Instant::now()),
            );
        }
    });
    *slot.borrow_mut() = Some(handle);
}

/// How often the watch tick runs while a stream plays, and while none does.
const PLAY_TICK: Duration = Duration::from_millis(50);

pub(super) const IDLE_TICK: Duration = Duration::from_millis(250);

/// When the tick after the one that was due at `due` is. Ticks that were missed
/// are not made up for.
fn next_tick(
    due: std::time::Instant,
    every: Duration,
    now: std::time::Instant,
) -> std::time::Instant {
    (due + every).max(now)
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroU64;

    use siphon_shared::riffle::RecordingView;

    use super::*;

    #[test]
    fn ticks_keep_their_pace_and_missed_ones_are_not_made_up_for() {
        let start = std::time::Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        // One that ran late or took a while does not move the next.
        assert_eq!(next_tick(at(0), PLAY_TICK, at(3)), at(50));
        // After a stall it goes on from there.
        assert_eq!(next_tick(at(50), PLAY_TICK, at(500)), at(500));
        assert_eq!(next_tick(at(500), PLAY_TICK, at(501)), at(550));
    }

    #[test]
    fn keys_are_for_the_stream_under_the_pointer_or_the_first_primary_one() {
        let wall = [1, 2, 3, 4];
        assert_eq!(subject(&wall, Some(4), &[3, 2]), Some(4));
        assert_eq!(subject(&wall, None, &[3, 2]), Some(2), "in display order");
        assert_eq!(subject(&wall, Some(9), &[]), Some(1), "it left the wall");
        assert_eq!(subject(&[], Some(9), &[9]), None);
    }

    #[test]
    fn a_recording_ends_where_its_media_does() {
        let recording = PastBroadcast::recording(Rc::new(RecordingView {
            stream_id: NonZeroU64::MIN,
            variant: "source".into(),
            source: None,
            recorded_at_ms: 0,
            start_ms: 60_000,
            end_ms: 600_000,
            bytes: 0,
        }));
        assert!(has_ended(&recording, 600_100, false), "past it");
        assert!(has_ended(&recording, 599_200, true), "short of it");
        assert!(!has_ended(&recording, 599_200, false), "still playing");
        assert!(!has_ended(&recording, 300_000, true), "waiting for media");

        assert_eq!(within(&recording, 0), 60_000);
        assert_eq!(within(&recording, 300_000), 300_000);
        assert_eq!(within(&recording, u64::MAX), 599_000);
    }

    #[test]
    fn a_seek_near_the_live_edge_goes_live() {
        assert!(seek_target(98_000, Some(100_000)) == PendingSeek::LiveEdge);
        assert!(seek_target(150_000, Some(100_000)) == PendingSeek::LiveEdge);
        assert!(seek_target(60_000, Some(100_000)) == PendingSeek::Precise(60_000));
        assert!(seek_target(60_000, None) == PendingSeek::Precise(60_000));
    }

    #[test]
    fn playing_on_after_a_seek_is_not_a_jump() {
        let second = Duration::from_secs(1);
        assert!(!jumped(Some(10_000), Some(13_000), 3 * second, 1.0));
        assert!(!jumped(Some(10_000), Some(18_000), 4 * second, 2.0));
        assert!(jumped(Some(10_000), Some(40_000), second, 1.0));
        assert!(jumped(Some(40_000), Some(10_000), second, 1.0));
        assert!(!jumped(None, Some(10_000), second, 1.0));
    }
}
