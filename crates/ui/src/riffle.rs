//! The UI-side RPC worker: connect, forward snapshots and updates, send intents.
//!
//! The worker runs on its own compio thread. The UI thread only renders the
//! latest snapshot and sends [`Request`]s; it never blocks on the socket.

#![allow(clippy::future_not_send)]

use std::cell::Cell;
use std::cell::RefCell;
use std::collections::HashMap;
use std::collections::VecDeque;
use std::future::Future;
use std::future::poll_fn;
use std::num::NonZeroU64;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::Mutex;
use std::task::Poll;
use std::time::Duration;
use std::time::Instant;

use siphon_shared::build::version_with_commit;
use siphon_shared::few::FewMap;
use siphon_shared::riffle::AuthView;
use siphon_shared::riffle::ChannelRef;
use siphon_shared::riffle::ChannelView;
use siphon_shared::riffle::ChatFound;
use siphon_shared::riffle::ChatKind;
use siphon_shared::riffle::ChatMessageView;
use siphon_shared::riffle::ChatQuery;
use siphon_shared::riffle::ChatRoomSnapshot;
use siphon_shared::riffle::ChatRow;
use siphon_shared::riffle::ChatRowId;
use siphon_shared::riffle::ChatSegment;
use siphon_shared::riffle::ChatUserView;
use siphon_shared::riffle::CheersView;
use siphon_shared::riffle::Client;
use siphon_shared::riffle::ClientEvent;
use siphon_shared::riffle::Config;
use siphon_shared::riffle::ConnHealth;
use siphon_shared::riffle::Currency;
use siphon_shared::riffle::Delivery;
use siphon_shared::riffle::DropState;
use siphon_shared::riffle::DropView;
use siphon_shared::riffle::EmoteGroup;
use siphon_shared::riffle::EmoteSetView;
use siphon_shared::riffle::IdentityView;
use siphon_shared::riffle::LaneView;
use siphon_shared::riffle::LogEntry;
use siphon_shared::riffle::MessageId;
use siphon_shared::riffle::Origin;
use siphon_shared::riffle::Pairing;
use siphon_shared::riffle::PictureId;
use siphon_shared::riffle::PipelineView;
use siphon_shared::riffle::RecordingView;
use siphon_shared::riffle::ReplyRef;
pub use siphon_shared::riffle::Request;
use siphon_shared::riffle::Response;
use siphon_shared::riffle::RewardId;
use siphon_shared::riffle::RewardsView;
use siphon_shared::riffle::RpcError;
use siphon_shared::riffle::SendAs;
use siphon_shared::riffle::SilentPart;
use siphon_shared::riffle::SilentParts;
use siphon_shared::riffle::Snapshot;
use siphon_shared::riffle::StreamEvent;
use siphon_shared::riffle::StreamEventKind;
use siphon_shared::riffle::StreamKey;
use siphon_shared::riffle::StreamStarted;
use siphon_shared::riffle::Update;
use siphon_shared::riffle::UpdateView;
use siphon_shared::riffle::UserCardView;
use siphon_shared::riffle::VodDetail;
use siphon_shared::riffle::VodView;
use siphon_shared::settings::ChannelPrefs;
use siphon_shared::settings::ClientSettings;
use siphon_shared::settings::Connection;
use siphon_shared::wake::CellWake;
use zgui::reactive::LocalStorage;
use zgui::reactive::RenderEffect;
use zgui::reactive::RwSignal;
use zgui::reactive::prelude::Update as _;
use zgui::reactive::prelude::*;
use zgui::runtime::image::ImageBytes;

use crate::chat_rooms::ChatRooms;
use crate::media::Feed;
use crate::media::LaneConfig;
use crate::part;
use crate::part::Cut;
use crate::part::Saving;
use crate::pictures::Picture;
use crate::pictures::Pictures;
use crate::presets::Library;
use crate::shared::Shared;
use crate::user_card::UserCard;

/// One snapshot, entity update, or fetched picture for the UI thread.
///
/// Not `Clone`: the `Feed` variant carries the one receiver of a
/// connection's packet feed, which by construction has exactly one reader.
#[derive(Debug)]
pub enum UiEvent {
    /// A connection is up, and this is everything its daemon knows.
    Connected {
        state: Box<Snapshot>,
        daemon_version: String,
    },
    /// The same state again on the connection that is already up, because
    /// updates were dropped. Its lanes and their players are untouched.
    Snapshot(Box<Snapshot>),
    Update(Box<Update>),
    /// A message this window already shows was not taken by the daemon.
    ChatUnsent {
        channel: u64,
        nonce: u128,
        error: RpcError,
    },
    /// What came of asking for a picture: `None` is one that could not be had.
    Picture {
        id: PictureId,
        picture: Option<Picture>,
    },
    /// The emotes that can be typed in a channel's chat.
    ChatEmotes {
        channel: u64,
        groups: Vec<EmoteGroup>,
    },
    /// The preview of a live channel, or `None` when there is none to show.
    Preview {
        channel: u64,
        picture: Option<Vec<u8>>,
    },
    /// The daemon's answer to a `VisitChannel`: the channel's row, or why it
    /// could not be opened.
    Visited {
        asked: ChannelRef,
        result: Result<Box<ChannelView>, String>,
    },
    /// The daemon's answer to a `StreamSeek`: where it will actually start,
    /// which is not the target the client asked for. `None` when it refused.
    Started {
        key: StreamKey,
        started: Option<StreamStarted>,
    },
    /// The recordings on the daemon's disk that can be played, newest first.
    Recordings(Vec<RecordingView>),
    /// How saving a part of a recording goes.
    Saving(Saving),
    /// A channel's VODs, newest first, or why there is no list.
    Vods {
        channel: u64,
        result: Result<Vec<VodView>, String>,
    },
    /// The daemon's answer to an `OpenVod`.
    VodOpened {
        stream_id: NonZeroU64,
        result: Result<VodDetail, String>,
    },
    /// Where a VOD stays without sound.
    SilentParts {
        stream_id: NonZeroU64,
        from_ms: u64,
        found: SilentParts,
    },
    /// Who somebody in a chat is, or why that could not be read.
    UserCard {
        channel: u64,
        login: String,
        result: Result<Box<UserCardView>, String>,
    },
    /// The chat of a past broadcast at the moment asked for. `None` when nobody
    /// has it.
    PastChat {
        stream_id: NonZeroU64,
        room: Option<Box<ChatRoomSnapshot>>,
    },
    /// The saved messages that a query finds, or why there is no answer.
    ChatFound {
        query: ChatQuery,
        result: Result<ChatFound, String>,
    },
    /// The daemon cannot play this past broadcast, and why.
    Unplayable {
        key: StreamKey,
        reason: String,
    },
    /// A provisional pairing connection is up: this is the code both sides
    /// derived, which the person compares with the daemon's terminal before
    /// anything is sent over it.
    PairCode {
        sas: siphon_shared::riffle::quic::Sas,
    },
    /// A pairing finished. The worker connects to that daemon from now on; the
    /// window is told so it can write the connection down.
    Paired {
        endpoint: String,
        fingerprint: siphon_shared::riffle::quic::Pin,
        label: String,
    },
    /// A pairing step failed, or the typed code was not the one the handshake
    /// derived. The provisional connection is already gone.
    PairFailed(String),
    /// The per-stream feed senders registry, shared with the media task:
    /// the app registers a sender per player as it starts and removes it
    /// as the player stops, so fan-out is structural (no single receiver
    /// to consume or strand). Sent once at worker startup; the same
    /// registry serves every reconnect.
    FeedSinks(crate::media::FeedSinks),
}

/// A single-waiter wake, shared between the UI thread (intent sender) and the
/// RPC thread (worker). The wake itself is the shared single-threaded primitive;
/// the mutex is only the cross-thread shell around it.
pub struct Wake {
    inner: Mutex<CellWake>,
}

impl Wake {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            inner: Mutex::new(CellWake::default()),
        })
    }

    fn park(&self, context: &std::task::Context<'_>) {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .park(context);
    }

    fn wake(&self) {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .wake();
    }
}

/// One thing the window asks the RPC worker to do.
#[derive(Debug, Clone)]
pub enum Intent {
    /// Travels to the daemon this window is connected to.
    Rpc(Request),
    /// Has a picture in this machine's folder.
    Picture(PictureId),
    /// Saves a part of a recording on this machine.
    SavePart(Cut),
    /// Gives that up.
    StopSaving,
    /// Stays with the worker, which owns the connection.
    Daemon(DaemonStep),
}

/// One step towards using another daemon.
///
/// The pairing steps are the worker's own business, because the provisional
/// connection and this client's identity live there and nothing about them is on
/// the wire until the code matches.
#[derive(Debug, Clone)]
pub enum DaemonStep {
    /// Goes back to this machine's own daemon.
    UseLocal,
    /// Completes a provisional handshake with a daemon's pairing window.
    PairBegin {
        endpoint: String,
        pin: siphon_shared::riffle::quic::Pin,
    },
    /// Sends the code back, if it is the one this handshake derived.
    PairConfirm {
        code: siphon_shared::riffle::quic::Sas,
    },
}

/// The UI's sending end for intents.
#[derive(Clone)]
pub struct IntentSender {
    tx: kanal::Sender<Intent>,
    wake: Arc<Wake>,
}

impl IntentSender {
    /// Queues an intent and wakes the worker. The request stays in the channel
    /// until the worker drains it, so a wake that races an update cannot drop a
    /// user action.
    ///
    /// Returns `false` when the worker is gone; the caller
    /// is free to ignore that, the intent will simply not be applied.
    pub fn send(&self, request: Request) -> bool {
        self.queue(Intent::Rpc(request))
    }

    fn queue(&self, intent: Intent) -> bool {
        let queued = matches!(self.tx.try_send(intent), Ok(true));
        self.wake.wake();
        queued
    }

    /// Opens a provisional connection to a daemon whose pairing window is open.
    ///
    /// The code is not known yet: it exists once the handshake has completed, so
    /// the worker answers it as [`UiEvent::PairCode`] and waits for
    /// [`Self::pair_confirm`].
    pub fn pair_begin(&self, endpoint: String, pin: siphon_shared::riffle::quic::Pin) {
        self.queue(Intent::Daemon(DaemonStep::PairBegin { endpoint, pin }));
    }

    /// Sends the code a person read off the daemon's terminal.
    ///
    /// The worker compares it with the one it derived before spending the one
    /// attempt the pairing window allows.
    pub fn pair_confirm(&self, code: siphon_shared::riffle::quic::Sas) {
        self.queue(Intent::Daemon(DaemonStep::PairConfirm { code }));
    }

    /// Goes back to this machine's own daemon.
    pub fn use_local_daemon(&self) {
        self.queue(Intent::Daemon(DaemonStep::UseLocal));
    }

    /// Asks the worker for a picture, which it answers with
    /// [`UiEvent::Picture`].
    pub fn fetch_picture(&self, id: PictureId) -> bool {
        self.queue(Intent::Picture(id))
    }

    /// Saves a part of a recording as a file here. [`UiState::saving`] says how it
    /// goes.
    pub fn save_part(&self, cut: Cut) -> bool {
        self.queue(Intent::SavePart(cut))
    }

    pub fn stop_saving(&self) {
        self.queue(Intent::StopSaving);
    }
}

/// Creates the intent channel, its sender and the shared wake. It has no limit:
/// the worker empties it with or without a connection, and drawing a full chat
/// asks for many pictures at once.
#[must_use]
pub fn intent_channel() -> (IntentSender, kanal::Receiver<Intent>, Arc<Wake>) {
    let (tx, rx) = kanal::unbounded();
    let wake = Wake::new();
    (
        IntentSender {
            tx,
            wake: Arc::clone(&wake),
        },
        rx,
        wake,
    )
}

/// The channel a chat request belongs to, for the ones whose refusal must be
/// surfaced as that room's composer notice. `None` for every other request.
const fn chat_request_channel(request: &Request) -> Option<u64> {
    match request {
        Request::ChatPin { channel, .. }
        | Request::ChatPinSetDuration { channel, .. }
        | Request::ChatUnpin { channel }
        | Request::ChatFollowThread { channel, .. }
        | Request::PollVote { channel, .. }
        | Request::RaidJoin { channel, .. }
        | Request::PredictionPlaceBet { channel, .. } => Some(*channel),
        _ => None,
    }
}

/// Which chat messages are mentions the worker has not told of yet. It has no
/// other view of the state.
#[derive(Default)]
struct Mentions {
    /// The channels' names, by id.
    names: HashMap<u64, crate::notify::Room>,
    /// When the last one in each channel was sent: a message comes again when
    /// how it is drawn changes.
    told: HashMap<u64, i64>,
}

impl Mentions {
    fn name(&mut self, channel: &ChannelView) {
        self.names.insert(
            channel.id,
            crate::notify::Room {
                login: channel.login.clone(),
                display_name: channel.display_name.clone(),
            },
        );
    }

    fn new_mention(&mut self, message: &ChatMessageView) -> Option<crate::notify::Room> {
        if !message.mention || self.told.get(&message.channel) >= Some(&message.sent_at_ms) {
            return None;
        }
        self.told.insert(message.channel, message.sent_at_ms);
        self.names.get(&message.channel).cloned()
    }
}

/// How many notifications and log lines the window keeps.
const NOTIFICATION_CAP: usize = 64;
const LOG_CAP: usize = 512;

/// How many events may sit between the RPC worker and the UI thread.
///
/// Past this the UI is further behind than a replay can fix, so further updates
/// are dropped and a snapshot is requested once there is room again.
pub const EVENT_QUEUE_CAP: usize = 512;
/// How many configured packets may queue for the decoder. At 60 fps video
/// this is a few seconds of frames. Past that the feed sink keeps the rest and
/// stops taking media in until the player has caught up.
const FEED_CAP: usize = 256;
/// How many lane configurations may queue for the media task. One per lane
/// per (re)configuration; this is headroom, not a buffer.
const CONFIG_CAP: usize = 64;
/// How many decoded events the worker buffers before dropping the oldest.
const IN_FLIGHT_CAP: usize = 1024;

/// Why one connection ended.
enum End {
    /// The UI dropped its receiver; the thread is shutting down.
    UiGone,
    /// The backend went away; reconnect to the same connection.
    Lost(String),
    /// The person chose another daemon: it is this client's connection now.
    Switch(Target),
}

/// Where the worker connects.
///
/// Resolved once from the client document — the settings file is not polled:
/// a [`DaemonStep`] is the one thing that changes it while the window runs.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Target {
    /// This install's pipe, or its socket on Unix.
    Local(String),
    /// A daemon this client paired with: where it is, and the key it must
    /// present before a byte is trusted.
    Remote {
        endpoint: String,
        pin: siphon_shared::riffle::quic::Pin,
    },
}

impl Target {
    /// The connection a client document names as active.
    fn of(connection: &Connection, app_id: &str) -> Self {
        match connection {
            Connection::Local { .. } => Self::Local(siphon_shared::riffle::admin_endpoint(app_id)),
            Connection::Remote {
                endpoint,
                fingerprint,
                ..
            } => Self::Remote {
                endpoint: endpoint.clone(),
                pin: *fingerprint,
            },
        }
    }

    /// What to log: the pipe's name, or the daemon's address.
    fn describe(&self) -> &str {
        match self {
            Self::Local(endpoint) | Self::Remote { endpoint, .. } => endpoint,
        }
    }
}

/// How long the daemon may take to answer the confirmation.
///
/// The operator's approval happens in the daemon's terminal before the click,
/// so this covers one frame exchange on a connection that already exists, not a
/// handshake or a person at a keyboard.
const PAIR_CONFIRM_TIMEOUT: Duration = Duration::from_secs(20);

/// The name this client is enrolled under in the daemon's `peers.json`.
const PAIRING_NAME: &str = "Siphon UI";

/// Runs forever, reconnecting with backoff. One connection at a time.
pub async fn run(
    intents: kanal::Receiver<Intent>,
    wake: Arc<Wake>,
    events: kanal::Sender<UiEvent>,
    notify: Option<kanal::Sender<crate::notify::NotifyEvent>>,
) {
    let settings = siphon_shared::settings::load(crate::service::APP_ID);
    let target = Target::of(settings.active(), crate::service::APP_ID);
    // The per-stream feed registry the media task routes through: created
    // once for the window's life (players register/unregister against it),
    // announced before the first connect so a watch start can use it.
    let feed_sinks: crate::media::FeedSinks = Arc::new(Mutex::new(FewMap::new()));
    if !send_event(&events, UiEvent::FeedSinks(Arc::clone(&feed_sinks))).await {
        return;
    }
    let worker = Worker {
        intents,
        wake,
        events,
        notify,
        feed_sinks,
        provisional: Rc::new(RefCell::new(None)),
    };
    worker.run(target).await;
}

/// Delivers an event that must not be lost, waiting for room. `false` means the
/// window is gone.
///
/// The window drains its queue once per frame, and one hidden in the tray may
/// not draw any, so only what nothing else repairs is worth the wait.
async fn send_event(events: &kanal::Sender<UiEvent>, event: UiEvent) -> bool {
    events.as_async().send(event).await.is_ok()
}

/// The RPC thread's side of the window's channels, for the window's life.
struct Worker {
    intents: kanal::Receiver<Intent>,
    wake: Arc<Wake>,
    events: kanal::Sender<UiEvent>,
    notify: Option<kanal::Sender<crate::notify::NotifyEvent>>,
    feed_sinks: crate::media::FeedSinks,
    /// The provisional connection, if the window is between the two steps of a
    /// pairing. It lives across intents because the handshake has to finish
    /// before the code exists, and the code comes back in a later one; and
    /// across connections, because the reason to pair can be that the current
    /// daemon is gone.
    provisional: Rc<RefCell<Option<Provisional>>>,
}

impl Worker {
    async fn run(&self, mut target: Target) {
        const MAX_BACKOFF: Duration = Duration::from_secs(2);

        let mut backoff = Duration::from_secs(1);
        loop {
            tracing::info!(target: "riffle", endpoint = target.describe(), "backend");
            let end = match self.while_offline(connect(&target)).await {
                Ok(Ok((client, snapshot))) => {
                    backoff = Duration::from_secs(1);
                    // This snapshot is the whole reconnect resync: old rows
                    // would keep rendering as if nothing happened without it.
                    let connected = UiEvent::Connected {
                        state: Box::new(snapshot),
                        daemon_version: client.server_version().to_owned(),
                    };
                    if !send_event(&self.events, connected).await {
                        return;
                    }
                    let client = Rc::new(client);
                    let end = self.serve_connection(&client).await;
                    // Tasks of this connection still hold it. Without this its
                    // lanes would go on feeding the players of the next one.
                    client.close();
                    end
                }
                Ok(Err(error)) => End::Lost(format!("backend: {error}")),
                Err(next) => End::Switch(next),
            };
            // Every end is published, a switch as well: what the window keeps in
            // step per connection (its chat rooms) is keyed on this change.
            let connecting = Update::Conn(ConnHealth::Connecting);
            if !send_event(&self.events, UiEvent::Update(Box::new(connecting))).await {
                return;
            }
            let failure = match end {
                End::UiGone => return,
                End::Switch(next) => {
                    target = next;
                    backoff = Duration::from_secs(1);
                    continue;
                }
                End::Lost(failure) => failure,
            };
            self.report(failure);
            if let Err(next) = self.while_offline(compio::time::sleep(backoff)).await {
                target = next;
                backoff = Duration::from_secs(1);
                continue;
            }
            backoff = (backoff * 2).min(MAX_BACKOFF);
        }
    }

    /// Shows one failure in the window's error line.
    fn report(&self, message: String) {
        let update = Update::Error(Some(message));
        let _ = self.events.try_send(UiEvent::Update(Box::new(update)));
    }

    /// Runs `future` while there is no connection, answering what the window
    /// asks for meanwhile. `Err` is the daemon it asked to use instead.
    async fn while_offline<T>(&self, future: impl Future<Output = T>) -> Result<T, Target> {
        let mut future = std::pin::pin!(future);
        loop {
            let done = poll_fn(|context| {
                if let Poll::Ready(done) = future.as_mut().poll(context) {
                    return Poll::Ready(Some(done));
                }
                let asked = || !self.intents.is_empty();
                if !asked() {
                    self.wake.park(context);
                    if !asked() {
                        return Poll::Pending;
                    }
                }
                Poll::Ready(None)
            })
            .await;
            if let Some(done) = done {
                return Ok(done);
            }
            while let Ok(Some(intent)) = self.intents.try_recv() {
                match intent {
                    Intent::Rpc(request) => self.refuse(&request),
                    // A picture is asked for again once there is a connection, and
                    // saving a part ended with it.
                    Intent::Picture(_) | Intent::StopSaving => {}
                    Intent::SavePart(_) => {
                        let reason = Some("There is no connection to the daemon.".to_owned());
                        let saving = Saving::Failed(reason);
                        let _ = self.events.try_send(UiEvent::Saving(saving));
                    }
                    Intent::Daemon(step) => {
                        if let Some(next) = self.choose_daemon(step).await {
                            return Err(next);
                        }
                    }
                }
            }
        }
    }

    /// Answers a request that has no connection to go to.
    ///
    /// Nothing is kept for later. By the time a daemon is back the person has
    /// moved on, and it may be another daemon: a chat message, a bet or a
    /// recording must not happen then.
    fn refuse(&self, request: &Request) {
        const OFFLINE: &str = "not connected to the daemon, so nothing was done";

        match request {
            Request::GetPreview { channel } => {
                let _ = self.events.try_send(UiEvent::Preview {
                    channel: *channel,
                    picture: None,
                });
            }
            Request::VisitChannel(asked) => {
                let _ = self.events.try_send(UiEvent::Visited {
                    asked: asked.clone(),
                    result: Err(OFFLINE.to_owned()),
                });
            }
            Request::ChatSend { channel, nonce, .. } => {
                let _ = self.events.try_send(UiEvent::ChatUnsent {
                    channel: *channel,
                    nonce: *nonce,
                    error: RpcError::Failed(OFFLINE.to_owned()),
                });
            }
            request @ (Request::GetVods { .. }
            | Request::OpenVod { .. }
            | Request::GetSilentParts { .. }
            | Request::GetUserCard { .. }
            | Request::GetPastChat { .. }
            | Request::SearchChat(_)) => {
                let refused = Err(RpcError::Failed(OFFLINE.to_owned()));
                if let Some(event) = query_answer(request, refused) {
                    let _ = self.events.try_send(event);
                }
            }
            // The window sends these on its own, and again once it is connected.
            Request::ChatSetRooms { .. }
            | Request::GetChatEmotes { .. }
            | Request::LeaveChannel(_)
            | Request::GetRecordings
            | Request::StreamOpen { .. }
            | Request::StreamUpdate { .. }
            | Request::StreamQuality { .. }
            | Request::StreamClose { .. } => {}
            request => match chat_request_channel(request) {
                Some(channel) => {
                    let update = Update::ChatNotice {
                        channel,
                        message: OFFLINE.to_owned(),
                    };
                    let _ = self.events.try_send(UiEvent::Update(Box::new(update)));
                }
                None => self.report(OFFLINE.to_owned()),
            },
        }
    }

    /// One step towards another daemon. Returns it once this client can use it.
    ///
    /// These are the worker's own business, with or without a connection: they
    /// are the way out when the current daemon is not coming back.
    async fn choose_daemon(&self, step: DaemonStep) -> Option<Target> {
        match step {
            DaemonStep::UseLocal => {
                crate::service::ensure_running();
                Some(Target::of(&Connection::default(), crate::service::APP_ID))
            }
            DaemonStep::PairBegin { endpoint, pin } => {
                // A second attempt replaces the first: the daemon has room
                // for one provisional connection at a time, and dropping it
                // here is what tears the old one down.
                let previous = self.provisional.borrow_mut().take();
                drop(previous);
                let slot = Rc::clone(&self.provisional);
                let events = self.events.clone();
                compio::runtime::spawn(async move {
                    let event = match begin_pairing(endpoint.clone(), pin).await {
                        Ok(hold) => {
                            let sas = *hold.pairing.sas();
                            // Stored before the event: the confirm that
                            // follows the code has to find it.
                            *slot.borrow_mut() = Some(hold);
                            UiEvent::PairCode { sas }
                        }
                        Err(error) => UiEvent::PairFailed(format!("{endpoint}: {error}")),
                    };
                    send_event(&events, event).await;
                })
                .detach();
                None
            }
            DaemonStep::PairConfirm { code } => {
                let taken = self.provisional.borrow_mut().take();
                let (event, next) = match confirm_pairing(taken, code).await {
                    Ok((endpoint, pin)) => (
                        UiEvent::Paired {
                            label: endpoint.clone(),
                            endpoint: endpoint.clone(),
                            fingerprint: pin,
                        },
                        Some(Target::Remote { endpoint, pin }),
                    ),
                    Err(error) => (UiEvent::PairFailed(error), None),
                };
                send_event(&self.events, event).await;
                next
            }
        }
    }

    /// Serves one connection until the backend or the UI goes away.
    async fn serve_connection(&self, client: &Rc<Client>) -> End {
        let Self {
            intents,
            wake,
            events,
            notify,
            feed_sinks,
            ..
        } = self;
        // Media rides the same connection as the control plane on both carriers: a
        // QUIC datagram channel, or class-1 frames on the pipe. The receiver is its
        // own task, so a media burst never holds up the control-plane events, and it
        // ends when the carrier closes.
        let source = client.datagrams().map_or_else(
            || client.frames().cloned().map(crate::media::Source::Frames),
            |datagrams| Some(crate::media::Source::Datagrams(datagrams)),
        );
        // The feed from the media task to the decoders, and the config tap that
        // feeds it: per-stream channels are registered by the app in the shared
        // `feed_sinks` registry as players start (see `UiState::register_feed`),
        // so this connection routes into whichever players exist. Without a
        // media source there is nothing to feed and the queued media holds.
        let (config_tx, config_rx) = kanal::bounded(CONFIG_CAP);
        if let Some(source) = source {
            compio::runtime::spawn(crate::media::run(source, Arc::clone(feed_sinks), config_rx))
                .detach();
        }
        let stream = client.events().clone();
        let queue: Rc<RefCell<VecDeque<ClientEvent>>> = Rc::new(RefCell::new(VecDeque::new()));
        let closed = Rc::new(Cell::new(false));
        // Set whenever an event had to be dropped. The next event that does fit
        // then asks for a snapshot, which supersedes everything that was lost.
        let lost = Rc::new(Cell::new(false));

        let mut mentions = Mentions::default();
        // Set to give up the part that is being saved.
        let mut stop_saving = Rc::new(Cell::new(false));

        // The forwarder owns the async receive; the worker drains its queue. A
        // select between the two receivers would drop a completed receive.
        let feed_queue = Rc::clone(&queue);
        let feed_closed = Rc::clone(&closed);
        let feed_lost = Rc::clone(&lost);
        let feed_wake = Arc::clone(wake);
        compio::runtime::spawn(async move {
            while let Ok(event) = stream.recv().await {
                if feed_queue.borrow().len() >= IN_FLIGHT_CAP {
                    // Bound the buffer even while the window is in the tray: the
                    // oldest events go, and the snapshot below repairs the state.
                    feed_queue.borrow_mut().pop_front();
                    feed_lost.set(true);
                }
                feed_queue.borrow_mut().push_back(event);
                feed_wake.wake();
            }
            feed_closed.set(true);
            feed_wake.wake();
        })
        .detach();

        loop {
            wait(wake, || {
                closed.get() || !queue.borrow().is_empty() || !intents.is_empty()
            })
            .await;

            let disconnected = closed.get() && queue.borrow().is_empty();

            while let Ok(Some(intent)) = intents.try_recv() {
                // A picture is the one request whose answer is the point, so it is
                // fetched on its own task: the update stream keeps flowing while the
                // bytes arrive.
                match intent {
                    Intent::Picture(id) => {
                        let client = Rc::clone(client);
                        let events = events.clone();
                        compio::runtime::spawn(async move {
                            let picture = crate::pictures::fetch(&client, id).await;
                            send_event(&events, UiEvent::Picture { id, picture }).await;
                        })
                        .detach();
                    }
                    Intent::SavePart(cut) => {
                        // The daemon has one part at a time for a connection.
                        stop_saving.set(true);
                        stop_saving = Rc::new(Cell::new(false));
                        let stop = Rc::clone(&stop_saving);
                        let client = Rc::clone(client);
                        let events = events.clone();
                        compio::runtime::spawn(async move {
                            let progress = |percent| {
                                let saving = Saving::Percent(percent);
                                let _ = events.try_send(UiEvent::Saving(saving));
                            };
                            let saving = match part::save(&client, &cut, &stop, progress).await {
                                Ok(Some(path)) => Saving::Saved(path),
                                Ok(None) => Saving::Failed(None),
                                Err(reason) => Saving::Failed(Some(reason)),
                            };
                            send_event(&events, UiEvent::Saving(saving)).await;
                        })
                        .detach();
                    }
                    Intent::StopSaving => stop_saving.set(true),
                    Intent::Rpc(request @ Request::DeleteRecording { .. }) => {
                        let client = Rc::clone(client);
                        let events = events.clone();
                        compio::runtime::spawn(async move {
                            if let Err(error) = client.request(request).await {
                                let update = Update::Error(Some(error.to_string()));
                                send_event(&events, UiEvent::Update(Box::new(update))).await;
                            }
                        })
                        .detach();
                    }
                    Intent::Rpc(Request::GetChatEmotes { channel }) => {
                        let client = Rc::clone(client);
                        let events = events.clone();
                        compio::runtime::spawn(async move {
                            let request = Request::GetChatEmotes { channel };
                            let Ok(Response::ChatEmotes(groups)) = client.request(request).await
                            else {
                                return;
                            };
                            let images: Vec<PictureId> = groups
                                .iter()
                                .flat_map(|group| &group.emotes)
                                .map(|emote| emote.image)
                                .collect();
                            send_event(&events, UiEvent::ChatEmotes { channel, groups }).await;
                            // Into this client's cache before anybody opens the
                            // picker. One after another: a chat picture that is
                            // needed now goes in between.
                            for image in images {
                                crate::pictures::fetch(&client, image).await;
                            }
                        })
                        .detach();
                    }
                    Intent::Rpc(Request::GetPreview { channel }) => {
                        let client = Rc::clone(client);
                        let events = events.clone();
                        compio::runtime::spawn(async move {
                            let picture =
                                match client.request(Request::GetPreview { channel }).await {
                                    Ok(Response::Preview(picture)) => Some(picture),
                                    _ => None,
                                };
                            send_event(&events, UiEvent::Preview { channel, picture }).await;
                        })
                        .detach();
                    }
                    Intent::Rpc(Request::VisitChannel(asked)) => {
                        let client = Rc::clone(client);
                        let events = events.clone();
                        compio::runtime::spawn(async move {
                            let request = Request::VisitChannel(asked.clone());
                            let result = match client.request(request).await {
                                Ok(Response::Channel(view)) => Ok(view),
                                Ok(_) => Err("the daemon gave another answer".to_owned()),
                                Err(error) => Err(error.to_string()),
                            };
                            send_event(&events, UiEvent::Visited { asked, result }).await;
                        })
                        .detach();
                    }
                    Intent::Rpc(Request::GetRecordings) => {
                        let client = Rc::clone(client);
                        let events = events.clone();
                        compio::runtime::spawn(async move {
                            let event = match client.request(Request::GetRecordings).await {
                                Ok(Response::Recordings(recordings)) => {
                                    UiEvent::Recordings(recordings)
                                }
                                Ok(_) => return,
                                Err(error) => UiEvent::Update(Box::new(Update::Error(Some(
                                    format!("the list of recordings: {error}"),
                                )))),
                            };
                            send_event(&events, event).await;
                        })
                        .detach();
                    }
                    Intent::Rpc(
                        request @ (Request::GetVods { .. }
                        | Request::OpenVod { .. }
                        | Request::GetSilentParts { .. }
                        | Request::GetUserCard { .. }
                        | Request::GetPastChat { .. }
                        | Request::SearchChat(_)),
                    ) => {
                        let client = Rc::clone(client);
                        let events = events.clone();
                        compio::runtime::spawn(async move {
                            let answer = client.request(request.clone()).await;
                            if let Some(event) = query_answer(&request, answer) {
                                send_event(&events, event).await;
                            }
                        })
                        .detach();
                    }
                    // A file that is gone or broken is not one to try again, so
                    // the answer counts. Closing goes the same way as opening, or
                    // it could overtake it.
                    Intent::Rpc(
                        request @ (Request::StreamOpen {
                            key:
                                StreamKey {
                                    origin: Origin::Recording | Origin::Vod,
                                    ..
                                },
                            ..
                        }
                        | Request::StreamClose {
                            key:
                                StreamKey {
                                    origin: Origin::Recording | Origin::Vod,
                                    ..
                                },
                        }),
                    ) => {
                        let client = Rc::clone(client);
                        let events = events.clone();
                        compio::runtime::spawn(async move {
                            let opened = match &request {
                                Request::StreamOpen { key, .. } => Some(key.clone()),
                                _ => None,
                            };
                            let answer = client.request(request).await;
                            let Some(key) = opened else { return };
                            let event = match answer {
                                Ok(Response::StreamStarted(started)) => UiEvent::Started {
                                    key,
                                    started: Some(started),
                                },
                                Ok(_) | Err(RpcError::Disconnected) => return,
                                Err(error) => UiEvent::Unplayable {
                                    key,
                                    reason: error.to_string(),
                                },
                            };
                            send_event(&events, event).await;
                        })
                        .detach();
                    }
                    // `StreamStarted` is a query's answer rather than an entity
                    // update, so it waits on its own task too: the lane rows keep
                    // flowing while the daemon says where it will start.
                    Intent::Rpc(Request::StreamSeek { key, target }) => {
                        let client = Rc::clone(client);
                        let events = events.clone();
                        compio::runtime::spawn(async move {
                            let request = Request::StreamSeek {
                                key: key.clone(),
                                target,
                            };
                            match client.request(request).await {
                                Ok(Response::StreamStarted(started)) => {
                                    let _ = events.try_send(UiEvent::Started {
                                        key,
                                        started: Some(started),
                                    });
                                }
                                Ok(_) => {}
                                Err(error) => {
                                    let _ =
                                        events.try_send(UiEvent::Started { key, started: None });
                                    let _ = events.try_send(UiEvent::Update(Box::new(
                                        Update::Error(Some(error.to_string())),
                                    )));
                                }
                            }
                        })
                        .detach();
                    }
                    Intent::Rpc(request @ Request::StreamQuality { .. }) => {
                        let client = Rc::clone(client);
                        let events = events.clone();
                        compio::runtime::spawn(async move {
                            if let Err(error) = client.request(request).await {
                                let update = Update::Error(Some(error.to_string()));
                                let _ = events.try_send(UiEvent::Update(Box::new(update)));
                            }
                        })
                        .detach();
                    }
                    // The window shows the message already, so it has to know
                    // which one did not go out.
                    Intent::Rpc(request @ Request::ChatSend { channel, nonce, .. }) => {
                        let client = Rc::clone(client);
                        let events = events.clone();
                        compio::runtime::spawn(async move {
                            if let Err(error) = client.request(request).await {
                                let unsent = UiEvent::ChatUnsent {
                                    channel,
                                    nonce,
                                    error,
                                };
                                send_event(&events, unsent).await;
                            }
                        })
                        .detach();
                    }
                    Intent::Rpc(request) => {
                        // Chat actions can be refused with a typed error (missing
                        // `chat:edit`, rate queue full, stale reply target, ...):
                        // wait for that answer on its own task and report it as a
                        // composer notice instead of dropping it. Success needs no
                        // handling — the resulting state arrives as `Update`s.
                        if let Some(channel) = chat_request_channel(&request) {
                            let client = Rc::clone(client);
                            let events = events.clone();
                            compio::runtime::spawn(async move {
                                if let Err(error) = client.request(request).await {
                                    let _ = events.try_send(UiEvent::Update(Box::new(
                                        Update::ChatNotice {
                                            channel,
                                            message: error.to_string(),
                                        },
                                    )));
                                }
                            })
                            .detach();
                        } else if let Err(error) = client.send(request) {
                            // Fire and forget: a slow handler must not stall the
                            // update stream, and the ack would be discarded anyway.
                            self.report(error.to_string());
                        }
                    }
                    Intent::Daemon(step) => {
                        if let Some(next) = self.choose_daemon(step).await {
                            return End::Switch(next);
                        }
                    }
                }
            }

            loop {
                let event = queue.borrow_mut().pop_front();
                let Some(event) = event else { break };
                // The OS toast is raised from `notify`'s own thread, fed here —
                // before the UI-bound queue below, which a window hidden in the
                // tray may stop draining for as long as it stays hidden. A clone is
                // the price of one transition; the queue is bounded and drops the
                // newest when full, because a toast is best-effort.
                if let ClientEvent::Update(update) = &event
                    && let Some(tx) = notify
                {
                    match &**update {
                        Update::StreamEvent(stream) => {
                            let _ =
                                tx.try_send(crate::notify::NotifyEvent::Stream((**stream).clone()));
                        }
                        // An impossible reaches the log panel as an entry; the
                        // toast is its interruption, fed here before the queue
                        // for the same reason transitions are.
                        Update::Log(entry) if crate::notify::is_impossible(entry) => {
                            let _ =
                                tx.try_send(crate::notify::NotifyEvent::Impossible(entry.clone()));
                        }
                        Update::ChatRow(row) => {
                            if let ChatRow::Message(message) = &**row
                                && let Some(room) = mentions.new_mention(message)
                            {
                                let _ = tx.try_send(crate::notify::NotifyEvent::Mention {
                                    message: Box::new(message.clone()),
                                    room,
                                });
                            }
                        }
                        Update::ChannelUpsert(channel) => mentions.name(channel),
                        _ => {}
                    }
                }
                if let ClientEvent::Snapshot(snapshot) = &event {
                    for channel in &snapshot.channels {
                        mentions.name(channel);
                    }
                }
                // On QUIC a lane configuration goes to the media task as well as
                // to the window: it can land after the lane's datagrams, and the
                // reassembler holds those behind it. The key rides along:
                // packets name only the lane number. The pipe's never get here,
                // they arrive with its frames.
                if let ClientEvent::Update(update) = &event
                    && let Update::StreamConfig {
                        key,
                        lane,
                        config,
                        seamless,
                    } = &**update
                {
                    let _ = config_tx.try_send(LaneConfig {
                        lane: *lane,
                        key: key.clone(),
                        config: config.clone(),
                        seamless: *seamless,
                    });
                }
                let forwarded = match event {
                    ClientEvent::Snapshot(snapshot) => events.try_send(UiEvent::Snapshot(snapshot)),
                    ClientEvent::Update(update) => events.try_send(UiEvent::Update(update)),
                };
                match forwarded {
                    // Room again: replace whatever was dropped with one snapshot.
                    Ok(true) => {
                        if lost.replace(false) {
                            // `send` would leave no waiter, so the daemon's
                            // `Response::Snapshot` would be discarded by the client.
                            // A real request registers the waiter; its answer is a
                            // snapshot event on its own task, like an avatar or a seek.
                            let client = Rc::clone(client);
                            let events = events.clone();
                            let wake = Arc::clone(wake);
                            let lost = Rc::clone(&lost);
                            compio::runtime::spawn(async move {
                                match client.request(Request::GetSnapshot).await {
                                    Ok(Response::Snapshot(snapshot)) => {
                                        send_event(&events, UiEvent::Snapshot(snapshot)).await;
                                        wake.wake();
                                    }
                                    Ok(_) => {}
                                    Err(error) => {
                                        // Still unrepaired: the next event that
                                        // fits asks again.
                                        lost.set(true);
                                        let _ = events.try_send(UiEvent::Update(Box::new(
                                            Update::Error(Some(error.to_string())),
                                        )));
                                        wake.wake();
                                    }
                                }
                            })
                            .detach();
                        }
                    }
                    Ok(false) => lost.set(true),
                    // The UI is gone; the loop below reports it.
                    Err(_) => {}
                }
            }

            if disconnected {
                return End::Lost("backend disconnected".to_owned());
            }
            if (intents.is_closed() && intents.is_empty()) || events.is_closed() {
                return End::UiGone;
            }
        }
    }
}

/// Opens one connection: the pipe, or a pinned QUIC session with this client's
/// key.
async fn connect(target: &Target) -> Result<(Client, Snapshot), String> {
    match target {
        Target::Local(endpoint) => Client::connect(endpoint, &version_with_commit())
            .await
            .map_err(|error| error.to_string()),
        Target::Remote { endpoint, pin } => {
            // Only a remote connection needs this client's key, so a window on
            // the pipe never generates a certificate nobody asked for.
            let identity = crate::service::identity().map_err(|error| error.to_string())?;
            Client::connect_quic(endpoint, pin, &identity, &version_with_commit())
                .await
                .map_err(|error| error.to_string())
        }
    }
}

/// A provisional connection between the handshake and the typed code.
struct Provisional {
    pairing: Pairing,
    endpoint: String,
    /// The daemon's key as the handshake presented it: what `ui.json` keeps,
    /// rather than the text a person typed.
    pin: siphon_shared::riffle::quic::Pin,
}

/// Completes a provisional handshake with a daemon whose window is open.
///
/// Nothing is sent yet, so the daemon is holding a connection that has said
/// nothing until the code comes back.
async fn begin_pairing(
    endpoint: String,
    pin: siphon_shared::riffle::quic::Pin,
) -> Result<Provisional, String> {
    let identity = crate::service::identity().map_err(|error| error.to_string())?;
    let pairing = Pairing::begin(&endpoint, &pin, &identity)
        .await
        .map_err(|error| error.to_string())?;
    let pin = *pairing.pin();
    Ok(Provisional {
        pairing,
        endpoint,
        pin,
    })
}

/// Sends the typed code back, and returns the daemon that accepted it.
///
/// Awaited by the worker rather than on a task of its own: the answer is the
/// worker's next connection. The timeout is what keeps a daemon that never
/// answers from parking it for good.
async fn confirm_pairing(
    provisional: Option<Provisional>,
    code: siphon_shared::riffle::quic::Sas,
) -> Result<(String, siphon_shared::riffle::quic::Pin), String> {
    let Provisional {
        pairing,
        endpoint,
        pin,
    } = provisional.ok_or("no pairing is in progress")?;
    // Nothing is sent on a code that does not match: the provisional connection
    // is dropped instead, and the daemon never hears a confirmation for this
    // attempt.
    if code != *pairing.sas() {
        return Err("that is not the code this handshake derived".to_owned());
    }
    match compio::time::timeout(PAIR_CONFIRM_TIMEOUT, pairing.confirm(PAIRING_NAME)).await {
        Ok(Ok(_)) => Ok((endpoint, pin)),
        Ok(Err(error)) => Err(error.to_string()),
        Err(_) => Err("the daemon did not answer the confirmation".to_owned()),
    }
}

async fn wait(wake: &Wake, ready: impl Fn() -> bool) {
    poll_fn(|context| {
        if ready() {
            return Poll::Ready(());
        }
        wake.park(context);
        if ready() {
            Poll::Ready(())
        } else {
            Poll::Pending
        }
    })
    .await;
}

/// The window's state, one signal per thing the interface draws.
///
/// The protocol is already incremental — an `Update` names one entity and carries
/// it whole — so the signals *are* the state: an update is applied to the signal
/// it names and nothing else is touched. A snapshot is the only whole-state
/// message, and it exists for the first connect and for a reconnect, where every
/// field may have moved.
#[derive(Clone)]
pub struct UiState {
    pub conn: RwSignal<ConnHealth, LocalStorage>,
    /// The version of the daemon last connected to; `None` before the first.
    pub daemon_version: RwSignal<Option<String>, LocalStorage>,
    pub error: RwSignal<Option<String>, LocalStorage>,
    pub update: RwSignal<Option<UpdateView>, LocalStorage>,
    /// The daemon's login state: who is signed in and where an
    /// enrollment stands. Authoritative over `config.account` for the
    /// account rows, because it follows the credential, not the file.
    pub auth: RwSignal<AuthView, LocalStorage>,
    /// The account's drops; `None` until the daemon has read them.
    pub drops: RwSignal<Rc<Option<Vec<DropView>>>, LocalStorage>,
    /// The daemon's own configuration as last published: recording directory,
    /// dual-format capture, the cached account and the network surface.
    pub config: RwSignal<Config, LocalStorage>,
    /// The followed channels, and the ones that are only open: those have
    /// `followed` off, and [`followed_rows`] leaves them out.
    pub channels: RwSignal<Rc<Vec<RwSignal<ChannelView, LocalStorage>>>, LocalStorage>,
    /// The channel being opened that is not in the list.
    pub opening: RwSignal<Option<Opening>, LocalStorage>,
    /// The channels this window has open without following them.
    visited: Rc<RefCell<Vec<u64>>>,
    /// The client's own document: display, notification policy, per-channel
    /// switches, pins and connections. One handle, so one writer.
    pub settings: RwSignal<ClientSettings, LocalStorage>,
    /// The video presets `settings` chooses from.
    pub presets: Rc<Library>,
    /// Channel ids this client keeps at the top of the list, mirrored from
    /// `settings` for the ordering comparators.
    pub pins: RwSignal<Rc<Vec<u64>>, LocalStorage>,
    pub pending: RwSignal<Rc<Vec<String>>, LocalStorage>,
    pub pipelines: RwSignal<Rc<Vec<RwSignal<PipelineView, LocalStorage>>>, LocalStorage>,
    /// The lanes this connection has attached, one row each. The daemon writes
    /// them straight to this connection, so the list is per window.
    pub lanes: RwSignal<Rc<Vec<RwSignal<LaneView, LocalStorage>>>, LocalStorage>,
    /// The last `StreamStarted` the daemon answered each lane with. Its real
    /// start is the daemon's to decide, not the target the client asked for. `None`
    /// when it refused.
    pub started: Rc<RefCell<FewMap<StreamKey, Option<StreamStarted>>>>,
    /// The recordings that can be played, newest first; `None` until the daemon
    /// has said.
    pub recordings: RwSignal<Option<Rc<Vec<RecordingView>>>, LocalStorage>,
    /// Counts how often the daemon said that the list is another one now.
    pub recordings_changed: RwSignal<u64, LocalStorage>,
    /// The part of a recording that is being saved, until somebody was told how it
    /// ended.
    pub saving: RwSignal<Option<Saving>, LocalStorage>,
    /// The VODs of the channels whose page was opened, and what is asked of them.
    pub vods: Vods,
    /// The card about somebody in a chat.
    pub user_card: UserCard,
    /// The search in the saved chat.
    pub search: ChatSearch,
    /// The past broadcasts that could not be opened, and why.
    pub unplayable: Rc<RefCell<FewMap<StreamKey, String>>>,
    /// The per-stream feed senders registry (see `UiEvent::FeedSinks`),
    /// shared with the media task. Not a signal: handles, not state the
    /// view renders.
    feed_sinks: Rc<RefCell<Option<crate::media::FeedSinks>>>,
    /// The notification center. Client state: it does not survive a window
    /// restart, and nothing in the daemon knows it exists.
    pub notices: RwSignal<Rc<Vec<Notice>>, LocalStorage>,
    pub logs: RwSignal<Vec<Shared<LogEntry>>, LocalStorage>,
    /// Profile pictures, emotes, badges: whatever a row names by its id.
    pub pictures: Pictures,
    /// The pairing panel's state: what its button does and what its status line
    /// says. Driven by the worker's pairing events.
    pub pair: RwSignal<PairPhase, LocalStorage>,
    /// The app id whose `ui.json` a successful pairing rewrites. `None` on a
    /// state a test builds: the assertion is the signal, and no test may
    /// overwrite the person's document.
    app_id: Option<&'static str>,
    /// Chat rooms by channel, each row replaced whole when its pin,
    /// prediction or modes move; messages upsert into the row's ring.
    pub chat_rooms: ChatRooms,
    pub previews: Previews,
    /// The latest refused-send notice per channel, for the composer line.
    pub chat_notices: RwSignal<Rc<FewMap<u64, String>>, LocalStorage>,
    /// The emotes that can be typed in each chat that was opened.
    pub chat_emotes: RwSignal<FewMap<u64, Rc<Vec<EmoteGroup>>>, LocalStorage>,
    /// The account's Bits, once read.
    pub bits: RwSignal<Option<u64>, LocalStorage>,
    /// What each channel offers for its points, or why it could not be read.
    pub rewards: RwSignal<Rc<ChannelRewards>, LocalStorage>,
    /// How the last redemption of each reward went.
    pub redemptions: RwSignal<Rc<Redemptions>, LocalStorage>,
    /// How the account looks in each channel's chat, or why that could not be
    /// read.
    pub identities: RwSignal<Rc<PerChannel<Box<IdentityView>>>, LocalStorage>,
    /// How the last change to that went.
    pub identity_change: RwSignal<Option<Redemption>, LocalStorage>,
    /// Whether the account follows each channel on Twitch. `None` when that is
    /// not known, or when it cannot follow the channel.
    pub follows: RwSignal<Rc<FewMap<u64, Option<bool>>>, LocalStorage>,
    /// How the last follow or unfollow of each channel went.
    pub follow_changes: RwSignal<Rc<FewMap<u64, Redemption>>, LocalStorage>,
    /// Each channel's cheermotes, or why they could not be read.
    pub cheers: RwSignal<Rc<PerChannel<CheersView>>, LocalStorage>,
    /// The Twitch emotes the account can use in each channel, or why they
    /// could not be read.
    pub own_emotes: RwSignal<Rc<PerChannel<Vec<EmoteSetView>>>, LocalStorage>,
    /// The queue to the RPC worker, so a row whose picture is not cached can ask
    /// for it without the frame loop waiting.
    intents: IntentSender,
    /// When each channel was last seen going offline, for the title/game mute.
    muted: Rc<RefCell<FewMap<u64, i64>>>,
    /// The next notification-center id.
    notice_seq: Rc<Cell<u64>>,
}

/// How opening a channel that is not in the list is going.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Opening {
    Waiting(ChannelRef),
    /// Its row is here, so it can go on the wall.
    Found(u64),
    Failed(String),
}

/// What each channel offers for its points, or why it could not be read.
type ChannelRewards = PerChannel<RewardsView>;

/// What was read for each channel, or why it could not be.
type PerChannel<T> = FewMap<u64, Result<T, String>>;

/// The last redemption of each channel's rewards.
type Redemptions = FewMap<(u64, RewardId), Redemption>;

/// Changes a map that a signal holds.
fn update_map<K: Clone + 'static, V: Clone + 'static>(
    signal: RwSignal<Rc<FewMap<K, V>>, LocalStorage>,
    change: impl FnOnce(&mut FewMap<K, V>),
) {
    let mut map = signal.get_untracked();
    change(Rc::make_mut(&mut map));
    signal.set(map);
}

/// The connection dropped with these on their way.
fn lose<'a>(all: impl Iterator<Item = &'a mut Redemption>) {
    for redemption in all.filter(|redemption| matches!(redemption, Redemption::Waiting)) {
        *redemption = Redemption::Refused(
            "The connection dropped, so this may be paid already. Check your balance before you \
             try again."
                .to_owned(),
        );
    }
}

/// How redeeming a reward, or something else sent to Twitch, is going.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Redemption {
    Waiting,
    /// The name of the emote Twitch picked, when it picks one.
    Done(Option<String>),
    Refused(String),
}

/// How long a stream's preview is shown before it is fetched again. Twitch
/// takes a new one about this often.
const PREVIEW_AGE: Duration = Duration::from_mins(5);

/// How long to wait for a preview that was not there. A stream has none in its
/// first minutes.
const PREVIEW_RETRY: Duration = Duration::from_mins(1);

/// What the live channels show right now, by channel id. Only a list on screen
/// asks for these.
#[derive(Clone)]
pub struct Previews {
    images: RwSignal<Rc<FewMap<u64, ImageBytes>>, LocalStorage>,
    /// When each channel is asked about next.
    due: Rc<RefCell<FewMap<u64, Instant>>>,
}

impl Previews {
    fn new() -> Self {
        Self {
            images: RwSignal::new_local(Rc::new(FewMap::new())),
            due: Rc::default(),
        }
    }

    /// Asks for the previews of `channels` that are missing or old.
    pub fn refresh(&self, channels: &[u64], intents: &IntentSender) {
        let now = Instant::now();
        let mut due = self.due.borrow_mut();
        for &channel in channels {
            let at = due.get(&channel).copied();
            if at.is_some_and(|at| at > now) {
                continue;
            }
            // Nobody looked for a while: that picture may be of an earlier stream.
            if at.is_some_and(|at| now.duration_since(at) > PREVIEW_AGE) {
                self.replace(channel, None);
            }
            if intents.send(Request::GetPreview { channel }) {
                due.insert(channel, now + PREVIEW_AGE);
            }
        }
    }

    /// The source for the image element that shows a channel's preview.
    pub fn source(&self, channel: u64) -> Option<String> {
        self.images
            .with(|images| images.get(&channel).map(ImageBytes::url))
    }

    fn answer(&self, channel: u64, picture: Option<Vec<u8>>) {
        if let Some(picture) = picture {
            self.replace(channel, Some(ImageBytes::new(picture)));
        } else {
            self.due
                .borrow_mut()
                .insert(channel, Instant::now() + PREVIEW_RETRY);
        }
    }

    fn replace(&self, channel: u64, image: Option<ImageBytes>) {
        let mut images = (*self.images.get_untracked()).clone();
        match image {
            Some(image) => images.insert(channel, image),
            None => images.remove(&channel),
        };
        self.images.set(Rc::new(images));
    }

    fn forget_requests(&self) {
        self.due.borrow_mut().clear();
    }
}

/// What the answer to a request that asks for something to read is to the window.
fn query_answer(request: &Request, answer: Result<Response, RpcError>) -> Option<UiEvent> {
    let reason = |answer: Result<Response, RpcError>| match answer {
        Ok(_) => "the daemon gave another answer".to_owned(),
        Err(RpcError::Failed(reason)) => reason,
        Err(error) => error.to_string(),
    };
    Some(match *request {
        Request::GetUserCard { channel, ref login } => UiEvent::UserCard {
            channel,
            login: login.clone(),
            result: match answer {
                Ok(Response::UserCard(card)) => Ok(card),
                Err(RpcError::NotFound) => Err("Twitch has nobody by this name".to_owned()),
                other => Err(reason(other)),
            },
        },
        Request::GetVods { channel } => UiEvent::Vods {
            channel,
            result: match answer {
                Ok(Response::Vods(vods)) => Ok(vods),
                other => Err(reason(other)),
            },
        },
        Request::OpenVod { stream_id, .. } => UiEvent::VodOpened {
            stream_id,
            result: match answer {
                Ok(Response::Vod(detail)) => Ok(detail),
                other => Err(reason(other)),
            },
        },
        Request::GetSilentParts {
            stream_id, from_ms, ..
        } => match answer {
            Ok(Response::SilentParts(found)) => UiEvent::SilentParts {
                stream_id,
                from_ms,
                found,
            },
            // The bar is only without the rest of its marks then.
            _ => return None,
        },
        Request::GetPastChat { stream_id, .. } => UiEvent::PastChat {
            stream_id,
            room: match answer {
                Ok(Response::PastChat(room)) => room,
                _ => None,
            },
        },
        Request::SearchChat(ref query) => UiEvent::ChatFound {
            query: query.clone(),
            result: match answer {
                Ok(Response::ChatFound(found)) => Ok(found),
                other => Err(reason(other)),
            },
        },
        _ => return None,
    })
}

/// A saved message that was found.
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct FoundRow {
    pub channel: u64,
    pub sent_at_ms: i64,
    /// The message, always.
    pub row: Shared<ChatRow>,
}

/// What a [`ChatSearch`] has found so far.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct Findings {
    /// The newest first.
    pub rows: Rc<Vec<FoundRow>>,
    /// Where the next page starts, if there is one.
    next: Option<i64>,
    pub loading: bool,
    pub failure: Option<String>,
}

impl Findings {
    pub const fn more(&self) -> bool {
        self.next.is_some()
    }
}

/// One search in the saved chat, page by page.
#[derive(Clone)]
pub struct ChatSearch {
    pub findings: RwSignal<Findings, LocalStorage>,
    /// What was asked last. Another answer is of no use.
    asked: Rc<RefCell<Option<ChatQuery>>>,
}

impl ChatSearch {
    pub fn new() -> Self {
        Self {
            findings: RwSignal::new_local(Findings::default()),
            asked: Rc::default(),
        }
    }

    /// Looks for something else. What was found before stays until the answer is
    /// here. The list that is there already stays as it is, with its place.
    pub fn ask(&self, query: ChatQuery, intents: &IntentSender) {
        let known = self.asked.borrow().as_ref().is_some_and(|asked| {
            let before = query.before;
            ChatQuery {
                before,
                ..asked.clone()
            } == query
        });
        let useful = |findings: &Findings| findings.failure.is_none() && !findings.rows.is_empty();
        if known && query.before.is_none() && self.findings.with_untracked(useful) {
            return;
        }
        self.findings.update(|findings| {
            findings.loading = true;
            findings.failure = None;
        });
        *self.asked.borrow_mut() = Some(query.clone());
        intents.send(Request::SearchChat(query));
    }

    /// Asks for the next page.
    pub fn ask_older(&self, intents: &IntentSender) {
        let next = self
            .findings
            .with_untracked(|findings| findings.next.filter(|_| !findings.loading));
        let query = self.asked.borrow().clone();
        if let (Some(next), Some(query)) = (next, query) {
            let before = Some(next);
            self.ask(ChatQuery { before, ..query }, intents);
        }
    }

    /// Forgets the search and what it found.
    pub fn clear(&self) {
        self.asked.borrow_mut().take();
        self.findings.set(Findings::default());
    }

    fn answer(&self, query: &ChatQuery, result: Result<ChatFound, String>) {
        if self.asked.borrow().as_ref() != Some(query) {
            return;
        }
        self.findings.update(|findings| {
            findings.loading = false;
            let page = match result {
                Ok(page) => page,
                Err(failure) => {
                    findings.failure = Some(failure);
                    return;
                }
            };
            findings.next = page.found.last().filter(|_| page.more).map(|last| last.at);
            let rows = Rc::make_mut(&mut findings.rows);
            if query.before.is_none() {
                rows.clear();
            }
            rows.extend(page.found.into_iter().map(|found| FoundRow {
                channel: found.message.channel,
                sent_at_ms: found.message.sent_at_ms,
                row: Shared::new(ChatRow::Message(found.message)),
            }));
        });
    }

    /// Whatever was asked is not answered any more.
    fn forget(&self) {
        if self.findings.with_untracked(|findings| findings.loading) {
            self.findings.update(|findings| findings.loading = false);
        }
    }
}

/// A channel's list of VODs.
#[derive(Clone, PartialEq, Eq)]
pub struct VodList {
    /// The last one that came, newest first.
    pub vods: Option<Rc<Vec<Rc<VodView>>>>,
    pub loading: bool,
    pub failure: Option<String>,
}

/// A VOD that was picked, until it plays.
#[derive(Clone, PartialEq, Eq)]
pub enum VodOpening {
    Waiting(Rc<VodView>),
    Ready(Rc<VodView>, Rc<VodDetail>),
    Failed(Rc<VodView>, String),
}

/// The VODs of the channels whose page was opened.
#[derive(Clone)]
pub struct Vods {
    pub lists: RwSignal<Rc<FewMap<u64, VodList>>, LocalStorage>,
    pub opening: RwSignal<Option<VodOpening>, LocalStorage>,
    /// The moment of a channel that somebody wants to see.
    pub jump: RwSignal<Option<Jump>, LocalStorage>,
    /// Where the VOD that was played last has no sound.
    pub silent: RwSignal<Option<Silent>, LocalStorage>,
    /// From where that is asked right now.
    silent_from: Rc<Cell<Option<u64>>>,
    pub chat: PastChat,
}

/// Where a VOD has no sound, as far as that is known.
#[derive(Clone, PartialEq, Eq)]
pub struct Silent {
    channel: u64,
    pub stream_id: NonZeroU64,
    end_ms: u64,
    pub parts: Vec<SilentPart>,
    /// The stretches that were looked through, whatever was found there.
    looked: Vec<SilentPart>,
}

impl Silent {
    /// What to look through next: from `at_ms` to the end, then what is before.
    fn next(&self, at_ms: u64) -> Option<SilentPart> {
        let from = |mut start_ms: u64| {
            for looked in &self.looked {
                if looked.start_ms > start_ms {
                    let end_ms = looked.start_ms;
                    return Some(SilentPart { start_ms, end_ms });
                }
                start_ms = start_ms.max(looked.end_ms);
            }
            let end_ms = self.end_ms;
            (start_ms < end_ms).then_some(SilentPart { start_ms, end_ms })
        };
        from(at_ms).or_else(|| from(0))
    }
}

/// Adds a stretch to others that are in order, and joins those that meet.
fn add_stretch(all: &mut Vec<SilentPart>, mut new: SilentPart) {
    let first = all.partition_point(|part| part.end_ms < new.start_ms);
    let end = all.partition_point(|part| part.start_ms <= new.end_ms);
    for part in &all[first..end] {
        new.start_ms = new.start_ms.min(part.start_ms);
        new.end_ms = new.end_ms.max(part.end_ms);
    }
    all.splice(first..end, [new]);
}

/// On the way to a moment of a channel that was on air once.
#[derive(Clone, PartialEq, Eq)]
pub struct Jump {
    pub channel: u64,
    /// The moment, since the Unix epoch.
    pub at_ms: i64,
    pub step: JumpStep,
}

#[derive(Clone, PartialEq, Eq)]
pub enum JumpStep {
    /// For what has that moment.
    Looking,
    /// Until this broadcast's VOD can play.
    Opening(NonZeroU64),
    Failed(String),
}

impl Vods {
    fn new() -> Self {
        Self {
            lists: RwSignal::new_local(Rc::default()),
            opening: RwSignal::new_local(None),
            jump: RwSignal::new_local(None),
            silent: RwSignal::new_local(None),
            silent_from: Rc::default(),
            chat: PastChat {
                rooms: ChatRooms::new(),
                missing: RwSignal::new_local(false),
                asked: Rc::default(),
            },
        }
    }

    /// Asks for a channel's list. The one from before stays until it is here.
    pub fn ask(&self, channel: u64, intents: &IntentSender) {
        update_map(self.lists, |lists| {
            let vods = lists.remove(&channel).and_then(|list| list.vods);
            let list = VodList {
                vods,
                loading: true,
                failure: None,
            };
            lists.insert(channel, list);
        });
        intents.send(Request::GetVods { channel });
    }

    fn answer(&self, channel: u64, result: Result<Vec<VodView>, String>) {
        update_map(self.lists, |lists| {
            let before = lists.remove(&channel).and_then(|list| list.vods);
            let (vods, failure) = match result {
                Ok(vods) => {
                    let vods = vods.into_iter().map(Rc::new).collect();
                    (Some(Rc::new(vods)), None)
                }
                Err(failure) => (before, Some(failure)),
            };
            let list = VodList {
                vods,
                loading: false,
                failure,
            };
            lists.insert(channel, list);
        });
    }

    /// Asks what a VOD can be played in, which is the first step of playing it.
    pub fn open(&self, vod: Rc<VodView>, intents: &IntentSender) {
        let request = Request::OpenVod {
            channel: vod.channel,
            stream_id: vod.stream_id,
        };
        self.opening.set(Some(VodOpening::Waiting(vod)));
        intents.send(request);
    }

    fn opened(&self, stream_id: NonZeroU64, result: Result<VodDetail, String>) {
        let waiting = self.opening.with_untracked(|opening| match opening {
            Some(VodOpening::Waiting(vod)) if vod.stream_id == stream_id => Some(Rc::clone(vod)),
            _ => None,
        });
        // Another one was picked meanwhile.
        let Some(vod) = waiting else { return };
        self.opening.set(Some(match result {
            Ok(detail) => VodOpening::Ready(vod, Rc::new(detail)),
            Err(reason) => VodOpening::Failed(vod, reason),
        }));
    }

    /// Wants to know where a VOD that starts to play has no sound.
    pub fn find_silent(&self, vod: &VodView, end_ms: u64) {
        self.silent.set(Some(Silent {
            channel: vod.channel,
            stream_id: vod.stream_id,
            end_ms,
            parts: Vec::new(),
            looked: Vec::new(),
        }));
    }

    /// Asks for one portion of it after the other, each from where the VOD plays
    /// then. `at_ms` tells that.
    pub fn follow_silent(
        &self,
        intents: Rc<IntentSender>,
        at_ms: impl Fn() -> u64 + 'static,
    ) -> RenderEffect<()> {
        let silent = self.silent;
        let silent_from = Rc::clone(&self.silent_from);
        RenderEffect::new(move |_previous: Option<()>| {
            silent.with(|silent| {
                let next = silent.as_ref().and_then(|silent| silent.next(at_ms()));
                silent_from.set(next.map(|next| next.start_ms));
                if let Some((silent, next)) = silent.as_ref().zip(next) {
                    intents.send(Request::GetSilentParts {
                        channel: silent.channel,
                        stream_id: silent.stream_id,
                        from_ms: next.start_ms,
                        to_ms: next.end_ms,
                    });
                }
            });
        })
    }

    fn silent_answered(&self, stream_id: NonZeroU64, from_ms: u64, found: SilentParts) {
        let Some(mut silent) = self.silent.get_untracked() else {
            return;
        };
        // Another VOD may play by now, or the same one again.
        if silent.stream_id != stream_id || self.silent_from.get() != Some(from_ms) {
            return;
        }
        for part in found.parts {
            add_stretch(&mut silent.parts, part);
        }
        let looked = SilentPart {
            start_ms: from_ms,
            end_ms: found.looked_to_ms,
        };
        add_stretch(&mut silent.looked, looked);
        self.silent.set(Some(silent));
    }

    /// Whatever was asked is not answered any more.
    fn forget(&self) {
        self.lists.set(Rc::default());
        if self
            .opening
            .with_untracked(|opening| matches!(opening, Some(VodOpening::Waiting(_))))
        {
            self.opening.set(None);
        }
        self.jump.set(None);
        self.chat.asked.set(None);
    }
}

/// How long the chat of a moment stays before it is asked for again, while that
/// moment is still the one: what its chatters wear on 7TV comes later.
const PAST_CHAT_AGAIN: Duration = Duration::from_secs(3);
/// How much of the broadcast goes by between two questions, and the time there is
/// between them at least: a stream that catches up plays faster.
const PAST_CHAT_STEP_MS: u64 = 1_000;
const PAST_CHAT_EVERY: Duration = Duration::from_millis(250);
/// When an answer is given up on.
const PAST_CHAT_LOST: Duration = Duration::from_secs(15);

/// The chat at one moment of the past broadcast that plays, or of a live stream
/// that is behind.
#[derive(Clone)]
pub struct PastChat {
    /// Its room alone, or none until it is here.
    pub rooms: ChatRooms,
    /// Nobody has the chat of this broadcast.
    pub missing: RwSignal<bool, LocalStorage>,
    /// What was asked last, and when.
    asked: Rc<Cell<Option<AskedChat>>>,
}

#[derive(Clone, Copy)]
struct AskedChat {
    stream_id: NonZeroU64,
    /// The moment it was for, since the Unix epoch.
    at_ms: i64,
    at: Instant,
    answered: bool,
}

impl PastChat {
    /// Keeps up with a broadcast that is at what was on air at `at_ms`, which is
    /// `position_ms` of it where that is known. One question at a time.
    pub fn follow(
        &self,
        (channel, stream_id): (u64, NonZeroU64),
        position_ms: Option<u64>,
        at_ms: i64,
        intents: &IntentSender,
    ) {
        let now = Instant::now();
        let last = self.asked.get().filter(|last| last.stream_id == stream_id);
        if let Some(last) = last {
            let wait = if !last.answered {
                PAST_CHAT_LOST
            } else if last.at_ms.abs_diff(at_ms) < PAST_CHAT_STEP_MS {
                PAST_CHAT_AGAIN
            } else {
                PAST_CHAT_EVERY
            };
            if now.duration_since(last.at) < wait {
                return;
            }
        } else {
            self.clear();
        }
        let sent = intents.send(Request::GetPastChat {
            channel,
            stream_id,
            position_ms,
            at_ms,
        });
        if sent {
            self.asked.set(Some(AskedChat {
                stream_id,
                at_ms,
                at: now,
                answered: false,
            }));
        }
    }

    pub fn clear(&self) {
        self.asked.set(None);
        self.rooms.clear();
        if self.missing.get_untracked() {
            self.missing.set(false);
        }
    }

    fn answer(&self, stream_id: NonZeroU64, room: Option<ChatRoomSnapshot>) {
        let Some(asked) = self
            .asked
            .get()
            .filter(|asked| asked.stream_id == stream_id)
        else {
            return;
        };
        self.asked.set(Some(AskedChat {
            answered: true,
            ..asked
        }));
        self.missing.set(room.is_none());
        self.rooms.reset(room.into_iter().collect());
    }
}

/// One entry of the notification center.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Notice {
    pub id: u64,
    /// Milliseconds since the unix epoch.
    pub at_ms: i64,
    pub summary: String,
    pub body: String,
}

/// Where the pairing panel is, and so what its one button does.
///
/// The two steps are the protocol's, not the interface's: the code does not
/// exist until the handshake has completed, and the handshake is what the first
/// step starts. So the first press connects and the second sends the code a
/// person read off the daemon's terminal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PairPhase {
    /// Nothing in progress.
    Idle,
    /// The provisional handshake is running.
    Connecting,
    /// A provisional connection is up and this is the code both sides derived.
    /// The daemon's terminal shows the same one; nothing has been sent yet.
    Code(siphon_shared::riffle::quic::Sas),
    /// The confirmation is with the daemon.
    Confirming,
    /// The window is on that daemon now.
    Paired(String),
    /// A step failed, and this is why.
    Failed(String),
}

impl PairPhase {
    /// Whether the worker is doing something, so the button waits.
    #[must_use]
    pub const fn busy(&self) -> bool {
        matches!(self, Self::Connecting | Self::Confirming)
    }
}

/// A list of rows, each behind its own signal.
///
/// The keyed list watches the *key list* and nothing else, so an update to one
/// row's data has to travel through that row's signal: rewriting the vector
/// would rebuild every row, and rebuilding only the changed one is not
/// something a keyed list does for you. Mutating a row signal touches no list.
pub type Rows<T> = RwSignal<Rc<Vec<RwSignal<T, LocalStorage>>>, LocalStorage>;

/// Replaces one row's data, or appends a row for a key not seen before.
fn upsert_row<T, K>(list: Rows<T>, item: T, key: impl Fn(&T) -> K)
where
    T: PartialEq + 'static,
    K: PartialEq,
{
    let wanted = key(&item);
    let rows = list.get_untracked();
    if let Some(row) = rows
        .iter()
        .find(|row| row.with_untracked(|current| key(current) == wanted))
    {
        if !row.with_untracked(|current| *current == item) {
            row.set(item);
        }
        return;
    }
    let mut next = (*rows).clone();
    next.push(RwSignal::new_local(item));
    list.set(Rc::new(next));
}

/// Replaces a whole list, reusing the signal of every row that still exists.
///
/// Reusing matters more than the values: a snapshot with fresh signals behind
/// the same keys would leave every row drawing its predecessor's data.
fn sync_rows<T, K>(list: Rows<T>, incoming: Vec<T>, key: impl Fn(&T) -> K)
where
    T: PartialEq + 'static,
    K: PartialEq,
{
    let rows = list.get_untracked();
    let mut next = Vec::with_capacity(incoming.len());
    for item in incoming {
        let wanted = key(&item);
        match rows
            .iter()
            .find(|row| row.with_untracked(|current| key(current) == wanted))
        {
            Some(row) => {
                if !row.with_untracked(|current| *current == item) {
                    row.set(item);
                }
                next.push(*row);
            }
            None => next.push(RwSignal::new_local(item)),
        }
    }
    list.set(Rc::new(next));
}

/// The rows of the followed channels. Tracks the list, not the rows.
pub fn followed_rows(channels: Rows<ChannelView>) -> Vec<RwSignal<ChannelView, LocalStorage>> {
    let rows = channels.get();
    let followed =
        |row: &&RwSignal<ChannelView, LocalStorage>| row.with_untracked(|channel| channel.followed);
    rows.iter().filter(followed).copied().collect()
}

/// Whether somebody who typed `name` means this channel.
pub fn is_named(channel: &ChannelView, name: &str) -> bool {
    channel.login.eq_ignore_ascii_case(name)
        || channel.display_name.to_lowercase() == name.to_lowercase()
}

/// Drops every row whose key is not in `keep`.
fn retain_rows<T>(list: Rows<T>, keep: impl Fn(&T) -> bool)
where
    T: 'static,
{
    let rows = list.get_untracked();
    if rows.iter().all(|row| row.with_untracked(&keep)) {
        return;
    }
    let mut next = (*rows).clone();
    next.retain(|row| row.with_untracked(&keep));
    list.set(Rc::new(next));
}

/// The order the channel list is drawn in: pinned first, then live, then the
/// channel that was most recently live.
///
/// Live rows keep their relative order instead of being ranked by viewers: a
/// list that reshuffles every time a counter ticks is a list you cannot reach
/// for. The sort is stable, so everything the key does not name keeps the
/// order it arrived in (config order, until something has to move).
fn order_key(channel: &ChannelView, pins: &[u64]) -> (bool, bool, i64) {
    (
        pins.contains(&channel.id),
        channel.live,
        channel.last_live_ms.unwrap_or(i64::MIN),
    )
}

fn order_channels(
    rows: &[RwSignal<ChannelView, LocalStorage>],
    pins: &[u64],
) -> Vec<RwSignal<ChannelView, LocalStorage>> {
    let mut ordered: Vec<_> = rows
        .iter()
        .map(|row| (row.with_untracked(|channel| order_key(channel, pins)), *row))
        .collect();
    // Stable, so rows with equal keys keep their order.
    ordered.sort_by_key(|(key, _)| std::cmp::Reverse(*key));
    ordered.into_iter().map(|(_, row)| row).collect()
}

/// The pinned channel ids in a settings document, for the ordering comparators.
fn pinned_ids(document: &ClientSettings) -> Vec<u64> {
    document
        .channels
        .iter()
        .filter(|(_, prefs)| prefs.pinned)
        .map(|(id, _)| *id)
        .collect()
}

impl UiState {
    /// The state a window starts with, before the first snapshot arrives.
    #[must_use]
    pub fn new(
        settings: RwSignal<ClientSettings, LocalStorage>,
        presets: Rc<Library>,
        intents: IntentSender,
    ) -> Self {
        let state = Snapshot::default();
        let pins = pinned_ids(&settings.get_untracked());
        Self {
            conn: RwSignal::new_local(state.conn),
            daemon_version: RwSignal::new_local(None),
            error: RwSignal::new_local(state.error),
            update: RwSignal::new_local(state.update),
            drops: RwSignal::new_local(Rc::new(None)),
            auth: RwSignal::new_local(state.auth),
            config: RwSignal::new_local(state.config),
            channels: RwSignal::new_local(Rc::new(Vec::new())),
            opening: RwSignal::new_local(None),
            visited: Rc::default(),
            settings,
            presets,
            pins: RwSignal::new_local(Rc::new(pins)),
            pending: RwSignal::new_local(Rc::new(state.pending)),
            pipelines: RwSignal::new_local(Rc::new(Vec::new())),
            lanes: RwSignal::new_local(Rc::new(Vec::new())),
            started: Rc::default(),
            recordings: RwSignal::new_local(None),
            recordings_changed: RwSignal::new_local(0),
            saving: RwSignal::new_local(None),
            vods: Vods::new(),
            user_card: UserCard::new(intents.clone()),
            search: ChatSearch::new(),
            unplayable: Rc::default(),
            feed_sinks: Rc::new(RefCell::new(None)),
            notices: RwSignal::new_local(Rc::new(Vec::new())),
            logs: RwSignal::new_local(state.logs.into_iter().map(Shared::new).collect()),
            pictures: Pictures::new(intents.clone()),
            pair: RwSignal::new_local(PairPhase::Idle),
            app_id: Some(crate::service::APP_ID),
            chat_rooms: ChatRooms::new(),
            previews: Previews::new(),
            chat_notices: RwSignal::new_local(Rc::new(FewMap::new())),
            chat_emotes: RwSignal::new_local(FewMap::new()),
            bits: RwSignal::new_local(state.bits),
            rewards: RwSignal::new_local(Rc::new(FewMap::new())),
            redemptions: RwSignal::new_local(Rc::new(FewMap::new())),
            identities: RwSignal::new_local(Rc::new(FewMap::new())),
            identity_change: RwSignal::new_local(None),
            follows: RwSignal::new_local(Rc::new(FewMap::new())),
            follow_changes: RwSignal::new_local(Rc::new(FewMap::new())),
            cheers: RwSignal::new_local(Rc::new(FewMap::new())),
            own_emotes: RwSignal::new_local(Rc::new(FewMap::new())),
            intents,
            muted: Rc::new(RefCell::new(FewMap::new())),
            notice_seq: Rc::new(Cell::new(1)),
        }
    }

    /// Drops what belonged to the connection before this one.
    fn forget_connection(&self) {
        // Another daemon may know other emotes.
        self.chat_emotes.update(FewMap::clear);
        // And another disk has other recordings.
        self.recordings.set(None);
        self.unplayable.borrow_mut().clear();
        self.vods.forget();
        self.search.forget();
        self.user_card.said.with_value(ChatSearch::forget);
        // Lane numbers start again too, so nothing may reach a player that was
        // opened on the old connection. The window opens its players again when
        // it sees that their lanes are gone.
        if let Some(sinks) = self.feed_sinks.borrow().as_ref() {
            sinks
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clear();
        }
        // Whatever the old connection never answered is still unanswered.
        self.pictures.ask_again();
        self.previews.forget_requests();
        // The new daemon has read no rewards yet, and says nothing about a
        // redemption the old one had under way.
        self.rewards.set(Rc::new(FewMap::new()));
        update_map(self.redemptions, |all| lose(all.values_mut()));
        self.identities.set(Rc::new(FewMap::new()));
        self.identity_change.set(None);
        self.follows.set(Rc::new(FewMap::new()));
        self.follow_changes.set(Rc::new(FewMap::new()));
        self.cheers.set(Rc::new(FewMap::new()));
        self.own_emotes.set(Rc::new(FewMap::new()));
    }

    /// How an earlier redemption of this reward went is no longer of
    /// interest. One under way still is.
    pub fn forget_redemption(&self, channel: u64, reward: RewardId) {
        update_map(self.redemptions, |all| {
            all.retain(|key, how| *key != (channel, reward) || *how == Redemption::Waiting);
        });
    }

    /// As [`Self::forget_redemption`], for a follow or an unfollow.
    pub fn forget_follow_change(&self, channel: u64) {
        update_map(self.follow_changes, |all| {
            all.retain(|id, how| *id != channel || *how == Redemption::Waiting);
        });
    }

    pub fn set_follow_change(&self, channel: u64, how: Redemption) {
        update_map(self.follow_changes, |all| {
            all.insert(channel, how);
        });
    }

    pub fn redemption_sent(&self, channel: u64, reward: RewardId) {
        self.set_redemption(channel, reward, Redemption::Waiting);
    }

    fn set_redemption(&self, channel: u64, reward: RewardId, redemption: Redemption) {
        update_map(self.redemptions, |all| {
            all.insert((channel, reward), redemption);
        });
    }

    /// Everything, from a snapshot: a new connection, or a resync of this one.
    fn reset(&self, state: Snapshot) {
        self.conn.set(state.conn);
        self.error.set(state.error);
        self.update.set(state.update);
        self.auth.set(state.auth);
        self.set_drops(state.drops);
        self.config.set(state.config);
        self.want_avatars(&state.channels);
        sync_rows(self.channels, state.channels, |channel| channel.id);
        self.reorder();
        self.pending.set(Rc::new(state.pending));
        sync_rows(self.pipelines, state.pipelines, |pipeline| {
            pipeline.key.clone()
        });
        sync_rows(self.lanes, state.lanes, |lane| lane.key.clone());
        // Chat rooms resync whole: the snapshot's ring is authoritative, and
        // racing append-only updates dedupe by id as they land.
        self.chat_rooms.reset(state.chat_rooms);
        self.logs
            .set(state.logs.into_iter().map(Shared::new).collect());
        self.bits.set(state.bits);
    }

    fn upsert_channel(&self, view: ChannelView) {
        self.want_avatars(std::slice::from_ref(&view));
        let (id, followed) = (view.id, view.followed);
        let changed = self.channels.with_untracked(|rows| {
            rows.iter()
                .any(|row| row.with_untracked(|known| known.id == id && known.followed != followed))
        });
        upsert_row(self.channels, view, |channel| channel.id);
        // The lists of followed channels filter on this, and a keyed list does
        // not watch row data.
        if changed {
            let rows = (*self.channels.get_untracked()).clone();
            self.channels.set(Rc::new(rows));
        }
        // A live flip or a new `last live` is the only thing that can move a
        // row; `reorder` is a no-op when the order holds.
        self.reorder();
    }

    /// Opens a channel that is not in the list. [`Self::opening`] says how it
    /// goes.
    pub fn visit(&self, channel: ChannelRef) {
        let sent = self.intents.send(Request::VisitChannel(channel.clone()));
        self.opening.set(Some(if sent {
            Opening::Waiting(channel)
        } else {
            Opening::Failed("Siphon is busy. Try again in a moment.".to_owned())
        }));
    }

    fn visit_answered(&self, asked: &ChannelRef, result: Result<Box<ChannelView>, String>) {
        let expected = self.opening.get_untracked() == Some(Opening::Waiting(asked.clone()));
        let known = |id: u64| self.visited.borrow().contains(&id);
        match result {
            Ok(view) if expected || view.followed || known(view.id) => {
                let id = view.id;
                self.upsert_channel(*view);
                if expected {
                    self.opening.set(Some(Opening::Found(id)));
                }
            }
            // Something else was opened in the meantime.
            Ok(view) => {
                self.intents.send(Request::LeaveChannel(view.id));
            }
            Err(failure) => {
                let lost = matches!(asked, ChannelRef::Id(id) if known(*id));
                if let ChannelRef::Id(id) = asked {
                    self.visited.borrow_mut().retain(|open| open != id);
                }
                if expected || lost {
                    self.opening.set(Some(Opening::Failed(failure)));
                }
            }
        }
    }

    /// Notes that a found channel is on the wall now, so that it is closed when
    /// it leaves.
    pub fn visit_opened(&self, id: u64) {
        let followed = self.channels.with_untracked(|rows| {
            rows.iter()
                .any(|row| row.with_untracked(|channel| channel.id == id && channel.followed))
        });
        let mut visited = self.visited.borrow_mut();
        if !followed && !visited.contains(&id) {
            visited.push(id);
        }
    }

    /// Closes the channels that are only open and no longer on the wall.
    pub fn leave_visits(&self, on_wall: impl Fn(u64) -> bool) {
        self.visited.borrow_mut().retain(|id| {
            let stays = on_wall(*id);
            if !stays {
                self.intents.send(Request::LeaveChannel(*id));
            }
            stays
        });
    }

    /// The channel with this id, login or name, if it can be shown as it is.
    pub fn open_already(&self, channel: &ChannelRef) -> Option<u64> {
        let visited = self.visited.borrow();
        self.channels.with_untracked(|rows| {
            rows.iter().find_map(|row| {
                row.with_untracked(|known| {
                    let named = match channel {
                        ChannelRef::Id(id) => known.id == *id,
                        ChannelRef::Login(name) => is_named(known, name),
                    };
                    (named && (known.followed || visited.contains(&known.id))).then_some(known.id)
                })
            })
        })
    }

    /// Re-derives the pinned set after a change to the settings document.
    fn refresh_pins(&self) {
        let pins = pinned_ids(&self.settings.get_untracked());
        self.pins.set(Rc::new(pins));
        self.reorder();
    }

    /// Pins a channel to the top, or unpins it, and keeps the file in step.
    pub fn toggle_pin(&self, id: u64) {
        crate::settings::update(self.settings, |settings| {
            settings.toggle_pin(id);
        });
        self.refresh_pins();
    }

    /// Replaces one channel's notification switches.
    pub fn set_channel_prefs(&self, id: u64, change: impl FnOnce(&mut ChannelPrefs)) {
        crate::settings::update(self.settings, |settings| {
            let mut prefs = settings.channel(id);
            change(&mut prefs);
            settings.set_channel(id, prefs);
        });
    }

    pub fn add_word(&self, word: &str) {
        let word = word.trim().to_lowercase();
        if word.is_empty() {
            return;
        }
        crate::settings::update(self.settings, |settings| {
            let words = &mut settings.notifications.filtered_words;
            if !words.iter().any(|existing| existing.to_lowercase() == word) {
                words.push(word);
            }
        });
    }

    pub fn remove_word(&self, word: &str) {
        crate::settings::update(self.settings, |settings| {
            settings
                .notifications
                .filtered_words
                .retain(|existing| existing != word);
        });
    }

    /// Has the channels' pictures here even when no row is drawn: a toast shows
    /// one too.
    fn want_avatars(&self, views: &[ChannelView]) {
        for id in views.iter().filter_map(|view| view.avatar) {
            self.pictures.want(id);
        }
    }

    /// Asks for the third-party emotes of a channel's chat, unless they are
    /// here.
    pub fn want_chat_emotes(&self, channel: u64) {
        if self
            .chat_emotes
            .with_untracked(|lists| !lists.contains_key(&channel))
        {
            self.intents.send(Request::GetChatEmotes { channel });
        }
    }

    /// Asks for the account's Twitch emotes. A list that could not be read is
    /// only asked for `again` when something changed.
    pub fn want_own_emotes(&self, channel: u64, again: bool) {
        let missing = self
            .own_emotes
            .with_untracked(|lists| !lists.contains_key(&channel));
        if missing || again {
            self.intents.send(Request::GetOwnEmotes { channel });
        }
    }

    /// Clears one channel's composer notice (after a send, or a tab switch).
    pub fn clear_chat_notice(&self, channel: u64) {
        let mut notices = (*self.chat_notices.get_untracked()).clone();
        if notices.remove(&channel).is_some() {
            self.chat_notices.set(Rc::new(notices));
        }
    }

    /// Shows a message at once, before the daemon has it. The daemon's own copy
    /// has the same id and replaces it, with the emotes and badges drawn.
    pub fn show_sent(&self, channel: u64, nonce: u128, text: &str, how: &SendAs) {
        // `/pin` goes out as a pin, not as a message.
        if matches!(how, SendAs::Chat { .. }) && text.starts_with("/pin ") {
            return;
        }
        let account = self.auth.with_untracked(|auth| auth.account.clone());
        let Some((account, id)) = account.and_then(|account| {
            let id = NonZeroU64::new(account.user_id)?;
            Some((account, id))
        }) else {
            return;
        };
        let Some(room) = self.chat_rooms.get_untracked(channel) else {
            return;
        };
        let (mut kind, text) = how.shown(text);
        if let ChatKind::Redeemed {
            reward,
            title,
            cost,
        } = &mut kind
        {
            let known = self.rewards.with_untracked(|all| {
                let offered = &all.get(&channel)?.as_ref().ok()?.rewards;
                offered.iter().find(|known| known.id == *reward).cloned()
            });
            if let Some(known) = known {
                *cost = (known.currency == Currency::Points).then_some(known.cost);
                *title = Some(known.title);
            }
        }
        let reply_to = match how {
            SendAs::Chat { reply_to } => reply_to.as_ref(),
            _ => None,
        };
        let message = room.rows.with_untracked(|rows| {
            let messages = || rows.iter().rev().filter_map(|row| row.message());
            let sender = messages()
                .find(|msg| msg.sender.id == Some(id))
                .map_or_else(
                    || ChatUserView {
                        seven_tv: None,
                        id: Some(id),
                        display_name: account.login.clone(),
                        login: account.login,
                        color: None,
                        badges: Vec::new(),
                        blocked: false,
                    },
                    |msg| msg.sender.clone(),
                );
            let reply = reply_to
                .and_then(|parent| messages().find(|msg| msg.id == *parent))
                .map(|parent| ReplyRef {
                    parent_id: parent.id.clone(),
                    thread_root_id: Some(
                        parent
                            .reply
                            .as_ref()
                            .map_or(&parent.id, ReplyRef::root)
                            .clone(),
                    ),
                    sender: parent.sender.id,
                    sender_display_name: parent.sender.display_name.clone(),
                    body: parent.text.clone(),
                    sender_blocked: parent.sender.blocked,
                });
            let newest = rows.last().map_or(0, |row| row.at_ms());
            ChatMessageView {
                channel,
                id: MessageId::Local(nonce),
                sender,
                // Under everything that is here already.
                sent_at_ms: crate::format::now_ms().max(newest),
                kind,
                segments: vec![ChatSegment::Text(text.clone())],
                text,
                reply,
                bits: how.bits(),
                first_msg: false,
                deleted: false,
                delivery: Delivery::Sent,
                source: None,
                mention: false,
            }
        });
        self.apply_chat_row(ChatRow::Message(message));
    }

    /// Twitch's own copy of a message shown by [`Self::show_sent`] is here.
    fn replace_sent(&self, nonce: u128, message: ChatMessageView) {
        self.note_mention(&message);
        let sent = ChatRowId::Message(MessageId::Local(nonce));
        self.chat_rooms.rename(&sent, ChatRow::Message(message));
    }

    /// Marks a message shown by [`Self::show_sent`] that the daemon did not
    /// take, and says why at the composer.
    pub fn refuse_sent(&self, channel: u64, nonce: u128, error: &RpcError) {
        let id = MessageId::Local(nonce);
        let sent = self.chat_rooms.get_untracked(channel).and_then(|room| {
            room.rows.with_untracked(|rows| {
                let mut messages = rows.iter().filter_map(|row| row.message());
                messages.find(|msg| msg.id == id).cloned()
            })
        });
        if let Some(mut message) = sent {
            message.delivery = match error {
                // It may have come that far before the connection broke.
                RpcError::Disconnected => Delivery::Unconfirmed,
                _ => Delivery::Refused,
            };
            self.apply_chat_row(ChatRow::Message(message));
        }
        self.apply(Update::ChatNotice {
            channel,
            message: error.to_string(),
        });
    }

    /// Puts a new mention in the notification list. The toast for it comes from
    /// [`crate::notify`]'s own thread.
    fn note_mention(&self, message: &ChatMessageView) {
        let id = ChatRowId::Message(message.id.clone());
        let room = self.chat_rooms.get_untracked(message.channel);
        if !message.mention || room.is_some_and(|room| room.has(&id)) {
            return;
        }
        let name = self.channels.with_untracked(|rows| {
            rows.iter().find_map(|row| {
                row.with_untracked(|channel| {
                    (channel.id == message.channel).then(|| channel.display_name.clone())
                })
            })
        });
        let noted = self.settings.with_untracked(|settings| {
            let name = name.as_deref().unwrap_or_default();
            crate::notify::decide_mention(settings, message, name, crate::format::now_ms())
        });
        if let Some((summary, body)) = noted {
            self.push_notice(message.sent_at_ms, summary, body);
        }
    }

    /// Applies one row to its room's ring: dedupe by id, cap the ring, and let
    /// a deletion tombstone replace the row in place.
    fn apply_chat_row(&self, row: ChatRow) {
        if let ChatRow::Message(message) = &row {
            self.note_mention(message);
        }
        self.chat_rooms.put(row);
    }

    /// Turns one stream transition into a notification-center entry, or drops
    /// it.
    ///
    /// The daemon publishes every transition; the switches, the word filter and
    /// the mute window live in [`crate::notify::decide`], which the OS-toast
    /// thread calls too — raising that toast here would tie it to a frame,
    /// and a window hidden in the tray draws none.
    fn on_stream_event(&self, event: &StreamEvent) {
        if event.kind == StreamEventKind::Offline {
            self.muted.borrow_mut().insert(event.view.id, event.at_ms);
            return;
        }
        let settings = self.settings.get_untracked();
        let muted_at = self.muted.borrow().get(&event.view.id).copied();
        let Some((summary, body)) = crate::notify::decide(&settings, event, muted_at) else {
            return;
        };
        self.push_notice(event.at_ms, summary, body);
    }

    fn push_notice(&self, at_ms: i64, summary: String, body: String) {
        let id = self.notice_seq.get();
        self.notice_seq.set(id.wrapping_add(1));
        let mut notices = (*self.notices.get_untracked()).clone();
        notices.push(Notice {
            id,
            at_ms,
            summary,
            body,
        });
        if notices.len() > NOTIFICATION_CAP {
            let drop = notices.len() - NOTIFICATION_CAP;
            notices.drain(..drop);
        }
        self.notices.set(Rc::new(notices));
    }

    fn set_drops(&self, drops: Option<Vec<DropView>>) {
        if *self.drops.get_untracked() != drops {
            self.drops.set(Rc::new(drops));
        }
    }

    /// Files a notice for each drop that was claimed, was refused, or now waits
    /// for the button. What was already waiting at the first read is not news.
    fn announce_drops(&self, drops: &[DropView]) {
        let before = self.drops.get_untracked();
        let Some(before) = before.as_ref() else {
            return;
        };
        let finished = drops
            .iter()
            .filter(|drop| drop.state == DropState::Claimable)
            .filter(|drop| {
                !before.iter().any(|old| {
                    old.id == drop.id
                        && !matches!(old.state, DropState::InProgress | DropState::Locked)
                })
            });
        for drop in finished {
            self.drop_notice("Drop ready to claim", drop, &drop.campaign);
        }
        for old in before.iter().filter(|old| old.state == DropState::Claiming) {
            match drops.iter().find(|drop| drop.id == old.id) {
                None => self.drop_notice("Drop claimed", old, &old.campaign),
                Some(drop) => {
                    if let DropState::Refused(reason) = &drop.state {
                        self.drop_notice("Drop not claimed", drop, reason);
                    }
                }
            }
        }
    }

    /// The daemon tries a refused claim again every hour; the same answer is news
    /// only once.
    fn drop_notice(&self, summary: &str, drop: &DropView, detail: &str) {
        let body = format!("{} · {detail}", drop.name);
        let told = matches!(drop.state, DropState::Refused(_))
            && self.notices.with_untracked(|notices| {
                notices
                    .iter()
                    .any(|notice| notice.summary == summary && notice.body == body)
            });
        if !told {
            self.push_notice(crate::format::now_ms(), summary.to_owned(), body);
        }
    }

    /// Puts the rows in display order. The guard matters: an upsert that does
    /// not change a row's standing must not rewrite the key list, or the whole
    /// keyed list would be diffed on every viewcount tick.
    fn reorder(&self) {
        let rows = self.channels.get_untracked();
        if rows.len() < 2 {
            return;
        }
        let pins = self.pins.get_untracked();
        let mut previous = None;
        for row in rows.iter() {
            let current = row.with_untracked(|channel| order_key(channel, &pins));
            if previous.is_some_and(|earlier| earlier < current) {
                let ordered = order_channels(&rows, &pins);
                self.channels.set(Rc::new(ordered));
                return;
            }
            previous = Some(current);
        }
    }

    /// One entity update, applied to the signal it names and nowhere else.
    fn apply(&self, update: Update) {
        match update {
            Update::Conn(conn) => {
                if self.conn.get_untracked() != conn {
                    self.conn.set(conn);
                }
            }
            // One row of the list, not the list: the row's own signal carries
            // the change, so the keyed list never re-runs.
            Update::ChannelUpsert(view) => {
                self.upsert_channel(*view);
            }
            Update::ChannelRemove(id) => {
                self.visited.borrow_mut().retain(|open| *open != id);
                retain_rows(self.channels, |channel| channel.id != id);
                self.chat_rooms.remove(id);
            }
            Update::Pending(pending) => {
                if *self.pending.get_untracked() != pending {
                    self.pending.set(Rc::new(pending));
                }
            }
            // The config names the followed channels, so one that is not in it
            // any more loses its row here. A per-channel
            // preference for a channel that is no longer followed is left alone:
            // it is inert, and pruning it would lose the switches on a re-add.
            Update::Config(config) => {
                let ids: Vec<u64> = config.channels.iter().map(|channel| channel.id).collect();
                retain_rows(self.channels, |channel| {
                    !channel.followed || ids.contains(&channel.id)
                });
                self.config.set(config);
            }
            Update::PipelineUpsert(view) => {
                let recorded = view.recording || view.disk.is_some();
                let was = self
                    .pipelines
                    .get_untracked()
                    .iter()
                    .find(|row| row.with_untracked(|pipeline| pipeline.key == view.key))
                    .map(|row| {
                        row.with_untracked(|pipeline| pipeline.recording || pipeline.disk.is_some())
                    });
                upsert_row(self.pipelines, view, |pipeline| pipeline.key.clone());
                // The Recordings list filters on this, and a keyed list does not
                // watch row data: re-run it when a row joins or leaves.
                if was != Some(recorded) {
                    let rows = (*self.pipelines.get_untracked()).clone();
                    self.pipelines.set(Rc::new(rows));
                }
            }
            Update::PipelineRemove(key) => {
                retain_rows(self.pipelines, |pipeline| pipeline.key != key);
            }
            // A lane arrives as a complete row; upserting by key is the same
            // operation for the first one and for a correction.
            Update::Lane(view) => {
                upsert_row(self.lanes, view, |lane| lane.key.clone());
            }
            Update::LaneRemove(key) => {
                retain_rows(self.lanes, |lane| lane.key != key);
            }
            Update::RecordingsChanged => self.recordings_changed.update(|count| *count += 1),
            Update::StreamEvent(event) => self.on_stream_event(&event),
            Update::Log(entry) => {
                // A reconnect replays the snapshot and then the updates that
                // raced it, so the same seq can arrive twice.
                let last = |logs: &Vec<Shared<LogEntry>>| logs.last().map(|last| last.seq);
                if self.logs.with_untracked(last) >= Some(entry.seq) {
                    return;
                }
                self.logs.update(|logs| {
                    logs.push(Shared::new(entry));
                    let excess = logs.len().saturating_sub(LOG_CAP);
                    logs.drain(..excess);
                });
            }
            Update::Error(error) => self.error.set(error),
            Update::Update(update) => self.update.set(update),
            Update::Auth(auth) => {
                self.auth.set(auth);
            }
            // The configuration is the media task's, which got it from the
            // worker. The segment ring is queried on demand by the detail view.
            Update::StreamConfig { .. } => {}
            Update::Drops(drops) => {
                if let Some(drops) = &drops {
                    self.announce_drops(drops);
                }
                self.set_drops(drops);
            }
            Update::ChatRow(row) => self.apply_chat_row(*row),
            Update::ChatPin { channel, pinned } => {
                self.chat_rooms.change(channel, |room| room.pinned = pinned);
            }
            Update::ChatPrediction {
                channel,
                prediction,
            } => {
                self.chat_rooms
                    .change(channel, |room| room.prediction = prediction);
            }
            Update::ChatPoll { channel, poll } => {
                self.chat_rooms.change(channel, |room| room.poll = poll);
            }
            Update::ChatRaid { channel, raid } => {
                self.chat_rooms.change(channel, |room| room.raid = raid);
            }
            Update::ChatHypeTrain { channel, train } => {
                self.chat_rooms.change(channel, |room| room.train = train);
            }
            Update::ChatRoomState {
                channel,
                status,
                room_state,
                own_mod,
                own_vip,
                own_standing,
                own_ban,
                shared_with,
                followed,
                points_icon,
            } => {
                self.chat_rooms.change(channel, |room| {
                    room.status = status;
                    room.room_state = room_state;
                    room.own_mod = own_mod;
                    room.own_vip = own_vip;
                    room.own_standing = own_standing;
                    room.own_ban = own_ban;
                    room.shared_with = shared_with;
                    room.followed = followed;
                    room.points_icon = points_icon;
                });
            }
            Update::ChatNotice { channel, message } => {
                let mut notices = (*self.chat_notices.get_untracked()).clone();
                notices.insert(channel, message);
                self.chat_notices.set(Rc::new(notices));
            }
            // Only lists somebody looked at are kept fresh.
            Update::ChatEmotesChanged { channel } => {
                if self
                    .chat_emotes
                    .with_untracked(|lists| lists.contains_key(&channel))
                {
                    self.intents.send(Request::GetChatEmotes { channel });
                }
            }
            Update::Bits(bits) => self.bits.set(bits),
            Update::Rewards { channel, rewards } => {
                let mut all = (*self.rewards.get_untracked()).clone();
                all.insert(channel, rewards);
                self.rewards.set(Rc::new(all));
            }
            Update::ChatEchoed { nonce, message } => self.replace_sent(nonce, *message),
            Update::RewardRedeemed {
                channel,
                reward,
                result,
            } => {
                let redemption = result.map_or_else(Redemption::Refused, Redemption::Done);
                self.set_redemption(channel, reward, redemption);
            }
            Update::Identity { channel, identity } => {
                update_map(self.identities, |all| {
                    all.insert(channel, identity);
                });
            }
            Update::IdentityChanged { result, .. } => {
                self.identity_change
                    .set(result.err().map(Redemption::Refused));
            }
            Update::Follow { channel, following } => {
                update_map(self.follows, |all| {
                    all.insert(channel, following);
                });
            }
            Update::FollowChanged { channel, result } => {
                let how = result.map_or_else(Redemption::Refused, |()| Redemption::Done(None));
                self.set_follow_change(channel, how);
            }
            Update::Cheers { channel, cheers } => {
                update_map(self.cheers, |all| {
                    all.insert(channel, cheers);
                });
            }
            Update::OwnEmotes { channel, sets } => update_map(self.own_emotes, |all| {
                all.insert(channel, sets);
            }),
        }
    }

    /// Applies one event to the signals the view reads.
    pub fn apply_event(&self, event: UiEvent) {
        match event {
            UiEvent::Connected {
                state,
                daemon_version,
            } => {
                self.forget_connection();
                self.daemon_version.set(Some(daemon_version));
                self.reset(*state);
                // A new connection has nothing open.
                for id in self.visited.borrow().iter() {
                    self.intents
                        .send(Request::VisitChannel(ChannelRef::Id(*id)));
                }
            }
            UiEvent::Snapshot(state) => self.reset(*state),
            UiEvent::Update(update) => self.apply(*update),
            UiEvent::ChatUnsent {
                channel,
                nonce,
                error,
            } => self.refuse_sent(channel, nonce, &error),
            UiEvent::Picture { id, picture } => self.pictures.answer(id, picture),
            UiEvent::ChatEmotes { channel, groups } => self.chat_emotes.update(|lists| {
                lists.insert(channel, Rc::new(groups));
            }),
            UiEvent::Preview { channel, picture } => self.previews.answer(channel, picture),
            UiEvent::Visited { asked, result } => self.visit_answered(&asked, result),
            UiEvent::Started { key, started } => {
                self.started.borrow_mut().insert(key, started);
            }
            UiEvent::Recordings(recordings) => self.recordings.set(Some(Rc::new(recordings))),
            UiEvent::Saving(saving) => self.saving.set(Some(saving)),
            UiEvent::Vods { channel, result } => self.vods.answer(channel, result),
            UiEvent::VodOpened { stream_id, result } => self.vods.opened(stream_id, result),
            UiEvent::SilentParts {
                stream_id,
                from_ms,
                found,
            } => self.vods.silent_answered(stream_id, from_ms, found),
            UiEvent::UserCard {
                channel,
                login,
                result,
            } => self.user_card.answer(channel, &login, result),
            UiEvent::PastChat { stream_id, room } => {
                self.vods.chat.answer(stream_id, room.map(|room| *room));
            }
            UiEvent::ChatFound { query, result } => {
                self.search.answer(&query, result.clone());
                self.user_card
                    .said
                    .with_value(|said| said.answer(&query, result));
            }
            UiEvent::Unplayable { key, reason } => {
                self.unplayable.borrow_mut().insert(key, reason);
            }
            UiEvent::FeedSinks(sinks) => {
                *self.feed_sinks.borrow_mut() = Some(sinks);
            }
            UiEvent::PairCode { sas } => self.pair.set(PairPhase::Code(sas)),
            UiEvent::Paired {
                endpoint,
                fingerprint,
                label,
            } => self.pair_succeeded(&endpoint, &fingerprint, &label),
            UiEvent::PairFailed(message) => self.pair.set(PairPhase::Failed(message)),
        }
    }

    /// Registers a new per-stream feed channel and returns its receiver
    /// for the player starting on `key`. Each player owns its channel
    /// end-to-end (no shared receiver to consume or strand); the media
    /// task's sink routes by key from the shared registry. `None` until
    /// the worker has announced the registry (before the first connect).
    #[must_use]
    pub fn register_feed(&self, key: &StreamKey) -> Option<Feed> {
        let sinks = self.feed_sinks.borrow().clone()?;
        let (sender, feed) = crate::media::feed(FEED_CAP);
        sinks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(key.clone(), Arc::new(sender));
        Some(feed)
    }

    /// Unregisters a stopped player's stream (`register_feed`'s pair):
    /// the media task stops routing to it and drops what it had queued.
    pub fn unregister_feed(&self, key: &StreamKey) {
        if let Some(sinks) = self.feed_sinks.borrow().as_ref() {
            sinks
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .remove(key);
        }
    }

    /// Records a daemon this window just paired with.
    ///
    /// The worker has already switched to it; this is what a later start reads,
    /// so the document is written as well as updated. Nothing here can fail the
    /// pairing: a connection that could not be remembered still works until the
    /// window closes.
    fn pair_succeeded(
        &self,
        endpoint: &str,
        fingerprint: &siphon_shared::riffle::quic::Pin,
        label: &str,
    ) {
        let mut document = self.settings.get_untracked();
        document.remember_remote(endpoint, fingerprint, label);
        self.settings.set(document.clone());
        // A state a test builds has no document of its own: the assertion is
        // the signal, and no test may overwrite the person's `ui.json`.
        let written = self.app_id.map_or(Ok(()), |app_id| {
            siphon_shared::settings::save(app_id, &document)
        });
        if let Err(error) = written {
            tracing::warn!(target: "settings", "could not save settings: {error}");
        }
        self.pair.set(PairPhase::Paired(label.to_owned()));
    }
}

#[cfg(test)]
mod tests {
    use siphon_shared::riffle::ChatColor;
    use siphon_shared::riffle::ChatMessageView;
    use siphon_shared::riffle::ChatRoomSnapshot;
    use siphon_shared::riffle::ChatRoomView;
    use siphon_shared::riffle::ChatRowId;
    use siphon_shared::riffle::DropGoal;
    use siphon_shared::riffle::LaneState;
    use siphon_shared::riffle::MessageId;
    use zgui::reactive::Mounted;
    use zgui::reactive::install;

    use super::*;
    use crate::chat_rooms::empty_chat_room;

    /// Runs one test inside a reactive scope, as the window does.
    fn mounted(test: impl FnOnce()) {
        install().ok();
        let scope = Mounted::new();
        scope.with(test);
        scope.unmount();
    }

    /// A window state over a fresh, unsaved settings document.
    fn state() -> UiState {
        let (intents, _intent_rx, _wake) = intent_channel();
        UiState::new(
            RwSignal::new_local(ClientSettings::default()),
            Rc::new(Library::empty()),
            intents,
        )
    }

    #[test]
    fn silent_parts_are_looked_for_from_where_the_vod_plays() {
        mounted(|| {
            let state = state();
            let vods = &state.vods;
            let stream_id = NonZeroU64::new(7).expect("not zero");
            let part = |start_ms, end_ms| SilentPart { start_ms, end_ms };
            let answer = |stream_id, from_ms, parts: &[SilentPart], looked_to_ms| {
                let parts = parts.to_vec();
                let found = SilentParts {
                    parts,
                    looked_to_ms,
                };
                vods.silent_answered(stream_id, from_ms, found);
            };
            let next = |at_ms| {
                let next = vods
                    .silent
                    .get_untracked()
                    .expect("a VOD plays")
                    .next(at_ms);
                vods.silent_from.set(next.map(|next| next.start_ms));
                next
            };
            vods.silent.set(Some(Silent {
                channel: 1,
                stream_id,
                end_ms: 100,
                parts: Vec::new(),
                looked: Vec::new(),
            }));

            // In the middle of a chunk.
            assert_eq!(next(45), Some(part(45, 100)));
            answer(stream_id, 45, &[part(40, 60)], 60);
            // Somebody went on to 80, and then back.
            assert_eq!(next(80), Some(part(80, 100)));
            answer(stream_id, 80, &[part(90, 100)], 100);
            assert_eq!(next(20), Some(part(20, 45)));
            answer(stream_id, 20, &[part(30, 50)], 45);
            assert_eq!(next(50), Some(part(60, 80)));
            // Late, or about another VOD.
            answer(stream_id, 20, &[part(0, 5)], 45);
            answer(NonZeroU64::MIN, 60, &[part(0, 5)], 80);
            answer(stream_id, 60, &[], 80);
            // What was skipped comes last.
            assert_eq!(next(50), Some(part(0, 20)));
            answer(stream_id, 0, &[part(0, 10)], 20);
            assert_eq!(next(50), None);

            let parts = vods.silent.get_untracked().expect("a VOD plays").parts;
            assert_eq!(parts, [part(0, 10), part(30, 60), part(90, 100)]);
        });
    }

    fn lane(channel: u64, position_ms: u64) -> LaneView {
        LaneView {
            key: StreamKey::new(channel, None),
            state: LaneState::Attached,
            position_ms,
            dropped_video: 0,
            lowered: None,
            slow: false,
        }
    }

    fn view(id: u64, viewers: u32) -> ChannelView {
        ChannelView {
            id,
            followed: true,
            login: format!("channel{id}"),
            display_name: format!("Channel {id}"),
            chat_color: ChatColor::Twitch(0x00ff_ffff),
            avatar: None,
            live: true,
            title: Some("a title".to_owned()),
            game: None,
            viewers: Some(viewers),
            collaboration_viewers: None,
            stream_start_ms: None,
            last_live_ms: None,
            stream_id: None,
            error: None,
            missing: false,
            record: false,
            points: None,
        }
    }

    /// A keyed list watches its key list and nothing else, so an upsert has to
    /// reach the row through the row's own signal. Replacing the vector would
    /// leave the row drawing the value it was built with, forever.
    #[test]
    fn an_upsert_reaches_the_row_without_rebuilding_the_list() {
        mounted(|| {
            let state = state();
            state.reset(Snapshot {
                channels: vec![view(1, 10)],
                ..Snapshot::default()
            });

            let rows = state.channels.get_untracked();
            let row = rows[0];
            state.apply(Update::ChannelUpsert(Box::new(view(1, 99))));

            assert!(
                Rc::ptr_eq(&rows, &state.channels.get_untracked()),
                "one row's data must not rebuild the list"
            );
            assert_eq!(row.get_untracked().viewers, Some(99));
        });
    }

    /// A reconnect ends with a whole snapshot; the rows it names already exist,
    /// and a fresh signal behind the same key would keep drawing the old value.
    #[test]
    fn a_snapshot_reuses_the_rows_it_already_has() {
        mounted(|| {
            let state = state();
            state.reset(Snapshot {
                channels: vec![view(1, 10)],
                ..Snapshot::default()
            });
            let row = state.channels.get_untracked()[0];

            state.reset(Snapshot {
                channels: vec![view(1, 20), view(2, 30)],
                ..Snapshot::default()
            });

            assert_eq!(row.get_untracked().viewers, Some(20));
            let rows = state.channels.get_untracked();
            assert_eq!(rows.len(), 2);
            assert_eq!(rows[0].get_untracked().id, 1);
        });
    }

    #[test]
    fn removing_a_channel_drops_its_row() {
        mounted(|| {
            let state = state();
            state.reset(Snapshot {
                channels: vec![view(1, 10), view(2, 20)],
                ..Snapshot::default()
            });
            state.apply(Update::ChannelRemove(1));
            let rows = state.channels.get_untracked();
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0].get_untracked().id, 2);
        });
    }

    #[test]
    fn a_visited_channel_opens_closes_and_opens_again_after_a_reconnect() {
        mounted(|| {
            let (intents, sent, _wake) = intent_channel();
            let state = UiState::new(
                RwSignal::new_local(ClientSettings::default()),
                Rc::new(Library::empty()),
                intents,
            );
            let next = || match sent.try_recv() {
                Ok(Some(Intent::Rpc(request))) => Some(request),
                _ => None,
            };
            let visited = |id: u64| {
                Box::new(ChannelView {
                    followed: false,
                    ..view(id, 1)
                })
            };
            let asked = ChannelRef::Login("channel2".to_owned());

            state.visit(asked.clone());
            assert!(matches!(next(), Some(Request::VisitChannel(_))));
            state.apply_event(UiEvent::Visited {
                asked: asked.clone(),
                result: Ok(visited(2)),
            });
            assert_eq!(state.opening.get_untracked(), Some(Opening::Found(2)));
            state.visit_opened(2);
            state.opening.set(None);
            assert_eq!(state.open_already(&asked), Some(2));
            assert!(followed_rows(state.channels).is_empty(), "not in the lists");

            // A config that does not name it leaves its row alone.
            state.apply(Update::Config(Config::default()));
            assert_eq!(state.channels.get_untracked().len(), 1);

            state.apply_event(UiEvent::Connected {
                state: Box::default(),
                daemon_version: String::new(),
            });
            assert!(matches!(
                next(),
                Some(Request::VisitChannel(ChannelRef::Id(2)))
            ));

            state.leave_visits(|_| false);
            assert!(matches!(next(), Some(Request::LeaveChannel(2))));

            // An answer nobody waits for any more is closed at once.
            state.apply_event(UiEvent::Visited {
                asked,
                result: Ok(visited(2)),
            });
            assert!(matches!(next(), Some(Request::LeaveChannel(2))));
        });
    }

    #[test]
    fn following_an_open_channel_puts_it_in_the_lists() {
        mounted(|| {
            let state = state();
            let open = ChannelView {
                followed: false,
                ..view(1, 1)
            };
            state.apply(Update::ChannelUpsert(Box::new(open)));
            let before = state.channels.get_untracked();
            state.apply(Update::ChannelUpsert(Box::new(view(1, 1))));
            assert!(
                !Rc::ptr_eq(&before, &state.channels.get_untracked()),
                "the lists that filter on it run again"
            );
            assert_eq!(followed_rows(state.channels).len(), 1);
        });
    }

    /// A pin outranks liveness, liveness outranks recency, and within the
    /// offline group the most recently live comes first.
    #[test]
    fn the_list_orders_pinned_then_live_then_most_recent() {
        mounted(|| {
            let row = |id: u64, live: bool, last: Option<i64>| {
                let mut channel = view(id, 1);
                channel.live = live;
                channel.last_live_ms = last;
                RwSignal::new_local(channel)
            };
            let rows = vec![
                row(1, false, Some(10)),
                row(2, true, None),
                row(3, false, Some(30)),
                row(4, true, None),
                row(5, false, Some(20)),
            ];
            let ordered = order_channels(&rows, &[5]);
            let ids: Vec<u64> = ordered.iter().map(|row| row.get_untracked().id).collect();
            assert_eq!(ids, vec![5, 2, 4, 3, 1]);
        });
    }

    /// A lane arrives whole and is keyed by its `StreamKey`: an update reaches
    /// the row, and a removal drops it.
    #[test]
    fn lane_updates_reach_the_row_and_a_removal_drops_it() {
        mounted(|| {
            let state = state();
            state.reset(Snapshot {
                lanes: vec![lane(1, 1_000)],
                ..Snapshot::default()
            });
            let row = state.lanes.get_untracked()[0];
            state.apply(Update::Lane(lane(2, 2_000)));
            assert_eq!(state.lanes.get_untracked().len(), 2);

            state.apply(Update::Lane(lane(1, 3_000)));
            assert_eq!(row.get_untracked().position_ms, 3_000);

            state.apply(Update::LaneRemove(StreamKey::new(1, None)));
            let rows = state.lanes.get_untracked();
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0].get_untracked().key.channel, 2);
        });
    }

    /// A preview is asked for once while it is fresh, and one that was not there
    /// leaves the last picture up.
    #[test]
    fn a_preview_is_asked_for_once_until_it_is_old() {
        mounted(|| {
            let (intents, intent_rx, _wake) = intent_channel();
            let previews = Previews::new();
            let asked = || intent_rx.try_recv().unwrap().is_some();
            previews.refresh(&[7], &intents);
            assert!(asked());
            previews.answer(7, Some(vec![1]));
            let shown = previews.source(7);
            assert!(shown.is_some());
            previews.refresh(&[7], &intents);
            assert!(!asked());

            previews.due.borrow_mut().insert(7, Instant::now());
            previews.refresh(&[7], &intents);
            assert!(asked());
            previews.answer(7, None);
            assert_eq!(previews.source(7), shown);
            previews.refresh(&[7], &intents);
            assert!(!asked());
        });
    }

    #[test]
    fn a_drop_is_news_when_finished_refused_or_claimed() {
        mounted(|| {
            let state = state();
            let hat = |progress, now| DropView {
                id: 1,
                name: "Hat".to_owned(),
                campaign: "Winter".to_owned(),
                game: None,
                picture: None,
                progress,
                goal: DropGoal::Minutes(60),
                state: now,
                ends_at_ms: None,
                link_url: None,
            };
            let notices = || state.notices.with_untracked(|notices| notices.len());
            let send = |drop| state.apply(Update::Drops(Some(vec![drop])));

            send(hat(60, DropState::Claimable));
            assert_eq!(notices(), 0, "it was already waiting");
            send(hat(12, DropState::InProgress));
            send(hat(60, DropState::Claimable));
            assert_eq!(notices(), 1);
            for _ in 0..2 {
                send(hat(60, DropState::Claiming));
                send(hat(60, DropState::Refused("no".to_owned())));
                assert_eq!(notices(), 2, "the same refusal is told once");
            }
            send(hat(60, DropState::Claiming));
            state.apply(Update::Drops(Some(Vec::new())));
            assert_eq!(notices(), 3);

            send(hat(60, DropState::Claiming));
            state.apply(Update::Drops(None));
            assert_eq!(notices(), 3, "signing out claims nothing");
        });
    }

    fn chat_msg(id: &str, text: &str, channel: u64) -> ChatMessageView {
        ChatMessageView {
            channel,
            id: MessageId::from_twitch(id),
            sender: ChatUserView {
                seven_tv: None,
                id: NonZeroU64::new(1),
                login: "alice".to_owned(),
                display_name: "Alice".to_owned(),
                color: None,
                badges: Vec::new(),
                blocked: false,
            },
            sent_at_ms: 0,
            kind: ChatKind::Normal,
            text: text.to_owned(),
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

    fn room_row(state: &UiState, channel: u64) -> ChatRoomView {
        let room = state.chat_rooms.get_untracked(channel).expect("a room");
        room.view.get_untracked()
    }

    fn rows(state: &UiState, channel: u64) -> Vec<Shared<ChatRow>> {
        let room = state.chat_rooms.get_untracked(channel).expect("a room");
        room.rows.get_untracked()
    }

    /// A sent message is there before the daemon answers, and its copy and a
    /// refusal change that same row.
    #[test]
    fn a_sent_message_shows_at_once() {
        mounted(|| {
            let state = state();
            state.auth.update(|auth| {
                auth.account = Some(siphon_shared::riffle::Account {
                    login: "alice".to_owned(),
                    user_id: 1,
                    avatar: None,
                });
            });
            let mut parent = chat_msg("parent", "a question", 7);
            parent.sent_at_ms = i64::MAX;
            state.apply(Update::ChatRow(Box::new(ChatRow::Message(parent.clone()))));
            let reply = SendAs::Chat {
                reply_to: Some(parent.id.clone()),
            };
            state.show_sent(7, 5, "/me waves", &reply);
            state.show_sent(7, 6, "/pin this", &SendAs::Chat { reply_to: None });
            let shown = rows(&state, 7);
            assert_eq!(shown.len(), 2);
            let sent = shown[1].message().expect("under the newest").clone();
            assert_eq!(sent.id, MessageId::Local(5));
            assert_eq!((&sent.kind, &*sent.text), (&ChatKind::Action, "waves"));
            assert_eq!(sent.sender.display_name, "Alice");
            assert_eq!(sent.reply.expect("a reply").root(), &parent.id);

            let mut copy = chat_msg("x", "waves", 7);
            copy.id = MessageId::Local(5);
            state.apply(Update::ChatRow(Box::new(ChatRow::Message(copy))));
            assert_eq!(rows(&state, 7).len(), 2);

            state.apply_event(UiEvent::ChatUnsent {
                channel: 7,
                nonce: 5,
                error: RpcError::BadRequest("no".to_owned()),
            });
            let rows = rows(&state, 7);
            let refused = rows.iter().filter_map(|row| row.message());
            assert_eq!(
                refused.map(|msg| msg.delivery).collect::<Vec<_>>(),
                [Delivery::Sent, Delivery::Refused]
            );
            assert!(state.chat_notices.get_untracked().contains_key(&7));
        });
    }

    /// Twitch's copy has another id, but it is the same row.
    #[test]
    fn an_echo_takes_the_place_of_the_sent_message() {
        mounted(|| {
            let state = state();
            let mut sent = chat_msg("x", "hello", 7);
            sent.id = MessageId::Local(5);
            let after = chat_msg("after", "hi", 7);
            for message in [sent, after.clone()] {
                state.apply(Update::ChatRow(Box::new(ChatRow::Message(message))));
            }
            let echo = chat_msg("echo", "hello", 7);
            for nonce in [5, 6] {
                state.apply(Update::ChatEchoed {
                    nonce,
                    message: Box::new(echo.clone()),
                });
            }
            let ids: Vec<_> = rows(&state, 7).iter().map(|row| row.id()).collect();
            assert_eq!(
                ids,
                [ChatRowId::Message(echo.id), ChatRowId::Message(after.id)]
            );
        });
    }

    /// Chat messages upsert by id (an enrich or a deletion replaces in
    /// place), never duplicating the row.
    #[test]
    fn chat_messages_upsert_dedupe_and_tombstone() {
        mounted(|| {
            let state = state();
            state.apply(Update::ChatRow(Box::new(ChatRow::Message(chat_msg(
                "m1", "hello", 7,
            )))));
            state.apply(Update::ChatRow(Box::new(ChatRow::Message(chat_msg(
                "m2", "world", 7,
            )))));
            let mut edited = chat_msg("m1", "hello!", 7);
            edited.segments = vec![ChatSegment::Text("hello!".to_owned())];
            state.apply(Update::ChatRow(Box::new(ChatRow::Message(edited))));
            let before = rows(&state, 7);
            assert_eq!(before.len(), 2);
            assert_eq!(before[0].message().expect("a message").text, "hello!");

            let mut deleted = chat_msg("m2", "world", 7);
            deleted.deleted = true;
            state.apply(Update::ChatRow(Box::new(ChatRow::Message(deleted))));
            let after = rows(&state, 7);
            assert_eq!(after.len(), 2);
            assert!(after[1].message().expect("a message").deleted);
            assert!(after[0] == before[0], "the other row was made again");
            assert!(after[1] != before[1], "a changed row is a new one");
        });
    }

    /// The pin card replaces and clears whole, and a snapshot's ring
    /// replaces whatever the live row had accumulated.
    #[test]
    fn chat_pin_replaces_and_snapshot_resets_the_ring() {
        mounted(|| {
            let state = state();
            let pinned = siphon_shared::riffle::PinnedChatView {
                message: chat_msg("m1", "pinned", 7),
                pinned_by_display_name: "Mod".to_owned(),
                ends_at_ms: None,
            };
            state.apply(Update::ChatPin {
                channel: 7,
                pinned: Some(pinned),
            });
            assert!(room_row(&state, 7).pinned.is_some());
            state.apply(Update::ChatPin {
                channel: 7,
                pinned: None,
            });
            assert!(room_row(&state, 7).pinned.is_none());

            state.apply(Update::ChatRow(Box::new(ChatRow::Message(chat_msg(
                "live", "x", 7,
            )))));
            state.reset(Snapshot {
                chat_rooms: vec![ChatRoomSnapshot {
                    view: empty_chat_room(7),
                    recent: vec![ChatRow::Message(chat_msg("snap", "from snapshot", 7))],
                }],
                ..Snapshot::default()
            });
            let rows = rows(&state, 7);
            assert_eq!(rows.len(), 1);
            assert_eq!(
                rows[0].id(),
                ChatRowId::Message(MessageId::from_twitch("snap"))
            );
        });
    }

    /// A state that would write the settings document, with the write taken
    /// out: a test asserts the signal and must not touch the person's file.
    fn unpersisted() -> UiState {
        UiState {
            app_id: None,
            ..state()
        }
    }

    /// The worker connects where the document says. A local document is this
    /// machine's pipe; a remembered daemon is its address and the key it must
    /// present, not the pipe.
    #[test]
    fn the_worker_follows_the_active_connection() {
        let app_id = crate::service::APP_ID;
        let local = ClientSettings::default();
        assert_eq!(
            Target::of(local.active(), app_id),
            Target::Local(siphon_shared::riffle::admin_endpoint(app_id))
        );

        let mut document = ClientSettings::default();
        let pin = siphon_shared::riffle::quic::Pin::parse(&"ab".repeat(32)).expect("pin");
        document.remember_remote("home.example.net:7418", &pin, "media box");
        assert_eq!(
            Target::of(document.active(), app_id),
            Target::Remote {
                endpoint: "home.example.net:7418".to_owned(),
                pin,
            }
        );

        // And back: the local connection is still a row, and choosing it again
        // is what a window that never paired starts with.
        document.active_connection = *Connection::default().id();
        assert_eq!(
            Target::of(document.active(), app_id),
            Target::Local(siphon_shared::riffle::admin_endpoint(app_id))
        );
    }

    /// A successful pairing is written into the client document, and the daemon
    /// becomes the connection the next start connects to.
    #[test]
    fn a_paired_daemon_is_remembered_and_active() {
        mounted(|| {
            let state = unpersisted();
            assert!(state.settings.get_untracked().active().is_local());

            let pin = siphon_shared::riffle::quic::Pin::parse(&"cd".repeat(32)).expect("pin");
            state.apply_event(UiEvent::Paired {
                endpoint: "10.0.0.2:7418".to_owned(),
                fingerprint: pin,
                label: "attic".to_owned(),
            });

            let document = state.settings.get_untracked();
            assert_eq!(document.connections.len(), 2, "local plus the daemon");
            assert_eq!(document.active_connection, *document.active().id());
            assert!(matches!(
                document.active(),
                Connection::Remote { endpoint, fingerprint, label, .. }
                    if endpoint == "10.0.0.2:7418"
                        && *fingerprint == pin
                        && label == "attic"
            ));
            assert_eq!(
                state.pair.get_untracked(),
                PairPhase::Paired("attic".to_owned())
            );
        });
    }

    /// The two events the panel turns on are the worker's, and a failure has to
    /// leave the button usable again.
    #[test]
    fn the_pairing_events_drive_the_panel() {
        mounted(|| {
            let state = unpersisted();
            state.apply_event(UiEvent::PairCode {
                sas: siphon_shared::riffle::quic::Sas::parse("7K4Q-2M").expect("code"),
            });
            assert_eq!(
                state.pair.get_untracked(),
                PairPhase::Code(siphon_shared::riffle::quic::Sas::parse("7K4Q-2M").expect("code"))
            );
            assert!(!state.pair.get_untracked().busy());

            state.apply_event(UiEvent::PairFailed("wrong code".to_owned()));
            assert_eq!(
                state.pair.get_untracked(),
                PairPhase::Failed("wrong code".to_owned())
            );
        });
    }

    /// Players keep their feeds through a resync and lose them with the
    /// connection.
    #[test]
    fn only_a_new_connection_drops_the_feeds() {
        mounted(|| {
            let state = state();
            state.apply_event(UiEvent::FeedSinks(Arc::default()));
            let feed = state
                .register_feed(&StreamKey::new(1, None))
                .expect("a feed");
            state.apply_event(UiEvent::Snapshot(Box::default()));
            assert!(!feed.messages.is_disconnected());
            state.apply_event(UiEvent::Connected {
                state: Box::default(),
                daemon_version: String::new(),
            });
            assert!(feed.messages.is_disconnected());
        });
    }

    /// A worker with no window behind it, and both ends of its queues.
    fn worker() -> (Worker, IntentSender, kanal::Receiver<UiEvent>) {
        let (sender, intents, wake) = intent_channel();
        let (events, event_rx) = kanal::bounded(EVENT_QUEUE_CAP);
        let worker = Worker {
            intents,
            wake,
            events,
            notify: None,
            feed_sinks: Arc::default(),
            provisional: Rc::default(),
        };
        (worker, sender, event_rx)
    }

    /// With no connection, a pairing step is answered and a message is refused,
    /// not kept for whichever daemon comes next.
    #[test]
    fn nothing_waits_for_a_connection_that_is_gone() {
        let (worker, intents, events) = worker();
        intents.send(Request::ChatSend {
            channel: 7,
            nonce: 5,
            text: "hello".to_owned(),
            how: SendAs::Chat { reply_to: None },
        });
        intents.pair_confirm(siphon_shared::riffle::quic::Sas::parse("7K4Q-2M").expect("code"));
        compio::runtime::Runtime::new()
            .expect("runtime")
            .block_on(async {
                let offline = worker.while_offline(compio::time::sleep(Duration::from_millis(50)));
                assert!(offline.await.is_ok(), "still the same daemon");
            });
        assert!(worker.intents.is_empty());
        assert!(matches!(
            events.try_recv(),
            Ok(Some(UiEvent::ChatUnsent {
                channel: 7,
                nonce: 5,
                ..
            }))
        ));
        assert!(matches!(
            events.try_recv(),
            Ok(Some(UiEvent::PairFailed(_)))
        ));
    }
}
