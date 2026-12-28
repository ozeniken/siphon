//! Client half of the Siphon RPC: Hello, one full snapshot, then updates.
//!
//! One task owns the connection and both directions. Request sends never
//! consume a completed socket read: a queued request only wakes the task, and
//! the biased select polls the read first. Dropping the wake waiter loses
//! nothing. The read future itself is pinned for a frame's whole read and
//! never dropped mid-flight: a submitted socket read whose future is dropped
//! loses the bytes the kernel already copied into its buffer, desyncing
//! every later frame (measured: a garbage 1.24 GB length after ~85 s of
//! media traffic). The halves are separate values so writes never borrow
//! the read half while that future lives.

use std::cell::Cell;
use std::cell::RefCell;
use std::collections::HashMap;
use std::collections::VecDeque;
use std::future::Future;
use std::pin::pin;
use std::rc::Rc;
use std::time::Duration;

use futures_util::FutureExt as _;
use kanal::AsyncReceiver;
use kanal::AsyncSender;
use kanal::Sender;
use thiserror::Error;

use crate::riffle::codec::CodecError;
use crate::riffle::codec::FrameClass;
use crate::riffle::codec::FrameReader;
use crate::riffle::codec::RiffleFrame;
use crate::riffle::codec::decode;
use crate::riffle::codec::write;
use crate::riffle::endpoint;
use crate::riffle::halves::ReadHalf;
use crate::riffle::halves::WriteHalf;
use crate::riffle::protocol::ClientMessage;
use crate::riffle::protocol::MAGIC;
use crate::riffle::protocol::PROTOCOL_VERSION;
use crate::riffle::protocol::Request;
use crate::riffle::protocol::Response;
use crate::riffle::protocol::RpcError;
use crate::riffle::protocol::ServerMessage;
use crate::riffle::protocol::Snapshot;
use crate::riffle::protocol::StreamConfig;
use crate::riffle::protocol::StreamKey;
use crate::riffle::protocol::Update;
use crate::riffle::quic;
use crate::wake::CellWake as Wake;

/// How long one request may wait for its response.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

/// The local pipe/socket transport, client side.
#[cfg(unix)]
type PlatformStream = compio::net::UnixStream;
#[cfg(windows)]
type PlatformStream = compio::fs::named_pipe::NamedPipeClient;

type ClientReader = ReadHalf<PlatformStream>;
type ClientWriter = WriteHalf<PlatformStream>;

#[derive(Debug, Error)]
pub enum ConnectError {
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Codec(#[from] CodecError),
    #[error("backend speaks protocol {server}, this build speaks {ours}")]
    Protocol { server: u16, ours: u16 },
    #[error("backend rejected the hello: {0}")]
    Rejected(String),
    #[error("backend sent an unexpected first message")]
    Unexpected,
    #[error(transparent)]
    Quic(#[from] quic::Error),
}

/// One asynchronous push from the backend.
#[derive(Debug)]
pub enum ClientEvent {
    Snapshot(Box<Snapshot>),
    /// One entity update. Boxed: it is much larger than a snapshot handle, and
    /// the worker keeps a queue of them.
    Update(Box<Update>),
}

type Pending = Rc<RefCell<HashMap<u64, Sender<Result<Response, RpcError>>>>>;

/// Updates the connection task may queue for its consumer.
///
/// Bounded so a slow consumer stops the socket read instead of growing the
/// queue. Sends wait rather than drop: a lost `Update` desynchronizes the UI,
/// and a lost `Snapshot` is the resync itself.
const EVENT_QUEUE: usize = 512;

/// Decoded media frames waiting for the assembler. Sends wait for space
/// rather than drop: the assembler applies its own backpressure through
/// the decoder feed, and dropping a fragment here would strand the rest
/// of its object to the reassembly deadline. 512 deep absorbs scheduling
/// jitter between the read task and the assembler task.
const MEDIA_QUEUE: usize = 512;

/// What the UI writes and the connection task drains.
struct Outbox {
    queue: RefCell<VecDeque<ClientMessage>>,
    wake: Rc<Wake>,
    closed: Cell<bool>,
}

impl Outbox {
    /// Writes everything queued. `false` when the connection is over.
    async fn flush(&self, wr: &mut ClientWriter) -> bool {
        loop {
            if self.closed.get() {
                return false;
            }
            let message = self.queue.borrow_mut().pop_front();
            let Some(message) = message else { return true };
            if write(wr, &message).await.is_err() {
                return false;
            }
        }
    }

    /// Runs `future` to its end, writing whatever is queued meanwhile. `None`
    /// when the connection ended first, and then the future is dropped.
    ///
    /// The future is polled first: a completed one is never dropped for a queued
    /// request, and losing the wake waiter costs nothing.
    async fn flush_while<F: Future + Unpin>(
        &self,
        wr: &mut ClientWriter,
        mut future: F,
    ) -> Option<F::Output> {
        loop {
            if !self.flush(wr).await {
                return None;
            }
            let woken = self.wake.wait().fuse();
            futures_util::pin_mut!(woken);
            let mut next = (&mut future).fuse();
            futures_util::select_biased! {
                done = next => return Some(done),
                () = woken => {}
            }
        }
    }
}

/// What a pipe connection carries for its lanes, in the order the daemon sent it.
#[derive(Debug)]
pub enum PipeMedia {
    /// A lane's configuration. It shares the frames' channel so that no frame
    /// can overtake it.
    Config {
        lane: u16,
        key: StreamKey,
        config: StreamConfig,
        /// See [`Update::StreamConfig`].
        seamless: bool,
    },
    /// One object, in the datagram form.
    Object(RiffleFrame),
}

/// A connected RPC client. Requests are correlated by id; updates arrive on the
/// channel returned by [`Self::events`]. Dropping it closes the connection.
pub struct Client {
    out: Rc<Outbox>,
    events: AsyncReceiver<ClientEvent>,
    pending: Pending,
    next_id: Cell<u64>,
    datagrams: Option<quic::Datagrams>,
    /// The media of a pipe connection, for [`Self::frames`].
    frames: Option<AsyncReceiver<PipeMedia>>,
    server_version: String,
}

impl Client {
    /// Connects over the local pipe/socket, performs the Hello/Welcome
    /// exchange, and consumes the first snapshot. The remaining traffic is
    /// driven by the connection task.
    pub async fn connect(
        endpoint: &str,
        app_version: &str,
    ) -> Result<(Self, Snapshot), ConnectError> {
        let stream = Rc::new(endpoint::connect(endpoint).await?);
        Self::connect_over(
            ClientReader::Pipe(Rc::clone(&stream)),
            ClientWriter::Pipe(stream),
            Self::hello(app_version),
            None,
        )
        .await
    }

    /// Connects over QUIC, checking the daemon's SPKI against `pin`.
    ///
    /// The pin is the one piece of trust a remote connection has; where a UI
    /// keeps it is the pairing screen's business, and it comes from
    /// [`Pairing::pin`] on the first connection. `identity` is this client's
    /// key, which the daemon has in `peers.json` — or will, if this is the
    /// handshake that pairs it, in which case use [`Pairing`] instead.
    ///
    /// The connection's datagram channel survives this call: it is available
    /// from [`Self::datagrams`] for the media lane.
    pub async fn connect_quic(
        endpoint: &str,
        pin: &quic::Pin,
        identity: &quic::Identity,
        app_version: &str,
    ) -> Result<(Self, Snapshot), ConnectError> {
        let session = quic::connect(endpoint, pin, identity).await?;
        let (reader, writer, datagrams) = session.into_parts();
        Self::connect_over(
            ClientReader::Quic(reader),
            ClientWriter::Quic(writer),
            Self::hello(app_version),
            Some(datagrams),
        )
        .await
    }

    fn hello(app_version: &str) -> ClientMessage {
        ClientMessage::Hello {
            magic: MAGIC,
            protocol: PROTOCOL_VERSION,
            app_version: app_version.to_owned(),
        }
    }

    /// The handshake both carriers share. From here on the transport is just
    /// bytes: framing, the snapshot and the update task do not know which one
    /// they are on.
    async fn connect_over(
        mut rd: ClientReader,
        mut wr: ClientWriter,
        first: ClientMessage,
        datagrams: Option<quic::Datagrams>,
    ) -> Result<(Self, Snapshot), ConnectError> {
        write(&mut wr, &first).await?;

        let mut reader = FrameReader::new();
        let welcome: ServerMessage = reader.read(&mut rd).await?;
        let (protocol, server_version) = match welcome {
            ServerMessage::Welcome {
                protocol,
                server_version,
            } => (protocol, server_version),
            ServerMessage::Rejected(reason) => return Err(ConnectError::Rejected(reason)),
            _ => return Err(ConnectError::Unexpected),
        };
        if protocol != PROTOCOL_VERSION {
            return Err(ConnectError::Protocol {
                server: protocol,
                ours: PROTOCOL_VERSION,
            });
        }

        let first: ServerMessage = reader.read(&mut rd).await?;
        let ServerMessage::Snapshot(snapshot) = first else {
            return Err(ConnectError::Unexpected);
        };
        let snapshot = *snapshot;

        let (events_tx, events_rx) = kanal::bounded(EVENT_QUEUE);
        let pending: Pending = Rc::new(RefCell::new(HashMap::new()));
        let out = Rc::new(Outbox {
            queue: RefCell::new(VecDeque::new()),
            wake: Wake::new(),
            closed: Cell::new(false),
        });
        // A pipe carries media as class-1 frames on the control stream; QUIC
        // carries it as datagrams, so only the pipe needs the frame channel.
        // The assembler is its own task, and a media burst must never hold up
        // a control event behind it.
        let (frames_tx, frames) = if datagrams.is_none() {
            let (tx, rx) = kanal::bounded(MEDIA_QUEUE);
            (Some(tx.to_async()), Some(rx.to_async()))
        } else {
            (None, None)
        };
        let task_pending = Rc::clone(&pending);
        let task_out = Rc::clone(&out);
        compio::runtime::spawn(async move {
            drive(
                rd,
                wr,
                reader,
                task_out,
                task_pending,
                events_tx.to_async(),
                frames_tx,
            )
            .await;
        })
        .detach();

        Ok((
            Self {
                out,
                events: events_rx.to_async(),
                pending,
                next_id: Cell::new(0),
                datagrams,
                frames,
                server_version,
            },
            snapshot,
        ))
    }

    /// The daemon's version and commit, as it gave them in its welcome.
    #[must_use]
    pub fn server_version(&self) -> &str {
        &self.server_version
    }

    /// The datagram channel of a QUIC connection, or `None` on the pipe.
    ///
    /// A QUIC connection keeps the handle it handshook with, so the media lane
    /// and the control plane ride one connection. The pipe has no datagram
    /// channel and does not need one: its media is class-1 frames on the same
    /// stream ([`Self::frames`]).
    #[must_use]
    pub fn datagrams(&self) -> Option<quic::Datagrams> {
        self.datagrams.clone()
    }

    /// The media of a pipe connection, or `None` on QUIC.
    ///
    /// Each frame is one object in the datagram form, so the UI's assembler
    /// takes its payload exactly as it takes a datagram. The lanes'
    /// `StreamConfig` updates arrive here and not in [`Self::events`]. Single consumer: the
    /// media task owns it for the life of the connection.
    #[must_use]
    pub const fn frames(&self) -> Option<&AsyncReceiver<PipeMedia>> {
        self.frames.as_ref()
    }

    /// The stream of `Snapshot`/`Update` events. Closes when the backend
    /// disconnects.
    ///
    /// Borrowed, not cloned: the stream is single-consumer, and handing out a
    /// clone would silently split it between two callers.
    pub const fn events(&self) -> &AsyncReceiver<ClientEvent> {
        &self.events
    }

    /// Ends the connection, also while other handles to it are alive.
    ///
    /// Requests still waiting fail, and the event, frame and datagram channels
    /// close, which is how the tasks that read them learn about it.
    pub fn close(&self) {
        self.out.closed.set(true);
        self.out.wake.wake();
        if let Some(datagrams) = &self.datagrams {
            datagrams.close();
        }
    }

    /// Queues one request without waiting for its ack.
    ///
    /// Intents are fire-and-forget: the state change arrives as an `Update`,
    /// and a rejected intent is reported the same way, so nothing on the UI
    /// path should block on the ack.
    ///
    /// # Errors
    ///
    /// `Disconnected` when the socket has already closed.
    pub fn send(&self, request: Request) -> Result<(), RpcError> {
        self.enqueue(request, None)?;
        Ok(())
    }

    /// Queues one request under a fresh id, with the waiter for its response
    /// when somebody is waiting.
    fn enqueue(
        &self,
        request: Request,
        waiter: Option<Sender<Result<Response, RpcError>>>,
    ) -> Result<u64, RpcError> {
        if self.out.closed.get() {
            return Err(RpcError::Disconnected);
        }
        let id = self.next_id.get();
        self.next_id.set(id.wrapping_add(1));
        if let Some(waiter) = waiter {
            self.pending.borrow_mut().insert(id, waiter);
        }
        self.out
            .queue
            .borrow_mut()
            .push_back(ClientMessage::Request { id, request });
        self.out.wake.wake();
        Ok(id)
    }

    /// Sends one request and waits for its typed result.
    pub async fn request(&self, request: Request) -> Result<Response, RpcError> {
        let (waiter, receiver) = kanal::bounded(1);
        let id = self.enqueue(request, Some(waiter))?;
        match compio::time::timeout(REQUEST_TIMEOUT, receiver.to_async().recv()).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => Err(RpcError::Disconnected),
            Err(_) => {
                self.pending.borrow_mut().remove(&id);
                Err(RpcError::Failed("request timed out".to_owned()))
            }
        }
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        self.close();
    }
}

/// The client side of one pairing attempt.
///
/// Split from [`Client`] because the code has to be shown before anything is
/// sent: the connection is completed and both sides have derived the string,
/// the operator compares this one with the daemon's terminal, and only then
/// does [`Self::confirm`] send it back. Dropping this closes the provisional
/// connection, and the daemon forgets it.
pub struct Pairing {
    session: quic::Session,
}

impl Pairing {
    /// Completes the handshake with a daemon whose pairing window is open.
    ///
    /// Nothing is sent yet, so the daemon is waiting on a provisional
    /// connection that has said nothing.
    pub async fn begin(
        endpoint: &str,
        pin: &quic::Pin,
        identity: &quic::Identity,
    ) -> Result<Self, ConnectError> {
        Ok(Self {
            session: quic::connect(endpoint, pin, identity).await?,
        })
    }

    /// The six characters to compare with the daemon's.
    #[must_use]
    pub const fn sas(&self) -> &quic::Sas {
        self.session.sas()
    }

    /// The daemon's key: what `ui.json`'s `Connection::Remote::fingerprint`
    /// keeps once this succeeds.
    #[must_use]
    pub const fn pin(&self) -> &quic::Pin {
        self.session.pin()
    }

    /// Sends the code. The daemon answers `Welcome` and the snapshot when it
    /// matches, and drops the connection when it does not.
    pub async fn confirm(self, name: &str) -> Result<(Client, Snapshot), ConnectError> {
        let sas = *self.session.sas();
        let (reader, writer, datagrams) = self.session.into_parts();
        Client::connect_over(
            ClientReader::Quic(reader),
            ClientWriter::Quic(writer),
            ClientMessage::PairConfirm {
                sas,
                name: name.to_owned(),
            },
            Some(datagrams),
        )
        .await
    }
}

/// Owns the connection until it ends: reads frames in order and hands each one
/// on before the next is read.
///
/// Requests are written the whole time, also while a frame waits for room in a
/// queue. A stalled decoder stops the media behind it, and must not stop the
/// `StreamClose` that would get rid of it.
async fn drive(
    mut rd: ClientReader,
    mut wr: ClientWriter,
    mut reader: FrameReader,
    out: Rc<Outbox>,
    pending: Pending,
    events: AsyncSender<ClientEvent>,
    frames: Option<AsyncSender<PipeMedia>>,
) {
    loop {
        // One future for the frame's whole read (see the module docs).
        let incoming = pin!(reader.read_frame(&mut rd));
        let frame = match out.flush_while(&mut wr, incoming).await {
            Some(Ok(frame)) => frame,
            Some(Err(error)) => {
                tracing::warn!(target: "riffle", "backend read: {error}");
                break;
            }
            None => break,
        };
        // Waiting for room, not dropping: a lost event desynchronizes the
        // window, and a lost fragment strands the rest of its object. A closed
        // channel means nobody reads this connection any more.
        let event = match frame.class() {
            // Media is not a message and never becomes one: it goes to the
            // assembler, whole, on its own task.
            FrameClass::Media => {
                if let Some(frames) = &frames
                    && !deliver(&out, &mut wr, frames, PipeMedia::Object(frame)).await
                {
                    break;
                }
                continue;
            }
            FrameClass::Control => match decode::<ServerMessage>(frame.payload()) {
                Ok(ServerMessage::Update(Update::StreamConfig {
                    lane,
                    key,
                    config,
                    seamless,
                })) if let Some(frames) = &frames => {
                    let config = PipeMedia::Config {
                        lane,
                        key,
                        config,
                        seamless,
                    };
                    if !deliver(&out, &mut wr, frames, config).await {
                        break;
                    }
                    continue;
                }
                Ok(ServerMessage::Update(update)) => ClientEvent::Update(Box::new(update)),
                Ok(ServerMessage::Snapshot(snapshot)) => ClientEvent::Snapshot(snapshot),
                Ok(ServerMessage::Response { id, result }) => {
                    if let Some(waiter) = pending.borrow_mut().remove(&id) {
                        let _ = waiter.try_send(result);
                    }
                    continue;
                }
                // The handshake already consumed the only welcome.
                Ok(ServerMessage::Welcome { .. } | ServerMessage::Rejected(_)) => continue,
                Err(error) => {
                    tracing::warn!(target: "riffle", "backend message decode: {error}");
                    break;
                }
            },
        };
        if !deliver(&out, &mut wr, &events, event).await {
            break;
        }
    }
    fail(&out, &pending);
}

/// Waits for room in `queue`, writing requests meanwhile. `false` when the
/// connection is over or nobody reads the queue any more.
async fn deliver<T>(out: &Outbox, wr: &mut ClientWriter, queue: &AsyncSender<T>, item: T) -> bool {
    matches!(
        out.flush_while(wr, pin!(queue.send(item))).await,
        Some(Ok(()))
    )
}

fn fail(out: &Outbox, pending: &Pending) {
    out.closed.set(true);
    out.wake.wake();
    for (_, waiter) in pending.borrow_mut().drain() {
        let _ = waiter.try_send(Err(RpcError::Disconnected));
    }
}

#[cfg(all(test, unix, not(miri)))]
mod tests {
    use compio::io::AsyncWriteExt as _;
    use compio::net::UnixListener;
    use compio::net::UnixStream;
    use futures_util::future::join;

    use super::*;
    use crate::riffle::codec::encode;
    use crate::riffle::codec::encode_media;

    /// Connects a client to a daemon the test plays itself.
    fn with_client(name: &str, test: impl AsyncFnOnce(Client, UnixStream, FrameReader)) {
        let path = std::env::temp_dir().join(format!("siphon-{}-{name}", std::process::id()));
        let _ = std::fs::remove_file(&path);
        compio::runtime::Runtime::new()
            .expect("runtime")
            .block_on(async {
                let listener = UnixListener::bind(&path).await.expect("bind");
                let endpoint = path.to_string_lossy().into_owned();
                let serve = async {
                    let (mut stream, _) = listener.accept().await.expect("accept");
                    let mut frames = FrameReader::new();
                    let _: ClientMessage = frames.read(&mut stream).await.expect("hello");
                    let mut reply = Vec::new();
                    let welcome = ServerMessage::Welcome {
                        protocol: PROTOCOL_VERSION,
                        server_version: String::new(),
                    };
                    encode(&welcome, &mut reply).expect("encode");
                    encode(&ServerMessage::Snapshot(Box::default()), &mut reply).expect("encode");
                    stream.write_all(reply).await.0.expect("write");
                    (stream, frames)
                };
                let (client, (stream, frames)) =
                    join(Client::connect(&endpoint, "test"), serve).await;
                let test = test(client.expect("connect").0, stream, frames);
                compio::time::timeout(Duration::from_secs(10), test)
                    .await
                    .expect("in time");
            });
        let _ = std::fs::remove_file(path);
    }

    /// A stalled decoder leaves the media queue full, and the request that would
    /// close its stream still has to reach the daemon.
    #[test]
    fn a_full_media_queue_does_not_hold_up_requests() {
        with_client("media", async |client, mut stream, mut frames| {
            let mut media = Vec::new();
            for _ in 0..MEDIA_QUEUE * 2 {
                encode_media(&[0; 64], &mut media).expect("encode");
            }
            stream.write_all(media).await.0.expect("write");
            // Until the client's task is stuck behind the full queue.
            while client.frames().expect("a pipe").len() < MEDIA_QUEUE {
                compio::time::sleep(Duration::from_millis(5)).await;
            }
            client.send(Request::GetSnapshot).expect("queued");
            let message: ClientMessage = frames.read(&mut stream).await.expect("a request");
            assert!(matches!(message, ClientMessage::Request { .. }));
        });
    }

    /// A restarted lane's config and its first frames often share one read, and
    /// the player drops what it holds when the config arrives.
    #[test]
    fn a_config_keeps_its_place_among_the_frames() {
        with_client("config", async |client, mut stream, _frames| {
            let config = ServerMessage::Update(Update::StreamConfig {
                key: StreamKey::new(7, None),
                lane: 3,
                config: StreamConfig {
                    video: None,
                    audio: None,
                },
                seamless: false,
            });
            let mut bytes = Vec::new();
            encode_media(b"old", &mut bytes).expect("encode");
            encode(&config, &mut bytes).expect("encode");
            encode_media(b"new", &mut bytes).expect("encode");
            stream.write_all(bytes).await.0.expect("write");

            let media = client.frames().expect("a pipe");
            let next = async || media.recv().await.expect("open");
            assert!(matches!(next().await, PipeMedia::Object(old) if old.payload() == b"old"));
            assert!(matches!(next().await, PipeMedia::Config { lane: 3, .. }));
            assert!(matches!(next().await, PipeMedia::Object(new) if new.payload() == b"new"));
        });
    }

    /// The daemon hears that this client left although the tasks that read its
    /// queues still hold them, and those tasks hear it too.
    #[test]
    fn closing_ends_both_sides() {
        with_client("close", async |client, mut stream, mut frames| {
            let events = client.events().clone();
            let media = client.frames().expect("a pipe").clone();
            client.close();
            let message: Result<ClientMessage, _> = frames.read(&mut stream).await;
            assert!(message.is_err());
            assert!(events.recv().await.is_err());
            assert!(media.recv().await.is_err());
            assert!(client.send(Request::GetSnapshot).is_err());
        });
    }
}
