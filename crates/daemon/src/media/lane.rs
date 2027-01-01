//! The media lane: one producer per lane, one sender per connection.
//!
//! Everything that leaves the daemon as media does so through a
//! [`LaneProducer`], and every datagram the connection sends goes through one
//! [`MediaSender`]. The split is what makes priority decidable in one place: a
//! producer encodes an access unit into fragments and offers them, and the
//! sender queues them high or low and drains high first. Audio and an edge lane
//! are high; a catch-up lane's video is low (`notes/riffle.md`, "Multiple
//! lanes").
//!
//! # The push rule
//!
//! The producer sends while `sent_position < playhead + buffer_ms` and never
//! faster than data exists, which is the whole flow control. When the rule
//! stops it, it stops *reading*: the rest of the segment is dropped, and so is
//! what arrives until the playhead advances. Then the lane registers again and
//! the pipeline's window is replayed.
//! Nothing queues per lane, which is why an unlimited number of lanes costs the
//! daemon nothing but a cursor (`notes/riffle.md`, "Push, not pull").
//!
//! # Drops
//!
//! An access unit the playhead has already passed is superseded — skipped whole
//! and counted, never trimmed or partially sent, because a truncated access
//! unit is a broken bitstream rather than a cheaper picture. That is the
//! datamosh drop, and it is the sender-side win.
//!
//! # Another quality
//!
//! A [`SwitchOrder`] moves a running lane to another quality of the same
//! broadcast. The producer registers with that pipeline and goes on with the
//! old one until the new one has what comes next, so nothing is missing in
//! between. All qualities are cut at the same places and share their clocks, so
//! the lane goes on at the next segment, or at the start of the current one when
//! the connection cannot wait for the rest of it: the client skips what it has
//! already shown. The new quality's objects carry a lane number of their own,
//! which is how the client knows which decoder each belongs to.
//!
//! # Tasks and lifetime
//!
//! A producer owns one spool reader at a time and exits when its
//! [`ProducerHandle`] is dropped: everything it waits on is raced against that,
//! so a stopped producer touches neither the carrier nor the lane's counters
//! again. The sender exits with the last [`MediaSender`].

use std::cell::Cell;
use std::cell::RefCell;
use std::collections::VecDeque;
use std::future::poll_fn;
use std::rc::Rc;
use std::task::Poll;
use std::time::Duration;
use std::time::Instant;

use compio::buf::IoBuf as _;
use futures_util::future::Either;
use futures_util::future::select;
use futures_util::pin_mut;
use kanal::AsyncSender;
use siphon_shared::riffle::Class;
use siphon_shared::riffle::ServerMessage;
use siphon_shared::riffle::StreamConfig;
use siphon_shared::riffle::StreamKey;
use siphon_shared::riffle::Update;
use siphon_shared::riffle::codec;
use siphon_shared::riffle::object::DATAGRAM_HEADER;
use siphon_shared::riffle::object::Flags;
use siphon_shared::riffle::object::Object;
use siphon_shared::riffle::quic::Datagrams;
use siphon_shared::wake::WakeList;
use tracing::debug;
use tracing::debug_span;
use tracing::warn;

use crate::adapt::Link;
use crate::adapt::PROBE_TIME;
use crate::adapt::Probe;
use crate::arena::ArenaSet;
use crate::constants::DVR_SLOTS_MAX;
use crate::downloader::FetchRequest;
use crate::http::Client;
use crate::lane::LaneHandle;
use crate::lane::Start;
use crate::lane::slot;
use crate::media::SegmentMeta;
use crate::media::dvr::Dvr;
use crate::media::dvr::DvrChunk;
use crate::media::dvr::Following;
use crate::media::past::Past;
use crate::media::wire::AccessUnit;
use crate::media::wire::AccessUnits;
use crate::media::wire::Container;
use crate::media::wire::DATAGRAM_BUDGET;
use crate::media::wire::Packer;
use crate::media::wire::SegmentSource;
use crate::media::wire::Track;
use crate::riffle::Outbound;
use crate::scheduler::ConsumerRegistration;
use crate::scheduler::LiveSegment;
use crate::scheduler::Overflow;
use crate::scheduler::SegmentMessage;
use crate::spool::ConsumerWake;
use crate::spool::Reader;
use crate::spool::Spool;
use crate::spool::WakeSet;

/// One datagram's queue priority.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Priority {
    /// Audio, and any lane at the live edge. Drained first.
    High,
    /// Video from a lane that is catching up: it has no deadline.
    Low,
}

impl Priority {
    /// Audio has absolute priority inside a lane, and an edge lane outranks a
    /// lane that is still filling its buffer (`notes/riffle.md`, "Audio" and
    /// "Multiple lanes"). Those are two rules and one bit: what is left is a
    /// catch-up lane's video, which nothing is waiting for.
    #[must_use]
    pub const fn of(class: Class, at_edge: bool) -> Self {
        match class {
            Class::Audio => Self::High,
            _ if at_edge => Self::High,
            Class::Video | Class::Probe => Self::Low,
        }
    }
}

/// Where a producer's datagrams go: the connection's media sender, or a test's
/// collector.
///
/// `offer` copies, because a queued datagram has to outlive the packer's
/// scratch; the sender takes its buffer from a pool, so a steady stream costs
/// no allocations.
pub trait Sink {
    /// Bytes one datagram may be right now, object header included — the same
    /// number as the carrier's `max_size`.
    fn budget(&self) -> usize;

    /// Queues one encoded datagram, waiting for space rather than dropping it.
    ///
    /// A live lane cannot be paced faster than the carrier accepts, and a whole
    /// segment is offered in one pass, so the queue fills before the sender task
    /// has had a turn. Waiting is backpressure; dropping a fragment of a
    /// keyframe would break the picture for a queue-depth's worth of reasons.
    async fn offer(&self, priority: Priority, datagram: &[u8]);
}

/// Datagrams one priority may hold before its producers wait.
///
/// Enough to keep the carrier busy between two turns of a producer, and no more:
/// what waits here goes out before a lower quality that is meant to help.
pub const QUEUE_DEPTH: usize = 128;

/// Datagram buffers kept for reuse. The sender frees each one back after the
/// carrier has copied it.
const POOL_DEPTH: usize = 64;

/// Object ids one lane may consume before the next lane's range starts.
///
/// `obj_id` is monotonic for the life of a connection and never reset
/// (`notes/riffle.md`, "One header"). A lane at 60 fps for 24 hours is ~5.2
/// million objects, so this leaves three orders of magnitude of headroom and
/// keeps two lanes on one connection from ever sharing an id.
pub const LANE_ID_SPAN: u64 = 1 << 40;

/// Buffers a sent datagram hands back, so a steady stream allocates nothing.
#[derive(Clone, Default)]
struct DatagramPool(Rc<RefCell<Vec<Vec<u8>>>>);

impl DatagramPool {
    fn take(&self) -> Vec<u8> {
        self.0.borrow_mut().pop().unwrap_or_default()
    }

    fn give(&self, mut buffer: Vec<u8>) {
        buffer.clear();
        let mut pool = self.0.borrow_mut();
        if pool.len() < POOL_DEPTH {
            pool.push(buffer);
        }
    }
}

/// A connection's datagram counters.
#[derive(Debug, Default)]
pub struct MediaStats {
    failed: Cell<u32>,
}

impl MediaStats {
    /// Datagrams the carrier refused: too large for the path, unsupported, or a
    /// closed connection.
    /// This is the local send side of "lost", as opposed to a packet the
    /// network dropped, and it is what a snapshot reports.
    #[must_use]
    pub const fn failed(&self) -> u32 {
        self.failed.get()
    }

    fn note_failed(&self) {
        self.failed.set(self.failed.get().saturating_add(1));
    }
}

/// What the sender task measured of its carrier.
#[derive(Default)]
struct Meter {
    /// Bytes the carrier took, and the time the queues were not empty, since
    /// [`Self::take`].
    bytes: Cell<u64>,
    busy: Cell<Duration>,
    busy_since: Cell<Option<Instant>>,
}

/// The least time the queues must have been filled for the bytes to say how
/// fast the carrier is.
const BUSY_ENOUGH: Duration = Duration::from_millis(500);

impl Meter {
    fn begin(&self) {
        self.busy_since.set(Some(Instant::now()));
    }

    fn end(&self) {
        if let Some(since) = self.busy_since.take() {
            self.busy.set(self.busy.get() + since.elapsed());
        }
    }

    fn count(&self, bytes: usize) {
        self.bytes
            .set(self.bytes.get().saturating_add(bytes as u64));
    }

    /// Bits per second since the last call, if the carrier was the limit.
    fn take(&self) -> Option<u64> {
        let running = self.busy_since.get().is_some();
        self.end();
        if running {
            self.begin();
        }
        let (bytes, busy) = (self.bytes.take(), self.busy.take());
        let millis = u64::try_from(busy.as_millis()).unwrap_or(u64::MAX);
        (busy >= BUSY_ENOUGH).then(|| bytes.saturating_mul(8_000) / millis)
    }
}

/// Bytes one pipe media frame may carry.
///
/// A pipe has no path MTU, so a fragment is not sized by one: 64 KiB keeps the
/// frame count and the 5-byte framing amortized over a whole access unit without
/// making the loop's write buffer lumpy. QUIC's budget comes from the path and
/// is read per segment instead.
pub const PIPE_BUDGET: usize = 64 * 1024;

/// How much of a pipe connection's out buffer media may take.
///
/// The buffer belongs to the control plane too, and `MAX_OUT` drops a
/// connection that outgrows it. Media stops at `BACKLOG`, so a lane can never be
/// the reason a connection loses control frames: `MAX_OUT` leaves room for the
/// largest one on top of it.
pub const PIPE_MEDIA_OUT: usize = crate::riffle::BACKLOG;

/// Wakes the daemon loop when a pipe frame has been queued.
///
/// The loop owns the writer, so it is the only thing that can arm a write; a
/// bucket of media that arrived while it was parked must not wait for the next
/// deadline. One waiter, like the client's wake, so an idle loop cannot grow it.
pub use siphon_shared::wake::CellWake as PipeSignal;

/// What a datagram handed to the carrier became.
enum Carried {
    /// The carrier took the whole frame.
    Queued,
    /// There is no room right now; the caller keeps it and tries again.
    Full,
    /// The carrier refused it, so it is lost and counted.
    Failed,
}

/// Where one connection's media goes: one frame per object fragment either way,
/// but two very different writers.
#[derive(Clone)]
enum Carrier {
    /// QUIC: one DATAGRAM frame per fragment, sent from the sender task.
    Datagrams(Datagrams),
    /// The local pipe: a class-1 frame appended to the connection's out buffer,
    /// the same one the control plane writes, so one writer carries both.
    Pipe {
        out: Outbound,
        /// Wakes the loop after a drain pass: nothing else may write `out`.
        wake: Rc<PipeSignal>,
    },
}

impl Carrier {
    /// The most one frame may carry, which is what the packer is built from.
    fn budget(&self) -> usize {
        match self {
            Self::Datagrams(datagrams) => datagrams.max_size().unwrap_or(DATAGRAM_BUDGET),
            Self::Pipe { .. } => PIPE_BUDGET,
        }
    }

    async fn send(&self, datagram: &[u8]) -> Carried {
        match self {
            // Wait for send-buffer space rather than letting quinn discard
            // the oldest queued datagrams: a segment burst is far larger
            // than the buffer, and the dropped head of the burst is exactly
            // the keyframe the client needs first.
            Self::Datagrams(datagrams) => match datagrams.send_wait(datagram).await {
                Ok(()) => Carried::Queued,
                Err(error) => {
                    debug!(%error, "media: datagram not queued");
                    Carried::Failed
                }
            },
            Self::Pipe { out, .. } => {
                let mut out = out.borrow_mut();
                if out.len() + codec::FRAME_PREFIX + datagram.len() > PIPE_MEDIA_OUT {
                    return Carried::Full;
                }
                if codec::encode_media(datagram, &mut out).is_err() {
                    return Carried::Failed;
                }
                Carried::Queued
            }
        }
    }

    /// Tells the loop the out buffer has something to write. A no-op for QUIC,
    /// whose frames are the carrier's own queue.
    fn notify(&self) {
        if let Self::Pipe { wake, .. } = self {
            wake.wake();
        }
    }

    const fn is_pipe(&self) -> bool {
        matches!(self, Self::Pipe { .. })
    }
}

/// The one task per connection that turns queued datagrams into frames on the
/// carrier.
///
/// Cloneable: every lane's producer holds one to offer into. The task looks at
/// `high` before each datagram it takes from `low`, so a video burst from a
/// catch-up lane cannot delay an audio frame from any lane.
#[derive(Clone)]
pub struct MediaSender {
    high: kanal::Sender<Vec<u8>>,
    low: kanal::Sender<Vec<u8>>,
    wake: SendWake,
    pool: DatagramPool,
    carrier: Carrier,
    stats: Rc<MediaStats>,
    meter: Rc<Meter>,
    /// The probe that was started last.
    probe: Rc<RefCell<Rc<Cell<Probe>>>>,
    /// Dropped after both queues, so the task it wakes sees them closed.
    _last: Rc<LastSender>,
}

/// How much of a probe may wait in the connection's own buffer.
const PROBE_QUEUE: usize = 16 * 1024;

/// Whether a probe is too much for the connection: its packets pile up before
/// the slow part of the way, or go missing there.
struct Crowding {
    rtt: Duration,
    lost: u64,
    /// Since when the round trip has been longer than it was.
    slow_since: Option<Instant>,
}

impl Crowding {
    /// This much longer a round trip is a queue and not chance.
    const DELAY: Duration = Duration::from_millis(80);
    const LOSSES: u64 = 10;
    /// A burst of media makes a queue too, but a short one.
    const PATIENCE: Duration = Duration::from_millis(200);

    fn new(datagrams: &Datagrams) -> Self {
        let (rtt, lost) = datagrams.path();
        Self {
            rtt,
            lost,
            slow_since: None,
        }
    }

    fn seen(&mut self, datagrams: &Datagrams) -> bool {
        let (rtt, lost) = datagrams.path();
        self.judge(Instant::now(), rtt, lost)
    }

    fn judge(&mut self, now: Instant, rtt: Duration, lost: u64) -> bool {
        self.rtt = self.rtt.min(rtt);
        if rtt <= self.rtt + Self::DELAY {
            self.slow_since = None;
        } else if self.slow_since.is_none() {
            self.slow_since = Some(now);
        }
        let slow = self
            .slow_since
            .is_some_and(|since| now.saturating_duration_since(since) >= Self::PATIENCE);
        slow || lost.saturating_sub(self.lost) > Self::LOSSES
    }
}

/// Wakes the sender task when the last [`MediaSender`] is gone.
struct LastSender(Rc<WakeList>);

impl Drop for LastSender {
    fn drop(&mut self) {
        self.0.wake_all();
    }
}

/// The sender task's wake state, shared with every producer clone.
#[derive(Clone, Default)]
struct SendWake {
    /// A datagram was queued: wake the sender task.
    queued: Rc<WakeList>,
    /// The pipe out buffer drained: retry the held frame. A flag, not just
    /// a wake, because the park latch cannot see a `held` item — without
    /// it a resume wake re-parks forever and the lane wedges after the
    /// first full buffer.
    retry: Rc<Cell<bool>>,
    /// The sender drained: wake the producers waiting for space.
    space: Rc<WakeList>,
}

impl MediaSender {
    /// Starts the sender for one QUIC connection.
    ///
    /// The task owns a clone of the datagram handle and exits when the
    /// connection, and every producer holding a clone of this, is dropped.
    #[must_use]
    pub fn spawn_datagrams(datagrams: Datagrams) -> Self {
        Self::spawn(Carrier::Datagrams(datagrams))
    }

    /// Starts the sender for one pipe connection.
    ///
    /// `out` is the connection's own out buffer, shared with the control plane,
    /// and `wake` is how the loop is told to write it.
    #[must_use]
    pub fn spawn_pipe(out: Outbound, wake: Rc<PipeSignal>) -> Self {
        Self::spawn(Carrier::Pipe { out, wake })
    }

    fn spawn(carrier: Carrier) -> Self {
        let (high_tx, high_rx) = kanal::bounded(QUEUE_DEPTH);
        let (low_tx, low_rx) = kanal::bounded(QUEUE_DEPTH);
        let wake = SendWake::default();
        let pool = DatagramPool::default();
        let stats = Rc::new(MediaStats::default());
        let meter = Rc::new(Meter::default());
        compio::runtime::spawn(run(
            high_rx,
            low_rx,
            wake.clone(),
            carrier.clone(),
            pool.clone(),
            Rc::clone(&stats),
            Rc::clone(&meter),
        ))
        .detach();
        Self {
            high: high_tx,
            low: low_tx,
            _last: Rc::new(LastSender(Rc::clone(&wake.queued))),
            wake,
            pool,
            carrier,
            stats,
            meter,
            probe: Rc::default(),
        }
    }

    /// What the connection has shown of its speed since the last call. `None`
    /// for the pipe, which is as fast as this machine.
    #[must_use]
    pub fn link(&self) -> Option<Link> {
        if self.carrier.is_pipe() {
            return None;
        }
        Some(Link {
            rate: self.meter.take(),
            probe: self.probe.borrow().get(),
        })
    }

    /// Sends `bytes` of filler, spread over [`PROBE_TIME`] and behind all media,
    /// to see whether they fit beside it. [`Self::link`] says how it went: one
    /// that starts to crowd the connection stops by itself and is
    /// [`Probe::Idle`] again, before it costs the media much.
    pub fn probe(&self, bytes: usize) {
        self.stop_probe();
        let Carrier::Datagrams(datagrams) = &self.carrier else {
            return;
        };
        let (sender, datagrams) = (self.clone(), datagrams.clone());
        let state = Rc::new(Cell::new(Probe::Running));
        *self.probe.borrow_mut() = Rc::clone(&state);
        compio::runtime::spawn(async move {
            let started = Instant::now();
            let filler = vec![0; sender.budget() - DATAGRAM_HEADER];
            let mut datagram = vec![0; sender.budget()];
            let object = Object {
                class: Class::Probe,
                lane: 0,
                flags: Flags::NONE,
                obj_id: 0,
                total_len: u32::try_from(filler.len()).unwrap_or(u32::MAX),
                frag_offset: 0,
                payload: &filler,
            };
            let Ok(written) = object.encode_datagram(&mut datagram) else {
                return;
            };
            let count = u32::try_from(bytes / written).unwrap_or(u32::MAX).max(1);
            let mut crowding = Crowding::new(&datagrams);
            for index in 0..count {
                let due = started + PROBE_TIME * index / count;
                let early = due.saturating_duration_since(Instant::now());
                // A timer for each would not keep up with a fast probe.
                if early > Duration::from_millis(5) {
                    compio::time::sleep(early).await;
                }
                // Filler that is queued can neither be overtaken nor called
                // off, so little of it ever is.
                while datagrams.waiting() > PROBE_QUEUE && state.get() == Probe::Running {
                    compio::time::sleep(Duration::from_millis(5)).await;
                    if sender.low.is_disconnected() {
                        return;
                    }
                    if crowding.seen(&datagrams) {
                        state.set(Probe::Idle);
                    }
                }
                if state.get() == Probe::Running && crowding.seen(&datagrams) {
                    state.set(Probe::Idle);
                }
                if state.get() != Probe::Running {
                    return;
                }
                sender.offer(Priority::Low, &datagram[..written]).await;
            }
            // Queued is not sent.
            while !sender.low.is_empty() || datagrams.waiting() > written {
                compio::time::sleep(Duration::from_millis(10)).await;
                if state.get() != Probe::Running || sender.low.is_disconnected() {
                    return;
                }
            }
            state.set(Probe::Done(started.elapsed()));
        })
        .detach();
    }

    /// Stops a probe that is still running.
    pub fn stop_probe(&self) {
        self.probe.borrow().set(Probe::Idle);
    }

    #[must_use]
    pub fn stats(&self) -> Rc<MediaStats> {
        Rc::clone(&self.stats)
    }

    /// Room was made in the out buffer: a pipe lane may fill it again. A no-op
    /// for QUIC, whose queue is the carrier's rather than the loop's.
    pub fn resume(&self) {
        if self.carrier.is_pipe() {
            self.wake.retry.set(true);
            self.wake.queued.wake_all();
        }
    }
}

impl Sink for MediaSender {
    fn budget(&self) -> usize {
        self.carrier.budget().max(DATAGRAM_HEADER + 1)
    }

    async fn offer(&self, priority: Priority, datagram: &[u8]) {
        let queue = match priority {
            Priority::High => &self.high,
            Priority::Low => &self.low,
        };
        // Wait for room. A closed queue is space: the send below then fails
        // once and is counted, rather than parking a producer forever.
        poll_fn(|context| {
            if !queue.is_full() {
                return Poll::Ready(());
            }
            self.wake.space.park(context);
            if queue.is_full() {
                Poll::Pending
            } else {
                Poll::Ready(())
            }
        })
        .await;

        let mut buffer = self.pool.take();
        buffer.extend_from_slice(datagram);
        match queue.try_send(buffer) {
            Ok(true) => self.wake.queued.wake_all(),
            // Nothing runs between the check above and the send, so the queue
            // is not full; this is the sender task gone.
            Ok(false) | Err(_) => self.stats.note_failed(),
        }
    }
}

/// One priority on its way out.
struct Outgoing {
    queue: kanal::Receiver<Vec<u8>>,
    /// The datagram the carrier had no room for last time. It goes before the
    /// queue, so nothing is reordered or dropped to make room.
    held: Option<Vec<u8>>,
}

impl Outgoing {
    const fn new(queue: kanal::Receiver<Vec<u8>>) -> Self {
        Self { queue, held: None }
    }

    /// The next datagram, waking the producers that wait for space once half the
    /// queue is free: they have something to fill then.
    fn next(&mut self, space: &WakeList) -> Option<Vec<u8>> {
        if let Some(held) = self.held.take() {
            return Some(held);
        }
        let next = self.queue.try_recv().ok().flatten()?;
        if self.queue.len() == QUEUE_DEPTH / 2 {
            space.wake_all();
        }
        Some(next)
    }

    /// Whether a datagram waits that the carrier has not refused yet.
    fn has_news(&self) -> bool {
        self.held.is_none() && !self.queue.is_empty()
    }
}

/// Sends what the carrier will take, high before low, one datagram at a time.
/// Returns whether anything left.
async fn send_queued(
    carrier: &Carrier,
    pool: &DatagramPool,
    stats: &MediaStats,
    meter: &Meter,
    space: &WakeList,
    high: &mut Outgoing,
    low: &mut Outgoing,
) -> bool {
    let mut sent = false;
    loop {
        let (from, buffer) = if let Some(buffer) = high.next(space) {
            (&mut *high, buffer)
        } else if let Some(buffer) = low.next(space) {
            (&mut *low, buffer)
        } else {
            return sent;
        };
        match carrier.send(&buffer).await {
            Carried::Queued => meter.count(buffer.len()),
            Carried::Full => {
                from.held = Some(buffer);
                return sent;
            }
            Carried::Failed => stats.note_failed(),
        }
        pool.give(buffer);
        sent = true;
    }
}

async fn run(
    high: kanal::Receiver<Vec<u8>>,
    low: kanal::Receiver<Vec<u8>>,
    wake: SendWake,
    carrier: Carrier,
    pool: DatagramPool,
    stats: Rc<MediaStats>,
    meter: Rc<Meter>,
) {
    let mut high = Outgoing::new(high);
    let mut low = Outgoing::new(low);
    // Every sender is gone, and the connection with them: there is nobody left
    // to send to, or to drain the pipe's out buffer.
    while !high.queue.is_disconnected() {
        meter.begin();
        let sent = send_queued(
            &carrier,
            &pool,
            &stats,
            &meter,
            &wake.space,
            &mut high,
            &mut low,
        )
        .await;
        meter.end();
        if sent {
            wake.space.wake_all();
            carrier.notify();
        }
        // Park until an offer, a resume or the last sender's drop wakes us. The
        // queue is the latch: a datagram offered between the drain above and the
        // park is still in it, so this second look is what closes the race. A
        // held datagram is invisible to that latch, because retrying it before
        // the loop drained the out buffer would spin. So `resume` sets `retry`
        // as well as waking, and it is cleared here so a still-full buffer
        // parks again.
        poll_fn(|context| {
            wake.queued.park(context);
            if wake.retry.replace(false)
                || high.has_news()
                || (high.held.is_none() && low.has_news())
                || high.queue.is_disconnected()
            {
                Poll::Ready(())
            } else {
                Poll::Pending
            }
        })
        .await;
    }
}

/// Runs `future` unless the lane is stopped first, which is `None`.
///
/// The stop is looked at first, so a producer that was stopped while it waited
/// does not go on because what it waited for came in the same moment.
async fn or_stop<F: Future>(stop: &kanal::AsyncReceiver<()>, future: F) -> Option<F::Output> {
    let stop = stop.recv();
    pin_mut!(stop, future);
    match select(stop, future).await {
        Either::Left(_) => None,
        Either::Right((output, _)) => Some(output),
    }
}

/// Everything a media lane needs to read one pipeline.
pub struct LaneConsumer {
    /// The pipeline's consumer registration channel.
    pub slot: kanal::Sender<ConsumerRegistration>,
    /// The wake this lane's spool reads park on. It has to be one of the
    /// pipeline's, because that is the set a publisher wakes.
    pub wake: Rc<ConsumerWake>,
    /// The wake a parked scheduler parks on. Registering must signal it:
    /// a producer that paused, deregistered and re-registers is exactly
    /// the reader a parked scheduler is waiting for, and nothing else
    /// ever wakes it (the disk consumer does not pause, which is why this
    /// only bites watch-only pipelines).
    pub reader_wake: Rc<ConsumerWake>,
    /// Where the lane reads what the live window no longer holds.
    pub vod: Option<Vod>,
}

/// The broadcast's VOD, for a lane that is further back than the live window.
pub struct Vod {
    pub dvr: Rc<Dvr>,
    pub live_window: Rc<RefCell<Vec<LiveSegment>>>,
    pub client: Rc<Client>,
    /// VOD chunks are several times a live segment, so they get their own pool.
    pub arena: Rc<ArenaSet>,
    pub wakes: Rc<WakeSet>,
    pub downloaders: AsyncSender<FetchRequest>,
    /// Held while the lane plays from the VOD.
    pub following: Option<Following>,
    pub sought: Rc<SoughtChunk>,
}

/// The chunk that a seek was last answered from. The lane that starts there plays
/// it instead of downloading it again.
#[derive(Default)]
pub struct SoughtChunk(RefCell<Option<(Box<str>, Reader)>>);

impl SoughtChunk {
    pub fn set(&self, url: &str, reader: Reader) {
        *self.0.borrow_mut() = Some((url.into(), reader));
    }

    /// The chunk from `url`, if it is that one.
    #[must_use]
    pub fn take(&self, url: &str) -> Option<Reader> {
        let (held, reader) = self.0.borrow_mut().take()?;
        (*held == *url && !reader.is_failed()).then_some(reader)
    }
}

impl Vod {
    /// Keeps the VOD's playlist fresh until [`Self::following`] is dropped.
    fn follow(&mut self) {
        if self.following.is_none() {
            self.following = Some(self.dvr.follow());
        }
    }

    /// The chunk to play at `cursor`, unless the live window has it.
    async fn chunk_before_live(&mut self, cursor: u64) -> Option<DvrChunk> {
        if cursor >= self.live_start_ms()? {
            return None;
        }
        self.follow();
        let chunk = self.dvr.newest_chunk_at(cursor).await?;
        (chunk.meta.start_ms.get() < self.live_start_ms()?).then_some(chunk)
    }

    /// Where the live window begins, in broadcast milliseconds.
    fn live_start_ms(&self) -> Option<u64> {
        self.live_window
            .borrow()
            .first()
            .map(|segment| segment.meta.start_ms.get())
    }
}

/// A lane's input: the segment messages the scheduler dispatches to it.
///
/// Registering is not a one-off. A producer that the push rule stops keeps
/// its registration and drops incoming segment messages while paused (see
/// `LaneProducer::wait_for_room`), then re-registers with backlog replay when the
/// playhead has advanced — that is the "stop reading" half of the rule.
struct SegmentStream {
    /// The pipeline's registration channel, for (re-)registering.
    slot: kanal::Sender<ConsumerRegistration>,
    /// The parked scheduler's wake (see `LaneConsumer::reader_wake`).
    reader_wake: Rc<ConsumerWake>,
    /// Our end of the current registration. Closing it is what makes the
    /// scheduler drop us and what wakes a parked `recv`.
    tx: kanal::Sender<SegmentMessage>,
    messages: kanal::AsyncReceiver<SegmentMessage>,
    /// Messages taken off the channel before their turn: see [`Self::pull`].
    held: VecDeque<SegmentMessage>,
}

impl SegmentStream {
    /// Registers a consumer. `backlog` replays the pipeline's retained window
    /// first, which is what a lane that is behind the edge needs.
    fn register(
        slot: kanal::Sender<ConsumerRegistration>,
        backlog: bool,
        reader_wake: &Rc<ConsumerWake>,
    ) -> Option<Self> {
        let (tx, rx) = kanal::bounded(crate::constants::MAX_CONSUMER_LAG);
        let registration = ConsumerRegistration {
            tx: tx.clone(),
            backlog,
            // A full queue drops an individual segment rather than
            // disconnecting the lane: the push rule, not the queue, decides
            // what this lane needs, and it re-registers anyway.
            overflow: Overflow::Skip,
        };
        slot.send(registration).ok()?;
        // A scheduler parked for want of a reader is waiting on this wake
        // (and on nothing else): the registration alone sits in its
        // channel until something signals. See `LaneConsumer::reader_wake`.
        reader_wake.wake();
        Some(Self {
            slot,
            reader_wake: Rc::clone(reader_wake),
            tx,
            messages: rx.to_async(),
            held: VecDeque::new(),
        })
    }

    /// A stream that nothing is ever dispatched to, for a lane that is not fed
    /// by a pipeline.
    fn detached(wake: &Rc<ConsumerWake>) -> Self {
        let (tx, rx) = kanal::bounded(1);
        Self {
            slot: kanal::bounded(1).0,
            reader_wake: Rc::clone(wake),
            tx,
            messages: rx.to_async(),
            held: VecDeque::new(),
        }
    }

    /// Registers again after a pause. A paused lane is behind by construction,
    /// so it replays the window: that is where the segment it needs next is.
    ///
    /// The new registration is adopted before the old one closes, so the
    /// scheduler never sees a moment with no readers: an empty reader set
    /// is its cue to park and clear its window, which is exactly the
    /// supply freeze this ordering avoids (the old assignment also
    /// leaked the previous registration until the lane stopped, because
    /// the handle's control clone kept its channel open).
    fn reregister(&mut self) {
        match Self::register(self.slot.clone(), true, &self.reader_wake) {
            Some(next) => {
                let old = std::mem::replace(self, next);
                old.close_registration();
            }
            // The pipeline is gone; nothing will ever be dispatched again. The
            // closed channel is what ends the producer.
            None => {
                let _ = self.tx.close();
            }
        }
    }

    /// Drops the registration, so the scheduler stops dispatching to this lane.
    ///
    /// This is a real close and not a full queue: the scheduler unregisters a
    /// consumer only when its channel is closed, which is exactly the signal
    /// this sends.
    fn close_registration(&self) {
        let _ = self.tx.close();
    }

    /// The next message, or `None` once the lane has been closed under us.
    async fn next(&mut self) -> Option<SegmentMessage> {
        match self.held.pop_front() {
            Some(message) => Some(message),
            None => self.messages.recv().await.ok(),
        }
    }

    /// Takes what has arrived off the channel, to be looked at.
    fn pull(&mut self) {
        while let Ok(Some(message)) = self.messages.try_recv() {
            self.held.push_back(message);
        }
    }

    /// Waits for one more message to be looked at. `false` when none can come.
    async fn arrives(&mut self) -> bool {
        let Ok(message) = self.messages.recv().await else {
            return false;
        };
        self.held.push_back(message);
        true
    }

    /// Whether what was pulled goes up to `sequence`. Segments that are still
    /// downloading count when they can be fed `growing`.
    fn reaches(&self, sequence: u64, growing: bool) -> bool {
        self.held
            .iter()
            .filter(|message| growing || !matches!(message, SegmentMessage::Prefetch(_)))
            .filter_map(sequence_of)
            .any(|held| held >= sequence)
    }

    /// Drops the pulled segments before `sequence`.
    fn skip_to(&mut self, sequence: u64) {
        self.held
            .retain(|message| sequence_of(message).is_none_or(|held| held >= sequence));
    }

    /// One queued message without waiting, or `None` when the queue is
    /// empty or closed (the pause drain cannot tell the two apart and
    /// does not need to: a closed lane ends the producer on resume).
    fn try_next(&mut self) -> Option<SegmentMessage> {
        if let Some(held) = self.held.pop_front() {
            return Some(held);
        }
        match self.messages.try_recv() {
            Ok(Some(message)) => Some(message),
            _ => None,
        }
    }

    fn is_closed(&self) -> bool {
        self.tx.is_closed()
    }

    /// Our end of the current registration, for the handle that closes it.
    fn control(&self) -> kanal::Sender<SegmentMessage> {
        self.tx.clone()
    }
}

/// The sequence number of a message that carries a segment.
const fn sequence_of(message: &SegmentMessage) -> Option<u64> {
    match message {
        SegmentMessage::Segment(segment) | SegmentMessage::Prefetch(segment) => {
            Some(segment.meta.sequence)
        }
        _ => None,
    }
}

/// What the media of a new quality comes from.
pub enum SwitchSource {
    Pipeline(LaneConsumer),
    /// For a lane that plays a past broadcast.
    Past(Rc<Past>),
}

/// Moves a running lane to another quality of the same broadcast.
pub struct SwitchOrder {
    pub source: SwitchSource,
    /// The number the new quality's objects carry, and their ids.
    pub lane: u64,
    pub ids: Rc<Cell<u64>>,
    pub config: ConfigSink,
    /// Do not wait for the end of the current segment.
    pub urgent: bool,
}

/// How far a [`SwitchOrder`] is.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SwitchState {
    /// There is none.
    #[default]
    Idle,
    /// The lane still plays the old quality.
    Waiting,
    /// The lane plays the new quality and has let go of the old pipeline.
    Done,
}

/// What a lane's owner and its producer share about a switch.
#[derive(Default)]
struct Switching {
    order: RefCell<Option<SwitchOrder>>,
    state: Cell<SwitchState>,
}

/// The new quality's side of a switch that is waiting for its moment.
struct Incoming {
    stream: SegmentStream,
    wake: Rc<ConsumerWake>,
    vod: Option<Vod>,
    lane: u64,
    ids: Rc<Cell<u64>>,
    config: ConfigSink,
    urgent: bool,
    /// How many segments it had too late to go on with.
    missed: u32,
}

/// Where the old quality of a lane ended, until the first segment of the new
/// one is sent.
#[derive(Clone, Copy)]
struct Rejoin {
    /// Per track, the last position sent.
    sent_ms: [Option<u64>; 2],
    /// The video units of the segment being fed that are not needed: the ones
    /// before the last keyframe that precedes `sent_ms`.
    video_from: u64,
}

impl Rejoin {
    /// The video is decoded again from a keyframe, and audio units each stand
    /// on their own.
    fn skips(&self, track: Track, index: u64, media_ms: u64) -> bool {
        match track {
            Track::Video => index < self.video_from,
            Track::Audio => self.sent_ms[slot(track)].is_some_and(|sent| media_ms <= sent),
        }
    }
}

/// Stops one lane's producer.
///
/// Dropping the stop sender ends whatever the producer waits for. Closing the
/// segment channel tells the scheduler at once: a closed consumer, and not a
/// full one, is what it unregisters.
#[must_use = "dropping the handle stops the lane"]
pub struct ProducerHandle {
    tx: kanal::Sender<SegmentMessage>,
    stop: Option<kanal::Sender<()>>,
    switching: Rc<Switching>,
}

impl ProducerHandle {
    /// Asks for another quality. An order the producer has not carried out yet
    /// is replaced.
    pub fn switch(&self, order: SwitchOrder) {
        self.switching.order.replace(Some(order));
        self.switching.state.set(SwitchState::Waiting);
    }

    #[must_use]
    pub fn switch_state(&self) -> SwitchState {
        self.switching.state.get()
    }

    /// Forgets the last order, whether it was carried out or not.
    pub fn clear_switch(&self) {
        self.switching.order.take();
        self.switching.state.set(SwitchState::Idle);
    }

    /// Ends the producer now. Idempotent.
    pub fn stop(&mut self) {
        let _ = self.tx.close();
        self.stop = None;
    }
}

impl Drop for ProducerHandle {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Where a lane's codec configuration goes: the owning connection's outbound
/// buffer, as a control update, with the loop woken to write it.
///
/// This is the one place a producer speaks on the control plane, and it
/// speaks rarely — once per configuration. Encoding straight into `out`
/// (rather than posting to the loop) is what orders the config ahead of the
/// same segment's media frames on the pipe, whose sender appends to the same
/// buffer. On QUIC the bytes leave on the control stream the loop writes
/// from that buffer, while the objects ride datagrams, so the two can still
/// pass each other; the client holds a lane's access units until its config
/// arrives, which is what makes the reorder harmless.
pub struct ConfigSink {
    out: Outbound,
    wake: Rc<PipeSignal>,
    key: StreamKey,
    lane: u16,
    /// The next configuration continues the timeline of another lane's.
    seamless: Cell<bool>,
}

impl ConfigSink {
    /// A sink for `key`'s lane, stamping objects under the 16-bit form of
    /// `lane` — the same reduction the packer makes.
    pub fn new(out: Outbound, wake: Rc<PipeSignal>, key: StreamKey, lane: u64) -> Self {
        Self {
            out,
            wake,
            key,
            lane: u16::try_from(lane).unwrap_or(u16::MAX),
            seamless: Cell::new(false),
        }
    }

    /// The first configuration sent here takes over from the lane's last one,
    /// in another quality.
    #[must_use]
    pub fn seamless(self) -> Self {
        self.seamless.set(true);
        self
    }

    /// The timeline breaks before the new quality begins, so the client has to
    /// start over after all.
    fn interrupt(&self) {
        self.seamless.set(false);
    }

    /// Queues one configuration for the client and wakes the loop to write
    /// it. A failure to encode means the connection is dying, which the
    /// loop's own write path reports; there is nothing to retry.
    fn send(&self, config: &StreamConfig) {
        let message = ServerMessage::Update(Update::StreamConfig {
            key: self.key.clone(),
            lane: self.lane,
            config: config.clone(),
            seamless: self.seamless.take(),
        });
        if codec::encode(&message, &mut self.out.borrow_mut()).is_ok() {
            self.wake.wake();
        }
    }
}

/// Slack between a VOD chunk's end and a live segment's bounds: they are cut at
/// the same places, but each playlist rounds its own durations.
const VOD_SEAM_MS: u64 = 500;

/// The least a VOD replay keeps ahead of the playhead at normal speed, and no more
/// for a client that asked for no buffer. Faster playback uses it up sooner, and
/// keeps as many times more.
const VOD_AHEAD_MS: u32 = 12_000;

/// How long a new lane waits for the segment being broadcast to begin to arrive,
/// before it starts with the one before. Measured on live channels: it began at
/// most 200 ms after the one before was whole.
const JOIN_WAIT: Duration = Duration::from_millis(500);

/// How long a segment waits at most for its copy in a new quality.
const SWITCH_WAIT: Duration = Duration::from_secs(1);

/// What the client has left to play at least when that wait ends.
const SPARE_MS: u64 = 200;

/// After this many segments that a new quality had too late it is taken anyway:
/// it may always be later than the old one.
const MISSED_MAX: u32 = 3;

/// Prefetches held for their turn; a playlist announces two at a time.
const AHEAD_MAX: usize = 4;

/// The ceiling on how long a paused producer sleeps before it re-checks the
/// push rule.
///
/// The playhead advances by wall clock, so the deadline is computable, but a
/// `StreamUpdate` or a seek can move it forward early and this keeps the
/// estimate from being stale for long.
const PAUSE_RECHECK: Duration = Duration::from_millis(500);

/// What feeding one segment ended with.
enum Outcome {
    Done,
    /// The client's buffer is full: stop reading until the playhead moves.
    Paused,
    /// The rest is better sent in the new quality, which is ready.
    Switch,
    /// The lane was closed.
    Closed,
}

/// The demuxer for the current container, the init segment it was built from,
/// and the per-track clock offsets.
///
/// They change together: a new init or a container change is a new clock, so the
/// anchors reset in the same operation that replaces the source. Keeping them in
/// one value means a caller cannot replace one and forget the others.
#[derive(Default)]
struct Demux {
    source: Option<SegmentSource>,
    init: Option<Vec<u8>>,
    /// Per track, the offset from the container's clock to the broadcast's.
    /// fMP4 tracks carry independent timelines, so each anchors itself;
    /// TS has one container clock, so both tracks share `shared_anchor`
    /// (per-track offsets there map each track's first AU to the same
    /// segment start and erase the true A/V offset — measured as
    /// seconds of audio/video desync on live TS streams).
    anchor: [Option<i64>; 2],
    shared_anchor: Option<i64>,
    /// The clock of the quality the lane came from, until the first segment of
    /// the new one shows that it has the same container.
    carried: Option<(Container, [Option<i64>; 2], Option<i64>)>,
}

impl Demux {
    /// Forget the source and its clock, keeping the init.
    fn reset(&mut self) {
        self.close_source();
        self.carried = None;
    }

    fn close_source(&mut self) {
        self.source = None;
        self.anchor = [None; 2];
        self.shared_anchor = None;
    }

    /// The next segment is of another quality, whose clocks are the same.
    fn change_quality(&mut self) {
        let container = self.source.as_ref().map(SegmentSource::container);
        // Without a source this is the next change in a row, and the clock is still
        // the one that was carried to the last.
        if let Some(container) = container {
            self.carried = Some((container, self.anchor, self.shared_anchor));
        }
        self.source = None;
        self.init = None;
        // MPEG-TS needs nothing first, and a segment that is still downloading
        // can only be fed to a source that exists.
        if container == Some(Container::Ts) {
            self.source = SegmentSource::new(Container::Ts, None).ok();
        }
    }

    /// A new init segment: the container's framing changed, so everything
    /// derived from it is stale. Each registration repeats the one in use, which
    /// changes nothing.
    fn set_init(&mut self, init: Vec<u8>) {
        if self.init.as_ref() == Some(&init) {
            return;
        }
        self.init = Some(init);
        self.close_source();
    }

    /// A source for a different container: its clock has nothing to do with
    /// the previous one's, unless only the quality changed. `false` when the
    /// clock starts over.
    fn set_source(&mut self, source: SegmentSource) -> bool {
        let carried = self
            .carried
            .take()
            .filter(|(container, ..)| *container == source.container());
        self.reset();
        self.source = Some(source);
        if let Some((_, anchor, shared)) = carried {
            self.anchor = anchor;
            self.shared_anchor = shared;
        }
        carried.is_some()
    }

    /// The offset of `track`'s clock from the broadcast's, taken now if this is
    /// the first unit on it.
    ///
    /// The playlist says where a segment starts; the container says where its
    /// samples are. The difference is constant, so it is taken once and reused.
    fn offset(&mut self, container: Container, unit: AccessUnit<'_>, segment_ms: u64) -> i64 {
        let anchor = match container {
            Container::Ts => &mut self.shared_anchor,
            Container::Fmp4 => &mut self.anchor[slot(unit.track)],
        };
        *anchor.get_or_insert_with(|| {
            i64::try_from(segment_ms).unwrap_or(0) - i64::try_from(unit.pts_ms()).unwrap_or(0)
        })
    }

    /// The offset of `track`'s clock, once a unit has set it.
    const fn offset_of(&self, track: Track, container: Container) -> Option<i64> {
        match container {
            Container::Ts => self.shared_anchor,
            Container::Fmp4 => self.anchor[slot(track)],
        }
    }
}

/// One lane's media producer.
pub struct LaneProducer<S: Sink> {
    key: StreamKey,
    handle: LaneHandle,
    stream: SegmentStream,
    sink: Rc<S>,
    stop: kanal::AsyncReceiver<()>,

    demux: Demux,
    config: ConfigSink,
    /// The orders to change the quality, and the new one's side of it.
    switching: Rc<Switching>,
    incoming: Option<Incoming>,
    rejoin: Option<Rejoin>,
    /// The tracks the old quality had, until the new one's configuration is
    /// sent: it is sent once, whole.
    expected: Option<(bool, bool)>,
    /// The last configuration sent and the origin stamped into it, so a segment
    /// that changes neither sends nothing. The configuration here keeps origin 0.
    sent_config: Option<(StreamConfig, Option<i64>)>,
    /// Whether the playhead estimate has been anchored to the broadcast
    /// timeline. A seek-at-open anchors it in `app` (the GOP keyframe);
    /// a live open anchors it at the first access unit (see `feed_units`).
    live_anchored: bool,
    /// A seek's start, until the segment that holds its keyframe arrives.
    start: Option<Start>,
    vod: Option<Vod>,
    /// The producer is replaying the VOD. It is behind by request, so nothing
    /// is superseded, and the live registration's messages are dropped.
    replaying: bool,
    /// What a past broadcast lacks before the segment being fed. The lane is paced
    /// without it: nothing plays while the client crosses a gap.
    missing_ms: u64,
    /// Live segments that end by here were already served from the VOD.
    vod_floor_ms: u64,
    /// Per track, the last `(segment sequence, index within the segment)`
    /// this producer sent or deliberately dropped. Replay dedup must key on
    /// demux order, not on the scalar-max pts the handle keeps for buffer
    /// accounting: video access units arrive in decode order, whose pts are
    /// non-monotonic (B-frames), so a pts frontier falsely skips every
    /// B-frame behind a later P-frame's pts.
    sent_through: [Option<(u64, u64)>; 2],
    /// A supersede drop punched a hole in the video stream: hold
    /// every video access unit until the next keyframe, instead of
    /// shipping P/B frames whose references were dropped — the
    /// client decoder fails them with missing references and
    /// resyncs (measured on a lagging muted 1080p60 lane).
    video_gap: bool,
    packer: Packer,
    /// Prefetches waiting for the segment before them to be fed.
    ahead: VecDeque<LiveSegment>,
    /// The last live sequence fed whole: a prefetch is only taken in order.
    fed_through: Option<u64>,
    /// The last sequence fed as a prefetch, which its playlist entry repeats.
    prefetched_through: Option<u64>,
    /// The lane's next object id, which outlives this producer: a client drops
    /// ids it has already passed, so a restart continues where this one ends.
    ids: Rc<Cell<u64>>,
    /// One segment's bytes, reused.
    segment: Vec<u8>,
    /// The packer's payload buffer, reused.
    scratch: Vec<u8>,
    /// One encoded datagram, reused and sized to the carrier's budget.
    datagram: Vec<u8>,

    /// What the spool reads park on.
    wake: Rc<ConsumerWake>,
}

impl<S: Sink + 'static> LaneProducer<S> {
    /// Starts the producer for one lane.
    ///
    /// `None` means the pipeline has no scheduler left to feed this lane, so
    /// the caller has to fail the open rather than leave a lane that will never
    /// receive anything.
    #[must_use]
    pub fn spawn(
        key: StreamKey,
        handle: LaneHandle,
        consumer: LaneConsumer,
        sink: Rc<S>,
        lane: u64,
        ids: Rc<Cell<u64>>,
        config: ConfigSink,
    ) -> Option<ProducerHandle> {
        // A lane at the live edge wants what is published from now on: anything
        // older is either already at the client or superseded. A lane that is
        // behind wants the retained window, which is the only place the segment
        // it needs next can be — and that includes a lane a seek placed, whose
        // starting segment may be older still.
        let start = handle.take_start();
        let backlog = start.is_some() || !handle.at_edge(Instant::now());
        let stream = SegmentStream::register(consumer.slot, backlog, &consumer.reader_wake)?;
        let (mut producer, stopper) =
            Self::new(key, handle, stream, consumer.wake, sink, lane, ids, config);
        producer.start = start;
        producer.vod = consumer.vod;
        compio::runtime::spawn(producer.run()).detach();
        Some(stopper)
    }

    /// Starts the producer for a lane that plays a past broadcast. The lane has been
    /// placed at a [`Start`] whose sequence is the number of a piece.
    pub fn spawn_past(
        key: StreamKey,
        handle: LaneHandle,
        past: Rc<Past>,
        sink: Rc<S>,
        lane: u64,
        ids: Rc<Cell<u64>>,
        config: ConfigSink,
    ) -> ProducerHandle {
        let wake = ConsumerWake::new();
        let start = handle.take_start();
        let stream = SegmentStream::detached(&wake);
        let (mut producer, stopper) = Self::new(key, handle, stream, wake, sink, lane, ids, config);
        // It is behind by request, for good, and it has been placed.
        producer.replaying = true;
        producer.live_anchored = true;
        compio::runtime::spawn(producer.run_past(past, start)).detach();
        stopper
    }

    #[allow(clippy::too_many_arguments)]
    fn new(
        key: StreamKey,
        handle: LaneHandle,
        stream: SegmentStream,
        wake: Rc<ConsumerWake>,
        sink: Rc<S>,
        lane: u64,
        ids: Rc<Cell<u64>>,
        config: ConfigSink,
    ) -> (Self, ProducerHandle) {
        let control = stream.control();
        let (stop_tx, stop_rx) = kanal::bounded(1);
        let budget = sink.budget();
        // The header's lane field is 16 bits; ids stay disjoint on the full
        // `u64`, so a lane past 65535 would share a tag but never an id.
        let lane_id = u16::try_from(lane).unwrap_or(u16::MAX);
        let switching = Rc::new(Switching::default());
        let producer = Self {
            key,
            handle,
            stream,
            sink,
            stop: stop_rx.to_async(),
            demux: Demux::default(),
            config,
            switching: Rc::clone(&switching),
            incoming: None,
            rejoin: None,
            expected: None,
            sent_config: None,
            live_anchored: false,
            start: None,
            vod: None,
            missing_ms: 0,
            replaying: false,
            vod_floor_ms: 0,
            sent_through: [None, None],
            video_gap: false,
            packer: Packer::for_lane(lane_id, ids.get(), budget),
            ids,
            ahead: VecDeque::with_capacity(AHEAD_MAX),
            fed_through: None,
            prefetched_through: None,
            segment: Vec::new(),
            scratch: Vec::new(),
            datagram: vec![0; budget],
            wake,
        };
        let stopper = ProducerHandle {
            tx: control,
            stop: Some(stop_tx),
            switching,
        };
        (producer, stopper)
    }

    /// Plays a past broadcast from `start` to its end, and then waits to be stopped:
    /// the client may still seek back.
    async fn run_past(mut self, mut past: Rc<Past>, start: Option<Start>) {
        let first = start.map_or(0, |start| start.sequence);
        let mut next = usize::try_from(first).unwrap_or(usize::MAX);
        let mut align = start.map(|start| start.pts_ms);
        let mut init = None;
        while let Some(mut piece) = past.pieces().get(next).copied() {
            if let Some(other) = self.take_past() {
                next = other.same_piece(next, piece.start_ms);
                past = other;
                init = None;
                let Some(same) = past.pieces().get(next).copied() else {
                    break;
                };
                piece = same;
            }
            let at = next;
            next += 1;
            let sequence = at as u64;
            if piece.init != init
                && let Some(wanted) = piece.init
            {
                match or_stop(&self.stop, past.read_init(wanted)).await {
                    Some(Ok(bytes)) => self.demux.set_init(bytes),
                    Some(Err(error)) => warn!(%error, "media: cannot read a past init"),
                    None => return,
                }
                init = piece.init;
            }
            match or_stop(&self.stop, past.play_media(at)).await {
                Some(Ok(bytes)) => self.segment = bytes,
                // The rest may still be readable.
                Some(Err(error)) => {
                    warn!(%error, sequence, "media: cannot read a past segment");
                    continue;
                }
                None => return,
            }
            // What comes after a gap may be on another clock, and nobody was there
            // to note that.
            let gap = piece.missing_ms.saturating_sub(self.missing_ms) > VOD_SEAM_MS;
            self.missing_ms = piece.missing_ms;
            let mut discontinuity = piece.discontinuity || gap;
            loop {
                let outcome = self
                    .feed_read(sequence, piece.start_ms, discontinuity, align)
                    .await;
                // The rest of the segment is on the clock that it started.
                discontinuity = false;
                match outcome {
                    Outcome::Paused => self.wait_for_room().await,
                    Outcome::Done | Outcome::Switch => break,
                    Outcome::Closed => return,
                }
            }
            // Only the piece a seek landed in starts at a keyframe inside it.
            align = None;
        }
        debug!(
            channel = self.key.channel,
            "media: the past broadcast was sent"
        );
        or_stop(&self.stop, std::future::pending::<()>()).await;
    }

    async fn run(mut self) {
        // A seek to before the live window starts in the VOD.
        if let Some(start) = self.start {
            self.replay_vod(start.pts_ms, Some(start.pts_ms)).await;
        }
        loop {
            if self.stopped() {
                break;
            }
            self.feed_ahead().await;
            if self.start.is_none() && self.can_switch(self.next_sequence()) {
                self.switch();
                continue;
            }
            let Some(Some(message)) = or_stop(&self.stop, self.stream.next()).await else {
                break;
            };
            match message {
                SegmentMessage::Init { reader } => self.read_init(reader).await,
                SegmentMessage::Segment(segment) => {
                    let end_ms = segment.meta.end_ms().get();
                    if end_ms <= self.vod_floor_ms.saturating_add(VOD_SEAM_MS) {
                        continue;
                    }
                    let sequence = segment.meta.sequence;
                    if self.prefetched_through.is_some_and(|fed| sequence <= fed) {
                        continue;
                    }
                    // A lane that stays further back than the window keeps
                    // falling off its front; the VOD covers what it dropped.
                    // What the VOD could not serve is not asked for again.
                    let sent_ms = self.handle.sent_ms().max(self.vod_floor_ms);
                    if self.handle.has_sent()
                        && segment.meta.start_ms.get() > sent_ms.saturating_add(VOD_SEAM_MS)
                        && self.replay_vod(sent_ms, None).await
                    {
                        continue;
                    }
                    // A seek's window replay reaches back before the segment it
                    // picked, so whole segments are skipped until the one that
                    // holds the keyframe. A segment past it means the picked one
                    // rotated out of the window: starting at that segment's own
                    // first unit is the closest the daemon can still get.
                    let align = if let Some(start) = self.start.take() {
                        if segment.meta.sequence < start.sequence {
                            self.start = Some(start);
                            continue;
                        }
                        (segment.meta.sequence == start.sequence).then_some(start.pts_ms)
                    } else {
                        None
                    };
                    if align.is_some() {
                        // A seek replays from its keyframe: units sent
                        // before the seek must go again, so the dedup
                        // frontier does not carry across it.
                        self.sent_through = [None, None];
                    }
                    // A pause/resume replay reaches back to the window's
                    // oldest segment, most of which this producer already
                    // sent. Demuxing those again is the dominant cost of a
                    // resume cycle (measured: ~70% duty cycle), so skip
                    // whole segments behind the frontier both tracks have
                    // sent through. The frontier segment itself is still
                    // demuxed (its tail is unsent) and per-unit dedup in
                    // `feed_units` skips what already went.
                    let resume_seq = match (
                        self.sent_through[0].map(|(seq, _)| seq),
                        self.sent_through[1].map(|(seq, _)| seq),
                    ) {
                        (Some(v), Some(a)) => Some(v.min(a)),
                        _ => None,
                    };
                    if resume_seq.is_some_and(|seq| segment.meta.sequence < seq) {
                        continue;
                    }
                    if align.is_none() && self.takes_over(sequence).await {
                        continue;
                    }
                    match self.feed(segment, align).await {
                        Outcome::Done => self.fed_through = Some(sequence),
                        Outcome::Closed => break,
                        Outcome::Paused => {
                            self.wait_for_room().await;
                            self.reregister();
                        }
                        Outcome::Switch => self.switch(),
                    }
                }
                SegmentMessage::Discontinuity => self.reset_timeline(),
                SegmentMessage::Prefetch(segment) => {
                    if self.ahead.len() == AHEAD_MAX {
                        self.ahead.pop_front();
                    }
                    self.ahead.push_back(segment);
                }
                SegmentMessage::Ad => self.forget_order(),
            }
        }
        debug!(channel = self.key.channel, "media: lane producer stopped");
    }

    /// The stream starts over: another clock, and sequence numbers that say
    /// nothing about the ones before.
    ///
    /// A discontinuity that only marks a segment resets its clock alone. What was
    /// sent of the segment stays recorded: a segment that is replayed after a
    /// pause resets its clock again, and its first units must not go twice.
    fn reset_timeline(&mut self) {
        self.demux.reset();
        self.config.interrupt();
        self.sent_through = [None, None];
        self.forget_order();
    }

    /// Takes a new order, or drops one that was called off, and looks at what
    /// has arrived of the new quality. `false` when there is none.
    fn follow_orders(&mut self) -> bool {
        if self.switching.state.get() != SwitchState::Waiting {
            if let Some(incoming) = self.incoming.take() {
                incoming.stream.close_registration();
            }
            return false;
        }
        if let Some(order) = self.switching.order.take()
            && let SwitchSource::Pipeline(consumer) = order.source
        {
            let stream = SegmentStream::register(consumer.slot, true, &consumer.reader_wake);
            // Without a stream the pipeline is gone, and the owner gives up on
            // it after a while.
            self.incoming = stream.map(|stream| Incoming {
                stream,
                wake: consumer.wake,
                vod: consumer.vod,
                lane: order.lane,
                ids: order.ids,
                config: order.config,
                urgent: order.urgent,
                missed: 0,
            });
        }
        if let Some(incoming) = &mut self.incoming {
            incoming.stream.pull();
        }
        self.incoming.is_some()
    }

    /// Whether the new quality can go on at `sequence`.
    fn can_switch(&mut self, sequence: Option<u64>) -> bool {
        if !self.follow_orders() {
            return false;
        }
        let Some(incoming) = &self.incoming else {
            return false;
        };
        let Some(sequence) = sequence else {
            return !incoming.stream.held.is_empty();
        };
        if incoming.urgent || incoming.missed > MISSED_MAX {
            return incoming.stream.reaches(sequence.saturating_sub(1), true);
        }
        let growing = self.demux.shared_anchor.is_some();
        incoming.stream.reaches(sequence, growing)
    }

    /// Goes on with the new quality at `sequence`, which the old one has now. The
    /// new one may have it a moment later, and is waited for as long as the client
    /// has enough to play. `false` when the old one has to go on.
    async fn takes_over(&mut self, sequence: u64) -> bool {
        if self.start.is_some() || self.next_sequence() != Some(sequence) || !self.follow_orders() {
            return false;
        }
        let now = Instant::now();
        let spare = self.handle.buffered_ahead_ms(now).saturating_sub(SPARE_MS);
        let until = now + Duration::from_millis(spare).min(SWITCH_WAIT);
        while !self.can_switch(Some(sequence)) {
            let Some(incoming) = self.incoming.as_mut().filter(|next| !next.urgent) else {
                return false;
            };
            let left = until.saturating_duration_since(Instant::now());
            let arrives = compio::time::timeout(left, incoming.stream.arrives());
            if !matches!(or_stop(&self.stop, arrives).await, Some(Ok(true))) {
                incoming.missed += 1;
                return false;
            }
        }
        self.switch();
        true
    }

    /// Whether the new quality's archive can go on at `cursor`.
    fn can_switch_replay(&mut self, cursor: u64) -> bool {
        if !self.follow_orders() {
            return false;
        }
        let Some(incoming) = &mut self.incoming else {
            return false;
        };
        incoming.vod.as_mut().is_some_and(|vod| {
            vod.follow();
            vod.live_start_ms()
                .is_some_and(|start| cursor >= start || vod.dvr.chunk_at(cursor).is_some())
        })
    }

    /// The segment the lane goes on with: the one after the last, or the one it
    /// has sent a part of.
    fn next_sequence(&self) -> Option<u64> {
        let sent = self.sent_through.iter().flatten().map(|(seq, _)| *seq);
        match (sent.max(), self.fed_through) {
            (None, fed) => fed.map(|fed| fed + 1),
            (Some(sent), Some(fed)) if fed >= sent => Some(fed + 1),
            (Some(sent), _) => Some(sent),
        }
    }

    /// Goes on with the new quality.
    fn switch(&mut self) {
        let next = self.next_sequence();
        let Some(incoming) = self.incoming.take() else {
            return;
        };
        std::mem::replace(&mut self.stream, incoming.stream).close_registration();
        if self.replaying {
            // The replay ends with a new registration, which starts over.
            self.stream.held.clear();
        } else if let Some(next) = next {
            self.stream.skip_to(next);
            self.fed_through = next.checked_sub(1);
        }
        self.ahead.clear();
        self.prefetched_through = None;
        self.vod = incoming.vod;
        self.wake = incoming.wake;
        self.go_on_as(incoming.lane, incoming.ids, incoming.config);
    }

    /// The new quality of a past broadcast, if one was asked for. The lane has
    /// changed to it then.
    fn take_past(&mut self) -> Option<Rc<Past>> {
        let order = self.switching.order.take()?;
        let SwitchSource::Past(past) = order.source else {
            return None;
        };
        self.go_on_as(order.lane, order.ids, order.config);
        Some(past)
    }

    /// What follows is the new quality, under a lane number of its own.
    fn go_on_as(&mut self, lane: u64, ids: Rc<Cell<u64>>, config: ConfigSink) {
        self.sent_through = [None, None];
        self.video_gap = false;
        let sent = self.handle.sent_by_track();
        self.rejoin = Some(Rejoin {
            sent_ms: sent.map(|sent| Some(sent? + self.missing_ms)),
            video_from: 0,
        });
        self.demux.change_quality();
        self.expected = self
            .sent_config
            .take()
            .map(|(config, _)| (config.video.is_some(), config.audio.is_some()));
        self.config = config;
        let lane = u16::try_from(lane).unwrap_or(u16::MAX);
        self.packer = Packer::for_lane(lane, ids.get(), self.sink.budget());
        self.ids = ids;
        self.switching.state.set(SwitchState::Done);
        debug!(
            channel = self.key.channel,
            lane, "media: the lane goes on in another quality"
        );
    }

    /// Drops the prefetch bookkeeping when the sequence stops being one run.
    fn forget_order(&mut self) {
        self.ahead.clear();
        self.fed_through = None;
        self.prefetched_through = None;
    }

    /// Feeds the prefetches that are next in line, each as it downloads. The
    /// playlist only lists a segment once it is complete, a segment's length
    /// after its bytes began arriving. MPEG-TS only, and only once a whole
    /// segment has anchored the clock.
    async fn feed_ahead(&mut self) {
        while let Some(next) = self.fed_through.map(|fed| fed + 1) {
            while self
                .ahead
                .front()
                .is_some_and(|segment| segment.meta.sequence < next)
            {
                self.ahead.pop_front();
            }
            if self.start.is_some() || self.demux.shared_anchor.is_none() {
                return;
            }
            // A prefetch behind a discontinuity waits for its playlist entry:
            // only a whole segment can anchor the new clock.
            let Some(segment) = self
                .ahead
                .pop_front_if(|segment| segment.meta.sequence == next && !segment.discontinuity)
            else {
                return;
            };
            if self.takes_over(next).await {
                return;
            }
            let Some(reader) = segment.data.open() else {
                return;
            };
            match self.feed_growing(segment.meta, reader.clone()).await {
                // The download gave up. The scheduler fetches the segment again
                // once the playlist lists it, and that copy has the rest.
                Outcome::Done if reader.is_failed() => return,
                Outcome::Done => {
                    self.fed_through = Some(next);
                    self.prefetched_through = Some(next);
                }
                Outcome::Closed => return,
                Outcome::Switch => {
                    self.switch();
                    return;
                }
                // The window replay covers it once the playlist lists it.
                Outcome::Paused => {
                    self.ahead.clear();
                    self.wait_for_room().await;
                    self.reregister();
                    return;
                }
            }
        }
    }

    /// [`Self::feed`] for a segment that is still downloading.
    async fn feed_growing(&mut self, meta: SegmentMeta, mut reader: Reader) -> Outcome {
        let Some(mut source) = self.demux.source.take() else {
            return Outcome::Closed;
        };
        if !source.begin() {
            self.demux.source = Some(source);
            return Outcome::Closed;
        }
        let mut seen = [0; 2];
        let mut taken = 0;
        let outcome = loop {
            let Some(view) = or_stop(&self.stop, reader.next_view(&self.wake)).await else {
                break Outcome::Closed;
            };
            if let Some(view) = &view {
                source.push(view.as_init());
            } else {
                source.finish();
            }
            let units = source.access_units_from(taken);
            if units.len() > 0 {
                taken += units.len();
                self.announce(&source, Container::Ts, view.is_none());
                let outcome = self
                    .feed_units(
                        units,
                        &mut seen,
                        meta.sequence,
                        meta.start_ms.get(),
                        None,
                        Container::Ts,
                    )
                    .await;
                if !matches!(outcome, Outcome::Done) {
                    break outcome;
                }
            }
            if view.is_none() {
                self.rejoin = None;
                break Outcome::Done;
            }
        };
        self.demux.source = Some(source);
        outcome
    }

    /// How far past the playhead this lane sends. The live edge paces itself;
    /// the VOD arrives as fast as it downloads and would overrun the client.
    fn ahead_ms(&self) -> u32 {
        let buffer = self.handle.buffer_ms();
        if self.replaying {
            buffer.max(self.handle.media_in_ms(VOD_AHEAD_MS))
        } else {
            buffer
        }
    }

    /// Whether the lane was closed or replaced. The stop channel is what says
    /// so for good: the handle only ever closes the first registration.
    fn stopped(&self) -> bool {
        self.stream.is_closed() || self.stop.is_disconnected()
    }

    /// A stopped producer must not register again, or it would live on.
    fn reregister(&mut self) {
        if !self.stopped() {
            self.stream.reregister();
        }
    }

    /// Serves the VOD from `from_ms` until the live window covers the rest,
    /// then registers again so the window replays. `false` when the VOD had
    /// nothing to add, which leaves the lane as it was.
    async fn replay_vod(&mut self, from_ms: u64, mut align: Option<u64>) -> bool {
        let Some(mut vod) = self.vod.take() else {
            return false;
        };
        let mut cursor = from_ms;
        let mut map = None;
        while let Some(Some(chunk)) = or_stop(&self.stop, vod.chunk_before_live(cursor)).await {
            let mut init = None;
            if chunk.map != map
                && let Some(wanted) = &chunk.map
            {
                let fetch = Box::pin(crate::disk::fetch_map(&vod.client, wanted));
                match or_stop(&self.stop, fetch).await {
                    Some(Ok(bytes)) => init = Some(bytes),
                    Some(Err(error)) => {
                        warn!(%error, "media: VOD init fetch failed");
                        break;
                    }
                    None => break,
                }
            }
            map.clone_from(&chunk.map);
            let reader = if let Some(reader) = vod.sought.take(&chunk.url) {
                reader
            } else {
                let Ok((writer, reader)) =
                    Spool::open_with_cap(&vod.arena, &vod.wakes, DVR_SLOTS_MAX)
                else {
                    warn!("media: VOD spool allocation failed");
                    break;
                };
                let fetch = FetchRequest {
                    url: chunk.url.into(),
                    map: chunk.map,
                    writer,
                    span: debug_span!("vod chunk", sequence = chunk.meta.sequence),
                    done: None,
                };
                let queued = or_stop(&self.stop, vod.downloaders.send(fetch)).await;
                if !matches!(queued, Some(Ok(()))) {
                    break;
                }
                reader
            };
            // Only now does the lane change: a replay that cannot start leaves
            // it to go on with the live window.
            if !self.replaying {
                self.replaying = true;
                self.start = None;
                self.sent_through = [None, None];
            }
            if let Some(init) = init {
                self.demux.set_init(init);
            }
            // `reader` never advances: a paused chunk is fed again from a
            // fresh copy, and the dedup skips what already went.
            let mut switch = false;
            loop {
                self.drain_live().await;
                let segment = LiveSegment {
                    meta: chunk.meta,
                    data: reader.clone().into(),
                    discontinuity: false,
                };
                match self.feed(segment, align).await {
                    Outcome::Paused => self.wait_for_room().await,
                    Outcome::Done | Outcome::Closed => break,
                    Outcome::Switch => {
                        switch = true;
                        break;
                    }
                }
                if self.stopped() {
                    break;
                }
            }
            // Past a chunk that could not be played, too: it is not going to be
            // any better the next time.
            cursor = cursor.max(chunk.meta.end_ms().get());
            // Only the chunk a seek landed in starts at a keyframe inside it.
            align = None;
            if self.stopped() {
                break;
            }
            if switch {
                // Back to the chunk that was cut short.
                let sent = self.handle.sent_by_track();
                cursor = sent.into_iter().flatten().min().unwrap_or(cursor);
            } else {
                switch = self.can_switch_replay(cursor);
            }
            if switch {
                self.switch();
                map = None;
                match self.vod.take() {
                    Some(next) => vod = next,
                    None => break,
                }
            }
        }
        vod.following = None;
        self.vod = Some(vod);
        let served = std::mem::take(&mut self.replaying);
        if served {
            self.vod_floor_ms = cursor;
            // Chunk and live sequence numbers are unrelated.
            self.sent_through = [None, None];
            self.reregister();
        }
        served
    }

    /// Drops what the live registration queued, so it pins no spools. Outside
    /// a VOD replay, inits and discontinuities still apply to the demuxer.
    async fn drain_live(&mut self) {
        while let Some(message) = self.stream.try_next() {
            match message {
                SegmentMessage::Init { reader } if !self.replaying => {
                    self.read_init(reader).await;
                }
                SegmentMessage::Discontinuity if !self.replaying => self.reset_timeline(),
                _ => {}
            }
        }
    }

    /// Reads the whole of one spool into [`Self::segment`].
    ///
    /// `false` means the lane was closed while reading.
    async fn read_segment(&mut self, reader: &mut Reader) -> bool {
        self.segment.clear();
        loop {
            match or_stop(&self.stop, reader.next_view(&self.wake)).await {
                Some(Some(view)) => self.segment.extend_from_slice(view.as_init()),
                Some(None) => return true,
                None => return false,
            }
        }
    }

    async fn read_init(&mut self, mut reader: Reader) {
        if !self.read_segment(&mut reader).await {
            return;
        }
        let bytes = std::mem::take(&mut self.segment);
        debug!(bytes = bytes.len(), "media: init segment");
        // The sample-entry framing and the codec records are in the init
        // segment, so any source built before it is stale.
        self.demux.set_init(bytes);
    }

    /// Demuxes one segment and feeds its access units.
    ///
    /// `align` is the keyframe a seek starts at, when this is the segment that
    /// holds it.
    async fn feed(&mut self, segment: LiveSegment, align: Option<u64>) -> Outcome {
        let LiveSegment {
            meta,
            data,
            discontinuity,
        } = segment;
        let Some(mut reader) = data.open() else {
            return Outcome::Done;
        };
        if !self.read_segment(&mut reader).await {
            return Outcome::Closed;
        }
        self.feed_read(meta.sequence, meta.start_ms.get(), discontinuity, align)
            .await
    }

    /// [`Self::feed`] for the segment that [`Self::segment`] holds.
    async fn feed_read(
        &mut self,
        sequence: u64,
        start_ms: u64,
        discontinuity: bool,
        align: Option<u64>,
    ) -> Outcome {
        if discontinuity {
            self.demux.reset();
            self.config.interrupt();
        }
        let Some(container) = Container::detect(&self.segment) else {
            warn!(
                channel = self.key.channel,
                "media: unknown segment container"
            );
            return Outcome::Done;
        };
        let previous = self.demux.source.as_ref().map(SegmentSource::container);
        if previous != Some(container) {
            let init = self.demux.init.as_deref();
            match SegmentSource::new(container, init) {
                Ok(source) => {
                    if !self.demux.set_source(source) {
                        self.config.interrupt();
                    }
                }
                Err(error) => {
                    warn!(%error, "media: cannot demux this segment");
                    return Outcome::Done;
                }
            }
        }
        let Some(mut source) = self.demux.source.take() else {
            return Outcome::Done;
        };
        if let Err(error) = source.feed(&self.segment) {
            warn!(%error, "media: segment refused");
            self.demux.source = Some(source);
            return Outcome::Done;
        }
        // Both clocks are anchored before the configuration goes out, because it
        // carries the video's.
        for track in [Track::Video, Track::Audio] {
            if let Some(unit) = first_on_clock(&source, track) {
                self.demux.offset(container, unit, start_ms);
            }
        }
        if align.is_none() && self.joins_after(sequence, container).await {
            debug!(
                channel = self.key.channel,
                sequence, "media: joining at the segment after this one"
            );
            self.demux.source = Some(source);
            return Outcome::Done;
        }
        if let Some(mut rejoin) = self.rejoin
            && let Some(sent) = rejoin.sent_ms[slot(Track::Video)]
        {
            let video = |unit: &AccessUnit<'_>| unit.track == Track::Video;
            rejoin.video_from = 0;
            for (index, unit) in (0..).zip(source.access_units().filter(video)) {
                if unit.keyframe && self.media_ms(unit, start_ms, container) <= sent {
                    rejoin.video_from = index;
                }
            }
            self.rejoin = Some(rejoin);
        }
        self.announce(&source, container, true);
        // The iterator borrows the source, which is out of `self` for exactly
        // this reason: packing needs `self` mutably.
        let outcome = self
            .feed_units(
                source.access_units(),
                &mut [0; 2],
                sequence,
                start_ms,
                align,
                container,
            )
            .await;
        self.demux.source = Some(source);
        if matches!(outcome, Outcome::Done) {
            self.rejoin = None;
        }
        outcome
    }

    /// Whether a lane that has sent nothing yet can start with the segment after
    /// `sequence`, which is being broadcast now. That is a segment closer to
    /// live, and `sequence` was only needed for its clock. Waits up to
    /// [`JOIN_WAIT`] for it to begin to arrive.
    async fn joins_after(&mut self, sequence: u64, container: Container) -> bool {
        if container != Container::Ts
            || self.live_anchored
            || self.replaying
            || self.rejoin.is_some()
            || self.handle.has_sent()
        {
            return false;
        }
        self.stream.pull();
        let held = self.stream.held.iter().filter_map(|message| match message {
            SegmentMessage::Prefetch(segment) => Some(segment),
            _ => None,
        });
        let next = self
            .ahead
            .iter()
            .chain(held)
            .find(|next| next.meta.sequence == sequence + 1 && !next.discontinuity);
        let Some(mut reader) = next.and_then(|next| next.data.open()) else {
            return false;
        };
        let arrives = compio::time::timeout(JOIN_WAIT, reader.next_view(&self.wake));
        matches!(or_stop(&self.stop, arrives).await, Some(Ok(Some(_)))) && !reader.is_failed()
    }

    /// Sends the configuration ahead of the access units that need it, and
    /// sizes the packer to the carrier.
    ///
    /// `whole` says that the segment has nothing more to tell.
    fn announce(&mut self, source: &SegmentSource, container: Container, whole: bool) {
        // The configuration this segment proved, sent before its access
        // units are offered. A source that knows neither track yet (the
        // first TS segment before its parameter sets) sends nothing, and
        // the units it still offers are held by the client until the
        // segment that completes the config.
        //
        // The origin is this producer's anchor offset, the sound's where there is
        // no picture, so the client can
        // report consumed positions in broadcast ms. The client keeps its
        // decoders when only the origin changes.
        let (video, audio) = source.configs();
        let track = if video.is_some() {
            Track::Video
        } else {
            Track::Audio
        };
        let origin_ms = self
            .demux
            .offset_of(track, container)
            .or_else(|| self.sent_config.as_ref().and_then(|(_, origin)| *origin));
        let unchanged = self.sent_config.as_ref().is_some_and(|(sent, origin)| {
            sent.video.as_ref() == video && sent.audio.as_ref() == audio && *origin == origin_ms
        });
        let waits = !whole
            && self.expected.is_some_and(|(had_video, had_audio)| {
                (had_video && video.is_none()) || (had_audio && audio.is_none())
            });
        if (video.is_some() || audio.is_some()) && !unchanged && !waits {
            self.expected = None;
            let mut config = StreamConfig {
                video: video.cloned(),
                audio: audio.cloned(),
            };
            self.sent_config = Some((config.clone(), origin_ms));
            config.set_origin_ms(origin_ms);
            self.config.send(&config);
        }
        // The carrier's budget is per path and moves with PMTU discovery, so it
        // is read here rather than once for the life of the connection. The
        // datagram buffer follows it.
        let budget = self.sink.budget();
        self.packer.set_datagram_budget(budget);
        if self.datagram.len() < budget {
            self.datagram.resize(budget, 0);
        }
    }

    /// Packs and offers every access unit of one segment. `seen` counts each
    /// track's units, across calls for one segment.
    async fn feed_units(
        &mut self,
        units: AccessUnits<'_>,
        seen: &mut [u64; 2],
        sequence: u64,
        segment_ms: u64,
        align: Option<u64>,
        container: Container,
    ) -> Outcome {
        for unit in units {
            let slot = slot(unit.track);
            let idx = seen[slot];
            seen[slot] += 1;
            if self.stopped() {
                return Outcome::Closed;
            }
            if self.must_switch(sequence) {
                return Outcome::Switch;
            }
            // The anchor is taken before the seek filter: it is the mapping for
            // the whole track, and the units before the keyframe are still part
            // of the segment's clock.
            let media_ms = self.media_ms(unit, segment_ms, container);
            if !self.live_anchored {
                self.live_anchored = true;
                // Only when the estimate is still unanchored: a lane the
                // app already placed (positioned open) must not have its
                // playhead reset to this segment's first unit.
                let unanchored = self
                    .handle
                    .playback()
                    .is_none_or(|playback| playback.position_ms() == 0);
                if align.is_none() && self.start.is_none() && unanchored {
                    // A live open: the estimate was anchored at attach time
                    // to the pipeline position then — zero when this very
                    // open spawned the pipeline and nothing had published
                    // yet. The first access unit's own broadcast time is
                    // the anchor the push rule needs; without it the lane
                    // sits Paused until wall-clock playhead catches up
                    // with a broadcast that may be an hour in. (A seek
                    // open anchors in `app`, at its keyframe.)
                    tracing::info!(target: "media", sequence, media_ms, segment_ms, "live anchor set at first access unit");
                    self.handle.begin_at(
                        Start {
                            sequence,
                            pts_ms: media_ms,
                        },
                        Some(segment_ms),
                        Instant::now(),
                    );
                }
            }
            // A seek starts at the located keyframe. What precedes it is the
            // part of the broadcast the client discards, so it is never sent —
            // and it is not loss, so it is not counted as a drop.
            if let Some(start) = align
                && media_ms < start
            {
                continue;
            }
            if self
                .rejoin
                .is_some_and(|rejoin| rejoin.skips(unit.track, idx, media_ms))
            {
                continue;
            }
            let now = Instant::now();

            // The push rule first: a paused lane does not read at all, so
            // nothing here is a drop.
            if !self.handle.may_send_within(now, self.ahead_ms()) {
                return Outcome::Paused;
            }
            // A replayed window starts with what this lane already has.
            // Dedup keys on demux order — (segment, per-track index) —
            // because video pts are non-monotonic in decode order and a
            // scalar pts frontier would skip B-frames behind a P-frame.
            // Until this producer has sent anything on a track (a fresh
            // producer on a lane a previous one served), the handle's pts
            // frontier is the only record; it can only over-skip within
            // the first segment it serves.
            let already = match self.sent_through[slot] {
                Some((seq, through)) => sequence < seq || (sequence == seq && idx <= through),
                None => self.rejoin.is_none() && self.handle.already_sent(unit.track, media_ms),
            };
            if already {
                continue;
            }
            // An access unit the playhead has passed is superseded whole.
            if !self.replaying && self.handle.superseded(media_ms, now) {
                self.handle.note_drop(unit.track);
                // Deliberately dropped for good (the playhead never goes
                // back): advance the frontier so replays skip it by index
                // instead of re-counting it as superseded every cycle.
                self.sent_through[slot] = Some((sequence, idx));
                if unit.track == Track::Video {
                    self.video_gap = true;
                }
                continue;
            }
            // A supersede drop punched a hole in the video stream:
            // hold every video unit until the next keyframe, instead
            // of shipping frames whose references were dropped.
            if unit.track == Track::Video && self.video_gap {
                if unit.keyframe {
                    self.video_gap = false;
                } else {
                    self.handle.note_drop(unit.track);
                    self.sent_through[slot] = Some((sequence, idx));
                    continue;
                }
            }

            let priority = Priority::of(unit.track.class(), self.handle.at_edge(now));
            self.packer.set_next_id(self.ids.get());
            let packed = self.packer.pack(unit, &mut self.scratch);
            self.ids.set(self.packer.next_id());
            let fragments = match packed {
                Ok(fragments) => fragments,
                Err(error) => {
                    warn!(%error, "media: access unit refused");
                    continue;
                }
            };
            for fragment in fragments {
                let Ok(written) = fragment.encode_datagram(&mut self.datagram) else {
                    warn!("media: fragment does not encode");
                    continue;
                };
                // Audio is sent twice rather than retransmitted: +16 KB/s buys
                // near-zero loss without a round trip, and a round trip is the
                // only thing that could make it late (`notes/riffle.md`,
                // "Audio"). The copy is identical, so a receiver that gets both
                // sees one object twice and one that loses either is whole.
                let copies = if unit.track == Track::Audio { 2 } else { 1 };
                for _ in 0..copies {
                    self.handle.wait_begins(Instant::now());
                    let offer = self.sink.offer(priority, &self.datagram[..written]);
                    // A seek may have placed the lane anew while this waited, and
                    // the counters below are the next producer's by then.
                    if or_stop(&self.stop, offer).await.is_none() {
                        return Outcome::Closed;
                    }
                    self.handle.wait_ends(Instant::now());
                }
            }
            self.handle
                .note_sent(unit.track, media_ms.saturating_sub(self.missing_ms));
            self.sent_through[slot] = Some((sequence, idx));
        }
        Outcome::Done
    }

    /// Whether the rest of the segment being fed should come from the new
    /// quality already.
    fn must_switch(&mut self, sequence: u64) -> bool {
        if self.switching.state.get() == SwitchState::Idle && self.incoming.is_none() {
            return false;
        }
        // A past broadcast changes between two pieces only.
        let order = self.switching.order.borrow();
        let is_past = |order: &SwitchOrder| matches!(order.source, SwitchSource::Past(_));
        if order.as_ref().is_some_and(is_past) {
            return false;
        }
        drop(order);
        let ready = if self.replaying {
            let sent = self.handle.sent_by_track().into_iter().flatten().min();
            sent.is_some_and(|sent| self.can_switch_replay(sent))
        } else {
            self.start.is_none() && self.can_switch(Some(sequence))
        };
        ready
            && self
                .incoming
                .as_ref()
                .is_some_and(|incoming| incoming.urgent)
    }

    /// Maps one access unit onto the broadcast's millisecond timeline.
    fn media_ms(&mut self, unit: AccessUnit<'_>, segment_ms: u64, container: Container) -> u64 {
        let offset = self.demux.offset(container, unit, segment_ms);
        let media = i64::try_from(unit.pts_ms()).unwrap_or(0) + offset;
        u64::try_from(media).unwrap_or(0)
    }

    /// Stops demuxing until the push rule allows more, then registers again.
    ///
    /// The registration STAYS in place while paused: incoming segment
    /// messages are drained and dropped (the scheduler's lossy queue
    /// drops what the drain misses, and dropping a message frees its
    /// spool reader). Closing the registration instead let the
    /// scheduler park — an empty reader set with a paused producer is
    /// indistinguishable from a pipeline nobody watches — and parking
    /// clears its window, so each resume restarted from the edge with
    /// a pts gap and seconds of fetch latency (measured: ~15–20 s
    /// supply freezes at lane open, underruns in the hundreds,
    /// `live_edge_ms` pinned at 0 while parked). Init and
    /// discontinuity messages still apply, so the demux state is
    /// current when the backlog replay on resume reaches the frontier.
    async fn wait_for_room(&mut self) {
        // Resume only once the buffer has drained a margin below full.
        // Resuming at the exact threshold replays the retained window to
        // send a handful of units, pauses again, and repeats — measured
        // at ~1 AU per replay cycle. The margin amortizes the replay
        // over seconds of media.
        loop {
            // Both follow the rate, which can change while this waits.
            let buffer = u64::from(self.ahead_ms());
            let margin = u64::from(self.handle.media_in_ms(2_000));
            let resume_below = buffer.saturating_sub((buffer / 4).min(margin));
            let now = Instant::now();
            if self.handle.buffered_ahead_ms(now) < resume_below {
                break;
            }
            self.drain_live().await;
            let sleep = compio::time::sleep(self.pause_for(now, resume_below));
            if or_stop(&self.stop, sleep).await.is_none() {
                return;
            }
        }
    }

    /// How long the playhead needs to advance before one more access unit fits.
    fn pause_for(&self, now: Instant, resume_below: u64) -> Duration {
        let ahead = self.handle.buffered_ahead_ms(now);
        // The playhead advances by wall clock, so this is a deadline and not a
        // guess: the buffer is a duration of media and the rate is how fast the
        // client consumes it.
        let needed = ahead.saturating_sub(resume_below).saturating_add(1);
        Duration::from_millis(needed)
            .div_f32(self.handle.rate())
            .clamp(Duration::from_millis(20), PAUSE_RECHECK)
    }
}

/// The unit that anchors `track`'s clock: the first of the track, or of any
/// track when they share one.
fn first_on_clock(source: &SegmentSource, track: Track) -> Option<AccessUnit<'_>> {
    source
        .access_units()
        .find(|unit| unit.track == track || source.container() == Container::Ts)
}

/// Serves one pipeline's consumer registrations from a test's own segments.
///
/// A stand-in for the scheduler: it adopts every registration it is handed and
/// forwards what the test publishes, so the media lane is exercised end to end
/// over the real carrier without a playlist server. `consumers` counts the live
/// registrations, which is how a test sees a lane unregister.
///
/// It also keeps the pipeline's retained window, which the real scheduler
/// fills: `place` and a seek read it, and a lane that registers with `backlog`
/// is replayed from it. There is no map here, so this covers MPEG-TS fixtures.
#[cfg(all(test, not(miri)))]
pub fn spawn_fixture_feed(
    receive: kanal::Receiver<ConsumerRegistration>,
    source: kanal::AsyncReceiver<SegmentMessage>,
    consumers: Rc<Cell<usize>>,
    live_window: Rc<RefCell<Vec<LiveSegment>>>,
) {
    compio::runtime::spawn(async move {
        let mut sinks: Vec<kanal::Sender<SegmentMessage>> = Vec::new();
        while let Ok(message) = source.recv().await {
            while let Ok(Some(registration)) = receive.try_recv() {
                // A lane that is starting behind the edge — a paused producer
                // or one a seek placed — replays the window, exactly as the
                // scheduler's own adoption does.
                if registration.backlog {
                    for segment in live_window.borrow().iter() {
                        let _ = registration
                            .tx
                            .try_send(SegmentMessage::Segment(segment.clone()));
                    }
                }
                sinks.push(registration.tx);
                consumers.set(consumers.get() + 1);
            }
            if let SegmentMessage::Segment(segment) = &message {
                live_window.borrow_mut().push(segment.clone());
            }
            sinks.retain(|sink| {
                let forwarded = match &message {
                    SegmentMessage::Segment(segment) => {
                        sink.try_send(SegmentMessage::Segment(segment.clone()))
                    }
                    _ => Ok(false),
                };
                if forwarded.is_ok() {
                    // `Ok(false)` is a full queue: the real scheduler's lossy
                    // consumer drops the message and keeps the producer.
                    true
                } else {
                    consumers.set(consumers.get().saturating_sub(1));
                    false
                }
            });
        }
    })
    .detach();
}

#[cfg(all(test, not(miri)))]
mod tests {
    use siphon_shared::riffle::FrameDecoder;
    use siphon_shared::riffle::PlaybackPosition;
    use siphon_shared::riffle::StreamPlayback;
    use siphon_shared::riffle::VideoCodec;
    use siphon_shared::riffle::codec::FrameClass;
    use siphon_shared::riffle::object::Object;

    use super::*;
    use crate::arena::ArenaSet;
    use crate::lane::Lanes;
    use crate::media::SegmentMeta;
    use crate::media::dvr::DvrTimeline;
    use crate::spool::Spool;
    use crate::spool::WakeSet;
    use crate::spool::Writer;
    use crate::testing::fixture;
    use crate::testing::run;
    use crate::testing::ts::segment as ts_segment;

    /// A sink that keeps what a producer offers, so a decision can be checked
    /// without a carrier in the way.
    #[derive(Default)]
    struct Collector {
        offered: RefCell<Vec<(Priority, Vec<u8>)>>,
        budget: Cell<usize>,
        /// The queue is full: an offer waits.
        full: Cell<bool>,
        /// The offers taken before the queue is full.
        room: Cell<Option<usize>>,
        space: WakeList,
    }

    impl Collector {
        fn with_budget(budget: usize) -> Rc<Self> {
            Rc::new(Self {
                budget: Cell::new(budget),
                ..Self::default()
            })
        }

        fn count(&self) -> usize {
            self.offered.borrow().len()
        }

        fn offered(&self) -> Vec<(Priority, Vec<u8>)> {
            self.offered.borrow().clone()
        }

        /// The milliseconds of what was sent under one lane number.
        fn sent_ms(&self, lane: u16) -> Vec<i64> {
            self.offered
                .borrow()
                .iter()
                .filter_map(|(_, datagram)| {
                    let object = Object::decode_datagram(datagram).expect("an object");
                    let pts = object.payload[..8].try_into().expect("a timestamp");
                    (object.lane == lane).then(|| i64::from_be_bytes(pts) / 90)
                })
                .collect()
        }
    }

    impl Sink for Collector {
        fn budget(&self) -> usize {
            self.budget.get()
        }

        async fn offer(&self, priority: Priority, datagram: &[u8]) {
            poll_fn(|context| {
                self.space.park(context);
                if self.full.get() || self.room.get() == Some(0) {
                    Poll::Pending
                } else {
                    Poll::Ready(())
                }
            })
            .await;
            self.room.set(self.room.get().map(|room| room - 1));
            self.offered
                .borrow_mut()
                .push((priority, datagram.to_vec()));
        }
    }

    /// Writes a whole segment into a spool and hands over its reader, with the
    /// sequence and playlist time the scheduler would give it.
    fn spooled_at(
        arena: &Rc<ArenaSet>,
        bytes: &[u8],
        sequence_num: u64,
        timestamp_ms: u64,
    ) -> LiveSegment {
        LiveSegment {
            discontinuity: false,
            meta: SegmentMeta {
                sequence: sequence_num,
                start_ms: crate::media::BroadcastMs::new(timestamp_ms),
                duration_ms: 2_000,
                pdt_ms: None,
            },
            data: Spool::filled(arena, &WakeSet::new(), bytes)
                .expect("spool")
                .into(),
        }
    }

    fn write(writer: &mut Writer, bytes: &[u8]) {
        let mut offset = 0;
        while offset < bytes.len() {
            let tail = writer.tail().expect("spool capacity");
            let len = tail.len().min(bytes.len() - offset);
            tail[..len].copy_from_slice(&bytes[offset..offset + len]);
            writer.commit(len);
            offset += len;
        }
    }

    /// One lane's producer, its sink and the scheduler's end of its segment
    /// queue — the whole media path with the carrier and the playlist replaced.
    struct Harness {
        collector: Rc<Collector>,
        lanes: Lanes,
        producer: Option<ProducerHandle>,
        /// The producer's consumer channel, as the scheduler would hold it.
        feed: kanal::Sender<SegmentMessage>,
        /// The pipeline's registration channel: a restarted producer registers
        /// again, exactly as one that the push rule stopped does.
        slot: kanal::Sender<ConsumerRegistration>,
        registrations: kanal::Receiver<ConsumerRegistration>,
        arena: Rc<ArenaSet>,
        /// The connection outbound buffer the producers' config sinks write
        /// to, so a test can read the control frames back.
        config_out: Rc<RefCell<Vec<u8>>>,
    }

    impl Harness {
        fn new(position_ms: u64, rate: f32, buffer_ms: u32, budget: usize) -> Self {
            Self::with_vod(position_ms, rate, buffer_ms, budget, None)
        }

        fn with_vod(
            position_ms: u64,
            rate: f32,
            buffer_ms: u32,
            budget: usize,
            vod: Option<Vod>,
        ) -> Self {
            let key = StreamKey::new(1, None);
            let mut lanes = Lanes::default();
            lanes.open(
                key.clone(),
                StreamPlayback {
                    position: PlaybackPosition::Absolute {
                        pts_ms: position_ms,
                    },
                    rate,
                    buffer_ms,
                    adaptive: false,
                    height: None,
                    less: 0,
                    transcodes: false,
                    focused: false,
                },
                position_ms,
                None,
                Instant::now(),
            );
            let handle = lanes.handle(&key).expect("the lane opened");
            let (slot, registrations) = kanal::unbounded();
            let collector = Collector::with_budget(budget);
            let config_out: Rc<RefCell<Vec<u8>>> = Rc::new(RefCell::new(Vec::new()));
            let (producer, feed) =
                spawn_producer(&slot, &registrations, &collector, &config_out, handle, vod);
            Self {
                collector,
                lanes,
                producer: Some(producer),
                feed,
                slot,
                registrations,
                arena: Rc::new(ArenaSet::new()),
                config_out,
            }
        }

        /// The configurations the producers sent, decoded from the buffer
        /// their sinks wrote: `(lane, config)` per control frame.
        fn sent_configs(&self) -> Vec<(u16, StreamConfig)> {
            let mut decoder = FrameDecoder::new();
            decoder.push(&self.config_out.borrow());
            let mut found = Vec::new();
            while let Some(frame) = decoder.next_frame().expect("whole frames") {
                if frame.class() != FrameClass::Control {
                    continue;
                }
                if let Ok(ServerMessage::Update(Update::StreamConfig { lane, config, .. })) =
                    codec::decode::<ServerMessage>(frame.payload())
                {
                    found.push((lane, config));
                }
            }
            found
        }

        fn handle(&self) -> LaneHandle {
            self.lanes.handle(&StreamKey::new(1, None)).expect("lane")
        }

        fn segment(&self, bytes: &[u8]) {
            self.segment_at(bytes, 1, 0);
        }

        fn segment_at(&self, bytes: &[u8], sequence_num: u64, timestamp_ms: u64) {
            let segment = spooled_at(&self.arena, bytes, sequence_num, timestamp_ms);
            let _ = self.feed.try_send(SegmentMessage::Segment(segment));
        }

        /// The `EXT-X-MAP` segment, as the scheduler delivers it before any
        /// media that needs it.
        fn init(&self, bytes: &[u8]) {
            let reader = Spool::filled(&self.arena, &WakeSet::new(), bytes).expect("spool");
            let _ = self.feed.try_send(SegmentMessage::Init { reader });
        }

        /// Stops the producer and starts another, the way a seek does: the lane
        /// is placed at `start` and a fresh producer takes it from the handle.
        fn restart(&mut self, start: Start) {
            self.restart_with(start, None);
        }

        fn restart_with(&mut self, start: Start, vod: Option<Vod>) {
            self.producer.take();
            let handle = self.handle();
            handle.begin_at(start, None, Instant::now());
            let (producer, feed) = spawn_producer(
                &self.slot,
                &self.registrations,
                &self.collector,
                &self.config_out,
                handle,
                vod,
            );
            self.feed = feed;
            self.producer = Some(producer);
        }

        fn stop(&mut self) {
            self.producer.take();
        }
    }

    /// Starts a producer and takes its registration, as the scheduler would.
    fn spawn_producer(
        slot: &kanal::Sender<ConsumerRegistration>,
        registrations: &kanal::Receiver<ConsumerRegistration>,
        collector: &Rc<Collector>,
        config_out: &Rc<RefCell<Vec<u8>>>,
        handle: LaneHandle,
        vod: Option<Vod>,
    ) -> (ProducerHandle, kanal::Sender<SegmentMessage>) {
        let key = StreamKey::new(1, None);
        let wake = ConsumerWake::new();
        if let Some(vod) = &vod {
            vod.wakes.register(&wake);
        }
        let producer = LaneProducer::spawn(
            key.clone(),
            handle,
            LaneConsumer {
                slot: slot.clone(),
                wake,
                reader_wake: ConsumerWake::new(),
                vod,
            },
            Rc::clone(collector),
            0,
            Rc::default(),
            ConfigSink::new(
                Rc::clone(config_out),
                Rc::new(PipeSignal::default()),
                key,
                3,
            ),
        )
        .expect("the producer registers");
        let registration = registrations
            .try_recv()
            .expect("the registration is queued")
            .expect("one registration");
        (producer, registration.tx)
    }

    /// Drives the reactor until `done`, so a task can make progress.
    async fn until(mut done: impl FnMut() -> bool) {
        for _ in 0..400 {
            if done() {
                return;
            }
            compio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!("the lane did not settle");
    }

    fn ts_fixture() -> Option<Vec<u8>> {
        let path = fixture("servermock/live/000000.ts");
        if path.is_none() {
            println!("captures/ is absent; skipping a lane test");
        }
        path.map(|path| std::fs::read(path).expect("fixture"))
    }

    /// Registering signals the reader wake: a scheduler parked for want
    /// of a consumer waits on that wake and on nothing else, so a
    /// producer re-registering after a pause would sit in its channel
    /// forever without it (watch-only pipelines park; recording ones
    /// never do, because the disk consumer never deregisters).
    #[test]
    fn a_probe_crowds_when_the_delay_stays_or_packets_go_missing() {
        let start = Instant::now();
        let ms = Duration::from_millis;
        let calm = || Crowding {
            rtt: ms(30),
            lost: 5,
            slow_since: None,
        };
        // A short queue is a burst of media.
        let mut burst = calm();
        assert!(!burst.judge(start, ms(200), 5));
        assert!(!burst.judge(start + ms(150), ms(60), 5));
        assert!(!burst.judge(start + ms(250), ms(200), 5));
        assert!(burst.judge(start + ms(450), ms(200), 5));

        let mut lossy = calm();
        assert!(!lossy.judge(start, ms(30), 15));
        assert!(lossy.judge(start, ms(30), 16));
    }

    #[test]
    fn registering_wakes_a_parked_scheduler() {
        let (slot, _registrations) = kanal::unbounded();
        let reader_wake = ConsumerWake::new();
        let stream = SegmentStream::register(slot, true, &reader_wake).expect("registers");
        assert!(
            reader_wake.take_signal(),
            "the registration signalled the parked scheduler"
        );
        drop(stream);
    }

    /// The priority rule: audio is never demoted, and an edge lane's video
    /// outranks a catch-up lane's.
    #[test]
    fn priority_is_audio_and_the_edge_first() {
        assert_eq!(Priority::of(Class::Audio, false), Priority::High);
        assert_eq!(Priority::of(Class::Audio, true), Priority::High);
        assert_eq!(Priority::of(Class::Video, true), Priority::High);
        assert_eq!(Priority::of(Class::Video, false), Priority::Low);
    }

    /// The push rule, at the producer: with a buffer far below the segment's
    /// length it stops inside the segment instead of reading all of it, and it
    /// never leaves more than the buffer ahead of the playhead.
    #[test]
    fn the_producer_stops_at_the_clients_buffer() {
        let Some(bytes) = ts_fixture() else {
            return;
        };
        let total = SegmentSource::open(&bytes, None)
            .expect("the fixture demuxes")
            .access_units()
            .len();
        run(async {
            // A 2 s segment and the smallest buffer the client may ask for.
            let mut harness = Harness::new(0, 1.0, 1_000, 1_182);
            harness.segment(&bytes);
            let handle = harness.handle();
            until(|| handle.sent_ms() > 0).await;
            until(|| handle.sent_ms() >= 900).await;
            compio::time::sleep(Duration::from_millis(100)).await;
            let now = Instant::now();
            assert!(
                handle.buffered_ahead_ms(now) <= u64::from(handle.buffer_ms()),
                "sent {} ms, playhead {} ms, buffer {}",
                handle.sent_ms(),
                handle.playhead_ms(now),
                handle.buffer_ms()
            );
            // The producer stopped *inside* the segment: what was left of it
            // was never read, so fewer access units were offered than it holds.
            let offered = harness.collector.offered();
            let mut ids: Vec<u64> = offered
                .iter()
                .map(|(_, datagram)| {
                    Object::decode_datagram(datagram)
                        .expect("a valid object header")
                        .obj_id
                })
                .collect();
            ids.dedup();
            assert_ne!(ids.len(), 0, "the lane sent something");
            assert!(
                ids.len() < total,
                "the producer packed {} of {total} access units, so it did not stop",
                ids.len()
            );
            harness.stop();
        });
    }

    /// An access unit the playhead has already passed is dropped whole and
    /// counted; nothing of it is sent.
    #[test]
    fn a_playhead_past_the_segment_drops_it() {
        let Some(bytes) = ts_fixture() else {
            return;
        };
        run(async {
            // The client is 10 s into the broadcast; this segment starts at 0.
            let mut harness = Harness::new(10_000, 1.0, 30_000, 1_182);
            harness.segment(&bytes);
            let handle = harness.handle();
            until(|| handle.dropped_video() > 0).await;
            until(|| handle.dropped_audio() > 0).await;
            assert_eq!(
                harness.collector.count(),
                0,
                "a superseded access unit is not sent at all"
            );
            let view = harness
                .lanes
                .view(&StreamKey::new(1, None), Instant::now(), None)
                .expect("lane");
            assert!(view.dropped_video > 0);
            assert_eq!(
                handle.buffered_ahead_ms(Instant::now()),
                0,
                "nothing was pushed"
            );
            harness.stop();
        });
    }

    /// The configuration rides the control queue ahead of the segment that
    /// proved it, once. After a discontinuity only the origin is another, and
    /// the client keeps its decoders.
    #[test]
    fn the_producer_sends_each_configuration_once() {
        let Some(bytes) = ts_fixture() else {
            return;
        };
        run(async {
            let mut harness = Harness::new(0, 1.0, 30_000, 1_182);
            harness.segment(&bytes);
            until(|| harness.collector.count() > 0).await;
            until(|| !harness.sent_configs().is_empty()).await;
            let configs = harness.sent_configs();
            assert_eq!(configs.len(), 1, "one configuration for the first segment");
            let (lane, config) = &configs[0];
            assert_eq!(*lane, 3, "the number the objects' headers carry");
            let video = config.video.as_ref().expect("the TS fixture has video");
            let origin_ms = video.origin_ms.expect("the origin is known from the start");
            assert_eq!(video.codec, VideoCodec::H264);
            assert_eq!(video.timescale, 90_000);
            assert!(video.width > 0 && video.height > 0);
            let audio = config.audio.as_ref().expect("and its AAC configuration");
            assert_eq!(
                audio.timescale, 90_000,
                "TS packet timestamps are 90 kHz ticks"
            );
            assert!(audio.sample_rate > 0);

            harness.segment_at(&bytes, 2, 2_000);
            compio::time::sleep(Duration::from_millis(100)).await;
            assert_eq!(harness.sent_configs().len(), 1, "nothing changed");

            // The same bytes two segments later: their clock starts over.
            let _ = harness.feed.try_send(SegmentMessage::Discontinuity);
            harness.segment_at(&bytes, 3, 4_000);
            until(|| harness.sent_configs().len() == 2).await;
            let mut again = harness.sent_configs()[1].1.clone();
            let moved = again.video.as_mut().expect("video config");
            assert_eq!(moved.origin_ms, Some(origin_ms + 4_000));
            moved.origin_ms = video.origin_ms;
            assert_eq!(&again, config);
            harness.stop();
        });
    }

    #[test]
    fn a_prefetch_is_sent_as_it_arrives_and_not_again() {
        let Some(bytes) = ts_fixture() else {
            return;
        };
        run(async {
            let mut harness = Harness::new(0, 1.0, 30_000, 1_182);
            harness.segment_at(&bytes, 1, 0);
            until(|| harness.collector.count() > 0).await;
            compio::time::sleep(Duration::from_millis(100)).await;
            let listed = harness.collector.count();

            let wakes = WakeSet::new();
            let (mut writer, reader) = Spool::open(&harness.arena, &wakes).expect("spool");
            let mut segment = spooled_at(&harness.arena, &[], 2, 2_000);
            segment.data = reader.clone().into();
            let _ = harness
                .feed
                .try_send(SegmentMessage::Prefetch(segment.clone()));
            write(&mut writer, &bytes[..bytes.len() / 2]);
            until(|| harness.collector.count() > listed).await;
            write(&mut writer, &bytes[bytes.len() / 2..]);
            drop(writer);
            compio::time::sleep(Duration::from_millis(100)).await;
            let prefetched = harness.collector.count();
            assert!(prefetched > listed);

            segment.data = reader.into();
            let _ = harness.feed.try_send(SegmentMessage::Segment(segment));
            compio::time::sleep(Duration::from_millis(100)).await;
            assert_eq!(
                harness.collector.count(),
                prefetched,
                "its playlist entry repeats it"
            );
            harness.stop();
        });
    }

    /// A new lane starts with the segment being broadcast, when some of it is
    /// there, and with the last whole one otherwise.
    #[test]
    fn a_live_open_starts_with_the_segment_that_is_arriving() {
        let Some(bytes) = ts_fixture() else {
            return;
        };
        let following = fixture("servermock/live/000001.ts").expect("the fixture after it");
        let following = std::fs::read(following).expect("fixture");
        run(async {
            for arriving in [true, false] {
                let mut harness = Harness::new(0, 1.0, 30_000, 1_182);
                let wakes = WakeSet::new();
                let (mut writer, reader) = Spool::open(&harness.arena, &wakes).expect("spool");
                if arriving {
                    write(&mut writer, &following[..following.len() / 2]);
                }
                let mut next = spooled_at(&harness.arena, &[], 8, 62_000);
                next.data = reader.into();
                harness.segment_at(&bytes, 7, 60_000);
                let _ = harness.feed.try_send(SegmentMessage::Prefetch(next));
                let handle = harness.handle();
                until(|| harness.collector.count() > 0).await;
                let first = handle.playback().expect("playback").position_ms();
                assert_eq!(first >= 61_500, arriving, "started at {first}");
                harness.stop();
            }
        });
    }

    /// A live open whose estimate anchored at zero (the pipeline was
    /// spawned by the open itself, nothing published yet) must re-anchor
    /// at the first access unit — otherwise the push rule reads the whole
    /// broadcast as already-sent buffer and the lane sits Paused until
    /// wall-clock playhead catches up with the broadcast timeline.
    #[test]
    fn a_live_open_anchors_at_the_first_access_unit() {
        let Some(bytes) = ts_fixture() else {
            return;
        };
        run(async {
            // The estimate starts at zero; the segment is a minute into
            // the broadcast.
            let mut harness = Harness::new(0, 1.0, 30_000, 1_182);
            harness.segment_at(&bytes, 7, 60_000);
            let handle = harness.handle();
            until(|| harness.collector.count() > 0).await;
            compio::time::sleep(Duration::from_millis(100)).await;
            let now = Instant::now();
            assert!(
                handle.playhead_ms(now) >= 59_000,
                "playhead anchored near the segment, got {}",
                handle.playhead_ms(now)
            );
            let view = harness
                .lanes
                .view(&StreamKey::new(1, None), now, None)
                .expect("lane");
            assert_eq!(
                view.state,
                siphon_shared::riffle::LaneState::Attached,
                "feeding, not paused a broadcast behind"
            );
            harness.stop();
        });
    }

    /// An fMP4 lane cannot demux a media segment without its init segment, and
    /// with it the access units are the same objects as MPEG-TS's.
    #[test]
    fn an_fmp4_lane_uses_the_init_segment_it_was_sent() {
        let Some(dir) = fixture("servermock-fmp4/landscape") else {
            println!("captures/ is absent; skipping the fMP4 lane test");
            return;
        };
        let init = std::fs::read(dir.join("init.mp4")).expect("init fixture");
        let bytes = std::fs::read(dir.join("live/000000.m4s")).expect("segment fixture");
        run(async {
            let mut harness = Harness::new(0, 1.0, 30_000, 1_182);
            // Media before the map is refused, not guessed at.
            harness.segment(&bytes);
            let handle = harness.handle();
            compio::time::sleep(Duration::from_millis(50)).await;
            assert_eq!(handle.sent_ms(), 0);
            assert_eq!(harness.collector.count(), 0);

            harness.init(&init);
            harness.segment(&bytes);
            until(|| handle.sent_ms() > 0).await;
            let offered = harness.collector.offered();
            let objects: Vec<_> = offered
                .iter()
                .map(|(_, datagram)| {
                    Object::decode_datagram(datagram).expect("a valid object header")
                })
                .collect();
            assert!(
                objects
                    .iter()
                    .any(|object| object.class == Class::Video
                        && object.flags.contains(Flags::KEYFRAME)),
                "the fMP4 segment opens with an IRAP"
            );
            assert!(objects.iter().any(|object| object.class == Class::Audio));
            harness.stop();
        });
    }

    /// A seek backwards restarts the producer at the segment that holds the
    /// target, not at the point it had already reached: the first video access
    /// unit it offers afterward is that segment's keyframe.
    #[test]
    fn a_seek_backwards_restarts_the_producer_at_the_containing_segment() {
        let Some(dir) = fixture("servermock-fmp4/landscape") else {
            println!("captures/ is absent; skipping the seek restart test");
            return;
        };
        let init = std::fs::read(dir.join("init.mp4")).expect("init fixture");
        let first = std::fs::read(dir.join("live/000000.m4s")).expect("segment fixture");
        let second = std::fs::read(dir.join("live/000001.m4s")).expect("segment fixture");
        // The first video access unit of the first segment, in the container's
        // own clock: what the restarted producer must reproduce exactly.
        let expected = SegmentSource::open(&first, Some(&init))
            .expect("the fixture demuxes")
            .access_units()
            .find(|unit| unit.track == Track::Video)
            .expect("the segment has video")
            .pts;
        run(async {
            // Play both segments to the end, so the lane's sent position is
            // past the seek target.
            let mut harness = Harness::new(0, 1.0, 30_000, 1_182);
            harness.init(&init);
            harness.segment_at(&first, 1, 0);
            let handle = harness.handle();
            until(|| handle.sent_ms() >= 1_900).await;
            harness.segment_at(&second, 2, 2_000);
            until(|| handle.sent_ms() >= 3_900).await;
            // Let the old producer see the stop: nothing it still holds may
            // arrive after the baseline and be mistaken for the new one's.
            harness.stop();
            until(|| harness.feed.is_closed()).await;
            let before = harness.collector.count();

            // Seek to the first segment's keyframe. The scheduler re-sends the
            // map and replays the window, as it does for a paused lane.
            let keyframe = SegmentSource::open(&first, Some(&init))
                .expect("the fixture demuxes")
                .seek_keyframe(0, 0)
                .expect("a keyframe");
            harness.restart(Start {
                sequence: 1,
                pts_ms: keyframe,
            });
            harness.init(&init);
            harness.segment_at(&first, 1, 0);
            harness.segment_at(&second, 2, 2_000);
            until(|| harness.collector.count() > before).await;

            // The first video object after the restart is the one the seek
            // named, not the one the lane had reached.
            let offered = harness.collector.offered();
            let (pts, _dts) = offered[before..]
                .iter()
                .find_map(|(_, datagram)| {
                    let object = Object::decode_datagram(datagram).expect("a valid object header");
                    (object.class == Class::Video && object.frag_offset == 0)
                        .then(|| siphon_shared::riffle::object::timestamps(object.payload))
                        .flatten()
                })
                .expect("the restarted producer offers video");
            assert_eq!(pts, expected, "the seek segment's keyframe opens it");
            assert_eq!(
                handle
                    .playback()
                    .expect("the lane has playback")
                    .position_ms(),
                keyframe,
                "the estimate moved to the keyframe with the producer"
            );
            harness.stop();
        });
    }

    /// No datagram is ever bigger than the sink's budget, however large the
    /// access unit: this is the constant the packer must not use.
    #[test]
    fn no_fragment_exceeds_the_budget_it_was_given() {
        let Some(bytes) = ts_fixture() else {
            return;
        };
        run(async {
            // Smaller than any real path, so the packer has to fragment more
            // than the reference budget would.
            let budget = 300;
            let mut harness = Harness::new(0, 1.0, 30_000, budget);
            harness.segment(&bytes);
            let handle = harness.handle();
            until(|| handle.sent_ms() > 500).await;
            let offered = harness.collector.offered();
            assert_ne!(offered.len(), 0, "the lane offered datagrams");
            let mut fragmented = false;
            for (_, datagram) in &offered {
                assert!(
                    datagram.len() <= budget,
                    "a datagram is {} bytes, past the {budget} byte budget",
                    datagram.len()
                );
                let object = Object::decode_datagram(datagram).expect("a valid object header");
                if object.frag_offset > 0 {
                    fragmented = true;
                }
                assert_eq!(
                    object.payload.len() + DATAGRAM_HEADER,
                    datagram.len(),
                    "the header and the payload are the whole datagram"
                );
            }
            assert!(
                fragmented,
                "an access unit larger than the budget must fragment"
            );
            harness.stop();
        });
    }

    /// Whether the producer's task is gone: it is the one that shares the sink.
    fn ended(harness: &Harness) -> bool {
        Rc::strong_count(&harness.collector) == 1
    }

    /// A seek stops the producer and places the lane anew. The old producer may
    /// be waiting for the carrier then, and must not report its own position into
    /// the counters the next one starts from.
    #[test]
    fn a_producer_stopped_while_it_waits_for_the_carrier_reports_nothing() {
        run(async {
            let mut harness = Harness::new(60_000, 1.0, 0, 1_182);
            harness.collector.full.set(true);
            harness.segment_at(&ts_segment(0, 5), 30, 60_000);
            compio::time::sleep(Duration::from_millis(30)).await;

            harness.stop();
            let handle = harness.handle();
            let start = Start {
                sequence: 1,
                pts_ms: 0,
            };
            handle.begin_at(start, None, Instant::now());
            harness.collector.full.set(false);
            harness.collector.space.wake_all();
            until(|| ended(&harness)).await;
            assert!(!handle.has_sent(), "the lane starts from nothing");
            assert_eq!(harness.collector.count(), 0);
        });
    }

    /// A producer that paused is on another registration than the one its handle
    /// closes, and nothing arrives on it once the broadcast is over.
    #[test]
    fn a_producer_that_registered_again_still_stops() {
        run(async {
            let mut harness = Harness::new(0, 4.0, 200, 1_182);
            harness.segment(&ts_segment(0, 5));
            let mut second = None;
            until(|| {
                second = harness.registrations.try_recv().ok().flatten();
                second.is_some()
            })
            .await;
            assert!(!ended(&harness));
            harness.stop();
            until(|| ended(&harness)).await;
        });
    }

    #[test]
    fn the_chunk_of_a_seek_is_played_once_and_only_as_itself() {
        let arena = Rc::new(ArenaSet::new());
        let chunk = || Spool::filled(&arena, &WakeSet::new(), b"bytes").expect("spool");
        let sought = SoughtChunk::default();
        sought.set("a", chunk());
        assert!(sought.take("a").is_some());
        assert!(sought.take("a").is_none());
        sought.set("a", chunk());
        assert!(sought.take("b").is_none());
        assert_eq!(arena.live_slots(), 0, "another chunk frees it");
    }

    /// The archive ends before the live window starts. The lane plays what there
    /// is of it once, and goes on with the window.
    #[test]
    fn an_archive_that_ends_early_is_replayed_once() {
        run(async {
            let arena = Rc::new(ArenaSet::new());
            let live = spooled_at(&arena, &ts_segment(20_000, 5), 11, 20_000);
            let dvr = Dvr::absent(&crate::variant::debug_variant("mock"));
            dvr.set_timeline(DvrTimeline {
                segments: vec![DvrChunk {
                    meta: SegmentMeta {
                        sequence: 1,
                        duration_ms: 10_000,
                        ..SegmentMeta::default()
                    },
                    url: "http://mock/1.ts".to_owned(),
                    map: None,
                }],
                ..DvrTimeline::default()
            });
            let (downloaders, fetches) = kanal::bounded(4);
            let vod = Vod {
                dvr,
                live_window: Rc::new(RefCell::new(vec![live.clone()])),
                client: Rc::new(Client::new()),
                arena,
                wakes: WakeSet::new(),
                downloaders: downloaders.to_async(),
                following: None,
                sought: Rc::default(),
            };
            let mut harness = Harness::with_vod(1_000, 1.0, 0, 1_182, Some(vod));
            let handle = harness.handle();
            // The lane has played the start, and then fell out of the window.
            harness.segment_at(&ts_segment(0, 10), 1, 0);
            until(|| handle.sent_ms() == 900).await;
            let _ = harness.feed.try_send(SegmentMessage::Segment(live.clone()));

            let mut fetch: Option<FetchRequest> = None;
            until(|| {
                fetch = fetches.try_recv().ok().flatten();
                fetch.is_some()
            })
            .await;
            let mut writer = fetch.expect("the chunk is fetched").writer;
            write(&mut writer, &ts_segment(0, 20));
            writer.finish();

            // It registers again for the window, which the scheduler replays.
            let mut again = None;
            until(|| {
                again = harness.registrations.try_recv().ok().flatten();
                again.is_some()
            })
            .await;
            let feed = again.expect("registered").tx;
            let _ = feed.try_send(SegmentMessage::Segment(live));
            until(|| handle.sent_ms() == 20_400).await;
            assert!(matches!(fetches.try_recv(), Ok(None)), "not fetched again");
            harness.stop();
        });
    }

    impl Harness {
        /// Tells the producer to go on as lane 7 with another quality, whose
        /// pipeline's registrations are returned.
        fn order(&self, urgent: bool) -> kanal::Receiver<ConsumerRegistration> {
            self.order_with(urgent, None)
        }

        fn order_with(
            &self,
            urgent: bool,
            vod: Option<Vod>,
        ) -> kanal::Receiver<ConsumerRegistration> {
            let (slot, registrations) = kanal::unbounded();
            let wake = ConsumerWake::new();
            if let Some(vod) = &vod {
                vod.wakes.register(&wake);
            }
            let sink = Rc::clone(&self.config_out);
            let config = ConfigSink::new(sink, Rc::default(), StreamKey::new(1, None), 7);
            let producer = self.producer.as_ref().expect("running");
            producer.switch(SwitchOrder {
                source: SwitchSource::Pipeline(LaneConsumer {
                    slot,
                    wake,
                    reader_wake: ConsumerWake::new(),
                    vod,
                }),
                lane: 7,
                ids: Rc::new(Cell::new(7 * LANE_ID_SPAN)),
                config: config.seamless(),
                urgent,
            });
            registrations
        }

        fn half_seconds(&self, feed: &kanal::Sender<SegmentMessage>, sequences: &[u64]) {
            for &sequence in sequences {
                let start_ms = sequence * 500;
                let bytes = ts_segment(i64::try_from(start_ms).expect("small"), 5);
                let segment = spooled_at(&self.arena, &bytes, sequence, start_ms);
                let _ = feed.try_send(SegmentMessage::Segment(segment));
            }
        }

        fn state(&self) -> SwitchState {
            self.producer.as_ref().expect("running").switch_state()
        }
    }

    async fn registered(
        registrations: &kanal::Receiver<ConsumerRegistration>,
    ) -> kanal::Sender<SegmentMessage> {
        let mut found = None;
        until(|| {
            found = registrations.try_recv().ok().flatten();
            found.is_some()
        })
        .await;
        found.expect("registered").tx
    }

    /// Nothing is missing and nothing is sent twice, however much of the past
    /// the new pipeline starts with.
    #[test]
    fn a_lane_changes_its_quality_between_two_segments() {
        run(async {
            let mut harness = Harness::new(0, 1.0, 0, 1_182);
            let handle = harness.handle();
            harness.half_seconds(&harness.feed, &[1]);
            until(|| handle.sent_ms() == 900).await;

            let registrations = harness.order(false);
            harness.half_seconds(&harness.feed, &[2]);
            let next = registered(&registrations).await;
            // It has this one too late, and the old quality goes on.
            harness.half_seconds(&next, &[1]);
            until(|| handle.sent_ms() == 1_400).await;
            assert_eq!(harness.state(), SwitchState::Waiting);
            harness.half_seconds(&harness.feed, &[3]);
            harness.half_seconds(&next, &[2, 3]);
            until(|| harness.state() == SwitchState::Done).await;
            assert!(harness.feed.is_closed(), "the old pipeline is let go of");

            harness.half_seconds(&next, &[4]);
            until(|| handle.sent_ms() == 2_400).await;
            let before: Vec<i64> = (5..15).map(|tenth| tenth * 100).collect();
            let after: Vec<i64> = (15..25).map(|tenth| tenth * 100).collect();
            assert_eq!(harness.collector.sent_ms(0), before);
            assert_eq!(harness.collector.sent_ms(7), after);
            let lanes: Vec<u16> = harness
                .sent_configs()
                .iter()
                .map(|(lane, _)| *lane)
                .collect();
            assert_eq!(lanes, [3, 7]);
            harness.stop();
            until(|| next.is_disconnected()).await;
        });
    }

    /// The rest of a segment that the connection cannot carry is not waited
    /// for. The new quality starts at the keyframe before it.
    #[test]
    fn an_urgent_change_cuts_the_segment_short() {
        run(async {
            let mut harness = Harness::new(0, 1.0, 0, 1_182);
            let handle = harness.handle();
            harness.half_seconds(&harness.feed, &[1]);
            until(|| handle.sent_ms() == 900).await;

            harness.collector.room.set(Some(2));
            let registrations = harness.order(true);
            harness.half_seconds(&harness.feed, &[2]);
            let next = registered(&registrations).await;
            harness.half_seconds(&next, &[1, 2, 3]);
            compio::time::sleep(Duration::from_millis(30)).await;
            assert!(handle.debt(Instant::now()) >= Duration::from_millis(20));
            harness.collector.room.set(None);
            harness.collector.space.wake_all();
            until(|| handle.sent_ms() == 1_900).await;

            assert_eq!(harness.collector.sent_ms(0)[5..], [1_000, 1_100, 1_200]);
            let after: Vec<i64> = (10..20).map(|tenth| tenth * 100).collect();
            assert_eq!(harness.collector.sent_ms(7), after);
            assert_eq!(handle.debt(Instant::now()), Duration::ZERO);
            harness.stop();
        });
    }

    /// A pause registers again, and that repeats the init segment. The clock has to
    /// be there still when the quality changes right after it.
    #[test]
    fn a_repeated_init_segment_keeps_the_clock_for_the_next_quality() {
        let source = || SegmentSource::new(Container::Ts, None).expect("needs no init segment");
        let mut demux = Demux::default();
        demux.set_init(vec![1]);
        assert!(!demux.set_source(source()), "the first clock");
        demux.shared_anchor = Some(5);
        demux.set_init(vec![1]);
        assert!(demux.source.is_some());
        demux.change_quality();
        demux.source = None;
        // Called off before a segment of it arrived.
        demux.change_quality();
        demux.set_init(vec![2]);
        assert!(demux.set_source(source()));
        assert_eq!(demux.shared_anchor, Some(5));

        demux.change_quality();
        demux.reset();
        assert!(!demux.set_source(source()), "the timeline started over");
    }

    /// Half seconds of a past broadcast, beginning with the one of this number.
    fn past_from(first: u64) -> Rc<Past> {
        let half_second = |sequence: u64| {
            let start_ms = sequence * 500;
            let start = i64::try_from(start_ms).expect("small");
            (start_ms, ts_segment(start, 5))
        };
        Rc::new(Past::in_memory((first..6).map(half_second).collect(), 500))
    }

    /// A past broadcast changes its quality between two pieces, whichever number
    /// the next piece has in the other one.
    #[test]
    fn a_past_broadcast_changes_its_quality_between_two_pieces() {
        for first in [0, 1] {
            run(async {
                let mut harness = Harness::new(0, 1.0, 10_000, 1_182);
                let handle = harness.handle();
                harness.producer.take();
                let key = StreamKey::new(1, None);
                let sink = |lane| {
                    let out = Rc::clone(&harness.config_out);
                    ConfigSink::new(out, Rc::default(), key.clone(), lane)
                };
                harness.collector.room.set(Some(7));
                let producer = LaneProducer::spawn_past(
                    key.clone(),
                    handle.clone(),
                    past_from(0),
                    Rc::clone(&harness.collector),
                    3,
                    Rc::new(Cell::new(3 * LANE_ID_SPAN)),
                    sink(3),
                );
                until(|| harness.collector.count() == 7).await;
                producer.switch(SwitchOrder {
                    source: SwitchSource::Past(past_from(first)),
                    lane: 7,
                    ids: Rc::new(Cell::new(7 * LANE_ID_SPAN)),
                    config: sink(7).seamless(),
                    urgent: false,
                });
                harness.collector.room.set(None);
                harness.collector.space.wake_all();
                until(|| handle.sent_ms() == 2_900).await;
                assert_eq!(producer.switch_state(), SwitchState::Done);
                let of = |tenths: std::ops::Range<i64>| -> Vec<i64> {
                    tenths.map(|tenth| tenth * 100).collect()
                };
                assert_eq!(harness.collector.sent_ms(3), of(0..10));
                assert_eq!(harness.collector.sent_ms(7), of(10..30));
            });
        }
    }

    #[test]
    fn a_change_that_is_called_off_leaves_the_lane_alone() {
        run(async {
            let mut harness = Harness::new(0, 1.0, 0, 1_182);
            let handle = harness.handle();
            let registrations = harness.order(true);
            harness.half_seconds(&harness.feed, &[1]);
            let next = registered(&registrations).await;
            harness.producer.as_ref().expect("running").clear_switch();
            harness.half_seconds(&next, &[1, 2, 3]);
            harness.half_seconds(&harness.feed, &[2, 3]);
            until(|| handle.sent_ms() == 1_900).await;
            until(|| next.is_closed()).await;
            assert_eq!(harness.state(), SwitchState::Idle);
            assert_eq!(harness.collector.sent_ms(0).len(), 15);
            harness.stop();
        });
    }

    /// The milliseconds of ten pictures a second.
    fn tenths(range: std::ops::Range<i64>) -> Vec<i64> {
        range.map(|tenth| tenth * 100).collect()
    }

    /// An archive of two-second chunks that ends where `live` begins, and the
    /// fetches it asks for.
    fn archive(
        arena: &Rc<ArenaSet>,
        chunks: u64,
        live: LiveSegment,
    ) -> (Vod, kanal::Receiver<FetchRequest>) {
        let dvr = Dvr::absent(&crate::variant::debug_variant("mock"));
        let chunk = |sequence: u64| DvrChunk {
            meta: SegmentMeta {
                sequence,
                start_ms: crate::media::BroadcastMs::new(sequence * 2_000),
                duration_ms: 2_000,
                ..SegmentMeta::default()
            },
            url: format!("http://mock/{sequence}.ts"),
            map: None,
        };
        dvr.set_timeline(DvrTimeline {
            segments: (0..chunks).map(chunk).collect(),
            end_ms: chunks * 2_000,
            ..DvrTimeline::default()
        });
        let (downloaders, fetches) = kanal::bounded(4);
        let vod = Vod {
            dvr,
            live_window: Rc::new(RefCell::new(vec![live])),
            client: Rc::new(Client::new()),
            arena: Rc::clone(arena),
            wakes: WakeSet::new(),
            downloaders: downloaders.to_async(),
            following: None,
            sought: Rc::default(),
        };
        (vod, fetches)
    }

    /// Answers the next fetch with the chunk of this number.
    async fn fetched(fetches: &kanal::Receiver<FetchRequest>, sequence: i64) {
        let mut fetch = None;
        until(|| {
            fetch = fetches.try_recv().ok().flatten();
            fetch.is_some()
        })
        .await;
        let mut fetch = fetch.expect("fetched");
        let url = format!("http://mock/{sequence}.ts");
        assert_eq!(fetch.url.to_string(), url);
        write(&mut fetch.writer, &ts_segment(sequence * 2_000, 20));
        fetch.writer.finish();
    }

    /// A full client stops the lane inside a segment. The window is replayed
    /// then, and nothing goes twice.
    #[test]
    fn a_pause_goes_on_where_it_stopped() {
        run(async {
            let mut harness = Harness::new(0, 4.0, 200, 1_182);
            harness.half_seconds(&harness.feed, &[0, 1, 2, 3, 4, 5]);
            let mut feed = harness.feed.clone();
            let handle = harness.handle();
            let all: Vec<u64> = (0..6).collect();
            until(|| {
                if let Ok(Some(again)) = harness.registrations.try_recv() {
                    feed = again.tx;
                    harness.half_seconds(&feed, &all);
                }
                handle.sent_ms() == 2_900
            })
            .await;
            assert!(harness.feed.is_closed(), "it paused");
            assert_eq!(harness.collector.sent_ms(0), tenths(0..30));
            harness.stop();
        });
    }

    /// The replayed window reaches back before the segment a seek picked, or no
    /// longer holds it.
    #[test]
    fn a_seek_starts_at_its_keyframe_or_at_what_is_left() {
        run(async {
            let mut harness = Harness::new(0, 1.0, 10_000, 1_182);
            harness.restart(Start {
                sequence: 3,
                pts_ms: 1_700,
            });
            harness.half_seconds(&harness.feed, &[1, 2, 3, 4]);
            let handle = harness.handle();
            until(|| handle.sent_ms() == 2_400).await;
            assert_eq!(harness.collector.sent_ms(0), tenths(17..25));

            harness.restart(Start {
                sequence: 1,
                pts_ms: 500,
            });
            harness.half_seconds(&harness.feed, &[3]);
            until(|| handle.sent_ms() == 1_900).await;
            assert_eq!(harness.collector.sent_ms(0)[8..], tenths(15..20));
            let playback = handle.playback().expect("placed");
            assert_eq!(playback.position_ms(), 500, "the seek placed it");
            harness.stop();
        });
    }

    /// Only a lane that nobody has placed takes its place from the first picture.
    #[test]
    fn a_lane_without_a_place_begins_at_the_first_picture() {
        run(async {
            let mut harness = Harness::new(0, 1.0, 1_000, 1_182);
            harness.half_seconds(&harness.feed, &[120]);
            let handle = harness.handle();
            until(|| handle.sent_ms() == 60_400).await;
            let position = || handle.playback().map(|playback| playback.position_ms());
            assert_eq!(position(), Some(60_000));

            // A start that the window no longer holds, and that says nothing.
            harness.restart(Start {
                sequence: 1,
                pts_ms: 0,
            });
            harness.half_seconds(&harness.feed, &[130]);
            until(|| handle.sent_ms() == 65_400).await;
            assert_eq!(position(), Some(65_000));
            harness.stop();
        });
    }

    /// A lane that is too late leaves out pictures up to the next keyframe, and
    /// not only those that are over.
    #[test]
    fn what_is_over_is_dropped_up_to_a_keyframe() {
        run(async {
            let mut harness = Harness::new(2_650, 1.0, 10_000, 1_182);
            harness.half_seconds(&harness.feed, &[3, 4]);
            let handle = harness.handle();
            until(|| handle.sent_ms() == 2_400).await;
            assert_eq!(harness.collector.sent_ms(0), tenths(20..25));
            assert_eq!(handle.dropped_video(), 5);
            harness.stop();
        });
    }

    /// After a discontinuity the container's clock and the sequence numbers say
    /// nothing about those before.
    #[test]
    fn a_discontinuity_starts_another_clock() {
        run(async {
            let mut harness = Harness::new(0, 1.0, 10_000, 1_182);
            harness.half_seconds(&harness.feed, &[4]);
            let handle = harness.handle();
            until(|| handle.sent_ms() == 2_400).await;
            let _ = harness.feed.try_send(SegmentMessage::Discontinuity);
            harness.segment_at(&ts_segment(0, 5), 1, 2_500);
            until(|| handle.sent_ms() == 2_900).await;
            let sent = harness.collector.sent_ms(0);
            assert_eq!(sent, [tenths(20..25), tenths(0..5)].concat());
            harness.stop();
        });
    }

    /// A seek to before the window plays the archive from the keyframe, and goes
    /// on with the window where that ends.
    #[test]
    fn a_seek_into_the_archive_goes_on_with_the_window() {
        run(async {
            let mut harness = Harness::new(0, 1.0, 10_000, 1_182);
            let live = spooled_at(&harness.arena, &ts_segment(4_000, 5), 11, 4_000);
            let (vod, fetches) = archive(&harness.arena, 2, live.clone());
            let start = Start {
                sequence: 1,
                pts_ms: 300,
            };
            harness.restart_with(start, Some(vod));
            // The window goes by meanwhile.
            let _ = harness
                .feed
                .try_send(SegmentMessage::Segment(live.clone()));
            fetched(&fetches, 0).await;
            fetched(&fetches, 1).await;
            let feed = registered(&harness.registrations).await;
            let _ = feed.try_send(SegmentMessage::Segment(live));
            let handle = harness.handle();
            until(|| handle.sent_ms() == 4_400).await;
            assert_eq!(harness.collector.sent_ms(0), tenths(3..45));
            harness.stop();
        });
    }

    /// Nothing can be fetched: the lane starts with the window.
    #[test]
    fn a_seek_without_its_archive_starts_with_the_window() {
        run(async {
            let mut harness = Harness::new(0, 1.0, 10_000, 1_182);
            let live = spooled_at(&harness.arena, &ts_segment(4_000, 5), 11, 4_000);
            let (vod, fetches) = archive(&harness.arena, 2, live.clone());
            drop(fetches);
            let start = Start {
                sequence: 1,
                pts_ms: 300,
            };
            harness.restart_with(start, Some(vod));
            let _ = harness.feed.try_send(SegmentMessage::Segment(live));
            let handle = harness.handle();
            until(|| handle.sent_ms() == 4_400).await;
            assert_eq!(harness.collector.sent_ms(0), tenths(40..45));
            harness.stop();
        });
    }

    /// The quality changes between two chunks of the archive, and the window that
    /// follows is the new one's.
    #[test]
    fn an_archive_changes_its_quality_between_two_chunks() {
        run(async {
            let mut harness = Harness::new(0, 1.0, 10_000, 1_182);
            let live = spooled_at(&harness.arena, &ts_segment(4_000, 5), 11, 4_000);
            let (vod, fetches) = archive(&harness.arena, 2, live.clone());
            let start = Start {
                sequence: 1,
                pts_ms: 0,
            };
            harness.restart_with(start, Some(vod));
            let (vod, next_fetches) = archive(&harness.arena, 2, live.clone());
            let registrations = harness.order_with(false, Some(vod));
            fetched(&fetches, 0).await;
            fetched(&next_fetches, 1).await;
            registered(&registrations).await;
            let feed = registered(&registrations).await;
            let _ = feed.try_send(SegmentMessage::Segment(live));
            let handle = harness.handle();
            until(|| handle.sent_ms() == 4_400).await;
            assert_eq!(harness.state(), SwitchState::Done);
            assert_eq!(harness.collector.sent_ms(0), tenths(0..20));
            assert_eq!(harness.collector.sent_ms(7), tenths(20..45));
            harness.stop();
        });
    }

    /// Plays `past` as the only producer of the harness.
    fn play_past(harness: &mut Harness, past: Past) {
        harness.stop();
        let key = StreamKey::new(1, None);
        let out = Rc::clone(&harness.config_out);
        harness.producer = Some(LaneProducer::spawn_past(
            key.clone(),
            harness.handle(),
            Rc::new(past),
            Rc::clone(&harness.collector),
            0,
            Rc::default(),
            ConfigSink::new(out, Rc::default(), key, 0),
        ));
    }

    /// Nothing plays while the client crosses a gap, so the lane is paced without
    /// it. The media may be on another clock behind it.
    #[test]
    fn a_gap_in_a_past_broadcast_takes_no_time() {
        run(async {
            let mut harness = Harness::new(0, 1.0, 10_000, 1_182);
            let media = vec![(0, ts_segment(0, 5)), (5_000, ts_segment(0, 5))];
            play_past(&mut harness, Past::in_memory(media, 500));
            let handle = harness.handle();
            until(|| handle.sent_ms() == 900).await;
            let sent = harness.collector.sent_ms(0);
            assert_eq!(sent, [tenths(0..5), tenths(0..5)].concat());
            let origins: Vec<Option<i64>> = harness
                .sent_configs()
                .iter()
                .map(|(_, config)| config.origin_ms())
                .collect();
            assert_eq!(origins, [Some(0), Some(5_000)]);
            harness.stop();
        });
    }

    #[test]
    fn a_past_broadcast_waits_for_a_full_client_and_goes_on() {
        run(async {
            let mut harness = Harness::new(0, 1.0, 1_000, 1_182);
            let media = (0..15).map(|second| {
                let start = second * 1_000;
                (start as u64, ts_segment(start, 10))
            });
            play_past(&mut harness, Past::in_memory(media.collect(), 1_000));
            let handle = harness.handle();
            until(|| handle.sent_ms() >= 11_900).await;
            compio::time::sleep(Duration::from_millis(50)).await;
            assert!(handle.sent_ms() < 14_000, "the client is full");
            handle.pace_from(10_000);
            until(|| handle.sent_ms() == 14_900).await;
            assert_eq!(harness.collector.sent_ms(0), tenths(0..150));
            harness.stop();
        });
    }

    fn pipe_sender() -> (MediaSender, Outbound) {
        let out: Outbound = Rc::default();
        let wake = Rc::new(PipeSignal::default());
        (MediaSender::spawn_pipe(Rc::clone(&out), wake), out)
    }

    /// The media payloads in a pipe's out buffer, by their first byte.
    fn payloads(out: &Outbound) -> Vec<u8> {
        let mut decoder = FrameDecoder::new();
        decoder.push(&out.borrow());
        let mut found = Vec::new();
        while let Some(frame) = decoder.next_frame().expect("whole frames") {
            found.push(frame.payload()[0]);
        }
        found
    }

    #[test]
    fn high_goes_out_before_low_that_was_queued_first() {
        run(async {
            let (sender, out) = pipe_sender();
            out.borrow_mut().resize(PIPE_MEDIA_OUT, 0);
            sender.offer(Priority::Low, &[1]).await;
            sender.offer(Priority::Low, &[2]).await;
            // The first is now held: the pipe had no room for it.
            compio::time::sleep(Duration::from_millis(10)).await;
            sender.offer(Priority::High, &[3]).await;
            compio::time::sleep(Duration::from_millis(10)).await;
            out.borrow_mut().clear();
            sender.resume();
            until(|| !out.borrow().is_empty()).await;
            assert_eq!(payloads(&out), [3, 1, 2]);
        });
    }

    /// The UI went away while the pipe was full. Nothing drains it any more, and
    /// the task goes with the last sender.
    #[test]
    fn the_sender_task_ends_with_the_last_sender() {
        run(async {
            let (sender, out) = pipe_sender();
            out.borrow_mut().resize(PIPE_MEDIA_OUT, 0);
            sender.offer(Priority::High, &[1]).await;
            compio::time::sleep(Duration::from_millis(10)).await;
            let other = sender.clone();
            drop(sender);
            compio::time::sleep(Duration::from_millis(10)).await;
            assert_ne!(Rc::strong_count(&out), 1, "one is left");
            drop(other);
            until(|| Rc::strong_count(&out) == 1).await;
        });
    }

    /// Dropping the handle ends the producer and gives the scheduler its
    /// channel back, which is how a lane is unregistered — never because a
    /// queue was full.
    #[test]
    fn dropping_the_handle_stops_the_producer() {
        run(async {
            let mut harness = Harness::new(0, 1.0, 0, 1_182);
            harness.segment(&ts_segment(0, 5));
            let handle = harness.handle();
            until(|| handle.sent_ms() == 400).await;

            let sent = harness.collector.count();
            harness.stop();
            assert!(harness.feed.is_closed(), "the scheduler sees it at once");
            harness.segment_at(&ts_segment(500, 5), 2, 500);
            until(|| ended(&harness)).await;
            assert_eq!(harness.collector.count(), sent);
            assert_eq!(handle.dropped_video(), 0, "the teardown is not a drop");
        });
    }
}
