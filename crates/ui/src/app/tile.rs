//! One stream being decoded, and where in it the user wants to be.
use std::num::NonZeroU16;
use std::time::Duration;

use siphon_shared::few::FewMap;
use siphon_shared::riffle::AUDIO_ONLY;
use siphon_shared::riffle::Origin;
use siphon_shared::riffle::PlaybackPosition;
use siphon_shared::riffle::QualityRef;
use siphon_shared::riffle::StreamKey;
use siphon_shared::riffle::StreamPlayback;

use super::catch_up::CatchUp;

/// Lanes being decoded: one player per wall tile, owned by the window (`run`), not `UiState` — a
/// player is a thread and an audio stream, not protocol state. Every
/// wall player is rendered; audibility follows the per-stream Mute/Solo
/// mixer toggles (mute zeroes output but keeps the transport running).
pub(super) struct WatchState {
    pub(super) tiles: FewMap<StreamKey, Tile>,
    /// Where the streams that closed while paused go on.
    pub(super) paused_at: FewMap<u64, WantedSeek>,
    /// When a stream that just failed may be opened again.
    pub(super) retry_at: FewMap<StreamKey, std::time::Instant>,
    /// Why a stream last failed, shown on its tile until its next frame.
    pub(super) failures: FewMap<u64, String>,
}

impl WatchState {
    pub(super) const fn new() -> Self {
        Self {
            tiles: FewMap::new(),
            paused_at: FewMap::new(),
            retry_at: FewMap::new(),
            failures: FewMap::new(),
        }
    }

    /// Notes why a stream could not go on, and holds it back for a moment.
    pub(super) fn fail(&mut self, key: &StreamKey, failure: String) {
        tracing::warn!(target: "media", channel = key.channel, "{failure}");
        self.retry_at
            .insert(key.clone(), std::time::Instant::now() + REOPEN_DELAY);
        self.failures.insert(key.channel, failure);
    }

    pub(super) fn tile_mut(&mut self, channel: u64) -> Option<(&StreamKey, &mut Tile)> {
        self.tiles
            .iter_mut()
            .find(|(key, _)| key.channel == channel)
    }
}

/// What one tick sees of the wall, looked up once for all its streams.
pub(super) struct Look {
    /// The members that are live.
    pub(super) live: Vec<u64>,
    /// The streams with a picture (see [`Wall::shown_of`]).
    pub(super) shown: Vec<u64>,
    /// The one of them that comes before the others.
    pub(super) main: Option<u64>,
    /// The live edge the daemon reports of each channel, in milliseconds.
    pub(super) edges: FewMap<u64, u64>,
}

/// One stream being decoded.
#[allow(clippy::struct_excessive_bools, reason = "each is its own small state")]
pub(super) struct Tile {
    pub(super) player: crate::decode::Player,
    /// The quality it was last asked for in.
    pub(super) quality: Option<QualityRef>,
    /// When it was opened: the grace window before the daemon's lane row
    /// exists (attach resolves variants and spawns the pipeline).
    pub(super) opened_at: std::time::Instant,
    /// Whether the lane row has been seen: only its later disappearance
    /// means the lane is gone (before that, absence is just slow attach).
    pub(super) saw_lane: bool,
    /// Where the user wants to be, not sent yet: more key presses may follow.
    pub(super) wanted_seek: Option<WantedSeek>,
    /// A seek sent, awaiting its `StreamStarted`.
    pub(super) pending_seek: Option<PendingSeek>,
    /// When the daemon was last asked to seek.
    pub(super) asked_at: Option<std::time::Instant>,
    /// Whether the last seek went to a place behind the live edge.
    pub(super) sought_back: bool,
    /// Whether it opened to go on from a place, and its seek there is not sent
    /// yet. It makes no sound until then.
    pub(super) arriving: bool,
    pub(super) edge: LiveEdge,
    /// How far behind live it was when the controls last looked, and when.
    pub(super) lag: Option<(std::time::Instant, u64)>,
    pub(super) last_heartbeat: std::time::Instant,
    /// What the daemon was last told of it.
    pub(super) wish: Wish,
    pub(super) last_sent_ms: Option<i64>,
    /// How fast it played by the last heartbeat.
    pub(super) last_rate: f32,
    /// Set while it is paused.
    pub(super) pause: Option<Pause>,
    /// Where a recording was when it last moved, and when.
    pub(super) moved: Option<(std::time::Instant, u64)>,
    /// A recording that played to its end, where it was paused. It starts over
    /// when it plays on.
    pub(super) finished: bool,
    /// Catch-up servo state (see [`CatchUp`]).
    pub(super) catch_up: CatchUp,
    /// How fast it plays.
    pub(super) speed: f32,
    /// The last [`Tile::audio_gaps`].
    pub(super) known_gaps: u64,
}

impl Tile {
    pub(super) fn new(
        player: crate::decode::Player,
        quality: Option<QualityRef>,
        wish: Wish,
    ) -> Self {
        let now = std::time::Instant::now();
        Self {
            player,
            quality,
            opened_at: now,
            saw_lane: false,
            wanted_seek: None,
            pending_seek: None,
            asked_at: None,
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
            speed: 1.0,
            known_gaps: 0,
        }
    }

    /// Whether this stream, opened as `key`, can go on as `wanted` without being
    /// opened again. That takes the same broadcast in another quality, and both
    /// with a picture.
    pub(super) fn goes_on_as(&self, key: &StreamKey, wanted: &StreamKey) -> bool {
        let pictured = |quality: &Option<QualityRef>| !matches!(quality, Some(QualityRef::Exact(id)) if **id == *AUDIO_ONLY);
        key == wanted
            || (key.channel == wanted.channel
                && key.stream_id == wanted.stream_id
                && key.origin == wanted.origin
                && key.origin != Origin::Recording
                && pictured(&self.quality)
                && pictured(&wanted.quality))
    }

    /// How many times its audio had a gap or lost a part.
    pub(super) fn audio_gaps(&self) -> u64 {
        let stats = self.player.stats();
        stats.underruns.saturating_add(stats.audio_samples_dropped)
    }

    /// Plays it at `speed` from now on. Returns whether that is a new one.
    pub(super) fn play_at(&mut self, speed: f32) -> bool {
        let changes = self.speed.to_bits() != speed.to_bits();
        if changes {
            self.speed = speed;
            self.player.set_speed(speed);
        }
        changes
    }

    /// Whether it plays evenly with no seek or delay on its way, so that a sync
    /// group can measure it. That takes normal speed, or one that is `shared` with
    /// the group and close enough to normal to be only resampled.
    pub(super) fn is_steady(&self, shared: bool) -> bool {
        let most = if shared { RESAMPLED } else { f32::EPSILON };
        self.wanted_seek.is_none()
            && self.pending_seek.is_none()
            && self.pause.is_none()
            && (self.speed - 1.0).abs() <= most
            && self.player.tap().is_settled()
            && self.player.has_started()
    }

    /// Where it is playing, in broadcast milliseconds.
    pub(super) fn position_ms(&self) -> Option<u64> {
        if self.pause.is_some() {
            // The picture on screen. After a seek the sound starts before it.
            return self.player.last_put_pts();
        }
        self.player
            .position()
            .and_then(|ms| u64::try_from(ms).ok())
            .or_else(|| self.player.last_put_pts())
    }

    /// Where in what was received a seek goes, if it can do without the daemon.
    /// `edge_ms` is the live edge that the daemon reports.
    pub(super) fn here(&self, seek: PendingSeek, edge_ms: Option<u64>) -> Option<u64> {
        // A parked stream gets nothing new until it is sought.
        if self.pending_seek.is_some() || self.pause.is_some_and(|pause| pause.parked) {
            return None;
        }
        let (from_ms, to_ms) = self.player.reach()?;
        within_reach(seek, edge_ms, from_ms..=to_ms, self.position_ms()?)
    }

    /// The seek that puts this stream's successor where it was. Live needs
    /// none: that is where a stream opens.
    pub(super) fn resume(&self, now: std::time::Instant) -> Option<WantedSeek> {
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
pub(super) struct Pause {
    /// When it was paused, or last sought since.
    pub(super) since: std::time::Instant,
    /// Whether the daemon was asked to stop sending.
    pub(super) parked: bool,
}

/// How long a paused stream still receives.
pub(super) const PAUSE_HOLD: Duration = Duration::from_secs(5);

/// The live edge as it moves between the updates that report it. It comes a
/// segment at a time, and a delay measured against that would swing by seconds.
#[derive(Default)]
pub(super) struct LiveEdge {
    seen: Option<(std::time::Instant, u64)>,
}

impl LiveEdge {
    /// The edge now, in broadcast milliseconds, when `reported` is the newest.
    pub(super) fn at(&mut self, now: std::time::Instant, reported: u64) -> u64 {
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

/// The furthest from normal speed at which streams that share a speed can still be
/// compared. Further off, each keeps its pitch by cuts of its own.
pub(super) const RESAMPLED: f32 = 0.05;

/// How often the controls look again at whether a stream is live or behind. The
/// delay they show follows every frame (see [`Readout`]), and this keeps up with
/// it where no frame arrives.
pub(super) const LAG_REFRESH: Duration = Duration::from_millis(500);

/// How long a stream may take to get its lane row.
const OPEN_GRACE: Duration = Duration::from_secs(15);

/// How long a seek waits for the first media of a stream that just opened.
pub(super) const FIRST_MEDIA: Duration = Duration::from_secs(5);

/// How long the daemon may take to answer a seek. The player goes on with what
/// arrives after as long.
pub(super) const SEEK_ANSWER: Duration = Duration::from_secs(10);

/// How long a stream that failed waits before it is opened again.
const REOPEN_DELAY: Duration = Duration::from_secs(1);

impl Tile {
    /// Why this tile has to be closed, if it does. The daemon removes a lane
    /// that ended, and a new connection starts with none, so this is also what
    /// reopens every tile after a reconnect.
    pub(super) fn ended(
        &mut self,
        has_lane: bool,
        now: std::time::Instant,
    ) -> Option<&'static str> {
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

/// The playback a lane is opened with, or a report of where it is.
pub(super) const fn playback_at(
    position: PlaybackPosition,
    wish: Wish,
    rate: f32,
) -> StreamPlayback {
    StreamPlayback {
        position,
        rate,
        // Zero is no limit. With any other, the daemon sends no further ahead of
        // the position than that.
        buffer_ms: if wish.parked { 1 } else { 0 },
        adaptive: wish.adaptive,
        focused: wish.focused,
        height: wish.height,
        less: wish.less,
        transcodes: wish.transcodes,
    }
}

/// What a stream is to be served, and what it may be served when the connection
/// is short of room.
#[allow(
    clippy::struct_excessive_bools,
    reason = "each is its own fact about the stream"
)]
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct Wish {
    /// Its quality is on Auto.
    pub(super) adaptive: bool,
    /// It is the one being watched, and not one beside it.
    pub(super) focused: bool,
    /// How high it is drawn, in device pixels.
    pub(super) height: Option<NonZeroU16>,
    /// How many qualities lower it has to be for this PC to keep up.
    pub(super) less: u8,
    /// It is a smaller one, and those may use transcodes.
    pub(super) transcodes: bool,
    /// It is paused, and needs nothing now.
    pub(super) parked: bool,
}

/// A seek the user asked for. One after another to the daemon waits until no
/// further key press moved it.
#[derive(Clone, Copy)]
pub(super) struct WantedSeek {
    pub(super) target: PendingSeek,
    pub(super) due: std::time::Instant,
}

/// A seek in flight, awaiting the daemon's `StreamStarted` reply.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum PendingSeek {
    /// Discard frames before this precise target (broadcast ms).
    Precise(u64),
    /// Discard at the daemon's own start (a seek to the live edge).
    LiveEdge,
}

/// How much received media the live edge leaves to play. Most streams arrive two
/// seconds at a time.
const LIVE_RESERVE_MS: u64 = 3_000;

/// Where `seek` goes in what was `received`, for a stream that is at
/// `position_ms`.
fn within_reach(
    seek: PendingSeek,
    edge_ms: Option<u64>,
    received: std::ops::RangeInclusive<u64>,
    position_ms: u64,
) -> Option<u64> {
    let target = match seek {
        PendingSeek::Precise(target) => target,
        PendingSeek::LiveEdge => {
            let newest = *received.end();
            if newest.saturating_add(LIVE_RESERVE_MS) < edge_ms? {
                return None;
            }
            // It may be closer to live already.
            newest.saturating_sub(LIVE_RESERVE_MS).max(position_ms)
        }
    };
    received.contains(&target).then_some(target)
}

#[cfg(test)]
mod tests {

    use super::*;

    #[test]
    fn a_seek_goes_to_what_was_received() {
        let received = 60_000..=100_000;
        let here = |seek, edge| within_reach(seek, edge, received.clone(), 80_000);
        assert_eq!(here(PendingSeek::Precise(60_000), None), Some(60_000));
        assert_eq!(here(PendingSeek::Precise(59_999), None), None);
        assert_eq!(here(PendingSeek::Precise(100_001), None), None);
        let live = PendingSeek::LiveEdge;
        assert_eq!(here(live, Some(102_000)), Some(97_000));
        assert_eq!(here(live, Some(110_000)), None, "the rest is not here");
        assert_eq!(here(live, None), None);
        assert_eq!(
            within_reach(live, Some(100_000), received, 98_000),
            Some(98_000),
            "never back"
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
}
