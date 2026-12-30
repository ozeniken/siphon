//! Complete-broadcast disk recording.
//!
//! One broadcast becomes one directory with two append-only files:
//! `<output>/<broadcast_id>/<variant>/segs` (media) and `index` (v4 records, mirrored by
//! `index.hexpat`). The index read in order *is* the archive; the files are only
//! ever written forward, plus the one hole a run leaves behind.
//!
//! # Two sources, one file
//!
//! - **Live** — the scheduler's consumer fan-out. It starts immediately and is
//!   the only source that exists if no DVR playlist is ever published. It writes
//!   numbered *runs* (`live.NNN.{segs,index}`), splitting one at every timestamp
//!   gap (an ad, a reconnect) and at every map change.
//! - **DVR** — the archive playlist. It has the content the live playlist
//!   replaced with ads and the part before the client joined, in whole ~10 s
//!   chunks, and it owns the canonical `segs`/`index`.
//!
//! `segs` stays in timeline order, so a run's span inside it is a *hole*: the
//! DVR writes whole chunks only, so it writes the chunk that crosses the run's
//! start, parks at that boundary, and once the run closes it reserves a hole for
//! the run's *uncovered middle*. A detached copy moves those bytes in while the
//! DVR moves on; the DVR never waits for a copy. The run's leading and trailing
//! records are trimmed because the DVR's own chunks already supply them.
//!
//! The last run is the handoff: the DVR reaching the run that is still recording
//! drops the live recorder, that run becomes the final hole, and the DVR follows
//! the publication edge alone.
//!
//! # What makes a crash survivable
//!
//! 1. A DVR chunk's and an init's bytes are durable before a record points at
//!    them, and a hole's `Run` marker is durable before the DVR writes past it.
//!    Live segments are not synced one by one: their hashes tell a reader what a
//!    power loss took, and resume drops a torn tail.
//! 2. A run pair is deleted only after its `Run` marker is complete, so the
//!    source of every pending hole is still on disk when resume looks for it.
//! 3. The marker carries the copy's source and destination, so a pending hole is
//!    redone in place without a progress cursor. A missing pair degrades that one
//!    hole into an abandoned (zero-filled) one. A run with no marker yet is
//!    picked up again by its file name.
//! 4. Each record keeps its own source's sequence number. Nothing maps DVR
//!    numbers to live ones, because Twitch's numbering is not recoverable.
//! 5. `pdt_ms` is the only absolute clock and the only alignment key: the trim is
//!    by PDT, and `pdt - elapsed` must agree across the two sources within a
//!    second, or the hole is abandoned rather than silently spliced.
//!
//! Control state is one [`Phase`]: whether there is a canonical, where the DVR
//! cursor is, and whether the live recorder may still write.
//!
//! On-disk format: `index.hexpat`. Design and rationale:
//! `notes/disk-complete-recording.md`.

use std::cell::Cell;
use std::collections::HashMap;
use std::collections::VecDeque;
use std::path::PathBuf;
use std::rc::Rc;
use std::time::Duration;

use compio::buf::IoBuf;
use compio::fs::File;
use compio::io::AsyncWriteAtExt;
use compio::runtime::JoinHandle;
use futures_util::StreamExt;
use futures_util::future::Either;
use futures_util::future::select;
use futures_util::pin_mut;
use futures_util::stream;
use futures_util::stream::LocalBoxStream;
use kanal::AsyncReceiver;
use kanal::AsyncSender;
use kanal::Receiver;
use kanal::Sender;
use tracing::debug;
use tracing::error;
use tracing::info;
use tracing::warn;
use xxhash_rust::xxh3::Xxh3;

use self::index::INDEX_VERSION;
use self::index::InitRecord;
use self::index::RUN_BODY;
use self::index::RUN_COMPLETE_OFFSET;
use self::index::Record;
use self::index::RunRecord;
use self::index::SOURCE_DVR;
use self::index::SOURCE_LIVE;
use self::index::SegmentRecord;
use self::io::append_live_segment;
use self::io::copy_between;
pub use self::io::fetch_map;
use self::io::read_init;
use self::io::read_run_init;
use self::io::rebase_run_records;
use self::io::spawn_copy;
use self::io::spawn_fetch;
use self::io::write_discontinuities;
use self::plan::Clock;
use self::plan::DiscontinuityMark;
use self::plan::HolePlan;
use self::plan::Resume;
use self::plan::RunRecordMeta;
use self::plan::SEAM_MS;
use self::plan::chunk_time_of;
use self::plan::hole_end;
use self::plan::is_recorded;
use self::plan::origin_of;
use self::plan::plan_hole;
use self::plan::record_duration;
use self::plan::record_time;
use self::plan::span;
use self::plan::timeline_end;
use self::resume::Snapshot;
use self::resume::canonical_paths;
use self::resume::create_pair;
use self::resume::open_canonical;
use self::resume::read_canonical;
use self::resume::recover_runs;
use self::resume::rename_canonical_to_run;
use self::resume::run_paths;
use self::resume::scan_run_number;
use self::resume::set_aside;
use crate::downloader::FetchOutcome;
use crate::downloader::FetchRequest;
use crate::http::Client;
use crate::media::BroadcastMs;
use crate::media::WallMs;
use crate::media::dvr::Dvr;
use crate::media::dvr::DvrChunk;
use crate::media::dvr::DvrTimeline;
use crate::metrics::DiskMetrics;
use crate::notify::Notifier;
use crate::scheduler::ConsumerRegistration;
use crate::scheduler::LiveSegment;
use crate::scheduler::Overflow;
use crate::scheduler::SegmentMessage;
use crate::spool::ArenaSet;
use crate::spool::ConsumerWake;
use crate::spool::SlotView;
use crate::spool::WakeSet;
use crate::storage::About;
use crate::storage::broadcast_folder;
use crate::utils::Generation;

/// A jump larger than this between consecutive live records is a gap (an ad or
/// a reconnect), never normal timestamp jitter.
const GAP_TOLERANCE_MS: u64 = 250;
/// The broadcast's `pdt - elapsed` origin must agree within this tolerance, or
/// the two sources are not talking about the same content.
const ORIGIN_TOLERANCE_MS: i64 = 1_000;
/// No DVR progress for this long is worth telling the user about.
const DVR_STALL: Duration = Duration::from_secs(60);
/// How many stalls in a row end a recording that has only the DVR left. While
/// the live side still records there is nothing to gain by stopping.
const DVR_STALLS_MAX: u32 = 15;
/// How long to wait before fetching a chunk or a map again.
const FETCH_RETRY: Duration = Duration::from_millis(if cfg!(test) { 5 } else { 5_000 });
/// How often one chunk is fetched before the archive goes on without it. Some
/// chunks are refused for good, so this has to be bounded.
const CHUNK_ATTEMPTS: u32 = 4;
/// How long to wait before copying a run into its hole again.
const COPY_RETRY: Duration = Duration::from_secs(30);
const COPY_ATTEMPTS: u32 = 10;
/// Bytes read/written per copy block.
const COPY_BLOCK: usize = 256 * 1024;

/// Events the disk loop may have queued. Bounded so a slow index write stops
/// the fetch tasks instead of growing the queue: the views they hold pin arena
/// slots, and the spool's fixed slot count is the real backpressure.
const EVENT_QUEUE: usize = 64;

/// How far the disk consumer may fall behind the live playlist before it is
/// dropped.
///
/// Every queued segment pins a spool, so this is the most memory a stalled
/// recording can hold. 256 segments is minutes of broadcast: a queue that deep
/// means the disk is gone, not slow, and ending the recording with a logged
/// error is better than growing until the process is killed.
const LIVE_QUEUE: usize = 256;
/// Cap on an `EXT-X-MAP` / live init segment. Real inits are a few KiB; this is
/// only a guard against a wrong URL returning a whole segment or a playlist.
const MAX_INIT_BYTES: usize = 8 * 1024 * 1024;
mod index;
mod io;
pub mod library;
mod plan;
mod resume;

#[cfg(test)]
mod tests;

#[derive(Debug, thiserror::Error)]
#[allow(variant_size_differences)]
pub enum DiskOutputError {
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    #[error("invalid index header (want v{INDEX_VERSION})")]
    InvalidHeader,
    #[error("invalid index record: {0}")]
    Record(String),
    #[error("http: {0}")]
    Http(#[from] crate::http::Error),
}

impl DiskOutputError {
    /// The index cannot be used, as opposed to the disk or the network failing.
    const fn is_bad_index(&self) -> bool {
        matches!(self, Self::InvalidHeader | Self::Record(_))
    }
}

/// Options for one broadcast's disk output.
pub struct DiskOptions {
    pub output: PathBuf,
    pub broadcast_id: u64,
    /// Whose broadcast it is: the folder it goes to, and left beside the
    /// recording. Without it the recording is in no channel's folder and never
    /// deleted for its age.
    pub about: Option<About>,
    /// The variant being recorded, and the last path component: one broadcast
    /// can be recorded in both orientations, so the broadcast directory alone is
    /// not unique.
    pub variant: Box<str>,
    pub keep_runs: bool,
    pub notifier: Option<Notifier>,
    pub dvr: Rc<Dvr>,
    /// Fetches `EXT-X-MAP` objects; the DVR media itself goes through the
    /// downloader queue.
    pub client: Rc<Client>,
    /// Read by `GetDisk`.
    pub metrics: Rc<DiskMetrics>,
    /// Whether a live consumer feeds this recording. `false` is the DVR-only
    /// mode: nothing to record live, so the DVR cursor starts at the broadcast
    /// start and the live side is finished from the outset.
    pub live: bool,
}

/// Handle to the recording task.
pub struct DiskOutput {
    stop: Sender<()>,
    done: Receiver<Option<String>>,
}

impl DiskOutput {
    pub fn stop(&self) {
        let _ = self.stop.try_send(());
    }

    /// Resolves when the recording ends; `Some` says why it could not go on.
    pub async fn wait(&self) -> Option<String> {
        self.done.clone().to_async().recv().await.ok().flatten()
    }
}

pub fn spawn_disk_output(
    options: DiskOptions,
    wakes: &Rc<WakeSet>,
    downloaders: &AsyncSender<FetchRequest>,
    add_output: Option<&Sender<ConsumerRegistration>>,
) -> DiskOutput {
    let (live_tx, live_rx) = kanal::bounded(LIVE_QUEUE);
    let lagged = Rc::new(Cell::new(false));
    let (stop_tx, stop_rx) = kanal::bounded(1);
    let (done_tx, done_rx) = kanal::bounded(1);

    if options.live {
        if let Some(add_output) = add_output {
            let registration = ConsumerRegistration {
                tx: live_tx,
                // The last ~36 s are the only part of the pre-join broadcast the
                // live source can still see, so record them before the DVR is
                // known.
                backlog: true,
                overflow: Overflow::Disconnect(Rc::clone(&lagged)),
            };
            if let Err(error) = add_output.send(registration) {
                error!(%error, "failed to register disk output");
            }
        }
    } else {
        // No live consumer: closing the channel is what tells the disk there is
        // no live side to wait for.
        drop(live_tx);
    }

    let live_wake = ConsumerWake::new();
    wakes.register(&live_wake);

    let downloaders = downloaders.clone();
    let metrics = Rc::clone(&options.metrics);
    let notifier = options.notifier.clone();
    compio::runtime::spawn(async move {
        metrics.active.set(true);
        let result = run_disk(options, live_rx, lagged, stop_rx, &downloaders, live_wake).await;
        metrics.active.set(false);
        let error = result.err().map(|error| error.to_string());
        if let Some(error) = &error {
            error!(%error, "disk output stopped");
            *metrics.last_error.borrow_mut() = Some(error.clone());
            // Stopping for any reason other than "we are done" contradicts the
            // expectation that the archive is being written.
            if let Some(notifier) = notifier {
                notifier.notify(format!("disk: recording stopped: {error}"));
            }
        }
        let _ = done_tx.send(error);
    })
    .detach();

    DiskOutput {
        stop: stop_tx,
        done: done_rx,
    }
}

/// What the live recorder is doing. Orthogonal to where the DVR cursor is: the
/// two together are the whole control state of the recording.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Live {
    /// Segments are still arriving and are recorded into runs.
    Recording,
    /// The DVR reached the run that is still recording: the main loop drains and
    /// closes it, then the DVR continues past it.
    Draining,
    /// Nothing more will come from the live playlist.
    Done,
}

/// The live recorder's side: the playlist edge and origin, whether the live
/// source is still open, and the discontinuities the archive has not reached.
#[derive(Default)]
struct LiveSide {
    edge: Option<LiveEdge>,
    origin: Option<i64>,
    /// The live playlist is still producing segments.
    open: bool,
    discontinuities: Vec<DiscontinuityMark>,
    /// The scheduler started over; the next live segment supplies its time.
    pending_discontinuity: bool,
}

impl LiveSide {
    fn new() -> Self {
        Self {
            open: true,
            ..Self::default()
        }
    }
}

/// A run the DVR cursor cannot pass: its hole is only sized once the run closes.
/// Holds the chunk that crosses the run's start, whose `pdt - start` is the
/// other side of the alignment check.
#[derive(Clone, Debug)]
struct Parked {
    pub(super) run: u32,
    /// Time the DVR resumes at once the run's hole is reserved.
    pub(super) hole_start: u64,
    /// Absent when the DVR ended without a single chunk.
    pub(super) crossing: Option<DvrChunk>,
}

/// Where the recording is in its life. Combinations that would mean nothing (a
/// handoff with no parked run, a canonical with no DVR) are unrepresentable
/// here.
#[derive(Clone, Debug)]
enum Phase {
    /// Discovery in progress: live segments go into runs and there is no
    /// canonical yet.
    Discovering,
    /// The canonical is the DVR file.
    Dvr(DvrCursor),
    /// No DVR ever appeared: the canonical is the live stream directly.
    Promoted,
}

/// Where the DVR cursor is: following the timeline, or held at a run until its
/// hole is reserved. A parked run only exists in the second state, so "parked
/// while following" is unrepresentable.
#[derive(Clone, Debug)]
enum DvrCursor {
    Following { live: Live },
    Parked { live: Live, parked: Parked },
}

impl DvrCursor {
    const fn live(&self) -> Live {
        match self {
            Self::Following { live } | Self::Parked { live, .. } => *live,
        }
    }

    fn park(&mut self, parked: Parked) {
        let live = self.live();
        *self = Self::Parked { live, parked };
    }

    fn unpark(&mut self) -> Option<Parked> {
        let live = self.live();
        match std::mem::replace(self, Self::Following { live }) {
            Self::Parked { parked, .. } => Some(parked),
            Self::Following { .. } => None,
        }
    }

    const fn set_live(&mut self, next: Live) {
        match self {
            Self::Following { live } | Self::Parked { live, .. } => *live = next,
        }
    }
}

impl Phase {
    /// The DVR file owns the canonical and nothing is parked.
    const fn following() -> Self {
        Self::Dvr(DvrCursor::Following {
            live: Live::Recording,
        })
    }

    const fn dvr(&self) -> bool {
        matches!(self, Self::Dvr(_))
    }

    const fn promoted(&self) -> bool {
        matches!(self, Self::Promoted)
    }

    /// The live side's state; a non-DVR recording only ever records.
    const fn live(&self) -> Live {
        match self {
            Self::Dvr(work) => work.live(),
            Self::Discovering | Self::Promoted => Live::Recording,
        }
    }

    const fn parked(&self) -> Option<&Parked> {
        match self {
            Self::Dvr(DvrCursor::Parked { parked, .. }) => Some(parked),
            Self::Dvr(DvrCursor::Following { .. }) | Self::Discovering | Self::Promoted => None,
        }
    }

    const fn parked_mut(&mut self) -> Option<&mut Parked> {
        match self {
            Self::Dvr(DvrCursor::Parked { parked, .. }) => Some(parked),
            _ => None,
        }
    }

    /// Hold the DVR cursor at the start of a run.
    fn park(&mut self, parked: Parked) {
        if let Self::Dvr(work) = self {
            work.park(parked);
        }
    }

    fn unpark(&mut self) -> Option<Parked> {
        match self {
            Self::Dvr(work) => work.unpark(),
            Self::Discovering | Self::Promoted => None,
        }
    }

    const fn set_live(&mut self, live: Live) {
        if let Self::Dvr(work) = self {
            work.set_live(live);
        }
    }
}

type MapKey = (String, Option<(u64, u64)>);
type MapCache = HashMap<MapKey, Vec<u8>>;

/// An open `segs`/`index` pair and where its next bytes and record go: the
/// canonical, or the run being recorded.
struct Pair {
    pub(super) segs: File,
    pub(super) index: File,
    pub(super) segs_end: u64,
    pub(super) index_end: u64,
    pub(super) init_counter: u64,
    /// Hash of the `Init` record currently in effect at the tail.
    pub(super) active_init: Option<u128>,
}

struct RunData {
    pub(super) number: u32,
    pub(super) paths: RunPaths,
    pub(super) records: Vec<RunRecordMeta>,
    /// The run's maps. A map change closes a run, so there is one at most, except
    /// in a promoted recording that became a run.
    pub(super) inits: Vec<InitRecord>,
    /// `Some` only for the run currently being recorded.
    pub(super) open: Option<Pair>,
}

/// The two files of a pair.
#[derive(Clone, Debug)]
struct RunPaths {
    segs: PathBuf,
    index: PathBuf,
}

impl RunData {
    const fn new(number: u32, paths: RunPaths) -> Self {
        Self {
            number,
            paths,
            records: Vec::new(),
            inits: Vec::new(),
            open: None,
        }
    }

    const fn has_media(&self) -> bool {
        !self.records.is_empty()
    }

    fn first_time(&self, clock: Clock, live_origin: Option<i64>) -> Option<u64> {
        let first = self.records.first()?;
        Some(record_time(&first.value, clock, live_origin))
    }

    fn last_end(&self, clock: Clock, live_origin: Option<i64>) -> Option<u64> {
        let last = &self.records.last()?.value;
        Some(record_time(last, clock, live_origin).saturating_add(record_duration(last)))
    }

    fn origin(&self) -> Option<i64> {
        let first = &self.records.first()?.value;
        origin_of(
            first.pdt().map(WallMs::new),
            BroadcastMs::new(first.elapsed_ms.into()),
        )
    }
}

struct InFlightChunk {
    pub(super) chunk: DvrChunk,
    pub(super) dst_offset: u64,
    pub(super) written: u64,
    pub(super) hasher: Xxh3,
    /// How often it has failed so far.
    pub(super) failures: u32,
}

/// The DVR fetch and its stall guard.
///
/// At most one chunk is in flight, and every progress step bumps a generation
/// that a stall timer carries back. Keeping the three together means a stale
/// timer can never be compared against a counter that belongs to a different
/// fetch.
#[derive(Default)]
struct DvrWork {
    in_flight: Option<InFlightChunk>,
    generation: Generation,
    /// The generation a stall timer is armed for.
    armed: Option<Generation>,
    /// Stall timers that ran out since the last progress.
    stalls: u32,
}

impl DvrWork {
    /// Something moved the DVR forward: the next stall timer is a new one.
    const fn progress(&mut self) {
        self.generation.bump();
        self.armed = None;
        self.stalls = 0;
    }

    /// Arm a stall timer for the current generation, unless one already is.
    /// Returns the generation to hand the timer.
    fn arm(&mut self) -> Option<Generation> {
        if self.armed == Some(self.generation) {
            return None;
        }
        self.armed = Some(self.generation);
        Some(self.generation)
    }

    const fn is_current(&self, generation: Generation) -> bool {
        generation.get() == self.generation.get()
    }

    const fn in_flight(&self) -> Option<&InFlightChunk> {
        self.in_flight.as_ref()
    }

    const fn in_flight_mut(&mut self) -> Option<&mut InFlightChunk> {
        self.in_flight.as_mut()
    }

    const fn take(&mut self) -> Option<InFlightChunk> {
        self.in_flight.take()
    }

    fn start(&mut self, chunk: InFlightChunk) {
        self.in_flight = Some(chunk);
        self.progress();
    }
}

/// A reserved hole and the copy that fills it.
struct CopyJob {
    pub(super) run: u32,
    pub(super) paths: RunPaths,
    pub(super) source_segs: u64,
    pub(super) dst_segs: u64,
    pub(super) segs_len: u64,
    pub(super) dst_index: u64,
    pub(super) records: Vec<u8>,
    pub(super) failures: u32,
    /// Dropping it cancels the copy, so nothing writes to a file whose recording
    /// is over.
    pub(super) task: Option<JoinHandle<()>>,
}

/// The newest live timestamp pair, and which clock its values are in.
#[derive(Clone, Copy, Debug)]
struct LiveEdge {
    start_ms: u64,
    end_ms: u64,
    clock: Clock,
}

struct Disk {
    pub(super) options: DiskOptions,
    pub(super) dir: PathBuf,
    pub(super) live_rx: Option<AsyncReceiver<SegmentMessage>>,
    /// The scheduler dropped this recording for falling behind, so the end of
    /// `live_rx` is not the end of the broadcast.
    pub(super) lagged: Rc<Cell<bool>>,
    pub(super) events: LocalBoxStream<'static, Event>,
    pub(super) events_tx: AsyncSender<Event>,
    pub(super) downloaders: AsyncSender<FetchRequest>,
    pub(super) live_wake: Rc<ConsumerWake>,
    pub(super) dvr_arena: Rc<ArenaSet>,
    pub(super) dvr_wakes: Rc<WakeSet>,
    /// `(uri, byterange)` → its bytes, so an unchanged map is fetched
    /// once and can still be inserted if the canonical's active map changes.
    pub(super) map_cache: MapCache,

    /// The whole control state: what the canonical is, where the DVR cursor is
    /// and what the live recorder may still do.
    pub(super) phase: Phase,
    pub(super) canonical: Option<Pair>,
    /// A live-only canonical from an earlier session. Discovery decides whether it
    /// goes on as it is or becomes a run of the DVR file.
    pub(super) prior: Option<Snapshot>,
    /// The newest live record in a promoted canonical. A restart replays the live
    /// window, and what is already recorded must not be appended twice.
    pub(super) last_live: Option<SegmentRecord>,
    pub(super) current_run: Option<RunData>,
    pub(super) closed_runs: VecDeque<RunData>,
    pub(super) next_run: u32,
    /// The live recorder's side: what the playlist has said and what is still
    /// waiting for the archive. Grouped because a discontinuity's time, the
    /// origin and the edge are only meaningful together.
    pub(super) live: LiveSide,

    pub(super) clock: Option<Clock>,
    pub(super) dvr_origin: Option<i64>,
    pub(super) dvr_next_start_ms: u64,
    pub(super) work: DvrWork,
    pub(super) resume: Option<Resume>,
    pub(super) copies: Vec<CopyJob>,
    /// The last map fetch failed; the DVR waits for the retry.
    pub(super) map_blocked: bool,

    pub(super) stop: bool,
    pub(super) finished: bool,
    /// Forward the stop request and the DVR's changes as events, for as long as
    /// the recording runs: dropping a handle cancels its task.
    _forwarders: [JoinHandle<()>; 2],
}

enum Event {
    ChunkPart(SlotView),
    ChunkDone(FetchOutcome),
    RetryChunk,
    RetryMap,
    CopyDone { run: u32, error: Option<String> },
    RetryCopy { run: u32 },
    DvrUpdate,
    DvrStall(Generation),
    Stop,
}

async fn run_disk(
    options: DiskOptions,
    live_rx: Receiver<SegmentMessage>,
    lagged: Rc<Cell<bool>>,
    stop_rx: Receiver<()>,
    downloaders: &AsyncSender<FetchRequest>,
    live_wake: Rc<ConsumerWake>,
) -> Result<(), DiskOutputError> {
    let broadcast = options.about.as_ref().map_or_else(
        || options.output.join(options.broadcast_id.to_string()),
        |about| {
            let (output, id) = (&options.output, options.broadcast_id);
            broadcast_folder(output, about.channel, id, &options.variant)
        },
    );
    let dir = broadcast.join(&*options.variant);
    compio::fs::create_dir_all(&dir).await?;
    if let Some(about) = &options.about {
        // The recording is worth having without it.
        if let Err(error) = about.write(&broadcast).await {
            warn!("disk: could not say whose recording this is: {error}");
        }
    }

    let (events_tx, events_rx) = kanal::bounded(EVENT_QUEUE);
    let events_tx = events_tx.to_async();
    let forwarders = [
        spawn_stop_proxy(stop_rx, events_tx.clone()),
        spawn_dvr_watcher(Rc::clone(&options.dvr), events_tx.clone()),
    ];
    let mut disk = Disk {
        options,
        dir,
        live_rx: Some(live_rx.to_async()),
        lagged,
        events: event_stream(events_rx.to_async()),
        events_tx: events_tx.clone(),
        downloaders: downloaders.clone(),
        live_wake,
        dvr_arena: Rc::new(ArenaSet::new()),
        dvr_wakes: WakeSet::new(),
        map_cache: HashMap::new(),
        phase: Phase::Discovering,
        canonical: None,
        prior: None,
        last_live: None,
        current_run: None,
        closed_runs: VecDeque::new(),
        next_run: 0,
        live: LiveSide::new(),
        clock: None,
        dvr_origin: None,
        dvr_next_start_ms: 0,
        resume: None,
        copies: Vec::new(),
        work: DvrWork::default(),
        map_blocked: false,
        stop: false,
        finished: false,
        _forwarders: forwarders,
    };

    let result = match disk.startup().await {
        Ok(()) => disk.run().await,
        Err(error) => Err(error),
    };
    if result.is_err() {
        // What was recorded so far is still worth keeping, but the first error is
        // the one to report.
        let _ = disk.close_files().await;
    }
    result
}

fn spawn_stop_proxy(stop_rx: Receiver<()>, events: AsyncSender<Event>) -> JoinHandle<()> {
    compio::runtime::spawn(async move {
        let stop_rx = stop_rx.to_async();
        let _ = stop_rx.recv().await;
        let _ = events.send(Event::Stop).await;
    })
}

fn spawn_dvr_watcher(dvr: Rc<Dvr>, events: AsyncSender<Event>) -> JoinHandle<()> {
    let wake = ConsumerWake::new();
    dvr.subscribe(&wake);
    let mut seen = dvr.generation();
    compio::runtime::spawn(async move {
        loop {
            while dvr.generation() == seen {
                wake.wait().await;
            }
            seen = dvr.generation();
            if events.send(Event::DvrUpdate).await.is_err() {
                return;
            }
        }
    })
}

fn block_take(remaining: u64) -> usize {
    usize::try_from(remaining.min(COPY_BLOCK as u64)).unwrap_or(COPY_BLOCK)
}

/// Queue `event` after `delay`.
fn spawn_timer(delay: Duration, event: Event, events: AsyncSender<Event>) {
    compio::runtime::spawn(async move {
        compio::time::sleep(delay).await;
        let _ = events.send(event).await;
    })
    .detach();
}

impl Disk {
    fn notify(&self, message: impl Into<String>) {
        if let Some(notifier) = &self.options.notifier {
            notifier.notify(message);
        }
    }

    fn notify_error(&self, message: impl Into<String>) {
        let message = message.into();
        warn!("{message}");
        self.notify(message);
    }

    /// Resume, or start from nothing. The index and the run files say what an
    /// earlier session recorded; discovery says what becomes of it.
    async fn startup(&mut self) -> Result<(), DiskOutputError> {
        let broadcast_id = self.options.broadcast_id;
        let snapshot = match read_canonical(&self.dir, broadcast_id, self.options.keep_runs).await {
            Err(error) if error.is_bad_index() => {
                let suffix = set_aside(&self.dir).await?;
                self.notify_error(format!(
                    "disk: the existing recording cannot be continued ({error}); \
                         kept it as {} and starting over",
                    self.dir.join(format!("segs.{suffix}")).display()
                ));
                None
            }
            snapshot => snapshot?,
        };
        self.next_run = scan_run_number(&self.dir);
        if self.options.live {
            self.closed_runs = recover_runs(&self.dir, broadcast_id, snapshot.as_ref())
                .await
                .into();
        }
        self.note_resumed(snapshot.as_ref());
        if let Some(snapshot) = snapshot {
            self.next_run = self.next_run.max(snapshot.next_run);
            self.live.origin = snapshot.live_origin;
            if snapshot.has_dvr {
                self.resume = Some(snapshot.resume());
                let canonical = open_canonical(&self.dir, &snapshot).await?;
                self.enter_dvr(canonical);
            } else if snapshot.last_live.is_some() {
                self.prior = Some(snapshot);
            }
        }
        if self.live.origin.is_none() {
            self.live.origin = self.closed_runs.iter().find_map(RunData::origin);
        }
        self.follow_discovery().await?;
        debug!(
            phase = ?self.phase,
            next_run = self.next_run,
            "disk: recording started"
        );
        Ok(())
    }

    /// Counts what an earlier process already recorded.
    fn note_resumed(&self, snapshot: Option<&Snapshot>) {
        let metrics = &self.options.metrics;
        let mut saved = metrics.saved.borrow_mut();
        let mut bytes = 0;
        if let Some(snapshot) = snapshot {
            bytes += snapshot.media_bytes;
            for &(start, end) in &snapshot.covered {
                saved.add(start, end);
            }
        }
        for record in self.closed_runs.iter().flat_map(|run| &run.records) {
            let start = u64::from(record.value.elapsed_ms);
            saved.add(start, start + record_duration(&record.value));
            bytes += u64::from(record.value.byte_length);
        }
        metrics.bytes.set(metrics.bytes.get() + bytes);
    }

    /// Take the DVR file as the canonical from now on. Without a live source the
    /// live side is finished from the outset.
    fn enter_dvr(&mut self, canonical: Pair) {
        self.canonical = Some(canonical);
        self.phase = Phase::following();
        if !self.options.live {
            self.phase.set_live(Live::Done);
        }
    }

    /// Act on what discovery has found out so far.
    async fn follow_discovery(&mut self) -> Result<(), DiskOutputError> {
        let dvr = &self.options.dvr;
        match self.phase {
            Phase::Discovering if dvr.is_found() => {
                if let Some(prior) = self.prior.take() {
                    let run = rename_canonical_to_run(&self.dir, self.next_run, &prior).await?;
                    self.next_run = self.next_run.saturating_add(1);
                    self.closed_runs.push_front(run);
                }
                let paths = canonical_paths(&self.dir);
                let canonical = create_pair(&paths, self.options.broadcast_id).await?;
                self.enter_dvr(canonical);
                info!("disk: the canonical is the DVR file");
            }
            Phase::Discovering if dvr.is_absent() => {
                if self.options.live {
                    self.notify("disk: no DVR playlist found; recording the live stream alone");
                }
                self.promote().await?;
            }
            Phase::Dvr(_) if dvr.is_absent() => {
                // Going on live-only would mean a wrong assumption about Twitch.
                return Err(DiskOutputError::Io(std::io::Error::other(
                    "the DVR playlist disappeared",
                )));
            }
            _ => {}
        }
        Ok(())
    }

    async fn run(&mut self) -> Result<(), DiskOutputError> {
        while !self.finished && !self.stop {
            let live = self.live_rx.as_ref().filter(|_| self.live.open);
            match next_incoming(live, &mut self.events).await {
                Some(Incoming::Live(Ok(message))) => self.on_live(message).await?,
                Some(Incoming::Live(Err(_))) => {
                    self.live.open = false;
                    self.on_live_closed().await?;
                }
                Some(Incoming::Event(event)) => self.on_event(event).await?,
                None => break,
            }

            if self.phase.live() == Live::Draining {
                self.drain_live().await?;
            }

            self.pump().await?;
            self.check_done();
        }
        self.close_files().await?;
        if self.finished && self.lagged.get() && self.phase.promoted() {
            return Err(DiskOutputError::Io(std::io::Error::other(
                "the disk fell too far behind the live stream",
            )));
        }
        Ok(())
    }

    async fn on_event(&mut self, event: Event) -> Result<(), DiskOutputError> {
        match event {
            Event::ChunkPart(view) => self.on_chunk_part(view).await?,
            Event::ChunkDone(outcome) => self.on_chunk_done(outcome).await?,
            Event::RetryChunk => self.fetch_in_flight(),
            Event::RetryMap => self.map_blocked = false,
            Event::CopyDone { run, error } => self.on_copy_done(run, error).await?,
            Event::RetryCopy { run } => self.start_copy(run),
            Event::DvrUpdate => {
                self.work.progress();
                self.follow_discovery().await?;
            }
            Event::DvrStall(generation) => {
                if self.work.is_current(generation) {
                    self.on_stall()?;
                }
            }
            Event::Stop => self.stop = true,
        }
        Ok(())
    }

    /// The DVR went without progress for [`DVR_STALL`]. An outage ends, and the
    /// playlist keeps being refreshed, so this only gives up when nothing else is
    /// being recorded meanwhile.
    fn on_stall(&mut self) -> Result<(), DiskOutputError> {
        self.work.stalls += 1;
        if self.work.stalls == 1 {
            self.notify_error("disk: the DVR makes no progress; still waiting for it");
        }
        let recording = self.live.open && self.phase.live() == Live::Recording;
        if self.work.stalls >= DVR_STALLS_MAX && !recording {
            return Err(DiskOutputError::Io(std::io::Error::other(
                "the DVR stopped making progress",
            )));
        }
        self.work.armed = None;
        self.arm_stall();
        Ok(())
    }

    async fn on_live(&mut self, message: SegmentMessage) -> Result<(), DiskOutputError> {
        if self.phase.live() != Live::Recording {
            return Ok(());
        }
        match message {
            SegmentMessage::Segment(segment) => {
                if self.live.pending_discontinuity || segment.discontinuity {
                    // The tag precedes the segment it applies to, so this
                    // segment's timestamp is where the new domain starts.
                    self.live.pending_discontinuity = false;
                    self.live.discontinuities.push(DiscontinuityMark {
                        pdt_ms: segment.meta.pdt_ms.map(WallMs::get),
                        elapsed_ms: segment.meta.start_ms.get(),
                    });
                    // A run holds one timestamp domain, so the mark can be placed
                    // in front of the next one.
                    self.split_run().await?;
                }
                if self.phase.promoted() {
                    self.write_promoted(segment).await
                } else {
                    self.write_live(segment).await
                }
            }
            // fMP4 map. TS streams carry none. A map change closes the current
            // run, so every run is self-contained: its init is always leading.
            SegmentMessage::Init { mut reader } => {
                let init = read_init(&mut reader, &self.live_wake).await;
                if self.phase.promoted() {
                    if let Some(canonical) = &mut self.canonical
                        && let Some(init) = init
                    {
                        canonical.write_init(SOURCE_LIVE, init).await?;
                    }
                    return Ok(());
                }
                self.split_run().await?;
                if let Some(init) = init {
                    let run = self.ensure_run().await?;
                    if let Some(pair) = &mut run.open {
                        let init = pair.write_init(SOURCE_LIVE, init).await?;
                        run.inits.extend(init);
                    }
                }
                Ok(())
            }
            SegmentMessage::Discontinuity => {
                self.live.pending_discontinuity = true;
                Ok(())
            }
            SegmentMessage::Ad => {
                // An ad is a hole in the live timeline, not a segment. Closing
                // the run here makes the DVR pump fetch the skipped span as
                // content the live path never had.
                self.split_run().await
            }
            SegmentMessage::Prefetch(..) => Ok(()),
        }
    }

    async fn write_promoted(&mut self, segment: LiveSegment) -> Result<(), DiskOutputError> {
        let (pdt, elapsed) = (segment.meta.pdt_ms, segment.meta.start_ms);
        let Some(canonical) = &mut self.canonical else {
            return Ok(());
        };
        if self
            .last_live
            .as_ref()
            .is_some_and(|last| is_recorded(last, pdt.map(WallMs::get), elapsed.get()))
        {
            return Ok(());
        }
        // A promoted archive is written in playlist order, so this segment's own
        // time is the exact position of any discontinuity announced before it.
        let (clock, start) = start_of(pdt, elapsed);
        write_discontinuities(
            canonical,
            &mut self.live.discontinuities,
            start,
            clock,
            self.live.origin,
        )
        .await?;
        let record =
            append_live_segment(canonical, segment, &self.live_wake, &self.options.metrics).await?;
        if record.is_some() {
            self.last_live = record;
            self.live.origin = origin_of(pdt, elapsed).or(self.live.origin);
        }
        Ok(())
    }

    /// A jump in the live timestamps means content the live playlist never
    /// carried: an ad break or a reconnect. It closes the run.
    const fn is_gap(&self, pdt: Option<WallMs>, elapsed: BroadcastMs) -> bool {
        let Some(edge) = self.live.edge else {
            return false;
        };
        let start = match (edge.clock, pdt) {
            (Clock::Pdt, Some(pdt)) => pdt.get(),
            (Clock::Pdt | Clock::Elapsed, _) => elapsed.get(),
        };
        start > edge.end_ms.saturating_add(GAP_TOLERANCE_MS)
            || start.saturating_add(GAP_TOLERANCE_MS) < edge.start_ms
    }

    async fn write_live(&mut self, segment: LiveSegment) -> Result<(), DiskOutputError> {
        let pdt = segment.meta.pdt_ms;
        let elapsed = segment.meta.start_ms;
        let duration = segment.meta.duration_ms;

        if self.is_gap(pdt, elapsed) {
            debug!(
                previous = ?self.live.edge,
                sequence = segment.meta.sequence,
                "disk: live timestamp gap, splitting the run"
            );
            self.split_run().await?;
        }

        self.ensure_run().await?;
        let Some(run) = &mut self.current_run else {
            return Ok(());
        };
        let Some(pair) = &mut run.open else {
            return Ok(());
        };
        let offset = pair.index_end;
        let Some(record) =
            append_live_segment(pair, segment, &self.live_wake, &self.options.metrics).await?
        else {
            // A failed download leaves no bytes. The next segment's timestamp
            // jump closes this run and the DVR fills the missing span.
            return Ok(());
        };
        run.records.push(RunRecordMeta {
            value: record,
            offset,
            len: pair.index_end - offset,
        });

        self.live.origin = origin_of(pdt, elapsed).or(self.live.origin);
        let (clock, start) = start_of(pdt, elapsed);
        self.live.edge = Some(LiveEdge {
            start_ms: start,
            end_ms: start.saturating_add(duration),
            clock,
        });
        Ok(())
    }

    /// The run being recorded, opened if there is none.
    async fn ensure_run(&mut self) -> Result<&mut RunData, DiskOutputError> {
        if self.current_run.is_none() {
            let number = self.next_run;
            self.next_run = number.saturating_add(1);
            let mut run = RunData::new(number, run_paths(&self.dir, number));
            run.open = Some(create_pair(&run.paths, self.options.broadcast_id).await?);
            debug!(run = number, "disk: opened live run");
            self.current_run = Some(run);
        }
        self.current_run
            .as_mut()
            .ok_or_else(|| DiskOutputError::Record("no run is open".into()))
    }

    /// Close the current run if it has media. An empty one may have just been
    /// opened for a new map, which is exactly what the next media needs.
    async fn split_run(&mut self) -> Result<(), DiskOutputError> {
        if self.current_run.as_ref().is_some_and(RunData::has_media) {
            self.close_current_run().await?;
        }
        Ok(())
    }

    async fn close_current_run(&mut self) -> Result<(), DiskOutputError> {
        let Some(mut run) = self.current_run.take() else {
            return Ok(());
        };
        if let Some(pair) = run.open.take() {
            pair.sync().await?;
        }
        // An empty run has nothing to record (the DVR supplies everything).
        if run.has_media() {
            debug!(
                run = run.number,
                records = run.records.len(),
                "disk: closed live run"
            );
            self.closed_runs.push_back(run);
        } else {
            run.paths.remove().await;
        }
        Ok(())
    }

    async fn drain_live(&mut self) -> Result<(), DiskOutputError> {
        self.phase.set_live(Live::Done);
        // The DVR is authoritative from the live edge on. Anything still queued
        // is content the DVR chunk we just wrote (and the chunks that follow)
        // already supplies, so it is dropped rather than becoming one more run.
        if let Some(rx) = &self.live_rx {
            while matches!(rx.as_sync().try_recv(), Ok(Some(_))) {}
        }
        self.live.open = false;
        // Drop the receiver so the scheduler removes the disk consumer instead
        // of queueing segments nobody reads (which would pin arena slots).
        self.live_rx = None;
        self.close_current_run().await?;
        info!("disk: DVR reached the live edge, live recorder handed off");
        Ok(())
    }

    async fn on_live_closed(&mut self) -> Result<(), DiskOutputError> {
        self.close_current_run().await?;
        // The broadcast ended before discovery did. In the DVR phase the recording
        // goes on until the playlist ends and every chunk has been written.
        if self.options.live && matches!(self.phase, Phase::Discovering) {
            self.promote().await?;
        }
        Ok(())
    }

    /// No DVR: the canonical is the live stream. What an earlier session recorded
    /// and every run so far go into it one after the other; there is no source for
    /// the time between them.
    async fn promote(&mut self) -> Result<(), DiskOutputError> {
        self.close_current_run().await?;
        let mut canonical = if let Some(prior) = self.prior.take() {
            self.last_live.clone_from(&prior.last_live);
            open_canonical(&self.dir, &prior).await?
        } else {
            create_pair(&canonical_paths(&self.dir), self.options.broadcast_id).await?
        };
        let runs = std::mem::take(&mut self.closed_runs);
        for run in &runs {
            // A run that starts with the live window a restart replayed begins
            // inside what is already there.
            let new = run.records.iter().position(|meta| {
                self.last_live.as_ref().is_none_or(|last| {
                    !is_recorded(last, meta.value.pdt(), meta.value.elapsed_ms.into())
                })
            });
            let Some((first, last)) =
                new.and_then(|new| Some((&run.records[new], run.records.last()?)))
            else {
                continue;
            };
            let (clock, start) = start_of(
                first.value.pdt().map(WallMs::new),
                BroadcastMs::new(first.value.elapsed_ms.into()),
            );
            write_discontinuities(
                &mut canonical,
                &mut self.live.discontinuities,
                start,
                clock,
                self.live.origin,
            )
            .await?;
            let plan = span(first, last);
            if let Some(init) = read_run_init(run, plan.source_segs_offset).await? {
                canonical.write_init(SOURCE_LIVE, init).await?;
            }
            let records = rebase_run_records(&mut canonical, run, &plan).await?;
            let source = File::open(&run.paths.segs).await?;
            copy_between(
                &source,
                plan.source_segs_offset,
                &mut canonical.segs,
                canonical.segs_end,
                plan.segs_len,
            )
            .await?;
            canonical
                .index
                .write_all_at(records, canonical.index_end)
                .await
                .0?;
            canonical.index_end += plan.record_len;
            canonical.segs_end += plan.segs_len;
            self.last_live = Some(last.value.clone());
        }
        canonical.sync().await?;
        for run in &runs {
            self.delete_run(run).await;
        }
        self.canonical = Some(canonical);
        self.phase = Phase::Promoted;
        info!("disk: promoted the live recording to the canonical file");
        Ok(())
    }

    async fn on_chunk_part(&mut self, view: SlotView) -> Result<(), DiskOutputError> {
        let Some(in_flight) = self.work.in_flight_mut() else {
            return Ok(());
        };
        let len = view.as_init().len() as u64;
        in_flight.hasher.update(view.as_init());
        let Some(canonical) = &mut self.canonical else {
            return Ok(());
        };
        canonical
            .segs
            .write_all_at(view, in_flight.dst_offset + in_flight.written)
            .await
            .0?;
        in_flight.written += len;
        Ok(())
    }

    async fn on_chunk_done(&mut self, outcome: FetchOutcome) -> Result<(), DiskOutputError> {
        let Some(mut in_flight) = self.work.take() else {
            return Ok(());
        };
        let Some(canonical) = &mut self.canonical else {
            return Ok(());
        };
        let clock = self.clock.unwrap_or(Clock::Elapsed);
        let chunk_time = chunk_time_of(&in_flight.chunk, clock, self.dvr_origin);
        let meta = in_flight.chunk.meta;

        if outcome == FetchOutcome::Failed || in_flight.written == 0 {
            // The bytes before the failure are not a chunk.
            canonical.segs.set_len(in_flight.dst_offset).await?;
            in_flight.failures += 1;
            if in_flight.failures < CHUNK_ATTEMPTS {
                debug!(
                    sequence = meta.sequence,
                    failures = in_flight.failures,
                    "disk: DVR chunk failed; fetching it again"
                );
                in_flight.written = 0;
                in_flight.hasher.reset();
                self.work.start(in_flight);
                spawn_timer(FETCH_RETRY, Event::RetryChunk, self.events_tx.clone());
                return Ok(());
            }
            self.notify_error(format!(
                "disk: DVR chunk {} failed; leaving a gap",
                meta.sequence
            ));
            // It was to supply the start of the run it crosses into. The run has
            // that itself.
            if let Some(parked) = self.phase.parked_mut() {
                parked.hole_start = chunk_time;
            }
        } else {
            write_discontinuities(
                canonical,
                &mut self.live.discontinuities,
                chunk_time,
                clock,
                self.live.origin,
            )
            .await?;
            let record = SegmentRecord::new(
                SOURCE_DVR,
                &meta,
                in_flight.dst_offset,
                u32::try_from(in_flight.written).unwrap_or(u32::MAX),
                in_flight.hasher.digest128(),
            );
            canonical.segs.sync_data().await?;
            canonical.write_record(&Record::Segment(record)).await?;
            canonical.segs_end = in_flight.dst_offset + in_flight.written;
            self.options.metrics.note_written(&meta, in_flight.written);
            debug!(
                sequence = meta.sequence,
                bytes = in_flight.written,
                "disk: wrote DVR chunk"
            );
        }
        self.dvr_next_start_ms = meta.end_ms().get();
        self.work.progress();
        Ok(())
    }

    /// Start (or restart) the copy that fills `run`'s hole.
    fn start_copy(&mut self, run: u32) {
        if let Some(canonical) = &self.canonical
            && let Some(job) = self.copies.iter_mut().find(|job| job.run == run)
        {
            let segs = canonical.segs.clone();
            job.task = Some(spawn_copy(job, segs, self.events_tx.clone()));
        }
    }

    async fn on_copy_done(
        &mut self,
        run: u32,
        error: Option<String>,
    ) -> Result<(), DiskOutputError> {
        let Some(position) = self.copies.iter().position(|job| job.run == run) else {
            return Ok(());
        };
        if let Some(error) = error {
            // The source pair and the pending marker are intact, so the copy can
            // be made again: a full disk or a locked file may pass.
            let job = &mut self.copies[position];
            job.failures += 1;
            let failures = job.failures;
            if failures >= COPY_ATTEMPTS {
                return Err(DiskOutputError::Io(std::io::Error::other(error)));
            }
            if failures == 1 {
                self.notify_error(format!(
                    "disk: run {run} copy failed: {error}; trying again"
                ));
            }
            spawn_timer(COPY_RETRY, Event::RetryCopy { run }, self.events_tx.clone());
            return Ok(());
        }
        let job = self.copies.remove(position);
        let Some(canonical) = &mut self.canonical else {
            return Ok(());
        };

        let index = &mut canonical.index;
        index
            .write_all_at(job.records, job.dst_index + u64::from(1 + RUN_BODY))
            .await
            .0?;
        canonical.segs.sync_data().await?;
        index
            .write_all_at(vec![1u8], job.dst_index + RUN_COMPLETE_OFFSET)
            .await
            .0?;
        index.sync_data().await?;

        if !self.options.keep_runs {
            job.paths.remove().await;
        }
        info!(run, bytes = job.segs_len, "disk: filled run hole");
        Ok(())
    }

    fn next_unprocessed_run(&self) -> Option<&RunData> {
        self.closed_runs.front().or(self.current_run.as_ref())
    }

    /// Drive the DVR: fetch the chunk the cursor points at, park when it reaches
    /// a run, and continue once that run's hole is reserved.
    async fn pump(&mut self) -> Result<(), DiskOutputError> {
        while self.phase.dvr() && !self.stop && self.work.in_flight().is_none() {
            let Some(timeline) = self.options.dvr.snapshot().filter(|_| !self.map_blocked) else {
                self.arm_stall();
                return Ok(());
            };
            self.ensure_clock(&timeline);

            // The cursor cannot pass a run until its hole is sized, and a hole
            // is only sized once the run closes.
            if let Some(number) = self.phase.parked().map(|parked| parked.run) {
                if self.run_is_open(number) {
                    if self.phase.live() == Live::Recording {
                        // The DVR reached the run that is still recording: this is
                        // the handoff point. The main loop drains and closes it.
                        self.phase.set_live(Live::Draining);
                    }
                    self.arm_stall();
                    return Ok(());
                }
                self.reserve_parked_hole(&timeline).await?;
                continue;
            }

            let run = self.next_unprocessed_run();
            if run.is_none() && !self.live.open {
                // The DVR owns the rest of the archive.
                self.phase.set_live(Live::Done);
            }
            let clock = self.clock.unwrap_or(Clock::Elapsed);
            let run = self
                .next_unprocessed_run()
                .and_then(|run| Some((run.number, run.first_time(clock, self.live.origin)?)));

            let Some(chunk) = self.next_chunk(&timeline) else {
                if !timeline.ended {
                    self.arm_stall();
                    return Ok(());
                }
                // Everything the DVR will ever have is written. A run that
                // outlasts it supplies the end of the broadcast.
                let Some((run, start)) = run.filter(|(run, _)| !self.run_is_open(*run)) else {
                    return Ok(());
                };
                self.phase.park(Parked {
                    run,
                    hole_start: timeline_end(&timeline, clock, self.dvr_origin).unwrap_or(start),
                    crossing: timeline.segments.last().cloned(),
                });
                continue;
            };

            // On resume the DVR continues from the last recorded chunk before a
            // new live run is considered.
            if self.resume.is_some() || (run.is_none() && self.phase.live() == Live::Done) {
                self.start_fetch(chunk, None).await?;
                continue;
            }
            let Some((run, run_start)) = run else {
                // No live segment yet: wait for the live start before prefilling.
                self.arm_stall();
                return Ok(());
            };
            let chunk_start = chunk_time_of(&chunk, clock, self.dvr_origin);
            let chunk_end = chunk_start.saturating_add(chunk.meta.duration_ms);
            if chunk_end <= run_start {
                // Pre-fill or the ad gap before the run: the whole chunk is
                // content the live path never had.
                self.start_fetch(chunk, None).await?;
            } else if chunk_start <= run_start {
                // This chunk crosses the run's start. Write it whole; the run's
                // leading records are trimmed and supplied by it.
                let parked = Parked {
                    run,
                    hole_start: chunk_end,
                    crossing: Some(chunk.clone()),
                };
                self.start_fetch(chunk, Some(parked)).await?;
            } else {
                // The DVR starts after the run (retention window, or a gap): the
                // first available chunk is the hole's start.
                self.phase.park(Parked {
                    run,
                    hole_start: chunk_start,
                    crossing: Some(chunk),
                });
            }
        }
        Ok(())
    }

    /// The parked run has closed: reserve its hole and let the DVR move on.
    async fn reserve_parked_hole(&mut self, timeline: &DvrTimeline) -> Result<(), DiskOutputError> {
        let Some(parked) = self.phase.unpark() else {
            return Ok(());
        };
        let Some(run) = self.take_run(parked.run) else {
            debug!(run = parked.run, "disk: parked run is gone");
            return Ok(());
        };
        self.process_hole(run, &parked, timeline).await
    }

    fn arm_stall(&mut self) {
        if !self.options.dvr.is_found() {
            return;
        }
        if let Some(generation) = self.work.arm() {
            spawn_timer(
                DVR_STALL,
                Event::DvrStall(generation),
                self.events_tx.clone(),
            );
        }
    }

    fn next_chunk(&self, timeline: &DvrTimeline) -> Option<DvrChunk> {
        if let Some(resume) = self.resume {
            // Match by absolute time on resume, which survives re-chunking.
            let clock = resume.clock.or(self.clock).unwrap_or(Clock::Elapsed);
            return timeline
                .segments
                .iter()
                .find(|chunk| {
                    chunk_time_of(chunk, clock, self.dvr_origin).saturating_add(SEAM_MS)
                        >= resume.at
                })
                .cloned();
        }
        let index = timeline.segments.partition_point(|chunk| {
            chunk.meta.start_ms.get().saturating_add(SEAM_MS) < self.dvr_next_start_ms
        });
        timeline.segments.get(index).cloned()
    }

    /// Fetch `chunk` into the canonical, holding the cursor at `parked`'s run if it
    /// crosses into one. A map that cannot be fetched leaves everything as it was
    /// until the retry.
    async fn start_fetch(
        &mut self,
        chunk: DvrChunk,
        parked: Option<Parked>,
    ) -> Result<(), DiskOutputError> {
        if !self.ensure_map(&chunk).await? {
            self.map_blocked = true;
            spawn_timer(FETCH_RETRY, Event::RetryMap, self.events_tx.clone());
            return Ok(());
        }
        let Some(canonical) = &self.canonical else {
            return Ok(());
        };
        // The resume cursor applies once.
        if let Some(resume) = self.resume.take() {
            self.clock = resume.clock.or(self.clock);
        }
        if let Some(parked) = parked {
            self.phase.park(parked);
        }
        self.work.start(InFlightChunk {
            chunk,
            dst_offset: canonical.segs_end,
            written: 0,
            hasher: Xxh3::new(),
            failures: 0,
        });
        self.fetch_in_flight();
        Ok(())
    }

    fn fetch_in_flight(&self) {
        if let Some(in_flight) = self.work.in_flight() {
            spawn_fetch(
                in_flight.chunk.clone(),
                Rc::clone(&self.dvr_arena),
                Rc::clone(&self.dvr_wakes),
                self.downloaders.clone(),
                self.events_tx.clone(),
            );
        }
    }

    /// Make the chunk's `EXT-X-MAP` the active map, inserting it only when its
    /// hash differs. This runs before `dst_offset` is taken, so the chunk (and
    /// everything after it) is naturally shifted by the init size. `false` when the
    /// map could not be fetched.
    async fn ensure_map(&mut self, chunk: &DvrChunk) -> Result<bool, DiskOutputError> {
        let Some(map) = &chunk.map else {
            return Ok(true);
        };
        let key = (map.uri.clone(), map.byterange);
        if !self.map_cache.contains_key(&key) {
            match fetch_map(&self.options.client, map).await {
                Ok(bytes) => {
                    self.map_cache.insert(key.clone(), bytes);
                }
                Err(error) => {
                    warn!(%error, "disk: DVR map fetch failed; trying again");
                    return Ok(false);
                }
            }
        }
        if let Some(canonical) = &mut self.canonical
            && let Some(bytes) = self.map_cache.get(&key)
        {
            canonical.write_init(SOURCE_DVR, bytes.clone()).await?;
        }
        Ok(true)
    }

    fn ensure_clock(&mut self, timeline: &DvrTimeline) {
        if self.clock.is_some() {
            return;
        }
        let dvr_origin = (0..timeline.segments.len()).find_map(|index| timeline.origin_ms(index));
        if let Some(clock) = self.resume.and_then(|resume| resume.clock) {
            self.clock = Some(clock);
            self.dvr_origin = dvr_origin;
            return;
        }
        let live_has_pdt = self
            .next_unprocessed_run()
            .and_then(|run| run.records.first())
            .is_some_and(|meta| meta.value.pdt().is_some());
        if dvr_origin.is_none() || !live_has_pdt {
            if self.next_unprocessed_run().is_none() {
                return;
            }
            self.clock = Some(Clock::Elapsed);
        } else {
            self.clock = Some(Clock::Pdt);
        }
        self.dvr_origin = dvr_origin;
    }

    /// Size the parked run's hole, reserve it and start the copy: the run's
    /// uncovered middle goes into the canonical in front of the DVR's next
    /// chunk, and its edges are trimmed because the DVR wrote those chunks whole.
    async fn process_hole(
        &mut self,
        run: RunData,
        parked: &Parked,
        timeline: &DvrTimeline,
    ) -> Result<(), DiskOutputError> {
        let clock = self.clock.unwrap_or(Clock::Elapsed);
        let Some(run_end) = run.last_end(clock, self.live.origin) else {
            self.abandon_run(run, parked.hole_start, parked.hole_start)
                .await?;
            self.advance_past(timeline, parked.hole_start, clock);
            return Ok(());
        };
        let end = hole_end(timeline, run_end, clock, self.dvr_origin).unwrap_or(parked.hole_start);
        let hole_end = end.max(parked.hole_start);
        let plan = plan_hole(
            &run.records,
            parked.hole_start,
            hole_end,
            clock,
            self.live.origin,
        );

        if self.origin_mismatch(&run, parked, timeline, clock, hole_end) {
            self.notify_error(format!(
                "disk: DVR/live alignment mismatch around run {}; leaving a zero-filled hole",
                run.number
            ));
            // The hole's media is in no file now.
            for record in run.records.iter().map(|meta| &meta.value) {
                let at = record_time(record, clock, self.live.origin);
                if (parked.hole_start..hole_end).contains(&at) {
                    let start = u64::from(record.elapsed_ms);
                    let end = start + record_duration(record);
                    self.options.metrics.saved.borrow_mut().remove(start, end);
                }
            }
            self.abandon_run(run, parked.hole_start, hole_end).await?;
            self.advance_past(timeline, hole_end, clock);
            return Ok(());
        }

        if plan.segs_len == 0 {
            // The run lies entirely inside a DVR chunk; no copy is needed.
            self.write_zero_filled_marker(&run, &plan).await?;
            self.delete_run(&run).await;
            self.advance_past(timeline, hole_end, clock);
            return Ok(());
        }

        let init = read_run_init(&run, plan.source_segs_offset).await?;
        let Some(canonical) = &mut self.canonical else {
            return Ok(());
        };
        // A discontinuity closes a run, so any mark up to here precedes this one.
        write_discontinuities(
            canonical,
            &mut self.live.discontinuities,
            parked.hole_start,
            clock,
            self.live.origin,
        )
        .await?;
        // The live map belongs before the live media, so it is inserted before
        // the Run marker (and therefore before the DVR resumes).
        if let Some(init) = init {
            canonical.write_init(SOURCE_LIVE, init).await?;
        }

        // Read before reserving the hole, so a failure here cannot leave a
        // half-reserved index.
        let records = rebase_run_records(canonical, &run, &plan).await?;
        let job = CopyJob {
            run: run.number,
            paths: run.paths,
            source_segs: plan.source_segs_offset,
            dst_segs: canonical.segs_end,
            segs_len: plan.segs_len,
            dst_index: canonical.index_end,
            records,
            failures: 0,
            task: None,
        };
        canonical
            .write_record(&Record::Run(RunRecord {
                run: job.run,
                dst_segs_offset: job.dst_segs,
                segs_len: plan.segs_len,
                source_segs_offset: plan.source_segs_offset,
                source_index_offset: plan.source_index_offset,
                record_len: u32::try_from(plan.record_len).unwrap_or(u32::MAX),
                complete: 0,
            }))
            .await?;
        canonical.index_end += plan.record_len;
        canonical.segs_end += plan.segs_len;
        // The marker must be durable before the DVR writes anything past it.
        canonical.index.sync_data().await?;
        info!(
            run = job.run,
            segs_len = plan.segs_len,
            "disk: reserved run hole"
        );
        let number = job.run;
        self.copies.push(job);
        self.start_copy(number);
        self.advance_past(timeline, hole_end, clock);
        Ok(())
    }

    async fn abandon_run(
        &mut self,
        run: RunData,
        hole_start: u64,
        hole_end: u64,
    ) -> Result<(), DiskOutputError> {
        let clock = self.clock.unwrap_or(Clock::Elapsed);
        let plan = plan_hole(&run.records, hole_start, hole_end, clock, self.live.origin);
        self.write_zero_filled_marker(&run, &plan).await?;
        self.delete_run(&run).await;
        Ok(())
    }

    /// Reserve a complete `Run` marker whose bytes are never written, so the
    /// span stays zero-filled: the run was covered by a DVR chunk, or its hole
    /// was abandoned. Either way it is final, not pending.
    async fn write_zero_filled_marker(
        &mut self,
        run: &RunData,
        plan: &HolePlan,
    ) -> Result<(), DiskOutputError> {
        let Some(canonical) = &mut self.canonical else {
            return Ok(());
        };
        let marker = Record::Run(RunRecord {
            run: run.number,
            dst_segs_offset: canonical.segs_end,
            segs_len: plan.segs_len,
            source_segs_offset: plan.source_segs_offset,
            source_index_offset: plan.source_index_offset,
            record_len: 0,
            complete: 1,
        });
        canonical.write_record(&marker).await?;
        canonical.segs_end += plan.segs_len;
        canonical.index.sync_data().await?;
        Ok(())
    }

    fn origin_mismatch(
        &self,
        run: &RunData,
        parked: &Parked,
        timeline: &DvrTimeline,
        clock: Clock,
        hole_end_time: u64,
    ) -> bool {
        if clock != Clock::Pdt {
            return false;
        }
        let Some(live) = run.origin() else {
            return false;
        };
        let Some(start_dvr) = parked
            .crossing
            .as_ref()
            .and_then(|chunk| origin_of(chunk.meta.pdt_ms, chunk.meta.start_ms))
        else {
            return false;
        };
        if (live - start_dvr).abs() > ORIGIN_TOLERANCE_MS {
            return true;
        }
        let end_chunk = timeline
            .segments
            .iter()
            .rev()
            .find(|chunk| chunk_time_of(chunk, clock, self.dvr_origin) <= hole_end_time);
        end_chunk
            .and_then(|chunk| origin_of(chunk.meta.pdt_ms, chunk.meta.start_ms))
            .is_some_and(|end_dvr| (live - end_dvr).abs() > ORIGIN_TOLERANCE_MS)
    }

    fn advance_past(&mut self, timeline: &DvrTimeline, time: u64, clock: Clock) {
        if let Some(index) = timeline
            .segments
            .iter()
            .position(|chunk| chunk_time_of(chunk, clock, self.dvr_origin) >= time)
        {
            self.dvr_next_start_ms = timeline.segments[index].meta.start_ms.get();
        } else {
            self.dvr_next_start_ms = timeline.end_ms;
        }
    }

    fn run_is_open(&self, run: u32) -> bool {
        self.current_run
            .as_ref()
            .is_some_and(|candidate| candidate.number == run)
    }

    fn take_run(&mut self, run: u32) -> Option<RunData> {
        if let Some(index) = self
            .closed_runs
            .iter()
            .position(|candidate| candidate.number == run)
        {
            return self.closed_runs.remove(index);
        }
        None
    }

    async fn delete_run(&self, run: &RunData) {
        if !self.options.keep_runs {
            run.paths.remove().await;
        }
    }

    fn timeline_done(&self, timeline: &DvrTimeline) -> bool {
        timeline.ended && self.next_chunk(timeline).is_none()
    }

    fn check_done(&mut self) {
        if self.stop || self.finished {
            return;
        }
        if self.phase.promoted() {
            if !self.live.open {
                self.finished = true;
            }
            return;
        }
        if !self.phase.dvr() {
            return;
        }
        if !self.live.open
            && self.phase.live() != Live::Draining
            && self.phase.parked().is_none()
            && self.work.in_flight().is_none()
            && self.copies.is_empty()
            && self.closed_runs.is_empty()
            && self.current_run.is_none()
            && self
                .options
                .dvr
                .snapshot()
                .is_some_and(|timeline| self.timeline_done(&timeline))
        {
            self.finished = true;
        }
    }

    /// Leave everything recorded so far on disk, in a state a resume can use.
    async fn close_files(&mut self) -> Result<(), DiskOutputError> {
        if matches!(self.phase, Phase::Discovering) {
            return self.promote().await;
        }
        self.close_current_run().await?;
        if let Some(canonical) = &self.canonical {
            canonical.sync().await?;
        }
        Ok(())
    }
}

/// The clock a live segment is timed in, and its start.
fn start_of(pdt: Option<WallMs>, elapsed: BroadcastMs) -> (Clock, u64) {
    pdt.map_or_else(
        || (Clock::Elapsed, elapsed.get()),
        |pdt| (Clock::Pdt, pdt.get()),
    )
}

enum Incoming {
    Live(Result<SegmentMessage, kanal::ReceiveError>),
    Event(Event),
}

/// The recording's events as one stream, so a single receive stays armed for
/// the whole recording. kanal hands a value straight to a waiting receive:
/// dropping that receive because a live message won would drop the event too.
fn event_stream(events: AsyncReceiver<Event>) -> LocalBoxStream<'static, Event> {
    stream::unfold(events, |events| async move {
        let event = events.recv().await.ok()?;
        Some((event, events))
    })
    .boxed_local()
}

/// Whatever happened next: a live message while there is a live source,
/// otherwise a disk event. `None` is the events channel closing, which ends the
/// recording.
///
/// Live is polled first, so only an event can be ready and lose; it stays in
/// the stream for the next call.
async fn next_incoming(
    live: Option<&AsyncReceiver<SegmentMessage>>,
    events: &mut LocalBoxStream<'static, Event>,
) -> Option<Incoming> {
    let Some(live) = live else {
        return events.next().await.map(Incoming::Event);
    };
    let live = live.recv();
    pin_mut!(live);
    match select(live, events.next()).await {
        Either::Left((message, _)) => Some(Incoming::Live(message)),
        Either::Right((event, _)) => event.map(Incoming::Event),
    }
}
