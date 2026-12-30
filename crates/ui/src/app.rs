//! The ZGUI view: client-side top bar, the Home desk, the Watch wall, and the
//! renderer setup.

use std::cell::Cell;
#[cfg(windows)]
use std::cell::OnceCell;
use std::cell::RefCell;
use std::collections::HashMap;
use std::collections::HashSet;
use std::num::NonZeroU16;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::Mutex;
#[cfg(windows)]
use std::sync::atomic::AtomicU32;
#[cfg(windows)]
use std::sync::atomic::Ordering;
use std::time::Duration;

use siphon_shared::riffle::APP_ID;
use siphon_shared::riffle::APP_NAME;
use siphon_shared::riffle::AutomaticReward;
use siphon_shared::riffle::BetResult;
use siphon_shared::riffle::ChannelRef;
use siphon_shared::riffle::ChannelRules;
use siphon_shared::riffle::ChannelView;
use siphon_shared::riffle::ChatBadge;
use siphon_shared::riffle::ChatColor;
use siphon_shared::riffle::ChatKind;
use siphon_shared::riffle::ChatMessageView;
use siphon_shared::riffle::ChatRoomStatus;
use siphon_shared::riffle::ChatRoomView;
use siphon_shared::riffle::ChatRow;
use siphon_shared::riffle::ChatRowId;
use siphon_shared::riffle::ChatSegment;
use siphon_shared::riffle::ChatUserView;
use siphon_shared::riffle::Config;
use siphon_shared::riffle::ConnHealth;
use siphon_shared::riffle::Delivery;
use siphon_shared::riffle::EmotePicture;
use siphon_shared::riffle::LogEntry;
use siphon_shared::riffle::LogLevel;
use siphon_shared::riffle::LoginPhase;
use siphon_shared::riffle::MessageId;
use siphon_shared::riffle::ModerationAction;
use siphon_shared::riffle::ModerationView;
use siphon_shared::riffle::PipelineState;
use siphon_shared::riffle::PipelineView;
use siphon_shared::riffle::PlaybackPosition;
use siphon_shared::riffle::QualityRef;
use siphon_shared::riffle::RecordingView;
use siphon_shared::riffle::RedemptionView;
use siphon_shared::riffle::Request;
use siphon_shared::riffle::RewardId;
use siphon_shared::riffle::StreamKey;
use siphon_shared::riffle::StreamPlayback;
use siphon_shared::riffle::VodView;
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
use siphon_shared::settings::ChatClientPrefs;
use siphon_shared::settings::ClientSettings;
use siphon_shared::settings::Speed;
use zgui::prelude::*;
use zgui::reactive::LocalStorage;
use zgui::reactive::Memo;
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
use crate::emote::Piece;
use crate::emote::compose;
use crate::format::format_ago;
use crate::format::format_bytes;
use crate::format::format_count;
use crate::format::format_uptime;
use crate::highlights::Card;
use crate::highlights::current;
use crate::highlights::neighbour;
use crate::riffle::IntentSender;
use crate::riffle::Opening;
use crate::riffle::UiEvent;
use crate::riffle::UiState;
use crate::riffle::followed_rows;
use crate::riffle::is_named;
use crate::settings::Display;
#[cfg(windows)]
use crate::tray::TrayAction;
use crate::window_renderer::Graphics;
use crate::window_renderer::Sleeper;
use crate::window_renderer::Sources;
use crate::window_renderer::WindowRenderer;

mod chat_list;
mod chat_rows;
mod cheer;
mod composer;
mod drops;
mod emotes;
mod follow;
mod hover;
mod identity;
mod layout;
mod mini;
mod player_menu;
mod poll;
mod preset_menu;
mod priorities;
mod raid;
mod recording;
mod recordings;
mod rewards;
mod settings_page;
mod sound;
mod sync;
mod tabs;
mod tray;
mod vods;
mod watch;

use self::chat_list::ChatListProps;
use self::chat_rows::Shown;
use self::chat_rows::by_blocked;
use self::chat_rows::shown;
use self::composer::ChatComposerProps;
use self::composer::SentHistory;
use self::drops::DropsPanelProps;
use self::hover::Hover;
use self::hover::HoverCardProps;
use self::hover::Named;
use self::poll::ChatPollProps;
use self::raid::ChatRaidProps;
use self::raid::RaidsUi;
use self::recording::Coverage;
use self::recording::SavedPiece;
use self::rewards::RewardsPanelProps;
use self::rewards::RewardsUi;
use self::rewards::effect_class;
use self::settings_page::SettingsDeskProps;
use self::settings_page::SettingsView;
use self::sound::Outputs;
use self::sync::SYNC_COLORS;
use self::sync::SyncGroup;
use self::sync::in_sync_group;
use self::tabs::Tab;
use self::tabs::TabBarProps;
use self::tabs::TabPill;
use self::tray::TrayUi;
use self::vods::PastBroadcast;
use self::watch::Playback;
use self::watch::Readout;
use self::watch::WallActionsProps;
use self::watch::WatchViewProps;
use crate::riffle::VodOpening;

/// Which workspace the window shows.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Home,
    Watch,
    Settings,
}

/// Which tab the right rail of Home shows.
#[derive(Clone, Copy, PartialEq, Eq)]
enum RailTab {
    Recordings,
    Drops,
    Notifications,
}

/// Lanes being decoded: one player per wall tile, owned by the window (`run`), not `UiState` — a
/// player is a thread and an audio stream, not protocol state. Every
/// wall player is rendered; audibility follows the per-stream Mute/Solo
/// mixer toggles (mute zeroes output but keeps the transport running).
struct WatchState {
    tiles: HashMap<StreamKey, Tile>,
    /// Where the streams that closed while paused go on.
    paused_at: HashMap<u64, WantedSeek>,
    /// When a stream that just failed may be opened again.
    retry_at: HashMap<StreamKey, std::time::Instant>,
    /// Why a stream last failed, shown on its tile until its next frame.
    failures: HashMap<u64, String>,
}

impl WatchState {
    fn new() -> Self {
        Self {
            tiles: HashMap::new(),
            paused_at: HashMap::new(),
            retry_at: HashMap::new(),
            failures: HashMap::new(),
        }
    }

    /// Notes why a stream could not go on, and holds it back for a moment.
    fn fail(&mut self, key: &StreamKey, failure: String) {
        tracing::warn!(target: "media", channel = key.channel, "{failure}");
        self.retry_at
            .insert(key.clone(), std::time::Instant::now() + REOPEN_DELAY);
        self.failures.insert(key.channel, failure);
    }

    fn tile_mut(&mut self, channel: u64) -> Option<(&StreamKey, &mut Tile)> {
        self.tiles
            .iter_mut()
            .find(|(key, _)| key.channel == channel)
    }
}

/// What one tick sees of the wall, looked up once for all its streams.
struct Look {
    /// The members that are live.
    live: Vec<u64>,
    /// The streams with a picture (see [`Wall::shown_of`]).
    shown: Vec<u64>,
    /// The one of them that comes before the others.
    main: Option<u64>,
    /// The live edge the daemon reports of each channel, in milliseconds.
    edges: HashMap<u64, u64>,
}

/// One stream being decoded.
#[allow(clippy::struct_excessive_bools, reason = "each is its own small state")]
struct Tile {
    player: crate::decode::Player,
    /// When it was opened: the grace window before the daemon's lane row
    /// exists (attach resolves variants and spawns the pipeline).
    opened_at: std::time::Instant,
    /// Whether the lane row has been seen: only its later disappearance
    /// means the lane is gone (before that, absence is just slow attach).
    saw_lane: bool,
    /// Where the user wants to be, not sent yet: more key presses may follow.
    wanted_seek: Option<WantedSeek>,
    /// A seek sent, awaiting its `StreamStarted`.
    pending_seek: Option<PendingSeek>,
    /// Whether the last seek went to a place behind the live edge.
    sought_back: bool,
    /// Whether it opened to go on from a place, and its seek there is not sent
    /// yet. It makes no sound until then.
    arriving: bool,
    edge: LiveEdge,
    /// How far behind live it was when the controls last looked, and when.
    lag: Option<(std::time::Instant, u64)>,
    last_heartbeat: std::time::Instant,
    /// What the daemon was last told of it.
    wish: Wish,
    last_sent_ms: Option<i64>,
    /// How fast it played by the last heartbeat.
    last_rate: f32,
    /// Set while it is paused.
    pause: Option<Pause>,
    /// Where a recording was when it last moved, and when.
    moved: Option<(std::time::Instant, u64)>,
    /// A recording that played to its end, where it was paused. It starts over
    /// when it plays on.
    finished: bool,
    /// Catch-up servo state (see [`CatchUp`]).
    catch_up: CatchUp,
    /// The last [`Tile::audio_gaps`].
    known_gaps: u64,
}

impl Tile {
    fn new(player: crate::decode::Player, wish: Wish) -> Self {
        let now = std::time::Instant::now();
        Self {
            player,
            opened_at: now,
            saw_lane: false,
            wanted_seek: None,
            pending_seek: None,
            sought_back: false,
            arriving: false,
            edge: LiveEdge::default(),
            lag: None,
            last_heartbeat: now,
            wish,
            last_sent_ms: None,
            last_rate: 1.0,
            pause: None,
            moved: None,
            finished: false,
            catch_up: CatchUp::default(),
            known_gaps: 0,
        }
    }

    /// How many times its audio had a gap or lost a part.
    fn audio_gaps(&self) -> u64 {
        let stats = self.player.stats();
        stats.underruns.saturating_add(stats.audio_samples_dropped)
    }

    /// Whether it plays at normal speed with no seek on its way, so that a
    /// sync group can measure it.
    fn is_steady(&self) -> bool {
        self.wanted_seek.is_none()
            && self.pending_seek.is_none()
            && self.pause.is_none()
            && (self.catch_up.current_speed - 1.0).abs() <= f32::EPSILON
            && self.player.has_started()
    }

    /// Where it is playing, in broadcast milliseconds.
    fn position_ms(&self) -> Option<u64> {
        if self.pause.is_some() {
            // The picture on screen. After a seek the sound starts before it.
            return self.player.last_put_pts();
        }
        self.player
            .position()
            .and_then(|ms| u64::try_from(ms).ok())
            .or_else(|| self.player.last_put_pts())
    }

    /// The seek that puts this stream's successor where it was. Live needs
    /// none: that is where a stream opens.
    fn resume(&self, now: std::time::Instant) -> Option<WantedSeek> {
        let target = self
            .wanted_seek
            .map(|wanted| wanted.target)
            .or(self.pending_seek)
            .or_else(|| {
                (self.sought_back || self.pause.is_some())
                    .then(|| self.position_ms().map(PendingSeek::Precise))
                    .flatten()
            });
        target
            .filter(|target| *target != PendingSeek::LiveEdge)
            .map(|target| WantedSeek { target, due: now })
    }
}

/// A paused stream. For a moment the player holds what arrives, so that it can
/// play on at once. After that the daemon is asked to stop sending, and playing on
/// is a seek to the same place.
#[derive(Clone, Copy)]
struct Pause {
    /// When it was paused, or last sought since.
    since: std::time::Instant,
    /// Whether the daemon was asked to stop sending.
    parked: bool,
}

/// How long a paused stream still receives.
const PAUSE_HOLD: Duration = Duration::from_secs(5);

/// The live edge as it moves between the updates that report it. It comes a
/// segment at a time, and a delay measured against that would swing by seconds.
#[derive(Default)]
struct LiveEdge {
    seen: Option<(std::time::Instant, u64)>,
}

impl LiveEdge {
    /// The edge now, in broadcast milliseconds, when `reported` is the newest.
    fn at(&mut self, now: std::time::Instant, reported: u64) -> u64 {
        /// Further ahead of the reports than this, the stream has stalled.
        const STALLED_MS: u64 = 10_000;
        if let Some((since, edge)) = self.seen {
            // A little slow, so that one early report does not count forever.
            let elapsed = now.duration_since(since).mul_f64(0.998).as_millis();
            let expected = edge.saturating_add(u64::try_from(elapsed).unwrap_or(u64::MAX));
            if expected > reported && expected - reported < STALLED_MS {
                return expected;
            }
        }
        self.seen = Some((now, reported));
        reported
    }
}

/// How often the controls look again at whether a stream is live or behind. The
/// delay they show follows every frame (see [`Readout`]), and this keeps up with
/// it where no frame arrives.
const LAG_REFRESH: Duration = Duration::from_millis(500);

/// How long a stream may take to get its lane row.
const OPEN_GRACE: Duration = Duration::from_secs(15);
/// How long a seek waits for the first media of a stream that just opened.
const FIRST_MEDIA: Duration = Duration::from_secs(5);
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
    wall: Wall,
    device: Rc<RefCell<Option<Arc<crate::decode::HwDevice>>>>,
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// The playback a lane is opened with, or a report of where it is.
const fn playback_at(position: PlaybackPosition, wish: Wish, rate: f32) -> StreamPlayback {
    StreamPlayback {
        position,
        rate,
        // Zero is no limit. With any other, the daemon sends no further ahead of
        // the position than that.
        buffer_ms: if wish.parked { 1 } else { 0 },
        adaptive: wish.adaptive,
        focused: wish.focused,
        lines: wish.lines,
    }
}

/// What a stream is to be served, and what it may be served when the connection
/// is short of room.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Wish {
    /// Its quality is on Auto.
    adaptive: bool,
    /// It is the one being watched, and not one beside it.
    focused: bool,
    /// The lines of picture its tile has a use for, or all.
    lines: Option<NonZeroU16>,
    /// It is paused, and needs nothing now.
    parked: bool,
}

/// The catch-up controller: keeps the least media there is to play, over the last
/// few seconds, near a small target by steering playback tempo
/// ([`catch_up_speed`] and a hysteresis deadzone). It decides again with every
/// tick.
///
/// Media comes in pieces, up to a whole segment at once, so how much there is
/// goes up and down all the time. The least of it does not, and is what the
/// sound would run dry by.
struct CatchUp {
    enabled: bool,
    correction_active: bool,
    current_speed: f32,
    /// The speed before the 0.01 step, which climbs too little in one tick to
    /// pass it.
    ramp: f64,
    /// The media there was to play, in seconds, with `gained` added: that makes
    /// a sample from before a change of speed comparable with one after it.
    samples: std::collections::VecDeque<(std::time::Instant, f64)>,
    /// The seconds played beyond normal speed.
    gained: f64,
    /// The media that should always be left, in seconds.
    floor: f64,
    /// The player's underrun count when last seen.
    underruns: Option<u64>,
    /// When the floor last moved.
    floor_moved: Option<std::time::Instant>,
    /// Since when it has been too far behind to start by itself.
    far_since: Option<std::time::Instant>,
}

// Playback stays as close to the newest media as it can. The floor starts low and
// rises each time the audio runs dry.
const CATCH_UP_FLOOR_START: f64 = 0.15;
const CATCH_UP_FLOOR_STEP: f64 = 0.1;
const CATCH_UP_FLOOR_MAX: f64 = 1.5;
/// A floor raised by a network hiccup comes back down after this long without
/// another.
const CATCH_UP_FLOOR_DECAY: Duration = Duration::from_secs(20);
const CATCH_UP_MIN_SPEED: f64 = 0.9;
/// What the speed nears a few seconds behind live, however fast it may get.
const CATCH_UP_NEAR_SPEED: f64 = 1.5;
/// How far behind the target, in seconds, half of that extra speed is used.
/// Together they make ten seconds take about thirty to catch up.
const CATCH_UP_HALF_SPEED_AT: f64 = 2.0;
/// Further behind the target than this, in seconds, the speed goes on to the
/// fastest that Settings allows.
const CATCH_UP_FAR: f64 = 10.0;
/// How much further that takes: at once this much, two thirds of the rest is used,
/// and at twice this much nearly all of it.
const CATCH_UP_FAR_SPREAD: f64 = 60.0;
/// The most the speed may climb in a second, as a part of what it is, so that it
/// does not jump when catch-up starts. It may fall at once: the media could be
/// running out.
const CATCH_UP_RISE_PER_SECOND: f64 = 0.25;
/// A speed the user picked slows down to normal over the last seconds before live:
/// it is never more than normal plus the seconds left divided by this.
const PICKED_SLOWS_OVER: f64 = 4.0;
/// With this much media left, in seconds, it takes no look at how it comes in to
/// know that there is enough.
const CATCH_UP_PLENTY: f64 = 10.0;
const CATCH_UP_DEADZONE_OUTER: f64 = 0.08;
const CATCH_UP_DEADZONE_INNER: f64 = 0.02;
/// How much of the way the media goes up and down is added to the outer one: no
/// two segments are equally late.
const CATCH_UP_DEADZONE_SWING: f64 = 0.1;
/// How far back the least is looked for: longer than a segment, so that there is
/// always the end of one in it.
const CATCH_UP_WINDOW: Duration = Duration::from_secs(4);
/// How long to look before the first change of speed: about a segment.
const CATCH_UP_FIRST_LOOK: Duration = Duration::from_secs(2);
/// How much of the way the media goes up and down is kept on top of the floor.
/// Whole segments are late by more than small pieces are.
const CATCH_UP_SWING_KEPT: f64 = 0.2;
/// The most that way counts for, in seconds: more is a stall and not a segment.
const CATCH_UP_SWING_MAX: f64 = 2.0;
/// How long the sound has to run dry, or the stream to be far behind, to count
/// again.
const CATCH_UP_SPELL: Duration = Duration::from_secs(1);
/// Listed media this far past the newest received is still to be downloaded, and
/// does count as there. Closer than that it is a segment on its way.
const CATCH_UP_ON_ITS_WAY: f64 = 3.0;

/// This many seconds behind live counts as there, to say when that will be.
const CAUGHT_UP: f64 = 1.0;

/// How fast a stream behind live is played.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Pace {
    /// The further behind, the faster, up to this.
    UpTo(Speed),
    /// This fast until shortly before live.
    Picked(Speed),
}

impl Pace {
    /// The tempo for playing `error` seconds further behind live than wanted. It
    /// eases off towards the target.
    fn speed(self, error: f64) -> f64 {
        if error <= 0.0 {
            // As steep below the target as just above it.
            return ((CATCH_UP_NEAR_SPEED - 1.0) / CATCH_UP_HALF_SPEED_AT)
                .mul_add(error, 1.0)
                .max(CATCH_UP_MIN_SPEED);
        }
        match self {
            Self::UpTo(top) => {
                let top = top.factor();
                let near = top.min(CATCH_UP_NEAR_SPEED) - 1.0;
                let far = (top - CATCH_UP_NEAR_SPEED).max(0.0);
                let beyond = (error - CATCH_UP_FAR).max(0.0) / CATCH_UP_FAR_SPREAD;
                let far = far * (1.0 - (-beyond * beyond).exp());
                near.mul_add(error / (error + CATCH_UP_HALF_SPEED_AT), 1.0 + far)
            }
            Self::Picked(speed) => speed.factor().min(1.0 + error / PICKED_SLOWS_OVER),
        }
    }

    /// The seconds until a stream `behind` seconds behind live is [`CAUGHT_UP`].
    /// Live moves on meanwhile, so only what the speed has over normal gains on it,
    /// and that is less and less towards the end.
    fn time_to_live(self, behind: f64) -> f64 {
        const STEPS: u32 = 100;
        if behind <= CAUGHT_UP {
            return 0.0;
        }
        // Every step is the same part of what is left before it.
        let ratio = (behind / CAUGHT_UP).powf(1.0 / f64::from(STEPS));
        let mut left = CAUGHT_UP;
        let mut seconds = 0.0;
        for _ in 0..STEPS {
            let step = left * (ratio - 1.0);
            seconds += step / (self.speed(left + step / 2.0) - 1.0);
            left += step;
        }
        seconds
    }
}

impl Default for CatchUp {
    fn default() -> Self {
        Self {
            enabled: false,
            correction_active: true,
            current_speed: 1.0,
            ramp: 1.0,
            samples: std::collections::VecDeque::new(),
            gained: 0.0,
            floor: CATCH_UP_FLOOR_START,
            underruns: None,
            floor_moved: None,
            far_since: None,
        }
    }
}

/// Whether a stream is kept at the live edge by playing it faster.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum CatchUpWish {
    /// By itself, unless it is in a sync group: what keeps those together is
    /// that they all play at normal speed.
    #[default]
    Auto,
    /// The user turned it on, and it runs from however far behind. That lasts
    /// until it is there.
    On,
    /// The stream is where the user went back to, or too far behind to play
    /// all of it fast.
    Held,
    /// The user turned it off.
    Off,
    /// The user picked a speed. A faster one than normal lasts until the stream is
    /// at the live edge, and a past broadcast plays at any to its end.
    At(Speed),
}

impl CatchUpWish {
    fn runs(self, grouped: bool) -> bool {
        match self {
            Self::Auto => !grouped,
            Self::On => true,
            Self::Held | Self::Off => false,
            Self::At(speed) => speed > Speed::NORMAL,
        }
    }

    /// The speed the user picked, or normal.
    const fn picked(self) -> Speed {
        match self {
            Self::At(speed) => speed,
            _ => Speed::NORMAL,
        }
    }

    fn toggled(self, grouped: bool) -> Self {
        if self.runs(grouped) {
            Self::Off
        } else {
            Self::On
        }
    }

    /// After the user went to a place in the stream.
    const fn sought(self, target: PendingSeek) -> Self {
        match (self, target) {
            (Self::Off, _) => Self::Off,
            (_, PendingSeek::LiveEdge) => Self::Auto,
            (Self::At(speed), PendingSeek::Precise(_)) => Self::At(speed),
            (_, PendingSeek::Precise(_)) => Self::Held,
        }
    }
}

/// Further behind the target than this, in seconds, catch-up does not start by
/// itself.
const CATCH_UP_AUTO_WITHIN: f64 = 30.0;

impl CatchUp {
    /// Enables the servo: starts looking for an outer-deadzone error.
    fn enable(&mut self) {
        if !self.enabled {
            self.enabled = true;
            self.correction_active = true;
            self.samples.clear();
            self.underruns = None;
        }
    }

    /// Moves the floor by whether the audio ran dry since the last
    /// look, and returns it.
    fn floor(&mut self, now: std::time::Instant, underruns: u64) -> f64 {
        let moved = *self.floor_moved.get_or_insert(now);
        if self.underruns.is_some_and(|seen| underruns > seen) {
            // One raise per dry spell, however many callbacks it spans.
            if now.saturating_duration_since(moved) >= CATCH_UP_SPELL {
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

    /// Whether it has been too far behind for a whole spell. One look
    /// is not enough: a seek's answer takes a moment to move the playhead.
    fn stays_far(&mut self, now: std::time::Instant, far: bool) -> bool {
        if !far {
            self.far_since = None;
            return false;
        }
        let since = *self.far_since.get_or_insert(now);
        now.saturating_duration_since(since) >= CATCH_UP_SPELL
    }

    /// Whether it is where it should be and plays at normal speed.
    fn is_there(&self) -> bool {
        self.enabled && !self.correction_active && !self.samples.is_empty()
    }

    /// Disables the servo and plays at one speed, which is returned when it is a
    /// new one.
    fn hold(&mut self, speed: Speed) -> Option<f32> {
        let factor = speed.factor() as f32;
        let changes = self.enabled || (self.current_speed - factor).abs() > 1e-3;
        self.enabled = false;
        self.correction_active = false;
        self.current_speed = factor;
        self.ramp = speed.factor();
        self.samples.clear();
        changes.then_some(factor)
    }

    /// One observation of the seconds of media there are to play. Returns the
    /// new speed when it changed by more than a 0.01 step.
    fn update(
        &mut self,
        now: std::time::Instant,
        remaining: f64,
        underruns: u64,
        pace: Pace,
    ) -> Option<f32> {
        if !self.enabled {
            return None;
        }
        let floor = self.floor(now, underruns);
        let since_last = self
            .samples
            .back()
            .map_or(Duration::ZERO, |(at, _)| now.saturating_duration_since(*at));
        if since_last > CATCH_UP_WINDOW {
            // It was paused.
            self.samples.clear();
        }
        let faster = f64::from(self.current_speed) - 1.0;
        self.gained = faster.mul_add(since_last.as_secs_f64(), self.gained);
        self.samples.push_back((now, remaining + self.gained));
        while self
            .samples
            .front()
            .is_some_and(|(at, _)| now.saturating_duration_since(*at) > CATCH_UP_WINDOW)
        {
            self.samples.pop_front();
        }
        let looked_for = self
            .samples
            .front()
            .map_or(Duration::ZERO, |(at, _)| now.saturating_duration_since(*at));
        if looked_for < CATCH_UP_FIRST_LOOK && remaining < CATCH_UP_PLENTY {
            return None;
        }
        let (least, most) = self.samples.iter().fold(
            (f64::INFINITY, f64::NEG_INFINITY),
            |(least, most), (_, value)| (least.min(*value), most.max(*value)),
        );
        let swing = (most - least).min(CATCH_UP_SWING_MAX);
        let error = least - self.gained - CATCH_UP_SWING_KEPT.mul_add(swing, floor);
        let abs_error = error.abs();
        if self.correction_active && abs_error <= CATCH_UP_DEADZONE_INNER {
            self.correction_active = false;
            self.ramp = 1.0;
            if (self.current_speed - 1.0).abs() > 1e-3 {
                self.current_speed = 1.0;
                return Some(1.0);
            }
            return None;
        }
        self.correction_active |=
            abs_error >= CATCH_UP_DEADZONE_SWING.mul_add(swing, CATCH_UP_DEADZONE_OUTER);
        let wanted = if self.correction_active {
            pace.speed(error)
        } else {
            1.0
        };
        let highest = match pace {
            Pace::UpTo(_) => {
                self.ramp.max(1.0) * (since_last.as_secs_f64() * CATCH_UP_RISE_PER_SECOND + 1.0)
            }
            Pace::Picked(_) => f64::INFINITY,
        };
        self.ramp = wanted.min(highest);
        let speed = self.ramp as f32;
        if (self.current_speed - speed).abs() <= 0.01 {
            return None;
        }
        self.current_speed = speed;
        Some(speed)
    }
}

/// A seek the user asked for, sent once no further key press moved it.
#[derive(Clone, Copy)]
struct WantedSeek {
    target: PendingSeek,
    due: std::time::Instant,
}

/// How long a seek waits for the next key press. Each one sent makes the daemon
/// download a piece of the archive.
const SEEK_SETTLE: Duration = Duration::from_millis(250);

/// How long after a heartbeat a new speed may cause the next one.
const RATE_REST: Duration = Duration::from_millis(250);

/// A seek this close to the live edge goes to it.
const LIVE_SNAP_MS: u64 = 4_000;

/// A seek to the end of a recording leaves this much of it.
const RECORDING_TAIL_MS: u64 = 1_000;

/// How long the clock stands still at the end of a recording before it is over,
/// and how far from the end that may be.
const RECORDING_ENDED: Duration = Duration::from_millis(500);
const RECORDING_SHORT_MS: u64 = 3_000;

/// A seek in flight, awaiting the daemon's `StreamStarted` reply.
#[derive(Clone, Copy, PartialEq, Eq)]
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
            .taps
            .borrow_mut()
            .insert(key.channel, player.tap());
        self.wall.invalidate_member(key.channel);
        let wish = self.wish(key.channel, main);
        let mut tile = Tile::new(player, wish);
        let position = if key.is_past() {
            let pts_ms = self.wall.past_at.get();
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
            adaptive: self.wall.past.with_untracked(Option::is_none)
                && self
                    .wall
                    .quality
                    .with_untracked(|picked| !picked.contains_key(&id)),
            focused: main == Some(id),
            lines: self.wall.lines_of(id),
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
    fn start(&self, id: u64) {
        if self.wall.past.with_untracked(Option::is_some) {
            self.wall.set_past(None);
            self.wall.set_paused(id, false);
        }
        self.wall.browse.set(None);
        let channels = self.state.channels.get_untracked();
        self.wall.promote(&channels, id);
        // A video that fills the screen makes way for the one asked for.
        if self.wall.filled.with_untracked(Option::is_some) {
            self.wall.filled.set(Some(id));
        }
        self.wall.mini_stream.set(Some(id));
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

    /// Plays a past broadcast from its start, in place of the wall. The tick opens
    /// it.
    fn play(&self, past: PastBroadcast) {
        let key = self.wall.past_key(&past);
        let playing = self
            .wall
            .past
            .with_untracked(|playing| playing.as_ref() == Some(&past));
        let refused = self.state.unplayable.borrow_mut().remove(&key).is_some();
        if !playing || refused {
            tracing::info!(target: "media", broadcast = past.stream_id(), "play a past broadcast");
            self.wall.past_at.set(past.start_ms);
            self.wall.past_chat.set(true);
            self.wall.set_past(Some(past));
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
        self.wall.paused.set(HashSet::new());
        self.wall.playback.set(Rc::new(HashMap::new()));
    }

    /// Takes a stream off the wall, or closes the recording that plays in its
    /// place. Watching stops with the last one.
    fn remove(&self, id: u64) {
        let channels = self.state.channels.get_untracked();
        if self.wall.past.with_untracked(Option::is_some) {
            self.wall.set_paused(id, false);
            // Back to where it was picked.
            if self
                .wall
                .past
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
    fn seek_live(&self, id: u64) {
        self.want_seek(id, |_, _| Some(PendingSeek::LiveEdge));
        if self.wall.past.with_untracked(Option::is_none) {
            self.wall.set_paused(id, false);
        }
    }

    /// Pauses a recording that has played to its end.
    fn finish(&self, key: &StreamKey, tile: &mut Tile) {
        let Some(recording) = self.wall.past.get_untracked() else {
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
                if let Some(speed) = tile.catch_up.hold(Speed::NORMAL) {
                    tile.player.set_speed(speed);
                }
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
                    && let Some(recording) = self.wall.past.get_untracked()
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
    fn seek_by(&self, id: u64, delta: i64) {
        self.want_seek(id, |position, edge| {
            Some(seek_target(position?.saturating_add_signed(delta), edge))
        });
    }

    /// Seeks one stream to a position in its broadcast.
    fn seek_to(&self, id: u64, target_ms: u64) {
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
        let recording = self.wall.past.get_untracked().filter(|_| key.is_past());
        if let Some(target) = target(position, edge.filter(|_| recording.is_none())) {
            // After the end there is something to play again.
            if std::mem::take(&mut tile.finished) {
                self.wall.set_paused(id, false);
            }
            tile.wanted_seek = Some(WantedSeek {
                target: recording.map_or(target, |recording| {
                    let target_ms = match target {
                        PendingSeek::Precise(target_ms) => target_ms,
                        PendingSeek::LiveEdge => recording.end_ms,
                    };
                    PendingSeek::Precise(within(&recording, target_ms))
                }),
                due: std::time::Instant::now() + SEEK_SETTLE,
            });
            if !key.is_past() {
                let wish = self.wall.catch_up_wish(id);
                self.wall.set_catch_up(id, wish.sought(target));
            }
        }
    }

    /// The live edge the daemon reports of each channel it fetches.
    fn listed_edges(&self) -> HashMap<u64, u64> {
        let mut edges = HashMap::new();
        self.state.pipelines.with_untracked(|pipelines| {
            for pipeline in pipelines.iter() {
                pipeline.with_untracked(|pipeline| {
                    if let Some(edge_ms) = pipeline.live_edge_ms {
                        edges.entry(pipeline.key.channel).or_insert(edge_ms);
                    }
                });
            }
        });
        edges
    }

    /// The newest broadcast position there is to play. Media received can be
    /// ahead of what the playlist lists, which is in `edges` (see
    /// [`Self::listed_edges`]). A recording has an end instead.
    fn live_edge(&self, key: &StreamKey, tile: &Tile, edges: &HashMap<u64, u64>) -> Option<u64> {
        if key.is_past() {
            let recording = self.wall.past.get_untracked()?;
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
        let due = |wanted: &mut WantedSeek| wanted.due <= std::time::Instant::now();
        let Some(WantedSeek { target: seek, .. }) = tile.wanted_seek.take_if(due) else {
            return;
        };
        tile.sought_back = seek != PendingSeek::LiveEdge;
        tile.arriving = false;
        if let Some(pause) = &mut tile.pause {
            pause.since = std::time::Instant::now();
            if std::mem::take(&mut pause.parked) {
                // Before the seek: the daemon must be sending again by then.
                self.heartbeat(key, tile, look);
            }
        }
        let (discard, target) = match seek {
            PendingSeek::Precise(pts_ms) => (Some(pts_ms), PlaybackPosition::Absolute { pts_ms }),
            PendingSeek::LiveEdge => (None, PlaybackPosition::Live),
        };
        // The last seek's answer must not be taken for this one's.
        self.state.started.borrow_mut().remove(key);
        tile.pending_seek = Some(seek);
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

    /// One watch tick (every 250 ms idle, every 16 ms while a lane is
    /// watched, the cadence that paces presented frames, see `arm_watch`):
    /// publishes the tile rects for the renderer, opens and closes tiles to
    /// match the wall, applies a seek's `StreamStarted`, steers catch-up,
    /// sends the playback heartbeat and refreshes what each tile's controls show.
    fn tick(&self) {
        let look = self.look();
        let shown = &look.shown;
        for id in shown {
            self.wall.recall_volume(*id);
        }
        self.wall.save_rested_volumes();
        self.wall.outputs.refresh();
        self.publish_rects(shown);
        let gpu_stuck = crate::renderer::gpu_is_stuck();
        if self.wall.gpu_stuck.get_untracked() != gpu_stuck {
            self.wall.gpu_stuck.set(gpu_stuck);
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
        let mut waiting = false;
        for (key, tile) in &mut current.tiles {
            self.tend(key, tile, &look);
            waiting |= tile.player.slot().is_waiting();
        }
        self.wall
            .run_sync(&self.state.channels.get_untracked(), |id| {
                let mut tiles = current.tiles.iter();
                tiles
                    .find(|(key, _)| key.channel == id)
                    .map(|(_, tile)| tile.is_steady())
            });
        self.report(&mut current, &look, waiting);
        // Only a draw takes a frame from its slot, and only a change on screen
        // makes ZGUI draw.
        if waiting && self.mode.get_untracked() == Mode::Watch {
            self.wall.frame_pulse.update(|pulse| *pulse = !*pulse);
        }
        *self.watch.borrow_mut() = Some(current);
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
            self.wall.invalidate_member(key.channel);
        }
        self.heartbeat(key, tile, look);
    }

    /// Every wall tile's rect, for the renderer's per-tile video passes.
    /// Outside the Watch workspace no tile is on screen, so the rects clear
    /// and the underlays rest (players keep decoding and sounding).
    fn publish_rects(&self, live: &[u64]) {
        let mut rects = HashMap::new();
        if self.mode.get_untracked() == Mode::Watch {
            for (id, node) in self.wall.tile_surfaces() {
                if live.contains(&id)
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

    /// Matches the players to the wall: every live member gets one, and one whose
    /// channel left the wall or whose lane ended is closed. An ended lane is opened again after
    /// [`REOPEN_DELAY`] for as long as its channel stays on the wall. A stream
    /// whose quality was changed is opened in the new one before the old one
    /// closes: the daemon forgets a channel nobody watches. A paused stream keeps
    /// its quality until it plays on, and one that closed while paused stays
    /// closed until then.
    fn reconcile(&self, current: &mut WatchState, look: &Look) {
        let now = std::time::Instant::now();
        let shown = look.shown.as_slice();
        // The live streams wait behind a recording.
        let kept = |id: &u64| look.live.contains(id) || shown.contains(id);
        self.wall.keep_paused(kept);
        current.paused_at.retain(|id, _| kept(id));
        let key_of = |current: &WatchState, id: u64| {
            let paused = self.wall.is_paused(id);
            let mut open = current
                .tiles
                .keys()
                .filter(|key| paused && key.channel == id);
            open.next()
                .cloned()
                .unwrap_or_else(|| self.wall.stream_key(id))
        };
        let desired: Vec<StreamKey> = shown.iter().map(|id| key_of(current, *id)).collect();
        let audible = audible_ids(&self.wall, shown);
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
                tile.player.set_gain(self.wall.gain_for(key.channel));
                tile.player.set_pan(self.wall.pan_for(key.channel));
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
    fn close_pictures(&self) {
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
    fn open_pictures(&self) {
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
    fn tick_in_tray(&self) -> bool {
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
        let Some(started) = self.state.started.borrow_mut().remove(key) else {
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
        let grouped = self
            .wall
            .groups
            .with_untracked(|groups| in_sync_group(groups, key.channel));
        let player = &tile.player;
        let speed = if !key.is_past() && wish.runs(grouped) {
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
            let far = wish == CatchUpWish::Auto && remaining > CATCH_UP_AUTO_WITHIN;
            let seeking = tile.wanted_seek.is_some() || tile.pending_seek.is_some();
            if tile.catch_up.stays_far(now, far && !seeking) {
                self.wall.set_catch_up(key.channel, CatchUpWish::Held);
            }
            let speed = if far {
                tile.catch_up.hold(Speed::NORMAL)
            } else {
                let pace = self.wall.pace(wish);
                tile.catch_up.enable();
                tile.catch_up
                    .update(now, remaining, player.stats().underruns, pace)
            };
            let until_live = matches!(wish, CatchUpWish::On | CatchUpWish::At(_));
            if until_live && !grouped && !seeking && tile.catch_up.is_there() {
                self.wall.set_catch_up(key.channel, CatchUpWish::Auto);
            }
            if let Some(speed) = speed {
                tracing::debug!(
                    target: "media",
                    channel = key.channel,
                    speed,
                    remaining,
                    "catch-up speed"
                );
            }
            speed
        } else {
            tile.catch_up.hold(wish.picked())
        };
        if let Some(speed) = speed {
            player.set_speed(speed);
            if (speed - 1.0).abs() > f32::EPSILON {
                // It drifts away from the delay its sync group measured.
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
            tile.catch_up.current_speed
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
            playback: playback_at(reported, wish, tile.catch_up.current_speed),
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
        tile.last_rate = tile.catch_up.current_speed;
        tile.wish = wish;
        tile.last_sent_ms = position;
    }

    /// Asks for the chat at where the past broadcast is, while the chat is shown.
    fn follow_past_chat(&self, position_ms: u64) {
        let hidden = self.wall.chat_closed.get_untracked() && !self.wall.chat_open.get_untracked();
        if hidden {
            return;
        }
        let asked = self.wall.past.with_untracked(|past| {
            let past = past.as_ref()?;
            let broadcast = (past.channel(), past.stream_id());
            Some((broadcast, past.on_air_ms(position_ms)))
        });
        if let Some((broadcast, at_ms)) = asked {
            let chat = &self.state.vods.chat;
            chat.follow(broadcast, position_ms, at_ms, &self.intents);
        }
    }

    /// Publishes what each tile's controls show, when it changed. The readouts go
    /// with the frames, as `drawing` says one is about to be drawn: on their own
    /// they would keep the window redrawing.
    fn report(&self, current: &mut WatchState, look: &Look, drawing: bool) {
        let mut playback = HashMap::new();
        let mut readouts = HashMap::new();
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
            let recording = self.wall.past.get_untracked().filter(|_| key.is_past());
            if recording.is_some()
                && let Some(position) = position
            {
                self.wall.past_at.set(position);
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
                    tile.catch_up.current_speed,
                    position,
                    edge,
                    lag_ms.map(|lag_ms| {
                        let pace = self.wall.pace(self.wall.catch_up_wish(id));
                        pace.time_to_live(lag_ms as f64 / 1000.0)
                    }),
                ),
            );
            let start_ms = recording.map(|recording| recording.start_ms);
            playback.insert(
                id,
                Playback::new(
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
                .sound_only(tile.player.is_sound_only()),
            );
        }
        for (id, failure) in &current.failures {
            playback
                .entry(*id)
                .or_insert_with(Playback::default)
                .failure = Some(failure.clone());
        }
        if self
            .wall
            .playback
            .with_untracked(|shown| **shown != playback)
        {
            self.wall.playback.set(Rc::new(playback));
        }
        if refresh
            && self
                .wall
                .readouts
                .with_untracked(|shown| *shown != readouts)
        {
            self.wall.readouts.set(readouts);
        }
    }
}

/// Where a seek to `target_ms` goes.
fn seek_target(target_ms: u64, edge_ms: Option<u64>) -> PendingSeek {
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
fn subject(shown: &[u64], pointed: Option<u64>, primary: &[u64]) -> Option<u64> {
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
/// While a lane is watched the tick is the frame pacer: it flips
/// `Wall::frame_pulse` while a slot has a frame, which is the damage that makes
/// the (otherwise damage-driven) UI draw, and only a draw maps the slot's next
/// frame. At the idle 250 ms cadence a 60 fps stream presents at ~4 fps no
/// matter how fast the decoder puts. Each tick is timed from when the last one
/// was due and not from its end: a tick that takes 1 ms would otherwise make it
/// 59 a second, too few for a 60 fps stream.
///
/// The timer only borrows the slot its handle is in. ZGUI drops a closing
/// window's timers while it holds their list, so a timer that owned a handle
/// would cancel into that list and panic.
fn arm_watch(
    context: Rc<WatchContext>,
    slot: &Rc<RefCell<Option<zgui::view::TimeoutHandle>>>,
    due: std::time::Instant,
) {
    let next = Rc::downgrade(slot);
    let delay = due.saturating_duration_since(std::time::Instant::now());
    let handle = set_timeout(delay, move || {
        context.tick();
        let playing = context
            .watch
            .borrow()
            .as_ref()
            .is_some_and(|current| !current.tiles.is_empty());
        let every = if playing { FRAME_TICK } else { IDLE_TICK };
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
const FRAME_TICK: Duration = Duration::from_millis(16);
const IDLE_TICK: Duration = Duration::from_millis(250);

/// When the tick after the one that was due at `due` is. Ticks that were missed
/// are not made up for.
fn next_tick(
    due: std::time::Instant,
    every: Duration,
    now: std::time::Instant,
) -> std::time::Instant {
    (due + every).max(now)
}

/// The largest number of streams the wall holds.
pub const WALL_CAP: usize = 32;

/// How long a volume has to stay the same before it is written to disk.
const VOLUME_REST: Duration = Duration::from_millis(400);

/// A reply being composed: the direct parent it names (server-local id),
/// shown in the composer's reply strip.
#[derive(Clone)]
struct ChatReplyDraft {
    parent_id: MessageId,
    sender_display_name: String,
    body: String,
}

/// A message handed to the daemon, kept so that a refusal can put it back in
/// the composer.
struct SentChat {
    channel: u64,
    nonce: u128,
    text: String,
    /// What the message box was used for.
    tray: Option<tray::Tray>,
    reply: Option<ChatReplyDraft>,
    at: std::time::Instant,
}

/// How long the refusal of a sent message may take. It is only a notice in the
/// room, after the daemon has already shown the message there.
const CHAT_ANSWER: Duration = Duration::from_secs(5);

/// Why a chat row stands out.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Highlight {
    /// It names the signed-in account, or answers it.
    Mention,
    Announcement,
    Event,
    /// It was paid for with channel points.
    Points,
    /// The chatter's first message here.
    First,
}

/// One rendered chat row.
#[derive(Clone, PartialEq, Eq)]
#[allow(
    variant_size_differences,
    clippy::large_enum_variant,
    reason = "nearly every row is a message"
)]
enum ChatItem {
    Message(ChatRowItem),
    /// With how many timeouts it stands for.
    Moderation(ModerationView, u32),
    Redemption(RedemptionView),
}

/// What tells a rendered row from others, and from itself before it changed.
#[derive(Clone, PartialEq, Eq, Hash)]
enum ChatItemKey {
    Message(MessageKey),
    /// With the look of the chatter in it, or how many it stands for.
    Event(ChatRowId, u64),
}

type MessageKey = (MessageId, u64, bool, bool, Option<Highlight>, bool, bool);

/// One rendered message's precomputed facts. The key carries a content
/// fingerprint so an enrich or deletion (same id, new segments) rebuilds
/// the row instead of leaving the old props on screen.
#[derive(Clone, PartialEq, Eq)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "five independent row facts; each already travels in the key"
)]
struct ChatRowItem {
    key: MessageKey,
    msg: ChatMessageView,
    has_thread: bool,
    can_pin: bool,
    is_pinned: bool,
    highlight: Option<Highlight>,
    /// It answers somebody whose words are hidden.
    reply_blocked: bool,
}

/// A page of the Watch tab where something to play is picked.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Browse {
    /// Every channel.
    Channels,
    /// The past broadcasts of one.
    Vods(u64),
}

/// A tile being dragged, and the one it would trade places with.
#[derive(Clone, Copy, PartialEq, Eq)]
struct TileDrag {
    id: u64,
    over: Option<u64>,
}

/// The Watch wall's local state. It is client-side: nothing here changes
/// the daemon, it decides which live streams the wall shows and how their
/// groups are arranged.
#[derive(Clone)]
struct Wall {
    /// The past broadcast that plays in place of the live streams, which come
    /// back once it is closed.
    past: RwSignal<Option<PastBroadcast>, LocalStorage>,
    /// Where it is, in broadcast milliseconds: a new connection plays on from
    /// there.
    past_at: Rc<Cell<u64>>,
    /// The chat from then is on top, and not one of the channels'.
    past_chat: RwSignal<bool, LocalStorage>,
    /// The page that is open over what plays. With nothing playing there is
    /// always one.
    browse: RwSignal<Option<Browse>, LocalStorage>,
    /// The channels on it, in display order.
    order: RwSignal<Vec<u64>, LocalStorage>,
    /// The stream under the pointer.
    pointed: RwSignal<Option<u64>, LocalStorage>,
    /// The primary streams, which are larger than the others: at most
    /// [`layout::MAX_PRIMARY`], the one made primary last at the end.
    primary: RwSignal<Vec<u64>, LocalStorage>,
    /// Channels with their chat open and no video. They are not members.
    chats: RwSignal<Vec<u64>, LocalStorage>,
    /// Whether the channel being looked up is for its chat only.
    chat_wanted: Rc<Cell<bool>>,
    /// The stream whose video fills the screen, and whether all of them did
    /// before it.
    filled: RwSignal<Option<u64>, LocalStorage>,
    back_to_all: Rc<Cell<bool>>,
    /// The tile being dragged onto another.
    drag: RwSignal<Option<TileDrag>, LocalStorage>,
    /// Where the pointer is during that, in the window.
    drag_at: RwSignal<(f32, f32), LocalStorage>,
    /// How many lines of picture each stream's tile has a use for.
    lines: Rc<RefCell<HashMap<u64, Option<NonZeroU16>>>>,
    /// The audio sync groups, one for each color (see [`sync`]).
    groups: RwSignal<[SyncGroup; SYNC_COLORS.len()], LocalStorage>,
    /// The paused streams. The tick pauses their players.
    paused: RwSignal<HashSet<u64>, LocalStorage>,
    muted: RwSignal<HashMap<u64, bool>, LocalStorage>,
    solo: RwSignal<HashMap<u64, bool>, LocalStorage>,
    /// The volume of each stream that is or was on the wall.
    gain: RwSignal<HashMap<u64, f32>, LocalStorage>,
    /// The volumes set by hand that are not in the settings file yet, in the
    /// order they were set, and when the last one was.
    unsaved_volumes: Rc<RefCell<(Vec<u64>, Option<std::time::Instant>)>>,
    pan: RwSignal<HashMap<u64, f32>, LocalStorage>,
    active_chat: RwSignal<Option<u64>, LocalStorage>,
    chat_open: RwSignal<bool, LocalStorage>,
    /// The composer's text.
    chat_draft: RwSignal<String, LocalStorage>,
    /// The reply being composed, if any.
    reply_draft: RwSignal<Option<ChatReplyDraft>, LocalStorage>,
    /// The message last sent, until it can no longer be refused.
    sent_chat: Rc<RefCell<Option<SentChat>>>,
    /// The messages Up and Down bring back.
    sent_history: Rc<RefCell<SentHistory>>,
    /// Whether the emote picker is open.
    emote_picker: RwSignal<bool, LocalStorage>,
    /// The room the dock last showed: what the three fields around this one
    /// name belongs to it.
    dock_room: Rc<Cell<Option<u64>>>,
    /// The thread (root message id) open in the dock panel, if any.
    open_thread: RwSignal<Option<MessageId>, LocalStorage>,
    /// Pin message id hidden for yourself (client-local; a new pin shows).
    hidden_pin: RwSignal<Option<MessageId>, LocalStorage>,
    /// Unread counts per non-active chat channel.
    unread: RwSignal<Rc<HashMap<u64, u32>>, LocalStorage>,
    /// The newest message seen per channel (id and time), for the unread effect.
    seen_messages: Rc<RefCell<HashMap<u64, (ChatRowId, i64)>>>,
    /// The outcome a bet is being placed on: `(prediction_id, outcome_id)`.
    bet_outcome: RwSignal<Option<(String, String)>, LocalStorage>,
    /// The choice a vote is about to go to: `(poll_id, choice_id)`.
    poll_pick: RwSignal<Option<(String, String)>, LocalStorage>,
    raids: RaidsUi,
    /// The bet amount being typed.
    bet_amount: RwSignal<String, LocalStorage>,
    /// What the composer sends instead of a plain message.
    tray: TrayUi,
    /// The rewards panel.
    rewards: RewardsUi,
    /// Whether the chat dock is put away outside full screen.
    chat_closed: RwSignal<bool, LocalStorage>,
    /// Whether the chat list stays at its newest message.
    chat_following: RwSignal<bool, LocalStorage>,
    /// Whether the reader is away from it.
    chat_away: RwSignal<bool, LocalStorage>,
    /// Set once the pointer rested for a moment: the controls on the videos
    /// hide.
    controls_idle: RwSignal<bool, LocalStorage>,
    /// Whether a key was used last: the focused stream shows its controls then,
    /// wherever the pointer is.
    keys_used: RwSignal<bool, LocalStorage>,
    /// Per-tile surface nodes, by channel id (created at tile mount).
    tile_surfaces: Rc<RefCell<HashMap<u64, NodeRef>>>,
    /// The streams whose catch-up is not [`CatchUpWish::Auto`].
    catch_up: RwSignal<HashMap<u64, CatchUpWish>, LocalStorage>,
    /// The quality picked for each stream, by its id at Twitch. One without an
    /// entry is on Auto: the default watch quality, or a lower one while the
    /// connection to the daemon is too slow.
    quality: RwSignal<HashMap<u64, Box<str>>, LocalStorage>,
    /// What each stream's controls show, by channel id (see
    /// [`WatchContext::report`]).
    playback: RwSignal<Rc<HashMap<u64, Playback>>, LocalStorage>,
    /// The numbers in them that change with every frame, by channel id.
    readouts: RwSignal<HashMap<u64, Readout>, LocalStorage>,
    /// Flips for every frame there is to draw (see [`arm_watch`]).
    frame_pulse: RwSignal<bool, LocalStorage>,
    /// Whether the graphics card stopped answering, and the videos stand still.
    gpu_stuck: RwSignal<bool, LocalStorage>,
    /// Whether leaving full screen should maximize the window again.
    restore_maximized: Rc<Cell<bool>>,
    /// The window as a small player above all others.
    mini: mini::MiniPlayer,
    /// The stream it shows.
    mini_stream: RwSignal<Option<u64>, LocalStorage>,
    /// Per-stream audio output taps, for sync-group listening and delays.
    taps: Rc<RefCell<HashMap<u64, Arc<AudioTap>>>>,
    /// The number of the last listening pass.
    listen_seq: Rc<Cell<u64>>,
    /// The devices sound can go to.
    outputs: Outputs,
    settings: RwSignal<ClientSettings, LocalStorage>,
}

impl Wall {
    fn new(settings: RwSignal<ClientSettings, LocalStorage>) -> Self {
        let chat_draft = RwSignal::new_local(String::new());
        Self {
            past: RwSignal::new_local(None),
            past_at: Rc::default(),
            past_chat: RwSignal::new_local(true),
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
            lines: Rc::default(),
            groups: RwSignal::new_local(Default::default()),
            paused: RwSignal::new_local(HashSet::new()),
            muted: RwSignal::new_local(HashMap::new()),
            solo: RwSignal::new_local(HashMap::new()),
            gain: RwSignal::new_local(HashMap::new()),
            unsaved_volumes: Rc::new(RefCell::new((Vec::new(), None))),
            pan: RwSignal::new_local(HashMap::new()),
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
            unread: RwSignal::new_local(Rc::new(HashMap::new())),
            seen_messages: Rc::new(RefCell::new(HashMap::new())),
            bet_outcome: RwSignal::new_local(None),
            poll_pick: RwSignal::new_local(None),
            raids: RaidsUi::new(),
            bet_amount: RwSignal::new_local(String::new()),
            chat_closed: RwSignal::new_local(false),
            chat_following: RwSignal::new_local(true),
            chat_away: RwSignal::new_local(false),
            controls_idle: RwSignal::new_local(false),
            keys_used: RwSignal::new_local(false),
            tile_surfaces: Rc::new(RefCell::new(HashMap::new())),
            catch_up: RwSignal::new_local(HashMap::new()),
            quality: RwSignal::new_local(HashMap::new()),
            playback: RwSignal::new_local(Rc::new(HashMap::new())),
            readouts: RwSignal::new_local(HashMap::new()),
            frame_pulse: RwSignal::new_local(false),
            gpu_stuck: RwSignal::new_local(false),
            restore_maximized: Rc::new(Cell::new(false)),
            mini: mini::MiniPlayer::new(settings),
            mini_stream: RwSignal::new_local(None),
            taps: Rc::new(RefCell::new(HashMap::new())),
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

    /// The streams with a picture: the recording that plays, or else the live
    /// members. Read without subscribing.
    fn shown_of(&self, live: &[u64]) -> Vec<u64> {
        self.past.with_untracked(|past| {
            past.as_ref()
                .map_or_else(|| live.to_vec(), |past| vec![past.channel()])
        })
    }

    /// The wall's channels in display order, read without subscribing. An
    /// offline one stays for its chat.
    fn members(&self, channels: &[RwSignal<ChannelView, LocalStorage>]) -> Vec<u64> {
        let known: Vec<u64> = channels
            .iter()
            .map(|row| row.with_untracked(|c| c.id))
            .collect();
        self.order.with_untracked(|order| wall_order(&known, order))
    }

    /// The members that are live: the ones with a picture.
    fn live_members(&self, channels: &[RwSignal<ChannelView, LocalStorage>]) -> Vec<u64> {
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
    fn on_screen(&self, shown: &[u64]) -> Vec<u64> {
        self.alone(shown)
            .map_or_else(|| shown.to_vec(), |alone| vec![alone])
    }

    /// The one of `shown` that comes before the others, wherever the pointer is.
    fn main_stream(&self, shown: &[u64]) -> Option<u64> {
        self.alone(shown).or_else(|| {
            self.primary
                .with_untracked(|primary| subject(shown, None, primary))
        })
    }

    /// How many lines a stream has a use for. One without a tile yet gets a small
    /// one, so it is not fetched in full first.
    fn lines_of(&self, id: u64) -> Option<NonZeroU16> {
        let lines = self.lines.borrow();
        lines
            .get(&id)
            .copied()
            .unwrap_or_else(|| lines.values().flatten().min().copied())
    }

    /// The ones of `tiles` that stand beside a primary one.
    fn auxiliary(&self, tiles: &[u64]) -> Vec<u64> {
        self.primary
            .with_untracked(|primary| auxiliary(tiles, primary))
    }

    /// Makes a stream primary, or no longer. When there is no room for another,
    /// it takes the place of the one made primary last. `shown` are the streams with
    /// a picture.
    fn toggle_primary(&self, channels: &[RwSignal<ChannelView, LocalStorage>], id: u64) {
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
    fn enlarge(&self, channels: &[RwSignal<ChannelView, LocalStorage>], id: u64) {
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
    /// of a primary one.
    fn swap(&self, channels: &[RwSignal<ChannelView, LocalStorage>], a: u64, b: u64) {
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
        self.primary.update(trade);
    }

    /// Opens a channel's chat, without its video.
    fn open_chat(&self, channels: &[RwSignal<ChannelView, LocalStorage>], id: u64) {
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

    fn add(&self, channels: &[RwSignal<ChannelView, LocalStorage>], id: u64) {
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

    fn remove(&self, channels: &[RwSignal<ChannelView, LocalStorage>], id: u64) {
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
        self.lines.borrow_mut().remove(&id);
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
    fn promote(&self, channels: &[RwSignal<ChannelView, LocalStorage>], id: u64) {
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

    fn toggle_mute(&self, id: u64) {
        self.muted
            .update(|map| *map.entry(id).or_insert(false) ^= true);
    }

    fn is_muted(&self, id: u64) -> bool {
        self.muted
            .with_untracked(|map| map.get(&id).copied().unwrap_or(false))
    }

    /// Sets a stream's volume by hand, which also unmutes it.
    fn set_volume(&self, id: u64, gain: f32) {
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
    fn save_volumes(&self) {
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
    fn save_rested_volumes(&self) {
        let changed = self.unsaved_volumes.borrow().1;
        if changed.is_some_and(|at| at.elapsed() >= VOLUME_REST) {
            self.save_volumes();
        }
    }

    /// Gives a stream the volume its channel had last. It keeps that one from
    /// then on, whatever is set on another stream.
    fn recall_volume(&self, id: u64) {
        if self.gain.with_untracked(|map| map.contains_key(&id)) {
            return;
        }
        let percent = self.settings.with_untracked(|settings| settings.volume(id));
        self.set_gain(id, f32::from(percent) / 100.0);
    }

    fn is_paused(&self, id: u64) -> bool {
        self.paused.with_untracked(|paused| paused.contains(&id))
    }

    fn set_paused(&self, id: u64, paused: bool) {
        if self.is_paused(id) != paused {
            self.toggle_paused(id);
        }
    }

    fn toggle_paused(&self, id: u64) {
        self.paused.update(|paused| {
            if !paused.remove(&id) {
                paused.insert(id);
            }
        });
    }

    /// Forgets the pauses of streams that are gone: the next broadcast plays.
    fn keep_paused(&self, kept: impl Fn(&u64) -> bool) {
        let gone = |id: &u64| !kept(id);
        if self.paused.with_untracked(|paused| paused.iter().any(gone)) {
            self.paused.update(|paused| paused.retain(|id| !gone(id)));
        }
    }

    /// The stream a channel's tile plays: the channel in the picked quality, or
    /// in the default one. A past broadcast is the only tile there is.
    fn stream_key(&self, id: u64) -> StreamKey {
        self.past.get_untracked().map_or_else(
            || StreamKey::new(id, self.quality_of(id)),
            |past| self.past_key(&past),
        )
    }

    /// What a past broadcast is opened with.
    fn past_key(&self, past: &PastBroadcast) -> StreamKey {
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
    fn set_quality(&self, id: u64, quality: Option<Box<str>>) {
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

    /// Puts a past broadcast in the place of the streams, or takes it away. A speed
    /// picked for what played before does not go for it.
    fn set_past(&self, past: Option<PastBroadcast>) {
        let old = self.past.with_untracked(|past| {
            let channel = past.as_ref().map(PastBroadcast::channel);
            channel
        });
        for id in [old, past.as_ref().map(PastBroadcast::channel)]
            .into_iter()
            .flatten()
        {
            self.set_catch_up(id, CatchUpWish::Auto);
        }
        self.past.set(past);
    }

    /// How a stream with this wish catches up, or would if it was asked to.
    fn pace(&self, wish: CatchUpWish) -> Pace {
        match wish {
            CatchUpWish::At(speed) if speed > Speed::NORMAL => Pace::Picked(speed),
            _ => Pace::UpTo(
                self.settings
                    .with_untracked(|settings| settings.catch_up_speed),
            ),
        }
    }

    /// Plays a stream at a speed the user picked. Normal is what it is without.
    fn pick_speed(&self, id: u64, speed: Speed) {
        let wish = if speed == Speed::NORMAL {
            CatchUpWish::Held
        } else {
            CatchUpWish::At(speed)
        };
        self.set_catch_up(id, wish);
    }

    fn toggle_catch_up(&self, id: u64) {
        let grouped = self
            .groups
            .with_untracked(|groups| in_sync_group(groups, id));
        self.set_catch_up(id, self.catch_up_wish(id).toggled(grouped));
    }

    fn catch_up_wish(&self, id: u64) -> CatchUpWish {
        self.catch_up
            .with_untracked(|wishes| wishes.get(&id).copied().unwrap_or_default())
    }

    fn set_catch_up(&self, id: u64, wish: CatchUpWish) {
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
    fn catching_up(&self, id: u64) -> Signal<bool, LocalStorage> {
        let (wishes, groups) = (self.catch_up, self.groups);
        Signal::derive_local(move || {
            let wish = wishes.with(|wishes| wishes.get(&id).copied().unwrap_or_default());
            wish.runs(groups.with(|groups| in_sync_group(groups, id)))
        })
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
}

/// The UI-only state that is not part of the RPC snapshot.
#[derive(Clone)]
struct ViewState {
    intents: Rc<IntentSender>,
    mode: RwSignal<Mode, LocalStorage>,
    rail_tab: RwSignal<RailTab, LocalStorage>,
    settings: SettingsView,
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
    restore: RwSignal<Vec<Restore>, LocalStorage>,
    record_dir_draft: RwSignal<String, LocalStorage>,
    start_watch: UnsyncCallback<u64>,
    /// Opens a channel's chat without its video. The channel is looked up like
    /// for `open_channel`.
    open_chat: UnsyncCallback<ChannelRef>,
    /// Watches a channel, in the list or not. [`UiState::opening`] says how it
    /// goes for one that has to be looked up.
    open_channel: UnsyncCallback<ChannelRef>,
    /// The name typed to open a channel.
    open_draft: RwSignal<String, LocalStorage>,
    /// Plays a recording in place of the wall.
    play_recording: UnsyncCallback<Rc<RecordingView>>,
    /// Plays a VOD in place of the wall. [`crate::riffle::Vods::opening`] says how
    /// that goes.
    play_vod: UnsyncCallback<Rc<VodView>>,
    wall: Wall,
    /// Takes a stream off the wall.
    remove_stream: UnsyncCallback<u64>,
    /// Seeks a stream to the live edge.
    seek_live: UnsyncCallback<u64>,
    /// Seeks a stream by milliseconds.
    seek_by: UnsyncCallback<(u64, i64)>,
    /// Seeks a stream to a broadcast position in milliseconds.
    seek_to: UnsyncCallback<(u64, u64)>,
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
    let state = UiState::new(
        display.settings(),
        Rc::clone(display.presets()),
        intents.clone(),
    );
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

    let logo = ImageBytes::new(include_bytes!("../icons/icon-small.png").to_vec());
    let logo_url = logo.url();

    let window = app()
        .with_application_id(APP_ID)
        .with_title(APP_NAME)
        .with_size(1280.0, 720.0)
        .with_min_size(mini::WINDOW_MIN.0, mini::WINDOW_MIN.1)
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

    let sleeper = Sleeper::default();
    let window = {
        // The first window's device, opened here so that a machine without one
        // is told so.
        let first = Cell::new(Some(Graphics::open()?));
        let sources = Sources {
            display: Rc::clone(&display),
            video: Arc::clone(&video_slot),
            video_rect: Arc::clone(&video_rect),
        };
        let sleeper = sleeper.clone();
        window.with_renderer(Box::new(move |surface, target| {
            let graphics = match first.take() {
                Some(graphics) => graphics,
                None => Graphics::open()
                    .map_err(|error| crate::chain::gpu_error(format!("{error:?}")))?,
            };
            WindowRenderer::new(&graphics, surface, target, sources.clone(), &sleeper)
                .map(|renderer| Box::new(renderer) as Box<dyn zgui::render::Renderer>)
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
            let sleeper = sleeper.clone();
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
                                sleeper = sleeper.clone(),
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

#[cfg(windows)]
thread_local! {
    /// Whether the window is put away in the tray. Read and written on the UI
    /// thread alone.
    static IN_TRAY: Cell<bool> = const { Cell::new(false) };
    /// How often it was put there, to tell one [`TRAY_STAY`] from the next.
    static TRAY_STAYS: Cell<u32> = const { Cell::new(0) };
}

/// Which stay in the tray is being looked after, or zero when there is nothing
/// to look after: no graphics device and no stream. Written on the UI thread
/// alone.
#[cfg(windows)]
static TRAY_STAY: AtomicU32 = AtomicU32::new(0);

/// When a window in the tray first looks after itself, and closes the graphics
/// device and the pictures: late enough for Windows to have faded it out.
#[cfg(windows)]
const TRAY_FIRST_LOOK: Duration = Duration::from_secs(2);

/// How often it looks after its streams from then on. Often enough within a
/// segment for [`CatchUp`] to see the least media there is, or it speeds up until
/// the sound runs dry.
#[cfg(windows)]
const TRAY_LOOK: Duration = Duration::from_millis(100);

/// Ends the app. Quit means quit: the daemon goes down with the UI instead of
/// outliving it headless.
fn quit(windows: &Windows) {
    crate::service::stop();
    windows.quit();
}

/// Puts the window away; the tray icon is what brings it back.
#[cfg(windows)]
fn hide_to_tray(window: &WindowHandle) {
    IN_TRAY.set(true);
    window.set_visible(false);
    release_hidden_memory();
    if TRAY_STAY.load(Ordering::Relaxed) == 0 {
        let stay = TRAY_STAYS.get().wrapping_add(1).max(1);
        TRAY_STAYS.set(stay);
        TRAY_STAY.store(stay, Ordering::Relaxed);
        crate::tray::look_while(TRAY_FIRST_LOOK, TRAY_LOOK, move || {
            TRAY_STAY.load(Ordering::Relaxed) == stay
        });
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
    sleeper: Sleeper,
) -> impl IntoView {
    let intents = Rc::new(intents);
    let error_sig = state.error;
    let offer = state.update;
    let window = use_window();

    // The tray owns the window's lifetime on Windows: closing it puts it away,
    // and a tray click is what brings it back. Linux has neither, so the close
    // is the framework's default and the process ends with the window.
    #[cfg(windows)]
    let tray_watch: Rc<OnceCell<Rc<WatchContext>>> = Rc::default();
    #[cfg(not(windows))]
    drop(sleeper);
    #[cfg(windows)]
    {
        let windows = use_windows();
        crate::tray::set_action_handler({
            let tray_watch = Rc::clone(&tray_watch);
            let sleeper = sleeper.clone();
            let window = window.clone();
            let windows = windows.clone();
            move |action| match action {
                TrayAction::Show => {
                    IN_TRAY.set(false);
                    TRAY_STAY.store(0, Ordering::Relaxed);
                    // Before the window shows, so that it has a frame sooner.
                    // The pictures first: they decode while the device opens.
                    if let Some(watch) = tray_watch.get() {
                        watch.open_pictures();
                    }
                    sleeper.wake();
                    window.set_visible(true);
                    window.focus();
                }
                TrayAction::Look => {
                    // One that was sent just before the window came back.
                    if TRAY_STAY.load(Ordering::Relaxed) == 0 {
                        return;
                    }
                    let Some(watch) = tray_watch.get() else {
                        return;
                    };
                    if !watch.tick_in_tray() {
                        TRAY_STAY.store(0, Ordering::Relaxed);
                    }
                    if !sleeper.is_asleep() {
                        watch.close_pictures();
                        sleeper.sleep();
                        release_hidden_memory();
                    }
                }
                TrayAction::Quit => quit(&windows),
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
                // Nobody can click the close button of a window that is put
                // away, so this one is another program asking Siphon to exit.
                if IN_TRAY.get() {
                    quit(&windows);
                } else {
                    hide_to_tray(&window);
                }
                CloseResponse::Veto
            }
        });
        std::mem::forget(close);

        if std::env::args().any(|argument| argument == "--minimized") {
            let handle = set_timeout(Duration::from_millis(50), {
                let window = window.clone();
                move || hide_to_tray(&window)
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

    let mode = RwSignal::new_local(Mode::Home);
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
    let restore = RwSignal::new_local(Vec::<Restore>::new());
    let restore_effect = RenderEffect::new({
        let intents = Rc::clone(&intents);
        let channels = state.channels;
        move |_previous: Option<()>| {
            let channels = channels.get();
            let mut waiting = restore.get_untracked();
            waiting.retain(|removed| {
                let id = removed.id;
                let back = channels
                    .iter()
                    .any(|row| row.with_untracked(|c| c.id == id));
                if back {
                    // First where and how to record, then to record.
                    intents.send(Request::SetChannelRules {
                        channel: id,
                        rules: removed.rules.clone(),
                    });
                    intents.send(Request::SetRecord {
                        channel: id,
                        record: removed.record,
                    });
                }
                !back
            });
            restore.set(waiting);
        }
    });
    let _restore_effect = StoredValue::new_local(restore_effect);
    let record_dir_draft = RwSignal::new_local(String::new());
    let wall = Wall::new(state.settings);
    let gpu_stuck = wall.gpu_stuck;

    // Watching.
    // The signals and callbacks live here with the wall; `WatchContext` does
    // the work, on the tick armed below.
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
                wall.filled.set(None);
                wall.chat_open.set(false);
                wall.controls_idle.set(false);
            }
            now_immersive
        }
    });
    let _reset_effect = StoredValue::new_local(reset_effect);

    // Dragged to the top of the screen, the desktop would maximize it.
    let mini_on = wall.mini.on();
    let snap_effect = RenderEffect::new({
        let window = window.clone();
        move |_previous: Option<()>| {
            if window.maximized().get() && mini_on.get_untracked() {
                window.set_maximized(false);
            }
        }
    });
    let _snap_effect = StoredValue::new_local(snap_effect);

    let shape_effect = RenderEffect::new({
        let window = window.clone();
        let mini = wall.mini.clone();
        move |_previous: Option<()>| {
            let size = window.size().get();
            mini.resized(&window, (size.width.0, size.height.0));
        }
    });
    let _shape_effect = StoredValue::new_local(shape_effect);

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
        wall: wall.clone(),
        device: watch_device,
    });
    #[cfg(windows)]
    let _ = tray_watch.set(Rc::clone(&watch));
    // A volume set just before the window closes.
    on_cleanup_local({
        let wall = wall.clone();
        move || wall.save_volumes()
    });
    let start_watch = UnsyncCallback::new({
        let watch = Rc::clone(&watch);
        move |id: u64| watch.start(id)
    });
    let play_recording = UnsyncCallback::new({
        let watch = Rc::clone(&watch);
        move |recording: Rc<RecordingView>| watch.play(PastBroadcast::recording(recording))
    });
    let play_vod = UnsyncCallback::new({
        let vods = state.vods.clone();
        let intents = Rc::clone(&intents);
        move |vod: Rc<VodView>| vods.open(vod, &intents)
    });
    let vod_effect = RenderEffect::new({
        let watch = Rc::clone(&watch);
        let opening = state.vods.opening;
        move |_previous: Option<()>| {
            if let Some(VodOpening::Ready(vod, detail)) = opening.get() {
                opening.set(None);
                watch.play(PastBroadcast::vod(vod, detail));
            }
        }
    });
    let _vod_effect = StoredValue::new_local(vod_effect);
    let remove_stream = UnsyncCallback::new({
        let watch = Rc::clone(&watch);
        move |id: u64| watch.remove(id)
    });
    let open_draft = RwSignal::new_local(String::new());
    let open_channel = UnsyncCallback::new({
        let state = state.clone();
        let wall = wall.clone();
        move |channel: ChannelRef| {
            wall.chat_wanted.set(false);
            if let Some(id) = state.open_already(&channel) {
                state.opening.set(None);
                open_draft.set(String::new());
                start_watch.run(id);
            } else {
                state.visit(channel);
            }
        }
    });
    let open_chat = UnsyncCallback::new({
        let state = state.clone();
        let wall = wall.clone();
        move |channel: ChannelRef| {
            if let Some(id) = state.open_already(&channel) {
                state.opening.set(None);
                open_draft.set(String::new());
                wall.open_chat(&state.channels.get_untracked(), id);
            } else {
                wall.chat_wanted.set(true);
                state.visit(channel);
            }
        }
    });
    let opened_effect = RenderEffect::new({
        let state = state.clone();
        let wall = wall.clone();
        move |_previous: Option<()>| {
            if let Some(Opening::Found(id)) = state.opening.get() {
                if wall.chat_wanted.take() {
                    wall.open_chat(&state.channels.get_untracked(), id);
                } else {
                    start_watch.run(id);
                }
                state.visit_opened(id);
                open_draft.set(String::new());
                state.opening.set(None);
            }
        }
    });
    let _opened_effect = StoredValue::new_local(opened_effect);
    let left_effect = RenderEffect::new({
        let state = state.clone();
        let (order, chats) = (wall.order, wall.chats);
        move |_previous: Option<()>| {
            let mut open = order.get();
            open.extend(chats.get());
            state.leave_visits(|id| open.contains(&id));
        }
    });
    let _left_effect = StoredValue::new_local(left_effect);
    let seek_live = UnsyncCallback::new({
        let watch = Rc::clone(&watch);
        move |id: u64| watch.seek_live(id)
    });
    let seek_by = UnsyncCallback::new({
        let watch = Rc::clone(&watch);
        move |(id, delta): (u64, i64)| watch.seek_by(id, delta)
    });
    let seek_to = UnsyncCallback::new({
        let watch = Rc::clone(&watch);
        move |(id, target): (u64, u64)| watch.seek_to(id, target)
    });
    let watch_timer = Rc::new(RefCell::new(None));
    arm_watch(watch, &watch_timer, std::time::Instant::now() + IDLE_TICK);
    let _watch_timer = StoredValue::new_local(watch_timer);

    let view_state = ViewState {
        intents: Rc::clone(&intents),
        mode,
        rail_tab,
        settings: SettingsView::new(),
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
        restore,
        record_dir_draft,
        start_watch,
        open_chat,
        open_channel,
        open_draft,
        play_recording,
        play_vod,
        wall: wall.clone(),
        remove_stream,
        seek_live,
        seek_by,
        seek_to,
    };

    let _raids = StoredValue::new_local(raid::follow_joined(&state, &view_state));

    let maximized = window.maximized();
    let fullscreen = window.fullscreen();
    let key_window = window.clone();
    let key_state = state.clone();
    let key_view = view_state.clone();
    // Whether any video shows: the page behind it paints nothing then, so the
    // picture under the interface comes through.
    let over_video = Signal::derive_local({
        let playback = view_state.wall.playback;
        let mode = view_state.mode;
        move || {
            mode.get() == Mode::Watch
                && playback.with(|playback| playback.values().any(Playback::has_picture))
        }
    });
    let toasts = use_toaster();
    let dismiss = Rc::clone(&intents);
    let update = Rc::clone(&intents);
    let home_state = state.clone();
    let home_view = view_state.clone();
    let watch_state = state.clone();
    let watch_view = view_state.clone();
    let home_mode = view_state.mode;
    let watch_mode = view_state.mode;
    let settings_state = state.clone();
    let settings_view = view_state.clone();
    let settings_mode = view_state.mode;

    view! {
        column(
            class = "app",
            class:immersive = move || immersive.get(),
            class:mini = move || mini_on.get(),
            class:chat-open = move || view_state.wall.chat_open.get(),
            class:chat-closed = move || view_state.wall.chat_closed.get(),
            class:controls-idle = move || view_state.wall.controls_idle.get(),
            class:over-video = move || over_video.get(),
            node_ref = app_ref,
            on:key_down = move |ev: &mut EventCx<'_, events::KeyDown>| {
                if matches!(ev.key, Key::Named(NamedKey::Escape))
                    && key_window.fullscreen().get_untracked().is_some()
                {
                    watch::leave_fullscreen(&key_window, &key_view.wall);
                    ev.prevent_default();
                } else if matches!(ev.key, Key::Named(NamedKey::Escape)) && mini_on.get_untracked() {
                    key_view.wall.mini.leave(&key_window);
                    ev.prevent_default();
                } else if key_view.mode.get_untracked() == Mode::Watch {
                    watch::player_key(ev, &key_window, &key_state, &key_view, toasts.as_ref());
                }
            }
        ) {
            TopBar(
                logo_url = logo_url,
                state = state.clone(),
                view = view_state.clone()
            )

            if move || gpu_stuck.get() {
                row(class = "error") {
                    text(class = "error__text") {
                        "The graphics card stopped answering. The videos go on when it does. If they don't, restart Siphon."
                    }
                }
            }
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

            if move || home_mode.get() == Mode::Home {
                HomeView(state = home_state.clone(), view = home_view.clone())
            }

            if move || watch_mode.get() == Mode::Watch {
                WatchView(state = watch_state.clone(), view = watch_view.clone())
            }

            if move || settings_mode.get() == Mode::Settings {
                SettingsDesk(state = settings_state.clone(), view = settings_view.clone())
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

/// The Twitch account as the top bar and the Settings page both show it.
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
    let wall_state = state.clone();
    let wall_view = view.clone();

    let pipeline_count = Signal::derive_local(move || pipelines.get().len());
    let rec_count = Signal::derive_local(move || recording_count(&pipelines.get()));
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
            hide_to_tray(&window);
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
                    text(class = "brand-name") {{APP_NAME}}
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

            TabBar(
                class = "seg",
                tab_class = "seg-btn",
                label = "Mode",
                tabs = vec![
                    Tab::new(|| "Home".to_owned(), mode, Mode::Home),
                    Tab::new(|| "Watch".to_owned(), mode, Mode::Watch),
                    Tab::new(|| "Settings".to_owned(), mode, Mode::Settings),
                ]
            )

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
                if move || mode.get() == Mode::Watch {
                    WallActions(state = wall_state.clone(), view = wall_view.clone())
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

/// A channel's picture, or its initials until the picture is here.
#[component]
#[allow(clippy::needless_pass_by_value)]
fn ChannelAvatar(
    state: UiState,
    channel: RwSignal<ChannelView, LocalStorage>,
    #[prop(default = "avatar avatar-small")] class: &'static str,
) -> impl IntoView {
    let paths = state.avatars.paths;
    let path = Signal::derive_local(move || {
        let id = channel.with(|c| c.avatar)?;
        paths.with(|paths| paths.get(&id).cloned())
    });
    let background = Signal::derive_local(move || {
        let hue = channel.with(|c| chat_hue(c.chat_color));
        avatar_color(hue)
    });
    view! {
        box(
            class = class,
            style:background-color = move || Some(background.get())
        ) {
            if move || path.get().is_some() {
                image(class = "avatar-img", src = move || path.get())
            } else {
                text {{move || initials(&channel.with(channel_display_name))}}
            }
        }
    }
}

/// The picture of a channel that may not be listed any more: then the initials
/// of `name`.
#[component]
#[allow(clippy::needless_pass_by_value, clippy::redundant_clone)]
fn AvatarOf(
    state: UiState,
    id: u64,
    name: Signal<String, LocalStorage>,
    #[prop(default = "avatar avatar-small")] class: &'static str,
) -> impl IntoView {
    let channels = state.channels;
    let known = Signal::derive_local(move || find_channel(channels, id));
    let state = StoredValue::new_local(state);
    view! {
        for channel in move || known.get(), key = move |_: &RwSignal<ChannelView, LocalStorage>| id {
            ChannelAvatar(state = state.get_value(), channel = channel, class = class)
        }
        if move || known.get().is_none() {
            box(class = class, style:background-color = Some(avatar_color(fallback_hue(id)))) {
                text {{move || initials(&name.get())}}
            }
        }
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
fn HomeView(state: UiState, view: ViewState) -> impl IntoView {
    let channels = state.channels;
    let pending = state.pending;
    let count_note = Signal::derive_local(move || {
        let list = followed_rows(channels);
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
    let drops = state.drops;
    let drops_state = state.clone();
    let drops_view = view.clone();
    let row_state = state.clone();
    let row_view = view.clone();
    let recordings_state = state.clone();
    let recordings_view = view.clone();
    let notifications_state = state.clone();
    let notifications_view = view.clone();

    view! {
        column(class = "home-view") {
            column(class = "home-wrap") {
                row(class = "home-grid") {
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
                                    let mut rows = followed_rows(channels);
                                    rows.retain(|row| row.with_untracked(|c| matches_filter(c, &needle)));
                                    rows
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
                                if move || followed_rows(channels).is_empty() && pending.get().is_empty() {
                                    text(class = "empty-row") {
                                        "No channels yet. Add a Twitch login above to follow a channel."
                                    }
                                }
                                if move || {
                                    let needle = filter.get().trim().to_lowercase();
                                    let rows = followed_rows(channels);
                                    if needle.is_empty() || (rows.is_empty() && pending.get().is_empty()) {
                                        return false;
                                    }
                                    let matched = rows.iter().any(|row| {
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
                        TabBar(
                            class = "right-tabs",
                            tab_class = "right-tab-btn",
                            label = "Right column tabs",
                            tabs = vec![
                                Tab::new(|| "Recordings".to_owned(), rail_tab, RailTab::Recordings),
                                Tab::new(
                                    move || drops.with(|drops| drops::tab_label(drops.as_deref())),
                                    rail_tab,
                                    RailTab::Drops
                                ),
                                Tab::new(|| "Notifications".to_owned(), rail_tab, RailTab::Notifications),
                            ]
                        )
                        if move || rail_tab.get() == RailTab::Recordings {
                            RecordingsPanel(state = recordings_state.clone(), view = recordings_view.clone())
                        }
                        if move || rail_tab.get() == RailTab::Drops {
                            DropsPanel(state = drops_state.clone(), view = drops_view.clone())
                        }
                        if move || rail_tab.get() == RailTab::Notifications {
                            NotificationsPanel(state = notifications_state.clone(), view = notifications_view.clone())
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
    let avatar_state = state.clone();
    let display_name = Signal::derive_local(move || channel.with(channel_display_name));
    let login = Signal::derive_local(move || channel.with(|c| c.login.clone()));
    let edge_color = Signal::derive_local(move || chat_css_color(channel.with(|c| c.chat_color)));
    let live = Signal::derive_local(move || channel.with(|c| c.live));
    let recording =
        Signal::derive_local(move || !recording_keys(&state.pipelines.get(), id).is_empty());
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

    // Records the stream that is live now, or stops that. Recording every
    // stream of a channel is one of its settings.
    let record = UnsyncCallback::new({
        let intents = Rc::clone(&view.intents);
        let pipelines = state.pipelines;
        let settings = state.settings;
        move |()| {
            let keys = recording_keys(&pipelines.get_untracked(), id);
            if keys.is_empty() {
                intents.send(Request::RecordOnce {
                    channel: id,
                    quality: settings.get_untracked().preferred_quality.quality_ref(),
                });
            }
            for key in keys {
                intents.send(Request::PipelineStop { key, force: false });
            }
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
        let config = state.config;
        move |()| remove_channel(&view, config, &channel.get_untracked(), toasts)
    });
    let open_settings = UnsyncCallback::new({
        let mode = view.mode;
        let settings = view.settings;
        move |()| {
            settings.open_channel(id);
            mode.set(Mode::Settings);
        }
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
                    ChannelAvatar(state = avatar_state.clone(), channel = channel, class = "avatar")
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
                    row(class = "ch-record") {
                        if move || live.get() {
                            control(
                                class = "btn record-row-btn",
                                tabindex = Focus::Sequential,
                                a11y:role = Role::Button,
                                a11y:label = move || {
                                    let action = if recording.get() { "Stop recording" } else { "Record" };
                                    format!("{action} {}", display_name.get())
                                },
                                on:click = move |_| record.run(())
                            ) {
                                box(class = "record-mark", class:stop = move || recording.get()) {}
                                text {{move || if recording.get() { "Stop" } else { "Record" }}}
                            }
                        }
                    }
                    control(
                        class = "btn",
                        tabindex = Focus::Sequential,
                        a11y:label = move || format!("Settings for {}", display_name.get()),
                        on:click = move |_| open_settings.run(())
                    ) {"Settings"}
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
                    }
                    if move || !live.get() && missing.get() {
                        text(class = "row-status-word") {"offline"}
                    }
                    if move || !live.get() && !missing.get() {
                        control(
                            class = "btn row-chat-btn",
                            tabindex = Focus::Sequential,
                            a11y:label = move || format!("Open the chat of {}", display_name.get()),
                            on:click = move |_| start_watch.run(id)
                        ) {"Chat"}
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
                MenuItem(on_select = open_settings) {"Settings"}
                MenuSeparator()
                MenuItem(destructive = true, on_select = remove_select) {
                    "Remove channel"
                }
            }
        }
    }
}

/// What the daemon forgets with a removed channel.
#[derive(Clone)]
struct Restore {
    id: u64,
    record: bool,
    rules: ChannelRules,
}

/// Removes a channel and offers the undo that makes it safe.
fn remove_channel(
    view: &ViewState,
    config: RwSignal<Config, LocalStorage>,
    channel: &ChannelView,
    toasts: Option<ToastQueue>,
) {
    let id = channel.id;
    let removed = Restore {
        id,
        record: channel.record,
        rules: config.with_untracked(|config| settings_page::channel_rules(config, id)),
    };
    view.intents.send(Request::RemoveChannel(id));
    let Some(toasts) = toasts else {
        return;
    };
    let intents = Rc::clone(&view.intents);
    let restore = view.restore;
    toasts.push(
        Toast::new(format!("Removed {}", channel_display_name(channel)))
            .duration(Duration::from_secs(8))
            .action("Undo", move || {
                restore.update(|waiting| waiting.push(removed.clone()));
                intents.send(Request::AddChannel(id));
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
    let toasts = use_toaster();
    let record_once: Rc<dyn Fn()> = {
        let channels = state.channels;
        let intents = Rc::clone(&view.intents);
        let settings = state.settings;
        let login_draft = view.once_login;
        let quality_draft = view.once_quality;
        Rc::new(move || {
            let typed = login_draft.get_untracked();
            let name = typed.trim().trim_start_matches('@');
            if name.is_empty() {
                return;
            }
            let Some(channel) = channel_named(channels, name) else {
                if let Some(toasts) = &toasts {
                    toasts.push(Toast::new(format!("{name} is not one of your channels")));
                }
                return;
            };
            // A typed quality (a variant id, or a height token) wins; an
            // empty field falls back to the preferred-quality setting,
            // whose height token the daemon resolves at or below its cap.
            let typed = quality_draft.get_untracked().trim().to_owned();
            let quality = if typed.is_empty() {
                settings.get_untracked().preferred_quality.quality_ref()
            } else {
                Some(QualityRef::exact(&typed))
            };
            intents.send(Request::RecordOnce { channel, quality });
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
                        // The broadcast too: a streamer who starts over has two.
                        pipeline.with_untracked(|pipeline| pipeline.key.clone())
                    } {
                        RecordingRow(
                            state = row_state.clone(),
                            view = row_view.clone(),
                            pipeline = pipeline
                        )
                    }
                    if move || recordings(&pipelines.get()).is_empty() {
                        text(class = "empty-row") {
                            "Nothing is recording. Press Record on a live channel, or turn on Record when live in its settings. The Watch page plays what was recorded before."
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
    let id = key.channel;
    let edge_color = Signal::derive_local(move || {
        find_channel(channels, id).map_or_else(
            || format!("oklch(0.549 0.140 {:.1})", fallback_hue(id)),
            |row| row.with(|channel| chat_css_color(channel.chat_color)),
        )
    });
    let name = name_signal(channels, id);
    let title =
        Signal::derive_local(move || pipeline.with(|pipeline| pipeline.title.trim().to_owned()));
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
            "Recording".to_owned()
        } else if has_disk.get() {
            "Complete".to_owned()
        } else {
            "Stopped".to_owned()
        }
    });
    let quality = Signal::derive_local(move || {
        pipeline.with(|pipeline| {
            pipeline
                .key
                .quality
                .as_ref()
                .map(ToString::to_string)
                .or_else(|| pipeline.variant.clone())
                .unwrap_or_else(|| "best".to_owned())
        })
    });
    let coverage = Signal::derive_local(move || pipeline.with(Coverage::of));
    let size = Signal::derive_local(move || {
        let bytes = pipeline.with(|pipeline| pipeline.disk.as_ref().map_or(0, |disk| disk.bytes));
        format_bytes(bytes)
    });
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
        column(
            class = "recording",
            var:--channel-color = move || Some(edge_color.get())
        ) {
            row(class = "rec-row") {
                AvatarOf(state = state, id = id, name = name, class = "avatar rec-avatar")
                column(class = "rec-main") {
                    text(class = "rec-title") {{move || name.get()}}
                    if move || !title.get().is_empty() {
                        text(class = "rec-meta") {{move || title.get()}}
                    }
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
            column(class = "rec-body") {
                box(
                    class = "rec-line",
                    a11y:label = move || coverage.with(Coverage::saved_text)
                ) {
                    for piece in move || coverage.with(Coverage::pieces), key = |piece: &SavedPiece| piece.clone() {
                        box(class = "rec-piece", style:left = Some(piece.left), style:width = Some(piece.width)) {}
                    }
                }
                row(class = "rec-facts now") {
                    text {{move || coverage.with(Coverage::recording_at)}}
                    spacer()
                    text {{move || coverage.with(Coverage::stream_at)}}
                }
                row(class = "rec-facts") {
                    text {{move || coverage.with(Coverage::saved_text)}}
                    spacer()
                    text {{move || format!("{} · {}", size.get(), quality.get())}}
                }
                text(
                    class = "rec-facts",
                    class:missing = move || coverage.with(Coverage::is_incomplete)
                ) {{move || coverage.with(Coverage::gaps)}}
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
    let channels = state.channels;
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
                            ) {{log_line(channels, &entry)}}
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
fn ChatPill(
    id: u64,
    state: UiState,
    view: ViewState,
    active: Signal<Option<u64>, LocalStorage>,
    pill: TabPill,
) -> impl IntoView {
    let wall = view.wall.clone();
    let node = NodeRef::new();
    let on = Signal::derive_local(move || active.get() == Some(id));
    pill.follow(node, on);
    // More chats than fit scroll, and a stream that is opened opens its chat.
    let seen = RenderEffect::new(move |_: Option<()>| {
        if on.get() {
            node.scroll_to(ScrollTarget::IntoView, ScrollBehavior::Smooth);
        }
    });
    let _seen = StoredValue::new_local(seen);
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
        move |_: &mut EventCx<'_, events::Click>| {
            wall.active_chat.set(Some(id));
            wall.past_chat.set(false);
        }
    };
    let offline = offline_signal(channels, id);
    let remove_stream = view.remove_stream;
    let chats = wall.chats;
    let chat_only = Signal::derive_local(move || chats.with(|chats| chats.contains(&id)));
    let add_wall = wall.clone();

    view! {
        row(class = "chat-tab", node_ref = node) {
            control(
                class = "chat-pill",
                class:on = move || on.get(),
                class:offline = move || offline.get(),
                tabindex = Focus::Sequential,
                a11y:role = Role::Tab,
                a11y:label = move || {
                    let state = if offline.get() { " (offline)" } else { "" };
                    format!("Chat {}{state}", display_name.get())
                },
                on:click = choose
            ) {
                box(
                    class = "pill-dot",
                    style:background-color = move || (!offline.get()).then(|| pill_color.get())
                ) {}
                text(class = "chat-pill__name") {{move || display_name.get()}}
                if move || unread.get() > 0 {
                    box(class = "unread-dot") {
                        text {{move || unread.get().to_string()}}
                    }
                }
            }
            if move || chat_only.get() && !offline.get() {
                control(
                    class = "chat-pill__close",
                    tabindex = Focus::Sequential,
                    a11y:label = move || format!("Add the video of {}", display_name.get()),
                    on:click = {
                        let wall = add_wall.clone();
                        move |_| wall.add(&channels.get_untracked(), id)
                    }
                ) {
                    vector(class = "icon", prop:svg = ICON_PLAY)
                }
            }
            // One with a picture is closed there.
            if move || offline.get() || chat_only.get() {
                control(
                    class = "chat-pill__close",
                    tabindex = Focus::Sequential,
                    a11y:label = move || format!("Close the chat of {}", display_name.get()),
                    on:click = move |_| remove_stream.run(id)
                ) {
                    vector(class = "icon", prop:svg = ICON_CLOSE)
                }
            }
        }
    }
}

/// One FNV-1a step per byte.
fn mixed(hash: u64, bytes: &[u8]) -> u64 {
    bytes.iter().fold(hash, |hash, &byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x0000_0100_0000_01b3)
    })
}

/// [`msg_fingerprint`] of what a chatter wears.
fn chatter_fingerprint(chatter: &ChatUserView) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325;
    let mut mix = |bytes: &[u8]| hash = mixed(hash, bytes);
    for badge in &chatter.badges {
        mix(&badge.image.unwrap_or(0).to_le_bytes());
        mix(badge.title.as_deref().unwrap_or_default().as_bytes());
    }
    if let Some(style) = &chatter.seven_tv {
        mix(&style.badge.unwrap_or(0).to_le_bytes());
        mix(style.paint.as_deref().unwrap_or_default().as_bytes());
        mix(&style.image.unwrap_or(0).to_le_bytes());
    }
    hash
}

/// A content fingerprint for one message: its text and segment shapes.
/// A deleted flag flip or an emote-image landing (text segment becoming an
/// image segment) changes it, which recreates the keyed row.
fn msg_fingerprint(msg: &ChatMessageView) -> u64 {
    let mut hash = chatter_fingerprint(&msg.sender);
    let mut mix = |bytes: &[u8]| hash = mixed(hash, bytes);
    mix(msg.text.as_bytes());
    mix(&[u8::from(msg.deleted)]);
    if let Some(source) = &msg.source {
        mix(source.display_name.as_bytes());
        mix(&source.picture.unwrap_or(0).to_le_bytes());
    }
    if let Some(line) = undelivered(msg.delivery) {
        mix(line.as_bytes());
    }
    // What a reward is called and costs can arrive after the message.
    if let ChatKind::Redeemed { title, cost, .. } = &msg.kind {
        mix(title.as_deref().unwrap_or_default().as_bytes());
        mix(&cost.unwrap_or(0).to_le_bytes());
    }
    // And so can a party's emotes.
    if let ChatKind::Effect { falling, .. } = &msg.kind {
        for image in falling {
            mix(&image.to_le_bytes());
        }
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
            ChatSegment::GiantEmote(picture) => {
                mix(b"g");
                mix(&picture.image.to_le_bytes());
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
            ChatSegment::Link { address } => {
                mix(b"l");
                mix(address.as_bytes());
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

/// What a badge is called: Twitch's title, or the name of its set until that is
/// known.
fn badge_name(badge: &ChatBadge) -> String {
    badge
        .title
        .clone()
        .unwrap_or_else(|| badge.set.replace(['-', '_'], " "))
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

fn highlight(msg: &ChatMessageView) -> Option<Highlight> {
    if msg.mention {
        return Some(Highlight::Mention);
    }
    match msg.kind {
        ChatKind::Announcement { .. } => Some(Highlight::Announcement),
        ChatKind::Gift { .. } => Some(Highlight::Event),
        ChatKind::Notice(_) if msg.sender.id.is_some() => Some(Highlight::Event),
        ChatKind::Notice(_) | ChatKind::EmoteChange { .. } => None,
        ChatKind::Redeemed { .. } => Some(Highlight::Points),
        ChatKind::Normal | ChatKind::Action | ChatKind::GiantEmote | ChatKind::Effect { .. } => {
            msg.first_msg.then_some(Highlight::First)
        }
    }
}

/// Builds the render items for a room's ring: thread/highlight/pin facts
/// computed once per rebuild of the list.
fn chat_row_items(
    room: &ChatRoomView,
    prefs: ChatClientPrefs,
    account_id: Option<u64>,
) -> Vec<ChatItem> {
    let can_pin_room = room.own_mod || account_id == Some(room.channel);
    let pinned_id = room.pinned.as_ref().map(|pinned| pinned.message.id.clone());
    let answered: HashSet<&MessageId> = room
        .recent
        .iter()
        .filter_map(|row| row.message()?.reply.as_ref())
        .flat_map(|reply| std::iter::once(&reply.parent_id).chain(&reply.thread_root_id))
        .collect();
    shown(&room.recent, prefs, account_id)
        .into_iter()
        .map(|Shown { at, times }| {
            let msg = match &room.recent[at] {
                ChatRow::Message(msg) => msg,
                ChatRow::Moderation(row) => return ChatItem::Moderation(row.clone(), times),
                ChatRow::Redemption(row) => return ChatItem::Redemption(row.clone()),
            };
            let local = msg.id.is_local();
            let can_pin = can_pin_room && !local && !msg.deleted;
            let is_pinned = pinned_id.as_ref() == Some(&msg.id);
            let has_thread = msg.reply.is_some() || answered.contains(&msg.id);
            let highlight = highlight(msg);
            let reply_blocked =
                prefs.hide_blocked && msg.reply.as_ref().is_some_and(|reply| reply.sender_blocked);
            ChatItem::Message(ChatRowItem {
                key: (
                    msg.id.clone(),
                    msg_fingerprint(msg),
                    has_thread,
                    can_pin,
                    highlight,
                    is_pinned,
                    reply_blocked,
                ),
                msg: msg.clone(),
                has_thread,
                can_pin,
                is_pinned,
                highlight,
                reply_blocked,
            })
        })
        .collect()
}

impl ChatItem {
    /// The row it is, also after it changed.
    fn row_id(&self) -> ChatRowId {
        match self {
            Self::Message(item) => ChatRowId::Message(item.msg.id.clone()),
            Self::Moderation(row, _) => row.id(),
            Self::Redemption(row) => ChatRowId::Redemption(row.id),
        }
    }

    fn key(&self) -> ChatItemKey {
        match self {
            Self::Message(item) => ChatItemKey::Message(item.key.clone()),
            Self::Moderation(row, times) => ChatItemKey::Event(row.id(), (*times).into()),
            Self::Redemption(row) => ChatItemKey::Event(
                ChatRowId::Redemption(row.id),
                chatter_fingerprint(&row.user),
            ),
        }
    }
}

/// What a moderator did, as a sentence.
fn moderation_text(action: &ModerationAction) -> String {
    let (user, seconds) = match action {
        ModerationAction::Clear => return "Chat was cleared by a moderator.".to_owned(),
        ModerationAction::Ban(user) => return format!("{} was banned.", user.display_name),
        ModerationAction::Timeout { user, seconds } => (user, seconds.get()),
    };
    let parts: Vec<String> = [
        (seconds / 86_400, "day"),
        (seconds / 3600 % 24, "hour"),
        (seconds / 60 % 60, "minute"),
        (seconds % 60, "second"),
    ]
    .into_iter()
    .filter(|(count, _)| *count > 0)
    .map(|(count, unit)| format!("{count} {unit}{}", if count == 1 { "" } else { "s" }))
    .collect();
    format!(
        "{} was timed out for {}.",
        user.display_name,
        parts.join(" ")
    )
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

    /// The file of the channel's own points icon.
    fn points_icon(
        self,
        images: RwSignal<Rc<HashMap<u128, String>>, LocalStorage>,
    ) -> Signal<Option<String>, LocalStorage> {
        Signal::derive_local(move || {
            let id = self.with(|room| room.points_icon)??;
            images.with(|map| map.get(&id).cloned())
        })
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
    let room = ActiveRoom {
        rooms: state.chat_rooms,
        active,
    };
    let account_id = Signal::derive_local({
        let auth = state.auth;
        move || auth.with(|auth| auth.account.as_ref().map(|account| account.user_id))
    });
    let prefs = Memo::new({
        let settings = state.settings;
        move |_| settings.with(|settings| settings.chat)
    });
    let show_ts = Signal::derive_local({
        let settings = state.settings;
        move || settings.with(|settings| settings.chat.show_timestamps)
    });
    let images = state.emotes.paths;
    let points_icon = room.points_icon(images);
    // The window's own clock ticks every 30 s, too seldom to count down by.
    let now = RwSignal::new_local(crate::format::now_ms());
    let clock = set_interval(Duration::from_secs(1), move || {
        now.set(crate::format::now_ms());
    });
    let _clock = StoredValue::new_local(clock);
    // A reply, an open thread, a chosen outcome and a poll choice each name something in one
    // room.
    let room_effect = RenderEffect::new({
        let wall = wall.clone();
        move |_previous: Option<()>| {
            let active = active.get();
            if wall.dock_room.replace(active) != active {
                wall.reply_draft.set(None);
                wall.open_thread.set(None);
                wall.bet_outcome.set(None);
                wall.poll_pick.set(None);
                wall.rewards.close();
                wall.emote_picker.set(false);
                wall.tray.leave();
            }
        }
    });
    let _room_effect = StoredValue::new_local(room_effect);
    let status = Signal::derive_local(move || room.with(|room| room.status.clone()));
    let card_state = state.clone();
    let card_view = view.clone();
    let thread_state = state.clone();
    let thread_view = view.clone();
    let list_state = state.clone();
    let list_view = view.clone();
    let composer_state = state.clone();
    let composer_view = view.clone();
    let hover = Hover::new();
    provide_local_context(hover);
    let dock = NodeRef::new();
    let rewards_state = state.clone();
    let rewards_view = view.clone();
    let rewards_open = wall.rewards.open;
    let chat_following = wall.chat_following;
    let chat_away = wall.chat_away;
    let items = Memo::new(move |_| {
        let id = account_id.get();
        room.with(|room| chat_row_items(room, prefs.get(), id))
            .unwrap_or_default()
    });
    let list_of = Signal::derive_local(move || room.with(|room| room.channel));

    view! {
        column(class = "chat-body", node_ref = dock) {
            ChatHighlights(state = card_state, view = card_view, room = room, account_id = account_id, now = now)
            if move || wall.open_thread.get().is_some() {
                ChatThreadPanel(
                    state = thread_state.clone(),
                    view = thread_view.clone(),
                    room = room,
                    account_id = account_id,
                    prefs = prefs,
                    show_ts = show_ts
                )
            }
            box(class = "chat-scroll") {
            ChatList(
                items = items,
                id = ChatItem::row_id,
                version = ChatItem::key,
                row = move |item: ChatItem| view! {
                    ChatItemView(
                        state = list_state.clone(),
                        view = list_view.clone(),
                        item = item,
                        images = images,
                        show_ts = show_ts,
                        points_icon = points_icon
                    )
                },
                of = list_of,
                following = chat_following,
                away = chat_away
            ) {
                if move || status.get().is_none() {
                    text(class = "chat-empty") {"Joining chat…"}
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
            }
            control(
                class = "chat-newest",
                class:hidden = move || !chat_away.get(),
                tabindex = Focus::Sequential,
                on:click = move |_| chat_following.set(true)
            ) {"Chat paused. Go to newest"}
            }
            if move || rewards_open.get() {
                RewardsPanel(state = rewards_state.clone(), view = rewards_view.clone(), room = room)
            }
            ChatComposer(state = composer_state, view = composer_view, room = room, active = active, now = now)
            HoverCard(state = state, hover = hover, dock = dock)
        }
    }
}

/// The account's Bits, the channel points of the room in the dock, which open
/// its rewards, the drops, and the bonus chest while one is open. The chest
/// always keeps its size; what does not fit beside it is left out from the end.
#[component]
#[allow(clippy::needless_pass_by_value)]
fn ChatPoints(state: UiState, view: ViewState, room: ActiveRoom) -> impl IntoView {
    let channels = state.channels;
    let config = state.config;
    let images = state.emotes.paths;
    let points = Signal::derive_local(move || {
        let id = room.active.get()?;
        find_channel(channels, id).and_then(|row| row.with(|channel| channel.points))
    });
    let balance = Signal::derive_local(move || points.get().and_then(|points| points.balance));
    let streak = Signal::derive_local(move || {
        points
            .get()
            .and_then(|points| points.streak_value)
            .filter(|days| *days > 0)
    });
    let icon = room.points_icon(images);
    let claimable = Signal::derive_local(move || {
        if !config.with(|config| config.watchpoints_active) {
            return None;
        }
        channels.get().iter().find_map(|row| {
            row.with(|channel| {
                channel
                    .points
                    .is_some_and(|points| points.claim_available)
                    .then_some(channel.id)
            })
        })
    });
    let intents = Rc::clone(&view.intents);
    let claim = UnsyncCallback::new(move |()| {
        if let Some(channel) = claimable.get_untracked() {
            intents.send(Request::ClaimPoints { channel });
        }
    });
    let rewards = view.wall.rewards;
    let emote_picker = view.wall.emote_picker;
    let bits = state.bits;
    let drops = state.drops;
    let ready = Signal::derive_local(move || {
        drops.with(|drops| drops.as_deref().map_or(0, drops::ready_count))
    });
    let mode = view.mode;
    let rail_tab = view.rail_tab;
    let bits_label = move || format!("{} Bits", format_balance(bits.get().unwrap_or_default()));
    let points_label = move || {
        let balance = balance.get().map_or_else(String::new, format_balance);
        if points.get().is_some_and(|points| points.credited) {
            format!("{balance} channel points, earning now")
        } else {
            format!("{balance} channel points")
        }
    };
    let drops_label = move || match ready.get() {
        0 => "Drops".to_owned(),
        1 => "1 drop ready to claim".to_owned(),
        ready => format!("{ready} drops ready to claim"),
    };
    let streak_label = move || format!("Watch streak: {}", streak.get().unwrap_or_default());

    view! {
        row(class = "points-bar") {
            if move || bits.get().is_some() {
                Tooltip {
                    TooltipTrigger {
                        row(class = "pb-item", a11y:label = bits_label) {
                            vector(class = "pb-bits-icon", prop:svg = ICON_BITS)
                            text(class = "pb-balance") {{move || short_balance(bits.get().unwrap_or_default())}}
                        }
                    }
                    TooltipContent {{bits_label}}
                }
            }
            if move || balance.get().is_some() {
                Tooltip {
                    TooltipTrigger {
                        control(
                            class = "pb-item pb-open",
                            class:open = move || rewards.open.get(),
                            tabindex = Focus::Sequential,
                            a11y:label = move || format!("{}, show rewards", points_label()),
                            on:click = move |_| if rewards.open.get_untracked() {
                                rewards.close();
                            } else {
                                emote_picker.set(false);
                                rewards.open.set(true);
                            }
                        ) {
                            image(
                                class = "pb-icon",
                                class:hidden = move || icon.get().is_none(),
                                src = move || icon.get()
                            )
                            vector(
                                class = "pb-points",
                                class:hidden = move || icon.get().is_some(),
                                prop:svg = ICON_POINTS
                            )
                            text(class = "pb-balance") {{move || balance.get().map_or_else(String::new, short_balance)}}
                        }
                    }
                    TooltipContent {{points_label}}
                }
            }
            if move || drops.with(|drops| drops.is_some()) {
                Tooltip {
                    TooltipTrigger {
                        control(
                            class = "pb-item pb-open",
                            tabindex = Focus::Sequential,
                            a11y:label = move || format!("{}, open them on Home", drops_label()),
                            on:click = move |_| {
                                rail_tab.set(RailTab::Drops);
                                mode.set(Mode::Home);
                            }
                        ) {
                            vector(class = "pb-points", prop:svg = ICON_GIFT)
                            if move || ready.get() > 0 {
                                text(class = "pb-balance") {{move || ready.get().to_string()}}
                            }
                        }
                    }
                    TooltipContent {{drops_label}}
                }
            }
            if move || streak.get().is_some() {
                Tooltip {
                    TooltipTrigger {
                        row(class = "pb-item", a11y:label = streak_label) {
                            text(class = "pb-streak") {{move || format!("🔥 {}", streak.get().unwrap_or_default())}}
                        }
                    }
                    TooltipContent {{streak_label}}
                }
            }
        }
        if move || claimable.get().is_some() {
            Tooltip {
                TooltipTrigger {
                    control(
                        class = "pb-claim",
                        tabindex = Focus::Sequential,
                        a11y:label = "Claim bonus points",
                        on:click = move |_| claim.run(())
                    ) {
                        vector(class = "icon", prop:svg = ICON_CHEST)
                    }
                }
                TooltipContent {"Claim bonus points"}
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
                    hidden_pin.with(|hidden| hidden.as_ref() != Some(&pinned.message.id))
                })
                .map(|pinned| (pinned.message.id.clone(), msg_fingerprint(&pinned.message)))
        })
        .flatten()
        .into_iter()
        .collect::<Vec<_>>()
    };

    view! {
        for _pin in shown, key = |pin: &(MessageId, u64)| pin.clone() {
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
            row(class = "pin-body") {
                text(class = "pin-sender") {{move || pinned.get().map_or_else(String::new, |pinned| {
                    pinned.message.sender.display_name.clone()
                })}}
                ChatSegments(segments = segments, images = images)
            }
            row(class = "pin-head") {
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
                    a11y:label = "Dismiss pinned message",
                    on:click = move |_| hidden_pin.set(pinned.get_untracked().map(|pinned| pinned.message.id))
                ) {"Dismiss"}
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
        column(class = "chat-prediction") {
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
                        (Some(BetResult::Won), Some(won)) => format!(" · won {won}"),
                        (Some(BetResult::Won), None) => " · won".to_owned(),
                        (Some(BetResult::Lost), _) => " · lost".to_owned(),
                        (Some(BetResult::Refunded), _) => " · refunded".to_owned(),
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
            state.clear_chat_notice(channel);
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

/// The bar above the chat: one card at a time of what the room has, a chevron
/// on each side to go through them, and the card's own content underneath
/// unless that is hidden.
#[component]
fn ChatHighlights(
    state: UiState,
    view: ViewState,
    room: ActiveRoom,
    account_id: Signal<Option<u64>, LocalStorage>,
    now: RwSignal<i64, LocalStorage>,
) -> impl IntoView {
    let wall = view.wall.clone();
    let settings = wall.settings;
    let hidden =
        Signal::derive_local(move || settings.with(|settings| settings.chat.bar_collapsed));
    let hidden_pin = wall.hidden_pin;
    let bet_outcome = wall.bet_outcome;
    let poll_pick = wall.poll_pick;
    let voting = move || {
        poll_pick.with_untracked(|pick| {
            pick.as_ref().is_some_and(|(picked, _)| {
                room.with_untracked(|room| {
                    room.poll
                        .as_ref()
                        .is_some_and(|poll| poll.active && poll.id == *picked)
                })
                .unwrap_or_default()
            })
        })
    };
    let chosen = RwSignal::new_local(None::<Card>);
    let cards = Signal::derive_local(move || {
        room.with(|room| hidden_pin.with(|pin| Card::of_room(room, pin.as_ref(), || now.get())))
            .unwrap_or_default()
    });
    let card = Signal::derive_local(move || cards.with(|cards| current(cards, chosen.get())));
    let open = Signal::derive_local(move || card.get().filter(|_| !hidden.get()));
    // What has just started comes to the front, but not over a bet or a
    // vote being placed.
    let arrivals = RenderEffect::new(move |previous: Option<(Option<u64>, Vec<Card>)>| {
        let channel = room.active.get();
        let cards = cards.get();
        match previous {
            Some((before, had)) if before == channel => {
                if bet_outcome.with_untracked(Option::is_none)
                    && !voting()
                    && let Some(new) = cards.iter().find(|card| !had.contains(card))
                {
                    chosen.set(Some(*new));
                }
            }
            _ => chosen.set(None),
        }
        (channel, cards)
    });
    let _arrivals = StoredValue::new_local(arrivals);
    let go = move |forward: bool| {
        let next = cards.with_untracked(|cards| {
            neighbour(cards, current(cards, chosen.get_untracked())?, forward)
        });
        chosen.set(next);
    };

    view! {
        column(class = "chat-highlights", class:hidden = move || card.get().is_none()) {
            row(class = "highlight-bar") {
                control(
                    class = "highlight-btn",
                    class:hidden = move || cards.with(|cards| cards.len() < 2),
                    tabindex = Focus::Sequential,
                    a11y:label = "Previous card",
                    on:click = move |_| go(false)
                ) {
                    vector(class = "icon", prop:svg = ICON_CHEVRON_LEFT)
                }
                text(class = "highlight-title") {{move || card.get().and_then(|card| {
                    room.with(|room| card.title(room))
                }).unwrap_or_default()}}
                text(class = "highlight-status") {{move || card.get().and_then(|card| {
                    room.with(|room| card.status(room, || now.get()))
                }).unwrap_or_default()}}
                control(
                    class = "highlight-btn",
                    class:hidden = move || cards.with(|cards| cards.len() < 2),
                    tabindex = Focus::Sequential,
                    a11y:label = "Next card",
                    on:click = move |_| go(true)
                ) {
                    vector(class = "icon", prop:svg = ICON_CHEVRON_RIGHT)
                }
                control(
                    class = "highlight-btn",
                    tabindex = Focus::Sequential,
                    a11y:label = move || if hidden.get() { "Show the card" } else { "Hide the card" },
                    on:click = move |_| crate::settings::update(settings, |settings| {
                        settings.chat.bar_collapsed = !settings.chat.bar_collapsed;
                    })
                ) {
                    if move || hidden.get() {
                        vector(class = "icon", prop:svg = ICON_CHEVRON_DOWN)
                    } else {
                        vector(class = "icon", prop:svg = ICON_CHEVRON_UP)
                    }
                }
            }
            if move || open.get().is_some() {
                ChatCardBody(state = state.clone(), view = view.clone(), room = room, account_id = account_id, open = open)
            }
        }
    }
}

/// What the card in the bar shows under its title.
#[component]
#[allow(clippy::needless_pass_by_value, clippy::redundant_clone)]
fn ChatCardBody(
    state: UiState,
    view: ViewState,
    room: ActiveRoom,
    account_id: Signal<Option<u64>, LocalStorage>,
    open: Signal<Option<Card>, LocalStorage>,
) -> impl IntoView {
    let pin_state = state.clone();
    let pin_view = view.clone();
    let poll_state = state.clone();
    let poll_view = view.clone();
    let raid_state = state.clone();
    let raid_view = view.clone();
    let note = Signal::derive_local(move || {
        let card = open.get()?;
        room.with(|room| card.note(room)).flatten()
    });

    view! {
        column(class = "highlight-body") {
            if move || note.get().is_some() {
                text(class = "highlight-note") {{move || note.get().unwrap_or_default()}}
            }
            if move || open.get() == Some(Card::Pin) {
                ChatPinCard(state = pin_state.clone(), view = pin_view.clone(), room = room, account_id = account_id)
            }
            if move || open.get() == Some(Card::Prediction) {
                ChatPredictionCard(state = state.clone(), view = view.clone(), room = room)
            }
            if move || open.get() == Some(Card::Raid) {
                ChatRaid(state = raid_state.clone(), view = raid_view.clone(), room = room)
            }
            if move || open.get() == Some(Card::Poll) {
                ChatPoll(state = poll_state.clone(), view = poll_view.clone(), room = room)
            }
            if move || open.get() == Some(Card::HypeTrain) {
                box(class = "hype-track") {
                    box(
                        class = "hype-fill",
                        style:width = move || room.with(|room| {
                            let train = room.train.as_ref()?;
                            Some(format!("{}%", percent(train.progress, train.goal).min(100)))
                        }).flatten()
                    ) {}
                }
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
    prefs: Memo<ChatClientPrefs>,
    show_ts: Signal<bool, LocalStorage>,
) -> impl IntoView {
    let open_thread = view.wall.open_thread;
    let intents = Rc::clone(&view.intents);
    let followed = Signal::derive_local(move || {
        open_thread.with(|root| {
            root.as_ref()
                .and_then(|root| room.with(|room| room.followed.contains(root)))
                .unwrap_or_default()
        })
    });
    let images = state.emotes.paths;
    let items = Signal::derive_local({
        move || {
            let Some(thread_root_id) = open_thread.get() else {
                return Vec::<ChatRowItem>::new();
            };
            let id = account_id.get();
            room.with(|room| chat_row_items(room, prefs.get(), id))
                .unwrap_or_default()
                .into_iter()
                .filter_map(|item| match item {
                    ChatItem::Message(item) => Some(item),
                    ChatItem::Moderation(..) | ChatItem::Redemption(_) => None,
                })
                .filter(|item| {
                    item.msg.id == thread_root_id
                        || item.msg.reply.as_ref().is_some_and(|reply| {
                            reply.parent_id == thread_root_id
                                || reply.thread_root_id.as_ref() == Some(&thread_root_id)
                        })
                })
                .collect()
        }
    });
    let points_icon = room.points_icon(images);
    let row_state = state.clone();
    let row_view = view.clone();

    view! {
        column(class = "chat-thread") {
            row(class = "thread-head") {
                text(class = "card-title") {"Thread"}
                spacer()
                control(
                    class = "card-btn thread-follow",
                    class:on = move || followed.get(),
                    tabindex = Focus::Sequential,
                    a11y:label = "Notify me of new replies",
                    on:click = move |_| {
                        if let (Some(channel), Some(root)) =
                            (room.active.get_untracked(), open_thread.get_untracked())
                        {
                            intents.send(Request::ChatFollowThread {
                                channel,
                                root,
                                follow: !followed.get_untracked(),
                            });
                        }
                    }
                ) {
                    vector(class = "icon", prop:svg = ICON_FOLLOW)
                    text {{move || if followed.get() { "Following" } else { "Follow" }}}
                }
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
                            show_ts = show_ts,
                            points_icon = points_icon
                        )
                    }
                }
            }
        }
    }
}

/// What was redeemed, and its price with the icon of the channel's points.
#[component]
#[allow(clippy::needless_pass_by_value)]
fn RedeemedLabel(
    label: (String, Option<u64>),
    icon: Signal<Option<String>, LocalStorage>,
) -> impl IntoView {
    let (text, cost) = label;
    view! {
        text(class = "chat-redeemed") {{text}}
        if move || cost.is_some() {
            if move || icon.get().is_some() {
                image(class = "redeemed-icon", src = move || icon.get())
            } else {
                vector(class = "redeemed-icon", prop:svg = ICON_POINTS)
            }
            text(class = "redeemed-cost") {{cost.map_or_else(String::new, format_balance)}}
        }
    }
}

/// A chatter's name, in their color and 7TV paint, behind their 7TV badge.
#[component]
#[allow(clippy::needless_pass_by_value)]
fn ChatSender(
    state: UiState,
    sender: ChatUserView,
    images: RwSignal<Rc<HashMap<u128, String>>, LocalStorage>,
) -> impl IntoView {
    let settings = state.settings;
    let color = Some(sender_css_color(sender.color, &sender.login));
    let name = sender.display_name;
    let style = sender.seven_tv.unwrap_or_default();
    let seven_tv_badge = style.badge;
    let seven_tv_title = style
        .badge_title
        .clone()
        .unwrap_or_else(|| "7TV badge".to_owned());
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
    view! {
        if move || seven_tv_badge.is_some() && show_badges() {
            ChatBadgeView(picture = seven_tv_badge, label = String::new(), name = seven_tv_title.clone(), round = false, images = images)
        }
        text(
            class = "chat-sender",
            class:painted = painted,
            attr:text-fill-src = picture,
            style:color = move || color.clone(),
            style:background-image = paint,
            style:text-shadow = shadow
        ) {{name}}
    }
}

/// What is said under a message sent from here that Twitch does not show.
const fn undelivered(delivery: Delivery) -> Option<&'static str> {
    match delivery {
        Delivery::Sent => None,
        Delivery::Held => Some("Held by AutoMod"),
        Delivery::Refused => Some("Not sent"),
        Delivery::Unconfirmed => Some("May not have been sent"),
    }
}

/// The button that copies a chat row.
/// The height of a message's buttons, in CSS pixels (`.chat-msg-actions`).
const ACTIONS_HEIGHT: f32 = 28.0;

/// Whether the list leaves no room for a message's buttons above it. Asked when
/// the pointer comes onto the message.
#[derive(Clone, Copy)]
struct ActionsPlace {
    list: Option<ScrollAreaContext>,
    message: NodeRef,
    below: RwSignal<bool, LocalStorage>,
}

impl ActionsPlace {
    fn new() -> Self {
        Self {
            list: ScrollAreaContext::current(),
            message: NodeRef::new(),
            below: RwSignal::new_local(false),
        }
    }

    fn update(self) {
        let top = |node: NodeRef| node.window_bounds().map(|bounds| bounds.origin.y.0);
        if let Some(list) = self.list
            && let (Some(list_top), Some(top)) = (top(list.viewport()), top(self.message))
        {
            let room = (top - list_top) / self.message.scale().max(1.0);
            self.below.set(room < ACTIONS_HEIGHT);
        }
    }
}

fn copy_action(copied: String) -> impl IntoView {
    let clipboard = use_clipboard();
    view! {
        control(
            class = "msg-action",
            tabindex = Focus::Sequential,
            a11y:label = "Copy message",
            on:click = move |_| clipboard.set_text(ClipboardKind::Standard, copied.clone())
        ) {
            vector(class = "icon", prop:svg = ICON_COPY)
        }
    }
}

#[component]
#[allow(clippy::needless_pass_by_value)]
fn ChatItemView(
    state: UiState,
    view: ViewState,
    item: ChatItem,
    images: RwSignal<Rc<HashMap<u128, String>>, LocalStorage>,
    show_ts: Signal<bool, LocalStorage>,
    /// The picture of the channel's points, if they have their own.
    points_icon: Signal<Option<String>, LocalStorage>,
) -> impl IntoView {
    let place = ActionsPlace::new();
    view! {
        { match item {
            ChatItem::Message(item) => AnyView::new(view! {
                ChatMessageRow(state = state, view = view, item = item, images = images, show_ts = show_ts, points_icon = points_icon)
            }),
            ChatItem::Moderation(row, times) => {
                let mut text = moderation_text(&row.action);
                if times > 1 {
                    text = format!("{text} ({times} times)");
                }
                let copied = text.clone();
                AnyView::new(view! {
                    column(class = "chat-msg", node_ref = place.message, on:pointer_enter = move |_| place.update()) {
                        row(class = "chat-notice") {
                            if move || show_ts.get() {
                                text(class = "chat-time") {{crate::format::clock(row.at_ms)}}
                            }
                            text(class = "chat-notice-text") {{text}}
                        }
                        row(class = "chat-msg-actions", class:below = move || place.below.get()) {
                            {copy_action(copied)}
                        }
                    }
                })
            }
            ChatItem::Redemption(row) => {
                let redeemed = format!("redeemed {}", row.title);
                let copied = format!("{} {redeemed} · {}", row.user.display_name, row.cost);
                AnyView::new(view! {
                    column(class = "chat-msg hl-points", node_ref = place.message, on:pointer_enter = move |_| place.update()) {
                        row(class = "chat-msg-line") {
                            if move || show_ts.get() {
                                text(class = "chat-time") {{crate::format::clock(row.at_ms)}}
                            }
                            ChatSender(state = state, sender = row.user, images = images)
                            RedeemedLabel(label = (redeemed, Some(row.cost)), icon = points_icon)
                        }
                        row(class = "chat-msg-actions", class:below = move || place.below.get()) {
                            {copy_action(copied)}
                        }
                    }
                })
            }
        } }
    }
}

/// One emote falling over an Emote Party message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FallingEmote {
    index: u32,
    image: u128,
    /// Where it falls, in percent of the width.
    left: u32,
    delay_ms: u32,
}

/// How many emotes fall over an Emote Party message.
const PARTY_EMOTES: u32 = 12;

/// The emotes of a party message spread over its width, in no visible order.
fn falling_emotes(images: &[u128]) -> Vec<FallingEmote> {
    (0..PARTY_EMOTES)
        .zip(images.iter().cycle())
        .map(|(index, image)| FallingEmote {
            index,
            image: *image,
            left: index * 100 / PARTY_EMOTES,
            // 7 shares no factor with 12, so neighbours start far apart.
            delay_ms: (index * 7 % PARTY_EMOTES) * 250,
        })
        .collect()
}

#[component]
#[allow(clippy::needless_pass_by_value, clippy::redundant_clone)]
fn ChatMessageRow(
    state: UiState,
    view: ViewState,
    item: ChatRowItem,
    images: RwSignal<Rc<HashMap<u128, String>>, LocalStorage>,
    show_ts: Signal<bool, LocalStorage>,
    /// The picture of the channel's points, if they have their own.
    points_icon: Signal<Option<String>, LocalStorage>,
) -> impl IntoView {
    let place = ActionsPlace::new();
    let reply_draft = view.wall.reply_draft;
    let open_thread = view.wall.open_thread;
    let intents = Rc::clone(&view.intents);
    let msg = item.msg.clone();
    let deleted = msg.deleted;
    let undelivered = undelivered(msg.delivery);
    let is_undelivered = undelivered.is_some();
    let held = msg.delivery == Delivery::Held;
    let is_local = msg.id.is_local();
    // The line above the message: what happened, in Twitch's words.
    let (headline, accent) = match &msg.kind {
        ChatKind::Announcement { color } => {
            (Some("Announcement".to_owned()), Some(color.to_string()))
        }
        ChatKind::Notice(text) | ChatKind::Gift { text, .. } => (Some(text.clone()), None),
        _ => (None, None),
    };
    // A notice with nothing attached is its headline alone.
    let has_message = headline.is_none() || !msg.text.is_empty();
    // A message that can only be read: there is no longer one to answer or pin,
    // or Twitch has not named it yet.
    let nameless = msg.sender.id.is_none();
    let fixed = deleted || is_local || !has_message || nameless;
    let has_text = has_message || headline.is_some();
    let copied = if has_message {
        msg.text.clone()
    } else {
        headline.clone().unwrap_or_default()
    };
    let is_action = msg.kind == ChatKind::Action;
    let gift = match &msg.kind {
        ChatKind::Gift { text, recipient } => Some(GiftText::new(
            text,
            &msg.sender.display_name,
            recipient.as_deref(),
        )),
        _ => None,
    };
    let is_gift = gift.is_some();
    let emotes_changed = match &msg.kind {
        ChatKind::EmoteChange { provider, added } => {
            let change = if *added { "added:" } else { "removed:" };
            Some(format!("{} emote {change}", provider.name()))
        }
        _ => None,
    };
    let changes_emotes = emotes_changed.is_some();
    // A message sent with a reward has that on a line above it.
    let redeemed_with = match &msg.kind {
        ChatKind::Redeemed { title, cost, .. } => Some((
            format!("Redeemed {}", title.as_deref().unwrap_or("a reward")),
            *cost,
        )),
        _ => None,
    };
    let is_redeemed_with = redeemed_with.is_some();
    let is_highlighted = matches!(
        msg.kind,
        ChatKind::Redeemed {
            reward: RewardId::Automatic(AutomaticReward::HighlightMessage),
            ..
        }
    );
    let (effect, falling) = match &msg.kind {
        ChatKind::Effect { effect, falling } => (effect_class(*effect), falling.clone()),
        _ => ("", Vec::new()),
    };
    let falls = !falling.is_empty();
    let falling = StoredValue::new_local(falling_emotes(&falling));
    let sender = msg.sender.clone();
    let badges = msg.sender.badges.clone();
    let segments = msg.segments.clone();
    let segments_sig = Signal::derive_local(move || segments.clone());
    let bits = msg.bits;
    let sent = msg.sent_at_ms;
    let source = msg.source.clone();
    let from_elsewhere = source.is_some();
    let source = source.unwrap_or_default();
    // Its first letter stands in until the picture arrives.
    let source_label: String = source.display_name.chars().take(1).collect();
    let reply_text = msg.reply.as_ref().map(|reply| {
        if item.reply_blocked {
            return "Replying to somebody you blocked".to_owned();
        }
        format!(
            "Replying to @{}: {}",
            reply.sender_display_name,
            truncate(&reply.body, 64)
        )
    });
    // A badge draws its picture, or its text chip until that arrives.
    let chips: Vec<(usize, Option<u128>, String, String)> = badges
        .iter()
        .filter_map(|badge| {
            let label = badge_chip(&badge.set);
            (label.is_some() || badge.image.is_some()).then(|| {
                (
                    badge.image,
                    label.unwrap_or_default().to_owned(),
                    badge_name(badge),
                )
            })
        })
        .enumerate()
        .map(|(index, (image, label, name))| (index, image, label, name))
        .collect();
    let reply_cond = reply_text.clone();
    let headline_cond = headline.is_some();
    let thread_root = msg
        .reply
        .as_ref()
        .and_then(|reply| reply.thread_root_id.clone())
        .unwrap_or_else(|| msg.id.clone());
    view! {
        column(
            class = "chat-msg",
            node_ref = place.message,
            on:pointer_enter = move |_| place.update(),
            class:deleted = move || deleted,
            class:undelivered = move || is_undelivered,
            class:hl-mention = move || item.highlight == Some(Highlight::Mention),
            class:hl-announcement = move || item.highlight == Some(Highlight::Announcement),
            class:hl-event = move || item.highlight == Some(Highlight::Event),
            class:hl-points = move || item.highlight == Some(Highlight::Points),
            class:hl-first = move || item.highlight == Some(Highlight::First),
            style:border-left-color = move || accent.clone(),
            class:action = move || is_action
        ) {
            if move || reply_cond.is_some() {
                box(class = "chat-reply-quote") {
                    text {{reply_text.as_ref().map_or_else(String::new, Clone::clone)}}
                }
            }
            if move || is_gift {
                ChatGift(gift = gift.clone().unwrap_or_default(), sent = sent, show_ts = show_ts)
            }
            if move || headline_cond && !is_gift {
                row(class = "chat-notice") {
                    if move || show_ts.get() && !has_message {
                        text(class = "chat-time") {{crate::format::clock(sent)}}
                    }
                    text(class = "chat-notice-text") {{headline.clone().unwrap_or_default()}}
                }
            }
            if move || is_redeemed_with {
                box(class = "chat-redeemed-line") {
                    RedeemedLabel(label = redeemed_with.clone().unwrap_or_default(), icon = points_icon)
                }
            }
            box(class = format!("chat-effect {effect}"), class:highlighted = move || is_highlighted) {
            if move || falls {
                box(class = "effect-fall") {
                    for emote in move || falling.get_value(), key = |emote: &FallingEmote| emote.index {
                        image(
                            style:left = move || Some(format!("{}%", emote.left)),
                            style:animation-delay = move || Some(format!("{}ms", emote.delay_ms)),
                            src = move || images.with(|map| map.get(&emote.image).cloned())
                        )
                    }
                }
            }
            row(class = "chat-msg-line", class:hidden = move || !has_message) {
                if move || show_ts.get() {
                    text(class = "chat-time") {{crate::format::clock(sent)}}
                }
                if move || from_elsewhere {
                    ChatBadgeView(picture = source.picture, label = source_label.clone(), name = source.display_name.clone(), round = true, images = images)
                }
                for chip in move || chips.clone(), key = |chip: &(usize, Option<u128>, String, String)| chip.0 {
                    ChatBadgeView(picture = chip.1, label = chip.2.clone(), name = chip.3.clone(), round = false, images = images)
                }
                if move || !nameless {
                    ChatSender(state = state.clone(), sender = sender.clone(), images = images)
                }
                text(class = "chat-colon", class:hidden = move || nameless) {":"}
                if move || changes_emotes {
                    text(class = "chat-redeemed") {{emotes_changed.clone().unwrap_or_default()}}
                }
                ChatSegments(segments = segments_sig, images = images)
                if move || bits.is_some() {
                    text(class = "chat-bits") {{format!("◆{}", bits.unwrap_or(0))}}
                }
            }
            }
            if move || is_undelivered {
                text(class = "chat-undelivered", class:held = move || held) {{undelivered.unwrap_or_default()}}
            }
            if move || has_text {
                row(class = "chat-msg-actions", class:below = move || place.below.get()) {
                    {copy_action(copied.clone())}
                    control(
                        class = "msg-action",
                        class:hidden = move || fixed,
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
                    ) {
                        vector(class = "icon", prop:svg = ICON_REPLY)
                    }
                    control(
                        class = "msg-action",
                        class:hidden = move || !item.has_thread || fixed,
                        tabindex = Focus::Sequential,
                        a11y:label = "View thread",
                        on:click = {
                            let thread_root = thread_root.clone();
                            move |_| open_thread.set(Some(thread_root.clone()))
                        }
                    ) {
                        vector(class = "icon", prop:svg = ICON_THREAD)
                    }
                    control(
                        class = "msg-action",
                        class:hidden = move || !item.is_pinned || fixed,
                        tabindex = Focus::Sequential,
                        a11y:label = "Unpin",
                        on:click = {
                            let intents = Rc::clone(&intents);
                            let channel = msg.channel;
                            move |_| {
                                intents.send(Request::ChatUnpin { channel });
                            }
                        }
                    ) {
                        vector(class = "icon", prop:svg = ICON_PIN_FILLED)
                    }
                    control(
                        class = "msg-action",
                        class:hidden = move || item.is_pinned || !item.can_pin || fixed,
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
                    ) {
                        vector(class = "icon", prop:svg = ICON_PIN)
                    }
                }
            }
        }
    }
}

/// Twitch's sentence about a gifted sub, cut around the names in it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct GiftText {
    /// Empty when the sentence does not start with it, as for an anonymous
    /// gift.
    giver: String,
    middle: String,
    recipient: String,
    end: String,
    /// The gift as a whole, before the row for each person.
    whole: bool,
}

impl GiftText {
    fn new(text: &str, giver: &str, recipient: Option<&str>) -> Self {
        let (giver, rest) = text
            .strip_prefix(giver)
            .map_or(("", text), |rest| (giver, rest));
        let (middle, name, end) = recipient
            .and_then(|name| {
                let (middle, end) = rest.split_once(&format!(" to {name}"))?;
                Some((format!("{middle} to "), name, end))
            })
            .unwrap_or_else(|| (rest.to_owned(), "", ""));
        Self {
            giver: giver.to_owned(),
            middle,
            recipient: name.to_owned(),
            end: end.to_owned(),
            whole: recipient.is_none(),
        }
    }
}

/// A gifted sub, or the gift to the community that the next rows belong to.
#[component]
#[allow(clippy::needless_pass_by_value)]
fn ChatGift(gift: GiftText, sent: i64, show_ts: Signal<bool, LocalStorage>) -> impl IntoView {
    let whole = gift.whole;
    view! {
        row(class = "chat-gift", class:whole = move || whole) {
            vector(class = "icon gift-icon", prop:svg = ICON_GIFT)
            row(class = "gift-text") {
                if move || show_ts.get() {
                    text(class = "chat-time") {{crate::format::clock(sent)}}
                }
                text(class = "gift-name") {{gift.giver}}
                text {{gift.middle}}
                text(class = "gift-name") {{gift.recipient}}
                text {{gift.end}}
            }
        }
    }
}

#[component]
#[allow(clippy::needless_pass_by_value, clippy::redundant_clone)]
fn ChatBadgeView(
    picture: Option<u128>,
    label: String,
    name: String,
    /// For a channel's profile picture; Twitch's own badges are square.
    round: bool,
    images: RwSignal<Rc<HashMap<u128, String>>, LocalStorage>,
) -> impl IntoView {
    let named = Named::badge(picture, name);
    let (enter, leave) = Hover::over(named.clone());
    let (chip_enter, chip_leave) = Hover::over(named);
    let source = move || picture.and_then(|id| images.with(|map| map.get(&id).cloned()));
    let loaded = move || picture.is_some_and(|id| images.with(|map| map.contains_key(&id)));
    let unlabelled = label.is_empty();
    view! {
        image(
            class = "chat-badge-image",
            class:round = move || round,
            class:hidden = move || !loaded(),
            src = source,
            on:pointer_enter = enter,
            on:pointer_leave = leave
        )
        text(
            class = "chat-badge",
            class:round = move || round,
            class:hidden = move || unlabelled || loaded(),
            on:pointer_enter = chip_enter,
            on:pointer_leave = chip_leave
        ) {{label}}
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
        image, code, size, ..
    } = picture;
    let wide = effects & FFZ_EFFECT_GROW_X != 0;
    let slide = effects & FFZ_EFFECT_SLIDE != 0;
    let size = emote_size(size, effects);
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
            style:width = move || px(width),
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
    let width = emote_size(picture.size, 0).map(|(width, _)| format!("{width}px"));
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
fn emote_size(size: Option<(NonZeroU16, NonZeroU16)>, effects: u32) -> Option<(f32, f32)> {
    let (width, height) = size?;
    let mut size = (
        CHAT_EMOTE_HEIGHT * f32::from(width.get()) / f32::from(height.get()),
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

/// The room an emote takes with what is stacked on it: the widest of them, as
/// all share one middle.
fn stack_width(base: &EmotePicture, effects: u32, overlays: &[EmotePicture]) -> Option<f32> {
    let base = emote_size(base.size, effects)?.0;
    let over = overlays.iter().filter_map(|over| emote_size(over.size, 0));
    Some(over.fold(base, |widest, (width, _)| widest.max(width)))
}

#[component]
#[allow(clippy::needless_pass_by_value, clippy::redundant_clone)]
fn ChatPieceView(
    piece: Piece,
    images: RwSignal<Rc<HashMap<u128, String>>, LocalStorage>,
) -> impl IntoView {
    view! {
        { match piece {
            Piece::Plain(ChatSegment::Link { address }) => {
                let url = link_url(&address);
                view! {
                    box(class = "chat-seg") {
                        text(
                            class = "chat-link",
                            on:click = move |_| crate::notify::open_browser(&url)
                        ) {{address}}
                    }
                }
            }
            Piece::Plain(ChatSegment::GiantEmote(picture)) => {
                let image = picture.image;
                let source = move || images.with(|map| map.get(&image).cloned());
                view! {
                    box(class = "giant-emote", a11y:label = picture.code) {
                        image(src = source)
                    }
                }
            }
            Piece::Plain(segment) => view! {
                box(class = "chat-seg") {
                    text(class = plain_class(&segment)) {{plain_text(&segment)}}
                }
            },
            Piece::Emote { base, effects, overlays, added } => {
                let (enter, leave) = Hover::over(Named {
                    image: Some(base.image),
                    name: base.code.clone(),
                    size: base.size,
                    source: Some(base.source),
                    added,
                });
                let stack_width = stack_width(&base, effects, &overlays)
                    .map(|width| format!("{width}px"));
                view! {
                    box(
                        class = "emote-stack",
                        class:zero-space = move || effects & BTTV_EFFECT_ZERO_SPACE != 0,
                        style:width = move || stack_width.clone(),
                        on:pointer_enter = enter,
                        on:pointer_leave = leave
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

/// The page a link opens. An address typed without a scheme gets `https`, so
/// nothing but a web page can come out of this.
fn link_url(address: &str) -> String {
    let web = ["https://", "http://"].into_iter().any(|scheme| {
        address
            .get(..scheme.len())
            .is_some_and(|start| start.eq_ignore_ascii_case(scheme))
    });
    if web {
        address.to_owned()
    } else {
        format!("https://{address}")
    }
}

const fn plain_class(segment: &ChatSegment) -> &'static str {
    match segment {
        ChatSegment::Mention { .. } => "chat-mention",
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
        ChatSegment::Link { address } => address.clone(),
        ChatSegment::Emote { picture, .. } | ChatSegment::GiantEmote(picture) => {
            picture.code.clone()
        }
        ChatSegment::Modifier { code, .. } => code.clone(),
        ChatSegment::Cheer { bits, .. } => bits.to_string(),
    }
}

/// Whether a channel is live, read without subscribing.
fn is_live(channels: &[RwSignal<ChannelView, LocalStorage>], id: u64) -> bool {
    channels
        .iter()
        .any(|row| row.with_untracked(|channel| channel.id == id && channel.live))
}

/// The members with a tile: the live ones, or while none is, the one whose chat
/// is open. `members` holds each with whether it is live.
fn shown_tiles(members: &[(u64, bool)], chat: Option<u64>) -> Vec<u64> {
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
fn wall_order(known: &[u64], order: &[u64]) -> Vec<u64> {
    let mut out: Vec<u64> = Vec::new();
    for id in order {
        if out.len() < WALL_CAP && known.contains(id) && !out.contains(id) {
            out.push(*id);
        }
    }
    out
}

/// How many rows in `recent` came after the newest one seen. The ring drops
/// its oldest, so that one may be gone; then its time decides.
fn unread_since(recent: &[ChatRow], seen: Option<&(ChatRowId, i64)>, hide_blocked: bool) -> u32 {
    let counts = |row: &&ChatRow| !(hide_blocked && by_blocked(row));
    let new = match seen {
        None => recent.iter().filter(counts).count(),
        Some((id, at)) => recent.iter().rposition(|row| row.id() == *id).map_or_else(
            || {
                let newer = recent.iter().filter(|row| row.at_ms() > *at);
                newer.filter(counts).count()
            },
            |position| recent[position + 1..].iter().filter(counts).count(),
        ),
    };
    u32::try_from(new).unwrap_or(u32::MAX)
}

/// The wall members whose audio should be audible right now: unmuted, and
/// either nobody is soloed or this member is soloed (DAW mixer routing). The mini
/// player and a video that fills the screen sound like what they show.
fn audible_ids(wall: &Wall, members: &[u64]) -> Vec<u64> {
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
fn auxiliary(tiles: &[u64], primary: &[u64]) -> Vec<u64> {
    if !tiles.iter().any(|id| primary.contains(id)) {
        return Vec::new();
    }
    let others = tiles.iter().filter(|id| !primary.contains(id));
    others.copied().collect()
}

/// The wall's members, then the channels with only their chat open.
fn with_chats(mut members: Vec<u64>, chats: &[u64]) -> Vec<u64> {
    let others: Vec<u64> = chats
        .iter()
        .copied()
        .filter(|id| !members.contains(id))
        .collect();
    members.extend(others);
    members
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

/// Whether a channel has no stream now.
fn offline_signal(
    channels: RwSignal<Rc<Vec<RwSignal<ChannelView, LocalStorage>>>, LocalStorage>,
    id: u64,
) -> Signal<bool, LocalStorage> {
    Signal::derive_local(move || {
        find_channel(channels, id).is_some_and(|row| row.with(|channel| !channel.live))
    })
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

/// What an avatar without a picture shows behind its initials.
fn avatar_color(hue: f32) -> String {
    format!("oklch(0.540 0.110 {hue:.1})")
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

/// The colors Twitch gives chatters who never chose one.
const DEFAULT_CHAT_COLORS: [u32; 15] = [
    0x00ff_0000,
    0x0000_00ff,
    0x0000_8000,
    0x00b2_2222,
    0x00ff_7f50,
    0x009a_cd32,
    0x00ff_4500,
    0x002e_8b57,
    0x00da_a520,
    0x00d2_691e,
    0x005f_9ea0,
    0x001e_90ff,
    0x00ff_69b4,
    0x008a_2be2,
    0x0000_ff7f,
];

/// A chatter's name color as CSS, light enough to read on the dark dock. One
/// who has none gets a color that stays theirs.
fn sender_css_color(color: Option<ChatColor>, login: &str) -> String {
    match color {
        Some(ChatColor::Twitch(rgb)) => readable_on_dark(rgb),
        Some(color) => chat_css_color(color),
        None => {
            let sum = login.bytes().fold(0_usize, |sum, byte| {
                sum.wrapping_mul(31) + usize::from(byte)
            });
            readable_on_dark(DEFAULT_CHAT_COLORS[sum % DEFAULT_CHAT_COLORS.len()])
        }
    }
}

/// Mixes a color with white until its contrast on the dock's background is
/// 4.5 to 1, what WCAG asks of text this size.
fn readable_on_dark(rgb: u32) -> String {
    /// The relative luminance the dock's background (`--panel`) has, about.
    const DOCK: f32 = 0.009;
    let mut channels = [16, 8, 0].map(|shift| ((rgb >> shift) & 0xff) as f32);
    for _ in 0..20 {
        let [red, green, blue] = channels.map(|value| {
            let value = value / 255.0;
            if value <= 0.040_45 {
                value / 12.92
            } else {
                ((value + 0.055) / 1.055).powf(2.4)
            }
        });
        let luminance = blue.mul_add(0.0722, red.mul_add(0.2126, green * 0.7152));
        if (luminance + 0.05) / (DOCK + 0.05) >= 4.5 {
            break;
        }
        channels = channels.map(|value| (255.0 - value).mul_add(0.08, value));
    }
    let [red, green, blue] = channels.map(|value| value as u8);
    format!("rgb({red},{green},{blue})")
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

/// A balance short enough for the row under the message box: exact below
/// 10,000, then `62K` and `1.2M`. Rounds down, so it never shows more than
/// the account has.
fn short_balance(amount: u64) -> String {
    let (unit, suffix) = match amount {
        0..10_000 => return format_balance(amount),
        10_000..1_000_000 => return format!("{}K", amount / 1_000),
        1_000_000..1_000_000_000 => (1_000_000, 'M'),
        _ => (1_000_000_000, 'B'),
    };
    format!("{}.{}{suffix}", amount / unit, amount % unit / (unit / 10))
}

const fn is_recorded(pipeline: &PipelineView) -> bool {
    pipeline.recording || pipeline.disk.is_some()
}

/// How many recordings are running.
fn recording_count(pipelines: &[RwSignal<PipelineView, LocalStorage>]) -> usize {
    pipelines
        .iter()
        .filter(|pipeline| pipeline.with(is_recorded))
        .count()
}

/// The followed channel somebody typed the login or name of.
fn channel_named(
    channels: RwSignal<Rc<Vec<RwSignal<ChannelView, LocalStorage>>>, LocalStorage>,
    name: &str,
) -> Option<u64> {
    let rows = channels.get_untracked();
    rows.iter().find_map(|row| {
        row.with_untracked(|channel| {
            (channel.followed && is_named(channel, name)).then_some(channel.id)
        })
    })
}

/// A log line, with the name the channel has now.
fn log_line(
    channels: RwSignal<Rc<Vec<RwSignal<ChannelView, LocalStorage>>>, LocalStorage>,
    entry: &LogEntry,
) -> String {
    let LogEntry {
        source,
        message,
        channel,
        ..
    } = entry;
    channel.map_or_else(
        || format!("[{source}] {message}"),
        |id| {
            format!(
                "[{source}] {}: {message}",
                display_name_for(&channels.get_untracked(), id)
            )
        },
    )
}

/// The pipelines of a channel that are being recorded.
fn recording_keys(
    pipelines: &[RwSignal<PipelineView, LocalStorage>],
    channel: u64,
) -> Vec<StreamKey> {
    pipelines
        .iter()
        .filter_map(|pipeline| {
            pipeline.with(|pipeline| {
                (pipeline.key.channel == channel && pipeline.recording)
                    .then(|| pipeline.key.clone())
            })
        })
        .collect()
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
const ICON_CHEVRON_LEFT: &str = r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24"><path d="M15 5L8 12L15 19" stroke="currentColor" stroke-width="2.4" stroke-linecap="round" stroke-linejoin="round" fill="none"/></svg>"#;
const ICON_CHEVRON_RIGHT: &str = r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24"><path d="M9 5L16 12L9 19" stroke="currentColor" stroke-width="2.4" stroke-linecap="round" stroke-linejoin="round" fill="none"/></svg>"#;
const ICON_CHEVRON_UP: &str = r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24"><path d="M5 15L12 8L19 15" stroke="currentColor" stroke-width="2.4" stroke-linecap="round" stroke-linejoin="round" fill="none"/></svg>"#;
const ICON_CHEVRON_DOWN: &str = r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24"><path d="M5 9L12 16L19 9" stroke="currentColor" stroke-width="2.4" stroke-linecap="round" stroke-linejoin="round" fill="none"/></svg>"#;
const ICON_PIN: &str = r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24"><path d="M9.5 2.5h5V9l4.5 6H5L9.5 9zM11 15h2v6.5h-2z" stroke="currentColor" stroke-width="1.5" fill="none"/></svg>"#;
const ICON_PIN_FILLED: &str = r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24"><path d="M9.5 2.5h5V9l4.5 6H5L9.5 9zM11 15h2v6.5h-2z" stroke="currentColor" stroke-width="1.5" fill="currentColor"/></svg>"#;
const ICON_PIN_SMALL: &str = r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24"><path d="M9.5 2.5h5V9l4.5 6H5L9.5 9zM11 15h2v6.5h-2z" stroke="currentColor" stroke-width="1.7" fill="none"/></svg>"#;
const ICON_GRIP: &str = r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24"><path d="M5 9h14M5 15h14" stroke="currentColor" stroke-width="2" stroke-linecap="round" fill="none"/></svg>"#;
const ICON_PLAY: &str = r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 12 12"><path d="M2 1.5L10.5 6L2 10.5Z" fill="currentColor"/></svg>"#;
const ICON_PAUSE: &str = r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24"><path d="M6 4h4.5v16H6zM13.5 4H18v16h-4.5z" fill="currentColor"/></svg>"#;
const ICON_SPEAKER: &str = r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24"><path d="M4 9v6h4l5 4V5L8 9H4z" fill="currentColor"/><path d="M16 8.5a5 5 0 0 1 0 7M18.5 6a8.5 8.5 0 0 1 0 12" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" fill="none"/></svg>"#;
const ICON_SPEAKER_MUTED: &str = r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24"><path d="M4 9v6h4l5 4V5L8 9H4z" fill="currentColor"/><path d="M4 4l16 16" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" fill="none"/></svg>"#;
const ICON_FS_EXPAND: &str = r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 16 16"><path d="M6 1H1v5M10 1h5v5M15 10v5h-5M6 15H1v-5" stroke="currentColor" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round" fill="none"/></svg>"#;
const ICON_FS_COMPRESS: &str = r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 16 16"><path d="M1 6h5V1M15 6h-5V1M10 15v-5h5M6 15v-5H1" stroke="currentColor" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round" fill="none"/></svg>"#;
const ICON_CHAT: &str = r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24"><path d="M21 11.5a8.38 8.38 0 0 1-.9 3.8 8.5 8.5 0 0 1-7.6 4.7 8.38 8.38 0 0 1-3.8-.9L3 21l1.9-5.7a8.38 8.38 0 0 1-.9-3.8 8.5 8.5 0 0 1 4.7-7.6 8.38 8.38 0 0 1 3.8-.9h.5a8.48 8.48 0 0 1 8 8z" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" fill="none"/></svg>"#;
const ICON_CHEVRON: &str = r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24"><path d="M6 9l6 6 6-6" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" fill="none"/></svg>"#;
const ICON_COPY: &str = r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24"><path d="M9 9h11v11H9zM5 15H4V4h11v1" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" fill="none"/></svg>"#;
const ICON_BITS: &str = r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24"><path d="M12 3L4.5 14 12 21l7.5-7z" stroke="currentColor" stroke-width="2" stroke-linejoin="round" fill="none"/><path d="M4.5 14L12 11.5l7.5 2.5L12 21z" fill="currentColor"/></svg>"#;
const ICON_GIFT: &str = r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24"><path d="M4 11h16v9H4zM3 7h18v4H3zM12 7v13M12 7S10.500 3 8 3a2 2 0 0 0 0 4zM12 7s1.500-4 4-4a2 2 0 0 1 0 4z" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" fill="none"/></svg>"#;
const ICON_CHEST: &str = r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24"><path d="M4 11V9a4 4 0 0 1 4-4h8a4 4 0 0 1 4 4v2M3 11h18v8H3zM12 10v5" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" fill="none"/></svg>"#;
const ICON_POINTS: &str = r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24"><circle cx="12" cy="12" r="9" stroke="currentColor" stroke-width="2" fill="none"/><path d="M12 7a5 5 0 0 1 5 5" stroke="currentColor" stroke-width="2" stroke-linecap="round" fill="none"/></svg>"#;
const ICON_EMOTE: &str = r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24"><circle cx="12" cy="12" r="9" stroke="currentColor" stroke-width="2" fill="none"/><path d="M8 14a4.500 4.500 0 0 0 8 0M9 9.500v.01M15 9.500v.01" stroke="currentColor" stroke-width="2" stroke-linecap="round" fill="none"/></svg>"#;
const ICON_FOLLOW: &str = r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24"><path d="M6 16V11a6 6 0 0 1 12 0v5l2 2H4zM10 21h4" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" fill="none"/></svg>"#;
const ICON_REPLY: &str = r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24"><path d="M9 6L4 11l5 5M4 11h10a6 6 0 0 1 6 6v1" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" fill="none"/></svg>"#;
const ICON_THREAD: &str = r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24"><path d="M5 5v11a3 3 0 0 0 3 3h11M10 6h9M10 12h9" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" fill="none"/></svg>"#;

#[cfg(test)]
mod tests {
    #[test]
    fn a_big_balance_is_shortened_and_never_rounded_up() {
        for (amount, short) in [
            (0, "0"),
            (9_999, "9,999"),
            (10_000, "10K"),
            (62_936, "62K"),
            (999_999, "999K"),
            (1_299_999, "1.2M"),
            (2_000_000_000, "2.0B"),
        ] {
            assert_eq!(short_balance(amount), short);
        }
    }

    #[test]
    fn a_gift_is_cut_around_the_names_in_it() {
        let person = GiftText::new("A gifted a Tier 1 sub to Bee!", "A", Some("Bee"));
        assert_eq!(
            (
                &*person.giver,
                &*person.middle,
                &*person.recipient,
                &*person.end
            ),
            ("A", " gifted a Tier 1 sub to ", "Bee", "!")
        );
        let whole = GiftText::new("A is gifting 5 Tier 1 Subs!", "A", None);
        assert_eq!(
            (&*whole.giver, &*whole.middle),
            ("A", " is gifting 5 Tier 1 Subs!")
        );
        assert!(whole.whole);
        // Neither name is where it is looked for.
        let unknown = GiftText::new(
            "An anonymous user gifted a sub!",
            "AnAnonymousGifter",
            Some("B"),
        );
        assert_eq!(
            (&*unknown.giver, &*unknown.middle),
            ("", "An anonymous user gifted a sub!")
        );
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

    #[test]
    fn catch_up_runs_by_itself_until_the_user_goes_back() {
        use CatchUpWish::Auto;
        use CatchUpWish::Held;
        use CatchUpWish::Off;
        use CatchUpWish::On;
        let back = PendingSeek::Precise(1);
        assert!(Auto.runs(false));
        assert!(!Auto.runs(true), "a sync group plays at normal speed");
        assert_eq!(Auto.sought(back), Held);
        assert_eq!(Held.sought(PendingSeek::LiveEdge), Auto);
        assert_eq!(Held.toggled(false), On);
        assert_eq!(On.sought(back), Held);
        assert_eq!(Auto.toggled(false), Off);
        assert_eq!(Off.sought(PendingSeek::LiveEdge), Off, "off stays off");
        let (fast, slow) = (
            CatchUpWish::At(Speed::of(2.0)),
            CatchUpWish::At(Speed::of(0.5)),
        );
        assert!(fast.runs(false) && !slow.runs(false));
        assert_eq!(fast.sought(back), fast);
        assert_eq!(fast.sought(PendingSeek::LiveEdge), Auto);
        assert_eq!(slow.toggled(false), On);
    }

    #[test]
    fn catch_up_holds_only_when_far_behind_for_a_while() {
        let start = std::time::Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        let mut catch_up = CatchUp::default();
        assert!(!catch_up.stays_far(at(0), true));
        assert!(!catch_up.stays_far(at(500), false));
        assert!(!catch_up.stays_far(at(1_200), true), "it starts over");
        assert!(catch_up.stays_far(at(2_300), true));
    }

    #[test]
    fn ticks_keep_their_pace_and_missed_ones_are_not_made_up_for() {
        let start = std::time::Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        // One that ran late or took a while does not move the next.
        assert_eq!(next_tick(at(0), FRAME_TICK, at(3)), at(16));
        // After a stall it goes on from there.
        assert_eq!(next_tick(at(16), FRAME_TICK, at(500)), at(500));
        assert_eq!(next_tick(at(500), FRAME_TICK, at(501)), at(516));
    }

    /// Plays from `behind` seconds behind the newest media, which comes `piece`
    /// seconds at a time. Returns the media there is and the speed at each tick.
    fn play_catch_up(behind: f64, piece: f64, seconds: u64, pace: Pace) -> Vec<(f64, f64)> {
        const TICK: Duration = Duration::from_millis(16);
        let start = std::time::Instant::now();
        let mut catch_up = CatchUp::default();
        catch_up.enable();
        let mut position = -behind;
        let mut ticks = Vec::new();
        let mut elapsed = Duration::ZERO;
        while elapsed < Duration::from_secs(seconds) {
            let newest = (elapsed.as_secs_f64() / piece).floor() * piece;
            let speed = f64::from(catch_up.current_speed);
            position = speed.mul_add(TICK.as_secs_f64(), position);
            catch_up.update(start + elapsed, newest - position, 0, pace);
            elapsed += TICK;
            ticks.push((newest - position, f64::from(catch_up.current_speed)));
        }
        ticks
    }

    /// Small pieces as they download, and whole segments.
    const PIECES: [f64; 2] = [0.1, 2.0];

    fn up_to(top: f64) -> Pace {
        Pace::UpTo(Speed::of(top))
    }

    #[test]
    fn far_behind_it_plays_at_the_top_speed_and_slows_down_evenly() {
        for piece in PIECES {
            for pace in [
                up_to(3.2),
                up_to(8.0),
                Pace::Picked(Speed::of(3.2)),
                Pace::Picked(Speed::FASTEST),
            ] {
                let (Pace::UpTo(top) | Pace::Picked(top)) = pace;
                let ticks = play_catch_up(400.0, piece, 400, pace);
                assert!(ticks.iter().all(|(left, _)| *left > 0.0), "it runs dry");
                let fastest = ticks.iter().map(|(_, speed)| *speed).fold(0.0, f64::max);
                assert!((fastest - top.factor()).abs() < 0.02, "{fastest} of {top}");
                let start = ticks
                    .iter()
                    .position(|(_, speed)| *speed >= fastest - 0.02)
                    .expect("the top");
                for pair in ticks[start..].windows(2) {
                    let change = pair[1].1 - pair[0].1;
                    assert!(
                        (-0.06..0.03).contains(&change),
                        "a step of {change} to {pace:?}"
                    );
                }
                let (_, last) = ticks.last().expect("ticks");
                assert!((last - 1.0).abs() < 0.02, "{last}x in the end");
            }
        }
    }

    #[test]
    fn the_time_to_live_is_what_catching_up_takes() {
        for pace in [up_to(1.5), up_to(3.2), Pace::Picked(Speed::of(2.0))] {
            for behind in [60.0, 600.0] {
                let told = pace.time_to_live(behind);
                let ticks = play_catch_up(behind, 0.1, told as u64 + 60, pace);
                let there = ticks
                    .iter()
                    .position(|(left, _)| *left < CAUGHT_UP)
                    .expect("caught up");
                let took = there as f64 * 0.016;
                assert!(
                    (took - told).abs() < 12.0,
                    "{took} and not {told} s at {pace:?}"
                );
            }
        }
        // Twice the speed gains one second a second, and not two.
        let hour = Pace::Picked(Speed::of(2.0)).time_to_live(3_600.0);
        assert!((3_600.0..3_620.0).contains(&hour), "{hour}");
    }

    #[test]
    fn a_higher_top_speed_changes_nothing_close_to_live() {
        for behind in [1.0, 5.0, 10.0] {
            let speeds = [1.5, 3.2, 8.0].map(|top| up_to(top).speed(behind));
            assert!(speeds.iter().all(|speed| (speed - speeds[0]).abs() < 1e-9));
        }
        assert!(up_to(1.2).speed(3_600.0) <= 1.2);
        assert!(up_to(3.2).speed(3_600.0) > 3.19);
    }

    #[test]
    fn catch_up_takes_about_half_a_minute_from_ten_seconds_behind() {
        for piece in PIECES {
            for (behind, fastest) in [(5.0, 1.4), (10.0, 1.45)] {
                let ticks = play_catch_up(behind, piece, 60, up_to(1.5));
                let segment = &ticks[33 * 1000 / 16..36 * 1000 / 16];
                let least = segment
                    .iter()
                    .map(|(left, _)| *left)
                    .fold(f64::MAX, f64::min);
                assert!(least < 1.0, "{least} s left from {behind}");
                let top = ticks.iter().map(|(_, speed)| *speed).fold(1.0, f64::max);
                assert!(top < fastest, "{top}x from {behind} s behind");
            }
            let far = play_catch_up(600.0, piece, 60, up_to(1.5));
            assert!(far.iter().all(|(_, speed)| *speed < 1.5));
        }
    }

    #[test]
    fn catch_up_changes_speed_without_a_jump_and_settles() {
        for piece in PIECES {
            let ticks = play_catch_up(10.0, piece, 90, up_to(1.5));
            assert!(ticks.iter().all(|(left, _)| *left > 0.0), "it runs dry");
            for pair in ticks.windows(2) {
                let change = (pair[1].1 - pair[0].1).abs();
                assert!(change < 0.03, "a step of {change}");
            }
            // It only ever slows down once it has sped up.
            let top = ticks
                .iter()
                .enumerate()
                .max_by(|a, b| a.1.1.total_cmp(&b.1.1))
                .map_or(0, |(at, _)| at);
            for pair in ticks[top..].windows(2) {
                assert!(pair[1].1 <= pair[0].1 + 0.02, "faster again");
            }
            // Once there it plays at normal speed, also between segments.
            let settled = &ticks[60 * 1000 / 16..];
            assert!(settled.iter().all(|(_, speed)| (speed - 1.0).abs() < 0.02));
        }
    }

    use std::num::NonZeroU64;

    use siphon_shared::riffle::ModeratedUser;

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

    #[test]
    fn keys_are_for_the_stream_under_the_pointer_or_the_first_primary_one() {
        let wall = [1, 2, 3, 4];
        assert_eq!(subject(&wall, Some(4), &[3, 2]), Some(4));
        assert_eq!(subject(&wall, None, &[3, 2]), Some(2), "in display order");
        assert_eq!(subject(&wall, Some(9), &[]), Some(1), "it left the wall");
        assert_eq!(subject(&[], Some(9), &[9]), None);
    }

    #[test]
    fn dark_names_are_lightened_until_they_read() {
        assert_eq!(readable_on_dark(0x0000_ff7f), "rgb(0,255,127)");
        assert_ne!(readable_on_dark(0x0000_00ff), "rgb(0,0,255)");
        assert_ne!(readable_on_dark(0x0000_0000), "rgb(0,0,0)");
        assert_eq!(
            sender_css_color(None, "moonpetal"),
            sender_css_color(None, "moonpetal")
        );
    }

    #[test]
    fn the_live_edge_moves_between_its_reports() {
        let start = std::time::Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        let mut edge = LiveEdge::default();
        assert_eq!(edge.at(at(0), 100_000), 100_000);
        assert_eq!(edge.at(at(1_000), 100_000), 100_998, "no report yet");
        assert_eq!(edge.at(at(2_000), 102_000), 102_000);
        assert_eq!(edge.at(at(14_000), 102_000), 102_000, "a stalled stream");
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

    #[test]
    fn unread_messages_are_counted_in_a_full_ring() {
        let ring = |ids: std::ops::Range<i64>| -> Vec<ChatRow> {
            ids.map(|id| ChatRow::Message(message(id))).collect()
        };
        assert_eq!(unread_since(&ring(0..3), None, true), 3);
        // Two more arrived and the two oldest left: the length did not change.
        let seen = (ChatRowId::Message(message(199).id), 199);
        assert_eq!(unread_since(&ring(2..202), Some(&seen), true), 2);
        assert_eq!(unread_since(&ring(0..200), Some(&seen), true), 0);
        // The message last seen has left the ring.
        let seen = (ChatRowId::Message(MessageId::Local(1)), 150);
        assert_eq!(unread_since(&ring(0..200), Some(&seen), true), 49);
    }

    #[test]
    fn a_timeout_says_how_long() {
        let bob = ModeratedUser {
            id: NonZeroU64::MIN,
            display_name: "x".to_owned(),
            blocked: false,
        };
        let timeout = |seconds: u32| ModerationAction::Timeout {
            user: bob.clone(),
            seconds: seconds.try_into().expect("not zero"),
        };
        assert_eq!(
            moderation_text(&timeout(1800)),
            "x was timed out for 30 minutes."
        );
        assert_eq!(
            moderation_text(&timeout(3601)),
            "x was timed out for 1 hour 1 second."
        );
        assert_eq!(
            moderation_text(&ModerationAction::Ban(bob)),
            "x was banned."
        );
    }

    fn message(sent_at_ms: i64) -> ChatMessageView {
        ChatMessageView {
            channel: 1,
            id: MessageId::Twitch(sent_at_ms.unsigned_abs().into()),
            sender: ChatUserView {
                seven_tv: None,
                id: NonZeroU64::new(1),
                login: "alice".to_owned(),
                display_name: "Alice".to_owned(),
                color: None,
                badges: Vec::new(),
                blocked: false,
            },
            sent_at_ms,
            kind: ChatKind::Normal,
            text: String::new(),
            segments: Vec::new(),
            reply: None,
            bits: None,
            first_msg: false,
            deleted: false,
            delivery: Delivery::Sent,
            source: None,
            mention: false,
        }
    }

    #[test]
    fn a_link_only_opens_web_pages() {
        assert_eq!(link_url("twitch.tv/a"), "https://twitch.tv/a");
        assert_eq!(link_url("HTTP://a.tv"), "HTTP://a.tv");
        assert_eq!(link_url("https://a.tv"), "https://a.tv");
        assert_eq!(link_url("file:///a"), "https://file:///a");
    }

    #[test]
    fn a_stack_is_as_wide_as_its_widest_emote() {
        let emote = |width| EmotePicture {
            image: 1,
            code: String::new(),
            size: NonZeroU16::new(width).zip(NonZeroU16::new(32)),
            source: siphon_shared::riffle::EmoteSource::Twitch,
        };
        let wide_alert = [emote(96)];
        assert_eq!(stack_width(&emote(32), 0, &[]), Some(26.0));
        assert_eq!(stack_width(&emote(32), 0, &wide_alert), Some(78.0));
        assert_eq!(
            stack_width(&emote(32), FFZ_EFFECT_GROW_X, &wide_alert),
            Some(78.0)
        );
        assert_eq!(
            stack_width(&emote(64), FFZ_EFFECT_GROW_X, &wide_alert),
            Some(104.0)
        );
    }

    #[test]
    fn ffz_wide_doubles_the_layout_width_up_to_the_cap() {
        let pixels = |width, height| NonZeroU16::new(width).zip(NonZeroU16::new(height));
        let width =
            |width, height, effects| emote_size(pixels(width, height), effects).map(|size| size.0);
        assert_eq!(width(56, 56, 0), Some(26.0));
        assert_eq!(width(56, 56, FFZ_EFFECT_GROW_X), Some(52.0));
        assert_eq!(
            width(600, 56, FFZ_EFFECT_GROW_X),
            Some(CHAT_EMOTE_MAX_WIDTH)
        );
        assert_eq!(emote_size(None, FFZ_EFFECT_GROW_X), None);
        assert_eq!(
            emote_size(pixels(112, 56), FFZ_EFFECT_ROTATE),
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
