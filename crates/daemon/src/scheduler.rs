use std::cell::Cell;
use std::cell::RefCell;
use std::future::poll_fn;
use std::rc::Rc;
use std::task::Poll;
use std::time::Duration;
use std::time::Instant;

use eros::IntoUnion;
use eros::ReshapeUnion;
use futures_util::future::Either;
use futures_util::future::select;
use futures_util::pin_mut;
use kanal::AsyncSender;
use kanal::Receiver;
use kanal::Sender;
use thiserror::Error;
use tracing::debug;
use tracing::debug_span;
use tracing::info;
use tracing::warn;

use crate::arena::ArenaSet;
use crate::constants::EDGE_KEPT_MS;
use crate::constants::MAX_MANIFEST;
use crate::downloader::FetchRequest;
use crate::http::Client;
use crate::http::StatusCode;
use crate::media::BroadcastMs;
use crate::media::SegmentMeta;
use crate::metrics::StreamMetrics;
use crate::playlist::Event;
use crate::playlist::ManifestParseError;
use crate::playlist::Playlist;
use crate::segment_data::Refetch;
use crate::segment_data::SegmentData;
use crate::spool::ArenaFull;
use crate::spool::ConsumerWake;
use crate::spool::Reader;
use crate::spool::Spool;
use crate::spool::WakeSet;
use crate::utils::RetainUnordered;

struct PrefetchSegment {
    url: Rc<str>,
    segment: LiveSegment,
}

#[derive(Debug)]
pub struct ConsumerRegistration {
    pub tx: Sender<SegmentMessage>,
    /// Replay the current window before live segments. The disk output wants
    /// this; a live viewer does not (it would start ~30 s behind and never
    /// catch up at the 1x pacer).
    pub backlog: bool,
    pub overflow: Overflow,
}

/// What happens to a consumer whose bounded queue is full.
#[derive(Debug)]
pub enum Overflow {
    /// It misses the message. A live viewer keeps only the newest live segment
    /// and replays the live window at a DVR handover, so losing a message during
    /// a download stall must not kill the lane.
    Skip,
    /// It is dropped, because its copy would have a hole. What is queued is
    /// still delivered; the flag is set first, so the consumer can tell this end
    /// of the channel from the broadcast's.
    Disconnect(Rc<Cell<bool>>),
}

impl ConsumerRegistration {
    /// Queue one message. `false` unregisters the consumer, and dropping it is
    /// what ends its channel.
    fn send(&self, message: SegmentMessage, reason: &'static str) -> bool {
        match self.tx.try_send(message) {
            Ok(true) => true,
            Ok(false) => match &self.overflow {
                Overflow::Skip => {
                    debug!(reason, "dropping message: consumer lagging");
                    true
                }
                Overflow::Disconnect(lagged) => {
                    warn!(reason, "dropping consumer: lagging behind");
                    lagged.set(true);
                    false
                }
            },
            Err(error) => {
                debug!(%error, reason, "dropping consumer: channel closed");
                false
            }
        }
    }
}

#[derive(Clone, Debug)]
pub struct LiveSegment {
    pub meta: SegmentMeta,
    pub data: SegmentData,
    /// An `#EXT-X-DISCONTINUITY` precedes it: its timestamps start a new clock.
    /// It rides on the segment rather than being its own message, so a consumer
    /// that skips, replays or prefetches still sees it exactly where it applies.
    pub discontinuity: bool,
}

#[derive(Debug)]
pub enum SegmentMessage {
    Segment(LiveSegment),
    Prefetch(LiveSegment),
    /// The scheduler started over: sequences may rewind and the window is sent
    /// again. A discontinuity in the playlist is [`LiveSegment::discontinuity`].
    Discontinuity,
    /// An ad filler the live playlist never downloads. It consumes sequence
    /// numbers and time; the recorder splits its run here so the DVR can fill
    /// the span with the content the live path skipped.
    Ad,
    /// The stream's `#EXT-X-MAP` segment, which every consumer must see before
    /// media. The disk output records it; the media lane reads its codec
    /// configuration.
    Init {
        reader: Reader,
    },
}

impl From<LiveSegment> for SegmentMessage {
    fn from(value: LiveSegment) -> Self {
        Self::Segment(value)
    }
}

#[derive(Error, Debug)]
#[error("manifest ended")]
struct Offline;

#[derive(Error, Debug)]
#[error("manifest is not valid utf-8")]
struct Utf8;

#[derive(Error, Debug)]
#[error("manifest returned {0}")]
struct Status(StatusCode);

impl Status {
    /// The edge says there is no such playlist, which is also how it answers
    /// once a broadcast is over.
    fn gone(&self) -> bool {
        matches!(
            self.0,
            StatusCode::FORBIDDEN | StatusCode::NOT_FOUND | StatusCode::GONE
        )
    }
}

/// The daemon dropped the stream: the registration channel has no senders left,
/// so there can never be another consumer.
#[derive(Error, Debug)]
#[error("stream stopped")]
struct Stopped;

/// The open sum of everything the scheduler loop can fail with. Each function
/// below lists only the subset it can actually produce.
type SchedulerErrors = (
    crate::http::Error,
    ManifestParseError,
    ArenaFull,
    kanal::SendError,
    Utf8,
    Offline,
    Status,
    Stopped,
);

/// Resolves when a consumer registers, re-checking the channel after parking so
/// a registration that races with the park is not missed.
///
/// `None` means the registration channel is closed and empty: the daemon dropped
/// the stream because its last viewer left. That has to be observable: a task
/// waiting for a consumer that can never arrive would hold its spools forever.
async fn next_reader(
    receive: Receiver<ConsumerRegistration>,
    wake: Rc<ConsumerWake>,
) -> Option<ConsumerRegistration> {
    poll_fn(move |context| {
        match receive.try_recv() {
            Ok(Some(reader)) => return Poll::Ready(Some(reader)),
            Ok(None) => {}
            Err(_) => return Poll::Ready(None),
        }
        wake.park(context);
        // The channel is the latch: a registration that landed between the
        // check above and the park is still in the queue, so checking it again
        // is what closes the race. The waker only saves the poll interval.
        match receive.try_recv() {
            Ok(Some(reader)) => Poll::Ready(Some(reader)),
            Ok(None) => Poll::Pending,
            Err(_) => Poll::Ready(None),
        }
    })
    .await
}

/// The live playlist window and its cursor.
///
/// `segment_tail` is the sequence after the newest live item and
/// `prefetch_tail` after the newest prefetch. Every method that moves one keeps
/// `prefetch_tail >= segment_tail`; nothing outside this type writes them.
#[derive(Default)]
struct PlaylistWindow {
    segments: Vec<LiveSegment>,
    init: Option<(String, Reader)>,
    segment_tail: u64,
    prefetch_tail: u64,
}

impl PlaylistWindow {
    fn reset(&mut self) {
        *self = Self::default();
    }

    /// Nobody is reading: drop the spools (they pin arena slots). The cursor is
    /// kept, so what was already dispatched is not fetched again.
    fn park(&mut self) {
        self.segments.clear();
        self.init = None;
    }

    fn retain_from(&mut self, front: u64) {
        self.segments
            .retain(|segment| segment.meta.sequence >= front);
    }

    /// Lets go of the bytes that a viewer at the live edge has passed.
    fn let_go(&self) {
        let Some(newest) = self.segments.last() else {
            return;
        };
        let edge = newest.meta.end_ms().get();
        for segment in &self.segments {
            if segment.meta.end_ms().get() + EDGE_KEPT_MS > edge {
                break;
            }
            segment.data.grow_old();
        }
    }

    /// Record a dispatched live segment, moving the cursor past it.
    fn live(&mut self, segment: LiveSegment) {
        self.segment_tail = segment.meta.sequence + 1;
        self.prefetch_tail = self.prefetch_tail.max(self.segment_tail);
        self.segments.push(segment);
    }

    const fn prefetched(&mut self, sequence: u64) {
        self.prefetch_tail = sequence + 1;
    }

    const fn wants_live(&self, sequence: u64) -> bool {
        sequence >= self.segment_tail
    }

    const fn wants_prefetch(&self, sequence: u64) -> bool {
        sequence >= self.prefetch_tail
    }

    fn apply_init(&mut self, uri: String, reader: Reader) {
        self.init = Some((uri, reader));
    }

    /// Copy the window into the mirrors other tasks read.
    fn publish(&self, live: &RefCell<Vec<LiveSegment>>, init: &RefCell<Option<Reader>>) {
        (*live.borrow_mut()).clone_from(&self.segments);
        *init.borrow_mut() = self.init.as_ref().map(|(_, reader)| reader.clone());
    }
}

/// Why a scheduler returned.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Exit {
    /// The playlist ended: the broadcast is over.
    Ended,
    /// The pipeline was dropped.
    Stopped,
}

pub struct StreamScheduler {
    client: Rc<Client>,
    arena: Rc<ArenaSet>,
    wakes: Rc<WakeSet>,
    stream_url: Box<str>,
    downloaders: AsyncSender<FetchRequest>,
    /// Gets back the segments whose bytes were let go.
    refetch: Rc<Refetch>,
    receive: Receiver<ConsumerRegistration>,
    reader_wake: Rc<ConsumerWake>,

    /// The live playlist window and its cursor.
    window: PlaylistWindow,
    prefetches: Vec<PrefetchSegment>,

    /// The current `EXT-X-MAP` reader, shared with the runtime so a seek can
    /// build an fMP4 demuxer without waiting for a consumer message.
    init_window: Rc<RefCell<Option<Reader>>>,

    /// Snapshot of `segments` for the media lane. When playback reaches the
    /// end of the DVR playlist, the segments between there and the live edge
    /// are still in the live window; replaying them bridges the DVR lag
    /// instead of jumping to the newest live segment.
    live_window: Rc<RefCell<Vec<LiveSegment>>>,

    readers: Vec<ConsumerRegistration>,

    /// Set until the first successful reload after creation/reset: on that
    /// reload the playlist lists the whole retained window, and a live
    /// viewer (a lane that did not ask for backlog) must get only its
    /// newest segment, not start ~30 s behind.
    priming: bool,
    last_segment_dur: Duration,
    metrics: Option<Rc<StreamMetrics>>,
}

impl StreamScheduler {
    pub fn new(
        client: Rc<Client>,
        arena: Rc<ArenaSet>,
        wakes: Rc<WakeSet>,
        stream_url: Box<str>,
        downloaders: AsyncSender<FetchRequest>,
        receive: Receiver<ConsumerRegistration>,
        reader_wake: Rc<ConsumerWake>,
    ) -> Self {
        let refetch = Refetch::new(Rc::clone(&arena), Rc::clone(&wakes), downloaders.clone());
        Self {
            client,
            arena,
            wakes,
            stream_url,
            downloaders,
            refetch: Rc::new(refetch),
            receive,
            reader_wake,

            window: PlaylistWindow::default(),
            prefetches: Vec::new(),

            init_window: Rc::new(RefCell::new(None)),

            live_window: Rc::new(RefCell::new(Vec::new())),

            readers: Vec::new(),

            priming: true,
            last_segment_dur: Duration::from_secs(5),
            metrics: None,
        }
    }

    /// Share the scheduler's live playlist window with another consumer (the
    /// media lane, which bridges the DVR lag at a seek handover).
    #[must_use]
    pub fn with_live_window(mut self, live_window: Rc<RefCell<Vec<LiveSegment>>>) -> Self {
        self.live_window = live_window;
        self
    }

    /// Share the current `EXT-X-MAP` reader with the runtime, so a seek that
    /// lands in an fMP4 segment can demux it without being a consumer.
    #[must_use]
    pub fn with_init_window(mut self, init_window: Rc<RefCell<Option<Reader>>>) -> Self {
        self.init_window = init_window;
        self
    }

    /// Attach the pipeline's counters and segment ring.
    #[must_use]
    pub fn with_metrics(mut self, metrics: Rc<StreamMetrics>) -> Self {
        self.metrics = Some(metrics);
        self
    }

    pub async fn main(mut self) -> Exit {
        use crate::constants::PLAYLIST_GONE_AFTER;
        use crate::constants::SCHEDULER_BACKOFF_MAX as MAX_BACKOFF;
        use crate::constants::SCHEDULER_BACKOFF_MIN as MIN_BACKOFF;

        info!("{}", self.stream_url);

        let mut backoff = MIN_BACKOFF;
        // When the playlist started answering that it does not exist.
        let mut gone_since: Option<Instant> = None;
        loop {
            match self.mainloop().await {
                Ok(()) => {
                    backoff = MIN_BACKOFF;
                    gone_since = None;
                }
                Err(error) => {
                    if let Some(metrics) = &self.metrics {
                        metrics.set_error(Some(error.to_string()));
                    }
                    if error.is_inner::<Offline>() {
                        info!("stream ended");
                        return Exit::Ended;
                    }
                    if error.is_inner::<Stopped>() {
                        info!("stream stopped: no consumers left");
                        return Exit::Stopped;
                    }

                    if error
                        .downcast_inner_ref::<Status>()
                        .is_some_and(Status::gone)
                    {
                        let since = *gone_since.get_or_insert_with(Instant::now);
                        if since.elapsed() >= PLAYLIST_GONE_AFTER {
                            info!(%error, "stream ended without an end tag");
                            return Exit::Ended;
                        }
                    } else {
                        gone_since = None;
                    }

                    // A playlist that did not arrive, or did not parse, applied
                    // nothing: the window is intact, and resetting would fetch
                    // and hand out segments every consumer already has. Only a
                    // failure while dispatching leaves it half-updated.
                    if error.is_inner::<ArenaFull>() || error.is_inner::<kanal::SendError>() {
                        warn!(%error, ?backoff, "scheduler reset");
                        self.reset();
                    } else {
                        warn!(%error, ?backoff, "manifest fetch failed, retrying");
                    }

                    compio::time::sleep(backoff).await;
                    backoff = (backoff * 2).min(MAX_BACKOFF);
                }
            }
        }
    }

    fn reset(&mut self) {
        // Sequences rewind, but consumers filter on a monotonically increasing
        // sequence, so they have to drop that filter first. Without this a
        // connected client silently drops every segment emitted after a reset.
        self.readers.retain_unordered(|reader| {
            reader.send(SegmentMessage::Discontinuity, "scheduler reset")
        });
        self.window.reset();
        self.last_segment_dur = Duration::from_secs(5);
        self.init_window.borrow_mut().take();
        self.prefetches.clear();
        self.live_window.borrow_mut().clear();
        self.priming = true;
    }

    /// Adopt every queued registration. `false` means the channel is closed and
    /// empty: the stream was dropped.
    fn handle_new_readers(&mut self) -> bool {
        loop {
            match self.receive.try_recv() {
                Ok(Some(registration)) => self.adopt(registration),
                Ok(None) => return true,
                Err(_) => return false,
            }
        }
    }

    /// Register one new consumer: hand it the init segment and (optionally) the
    /// tail of the window, or drop it when its bounded queue cannot take them.
    fn adopt(&mut self, consumer: ConsumerRegistration) {
        const BACKLOG: usize = crate::constants::MAX_CONSUMER_LAG - 2;

        debug!(?consumer, "new consumer");
        if let Some(init) = &self.window.init
            && !consumer.send(
                SegmentMessage::Init {
                    reader: init.1.clone(),
                },
                "new reader init",
            )
        {
            return;
        }

        if consumer.backlog {
            // A late joiner gets the newest part of the window, not all of it:
            // the whole backlog has to fit in the bounded queue alongside live
            // segments, or every new client would be dropped immediately.
            let skip = self.window.segments.len().saturating_sub(BACKLOG);
            for segment in self.window.segments.iter().skip(skip) {
                if !consumer.send(segment.clone().into(), "new reader backlog") {
                    return;
                }
            }
        } else if let Some(newest) = self.window.segments.last() {
            // A live viewer joins at the edge now, not at the next listing: the
            // newest segment has the clock, and what follows it is on its way.
            if !consumer.send(newest.clone().into(), "new viewer segment") {
                return;
            }
            self.prefetches
                .sort_unstable_by_key(|prefetch| prefetch.segment.meta.sequence);
            for prefetch in &self.prefetches {
                let message = SegmentMessage::Prefetch(prefetch.segment.clone());
                if prefetch.segment.meta.sequence > newest.meta.sequence
                    && !consumer.send(message, "new viewer prefetch")
                {
                    return;
                }
            }
        }

        self.readers.push(consumer);
    }

    /// Polls nothing and fetches nothing while no consumer is registered.
    ///
    /// A parked scheduler also drops its window: those spools pin arena slots,
    /// and nobody is going to read them. The registration channel stays open, so
    /// the next viewer (or the disk re-attaching) resumes it in place.
    async fn park_if_idle(&mut self) -> bool {
        if !self.readers.is_empty() {
            return true;
        }
        debug!("no consumers, parking");
        self.window.park();
        self.prefetches.clear();
        self.init_window.borrow_mut().take();
        self.live_window.borrow_mut().clear();
        self.priming = true;
        loop {
            match next_reader(self.receive.clone(), Rc::clone(&self.reader_wake)).await {
                Some(registration) => {
                    self.adopt(registration);
                    if !self.readers.is_empty() {
                        return true;
                    }
                }
                None => return false,
            }
        }
    }

    async fn mainloop(&mut self) -> eros::Result<(), SchedulerErrors> {
        use crate::constants::EDGE_CATCHUP_POLL as CATCHUP_POLL;
        use crate::constants::EDGE_POLL_MAX as MAX_EDGE_POLL;
        use crate::constants::EDGE_POLL_MIN as MIN_EDGE_POLL;

        let start = Instant::now();

        // Consumers first: a playlist that ends on this very fetch would
        // otherwise dispatch its whole window to nobody, and the consumer (a
        // recorder starting against a broadcast that just ended) would never
        // see a segment at all.
        if !self.handle_new_readers() {
            return Err(Stopped).union();
        }
        if !self.park_if_idle().await {
            return Err(Stopped).union();
        }

        let new_segments = self.reload().await?;

        self.prefetches
            .retain_unordered(|p| p.segment.meta.sequence >= self.window.segment_tail);

        let sleep_dur = if new_segments == 0 {
            (self.last_segment_dur / 4).clamp(MIN_EDGE_POLL, MAX_EDGE_POLL)
        } else {
            CATCHUP_POLL
        };
        if let Some(sleep_time) = sleep_dur.checked_sub(start.elapsed())
            && !self.idle(sleep_time).await
        {
            return Err(Stopped).union();
        }

        Ok(())
    }

    /// Sleep out the poll interval, waking early whenever a consumer connects.
    /// Returns `false` when the registration channel closed (stream dropped).
    async fn idle(&mut self, sleep_time: Duration) -> bool {
        let deadline = Instant::now() + sleep_time;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return true;
            }

            let sleep = compio::time::sleep(remaining);
            let wait = next_reader(self.receive.clone(), Rc::clone(&self.reader_wake));
            pin_mut!(sleep, wait);

            match select(sleep, wait).await {
                Either::Left(((), _)) => return true,
                Either::Right((None, _)) => return false,
                Either::Right((Some(reader), _)) => {
                    self.adopt(reader);
                    if !self.handle_new_readers() {
                        return false;
                    }
                }
            }
        }
    }

    async fn dispatch_main(
        &mut self,
        url: &str,
        meta: SegmentMeta,
        discontinuity: bool,
        send_to_live: bool,
    ) -> eros::Result<(), (ArenaFull, kanal::SendError)> {
        let expected_sequence = meta.sequence;
        let duration_ms = meta.duration_ms;
        let prefetch = self
            .prefetches
            .iter()
            .position(|s| s.segment.meta.sequence == expected_sequence && s.url.as_ref() == url)
            .map(|idx| self.prefetches.swap_remove(idx))
            // A failed prefetch holds nothing, or half of it: fetch it again.
            .filter(|prefetch| !prefetch.segment.data.is_failed());

        debug!(
            sequence = expected_sequence,
            prefetched = prefetch.is_some(),
            "segment dispatched"
        );

        let duration = Duration::from_millis(duration_ms);
        let span = debug_span!(
            "main segment",
            sequence_id = expected_sequence,
            was_prefetched = prefetch.is_some(),
            duration = duration.as_secs_f64(),
        );

        let url = Rc::<str>::from(url);
        let (data, writer) = if let Some(prefetch) = prefetch {
            (prefetch.segment.data, None)
        } else if send_to_live {
            let (writer, reader) = Spool::open(&self.arena, &self.wakes).union()?;
            let data = SegmentData::new(Some(reader), Rc::clone(&url), &self.refetch);
            (data, Some(writer))
        } else {
            // What the playlist listed before this pipeline started is fetched
            // once somebody reads it.
            let data = SegmentData::new(None, Rc::clone(&url), &self.refetch);
            (data, None)
        };
        let segment = LiveSegment {
            meta,
            data,
            discontinuity,
        };
        self.window.live(segment.clone());

        if let Some(writer) = writer {
            self.downloaders
                .send(FetchRequest {
                    url,
                    map: None,
                    writer,
                    span: span.clone(),
                    done: None,
                })
                .await
                .union()?;
        }

        self.readers.retain_unordered(|reader| {
            if reader.backlog || send_to_live {
                reader.send(segment.clone().into(), "segment")
            } else {
                true
            }
        });

        self.last_segment_dur = duration;

        Ok(())
    }

    async fn dispatch_prefetch(
        &mut self,
        url: &str,
        expected_sequence: u64,
        discontinuity: bool,
    ) -> eros::Result<(), (ArenaFull, kanal::SendError)> {
        debug!(sequence = expected_sequence, "prefetch dispatched");

        let (writer, reader) = Spool::open(&self.arena, &self.wakes).union()?;
        let span = debug_span!("prefetch segment", sequence_id = expected_sequence);
        let url = Rc::<str>::from(url);
        let duration_ms = u64::try_from(self.last_segment_dur.as_millis()).unwrap_or(0);
        let timestamp_ms = self
            .window
            .segments
            .last()
            .map_or(BroadcastMs::ZERO, |segment| {
                let offset = expected_sequence.saturating_sub(segment.meta.sequence + 1);
                segment
                    .meta
                    .start_ms
                    .saturating_add(duration_ms.saturating_mul(offset + 1))
            });
        let meta = SegmentMeta {
            sequence: expected_sequence,
            start_ms: timestamp_ms,
            duration_ms,
            // Prefetch tags carry no program date time; the playlist's map
            // belongs to the main item that will replace this one.
            pdt_ms: None,
        };

        self.downloaders
            .send(FetchRequest {
                url: url.clone(),
                map: None,
                writer,
                span,
                done: None,
            })
            .await
            .union()?;

        let segment = LiveSegment {
            meta,
            data: SegmentData::new(Some(reader), Rc::clone(&url), &self.refetch),
            discontinuity,
        };
        self.readers.retain_unordered(|consumer| {
            consumer.send(SegmentMessage::Prefetch(segment.clone()), "prefetch")
        });
        self.prefetches.push(PrefetchSegment { url, segment });

        Ok(())
    }

    async fn apply_init(&mut self, uri: &str) -> eros::Result<(), (ArenaFull, kanal::SendError)> {
        if let Some((old, reader)) = &self.window.init {
            // A failed map is fetched again: without it the media cannot be read.
            if old.as_str() == uri && !reader.is_failed() {
                return Ok(());
            }
            debug!(old, uri, "init segment changed or failed");
        }

        let span = debug_span!("init segment");
        let (writer, reader) = Spool::open(&self.arena, &self.wakes).union()?;
        self.downloaders
            .send(FetchRequest {
                url: uri.into(),
                map: None,
                writer,
                span,
                done: None,
            })
            .await
            .union()?;
        self.window.apply_init(uri.into(), reader.clone());
        *self.init_window.borrow_mut() = Some(reader.clone());
        // Media must not overtake the new map: existing consumers get it now,
        // while a consumer adopted later gets it from `adopt`.
        self.readers.retain_unordered(|consumer| {
            consumer.send(
                SegmentMessage::Init {
                    reader: reader.clone(),
                },
                "init change",
            )
        });

        Ok(())
    }

    async fn reload(&mut self) -> eros::Result<u64, SchedulerErrors> {
        let mut response = self.client.get(&self.stream_url).await.union()?;
        if !response.status.is_success() {
            return Err(Status(response.status)).union();
        }
        let body = response.body.read_to_end(MAX_MANIFEST).await.union()?;
        let manifest = std::str::from_utf8(&body).map_err(|_| Utf8).union()?;

        let original_prefetch_tail = self.window.prefetch_tail;
        // Dropout protection repeats the final sequence at every checkpoint, so
        // only the last annotation is a meaningful canary.
        let mut last_checkpoint = None;

        // A media playlist's `EXT-X-MAP` applies to the following media until the
        // next map. Holding it until a *new* media item avoids re-announcing the
        // window's old map (the top of a refreshed playlist) and then the newer
        // map again on every reload.
        let mut pending_init = None;
        // The tag applies to the next segment. It stays listed for as long as
        // that segment does, so it only counts when the segment is a new one.
        let mut pending_discontinuity = false;
        let mut events = Vec::new();
        for event in Playlist::new(manifest) {
            events.push(event.union()?);
        }
        let newest_live = events
            .iter()
            .filter_map(|event| match event {
                Event::Media(media) if !media.is_ad => Some(media.meta.sequence),
                _ => None,
            })
            .max();
        for event in events {
            match event {
                Event::MediaSequence(front) => {
                    debug!("new front {front}");
                    self.window.retain_from(front);
                }
                Event::Init(init) => pending_init = Some(init.uri),
                Event::Discontinuity => pending_discontinuity = true,
                Event::Checkpoint { annotated, next } => last_checkpoint = Some((annotated, next)),
                Event::Ended => {
                    info!("stream offline");
                    return Err(Offline).union();
                }
                Event::Media(media) => {
                    if !self.window.wants_live(media.meta.sequence) {
                        pending_discontinuity = false;
                        continue;
                    }
                    // Ads consume sequence numbers and time but are never
                    // downloaded. Announce the span before skipping it: the
                    // recorder closes its run here, so the DVR fills the hole.
                    if media.is_ad {
                        self.readers
                            .retain_unordered(|reader| reader.send(SegmentMessage::Ad, "ad"));
                        continue;
                    }

                    if let Some(uri) = pending_init.take() {
                        debug!(sequence = media.meta.sequence, uri, "applying playlist map");
                        self.apply_init(&uri).await.widen()?;
                    }
                    let send_to_live = !self.priming || newest_live == Some(media.meta.sequence);
                    self.dispatch_main(
                        media.uri,
                        media.meta,
                        std::mem::take(&mut pending_discontinuity),
                        send_to_live,
                    )
                    .await
                    .widen()?;
                }
                Event::Prefetch { uri, sequence } => {
                    let discontinuity = std::mem::take(&mut pending_discontinuity);
                    if !self.window.wants_prefetch(sequence) {
                        continue;
                    }

                    self.window.prefetched(sequence);
                    self.dispatch_prefetch(uri, sequence, discontinuity)
                        .await
                        .widen()?;
                }
            }
        }

        if let Some((annotated, next)) = last_checkpoint
            && annotated > next
        {
            warn!(
                tls = annotated,
                sequence = next,
                "live sequence annotation ahead of positional sequence"
            );
        }

        self.window.let_go();
        self.window.publish(&self.live_window, &self.init_window);
        // A seek may wait for the window to reach its target.
        self.wakes.wake_all();
        self.priming = false;
        if let Some(metrics) = &self.metrics {
            metrics.segment_tail.set(self.window.segment_tail);
            metrics.set_error(None);
        }
        Ok(self.window.prefetch_tail - original_prefetch_tail)
    }
}

#[cfg(all(test, not(miri)))]
mod tests {
    use super::*;

    #[test]
    fn the_window_cursors_only_move_forward() {
        let mut window = PlaylistWindow::default();
        assert!(window.wants_live(0));
        assert!(window.wants_prefetch(0));

        window.prefetched(5);
        assert!(!window.wants_prefetch(5));
        assert!(window.wants_prefetch(6));
    }

    #[test]
    fn a_strict_consumer_is_dropped_when_full_but_keeps_its_queue() {
        let (tx, rx) = kanal::bounded(1);
        let lagged = Rc::new(Cell::new(false));
        let consumer = ConsumerRegistration {
            tx,
            backlog: false,
            overflow: Overflow::Disconnect(Rc::clone(&lagged)),
        };

        assert!(consumer.send(SegmentMessage::Discontinuity, "first"));
        assert!(!lagged.get());
        assert!(!consumer.send(SegmentMessage::Discontinuity, "second"));
        assert!(lagged.get(), "the consumer can tell why it ended");

        drop(consumer);
        assert!(matches!(rx.try_recv(), Ok(Some(_))), "still delivered");
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn a_lossy_consumer_keeps_going_when_full() {
        let (tx, rx) = kanal::bounded(1);
        let consumer = ConsumerRegistration {
            tx,
            backlog: false,
            overflow: Overflow::Skip,
        };

        assert!(consumer.send(SegmentMessage::Discontinuity, "first"));
        assert!(consumer.send(SegmentMessage::Discontinuity, "second"));
        assert!(rx.try_recv().is_ok());
    }

    fn run<F: Future>(future: F) -> F::Output {
        compio::runtime::Runtime::new()
            .expect("runtime")
            .block_on(future)
    }

    #[test]
    fn a_reader_already_queued_is_taken_without_waiting() {
        let (queue, receive) = kanal::unbounded();
        let (consumer, _keep) = kanal::bounded::<SegmentMessage>(1);
        queue
            .send(ConsumerRegistration {
                tx: consumer,
                backlog: true,
                overflow: Overflow::Skip,
            })
            .expect("queue");

        // Would hang if the first check did not see the queued sender.
        let taken = run(next_reader(receive, ConsumerWake::new())).expect("registration");
        assert!(taken.tx.try_send(SegmentMessage::Discontinuity).is_ok());
    }

    #[test]
    fn a_reader_registered_during_the_wait_wakes_it() {
        let (queue, receive) = kanal::unbounded();
        let wake = ConsumerWake::new();
        let signaled = run(async {
            let signal = Rc::clone(&wake);
            compio::runtime::spawn(async move {
                compio::time::sleep(Duration::from_millis(10)).await;
                let (consumer, _keep) = kanal::bounded::<SegmentMessage>(1);
                queue
                    .send(ConsumerRegistration {
                        tx: consumer,
                        backlog: true,
                        overflow: Overflow::Skip,
                    })
                    .expect("queue");
                signal.wake();
            })
            .detach();

            let wait = next_reader(receive, Rc::clone(&wake));
            let guard = compio::time::sleep(Duration::from_secs(5));
            pin_mut!(wait, guard);
            matches!(select(wait, guard).await, Either::Left(_))
        });
        assert!(signaled);
    }

    #[test]
    fn a_dropped_stream_closes_the_registration_latch() {
        let (queue, receive) = kanal::unbounded::<ConsumerRegistration>();
        // No senders left and nothing queued: the daemon dropped the stream.
        drop(queue);
        assert!(run(next_reader(receive, ConsumerWake::new())).is_none());
    }

    /// Answers one request per response, each on its own connection.
    fn serve(responses: Vec<String>) -> Box<str> {
        use std::io::Read;
        use std::io::Write;

        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let url = format!("http://{}/live.m3u8", listener.local_addr().expect("addr"));
        std::thread::spawn(move || {
            for response in responses {
                let (mut stream, _) = listener.accept().expect("accept");
                let mut request = [0; 4096];
                let _ = stream.read(&mut request).expect("request");
                stream.write_all(response.as_bytes()).expect("response");
            }
        });
        url.into()
    }

    fn playlist(body: &str) -> String {
        format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
    }

    /// A scheduler polling `responses` with one consumer attached, and the
    /// queue its fetches land in: no downloader runs.
    fn scheduler(
        responses: Vec<String>,
    ) -> (
        StreamScheduler,
        Receiver<SegmentMessage>,
        Receiver<FetchRequest>,
    ) {
        let (downloaders, fetches) = kanal::unbounded();
        let (_, receive) = kanal::unbounded();
        let (tx, messages) = kanal::bounded(16);
        let mut scheduler = StreamScheduler::new(
            Rc::new(Client::new()),
            Rc::new(ArenaSet::new()),
            WakeSet::new(),
            serve(responses),
            downloaders.to_async(),
            receive,
            ConsumerWake::new(),
        );
        scheduler.adopt(ConsumerRegistration {
            tx,
            backlog: true,
            overflow: Overflow::Skip,
        });
        (scheduler, messages, fetches)
    }

    /// `(sequence, discontinuity)` of the segments queued so far. Anything but a
    /// segment or a prefetch fails the test.
    fn segments(messages: &Receiver<SegmentMessage>) -> Vec<(u64, bool)> {
        let mut out = Vec::new();
        while let Ok(Some(message)) = messages.try_recv() {
            match message {
                SegmentMessage::Segment(segment) => {
                    out.push((segment.meta.sequence, segment.discontinuity));
                }
                SegmentMessage::Prefetch(_) => {}
                other => panic!("unexpected {other:?}"),
            }
        }
        out
    }

    #[test]
    fn a_discontinuity_marks_one_segment_once() {
        const WINDOW: &str = "#EXT-X-MEDIA-SEQUENCE:5\n#EXTINF:2.0,live\na\n\
            #EXT-X-DISCONTINUITY\n#EXTINF:2.0,live\nb\n";
        let next = format!("{WINDOW}#EXTINF:2.0,live\nc\n");
        let (mut scheduler, messages, _fetches) =
            scheduler(vec![playlist(WINDOW), playlist(WINDOW), playlist(&next)]);
        run(async {
            scheduler.reload().await.expect("first");
            assert_eq!(segments(&messages), [(5, false), (6, true)]);
            scheduler.reload().await.expect("unchanged");
            assert_eq!(segments(&messages), []);
            scheduler.reload().await.expect("next");
            assert_eq!(segments(&messages), [(7, false)], "the tag is still listed");
        });
    }

    #[test]
    fn a_viewer_that_comes_later_gets_the_edge_at_once() {
        const WINDOW: &str = "#EXT-X-MEDIA-SEQUENCE:5\n#EXTINF:2.0,live\na\n\
            #EXTINF:2.0,live\nb\n#EXT-X-TWITCH-PREFETCH:c\n#EXT-X-TWITCH-PREFETCH:d\n";
        let (mut scheduler, _messages, _fetches) = scheduler(vec![playlist(WINDOW)]);
        run(scheduler.reload()).expect("first");
        let (tx, viewer) = kanal::bounded(crate::constants::MAX_CONSUMER_LAG);
        scheduler.adopt(ConsumerRegistration {
            tx,
            backlog: false,
            overflow: Overflow::Skip,
        });
        let mut got = Vec::new();
        while let Ok(Some(message)) = viewer.try_recv() {
            match message {
                SegmentMessage::Segment(segment) => got.push((segment.meta.sequence, false)),
                SegmentMessage::Prefetch(segment) => got.push((segment.meta.sequence, true)),
                other => panic!("unexpected {other:?}"),
            }
        }
        assert_eq!(got, [(6, false), (7, true), (8, true)]);
    }

    #[test]
    fn only_a_failed_prefetch_is_fetched_again() {
        const HEAD: &str = "#EXT-X-MEDIA-SEQUENCE:0\n#EXTINF:2.0,live\na\n";
        let prefetched = format!("{HEAD}#EXT-X-TWITCH-PREFETCH:b\n");
        let listed = format!("{HEAD}#EXTINF:2.0,live\nb\n");
        for complete in [true, false] {
            let (mut scheduler, messages, fetches) =
                scheduler(vec![playlist(&prefetched), playlist(&listed)]);
            run(async {
                scheduler.reload().await.expect("prefetch");
                let urls: Vec<FetchRequest> =
                    std::iter::from_fn(|| fetches.try_recv().ok().flatten()).collect();
                assert_eq!(urls.len(), 2);
                for request in urls {
                    if complete {
                        request.writer.finish();
                    }
                }
                scheduler.reload().await.expect("listed");
            });
            assert_eq!(segments(&messages), [(0, false), (1, false)]);
            assert_eq!(fetches.len(), usize::from(!complete));
        }
    }

    #[test]
    fn an_error_page_is_not_an_empty_playlist() {
        let missing =
            "HTTP/1.1 404 Not Found\r\nContent-Length: 4\r\nConnection: close\r\n\r\ngone";
        let (mut scheduler, _messages, _fetches) = scheduler(vec![missing.to_owned()]);
        let error = run(scheduler.reload()).expect_err("not a playlist");
        assert!(
            error
                .downcast_inner_ref::<Status>()
                .is_some_and(Status::gone)
        );
    }
}
