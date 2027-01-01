//! The pipeline registry: the running pipelines, the followed channels with
//! their record preference, and the watch/record lifecycle.
//!
//! A runtime exists only while it is recording or watched. Recording starts on
//! `stream-up` (or when record is toggled on), a lane attaches to a running
//! pipeline or starts one, and the last consumer to go drops it.
//!
//! A runtime serves one broadcast. When its playlist ends it stays for whoever
//! still needs it (a recorder copying the end from the DVR, a lane that has not
//! closed), and the next broadcast of that channel gets a runtime of its own.
//!
//! The registry is a field of the app loop, so it has no handle on the reactor:
//! what a task finds out (a resolved channel, a playlist or a recording that
//! ended) goes back to that loop as a [`Job`] through its job queue. Its state is
//! behind `RefCell` because the loop calls it from `&self` contexts too (a
//! snapshot, a connection close).

use std::cell::Cell;
use std::cell::RefCell;
use std::io;
use std::num::NonZeroU64;
use std::path::Path;
use std::path::PathBuf;
use std::rc::Rc;
use std::time::Duration;
use std::time::Instant;

use compio::buf::IoBuf as _;
use kanal::AsyncSender;
use siphon_shared::riffle::ChannelRules;
use siphon_shared::riffle::DiskView;
use siphon_shared::riffle::LogLevel;
use siphon_shared::riffle::LogSource;
use siphon_shared::riffle::PipelineState;
use siphon_shared::riffle::PipelineView;
use siphon_shared::riffle::QualityRef;
use siphon_shared::riffle::Response;
use siphon_shared::riffle::RpcError;
use siphon_shared::riffle::StreamKey;
use siphon_shared::riffle::StreamStarted;
use siphon_shared::riffle::Update;
use siphon_shared::settings::PreferredQuality;
use tracing::Instrument;
use tracing::debug;
use tracing::debug_span;
use tracing::info;
use tracing::info_span;
use tracing::warn;

use crate::app::Asker;
use crate::app::JobDone;
use crate::arena::ArenaSet;
use crate::bus::Bus;
use crate::constants::BROADCAST_ENDED_FOR;
use crate::constants::DVR_SLOTS_MAX;
use crate::constants::RESOLVE_ATTEMPTS;
use crate::constants::RESOLVE_RETRY;
use crate::disk::DiskOptions;
use crate::disk::DiskOutput;
use crate::downloader::FetchRequest;
use crate::gql::fetch_renamed;
use crate::http::Client;
use crate::http::timeout;
use crate::lane::Ladder;
use crate::media::aired;
use crate::media::dvr;
use crate::media::dvr::Dvr;
use crate::media::dvr::DvrChunk;
use crate::media::lane::LaneConsumer;
use crate::media::lane::SoughtChunk;
use crate::media::lane::Vod;
use crate::media::past::Past;
use crate::media::wire::Container;
use crate::media::wire::SegmentSource;
use crate::metrics::DiskMetrics;
use crate::metrics::StreamMetrics;
use crate::notify::Notifier;
use crate::scheduler::ConsumerRegistration;
use crate::scheduler::Exit;
use crate::scheduler::LiveSegment;
use crate::scheduler::StreamScheduler;
use crate::spool::ConsumerWake;
use crate::spool::Reader;
use crate::spool::Spool;
use crate::spool::WakeSet;
use crate::storage::About;
use crate::variant::Unavailable;
use crate::variant::Variant;
use crate::variant::VariantKind;
use crate::variant::VariantPlaylistError;
use crate::variant::choose_variant;
use crate::variant::has_audio_only;
use crate::variant::has_video;
use crate::variant::ladder;
use crate::variant::mock_dvr_url;
use crate::variant::qualities;
use crate::variant::resolve_variants;
use crate::variant::withheld_message;

/// Why a channel could not be resolved into a pipeline.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResolveError {
    /// The edge says the channel is not live.
    Offline,
    /// The question was not answered (GQL, TLS, usher), so asking again may
    /// work.
    Unavailable,
}

impl ResolveError {
    fn describe(self, login: &str) -> String {
        match self {
            Self::Offline => format!("{login} is offline"),
            Self::Unavailable => format!("couldn't resolve {login}, try again"),
        }
    }
}

/// Options shared by every stream the registry creates.
pub struct Options {
    pub client_id: Option<String>,
    /// The stable per-install device id for playback requests. No auth
    /// token lives here: playback rides the TV access token the app
    /// loop pushes in via `set_playback_auth`, or stays anonymous.
    pub device_id: Option<u128>,
    /// Recording settings at startup. The live values are on the registry,
    /// because the UI can change them while the daemon runs.
    pub recording: Recording,
    pub notify: Option<Notifier>,
    pub keep_runs: bool,
}

/// Where complete broadcasts go and what of them is recorded, for channels whose
/// [`ChannelRules`] do not say.
pub struct Recording {
    pub output: Option<PathBuf>,
    /// Record both orientations of dual-format broadcasts.
    pub dual_format: bool,
    /// What a channel that is recorded whenever it is live is recorded in.
    pub quality: PreferredQuality,
}

/// A recording to start once its channel is resolved.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecordRequest {
    key: StreamKey,
    /// Who asked for this broadcast only, and waits for the answer. Otherwise it
    /// follows from the channel's persisted preference, for which an offline
    /// channel is the expected state.
    once: Option<Asker>,
    /// How many times this request has been resolved again.
    attempt: u32,
}

/// Work the registry hands back to the app loop.
///
/// The registry is owned by [`App`](crate::app::App), so a task cannot hold it.
/// A task that resolves a channel over the network, or watches a playlist or a
/// recorder to its end, queues one of these instead and the loop performs it on
/// its next pass. It is the same queue the loop's other background work returns
/// through, never a channel of its own.
pub enum Job {
    /// Start a recording, unless it is running.
    Record(RecordRequest),
    /// The channel a recording waits for was resolved.
    Resolved {
        request: RecordRequest,
        resolved: Resolved,
    },
    /// The playlist behind this runtime ended, so its broadcast is over.
    Ended {
        runtime: u64,
        channel: u64,
        broadcast_id: NonZeroU64,
    },
    /// A disk recorder ended. The recorder itself is its identity: the runtime
    /// it belonged to may be recording again, or be gone.
    Finished(Rc<DiskOutput>),
}

/// What asking Twitch about a channel found out.
pub struct Resolved {
    data: Result<Rc<ChannelData>, ResolveError>,
    /// The credential it was resolved with. Data learned with another one may
    /// miss renditions, so it is used but not kept.
    token: Option<String>,
}

/// Everything the registry shares between streams.
pub struct Registry {
    client: Rc<Client>,
    arena: Rc<ArenaSet>,
    downloaders: AsyncSender<FetchRequest>,
    client_id: Option<String>,
    /// The current TV access token for user-bound playback, pushed by
    /// the app loop on enrollment/refresh/logout. `None` is anonymous.
    playback_token: RefCell<Option<String>>,
    /// The stable per-install device id for playback requests.
    playback_device_id: RefCell<Option<u128>>,
    notify: Option<Notifier>,
    keep_runs: bool,
    /// The live recording settings: the UI can change them while the daemon
    /// runs, so they are not part of the immutable options.
    recording: RefCell<Recording>,
    bus: Rc<Bus>,
    /// Every channel the registry serves: the followed ones from config, plus
    /// any that is only open in a window.
    channels: RefCell<Vec<Channel>>,
    /// The running pipelines, oldest first. At most a handful, so a scan is
    /// cheaper than hashing. Two can share a channel and quality while the
    /// older one finishes a broadcast that ended.
    streams: RefCell<Vec<Rc<StreamRuntime>>>,
    /// Recorders that have not ended yet, with the directory each writes to.
    /// One that was stopped is still here until it has closed its files.
    writing: RefCell<Vec<Writing>>,
    /// The next [`StreamRuntime::serial`].
    next_serial: Cell<u64>,
    /// Where a [`Job`] goes: the app loop's queue, drained every pass.
    jobs: kanal::Sender<Box<JobDone>>,
    /// Test-only: the next pipeline spawned serves its consumers from here
    /// instead of a playlist, so the media lane can be fed fixture segments.
    #[cfg(all(test, not(miri)))]
    fixture: RefCell<Option<kanal::AsyncReceiver<crate::scheduler::SegmentMessage>>>,
    /// Test-only: how many consumers that feed currently serves.
    #[cfg(all(test, not(miri)))]
    fixture_consumers: Rc<Cell<usize>>,
}

/// A recorder at work on `broadcast`'s `variant`, which name its directory.
struct Writing {
    broadcast_id: NonZeroU64,
    variant: Box<str>,
    output: PathBuf,
    disk: Rc<DiskOutput>,
}

/// A channel row: the followed preference, the identity, and once fetched, the
/// broadcast data every quality of that channel shares.
#[derive(Clone)]
struct Channel {
    /// Twitch channel id: what a row and its streams are keyed by. The login
    /// can change under it.
    id: u64,
    login: String,
    /// Display name, from the follow list or GQL.
    title: Option<String>,
    /// The persisted "record when live" preference, mirrored from the config.
    record: bool,
    /// What this channel does differently, mirrored from the config.
    rules: ChannelRules,
    /// The user stopped this broadcast. Compared against the broadcast id, so a
    /// restream (a new id) is not suppressed.
    stopped: Option<NonZeroU64>,
    /// The broadcast whose playlist ended last, and when. The edge can go on
    /// naming it for a while, and it must not be mistaken for a new one.
    ended: Option<(NonZeroU64, Instant)>,
    /// Whether the user follows it or has it open. Without that it is dropped
    /// when its last pipeline goes away.
    known: bool,
    data: Option<Rc<ChannelData>>,
}

impl Channel {
    fn new(id: u64, login: &str) -> Self {
        Self {
            id,
            login: login.to_owned(),
            title: None,
            record: false,
            rules: ChannelRules::default(),
            stopped: None,
            ended: None,
            known: false,
            data: None,
        }
    }

    /// Whether `broadcast` ended moments ago, whatever the edge still says.
    fn just_ended(&self, broadcast: NonZeroU64) -> bool {
        self.ended
            .is_some_and(|(ended, at)| ended == broadcast && at.elapsed() < BROADCAST_ENDED_FOR)
    }
}

/// What one GQL + usher round trip learns about a live channel.
#[derive(Debug)]
pub struct ChannelData {
    id: u64,
    login: String,
    title: String,
    variants: Vec<Variant>,
    broadcast_id: NonZeroU64,
    /// Renditions the master withheld from this request (entitlement,
    /// dual-format filtering, …). Empty unless the master said otherwise.
    unavailable: Vec<Unavailable>,
    /// Whether the request carried an account's token.
    authenticated: bool,
}

/// Where a lane's pipeline is right now, as scalars.
///
/// Read from the live window under one borrow; a `Segment` is never copied out,
/// because it owns a `Reader` and cloning it pins an arena slot.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LanePlace {
    /// End of the newest live segment, in broadcast milliseconds.
    /// `None` while there is none.
    pub position_ms: Option<u64>,
    /// The oldest position this runtime can still serve, once anything is
    /// published.
    pub window_start_ms: Option<u64>,
    /// Playlist sequence of the newest live segment.
    pub sequence: Option<u64>,
}

/// One running pipeline.
pub struct StreamRuntime {
    /// Tells this runtime from an earlier or later one with the same key.
    serial: u64,
    key: StreamKey,
    /// The channel and broadcast this pipeline was resolved from. The channel
    /// row may have moved on to the next broadcast.
    data: Rc<ChannelData>,
    /// Set once the playlist ended: nothing new will come out of this pipeline.
    ended: Cell<bool>,
    dvr: Rc<Dvr>,
    client: Rc<Client>,
    wakes: Rc<WakeSet>,
    live_window: Rc<RefCell<Vec<LiveSegment>>>,
    /// The playlist's current `EXT-X-MAP` reader, shared with the scheduler: a
    /// seek into an fMP4 segment needs it to build a demuxer.
    init: Rc<RefCell<Option<Reader>>>,
    registration: RefCell<Option<kanal::Sender<ConsumerRegistration>>>,
    reader_wake: Rc<ConsumerWake>,
    /// What keeps this runtime alive: attached lanes and the disk recorder.
    consumers: RefCell<Consumers>,
    dvr_spawned: Cell<bool>,
    /// For a lane reading the VOD: its chunk pool and the fetch workers.
    vod_arena: Rc<ArenaSet>,
    sought: Rc<SoughtChunk>,
    downloaders: AsyncSender<FetchRequest>,
    /// `STABLE-VARIANT-ID` of the variant this runtime serves; names its
    /// recording directory.
    variant: Box<str>,
    /// That variant's kind, so the second recording can be the other
    /// orientation.
    variant_kind: VariantKind,
    metrics: Rc<StreamMetrics>,
}

/// The consumers of one pipeline. They are one value because removal is one
/// question: a runtime goes away exactly when nobody is left.
#[derive(Default)]
struct Consumers {
    /// Lanes attached to this runtime across every connection.
    viewers: u32,
    /// The disk recorder while this pipeline is recording.
    recording: Option<Recorder>,
    /// A recording was asked for while a stopped recorder was still closing the
    /// same directory; it starts when that one is done.
    waiting: bool,
    /// The quality the recording was asked for. The pipeline's own key can name
    /// another, when a viewer's choice started it.
    recorded_as: Option<QualityRef>,
}

impl Consumers {
    const fn empty(&self) -> bool {
        self.viewers == 0 && !self.records()
    }

    /// Whether this pipeline is recording, or will as soon as it can.
    const fn records(&self) -> bool {
        self.recording.is_some() || self.waiting
    }

    const fn attach(&mut self) {
        self.viewers = self.viewers.saturating_add(1);
    }

    const fn detach(&mut self) {
        self.viewers = self.viewers.saturating_sub(1);
    }
}

struct Recorder {
    disk: Rc<DiskOutput>,
    metrics: Rc<DiskMetrics>,
}

impl StreamRuntime {
    fn records(&self) -> bool {
        self.consumers.borrow().records()
    }

    /// Whether `key` means this pipeline. A key that names no broadcast means
    /// any, and two qualities that come out as one variant are one download.
    fn serves(&self, key: &StreamKey) -> bool {
        !key.is_past()
            && self.key.channel == key.channel
            && key
                .stream_id
                .is_none_or(|broadcast| broadcast == self.data.broadcast_id)
            && (self.key.quality == key.quality
                || choose_variant(&self.data.variants, key.quality.as_ref())
                    .is_some_and(|variant| variant.id == self.variant))
    }

    fn quality_label(&self) -> String {
        quality_label(&self.key)
    }

    /// Everything a media lane needs to read this pipeline: the registration
    /// channel and a wake registered with the spools' wake set.
    ///
    /// `None` once the scheduler has gone, which is a pipeline that will never
    /// publish again: a lane opened on it could not be fed, so the caller has to
    /// fail the open rather than serve a lane that produces nothing.
    pub fn lane_consumer(&self) -> Option<LaneConsumer> {
        let slot = self.registration.borrow().clone()?;
        // Watching needs the VOD too: a rewind goes past the live window.
        self.ensure_dvr();
        let wake = ConsumerWake::new();
        self.wakes.register(&wake);
        Some(LaneConsumer {
            slot,
            wake,
            reader_wake: Rc::clone(&self.reader_wake),
            vod: Some(Vod {
                dvr: Rc::clone(&self.dvr),
                live_window: Rc::clone(&self.live_window),
                client: Rc::clone(&self.client),
                arena: Rc::clone(&self.vod_arena),
                wakes: Rc::clone(&self.wakes),
                downloaders: self.downloaders.clone(),
                following: None,
                sought: Rc::clone(&self.sought),
            }),
        })
    }

    fn stop(&self) {
        self.dvr.stop();
        self.reader_wake.wake();
        self.registration.borrow_mut().take();
        if let Some(recording) = self.consumers.borrow_mut().recording.take() {
            recording.disk.stop();
        }
    }

    fn ensure_dvr(&self) {
        if self.dvr_spawned.replace(true) {
            return;
        }
        dvr::spawn(
            Rc::clone(&self.client),
            Some(dvr::Owner {
                channel: self.data.id,
                login: self.data.login.clone(),
            }),
            Rc::clone(&self.dvr),
        );
    }

    /// [`seek_point`] inside a VOD chunk, which has to be fetched to find the
    /// keyframe: chunks are several GOPs long.
    ///
    /// The chunk brings its own `EXT-X-MAP`: the live one describes another
    /// encoder run when the broadcast changed parameters in between.
    async fn vod_seek_point(&self, chunk: DvrChunk, target_ms: u64) -> Option<StreamStarted> {
        let init = match &chunk.map {
            Some(map) => {
                let bytes = crate::disk::fetch_map(&self.client, map).await.ok()?;
                Some(Spool::filled(&self.vod_arena, &self.wakes, &bytes).ok()?)
            }
            None => None,
        };
        let reader = if let Some(reader) = self.sought.take(&chunk.url) {
            reader
        } else {
            let (writer, reader) =
                Spool::open_with_cap(&self.vod_arena, &self.wakes, DVR_SLOTS_MAX).ok()?;
            let fetch = FetchRequest {
                url: chunk.url.as_str().into(),
                map: chunk.map,
                writer,
                span: debug_span!("vod seek", sequence = chunk.meta.sequence),
                done: None,
            };
            self.downloaders.send(fetch).await.ok()?;
            reader
        };
        self.sought.set(&chunk.url, reader.clone());
        // `seek_point` only reads finished spools, so wait for the last byte.
        let wake = ConsumerWake::new();
        self.wakes.register(&wake);
        let mut arriving = reader.clone();
        while arriving.next_view(&wake).await.is_some() {}
        let segment = LiveSegment {
            discontinuity: false,
            meta: chunk.meta,
            data: reader.into(),
        };
        seek_point(&[segment], init.as_ref(), target_ms, &self.wakes).await
    }

    /// Where this pipeline is right now: the live edge, the retained window's
    /// front, and the newest sequence. Scalars only, under one borrow.
    ///
    /// The retained window is the DVR archive's front when one has been
    /// discovered, otherwise the live playlist's oldest segment.
    pub(crate) fn place(&self) -> LanePlace {
        let (position_ms, live_start_ms, sequence) = {
            let window = self.live_window.borrow();
            let first = window.first().map(|segment| segment.meta.start_ms.get());
            let last = window.last();
            (
                last.map(|segment| segment.meta.end_ms().get()),
                first,
                last.map(|segment| segment.meta.sequence),
            )
        };
        let dvr_start_ms = self.dvr.snapshot().and_then(|timeline| {
            timeline
                .segments
                .first()
                .map(|segment| segment.meta.start_ms.get())
        });
        let window_start_ms = match (dvr_start_ms, live_start_ms) {
            (Some(dvr), Some(live)) => Some(dvr.min(live)),
            (dvr, live) => dvr.or(live),
        };
        LanePlace {
            position_ms,
            window_start_ms,
            sequence,
        }
    }

    /// Waits until a pipeline that has just started can be sought to
    /// `target_ms`: until it has the segment there, or the archive where the
    /// target is before the window. Without this, a stream whose quality is
    /// changed while it is behind loses its place, because the new pipeline knows
    /// only the live edge at first.
    pub(crate) async fn past_ready(&self, target_ms: u64) {
        /// Longer than this, the archive is not coming.
        const PATIENCE: Duration = Duration::from_secs(3);
        // Everything `reaches` looks at wakes one of the two.
        let wake = ConsumerWake::new();
        self.wakes.register(&wake);
        self.dvr.subscribe(&wake);
        let mut following = None;
        let ready = async {
            while !self.reaches(target_ms) {
                if following.is_none() && self.before_window(target_ms) {
                    following = Some(self.dvr.follow());
                }
                wake.wait().await;
            }
        };
        let _ = timeout(PATIENCE, ready).await;
    }

    /// What this stream aired between two moments, to save a part of it. What was
    /// just seen may still be arriving, so this waits for that.
    pub(crate) fn aired(
        self: Rc<Self>,
        from_ms: u64,
        to_ms: u64,
    ) -> impl Future<Output = io::Result<Past>> {
        /// Longer than a segment takes, and the archive's next refresh.
        const PATIENCE: Duration = Duration::from_secs(12);
        async move {
            let _following = self.dvr.follow();
            let wake = ConsumerWake::new();
            self.wakes.register(&wake);
            self.dvr.subscribe(&wake);
            let arrived = async {
                while !self.has_aired(from_ms, to_ms) {
                    wake.wait().await;
                }
            };
            let _ = timeout(PATIENCE, arrived).await;
            let window: Vec<LiveSegment> = {
                let window = self.live_window.borrow();
                let wanted = window.iter().filter(|segment| {
                    segment.meta.start_ms.get() < to_ms && from_ms < segment.meta.end_ms().get()
                });
                wanted
                    .filter(|segment| segment.data.is_ready())
                    .cloned()
                    .collect()
            };
            let init = self.init.borrow().clone();
            let archive = self.dvr.snapshot().unwrap_or_default();
            let client = Rc::clone(&self.client);
            let wakes = Rc::clone(&self.wakes);
            aired::open(client, wakes, &archive, &window, init, from_ms..to_ms)
        }
    }

    /// Whether all there will be between two moments is there.
    fn has_aired(&self, from_ms: u64, to_ms: u64) -> bool {
        let window = self.live_window.borrow();
        let Some(first) = window.first() else {
            return false;
        };
        let live_start = first.meta.start_ms.get();
        let archived = from_ms >= live_start
            || self.dvr.is_absent()
            || (self.dvr.snapshot().is_some() && self.dvr.covers(live_start.min(to_ms) - 1));
        // Looks at all of them, because that is what sends for those that were let go.
        let arriving = window
            .iter()
            .filter(|segment| {
                segment.meta.start_ms.get() < to_ms && from_ms < segment.meta.end_ms().get()
            })
            .filter(|segment| !segment.data.is_ready())
            .count();
        archived && arriving == 0
    }

    fn before_window(&self, target_ms: u64) -> bool {
        self.live_window
            .borrow()
            .first()
            .is_some_and(|segment| target_ms < segment.meta.start_ms.get())
    }

    /// Whether a seek to `target_ms` finds what it needs.
    fn reaches(&self, target_ms: u64) -> bool {
        let window = self.live_window.borrow();
        let after = window.partition_point(|segment| segment.meta.start_ms.get() <= target_ms);
        match after.checked_sub(1).and_then(|at| window.get(at)) {
            // The newest segment is always still arriving, and a seek there
            // begins in the one before.
            Some(segment) => after == window.len() || segment.data.is_ready(),
            None if window.is_empty() => false,
            None => {
                self.dvr.is_absent()
                    || (self.dvr.snapshot().is_some() && self.dvr.covers(target_ms))
            }
        }
    }

    /// Where a seek to `target_ms` begins, GOP-aligned.
    ///
    /// `None` when this pipeline retains nothing to aim at yet, so the caller
    /// answers with the place and no start.
    pub(crate) async fn seek_point(&self, target_ms: u64) -> Option<StreamStarted> {
        // A `RefCell` borrow must not survive an await, so the window is copied
        // out first. A `Segment` is a `Reader`, which pins its slot for the
        // length of the request and nothing longer.
        let window: Vec<LiveSegment> = self.live_window.borrow().clone();
        if let Some(live_start) = window.first().map(|segment| segment.meta.start_ms.get())
            && target_ms < live_start
            && let Some(chunk) = self.dvr.chunk_at(target_ms)
            && chunk.meta.start_ms.get() < live_start
        {
            return self.vod_seek_point(chunk, target_ms).await;
        }
        let init = self.init.borrow().clone();
        seek_point(&window, init.as_ref(), target_ms, &self.wakes).await
    }
}

/// Where a seek begins, from the segments a pipeline retains.
///
/// The daemon is GOP-accurate and the client is precise: a start is the last
/// keyframe at or before the target, never the target itself, because trimming
/// back to the target would remove the keyframe the target needs to decode.
///
/// The newest segment in the window is usually still being written, and is not
/// demuxed: reading it would wait for the rest of the broadcast. An older one
/// that was let go is downloaded again first. The last keyframe before a segment that
/// is still arriving is a GOP-aligned start too, and the client's discard
/// covers the difference.
///
/// Segments are tried newest first, so the answer is the last keyframe at or
/// before the target in the newest segment that can be read. `trimmed` is the
/// clamp: the target predates the window, so the start is its oldest segment's
/// keyframe and the client is told it jumped.
///
/// `None` only when the window is empty, which is a pipeline that has published
/// nothing (or is parked with no readers).
pub async fn seek_point(
    window: &[LiveSegment],
    init: Option<&Reader>,
    target_ms: u64,
    wakes: &Rc<WakeSet>,
) -> Option<StreamStarted> {
    let oldest = window.first()?;
    let window_start = oldest.meta.start_ms.get();
    let trimmed = target_ms < window_start;
    let target_ms = target_ms.max(window_start);

    // The wake has to be one the pipeline publishes to, because the init spool
    // may still be filling; a closed media spool never parks, so this costs
    // nothing for the case that matters.
    let wake = ConsumerWake::new();
    wakes.register(&wake);
    let mut bytes = Vec::new();
    let mut init_bytes = Vec::new();
    for segment in window.iter().rev() {
        if segment.meta.start_ms.get() > target_ms || segment.data.is_growing() {
            continue;
        }
        let Some(reader) = segment.data.open() else {
            continue;
        };
        bytes.clear();
        read_to_end(&reader, &wake, &mut bytes).await;
        let Some(container) = Container::detect(&bytes) else {
            continue;
        };
        init_bytes.clear();
        let map = if container == Container::Fmp4 {
            let Some(init) = init else {
                continue;
            };
            read_to_end(init, &wake, &mut init_bytes).await;
            Some(init_bytes.as_slice())
        } else {
            None
        };
        let Ok(source) = SegmentSource::open(&bytes, map) else {
            continue;
        };
        if let Some(pts_ms) = source.seek_keyframe(segment.meta.start_ms.get(), target_ms) {
            return Some(StreamStarted {
                start_pts_ms: pts_ms,
                start_sequence: segment.meta.sequence,
                trimmed,
            });
        }
    }

    // Nothing retained could be demuxed: the window is a single segment that is
    // still arriving, or its bytes are unusable. Its start is the best answer,
    // and it is a clamp, so the client expects to jump.
    Some(StreamStarted {
        start_pts_ms: target_ms,
        start_sequence: oldest.meta.sequence,
        trimmed: true,
    })
}

/// Reads one spool to its end into `out`, reusing the buffer across segments.
pub async fn read_to_end(reader: &Reader, wake: &ConsumerWake, out: &mut Vec<u8>) {
    let mut reader = reader.clone();
    while let Some(view) = reader.next_view(wake).await {
        out.extend_from_slice(view.as_init());
    }
}

impl Registry {
    #[must_use]
    pub fn new(
        client: Rc<Client>,
        arena: Rc<ArenaSet>,
        downloaders: AsyncSender<FetchRequest>,
        options: Options,
        bus: Rc<Bus>,
        jobs: kanal::Sender<Box<JobDone>>,
    ) -> Self {
        let Options {
            client_id,
            device_id,
            recording,
            notify,
            keep_runs,
        } = options;
        Self {
            client,
            arena,
            downloaders,
            client_id,
            playback_token: RefCell::new(None),
            playback_device_id: RefCell::new(device_id),
            notify,
            keep_runs,
            recording: RefCell::new(recording),
            bus,
            channels: RefCell::new(Vec::new()),
            streams: RefCell::new(Vec::new()),
            writing: RefCell::new(Vec::new()),
            next_serial: Cell::new(0),
            jobs,
            #[cfg(all(test, not(miri)))]
            fixture: RefCell::new(None),
            #[cfg(all(test, not(miri)))]
            fixture_consumers: Rc::new(Cell::new(0)),
        }
    }

    /// Pushes the current TV access token (or `None` on logout/revoke):
    /// enrolled playback is user-bound under the TV client id, anything
    /// else stays anonymous under the configured web client id.
    ///
    /// A change drops what was resolved with the old one: the master lists what
    /// that account may watch.
    pub fn set_playback_auth(&self, token: Option<String>) {
        if *self.playback_token.borrow() == token {
            return;
        }
        *self.playback_token.borrow_mut() = token;
        for row in &mut *self.channels.borrow_mut() {
            row.data = None;
        }
    }

    /// Pushes the stable per-install device id once one exists.
    pub fn set_device_id(&self, device_id: u128) {
        *self.playback_device_id.borrow_mut() = Some(device_id);
    }

    /// The `(client_id, auth_token, device_id)` one playback resolve
    /// should present right now.
    fn playback_auth(&self) -> (String, Option<String>, Option<u128>) {
        let device_id = *self.playback_device_id.borrow();
        self.playback_token.borrow().clone().map_or_else(
            || {
                (
                    self.client_id
                        .clone()
                        .unwrap_or_else(|| crate::constants::DEFAULT_CLIENT_ID.to_owned()),
                    None,
                    device_id,
                )
            },
            |token| {
                (
                    crate::constants::TV_CLIENT_ID.to_owned(),
                    Some(token),
                    device_id,
                )
            },
        )
    }

    /// Test-only: the next pipeline spawned reads from `source` instead of the
    /// playlist, and reports how many consumers it is serving.
    ///
    /// This is the seam the media lane's end-to-end test uses: the registry,
    /// the app loop, the QUIC carrier and the lane are all real; only the
    /// segment source is a fixture, which is what a `--debug` run would be.
    #[cfg(all(test, not(miri)))]
    pub fn fixture_source(
        &self,
    ) -> (
        kanal::Sender<crate::scheduler::SegmentMessage>,
        Rc<Cell<usize>>,
    ) {
        let (tx, rx) = kanal::unbounded();
        *self.fixture.borrow_mut() = Some(rx.to_async());
        (tx, Rc::clone(&self.fixture_consumers))
    }

    /// Mirrors the followed and the visited channels onto the channel table.
    /// Called at startup, whenever the UI adds, removes, toggles, opens or leaves
    /// a channel, and when one was renamed on Twitch.
    pub fn sync_channels(&self, channels: &[siphon_shared::riffle::Channel]) {
        for channel in channels {
            self.ensure_row(channel.id, &channel.login);
        }
        for row in &mut *self.channels.borrow_mut() {
            let Some(channel) = channels.iter().find(|c| c.id == row.id) else {
                row.known = false;
                row.record = false;
                continue;
            };
            row.known = true;
            row.record = channel.record;
            row.rules.clone_from(&channel.rules);
            row.login.clone_from(&channel.login);
            // A resolve that found the new login itself is not out of date.
            row.data.take_if(|data| data.login != channel.login);
            row.title = Some(
                channel
                    .display_name
                    .clone()
                    .unwrap_or_else(|| channel.login.clone()),
            );
        }
    }

    /// Seeds the fetched half of a channel row, so a test can drive the
    /// lifecycle without GQL or usher.
    #[cfg(test)]
    pub fn seed_channel(
        &self,
        login: &str,
        id: u64,
        record: bool,
        variants: Vec<Variant>,
        broadcast_id: NonZeroU64,
    ) {
        self.ensure_row(id, login);
        self.update_row(id, |row| {
            row.title = Some(login.to_owned());
            row.record = record;
            row.known = true;
            row.data = Some(Rc::new(ChannelData {
                id,
                login: login.to_owned(),
                title: login.to_owned(),
                variants,
                broadcast_id,
                unavailable: Vec::new(),
                authenticated: false,
            }));
        });
    }

    /// Seeds a followed channel nothing is known about yet.
    #[cfg(test)]
    pub fn seed_unresolved(&self, login: &str, id: u64) {
        self.ensure_row(id, login);
        self.update_row(id, |row| row.known = true);
    }

    /// The answer to a resolve of a channel that [`Self::seed_channel`] seeded.
    #[cfg(test)]
    pub fn seeded(&self, channel: u64) -> Resolved {
        let data = self.channel_row(channel).and_then(|row| row.data);
        Resolved {
            data: Ok(data.expect("seeded")),
            token: None,
        }
    }

    /// Performs one queued job. The app loop is the only caller.
    pub fn apply(&self, job: Job) {
        match job {
            Job::Record(request) => self.resolve_and_record(request),
            Job::Resolved { request, resolved } => {
                let resolved = self.learn(resolved);
                self.record_resolved(request, resolved);
            }
            Job::Ended {
                runtime,
                channel,
                broadcast_id,
            } => self.broadcast_ended(runtime, channel, broadcast_id),
            Job::Finished(disk) => self.recorder_finished(&disk),
        }
    }

    /// Whether there is anywhere to record this channel to.
    #[must_use]
    pub fn can_record(&self, channel: u64) -> bool {
        self.output(channel).is_some()
    }

    /// Where this channel's recordings go.
    fn output(&self, channel: u64) -> Option<PathBuf> {
        self.channel_row(channel)
            .and_then(|row| row.rules.folder)
            .map(PathBuf::from)
            .or_else(|| self.default_output())
    }

    /// Where recordings go that have no folder of their own.
    #[must_use]
    pub fn default_output(&self) -> Option<PathBuf> {
        self.recording.borrow().output.clone()
    }

    /// Point new recordings at another directory. A running recording keeps the
    /// directory it opened, so a change never splits one broadcast across two.
    pub fn set_output(&self, output: Option<PathBuf>) {
        self.recording.borrow_mut().output = output;
    }

    /// Record both orientations, applied to what is recording right now and to
    /// every later start. The primary recording is unaffected either way: a
    /// single-format broadcast is always recorded, whichever orientation it is.
    pub fn set_dual_format(&self, dual: bool) {
        self.recording.borrow_mut().dual_format = dual;
        self.apply_dual_format();
    }

    /// The quality of recordings that start from now on.
    pub fn set_quality(&self, quality: PreferredQuality) {
        self.recording.borrow_mut().quality = quality;
    }

    /// What one channel does differently. Its folder and quality count from the
    /// next recording, because a change never splits one broadcast.
    pub fn set_rules(&self, channel: u64, rules: ChannelRules) {
        self.update_row(channel, |row| row.rules = rules);
        self.apply_dual_format();
    }

    /// Whether this channel is recorded in both orientations.
    fn dual_format(&self, channel: u64) -> bool {
        self.channel_row(channel)
            .and_then(|row| row.rules.vertical_copy)
            .unwrap_or_else(|| self.recording.borrow().dual_format)
    }

    fn apply_dual_format(&self) {
        let recording: Vec<Rc<StreamRuntime>> = self
            .streams
            .borrow()
            .iter()
            .filter(|runtime| runtime.records())
            .cloned()
            .collect();
        for runtime in recording {
            if self.dual_format(runtime.key.channel) {
                self.maybe_record_second_orientation(&runtime);
            } else {
                self.stop_second_orientation(&runtime);
            }
        }
    }

    /// The pipeline that records this channel whenever it is live.
    fn monitor_key(&self, row: &Channel) -> StreamKey {
        let quality = row
            .rules
            .quality
            .unwrap_or_else(|| self.recording.borrow().quality);
        StreamKey::new(row.id, quality.quality_ref())
    }

    /// Whether the broadcast on now is being recorded, in whatever quality. The
    /// setting may have changed since, and one recording is enough.
    fn records_already(&self, channel: u64) -> bool {
        self.runtimes_of(channel)
            .iter()
            .any(|runtime| runtime.records() && !runtime.ended.get())
    }

    /// The channels a lane is open on, oldest pipeline first.
    #[must_use]
    pub fn watched_channels(&self) -> Vec<u64> {
        self.streams
            .borrow()
            .iter()
            .filter(|runtime| runtime.consumers.borrow().viewers > 0)
            .map(|runtime| runtime.key.channel)
            .collect()
    }

    /// The broadcasts recorders are writing.
    #[must_use]
    pub fn written_broadcasts(&self) -> Vec<u64> {
        self.writing
            .borrow()
            .iter()
            .map(|writing| writing.broadcast_id.get())
            .collect()
    }

    /// The folders recorders are writing to.
    #[must_use]
    pub fn written_folders(&self) -> Vec<PathBuf> {
        let mut folders: Vec<PathBuf> = self
            .writing
            .borrow()
            .iter()
            .map(|writing| writing.output.clone())
            .collect();
        folders.sort();
        folders.dedup();
        folders
    }

    /// Stops every recording that goes to `folder`, for this broadcast.
    pub fn stop_recording_to(&self, folder: &Path) {
        let writing: Vec<Rc<DiskOutput>> = self
            .writing
            .borrow()
            .iter()
            .filter(|writing| writing.output == folder)
            .map(|writing| Rc::clone(&writing.disk))
            .collect();
        let runtimes: Vec<Rc<StreamRuntime>> = self
            .streams
            .borrow()
            .iter()
            .filter(|runtime| {
                let consumers = runtime.consumers.borrow();
                consumers.recording.as_ref().is_some_and(|recording| {
                    writing.iter().any(|disk| Rc::ptr_eq(disk, &recording.disk))
                })
            })
            .cloned()
            .collect();
        for runtime in runtimes {
            self.stop_pipeline(
                &runtime.key.clone().with_stream(runtime.data.broadcast_id),
                false,
            );
        }
    }

    /// Builds the channel row when there is none. Followed channels have one.
    fn ensure_row(&self, channel: u64, login: &str) {
        let mut rows = self.channels.borrow_mut();
        if !rows.iter().any(|row| row.id == channel) {
            rows.push(Channel::new(channel, login));
        }
    }

    fn channel_row(&self, channel: u64) -> Option<Channel> {
        self.channels
            .borrow()
            .iter()
            .find(|row| row.id == channel)
            .cloned()
    }

    fn update_row(&self, channel: u64, f: impl FnOnce(&mut Channel)) {
        if let Some(row) = self
            .channels
            .borrow_mut()
            .iter_mut()
            .find(|row| row.id == channel)
        {
            f(row);
        }
    }

    /// The pipeline a wire key means: the newest one when the key does not name
    /// its broadcast.
    pub(crate) fn runtime(&self, key: &StreamKey) -> Option<Rc<StreamRuntime>> {
        self.streams
            .borrow()
            .iter()
            .rfind(|runtime| runtime.serves(key))
            .cloned()
    }

    /// The pipeline for `key` that a new consumer can join. One whose broadcast
    /// ended has nothing left to give.
    fn joinable(&self, key: &StreamKey) -> Option<Rc<StreamRuntime>> {
        self.runtime(key).filter(|runtime| !runtime.ended.get())
    }

    fn runtimes_of(&self, channel: u64) -> Vec<Rc<StreamRuntime>> {
        self.streams
            .borrow()
            .iter()
            .filter(|runtime| runtime.data.id == channel)
            .cloned()
            .collect()
    }

    /// Asks Twitch what a channel is broadcasting. The playback query takes a
    /// login only, so one that turns out to be out of date is read again by id.
    /// The future borrows nothing, so it can run in its own task.
    fn resolve(&self, channel: u64, row: &Channel) -> impl Future<Output = Resolved> + use<> {
        let client = Rc::clone(&self.client);
        let mut login = row.login.clone();
        let mut title = row.title.clone().unwrap_or_else(|| login.clone());
        let (client_id, auth_token, device_id) = self.playback_auth();
        let token = self.playback_token.borrow().clone();
        let web_client_id = self.client_id.clone();
        let jobs = self.jobs.clone();
        async move {
            let master = async |login: &str| {
                resolve_variants(
                    &client,
                    &client_id,
                    auth_token.as_deref(),
                    device_id,
                    login,
                    channel,
                )
                .await
            };
            let mut resolved = master(&login).await;
            if resolved
                .as_ref()
                .is_err_and(VariantPlaylistError::is_stale_login)
                && let Some(user) =
                    fetch_renamed(&client, web_client_id.as_deref(), &jobs, channel, &login).await
            {
                login = user.login;
                title = user.display_name;
                resolved = master(&login).await;
            }
            let data = match resolved {
                Ok(master) => Ok(Rc::new(ChannelData {
                    id: channel,
                    login,
                    title,
                    variants: master.variants,
                    broadcast_id: master.broadcast_id,
                    unavailable: master.unavailable,
                    authenticated: auth_token.is_some(),
                })),
                Err(error) if error.is_offline() => {
                    debug!(%error, login, "daemon: channel is offline");
                    Err(ResolveError::Offline)
                }
                Err(error) => {
                    warn!(%error, login, "daemon: channel resolution failed");
                    Err(ResolveError::Unavailable)
                }
            };
            Resolved { data, token }
        }
    }

    /// Takes in what a resolve found out.
    fn learn(&self, resolved: Resolved) -> Result<Rc<ChannelData>, ResolveError> {
        let Resolved { data, token } = resolved;
        if let Ok(data) = &data
            && *self.playback_token.borrow() == token
        {
            self.keep_data(data);
        }
        data
    }

    /// Keeps what a resolve learned for the channel's other qualities. A master
    /// without video is still filling up, so it is asked for again.
    fn keep_data(&self, data: &Rc<ChannelData>) {
        if has_video(&data.variants) {
            self.update_row(data.id, |row| row.data = Some(Rc::clone(data)));
        }
    }

    /// Starts a pipeline with no consumer yet: the caller adds one and publishes
    /// it.
    fn spawn_runtime(
        &self,
        key: &StreamKey,
        data: &Rc<ChannelData>,
        variant: &Variant,
    ) -> Rc<StreamRuntime> {
        let serial = self.next_serial.get();
        self.next_serial.set(serial + 1);
        let key = key.clone().with_stream(data.broadcast_id);
        let metrics = StreamMetrics::new(Some(variant.id.to_string()));

        let dvr = Dvr::new(variant, mock_dvr_url(variant));

        let wakes = WakeSet::new();
        let live_window = Rc::new(RefCell::new(Vec::new()));
        let init = Rc::new(RefCell::new(None));
        // Structurally bounded: one registration per attached consumer (a lane
        // or a disk output), and a consumer is created by a connection that the
        // accept queue already bounds.
        let (registration, receive) = kanal::unbounded();
        let reader_wake = ConsumerWake::new();

        #[cfg(all(test, not(miri)))]
        let feed_receive = receive.clone();
        let scheduler = StreamScheduler::new(
            Rc::clone(&self.client),
            Rc::clone(&self.arena),
            Rc::clone(&wakes),
            variant.url.clone(),
            self.downloaders.clone(),
            receive,
            Rc::clone(&reader_wake),
        )
        .with_live_window(Rc::clone(&live_window))
        .with_init_window(Rc::clone(&init))
        .with_metrics(Rc::clone(&metrics));
        // The scheduler's own messages, and the fetch spans it creates, all
        // carry the stream identity in the JSON log without each site having
        // to repeat it. `.instrument`, never `enter()` held across an await.
        let span = info_span!(
            "stream",
            login = %data.login,
            channel = key.channel,
            stream_id = key.stream_id,
            quality = quality_label(&key),
        );
        let ended = Job::Ended {
            runtime: serial,
            channel: data.id,
            broadcast_id: data.broadcast_id,
        };
        let jobs = self.jobs.clone();
        let schedule = async move {
            if matches!(scheduler.main().await, Exit::Ended) {
                enqueue(&jobs, ended);
            }
        }
        .instrument(span);
        // A test can serve this pipeline's consumers from fixture segments
        // instead of the playlist, so the media lane is exercised end to end
        // without an HTTP edge.
        #[cfg(all(test, not(miri)))]
        match self.fixture.borrow_mut().take() {
            Some(source) => crate::media::lane::spawn_fixture_feed(
                feed_receive,
                source,
                Rc::clone(&self.fixture_consumers),
                Rc::clone(&live_window),
            ),
            None => compio::runtime::spawn(schedule).detach(),
        }
        #[cfg(not(all(test, not(miri))))]
        compio::runtime::spawn(schedule).detach();

        let runtime = Rc::new(StreamRuntime {
            serial,
            key,
            data: Rc::clone(data),
            ended: Cell::new(false),
            dvr,
            client: Rc::clone(&self.client),
            wakes,
            live_window,
            init,
            registration: RefCell::new(Some(registration)),
            reader_wake,
            consumers: RefCell::new(Consumers::default()),
            dvr_spawned: Cell::new(false),
            vod_arena: Rc::new(ArenaSet::new()),
            sought: Rc::default(),
            downloaders: self.downloaders.clone(),
            variant: variant.id.clone(),
            variant_kind: variant.kind.clone(),
            metrics,
        });

        info!(
            login = %data.login,
            quality = runtime.quality_label(),
            variant = %variant.id,
            "daemon: stream started"
        );
        self.streams.borrow_mut().push(Rc::clone(&runtime));
        runtime
    }

    fn start_recording(&self, runtime: &Rc<StreamRuntime>) {
        if runtime.consumers.borrow().recording.is_some() {
            return;
        }
        let Some(output) = self.output(runtime.key.channel) else {
            self.bus.publish(Update::Error(Some(
                "recording needs an output directory".to_owned(),
            )));
            return;
        };
        let broadcast_id = runtime.data.broadcast_id;
        // Two recorders in one directory would write over each other.
        let busy = self.writing.borrow().iter().any(|writing| {
            writing.broadcast_id == broadcast_id && writing.variant == runtime.variant
        });
        runtime.consumers.borrow_mut().waiting = busy;
        if busy {
            return;
        }
        let Some(registration) = runtime.registration.borrow().clone() else {
            return;
        };
        runtime.ensure_dvr();
        let metrics = Rc::new(DiskMetrics::default());
        let disk = Rc::new(crate::disk::spawn_disk_output(
            DiskOptions {
                output: output.clone(),
                broadcast_id: broadcast_id.get(),
                about: Some(About {
                    channel: runtime.key.channel,
                    login: runtime.data.login.clone(),
                    title: runtime.data.title.clone(),
                }),
                variant: runtime.variant.clone(),
                keep_runs: self.keep_runs,
                notifier: self.notify.clone(),
                dvr: Rc::clone(&runtime.dvr),
                client: Rc::clone(&runtime.client),
                metrics: Rc::clone(&metrics),
            },
            &runtime.wakes,
            &self.downloaders,
            &registration,
        ));

        let jobs = self.jobs.clone();
        let watcher = Rc::clone(&disk);
        compio::runtime::spawn(async move {
            // The recorder reported its own error; the daemon has others to run.
            let _ = watcher.wait().await;
            enqueue(&jobs, Job::Finished(watcher));
        })
        .detach();

        self.writing.borrow_mut().push(Writing {
            broadcast_id,
            variant: runtime.variant.clone(),
            output,
            disk: Rc::clone(&disk),
        });
        runtime.consumers.borrow_mut().recording = Some(Recorder { disk, metrics });
        info!(
            login = %runtime.data.login,
            quality = runtime.quality_label(),
            "daemon: recording started"
        );
        self.bus.log_channel(
            LogLevel::Info,
            LogSource::Recording,
            format!("recording started ({})", runtime.quality_label()),
            Some(runtime.data.id),
            Some(broadcast_id),
        );
        self.publish_pipeline(runtime);
        self.maybe_record_second_orientation(runtime);
    }

    /// A dual-format broadcast carries a second variant group, and a recorder
    /// consumes one variant's spool, so the other orientation needs its own
    /// pipeline. It is keyed by that variant id, which is also what stops this
    /// recursing: a runtime for one exact variant never asks for one.
    ///
    /// The other orientation is the *opposite* of the primary's, so a
    /// single-format broadcast (portrait included) has none and is simply
    /// recorded as its primary variant.
    fn maybe_record_second_orientation(&self, runtime: &Rc<StreamRuntime>) {
        if !self.dual_format(runtime.key.channel) {
            return;
        }
        let data = &runtime.data;
        let Some(variant) = second_variant(runtime) else {
            return;
        };
        let key = sibling_key(runtime, variant);
        // It may be serving that quality for a viewer already.
        let sibling = self.joinable(&key).unwrap_or_else(|| {
            info!(
                login = %data.login,
                quality = quality_label(&key),
                "daemon: second orientation started"
            );
            self.spawn_runtime(&key, data, variant)
        });
        if !sibling.records() {
            sibling.consumers.borrow_mut().recorded_as = key.quality;
        }
        self.start_recording(&sibling);
    }

    fn stop_recording(&self, runtime: &Rc<StreamRuntime>) {
        let recording = {
            let mut consumers = runtime.consumers.borrow_mut();
            if !consumers.records() {
                return;
            }
            consumers.waiting = false;
            consumers.recording.take()
        };
        if let Some(recording) = recording {
            recording.disk.stop();
        }
        self.bus.log_channel(
            LogLevel::Info,
            LogSource::Recording,
            "recording stopped",
            Some(runtime.data.id),
            Some(runtime.data.broadcast_id),
        );
        self.publish_pipeline(runtime);
        self.stop_second_orientation(runtime);
    }

    /// The second orientation has no owner of its own: it lives as long as the
    /// primary recording, unless a viewer asked for that quality directly.
    fn stop_second_orientation(&self, runtime: &Rc<StreamRuntime>) {
        let sibling = second_variant(runtime)
            .and_then(|variant| self.runtime(&sibling_key(runtime, variant)));
        if let Some(sibling) = sibling {
            self.stop_recording(&sibling);
            self.release_if_unused(&sibling);
        }
    }

    /// Record toggled for a channel. Turning it off keeps a watched pipeline.
    pub fn set_record(&self, channel: u64, record: bool) {
        self.update_row(channel, |row| row.record = record);
        if record {
            self.update_row(channel, |row| row.stopped = None);
            self.monitor_live(channel);
        } else {
            self.monitor_clear(channel);
        }
    }

    /// A live broadcast of a wanted channel: attach recording now, or start the
    /// pipeline when it is not running yet.
    pub fn monitor_live(&self, channel: u64) {
        let Some(row) = self.channel_row(channel).filter(|row| row.record) else {
            return;
        };
        if self.records_already(channel) {
            return;
        }
        let key = self.monitor_key(&row);
        if let Some(runtime) = self.joinable(&key) {
            if row.stopped != Some(runtime.data.broadcast_id) {
                self.record(&runtime, key.quality.as_ref());
            }
            return;
        }
        self.resolve_and_record(RecordRequest {
            key,
            once: None,
            attempt: 0,
        });
    }

    /// Record the broadcast that is live right now, without persisting
    /// anything.
    pub fn record_once(&self, asker: Asker, key: StreamKey) {
        self.resolve_and_record(RecordRequest {
            key,
            once: Some(asker),
            attempt: 0,
        });
    }

    /// Records a pipeline somebody asked to record, and says so when that settles
    /// for less than the master has: a line in the UI's log, plus the webhook
    /// when one is configured. That is while it can still change, by logging in.
    fn record(&self, runtime: &Rc<StreamRuntime>, quality: Option<&QualityRef>) {
        if runtime.records() {
            return;
        }
        runtime.consumers.borrow_mut().recorded_as = quality.cloned();
        let data = &runtime.data;
        let recorded = data
            .variants
            .iter()
            .find(|variant| variant.id == runtime.variant);
        if let Some(message) = recorded.and_then(|variant| {
            withheld_message(&data.login, &data.unavailable, variant, data.authenticated)
        }) {
            self.bus.log_channel(
                LogLevel::Error,
                LogSource::Variant,
                message.clone(),
                None,
                Some(data.broadcast_id),
            );
            if let Some(notify) = &self.notify {
                notify.notify(message);
            }
        }
        self.start_recording(runtime);
    }

    /// Starts a recording now when the channel is known, or once a task has
    /// resolved it: that is a GQL and usher round trip the loop must not wait
    /// for.
    fn resolve_and_record(&self, request: RecordRequest) {
        let channel = request.key.channel;
        let Some(row) = self.channel_row(channel) else {
            return self.answer(&request, Err(RpcError::NotFound));
        };
        if request.once.is_none() && (!row.record || self.records_already(row.id)) {
            return;
        }
        if let Some(runtime) = self.joinable(&request.key) {
            self.record_runtime(&request, &row, &runtime);
            return;
        }
        if let Some(data) = &row.data {
            self.record_resolved(request, Ok(Rc::clone(data)));
            return;
        }
        let resolve = self.resolve(channel, &row);
        let jobs = self.jobs.clone();
        compio::runtime::spawn(async move {
            let resolved = resolve.await;
            enqueue(&jobs, Job::Resolved { request, resolved });
        })
        .detach();
    }

    fn record_runtime(&self, request: &RecordRequest, row: &Channel, runtime: &Rc<StreamRuntime>) {
        if request.once.is_some() || row.stopped != Some(runtime.data.broadcast_id) {
            self.record(runtime, request.key.quality.as_ref());
        }
        self.answer(request, Ok(Response::Ack));
    }

    /// Tells who asked for a recording of one broadcast what came of it.
    fn answer(&self, request: &RecordRequest, result: Result<Response, RpcError>) {
        if let Some(Asker { conn, request }) = request.once {
            let _ = self.jobs.send(Box::new(JobDone::Answer {
                conn,
                request,
                result,
            }));
        }
    }

    /// The second half of [`Self::resolve_and_record`]. The preference, the row
    /// and the pipelines may all have changed while the channel was resolved.
    fn record_resolved(
        &self,
        request: RecordRequest,
        resolved: Result<Rc<ChannelData>, ResolveError>,
    ) {
        let Some(row) = self.channel_row(request.key.channel) else {
            return self.answer(&request, Err(RpcError::NotFound));
        };
        if request.once.is_none() && (!row.record || self.records_already(row.id)) {
            return;
        }
        let fail = |message: String| {
            let message = format!("recording {}: {message}", row.login);
            if request.once.is_some() {
                self.answer(&request, Err(RpcError::Failed(message)));
            } else {
                self.bus.publish(Update::Error(Some(message)));
            }
        };
        let data = match resolved {
            Ok(data) => data,
            // The preference waits for the next stream-up; only a one-shot
            // request fails because nothing is live.
            Err(ResolveError::Offline) if request.once.is_none() => return,
            Err(error) => return fail(error.describe(&row.login)),
        };
        if let Some(runtime) = self.joinable(&request.key) {
            self.record_runtime(&request, &row, &runtime);
            return;
        }
        if request.once.is_none() && row.stopped == Some(data.broadcast_id) {
            return;
        }
        // Around a restream the edge still names the broadcast that ended, and
        // the first master of a new one can have only its audio.
        let over = row.just_ended(data.broadcast_id);
        if (over || !has_video(&data.variants)) && request.attempt < RESOLVE_ATTEMPTS {
            self.retry(request);
            return;
        }
        if over {
            if request.once.is_some() {
                fail(ResolveError::Offline.describe(&row.login));
            }
            return;
        }
        if !self.can_record(row.id) {
            return fail("no output directory is set".to_owned());
        }
        let Some(variant) = choose_variant(&data.variants, request.key.quality.as_ref()) else {
            return fail(format!("no {} variant", quality_label(&request.key)));
        };
        let runtime = self.spawn_runtime(&request.key, &data, variant);
        self.record(&runtime, request.key.quality.as_ref());
        self.answer(&request, Ok(Response::Ack));
    }

    fn retry(&self, mut request: RecordRequest) {
        request.attempt += 1;
        let jobs = self.jobs.clone();
        compio::runtime::spawn(async move {
            compio::time::sleep(RESOLVE_RETRY).await;
            enqueue(&jobs, Job::Record(request));
        })
        .detach();
    }

    /// Attaches one lane as a consumer of `key`'s pipeline, spawning it when it
    /// is not running. [`Self::detach`] releases the claim.
    ///
    /// A pipeline that is already running takes another claim; the lane set
    /// itself is per connection and the app only calls this for a lane it does
    /// not already hold.
    ///
    /// `None` when Twitch has to be asked about the channel first. That is a GQL
    /// and usher round trip the loop must not wait for: the app runs
    /// [`Self::resolve_channel`] in a task and gives the answer to
    /// [`Self::attach_resolved`].
    pub fn attach(&self, key: &StreamKey) -> Result<Option<Rc<StreamRuntime>>, RpcError> {
        if let Some(runtime) = self.joinable(key) {
            runtime.consumers.borrow_mut().attach();
            return Ok(Some(runtime));
        }
        let row = self.channel_row(key.channel).ok_or(RpcError::NotFound)?;
        row.data
            .as_ref()
            .map(|data| self.attach_new(key, &row, data))
            .transpose()
    }

    /// Asks Twitch about `channel`, for a lane. `None` when there is no such
    /// channel.
    pub fn resolve_channel(&self, channel: u64) -> Option<impl Future<Output = Resolved> + use<>> {
        self.channel_row(channel)
            .map(|row| self.resolve(channel, &row))
    }

    /// The second half of [`Self::attach`]. The channel may be gone by now, or
    /// something else may have started the pipeline.
    pub fn attach_resolved(
        &self,
        key: &StreamKey,
        resolved: Resolved,
    ) -> Result<Rc<StreamRuntime>, RpcError> {
        let data = self.learn(resolved);
        if let Some(runtime) = self.joinable(key) {
            runtime.consumers.borrow_mut().attach();
            return Ok(runtime);
        }
        let row = self.channel_row(key.channel).ok_or(RpcError::NotFound)?;
        let data = data.map_err(|error| RpcError::Failed(error.describe(&row.login)))?;
        self.attach_new(key, &row, &data)
    }

    fn attach_new(
        &self,
        key: &StreamKey,
        row: &Channel,
        data: &Rc<ChannelData>,
    ) -> Result<Rc<StreamRuntime>, RpcError> {
        let login = &row.login;
        if row.just_ended(data.broadcast_id) {
            return Err(RpcError::Failed(ResolveError::Offline.describe(login)));
        }
        let Some(variant) = choose_variant(&data.variants, key.quality.as_ref()) else {
            return Err(RpcError::BadRequest(format!(
                "{login} has no {} variant",
                quality_label(key)
            )));
        };
        let runtime = self.spawn_runtime(key, data, variant);
        runtime.consumers.borrow_mut().attach();
        self.publish_pipeline(&runtime);
        info!(
            login,
            quality = runtime.quality_label(),
            "daemon: lane attached"
        );
        Ok(runtime)
    }

    /// What a lane that `source`'s pipeline feeds can be served in.
    #[must_use]
    pub fn ladder(&self, source: &StreamKey) -> Option<Ladder> {
        let runtime = self.runtime(source)?;
        let asked = QualityRef::Exact(runtime.variant.clone());
        Self::ladder_of(&runtime, Some(&asked))
    }

    /// [`Self::ladder`] for a lane that is to get `quality` from now on. `None`
    /// when a lane cannot go on in that.
    #[must_use]
    pub fn ladder_to(&self, source: &StreamKey, quality: Option<&QualityRef>) -> Option<Ladder> {
        let runtime = self.runtime(source)?;
        Self::ladder_of(&runtime, quality)
    }

    fn ladder_of(runtime: &StreamRuntime, asked: Option<&QualityRef>) -> Option<Ladder> {
        let variants = &runtime.data.variants;
        let asked = choose_variant(variants, asked)?;
        let rungs = ladder(variants, asked);
        let place = |id: &str| rungs.iter().position(|rung| *rung.id == *id);
        let (asked, served) = (place(&asked.id)?, place(&runtime.variant)?);
        Some(Ladder {
            rungs: rungs.into(),
            asked,
            served,
        })
    }

    /// Claims the pipeline that has the broadcast behind `source` as the variant
    /// `id`, and returns its key. `None` when that broadcast is over.
    ///
    /// It goes by what is known of the running pipeline, so it neither asks
    /// Twitch nor ends up on another broadcast.
    pub fn attach_rendition(&self, source: &StreamKey, id: Box<str>) -> Option<StreamKey> {
        let current = self.joinable(source)?;
        let key = StreamKey::new(source.channel, Some(QualityRef::Exact(id)))
            .with_stream(current.data.broadcast_id);
        let runtime = self.joinable(&key).or_else(|| {
            let variant = choose_variant(&current.data.variants, key.quality.as_ref())?;
            Some(self.spawn_runtime(&key, &current.data, variant))
        })?;
        runtime.consumers.borrow_mut().attach();
        self.publish_pipeline(&runtime);
        Some(key)
    }

    /// Releases one lane's claim on its pipeline, which goes away with its last
    /// consumer. A pipeline that is already gone is not an error.
    ///
    /// A lane's key does not name the broadcast. The oldest watched pipeline is
    /// the one to release: a client leaves the broadcast that ended before it
    /// opens the next.
    pub fn detach(&self, key: &StreamKey) {
        let runtime = self
            .streams
            .borrow()
            .iter()
            .find(|runtime| runtime.serves(key) && runtime.consumers.borrow().viewers > 0)
            .cloned();
        if let Some(runtime) = runtime {
            runtime.consumers.borrow_mut().detach();
            self.release_if_unused(&runtime);
        }
    }

    /// Where the pipeline behind `key` is right now, if it is running.
    #[must_use]
    pub fn place(&self, key: &StreamKey) -> Option<LanePlace> {
        self.runtime(key).map(|runtime| runtime.place())
    }

    /// The oldest position `key`'s pipeline can still serve, when known.
    #[must_use]
    pub fn window_start_ms(&self, key: &StreamKey) -> Option<u64> {
        self.place(key)?.window_start_ms
    }

    /// Recording was turned off for a channel: stop the disk, keep viewers.
    pub fn monitor_clear(&self, channel: u64) {
        for runtime in self.runtimes_of(channel) {
            self.stop_recording(&runtime);
            // The recording is what a monitor owns; a lane is another consumer
            // and keeps the runtime until it detaches.
            self.release_if_unused(&runtime);
        }
    }

    /// Hermes `stream-down`. Recording runtimes stop through the scheduler's
    /// `ENDLIST` so the tail is not cut; watched ones stay for their viewers.
    pub fn stream_down(&self, channel: u64) {
        // The broadcast is over; its variants and id are stale.
        self.update_row(channel, |row| row.data = None);
        for runtime in self.runtimes_of(channel) {
            self.release_if_unused(&runtime);
        }
    }

    /// Stops serving. Without `force` a watched pipeline keeps running and
    /// only its recording stops; with `force` it is torn down, which leaves its
    /// lanes [`LaneState::Starved`](siphon_shared::riffle::LaneState::Starved)
    /// until they close.
    pub fn stop_pipeline(&self, key: &StreamKey, force: bool) {
        let Some(runtime) = self.runtime(key) else {
            return;
        };
        let stopped = Some(runtime.data.broadcast_id);
        self.update_row(key.channel, |row| row.stopped = stopped);
        self.stop_recording(&runtime);
        if force {
            self.remove_runtime(&runtime);
        } else {
            self.release_if_unused(&runtime);
        }
    }

    /// A playlist ended. The runtime stays while its recorder copies the end of
    /// the broadcast from the DVR, but the channel can go live again meanwhile.
    fn broadcast_ended(&self, serial: u64, channel: u64, broadcast_id: NonZeroU64) {
        self.update_row(channel, |row| {
            row.ended = Some((broadcast_id, Instant::now()));
            if row
                .data
                .as_ref()
                .is_some_and(|data| data.broadcast_id == broadcast_id)
            {
                row.data = None;
            }
        });
        let runtime = self
            .streams
            .borrow()
            .iter()
            .find(|runtime| runtime.serial == serial)
            .cloned();
        if let Some(runtime) = runtime {
            runtime.ended.set(true);
            runtime.registration.borrow_mut().take();
            self.release_if_unused(&runtime);
        }
        // The next broadcast may have been announced while this one was still
        // recording, when there was nothing to start.
        let Some(row) = self.channel_row(channel) else {
            return;
        };
        self.resolve_and_record(RecordRequest {
            key: self.monitor_key(&row),
            once: None,
            attempt: 0,
        });
    }

    /// A recorder closed its files. Release its pipeline when nobody is watching
    /// it, and start the recording that waited for this directory.
    fn recorder_finished(&self, disk: &Rc<DiskOutput>) {
        self.writing
            .borrow_mut()
            .retain(|writing| !Rc::ptr_eq(&writing.disk, disk));
        let streams = self.streams.borrow().clone();
        for runtime in &streams {
            let mut consumers = runtime.consumers.borrow_mut();
            if consumers.waiting {
                drop(consumers);
                self.start_recording(runtime);
                self.release_if_unused(runtime);
            } else if consumers
                .recording
                .take_if(|recording| Rc::ptr_eq(&recording.disk, disk))
                .is_some()
            {
                drop(consumers);
                info!(
                    login = %runtime.data.login,
                    quality = runtime.quality_label(),
                    "daemon: recording finished"
                );
                self.publish_pipeline(runtime);
                self.release_if_unused(runtime);
            }
        }
    }

    fn release_if_unused(&self, runtime: &Rc<StreamRuntime>) {
        if runtime.consumers.borrow().empty() {
            self.remove_runtime(runtime);
        }
    }

    fn remove_runtime(&self, runtime: &Rc<StreamRuntime>) {
        let removed = {
            let mut streams = self.streams.borrow_mut();
            let before = streams.len();
            streams.retain(|other| other.serial != runtime.serial);
            streams.len() < before
        };
        if !removed {
            return;
        }
        runtime.stop();
        info!(
            login = %runtime.data.login,
            quality = runtime.quality_label(),
            "daemon: stream stopped"
        );
        self.bus
            .publish(Update::PipelineRemove(runtime.key.clone()));
        self.prune_channel(runtime.data.id);
    }

    /// The channel's last pipeline is gone. What it was broadcasting may change
    /// from here on without anyone telling the registry, so it is asked again
    /// next time; one that is neither followed nor open goes altogether.
    fn prune_channel(&self, channel: u64) {
        if !self.runtimes_of(channel).is_empty() {
            return;
        }
        self.channels.borrow_mut().retain_mut(|row| {
            if row.id == channel {
                row.data = None;
            }
            row.known || row.id != channel
        });
    }

    fn publish_pipeline(&self, runtime: &Rc<StreamRuntime>) {
        self.bus
            .publish(Update::PipelineUpsert(Self::pipeline_view(runtime)));
    }

    fn pipeline_view(runtime: &Rc<StreamRuntime>) -> PipelineView {
        let metrics = &runtime.metrics;
        let last_error = metrics.last_error.borrow().clone();
        let live_edge_ms = runtime
            .live_window
            .borrow()
            .last()
            .map(|segment| segment.meta.end_ms().get());
        let state = if metrics.segment_tail.get() > 0 {
            PipelineState::Live
        } else if last_error.is_some() {
            PipelineState::Failed
        } else {
            PipelineState::Starting
        };
        let consumers = runtime.consumers.borrow();
        let recording = consumers.recording.as_ref();
        let disk = recording.map(|recording| DiskView::from(&*recording.metrics));
        PipelineView {
            key: runtime.key.clone(),
            title: runtime.data.title.clone(),
            variant: metrics.variant.clone(),
            qualities: qualities(&runtime.data.variants),
            audio_only: has_audio_only(&runtime.data.variants),
            state,
            recording: recording.is_some(),
            live_edge_ms,
            last_error,
            disk,
        }
    }

    /// Pipeline rows for the snapshot.
    #[must_use]
    pub fn views(&self) -> Vec<PipelineView> {
        self.streams
            .borrow()
            .iter()
            .map(Self::pipeline_view)
            .collect()
    }
}

/// Hands one job to the app loop.
///
/// The queue is unbounded and the loop drains it on every pass, so this neither
/// blocks nor drops a job. It is a free function because the disk watcher — a
/// spawned task, not the loop — is one of the callers.
fn enqueue(jobs: &kanal::Sender<Box<JobDone>>, job: Job) {
    let _ = jobs.send(Box::new(JobDone::Registry(job)));
}

/// The orientation the *other* recording would be, if the broadcast has one.
const fn other_orientation(kind: &VariantKind) -> Option<VariantKind> {
    match kind {
        VariantKind::Landscape => Some(VariantKind::Portrait),
        VariantKind::Portrait => Some(VariantKind::Landscape),
        VariantKind::Audio | VariantKind::ERmtp => None,
    }
}

/// The variant that shows the other orientation of what `runtime` records, at
/// the quality it records at. A recording of one exact variant has none.
fn second_variant(runtime: &StreamRuntime) -> Option<&Variant> {
    let other = other_orientation(&runtime.variant_kind)?;
    let mut variants = runtime
        .data
        .variants
        .iter()
        .filter(|variant| variant.kind == other);
    // A cap counts the lines of a landscape picture: the shorter side.
    let lines = |variant: &Variant| {
        variant
            .res
            .map_or(0, |(width, height)| width.min(height).get())
    };
    match runtime.consumers.borrow().recorded_as {
        None => variants.next(),
        Some(QualityRef::Exact(_)) => None,
        Some(QualityRef::Height(cap)) => variants
            .clone()
            .filter(|variant| lines(variant) <= cap.get())
            .max_by_key(|variant| lines(variant))
            .or_else(|| variants.min_by_key(|variant| lines(variant))),
    }
}

/// The pipeline key of `runtime`'s broadcast in another of its variants.
fn sibling_key(runtime: &StreamRuntime, variant: &Variant) -> StreamKey {
    StreamKey::new(runtime.key.channel, Some(QualityRef::exact(&variant.id)))
        .with_stream(runtime.data.broadcast_id)
}

fn quality_label(key: &StreamKey) -> String {
    key.quality
        .as_ref()
        .map_or_else(|| "best".to_owned(), ToString::to_string)
}

#[cfg(all(test, not(miri)))]
mod tests {
    use super::*;
    use crate::media::SegmentMeta;
    use crate::testing::fixture;
    use crate::testing::run;
    use crate::variant::debug_portrait_variant;
    use crate::variant::debug_variant;

    fn spooled(arena: &Rc<ArenaSet>, wakes: &Rc<WakeSet>, bytes: &[u8]) -> Reader {
        Spool::filled(arena, wakes, bytes).expect("spool")
    }

    fn retained(reader: Reader, sequence: u64, timestamp_ms: u64, duration_ms: u64) -> LiveSegment {
        LiveSegment {
            discontinuity: false,
            meta: SegmentMeta {
                sequence,
                start_ms: crate::media::BroadcastMs::new(timestamp_ms),
                duration_ms,
                pdt_ms: None,
            },
            data: reader.into(),
        }
    }

    /// A seek to a segment's first millisecond lands on that segment's own
    /// keyframe: the segment the target names is the one served.
    #[test]
    fn a_seek_to_a_ts_segment_boundary_returns_its_keyframe() {
        let (Some(first), Some(second)) = (
            fixture("servermock/live/000000.ts"),
            fixture("servermock/live/000001.ts"),
        ) else {
            println!("captures/ is absent; skipping the TS boundary seek test");
            return;
        };
        let first = std::fs::read(first).expect("fixture");
        let second = std::fs::read(second).expect("fixture");
        let arena = Rc::new(ArenaSet::new());
        let wakes = WakeSet::new();
        let window = [
            retained(spooled(&arena, &wakes, &first), 1, 0, 2_000),
            retained(spooled(&arena, &wakes, &second), 2, 2_000, 2_000),
        ];

        let point = run(seek_point(&window, None, 2_000, &wakes)).expect("the window answers");
        assert_eq!(point.start_sequence, 2);
        assert!(!point.trimmed);
        // Both fixtures open with an IDR, and the segment's first video access
        // unit is where the playlist says the segment starts.
        assert_eq!(
            point.start_pts_ms, 2_000,
            "the second segment's first keyframe"
        );
    }

    /// A target older than the retained window is clamped forward to its oldest
    /// segment and reported as trimmed, so the client knows it jumped.
    #[test]
    fn a_seek_before_the_window_clamps_to_its_oldest_keyframe() {
        let Some(first) = fixture("servermock/live/000000.ts") else {
            println!("captures/ is absent; skipping the seek clamp test");
            return;
        };
        let first = std::fs::read(first).expect("fixture");
        let arena = Rc::new(ArenaSet::new());
        let wakes = WakeSet::new();
        let window = [
            retained(spooled(&arena, &wakes, &first), 7, 10_000, 2_000),
            retained(spooled(&arena, &wakes, &first), 8, 12_000, 2_000),
        ];

        let point = run(seek_point(&window, None, 500, &wakes)).expect("the window answers");
        assert!(point.trimmed, "the request was not honored as asked");
        assert_eq!(point.start_sequence, 7, "the oldest retained segment");
        assert_eq!(point.start_pts_ms, 10_000, "its first keyframe");

        // The window's front itself is inside the window: no clamp.
        let point = run(seek_point(&window, None, 10_000, &wakes)).expect("the window answers");
        assert!(!point.trimmed);
        assert_eq!(point.start_sequence, 7);
        assert_eq!(point.start_pts_ms, 10_000);
    }

    /// An fMP4 seek reads the map and the segment through the demuxer, so the
    /// answer is on the broadcast timeline even though the container's clock is
    /// elsewhere.
    #[test]
    fn an_fmp4_seek_reads_the_init_and_the_segment() {
        let Some(dir) = fixture("servermock-fmp4/landscape") else {
            println!("captures/ is absent; skipping the fMP4 seek test");
            return;
        };
        let init = std::fs::read(dir.join("init.mp4")).expect("init fixture");
        let bytes = std::fs::read(dir.join("chunks/000.m4s")).expect("chunk fixture");
        let expected = SegmentSource::open(&bytes, Some(&init))
            .expect("the fMP4 chunk demuxes")
            .seek_keyframe(0, 3_000)
            .expect("the chunk has IRAPs");
        assert!(expected < 3_000, "no rounding up to the next GOP");

        let arena = Rc::new(ArenaSet::new());
        let wakes = WakeSet::new();
        let map = spooled(&arena, &wakes, &init);
        let window = [retained(spooled(&arena, &wakes, &bytes), 1, 0, 10_000)];
        let point =
            run(seek_point(&window, Some(&map), 3_000, &wakes)).expect("the window answers");
        assert_eq!(point.start_sequence, 1);
        assert_eq!(point.start_pts_ms, expected);
        assert!(!point.trimmed);
    }

    /// A seek that has nothing retained to aim at says so rather than naming a
    /// position it cannot start from.
    #[test]
    fn a_seek_with_an_empty_window_has_no_answer() {
        let wakes = WakeSet::new();
        assert!(run(seek_point(&[], None, 0, &wakes)).is_none());
    }

    const OLD: NonZeroU64 = NonZeroU64::new(42).unwrap();
    const NEW: NonZeroU64 = NonZeroU64::new(43).unwrap();

    /// A registry with the followed channel `sunnys`, its bus, and the app
    /// loop's job queue, so a test can perform the work the real loop would.
    ///
    /// Nothing answers its downloads, so a pipeline stays up and a recorder that
    /// was started runs until it is stopped.
    struct Harness {
        registry: Registry,
        bus: Rc<Bus>,
        jobs: kanal::AsyncReceiver<Box<JobDone>>,
        output: PathBuf,
    }

    impl Drop for Harness {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.output);
        }
    }

    impl Harness {
        fn new() -> Self {
            let output = std::env::temp_dir()
                .join(format!("siphon-registry-{:032x}", rand::random::<u128>()));
            let bus = Bus::new();
            let (downloaders, _rx) = kanal::bounded(4);
            let (jobs_tx, jobs) = kanal::unbounded();
            let registry = Registry::new(
                Rc::new(Client::new()),
                Rc::new(ArenaSet::new()),
                downloaders.to_async(),
                Options {
                    client_id: None,
                    device_id: None,
                    recording: Recording {
                        output: Some(output.clone()),
                        dual_format: false,
                        quality: PreferredQuality::Source,
                    },
                    notify: None,
                    keep_runs: false,
                },
                Rc::clone(&bus),
                jobs_tx,
            );
            registry.seed_unresolved("sunnys", 7);
            Self {
                registry,
                bus,
                jobs: jobs.to_async(),
                output,
            }
        }

        /// The channel is live with `broadcast`, and the registry knows it.
        fn live(&self, broadcast: NonZeroU64) {
            let record = self.registry.channel_row(7).is_some_and(|row| row.record);
            let variants = vec![debug_variant("mock"), debug_portrait_variant("mock")];
            self.registry
                .seed_channel("sunnys", 7, record, variants, broadcast);
        }

        /// The answer to a recording's resolve, as its task would queue it.
        fn resolved(&self, once: bool, resolved: Result<NonZeroU64, ResolveError>) {
            let resolved = resolved.map(|broadcast| {
                self.live(broadcast);
                self.registry
                    .channel_row(7)
                    .and_then(|row| row.data)
                    .expect("seeded")
            });
            self.registry.apply(Job::Resolved {
                request: RecordRequest {
                    key: StreamKey::new(7, None),
                    once: once.then_some(Asker {
                        conn: 3,
                        request: 4,
                    }),
                    attempt: 0,
                },
                resolved: Resolved {
                    data: resolved,
                    token: None,
                },
            });
        }

        /// The playlist of `runtime` ends.
        fn end(&self, runtime: &StreamRuntime) {
            self.registry.apply(Job::Ended {
                runtime: runtime.serial,
                channel: 7,
                broadcast_id: runtime.data.broadcast_id,
            });
        }

        async fn next_job(&self) -> Job {
            let done = compio::time::timeout(Duration::from_secs(5), self.jobs.recv())
                .await
                .expect("a job was queued")
                .expect("queue open");
            let JobDone::Registry(job) = *done else {
                panic!("the registry queues its own work");
            };
            job
        }

        fn errors(&self) -> Vec<String> {
            self.bus
                .take_pending()
                .into_iter()
                .filter_map(|broadcast| match broadcast.update {
                    Update::Error(message) => message,
                    _ => None,
                })
                .collect()
        }

        fn runtime(&self, broadcast: NonZeroU64) -> Option<Rc<StreamRuntime>> {
            self.registry
                .runtime(&StreamKey::new(7, None).with_stream(broadcast))
        }

        fn is_recording(&self, broadcast: NonZeroU64) -> bool {
            self.runtime(broadcast)
                .is_some_and(|runtime| runtime.consumers.borrow().recording.is_some())
        }
    }

    #[test]
    fn set_record_starts_a_recording_and_publishes_it() {
        run(async {
            let harness = Harness::new();
            harness.live(OLD);
            harness.registry.set_record(7, true);
            let pending = harness.bus.take_pending();
            assert!(
                pending.iter().any(|broadcast| matches!(
                    &broadcast.update,
                    Update::PipelineUpsert(view) if view.key.channel == 7 && view.recording
                )),
                "no pipeline update in {pending:?}"
            );
            assert_eq!(harness.registry.views().len(), 1);
        });
    }

    /// The `record` switch is persisted intent, so an offline channel is its
    /// normal state. A one-shot recording has nothing to wait for.
    #[test]
    fn an_offline_channel_fails_a_one_shot_recording_only() {
        run(async {
            let harness = Harness::new();
            harness.registry.update_row(7, |row| row.record = true);
            harness.resolved(false, Err(ResolveError::Offline));
            assert_eq!(harness.errors(), Vec::<String>::new());

            harness.resolved(true, Err(ResolveError::Offline));
            assert_eq!(harness.errors(), Vec::<String>::new());
            let told = harness.jobs.try_recv().expect("open").expect("an answer");
            let JobDone::Answer {
                conn: 3,
                request: 4,
                result: Err(RpcError::Failed(why)),
            } = *told
            else {
                panic!("not an answer");
            };
            assert_eq!(why, "recording sunnys: sunnys is offline");

            // A failure to ask is worth saying either way.
            harness.resolved(false, Err(ResolveError::Unavailable));
            assert_eq!(harness.errors().len(), 1);
            assert_eq!(harness.registry.views().len(), 0);
        });
    }

    /// A recording that starts below a withheld higher rendition says so:
    /// anonymous playback capped at 1080p while the master withheld 1440p is
    /// the operator's cue to log in, and only an anonymous one's.
    #[test]
    fn a_recording_logs_a_withheld_higher_rendition() {
        for authenticated in [false, true] {
            run(async {
                let harness = Harness::new();
                harness.live(OLD);
                harness.registry.update_row(7, |row| {
                    let data = row.data.as_mut().and_then(Rc::get_mut).expect("seeded");
                    data.authenticated = authenticated;
                    data.unavailable = vec![Unavailable {
                        id: "1440p60".to_owned(),
                        groups: "landscape".to_owned(),
                        resolution: Some((
                            std::num::NonZeroU16::new(2560).expect("width"),
                            std::num::NonZeroU16::new(1440).expect("height"),
                        )),
                        reasons: "FR_EXAMPLE".to_owned(),
                    }];
                });
                harness.registry.set_record(7, true);
                let logged = harness
                    .bus
                    .take_pending()
                    .into_iter()
                    .find_map(|broadcast| match broadcast.update {
                        Update::Log(entry) if entry.message.contains("1440p60") => {
                            Some(entry.message)
                        }
                        _ => None,
                    })
                    .expect("the withheld rendition is logged");
                assert_eq!(logged.contains("log in"), !authenticated, "{logged}");
                assert!(harness.is_recording(OLD), "the recording still starts");
            });
        }
    }

    fn attached(registry: &Registry, key: &StreamKey) -> Rc<StreamRuntime> {
        registry
            .attach(key)
            .expect("attach")
            .expect("the channel is resolved")
    }

    /// Two tiles can open the same channel while Twitch is asked about it.
    #[test]
    fn a_pipeline_started_during_the_resolve_is_shared() {
        run(async {
            let harness = Harness::new();
            let registry = &harness.registry;
            let key = StreamKey::new(7, None);
            assert!(matches!(registry.attach(&key), Ok(None)), "not resolved");

            harness.live(OLD);
            let (one, two) = (registry.seeded(7), registry.seeded(7));
            let first = registry.attach_resolved(&key, one).expect("attach");
            let second = registry.attach_resolved(&key, two).expect("attach");
            assert!(Rc::ptr_eq(&first, &second));
            assert_eq!(second.consumers.borrow().viewers, 2);
        });
    }

    /// A new pipeline knows nothing at first. The wait for its window, then for
    /// the archive, ends with what it waits for and not with its patience.
    #[test]
    fn a_seek_into_a_new_pipeline_is_woken_by_the_window_and_the_archive() {
        run(async {
            let harness = Harness::new();
            harness.live(OLD);
            let runtime = attached(&harness.registry, &StreamKey::new(7, None));
            let arrives = async |ready: &mut std::pin::Pin<&mut dyn Future<Output = ()>>| {
                timeout(Duration::from_millis(500), ready).await.is_ok()
            };

            let mut in_window = std::pin::pin!(runtime.past_ready(21_000));
            let mut before = std::pin::pin!(runtime.past_ready(5_000));
            assert!(futures_util::poll!(&mut in_window).is_pending());
            assert!(futures_util::poll!(&mut before).is_pending());

            let segment = spooled(&runtime.vod_arena, &runtime.wakes, b"x");
            let segment = retained(segment, 10, 20_000, 2_000);
            runtime.live_window.borrow_mut().push(segment);
            runtime.wakes.wake_all();
            assert!(arrives(&mut (in_window as _)).await);
            assert!(futures_util::poll!(&mut before).is_pending());

            let list = "#EXTINF:10.000,\n0.ts\n";
            let timeline = dvr::DvrTimeline::parse("http://host/index-dvr.m3u8", list);
            runtime.dvr.set_timeline(timeline);
            assert!(arrives(&mut (before as _)).await);
        });
    }

    #[test]
    fn attach_is_shared_and_the_last_detach_releases_the_pipeline() {
        run(async {
            let harness = Harness::new();
            let registry = &harness.registry;
            harness.live(OLD);

            let key = StreamKey::new(7, None);
            let first = attached(registry, &key);
            let second = attached(registry, &key);
            assert!(Rc::ptr_eq(&first, &second));
            assert_eq!(second.consumers.borrow().viewers, 2);

            registry.detach(&key);
            assert_eq!(registry.views().len(), 1);
            registry.detach(&key);
            assert!(registry.views().is_empty(), "the last lane releases it");
            // A lane whose pipeline is already gone is not an error.
            registry.detach(&key);

            assert!(matches!(
                registry.attach(&StreamKey::new(8, None)),
                Err(RpcError::NotFound)
            ));
        });
    }

    /// The preference alone does not keep a pipeline alive: a wanted channel
    /// whose recording was stopped is let go with its last viewer.
    #[test]
    fn the_last_viewer_of_a_stopped_recording_releases_the_pipeline() {
        run(async {
            let harness = Harness::new();
            let registry = &harness.registry;
            harness.live(OLD);
            registry.set_record(7, true);
            let key = StreamKey::new(7, None);
            attached(registry, &key);

            registry.stop_pipeline(&key, false);
            assert_eq!(registry.views().len(), 1, "the viewer keeps it");
            // A second announcement of the broadcast the user stopped.
            registry.monitor_live(7);
            assert!(!harness.is_recording(OLD), "stopped means stopped");

            registry.detach(&key);
            assert_eq!(registry.views().len(), 0);
        });
    }

    /// The next broadcast is recorded although the recorder of the last one is
    /// still copying its end, and that recorder's end is not taken for the new
    /// one's.
    #[test]
    fn a_restream_is_recorded_while_the_last_broadcast_finishes() {
        run(async {
            let harness = Harness::new();
            let registry = &harness.registry;
            harness.live(OLD);
            registry.set_record(7, true);
            let old = harness.runtime(OLD).expect("recording");

            harness.end(&old);
            assert!(harness.is_recording(OLD), "the end is still being copied");

            // The master can name the old broadcast for a while.
            harness.resolved(false, Ok(OLD));
            assert_eq!(registry.views().len(), 1, "no second pipeline for it");

            harness.resolved(false, Ok(NEW));
            assert!(harness.is_recording(NEW));
            assert_eq!(registry.views().len(), 2);

            let disk = old
                .consumers
                .borrow()
                .recording
                .as_ref()
                .map(|recording| Rc::clone(&recording.disk))
                .expect("recording");
            registry.apply(Job::Finished(disk));
            assert!(harness.runtime(OLD).is_none(), "the old one is released");
            assert!(harness.is_recording(NEW), "the new one goes on");
        });
    }

    /// The row under the old login used to stay and answer for the channel, so
    /// Twitch was asked about a name that no longer exists. A pipeline that was
    /// running under it still belongs to the channel.
    #[test]
    fn a_renamed_channel_is_recorded_under_its_new_login() {
        run(async {
            let harness = Harness::new();
            let registry = &harness.registry;
            harness.live(OLD);
            registry.set_record(7, true);
            assert!(harness.is_recording(OLD));

            registry.sync_channels(&[siphon_shared::riffle::Channel {
                id: 7,
                login: "sunnys2x".to_owned(),
                record: true,
                ..Default::default()
            }]);
            assert_eq!(registry.channels.borrow().len(), 1, "no row is left behind");
            let row = registry.channel_row(7).expect("followed");
            assert_eq!(row.login, "sunnys2x");
            assert!(row.record);
            assert!(row.data.is_none(), "resolved under the old login");

            // The resolve that found the rename has the new broadcast data.
            registry.seed_channel("sunnys2x", 7, true, vec![debug_variant("mock")], OLD);
            registry.sync_channels(&[siphon_shared::riffle::Channel {
                id: 7,
                login: "sunnys2x".to_owned(),
                record: true,
                ..Default::default()
            }]);
            let row = registry.channel_row(7).expect("followed");
            assert!(row.data.is_some(), "that is kept");

            registry.set_record(7, false);
            assert!(registry.views().is_empty(), "the switch still stops it");
        });
    }

    /// Off and on again: the stopped recorder is still closing its files, so the
    /// next one waits instead of writing over them.
    #[test]
    fn one_directory_has_one_recorder() {
        run(async {
            let harness = Harness::new();
            let registry = &harness.registry;
            harness.live(OLD);
            registry.set_record(7, true);
            registry.set_record(7, false);
            assert_eq!(registry.views().len(), 0);

            harness.live(OLD);
            registry.set_record(7, true);
            assert_eq!(registry.views().len(), 1, "it waits for its turn");
            assert!(!harness.is_recording(OLD));

            loop {
                let job = harness.next_job().await;
                let finished = matches!(job, Job::Finished(_));
                registry.apply(job);
                if finished {
                    break;
                }
            }
            assert!(harness.is_recording(OLD));
        });
    }

    /// The first master of a broadcast may list only its audio. Recording that
    /// would miss the picture, so it is asked for again.
    #[test]
    fn a_master_without_video_is_not_recorded_yet() {
        run(async {
            let harness = Harness::new();
            let registry = &harness.registry;
            registry.update_row(7, |row| row.record = true);
            let audio = Variant {
                id: "audio_only".into(),
                kind: VariantKind::Audio,
                ..debug_variant("mock")
            };
            registry.seed_channel("sunnys", 7, true, vec![audio], OLD);
            let data = registry
                .channel_row(7)
                .and_then(|row| row.data)
                .expect("seeded");
            registry.update_row(7, |row| row.data = None);
            let answer = |attempt| Job::Resolved {
                request: RecordRequest {
                    key: StreamKey::new(7, None),
                    once: None,
                    attempt,
                },
                resolved: Resolved {
                    data: Ok(Rc::clone(&data)),
                    token: None,
                },
            };
            registry.apply(answer(0));
            assert_eq!(registry.views().len(), 0);
            assert!(
                registry
                    .channel_row(7)
                    .is_some_and(|row| row.data.is_none()),
                "and it is not kept for a viewer either"
            );
            // Some broadcasts really have none.
            registry.apply(answer(RESOLVE_ATTEMPTS));
            assert!(harness.is_recording(OLD));
        });
    }

    /// What a master lists depends on the account and the broadcast, so neither
    /// a login nor the last pipeline leaves the old list behind.
    #[test]
    fn what_was_resolved_is_forgotten_when_it_can_change() {
        run(async {
            let harness = Harness::new();
            let registry = &harness.registry;
            let known = || {
                registry
                    .channel_row(7)
                    .is_some_and(|row| row.data.is_some())
            };
            harness.live(OLD);
            registry.set_playback_auth(Some("token".to_owned()));
            assert!(!known(), "a login");

            harness.live(OLD);
            registry.set_playback_auth(Some("token".to_owned()));
            assert!(known(), "the same token again changes nothing");

            let key = StreamKey::new(7, None);
            attached(registry, &key);
            registry.detach(&key);
            assert!(!known(), "the last pipeline");

            harness.live(OLD);
            let runtime = attached(registry, &key);
            harness.end(&runtime);
            assert!(!known(), "the end of the broadcast");
        });
    }

    #[test]
    fn dual_format_records_the_other_orientation_too() {
        run(async {
            let harness = Harness::new();
            let registry = &harness.registry;
            harness.live(OLD);
            registry.set_dual_format(true);
            registry.set_record(7, true);
            let recording = |registry: &Registry| {
                registry
                    .views()
                    .into_iter()
                    .filter(|view| view.recording)
                    .count()
            };
            assert_eq!(recording(registry), 2);
            registry.set_dual_format(false);
            assert_eq!(recording(registry), 1);
            assert!(harness.is_recording(OLD), "the primary is the one left");
        });
    }

    /// A viewer's quality is a download of its own, and the recording never
    /// notices it. Only a choice that is the recorded variant shares it.
    #[test]
    fn a_viewers_quality_leaves_the_recording_alone() {
        run(async {
            let harness = Harness::new();
            let registry = &harness.registry;
            harness.live(OLD);
            let low = Variant {
                id: "480p30".into(),
                ..debug_variant("mock")
            };
            let variants = vec![debug_variant("mock"), low];
            registry.seed_channel("sunnys", 7, true, variants, OLD);
            registry.set_record(7, true);

            let best = StreamKey::new(7, None);
            let same = StreamKey::new(7, Some(QualityRef::exact("1080p")));
            let low = StreamKey::new(7, Some(QualityRef::exact("480p30")));
            let recorded = attached(registry, &best);
            assert!(recorded.records());
            assert!(Rc::ptr_eq(&recorded, &attached(registry, &same)));
            registry.detach(&same);

            let watched = attached(registry, &low);
            registry.detach(&best);
            assert_eq!(&*watched.variant, "480p30");
            assert!(!watched.records());
            assert!(recorded.records());
            assert_eq!(&*recorded.variant, "1080p");

            registry.detach(&low);
            let views = registry.views();
            assert_eq!(views.len(), 1, "only the recording is left");
            assert!(views[0].recording);
        });
    }

    /// The recording joins the viewer's download, whose key names one variant.
    #[test]
    fn a_recording_that_joins_a_viewer_still_has_its_vertical_copy() {
        run(async {
            let harness = Harness::new();
            let registry = &harness.registry;
            harness.live(OLD);
            attached(
                registry,
                &StreamKey::new(7, Some(QualityRef::exact("1080p"))),
            );
            registry.set_dual_format(true);
            registry.set_record(7, true);
            let views = registry.views();
            assert_eq!(views.len(), 2);
            assert!(views.iter().all(|view| view.recording));
        });
    }

    #[test]
    fn a_channel_records_by_its_own_rules() {
        run(async {
            let harness = Harness::new();
            let registry = &harness.registry;
            harness.live(OLD);
            let own = harness.output.join("own");
            registry.set_rules(
                7,
                ChannelRules {
                    quality: Some(PreferredQuality::P720),
                    vertical_copy: Some(true),
                    folder: Some(own.to_string_lossy().into_owned()),
                    ..ChannelRules::default()
                },
            );
            registry.set_output(None);
            registry.set_record(7, true);
            let views = registry.views();
            assert_eq!(views.iter().filter(|view| view.recording).count(), 2);
            assert_eq!(views[0].key.quality, PreferredQuality::P720.quality_ref());
            assert_eq!(registry.written_folders(), [own]);

            // The next recording follows the new quality; this one goes on alone.
            registry.set_rules(7, ChannelRules::default());
            registry.monitor_live(7);
            let recording = registry.views();
            assert_eq!(recording.iter().filter(|view| view.recording).count(), 1);
            assert_eq!(recording[0].key, views[0].key);
        });
    }

    #[test]
    fn a_full_disk_stops_only_what_goes_there() {
        run(async {
            let harness = Harness::new();
            let registry = &harness.registry;
            harness.live(OLD);
            registry.set_record(7, true);
            registry.stop_recording_to(Path::new("/elsewhere"));
            assert!(harness.is_recording(OLD));
            registry.stop_recording_to(&harness.output);
            assert!(!harness.is_recording(OLD));
            harness.live(OLD);
            registry.monitor_live(7);
            assert!(!harness.is_recording(OLD), "not for this broadcast again");
        });
    }

    #[test]
    fn the_other_orientation_of_a_picture_is_the_other_picture() {
        assert!(matches!(
            other_orientation(&VariantKind::Portrait),
            Some(VariantKind::Landscape)
        ));
        assert!(matches!(
            other_orientation(&VariantKind::Landscape),
            Some(VariantKind::Portrait)
        ));
        assert!(other_orientation(&VariantKind::Audio).is_none());
    }
}
