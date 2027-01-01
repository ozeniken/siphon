//! Admin connections as plain I/O, driven by the daemon's loop.
//!
//! There is no per-connection task and no per-connection queue: the loop owns
//! every connection's decoder and outbound buffer, arms one read and one write
//! future at a time, and encodes each message once per connection. That is what
//! makes a snapshot a synchronous function call rather than a round trip.
//!
//! A listener task does one thing — accept — and hands the raw stream to the
//! loop through a kanal queue.

use std::cell::Cell;
use std::cell::RefCell;
use std::collections::VecDeque;
use std::io;
use std::rc::Rc;
use std::time::Duration;
use std::time::Instant;

use compio::io::AsyncRead as _;
use compio::io::AsyncWriteExt as _;
use siphon_shared::few::FewMap;
use siphon_shared::riffle::FrameDecoder;
use siphon_shared::riffle::PlaybackPosition;
use siphon_shared::riffle::QualityRef;
use siphon_shared::riffle::ReadHalf;
use siphon_shared::riffle::ServerMessage;
use siphon_shared::riffle::StreamKey;
use siphon_shared::riffle::StreamPlayback;
use siphon_shared::riffle::WriteHalf;
use siphon_shared::riffle::codec;
use siphon_shared::riffle::quic;
use siphon_shared::riffle::quic::PairingWindow;
use siphon_shared::riffle::quic::Peers;
use siphon_shared::riffle::quic::SharedTrust;
use siphon_shared::riffle::quic::Trust;
use tracing::error;
use tracing::info;
use tracing::warn;

use crate::adapt::Adapt;
use crate::app::InOrder;
use crate::lane::Lanes;
use crate::media::lane::ConfigSink;
use crate::media::lane::LANE_ID_SPAN;
use crate::media::lane::LaneConsumer;
use crate::media::lane::LaneProducer;
use crate::media::lane::MediaSender;
use crate::media::lane::PipeSignal;
use crate::media::lane::ProducerHandle;
use crate::media::lane::Sink;
use crate::media::lane::SwitchOrder;
use crate::media::lane::SwitchSource;
use crate::media::lane::SwitchState;
use crate::media::part::Part;
use crate::media::past::Past;

/// The pairing-trust subsystem's state on `App`: the allowlist and
/// pairing window, the snapshot the QUIC verifier consults, and when
/// that snapshot is next due to be re-read from the trust files.
pub struct TrustState {
    /// The allowlist and pairing window a `PairConfirm` is checked against.
    pub trust: Option<Trust>,
    /// The snapshot the QUIC verifier consults, refreshed from `trust`.
    pub shared: SharedTrust,
    /// When the trust snapshot is next due to be re-read. `None` while that
    /// runs.
    pub refresh_at: Option<Instant>,
    /// The jobs that read and write the trust files.
    pub files: InOrder,
}

/// The local admin transport: a socket on Unix, a named pipe on Windows.
#[cfg(unix)]
type PlatformStream = compio::net::UnixStream;
#[cfg(windows)]
type PlatformStream = compio::fs::named_pipe::NamedPipeServer;

pub type AdminReader = ReadHalf<PlatformStream>;
pub type AdminWriter = WriteHalf<PlatformStream>;

/// The connection both halves belong to.
///
/// The halves travel through the loop's events, so while a read is armed the
/// loop does not hold it. This is what the loop does hold: enough to send media
/// on, and to hang up without waiting for that read.
#[derive(Clone)]
enum Carrier {
    /// The pipe is a byte stream: its media is class-1 frames on the same
    /// connection (`notes/riffle.md`, "Two carriers, one transport").
    Pipe(Rc<PlatformStream>),
    /// The connection's datagram channel.
    Quic(quic::Datagrams),
}

impl Carrier {
    /// Ends the connection, so the peer reads an end of stream now and a read or
    /// write of ours that is still in flight completes.
    fn hang_up(&self) {
        match self {
            Self::Pipe(stream) => {
                if let Err(error) = hang_up_pipe(stream) {
                    tracing::debug!(target: "rpc", %error, "rpc: the client was already gone");
                }
            }
            Self::Quic(datagrams) => datagrams.close(),
        }
    }
}

#[cfg(unix)]
fn hang_up_pipe(stream: &PlatformStream) -> io::Result<()> {
    use std::os::fd::AsFd as _;

    let stream = std::os::unix::net::UnixStream::from(stream.as_fd().try_clone_to_owned()?);
    stream.shutdown(std::net::Shutdown::Both)
}

#[cfg(windows)]
fn hang_up_pipe(stream: &PlatformStream) -> io::Result<()> {
    stream.disconnect()
}

/// One accepted admin connection, whichever carrier it arrived on.
pub struct AdminStream {
    pub reader: AdminReader,
    pub writer: AdminWriter,
    carrier: Carrier,
    /// The client's key, when it is one from `peers.json`.
    pub peer: Option<quic::Pin>,
    /// Set when the client's key is not in `peers.json`: the connection may
    /// send one `PairConfirm` and nothing else, and is dropped when the
    /// window ends.
    pub provisional: Option<Provisional>,
}

/// One pairing attempt, as the listener saw it.
#[derive(Debug, Clone)]
pub struct Provisional {
    /// The code the daemon derived; a `PairConfirm` must repeat it exactly.
    pub sas: quic::Sas,
    /// The client's key, to add on a match.
    pub spki: quic::Pin,
    /// The pairing window's expiry, in the same Unix-millisecond clock as the
    /// file it came from. This is a wake-up deadline only: `PairingWindow` is
    /// re-read and decides whether a confirmation is allowed.
    pub expires_ms: u64,
}

impl AdminStream {
    /// The local pipe/socket. Both halves are the same handle.
    pub fn pipe(stream: PlatformStream) -> Self {
        let stream = Rc::new(stream);
        Self {
            reader: AdminReader::Pipe(Rc::clone(&stream)),
            writer: AdminWriter::Pipe(Rc::clone(&stream)),
            carrier: Carrier::Pipe(stream),
            peer: None,
            provisional: None,
        }
    }

    /// One bidirectional QUIC stream, plus the datagram channel of the
    /// connection it rides on.
    fn quic(session: quic::Session, provisional: Option<Provisional>) -> Self {
        let peer = provisional.is_none().then(|| *session.pin());
        let (reader, writer, datagrams) = session.into_parts();
        Self {
            reader: AdminReader::Quic(reader),
            writer: AdminWriter::Quic(writer),
            carrier: Carrier::Quic(datagrams),
            peer,
            provisional,
        }
    }
}

/// Bytes one read asks for. Control traffic, not a hot loop.
const READ_CHUNK: usize = 16 * 1024;

/// A connection with more outbound bytes than this waiting is not asked for
/// more: its requests stay in the decoder until a write has made room.
pub const BACKLOG: usize = 512 * 1024;

/// A connection whose outbound buffer exceeds this is dropped; the UI reconnects
/// and resyncs from a snapshot.
///
/// Only a client that stopped reading gets here: replies stop at [`BACKLOG`],
/// and one more reply (a picture at most, under 1 MiB) fits on top of it.
pub const MAX_OUT: usize = 2 << 20;

const _: () = assert!(BACKLOG + siphon_shared::riffle::MAX_FRAME <= MAX_OUT);

/// How long a client that was turned away gets to read why and hang up.
const REJECTED_LINGER: Duration = Duration::from_secs(2);

/// One connection's outbound bytes, shared with its media sender.
///
/// Control frames are appended by the loop; on the pipe, class-1 media frames
/// are appended by the sender task, because both go down one writer and a
/// second buffer would be a second ordering to keep. The loop is the only
/// writer, and [`PipeSignal`] is what tells it there is something to write.
pub type Outbound = Rc<RefCell<Vec<u8>>>;

/// Where one admin connection is in the Riffle handshake.
pub enum Phase {
    /// Accepted, but no `Welcome`/`Snapshot` queued yet. A provisional
    /// connection may send exactly one `PairConfirm` and nothing else.
    Handshake { provisional: Option<Provisional> },
    /// The welcome and snapshot were queued; requests are served.
    Ready,
    /// A `Rejected` was queued. Nothing more is read, and the connection ends
    /// when the client hangs up or at `until`.
    ///
    /// The daemon does not hang up first: that can discard the answer before
    /// the client has read it, on a named pipe and on QUIC.
    Rejected { until: Instant },
}

/// The write half: available, or owned by a write future right now.
pub enum Writer {
    Idle(AdminWriter),
    InFlight,
}

impl Writer {
    fn take(&mut self) -> Option<AdminWriter> {
        match std::mem::replace(self, Self::InFlight) {
            Self::Idle(writer) => Some(writer),
            Self::InFlight => None,
        }
    }
}

/// What a client asks of one lane, besides closing it.
pub enum LaneRequest {
    Open(StreamPlayback),
    Update(StreamPlayback),
    Seek(PlaybackPosition),
    Quality(Option<QualityRef>),
}

/// A lane request whose answer needs the network, and what the client asked of
/// the same lane since. Those wait, because a lane's requests build on each
/// other; only a close goes ahead, and it ends the work.
pub struct LaneWork {
    /// The id of the request that is answered when the work is done.
    pub request: u64,
    /// Whether the lane that is being opened already claims its pipeline.
    pub claimed: bool,
    pub waiting: VecDeque<(u64, LaneRequest)>,
    /// Dropping the handle cancels the task.
    pub _task: compio::runtime::JoinHandle<()>,
}

/// One admin connection's protocol state. Owned by the daemon loop.
pub struct Conn {
    /// The read half, absent only while a read future owns it.
    pub reader: Option<AdminReader>,
    /// The write half, with its in-flight state.
    pub writer: Writer,
    pub decoder: FrameDecoder,
    /// Encoded frames waiting to be written: control, and on the pipe media.
    pub out: Outbound,
    /// The buffer a completed write hands back, emptied for reuse.
    pub spare: Vec<u8>,
    /// The buffer a completed read hands back, emptied for reuse.
    pub read_buf: Vec<u8>,
    /// The client's key, on a QUIC connection whose key is in `peers.json`.
    /// The connection ends when the key leaves that file.
    pub peer: Option<quic::Pin>,
    /// Handshake state. A connection is not served until it is ready, and a
    /// provisional one is a handshake with a pairing attempt attached.
    pub phase: Phase,
    /// Whether the pairing code this client sent is being looked at.
    pub confirming: bool,
    /// The lanes this connection opened. Per connection, because a lane is a
    /// reader position on one UI: it is not daemon state, and one UI cannot see
    /// or close another's.
    pub lanes: Lanes,
    /// The lanes with a request that waits for the network. Dropping one ends
    /// its task.
    pub lane_work: FewMap<StreamKey, LaneWork>,
    /// What the lanes play that no pipeline feeds.
    pub past: FewMap<StreamKey, Rc<Past>>,
    /// The part of a recording that this connection saves as a file. It is away
    /// while it is read from.
    pub part: Option<Box<Part>>,
    carrier: Carrier,
    /// The one task that sends this connection's media, created with the first
    /// lane. Dropping it (with the connection) ends the sender.
    media: Option<MediaSender>,
    /// One producer per attached lane. Dropping a handle stops its producer.
    producers: FewMap<StreamKey, Producing>,
    /// How many lane numbers this connection has used, for the disjoint
    /// object-id range each one gets. A producer that is restarted for a seek
    /// keeps the number it already had, so its ids stay in one monotonic range;
    /// a lane that changes its quality gets a new one.
    lanes_opened: u64,
    /// What the lanes' qualities follow from.
    pub adapt: Adapt,
}

/// One lane's producer, with the object-id lane it stamps on its objects.
struct Producing {
    objects: ObjectLane,
    handle: ProducerHandle,
    /// The object-id lane of the quality the producer was told to change to.
    next: Option<ObjectLane>,
}

impl Producing {
    const fn new(objects: ObjectLane, handle: ProducerHandle) -> Self {
        Self {
            objects,
            handle,
            next: None,
        }
    }
}

/// A lane number and the next id under it.
#[derive(Clone)]
struct ObjectLane {
    lane: u64,
    ids: Rc<Cell<u64>>,
}

impl Conn {
    #[must_use]
    pub fn new(stream: AdminStream) -> Self {
        Self {
            reader: Some(stream.reader),
            writer: Writer::Idle(stream.writer),
            decoder: FrameDecoder::new(),
            out: Rc::new(RefCell::new(Vec::new())),
            spare: Vec::new(),
            read_buf: Vec::with_capacity(READ_CHUNK),
            peer: stream.peer,
            phase: Phase::Handshake {
                provisional: stream.provisional,
            },
            confirming: false,
            lanes: Lanes::default(),
            lane_work: FewMap::new(),
            past: FewMap::new(),
            part: None,
            carrier: stream.carrier,
            media: None,
            producers: FewMap::new(),
            lanes_opened: 0,
            adapt: Adapt::new(Instant::now()),
        }
    }

    /// Whether the handshake finished and the connection may be served.
    #[must_use]
    pub const fn is_ready(&self) -> bool {
        matches!(self.phase, Phase::Ready)
    }

    /// The pairing attempt this connection is, if it is one.
    #[must_use]
    pub const fn provisional(&self) -> Option<&Provisional> {
        match &self.phase {
            Phase::Handshake { provisional } => provisional.as_ref(),
            Phase::Ready | Phase::Rejected { .. } => None,
        }
    }

    /// Whether this client was turned away.
    #[must_use]
    pub const fn is_rejected(&self) -> bool {
        matches!(self.phase, Phase::Rejected { .. })
    }

    /// Queues the reason this client is turned away and stops serving it.
    /// `false` as for [`Self::push`].
    pub fn reject(&mut self, reason: String) -> bool {
        self.phase = Phase::Rejected {
            until: Instant::now() + REJECTED_LINGER,
        };
        self.push(&ServerMessage::Rejected(reason))
    }

    /// Whether the client's requests may be answered now, as opposed to left in
    /// the decoder: see [`BACKLOG`].
    #[must_use]
    pub fn has_room(&self) -> bool {
        self.out.borrow().len() <= BACKLOG
    }

    /// When the connection ends unless it moves on: a pairing window's end, or
    /// the end of a rejected client's time to read why.
    #[must_use]
    pub fn expires_in(&self, now: Instant) -> Option<Duration> {
        match &self.phase {
            Phase::Handshake { provisional } => provisional.as_ref().map(|provisional| {
                Duration::from_millis(provisional.expires_ms.saturating_sub(quic::now_ms()))
            }),
            Phase::Rejected { until } => Some(until.saturating_duration_since(now)),
            Phase::Ready => None,
        }
    }

    /// Ends the connection. See [`Carrier::hang_up`].
    pub fn hang_up(&self) {
        self.carrier.hang_up();
    }

    /// Finish the handshake: the welcome and snapshot are queued.
    pub const fn mark_ready(&mut self) {
        self.phase = Phase::Ready;
    }

    /// The pairing attempt is over (confirmed or refused); the connection is
    /// no longer provisional, but is not ready until its welcome is queued.
    pub const fn clear_provisional(&mut self) {
        if let Phase::Handshake { provisional } = &mut self.phase {
            *provisional = None;
        }
    }

    /// The media sender of this connection, created on first use, or `None`
    /// when the carrier cannot carry media at all.
    ///
    /// The pipe carries media as class-1 frames in this connection's out
    /// buffer. The one `None` is a QUIC peer that never advertised DATAGRAM: every send would fail, so
    /// the lane is refused instead of attaching and producing nothing.
    pub fn media(&mut self, wake: Rc<PipeSignal>) -> Option<MediaSender> {
        if self.media.is_none() {
            let sender = match &self.carrier {
                // A peer without DATAGRAM would fail every send.
                Carrier::Quic(datagrams) => {
                    datagrams.max_size()?;
                    MediaSender::spawn_datagrams(datagrams.clone())
                }
                Carrier::Pipe(_) => MediaSender::spawn_pipe(Rc::clone(&self.out), wake),
            };
            self.media = Some(sender);
        }
        self.media.clone()
    }

    /// The out buffer was swapped into a write, so a pipe lane that stopped for
    /// room may fill it again. A no-op on a QUIC connection, whose frames are
    /// the carrier's own queue.
    pub fn resume_media(&self) {
        if let Some(media) = &self.media {
            media.resume();
        }
    }

    /// Registers one lane's producer, stopping any producer already there.
    ///
    /// A restart — a seek, or a re-open at an absolute position — reuses the
    /// lane's object-id range: `obj_id` is monotonic per lane for the life of a
    /// connection, and a new range for every seek would drift by `2^40` each
    /// time and eventually wrap the 16-bit lane tag.
    pub fn start_lane<S: Sink + 'static>(
        &mut self,
        key: StreamKey,
        handle: crate::lane::LaneHandle,
        consumer: LaneConsumer,
        sink: Rc<S>,
        wake: Rc<PipeSignal>,
    ) -> bool {
        let (objects, config) = self.replace_producer(&key, wake);
        let ObjectLane { lane, ids } = objects.clone();
        let Some(producer) =
            LaneProducer::spawn(key.clone(), handle, consumer, sink, lane, ids, config)
        else {
            return false;
        };
        self.producers
            .insert(key, Producing::new(objects, producer));
        true
    }

    /// [`Self::start_lane`] for a lane that plays a past broadcast.
    pub fn start_past<S: Sink + 'static>(
        &mut self,
        key: StreamKey,
        handle: crate::lane::LaneHandle,
        past: Rc<Past>,
        sink: Rc<S>,
        wake: Rc<PipeSignal>,
    ) {
        let (objects, config) = self.replace_producer(&key, wake);
        let ObjectLane { lane, ids } = objects.clone();
        let producer = LaneProducer::spawn_past(key.clone(), handle, past, sink, lane, ids, config);
        self.producers
            .insert(key, Producing::new(objects, producer));
    }

    /// Stops the lane's producer, if it has one, and returns what the next one
    /// continues with.
    ///
    /// The old producer is stopped before the new one registers, so the
    /// scheduler never has two live consumers for one lane and nothing the
    /// replaced producer holds arrives after the restart.
    fn replace_producer(
        &mut self,
        key: &StreamKey,
        wake: Rc<PipeSignal>,
    ) -> (ObjectLane, ConfigSink) {
        let objects = self
            .producers
            .remove(key)
            .map(|producing| producing.objects)
            .unwrap_or_else(|| self.new_object_lane());
        let config = ConfigSink::new(Rc::clone(&self.out), wake, key.clone(), objects.lane);
        (objects, config)
    }

    fn new_object_lane(&mut self) -> ObjectLane {
        let lane = self.lanes_opened;
        self.lanes_opened = self.lanes_opened.wrapping_add(1);
        ObjectLane {
            lane,
            ids: Rc::new(Cell::new(lane.wrapping_mul(LANE_ID_SPAN))),
        }
    }

    /// Tells one lane's producer to go on with `source`, the same
    /// broadcast in another quality. `false` when the lane has no producer.
    pub fn switch_lane(
        &mut self,
        key: &StreamKey,
        source: SwitchSource,
        wake: Rc<PipeSignal>,
        urgent: bool,
    ) -> bool {
        let next = self.new_object_lane();
        let config = ConfigSink::new(Rc::clone(&self.out), wake, key.clone(), next.lane);
        let Some(producing) = self.producers.get_mut(key) else {
            return false;
        };
        producing.handle.switch(SwitchOrder {
            source,
            lane: next.lane,
            ids: Rc::clone(&next.ids),
            config: config.seamless(),
            urgent,
        });
        producing.next = Some(next);
        true
    }

    /// Whether the producer has gone on with the pipeline it was told to change
    /// to. Asked once: that switch is then over.
    pub fn take_switched(&mut self, key: &StreamKey) -> bool {
        let Some(producing) = self.producers.get_mut(key) else {
            return false;
        };
        if producing.handle.switch_state() != SwitchState::Done {
            return false;
        }
        producing.handle.clear_switch();
        if let Some(next) = producing.next.take() {
            producing.objects = next;
        }
        true
    }

    /// Calls off a switch that has not happened yet.
    pub fn cancel_switch(&mut self, key: &StreamKey) {
        if let Some(producing) = self.producers.get_mut(key) {
            producing.handle.clear_switch();
            producing.next = None;
        }
    }

    /// The connection's sender, once there is one.
    pub const fn sender(&self) -> Option<&MediaSender> {
        self.media.as_ref()
    }

    /// Stops one lane's producer. Idempotent.
    pub fn stop_lane(&mut self, key: &StreamKey) {
        self.producers.remove(key);
    }

    /// How many media objects the carrier refused.
    #[must_use]
    pub fn media_failed(&self) -> u32 {
        self.media
            .as_ref()
            .map_or(0, |media| media.stats().failed())
    }

    /// Takes the read half and its buffer to arm the next read. `None` while a
    /// read is in flight, and while the client has to wait for [`BACKLOG`]:
    /// what it has already sent is not decoded yet.
    pub fn take_reader(&mut self) -> Option<(AdminReader, Vec<u8>)> {
        if !self.has_room() {
            return None;
        }
        let reader = self.reader.take()?;
        Some((reader, std::mem::take(&mut self.read_buf)))
    }

    /// Takes the write half to arm the next write.
    pub fn take_writer(&mut self) -> Option<AdminWriter> {
        self.writer.take()
    }

    /// Queues one control frame. `false` means the connection can no longer be
    /// used.
    pub fn push(&self, message: &ServerMessage) -> bool {
        let mut out = self.out.borrow_mut();
        if let Err(error) = codec::encode(message, &mut out) {
            tracing::warn!(target: "rpc", "encode: {error}");
            return false;
        }
        out.len() <= MAX_OUT
    }
}

/// What one arming of a connection future produces.
pub enum ConnEvent {
    Accepted(io::Result<AdminStream>),
    Read {
        conn: usize,
        result: io::Result<usize>,
        buf: Vec<u8>,
        reader: AdminReader,
    },
    Write {
        conn: usize,
        result: io::Result<()>,
        buf: Vec<u8>,
        writer: AdminWriter,
    },
}

/// Resolves with the next accepted connection.
pub async fn accept(queue: &kanal::AsyncReceiver<AdminStream>) -> ConnEvent {
    let queue = queue.clone();
    ConnEvent::Accepted(
        queue
            .recv()
            .await
            .map_err(|error| io::Error::other(error.to_string())),
    )
}

/// Reads up to the buffer's capacity, [`READ_CHUNK`]. The buffer and the read
/// half come back for reuse.
pub async fn read(conn: usize, mut reader: AdminReader, buf: Vec<u8>) -> ConnEvent {
    let read = reader.read(buf).await;
    ConnEvent::Read {
        conn,
        result: read.0,
        buf: read.1,
        reader,
    }
}

/// Writes the whole buffer. The buffer and the write half come back for reuse.
pub async fn write(conn: usize, mut writer: AdminWriter, buf: Vec<u8>) -> ConnEvent {
    let written = writer.write_all(buf).await;
    ConnEvent::Write {
        conn,
        result: written.0,
        buf: written.1,
        writer,
    }
}

/// How long a listener waits after a failure before it tries again. Accepting
/// fails for as long as the process is out of descriptors, and retrying at once
/// would spin the one thread everything runs on.
const ACCEPT_RETRY: Duration = Duration::from_millis(200);

/// Hands one accepted connection to the loop, or drops it when the loop is too
/// far behind to serve it promptly.
fn hand_over(queue: &kanal::Sender<AdminStream>, stream: AdminStream) {
    if !matches!(queue.try_send(stream), Ok(true)) {
        warn!("rpc: accepting faster than the loop drains");
    }
}

/// The bound local endpoint. Holding it is what makes this *the* daemon: a
/// second one cannot bind the same endpoint, and must not run without it, or
/// both would record the same broadcasts into the same files.
#[cfg(unix)]
pub struct AdminListener {
    endpoint: String,
    listener: compio::net::UnixListener,
    /// Locked for as long as the process lives. A socket file outlives a daemon
    /// that was killed, so it has to be removed and bound again, and two daemons
    /// starting together could each remove the other's. The lock goes with its
    /// process, however that ends.
    _lock: std::fs::File,
}

#[cfg(unix)]
impl AdminListener {
    /// Claims the endpoint, or fails with `AddrInUse` when a daemon has it.
    pub async fn bind(endpoint: String) -> io::Result<Self> {
        use std::os::unix::fs::PermissionsExt as _;

        let in_use = || {
            io::Error::new(
                io::ErrorKind::AddrInUse,
                "another daemon is already running",
            )
        };
        let lock = std::fs::File::options()
            .create(true)
            .truncate(false)
            .write(true)
            .open(format!("{endpoint}.lock"))?;
        match lock.try_lock() {
            Ok(()) => {}
            Err(std::fs::TryLockError::WouldBlock) => return Err(in_use()),
            Err(std::fs::TryLockError::Error(error)) => return Err(error),
        }
        // A daemon from before the lock file existed.
        if siphon_shared::riffle::probe(&endpoint) {
            return Err(in_use());
        }
        let _ = std::fs::remove_file(&endpoint);
        let listener = compio::net::UnixListener::bind(&endpoint).await?;
        std::fs::set_permissions(&endpoint, std::fs::Permissions::from_mode(0o600))?;
        Ok(Self {
            endpoint,
            listener,
            _lock: lock,
        })
    }

    /// Accepts forever, handing each stream to the loop.
    pub async fn serve(self, queue: kanal::Sender<AdminStream>) {
        info!(endpoint = %self.endpoint, "rpc: listening");
        loop {
            match self.listener.accept().await {
                Ok((stream, _)) => hand_over(&queue, AdminStream::pipe(stream)),
                Err(error) => {
                    warn!(%error, "rpc: accept failed");
                    compio::time::sleep(ACCEPT_RETRY).await;
                }
            }
        }
    }
}

/// The bound local endpoint. Holding it is what makes this *the* daemon: a
/// second one cannot create the first instance of the same pipe, and must not
/// run without it, or both would record the same broadcasts into the same files.
#[cfg(windows)]
pub struct AdminListener {
    endpoint: String,
    server: PlatformStream,
}

#[cfg(windows)]
impl AdminListener {
    /// Claims the endpoint, or fails when a daemon has it.
    #[allow(
        clippy::unused_async,
        clippy::unused_async_trait_impl,
        reason = "the same signature as on Unix, where binding waits"
    )]
    pub async fn bind(endpoint: String) -> io::Result<Self> {
        let server = compio::fs::named_pipe::ServerOptions::new()
            .first_pipe_instance(true)
            .create(&endpoint)?;
        Ok(Self { endpoint, server })
    }

    /// Accepts forever, handing each pipe to the loop.
    pub async fn serve(self, queue: kanal::Sender<AdminStream>) {
        let Self {
            endpoint,
            mut server,
        } = self;
        let instance = || compio::fs::named_pipe::ServerOptions::new().create(&endpoint);
        info!(%endpoint, "rpc: listening");
        loop {
            if let Err(error) = server.connect().await {
                warn!(%error, "rpc: pipe connect failed");
                // The instance has to be reset before it can listen again.
                let _ = server.disconnect();
                compio::time::sleep(ACCEPT_RETRY).await;
                continue;
            }
            // The next instance comes first, so the pipe's name never goes away
            // between two clients. When that fails, this client is still served.
            let mut next = instance();
            hand_over(&queue, AdminStream::pipe(server));
            server = loop {
                match next {
                    Ok(next) => break next,
                    Err(error) => {
                        error!(%error, "rpc: could not create the next pipe instance");
                        compio::time::sleep(ACCEPT_RETRY).await;
                        next = instance();
                    }
                }
            };
        }
    }
}

/// Serves every `network.listen` address over QUIC, handing each accepted
/// control stream to the loop through the same queue as the pipe.
pub fn spawn_quic_listeners(
    identity: &Rc<quic::Identity>,
    trust: &Trust,
    shared: &SharedTrust,
    addrs: &[String],
    queue: &kanal::Sender<AdminStream>,
) {
    for addr in addrs {
        let identity = Rc::clone(identity);
        let trust = trust.clone();
        let shared = shared.clone();
        let addr = addr.clone();
        let queue = queue.clone();
        compio::runtime::spawn(async move {
            match quic::Listener::bind(addr.as_str(), &identity, shared).await {
                Ok(listener) => serve_quic(listener, identity, trust, queue).await,
                Err(error) => error!(%error, %addr, "quic: bind failed"),
            }
        })
        .detach();
    }
}

/// Serves one bound address for as long as its endpoint is open.
///
/// Each connection is its own task: a stalled handshake or a peer that connects
/// but never opens its control stream must not stop anything else from
/// accepting.
async fn serve_quic(
    listener: quic::Listener,
    identity: Rc<quic::Identity>,
    trust: Trust,
    queue: kanal::Sender<AdminStream>,
) {
    match listener.local_addr() {
        Ok(local) => info!(%local, pin = %identity.pin(), "quic: listening"),
        Err(error) => warn!(%error, "quic: bound but the local address is unknown"),
    }
    while let Some(incoming) = listener.incoming().await {
        let queue = queue.clone();
        let trust = trust.clone();
        let identity = Rc::clone(&identity);
        compio::runtime::spawn(async move {
            let handshake = match quic::accept(incoming, &identity).await {
                Ok(handshake) => handshake,
                Err(error) => {
                    warn!(%error, "quic: handshake failed");
                    return;
                }
            };
            let Some(admission) = admit(&handshake, &trust).await else {
                return;
            };
            let (session, provisional) = match admission {
                Admission::Trusted => match handshake.stream().await {
                    Ok(session) => (session, None),
                    Err(error) => {
                        warn!(%error, "quic: the client opened no control stream");
                        return;
                    }
                },
                Admission::Provisional(provisional) => {
                    // The code has been published; the client sends its
                    // `PairConfirm` once a person has compared the two, so
                    // this waits for that frame and only until the window
                    // closes.
                    let wait = Duration::from_millis(
                        provisional.expires_ms.saturating_sub(quic::now_ms()),
                    );
                    match compio::time::timeout(wait, handshake.stream()).await {
                        Ok(Ok(session)) => (session, Some(provisional)),
                        Ok(Err(error)) => {
                            warn!(%error, "quic: the pairing client opened no stream");
                            return;
                        }
                        Err(_) => {
                            info!(target: "rpc", "quic: a pairing attempt timed out");
                            return;
                        }
                    }
                }
            };
            hand_over(&queue, AdminStream::quic(session, provisional));
        })
        .detach();
    }
}

/// What the allowlist says about one completed handshake.
enum Admission {
    /// A key in `peers.json`: an ordinary connection.
    Trusted,
    /// An unknown key, admitted by an open pairing window: one `PairConfirm`
    /// and nothing else.
    Provisional(Provisional),
}

/// Decides what one handshake is allowed to be.
///
/// A key in the allowlist is an ordinary connection. Anything else — the
/// verifier only let it this far because a pairing window is open — is a
/// provisional one, and its code is published in `pairing.json` for
/// `siphon-daemon pair` to print. `None` drops it: an unknown key with no open
/// window, or a window that cannot be read, is not a connection.
///
/// An unknown client that speaks straight away is dropped too. It is not
/// pairing: it is a UI that thinks it is already paired and retries every few
/// seconds, and recording it would keep replacing the client somebody is trying
/// to pair.
///
/// Both files are read with `compio::fs`: this runs on the reactor, where the
/// blocking calls in [`Peers::load`] would stall every task. The verifier has
/// already admitted the key from its snapshot; the files are read again here
/// because this is where the attempt is recorded and the operator's answer is
/// the authority. `peers.json` is only read: its writes are the loop's
/// ([`Peers`]).
async fn admit(handshake: &quic::Handshake, trust: &Trust) -> Option<Admission> {
    /// How long a client that is pairing has to stay silent. One that is not
    /// sends its `Hello` right behind the handshake.
    const SILENCE: Duration = Duration::from_secs(1);

    let pin = *handshake.pin();
    let sas = *handshake.sas();
    let peers = match Peers::load_async(trust.peers()).await {
        Ok(peers) => peers,
        Err(error) => {
            error!(%error, "quic: refusing every client, peers.json is unreadable");
            return None;
        }
    };
    if peers.allows(&pin) {
        info!(%pin, "quic: client connected");
        return Some(Admission::Trusted);
    }

    if handshake.speaks_within(SILENCE).await {
        info!(target: "rpc", %pin, "quic: dropped an unknown client that was not pairing");
        return None;
    }
    let pairing = match PairingWindow::record_attempt_async(trust.pairing(), &sas, &pin).await {
        Ok(pairing) if pairing.is_open() => pairing,
        Ok(_) => return None,
        Err(error) => {
            warn!(%error, "quic: could not record the pairing attempt");
            return None;
        }
    };
    info!(
        target: "rpc",
        %sas,
        %pin,
        "quic: pairing attempt, compare the code with the client"
    );
    Some(Admission::Provisional(Provisional {
        sas,
        spki: pin,
        expires_ms: pairing.expires_ms(),
    }))
}

#[cfg(all(test, not(miri)))]
mod tests {
    use std::path::PathBuf;
    use std::time::Duration;

    use siphon_shared::riffle::Channel;
    use siphon_shared::riffle::Client;
    use siphon_shared::riffle::ClientEvent;
    use siphon_shared::riffle::Config;
    use siphon_shared::riffle::ConnectError;
    use siphon_shared::riffle::Request;
    use siphon_shared::riffle::Response;
    use siphon_shared::riffle::Snapshot;
    use siphon_shared::riffle::Update;
    use siphon_shared::riffle::quic;

    use super::*;
    use crate::app::App;
    use crate::app::AppInit;
    use crate::arena::ArenaSet;
    use crate::bus::Bus;
    use crate::http::Client as HttpClient;
    use crate::media::SegmentMeta;
    use crate::registry::Options as RegistryOptions;
    use crate::registry::Registry;
    use crate::variant::debug_portrait_variant;
    use crate::variant::debug_variant;

    fn scratch_dir(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("siphon-rpc-test-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    async fn next_config(events: &kanal::AsyncReceiver<ClientEvent>) {
        for _ in 0..50 {
            let event = compio::time::timeout(Duration::from_millis(200), events.recv())
                .await
                .ok()
                .and_then(Result::ok);
            if let Some(ClientEvent::Update(update)) = event
                && matches!(*update, Update::Config(_))
            {
                return;
            }
        }
        panic!("config update did not arrive");
    }

    async fn next_pipeline(
        events: &kanal::AsyncReceiver<ClientEvent>,
        channel: u64,
        removed: bool,
    ) {
        for _ in 0..50 {
            let event = compio::time::timeout(Duration::from_millis(200), events.recv())
                .await
                .ok()
                .and_then(Result::ok);
            let Some(event) = event else {
                continue;
            };
            let ClientEvent::Update(update) = event else {
                continue;
            };
            match *update {
                Update::PipelineUpsert(view) if !removed && view.key.channel == channel => return,
                Update::PipelineRemove(key) if removed && key.channel == channel => return,
                _ => {}
            }
        }
        panic!("pipeline update for channel {channel} did not arrive");
    }

    /// The handshake phase and the write half are one-way each: a provisional
    /// attempt is cleared before the handshake can finish, and a taken writer
    /// is in flight until a write hands it back. The pair it stands on is a
    /// unix socket, so this runs on unix; the state machine it checks is
    /// platform-independent and covered there.
    #[cfg(unix)]
    #[test]
    fn the_handshake_phase_and_writer_are_one_way() {
        compio::runtime::Runtime::new().unwrap().block_on(async {
            let (server, client) = std::os::unix::net::UnixStream::pair().unwrap();
            drop(client);
            let server = compio::net::UnixStream::from_std(server).unwrap();
            let mut stream = AdminStream::pipe(server);
            stream.provisional = Some(Provisional {
                sas: quic::Sas::parse("ABC-123").expect("code"),
                spki: quic::Pin::parse(&"ee".repeat(32)).expect("pin"),
                expires_ms: 1,
            });
            let mut conn = Conn::new(stream);
            assert!(!conn.is_ready());
            assert_eq!(
                conn.provisional().map(|p| p.sas.to_string()),
                Some("ABC-123".to_owned())
            );

            assert!(conn.take_writer().is_some());
            assert!(conn.take_writer().is_none(), "the write half is in flight");

            conn.clear_provisional();
            assert!(conn.provisional().is_none());
            assert!(!conn.is_ready(), "clearing the attempt is not the welcome");
            conn.mark_ready();
            assert!(conn.is_ready());
        });
    }

    #[test]
    fn record_and_stop_round_trip_over_the_admin_socket() {
        let dir = scratch_dir("pipe");
        let runtime = compio::runtime::Runtime::new().unwrap();
        runtime.block_on(async {
            let (endpoint, _) = pipe_daemon(&dir, "record", Some(dir.clone())).await;

            let (client, snapshot) = Client::connect(&endpoint, "test").await.unwrap();
            assert_eq!(snapshot.channels.len(), 1);
            let events = client.events();
            // A second UI must receive the same entity updates.
            let (second, second_snapshot) = Client::connect(&endpoint, "test-2").await.unwrap();
            assert_eq!(second_snapshot.channels.len(), 1);
            let second_events = second.events();

            let response = client
                .request(Request::SetRecord {
                    channel: 7,
                    record: true,
                })
                .await
                .unwrap();
            assert!(matches!(response, Response::Ack));
            next_pipeline(events, 7, false).await;
            next_config(second_events).await;

            let key = StreamKey::new(7, None);
            let before = client.request(Request::GetSnapshot).await.unwrap();
            let Response::Snapshot(before) = before else {
                panic!("a snapshot");
            };
            // The pipe carries media on this same connection: a lane attaches
            // and reports itself, and closing it releases the claim. What the
            // frames look like is the media test below.
            let response = client
                .request(Request::StreamOpen {
                    key: key.clone(),
                    playback: StreamPlayback {
                        position: PlaybackPosition::Live,
                        rate: 1.0,
                        buffer_ms: 30_000,
                        adaptive: false,
                        height: None,
                        less: 0,
                        transcodes: false,
                        focused: false,
                    },
                })
                .await
                .expect("a lane opens over the pipe");
            assert!(matches!(response, Response::Ack));
            let response = client.request(Request::GetSnapshot).await.unwrap();
            let Response::Snapshot(snapshot) = response else {
                panic!("a snapshot");
            };
            assert_eq!(snapshot.lanes.len(), 1, "the pipe's own lane");
            let response = client
                .request(Request::StreamClose { key: key.clone() })
                .await
                .unwrap();
            assert!(matches!(response, Response::Ack));
            let response = client.request(Request::GetSnapshot).await.unwrap();
            let Response::Snapshot(snapshot) = response else {
                panic!("a snapshot");
            };
            assert_eq!(snapshot.lanes.len(), 0);
            assert_eq!(
                snapshot.pipelines.len(),
                before.pipelines.len(),
                "closing the lane releases the claim"
            );

            // Stopping the recording leaves the pipeline to the lane on it.
            let response = client
                .request(Request::StreamOpen {
                    key: key.clone(),
                    playback: StreamPlayback {
                        position: PlaybackPosition::Live,
                        rate: 1.0,
                        buffer_ms: 30_000,
                        adaptive: false,
                        height: None,
                        less: 0,
                        transcodes: false,
                        focused: false,
                    },
                })
                .await
                .expect("a lane opens over the pipe");
            assert!(matches!(response, Response::Ack));
            let response = client
                .request(Request::PipelineStop {
                    key: key.clone(),
                    force: false,
                })
                .await
                .unwrap();
            assert!(matches!(response, Response::Ack));
            next_pipeline(events, 7, false).await;

            // A one-shot recording is a pipeline, not a stored preference.
            let response = client
                .request(Request::RecordOnce {
                    channel: 7,
                    quality: None,
                })
                .await
                .unwrap();
            assert!(matches!(response, Response::Ack));
            next_pipeline(events, 7, false).await;

            let response = client
                .request(Request::PipelineStop { key, force: true })
                .await
                .unwrap();
            assert!(matches!(response, Response::Ack));
            next_pipeline(events, 7, true).await;
        });
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A daemon with one QUIC listener, plus the two keys and the trust state
    /// the tests need.
    struct QuicDaemon {
        endpoint: String,
        pin: quic::Pin,
        identity: quic::Identity,
        trust: Trust,
        /// The snapshot the listener's verifier reads; the app loop refreshes it
        /// every second, and tests call [`Self::refresh`] to skip the wait.
        shared: SharedTrust,
        /// Fixture segments for the first pipeline this daemon spawns.
        fixture: FixtureSource,
    }

    impl QuicDaemon {
        /// Allows the test client's key.
        async fn allow_client(&self) {
            Peers::load(self.trust.peers())
                .unwrap()
                .add("test", self.identity.pin())
                .unwrap();
            self.refresh().await;
        }

        async fn connect(&self) -> Result<(Client, Snapshot), ConnectError> {
            Client::connect_quic(&self.endpoint, &self.pin, &self.identity, "test").await
        }

        /// Publishes the files into the snapshot, as the daemon's tick does.
        async fn refresh(&self) {
            self.trust.refresh(&self.shared).await.expect("refresh");
        }
    }

    /// Fixture segments for the first pipeline a test daemon spawns, and how
    /// many consumers it is serving. The registry is inside the app, so the
    /// source is created here and handed over.
    struct FixtureSource {
        fixture: kanal::Sender<crate::scheduler::SegmentMessage>,
        consumers: Rc<Cell<usize>>,
    }

    /// Builds the daemon the carrier tests share: a real [`App`], a registry with
    /// one seeded channel and the loop. The caller owns the listener and feeds
    /// `accept`. With no `output` to record into, its first pipeline is fed from
    /// the test rather than a playlist.
    fn spawn_daemon(
        dir: &std::path::Path,
        accept: kanal::AsyncReceiver<AdminStream>,
        trust: Option<Trust>,
        shared: SharedTrust,
        output: Option<PathBuf>,
    ) -> Option<FixtureSource> {
        let http = Rc::new(HttpClient::new());
        let (downloaders_tx, downloaders_rx) = kanal::bounded(32);
        crate::downloader::spawn_downloaders::<1>(&http, &downloaders_rx);

        let fixed = output.is_none();
        let bus = Bus::new();
        let (jobs_tx, jobs_rx) = kanal::unbounded();
        let registry = Registry::new(
            Rc::clone(&http),
            Rc::new(ArenaSet::new()),
            downloaders_tx.to_async(),
            RegistryOptions {
                client_id: None,
                device_id: None,
                recording: crate::registry::Recording {
                    output,
                    dual_format: false,
                    quality: siphon_shared::settings::PreferredQuality::Source,
                },
                notify: None,
                keep_runs: false,
            },
            Rc::clone(&bus),
            jobs_tx.clone(),
        );
        registry.seed_channel(
            "sunnys",
            7,
            false,
            vec![debug_variant("mock"), debug_portrait_variant("mock")],
            std::num::NonZeroU64::new(42).unwrap(),
        );
        let fixture = fixed.then(|| {
            let (fixture, consumers) = registry.fixture_source();
            FixtureSource { fixture, consumers }
        });

        let daemon = App::new(AppInit {
            config: Config {
                channels: vec![Channel {
                    login: "sunnys".to_owned(),
                    id: 7,
                    display_name: Some("Sunnys".to_owned()),
                    record: false,
                    ..Channel::default()
                }],
                ..Config::default()
            },
            private: crate::config::Private::default(),
            config_path: dir.join("config.json"),
            broadcasts_path: None,
            chat_history_path: None,
            client: Rc::clone(&http),
            registry,
            bus,
            accept,
            jobs: jobs_rx.to_async(),
            jobs_tx,
            client_id: None,
            trust,
            trust_shared: shared,
        });
        compio::runtime::spawn(daemon.run()).detach();
        fixture
    }

    /// Builds the QUIC daemon: the shared one, plus its listener and the two
    /// identities.
    async fn quic_daemon(dir: &std::path::Path) -> QuicDaemon {
        let state = dir.join("state");
        std::fs::create_dir_all(&state).unwrap();
        let trust = Trust::new(&state);
        let shared = SharedTrust::default();
        let (accept_tx, accept_rx) = kanal::unbounded();
        let identity = Rc::new(quic::Identity::load_or_create(&state).expect("identity"));
        let client_identity =
            quic::Identity::load_or_create_client(&dir.join("ui")).expect("client identity");
        let listener = quic::Listener::bind("127.0.0.1:0", &identity, shared.clone())
            .await
            .expect("bind");
        let endpoint = listener.local_addr().expect("local addr").to_string();
        compio::runtime::spawn(serve_quic(
            listener,
            Rc::clone(&identity),
            trust.clone(),
            accept_tx,
        ))
        .detach();

        let fixture = spawn_daemon(
            dir,
            accept_rx.to_async(),
            Some(trust.clone()),
            shared.clone(),
            None,
        )
        .expect("a fixture source");

        QuicDaemon {
            endpoint,
            pin: *identity.pin(),
            identity: client_identity,
            trust,
            shared,
            fixture,
        }
    }

    /// An endpoint of this process and test alone.
    fn test_endpoint(name: &str) -> String {
        siphon_shared::riffle::admin_endpoint(&format!("test-{}-{name}", std::process::id()))
    }

    /// Builds the pipe daemon: the shared one, plus its local listener.
    async fn pipe_daemon(
        dir: &std::path::Path,
        name: &str,
        output: Option<PathBuf>,
    ) -> (String, Option<FixtureSource>) {
        let (accept_tx, accept_rx) = kanal::unbounded();
        let endpoint = test_endpoint(name);
        let listener = AdminListener::bind(endpoint.clone()).await.expect("bind");
        compio::runtime::spawn(listener.serve(accept_tx)).detach();
        let fixture = spawn_daemon(
            dir,
            accept_rx.to_async(),
            None,
            SharedTrust::default(),
            output,
        );
        (endpoint, fixture)
    }

    /// Waits for the daemon to publish a pairing attempt, as `pair` does.
    async fn published_attempt(trust: &Trust) -> quic::PairingAttempt {
        for _ in 0..100 {
            if let Some(attempt) =
                PairingWindow::read(trust.pairing()).and_then(|w| w.attempt().cloned())
            {
                return attempt;
            }
            compio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("the daemon never published a pairing attempt");
    }

    /// The client half of one pairing attempt, as the UI's screen would make it.
    async fn begin_pairing(daemon: &QuicDaemon) -> siphon_shared::riffle::Pairing {
        siphon_shared::riffle::Pairing::begin(&daemon.endpoint, &daemon.pin, &daemon.identity)
            .await
            .expect("provisional handshake")
    }

    /// The whole control plane over QUIC: a real [`App`], the existing
    /// handshake, the snapshot and one query. Only the carrier differs from
    /// the pipe test above.
    #[test]
    fn a_control_plane_round_trip_over_quic() {
        let dir = scratch_dir("quic");
        let runtime = compio::runtime::Runtime::new().unwrap();
        runtime.block_on(async {
            let daemon = quic_daemon(&dir).await;
            // The daemon's allowlist is the only thing that admits a client, and
            // the verifier sees it through the snapshot the tick publishes.
            daemon.allow_client().await;

            let (client, snapshot) = daemon.connect().await.expect("quic connect");
            assert_eq!(snapshot.channels.len(), 1);
            // The connect path keeps the connection, so the media lane has a
            // datagram channel on the same connection as the control stream.
            assert!(
                client
                    .datagrams()
                    .is_some_and(|channel| channel.max_size().is_some()),
                "a QUIC client keeps its datagram channel"
            );

            let response = client.request(Request::GetSnapshot).await.unwrap();
            assert!(matches!(response, Response::Snapshot(_)));
        });
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A real QUIC connection opens a lane, and media flows: the fixture
    /// segment is demuxed, packed and pushed as datagrams on the same
    /// connection as the control plane, where the client's `recv` sees valid
    /// object headers with monotonic ids and the keyframe bit on the segment's
    /// opening access unit.
    #[test]
    fn a_lane_pushes_media_datagrams_over_quic() {
        let dir = scratch_dir("quic-media");
        let runtime = compio::runtime::Runtime::new().unwrap();
        runtime.block_on(async {
            let Some(segment) = std::fs::read(
                std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                    .join("../../captures/servermock/live/000000.ts"),
            )
            .ok() else {
                println!("captures/ is absent; skipping the media lane test");
                return;
            };
            let daemon = quic_daemon(&dir).await;
            daemon.allow_client().await;

            let (client, _) = daemon.connect().await.expect("quic connect");
            let key = StreamKey::new(7, None);
            let response = client
                .request(Request::StreamOpen {
                    key: key.clone(),
                    playback: StreamPlayback {
                        position: PlaybackPosition::Live,
                        rate: 1.0,
                        buffer_ms: 30_000,
                        adaptive: false,
                        height: None,
                        less: 0,
                        transcodes: false,
                        focused: false,
                    },
                })
                .await
                .expect("stream open");
            assert!(matches!(response, Response::Ack));

            // One HLS segment, as the scheduler would have spooled it.
            let arena = Rc::new(ArenaSet::new());
            // Collect from before the segment is fed: the producer may send
            // the whole segment the moment it lands, and datagrams the
            // client is not yet receiving are dropped by the carrier.
            let datagrams = client.datagrams().expect("a datagram channel");
            let budget = datagrams.max_size().expect("a negotiated budget");
            let (done_tx, done_rx) = kanal::bounded(1);
            let collector_datagrams = datagrams.clone();
            compio::runtime::spawn(async move {
                let datagrams = collector_datagrams;
                let mut received = Vec::new();
                while let Ok(Some(datagram)) =
                    compio::time::timeout(Duration::from_millis(300), datagrams.recv()).await
                {
                    received.push(datagram);
                }
                let _ = done_tx.send(received);
            })
            .detach();
            // Let the collector park in recv before the producer can blast:
            // datagrams that land before the first poll can be dropped by
            // the carrier's receive buffer.
            compio::time::sleep(Duration::from_millis(50)).await;

            let send = |arena: &Rc<ArenaSet>, bytes: &[u8], sequence, timestamp_ms| {
                daemon
                    .fixture
                    .fixture
                    .send(crate::scheduler::SegmentMessage::Segment(spooled(
                        arena,
                        bytes,
                        sequence,
                        timestamp_ms,
                    )))
                    .expect("fixture segment");
            };
            send(&arena, &segment, 1, 0);

            // Until the lane goes quiet; the whole segment is inside the
            // client's buffer, so the producer sends all of it.
            let received = done_rx.to_async().recv().await.expect("collector finished");
            assert!(
                received.len() > 1,
                "a 2 s segment is many datagrams, got {}",
                received.len()
            );

            // Every datagram is one object, within the path's budget.
            let mut objects = Vec::new();
            for datagram in &received {
                assert!(
                    datagram.len() <= budget,
                    "a datagram is {} bytes, past the {budget} byte budget",
                    datagram.len()
                );
                objects.push(
                    siphon_shared::riffle::Object::decode_datagram(datagram)
                        .expect("a valid object header"),
                );
            }
            // Audio is sent twice, so the same id repeats; every id is distinct
            // otherwise and arrives in order.
            let mut ids: Vec<u64> = objects.iter().map(|object| object.obj_id).collect();
            ids.dedup();
            assert!(
                ids.windows(2).all(|pair| pair[0] < pair[1]),
                "obj_id increases across the segment"
            );
            let first_video = objects
                .iter()
                .enumerate()
                .find(|(_, object)| object.class == siphon_shared::riffle::Class::Video)
                .map(|(index, _)| index)
                .expect("the fixture has video");
            assert!(
                objects[first_video]
                    .flags
                    .contains(siphon_shared::riffle::Flags::KEYFRAME),
                "the segment's first access unit is an IDR"
            );
            assert!(
                objects
                    .iter()
                    .any(|object| object.class == siphon_shared::riffle::Class::Audio),
                "the fixture has audio"
            );
            assert_eq!(
                daemon.fixture.consumers.get(),
                1,
                "the lane is one consumer of the pipeline"
            );

            // The counters the UI reads come from the same path.
            let response = client.request(Request::GetSnapshot).await.unwrap();
            let Response::Snapshot(snapshot) = response else {
                panic!("a snapshot");
            };
            assert_eq!(snapshot.lanes.len(), 1, "this connection's lane");
            assert_eq!(snapshot.lanes[0].dropped_video, 0);

            // A second segment, then a seek into its first millisecond: the
            // answer is that segment's keyframe, and the producer restarts
            // there rather than carrying on from the edge.
            let second = std::fs::read(
                std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                    .join("../../captures/servermock/live/000001.ts"),
            )
            .expect("the second fixture");
            send(&arena, &second, 2, 2_000);
            let mut latest = Vec::new();
            while let Ok(Some(datagram)) =
                compio::time::timeout(Duration::from_millis(300), datagrams.recv()).await
            {
                latest.push(datagram);
            }
            assert!(!latest.is_empty(), "the second segment was served");
            let first_lane = objects[0].lane;

            let response = client
                .request(Request::StreamSeek {
                    key: key.clone(),
                    target: PlaybackPosition::Absolute { pts_ms: 2_000 },
                })
                .await
                .expect("stream seek");
            let Response::StreamStarted(started) = response else {
                panic!("a started position, got {response:?}");
            };
            assert_eq!(started.start_sequence, 2, "the segment that holds it");
            assert_eq!(started.start_pts_ms, 2_000, "its keyframe, not the target");
            assert!(!started.trimmed, "the window still held the target");

            // Flush whatever the replaced producer had already queued, so the
            // media below can only be the restarted one's.
            while compio::time::timeout(Duration::from_millis(300), datagrams.recv())
                .await
                .is_ok()
            {}

            // One more published segment is what makes the fixture feed adopt
            // the new registration; it replays the window, of which the
            // restarted producer must skip the part before the seek segment.
            send(&arena, &segment, 3, 4_000);
            let mut resumed = Vec::new();
            while let Ok(Some(datagram)) =
                compio::time::timeout(Duration::from_millis(300), datagrams.recv()).await
            {
                resumed.push(datagram);
            }
            let second_keyframe = crate::media::wire::SegmentSource::open(&second, None)
                .expect("the second fixture demuxes")
                .access_units()
                .find(|unit| unit.track == crate::media::wire::Track::Video)
                .expect("the fixture has video")
                .pts;
            let (pts, _) = resumed
                .iter()
                .find_map(|datagram| {
                    let object =
                        siphon_shared::riffle::Object::decode_datagram(datagram).expect("a header");
                    (object.class == siphon_shared::riffle::Class::Video && object.frag_offset == 0)
                        .then(|| siphon_shared::riffle::object::timestamps(object.payload))
                        .flatten()
                })
                .expect("the restarted producer serves video");
            assert_eq!(
                pts, second_keyframe,
                "the replay started at the seek segment's keyframe"
            );
            assert_eq!(
                resumed
                    .iter()
                    .find_map(|datagram| {
                        siphon_shared::riffle::Object::decode_datagram(datagram).ok()
                    })
                    .expect("an object")
                    .lane,
                first_lane,
                "a restarted producer keeps its lane's object-id range"
            );

            // Closing the lane releases the pipeline and unregisters the
            // consumer; a later segment reaches nobody.
            let response = client.request(Request::StreamClose { key }).await.unwrap();
            assert!(matches!(response, Response::Ack));
            let response = client.request(Request::GetSnapshot).await.unwrap();
            let Response::Snapshot(snapshot) = response else {
                panic!("a snapshot");
            };
            assert_eq!(snapshot.lanes.len(), 0);
            assert_eq!(snapshot.pipelines.len(), 0, "the claim was released");

            // A closed lane's consumer is gone, so a later segment is
            // dispatched to nobody: the producer ended, it was not left parked.
            send(&arena, &segment, 4, 6_000);
            for _ in 0..50 {
                if daemon.fixture.consumers.get() == 0 {
                    break;
                }
                compio::time::sleep(Duration::from_millis(10)).await;
            }
            assert_eq!(
                daemon.fixture.consumers.get(),
                0,
                "the lane unregistered when it closed"
            );
        });
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A recording is listed, plays from its files over the same lane as a live
    /// channel, and leaves out what it does not have.
    #[test]
    fn a_recording_plays_over_the_pipe() {
        use siphon_shared::riffle::PipeMedia;

        use crate::disk::library::tests::playable;

        let dir = scratch_dir("pipe-recording");
        let output = dir.join("recordings");
        playable(&output.join("99/source"));
        let runtime = compio::runtime::Runtime::new().unwrap();
        runtime.block_on(async {
            let (endpoint, _) = pipe_daemon(&dir, "recording", Some(output)).await;
            let (client, _) = Client::connect(&endpoint, "test")
                .await
                .expect("pipe connect");
            let frames = client.frames().cloned().expect("a pipe frame channel");
            let received = async || {
                let mut pts = Vec::new();
                while let Ok(Ok(frame)) =
                    compio::time::timeout(Duration::from_millis(300), frames.recv()).await
                {
                    if let PipeMedia::Object(frame) = frame {
                        let object =
                            siphon_shared::riffle::Object::decode_datagram(frame.payload())
                                .expect("an object");
                        let at = object.payload[..8].try_into().expect("a timestamp");
                        // The media's own clock, as `playable` has it.
                        pts.push(i64::from_be_bytes(at) / 90 - 85_000);
                    }
                }
                pts
            };

            let response = client.request(Request::GetRecordings).await.unwrap();
            let Response::Recordings(listed) = response else {
                panic!("the recordings");
            };
            assert_eq!(listed.len(), 1);
            let key = listed[0].key();
            let open = |pts_ms| Request::StreamOpen {
                key: key.clone(),
                playback: StreamPlayback {
                    position: PlaybackPosition::Absolute { pts_ms },
                    rate: 1.0,
                    buffer_ms: 30_000,
                    adaptive: false,
                    height: None,
                    less: 0,
                    transcodes: false,
                    focused: false,
                },
            };

            // Everything fits the buffer.
            let response = client.request(open(0)).await.expect("stream open");
            let Response::StreamStarted(started) = response else {
                panic!("where it starts");
            };
            assert_eq!(started.start_pts_ms, 5_000);
            let second = |from: i64| (0..10).map(move |frame| from + frame * 100);
            let all: Vec<i64> = [5_000, 6_000, 17_000]
                .into_iter()
                .flat_map(second)
                .collect();
            assert_eq!(received().await, all);

            let response = client
                .request(Request::StreamSeek {
                    key: key.clone(),
                    target: PlaybackPosition::Absolute { pts_ms: 6_300 },
                })
                .await
                .expect("a seek");
            let Response::StreamStarted(started) = response else {
                panic!("where it starts");
            };
            assert_eq!((started.start_pts_ms, started.trimmed), (6_000, false));
            assert_eq!(received().await, all[10..]);

            // It has no pipeline, and closing it takes none away.
            let response = client.request(Request::GetSnapshot).await.unwrap();
            let Response::Snapshot(snapshot) = response else {
                panic!("a snapshot");
            };
            assert_eq!((snapshot.lanes.len(), snapshot.pipelines.len()), (1, 0));
            let close = Request::StreamClose { key: key.clone() };
            let response = client.request(close).await.unwrap();
            assert!(matches!(response, Response::Ack));

            // One that is gone is an error, and not a channel to look up.
            std::fs::remove_dir_all(dir.join("recordings/99")).expect("removed");
            assert!(client.request(open(0)).await.is_err());
        });
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A real pipe connection opens a lane and media flows on the same
    /// connection as the control plane: the fixture segment is demuxed, packed
    /// and written as class-1 frames into the connection's out buffer, so the
    /// client's frame channel sees valid object headers, in order, with the
    /// keyframe bit on the opening access unit.
    #[test]
    fn a_lane_pushes_media_frames_over_the_pipe() {
        use siphon_shared::riffle::FrameClass;
        use siphon_shared::riffle::PipeMedia;
        use siphon_shared::riffle::object::DATAGRAM_HEADER;

        let dir = scratch_dir("pipe-media");
        let runtime = compio::runtime::Runtime::new().unwrap();
        runtime.block_on(async {
            let Some(segment) = std::fs::read(
                std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                    .join("../../captures/servermock/live/000000.ts"),
            )
            .ok() else {
                println!("captures/ is absent; skipping the pipe media test");
                return;
            };
            let (endpoint, fixture) = pipe_daemon(&dir, "media", None).await;
            let fixture = fixture.expect("a fixture source");
            let (client, _) = Client::connect(&endpoint, "test")
                .await
                .expect("pipe connect");
            // The same connection, two carriers: datagrams for QUIC only, and
            // the pipe's media as frames.
            assert!(client.datagrams().is_none(), "the pipe has no datagrams");
            let frames = client.frames().cloned().expect("a pipe frame channel");

            let key = StreamKey::new(7, None);
            let response = client
                .request(Request::StreamOpen {
                    key: key.clone(),
                    playback: StreamPlayback {
                        position: PlaybackPosition::Live,
                        rate: 1.0,
                        buffer_ms: 30_000,
                        adaptive: false,
                        height: None,
                        less: 0,
                        transcodes: false,
                        focused: false,
                    },
                })
                .await
                .expect("stream open");
            assert!(matches!(response, Response::Ack));

            let arena = Rc::new(ArenaSet::new());
            fixture
                .fixture
                .send(crate::scheduler::SegmentMessage::Segment(spooled(
                    &arena, &segment, 1, 0,
                )))
                .expect("fixture segment");

            // Collect until the lane goes quiet; the whole segment is inside the
            // client's buffer, so the producer sends all of it.
            let mut received = Vec::new();
            let first = compio::time::timeout(Duration::from_secs(5), frames.recv()).await;
            assert!(
                matches!(first, Ok(Ok(PipeMedia::Config { .. }))),
                "the config leads the frames"
            );
            while let Ok(Ok(PipeMedia::Object(frame))) =
                compio::time::timeout(Duration::from_millis(300), frames.recv()).await
            {
                received.push(frame);
            }
            assert!(
                received.len() > 1,
                "a 2 s segment is many frames, got {}",
                received.len()
            );

            // Every frame is one media object, whole, on the pipe's own budget.
            let objects: Vec<_> = received
                .iter()
                .map(|frame| {
                    assert_eq!(frame.class(), FrameClass::Media);
                    assert!(
                        frame.payload().len() <= crate::media::lane::PIPE_BUDGET,
                        "a frame carries {} bytes, past the pipe's budget",
                        frame.payload().len()
                    );
                    let object = siphon_shared::riffle::Object::decode_datagram(frame.payload())
                        .expect("a valid object header");
                    assert_eq!(
                        object.payload.len() + DATAGRAM_HEADER,
                        frame.payload().len(),
                        "the header and the payload are the whole frame"
                    );
                    object
                })
                .collect();
            // Audio is sent twice, so the same id repeats; every id is distinct
            // otherwise and arrives in order.
            let mut ids: Vec<u64> = objects.iter().map(|object| object.obj_id).collect();
            ids.dedup();
            assert!(
                ids.windows(2).all(|pair| pair[0] < pair[1]),
                "obj_id increases across the segment"
            );
            let first_video = objects
                .iter()
                .position(|object| object.class == siphon_shared::riffle::Class::Video)
                .expect("the fixture has video");
            assert!(
                objects[first_video]
                    .flags
                    .contains(siphon_shared::riffle::Flags::KEYFRAME),
                "the segment's first access unit is an IDR"
            );
            assert!(
                objects
                    .iter()
                    .any(|object| object.class == siphon_shared::riffle::Class::Audio),
                "the fixture has audio"
            );
            assert_eq!(
                fixture.consumers.get(),
                1,
                "the lane is one consumer of the pipeline"
            );

            // The counters the UI reads come from the same path, and nothing was
            // lost to the out buffer's ceiling.
            let response = client.request(Request::GetSnapshot).await.unwrap();
            let Response::Snapshot(snapshot) = response else {
                panic!("a snapshot");
            };
            assert_eq!(snapshot.lanes.len(), 1, "this connection's lane");
            assert_eq!(snapshot.lanes[0].dropped_video, 0);

            // Closing the lane releases the pipeline and unregisters the
            // consumer; a later segment reaches nobody.
            let response = client.request(Request::StreamClose { key }).await.unwrap();
            assert!(matches!(response, Response::Ack));
            let response = client.request(Request::GetSnapshot).await.unwrap();
            let Response::Snapshot(snapshot) = response else {
                panic!("a snapshot");
            };
            assert_eq!(snapshot.lanes.len(), 0);
            assert_eq!(snapshot.pipelines.len(), 0, "the claim was released");
            fixture
                .fixture
                .send(crate::scheduler::SegmentMessage::Segment(spooled(
                    &arena, &segment, 2, 2_000,
                )))
                .expect("fixture segment");
            for _ in 0..50 {
                if fixture.consumers.get() == 0 {
                    break;
                }
                compio::time::sleep(Duration::from_millis(10)).await;
            }
            assert_eq!(
                fixture.consumers.get(),
                0,
                "the lane unregistered when it closed"
            );
        });
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Writes one segment into a spool, as a completed fetch leaves it.
    fn spooled(
        arena: &Rc<ArenaSet>,
        bytes: &[u8],
        sequence_num: u64,
        timestamp_ms: u64,
    ) -> crate::scheduler::LiveSegment {
        let wakes = crate::spool::WakeSet::new();
        let (mut writer, reader) = crate::spool::Spool::open(arena, &wakes).expect("spool");
        let mut offset = 0;
        while offset < bytes.len() {
            let tail = writer.tail().expect("spool capacity");
            let len = tail.len().min(bytes.len() - offset);
            tail[..len].copy_from_slice(&bytes[offset..offset + len]);
            writer.commit(len);
            offset += len;
        }
        drop(writer);
        crate::scheduler::LiveSegment {
            discontinuity: false,
            meta: SegmentMeta {
                sequence: sequence_num,
                start_ms: crate::media::BroadcastMs::new(timestamp_ms),
                duration_ms: 2_000,
                pdt_ms: None,
            },
            data: reader.into(),
        }
    }

    /// No allowlist entry and no window: the handshake is refused, so the
    /// daemon never serves the client anything.
    #[test]
    fn an_unlisted_client_is_refused_by_the_handshake() {
        let dir = scratch_dir("quic-refused");
        let runtime = compio::runtime::Runtime::new().unwrap();
        runtime.block_on(async {
            let daemon = quic_daemon(&dir).await;
            let result = daemon.connect().await;
            assert!(result.is_err(), "an unlisted key must not connect");
        });
        let _ = std::fs::remove_dir_all(dir);
    }

    /// The whole pairing flow: the daemon publishes the code, the operator
    /// approves it, the client sends it back, and the key lands in
    /// `peers.json`.
    #[test]
    fn a_matching_pairing_code_adds_the_client() {
        let dir = scratch_dir("quic-pair");
        let runtime = compio::runtime::Runtime::new().unwrap();
        runtime.block_on(async {
            let daemon = quic_daemon(&dir).await;
            PairingWindow::open(daemon.trust.pairing(), Duration::from_secs(120)).unwrap();
            // The verifier reads the snapshot, so opening the window on disk is
            // only half of it: this is what the daemon's tick would do.
            daemon.refresh().await;

            let pairing = begin_pairing(&daemon).await;
            let attempt = published_attempt(&daemon.trust).await;
            assert_eq!(attempt.sas, *pairing.sas(), "both sides derive one code");
            assert!(PairingWindow::decide(daemon.trust.pairing(), &attempt, true).unwrap());

            let (client, snapshot) = pairing.confirm("test-ui").await.expect("paired");
            assert_eq!(snapshot.channels.len(), 1);
            // The connection is ordinary from here: a request round-trips.
            let response = client.request(Request::GetSnapshot).await.unwrap();
            assert!(matches!(response, Response::Snapshot(_)));

            let peers = Peers::load(daemon.trust.peers()).unwrap();
            assert_eq!(peers.entries().len(), 1, "the key was written");
            assert_eq!(peers.entries()[0].spki, *daemon.identity.pin());
            assert_eq!(peers.entries()[0].name, "test-ui");
            assert!(peers.entries()[0].added_ms > 0);
            assert!(
                !PairingWindow::read(daemon.trust.pairing())
                    .unwrap()
                    .is_open(),
                "a successful pairing closes the window"
            );
        });
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A code that is not the daemon's closes the connection and writes
    /// nothing.
    #[test]
    fn a_mismatched_pairing_code_adds_nothing() {
        let dir = scratch_dir("quic-pair-wrong");
        let runtime = compio::runtime::Runtime::new().unwrap();
        runtime.block_on(async {
            use siphon_shared::riffle::ClientMessage;
            use siphon_shared::riffle::codec;

            let daemon = quic_daemon(&dir).await;
            PairingWindow::open(daemon.trust.pairing(), Duration::from_secs(120)).unwrap();
            daemon.refresh().await;

            let session = quic::connect(&daemon.endpoint, &daemon.pin, &daemon.identity)
                .await
                .expect("provisional handshake");
            published_attempt(&daemon.trust).await;
            let (mut reader, mut writer, _) = session.into_parts();
            codec::write(
                &mut writer,
                &ClientMessage::PairConfirm {
                    sas: quic::Sas::parse("000-000").expect("code"),
                    name: "impostor".to_owned(),
                },
            )
            .await
            .expect("write the wrong code");
            // The daemon drops the connection rather than answering.
            let reply: Result<ServerMessage, _> = siphon_shared::riffle::FrameReader::new()
                .read(&mut reader)
                .await;
            assert!(reply.is_err(), "a wrong code must not be answered");
            assert!(
                PairingWindow::read(daemon.trust.pairing())
                    .unwrap()
                    .attempt()
                    .is_none_or(|attempt| attempt.decision == quic::Decision::Pending),
                "nothing approved this attempt"
            );
            let peers = Peers::load(daemon.trust.peers()).unwrap();
            assert!(peers.entries().is_empty(), "no key was written");
        });
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A client that already thinks it is paired retries on its own. It must not
    /// take the window from the client somebody is pairing.
    #[test]
    fn a_client_that_is_not_pairing_leaves_the_attempt_alone() {
        let dir = scratch_dir("quic-pair-busy");
        let runtime = compio::runtime::Runtime::new().unwrap();
        runtime.block_on(async {
            let daemon = quic_daemon(&dir).await;
            PairingWindow::open(daemon.trust.pairing(), Duration::from_mins(2)).unwrap();
            daemon.refresh().await;
            let _pairing = begin_pairing(&daemon).await;
            let attempt = published_attempt(&daemon.trust).await;

            let stale = quic::Identity::load_or_create_client(&dir.join("stale")).unwrap();
            let refused = Client::connect_quic(&daemon.endpoint, &daemon.pin, &stale, "test").await;
            assert!(refused.is_err(), "an unknown key is served nothing");
            assert_eq!(published_attempt(&daemon.trust).await, attempt);
        });
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Deleting a key from `peers.json` ends the connection it already has.
    #[test]
    fn a_revoked_client_is_disconnected() {
        let dir = scratch_dir("quic-revoke");
        let runtime = compio::runtime::Runtime::new().unwrap();
        runtime.block_on(async {
            let daemon = quic_daemon(&dir).await;
            daemon.allow_client().await;
            let (client, _) = daemon.connect().await.expect("quic connect");
            std::fs::write(daemon.trust.peers(), r#"{"peers":[]}"#).unwrap();
            compio::time::timeout(Duration::from_secs(5), async {
                while client.events().recv().await.is_ok() {}
            })
            .await
            .expect("the connection ends");
        });
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Two daemons would record the same broadcasts into the same files.
    #[test]
    fn a_second_daemon_cannot_have_the_endpoint() {
        let runtime = compio::runtime::Runtime::new().unwrap();
        runtime.block_on(async {
            let endpoint = test_endpoint("second");
            let first = AdminListener::bind(endpoint.clone()).await.expect("bind");
            assert!(AdminListener::bind(endpoint.clone()).await.is_err());
            drop(first);
            AdminListener::bind(endpoint)
                .await
                .expect("free once the first is gone");
        });
    }

    #[cfg(unix)]
    mod raw {
        //! The daemon's side of the protocol, spoken to byte for byte.

        use compio::net::UnixStream;
        use siphon_shared::riffle::ClientMessage;
        use siphon_shared::riffle::FrameReader;
        use siphon_shared::riffle::MAGIC;
        use siphon_shared::riffle::PROTOCOL_VERSION;

        use super::*;

        const fn hello(protocol: u16) -> ClientMessage {
            ClientMessage::Hello {
                magic: MAGIC,
                protocol,
                app_version: String::new(),
            }
        }

        fn with_daemon(name: &str, test: impl AsyncFnOnce(UnixStream)) {
            let dir = scratch_dir(name);
            compio::runtime::Runtime::new().unwrap().block_on(async {
                let (endpoint, _) = pipe_daemon(&dir, name, None).await;
                let stream = UnixStream::connect(&endpoint).await.expect("connect");
                compio::time::timeout(Duration::from_secs(20), test(stream))
                    .await
                    .expect("the daemon answered");
            });
            let _ = std::fs::remove_dir_all(dir);
        }

        /// The client hears the end although it said nothing more and a read of
        /// its connection was armed on the daemon's side.
        #[test]
        fn another_protocol_version_is_told_why_and_disconnected() {
            with_daemon("raw-version", async |mut stream| {
                codec::write(&mut stream, &hello(PROTOCOL_VERSION + 1))
                    .await
                    .expect("hello");
                let mut frames = FrameReader::new();
                let reply = frames.read(&mut stream).await;
                assert!(matches!(reply, Ok(ServerMessage::Rejected(_))));
                let end: Result<ServerMessage, _> = frames.read(&mut stream).await;
                assert!(end.is_err());
            });
        }

        #[test]
        fn a_request_before_the_hello_ends_the_connection() {
            with_daemon("raw-early", async |mut stream| {
                let request = ClientMessage::Request {
                    id: 0,
                    request: Request::GetSnapshot,
                };
                codec::write(&mut stream, &request).await.expect("request");
                let reply: Result<ServerMessage, _> = FrameReader::new().read(&mut stream).await;
                assert!(reply.is_err());
            });
        }

        /// The answers to one burst are several times [`MAX_OUT`].
        #[test]
        fn a_burst_of_requests_is_answered_in_full() {
            const REQUESTS: u64 = 2_000;

            with_daemon("raw-burst", async |mut stream| {
                let mut burst = Vec::new();
                codec::encode(&hello(PROTOCOL_VERSION), &mut burst).expect("encode");
                for id in 0..REQUESTS {
                    // A long setting makes every snapshot long.
                    let request = if id == 0 {
                        Request::SetRecordDir(Some("d".repeat(4096)))
                    } else {
                        Request::GetSnapshot
                    };
                    codec::encode(&ClientMessage::Request { id, request }, &mut burst)
                        .expect("encode");
                }
                let mut writer = stream.clone();
                compio::runtime::spawn(async move { writer.write_all(burst).await.0 }).detach();

                let mut frames = FrameReader::new();
                let mut answered = 0;
                while answered < REQUESTS {
                    let message: ServerMessage =
                        frames.read(&mut stream).await.expect("still connected");
                    if let ServerMessage::Response { id, .. } = message {
                        assert_eq!(id, answered);
                        answered += 1;
                    }
                }
            });
        }
    }
}
