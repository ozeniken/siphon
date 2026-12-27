//! The ZGUI view: client-side top bar, the Manage desk, the Watch wall, and the
//! renderer setup.

use std::cell::Cell;
use std::cell::RefCell;
use std::collections::HashMap;
use std::collections::HashSet;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;

use siphon_shared::riffle::ChannelView;
use siphon_shared::riffle::ChatColor;
use siphon_shared::riffle::ChatKind;
use siphon_shared::riffle::ChatMessageView;
use siphon_shared::riffle::ChatRoomStatus;
use siphon_shared::riffle::ChatRoomView;
use siphon_shared::riffle::ChatSegment;
use siphon_shared::riffle::ConnHealth;
use siphon_shared::riffle::EmotePicture;
use siphon_shared::riffle::HypeTrainView;
use siphon_shared::riffle::LogEntry;
use siphon_shared::riffle::LogLevel;
use siphon_shared::riffle::LoginPhase;
use siphon_shared::riffle::OwnBan;
use siphon_shared::riffle::PipelineState;
use siphon_shared::riffle::PipelineView;
use siphon_shared::riffle::PlaybackPosition;
use siphon_shared::riffle::RaidView;
use siphon_shared::riffle::Request;
use siphon_shared::riffle::StreamKey;
use siphon_shared::riffle::StreamPlayback;
use siphon_shared::riffle::protocol::BTTV_EFFECT_PARTY;
use siphon_shared::riffle::protocol::BTTV_EFFECT_ROTATE_LEFT;
use siphon_shared::riffle::protocol::BTTV_EFFECT_ROTATE_RIGHT;
use siphon_shared::riffle::protocol::BTTV_EFFECT_ZERO_SPACE;
use siphon_shared::riffle::protocol::FFZ_EFFECT_APPEAR;
use siphon_shared::riffle::protocol::FFZ_EFFECT_BOUNCE;
use siphon_shared::riffle::protocol::FFZ_EFFECT_CURSED;
use siphon_shared::riffle::protocol::FFZ_EFFECT_FLIP_X;
use siphon_shared::riffle::protocol::FFZ_EFFECT_FLIP_Y;
use siphon_shared::riffle::protocol::FFZ_EFFECT_GREYSCALE;
use siphon_shared::riffle::protocol::FFZ_EFFECT_GROW_X;
use siphon_shared::riffle::protocol::FFZ_EFFECT_HYPER_RED;
use siphon_shared::riffle::protocol::FFZ_EFFECT_JAM;
use siphon_shared::riffle::protocol::FFZ_EFFECT_LEAVE;
use siphon_shared::riffle::protocol::FFZ_EFFECT_RAINBOW;
use siphon_shared::riffle::protocol::FFZ_EFFECT_ROTATE;
use siphon_shared::riffle::protocol::FFZ_EFFECT_SEPIA;
use siphon_shared::riffle::protocol::FFZ_EFFECT_SHAKE;
use siphon_shared::riffle::protocol::FFZ_EFFECT_SLIDE;
use siphon_shared::settings::ClientSettings;
use siphon_shared::settings::HdrMode;
use siphon_shared::settings::PreferredQuality;
use zgui::prelude::*;
use zgui::reactive::LocalStorage;
use zgui::reactive::RenderEffect;
use zgui::reactive::RwSignal;
use zgui::reactive::Signal;
use zgui::reactive::StoredValue;
use zgui::reactive::UnsyncCallback;
use zgui::runtime::image::ImageBytes;
use zgui::runtime::use_window;
#[cfg(windows)]
use zgui::runtime::use_windows;
use zgui::vocab::Key;
use zgui::vocab::NamedKey;
use zgui_ui::prelude::*;
use zgui_ui_tokens::prelude::*;

use crate::css::SHEET;
use crate::css::THEME_CSS;
use crate::decode::AudioTap;
use crate::decode::CAPTURE_RATE;
use crate::decode::align;
use crate::emote::Piece;
use crate::emote::compose;
use crate::format::format_ago;
use crate::format::format_bytes;
use crate::format::format_count;
use crate::format::format_duration_ms;
use crate::format::format_uptime;
use crate::riffle::IntentSender;
use crate::riffle::PairPhase;
use crate::riffle::UiEvent;
use crate::riffle::UiState;
use crate::settings::Display;
#[cfg(windows)]
use crate::tray::TrayAction;

/// Which workspace the window shows.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Manage,
    Watch,
}

/// Which tab the right rail of Manage shows.
#[derive(Clone, Copy, PartialEq, Eq)]
enum RailTab {
    Recordings,
    Notifications,
    Settings,
}

/// Lanes being decoded: one player per wall tile (capped at
/// [`MAX_DECODERS`]), owned by the window (`run`), not `UiState` — a
/// player is a thread and an audio stream, not protocol state. Every
/// wall player is rendered; audibility follows the per-stream Mute/Solo
/// mixer toggles (mute zeroes output but keeps the transport running).
/// The bookkeeping fields describe the focused anchor.
struct WatchState {
    tiles: HashMap<StreamKey, Tile>,
    /// When a stream that just failed may be opened again.
    retry_at: HashMap<StreamKey, std::time::Instant>,
    anchor: Option<StreamKey>,
    /// Why the anchor last failed, shown until its next frame.
    failure: Option<String>,
    /// A seek sent, awaiting its `StreamStarted`.
    pending_seek: Option<PendingSeek>,
    last_heartbeat: std::time::Instant,
    last_sent_ms: Option<i64>,
    /// Catch-up servo state (see [`CatchUp`]).
    catch_up: CatchUp,
}

impl WatchState {
    fn new() -> Self {
        Self {
            tiles: HashMap::new(),
            retry_at: HashMap::new(),
            anchor: None,
            failure: None,
            pending_seek: None,
            last_heartbeat: std::time::Instant::now(),
            last_sent_ms: None,
            catch_up: CatchUp::default(),
        }
    }

    /// Moves the focus to another tile, or none. The tile that loses it goes
    /// back to normal speed: catch-up only ever steers the anchor.
    fn set_anchor(&mut self, anchor: Option<StreamKey>, wall: &Wall) {
        if self.anchor == anchor {
            return;
        }
        if let Some(tile) = self.anchor.as_ref().and_then(|key| self.tiles.get(key)) {
            tile.player.set_speed(1.0);
        }
        self.anchor = anchor;
        self.failure = None;
        self.pending_seek = None;
        self.last_heartbeat = std::time::Instant::now();
        self.last_sent_ms = None;
        self.catch_up = CatchUp::default();
        wall.catch_up_speed.set(1.0);
    }

    /// Notes why a stream could not go on, and holds it back for a moment.
    fn fail(&mut self, key: &StreamKey, failure: String, wall: &Wall) {
        tracing::warn!(target: "media", channel = key.channel, "{failure}");
        self.retry_at
            .insert(key.clone(), std::time::Instant::now() + REOPEN_DELAY);
        if self.anchor.as_ref() == Some(key) {
            self.failure = Some(failure);
            self.pending_seek = None;
            self.last_sent_ms = None;
            self.catch_up = CatchUp::default();
            wall.catch_up_speed.set(1.0);
        }
    }

    fn anchor_player(&self) -> Option<&crate::decode::Player> {
        self.anchor
            .as_ref()
            .and_then(|key| self.tiles.get(key))
            .map(|tile| &tile.player)
    }
}

/// One stream being decoded.
struct Tile {
    player: crate::decode::Player,
    /// When it was opened: the grace window before the daemon's lane row
    /// exists (attach resolves variants and spawns the pipeline).
    opened_at: std::time::Instant,
    /// Whether the lane row has been seen: only its later disappearance
    /// means the lane is gone (before that, absence is just slow attach).
    saw_lane: bool,
}

/// How long a stream may take to get its lane row.
const OPEN_GRACE: Duration = Duration::from_secs(15);
/// How long a stream that failed waits before it is opened again.
const REOPEN_DELAY: Duration = Duration::from_secs(1);

impl Tile {
    /// Why this tile has to be closed, if it does. The daemon removes a lane
    /// that ended, and a new connection starts with none, so this is also what
    /// reopens every tile after a reconnect.
    fn ended(&mut self, has_lane: bool, now: std::time::Instant) -> Option<&'static str> {
        if self.player.is_finished() {
            return Some("the player stopped (the connection or the stream ended)");
        }
        if has_lane {
            self.saw_lane = true;
            None
        } else if self.saw_lane {
            Some("the stream ended")
        } else if now.duration_since(self.opened_at) >= OPEN_GRACE {
            Some("the stream did not open (see Logs under Notifications)")
        } else {
            None
        }
    }
}

/// Everything the watched lanes need from the window, shared by the tick and
/// the controls.
struct WatchContext {
    state: UiState,
    intents: Rc<IntentSender>,
    watch: Rc<RefCell<Option<WatchState>>>,
    video_slot: Arc<Mutex<HashMap<StreamKey, Arc<crate::decode::VideoSlot>>>>,
    video_rect: Arc<Mutex<HashMap<u64, crate::renderer::VideoRect>>>,
    mode: RwSignal<Mode, LocalStorage>,
    watching: RwSignal<Option<StreamKey>, LocalStorage>,
    status: RwSignal<String, LocalStorage>,
    wall: Wall,
    device: Rc<RefCell<Option<Arc<crate::decode::HwDevice>>>>,
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// The playback a lane is opened with, or a report of where it is.
const fn playback_at(position: PlaybackPosition) -> StreamPlayback {
    StreamPlayback {
        position,
        rate: 1.0,
        buffer_ms: 0,
    }
}

/// The MPV prototype's catch-up controller: keep the moving average of
/// remaining time-to-live-edge near a small target by steering playback
/// tempo (exponential response, hysteresis deadzone, sample window and
/// decision interval).
struct CatchUp {
    enabled: bool,
    correction_active: bool,
    current_speed: f32,
    last_decision: Option<std::time::Instant>,
    samples: std::collections::VecDeque<(std::time::Instant, f64)>,
    /// The streaming target in seconds behind the newest media.
    floor: f64,
    /// The player's underrun count when last seen.
    underruns: Option<u64>,
    /// When the floor last moved.
    floor_moved: Option<std::time::Instant>,
}

// The prototype's 0.5 s target assumes a continuously available edge.
// HLS here lists segments in ~1.5-2 s steps, so a playback position inside
// the newest segment would run past its end and wait for the next listing;
// 1.5 s keeps at least ~0.5 s of available media at the bottom of the step.
const CATCH_UP_TARGET_REMAINING: f64 = 1.5;
// Media past the listed edge means segments are arriving as they download,
// without the steps: catch-up then plays as close behind the newest of it as
// it can. The floor starts low and rises each time the audio runs dry.
const CATCH_UP_FLOOR_START: f64 = 0.15;
const CATCH_UP_FLOOR_STEP: f64 = 0.1;
const CATCH_UP_FLOOR_MAX: f64 = 1.5;
/// A floor raised by a network hiccup comes back down after this long without
/// another.
const CATCH_UP_FLOOR_DECAY: Duration = Duration::from_secs(20);
const CATCH_UP_STREAMING_RESPONSE_K: f64 = 0.3;
const CATCH_UP_MIN_SPEED: f32 = 0.9;
const CATCH_UP_MAX_SPEED: f32 = 2.0;
const CATCH_UP_DEADZONE_OUTER: f64 = 0.03;
const CATCH_UP_DEADZONE_INNER: f64 = 0.015;
const CATCH_UP_SAMPLE_WINDOW: Duration = Duration::from_secs(1);
const CATCH_UP_DECISION_INTERVAL: Duration = Duration::from_millis(200);
const CATCH_UP_RESPONSE_K: f64 = 0.17;

impl Default for CatchUp {
    fn default() -> Self {
        Self {
            enabled: false,
            correction_active: true,
            current_speed: 1.0,
            last_decision: None,
            samples: std::collections::VecDeque::new(),
            floor: CATCH_UP_FLOOR_START,
            underruns: None,
            floor_moved: None,
        }
    }
}

impl CatchUp {
    /// Enables the servo: starts looking for an outer-deadzone error.
    fn enable(&mut self) {
        if !self.enabled {
            self.enabled = true;
            self.correction_active = true;
            self.last_decision = None;
            self.samples.clear();
            self.underruns = None;
        }
    }

    /// Moves the streaming floor by whether the audio ran dry since the last
    /// look, and returns it.
    fn floor(&mut self, now: std::time::Instant, underruns: u64) -> f64 {
        let moved = *self.floor_moved.get_or_insert(now);
        if self.underruns.is_some_and(|seen| underruns > seen) {
            // One raise per dry spell, however many callbacks it spans.
            if now.saturating_duration_since(moved) >= CATCH_UP_SAMPLE_WINDOW {
                self.floor = (self.floor + CATCH_UP_FLOOR_STEP).min(CATCH_UP_FLOOR_MAX);
                self.floor_moved = Some(now);
            }
        } else if now.saturating_duration_since(moved) >= CATCH_UP_FLOOR_DECAY {
            self.floor = (self.floor - CATCH_UP_FLOOR_STEP / 2.0).max(CATCH_UP_FLOOR_START);
            self.floor_moved = Some(now);
        }
        self.underruns = Some(underruns);
        self.floor
    }

    /// Disables the servo; returns `true` when the caller must send 1.0x.
    fn disable(&mut self) -> bool {
        let reset = self.enabled || (self.current_speed - 1.0).abs() > 1e-3;
        self.enabled = false;
        self.correction_active = false;
        self.current_speed = 1.0;
        self.last_decision = None;
        self.samples.clear();
        reset
    }

    /// One observation of remaining seconds to the live edge. Returns the
    /// new speed when it changed by more than the prototype's 0.01 step.
    fn update(
        &mut self,
        now: std::time::Instant,
        remaining: f64,
        streaming: bool,
        underruns: u64,
    ) -> Option<f32> {
        if !self.enabled {
            return None;
        }
        let (target, response) = if streaming {
            (self.floor(now, underruns), CATCH_UP_STREAMING_RESPONSE_K)
        } else {
            (CATCH_UP_TARGET_REMAINING, CATCH_UP_RESPONSE_K)
        };
        self.samples.push_back((now, remaining));
        while self
            .samples
            .front()
            .is_some_and(|(at, _)| now.saturating_duration_since(*at) > CATCH_UP_SAMPLE_WINDOW)
        {
            self.samples.pop_front();
        }
        if let Some(last) = self.last_decision
            && now.saturating_duration_since(last) < CATCH_UP_DECISION_INTERVAL
        {
            return None;
        }
        self.last_decision = Some(now);
        // Never empty: the sample pushed above has no age.
        let average =
            self.samples.iter().map(|(_, value)| *value).sum::<f64>() / self.samples.len() as f64;
        let error = average - target;
        let abs_error = error.abs();
        if self.correction_active && abs_error <= CATCH_UP_DEADZONE_INNER {
            self.correction_active = false;
            if (self.current_speed - 1.0).abs() > 1e-3 {
                self.current_speed = 1.0;
                return Some(1.0);
            }
            return None;
        }
        self.correction_active |= abs_error >= CATCH_UP_DEADZONE_OUTER;
        let speed = if self.correction_active {
            (response * error)
                .exp()
                .clamp(f64::from(CATCH_UP_MIN_SPEED), f64::from(CATCH_UP_MAX_SPEED))
        } else {
            1.0
        };
        let speed = speed as f32;
        if (self.current_speed - speed).abs() <= 0.01 {
            return None;
        }
        self.current_speed = speed;
        Some(speed)
    }
}

/// Concurrent decoders the wall keeps alive: the anchor plus the next
/// tiles in display order. Bounded by surface memory (a 64-surface
/// pool per decoder) and by the iGPU's aggregate decode rate
/// (measured ~350 fps: four 1080p60 streams fit, six are borderline).
const MAX_DECODERS: usize = 4;

/// A seek in flight, awaiting the daemon's `StreamStarted` reply.
#[derive(Clone, Copy)]
enum PendingSeek {
    /// Discard frames before this precise target (broadcast ms).
    Precise(u64),
    /// Discard at the daemon's own start (a seek to the live edge).
    LiveEdge,
}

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
    fn open_tile(&self, key: &StreamKey, audible: bool) -> Result<Tile, String> {
        let device = self.device()?;
        let feed = self
            .state
            .register_feed(key)
            .ok_or_else(|| "not connected to a backend".to_owned())?;
        let player = crate::decode::Player::start(feed, key.clone(), device, audible).map_err(
            |failure| {
                self.state.unregister_feed(key);
                failure.to_string()
            },
        )?;
        lock(&self.video_slot).insert(key.clone(), Arc::clone(player.slot()));
        self.wall
            .taps
            .borrow_mut()
            .insert(key.channel, player.tap());
        self.intents.send(Request::StreamOpen {
            key: key.clone(),
            playback: playback_at(PlaybackPosition::Live),
        });
        Ok(Tile {
            player,
            opened_at: std::time::Instant::now(),
            saw_lane: false,
        })
    }

    /// Stops decoding one stream (its audio stops with it), closes its lane
    /// and unplugs the renderer slot, so the tile's hole goes dark.
    fn close_tile(&self, key: StreamKey, mut tile: Tile) {
        tile.player.close();
        self.state.unregister_feed(&key);
        self.wall.taps.borrow_mut().remove(&key.channel);
        self.wall.invalidate_member(key.channel);
        lock(&self.video_slot).remove(&key);
        self.intents.send(Request::StreamClose { key });
    }

    /// Watches a stream: it becomes the wall's anchor, and starts now if no
    /// tile shows it yet. Audio routing stays with each stream's Mute and Solo
    /// toggles, and no quality is named: the daemon resolves its best variant.
    fn start(&self, id: u64) {
        let channels = self.state.channels.get_untracked();
        self.wall.promote(&channels, id);
        self.mode.set(Mode::Watch);
        let key = StreamKey::new(id, None);
        tracing::info!(target: "media", channel = key.channel, "watch start requested");
        let mut guard = self.watch.borrow_mut();
        let current = guard.get_or_insert_with(WatchState::new);
        current.set_anchor(Some(key.clone()), &self.wall);
        if !current.tiles.contains_key(&key) {
            let audible = audible_ids(&self.wall, &self.wall.members(&channels)).contains(&id);
            match self.open_tile(&key, audible) {
                Ok(tile) => {
                    current.tiles.insert(key.clone(), tile);
                    self.status.set("starting…".to_owned());
                }
                Err(failure) => {
                    current.fail(&key, failure, &self.wall);
                    return;
                }
            }
        }
        self.watching.set(Some(key));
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
        self.watching.set(None);
        self.status.set(String::new());
    }

    /// Seeks the anchor to the live edge.
    fn seek_live(&self) {
        let mut guard = self.watch.borrow_mut();
        if let Some(current) = guard.as_mut() {
            self.send_seek(current, PendingSeek::LiveEdge);
        }
    }

    /// Seeks the anchor by `delta` milliseconds.
    fn seek_by(&self, delta: i64) {
        let mut guard = self.watch.borrow_mut();
        let Some(current) = guard.as_mut() else {
            return;
        };
        let played = current.anchor_player().and_then(|player| {
            player
                .position()
                .or_else(|| player.last_put_pts().and_then(|ms| i64::try_from(ms).ok()))
        });
        let position = played.or_else(|| {
            self.state.lanes.get_untracked().iter().find_map(|lane| {
                lane.with_untracked(|lane| {
                    (Some(&lane.key) == current.anchor.as_ref())
                        .then(|| i64::try_from(lane.position_ms).ok())
                        .flatten()
                })
            })
        });
        // Nothing has played yet, so there is nothing to seek from.
        let Some(position) = position else {
            return;
        };
        let target = u64::try_from(position + delta).unwrap_or(0);
        self.send_seek(current, PendingSeek::Precise(target));
    }

    fn send_seek(&self, current: &mut WatchState, seek: PendingSeek) {
        let Some(key) = current.anchor.clone() else {
            return;
        };
        let (discard, target) = match seek {
            PendingSeek::Precise(pts_ms) => (Some(pts_ms), PlaybackPosition::Absolute { pts_ms }),
            PendingSeek::LiveEdge => (None, PlaybackPosition::Live),
        };
        // The last seek's answer must not be taken for this one's.
        self.state.started.set(None);
        current.pending_seek = Some(seek);
        if let Some(player) = current.anchor_player() {
            player.seek_sent(discard);
        }
        // Its delay against the rest of a sync group was measured where it was.
        self.wall.invalidate_member(key.channel);
        self.intents.send(Request::StreamSeek { key, target });
    }

    /// One watch tick (every 250 ms idle, every 16 ms while a lane is
    /// watched, the cadence that paces presented frames, see `arm_watch`):
    /// publishes the tile rects for the renderer, opens and closes tiles to
    /// match the wall, applies a seek's `StreamStarted`, steers catch-up,
    /// sends the playback heartbeat and refreshes the status line.
    fn tick(&self) {
        let members = self.wall.members(&self.state.channels.get_untracked());
        self.publish_rects(&members);

        // Take the state out for the tick, so no borrow of the cell is held
        // across the work below.
        let Some(mut current) = self.watch.borrow_mut().take() else {
            return;
        };
        self.reconcile(&mut current, &members);
        if let Some(anchor) = current.anchor.clone()
            && current.tiles.contains_key(&anchor)
        {
            self.apply_seek(&mut current, &anchor);
            self.steer_catch_up(&mut current, &anchor);
            self.heartbeat(&mut current, &anchor);
        }
        self.report(&mut current);
        *self.watch.borrow_mut() = Some(current);
    }

    /// Every wall tile's rect, for the renderer's per-tile video passes.
    /// Outside the Watch workspace no tile is on screen, so the rects clear
    /// and the underlays rest (players keep decoding and sounding).
    fn publish_rects(&self, members: &[u64]) {
        let mut rects = HashMap::new();
        if self.mode.get_untracked() == Mode::Watch {
            for (id, node) in self.wall.tile_surfaces() {
                if members.contains(&id)
                    && let Some(bounds) = node.window_bounds()
                {
                    rects.insert(
                        id,
                        (
                            bounds.origin.x.0,
                            bounds.origin.y.0,
                            bounds.size.width.0,
                            bounds.size.height.0,
                        ),
                    );
                }
            }
        }
        *lock(&self.video_rect) = rects;
    }

    /// Matches the players to the wall: every live member (anchor first,
    /// capped at [`MAX_DECODERS`]) gets one, and one whose channel left the
    /// wall or whose lane ended is closed. An ended lane is opened again after
    /// [`REOPEN_DELAY`] for as long as its channel stays on the wall.
    fn reconcile(&self, current: &mut WatchState, members: &[u64]) {
        let now = std::time::Instant::now();
        let desired: Vec<StreamKey> = members
            .iter()
            .take(MAX_DECODERS)
            .map(|id| StreamKey::new(*id, None))
            .collect();
        let audible = audible_ids(&self.wall, members);
        let lanes = self.state.lanes.get_untracked();

        let mut closing = Vec::new();
        for (key, tile) in &mut current.tiles {
            let has_lane = lanes
                .iter()
                .any(|lane| lane.with_untracked(|lane| lane.key == *key));
            let ended = tile.ended(has_lane, now);
            if ended.is_some() || !desired.contains(key) {
                closing.push((key.clone(), ended));
            }
        }
        for (key, ended) in closing {
            if let Some(tile) = current.tiles.remove(&key) {
                let failure = tile.player.error().or_else(|| ended.map(str::to_owned));
                self.close_tile(key.clone(), tile);
                if let Some(failure) = failure {
                    current.fail(&key, failure, &self.wall);
                } else if current.anchor.as_ref() == Some(&key) {
                    // The channel went offline before its lane did. Another
                    // anchor, if there is one, clears this.
                    current.failure = Some("the stream ended".to_owned());
                }
            }
        }
        current.retry_at.retain(|_, at| *at > now);

        // A stream that ended keeps its last word on screen while no other
        // takes its place.
        if let Some(first) = desired.first()
            && current
                .anchor
                .as_ref()
                .is_none_or(|anchor| !desired.contains(anchor))
        {
            current.set_anchor(Some(first.clone()), &self.wall);
        }

        for key in &desired {
            let audible = audible.contains(&key.channel);
            if !current.tiles.contains_key(key) && !current.retry_at.contains_key(key) {
                match self.open_tile(key, audible) {
                    Ok(tile) => {
                        current.tiles.insert(key.clone(), tile);
                    }
                    Err(failure) => current.fail(key, failure, &self.wall),
                }
            }
            if let Some(tile) = current.tiles.get(key) {
                tile.player.set_audible(audible);
                tile.player.set_gain(self.wall.gain_for(key.channel));
                tile.player.set_pan(self.wall.pan_for(key.channel));
            }
        }

        let watching = current
            .anchor
            .clone()
            .filter(|anchor| current.tiles.contains_key(anchor));
        if self.watching.get_untracked() != watching {
            self.watching.set(watching);
        }
    }

    /// Applies a seek's answer to the anchor's player (the discard target is
    /// the user's, the anchor is the daemon's start).
    fn apply_seek(&self, current: &mut WatchState, anchor: &StreamKey) {
        let Some(pending) = current.pending_seek else {
            return;
        };
        let Some((key, started)) = self.state.started.get_untracked() else {
            return;
        };
        if key != *anchor {
            return;
        }
        let target = match pending {
            // A start past the target answers an earlier seek, unless the
            // daemon says it had to clamp.
            PendingSeek::Precise(target) if !started.trimmed && started.start_pts_ms > target => {
                return;
            }
            PendingSeek::Precise(target) => target,
            PendingSeek::LiveEdge => started.start_pts_ms,
        };
        current.pending_seek = None;
        if let Some(player) = current.anchor_player() {
            player.seek(target, started.start_pts_ms);
        }
    }

    /// Tracks the daemon's live edge and the anchor's playhead, and steers its
    /// tempo with the MPV prototype's controller.
    fn steer_catch_up(&self, current: &mut WatchState, anchor: &StreamKey) {
        let Some(player) = current.tiles.get(anchor).map(|tile| &tile.player) else {
            return;
        };
        let speed = if self.wall.catch_up.get_untracked() {
            current.catch_up.enable();
            // The pipeline's reported edge as it is: extrapolating it at 1x
            // between playlist updates overstates the available media and runs
            // the ring dry.
            let edge = self
                .state
                .pipelines
                .get_untracked()
                .iter()
                .find_map(|pipeline| {
                    pipeline.with_untracked(|pipeline| {
                        (pipeline.key.channel == anchor.channel)
                            .then_some(pipeline.live_edge_ms)
                            .flatten()
                    })
                });
            let (Some(edge_ms), Some(position_ms)) = (edge, player.last_put_pts()) else {
                return;
            };
            let newest_ms = player.newest_pts().unwrap_or(0);
            let remaining = (edge_ms.max(newest_ms) as f64 - position_ms as f64) / 1000.0;
            let speed = current.catch_up.update(
                std::time::Instant::now(),
                remaining,
                newest_ms > edge_ms,
                player.stats().underruns,
            );
            if let Some(speed) = speed {
                tracing::debug!(
                    target: "media",
                    channel = anchor.channel,
                    speed,
                    remaining,
                    "catch-up speed"
                );
            }
            speed
        } else {
            current.catch_up.disable().then_some(1.0)
        };
        if let Some(speed) = speed {
            player.set_speed(speed);
            self.wall.catch_up_speed.set(speed);
            if (speed - 1.0).abs() > f32::EPSILON {
                // It drifts away from the delay its sync group measured.
                self.wall.invalidate_member(anchor.channel);
            }
        }
    }

    /// Reports every player's position: the daemon's flow control reads it.
    /// Every five seconds, or on a jump (a seek landed, a stall recovered).
    fn heartbeat(&self, current: &mut WatchState, anchor: &StreamKey) {
        let position = current
            .anchor_player()
            .and_then(crate::decode::Player::position);
        let now = std::time::Instant::now();
        let elapsed = now.duration_since(current.last_heartbeat);
        if elapsed < Duration::from_secs(5)
            && !jumped(
                current.last_sent_ms,
                position,
                elapsed,
                current.catch_up.current_speed,
            )
        {
            return;
        }
        let reported = position
            .and_then(|ms| u64::try_from(ms).ok())
            .or_else(|| {
                // Live anchor: report the consumed position (origin-corrected
                // to broadcast ms in `Player::last_put_pts`) instead of the
                // daemon's edge-minus-buffer estimate, which races ahead of
                // actual consumption and cycles the producer through
                // pause/supersede bursts.
                current
                    .anchor_player()
                    .and_then(crate::decode::Player::last_put_pts)
            })
            .map_or(PlaybackPosition::Live, |pts_ms| {
                PlaybackPosition::Absolute { pts_ms }
            });
        self.intents.send(Request::StreamUpdate {
            key: anchor.clone(),
            playback: playback_at(reported),
        });
        // Non-anchor players report their consumed position too: a
        // muted lane that never reports leaves the daemon pacing its
        // producer (and supersede-dropping) against a wall-clock
        // estimate that races ahead of actual consumption — measured
        // as ~1-2 s put/frame gaps at segment cadence on muted
        // tiles while the anchor stayed smooth.
        for (key, tile) in &current.tiles {
            if key != anchor
                && let Some(pts_ms) = tile.player.last_put_pts()
            {
                self.intents.send(Request::StreamUpdate {
                    key: key.clone(),
                    playback: playback_at(PlaybackPosition::Absolute { pts_ms }),
                });
            }
        }
        // Every player's counters at the heartbeat cadence, beside the
        // daemon's own stream-update lines: puts vs presented (slot
        // overwrites), ring-overflow samples, underruns, and what the
        // feed into the decoders dropped on the way.
        let media = self.state.media.get_untracked();
        let mut tiles: Vec<_> = current.tiles.iter().collect();
        tiles.sort_by_key(|(key, _)| key.channel);
        for (key, tile) in tiles {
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
                feed_dropped_video = media.map_or(0, |view| view.dropped_feed_video),
                feed_dropped_audio = media.map_or(0, |view| view.dropped_feed_audio),
                "player stats"
            );
        }
        current.last_heartbeat = now;
        current.last_sent_ms = position;
    }

    /// The status line: the anchor's failure until its next frame, else its
    /// counters.
    fn report(&self, current: &mut WatchState) {
        let playing = current
            .anchor_player()
            .map(|player| (player.error(), player.stats()));
        let text = match playing {
            Some((Some(error), _)) => error,
            Some((None, stats)) if stats.video_frames > 0 || current.failure.is_none() => {
                current.failure = None;
                let catch_note = if self.wall.catch_up.get_untracked() {
                    format!(
                        " · catch-up {:.2}×",
                        self.wall.catch_up_speed.get_untracked()
                    )
                } else {
                    String::new()
                };
                format!(
                    "playing — {} frames, {} late, {} seek-dropped, {} audio pkts, {} samples dropped, {} underruns{catch_note}",
                    stats.video_frames,
                    stats.video_dropped_late,
                    stats.video_dropped_seek,
                    stats.audio_packets,
                    stats.audio_samples_dropped,
                    stats.underruns,
                )
            }
            _ => current.failure.clone().unwrap_or_default(),
        };
        self.status.set(text);
    }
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
/// While a lane is watched the tick is the frame pacer: it sets the status
/// counters every pass, which is the damage that makes the (otherwise
/// damage-driven) UI draw, and only a draw maps the slot's newest frame. At the
/// idle 250 ms cadence a 60 fps stream presents at ~4 fps no matter how fast
/// the decoder puts.
///
/// The timer only borrows the slot its handle is in. ZGUI drops a closing
/// window's timers while it holds their list, so a timer that owned a handle
/// would cancel into that list and panic.
fn arm_watch(
    context: Rc<WatchContext>,
    slot: &Rc<RefCell<Option<zgui::view::TimeoutHandle>>>,
    delay: Duration,
) {
    let next = Rc::downgrade(slot);
    let handle = set_timeout(delay, move || {
        context.tick();
        let delay = if context.watch.borrow().is_some() {
            Duration::from_millis(16)
        } else {
            Duration::from_millis(250)
        };
        if let Some(slot) = next.upgrade() {
            arm_watch(context, &slot, delay);
        }
    });
    *slot.borrow_mut() = Some(handle);
}

/// One sync group on the Watch wall. `shifts_ms` records the output delay
/// applied to each member, in milliseconds relative to the group's latest
/// stream; the group can sit in a signal as plain integers.
#[derive(Clone, PartialEq, Eq, Debug)]
struct SyncGroup {
    id: u64,
    color_index: usize,
    members: Vec<u64>,
    synced: bool,
    /// The listening pass this group is in, if any.
    syncing: Option<u64>,
    shifts_ms: Vec<(u64, u64)>,
}

impl SyncGroup {
    /// Forgets the measured delays, and any pass that is measuring them: its
    /// timer finds another pass, or none, and does nothing.
    fn reset(&mut self) {
        self.synced = false;
        self.syncing = None;
        self.shifts_ms.clear();
    }
}

/// The colors a sync group chip cycles through.
const GROUP_COLORS: [&str; 5] = [
    "oklch(0.716 0.158 153.0)",
    "oklch(0.709 0.159 293.5)",
    "oklch(0.758 0.159 55.9)",
    "oklch(0.797 0.134 211.5)",
    "oklch(0.725 0.175 349.8)",
];

/// The largest number of streams the wall holds.
const WALL_CAP: usize = 9;

/// The gap between tiles, and the 1px underline each tile carries.
const TILE_GAP: f32 = 2.0;

/// A compact layout result for the wall.
#[derive(Clone, Copy, PartialEq)]
struct WallLayout {
    tile_w: f32,
    tile_h: f32,
    cols: usize,
}

/// A reply being composed: the direct parent it names (server-local id),
/// shown in the composer's reply strip.
#[derive(Clone)]
struct ChatReplyDraft {
    parent_id: String,
    sender_display_name: String,
    body: String,
}

/// A message handed to the daemon, kept so that a refusal can put it back in
/// the composer.
struct SentChat {
    channel: u64,
    text: String,
    reply: Option<ChatReplyDraft>,
    at: std::time::Instant,
}

/// How long the refusal of a sent message may take. It is only a notice in the
/// room, after the daemon has already shown the message there.
const CHAT_ANSWER: Duration = Duration::from_secs(5);

/// One rendered chat row's precomputed facts. The key carries a content
/// fingerprint so an enrich or deletion (same id, new segments) rebuilds
/// the row instead of leaving the old props on screen.
#[derive(Clone)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "four independent row facts; each already travels in the key"
)]
struct ChatRowItem {
    key: (String, u64, bool, bool, &'static str, bool),
    msg: ChatMessageView,
    has_thread: bool,
    can_pin: bool,
    is_pinned: bool,
    highlight: &'static str,
}

/// The Watch wall's local state. It is client-side: nothing here changes
/// the daemon, it decides which live streams the wall shows and how their
/// groups are arranged.
#[derive(Clone)]
struct Wall {
    anchor: RwSignal<Option<u64>, LocalStorage>,
    selected: RwSignal<Vec<u64>, LocalStorage>,
    groups: RwSignal<Vec<SyncGroup>, LocalStorage>,
    group_sel: RwSignal<Vec<u64>, LocalStorage>,
    editing: RwSignal<Option<u64>, LocalStorage>,
    muted: RwSignal<HashMap<u64, bool>, LocalStorage>,
    solo: RwSignal<HashMap<u64, bool>, LocalStorage>,
    gain: RwSignal<HashMap<u64, f32>, LocalStorage>,
    pan: RwSignal<HashMap<u64, f32>, LocalStorage>,
    active_chat: RwSignal<Option<u64>, LocalStorage>,
    chat_open: RwSignal<bool, LocalStorage>,
    /// The composer's text.
    chat_draft: RwSignal<String, LocalStorage>,
    /// The reply being composed, if any.
    reply_draft: RwSignal<Option<ChatReplyDraft>, LocalStorage>,
    /// The message last sent, until it can no longer be refused.
    sent_chat: Rc<RefCell<Option<SentChat>>>,
    /// The room the dock last showed: what the three fields around this one
    /// name belongs to it.
    dock_room: Rc<Cell<Option<u64>>>,
    /// The thread (root message id) open in the dock panel, if any.
    open_thread: RwSignal<Option<String>, LocalStorage>,
    /// Pin message id hidden for yourself (client-local; a new pin shows).
    hidden_pin: RwSignal<Option<String>, LocalStorage>,
    /// Unread counts per non-active chat channel.
    unread: RwSignal<Rc<HashMap<u64, u32>>, LocalStorage>,
    /// The newest message seen per channel (id and time), for the unread effect.
    seen_messages: Rc<RefCell<HashMap<u64, (String, i64)>>>,
    /// The outcome a bet is being placed on: `(prediction_id, outcome_id)`.
    bet_outcome: RwSignal<Option<(String, String)>, LocalStorage>,
    /// The bet amount being typed.
    bet_amount: RwSignal<String, LocalStorage>,
    strip_peek: RwSignal<bool, LocalStorage>,
    controls_idle: RwSignal<bool, LocalStorage>,
    last_action: RwSignal<String, LocalStorage>,
    group_seq: RwSignal<u64, LocalStorage>,
    /// Per-tile surface nodes, by channel id (created at tile mount).
    tile_surfaces: Rc<RefCell<HashMap<u64, NodeRef>>>,
    /// Catch-up mode toggle (the Watch controls button) and the speed
    /// the servo has requested, for its label/status.
    catch_up: RwSignal<bool, LocalStorage>,
    catch_up_speed: RwSignal<f32, LocalStorage>,
    /// Per-stream audio output taps, for sync-group listening and delays.
    taps: Rc<RefCell<HashMap<u64, Arc<AudioTap>>>>,
    listen_seq: Rc<Cell<u64>>,
}

impl Wall {
    fn new() -> Self {
        Self {
            anchor: RwSignal::new_local(None),
            selected: RwSignal::new_local(Vec::new()),
            groups: RwSignal::new_local(Vec::new()),
            group_sel: RwSignal::new_local(Vec::new()),
            editing: RwSignal::new_local(None),
            muted: RwSignal::new_local(HashMap::new()),
            solo: RwSignal::new_local(HashMap::new()),
            gain: RwSignal::new_local(HashMap::new()),
            pan: RwSignal::new_local(HashMap::new()),
            active_chat: RwSignal::new_local(None),
            chat_open: RwSignal::new_local(false),
            chat_draft: RwSignal::new_local(String::new()),
            reply_draft: RwSignal::new_local(None),
            sent_chat: Rc::new(RefCell::new(None)),
            dock_room: Rc::new(Cell::new(None)),
            open_thread: RwSignal::new_local(None),
            hidden_pin: RwSignal::new_local(None),
            unread: RwSignal::new_local(Rc::new(HashMap::new())),
            seen_messages: Rc::new(RefCell::new(HashMap::new())),
            bet_outcome: RwSignal::new_local(None),
            bet_amount: RwSignal::new_local(String::new()),
            strip_peek: RwSignal::new_local(false),
            controls_idle: RwSignal::new_local(false),
            last_action: RwSignal::new_local(
                "Select streams, then press Sync as group.".to_owned(),
            ),
            group_seq: RwSignal::new_local(0),
            tile_surfaces: Rc::new(RefCell::new(HashMap::new())),
            catch_up: RwSignal::new_local(false),
            catch_up_speed: RwSignal::new_local(1.0),
            taps: Rc::new(RefCell::new(HashMap::new())),
            listen_seq: Rc::new(Cell::new(0)),
        }
    }

    /// A fresh surface node for one tile mount: the tick publishes each
    /// tile's bounds from these for the renderer's per-tile video
    /// passes. Fresh per mount, never shared with the previous mount:
    /// sharing one handle let the old tile's disposal unbind the new
    /// tile's element (measured: the anchor tile's surface unbound
    /// when a second tile was added, rect gone, tile black while its
    /// decoder kept putting frames).
    fn surface_for(&self, id: u64) -> NodeRef {
        let node = NodeRef::new();
        self.tile_surfaces.borrow_mut().insert(id, node);
        node
    }

    /// Every created tile surface, for the tick's rect publishing.
    fn tile_surfaces(&self) -> Vec<(u64, NodeRef)> {
        self.tile_surfaces
            .borrow()
            .iter()
            .map(|(id, node)| (*id, *node))
            .collect()
    }

    /// The wall's stream ids in display order, read without subscribing.
    fn members(&self, channels: &[RwSignal<ChannelView, LocalStorage>]) -> Vec<u64> {
        let live: Vec<u64> = channels
            .iter()
            .filter_map(|row| row.with_untracked(|c| c.live.then_some(c.id)))
            .collect();
        wall_order(
            &live,
            self.anchor.get_untracked(),
            &self.selected.get_untracked(),
        )
    }

    fn add(&self, channels: &[RwSignal<ChannelView, LocalStorage>], id: u64) {
        let members = self.members(channels);
        if members.contains(&id) || members.len() >= WALL_CAP {
            return;
        }
        if let Some(first) = members.first() {
            // Building on the stand-in anchor chooses it.
            if self.anchor.get_untracked().is_none() {
                self.anchor.set(Some(*first));
            }
            self.selected.update(|selected| {
                if !selected.contains(&id) {
                    selected.push(id);
                }
            });
        } else {
            self.anchor.set(Some(id));
        }
        self.last_action
            .set(format!("{} added to wall.", display_name_for(channels, id)));
    }

    fn remove(&self, channels: &[RwSignal<ChannelView, LocalStorage>], id: u64) {
        let members = self.members(channels);
        if members.len() <= 1 || !members.contains(&id) {
            return;
        }
        let rest: Vec<u64> = members.into_iter().filter(|member| *member != id).collect();
        self.anchor.set(Some(rest[0]));
        self.selected.set(rest[1..].to_vec());
        self.group_sel
            .update(|selected| selected.retain(|m| *m != id));
        self.muted.update(|map| {
            map.remove(&id);
        });
        self.solo.update(|map| {
            map.remove(&id);
        });
        self.gain.update(|map| {
            map.remove(&id);
        });
        self.pan.update(|map| {
            map.remove(&id);
        });
        self.remove_from_groups(id, None);
        if self.active_chat.get_untracked() == Some(id) {
            self.active_chat.set(Some(rest[0]));
        }
        self.last_action.set(format!(
            "{} removed from wall.",
            display_name_for(channels, id)
        ));
    }

    fn promote(&self, channels: &[RwSignal<ChannelView, LocalStorage>], id: u64) {
        let members = self.members(channels);
        // Also when it leads the wall already: it may only do so because
        // nothing was chosen, and then the next channel to go live could take
        // its place.
        self.anchor.set(Some(id));
        self.active_chat.set(Some(id));
        if members.first() == Some(&id) {
            return;
        }
        self.selected.update(|selected| {
            selected.retain(|member| *member != id);
            if let Some(old) = members.first().copied()
                && old != id
                && !selected.contains(&old)
            {
                selected.insert(0, old);
            }
        });
    }

    fn toggle_select(&self, id: u64) {
        let mut selected = self.group_sel.get_untracked();
        if let Some(position) = selected.iter().position(|member| *member == id) {
            selected.remove(position);
        } else {
            selected.push(id);
        }
        let count = selected.len();
        self.group_sel.set(selected);
        self.last_action.set(if count > 0 {
            format!("{count} selected.")
        } else {
            "Selection cleared.".to_owned()
        });
    }

    fn clear_selection(&self) {
        self.group_sel.set(Vec::new());
        self.editing.set(None);
        self.last_action.set("Selection cleared.".to_owned());
    }

    fn toggle_mute(&self, id: u64) {
        self.muted
            .update(|map| *map.entry(id).or_insert(false) ^= true);
    }

    fn toggle_solo(&self, id: u64) {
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

    fn set_pan(&self, id: u64, pan: f32) {
        let pan = if pan.is_finite() {
            pan.clamp(-1.0, 1.0)
        } else {
            0.0
        };
        self.pan.update(|map| {
            map.insert(id, pan);
        });
    }

    fn gain_for(&self, id: u64) -> f32 {
        self.gain.get_untracked().get(&id).copied().unwrap_or(1.0)
    }

    fn pan_for(&self, id: u64) -> f32 {
        self.pan.get_untracked().get(&id).copied().unwrap_or(0.0)
    }

    /// Drops the measured alignment of any group containing `id`: its tap is
    /// gone (removed, stopped, or its lane ended) or its playback moved, so
    /// the group must not claim to be synced.
    fn invalidate_member(&self, id: u64) {
        let stale = |group: &SyncGroup| {
            group.members.contains(&id) && (group.synced || group.syncing.is_some())
        };
        let groups = self.groups.get_untracked();
        if !groups.iter().any(stale) {
            return;
        }
        if groups
            .iter()
            .any(|group| stale(group) && group.syncing.is_some())
        {
            self.last_action
                .set("Listening stopped: a stream in the group changed.".to_owned());
        }
        self.groups.update(|groups| {
            for group in groups.iter_mut().filter(|group| stale(group)) {
                group.reset();
            }
        });
    }

    fn clear_delays(&self, members: &[u64]) {
        let taps = self.taps.borrow();
        for member in members {
            if let Some(tap) = taps.get(member) {
                tap.clear_delay();
            }
        }
    }

    fn remove_from_groups(&self, id: u64, except: Option<u64>) {
        let mut groups = self.groups.get_untracked();
        let affected: Vec<u64> = groups
            .iter()
            .filter(|group| Some(group.id) != except && group.members.contains(&id))
            .flat_map(|group| group.members.iter().copied())
            .collect();
        self.clear_delays(&affected);
        for group in &mut groups {
            if Some(group.id) != except && group.members.contains(&id) {
                group.members.retain(|member| *member != id);
                group.reset();
            }
        }
        groups.retain(|group| Some(group.id) == except || group.members.len() >= 2);
        if let Some(editing) = self.editing.get_untracked()
            && !groups.iter().any(|group| group.id == editing)
        {
            self.editing.set(None);
            self.group_sel.set(Vec::new());
        }
        self.groups.set(groups);
    }

    fn load_group(&self, channels: &[RwSignal<ChannelView, LocalStorage>], id: u64) {
        let Some(group) = self
            .groups
            .get_untracked()
            .into_iter()
            .find(|group| group.id == id)
        else {
            return;
        };
        let members = self.members(channels);
        let selected: Vec<u64> = members
            .into_iter()
            .filter(|member| group.members.contains(member))
            .collect();
        self.editing.set(Some(id));
        self.last_action
            .set(format!("Group loaded. {} selected.", selected.len()));
        self.group_sel.set(selected);
    }

    /// The members of one group, or none when it is gone.
    fn group_members(&self, id: u64) -> Vec<u64> {
        self.groups
            .get_untracked()
            .into_iter()
            .find(|group| group.id == id)
            .map_or_else(Vec::new, |group| group.members)
    }

    fn delete_group(&self, id: u64) {
        self.clear_delays(&self.group_members(id));
        self.groups
            .update(|groups| groups.retain(|group| group.id != id));
        if self.editing.get_untracked() == Some(id) {
            self.editing.set(None);
            self.group_sel.set(Vec::new());
        }
        self.last_action.set("Group deleted.".to_owned());
    }

    fn unsync_group(&self, id: u64) {
        self.clear_delays(&self.group_members(id));
        self.groups.update(|groups| {
            if let Some(group) = groups.iter_mut().find(|group| group.id == id) {
                group.reset();
            }
        });
        self.last_action
            .set("Group unsynced. Not synced.".to_owned());
    }

    /// Commits the current selection as a new group, or updates the loaded
    /// group. Returns the id of a group that needs a listening pass.
    fn commit_group(&self, channels: &[RwSignal<ChannelView, LocalStorage>]) -> Option<u64> {
        let wall_members = self.members(channels);
        let selection = self.group_sel.get_untracked();
        let selected: Vec<u64> = wall_members
            .into_iter()
            .filter(|member| selection.contains(member))
            .collect();
        if selected.len() < 2
            || self
                .groups
                .get_untracked()
                .iter()
                .any(|group| group.syncing.is_some())
        {
            return None;
        }
        if let Some(editing_id) = self.editing.get_untracked() {
            let editing = self
                .groups
                .get_untracked()
                .into_iter()
                .find(|group| group.id == editing_id)?;
            let changed = editing.members != selected;
            let was_synced = editing.synced;
            if changed || !was_synced {
                self.clear_delays(&editing.members);
            }
            for member in &selected {
                self.remove_from_groups(*member, Some(editing_id));
            }
            self.groups.update(|groups| {
                if let Some(group) = groups.iter_mut().find(|group| group.id == editing_id) {
                    group.members = selected;
                    if changed || !was_synced {
                        group.reset();
                    }
                }
            });
            self.group_sel.set(Vec::new());
            self.editing.set(None);
            if !changed && was_synced {
                self.last_action
                    .set("Group unchanged. Still synced.".to_owned());
            } else {
                self.last_action
                    .set("Group updated. Not synced.".to_owned());
            }
            return None;
        }
        for member in &selected {
            self.remove_from_groups(*member, None);
        }
        let seq = self.group_seq.get_untracked() + 1;
        self.group_seq.set(seq);
        let color_index = usize::try_from(seq - 1).unwrap_or(0) % GROUP_COLORS.len();
        let id = seq;
        self.groups.update(|groups| {
            groups.push(SyncGroup {
                id,
                color_index,
                members: selected,
                synced: false,
                syncing: None,
                shifts_ms: Vec::new(),
            });
        });
        self.group_sel.set(Vec::new());
        Some(id)
    }
}

/// The UI-only state that is not part of the RPC snapshot.
#[derive(Clone)]
struct ViewState {
    intents: Rc<IntentSender>,
    mode: RwSignal<Mode, LocalStorage>,
    rail_tab: RwSignal<RailTab, LocalStorage>,
    narrow: Signal<bool, LocalStorage>,
    now: RwSignal<i64, LocalStorage>,
    filter: RwSignal<String, LocalStorage>,
    draft: RwSignal<String, LocalStorage>,
    word_draft: RwSignal<String, LocalStorage>,
    once_login: RwSignal<String, LocalStorage>,
    once_quality: RwSignal<String, LocalStorage>,
    pair_endpoint: RwSignal<String, LocalStorage>,
    pair_key: RwSignal<String, LocalStorage>,
    pair_code: RwSignal<String, LocalStorage>,
    record_dir_edit: RwSignal<bool, LocalStorage>,
    /// Channels an Undo is adding back that had recording on. The switch
    /// lives in the daemon and goes with the channel, so it is sent again
    /// once the row returns.
    restore_record: RwSignal<Vec<u64>, LocalStorage>,
    record_dir_draft: RwSignal<String, LocalStorage>,
    start_watch: UnsyncCallback<u64>,
    wall: Wall,
    /// The anchor lane (focused tile for seek/status/chat/catch-up), if
    /// any (by channel id; quality is the daemon-resolved one the
    /// player opened with).
    watching: RwSignal<Option<StreamKey>, LocalStorage>,
    watch_status: RwSignal<String, LocalStorage>,
    stop_player: UnsyncCallback<()>,
    seek_live: UnsyncCallback<()>,
    seek_rel: UnsyncCallback<i64>,
}

/// Writes the wall time of every frame that took more than a few milliseconds
/// to stderr, which the app log captures. `SIPHON_FRAME_LOG` turns it on; it
/// exists to measure a hitch, not to ship in a window.
struct FrameLog {
    last: Cell<Option<std::time::Instant>>,
}

impl zgui::runtime::FrameProbe for FrameLog {
    fn frame_ended(&self, window: &zgui::runtime::Window) {
        let now = std::time::Instant::now();
        let gap = self
            .last
            .get()
            .map_or(0.0, |last| (now - last).as_secs_f64() * 1000.0);
        self.last.set(Some(now));
        let Some(report) = window.last_frame_report() else {
            return;
        };
        let elapsed = report.elapsed.as_secs_f64() * 1000.0;
        let paint = report.paint_elapsed.as_secs_f64() * 1000.0;
        if gap < 30.0 && elapsed < 20.0 && paint < 20.0 {
            return;
        }
        let size = window.surface().size();
        eprintln!(
            "frame gap {gap:.1}ms {elapsed:.1}ms paint {paint:.1}ms {}x{} restyled {} animated {} timers {}",
            size.width.0, size.height.0, report.restyled, report.animated, report.timers_fired
        );
    }
}

pub fn run(events: kanal::Receiver<UiEvent>, intents: IntentSender) -> eros::Result<()> {
    let display = Display::load();
    let state = UiState::new(display.settings(), intents.clone());
    let theme_css = dev_text("SIPHON_THEME_CSS", THEME_CSS);
    let dark = Signal::stored_local(Theme::dark().with_css(&theme_css));
    let sheet = dev_text("SIPHON_SHEET", SHEET);
    let fonts = fonts()?;
    let sheet = match emoji_family(&fonts) {
        Some(family) => sheet.replace(
            "UIFont, Archivo,",
            &format!("UIFont, Archivo, \"{family}\","),
        ),
        None => sheet,
    };

    let logo = ImageBytes::new(include_bytes!("../icons/icon.png").to_vec());
    let logo_url = logo.url();

    let window = app()
        .with_application_id("com.iken.siphon")
        .with_title("Siphon")
        .with_size(1280.0, 720.0)
        .with_min_size(840.0, 560.0)
        .with_resizable(true)
        .with_decorations(Decorations::None)
        // The window is dark whatever the desktop is, so the border Windows
        // draws around it has to be the dark one too.
        .with_theme(zgui::platform::ColorScheme::Dark)
        .with_compose_ahead(ComposeAhead::Always)
        .with_stylesheet(sheet);

    let window = if std::env::var_os("SIPHON_FRAME_LOG").is_some() {
        window.with_probe(Rc::new(FrameLog {
            last: Cell::new(None),
        }))
    } else {
        window
    };

    let window = window.with_fonts(fonts);

    // Per-stream video slots and per-tile rects the renderer reads and
    // the Watch wall writes, created here because the renderer factory
    // below captures them. The watched lanes and their hardware device
    // live here too: one device for the window's life, one player per
    // wall tile.
    let video_slot: Arc<Mutex<HashMap<StreamKey, Arc<crate::decode::VideoSlot>>>> =
        Arc::new(Mutex::new(HashMap::new()));
    let video_rect: Arc<Mutex<HashMap<u64, crate::renderer::VideoRect>>> =
        Arc::new(Mutex::new(HashMap::new()));
    let watch: Rc<RefCell<Option<WatchState>>> = Rc::new(RefCell::new(None));
    let watch_device: Rc<RefCell<Option<Arc<crate::decode::HwDevice>>>> =
        Rc::new(RefCell::new(None));

    let window = {
        let (gpu, dmabuf) = crate::gpu::create()?;
        // VA-API frames arrive as dmabufs; Windows imports D3D12 textures.
        if cfg!(target_os = "linux") && !dmabuf.supported() {
            // The window still works; only decoded video cannot reach it.
            // The player reports the same pair again, with the remedy, when
            // a lane is actually opened.
            tracing::warn!(
                target: "ui",
                external_memory_dma_buf = dmabuf.external_memory_dma_buf,
                image_drm_format_modifier = dmabuf.image_drm_format_modifier,
                "this device cannot import decoded video frames"
            );
        }
        let graphics = zgui_render_wgpu::SharedGraphics::with_gpu(Arc::clone(&gpu));
        let factory_gpu = Arc::clone(&gpu);
        let factory_display = Rc::clone(&display);
        let factory_slot = Arc::clone(&video_slot);
        let factory_rect = Arc::clone(&video_rect);
        window.with_renderer(Box::new(move |surface, target| {
            crate::chain::renderer(
                &graphics,
                &factory_gpu,
                surface,
                target,
                &factory_display,
                Arc::clone(&factory_slot),
                Arc::clone(&factory_rect),
            )
        }))
    };

    window
        .run(move || {
            let _keep_logo = &logo;
            let logo_url = logo_url.clone();
            let state = state.clone();
            let intents = intents.clone();
            let events = events.clone();
            let video_slot = Arc::clone(&video_slot);
            let video_rect = Arc::clone(&video_rect);
            let watch = Rc::clone(&watch);
            let watch_device = Rc::clone(&watch_device);
            let dark = dark;
            view! {
                TooltipProvider(delay = Duration::from_millis(400)) {
                    ThemeProvider(scheme = ColorScheme::Dark, dark = dark) {
                        Toaster(
                            corner = ToastCorner::BottomLeft,
                            limit = 3
                        ) {
                            App(
                                state = state,
                                intents = intents,
                                events = events,
                                logo_url = logo_url,
                                video_slot = Arc::clone(&video_slot),
                                video_rect = Arc::clone(&video_rect),
                                watch = Rc::clone(&watch),
                                watch_device = Rc::clone(&watch_device),
                            )
                        }
                    }
                }
            }
        })
        .map_err(|error| eros::error!("zgui: {error}"))
}

/// Reads a dev override for a stylesheet from `path_var`, or the compiled-in
/// text when the variable is unset or the file cannot be read.
fn dev_text(path_var: &str, fallback: &str) -> String {
    std::env::var_os(path_var)
        .and_then(|path| std::fs::read_to_string(path).ok())
        .unwrap_or_else(|| fallback.to_owned())
}

/// The first family the platform lists for emoji, or nothing when it has none.
fn emoji_family(fonts: &Fonts) -> Option<String> {
    let mut context = fonts.shaper().fonts().font_context();
    let family = context
        .collection
        .generic_families(fontique::GenericFamily::Emoji)
        .next()?;
    context.collection.family_name(family).map(str::to_owned)
}

/// Registers the shipped fonts, then any dev overrides.
fn fonts() -> eros::Result<Fonts> {
    let fonts = Fonts::system();
    fonts
        .register(
            Arc::new(include_bytes!("../fonts/Archivo-Variable.ttf").to_vec()),
            Some("UIFont"),
        )
        .map_err(|error| eros::error!("shipped UIFont: {error}"))?;
    fonts
        .register(
            Arc::new(include_bytes!(concat!(env!("OUT_DIR"), "/Chillax-Variable.ttf")).to_vec()),
            Some("BrandFont"),
        )
        .map_err(|error| eros::error!("shipped BrandFont: {error}"))?;

    for (var, family) in [
        ("SIPHON_FONT_UI", "UIFont"),
        ("SIPHON_FONT_BRAND", "BrandFont"),
    ] {
        let Some(path) = std::env::var_os(var) else {
            continue;
        };
        let bytes =
            std::fs::read(&path).map_err(|error| eros::error!("{var} ({path:?}): {error}"))?;
        let data: zgui::text::FontData = Arc::new(bytes);
        fonts
            .register(data, Some(family))
            .map_err(|error| eros::error!("{var} ({family}): {error}"))?;
    }
    Ok(fonts)
}

/// Gives back the resident pages a hidden window no longer needs.
#[cfg(windows)]
fn release_hidden_memory() {
    use windows::Win32::System::Threading::GetCurrentProcess;
    use windows::Win32::System::Threading::SetProcessWorkingSetSize;

    // SAFETY: the pseudo-handle names this process, and the two sizes ask the
    // system to remove as many pages from the working set as it can.
    unsafe {
        let _ = SetProcessWorkingSetSize(GetCurrentProcess(), usize::MAX, usize::MAX);
    }
}

#[component]
#[allow(
    clippy::needless_pass_by_value,
    clippy::redundant_clone,
    clippy::too_many_lines,
    clippy::too_many_arguments,
    reason = "every argument is one reactive handle the view reads"
)]
fn App(
    state: UiState,
    intents: IntentSender,
    events: kanal::Receiver<UiEvent>,
    logo_url: String,
    video_slot: Arc<Mutex<HashMap<StreamKey, Arc<crate::decode::VideoSlot>>>>,
    video_rect: Arc<Mutex<HashMap<u64, crate::renderer::VideoRect>>>,
    watch: Rc<RefCell<Option<WatchState>>>,
    watch_device: Rc<RefCell<Option<Arc<crate::decode::HwDevice>>>>,
) -> impl IntoView {
    let intents = Rc::new(intents);
    let error_sig = state.error;
    let offer = state.update;
    let window = use_window();

    // The tray owns the window's lifetime on Windows: closing it puts it away,
    // and a tray click is what brings it back. Linux has neither, so the close
    // is the framework's default and the process ends with the window.
    #[cfg(windows)]
    {
        let windows = use_windows();
        crate::tray::set_action_handler({
            let window = window.clone();
            let windows = windows.clone();
            move |action| match action {
                TrayAction::Show => {
                    window.set_visible(true);
                    window.focus();
                }
                TrayAction::Quit => {
                    // Quit means quit: the daemon goes down with the UI
                    // instead of outliving it headless.
                    crate::service::stop();
                    windows.quit();
                }
                TrayAction::Restart => {
                    if let Err(error) = std::thread::Builder::new()
                        .name("service restart".to_owned())
                        .spawn(crate::service::restart)
                    {
                        tracing::error!(
                            target: "service",
                            "could not start the restart thread: {error}"
                        );
                    }
                }
            }
        });

        let close = on_close_request({
            let window = window.clone();
            move || {
                window.set_visible(false);
                release_hidden_memory();
                CloseResponse::Veto
            }
        });
        std::mem::forget(close);

        if std::env::args().any(|argument| argument == "--minimized") {
            let handle = set_timeout(Duration::from_millis(50), {
                let window = window.clone();
                move || {
                    window.set_visible(false);
                    release_hidden_memory();
                }
            });
            std::mem::forget(handle);
        }
    }

    zgui::reactive::spawn_detached({
        let state = state.clone();
        async move {
            loop {
                let Ok(event) = events.as_async().recv().await else {
                    break;
                };
                state.apply_event(event);
                while let Ok(Some(event)) = events.try_recv() {
                    state.apply_event(event);
                }
            }
        }
    });

    let now = RwSignal::new_local(crate::format::now_ms());
    let clock = set_interval(Duration::from_secs(30), move || {
        now.set(crate::format::now_ms());
    });
    let _clock = StoredValue::new_local(clock);

    let mode = RwSignal::new_local(Mode::Manage);
    let rail_tab = RwSignal::new_local(RailTab::Recordings);
    let filter = RwSignal::new_local(String::new());
    let draft = RwSignal::new_local(String::new());
    let word_draft = RwSignal::new_local(String::new());
    let once_login = RwSignal::new_local(String::new());
    let once_quality = RwSignal::new_local(String::new());
    let pair_endpoint = RwSignal::new_local(String::new());
    let pair_key = RwSignal::new_local(String::new());
    let pair_code = RwSignal::new_local(String::new());
    let record_dir_edit = RwSignal::new_local(false);
    let restore_record = RwSignal::new_local(Vec::<u64>::new());
    let restore_effect = RenderEffect::new({
        let intents = Rc::clone(&intents);
        let channels = state.channels;
        move |_previous: Option<()>| {
            let channels = channels.get();
            let mut waiting = restore_record.get_untracked();
            waiting.retain(|&id| {
                let back = channels
                    .iter()
                    .any(|row| row.with_untracked(|c| c.id == id));
                if back {
                    intents.send(Request::SetRecord {
                        channel: id,
                        record: true,
                    });
                }
                !back
            });
            restore_record.set(waiting);
        }
    });
    let _restore_effect = StoredValue::new_local(restore_effect);
    let record_dir_draft = RwSignal::new_local(String::new());
    let wall = Wall::new();

    // Watching a lane: the player the Watch wall's anchor tile shows.
    // The signals and callbacks live here with the wall; `WatchContext` does
    // the work, on the tick armed below.
    let watching = RwSignal::new_local(None::<StreamKey>);
    let watch_status = RwSignal::new_local(String::new());
    let narrow = Signal::derive_local({
        let window = window.clone();
        move || window.size().get().width.0 < 1020.0
    });
    let immersive = Signal::derive_local({
        let window = window.clone();
        move || window.fullscreen().get().is_some()
    });

    let reset_effect = RenderEffect::new({
        let wall = wall.clone();
        move |previous: Option<bool>| {
            let now_immersive = immersive.get();
            if previous == Some(true) && !now_immersive {
                wall.chat_open.set(false);
                wall.strip_peek.set(false);
                wall.controls_idle.set(false);
            }
            now_immersive
        }
    });
    let _reset_effect = StoredValue::new_local(reset_effect);

    let app_ref = NodeRef::new();
    let shortcut = RenderEffect::new(move |previous: Option<Option<WindowShortcut>>| {
        drop(previous);
        app_ref.get();
        app_ref.window_shortcut()
    });
    on_cleanup_local(move || drop(shortcut));

    let watch = Rc::new(WatchContext {
        state: state.clone(),
        intents: Rc::clone(&intents),
        watch,
        video_slot,
        video_rect,
        mode,
        watching,
        status: watch_status,
        wall: wall.clone(),
        device: watch_device,
    });
    let start_watch = UnsyncCallback::new({
        let watch = Rc::clone(&watch);
        move |id: u64| watch.start(id)
    });
    let stop_player = UnsyncCallback::new({
        let watch = Rc::clone(&watch);
        move |()| watch.stop()
    });
    let seek_live = UnsyncCallback::new({
        let watch = Rc::clone(&watch);
        move |()| watch.seek_live()
    });
    let seek_rel = UnsyncCallback::new({
        let watch = Rc::clone(&watch);
        move |delta: i64| watch.seek_by(delta)
    });
    let watch_timer = Rc::new(RefCell::new(None));
    arm_watch(watch, &watch_timer, Duration::from_millis(250));
    let _watch_timer = StoredValue::new_local(watch_timer);

    let view_state = ViewState {
        intents: Rc::clone(&intents),
        mode,
        rail_tab,
        narrow,
        now,
        filter,
        draft,
        word_draft,
        once_login,
        once_quality,
        pair_endpoint,
        pair_key,
        pair_code,
        record_dir_edit,
        restore_record,
        record_dir_draft,
        start_watch,
        wall: wall.clone(),
        watching,
        watch_status,
        stop_player,
        seek_live,
        seek_rel,
    };

    let maximized = window.maximized();
    let fullscreen = window.fullscreen();
    let escape_window = window.clone();
    let wall_escape = view_state.wall.clone();
    let dismiss = Rc::clone(&intents);
    let update = Rc::clone(&intents);
    let manage_state = state.clone();
    let manage_view = view_state.clone();
    let watch_state = state.clone();
    let watch_view = view_state.clone();
    let manage_mode = view_state.mode;
    let watch_mode = view_state.mode;

    view! {
        column(
            class = "app",
            class:immersive = move || immersive.get(),
            class:chat-open = move || view_state.wall.chat_open.get(),
            class:controls-idle = move || view_state.wall.controls_idle.get(),
            class:strip-peek = move || view_state.wall.strip_peek.get(),
            node_ref = app_ref,
            on:key_down = move |ev: &mut EventCx<'_, events::KeyDown>| {
                if matches!(ev.key, Key::Named(NamedKey::Escape))
                    && escape_window.fullscreen().get_untracked().is_some()
                {
                    if wall_escape.chat_open.get_untracked() {
                        wall_escape.chat_open.set(false);
                    } else {
                        escape_window.set_fullscreen(None);
                    }
                    ev.prevent_default();
                }
            }
        ) {
            TopBar(
                logo_url = logo_url,
                state = state.clone(),
                view = view_state.clone()
            )

            if move || error_sig.get().is_some() {
                row(class = "error") {
                    text(class = "error__text") {{move || error_sig.get().unwrap_or_default()}}
                    spacer()
                    control(
                        class = "btn",
                        tabindex = Focus::Sequential,
                        on:click = send(&dismiss, Request::ClearError)
                    ) {"Dismiss"}
                }
            }

            if move || offer.get().is_some() {
                row(class = "banner") {
                    text(class = "banner__text") {
                        {move || offer.get().map_or_else(String::new, |update| format!("Update to {}", update.version))}
                    }
                    spacer()
                    control(
                        class = "btn btn-dark",
                        tabindex = Focus::Sequential,
                        on:click = {
                            let update = Rc::clone(&update);
                            move |_| match offer.get_untracked() {
                                Some(offer) if !offer.installer => {
                                    crate::notify::open_browser(&offer.page_url);
                                }
                                _ => {
                                    update.send(Request::ApplyUpdate);
                                }
                            }
                        }
                    ) {
                        {move || if offer.get().is_some_and(|offer| offer.installer) {
                            "Install"
                        } else {
                            "Open release page"
                        }}
                    }
                }
            }

            if move || manage_mode.get() == Mode::Manage {
                ManageView(state = manage_state.clone(), view = manage_view.clone())
            }

            if move || watch_mode.get() == Mode::Watch {
                WatchView(state = watch_state.clone(), view = watch_view.clone())
            }

            Show(when = move || !maximized.get() && fullscreen.get().is_none()) {
                Grip(edge = ResizeEdge::North, class = "grip grip--n")
                Grip(edge = ResizeEdge::South, class = "grip grip--s")
                Grip(edge = ResizeEdge::West, class = "grip grip--w")
                Grip(edge = ResizeEdge::East, class = "grip grip--e")
                Grip(edge = ResizeEdge::NorthWest, class = "grip grip--nw")
                Grip(edge = ResizeEdge::NorthEast, class = "grip grip--ne")
                Grip(edge = ResizeEdge::SouthWest, class = "grip grip--sw")
                Grip(edge = ResizeEdge::SouthEast, class = "grip grip--se")
            }
        }
    }
}

/// One edge or corner the window can be resized from.
#[component]
fn Grip(
    /// Which side of the window this is.
    edge: ResizeEdge,
    /// Where it sits, and how large it is.
    class: &'static str,
) -> impl IntoView {
    let window = use_window();
    let cursor = cursor_for(edge);
    view! {
        box(
            class = class,
            on:pointer_down = window.resize_drag_handler(edge),
            on:pointer_enter = {
                let window = window.clone();
                move |_| window.set_cursor(cursor)
            },
            on:pointer_leave = move |_| window.set_cursor(CursorStyle::Default)
        ) {}
    }
}

/// What the pointer should look like over one edge.
const fn cursor_for(edge: ResizeEdge) -> CursorStyle {
    match edge {
        ResizeEdge::North | ResizeEdge::South => CursorStyle::ResizeNorthSouth,
        ResizeEdge::East | ResizeEdge::West => CursorStyle::ResizeEastWest,
        ResizeEdge::NorthWest | ResizeEdge::SouthEast => CursorStyle::ResizeNorthWestSouthEast,
        _ => CursorStyle::ResizeNorthEastSouthWest,
    }
}

/// The Twitch account as the top bar and the Settings tab both show it.
struct AccountSignals {
    login: Signal<Option<String>, LocalStorage>,
    signed_in: Signal<bool, LocalStorage>,
    phase: Signal<LoginPhase, LocalStorage>,
    pending: Signal<bool, LocalStorage>,
    authorizing: Signal<bool, LocalStorage>,
    login_again: Signal<bool, LocalStorage>,
    login_label: Signal<&'static str, LocalStorage>,
    avatar_path: Signal<Option<String>, LocalStorage>,
    initial: Signal<String, LocalStorage>,
}

impl AccountSignals {
    fn new(state: &UiState) -> Self {
        let auth = state.auth;
        let config = state.config;
        let avatars = state.avatars.paths;
        // The auth view is authoritative (it follows the credential); the
        // cached config account is the fallback name when a snapshot has not
        // overtaken it yet, e.g. the identity behind "log in again".
        let login = Signal::derive_local(move || {
            auth.with(|auth| auth.account.as_ref().map(|account| account.login.clone()))
                .or_else(|| {
                    config
                        .with(|config| config.account.as_ref().map(|account| account.login.clone()))
                })
        });
        let login_again = Signal::derive_local(move || auth.with(|auth| auth.login_again));
        Self {
            login,
            signed_in: Signal::derive_local(move || auth.with(|auth| auth.account.is_some())),
            phase: Signal::derive_local(move || auth.with(|auth| auth.phase.clone())),
            pending: Signal::derive_local(move || {
                auth.with(|auth| matches!(auth.phase, LoginPhase::Pending { .. }))
            }),
            authorizing: Signal::derive_local(move || {
                auth.with(|auth| matches!(auth.phase, LoginPhase::Authorizing))
            }),
            login_again,
            login_label: Signal::derive_local(move || {
                if login_again.get() {
                    "Log in again"
                } else {
                    "Log in"
                }
            }),
            avatar_path: Signal::derive_local(move || {
                let id = auth
                    .with(|auth| auth.account.as_ref().and_then(|account| account.avatar))
                    .or_else(|| {
                        config.with(|config| {
                            config.account.as_ref().and_then(|account| account.avatar)
                        })
                    })?;
                avatars.with(|paths| paths.get(&id).cloned())
            }),
            initial: Signal::derive_local(move || {
                login
                    .get()
                    .and_then(|login| login.chars().next())
                    .map_or_else(|| "?".to_owned(), |first| first.to_uppercase().collect())
            }),
        }
    }
}

#[component]
#[allow(
    clippy::needless_pass_by_value,
    clippy::redundant_clone,
    clippy::too_many_lines
)]
fn TopBar(logo_url: String, state: UiState, view: ViewState) -> impl IntoView {
    let window = use_window();
    let move_drag = window.move_drag_handler();
    let no_drag = window.no_drag_handler();
    let conn = state.conn;
    let pipelines = state.pipelines;
    let mode = view.mode;
    let maximized = window.maximized();

    let pipeline_count = Signal::derive_local(move || pipelines.get().len());
    let rec_count = Signal::derive_local(move || {
        pipelines
            .get()
            .iter()
            .filter(|pipeline| pipeline.with(is_recorded))
            .count()
    });
    let status_label = Signal::derive_local(move || match conn.get() {
        ConnHealth::Connecting => "Daemon connecting",
        ConnHealth::Connected | ConnHealth::NoChannels => "Daemon connected",
    });
    let status_connected =
        Signal::derive_local(move || !matches!(conn.get(), ConnHealth::Connecting));
    let auth = state.auth;
    let AccountSignals {
        login: account,
        signed_in,
        phase: login_phase,
        pending,
        authorizing,
        login_label,
        avatar_path: account_avatar_path,
        initial: account_initial,
        ..
    } = AccountSignals::new(&state);
    let account_name = Signal::derive_local(move || match login_phase.get() {
        LoginPhase::Pending { user_code, .. } => user_code,
        LoginPhase::Authorizing => "Signing in…".to_owned(),
        _ => account.get().unwrap_or_else(|| "Not signed in".to_owned()),
    });
    // Open the verification page once per pending code, whichever surface
    // the user is looking at; the panels' "Open browser again" covers a
    // closed tab.
    let opened_uri = Rc::new(RefCell::new(String::new()));
    let browser_effect = RenderEffect::new({
        let opened_uri = Rc::clone(&opened_uri);
        move |_previous: Option<()>| {
            if let LoginPhase::Pending {
                verification_uri, ..
            } = &auth.with(|auth| auth.phase.clone())
                && *opened_uri.borrow() != *verification_uri
            {
                opened_uri.borrow_mut().clone_from(verification_uri);
                crate::notify::open_browser(verification_uri);
            }
        }
    });
    let _browser_effect = StoredValue::new_local(browser_effect);
    let intents = Rc::clone(&view.intents);
    let cancel_intents = Rc::clone(&intents);
    let login_intents = Rc::clone(&intents);

    let minimize = {
        let window = window.clone();
        move |_: &mut EventCx<'_, events::Click>| window.minimize()
    };
    let toggle_maximize = {
        let window = window.clone();
        move |_: &mut EventCx<'_, events::Click>| window.toggle_maximized()
    };
    let close = {
        let window = window.clone();
        move |_: &mut EventCx<'_, events::Click>| {
            #[cfg(windows)]
            {
                window.set_visible(false);
                release_hidden_memory();
            }
            #[cfg(not(windows))]
            {
                // No tray here: closing the window is quitting, so the
                // daemon goes down first (see tray Quit on Windows).
                crate::service::stop();
                window.close();
            }
        }
    };

    view! {
        row(class = "topbar", on:pointer_down = move_drag) {
            row(class = "topbar-left") {
                row(class = "brand") {
                    image(class = "logo-img", src = Some(logo_url))
                    text(class = "brand-name") {"Siphon"}
                }
                box(class = "brand-divider") {}
                row(class = "topbar-status", a11y:label = "Daemon status") {
                    box(class = "status-dot", class:connected = move || status_connected.get()) {}
                    text(class = "topbar-status__strong") {{move || status_label.get()}}
                    box(class = "status-sep status-count") {}
                    text(class = "status-count") {
                        {move || {
                            let count = pipeline_count.get();
                            format!("{count} pipeline{}", if count == 1 { "" } else { "s" })
                        }}
                    }
                    box(class = "status-sep status-count") {}
                    text(class = "status-count") {
                        {move || {
                            let count = rec_count.get();
                            format!("{count} recording{}", if count == 1 { "" } else { "s" })
                        }}
                    }
                }
            }

            row(class = "seg", a11y:role = Role::TabList, a11y:label = "Mode") {
                control(
                    class = "seg-btn",
                    class:on = move || mode.get() == Mode::Manage,
                    tabindex = Focus::Sequential,
                    a11y:role = Role::Tab,
                    a11y:label = "Manage",
                    on:pointer_down = no_drag,
                    on:click = move |_| mode.set(Mode::Manage)
                ) {"Manage"}
                control(
                    class = "seg-btn",
                    class:on = move || mode.get() == Mode::Watch,
                    tabindex = Focus::Sequential,
                    a11y:role = Role::Tab,
                    a11y:label = "Watch",
                    on:pointer_down = no_drag,
                    on:click = move |_| mode.set(Mode::Watch)
                ) {"Watch"}
            }

            row(class = "topbar-right") {
                row(class = "account-group") {
                    text(class = "account-name") {
                        {move || account_name.get()}
                    }
                    box(
                        class = "account-avatar",
                        class:signed-out = move || !signed_in.get()
                    ) {
                        if move || account_avatar_path.get().is_some() {
                            image(class = "avatar-img", src = move || account_avatar_path.get())
                        } else {
                            text {{move || account_initial.get()}}
                        }
                    }
                    if move || pending.get() {
                        control(
                            class = "btn",
                            tabindex = Focus::Sequential,
                            on:pointer_down = no_drag,
                            on:click = send(&cancel_intents, Request::LoginCancel)
                        ) {"Cancel"}
                    }
                    if move || !pending.get() && !authorizing.get() && !signed_in.get() {
                        control(
                            class = "btn",
                            tabindex = Focus::Sequential,
                            on:pointer_down = no_drag,
                            on:click = send(&login_intents, Request::LoginStart)
                        ) {{move || login_label.get()}}
                    }

                }
                row(class = "caption-btns") {
                    control(
                        class = "caption-btn",
                        tabindex = Focus::Sequential,
                        a11y:label = "Minimize",
                        on:pointer_down = no_drag,
                        on:click = minimize
                    ) {
                        vector(class = "caption-glyph", prop:svg = ICON_MINIMIZE)
                    }
                    control(
                        class = "caption-btn",
                        class:is-maximized = move || maximized.get(),
                        tabindex = Focus::Sequential,
                        a11y:label = "Maximize",
                        on:pointer_down = no_drag,
                        on:click = toggle_maximize
                    ) {
                        vector(class = "caption-glyph glyph-max", prop:svg = ICON_MAXIMIZE)
                        vector(class = "caption-glyph glyph-restore", prop:svg = ICON_RESTORE)
                    }
                    control(
                        class = "caption-btn caption-close",
                        tabindex = Focus::Sequential,
                        a11y:label = "Close",
                        on:pointer_down = no_drag,
                        on:click = close
                    ) {
                        vector(class = "caption-glyph", prop:svg = ICON_CLOSE)
                    }
                }
            }
        }
    }
}

/// Keeps its scroll area at the newest line, until the reader scrolls up; back
/// at the bottom, or in another room, it follows again.
fn follow_newest(room: ActiveRoom) -> impl IntoView {
    /// How far off the end still counts as at it, in device pixels.
    const SLACK: f32 = 40.0;
    let context = ScrollAreaContext::current();
    let effect = RenderEffect::new(move |previous: Option<(Option<u64>, f32, bool)>| {
        let channel = room.with(|room| room.channel);
        let Some(context) = context else {
            return (channel, 0.0, true);
        };
        let position = context.position();
        let end = (position.content_size.height.0 - position.scrollport.height.0).max(0.0);
        let offset = position.offset.y.0;
        let (last_channel, last_end, followed) = previous.unwrap_or((None, 0.0, true));
        // A scroll leaves the end where it was; new lines move it.
        let moved = (end - last_end).abs() > 0.5;
        let following = if channel != last_channel {
            true
        } else if moved {
            followed
        } else {
            offset >= end - SLACK
        };
        if following && (moved || channel != last_channel) && offset < end {
            context.viewport().scroll_to(
                ScrollTarget::Offset(zgui::geom::Point::new(
                    position.offset.x,
                    zgui::geom::DevicePx(end),
                )),
                ScrollBehavior::Instant,
            );
        }
        (channel, end, following)
    });
    let _effect = StoredValue::new_local(effect);
    view! {
        box(a11y:hidden = true)
    }
}

#[component]
fn ListThumb() -> impl IntoView {
    let context = ScrollAreaContext::current();
    let element = NodeRef::new();
    let metrics = Signal::derive_local(move || {
        let position = context?.position();
        let scale = element.scale();
        let scale = if scale > 0.0 { scale } else { 1.0 };
        let extent = position.content_size.height.0 / scale;
        let viewport = position.scrollport.height.0 / scale;
        let offset = position.offset.y.0 / scale;
        (extent > viewport + 0.5).then(|| {
            let height = (viewport * viewport / extent).max(24.0);
            let top = offset / (extent - viewport) * (viewport - height);
            (top, height)
        })
    });
    view! {
        box(
            node_ref = element,
            class = "list-thumb",
            class:hidden = move || metrics.get().is_none(),
            a11y:hidden = true,
            style:top = move || metrics.get().map(|(top, _)| format!("{top:.1}px")),
            style:height = move || metrics.get().map(|(_, height)| format!("{height:.1}px")),
        )
    }
}

#[component]
#[allow(
    clippy::needless_pass_by_value,
    clippy::redundant_clone,
    clippy::too_many_lines
)]
fn ManageView(state: UiState, view: ViewState) -> impl IntoView {
    let channels = state.channels;
    let pending = state.pending;
    let count_note = Signal::derive_local(move || {
        let list = channels.get();
        let live = list.iter().filter(|row| row.with(|c| c.live)).count();
        let total = list.len() + pending.get().len();
        format!("{live} live · {total} total")
    });
    let add_login: Rc<dyn Fn()> = {
        let intents = Rc::clone(&view.intents);
        let draft = view.draft;
        Rc::new(move || {
            let login = draft
                .get_untracked()
                .trim()
                .trim_start_matches('@')
                .to_owned();
            if login.is_empty() {
                return;
            }
            intents.send(Request::AddLogin { login });
            draft.set(String::new());
        })
    };
    let clamp_login = UnsyncCallback::new({
        let draft = view.draft;
        move |value: String| {
            if value.chars().count() > 25 {
                draft.set(value.chars().take(25).collect());
            }
        }
    });

    let filter = view.filter;
    let draft = view.draft;
    let rail_tab = view.rail_tab;
    let row_state = state.clone();
    let row_view = view.clone();
    let recordings_state = state.clone();
    let recordings_view = view.clone();
    let notifications_state = state.clone();
    let notifications_view = view.clone();
    let settings_state = state.clone();
    let settings_view = view.clone();

    view! {
        column(class = "manage-view") {
            column(class = "manage-wrap") {
                row(class = "manage-grid") {
                    column(class = "panel channels-panel") {
                        row(class = "panel-head") {
                            text(class = "panel-title") {"Channels"}
                            text(class = "head-note") {{move || count_note.get()}}
                        }
                        row(class = "toolbar") {
                            Input(
                                value = filter,
                                placeholder = "Filter channels",
                                class = "filter-input",
                                on:key_down = move |ev| {
                                    if matches!(ev.key, Key::Named(NamedKey::Escape)) {
                                        filter.set(String::new());
                                        ev.prevent_default();
                                    }
                                }
                            )
                            row(class = "add-form") {
                                Input(
                                    value = draft,
                                    placeholder = "Add channel login",
                                    class = "add-input",
                                    on_change = clamp_login,
                                    on:key_down = enter(&add_login)
                                )
                                control(
                                    class = "btn btn-dark",
                                    tabindex = Focus::Sequential,
                                    on:click = click(&add_login)
                                ) {"Add channel"}
                            }
                        }
                        ScrollArea(class = "scrollable channels") {
                            column(class = "list") {
                                for channel in move || {
                                    let needle = filter.get().trim().to_lowercase();
                                    (*channels.get())
                                        .iter()
                                        .filter(|row| row.with_untracked(|c| matches_filter(c, &needle)))
                                        .copied()
                                        .collect::<Vec<_>>()
                                }, key = |channel: &RwSignal<ChannelView, LocalStorage>| channel.get_untracked().id {
                                    ChannelRow(
                                        state = row_state.clone(),
                                        view = row_view.clone(),
                                        channel = channel
                                    )
                                }
                                for login in move || {
                                    let needle = filter.get().trim().to_lowercase();
                                    (*pending.get())
                                        .iter()
                                        .filter(|login| needle.is_empty() || login.to_lowercase().contains(&needle))
                                        .cloned()
                                        .collect::<Vec<_>>()
                                }, key = |login: &String| login.clone() {
                                    row(class = "channel-row pending") {
                                        box(class = "status-ball is-offline") {}
                                        column(class = "ch-main") {
                                            text(class = "ch-name") {{login.clone()}}
                                            text(class = "ch-meta") {"resolving…"}
                                        }
                                    }
                                }
                                if move || channels.get().is_empty() && pending.get().is_empty() {
                                    text(class = "empty-row") {
                                        "No channels yet. Add a Twitch login above to follow a channel."
                                    }
                                }
                                if move || {
                                    let needle = filter.get().trim().to_lowercase();
                                    if needle.is_empty() || (channels.get().is_empty() && pending.get().is_empty()) {
                                        return false;
                                    }
                                    let matched = channels.get().iter().any(|row| {
                                        row.with_untracked(|c| matches_filter(c, &needle))
                                    });
                                    !matched && !pending.get().iter().any(|login| login.to_lowercase().contains(&needle))
                                } {
                                    text(class = "empty-row") {
                                        {move || format!("No channels match “{}”.", filter.get().trim())}
                                    }
                                }
                            }
                            ListThumb()
                        }
                    }

                    column(class = "desk-right") {
                        row(class = "right-tabs", a11y:role = Role::TabList, a11y:label = "Right column tabs") {
                            control(
                                class = "right-tab-btn",
                                class:on = move || rail_tab.get() == RailTab::Recordings,
                                tabindex = Focus::Sequential,
                                on:click = move |_| rail_tab.set(RailTab::Recordings)
                            ) {"Recordings"}
                            control(
                                class = "right-tab-btn",
                                class:on = move || rail_tab.get() == RailTab::Notifications,
                                tabindex = Focus::Sequential,
                                on:click = move |_| rail_tab.set(RailTab::Notifications)
                            ) {"Notifications"}
                            control(
                                class = "right-tab-btn",
                                class:on = move || rail_tab.get() == RailTab::Settings,
                                tabindex = Focus::Sequential,
                                on:click = move |_| rail_tab.set(RailTab::Settings)
                            ) {"Settings"}
                        }
                        if move || rail_tab.get() == RailTab::Recordings {
                            RecordingsPanel(state = recordings_state.clone(), view = recordings_view.clone())
                        }
                        if move || rail_tab.get() == RailTab::Notifications {
                            NotificationsPanel(state = notifications_state.clone(), view = notifications_view.clone())
                        }
                        if move || rail_tab.get() == RailTab::Settings {
                            SettingsPanel(state = settings_state.clone(), view = settings_view.clone())
                        }
                    }
                }
            }
        }
    }
}

#[component]
#[allow(
    clippy::needless_pass_by_value,
    clippy::redundant_clone,
    clippy::too_many_lines
)]
fn ChannelRow(
    state: UiState,
    view: ViewState,
    channel: RwSignal<ChannelView, LocalStorage>,
) -> impl IntoView {
    let id = channel.get_untracked().id;
    let display_name = Signal::derive_local(move || channel.with(channel_display_name));
    let login = Signal::derive_local(move || channel.with(|c| c.login.clone()));
    let initials = Signal::derive_local(move || initials(&display_name.get()));
    let avatar_path = Signal::derive_local(move || {
        let id = channel.with(|c| c.avatar)?;
        state.avatars.paths.with(|paths| paths.get(&id).cloned())
    });
    let hue = Signal::derive_local(move || channel.with(|c| chat_hue(c.chat_color)));
    let edge_color = Signal::derive_local(move || chat_css_color(channel.with(|c| c.chat_color)));
    let avatar_bg = Signal::derive_local(move || format!("oklch(0.540 0.110 {:.1})", hue.get()));
    let live = Signal::derive_local(move || channel.with(|c| c.live));
    let recording = Signal::derive_local(move || {
        channel.with(|c| c.live && c.record)
            || state.pipelines.get().iter().any(|pipeline| {
                pipeline.with(|pipeline| pipeline.key.channel == id && is_recorded(pipeline))
            })
    });
    let error =
        Signal::derive_local(move || channel.with(|c| channel_error(c, &state.pipelines.get())));
    let resolve_error = Signal::derive_local(move || channel.with(|c| c.error.clone()));
    let pinned = Signal::derive_local(move || state.pins.get().contains(&id));
    let title = Signal::derive_local(move || {
        if resolve_error.get().is_some() {
            return "Resolve failed".to_owned();
        }
        channel
            .with(|c| c.title.clone())
            .filter(|title| !title.is_empty())
            .unwrap_or_else(|| "No title".to_owned())
    });
    let meta = Signal::derive_local(move || {
        if let Some(error) = error.get() {
            return error;
        }
        let now = view.now.get();
        channel.with(|c| {
            let game = c
                .game
                .clone()
                .filter(|game| !game.is_empty())
                .unwrap_or_else(|| "No game".to_owned());
            if c.live {
                let mut parts = vec![game];
                if let Some(viewers) = c.viewers {
                    parts.push(format!("{} viewers", format_count(viewers)));
                }
                if let Some(balance) = c.points.and_then(|points| points.balance) {
                    parts.push(format!("{} pts", format_balance(balance)));
                }
                if let Some(points) = c.points
                    && let Some(streak) = points.streak_value
                {
                    parts.push(format!("🔥 {streak}"));
                }
                if let Some(collab) = c.collaboration_viewers {
                    parts.push(format!("Collab {}", format_count(collab)));
                }
                if let Some(start) = c.stream_start_ms {
                    parts.push(format!("up {}", format_uptime(now - start)));
                }
                parts.join(" · ")
            } else {
                let last = c
                    .last_live_ms
                    .map_or_else(|| "unknown".to_owned(), |at| format_ago(at, now));
                format!("{game} · last live {last}")
            }
        })
    });
    let status_label = Signal::derive_local(move || {
        if error.get().is_some() {
            "Error"
        } else if recording.get() {
            "Recording"
        } else if live.get() {
            "Live"
        } else {
            "Offline"
        }
    });

    let prefs = Signal::derive_local(move || state.settings.with(|settings| settings.channel(id)));
    let notify_live = Binding::controlled(Signal::derive_local(move || prefs.get().notify_live), {
        let state = state.clone();
        move |on: bool| {
            state.set_channel_prefs(id, |prefs| {
                prefs.notify_live = on;
            });
        }
    });
    let notify_titles =
        Binding::controlled(Signal::derive_local(move || prefs.get().notify_titles), {
            let state = state.clone();
            move |on: bool| {
                state.set_channel_prefs(id, |prefs| {
                    prefs.notify_titles = on;
                });
            }
        });
    let record = Binding::controlled(Signal::derive_local(move || channel.with(|c| c.record)), {
        let intents = Rc::clone(&view.intents);
        move |on: bool| {
            intents.send(Request::SetRecord {
                channel: id,
                record: on,
            });
        }
    });

    let narrow = view.narrow;
    let toasts = use_toaster();
    let pin_select = UnsyncCallback::new({
        let state = state.clone();
        move |()| state.toggle_pin(id)
    });
    let remove_select = UnsyncCallback::new({
        let view = view.clone();
        move |()| remove_channel(&view, &channel.get_untracked(), toasts)
    });
    let start_watch = view.start_watch;
    let missing = Signal::derive_local(move || channel.with(|c| c.missing));
    let missing_remove = {
        let intents = Rc::clone(&view.intents);
        move |_: &mut EventCx<'_, events::Click>| {
            intents.send(Request::RemoveChannel(id));
        }
    };
    let missing_keep = {
        let intents = Rc::clone(&view.intents);
        move |_: &mut EventCx<'_, events::Click>| {
            intents.send(Request::KeepChannel(id));
        }
    };

    view! {
        ContextMenu {
            ContextMenuTrigger(class = "channel") {
                row(
                    class = "channel-row",
                    class:narrow = move || narrow.get(),
                    class:is-error = move || error.get().is_some(),
                    var:--channel-color = move || Some(edge_color.get()),
                ) {
                    box(
                        class = "avatar",
                        style:background-color = move || Some(avatar_bg.get())
                    ) {
                        if move || avatar_path.get().is_some() {
                            image(class = "avatar-img", src = move || avatar_path.get())
                        } else {
                            text {{move || initials.get()}}
                        }
                    }
                    column(class = "ch-main") {
                        row(class = "ch-name-line") {
                            box(
                                class = "status-ball",
                                class:is-error = move || error.get().is_some(),
                                class:is-recording = move || error.get().is_none() && recording.get(),
                                class:is-live = move || error.get().is_none() && !recording.get() && live.get(),
                                a11y:label = move || status_label.get()
                            ) {}
                            text(class = "ch-name") {{move || display_name.get()}}
                            text(class = "ch-login") {{move || format!("@{}", login.get())}}
                            control(
                                class = "pin-btn",
                                class:is-pinned = move || pinned.get(),
                                tabindex = Focus::Sequential,
                                a11y:label = move || if pinned.get() { "Unpin" } else { "Pin" },
                                on:click = move |_| pin_select.run(())
                            ) {
                                if move || pinned.get() {
                                    vector(class = "icon", prop:svg = ICON_PIN_FILLED)
                                } else {
                                    vector(class = "icon", prop:svg = ICON_PIN)
                                }
                            }
                            if move || pinned.get() {
                                row(class = "tag tag-pin") {
                                    vector(class = "icon", prop:svg = ICON_PIN_SMALL)
                                    text(class = "tag__text") {"Pinned"}
                                }
                            }
                        }
                        text(
                            class = "ch-title",
                            class:err-title = move || resolve_error.get().is_some()
                        ) {{move || title.get()}}
                        text(
                            class = "ch-meta",
                            class:err-meta = move || error.get().is_some()
                        ) {{move || meta.get()}}
                    }
                    row(class = "ch-toggles") {
                        column(class = "toggle-unit") {
                            Switch(size = SwitchSize::Sm, checked = notify_live)
                            text(class = "toggle-caption") {"Notify LIVE"}
                        }
                        column(class = "toggle-unit") {
                            Switch(size = SwitchSize::Sm, checked = notify_titles)
                            text(class = "toggle-caption") {"Notify TITLE"}
                        }
                        column(class = "toggle-unit") {
                            Switch(size = SwitchSize::Sm, checked = record)
                            text(class = "toggle-caption") {"Record"}
                        }
                    }
                    if move || live.get() {
                        control(
                            class = "watch-row-btn",
                            tabindex = Focus::Sequential,
                            a11y:role = Role::Button,
                            a11y:label = move || format!("Watch {}", display_name.get()),
                            on:click = move |_| start_watch.run(id)
                        ) {
                            vector(class = "icon", prop:svg = ICON_PLAY)
                            text {"Watch"}
                        }
                    } else {
                        text(class = "row-status-word") {
                            {move || if error.get().is_some() { "error" } else { "offline" }}
                        }
                    }
                    control(
                        class = "row-remove-btn",
                        tabindex = Focus::Sequential,
                        a11y:role = Role::Button,
                        a11y:label = move || format!("Remove {}", display_name.get()),
                        on:click = move |_| remove_select.run(())
                    ) {
                        text {"×"}
                    }
                }
                if move || missing.get() {
                    row(class = "ch-missing") {
                        text(class = "ch-missing__text") {
                            "Twitch no longer finds this channel. It may be banned or deleted."
                        }
                        control(
                            class = "btn",
                            tabindex = Focus::Sequential,
                            a11y:role = Role::Button,
                            a11y:label = move || format!("Remove {}", display_name.get()),
                            on:click = missing_remove.clone()
                        ) {"Remove"}
                        control(
                            class = "btn btn-dark",
                            tabindex = Focus::Sequential,
                            a11y:role = Role::Button,
                            a11y:label = move || format!("Keep {}", display_name.get()),
                            on:click = missing_keep.clone()
                        ) {"Keep"}
                    }
                }
            }
            ContextMenuContent {
                if move || pinned.get() {
                    MenuItem(on_select = pin_select) {"Unpin"}
                } else {
                    MenuItem(on_select = pin_select) {"Pin to top"}
                }
                MenuSeparator()
                MenuItem(destructive = true, on_select = remove_select) {
                    "Remove channel"
                }
            }
        }
    }
}

/// Removes a channel and offers the undo that makes it safe.
fn remove_channel(view: &ViewState, channel: &ChannelView, toasts: Option<ToastQueue>) {
    let id = channel.id;
    view.intents.send(Request::RemoveChannel(id));
    let Some(toasts) = toasts else {
        return;
    };
    let intents = Rc::clone(&view.intents);
    let restore_record = view.restore_record;
    let login = channel.login.clone();
    let record = channel.record;
    toasts.push(
        Toast::new(format!("Removed {}", channel_display_name(channel)))
            .duration(Duration::from_secs(8))
            .action("Undo", move || {
                if record {
                    restore_record.update(|waiting| waiting.push(id));
                }
                intents.send(Request::AddLogin {
                    login: login.clone(),
                });
            }),
    );
}

#[component]
#[allow(
    clippy::needless_pass_by_value,
    clippy::redundant_clone,
    clippy::too_many_lines
)]
fn RecordingsPanel(state: UiState, view: ViewState) -> impl IntoView {
    let pipelines = state.pipelines;
    let config = state.config;
    let record_once: Rc<dyn Fn()> = {
        let intents = Rc::clone(&view.intents);
        let settings = state.settings;
        let login_draft = view.once_login;
        let quality_draft = view.once_quality;
        Rc::new(move || {
            let login = login_draft.get_untracked().trim().to_lowercase();
            if login.is_empty() {
                return;
            }
            // A typed quality (a variant id, or a height token) wins; an
            // empty field falls back to the preferred-quality setting,
            // whose height token the daemon resolves at or below its cap.
            let typed = quality_draft.get_untracked().trim().to_owned();
            let quality = if typed.is_empty() {
                settings.get_untracked().preferred_quality.quality_ref()
            } else {
                Some(siphon_shared::riffle::QualityRef::exact(&typed))
            };
            intents.send(Request::RecordOnce { login, quality });
            login_draft.set(String::new());
        })
    };
    let portrait = Binding::controlled(
        Signal::derive_local(move || config.with(|config| config.record_dual_format)),
        {
            let intents = Rc::clone(&view.intents);
            move |on: bool| {
                intents.send(Request::SetRecordDualFormat(on));
            }
        },
    );
    let login_draft = view.once_login;
    let quality_draft = view.once_quality;
    let row_state = state.clone();
    let row_view = view.clone();

    view! {
        column(class = "right-tab-panel") {
            ScrollArea(class = "scrollable") {
                column(class = "list") {
                    for pipeline in move || recordings(&pipelines.get()), key = |pipeline: &RwSignal<PipelineView, LocalStorage>| {
                        let key = pipeline.get_untracked().key;
                        (key.channel, key.quality)
                    } {
                        RecordingRow(
                            state = row_state.clone(),
                            view = row_view.clone(),
                            pipeline = pipeline
                        )
                    }
                    if move || recordings(&pipelines.get()).is_empty() {
                        text(class = "empty-row") {
                            "No recording is running. Pick a channel above and press Record once, or turn Record on in Channels."
                        }
                    }
                }
                ListThumb()
            }
            row(class = "adhoc-record-form") {
                Input(
                    value = login_draft,
                    placeholder = "Record a channel once",
                    class = "adhoc-input",
                    on:key_down = enter(&record_once)
                )
                Input(
                    value = quality_draft,
                    placeholder = "Quality",
                    class = "adhoc-quality-input",
                    on:key_down = enter(&record_once)
                )
                row(class = "adhoc-portrait") {
                    Switch(size = SwitchSize::Sm, checked = portrait)
                    text(class = "adhoc-portrait__text") {"Portrait also"}
                }
                control(
                    class = "btn",
                    tabindex = Focus::Sequential,
                    on:click = move |_| record_once()
                ) {"Record"}
            }
        }
    }
}

#[component]
#[allow(
    clippy::needless_pass_by_value,
    clippy::redundant_clone,
    clippy::too_many_lines
)]
fn RecordingRow(
    state: UiState,
    view: ViewState,
    pipeline: RwSignal<PipelineView, LocalStorage>,
) -> impl IntoView {
    let key = pipeline.get_untracked().key;
    let channels = state.channels;
    let login = Signal::derive_local(move || {
        login_for(channels, pipeline.with(|pipeline| pipeline.key.channel))
    });
    let hue = Signal::derive_local(move || {
        let channel_id = pipeline.with(|pipeline| pipeline.key.channel);
        channels
            .get()
            .iter()
            .find(|row| row.with_untracked(|channel| channel.id == channel_id))
            .map_or_else(
                || fallback_hue(channel_id),
                |row| row.with(|channel| chat_hue(channel.chat_color)),
            )
    });
    let avatar_path = Signal::derive_local(move || {
        let channel_id = pipeline.with(|pipeline| pipeline.key.channel);
        let avatar = channels
            .get()
            .iter()
            .find(|row| row.with_untracked(|channel| channel.id == channel_id))
            .and_then(|row| row.with(|channel| channel.avatar))?;
        state
            .avatars
            .paths
            .with(|paths| paths.get(&avatar).cloned())
    });
    let edge_color = Signal::derive_local(move || {
        let channel_id = pipeline.with(|pipeline| pipeline.key.channel);
        channels
            .get()
            .iter()
            .find(|row| row.with_untracked(|channel| channel.id == channel_id))
            .map_or_else(
                || format!("oklch(0.549 0.140 {:.1})", hue.get()),
                |row| row.with(|channel| chat_css_color(channel.chat_color)),
            )
    });
    let avatar_bg = Signal::derive_local(move || format!("oklch(0.523 0.111 {:.1})", hue.get()));
    let title_line = Signal::derive_local(move || {
        let pipeline = pipeline.get();
        let login = login.get();
        let title = pipeline.title.trim();
        if title.is_empty() {
            login
        } else {
            format!("{login} · {title}")
        }
    });
    let active = Signal::derive_local(move || {
        pipeline.with(|pipeline| {
            pipeline.recording || pipeline.disk.as_ref().is_some_and(|disk| disk.active)
        })
    });
    let failed = Signal::derive_local(move || {
        pipeline.with(|pipeline| {
            pipeline
                .disk
                .as_ref()
                .and_then(|disk| disk.last_error.clone())
                .or_else(|| pipeline.last_error.clone())
                .or_else(|| {
                    (pipeline.state == PipelineState::Failed).then(|| "pipeline failed".to_owned())
                })
        })
    });
    let has_disk = Signal::derive_local(move || pipeline.with(|pipeline| pipeline.disk.is_some()));
    let status_text = Signal::derive_local(move || {
        if failed.get().is_some() {
            "Failed".to_owned()
        } else if active.get() {
            "Recording now".to_owned()
        } else if has_disk.get() {
            "Complete".to_owned()
        } else {
            "Stopped".to_owned()
        }
    });
    let meta_line = Signal::derive_local(move || {
        let pipeline = pipeline.get();
        let quality = pipeline
            .key
            .quality
            .as_ref()
            .map(ToString::to_string)
            .or_else(|| pipeline.variant.clone())
            .unwrap_or_else(|| "best".to_owned());
        match &pipeline.disk {
            Some(disk) => {
                let bytes = format_bytes(disk.bytes);
                let position = format_duration_ms(disk.position_ms);
                if pipeline.recording || disk.active {
                    format!("{position} · {bytes} and growing · {quality}")
                } else {
                    format!("{position} · {bytes} · {quality}")
                }
            }
            None => quality,
        }
    });
    let initials_sig = Signal::derive_local(move || initials(&login.get()));
    let stop_key = key.clone();
    let stop = UnsyncCallback::new({
        let intents = Rc::clone(&view.intents);
        move |()| {
            intents.send(Request::PipelineStop {
                key: stop_key.clone(),
                force: false,
            });
        }
    });

    view! {
        column(class = "recording") {
            row(
                class = "rec-row",
                var:--channel-color = move || Some(edge_color.get())
            ) {
                box(
                    class = "avatar rec-avatar",
                    style:background-color = move || Some(avatar_bg.get())
                ) {
                    if move || avatar_path.get().is_some() {
                        image(class = "avatar-img", src = move || avatar_path.get())
                    } else {
                        text {{move || initials_sig.get()}}
                    }
                }
                column(class = "rec-main") {
                    text(class = "rec-title") {{move || title_line.get()}}
                    text(class = "rec-meta") {{move || meta_line.get()}}
                    if move || failed.get().is_some() {
                        text(class = "rec-error") {{move || failed.get().unwrap_or_default()}}
                    }
                }
                row(
                    class = "rec-status",
                    class:writing = move || active.get() && failed.get().is_none(),
                    class:done = move || !active.get() && has_disk.get() && failed.get().is_none(),
                    class:failed = move || failed.get().is_some(),
                    class:idle = move || !active.get() && !has_disk.get() && failed.get().is_none()
                ) {
                    text {{move || status_text.get()}}
                }
                if move || active.get() {
                    control(
                        class = "rec-stop-btn",
                        tabindex = Focus::Sequential,
                        a11y:label = "Stop recording",
                        on:click = move |_| stop.run(())
                    ) {"Stop"}
                }
            }
        }
    }
}

#[component]
#[allow(
    clippy::needless_pass_by_value,
    clippy::redundant_clone,
    clippy::too_many_lines
)]
fn NotificationsPanel(state: UiState, view: ViewState) -> impl IntoView {
    let notices = state.notices;
    let logs = state.logs;
    let conn = state.conn;
    let pipelines = state.pipelines;
    let notice_count = Signal::derive_local(move || notices.get().len());
    let logs_note = Signal::derive_local(move || {
        let conn = conn.get();
        let pipelines = pipelines.get();
        let count = pipelines.len();
        let writing = pipelines
            .iter()
            .filter(|pipeline| pipeline.with(is_recorded))
            .count();
        format!(
            "{} · {count} pipeline{} · {writing} writing",
            conn_label(conn),
            if count == 1 { "" } else { "s" }
        )
    });
    let now = view.now;

    view! {
        column(class = "right-tab-panel") {
            ScrollArea(class = "scrollable") {
                column(class = "merged-body") {
                    row(class = "merged-subhead") {
                        text {"Notifications"}
                        spacer()
                        text(class = "head-note") {{move || format!("{} recent", notice_count.get())}}
                    }
                    if move || notices.get().is_empty() {
                        text(class = "notif-empty") {"No notifications yet."}
                    }
                    for note in move || (*notices.get()).clone().into_iter().rev().collect::<Vec<_>>(), key = |note: &crate::riffle::Notice| note.id {
                        NotificationRow(note = note, now = now)
                    }
                    row(class = "merged-subhead") {
                        text {"Logs"}
                        spacer()
                        text(class = "head-note") {{move || logs_note.get()}}
                    }
                    column(class = "utility-body") {
                        if move || logs.get().is_empty() {
                            text(class = "empty-row") {"No log lines yet."}
                        }
                        for entry in move || (*logs.get()).clone().into_iter().rev().collect::<Vec<_>>(), key = |entry: &LogEntry| (entry.seq, entry.at_ms) {
                            text(
                                class = "log-line",
                                class:warn = entry.level == LogLevel::Error
                            ) {{format!("[{}] {}", entry.target, entry.message)}}
                        }
                    }
                }
                ListThumb()
            }
        }
    }
}

#[component]
#[allow(clippy::needless_pass_by_value)]
fn NotificationRow(note: crate::riffle::Notice, now: RwSignal<i64, LocalStorage>) -> impl IntoView {
    let is_live = note.summary.ends_with("is LIVE");
    let is_changed = note.summary.contains(" changed");
    let icon_class = if is_live {
        "notif-icon live"
    } else {
        "notif-icon"
    };
    let glyph = if is_changed { "✎" } else { "●" };
    let summary = note.summary;
    let body = RwSignal::new_local(note.body);
    let at = note.at_ms;
    view! {
        row(class = "notif-row") {
            box(class = icon_class) {
                text {{glyph}}
            }
            column(class = "notif-text") {
                text(class = "notif-summary") {{summary}}
                if move || !body.get().is_empty() {
                    text(class = "notif-body") {{move || body.get()}}
                }
            }
            text(class = "notif-time") {{move || format_ago(at, now.get())}}
        }
    }
}

#[component]
#[allow(
    clippy::needless_pass_by_value,
    clippy::redundant_clone,
    clippy::too_many_lines
)]
fn SettingsPanel(state: UiState, view: ViewState) -> impl IntoView {
    let settings = state.settings;
    let config = state.config;

    let add_word: Rc<dyn Fn()> = {
        let state = state.clone();
        let draft = view.word_draft;
        Rc::new(move || {
            let word = draft.get_untracked().trim().to_owned();
            if word.is_empty() {
                return;
            }
            state.add_word(&word);
            draft.set(String::new());
        })
    };
    let filter_count = Signal::derive_local(move || {
        let count = settings.with(|settings| settings.notifications.filtered_words.len());
        if count == 0 {
            String::new()
        } else {
            format!("{count} word{}", if count == 1 { "" } else { "s" })
        }
    });
    let dir_note = Signal::derive_local(move || {
        config.with(|config| {
            config
                .record_dir
                .clone()
                .filter(|dir| !dir.is_empty())
                .unwrap_or_else(|| "Not set".to_owned())
        })
    });
    let change_dir = {
        let config = state.config;
        let edit = view.record_dir_edit;
        let draft = view.record_dir_draft;
        move |_: &mut EventCx<'_, events::Click>| {
            let current = config.with(|config| config.record_dir.clone().unwrap_or_default());
            draft.set(current);
            edit.set(true);
        }
    };
    let save_dir: Rc<dyn Fn()> = {
        let intents = Rc::clone(&view.intents);
        let edit = view.record_dir_edit;
        let draft = view.record_dir_draft;
        Rc::new(move || {
            let path = draft.get_untracked().trim().to_owned();
            intents.send(Request::SetRecordDir((!path.is_empty()).then_some(path)));
            edit.set(false);
        })
    };
    let clear_dir: Rc<dyn Fn()> = {
        let intents = Rc::clone(&view.intents);
        let edit = view.record_dir_edit;
        Rc::new(move || {
            intents.send(Request::SetRecordDir(None));
            edit.set(false);
        })
    };

    let hdr_value = Binding::controlled(
        Signal::derive_local(move || settings.with(|settings| settings.hdr.label().to_owned())),
        move |label: String| {
            if let Some(mode) = HdrMode::from_label(&label) {
                crate::settings::update(settings, |settings| settings.hdr = mode);
            }
        },
    );
    let preferred_quality = Binding::controlled(
        Signal::derive_local(move || {
            settings.with(|settings| settings.preferred_quality.label().to_owned())
        }),
        move |label: String| {
            if let Some(quality) = PreferredQuality::from_label(&label) {
                crate::settings::update(settings, |settings| {
                    settings.preferred_quality = quality;
                });
            }
        },
    );
    let title_changes = settings_switch(
        settings,
        |settings| settings.notifications.title_changes,
        |settings, on| settings.notifications.title_changes = on,
    );
    let silent = settings_switch(
        settings,
        |settings| !settings.notifications.sound,
        |settings, on| settings.notifications.sound = !on,
    );
    let portrait = Binding::controlled(
        Signal::derive_local(move || config.with(|config| config.record_dual_format)),
        {
            let intents = Rc::clone(&view.intents);
            move |on: bool| {
                intents.send(Request::SetRecordDualFormat(on));
            }
        },
    );
    let third_party_emotes = Binding::controlled(
        Signal::derive_local(move || config.with(|config| config.chat_third_party_emotes)),
        {
            let intents = Rc::clone(&view.intents);
            move |on: bool| {
                intents.send(Request::SetThirdPartyEmotes(on));
            }
        },
    );
    let watchpoints_active = Binding::controlled(
        Signal::derive_local(move || config.with(|config| config.watchpoints_active)),
        {
            let intents = Rc::clone(&view.intents);
            move |on: bool| {
                intents.send(Request::SetWatchpointsActive(on));
            }
        },
    );
    let chat_timestamps = settings_switch(
        settings,
        |settings| settings.chat.show_timestamps,
        |settings, on| settings.chat.show_timestamps = on,
    );
    let seven_tv_badges = settings_switch(
        settings,
        |settings| settings.chat.seven_tv_badges,
        |settings, on| settings.chat.seven_tv_badges = on,
    );
    let seven_tv_paints = settings_switch(
        settings,
        |settings| settings.chat.seven_tv_paints,
        |settings, on| settings.chat.seven_tv_paints = on,
    );
    let AccountSignals {
        login: account,
        signed_in,
        phase: login_phase,
        pending,
        authorizing,
        login_again,
        login_label,
        avatar_path: account_avatar_path,
        initial: account_initial,
    } = AccountSignals::new(&state);
    let account_name = Signal::derive_local(move || match login_phase.get() {
        LoginPhase::Pending { .. } => "Waiting for approval".to_owned(),
        LoginPhase::Authorizing => "Signing in…".to_owned(),
        _ => account.get().unwrap_or_else(|| "Not signed in".to_owned()),
    });
    let account_sub = Signal::derive_local(move || match login_phase.get() {
        LoginPhase::Pending { user_code, .. } => user_code,
        LoginPhase::Failed(message) => message,
        LoginPhase::Authorizing | LoginPhase::Idle => {
            if login_again.get() {
                "Session expired. Log in again.".to_owned()
            } else if signed_in.get() {
                "Signed in".to_owned()
            } else {
                "Not signed in".to_owned()
            }
        }
    });
    let cancel_intents = Rc::clone(&view.intents);
    let login_intents = Rc::clone(&view.intents);
    let logout_intents = Rc::clone(&view.intents);

    let word_draft = view.word_draft;
    let word_state = state.clone();
    let record_dir_draft = view.record_dir_draft;
    let edit = view.record_dir_edit;

    view! {
        column(class = "right-tab-panel") {
            ScrollArea(class = "scrollable") {
                column(class = "merged-body") {
                    row(class = "merged-subhead") {
                        text {"Notification filter"}
                        spacer()
                        text(class = "head-note") {{move || filter_count.get()}}
                    }
                    column(class = "utility-body") {
                        text(class = "filter-sub-inline") {"Notifications containing these words are hidden."}
                        row(class = "chips") {
                            for entry in move || settings.with(|settings| {
                                settings.notifications.filtered_words.iter().cloned().enumerate().collect::<Vec<_>>()
                            }), key = |entry: &(usize, String)| entry.clone() {
                                row(class = "chip") {
                                    text(class = "chip__text") {{entry.1.clone()}}
                                    control(
                                        class = "chip__x",
                                        tabindex = Focus::Sequential,
                                        a11y:label = format!("Remove {}", entry.1),
                                        on:click = {
                                            let state = word_state.clone();
                                            let word = entry.1.clone();
                                            move |_| state.remove_word(&word)
                                        }
                                    ) {
                                        text {"×"}
                                    }
                                }
                            }
                        }
                        row(class = "inline-add") {
                            Input(
                                value = word_draft,
                                placeholder = "Add word",
                                class = "inline-add__input",
                                on:key_down = enter(&add_word)
                            )
                            control(
                                class = "btn",
                                tabindex = Focus::Sequential,
                                on:click = move |_| add_word()
                            ) {"Add"}
                        }
                    }

                    row(class = "merged-subhead") {
                        text {"Settings"}
                    }
                    column(class = "utility-body") {
                        row(class = "setting-row") {
                            column(class = "s-label") {
                                text(class = "s-label__name") {"Recording directory"}
                                text(class = "s-sub") {{move || dir_note.get()}}
                            }
                            control(
                                class = "btn",
                                tabindex = Focus::Sequential,
                                on:click = change_dir
                            ) {"Change"}
                        }
                        if move || edit.get() {
                            row(class = "setting-edit") {
                                Input(
                                    value = record_dir_draft,
                                    placeholder = "Path for recordings",
                                    class = "setting-edit__input",
                                    on:key_down = enter(&save_dir)
                                )
                                control(
                                    class = "btn btn-dark",
                                    tabindex = Focus::Sequential,
                                    on:click = click(&save_dir)
                                ) {"Save"}
                                control(
                                    class = "btn",
                                    tabindex = Focus::Sequential,
                                    on:click = click(&clear_dir)
                                ) {"Disable"}
                            }
                        }
                        row(class = "setting-row") {
                            column(class = "s-label") {
                                text(class = "s-label__name") {"Preferred quality"}
                                text(class = "s-sub") {"Default for Record once; a typed quality overrides it."}
                            }
                            NativeSelect(value = preferred_quality, class = "setting-select", a11y:label = "Preferred quality") {
                                for option in move || PreferredQuality::OPTIONS.to_vec(), key = |option: &(PreferredQuality, &'static str)| option.1 {
                                    NativeSelectOption(value = option.1) {{option.1}}
                                }
                            }
                        }
                        row(class = "setting-row last") {
                            column(class = "s-label") {
                                text(class = "s-label__name") {"HDR"}
                            }
                            NativeSelect(value = hdr_value, class = "setting-select", a11y:label = "HDR") {
                                for option in move || HdrMode::OPTIONS.to_vec(), key = |option: &(HdrMode, &'static str)| option.1 {
                                    NativeSelectOption(value = option.1) {{option.1}}
                                }
                            }
                        }
                        text(class = "settings-subhead") {"Chat"}
                        SettingSwitch(
                            name = "Third-party emotes",
                            sub = "Resolve 7TV, BTTV and FFZ codes in chat.",
                            checked = third_party_emotes,
                            last = false
                        )
                        SettingSwitch(
                            name = "7TV badges",
                            sub = "Show the badge a chatter wears on 7TV.",
                            checked = seven_tv_badges,
                            last = false
                        )
                        SettingSwitch(
                            name = "7TV name paints",
                            sub = "Paint names as their owners chose on 7TV.",
                            checked = seven_tv_paints,
                            last = false
                        )
                        SettingSwitch(
                            name = "Timestamps",
                            sub = "Show the time on each chat message.",
                            checked = chat_timestamps,
                            last = true
                        )

                        text(class = "settings-subhead") {"Notifications"}
                        SettingSwitch(
                            name = "Title and game changes",
                            sub = "Notify when a followed channel changes title or game.",
                            checked = title_changes,
                            last = false
                        )
                        SettingSwitch(
                            name = "Silent notifications",
                            sub = "No sound for notifications.",
                            checked = silent,
                            last = false
                        )
                        SettingSwitch(
                            name = "Capture portrait also",
                            sub = "Also save a 9:16 copy.",
                            checked = portrait,
                            last = true
                        )

                        text(class = "settings-subhead") {"Twitch account"}
                        SettingSwitch(
                            name = "Earn points and streaks",
                            sub = "Send minute-watched heartbeats and claim bonus chests. Streaks and balance are still shown.",
                            checked = watchpoints_active,
                            last = true
                        )
                        RemoteDaemon(
                            intents = Rc::clone(&view.intents),
                            phase = state.pair,
                            settings = settings,
                            endpoint = view.pair_endpoint,
                            key = view.pair_key,
                            code = view.pair_code
                        )

                        row(class = "account-row") {
                            box(
                                class = "account-row__avatar",
                                class:signed-out = move || !signed_in.get()
                            ) {
                                if move || account_avatar_path.get().is_some() {
                                    image(class = "avatar-img", src = move || account_avatar_path.get())
                                } else {
                                    text {{move || account_initial.get()}}
                                }
                            }
                            column(class = "account-row__main") {
                                text(class = "account-row__name") {
                                    {move || account_name.get()}
                                }
                                text(class = "account-row__sub") {
                                    {move || account_sub.get()}
                                }
                            }
                            if move || pending.get() {
                                control(
                                    class = "btn",
                                    tabindex = Focus::Sequential,
                                    on:click = {
                                        let phase = login_phase;
                                        move |_| {
                                            if let LoginPhase::Pending {
                                                verification_uri,
                                                ..
                                            } = phase.get_untracked()
                                            {
                                                crate::notify::open_browser(&verification_uri);
                                            }
                                        }
                                    }
                                ) {"Open browser again"}
                                control(
                                    class = "btn",
                                    tabindex = Focus::Sequential,
                                    on:click = send(&cancel_intents, Request::LoginCancel)
                                ) {"Cancel"}
                            }
                            if move || !pending.get() && !authorizing.get() && !signed_in.get() {
                                control(
                                    class = "btn",
                                    tabindex = Focus::Sequential,
                                    on:click = send(&login_intents, Request::LoginStart)
                                ) {{move || login_label.get()}}
                            }
                            if move || signed_in.get() && !pending.get() && !authorizing.get() {
                                control(
                                    class = "btn",
                                    tabindex = Focus::Sequential,
                                    on:click = send(&logout_intents, Request::Logout)
                                ) {"Log out"}
                            }
                        }
                    }
                }
                ListThumb()
            }
        }
    }
}

/// A two-way binding for one of this client's own switches.
fn settings_switch(
    settings: RwSignal<ClientSettings, LocalStorage>,
    get: fn(&ClientSettings) -> bool,
    set: fn(&mut ClientSettings, bool),
) -> Binding<bool> {
    Binding::controlled(
        Signal::derive_local(move || settings.with(get)),
        move |on: bool| crate::settings::update(settings, |settings| set(settings, on)),
    )
}

/// One switch on the Settings tab, with its name and what it does.
#[component]
fn SettingSwitch(
    name: &'static str,
    sub: &'static str,
    checked: Binding<bool>,
    last: bool,
) -> impl IntoView {
    view! {
        row(class = "setting-row", class:last = last) {
            column(class = "s-label") {
                text(class = "s-label__name") {{name}}
                text(class = "s-sub") {{sub}}
            }
            Switch(checked = checked)
        }
    }
}

/// Pairing with a daemon on another machine.
#[component]
#[allow(
    clippy::needless_pass_by_value,
    clippy::redundant_clone,
    clippy::too_many_lines
)]
fn RemoteDaemon(
    intents: Rc<IntentSender>,
    phase: RwSignal<PairPhase, LocalStorage>,
    settings: RwSignal<ClientSettings, LocalStorage>,
    endpoint: RwSignal<String, LocalStorage>,
    key: RwSignal<String, LocalStorage>,
    code: RwSignal<String, LocalStorage>,
) -> impl IntoView {
    // The code last typed that does not parse. The attempt stays open: the
    // daemon still holds it, and a new one would show a different code.
    let rejected = RwSignal::new_local(None::<String>);
    let run: Rc<dyn Fn()> = {
        let intents = Rc::clone(&intents);
        Rc::new(move || match phase.get_untracked() {
            PairPhase::Connecting | PairPhase::Confirming => {}
            PairPhase::Code(_) => {
                let typed = code.get_untracked().trim().to_owned();
                if typed.is_empty() {
                    return;
                }
                match siphon_shared::riffle::quic::Sas::parse(&typed) {
                    Some(sas) => {
                        phase.set(PairPhase::Confirming);
                        intents.pair_confirm(sas);
                    }
                    None => {
                        rejected.set(Some(typed));
                    }
                }
            }
            PairPhase::Idle | PairPhase::Paired(_) | PairPhase::Failed(_) => {
                let address = endpoint.get_untracked().trim().to_owned();
                let key = key.get_untracked().trim().to_owned();
                if address.is_empty() || key.is_empty() {
                    return;
                }
                match siphon_shared::riffle::quic::Pin::parse(&key) {
                    Ok(pin) => {
                        phase.set(PairPhase::Connecting);
                        intents.pair_begin(address, pin);
                    }
                    Err(error) => {
                        phase.set(PairPhase::Failed(format!(
                            "that is not a daemon key: {error}"
                        )));
                    }
                }
            }
        })
    };

    let mistyped = Signal::derive_local(move || {
        matches!(phase.get(), PairPhase::Code(_))
            && rejected
                .get()
                .is_some_and(|rejected| rejected == code.get().trim())
    });
    let disabled = Signal::derive_local(move || match phase.get() {
        phase if phase.busy() => true,
        PairPhase::Code(_) => code.get().trim().is_empty(),
        _ => endpoint.get().trim().is_empty() || key.get().trim().is_empty(),
    });
    let button_label = Signal::derive_local(move || match phase.get() {
        PairPhase::Connecting => "Pairing…".to_owned(),
        PairPhase::Confirming => "Confirming…".to_owned(),
        PairPhase::Code(_) => "Confirm".to_owned(),
        _ => "Pair".to_owned(),
    });
    let status = Signal::derive_local(move || match phase.get() {
        PairPhase::Idle => settings.with(|settings| {
            if settings.active().is_local() {
                "Using the local daemon.".to_owned()
            } else {
                format!("Using {}.", settings.active().label())
            }
        }),
        PairPhase::Connecting => "Connecting to the pairing window.".to_owned(),
        PairPhase::Code(sas) if mistyped.get() => {
            format!("That is not a pairing code. Type {sas} once the terminal approves it.")
        }
        PairPhase::Code(sas) => format!(
            "Code {sas}. The daemon's terminal printed the same one. Approve it there, type it here, then Confirm."
        ),
        PairPhase::Confirming => "Sending the code.".to_owned(),
        PairPhase::Paired(label) => format!("Paired with {label}."),
        PairPhase::Failed(message) => message,
    });
    let bad =
        Signal::derive_local(move || matches!(phase.get(), PairPhase::Failed(_)) || mistyped.get());
    let good = Signal::derive_local(move || matches!(phase.get(), PairPhase::Paired(_)));

    view! {
        column(class = "remote-daemon") {
            text(class = "remote-daemon__title") {"Remote daemon"}
            row(class = "remote-fields") {
                Input(
                    value = endpoint,
                    placeholder = "Daemon address",
                    class = "remote-field",
                    on:key_down = {
                        let run = Rc::clone(&run);
                        move |ev| on_enter(ev, || run())
                    }
                )
                Input(
                    value = key,
                    placeholder = "Daemon key",
                    class = "remote-field",
                    on:key_down = {
                        let run = Rc::clone(&run);
                        move |ev| on_enter(ev, || run())
                    }
                )
                Input(
                    value = code,
                    placeholder = "XXX-XXX",
                    class = "remote-field remote-field--code",
                    on:key_down = {
                        let run = Rc::clone(&run);
                        move |ev| on_enter(ev, || run())
                    }
                )
                control(
                    class = "btn",
                    class:disabled = move || disabled.get(),
                    tabindex = Focus::Sequential,
                    on:click = {
                        let run = Rc::clone(&run);
                        move |_| run()
                    }
                ) {
                    text {{move || button_label.get()}}
                }
            }
            text(class = "remote-status", class:bad = bad, class:good = good) {
                {move || status.get()}
            }
            Show(when = move || settings.with(|settings| !settings.active().is_local())) {
                control(
                    class = "btn",
                    tabindex = Focus::Sequential,
                    on:click = {
                        let intents = Rc::clone(&intents);
                        move |_| {
                            crate::settings::update(settings, ClientSettings::use_local);
                            phase.set(PairPhase::Idle);
                            intents.use_local_daemon();
                        }
                    }
                ) {
                    text {"Use the local daemon"}
                }
            }
        }
    }
}

#[component]
#[allow(
    clippy::needless_pass_by_value,
    clippy::redundant_clone,
    clippy::too_many_lines
)]
fn WatchView(state: UiState, view: ViewState) -> impl IntoView {
    let window = use_window();
    let wall = view.wall.clone();
    let channels = state.channels;
    let timers = Timers::current();
    let anchor_sig = wall.anchor;
    let selected_sig = wall.selected;
    let groups_sig = wall.groups;
    let group_sel_sig = wall.group_sel;
    let editing_sig = wall.editing;
    let active_chat_sig = wall.active_chat;
    let last_action_sig = wall.last_action;

    let members = Signal::derive_local({
        move || {
            let list = channels.get();
            let anchor = anchor_sig.get();
            let selected = selected_sig.get();
            compute_wall_members(&list, anchor, &selected)
        }
    });
    let active_chat = Signal::derive_local(move || {
        let members = members.get();
        active_chat_sig
            .get()
            .filter(|id| members.contains(id))
            .or_else(|| members.first().copied())
    });
    let active_points = Signal::derive_local(move || {
        let id = active_chat.get()?;
        channels
            .get()
            .iter()
            .find(|row| row.with(|channel| channel.id) == id)
            .and_then(|row| row.with(|channel| channel.points))
    });
    let active_streak =
        Signal::derive_local(move || active_points.get().and_then(|points| points.streak_value));
    let balance =
        Signal::derive_local(move || active_points.get().and_then(|points| points.balance));
    let balance_label = Signal::derive_local(move || balance.get().map(format_balance));
    let images = state.emotes.paths;
    let room = ActiveRoom {
        rooms: state.chat_rooms,
        active: active_chat,
    };
    let points_icon = Signal::derive_local(move || {
        let id = room.with(|room| room.points_icon)??;
        images.with(|map| map.get(&id).cloned())
    });
    let claimable = Signal::derive_local(move || {
        if !state.config.with(|config| config.watchpoints_active) {
            return None;
        }
        channels.get().iter().find_map(|row| {
            let (id, claim) = row.with(|channel| {
                (
                    channel.id,
                    channel.points.is_some_and(|points| points.claim_available),
                )
            });
            claim.then_some(id)
        })
    });
    let claim_points: Rc<dyn Fn()> = {
        let intents = Rc::clone(&view.intents);
        Rc::new(move || {
            if let Some(channel) = claimable.get_untracked() {
                intents.send(Request::ClaimPoints { channel });
            }
        })
    };
    let candidates = Signal::derive_local({
        move || {
            let members = members.get();
            channels
                .get()
                .iter()
                .filter_map(|row| {
                    let (id, live) = row.with(|channel| (channel.id, channel.live));
                    (live && !members.contains(&id)).then_some(id)
                })
                .collect::<Vec<u64>>()
        }
    });
    let full = Signal::derive_local(move || members.get().len() >= WALL_CAP);

    let wall_ref = NodeRef::new();
    let wall_size = wall_ref.observe_border_size();
    let window_size = {
        let window = window.clone();
        Signal::derive_local(move || window.size().get())
    };
    let layout = Signal::derive_local(move || {
        let count = members.get().len().clamp(1, WALL_CAP);
        let (cols, rows) = grid_dims(count);
        let measured = wall_size.get().map(|size| {
            let scale = wall_ref.scale();
            let scale = if scale > 0.0 { scale } else { 1.0 };
            (size.width.0 / scale, size.height.0 / scale)
        });
        // A freshly remounted Watch view has not received its border size
        // yet (and may not until the next resize); fall back to the window
        // size minus the fixed top bar, controls, strip and chat dock
        // instead of collapsing every tile to the 80 px minimum.
        let (wrap_w, wrap_h) = match measured {
            Some((width, height)) if width > 1.0 && height > 1.0 => (width, height),
            _ => {
                let size = window_size.get();
                (
                    (size.width.0 - 346.0).max(0.0),
                    (size.height.0 - 300.0).max(0.0),
                )
            }
        };
        let area_w = (wrap_w - 16.0).max(0.0);
        let area_h = (wrap_h - 11.0).max(0.0);
        let tile_w_by_w = (cols as f32 - 1.0).mul_add(-TILE_GAP, area_w) / cols as f32;
        let tile_h_by_h = (rows as f32 - 1.0).mul_add(-TILE_GAP, area_h) / rows as f32 - 1.0;
        let tile_w = tile_w_by_w.min(tile_h_by_h * 16.0 / 9.0).floor().max(80.0);
        let tile_h = (tile_w * 9.0 / 16.0).floor();
        WallLayout {
            tile_w,
            tile_h,
            cols,
        }
    });

    let idle_slot: Rc<RefCell<Option<zgui::view::TimeoutHandle>>> = Rc::new(RefCell::new(None));
    let arm_idle: Rc<dyn Fn()> = Rc::new({
        let wall = wall.clone();
        let slot = Rc::clone(&idle_slot);
        let timers = timers.clone();
        move || {
            *slot.borrow_mut() = None;
            if let Some(timers) = &timers {
                let wall = wall.clone();
                let handle = timers.set_timeout(Duration::from_millis(2500), move || {
                    wall.controls_idle.set(true);
                });
                *slot.borrow_mut() = Some(handle);
            }
        }
    });
    let poke = {
        let wall = wall.clone();
        let arm_idle = Rc::clone(&arm_idle);
        move |_: &mut EventCx<'_, events::PointerMove>| {
            if wall.controls_idle.get_untracked() {
                wall.controls_idle.set(false);
            }
            arm_idle();
        }
    };
    let toggle_fs = {
        let window = window.clone();
        let wall = wall.clone();
        let arm_idle = Rc::clone(&arm_idle);
        move |_: &mut EventCx<'_, events::Click>| {
            if window.fullscreen().get_untracked().is_some() {
                window.set_fullscreen(None);
            } else {
                wall.chat_open.set(false);
                wall.strip_peek.set(false);
                wall.controls_idle.set(false);
                window.set_fullscreen(Some(FullscreenMode::Borderless));
                arm_idle();
            }
        }
    };
    let toggle_chat = {
        let wall = wall.clone();
        move |_: &mut EventCx<'_, events::Click>| {
            let open = wall.chat_open.get_untracked();
            wall.chat_open.set(!open);
        }
    };
    let commit = {
        let wall = wall.clone();
        let timers = timers.clone();
        move |_: &mut EventCx<'_, events::Click>| {
            let list = channels.get_untracked();
            if let Some(id) = wall.commit_group(&list) {
                begin_listening(&wall, channels, id, timers.clone());
            }
        }
    };
    let clear_selection = {
        let wall = wall.clone();
        move |_: &mut EventCx<'_, events::Click>| wall.clear_selection()
    };
    let strip_peek = wall.strip_peek;
    let syncing_any =
        Signal::derive_local(move || groups_sig.get().iter().any(|group| group.syncing.is_some()));
    let sync_label = Signal::derive_local(move || {
        if editing_sig.get().is_some() {
            "Update group"
        } else {
            "Sync as group"
        }
    });
    let sync_disabled = Signal::derive_local(move || {
        group_sel_sig.get().len() < 2
            || groups_sig.get().iter().any(|group| group.syncing.is_some())
    });
    let row_state = state.clone();
    let row_view = view.clone();
    let group_state = state.clone();
    let group_view = view.clone();
    let chip_state = state.clone();
    let chip_view = view.clone();
    let cand_state = state.clone();
    let cand_view = view.clone();
    let pill_state = state.clone();
    let pill_view = view.clone();
    let dock_state = state.clone();
    let dock_view = view.clone();
    let stop_player = view.stop_player;
    let seek_live = view.seek_live;
    let seek_rel = view.seek_rel;
    let watch_status = view.watch_status;
    let catch_up_state = wall.catch_up;
    let catch_up_speed_state = wall.catch_up_speed;
    let toggle_catch_up = {
        let wall = wall.clone();
        move |_: &mut EventCx<'_, events::Click>| {
            let next = !wall.catch_up.get_untracked();
            wall.catch_up.set(next);
            if !next {
                wall.catch_up_speed.set(1.0);
            }
        }
    };

    // The daemon joins the union of every connection's desired rooms, so
    // this connection announces its wall members whenever they change.
    let rooms_effect = RenderEffect::new({
        let intents = Rc::clone(&view.intents);
        move |previous: Option<Vec<u64>>| {
            let members = members.get();
            if previous.as_ref() != Some(&members) {
                intents.send(Request::ChatSetRooms(members.clone()));
            }
            members
        }
    });
    let _rooms_effect = StoredValue::new_local(rooms_effect);
    // And again on every snapshot and health change, equal or not: a new
    // connection starts with no rooms, whichever daemon it reaches.
    let rejoin_effect = RenderEffect::new({
        let intents = Rc::clone(&view.intents);
        let conn = state.conn;
        move |previous: Option<()>| {
            conn.track();
            if previous.is_some() {
                intents.send(Request::ChatSetRooms(members.get_untracked()));
            }
        }
    });
    let _rejoin_effect = StoredValue::new_local(rejoin_effect);

    // Unread counts: messages arriving in a non-active channel accumulate, and
    // switching to a channel clears its count.
    let unread_effect = RenderEffect::new({
        let wall = wall.clone();
        let rooms = state.chat_rooms;
        move |_previous: Option<()>| {
            let active = active_chat.get();
            let mut unread = (*wall.unread.get_untracked()).clone();
            let mut changed = false;
            let mut seen = wall.seen_messages.borrow_mut();
            for row in rooms.get().iter() {
                row.with(|room| {
                    let new = unread_since(&room.recent, seen.get(&room.channel));
                    if active == Some(room.channel) {
                        changed |= unread.remove(&room.channel).is_some();
                    } else if new > 0 {
                        *unread.entry(room.channel).or_insert(0) += new;
                        changed = true;
                    }
                    if let Some(last) = room.recent.last() {
                        seen.insert(room.channel, (last.id.clone(), last.sent_at_ms));
                    }
                });
            }
            drop(seen);
            if changed {
                wall.unread.set(Rc::new(unread));
            }
        }
    });
    let _unread_effect = StoredValue::new_local(unread_effect);

    view! {
        column(
            class = "watch-wrap",
            on:pointer_move = poke,
            on:pointer_leave = move |_| strip_peek.set(false)
        ) {
            row(class = "watch-main") {
                column(class = "video-col") {
                    box(class = "wall-wrap", node_ref = wall_ref) {
                        column(class = "wall-grid", a11y:label = "Stream wall") {
                            if move || members.get().is_empty() {
                                text(class = "empty-row") {
                                    {move || if candidates.get().is_empty() {
                                        "No live channel to watch yet. Add a live channel in Manage."
                                    } else {
                                        "Nothing on the wall. Add a stream below."
                                    }}
                                }
                            }
                            // Keyed by the whole row: any change to it remounts its
                            // tiles, which binds their surface nodes again. A tile
                            // kept across a rebuild lost its node, and its video.
                            for row_ids in move || {
                                let list = members.get();
                                let cols = layout.get().cols.max(1);
                                list.chunks(cols).map(<[u64]>::to_vec).collect::<Vec<_>>()
                            }, key = |row_ids: &Vec<u64>| row_ids.clone() {
                                WallRow(
                                    ids = row_ids,
                                    state = row_state.clone(),
                                    view = row_view.clone(),
                                    layout = layout
                                )
                            }
                        }
                        box(class = "strip-hover-zone", on:pointer_enter = move |_| strip_peek.set(true)) {}
                        control(
                            class = "fs-btn",
                            tabindex = Focus::Sequential,
                            a11y:label = "Toggle fullscreen",
                            on:click = toggle_fs
                        ) {
                            vector(class = "icon fs-expand", prop:svg = ICON_FS_EXPAND)
                            vector(class = "icon fs-compress", prop:svg = ICON_FS_COMPRESS)
                        }
                        control(
                            class = "edge-btn edge-right",
                            tabindex = Focus::Sequential,
                            a11y:label = "Toggle chat",
                            on:click = toggle_chat
                        ) {
                            vector(class = "icon", prop:svg = ICON_CHAT)
                        }
                    }

                    row(class = "watch-controls") {
                        control(
                            class = "btn",
                            tabindex = Focus::Sequential,
                            a11y:role = Role::Button,
                            a11y:label = "Stop",
                            on:click = move |_| stop_player.run(())
                        ) {"Stop"}
                        control(
                            class = "btn",
                            tabindex = Focus::Sequential,
                            a11y:role = Role::Button,
                            a11y:label = "Go live",
                            on:click = move |_| seek_live.run(())
                        ) {"Go live"}
                        control(
                            class = "btn",
                            class:on = move || catch_up_state.get(),
                            tabindex = Focus::Sequential,
                            a11y:role = Role::Button,
                            a11y:label = "Catch up to live edge",
                            on:click = toggle_catch_up
                        ) {
                            text {{move || if catch_up_state.get() {
                                format!("Catch-up {:.2}×", catch_up_speed_state.get())
                            } else {
                                "Catch up".to_owned()
                            }}}
                        }
                        control(
                            class = "btn-ghost-dark",
                            tabindex = Focus::Sequential,
                            a11y:role = Role::Button,
                            a11y:label = "Back 30 seconds",
                            on:click = move |_| seek_rel.run(-30_000)
                        ) {"-30s"}
                        control(
                            class = "btn-ghost-dark",
                            tabindex = Focus::Sequential,
                            a11y:role = Role::Button,
                            a11y:label = "Forward 30 seconds",
                            on:click = move |_| seek_rel.run(30_000)
                        ) {"+30s"}
                        text(class = "watch-status") {{move || watch_status.get()}}
                    }

                    column(
                        class = "functional-strip",
                        on:pointer_enter = move |_| strip_peek.set(true),
                        on:pointer_leave = move |_| strip_peek.set(false)
                    ) {
                        row(class = "strip-row") {
                            box(class = "strip-label") {
                                text(class = "strip-label__text") {"Sync groups"}
                            }
                            row(class = "groups-row") {
                                if move || groups_sig.get().is_empty() {
                                    text(class = "groups-empty") {
                                        "No groups yet. Select streams below, then press Sync as group."
                                    }
                                }
                                for group in move || groups_sig.get(), key = |group: &SyncGroup| {
                                    (group.id, group.synced, group.syncing.is_some(), group.members.clone())
                                } {
                                    GroupChip(
                                        group = group,
                                        state = group_state.clone(),
                                        view = group_view.clone()
                                    )
                                }
                            }
                        }
                        row(class = "strip-row") {
                            box(class = "rowb-status") {
                                text(class = "rowb-status__text") {{move || last_action_sig.get()}}
                            }
                            row(class = "wall-chips") {
                                for id in move || members.get(), key = |id: &u64| *id {
                                    WallChip(
                                        id = id,
                                        state = chip_state.clone(),
                                        view = chip_view.clone()
                                    )
                                }
                            }
                            spacer()
                            control(
                                class = "btn-sync",
                                class:disabled = move || sync_disabled.get(),
                                tabindex = Focus::Sequential,
                                on:click = commit
                            ) {
                                text {{move || sync_label.get()}}
                            }
                            control(
                                class = "btn-ghost-dark",
                                tabindex = Focus::Sequential,
                                on:click = clear_selection
                            ) {"Clear"}
                        }
                        if move || syncing_any.get() {
                            box(class = "sync-progress") {
                                box(class = "sync-progress__i") {}
                            }
                        }
                        row(class = "candidate-strip") {
                            text(
                                class = "cand-label",
                                class:full = move || full.get()
                            ) {
                                {move || if full.get() { "Wall full. 9 streams max." } else { "Add to wall" }}
                            }
                            row(class = "cand-scroll") {
                                for id in move || candidates.get(), key = |id: &u64| *id {
                                    CandidateCard(
                                        id = id,
                                        state = cand_state.clone(),
                                        view = cand_view.clone()
                                    )
                                }
                            }
                        }
                    }
                }

                column(class = "chat-dock", a11y:label = "Chat") {
                    column(class = "chat-head") {
                        text(class = "chat-title") {"Chat"}
                        row(class = "chat-pills") {
                            for item in move || members.get().into_iter().enumerate().collect::<Vec<_>>(), key = |item: &(usize, u64)| *item {
                                ChatPill(
                                    id = item.1,
                                    index = item.0,
                                    state = pill_state.clone(),
                                    view = pill_view.clone(),
                                    active = active_chat
                                )
                            }
                        }
                    }
                    row(class = "points-bar") {
                        if move || balance.get().is_none() {
                            text(class = "pb-guest") {"Points are not tracked yet."}
                        }
                        if move || balance.get().is_some() {
                            image(
                                class = "pb-icon",
                                class:hidden = move || points_icon.get().is_none(),
                                src = move || points_icon.get()
                            )
                            text(class = "pb-balance") {{move || balance_label.get().unwrap_or_default()}}
                        }
                        if move || active_streak.get().is_some() {
                            text(class = "pb-streak") {{move || format!("🔥 {}", active_streak.get().unwrap_or_default())}}
                        }
                        if move || balance.get().is_some() {
                            text(class = "pb-earning") {
                                {move || if active_points.get().is_some_and(|points| points.credited) { "Earning" } else { "Not earning" }}
                            }
                        }
                        if move || claimable.get().is_some() {
                            control(
                                class = "btn",
                                tabindex = Focus::Sequential,
                                on:click = {
                                    let claim_points = Rc::clone(&claim_points);
                                    move |_| claim_points()
                                }
                            ) {"Claim bonus"}
                        }
                    }
                    ChatDockBody(
                        state = dock_state,
                        view = dock_view,
                        active = active_chat
                    )
                }
            }
        }
    }
}

#[component]
#[allow(clippy::needless_pass_by_value, clippy::redundant_clone)]
fn WallRow(
    ids: Vec<u64>,
    state: UiState,
    view: ViewState,
    layout: Signal<WallLayout, LocalStorage>,
) -> impl IntoView {
    view! {
        row(class = "wall-row") {
            for id in move || ids.clone(), key = |id: &u64| *id {
                WallTile(
                    id = id,
                    state = state.clone(),
                    view = view.clone(),
                    layout = layout
                )
            }
        }
    }
}

#[component]
#[allow(
    clippy::needless_pass_by_value,
    clippy::redundant_clone,
    clippy::too_many_lines
)]
fn WallTile(
    id: u64,
    state: UiState,
    view: ViewState,
    layout: Signal<WallLayout, LocalStorage>,
) -> impl IntoView {
    let channels = state.channels;
    let wall = view.wall.clone();
    let display_name = name_signal(channels, id);
    let initials_sig = Signal::derive_local(move || initials(&display_name.get()));
    let hue = hue_signal(channels, id);
    let watching_sig = view.watching;
    let playing =
        Signal::derive_local(move || watching_sig.get().is_some_and(|key| key.channel == id));
    // Every tile binds its own surface handle from the wall registry;
    // the tick publishes each tile's bounds for the renderer's
    // per-tile video passes.
    let surface_ref = wall.surface_for(id);
    let background = Signal::derive_local(move || {
        if playing.get() {
            // The decoded frame composites underneath this box; paint
            // nothing (see `.wall-video.playing` for the bg color).
            "none".to_owned()
        } else {
            tile_gradient(hue.get())
        }
    });
    let edge_color = Signal::derive_local(move || {
        find_channel(channels, id).map_or_else(
            || format!("oklch(0.592 0.156 {:.1})", hue.get()),
            |row| row.with(|channel| chat_css_color(channel.chat_color)),
        )
    });
    let group_color = group_color_signal(wall.groups, id);
    let start_watch = view.start_watch;
    let promote = {
        move |_: &mut EventCx<'_, events::Click>| {
            // Promotes this tile to anchor (focused; every wall strip
            // keeps its own mixer routing and transport).
            start_watch.run(id);
        }
    };

    view! {
        column(
            class = "wall-tile",
            class:playing = move || playing.get(),
            style:width = move || Some(format!("{:.0}px", layout.get().tile_w)),
            style:height = move || Some(format!("{:.0}px", layout.get().tile_h + 1.0))
        ) {
            control(
                class = "wall-body",
                tabindex = Focus::Sequential,
                a11y:label = move || format!("Make {} the anchor", display_name.get()),
                on:click = promote
            ) {
                box(
                    class = "wall-video",
                    class:playing = move || playing.get(),
                    node_ref = surface_ref,
                    style:background-image = move || Some(background.get())
                ) {
                    if move || !playing.get() {
                        text(class = "pic-initials") {{move || initials_sig.get()}}
                    }
                }
            }
            if move || group_color.get().is_some() {
                row(class = "tile-underline") {
                    box(
                        class = "tile-bar",
                        style:width = move || Some("14px".to_owned()),
                        style:background-color = move || group_color.get()
                    ) {}
                    box(
                        class = "tile-bar tile-bar--rest",
                        style:background-color = move || Some(edge_color.get())
                    ) {}
                }
            } else {
                box(
                    class = "tile-underline",
                    style:background-color = move || Some(edge_color.get())
                ) {}
            }
        }
    }
}

#[component]
#[allow(
    clippy::needless_pass_by_value,
    clippy::redundant_clone,
    clippy::too_many_lines
)]
fn GroupChip(group: SyncGroup, state: UiState, view: ViewState) -> impl IntoView {
    let wall = view.wall.clone();
    let channels = state.channels;
    let id = group.id;
    let editing_sig = wall.editing;
    let color = GROUP_COLORS[group.color_index % GROUP_COLORS.len()].to_owned();
    let editing = Signal::derive_local(move || editing_sig.get() == Some(id));
    let names = Signal::derive_local({
        let members = group.members.clone();
        move || {
            let list = channels.get();
            members
                .iter()
                .map(|member| display_name_for(&list, *member))
                .collect::<Vec<_>>()
                .join(" + ")
        }
    });
    let syncing = group.syncing.is_some();
    let synced = group.synced;
    let status_text = if syncing {
        "Listening."
    } else if synced {
        "Synced"
    } else {
        "Not synced"
    };
    let sync_label = if syncing {
        "Listening."
    } else if synced {
        "Unsync"
    } else {
        "Sync"
    };
    let load = {
        let wall = wall.clone();
        move |_: &mut EventCx<'_, events::Click>| {
            let list = channels.get_untracked();
            wall.load_group(&list, id);
        }
    };
    let sync_click = {
        let wall = wall.clone();
        let timers = Timers::current();
        move |_: &mut EventCx<'_, events::Click>| {
            if syncing {
                return;
            }
            if synced {
                wall.unsync_group(id);
            } else {
                begin_listening(&wall, channels, id, timers.clone());
            }
        }
    };
    let delete_click = {
        let wall = wall.clone();
        move |_: &mut EventCx<'_, events::Click>| wall.delete_group(id)
    };

    view! {
        row(class = "group-chip-unit") {
            control(
                class = "group-chip",
                class:editing = move || editing.get(),
                tabindex = Focus::Sequential,
                var:--gcolor = Some(color.clone()),
                on:click = load
            ) {
                box(class = "group-bar", style:background-color = Some(color.clone())) {}
                text(class = "group-names") {{move || names.get()}}
                text(class = "group-status", class:synced = move || synced) {{status_text}}
            }
            control(
                class = "group-sync-btn",
                class:disabled = move || syncing,
                tabindex = Focus::Sequential,
                on:click = sync_click
            ) {
                text {{sync_label}}
            }
            control(
                class = "group-del",
                tabindex = Focus::Sequential,
                a11y:label = "Delete group",
                on:click = delete_click
            ) {
                text {"×"}
            }
        }
    }
}

#[component]
#[allow(
    clippy::needless_pass_by_value,
    clippy::redundant_clone,
    clippy::too_many_lines
)]
fn WallChip(id: u64, state: UiState, view: ViewState) -> impl IntoView {
    let wall = view.wall.clone();
    let channels = state.channels;
    let group_sel_sig = wall.group_sel;
    let muted_sig = wall.muted;
    let solo_sig = wall.solo;
    let display_name = name_signal(channels, id);
    let hue = hue_signal(channels, id);
    let swatch = Signal::derive_local(move || format!("oklch(0.592 0.156 {:.1})", hue.get()));
    let selected = Signal::derive_local(move || group_sel_sig.get().contains(&id));
    let group_color = group_color_signal(wall.groups, id);
    let muted = Signal::derive_local(move || muted_sig.get().get(&id).copied().unwrap_or(false));
    let soloed = Signal::derive_local(move || solo_sig.get().get(&id).copied().unwrap_or(false));
    let toggle_select = {
        let wall = wall.clone();
        move |_: &mut EventCx<'_, events::Click>| wall.toggle_select(id)
    };
    let toggle_mute = {
        let wall = wall.clone();
        move |_: &mut EventCx<'_, events::Click>| wall.toggle_mute(id)
    };
    let toggle_solo = {
        let wall = wall.clone();
        move |_: &mut EventCx<'_, events::Click>| wall.toggle_solo(id)
    };
    let gain = RwSignal::new_local(f64::from(wall.gain_for(id)));
    let pan = RwSignal::new_local(f64::from(wall.pan_for(id)));
    let gain_change = {
        let wall = wall.clone();
        UnsyncCallback::new(move |value: f64| wall.set_gain(id, value as f32))
    };
    let pan_change = {
        let wall = wall.clone();
        UnsyncCallback::new(move |value: f64| wall.set_pan(id, value as f32))
    };
    let remove = {
        let wall = wall.clone();
        move |_: &mut EventCx<'_, events::Click>| {
            let list = channels.get_untracked();
            wall.remove(&list, id);
        }
    };

    view! {
        column(class = "wall-chip-unit") {
            row(class = "wall-chip-top") {
            control(
                class = "wall-chip",
                class:selected = move || selected.get(),
                tabindex = Focus::Sequential,
                a11y:label = move || format!("Select {} for grouping", display_name.get()),
                on:click = toggle_select
            ) {
                box(class = "wall-swatch", style:background-color = move || Some(swatch.get())) {}
                text(class = "wall-chip-name") {{move || display_name.get()}}
                text(class = "wall-chip-check") {{move || if selected.get() { "✓" } else { "" }}}
                if move || group_color.get().is_some() {
                    box(
                        class = "wall-chip-gdot",
                        style:background-color = move || group_color.get()
                    ) {}
                }
            }
            control(
                class = "wall-solo",
                class:is-solo = move || soloed.get(),
                tabindex = Focus::Sequential,
                a11y:label = move || if soloed.get() { "Unsolo" } else { "Solo" },
                on:click = toggle_solo
            ) {
                text {"S"}
            }
            control(
                class = "wall-mute",
                class:is-muted = move || muted.get(),
                tabindex = Focus::Sequential,
                a11y:label = move || if muted.get() { "Unmute" } else { "Mute" },
                on:click = toggle_mute
            ) {
                if move || muted.get() {
                    vector(class = "icon", prop:svg = ICON_SPEAKER_MUTED)
                } else {
                    vector(class = "icon", prop:svg = ICON_SPEAKER)
                }
            }
            control(
                class = "wall-chip-remove",
                tabindex = Focus::Sequential,
                a11y:label = move || format!("Remove {} from wall", display_name.get()),
                on:click = remove
            ) {
                text {"×"}
            }
            }
            row(class = "wall-mix") {
                text(class = "wall-mix-label") {"G"}
                Slider(
                    value = gain,
                    min = 0.0,
                    max = 1.5,
                    step = 0.05,
                    label = "Gain",
                    on_change = gain_change,
                    class = "wall-fader",
                    style:width = "68px"
                )
                text(class = "wall-mix-label") {"P"}
                Slider(
                    value = pan,
                    min = -1.0,
                    max = 1.0,
                    step = 0.05,
                    label = "Pan",
                    on_change = pan_change,
                    class = "wall-fader",
                    style:width = "68px"
                )
            }
        }
    }
}

#[component]
#[allow(
    clippy::needless_pass_by_value,
    clippy::redundant_clone,
    clippy::too_many_lines
)]
fn CandidateCard(id: u64, state: UiState, view: ViewState) -> impl IntoView {
    let wall = view.wall.clone();
    let start_watch = view.start_watch;
    let channels = state.channels;
    let anchor_sig = wall.anchor;
    let selected_sig = wall.selected;
    let full = Signal::derive_local(move || {
        let list = channels.get();
        compute_wall_members(&list, anchor_sig.get(), &selected_sig.get()).len() >= WALL_CAP
    });
    let display_name = name_signal(channels, id);
    let initials_sig = Signal::derive_local(move || initials(&display_name.get()));
    let hue = hue_signal(channels, id);
    let background = Signal::derive_local(move || tile_gradient(hue.get()));
    let underline = Signal::derive_local(move || format!("oklch(0.592 0.156 {:.1})", hue.get()));
    let viewers = Signal::derive_local(move || {
        find_channel(channels, id).and_then(|row| row.with(|channel| channel.viewers))
    });
    let add: Rc<dyn Fn()> = Rc::new(move || {
        let list = channels.get_untracked();
        if wall.members(&list).is_empty() {
            // The first stream on an empty wall becomes the anchor and starts
            // playing.
            start_watch.run(id);
        } else {
            wall.add(&list, id);
        }
    });
    let add_video = {
        let add = Rc::clone(&add);
        move |_: &mut EventCx<'_, events::Click>| add()
    };
    let add_button = move |_: &mut EventCx<'_, events::Click>| add();

    view! {
        column(class = "cand") {
            control(
                class = "cand-video",
                class:disabled = move || full.get(),
                tabindex = Focus::Sequential,
                a11y:label = move || format!("Add {} to wall", display_name.get()),
                style:background-image = move || Some(background.get()),
                on:click = add_video
            ) {
                text(class = "pic-initials") {{move || initials_sig.get()}}
            }
            box(
                class = "cand-underline",
                style:background-color = move || Some(underline.get())
            ) {}
            row(class = "cand-name-line") {
                text(class = "cand-name") {{move || display_name.get()}}
                if move || viewers.get().is_some() {
                    text(class = "cand-meta") {
                        {move || viewers.get().map_or_else(String::new, |count| format!("· {}", format_count(count)))}
                    }
                }
            }
            control(
                class = "cand-add",
                class:disabled = move || full.get(),
                tabindex = Focus::Sequential,
                on:click = add_button
            ) {
                text {"+ Add"}
            }
        }
    }
}

#[component]
#[allow(
    clippy::needless_pass_by_value,
    clippy::redundant_clone,
    clippy::too_many_lines
)]
fn ChatPill(
    id: u64,
    index: usize,
    state: UiState,
    view: ViewState,
    active: Signal<Option<u64>, LocalStorage>,
) -> impl IntoView {
    let wall = view.wall.clone();
    let channels = state.channels;
    let display_name = name_signal(channels, id);
    let hue = hue_signal(channels, id);
    let pill_color = Signal::derive_local(move || format!("oklch(0.634 0.156 {:.1})", hue.get()));
    let unread = Signal::derive_local({
        let wall = wall.clone();
        move || wall.unread.get().get(&id).copied().unwrap_or(0)
    });
    let choose = {
        let wall = wall.clone();
        move |_: &mut EventCx<'_, events::Click>| wall.active_chat.set(Some(id))
    };
    let number = index + 1;

    view! {
        control(
            class = "chat-pill",
            class:active = move || active.get() == Some(id),
            tabindex = Focus::Sequential,
            a11y:label = move || format!("Chat {}", display_name.get()),
            on:click = choose
        ) {
            box(
                class = "pill-num",
                style:background-color = move || Some(pill_color.get())
            ) {
                text {{number.to_string()}}
            }
            text(class = "chat-pill__name") {{move || display_name.get()}}
            if move || unread.get() > 0 {
                box(class = "unread-dot") {
                    text {{move || unread.get().to_string()}}
                }
            }
        }
    }
}

/// A content fingerprint for one message: its text and segment shapes.
/// A deleted flag flip or an emote-image landing (text segment becoming an
/// image segment) changes it, which recreates the keyed row.
fn msg_fingerprint(msg: &ChatMessageView) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    let mut mix = |bytes: &[u8]| {
        for &byte in bytes {
            hash ^= u64::from(byte);
            hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        }
    };
    mix(msg.text.as_bytes());
    mix(&[u8::from(msg.deleted)]);
    for badge in &msg.sender.badges {
        mix(&badge.image.unwrap_or(0).to_le_bytes());
    }
    if let Some(style) = &msg.sender.seven_tv {
        mix(&style.badge.unwrap_or(0).to_le_bytes());
        mix(style.paint.as_deref().unwrap_or_default().as_bytes());
        mix(&style.image.unwrap_or(0).to_le_bytes());
    }
    for segment in &msg.segments {
        match segment {
            ChatSegment::Text(text) => {
                mix(b"t");
                mix(text.as_bytes());
            }
            ChatSegment::Emote {
                picture,
                zero_width,
            } => {
                mix(b"e");
                mix(&picture.image.to_le_bytes());
                mix(picture.code.as_bytes());
                mix(&[u8::from(*zero_width)]);
            }
            ChatSegment::Modifier {
                code,
                effects,
                picture,
                before,
            } => {
                mix(b"x");
                mix(&[u8::from(*before)]);
                mix(code.as_bytes());
                mix(&effects.to_le_bytes());
                mix(&picture
                    .as_ref()
                    .map_or(0, |picture| picture.image)
                    .to_le_bytes());
            }
            ChatSegment::Cheer { picture, bits } => {
                mix(b"c");
                mix(&picture.image.to_le_bytes());
                mix(&bits.to_le_bytes());
            }
            ChatSegment::Mention { login, .. } => {
                mix(b"m");
                mix(login.as_bytes());
            }
            ChatSegment::Link { host } => {
                mix(b"l");
                mix(host.as_bytes());
            }
        }
    }
    hash
}

/// What a badge reads as until its picture arrives, or `None` for a set that
/// shows nothing until then.
fn badge_chip(set: &str) -> Option<&'static str> {
    match set {
        "broadcaster" => Some("BC"),
        "moderator" => Some("MOD"),
        "vip" => Some("VIP"),
        "subscriber" => Some("SUB"),
        "founder" => Some("FND"),
        "premium" => Some("PRM"),
        "partner" => Some("PTR"),
        "bits" => Some("BITS"),
        "turbo" => Some("TURBO"),
        "bot-badge" => Some("BOT"),
        _ => None,
    }
}

/// Truncates to `n` chars with an ellipsis.
fn truncate(text: &str, n: usize) -> String {
    if text.chars().count() <= n {
        text.to_owned()
    } else {
        let mut out: String = text.chars().take(n).collect();
        out.push('…');
        out
    }
}

/// The class that marks a row out, or none.
fn highlight_class(msg: &ChatMessageView, account_login: Option<&str>) -> &'static str {
    let mentioned = account_login.is_some_and(|login| {
        !login.is_empty()
            && !msg.sender.login.eq_ignore_ascii_case(login)
            && (msg
                .text
                .split(|c: char| !c.is_alphanumeric() && c != '_')
                .any(|word| word.eq_ignore_ascii_case(login))
                || msg
                    .reply
                    .as_ref()
                    .is_some_and(|reply| reply.sender_login.eq_ignore_ascii_case(login)))
    });
    if mentioned {
        return "hl-mention";
    }
    match msg.kind {
        ChatKind::Announcement { .. } => "hl-announcement",
        ChatKind::Notice(_) if msg.sender.id != 0 => "hl-event",
        ChatKind::Redemption { .. } | ChatKind::Highlighted => "hl-points",
        _ if msg.first_msg => "hl-first",
        _ => "",
    }
}

/// Builds the render items for a room's ring: thread/highlight/pin facts
/// computed once per rebuild of the list.
fn chat_row_items(
    room: &ChatRoomView,
    account_login: Option<&str>,
    account_id: Option<u64>,
) -> Vec<ChatRowItem> {
    let can_pin_room = room.own_mod || account_id == Some(room.channel);
    let pinned_id = room.pinned.as_ref().map(|pinned| pinned.message.id.clone());
    let answered: HashSet<&str> = room
        .recent
        .iter()
        .filter_map(|msg| msg.reply.as_ref())
        .flat_map(|reply| {
            std::iter::once(reply.parent_id.as_str()).chain(reply.thread_root_id.as_deref())
        })
        .collect();
    room.recent
        .iter()
        .map(|msg| {
            let local = msg.id.starts_with("local:");
            let can_pin = can_pin_room && !local && !msg.deleted;
            let is_pinned = pinned_id.as_deref() == Some(msg.id.as_str());
            let has_thread = msg.reply.is_some() || answered.contains(msg.id.as_str());
            let highlight = highlight_class(msg, account_login);
            ChatRowItem {
                key: (
                    msg.id.clone(),
                    msg_fingerprint(msg),
                    has_thread,
                    can_pin,
                    highlight,
                    is_pinned,
                ),
                msg: msg.clone(),
                has_thread,
                can_pin,
                is_pinned,
                highlight,
            }
        })
        .collect()
}

/// The room the dock shows. Read through [`ActiveRoom::with`]: a room carries
/// its last 200 messages, too much to copy for every binding that wants one
/// field.
#[derive(Clone, Copy)]
struct ActiveRoom {
    rooms: RwSignal<Rc<Vec<RwSignal<ChatRoomView, LocalStorage>>>, LocalStorage>,
    active: Signal<Option<u64>, LocalStorage>,
}

impl ActiveRoom {
    /// Reads the room and subscribes to it, or `None` while there is none.
    fn with<T>(self, read: impl FnOnce(&ChatRoomView) -> T) -> Option<T> {
        let id = self.active.get()?;
        let row = self
            .rooms
            .get()
            .iter()
            .find(|row| row.with_untracked(|room| room.channel == id))
            .copied()?;
        Some(row.with(read))
    }

    /// [`ActiveRoom::with`] for an event handler, which subscribes to nothing.
    fn with_untracked<T>(self, read: impl FnOnce(&ChatRoomView) -> T) -> Option<T> {
        let id = self.active.get_untracked()?;
        let row = self
            .rooms
            .get_untracked()
            .iter()
            .find(|row| row.with_untracked(|room| room.channel == id))
            .copied()?;
        Some(row.with_untracked(read))
    }
}

/// `part` of `total` in whole percent.
fn percent(part: u64, total: u64) -> u32 {
    part.checked_mul(100)
        .and_then(|scaled| scaled.checked_div(total))
        .and_then(|percent| u32::try_from(percent).ok())
        .unwrap_or(0)
}

#[component]
#[allow(clippy::needless_pass_by_value, clippy::redundant_clone)]
fn ChatDockBody(
    state: UiState,
    view: ViewState,
    active: Signal<Option<u64>, LocalStorage>,
) -> impl IntoView {
    let wall = view.wall.clone();
    let intents = Rc::clone(&view.intents);
    let room = ActiveRoom {
        rooms: state.chat_rooms,
        active,
    };
    let account_id = Signal::derive_local({
        let auth = state.auth;
        move || auth.with(|auth| auth.account.as_ref().map(|account| account.user_id))
    });
    let account_login = Signal::derive_local({
        let auth = state.auth;
        move || auth.with(|auth| auth.account.as_ref().map(|account| account.login.clone()))
    });
    let show_ts = Signal::derive_local({
        let settings = state.settings;
        move || settings.with(|settings| settings.chat.show_timestamps)
    });
    let images = state.emotes.paths;
    let chat_edit = Signal::derive_local({
        let auth = state.auth;
        move || auth.with(|auth| auth.chat_edit)
    });
    let needs_chat_login = Signal::derive_local({
        let auth = state.auth;
        move || auth.with(|auth| auth.account.is_some() && !auth.chat_edit)
    });
    let now = view.now;
    let own_ban = Signal::derive_local(move || {
        room.with(|room| room.own_ban)
            .flatten()
            .filter(|ban| match ban {
                OwnBan::Banned => true,
                OwnBan::Timeout { until_ms } => *until_ms > now.get(),
            })
    });
    let composer_disabled = Signal::derive_local(move || {
        room.with(|room| room.status != ChatRoomStatus::Joined)
            .unwrap_or(true)
            || !chat_edit.get()
            || own_ban.get().is_some()
    });
    let send_chat: Rc<dyn Fn()> = {
        let wall = wall.clone();
        let intents = Rc::clone(&intents);
        let state = state.clone();
        Rc::new(move || {
            let Some(channel) = active.get_untracked() else {
                return;
            };
            let draft = wall.chat_draft.get_untracked();
            let text = draft.trim();
            if text.is_empty() || composer_disabled.get_untracked() {
                return;
            }
            let reply = wall.reply_draft.get_untracked();
            state.clear_chat_notice(channel);
            intents.send(Request::ChatSend {
                channel,
                text: text.to_owned(),
                reply_to: reply.as_ref().map(|reply| reply.parent_id.clone()),
            });
            *wall.sent_chat.borrow_mut() = Some(SentChat {
                channel,
                text: text.to_owned(),
                reply,
                at: std::time::Instant::now(),
            });
            wall.chat_draft.set(String::new());
            wall.reply_draft.set(None);
        })
    };
    // A refused message goes back into the composer, unless something else is
    // being written there by now.
    let refused_effect = RenderEffect::new({
        let wall = wall.clone();
        let notices = state.chat_notices;
        move |_previous: Option<()>| {
            let notices = notices.get();
            let mut sent = wall.sent_chat.borrow_mut();
            if !sent
                .as_ref()
                .is_some_and(|sent| notices.contains_key(&sent.channel))
            {
                return;
            }
            // Any chat action raises a notice, so this one may be about
            // something else.
            if let Some(sent) = sent.take()
                && sent.at.elapsed() < CHAT_ANSWER
                && active.get_untracked() == Some(sent.channel)
                && wall.chat_draft.with_untracked(String::is_empty)
            {
                wall.chat_draft.set(sent.text);
                wall.reply_draft.set(sent.reply);
            }
        }
    });
    let _refused_effect = StoredValue::new_local(refused_effect);
    // A reply, an open thread and a chosen outcome each name something in one
    // room.
    let room_effect = RenderEffect::new({
        let wall = wall.clone();
        move |_previous: Option<()>| {
            let active = active.get();
            if wall.dock_room.replace(active) != active {
                wall.reply_draft.set(None);
                wall.open_thread.set(None);
                wall.bet_outcome.set(None);
            }
        }
    });
    let _room_effect = StoredValue::new_local(room_effect);
    let status = Signal::derive_local(move || room.with(|room| room.status.clone()));
    let placeholder = Signal::derive_local(move || {
        match own_ban.get() {
            Some(OwnBan::Banned) => return "You are banned from this chat".to_owned(),
            Some(OwnBan::Timeout { until_ms }) => {
                return format!("Timed out for {}", countdown(until_ms, now.get()));
            }
            None => {}
        }
        match status.get() {
            Some(ChatRoomStatus::Joined) if !chat_edit.get() => "Log in again to send chat",
            Some(ChatRoomStatus::Joined) | None => "Send a message",
            Some(ChatRoomStatus::Joining) => "Joining chat…",
            Some(ChatRoomStatus::Failed(_)) => "Chat unavailable",
            Some(ChatRoomStatus::SignedOut) => "Sign in to chat",
        }
        .to_owned()
    });
    let notice = Signal::derive_local({
        let notices = state.chat_notices;
        move || {
            let id = active.get()?;
            notices.get().get(&id).cloned()
        }
    });
    let reply_draft_sig = wall.reply_draft;
    let poll_sig = Signal::derive_local(move || room.with(|room| room.poll.clone()).flatten());
    let poll_choice_ids = Signal::derive_local({
        move || {
            poll_sig.get().map_or_else(Vec::new, |poll| {
                poll.choices
                    .iter()
                    .map(|choice| choice.id.clone())
                    .collect()
            })
        }
    });
    let pin_state = state.clone();
    let pin_view = view.clone();
    let pred_state = state.clone();
    let pred_view = view.clone();
    let thread_state = state.clone();
    let thread_view = view.clone();
    let list_state = state.clone();
    let list_view = view.clone();

    view! {
        column(class = "chat-body") {
            ChatPinCard(state = pin_state, view = pin_view, room = room, account_id = account_id)
            ChatPredictionCard(state = pred_state, view = pred_view, room = room)
            ChatEventCards(room = room, now = now)
            if move || poll_sig.get().is_some() {
                column(class = "chat-card chat-poll") {
                    row(class = "card-head") {
                        text(class = "card-title") {{move || poll_sig.get().map_or_else(String::new, |poll| poll.title)}}
                        spacer()
                        text(class = "card-status") {{move || poll_sig.get().map_or_else(String::new, |poll| poll.status)}}
                    }
                    for choice_id in move || poll_choice_ids.get(), key = |id: &String| id.clone() {
                        ChatPollRow(poll = poll_sig, choice_id = choice_id.clone())
                    }
                }
            }
            if move || wall.open_thread.get().is_some() {
                ChatThreadPanel(
                    state = thread_state.clone(),
                    view = thread_view.clone(),
                    room = room,
                    account_id = account_id,
                    account_login = account_login,
                    show_ts = show_ts
                )
            }
            ScrollArea(class = "chat-messages") {
                column(class = "chat-msg-list") {
                    { follow_newest(room) }
                    if move || status.get().is_none() {
                        text(class = "chat-empty") {"Open a stream on the wall to join its chat."}
                    }
                    if move || status.get() == Some(ChatRoomStatus::SignedOut) {
                        text(class = "chat-empty") {"Sign in to read and send chat."}
                    }
                    if move || matches!(status.get(), Some(ChatRoomStatus::Failed(_))) {
                        text(class = "chat-empty") {{move || match status.get() {
                            Some(ChatRoomStatus::Failed(reason)) => format!("Chat unavailable: {reason}"),
                            _ => String::new(),
                        }}}
                    }
                    if move || room.with(|room| {
                        room.recent.is_empty() && room.status == ChatRoomStatus::Joined
                    }) == Some(true) {
                        text(class = "chat-empty") {"No messages yet. Say hello."}
                    }
                    for item in move || {
                        let login = account_login.get();
                        let id = account_id.get();
                        room.with(|room| chat_row_items(room, login.as_deref(), id)).unwrap_or_default()
                    }, key = |item: &ChatRowItem| item.key.clone() {
                        ChatMessageRow(
                            state = list_state.clone(),
                            view = list_view.clone(),
                            item = item.clone(),
                            images = images,
                            show_ts = show_ts
                        )
                    }
                }
            }
            if move || reply_draft_sig.get().is_some() {
                row(class = "chat-reply-strip") {
                    text(class = "chat-reply-label") {{move || reply_draft_sig.get().map_or_else(String::new, |draft| {
                        format!("Replying to {}: {}", draft.sender_display_name, truncate(&draft.body, 48))
                    })}}
                    control(
                        class = "chat-reply-clear",
                        tabindex = Focus::Sequential,
                        a11y:label = "Cancel reply",
                        on:click = move |_| reply_draft_sig.set(None)
                    ) {"Clear"}
                }
            }
            if move || needs_chat_login.get() {
                text(class = "composer-notice") {"Chat sending needs a fresh sign-in (chat:edit)."}
            }
            if move || notice.get().is_some() {
                text(class = "composer-notice") {{move || notice.get().unwrap_or_default()}}
            }
            row(class = "chat-input-row") {
                Input(
                    value = wall.chat_draft,
                    placeholder = placeholder,
                    disabled = composer_disabled,
                    class = "chat-input",
                    on:key_down = {
                        let send_chat = Rc::clone(&send_chat);
                        move |ev| on_enter(ev, || send_chat())
                    }
                )
                control(
                    class = "chat-send",
                    class:disabled = composer_disabled,
                    tabindex = Focus::Sequential,
                    a11y:label = "Send",
                    on:click = move |_| send_chat()
                ) {"Send"}
            }
        }
    }
}

#[component]
#[allow(clippy::needless_pass_by_value, clippy::redundant_clone)]
fn ChatPinCard(
    state: UiState,
    view: ViewState,
    room: ActiveRoom,
    account_id: Signal<Option<u64>, LocalStorage>,
) -> impl IntoView {
    let hidden_pin = view.wall.hidden_pin;
    // Keyed by what the message shows: the body draws its pieces once.
    let shown = move || {
        room.with(|room| {
            room.pinned
                .as_ref()
                .filter(|pinned| {
                    hidden_pin.with(|hidden| hidden.as_deref() != Some(&*pinned.message.id))
                })
                .map(|pinned| (pinned.message.id.clone(), msg_fingerprint(&pinned.message)))
        })
        .flatten()
        .into_iter()
        .collect::<Vec<_>>()
    };

    view! {
        for _pin in shown, key = |pin: &(String, u64)| pin.clone() {
            ChatPinCardBody(state = state.clone(), view = view.clone(), room = room, account_id = account_id)
        }
    }
}

#[component]
#[allow(clippy::needless_pass_by_value, clippy::redundant_clone)]
fn ChatPinCardBody(
    state: UiState,
    view: ViewState,
    room: ActiveRoom,
    account_id: Signal<Option<u64>, LocalStorage>,
) -> impl IntoView {
    let hidden_pin = view.wall.hidden_pin;
    let intents = Rc::clone(&view.intents);
    let pinned = Signal::derive_local(move || room.with(|room| room.pinned.clone()).flatten());
    let can_pin = Signal::derive_local(move || {
        let account = account_id.get();
        room.with(|room| room.own_mod || account == Some(room.channel)) == Some(true)
    });
    let segments = Signal::derive_local({
        move || {
            pinned
                .get()
                .map_or_else(Vec::new, |pinned| pinned.message.segments)
        }
    });
    let images = state.emotes.paths;
    view! {
        column(class = "chat-pin-card") {
            row(class = "pin-head") {
                text(class = "pin-label") {"Pinned"}
                text(class = "pin-by") {{move || pinned.get().map_or_else(String::new, |pinned| {
                    format!("by {}", pinned.pinned_by_display_name)
                })}}
                spacer()
                if move || can_pin.get() {
                    control(
                        class = "card-btn",
                        tabindex = Focus::Sequential,
                        a11y:label = "Unpin",
                        on:click = {
                            let intents = Rc::clone(&intents);
                            move |_| {
                                if let Some(channel) = room.with_untracked(|room| room.channel) {
                                    intents.send(Request::ChatUnpin { channel });
                                }
                            }
                        }
                    ) {"Unpin"}
                    control(
                        class = "card-btn",
                        tabindex = Focus::Sequential,
                        a11y:label = "Pin for 15 minutes",
                        on:click = {
                            let intents = Rc::clone(&intents);
                            move |_| {
                                if let Some(channel) = room.with_untracked(|room| room.channel) {
                                    intents.send(Request::ChatPinSetDuration {
                                        channel,
                                        duration_secs: Some(900),
                                    });
                                }
                            }
                        }
                    ) {"15m"}
                }
                control(
                    class = "card-btn",
                    tabindex = Focus::Sequential,
                    a11y:label = "Hide pinned message",
                    on:click = move |_| hidden_pin.set(pinned.get_untracked().map(|pinned| pinned.message.id))
                ) {"Hide"}
            }
            row(class = "pin-body") {
                text(class = "pin-sender") {{move || pinned.get().map_or_else(String::new, |pinned| {
                    pinned.message.sender.display_name.clone()
                })}}
                ChatSegments(segments = segments, images = images)
            }
            if move || pinned.get().is_some_and(|pinned| pinned.ends_at_ms.is_some()) {
                text(class = "pin-expiry") {{move || pinned.get().and_then(|pinned| pinned.ends_at_ms).map_or_else(String::new, |ends| {
                    format!("until {}", crate::format::clock(ends))
                })}}
            }
        }
    }
}

#[component]
#[allow(clippy::needless_pass_by_value, clippy::redundant_clone)]
fn ChatPredictionCard(state: UiState, view: ViewState, room: ActiveRoom) -> impl IntoView {
    let prediction =
        Signal::derive_local(move || room.with(|room| room.prediction.clone()).flatten());
    let signed_in = Signal::derive_local({
        let auth = state.auth;
        move || auth.with(|auth| auth.account.is_some())
    });
    let body_state = state.clone();
    let body_view = view.clone();

    view! {
        if move || prediction.get().is_some() {
            ChatPredictionCardBody(
                state = body_state.clone(),
                view = body_view.clone(),
                room = room,
                signed_in = signed_in
            )
        }
    }
}

#[component]
#[allow(clippy::needless_pass_by_value, clippy::redundant_clone)]
fn ChatPredictionCardBody(
    state: UiState,
    view: ViewState,
    room: ActiveRoom,
    signed_in: Signal<bool, LocalStorage>,
) -> impl IntoView {
    let wall = view.wall.clone();
    let bet_outcome_sig = wall.bet_outcome;
    let now = view.now;
    let prediction =
        Signal::derive_local(move || room.with(|room| room.prediction.clone()).flatten());
    let outcome_ids = Signal::derive_local({
        move || {
            prediction.get().map_or_else(Vec::new, |prediction| {
                prediction
                    .outcomes
                    .iter()
                    .map(|outcome| outcome.id.clone())
                    .collect()
            })
        }
    });
    let row_view = view.clone();
    let bet_state = state.clone();
    let bet_view = view.clone();

    view! {
        column(class = "chat-card chat-prediction") {
            row(class = "card-head") {
                text(class = "card-title") {{move || prediction.get().map_or_else(String::new, |prediction| prediction.title)}}
                spacer()
                text(class = "card-status") {{move || prediction.get().map_or_else(String::new, |prediction| {
                    use siphon_shared::riffle::PredictionStatus;
                    match prediction.status {
                        PredictionStatus::Active => prediction.locks_at_ms.map_or_else(|| "Live".to_owned(), |locks| {
                            let remaining = locks - now.get();
                            if remaining > 0 {
                                format!("locks in {}", format_duration_ms(u64::try_from(remaining).unwrap_or(0)))
                            } else {
                                "locking…".to_owned()
                            }
                        }),
                        PredictionStatus::Locked => "Locked".to_owned(),
                        PredictionStatus::ResolvePending => "Resolving…".to_owned(),
                        PredictionStatus::Resolved => "Resolved".to_owned(),
                        PredictionStatus::CancelPending => "Cancelling…".to_owned(),
                        PredictionStatus::Canceled => "Cancelled".to_owned(),
                    }
                })}}
            }
            if move || !signed_in.get()
                && prediction.get().is_some_and(|prediction| {
                    prediction.status == siphon_shared::riffle::PredictionStatus::Active
                })
            {
                text(class = "bet-balance") {"Sign in to bet"}
            }
            for outcome_id in move || outcome_ids.get(), key = |id: &String| id.clone() {
                ChatOutcomeRow(
                    view = row_view.clone(),
                    room = room,
                    outcome_id = outcome_id.clone(),
                    signed_in = signed_in
                )
            }
            if move || prediction.get().is_some_and(|prediction| prediction.your_bet.is_some()) {
                text(class = "your-bet") {{move || {
                    let Some(prediction) = prediction.get() else {
                        return String::new();
                    };
                    let Some(bet) = &prediction.your_bet else {
                        return String::new();
                    };
                    let title = prediction.outcomes.iter().find(|outcome| outcome.id == bet.outcome_id).map_or_else(|| "?".to_owned(), |outcome| outcome.title.clone());
                    let outcome_text = match (&bet.result, bet.points_won) {
                        (Some(result), Some(won)) => format!(" · {result} {won}"),
                        (Some(result), None) => format!(" · {result}"),
                        (None, _) => String::new(),
                    };
                    format!("Your pick: {title} · {} pts{outcome_text}", bet.points)
                }}}
            }
            if move || bet_outcome_sig.get().is_some_and(|(chosen, _)| {
                prediction.get().is_some_and(|prediction| {
                    prediction.id == chosen
                        && prediction.status == siphon_shared::riffle::PredictionStatus::Active
                })
            }) {
                ChatBetForm(state = bet_state.clone(), view = bet_view.clone(), room = room)
            }
        }
    }
}

#[component]
#[allow(clippy::needless_pass_by_value, clippy::redundant_clone)]
fn ChatBetForm(state: UiState, view: ViewState, room: ActiveRoom) -> impl IntoView {
    let wall = view.wall.clone();
    let intents = Rc::clone(&view.intents);
    // The points of the channel whose prediction this is.
    let channels = state.channels;
    let balance = Signal::derive_local(move || {
        let id = room.with(|room| room.channel)?;
        channels
            .get()
            .iter()
            .find(|row| row.with(|channel| channel.id) == id)?
            .with(|channel| channel.points?.balance)
    });
    let bet_amount_sig = wall.bet_amount;
    let place = {
        let wall = wall.clone();
        move |_: &mut EventCx<'_, events::Click>| {
            let Some((prediction_id, outcome_id)) = wall.bet_outcome.get_untracked() else {
                return;
            };
            let Some(channel) = room.with_untracked(|room| room.channel) else {
                return;
            };
            let Ok(points) = wall.bet_amount.get_untracked().trim().parse::<u64>() else {
                return;
            };
            intents.send(Request::PredictionPlaceBet {
                channel,
                prediction_id,
                outcome_id,
                points,
            });
            wall.bet_outcome.set(None);
            wall.bet_amount.set(String::new());
        }
    };

    view! {
        row(class = "bet-form") {
            Input(
                value = bet_amount_sig,
                placeholder = "Points",
                class = "bet-amount"
            )
            for amount in move || ["10", "100", "1000"].into_iter().collect::<Vec<_>>(), key = |amount: &&str| *amount {
                control(
                    class = "card-btn",
                    tabindex = Focus::Sequential,
                    a11y:label = move || format!("Bet {amount} points"),
                    on:click = move |_| bet_amount_sig.set(amount.to_owned())
                ) {{(*amount).to_owned()}}
            }
            control(
                class = "chat-send",
                tabindex = Focus::Sequential,
                a11y:label = "Place bet",
                on:click = place
            ) {"Bet"}
            text(class = "bet-balance") {{move || balance.get().map_or_else(String::new, |balance| format!("of {balance}"))}}
        }
    }
}

#[component]
#[allow(clippy::needless_pass_by_value, clippy::redundant_clone)]
fn ChatOutcomeRow(
    view: ViewState,
    room: ActiveRoom,
    outcome_id: String,
    signed_in: Signal<bool, LocalStorage>,
) -> impl IntoView {
    let wall = view.wall.clone();
    let outcome = Signal::derive_local({
        let outcome_id = outcome_id.clone();
        move || {
            room.with(|room| room.prediction.clone())
                .flatten()
                .and_then(|prediction| {
                    prediction
                        .outcomes
                        .into_iter()
                        .find(|outcome| outcome.id == outcome_id)
                })
        }
    });
    let totals = Signal::derive_local({
        let outcome_id = outcome_id.clone();
        move || {
            let prediction = room.with(|room| room.prediction.clone()).flatten()?;
            let total: u64 = prediction
                .outcomes
                .iter()
                .map(|outcome| outcome.points)
                .sum();
            let outcome = prediction
                .outcomes
                .iter()
                .find(|outcome| outcome.id == outcome_id)?;
            let pct = percent(outcome.points, total);
            Some((outcome.points, outcome.users, pct))
        }
    });
    let picked = Signal::derive_local({
        let outcome_id = outcome_id.clone();
        move || {
            room.with(|room| room.prediction.clone())
                .flatten()
                .and_then(|prediction| prediction.your_bet)
                .is_some_and(|bet| bet.outcome_id == outcome_id)
        }
    });
    let pick = {
        let wall = wall.clone();
        let outcome_id = outcome_id.clone();
        move |_: &mut EventCx<'_, events::Click>| {
            use siphon_shared::riffle::PredictionStatus;
            if !signed_in.get_untracked() {
                return;
            }
            if let Some(prediction) = room
                .with_untracked(|room| room.prediction.clone())
                .flatten()
                && prediction.status == PredictionStatus::Active
            {
                wall.bet_outcome
                    .set(Some((prediction.id, outcome_id.clone())));
            }
        }
    };

    view! {
        column(
            class = "chat-outcome",
            class:winner = move || {
                room.with(|room| room.prediction.clone()).flatten().is_some_and(|prediction| {
                    prediction.winning_outcome_id.as_deref() == Some(outcome_id.as_str())
                })
            }
        ) {
            row(class = "outcome-head") {
                control(
                    class = "outcome-btn",
                    class:picked = move || picked.get(),
                    class:disabled = move || !signed_in.get(),
                    tabindex = Focus::Sequential,
                    a11y:label = move || outcome.get().map_or_else(String::new, |outcome| outcome.title),
                    on:click = pick
                ) {
                    text {{move || outcome.get().map_or_else(String::new, |outcome| outcome.title)}}
                }
                spacer()
                text(class = "outcome-stats") {{move || totals.get().map_or_else(String::new, |(points, users, pct)| {
                    format!("{points} pts · {users} · {pct}%")
                })}}
            }
            box(class = "outcome-track") {
                box(
                    class = "outcome-fill",
                    style:width = move || Some(format!("{}%", totals.get().map_or(0, |totals| totals.2)))
                ) {}
            }
            if move || outcome.get().is_some_and(|outcome| !outcome.top_predictors.is_empty()) {
                text(class = "outcome-top") {{move || outcome.get().and_then(|outcome| outcome.top_predictors.first().map(|top| {
                    format!("top: {} · {}", top.display_name, top.points)
                })).unwrap_or_default()}}
            }
        }
    }
}

/// How long a raid that has left stays up.
const RAID_SHOWN_MS: i64 = 60_000;

/// The raid to show: one that is about to leave or has just left. A streamer
/// who closes the page leaves a raid that neither goes nor is called off.
fn shown_raid(raid: Option<RaidView>, now_ms: i64) -> Option<RaidView> {
    raid.filter(|raid| now_ms - raid.goes_at_ms < RAID_SHOWN_MS)
}

/// The hype train to show, which is gone once its time is up.
fn shown_train(train: Option<HypeTrainView>, now_ms: i64) -> Option<HypeTrainView> {
    train.filter(|train| train.expires_at_ms > now_ms)
}

/// The time from `now_ms` to `at_ms`, rounded up so that it reaches zero when
/// the time does.
fn countdown(at_ms: i64, now_ms: i64) -> String {
    let left = u64::try_from(at_ms - now_ms).unwrap_or(0);
    format_duration_ms(left.div_ceil(1000) * 1000)
}

/// "A", "A and B", "A, B and C".
fn name_list(names: &[String]) -> String {
    match names {
        [] => String::new(),
        [only] => only.clone(),
        [first @ .., last] => format!("{} and {last}", first.join(", ")),
    }
}

/// The room's raid, hype train and shared chat, each while there is one.
#[component]
fn ChatEventCards(room: ActiveRoom, now: RwSignal<i64, LocalStorage>) -> impl IntoView {
    let shared = Signal::derive_local(move || {
        room.with(|room| room.shared_with.clone())
            .unwrap_or_default()
    });
    let raid = Signal::derive_local(move || {
        shown_raid(room.with(|room| room.raid.clone()).flatten(), now.get())
    });
    let train = Signal::derive_local(move || {
        shown_train(room.with(|room| room.train.clone()).flatten(), now.get())
    });

    view! {
           if move || !shared.get().is_empty() {
               row(class = "chat-card") {
                   text(class = "card-status") {{move || format!("Shared chat with {}", name_list(&shared.get()))}}
               }
           }
           if move || raid.get().is_some() {
               row(class = "chat-card") {
                   row(class = "card-head") {
                       text(class = "card-title") {{move || raid.get().map_or_else(String::new, |raid| {
                           let verb = if raid.gone { "Raided" } else { "Raiding" };
                           format!("{verb} {}", raid.target_display_name)
                       })}}
                       spacer()
                       text(class = "card-status") {{move || raid.get().map_or_else(String::new, |raid| {
                           let viewers = match raid.viewers {
    1 => "1 viewer".to_owned(),
    viewers => format!("{} viewers", format_count(viewers)),
    };
                           if raid.gone {
                               viewers
                           } else {
                               format!("{viewers}, {}", countdown(raid.goes_at_ms, now.get()))
                           }
                       })}}
                   }
               }
           }
           if move || train.get().is_some() {
               column(class = "chat-card") {
                   row(class = "card-head") {
                       text(class = "card-title") {{move || train.get().map_or_else(String::new, |train| {
                           let name = if train.golden_kappa { "Golden Kappa Train" } else { "Hype Train" };
                           format!("{name}, level {}", train.level)
                       })}}
                       spacer()
                       text(class = "card-status") {{move || train.get().map_or_else(String::new, |train| {
                           format!(
                               "{}%, {}",
                               percent(train.progress, train.goal),
                               countdown(train.expires_at_ms, now.get())
                           )
                       })}}
                   }
                   box(class = "outcome-track") {
                       box(
                           class = "outcome-fill",
                           style:width = move || train.get().map(|train| {
                               format!("{}%", percent(train.progress, train.goal).min(100))
                           })
                       ) {}
                   }
               }
           }
       }
}

#[component]
#[allow(clippy::needless_pass_by_value, clippy::redundant_clone)]
fn ChatPollRow(
    poll: Signal<Option<siphon_shared::riffle::PollView>, LocalStorage>,
    choice_id: String,
) -> impl IntoView {
    let choice = Signal::derive_local({
        let choice_id = choice_id.clone();
        move || {
            poll.get().and_then(|poll| {
                poll.choices
                    .into_iter()
                    .find(|choice| choice.id == choice_id)
            })
        }
    });
    let pct = Signal::derive_local({
        let choice_id = choice_id.clone();
        move || {
            let poll = poll.get()?;
            let choice = poll.choices.iter().find(|choice| choice.id == choice_id)?;
            Some(percent(choice.votes_total, poll.total_votes))
        }
    });

    view! {
        column(class = "chat-outcome") {
            row(class = "outcome-head") {
                text {{move || choice.get().map_or_else(String::new, |choice| choice.title)}}
                spacer()
                text(class = "outcome-stats") {{move || choice.get().map_or_else(String::new, |choice| {
                    format!("{} votes", choice.votes_total)
                })}}
            }
            box(class = "outcome-track") {
                box(
                    class = "outcome-fill",
                    style:width = move || Some(format!("{}%", pct.get().unwrap_or(0)))
                ) {}
            }
        }
    }
}

#[component]
#[allow(clippy::needless_pass_by_value, clippy::redundant_clone)]
fn ChatThreadPanel(
    state: UiState,
    view: ViewState,
    room: ActiveRoom,
    account_id: Signal<Option<u64>, LocalStorage>,
    account_login: Signal<Option<String>, LocalStorage>,
    show_ts: Signal<bool, LocalStorage>,
) -> impl IntoView {
    let open_thread = view.wall.open_thread;
    let images = state.emotes.paths;
    let items = Signal::derive_local({
        move || {
            let Some(thread_root_id) = open_thread.get() else {
                return Vec::new();
            };
            let login = account_login.get();
            let id = account_id.get();
            room.with(|room| chat_row_items(room, login.as_deref(), id))
                .unwrap_or_default()
                .into_iter()
                .filter(|item| {
                    item.msg.id == thread_root_id
                        || item.msg.reply.as_ref().is_some_and(|reply| {
                            reply.parent_id == thread_root_id
                                || reply.thread_root_id.as_deref() == Some(thread_root_id.as_str())
                        })
                })
                .collect()
        }
    });
    let row_state = state.clone();
    let row_view = view.clone();

    view! {
        column(class = "chat-thread") {
            row(class = "thread-head") {
                text(class = "card-title") {"Thread"}
                spacer()
                control(
                    class = "card-btn",
                    tabindex = Focus::Sequential,
                    a11y:label = "Close thread",
                    on:click = move |_| open_thread.set(None)
                ) {"Close"}
            }
            ScrollArea(class = "thread-scroll") {
                column(class = "chat-msg-list") {
                    for item in move || items.get(), key = |item: &ChatRowItem| item.key.clone() {
                        ChatMessageRow(
                            state = row_state.clone(),
                            view = row_view.clone(),
                            item = item.clone(),
                            images = images,
                            show_ts = show_ts
                        )
                    }
                }
            }
        }
    }
}

#[component]
#[allow(clippy::needless_pass_by_value, clippy::redundant_clone)]
fn ChatMessageRow(
    state: UiState,
    view: ViewState,
    item: ChatRowItem,
    images: RwSignal<Rc<HashMap<u128, String>>, LocalStorage>,
    show_ts: Signal<bool, LocalStorage>,
) -> impl IntoView {
    let reply_draft = view.wall.reply_draft;
    let open_thread = view.wall.open_thread;
    let intents = Rc::clone(&view.intents);
    let msg = item.msg.clone();
    let deleted = msg.deleted;
    let is_local = msg.id.starts_with("local:");
    // The line above the message: what happened, in Twitch's words.
    let (headline, accent) = match &msg.kind {
        ChatKind::Announcement { color } => (Some("Announcement".to_owned()), Some(color.clone())),
        ChatKind::Notice(text) => (Some(text.clone()), None),
        _ => (None, None),
    };
    // A notice with nothing attached is its headline alone.
    let has_message = headline.is_none() || !msg.text.is_empty();
    let is_action = msg.kind == ChatKind::Action;
    // A redemption reads as a sentence after the name, and takes no reply.
    let redeemed = match &msg.kind {
        ChatKind::Redemption { reward, cost } => Some(format!("redeemed {reward} · {cost}")),
        _ => None,
    };
    let is_redemption = redeemed.is_some();
    let sender_name = msg.sender.display_name.clone();
    let sender_color = msg.sender.color.map(|color| color.to_string());
    let badges = msg.sender.badges.clone();
    let segments = msg.segments.clone();
    let segments_sig = Signal::derive_local(move || segments.clone());
    let bits = msg.bits;
    let sent = msg.sent_at_ms;
    let style = msg.sender.seven_tv.clone().unwrap_or_default();
    let seven_tv_badge = style.badge;
    let settings = state.settings;
    // Plain closures: a signal made per row can be read after its row is gone.
    let show_badges = move || settings.with(|s| s.chat.seven_tv_badges);
    let paint_value = style.paint.clone();
    let paint = move || {
        settings
            .with(|s| s.chat.seven_tv_paints)
            .then(|| paint_value.clone())
            .flatten()
    };
    let picture_id = style.image;
    let picture = move || {
        settings
            .with(|s| s.chat.seven_tv_paints)
            .then(|| picture_id.and_then(|id| images.with(|map| map.get(&id).cloned())))
            .flatten()
    };
    let painted = {
        let paint = paint.clone();
        move || paint().is_some() || picture().is_some()
    };
    let shadow_value = style.shadow;
    let shadow = {
        let painted = painted.clone();
        move || painted().then(|| shadow_value.clone()).flatten()
    };
    let source_login = msg
        .source
        .as_ref()
        .map(|source| source.channel_login.clone());
    let reply_text = msg.reply.as_ref().map(|reply| {
        format!(
            "Reply to {}: {}",
            reply.sender_display_name,
            truncate(&reply.body, 64)
        )
    });
    // A badge draws its picture, or its text chip until that arrives.
    let chips: Vec<(usize, Option<u128>, String)> = badges
        .iter()
        .filter_map(|badge| {
            let label = badge_chip(&badge.set);
            (label.is_some() || badge.image.is_some())
                .then(|| (badge.image, label.unwrap_or_default().to_owned()))
        })
        .enumerate()
        .map(|(index, (image, label))| (index, image, label))
        .collect();
    let reply_cond = reply_text.clone();
    let headline_cond = headline.is_some();
    let source_cond = source_login.clone();
    let source_text = source_login.map_or_else(String::new, |source| format!("({source})"));
    let thread_root = msg
        .reply
        .as_ref()
        .and_then(|reply| reply.thread_root_id.clone())
        .unwrap_or_else(|| msg.id.clone());
    view! {
        column(
            class = "chat-msg",
            class:deleted = move || deleted,
            class:hl-mention = move || item.highlight == "hl-mention",
            class:hl-announcement = move || item.highlight == "hl-announcement",
            class:hl-event = move || item.highlight == "hl-event",
            class:hl-points = move || item.highlight == "hl-points",
            class:hl-first = move || item.highlight == "hl-first",
            style:border-left-color = move || accent.clone(),
            class:action = move || is_action
        ) {
            if move || reply_cond.is_some() {
                text(class = "chat-reply-quote") {{reply_text.as_ref().map_or_else(String::new, Clone::clone)}}
            }
            if move || headline_cond {
                row(class = "chat-notice") {
                    if move || show_ts.get() && !has_message {
                        text(class = "chat-time") {{crate::format::clock(sent)}}
                    }
                    text(class = "chat-notice-text") {{headline.clone().unwrap_or_default()}}
                }
            }
            row(class = "chat-msg-line", class:hidden = move || !has_message) {
                if move || show_ts.get() {
                    text(class = "chat-time") {{crate::format::clock(sent)}}
                }
                for chip in move || chips.clone(), key = |chip: &(usize, Option<u128>, String)| chip.0 {
                    ChatBadgeView(picture = chip.1, label = chip.2.clone(), images = images)
                }
                if move || seven_tv_badge.is_some() && show_badges() {
                    ChatBadgeView(picture = seven_tv_badge, label = String::new(), images = images)
                }
                text(
                    class = "chat-sender",
                    class:painted = painted,
                    attr:text-fill-src = picture,
                    style:color = move || sender_color.clone(),
                    style:background-image = paint.clone(),
                    style:text-shadow = shadow
                ) {{sender_name}}
                if move || source_cond.is_some() {
                    text(class = "chat-source") {{source_text.clone()}}
                }
                text(class = "chat-colon", class:hidden = move || is_redemption) {":"}
                if move || is_redemption {
                    text(class = "chat-redeemed") {{redeemed.clone().unwrap_or_default()}}
                }
                ChatSegments(segments = segments_sig, images = images)
                if move || bits.is_some() {
                    text(class = "chat-bits") {{format!("◆{}", bits.unwrap_or(0))}}
                }
            }
            if move || !deleted && !is_local && has_message {
                row(class = "chat-msg-actions") {
                    control(
                        class = "msg-action",
                        class:hidden = move || is_redemption,
                        tabindex = Focus::Sequential,
                        a11y:label = "Reply",
                        on:click = {
                            let msg = msg.clone();
                            move |_| reply_draft.set(Some(ChatReplyDraft {
                                parent_id: msg.id.clone(),
                                sender_display_name: msg.sender.display_name.clone(),
                                body: msg.text.clone(),
                            }))
                        }
                    ) {"Reply"}
                    control(
                        class = "msg-action",
                        class:hidden = move || !item.has_thread,
                        tabindex = Focus::Sequential,
                        a11y:label = "View thread",
                        on:click = {
                            let thread_root = thread_root.clone();
                            move |_| open_thread.set(Some(thread_root.clone()))
                        }
                    ) {"Thread"}
                    control(
                        class = "msg-action",
                        class:hidden = move || !item.is_pinned,
                        tabindex = Focus::Sequential,
                        a11y:label = "Unpin",
                        on:click = {
                            let intents = Rc::clone(&intents);
                            let channel = msg.channel;
                            move |_| {
                                intents.send(Request::ChatUnpin { channel });
                            }
                        }
                    ) {"Unpin"}
                    control(
                        class = "msg-action",
                        class:hidden = move || item.is_pinned || !item.can_pin,
                        tabindex = Focus::Sequential,
                        a11y:label = "Pin",
                        on:click = {
                            let intents = Rc::clone(&intents);
                            let msg = msg.clone();
                            move |_| {
                                intents.send(Request::ChatPin {
                                    channel: msg.channel,
                                    message_id: msg.id.clone(),
                                    duration_secs: None,
                                });
                            }
                        }
                    ) {"Pin"}
                }
            }
        }
    }
}

#[component]
#[allow(clippy::needless_pass_by_value, clippy::redundant_clone)]
fn ChatBadgeView(
    picture: Option<u128>,
    label: String,
    images: RwSignal<Rc<HashMap<u128, String>>, LocalStorage>,
) -> impl IntoView {
    let source = move || picture.and_then(|id| images.with(|map| map.get(&id).cloned()));
    let loaded = move || picture.is_some_and(|id| images.with(|map| map.contains_key(&id)));
    let unlabelled = label.is_empty();
    view! {
        image(class = "chat-badge-image", class:hidden = move || !loaded(), src = source)
        text(class = "chat-badge", class:hidden = move || unlabelled || loaded()) {{label}}
    }
}

#[component]
#[allow(clippy::needless_pass_by_value, clippy::redundant_clone)]
fn ChatSegments(
    segments: Signal<Vec<ChatSegment>, LocalStorage>,
    images: RwSignal<Rc<HashMap<u128, String>>, LocalStorage>,
) -> impl IntoView {
    view! {
        box(class = "chat-segments") {
            for item in move || compose(segments.get()).into_iter().enumerate().collect::<Vec<_>>(), key = |item: &(usize, Piece)| item.0 {
                ChatPieceView(piece = item.1.clone(), images = images)
            }
        }
    }
}

/// FFZ effect transforms: horizontal/vertical flips (`ffzX`, `ffzY`) as one
/// scale so they compose. `ffzW` is a layout width (`emote_size`).
fn emote_effects_transform(effects: u32) -> Option<String> {
    // BTTV's quarter turns, outside the flips.
    let turn = if effects & BTTV_EFFECT_ROTATE_LEFT != 0 {
        "rotate(-90deg) "
    } else if effects & BTTV_EFFECT_ROTATE_RIGHT != 0 {
        "rotate(90deg) "
    } else {
        ""
    };
    let mut sx = 1.0f32;
    let mut sy = 1.0f32;
    if effects & FFZ_EFFECT_FLIP_X != 0 {
        sx = -sx;
    }
    if effects & FFZ_EFFECT_FLIP_Y != 0 {
        sy = -sy;
    }
    if (sx - 1.0).abs() < f32::EPSILON && (sy - 1.0).abs() < f32::EPSILON {
        (!turn.is_empty()).then(|| turn.trim_end().to_owned())
    } else {
        Some(format!("{turn}scale({sx}, {sy})"))
    }
}

/// FFZ effect filters (`ffzCursed`, `ffzHyper`, greyscale/sepia).
fn emote_effects_filter(effects: u32) -> Option<String> {
    if effects & FFZ_EFFECT_CURSED != 0 {
        Some("grayscale(1) brightness(0.7) contrast(2.5)".to_owned())
    } else if effects & FFZ_EFFECT_HYPER_RED != 0 {
        Some("brightness(0.2) sepia(1) brightness(2.2) contrast(3) saturate(8)".to_owned())
    } else if effects & FFZ_EFFECT_GREYSCALE != 0 {
        Some("grayscale(1)".to_owned())
    } else if effects & FFZ_EFFECT_SEPIA != 0 {
        Some("sepia(1)".to_owned())
    } else {
        None
    }
}

/// The base picture of an emote, with its effects. The wrappers are what keeps a
/// flip, a motion and a filter from replacing one another (see css.rs).
#[component]
#[allow(clippy::needless_pass_by_value, clippy::redundant_clone)]
fn ChatEmoteView(
    picture: EmotePicture,
    effects: u32,
    images: RwSignal<Rc<HashMap<u128, String>>, LocalStorage>,
) -> impl IntoView {
    let EmotePicture {
        image,
        code,
        width,
        height,
        ..
    } = picture;
    let wide = effects & FFZ_EFFECT_GROW_X != 0;
    let slide = effects & FFZ_EFFECT_SLIDE != 0;
    let size = emote_size(width, height, effects);
    // All `Copy`, so that every binding below can take them.
    let px = |length: Option<f32>| length.map(|length| format!("{length}px"));
    let width = size.map(|size| size.0);
    let height = size.map(|size| size.1);
    // A picture's own proportions beat an explicit width and height in ZGUI's
    // layout, so a stretched one has to state its ratio.
    let ratio = move || size.map(|size| format!("{} / {}", size.0, size.1));
    // FFZ slides a 32px-wide emote once in half a second.
    let slide_time = width.map(|width| 0.5 * width / 32.0);
    let motion = motion_class(effects);
    let source = move || images.with(|map| map.get(&image).cloned());
    let missing = move || !images.with(|map| map.contains_key(&image));
    view! {
        box(
            class = "fx-outer",
            class:fx-rainbow = move || effects & FFZ_EFFECT_RAINBOW != 0,
            class:fx-party = move || effects & BTTV_EFFECT_PARTY != 0,
            class:hidden = missing,
            style:transform = move || emote_effects_transform(effects)
        ) {
            box(class = format!("fx-body {motion}"), style:filter = move || emote_effects_filter(effects)) {
                if move || slide {
                    box(class = "fx-slide", style:width = move || px(width)) {
                        box(class = "fx-track", style:animation-duration = move || slide_time.map(|seconds| format!("{seconds}s"))) {
                            image(class = "chat-emote fx-wide", style:width = move || px(width), style:aspect-ratio = ratio, src = source)
                            image(class = "chat-emote fx-wide", style:width = move || px(width), style:aspect-ratio = ratio, src = source)
                        }
                    }
                } else {
                    image(
                        class = "chat-emote",
                        class:fx-wide = move || wide,
                        style:width = move || px(width),
                        style:height = move || px(height),
                        style:aspect-ratio = ratio,
                        src = source
                    )
                }
            }
        }
        text(class = "chat-emote-fallback", class:hidden = move || !missing()) {{code}}
    }
}

/// A zero-width picture, centred over the base emote. Effects leave it alone, as
/// in FFZ.
#[component]
#[allow(clippy::needless_pass_by_value, clippy::redundant_clone)]
fn ChatOverlayView(
    picture: EmotePicture,
    images: RwSignal<Rc<HashMap<u128, String>>, LocalStorage>,
) -> impl IntoView {
    let image = picture.image;
    let width = emote_size(picture.width, picture.height, 0).map(|(width, _)| format!("{width}px"));
    view! {
        image(
            class = "chat-emote zw",
            class:hidden = move || !images.with(|map| map.contains_key(&image)),
            style:width = move || width.clone(),
            src = move || images.with(|map| map.get(&image).cloned())
        )
    }
}

/// The one motion an emote's effects ask for. FFZ applies them in this order and
/// a later one replaces an earlier one; a sliding emote does not also rotate.
const fn motion_class(effects: u32) -> &'static str {
    const fn has(effects: u32, flag: u32) -> bool {
        effects & flag != 0
    }
    if has(effects, FFZ_EFFECT_BOUNCE) {
        "fx-bounce"
    } else if has(effects, FFZ_EFFECT_JAM) {
        "fx-jam"
    } else if has(effects, FFZ_EFFECT_SHAKE) {
        "fx-shake"
    } else if has(effects, FFZ_EFFECT_ROTATE) && !has(effects, FFZ_EFFECT_SLIDE) {
        "fx-rotate"
    } else if has(effects, FFZ_EFFECT_APPEAR) && has(effects, FFZ_EFFECT_LEAVE) {
        "fx-inout"
    } else if has(effects, FFZ_EFFECT_APPEAR) {
        "fx-appear"
    } else if has(effects, FFZ_EFFECT_LEAVE) {
        "fx-leave"
    } else {
        ""
    }
}

/// The height every chat emote is drawn at (`.chat-emote` in css.rs).
const CHAT_EMOTE_HEIGHT: f32 = 26.0;
/// The widest a stretched emote gets, as FFZ limits it.
const CHAT_EMOTE_MAX_WIDTH: f32 = 128.0;
/// The widest a rotating emote gets, so that turning it stays on its line.
const CHAT_EMOTE_ROTATE_WIDTH: f32 = 30.0;

/// The layout size of an emote at chat height: doubled in width for `ffzW`,
/// shrunk when it rotates. `None` when the daemon could not measure it.
fn emote_size(width: u16, height: u16, effects: u32) -> Option<(f32, f32)> {
    if width == 0 || height == 0 {
        return None;
    }
    let mut size = (
        CHAT_EMOTE_HEIGHT * f32::from(width) / f32::from(height),
        CHAT_EMOTE_HEIGHT,
    );
    if effects & FFZ_EFFECT_GROW_X != 0 {
        size.0 = (size.0 * 2.0).min(CHAT_EMOTE_MAX_WIDTH);
    }
    let turning = FFZ_EFFECT_ROTATE | BTTV_EFFECT_ROTATE_LEFT | BTTV_EFFECT_ROTATE_RIGHT;
    if effects & turning != 0 && size.0 > CHAT_EMOTE_ROTATE_WIDTH {
        let shrink = CHAT_EMOTE_ROTATE_WIDTH / size.0;
        size = (CHAT_EMOTE_ROTATE_WIDTH, size.1 * shrink);
    }
    Some(size)
}

#[component]
#[allow(clippy::needless_pass_by_value, clippy::redundant_clone)]
fn ChatPieceView(
    piece: Piece,
    images: RwSignal<Rc<HashMap<u128, String>>, LocalStorage>,
) -> impl IntoView {
    view! {
        { match piece {
            Piece::Plain(segment) => view! {
                box(class = "chat-seg") {
                    text(class = plain_class(&segment)) {{plain_text(&segment)}}
                }
            },
            Piece::Emote { base, effects, overlays } => {
                let stack_width = emote_size(base.width, base.height, effects)
                    .map(|(width, _)| format!("{width}px"));
                view! {
                    box(
                        class = "emote-stack",
                        class:zero-space = move || effects & BTTV_EFFECT_ZERO_SPACE != 0,
                        style:width = move || stack_width.clone()
                    ) {
                        ChatEmoteView(picture = base, effects = effects, images = images)
                        for item in move || overlays.iter().cloned().enumerate().collect::<Vec<_>>(), key = |item: &(usize, EmotePicture)| item.0 {
                            ChatOverlayView(picture = item.1.clone(), images = images)
                        }
                    }
                }
            }
        } }
    }
}

const fn plain_class(segment: &ChatSegment) -> &'static str {
    match segment {
        ChatSegment::Mention { .. } => "chat-mention",
        ChatSegment::Link { .. } => "chat-link",
        ChatSegment::Cheer { bits, .. } => match *bits {
            10_000.. => "chat-cheer red",
            5000.. => "chat-cheer blue",
            1000.. => "chat-cheer green",
            100.. => "chat-cheer purple",
            _ => "chat-cheer",
        },
        _ => "",
    }
}

/// What a segment reads as; [`compose`] leaves no emotes among the plain ones.
fn plain_text(segment: &ChatSegment) -> String {
    match segment {
        ChatSegment::Text(text) => text.clone(),
        ChatSegment::Mention { display_name, .. } => format!("@{display_name}"),
        ChatSegment::Link { host } => host.clone(),
        ChatSegment::Emote { picture, .. } => picture.code.clone(),
        ChatSegment::Modifier { code, .. } => code.clone(),
        ChatSegment::Cheer { bits, .. } => bits.to_string(),
    }
}

fn begin_listening(
    wall: &Wall,
    channels: RwSignal<Rc<Vec<RwSignal<ChannelView, LocalStorage>>>, LocalStorage>,
    id: u64,
    timers: Option<Timers>,
) {
    let Some(group) = wall
        .groups
        .get_untracked()
        .into_iter()
        .find(|group| group.id == id)
    else {
        return;
    };
    if group.members.len() < 2
        || wall
            .groups
            .get_untracked()
            .iter()
            .any(|group| group.syncing.is_some())
    {
        return;
    }
    let members = group.members;
    let seq = wall.listen_seq.get() + 1;
    wall.listen_seq.set(seq);
    let list = channels.get_untracked();
    let mut missing = Vec::new();
    {
        let target = (f64::from(CAPTURE_RATE) * align::CAPTURE_SECS).ceil() as usize;
        let from = std::time::Instant::now();
        let taps = wall.taps.borrow();
        for member in &members {
            let Some(tap) = taps.get(member) else {
                missing.push(display_name_for(&list, *member));
                continue;
            };
            tap.begin_capture(seq, target, from);
        }
    }
    if !missing.is_empty() {
        wall.last_action.set(format!(
            "Could not sync: {} not playing on the wall.",
            missing.join(", ")
        ));
        return;
    }
    wall.groups.update(|groups| {
        if let Some(group) = groups.iter_mut().find(|group| group.id == id) {
            group.syncing = Some(seq);
        }
    });
    wall.last_action
        .set("Listening. Comparing audio.".to_owned());
    tracing::debug!(target: "media", group = id, streams = members.len(), "sync group listening");
    let finish = {
        let wall = wall.clone();
        move || {
            let current = wall.groups.with_untracked(|groups| {
                groups
                    .iter()
                    .any(|group| group.id == id && group.syncing == Some(seq))
            });
            if !current {
                let taps = wall.taps.borrow();
                for tap in members.iter().filter_map(|member| taps.get(member)) {
                    let _ = tap.take_capture(seq);
                }
                return;
            }
            let list = channels.get_untracked();
            let mut captures: Vec<(u64, Vec<f32>)> = Vec::new();
            let mut failures = Vec::new();
            {
                let taps = wall.taps.borrow();
                for member in &members {
                    let name = display_name_for(&list, *member);
                    let Some(tap) = taps.get(member) else {
                        failures.push(format!("{name} is not playing"));
                        continue;
                    };
                    let audio = tap.take_capture(seq).unwrap_or_default();
                    let needed = (f64::from(CAPTURE_RATE) * align::CAPTURE_SECS * 0.7) as usize;
                    if audio.len() < needed {
                        failures.push(format!("{name} had a gap in its audio, try again"));
                        continue;
                    }
                    captures.push((*member, audio));
                }
            }
            let mut delays: Vec<(u64, u64)> = Vec::new();
            if failures.is_empty() {
                let reference_name = display_name_for(&list, captures[0].0);
                let others: Vec<&[f32]> = captures[1..]
                    .iter()
                    .map(|(_, samples)| samples.as_slice())
                    .collect();
                let found = align::find_lags(&captures[0].1, &others, CAPTURE_RATE);
                let mut lags: Vec<(u64, i64)> = vec![(captures[0].0, 0)];
                for ((member, _), found) in captures[1..].iter().zip(found) {
                    let name = display_name_for(&list, *member);
                    let Some((lag, _corr)) = found else {
                        failures.push(format!(
                            "no shared audio between {reference_name} and {name}"
                        ));
                        continue;
                    };
                    let lag_ms = lag.saturating_mul(1000) / i64::from(CAPTURE_RATE);
                    lags.push((*member, lag_ms));
                }
                if failures.is_empty() {
                    let latest = lags.iter().map(|(_, lag)| *lag).max().unwrap_or(0);
                    for (member, lag) in &lags {
                        let delay_ms = u64::try_from(latest - lag).unwrap_or(0);
                        delays.push((*member, delay_ms));
                    }
                }
            }
            let mut sentence = String::new();
            let mut applied = false;
            wall.groups.update(|groups| {
                if let Some(group) = groups.iter_mut().find(|group| group.id == id) {
                    applied = true;
                    group.syncing = None;
                    if failures.is_empty() {
                        group.synced = true;
                        group.shifts_ms.clone_from(&delays);
                        let mut parts = Vec::new();
                        let taps = wall.taps.borrow();
                        for (member, delay_ms) in &delays {
                            if let Some(tap) = taps.get(member) {
                                tap.delay_by(Duration::from_millis(*delay_ms));
                            }
                            tracing::debug!(
                                target: "media",
                                group = id,
                                member,
                                delay_ms,
                                "group sync delay"
                            );
                            if *delay_ms > 0 {
                                let name = display_name_for(&list, *member);
                                parts.push(format!(
                                    "{name} delayed by {:.2} s.",
                                    *delay_ms as f64 / 1000.0
                                ));
                            }
                        }
                        drop(taps);
                        sentence = if parts.is_empty() {
                            "Group synced: already aligned.".to_owned()
                        } else {
                            format!("Group synced. {}", parts.join(" "))
                        };
                    } else {
                        group.reset();
                        sentence = format!("Could not sync: {}.", failures.join("; "));
                    }
                }
            });
            if applied {
                tracing::debug!(target: "media", group = id, result = %sentence, "sync group result");
                wall.last_action.set(sentence);
            }
        }
    };
    if let Some(timers) = timers {
        let handle =
            timers.set_timeout(Duration::from_secs_f64(align::CAPTURE_SECS + 0.25), finish);
        std::mem::forget(handle);
    } else {
        finish();
    }
}

/// What the wall shows, in order: the anchor, then selected live streams.
fn compute_wall_members(
    channels: &[RwSignal<ChannelView, LocalStorage>],
    anchor: Option<u64>,
    selected: &[u64],
) -> Vec<u64> {
    let live: Vec<u64> = channels
        .iter()
        .filter_map(|row| row.with(|channel| channel.live.then_some(channel.id)))
        .collect();
    wall_order(&live, anchor, selected)
}

/// The wall's order for the channels in `live`: the anchor, then the selected
/// ones. A chosen anchor that went offline is replaced only by another selected
/// stream; the first live channel stands in while nothing was ever chosen.
fn wall_order(live: &[u64], anchor: Option<u64>, selected: &[u64]) -> Vec<u64> {
    let first = anchor.or_else(|| live.first().copied());
    let mut out: Vec<u64> = first.into_iter().filter(|id| live.contains(id)).collect();
    for id in selected {
        if out.len() >= WALL_CAP {
            break;
        }
        if live.contains(id) && !out.contains(id) {
            out.push(*id);
        }
    }
    out
}

/// How many messages in `recent` came after the newest one seen. The ring drops
/// its oldest, so that one may be gone; then its time decides.
fn unread_since(recent: &[ChatMessageView], seen: Option<&(String, i64)>) -> u32 {
    let new = match seen {
        None => recent.len(),
        Some((id, at)) => recent.iter().rposition(|msg| msg.id == *id).map_or_else(
            || recent.iter().filter(|msg| msg.sent_at_ms > *at).count(),
            |position| recent.len() - position - 1,
        ),
    };
    u32::try_from(new).unwrap_or(u32::MAX)
}

/// The wall members whose audio should be audible right now: unmuted, and
/// either nobody is soloed or this member is soloed (DAW mixer routing).
fn audible_ids(wall: &Wall, members: &[u64]) -> Vec<u64> {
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

const fn grid_dims(count: usize) -> (usize, usize) {
    match count {
        0 | 1 => (1, 1),
        2 => (2, 1),
        3 | 4 => (2, 2),
        5 | 6 => (2, 3),
        _ => (3, 3),
    }
}

fn display_name_for(channels: &[RwSignal<ChannelView, LocalStorage>], id: u64) -> String {
    channels
        .iter()
        .find(|row| row.with_untracked(|channel| channel.id == id))
        .map_or_else(
            || format!("#{id}"),
            |row| row.with_untracked(channel_display_name),
        )
}

/// One channel's row. Tracks the list, not the row.
fn find_channel(
    channels: RwSignal<Rc<Vec<RwSignal<ChannelView, LocalStorage>>>, LocalStorage>,
    id: u64,
) -> Option<RwSignal<ChannelView, LocalStorage>> {
    channels
        .get()
        .iter()
        .find(|row| row.with_untracked(|channel| channel.id == id))
        .copied()
}

fn name_signal(
    channels: RwSignal<Rc<Vec<RwSignal<ChannelView, LocalStorage>>>, LocalStorage>,
    id: u64,
) -> Signal<String, LocalStorage> {
    Signal::derive_local(move || {
        find_channel(channels, id)
            .map_or_else(|| format!("#{id}"), |row| row.with(channel_display_name))
    })
}

fn hue_signal(
    channels: RwSignal<Rc<Vec<RwSignal<ChannelView, LocalStorage>>>, LocalStorage>,
    id: u64,
) -> Signal<f32, LocalStorage> {
    Signal::derive_local(move || {
        find_channel(channels, id).map_or_else(
            || fallback_hue(id),
            |row| row.with(|channel| chat_hue(channel.chat_color)),
        )
    })
}

/// The color of the sync group a stream is in, if any.
fn group_color_signal(
    groups: RwSignal<Vec<SyncGroup>, LocalStorage>,
    id: u64,
) -> Signal<Option<String>, LocalStorage> {
    Signal::derive_local(move || {
        groups.with(|groups| {
            groups
                .iter()
                .find(|group| group.members.contains(&id))
                .map(|group| GROUP_COLORS[group.color_index % GROUP_COLORS.len()].to_owned())
        })
    })
}

/// What a tile without a picture shows behind its initials.
fn tile_gradient(hue: f32) -> String {
    format!(
        "radial-gradient(120% 150% at 30% 15%, oklch(0.453 0.078 {hue:.1}), transparent 65%), linear-gradient(150deg, oklch(0.364 0.048 {hue:.1}), oklch(0.251 0.022 {hue:.1}))"
    )
}

fn channel_display_name(channel: &ChannelView) -> String {
    if channel.display_name.is_empty() {
        channel.login.clone()
    } else {
        channel.display_name.clone()
    }
}

const fn fallback_hue(id: u64) -> f32 {
    ((id.wrapping_mul(137)) % 360) as f32
}

/// The streamer's actual chat color as CSS: the exact RGB Twitch
/// reports for channels that picked one, or the stored generated color
/// (its own lightness/chroma) for channels that never did. Row bars and
/// the recording indicator wear this color; a shared lightness/chroma, as
/// [`chat_hue`]'s callers use, would make every channel the same swatch.
fn chat_css_color(color: ChatColor) -> String {
    match color {
        ChatColor::Twitch(rgb) => format!(
            "rgb({},{},{})",
            (rgb >> 16) & 0xff,
            (rgb >> 8) & 0xff,
            rgb & 0xff
        ),
        ChatColor::Generated {
            lightness_milli,
            chroma_milli,
            hue,
        } => format!(
            "oklch({:.3} {:.3} {})",
            f32::from(lightness_milli) / 1000.0,
            f32::from(chroma_milli) / 1000.0,
            hue
        ),
    }
}

fn chat_hue(color: ChatColor) -> f32 {
    match color {
        ChatColor::Generated { hue, .. } => f32::from(hue),
        ChatColor::Twitch(rgb) => rgb_hue(rgb),
    }
}

#[allow(clippy::cast_precision_loss)]
fn rgb_hue(rgb: u32) -> f32 {
    let r = ((rgb >> 16) & 0xff) as f32 / 255.0;
    let g = ((rgb >> 8) & 0xff) as f32 / 255.0;
    let b = (rgb & 0xff) as f32 / 255.0;
    let max = r.max(g).max(b);
    let min = r.min(g).min(b);
    let delta = max - min;
    if delta <= 0.001 {
        return (rgb % 360) as f32;
    }
    let hue = if (max - r).abs() < f32::EPSILON {
        60.0 * (((g - b) / delta) % 6.0)
    } else if (max - g).abs() < f32::EPSILON {
        60.0 * ((b - r) / delta + 2.0)
    } else {
        60.0 * ((r - g) / delta + 4.0)
    };
    if hue < 0.0 { hue + 360.0 } else { hue }
}

/// Comma-grouped points balance: `12,340`.
fn format_balance(amount: u64) -> String {
    let digits = amount.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (index, digit) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            out.push(',');
        }
        out.push(digit);
    }
    out
}

const fn is_recorded(pipeline: &PipelineView) -> bool {
    pipeline.recording || pipeline.disk.is_some()
}

/// The login of a channel, for display: pipelines are keyed by channel id.
fn login_for(
    channels: RwSignal<Rc<Vec<RwSignal<ChannelView, LocalStorage>>>, LocalStorage>,
    channel: u64,
) -> String {
    channels
        .get()
        .iter()
        .find(|row| row.get().id == channel)
        .map_or_else(String::default, |row| row.get().login)
}

fn recordings(
    pipelines: &[RwSignal<PipelineView, LocalStorage>],
) -> Vec<RwSignal<PipelineView, LocalStorage>> {
    pipelines
        .iter()
        .filter(|pipeline| pipeline.with_untracked(is_recorded))
        .copied()
        .collect()
}

/// The first failure that belongs to a pipeline: the disk recorder's, the
/// stream's, or a scheduler that gave up.
fn pipeline_error(pipeline: &PipelineView) -> Option<String> {
    pipeline
        .disk
        .as_ref()
        .and_then(|disk| disk.last_error.clone())
        .or_else(|| pipeline.last_error.clone())
        .or_else(|| (pipeline.state == PipelineState::Failed).then(|| "pipeline failed".to_owned()))
}

/// Every failure the row knows about: the channel's own refresh and whatever
/// its pipelines say.
fn channel_error(
    channel: &ChannelView,
    pipelines: &[RwSignal<PipelineView, LocalStorage>],
) -> Option<String> {
    if let Some(error) = &channel.error {
        return Some(error.clone());
    }
    pipelines.iter().find_map(|pipeline| {
        pipeline.with(|pipeline| {
            if pipeline.key.channel == channel.id {
                pipeline_error(pipeline)
            } else {
                None
            }
        })
    })
}

const fn conn_label(conn: ConnHealth) -> &'static str {
    match conn {
        ConnHealth::Connected => "connected",
        ConnHealth::Connecting => "connecting…",
        ConnHealth::NoChannels => "no channels",
    }
}

/// Enter in a one-line field does what the field's button does.
fn on_enter(ev: &EventCx<'_, events::KeyDown>, run: impl Fn()) {
    if matches!(ev.key, Key::Named(NamedKey::Enter)) && !ev.modifiers.shift() {
        run();
        ev.prevent_default();
    }
}

/// A key handler that runs `run` on Enter.
fn enter(run: &Rc<dyn Fn()>) -> impl Fn(&mut EventCx<'_, events::KeyDown>) + use<> {
    let run = Rc::clone(run);
    move |ev| on_enter(ev, || run())
}

/// A click handler that runs `run`.
fn click(run: &Rc<dyn Fn()>) -> impl Fn(&mut EventCx<'_, events::Click>) + use<> {
    let run = Rc::clone(run);
    move |_| run()
}

/// A click handler that sends one request.
fn send(
    intents: &Rc<IntentSender>,
    request: Request,
) -> impl Fn(&mut EventCx<'_, events::Click>) + use<> {
    let intents = Rc::clone(intents);
    move |_| {
        intents.send(request.clone());
    }
}

/// Whether a channel belongs in the list under the filter box.
fn matches_filter(channel: &ChannelView, needle: &str) -> bool {
    needle.is_empty()
        || channel.login.to_lowercase().contains(needle)
        || channel.display_name.to_lowercase().contains(needle)
}

fn initials(display_name: &str) -> String {
    let mut initials = display_name
        .split_whitespace()
        .filter_map(|part| part.chars().next())
        .take(2)
        .collect::<String>();
    if initials.is_empty() {
        initials = display_name.chars().take(2).collect();
    }
    initials.to_uppercase()
}

const ICON_MINIMIZE: &str = r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 10 10"><path d="M0 5.5H10" stroke="currentColor" stroke-width="1" fill="none"/></svg>"#;
const ICON_MAXIMIZE: &str = r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 10 10"><rect x="0.5" y="0.5" width="9" height="9" rx="0.75" stroke="currentColor" stroke-width="1" fill="none"/></svg>"#;
const ICON_RESTORE: &str = r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 10 10"><rect x="2.7" y="0.7" width="6.6" height="6.6" stroke="currentColor" stroke-width="1" fill="none"/><rect x="0.7" y="2.7" width="6.6" height="6.6" stroke="currentColor" stroke-width="1" fill="#090e14"/></svg>"##;
const ICON_CLOSE: &str = r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 10 10"><path d="M1 1L9 9M9 1L1 9" stroke="currentColor" stroke-width="1.1" stroke-linecap="round" fill="none"/></svg>"#;
const ICON_PIN: &str = r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24"><path d="M9.5 2.5h5V9l4.5 6H5L9.5 9zM11 15h2v6.5h-2z" stroke="currentColor" stroke-width="1.5" fill="none"/></svg>"#;
const ICON_PIN_FILLED: &str = r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24"><path d="M9.5 2.5h5V9l4.5 6H5L9.5 9zM11 15h2v6.5h-2z" stroke="currentColor" stroke-width="1.5" fill="currentColor"/></svg>"#;
const ICON_PIN_SMALL: &str = r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24"><path d="M9.5 2.5h5V9l4.5 6H5L9.5 9zM11 15h2v6.5h-2z" stroke="currentColor" stroke-width="1.7" fill="none"/></svg>"#;
const ICON_PLAY: &str = r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 12 12"><path d="M2 1.5L10.5 6L2 10.5Z" fill="currentColor"/></svg>"#;
const ICON_SPEAKER: &str = r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24"><path d="M4 9v6h4l5 4V5L8 9H4z" fill="currentColor"/><path d="M16 8.5a5 5 0 0 1 0 7M18.5 6a8.5 8.5 0 0 1 0 12" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" fill="none"/></svg>"#;
const ICON_SPEAKER_MUTED: &str = r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24"><path d="M4 9v6h4l5 4V5L8 9H4z" fill="currentColor"/><path d="M4 4l16 16" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" fill="none"/></svg>"#;
const ICON_FS_EXPAND: &str = r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 16 16"><path d="M6 1H1v5M10 1h5v5M15 10v5h-5M6 15H1v-5" stroke="currentColor" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round" fill="none"/></svg>"#;
const ICON_FS_COMPRESS: &str = r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 16 16"><path d="M1 6h5V1M15 6h-5V1M10 15v-5h5M6 15v-5H1" stroke="currentColor" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round" fill="none"/></svg>"#;
const ICON_CHAT: &str = r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24"><path d="M21 11.5a8.38 8.38 0 0 1-.9 3.8 8.5 8.5 0 0 1-7.6 4.7 8.38 8.38 0 0 1-3.8-.9L3 21l1.9-5.7a8.38 8.38 0 0 1-.9-3.8 8.5 8.5 0 0 1 4.7-7.6 8.38 8.38 0 0 1 3.8-.9h.5a8.48 8.48 0 0 1 8 8z" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" fill="none"/></svg>"#;

#[cfg(test)]
mod tests {
    #[test]
    fn raids_and_hype_trains_leave_the_chat_in_time() {
        let raid = |goes_at_ms, gone| {
            Some(RaidView {
                target: 8,
                target_login: "other".to_owned(),
                target_display_name: "Other".to_owned(),
                viewers: 3,
                goes_at_ms,
                gone,
            })
        };
        assert!(shown_raid(raid(90_000, false), 0).is_some());
        assert!(shown_raid(raid(90_000, true), 100_000).is_some());
        assert!(shown_raid(raid(90_000, true), 150_000).is_none());
        assert!(shown_raid(raid(90_000, false), 150_000).is_none());

        let train = Some(HypeTrainView {
            level: 1,
            progress: 1,
            goal: 2,
            expires_at_ms: 1000,
            golden_kappa: false,
        });
        assert!(shown_train(train.clone(), 999).is_some());
        assert!(shown_train(train, 1000).is_none());
    }

    #[test]
    fn a_countdown_reaches_zero_when_the_time_is_up() {
        assert_eq!(countdown(61_000, 0), "01:01");
        assert_eq!(countdown(1, 0), "00:01");
        assert_eq!(countdown(0, 0), "00:00");
        assert_eq!(countdown(0, 5000), "00:00");
    }

    #[test]
    fn shared_chat_names_read_as_a_sentence() {
        let names = ["A", "B", "C"].map(str::to_owned);
        assert_eq!(name_list(&names[..1]), "A");
        assert_eq!(name_list(&names[..2]), "A and B");
        assert_eq!(name_list(&names), "A, B and C");
    }

    #[test]
    fn the_catch_up_floor_rises_when_audio_runs_dry_and_settles_back() {
        let start = std::time::Instant::now();
        let at = |seconds| start + Duration::from_secs(seconds);
        let mut catch_up = CatchUp::default();
        let first = catch_up.floor(at(0), 1);
        let raised = catch_up.floor(at(2), 4);
        assert!(raised > first, "a dry spell raises it");
        assert!((catch_up.floor(at(3), 4) - raised).abs() < 1e-9);
        assert!(catch_up.floor(at(30), 4) < raised, "and quiet lowers it");
    }

    use super::*;

    #[test]
    fn a_chosen_anchor_is_never_replaced_by_an_unchosen_channel() {
        let live = [1, 2, 3];
        assert_eq!(wall_order(&live, None, &[]), [1], "nothing chosen yet");
        assert_eq!(wall_order(&live, Some(2), &[3, 2]), [2, 3]);
        assert_eq!(wall_order(&live, Some(9), &[3]), [3], "the anchor ended");
        assert_eq!(wall_order(&live, Some(9), &[]), [0; 0]);
        assert_eq!(wall_order(&live, None, &[3]), [1, 3]);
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

    #[test]
    fn unread_messages_are_counted_in_a_full_ring() {
        let ring = |ids: std::ops::Range<i64>| -> Vec<ChatMessageView> {
            ids.map(|id| message(&id.to_string(), id)).collect()
        };
        assert_eq!(unread_since(&ring(0..3), None), 3);
        // Two more arrived and the two oldest left: the length did not change.
        let seen = ("199".to_owned(), 199);
        assert_eq!(unread_since(&ring(2..202), Some(&seen)), 2);
        assert_eq!(unread_since(&ring(0..200), Some(&seen)), 0);
        // The message last seen has left the ring.
        let seen = ("local:1".to_owned(), 150);
        assert_eq!(unread_since(&ring(0..200), Some(&seen)), 49);
    }

    fn message(id: &str, sent_at_ms: i64) -> ChatMessageView {
        ChatMessageView {
            channel: 1,
            id: id.to_owned(),
            sender: siphon_shared::riffle::ChatUserView {
                seven_tv: None,
                id: 1,
                login: "alice".to_owned(),
                display_name: "Alice".to_owned(),
                color: None,
                badges: Vec::new(),
            },
            sent_at_ms,
            kind: ChatKind::Normal,
            text: String::new(),
            segments: Vec::new(),
            reply: None,
            bits: None,
            first_msg: false,
            deleted: false,
            source: None,
        }
    }

    #[test]
    fn ffz_wide_doubles_the_layout_width_up_to_the_cap() {
        let width = |width, height, effects| emote_size(width, height, effects).map(|size| size.0);
        assert_eq!(width(56, 56, 0), Some(26.0));
        assert_eq!(width(56, 56, FFZ_EFFECT_GROW_X), Some(52.0));
        assert_eq!(
            width(600, 56, FFZ_EFFECT_GROW_X),
            Some(CHAT_EMOTE_MAX_WIDTH)
        );
        assert_eq!(width(56, 0, FFZ_EFFECT_GROW_X), None);
        assert_eq!(
            emote_size(112, 56, FFZ_EFFECT_ROTATE),
            Some((CHAT_EMOTE_ROTATE_WIDTH, 15.0))
        );
        assert_eq!(emote_effects_transform(FFZ_EFFECT_GROW_X), None);
    }

    #[test]
    fn ffz_motions_exclude_each_other_as_ffz_does() {
        assert_eq!(
            motion_class(FFZ_EFFECT_APPEAR | FFZ_EFFECT_LEAVE),
            "fx-inout"
        );
        assert_eq!(motion_class(FFZ_EFFECT_ROTATE | FFZ_EFFECT_SLIDE), "");
        assert_eq!(motion_class(FFZ_EFFECT_SHAKE | FFZ_EFFECT_JAM), "fx-jam");
    }

    #[test]
    fn ffz_effects_combine_into_transform_and_filter() {
        assert_eq!(
            emote_effects_transform(FFZ_EFFECT_FLIP_X),
            Some("scale(-1, 1)".to_owned())
        );
        assert_eq!(
            emote_effects_transform(FFZ_EFFECT_FLIP_X | FFZ_EFFECT_GROW_X),
            Some("scale(-1, 1)".to_owned())
        );
        assert_eq!(emote_effects_transform(0), None);
        assert!(
            emote_effects_filter(FFZ_EFFECT_CURSED)
                .expect("cursed filter")
                .contains("grayscale(1)")
        );
        assert!(emote_effects_filter(FFZ_EFFECT_FLIP_X).is_none());
    }
}
