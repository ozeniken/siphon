//! The Siphon backend: configuration, GQL, Hermes, the stream registry and the
//! admin connections.
//!
//! Everything that owns state runs in this one loop: admin connections, the
//! registry and the snapshot projection. Spawned components (schedulers, disk,
//! downloaders) publish through the [`Bus`], which the loop drains into every
//! connection. A snapshot is therefore a plain `&self` function, not a request.

use std::collections::BTreeMap;
use std::collections::HashMap;
use std::collections::HashSet;
use std::collections::VecDeque;
use std::future::Future;
use std::io;
use std::num::NonZeroU64;
use std::path::PathBuf;
use std::rc::Rc;
use std::time::Duration;
use std::time::Instant;

use futures_util::FutureExt as _;
use futures_util::StreamExt as _;
use futures_util::stream::FuturesUnordered;
use siphon_shared::riffle::AuthView;
use siphon_shared::riffle::ChannelRef;
use siphon_shared::riffle::ChannelRules;
use siphon_shared::riffle::ChannelView;
use siphon_shared::riffle::ChatRoomView;
use siphon_shared::riffle::Config;
use siphon_shared::riffle::ConnHealth;
use siphon_shared::riffle::EmoteSetView;
use siphon_shared::riffle::LogLevel;
use siphon_shared::riffle::LogSource;
use siphon_shared::riffle::LoginPhase;
use siphon_shared::riffle::MAX_AVATAR;
use siphon_shared::riffle::Origin;
use siphon_shared::riffle::PlaybackPosition;
use siphon_shared::riffle::Presence;
use siphon_shared::riffle::Request;
use siphon_shared::riffle::Response;
use siphon_shared::riffle::RewardId;
use siphon_shared::riffle::RpcError;
use siphon_shared::riffle::ServerMessage;
use siphon_shared::riffle::Snapshot;
use siphon_shared::riffle::StreamEvent;
use siphon_shared::riffle::StreamEventKind;
use siphon_shared::riffle::StreamKey;
use siphon_shared::riffle::StreamPlayback;
use siphon_shared::riffle::StreamStarted;
use siphon_shared::riffle::Update;
use siphon_shared::riffle::quic;
use siphon_shared::riffle::quic::PairingWindow;
use siphon_shared::riffle::quic::Peers;
use siphon_shared::riffle::quic::SharedTrust;
use siphon_shared::riffle::quic::Trust;
use siphon_shared::store::StoreError;
use tracing::info;
use tracing::warn;

use crate::adapt::Action;
use crate::adapt::refit;
use crate::bus::Bus;
use crate::chat::outbox::Paid;
use crate::chat::outbox::Unsent;
use crate::cheers::CheerList;
use crate::disk::library;
use crate::gql;
use crate::gql::Baseline;
use crate::gql::ChannelDetail;
use crate::hermes::BaselineOutcome;
use crate::hermes::SubState;
use crate::hermes::Topic;
use crate::http::Client;
use crate::http::ws::WsStream;
use crate::identity::Identity;
use crate::lane::Lanes;
use crate::lane::Start;
use crate::login::CredentialChange;
use crate::media::lane::MediaSender;
use crate::media::past::Past;
use crate::query::Auth;
use crate::query::GqlError;
use crate::registry::Job;
use crate::registry::LanePlace;
use crate::registry::Registry;
use crate::registry::Resolved;
use crate::registry::StreamRuntime;
use crate::riffle;
use crate::riffle::LaneRequest;
use crate::riffle::LaneWork;
use crate::storage::blocking;
use crate::time::now_ms;
use crate::update;
use crate::utils::Few as _;
use crate::utils::Generation;
use crate::utils::NanoId;
use crate::vods;
use crate::vods::Vods;

/// One Hermes socket read outcome, tagged with the socket it came from so
/// the make-before-break overlap can keep both serviced until the swap.
enum SocketRead {
    /// The current socket produced a text frame, closed cleanly, or failed.
    Active(Result<Option<String>, crate::http::Error>),
    /// The pending replacement (by epoch) did one of the same.
    Pending(Generation, Result<Option<String>, crate::http::Error>),
}

/// One thing the daemon loop wakes for.
enum Event {
    /// One admin connection produced input or finished a write.
    Conn(riffle::ConnEvent),
    /// Hermes produced a text frame, closed cleanly, or failed the read.
    Socket(SocketRead),
    /// The chat (IRC) socket produced a frame, closed, or failed the read.
    Chat(Result<Option<String>, crate::http::Error>),
    /// The 7TV `EventAPI` socket produced a frame, closed, or failed the read.
    ChatEvents(Result<Option<String>, crate::http::Error>),
    /// The BTTV live-updates socket did the same.
    ChatBttv(Result<Option<String>, crate::http::Error>),
    /// A background job finished.
    Job(Option<Box<JobDone>>),
    /// Something published on the bus.
    Bus,
    /// A pipe connection's media sender queued a frame: there is something to
    /// write.
    Media,
    /// The nearest deadline came due.
    Deadline,
}

/// A loop operation: connection I/O, jobs and the bus wake live in one set.
type Op = futures_util::future::LocalBoxFuture<'static, Event>;

fn accept_op(queue: &kanal::AsyncReceiver<riffle::AdminStream>) -> Op {
    let queue = queue.clone();
    Box::pin(async move { Event::Conn(riffle::accept(&queue).await) })
}

/// The next finished job. It lives in the op set rather than in the loop's
/// select: kanal hands a value straight to a waiting receive, so dropping that
/// receive because another branch won the pass would drop the job with it.
fn job_op(jobs: &kanal::AsyncReceiver<Box<JobDone>>) -> Op {
    let jobs = jobs.clone();
    Box::pin(async move { Event::Job(jobs.recv().await.ok()) })
}

fn read_op(conn: usize, (reader, buf): (riffle::AdminReader, Vec<u8>)) -> Op {
    Box::pin(async move { Event::Conn(riffle::read(conn, reader, buf).await) })
}

fn write_op(conn: usize, writer: riffle::AdminWriter, buf: Vec<u8>) -> Op {
    Box::pin(async move { Event::Conn(riffle::write(conn, writer, buf).await) })
}

/// The next text frame of one socket, or never when there is no socket.
async fn next_or_pending(
    socket: Option<&mut WsStream>,
) -> Result<Option<String>, crate::http::Error> {
    match socket {
        Some(socket) => socket.next_text().await,
        None => std::future::pending().await,
    }
}

fn bus_op(bus: Rc<Bus>) -> Op {
    Box::pin(async move {
        bus.wait().await;
        Event::Bus
    })
}

/// The open admin connections, by an id that is never used twice: an operation
/// of a closed connection can still be in flight, and its result must not land
/// on a connection that came later.
type Conns = BTreeMap<usize, riffle::Conn>;

/// Whether an accepted connection may still be served, and the record of when
/// its key was last seen.
///
/// The listener checked the key at the handshake, but the client decides how
/// long after that it opens its stream, and the key may be revoked by then.
async fn still_trusted(trust: &Trust, peer: &quic::Pin) -> bool {
    let mut peers = match Peers::load_async(trust.peers()).await {
        Ok(peers) => peers,
        Err(error) => {
            warn!(target: "rpc", %error, "quic: refusing a client, peers.json is unreadable");
            return false;
        }
    };
    if !peers.allows(peer) {
        return false;
    }
    if let Err(error) = peers.touch_async(peer).await {
        warn!(target: "rpc", %error, "quic: could not record when a peer last connected");
    }
    true
}

/// Writes a client's key to `peers.json` if an operator approved its code, and
/// closes the pairing window. See [`App::confirm_pairing`].
async fn pair(
    trust: &Trust,
    shared: &SharedTrust,
    sas: &quic::Sas,
    spki: &quic::Pin,
    name: &str,
) -> bool {
    let Some(pairing) = PairingWindow::read_async(trust.pairing()).await else {
        warn!(target: "rpc", "quic: no pairing window is open");
        return false;
    };
    if !pairing.is_open() {
        warn!(target: "rpc", "quic: the pairing window has expired");
        return false;
    }
    if !pairing.approved(sas, spki) {
        warn!(target: "rpc", "quic: the pairing code was not approved by an operator");
        return false;
    }
    let mut peers = match Peers::load_async(trust.peers()).await {
        Ok(peers) => peers,
        Err(error) => {
            warn!(target: "rpc", %error, "quic: could not read peers.json to pair a client");
            return false;
        }
    };
    if let Err(error) = peers.add_async(name, spki).await {
        warn!(target: "rpc", %error, "quic: could not write peers.json");
        return false;
    }
    info!(target: "rpc", %name, %spki, "quic: paired a new client");
    // The window has done its job: nothing else may be admitted with an unknown
    // key.
    if let Err(error) = PairingWindow::close_async(trust.pairing()).await {
        warn!(target: "rpc", %error, "quic: could not close the pairing window");
    }
    // Publish both changes now rather than at the next refresh: the new key is
    // allowed from here on, and the closed window must stop admitting unknown
    // ones immediately.
    if let Err(error) = trust.refresh(shared).await {
        warn!(target: "rpc", %error, "quic: could not refresh the trust snapshot");
    }
    true
}

/// Everything the app needs at startup.
pub struct AppInit {
    pub config: Config,
    pub private: crate::config::Private,
    pub config_path: PathBuf,
    /// Where the broadcasts that were seen are kept. `None` keeps none.
    pub broadcasts_path: Option<PathBuf>,
    /// The database chat is saved in. `None` saves none, whatever the config
    /// says.
    pub chat_history_path: Option<PathBuf>,
    pub client: Rc<Client>,
    pub registry: Registry,
    pub bus: Rc<Bus>,
    /// Accepted admin connections, from the listener task.
    pub accept: kanal::AsyncReceiver<riffle::AdminStream>,
    /// Finished background jobs.
    pub jobs: kanal::AsyncReceiver<Box<JobDone>>,
    pub jobs_tx: kanal::Sender<Box<JobDone>>,
    pub client_id: Option<String>,
    /// Where a pairing window and the client allowlist live. `None` when the
    /// daemon has no QUIC listener, so no pairing can be in progress.
    pub trust: Option<Trust>,
    /// The snapshot the QUIC verifier consults. The tick re-reads the files
    /// above into it; without a QUIC listener it is an empty snapshot nobody
    /// reads.
    pub trust_shared: SharedTrust,
}

/// One message for the loop's queue.
pub enum JobDone {
    AddResolved(String, Box<Result<gql::FetchedChannel, GqlError>>),
    /// The channel a [`Request::VisitChannel`] named.
    VisitFound {
        conn: usize,
        request: u64,
        channel: ChannelRef,
        result: Box<Result<gql::FetchedChannel, GqlError>>,
    },
    /// The channel a [`Request::AddChannel`] named.
    ChannelFound(u64, Result<gql::FetchedChannels, GqlError>),
    LiveRefreshed(u64, Result<gql::FetchedChannels, GqlError>),
    /// A login turned out to be out of date: the channel as it is now.
    Renamed(Box<ChannelDetail>),
    /// A delayed re-ask for a broadcast `stream-up` announced but GQL had
    /// not caught up with yet; the generation is the scheduling token.
    LiveRefreshRetry(u64, Generation),
    /// A device-code request finished (the login flow's first step).
    LoginDeviceFinished(Generation, Result<crate::auth::DeviceCodeGrant, String>),
    /// A poll timer woke; the handler polls once if still current.
    LoginPollDue(Generation),
    /// One device-token poll answered.
    LoginPollFinished(
        Generation,
        Result<crate::auth::TokenGrant, crate::auth::LoginPollError>,
    ),
    /// The enrollment exchange (validate + avatar) finished.
    LoginExchangeFinished(Generation, Result<crate::login::Enrollment, String>),
    /// A TV refresh-token exchange finished.
    TvRefreshed(
        Generation,
        Result<crate::auth::TokenGrant, crate::auth::TokenError>,
    ),
    /// The startup validation of the stored TV access token finished:
    /// the token it validated and the account it reports, or the failure.
    TvAccessValidated(
        Generation,
        String,
        Result<crate::auth::Validation, crate::auth::TokenError>,
    ),
    /// The startup account-avatar backfill finished: the user id it was
    /// for and the picture's content id, if one resolved.
    AccountAvatarResolved(u64, Option<u128>),
    /// A streak-list read finished.
    StreaksFetched(Generation, Result<crate::watchpoints::StreaksData, String>),
    /// A points-context catch-up for one channel finished.
    PointsContextFetched(
        Generation,
        u64,
        Result<crate::watchpoints::PointsContext, String>,
    ),
    /// A bonus claim finished; the id rides along for the claimed set.
    ClaimFinished(
        Generation,
        u64,
        String,
        Result<crate::watchpoints::ClaimOutcome, String>,
    ),
    /// The account's drops were read.
    DropsRead(Generation, Result<Vec<crate::drops::AccountDrop>, String>),
    /// A drop's picture finished caching: its URL and content id, if it worked.
    DropPictureCached(String, Option<u128>),
    /// A claim of one drop finished.
    DropClaimed(Generation, u128, Result<(), String>),
    /// The account's Bits were read.
    BitsRead(Generation, Result<Option<u64>, String>),
    /// One channel's rewards were read.
    RewardsRead(Generation, u64, Result<crate::rewards::RewardsRead, String>),
    /// Twitch answered to a redemption, or did not.
    RewardRedeemed(
        Generation,
        u64,
        RewardId,
        u128,
        Result<crate::rewards::Redeemed, String>,
    ),
    /// How the account looks in one channel was read.
    IdentityRead(Generation, u64, Result<Identity, String>),
    /// Twitch answered to a change of how the account looks, and to the read
    /// after it.
    IdentityChanged(
        Generation,
        u64,
        Result<(), String>,
        Result<Identity, String>,
    ),
    /// Whether the account follows a channel was read, as things were at the
    /// second generation.
    FollowRead(Generation, Generation, u64, Result<Option<bool>, String>),
    /// Twitch answered to a follow (`true`) or an unfollow, or did not.
    FollowChanged(Generation, u64, bool, Result<(), String>),
    /// One channel's cheermotes were read.
    CheersRead(Generation, u64, Result<CheerList, String>),
    /// Twitch answered to a chat message (its channel and nonce) that was paid
    /// for, with this reward or as a cheer.
    MessagePaid(
        Generation,
        u64,
        u128,
        Option<RewardId>,
        Result<Paid, Unsent>,
    ),
    /// The emotes the account can use in one channel were read.
    OwnEmotesRead(Generation, u64, Result<Vec<EmoteSetView>, String>),
    OwnEmotesReread(Generation, u64, Result<Vec<EmoteSetView>, String>),
    BlocksRead(Generation, Result<HashSet<NonZeroU64>, String>),
    /// The list of blocked people is due to be asked for again.
    BlocksDue(Generation),
    /// The chat of a past broadcast was read: what Siphon saved of it, and what
    /// Twitch has.
    PastChat(
        Asker,
        u64,
        Option<Box<ChatRoomView>>,
        Option<Vec<crate::chat::ChatMsg>>,
    ),
    /// Old recordings were deleted: which.
    Swept(Vec<crate::storage::About>),
    /// The folders being recorded to whose disk is nearly full.
    ShortOfSpace(Vec<PathBuf>),
    SaveFinished(Result<(), StoreError>),
    CredentialsStored(CredentialChange, Result<(), crate::auth::StoreError>),
    /// A QUIC connection was checked against `peers.json`, and whether it may be
    /// served.
    PeerChecked(Box<riffle::AdminStream>, bool),
    /// A pairing attempt of this connection was looked at: the client's key if it
    /// is allowed from now on.
    Paired(usize, Option<quic::Pin>),
    /// The trust files were read again, and whether they had changed.
    TrustRefreshed(Result<bool, quic::Error>),
    UpdateCheckFinished(Result<update::Release, update::UpdateError>),
    UpdateDownloadFinished(Result<PathBuf, update::UpdateError>),
    SubscribeCheckDue(Topic, NanoId, Generation),
    ConnectFinished(Option<Box<WsStream>>),
    /// A make-before-break replacement socket finished connecting (or
    /// failed, `None`); the epoch says which attempt it belongs to.
    PendingConnectFinished(Generation, Option<WsStream>),
    /// The GQL baseline finished. Unlike the socket, it is retried on a minute
    /// clock until it succeeds.
    BaselineRefreshed(Box<BaselineOutcome>),
    /// A picture finished caching: the channel id and the avatar's content id,
    /// or `None` when the download failed.
    AvatarCached(u64, Option<u128>),
    /// Work the registry queued for the loop: it owns no reactor handle, so an
    /// activation or a recorder that ended comes back here to be performed.
    Registry(Job),
    /// The answer to a request that needed the network and nothing of the app.
    Answer {
        conn: usize,
        request: u64,
        result: Result<Response, RpcError>,
    },
    /// What a lane request of one connection waited for.
    Lane {
        conn: usize,
        /// The request's id, which tells this answer from one for work that was
        /// cancelled.
        request: u64,
        key: StreamKey,
        found: LaneFound,
    },
    /// A chat socket connect attempt finished (or failed, `socket: None`).
    ChatConnectFinished(Generation, Option<Box<WsStream>>),
    /// One emote image download finished: its URL and picture, if any.
    EmoteImageCached(
        crate::chat::image::ImageKey,
        Option<crate::chat::emote::CachedImage>,
    ),
    /// One third-party emote set load finished.
    ChatEmoteSet(crate::chat::SetKey, crate::chat::SetAnswer),
    ChatGlobalArtLoaded(Option<Box<crate::chat::twitch_art::TwitchArt>>),
    /// `None` when the request failed.
    ChatCosmetics(Option<Vec<(u64, Option<crate::chat::cosmetics::Cosmetic>)>>),
    /// Whether the account follows a channel or subscribes to it.
    ChatJoined(u64, Result<Box<crate::chat::Joined>, String>),
    /// A pin mutation finished; the error rides along for the composer notice.
    ChatPinActionDone(u64, Result<(), String>),
    /// The other channels in a room's shared chat, `None` if asking failed.
    ChatSharers(Vec<crate::chat::Sharer>),
    /// Twitch answered joining or leaving this channel's raid.
    RaidAnswered(u64, Result<(), String>),
    /// Twitch answered a vote in this channel's poll.
    PollVoted(
        Generation,
        u64,
        String,
        u128,
        Result<Vec<siphon_shared::riffle::PollVote>, crate::chat::poll::VoteRefused>,
    ),
    /// A `makePrediction` bet finished.
    ChatPredictionBetDone(u64, u128, Result<(), String>),
    /// A 7TV `EventAPI` connect attempt finished (or failed, `socket: None`).
    ChatEventsConnectFinished(Generation, Option<Box<WsStream>>),
    /// Our own account's 7TV personal set ids lookup finished.
    ChatSevenTvOwnSetsDiscovered(u64, Option<Vec<String>>),
    /// A BTTV live-updates connect attempt finished.
    ChatBttvConnectFinished(Generation, Option<Box<WsStream>>),
}

/// What a lane request waited for, with the rest of what it asked.
pub enum LaneFound {
    /// The channel to open a lane on was resolved.
    Channel(StreamPlayback, Resolved),
    /// The past broadcast to play was opened, and where the lane begins in it.
    /// Or what to tell the user.
    Past(StreamPlayback, Result<(Rc<Past>, StreamStarted), String>),
    /// Where a lane that opens at a position begins.
    Open(StreamPlayback, Option<StreamStarted>),
    /// Where a seek begins.
    Seek(PlaybackPosition, Option<StreamStarted>),
}

/// What a lane's media comes from.
enum LaneSource {
    Pipeline(Rc<StreamRuntime>),
    Past(Rc<Past>),
}

impl LaneSource {
    fn place(&self) -> LanePlace {
        match self {
            Self::Pipeline(runtime) => runtime.place(),
            Self::Past(past) => past.place(),
        }
    }

    /// Waits until there is something to seek in. A past broadcast is all there.
    async fn past_ready(&self, target_ms: u64) {
        if let Self::Pipeline(runtime) = self {
            runtime.past_ready(target_ms).await;
        }
    }

    async fn seek_point(&self, target_ms: u64) -> Option<StreamStarted> {
        match self {
            Self::Pipeline(runtime) => runtime.seek_point(target_ms).await,
            Self::Past(past) => past
                .seek_point(target_ms)
                .await
                .inspect_err(|error| warn!(%error, "daemon: cannot read the past broadcast"))
                .ok(),
        }
    }
}

/// The request a lane's work belongs to: the connection and the request's id.
#[derive(Clone, Copy)]
pub struct Asker {
    pub conn: usize,
    pub request: u64,
}

/// Requests one lane may have waiting behind another. The UI sends an update
/// every few seconds, so this is minutes of them.
const LANE_WAITING_MAX: usize = 64;

/// How often the lanes' qualities are looked at, while one may change.
const ADAPT_EVERY: Duration = Duration::from_secs(1);

/// How long a lane may wait for its other quality before that is given up. An
/// archive chunk plays for about ten seconds, and the next one is where a replay
/// changes.
const SWITCH_LIMIT: Duration = Duration::from_secs(30);

/// One in-flight config save, or the want of one.
///
/// `Running { dirty }` means the write is in flight and `dirty` says whether a
/// change arrived after it started; that change starts the next write when this
/// one finishes.
enum Save {
    Idle,
    Running { dirty: bool },
}

impl Save {
    /// Ask for a save. True when one must be spawned: none was running, or the
    /// previous one just finished with more changes owed.
    const fn queue(&mut self) -> bool {
        match self {
            Self::Idle => {
                *self = Self::Running { dirty: false };
                true
            }
            Self::Running { dirty } => {
                *dirty = true;
                false
            }
        }
    }

    /// The running save finished. True when changes arrived meanwhile, so a
    /// fresh save is owed.
    const fn finished(&mut self) -> bool {
        let dirty = matches!(self, Self::Running { dirty: true });
        *self = Self::Idle;
        dirty
    }
}

/// Jobs that run one after the other, in the order they were started. For files
/// that more than one thing writes.
#[derive(Default)]
pub struct InOrder(Option<compio::runtime::JoinHandle<()>>);

impl InOrder {
    fn spawn(
        &mut self,
        jobs: &kanal::Sender<Box<JobDone>>,
        job: impl Future<Output = JobDone> + 'static,
    ) {
        let before = self.0.take();
        let jobs = jobs.clone();
        self.0 = Some(compio::runtime::spawn(async move {
            if let Some(before) = before {
                let _ = before.await;
            }
            let _ = jobs.send(Box::new(job.await));
        }));
    }

    fn busy(&self) -> bool {
        self.0.as_ref().is_some_and(|last| !last.is_finished())
    }
}

/// All daemon state, owned by the one loop.
pub struct App {
    pub(crate) config: Config,
    pub(crate) private: crate::config::Private,
    pub(crate) config_path: PathBuf,
    pub(crate) client: Rc<Client>,
    pub(crate) registry: Registry,
    pub(crate) bus: Rc<Bus>,
    pub(crate) accept: kanal::AsyncReceiver<riffle::AdminStream>,
    pub(crate) jobs: kanal::AsyncReceiver<Box<JobDone>>,
    pub(crate) jobs_tx: kanal::Sender<Box<JobDone>>,
    /// One encoded frame reused for every connection.
    frame: Vec<u8>,
    /// When the next counter flush is due, while a UI is connected.
    telemetry_at: Instant,
    /// When the lanes' qualities are looked at next.
    adapt_at: Instant,
    pub(crate) storage: crate::storage::Schedule,
    /// The id the next admin connection gets. See [`Conns`].
    next_conn: usize,
    pub(crate) client_id: Option<String>,

    /// The channel-tracking state (resolved details, pending logins and
    /// avatar downloads, baseline clock); its handlers live across
    /// `gql.rs` and `hermes.rs`.
    pub(crate) channels_state: gql::Channels,
    /// The channels each connection has open without following them.
    pub(crate) visits: crate::visits::Visits,
    pub(crate) conn: ConnHealth,
    pub(crate) error: Option<String>,

    /// The Hermes subsystem's state (socket lifecycle, session identity,
    /// subscriptions); its handlers live in `hermes.rs`.
    pub(crate) hermes_state: crate::hermes::HermesState,
    /// The login subsystem's state (flow, credentials, published view);
    /// its handlers live in `login.rs`.
    pub(crate) login_state: crate::login::LoginState,
    /// The chat subsystem's state (IRC socket, rooms, emote images); its
    /// handlers live in `chat.rs`.
    pub(crate) chat: crate::chat::ChatState,
    /// The chat that is being saved, while it is (`chat/history.rs`), and where.
    pub(crate) chat_history: Option<crate::chat::history::History>,
    /// The one before, which may still be writing.
    pub(crate) chat_history_ending: crate::chat::history::Thread,
    pub(crate) chat_history_path: Option<PathBuf>,
    /// Runtime watchpoints state (slots, rows, balance); the persisted
    /// attempts/claims live in `private.watchpoints`.
    pub(crate) watchpoints: crate::watchpoints::Watchpoints,
    /// The account's Drops; the handlers live in `drops.rs`.
    pub(crate) drops: crate::drops::Drops,
    /// Channel point rewards and the Bits balance; the handlers live in
    /// `rewards.rs`.
    pub(crate) rewards: crate::rewards::Rewards,
    pub(crate) identities: crate::identity::Identities,
    pub(crate) follows: crate::follows::Follows,
    pub(crate) cheers: crate::cheers::Cheers,
    pub(crate) own_emotes: crate::own_emotes::OwnEmotes,
    /// The past broadcasts Twitch still has (`vods.rs`).
    pub(crate) vods: Rc<Vods>,

    /// The update subsystem's state (offer, job in flight, next check);
    /// its handlers live in `update.rs`.
    pub(crate) updates: update::Updates,

    /// The pipeline views as last published, so that one that did not change is
    /// not published again every tick.
    published_pipelines: Vec<siphon_shared::riffle::PipelineView>,

    save: Save,
    /// The pairing-trust subsystem's state (allowlist, verifier
    /// snapshot, refresh due); its handlers live in `riffle.rs`.
    trust_state: riffle::TrustState,
    /// Set when a pipe connection's media sender has queued frames. The loop is
    /// the only writer of a connection's out buffer, so this is what arms the
    /// next write instead of leaving a picture to arrive at the next tick.
    media_wake: Rc<crate::media::lane::PipeSignal>,
}

impl App {
    #[must_use]
    pub fn new(init: AppInit) -> Self {
        let AppInit {
            config,
            private,
            config_path,
            broadcasts_path,
            chat_history_path,
            client,
            registry,
            bus,
            accept,
            jobs,
            jobs_tx,
            client_id,
            trust,
            trust_shared,
        } = init;
        let conn = if config.channels.is_empty() {
            ConnHealth::NoChannels
        } else {
            ConnHealth::Connecting
        };
        // Due when no picture was ever resolved, or when the resolved
        // picture file is no longer in the cache: the stored id alone
        // cannot be re-downloaded, but the account's user id can.
        let account_avatar_due = config.account.as_ref().is_some_and(|account| {
            account
                .avatar
                .as_ref()
                .is_none_or(|id| !crate::avatar::CACHE.cached(*id))
        });
        // Seed the signed-in identity from the config cache only when a
        // credential is actually stored to validate at startup. With
        // neither half stored (an older build cleared it, or a logout
        // that kept the cache), seeding it would show "signed in" with
        // no live credential behind it — no Hermes authentication, no
        // points crediting. The cached account stays in config as the
        // fallback name behind "log in again".
        // The one synchronous credential read: startup, before the loop
        // runs (tests construct App directly, outside a runtime). Both
        // halves seed runtime fields from it; reactor paths never
        // re-read the file afterward.
        let (seed_access, seed_refresh) = crate::auth::load_tv();
        let has_tv_credential = seed_access.is_some() || seed_refresh.is_some();
        let auth = AuthView {
            account: has_tv_credential.then(|| config.account.clone()).flatten(),
            phase: LoginPhase::Idle,
            login_again: false,
            chat_edit: false,
        };
        // Chat seeds its identity from the config cache before the move.
        let chat_account_login = config.account.as_ref().map(|account| account.login.clone());
        let chat_account_id = config
            .account
            .as_ref()
            .and_then(|account| NonZeroU64::new(account.user_id));
        // A stored TV credential is validated once at startup (the loop's
        // first pass spawns it, via `refresh_due`), so the socket
        // authenticates and points can credit from the first cycle.
        let vods_client = Rc::clone(&client);
        Self {
            config,
            private,
            config_path,
            client,
            registry,
            bus,
            accept,
            jobs,
            jobs_tx,
            frame: Vec::new(),
            telemetry_at: Instant::now() + crate::constants::TELEMETRY_INTERVAL,
            adapt_at: Instant::now(),
            storage: crate::storage::Schedule::default(),
            next_conn: 0,
            client_id,
            // Due at startup: the first tick fetches the baseline before the
            // socket has anything to subscribe to.
            channels_state: gql::Channels {
                by_id: HashMap::new(),
                avatars_pending: Vec::new(),
                pending: Vec::new(),
                unseen: Vec::new(),
                baseline: Baseline::Due { at: Instant::now() },
            },
            visits: crate::visits::Visits::default(),
            conn,
            error: None,
            hermes_state: crate::hermes::HermesState {
                socket: crate::hermes::Hermes::Down {
                    retry_at: Instant::now(),
                    attempt: 0,
                },
                pending: None,
                pending_epoch: Generation::default(),
                authenticated: false,
                session_id: None,
                recovery_url: None,
                socket_closed_at: None,
                last_message_id: None,
                envelopes: crate::hermes::EnvelopeCache::new(),
                retries: HashMap::new(),
                transitions: HashMap::new(),
                baseline_epoch: Generation::default(),
                sub_ids: HashMap::new(),
                sub_gen: Generation::default(),
                pending_unsubscribes: Vec::new(),
            },
            login_state: crate::login::LoginState {
                flow: crate::login::LoginFlow::Idle,
                epoch: Generation::default(),
                access: seed_access,
                refresh: seed_refresh,
                files: InOrder::default(),
                refreshing: false,
                credential: Generation::default(),
                check_at: has_tv_credential.then(Instant::now),
                check_attempt: 0,
                avatar_due: account_avatar_due,
                view: auth,
                scopes: Vec::new(),
            },
            chat: crate::chat::ChatState::new(chat_account_login, chat_account_id),
            chat_history: None,
            chat_history_ending: crate::chat::history::Thread::default(),
            chat_history_path,
            watchpoints: crate::watchpoints::Watchpoints::default(),
            drops: crate::drops::Drops::default(),
            rewards: crate::rewards::Rewards::default(),
            identities: crate::identity::Identities::default(),
            follows: crate::follows::Follows::default(),
            cheers: crate::cheers::Cheers::default(),
            own_emotes: crate::own_emotes::OwnEmotes::default(),
            vods: Vods::new(vods_client, broadcasts_path),
            updates: update::Updates::default(),
            published_pipelines: Vec::new(),
            save: Save::Idle,
            trust_state: riffle::TrustState {
                trust,
                shared: trust_shared,
                refresh_at: Some(Instant::now()),
                files: InOrder::default(),
            },
            media_wake: Rc::new(crate::media::lane::PipeSignal::default()),
        }
    }

    pub async fn run(mut self) {
        compio::runtime::spawn(Rc::clone(&self.vods).load()).detach();
        self.sync_chat_history();
        let mut conns = Conns::new();
        let mut ops: FuturesUnordered<Op> = FuturesUnordered::new();
        ops.push(accept_op(&self.accept));
        ops.push(bus_op(Rc::clone(&self.bus)));
        ops.push(job_op(&self.jobs));

        loop {
            if self
                .login_state
                .check_at
                .is_some_and(|at| Instant::now() >= at)
            {
                self.check_credential();
            }
            if self.login_state.avatar_due {
                self.login_state.avatar_due = false;
                self.request_account_avatar_backfill();
            }
            self.maybe_reconnect();
            if Instant::now() >= self.updates.check_at {
                self.push_update_check();
            }

            let deadline = self.next_deadline(&conns);
            let due = Instant::now() + deadline;
            // An owned clone, so the select does not borrow `self` twice.
            let media_wake = Rc::clone(&self.media_wake);
            let event = {
                // Biased, socket first: a completed read is never dropped for a
                // connection event. The socket cannot move into the op set,
                // because one `WsStream` serves both directions.
                // Disjoint field borrows, so both socket reads can be armed
                // in one select: the pending replacement, when one is
                // connected, is read alongside the current socket for the
                // whole overlap — both are serviced every pass, so no frame
                // waits for the swap. Its epoch rides along so a superseded
                // candidate's late completion is recognizable in the handler.
                let hermes = &mut self.hermes_state.socket;
                let chat_socket = &mut self.chat.socket;
                let chat_events_socket = &mut self.chat.events;
                let chat_bttv_socket = &mut self.chat.bttv.socket;
                let pending_hermes = &mut self.hermes_state.pending;
                let socket_fut = next_or_pending(hermes.socket_mut())
                    .map(SocketRead::Active)
                    .fuse();
                let pending_fut = async {
                    match pending_hermes {
                        Some(pending) => SocketRead::Pending(
                            pending.epoch(),
                            next_or_pending(pending.socket_mut()).await,
                        ),
                        None => std::future::pending().await,
                    }
                }
                .fuse();
                let chat_fut = next_or_pending(chat_socket.socket_mut()).fuse();
                let chat_events_fut = next_or_pending(chat_events_socket.socket_mut()).fuse();
                let chat_bttv_fut = next_or_pending(chat_bttv_socket.socket_mut()).fuse();
                let ops_fut = ops.next().fuse();
                let media_fut = media_wake.wait().fuse();
                let timer = compio::time::sleep(deadline).fuse();

                futures_util::pin_mut!(
                    socket_fut,
                    pending_fut,
                    chat_fut,
                    chat_events_fut,
                    chat_bttv_fut,
                    ops_fut,
                    media_fut,
                    timer
                );
                futures_util::select_biased! {
                    message = socket_fut => Event::Socket(message),
                    message = pending_fut => Event::Socket(message),
                    message = chat_fut => Event::Chat(message),
                    message = chat_events_fut => Event::ChatEvents(message),
                    message = chat_bttv_fut => Event::ChatBttv(message),
                    some = ops_fut => match some {
                        Some(event) => event,
                        None => break,
                    },
                    () = media_fut => Event::Media,
                    () = timer => Event::Deadline,
                }
            };

            match event {
                Event::Conn(event) => self.handle_conn(event, &mut conns, &ops).await,
                Event::Socket(SocketRead::Active(Ok(Some(text)))) => {
                    self.handle_message(&text, crate::hermes::SocketSource::Active);
                }
                Event::Socket(SocketRead::Active(Ok(None))) => {
                    tracing::info!(target: "hermes", "connection closed by peer");
                    self.on_disconnect("peer-closed");
                }
                Event::Socket(SocketRead::Active(Err(error))) => {
                    tracing::info!(target: "hermes", "socket read failed: {error}");
                    self.on_disconnect("read-error");
                }
                Event::Socket(SocketRead::Pending(epoch, Ok(Some(text)))) => {
                    self.handle_message(&text, crate::hermes::SocketSource::Pending(epoch));
                }
                Event::Socket(SocketRead::Pending(epoch, Ok(None))) => {
                    tracing::info!(
                        target: "hermes",
                        "replacement socket closed by peer before the swap"
                    );
                    self.drop_pending(epoch);
                }
                Event::Socket(SocketRead::Pending(epoch, Err(error))) => {
                    tracing::info!(
                        target: "hermes",
                        "replacement socket read failed: {error}"
                    );
                    self.drop_pending(epoch);
                }
                Event::Chat(Ok(Some(text))) => {
                    self.handle_chat_text(&text);
                }
                Event::Chat(Ok(None)) => {
                    tracing::info!(target: "chat", "connection closed by peer");
                    self.chat_disconnect("chat-peer-closed");
                }
                Event::Chat(Err(error)) => {
                    tracing::info!(target: "chat", "socket read failed: {error}");
                    self.chat_disconnect("chat-read-error");
                }
                Event::ChatEvents(Ok(Some(text))) => {
                    self.handle_chat_events_text(&text);
                }
                Event::ChatEvents(Ok(None)) => {
                    tracing::info!(target: "chat", "7TV EventAPI closed by peer");
                    self.chat_events_disconnect("events-peer-closed");
                }
                Event::ChatEvents(Err(error)) => {
                    tracing::info!(target: "chat", "7TV EventAPI read failed: {error}");
                    self.chat_events_disconnect("events-read-error");
                }
                Event::ChatBttv(Ok(Some(text))) => {
                    self.handle_chat_bttv_text(&text);
                }
                Event::ChatBttv(Ok(None)) => {
                    tracing::info!(target: "chat", "BTTV live updates closed by peer");
                    self.chat_bttv_disconnect("bttv-peer-closed");
                }
                Event::ChatBttv(Err(error)) => {
                    tracing::info!(target: "chat", "BTTV live updates read failed: {error}");
                    self.chat_bttv_disconnect("bttv-read-error");
                }
                Event::Job(None) => break,
                Event::Job(Some(done)) => {
                    ops.push(job_op(&self.jobs));
                    self.handle_job(*done, &mut conns, &ops);
                }
                Event::Bus => ops.push(bus_op(Rc::clone(&self.bus))),
                // The frames are already queued: `flush_bus` below arms the
                // write that carries them.
                Event::Media | Event::Deadline => {}
            }
            // Whichever event won the pass: a busy loop would otherwise never
            // let the timer win, and no deadline would be kept.
            if Instant::now() >= due {
                self.on_tick();
                self.expire_conns(&mut conns);
            }

            if Instant::now() >= self.adapt_at {
                self.adapt_at = Instant::now() + ADAPT_EVERY;
                self.adapt(&mut conns);
            }

            self.chat_maintain();
            self.flush_bus(&mut conns, &ops);
            self.flush_unsubscribes();
        }
    }

    /// When the next Hermes connect is due, if one is wanted. It waits for a
    /// resolved channel to subscribe to, and a make-before-break candidate is
    /// already the reconnect in flight.
    fn reconnect_at(&self) -> Option<Instant> {
        match self.hermes_state.socket {
            crate::hermes::Hermes::Down { retry_at, .. }
                if self.hermes_state.pending.is_none() && !self.channels_state.by_id.is_empty() =>
            {
                Some(retry_at)
            }
            _ => None,
        }
    }

    /// Starts a Hermes connection if one is due. Called once per loop pass; it
    /// is cheap and makes the reconnect deadline a plain deadline.
    fn maybe_reconnect(&mut self) {
        if self.reconnect_at().is_some_and(|at| Instant::now() >= at) {
            self.start_connect();
        }
    }

    fn next_deadline(&self, conns: &Conns) -> Duration {
        let now = Instant::now();
        let mut at = now + Duration::from_mins(1);
        if let Baseline::Due { at: due } = self.channels_state.baseline
            && !matches!(
                self.hermes_state.socket,
                crate::hermes::Hermes::Connecting { .. }
            )
        {
            at = at.min(due);
        }
        if let Some(due) = self.reconnect_at() {
            at = at.min(due);
        }
        if let Some(open) = self.hermes_state.socket.open() {
            at = at.min(open.dead_at());
        }
        if let Some(check) = self.login_state.check_at {
            at = at.min(check);
        }
        if self.login_state.access.is_some() {
            at = at.min(self.watchpoints.next_cycle());
        }
        if let Some(due) = self.drops_deadline() {
            at = at.min(due);
        }
        if let Some(due) = self.chat_deadline() {
            at = at.min(due);
        }
        // A connected replacement waiting on its welcome gets the same
        // deadline the tick enforces for it.
        if let Some(crate::hermes::PendingConnection::Connected(pending)) =
            &self.hermes_state.pending
        {
            at = at.min(pending.open.dead_at());
        }
        at = at.min(self.updates.check_at);
        at = at.min(self.storage_deadline());
        if conns.values().any(riffle::Conn::is_ready) {
            at = at.min(self.telemetry_at);
        }
        if conns.values().any(|conn| conn.lanes.adapts()) {
            at = at.min(self.adapt_at);
        }
        // The verifier reads a snapshot, so somebody has to keep it in step
        // with the files: once a second while this daemon has a QUIC listener.
        if self.trust_state.trust.is_some()
            && let Some(due) = self.trust_state.refresh_at
        {
            at = at.min(due);
        }
        // A pairing attempt has a real deadline of its own, shorter than the
        // minute the loop would otherwise sleep for.
        for left in conns.values().filter_map(|conn| conn.expires_in(now)) {
            at = at.min(now + left);
        }
        at.saturating_duration_since(now)
            .max(Duration::from_millis(10))
    }

    async fn handle_conn(
        &mut self,
        event: riffle::ConnEvent,
        conns: &mut Conns,
        ops: &FuturesUnordered<Op>,
    ) {
        match event {
            riffle::ConnEvent::Accepted(Ok(stream)) => {
                ops.push(accept_op(&self.accept));
                if let (Some(peer), Some(trust)) = (stream.peer, self.trust_state.trust.clone()) {
                    self.trust_state.files.spawn(&self.jobs_tx, async move {
                        let trusted = still_trusted(&trust, &peer).await;
                        JobDone::PeerChecked(Box::new(stream), trusted)
                    });
                } else {
                    self.admit(stream, conns, ops);
                }
            }
            // The listener is gone; do not re-arm into a spin.
            riffle::ConnEvent::Accepted(Err(_)) => {}
            riffle::ConnEvent::Read {
                conn: id,
                result,
                mut buf,
                reader,
            } => {
                match result {
                    Ok(0) | Err(_) => {
                        self.close_conn(conns, id);
                        return;
                    }
                    Ok(read) => {
                        let Some(conn) = conns.get_mut(&id) else {
                            return;
                        };
                        if !conn.is_rejected() {
                            conn.decoder.push(&buf[..read]);
                        }
                        // The read half and its buffer are back for the next
                        // read.
                        buf.clear();
                        conn.read_buf = buf;
                        conn.reader = Some(reader);
                    }
                }
                self.serve_conn(id, conns, ops).await;
            }
            riffle::ConnEvent::Write {
                conn: id,
                result,
                mut buf,
                writer,
            } => {
                let Some(conn) = conns.get_mut(&id) else {
                    return;
                };
                conn.writer = riffle::Writer::Idle(writer);
                if result.is_err() {
                    self.close_conn(conns, id);
                    return;
                }
                // `write_all` hands the buffer back untouched. It is the
                // *spare*, never `out`: bytes queued while the write was in
                // flight are still there and must not be replaced.
                buf.clear();
                conn.spare = buf;
                // Requests may have waited for this write to make room.
                self.serve_conn(id, conns, ops).await;
            }
        }
    }

    /// Starts serving a connection.
    fn admit(
        &mut self,
        stream: riffle::AdminStream,
        conns: &mut Conns,
        ops: &FuturesUnordered<Op>,
    ) {
        let mut conn = riffle::Conn::new(stream);
        let id = self.next_conn;
        self.next_conn += 1;
        if let Some(read) = conn.take_reader() {
            ops.push(read_op(id, read));
        }
        conns.insert(id, conn);
    }

    /// Answers what one connection has sent, then arms its next read.
    async fn serve_conn(&mut self, id: usize, conns: &mut Conns, ops: &FuturesUnordered<Op>) {
        self.handle_frames(id, conns).await;
        if let Some(read) = conns.get_mut(&id).and_then(riffle::Conn::take_reader) {
            ops.push(read_op(id, read));
        }
    }

    /// Drops one connection and releases every pipeline its lanes claimed.
    ///
    /// Lanes are per connection, so a UI that goes away must not leave a
    /// watch-only runtime running: the claim is the only thing keeping it up.
    fn close_conn(&mut self, conns: &mut Conns, id: usize) {
        let Some(mut conn) = conns.remove(&id) else {
            return;
        };
        conn.hang_up();
        // The connection's desired chat rooms go with it.
        self.chat_conn_closed(id);
        self.visits_closed(id);
        // The pair of `rpc: client connected`: without it a log cannot say
        // whether a UI that stopped updating went away or was dropped here.
        info!("rpc: client disconnected");
        // Collect first: stopping a producer mutates the connection while the
        // lane set is borrowed.
        let keys: Vec<StreamKey> = conn.lanes.iter().cloned().collect();
        for key in &keys {
            self.release_lane(&mut conn, key);
        }
        for (key, work) in conn.lane_work.drain() {
            if work.claimed {
                self.registry.detach(&key);
            }
        }
    }

    /// Decodes and answers every complete frame already buffered.
    ///
    /// Stops early when the client has too many answers waiting; the write that
    /// makes room picks it up again.
    async fn handle_frames(&mut self, id: usize, conns: &mut Conns) {
        let mut close = false;
        loop {
            let Some(conn) = conns.get_mut(&id) else {
                return;
            };
            if conn.is_rejected() || !conn.has_room() {
                break;
            }
            let frame = match conn.decoder.next_frame() {
                Ok(Some(frame)) => frame,
                Ok(None) => break,
                Err(_) => {
                    close = true;
                    break;
                }
            };
            // Media is the daemon's direction. A client that sends a class-1
            // frame is not speaking this protocol, and the frame is not a
            // message to guess at.
            if frame.class() != siphon_shared::riffle::FrameClass::Control {
                warn!(target: "rpc", class = %frame.class(), "rpc: a client sent a media frame");
                close = true;
                break;
            }
            match siphon_shared::riffle::codec::decode::<siphon_shared::riffle::ClientMessage>(
                frame.payload(),
            ) {
                // Sent instead of `Hello`, and only on a provisional connection.
                Ok(siphon_shared::riffle::ClientMessage::PairConfirm { sas, name }) => {
                    if !self.confirm_pairing(id, conn, sas, name) {
                        close = true;
                        break;
                    }
                }
                // A provisional connection may send that one message and
                // nothing else; the daemon serves it no state until the code
                // matches.
                Ok(_) if conn.provisional().is_some() => {
                    warn!(target: "rpc", "quic: a provisional connection sent something else");
                    close = true;
                    break;
                }
                Ok(siphon_shared::riffle::ClientMessage::Hello {
                    magic,
                    protocol,
                    app_version,
                }) => {
                    if magic != siphon_shared::riffle::MAGIC
                        || protocol != siphon_shared::riffle::PROTOCOL_VERSION
                    {
                        let reason = format!(
                            "protocol {protocol} (backend speaks {})",
                            siphon_shared::riffle::PROTOCOL_VERSION
                        );
                        warn!(%app_version, %reason, "rpc: turned a client away");
                        close = !conn.reject(reason);
                        break;
                    }
                    info!(%app_version, "rpc: client connected");
                    if !self.welcome(conn) {
                        close = true;
                        break;
                    }
                }
                Ok(siphon_shared::riffle::ClientMessage::Request { .. }) if !conn.is_ready() => {
                    warn!(target: "rpc", "rpc: a client sent a request before its hello");
                    close = true;
                    break;
                }
                Ok(siphon_shared::riffle::ClientMessage::Request {
                    id: request_id,
                    request,
                }) => {
                    // The request handler owns the connection it arrived on:
                    // lanes are per connection, and a lane update must be
                    // written to that connection's queue rather than broadcast.
                    let asker = Asker {
                        conn: id,
                        request: request_id,
                    };
                    let answer = self.handle_request(request, conn, asker).await;
                    // Answered when the work it waits for is done.
                    let Some(result) = answer.transpose() else {
                        continue;
                    };
                    if !conn.push(&ServerMessage::Response {
                        id: request_id,
                        result,
                    }) {
                        close = true;
                        break;
                    }
                }
                Err(_) => {
                    close = true;
                    break;
                }
            }
        }
        if close {
            self.close_conn(conns, id);
        }
    }

    /// Queues the welcome and the snapshot, after which the connection is
    /// served. `false` closes it.
    fn welcome(&self, conn: &mut riffle::Conn) -> bool {
        let snapshot = self.snapshot(&conn.lanes);
        let queued = conn.push(&ServerMessage::Welcome {
            protocol: siphon_shared::riffle::PROTOCOL_VERSION,
            server_version: siphon_shared::build::version_with_commit(),
        }) && conn.push(&ServerMessage::Snapshot(Box::new(snapshot)));
        if queued {
            conn.mark_ready();
        }
        queued
    }

    /// Looks at one `PairConfirm`; [`Self::complete_pairing`] answers it. `false`
    /// closes the connection.
    ///
    /// Three things must hold: the connection is provisional, the code repeats
    /// the one the daemon derived for this handshake, and the operator approved
    /// that code with `siphon-daemon pair`. The code is what rules out a man in
    /// the middle; the approval is what rules out a client the operator never
    /// looked at. Only then is the key written to `peers.json`, and the
    /// connection becomes an ordinary one.
    ///
    /// The files are read and written in a job, so the client has to wait: until
    /// it is answered it may send nothing else.
    fn confirm_pairing(
        &mut self,
        id: usize,
        conn: &mut riffle::Conn,
        sas: quic::Sas,
        name: String,
    ) -> bool {
        let Some(provisional) = conn.provisional() else {
            warn!(target: "rpc", "rpc: PairConfirm on a connection that was not pairing");
            return false;
        };
        if sas != provisional.sas {
            warn!(target: "rpc", "quic: the pairing code did not match");
            return false;
        }
        if conn.confirming {
            warn!(target: "rpc", "quic: a client sent its pairing code twice");
            return false;
        }
        let Some(trust) = self.trust_state.trust.clone() else {
            warn!(target: "rpc", "quic: pairing is not configured on this daemon");
            return false;
        };
        let spki = provisional.spki;
        conn.confirming = true;
        let shared = self.trust_state.shared.clone();
        self.trust_state.files.spawn(&self.jobs_tx, async move {
            let paired = pair(&trust, &shared, &sas, &spki, &name).await;
            JobDone::Paired(id, paired.then_some(spki))
        });
        true
    }

    /// Serves the client whose pairing was just written down, or drops the one
    /// that was refused.
    fn complete_pairing(&self, conns: &mut Conns, id: usize, paired: Option<quic::Pin>) -> bool {
        let Some(conn) = conns.get_mut(&id) else {
            return true;
        };
        let Some(spki) = paired else {
            return false;
        };
        conn.confirming = false;
        conn.clear_provisional();
        conn.peer = Some(spki);
        self.welcome(conn)
    }

    /// Drops connections whose time ran out: a pairing attempt whose window has
    /// ended, or a rejected client that did not hang up.
    fn expire_conns(&mut self, conns: &mut Conns) {
        let now = Instant::now();
        let expired: Vec<usize> = conns
            .iter()
            .filter(|(_, conn)| conn.expires_in(now).is_some_and(|left| left.is_zero()))
            .map(|(id, _)| *id)
            .collect();
        for id in expired {
            info!(target: "rpc", "rpc: a connection never finished its handshake");
            self.close_conn(conns, id);
        }
    }

    /// Drops the connections of clients that are no longer in `peers.json`.
    fn drop_revoked(&mut self, conns: &mut Conns) {
        let revoked: Vec<usize> = conns
            .iter()
            .filter(|(_, conn)| {
                conn.peer
                    .is_some_and(|peer| !self.trust_state.shared.allows(&peer))
            })
            .map(|(id, _)| *id)
            .collect();
        for id in revoked {
            info!(target: "rpc", "quic: a connected client was revoked");
            self.close_conn(conns, id);
        }
    }

    /// Encodes each queued update once and hands the bytes to every connection.
    fn flush_bus(&mut self, conns: &mut Conns, ops: &FuturesUnordered<Op>) {
        let mut overflowed: Vec<usize> = Vec::new();
        for broadcast in self.bus.take_pending() {
            self.frame.clear();
            if siphon_shared::riffle::codec::encode(
                &ServerMessage::Update(broadcast.update),
                &mut self.frame,
            )
            .is_err()
            {
                continue;
            }
            for conn in conns.values_mut() {
                if conn.is_ready() {
                    conn.out.borrow_mut().extend_from_slice(&self.frame);
                }
            }
        }
        for (&id, conn) in conns.iter_mut() {
            let out_len = conn.out.borrow().len();
            if out_len > riffle::MAX_OUT {
                // Closed after this loop: `close_conn` needs all of `conns`, and
                // this loop holds one connection at a time.
                overflowed.push(id);
                continue;
            }
            if out_len > 0
                && let Some(writer) = conn.take_writer()
            {
                std::mem::swap(&mut *conn.out.borrow_mut(), &mut conn.spare);
                let buf = std::mem::take(&mut conn.spare);
                // The out buffer is empty again, so a pipe lane that stopped for
                // room may fill it. The write below carries what was there.
                conn.resume_media();
                ops.push(write_op(id, writer, buf));
            }
        }
        for id in overflowed {
            self.close_conn(conns, id);
        }
    }

    /// Runs one background future and delivers its result through the app
    /// queue, so no select ever polls a job future and drops a completed one.
    pub fn spawn_job<F: Future<Output = JobDone> + 'static>(&self, future: F) {
        let tx = self.jobs_tx.clone();
        compio::runtime::spawn(async move {
            let done = future.await;
            let _ = tx.send(Box::new(done));
        })
        .detach();
    }

    /// Sends what a request waited for, unless its client is gone.
    fn answer(&mut self, conns: &mut Conns, asker: Asker, result: Result<Response, RpcError>) {
        let answer = ServerMessage::Response {
            id: asker.request,
            result,
        };
        if conns
            .get_mut(&asker.conn)
            .is_some_and(|conn| !conn.push(&answer))
        {
            self.close_conn(conns, asker.conn);
        }
    }

    fn handle_job(&mut self, done: JobDone, conns: &mut Conns, ops: &FuturesUnordered<Op>) {
        match done {
            JobDone::PeerChecked(stream, true) => self.admit(*stream, conns, ops),
            JobDone::PeerChecked(stream, false) => riffle::Conn::new(*stream).hang_up(),
            JobDone::Paired(id, paired) => {
                if !self.complete_pairing(conns, id, paired) {
                    self.close_conn(conns, id);
                }
            }
            JobDone::TrustRefreshed(result) => {
                self.trust_state.refresh_at =
                    Some(Instant::now() + crate::constants::TRUST_REFRESH);
                match result {
                    Ok(true) => info!(target: "rpc", "quic: the trust snapshot changed"),
                    Ok(false) => {}
                    Err(error) => warn!(
                        target: "rpc",
                        %error,
                        "quic: keeping the last trust snapshot, the files did not parse"
                    ),
                }
                self.drop_revoked(conns);
            }
            JobDone::Lane {
                conn,
                request,
                key,
                found,
            } => self.complete_lane_work(conns, Asker { conn, request }, &key, found),
            JobDone::Answer {
                conn,
                request,
                result,
            } => self.answer(conns, Asker { conn, request }, result),
            JobDone::AddResolved(login, result) => {
                self.complete_add_login(&login, *result);
            }
            JobDone::ChannelFound(id, result) => {
                self.complete_add_channel(id, result);
            }
            JobDone::VisitFound {
                conn,
                request,
                channel,
                result,
            } => {
                // Nobody is left to open it for.
                if !conns.contains_key(&conn) {
                    return;
                }
                let answer = ServerMessage::Response {
                    id: request,
                    result: self.complete_visit(conn, &channel, *result),
                };
                if conns.get_mut(&conn).is_some_and(|conn| !conn.push(&answer)) {
                    self.close_conn(conns, conn);
                }
            }
            JobDone::LiveRefreshed(id, result) => {
                self.complete_live_refresh(id, result);
            }
            JobDone::Renamed(user) => self.on_renamed(&user),
            JobDone::LiveRefreshRetry(id, epoch) => {
                self.on_live_refresh_retry(id, epoch);
            }
            JobDone::LoginDeviceFinished(epoch, result) => {
                self.on_login_device_finished(epoch, result);
            }
            JobDone::LoginPollDue(epoch) => {
                self.on_login_poll_due(epoch);
            }
            JobDone::LoginPollFinished(epoch, result) => {
                self.on_login_poll_finished(epoch, result);
            }
            JobDone::LoginExchangeFinished(epoch, result) => {
                self.on_login_exchange_finished(epoch, result);
            }
            JobDone::TvRefreshed(credential, result) => {
                self.on_tv_refreshed(credential, result);
            }
            JobDone::TvAccessValidated(credential, access, result) => {
                self.on_tv_access_validated(credential, access, result);
            }
            JobDone::AccountAvatarResolved(user_id, avatar) => {
                self.on_account_avatar_resolved(user_id, avatar);
            }
            JobDone::StreaksFetched(epoch, result) => {
                self.on_streaks_fetched(epoch, result);
            }
            JobDone::PointsContextFetched(epoch, channel_id, result) => {
                self.on_points_context_fetched(epoch, channel_id, result);
            }
            JobDone::ClaimFinished(epoch, channel_id, claim_id, result) => {
                self.on_claim_finished(epoch, channel_id, claim_id, result);
            }
            JobDone::DropsRead(epoch, result) => self.on_drops_read(epoch, result),
            JobDone::DropPictureCached(url, picture) => {
                self.on_drop_picture_cached(url, picture);
            }
            JobDone::DropClaimed(epoch, id, result) => self.on_drop_claimed(epoch, id, result),
            JobDone::BitsRead(epoch, result) => self.on_bits_read(epoch, result),
            JobDone::RewardsRead(epoch, channel, result) => {
                self.on_rewards_read(epoch, channel, result);
            }
            JobDone::RewardRedeemed(epoch, channel, reward, transaction, result) => {
                self.on_reward_redeemed(epoch, channel, reward, transaction, result);
            }
            JobDone::IdentityRead(epoch, channel, result) => {
                self.on_identity_read(epoch, channel, result);
            }
            JobDone::IdentityChanged(epoch, channel, result, identity) => {
                self.on_identity_changed(epoch, channel, result, identity);
            }
            JobDone::FollowRead(epoch, changes, channel, result) => {
                self.on_follow_read(epoch, changes, channel, result);
            }
            JobDone::FollowChanged(epoch, channel, follow, result) => {
                self.on_follow_changed(epoch, channel, follow, result);
            }
            JobDone::CheersRead(epoch, channel, result) => {
                self.finish_read(epoch, channel, result);
            }
            JobDone::MessagePaid(epoch, channel, nonce, reward, result) => {
                self.on_message_paid(epoch, channel, nonce, reward, result);
            }
            JobDone::OwnEmotesRead(epoch, channel, result) => {
                self.on_own_emotes_read(epoch, channel, result);
            }
            JobDone::OwnEmotesReread(epoch, channel, result) => {
                self.on_own_emotes_reread(epoch, channel, result);
            }
            JobDone::BlocksRead(read, result) => self.on_blocks_read(read, result),
            JobDone::BlocksDue(read) => self.on_blocks_due(read),
            JobDone::PastChat(asker, channel, saved, comments) => {
                let result = Ok(self.past_chat(channel, saved, comments));
                self.answer(conns, asker, result);
            }
            JobDone::Swept(deleted) => self.on_swept(deleted),
            JobDone::ShortOfSpace(folders) => self.on_short_of_space(folders),
            JobDone::SaveFinished(result) => {
                let owed = self.save.finished();
                if let Err(error) = result {
                    self.set_error(format!("config save failed: {error}"));
                }
                if owed {
                    self.queue_save();
                }
                self.launch_ready_installer();
            }
            JobDone::CredentialsStored(change, result) => {
                if let Err(error) = result {
                    self.on_credentials_not_stored(change, &error);
                }
                self.launch_ready_installer();
            }
            JobDone::UpdateCheckFinished(result) => self.on_update_check_finished(result),
            JobDone::UpdateDownloadFinished(result) => self.finish_update_download(result),
            JobDone::SubscribeCheckDue(topic, sub_id, attempt) => {
                let unconfirmed = matches!(
                    self.hermes_state.sub_ids.get(&topic),
                    Some(entry)
                        if entry.sub_id == sub_id
                            && entry.attempt == attempt
                            && entry.state == SubState::Pending
                );
                if unconfirmed {
                    // A live socket with a dead topic never heals on its own,
                    // and resuming its session would bring the topic back as
                    // dead: start a fresh one.
                    tracing::info!(
                        target: "hermes",
                        "subscription to {topic} not confirmed, reconnecting"
                    );
                    self.end_session("subscription-unconfirmed");
                }
            }
            JobDone::ConnectFinished(socket) => self.complete_connect(socket),
            JobDone::PendingConnectFinished(epoch, socket) => {
                self.complete_pending_connect(epoch, socket);
            }
            JobDone::BaselineRefreshed(outcome) => {
                self.complete_baseline(*outcome);
            }
            JobDone::AvatarCached(id, avatar) => {
                self.channels_state.avatars_pending.drop_item(&id);
                let Some(avatar) = avatar else {
                    return;
                };
                let flags = self
                    .config
                    .channels
                    .iter()
                    .find(|channel| channel.id == id)
                    .cloned();
                if let Some(user) = self.channels_state.by_id.get_mut(&id) {
                    user.avatar = Some(avatar);
                    let view = user.view(flags.as_ref());
                    self.bus.publish(Update::ChannelUpsert(Box::new(view)));
                }
            }
            JobDone::Registry(job) => self.registry.apply(job),
            JobDone::ChatConnectFinished(generation, outcome) => {
                self.complete_chat_connect(generation, outcome);
            }
            JobDone::EmoteImageCached(image, cached) => {
                self.on_emote_image_cached(&image, cached);
            }
            JobDone::ChatEmoteSet(key, answer) => self.on_emote_set(key, answer),
            JobDone::ChatGlobalArtLoaded(art) => self.on_global_art_loaded(art),
            JobDone::ChatCosmetics(landed) => self.on_chat_cosmetics(landed),
            JobDone::ChatJoined(channel, joined) => self.on_chat_joined(channel, joined),
            JobDone::ChatSharers(sharers) => self.learn_sharers(sharers),
            JobDone::RaidAnswered(channel, result) => {
                if let Err(error) = result {
                    self.chat_notice(channel, "raid", error);
                }
            }
            JobDone::PollVoted(epoch, channel, poll_id, id, result) => {
                self.on_poll_voted(epoch, channel, &poll_id, id, result);
            }
            JobDone::ChatPredictionBetDone(channel, transaction, result) => {
                match result {
                    Ok(()) => self.spent(transaction, None),
                    Err(error) => {
                        self.not_spent(transaction);
                        self.chat_notice(channel, "bet", error);
                        // The answer may be lost and the bet placed.
                        self.spawn_points_context(channel);
                        self.start_join_query(channel);
                    }
                }
            }
            JobDone::ChatPinActionDone(channel, result) => {
                if let Err(error) = result {
                    self.chat_notice(channel, "pin action", error);
                }
            }
            JobDone::ChatEventsConnectFinished(generation, outcome) => {
                self.complete_chat_events_connect(generation, outcome);
            }
            JobDone::ChatSevenTvOwnSetsDiscovered(owner, ids) => {
                self.on_seven_tv_own_sets_discovered(owner, ids);
            }
            JobDone::ChatBttvConnectFinished(generation, outcome) => {
                self.complete_chat_bttv_connect(generation, outcome);
            }
        }
    }

    pub(crate) fn chat_notice(&self, channel: u64, what: &str, error: String) {
        tracing::info!(target: "chat", "{what} in {channel}: {error}");
        self.bus.publish(Update::ChatNotice {
            channel,
            message: error,
        });
    }

    /// Answers one request. `None` when the answer follows later, from
    /// [`Self::complete_lane_work`] or a [`JobDone::Answer`].
    async fn handle_request(
        &mut self,
        request: Request,
        conn: &mut riffle::Conn,
        asker: Asker,
    ) -> Result<Option<Response>, RpcError> {
        match request {
            Request::AddLogin { login } => {
                self.request_add_login(&login);
                Ok(Response::Ack)
            }
            Request::AddChannel(channel) => {
                self.request_add_channel(channel);
                Ok(Response::Ack)
            }
            Request::RemoveChannel(channel) => self.apply_remove_channel(channel),
            Request::VisitChannel(channel) => {
                return Ok(self.visit_channel(asker.conn, asker.request, channel));
            }
            Request::LeaveChannel(channel) => {
                self.leave_channel(asker.conn, channel);
                Ok(Response::Ack)
            }
            Request::KeepChannel(channel) => self.apply_keep_channel(channel),
            Request::SetRecordDir(dir) => {
                // An empty path is how a settings field clears itself.
                let dir = dir.filter(|dir| !dir.trim().is_empty());
                self.config.record_dir.clone_from(&dir);
                let enabled = dir.is_some();
                self.registry.set_output(dir.map(PathBuf::from));
                self.publish_config();
                self.queue_save();
                if enabled {
                    // Channels that were set to record while there was nowhere
                    // to record to.
                    self.monitor_live_channels();
                }
                Ok(Response::Ack)
            }
            Request::SetRecordDualFormat(value) => {
                self.config.record_dual_format = value;
                self.registry.set_dual_format(value);
                self.publish_config();
                self.queue_save();
                Ok(Response::Ack)
            }
            Request::SetRecordingRules(rules) => {
                self.config.recording = rules;
                self.registry.set_quality(rules.quality);
                self.rules_changed();
                Ok(Response::Ack)
            }
            Request::SetChannelRules { channel, rules } => self.apply_channel_rules(channel, rules),
            Request::SetPriorities(priorities) => {
                self.set_priorities(priorities);
                self.publish_config();
                self.queue_save();
                Ok(Response::Ack)
            }
            Request::SetRecord { channel, record } => self.apply_set_record(channel, record),
            Request::LoginStart => {
                self.start_login();
                Ok(Response::Ack)
            }
            Request::LoginCancel => {
                self.cancel_login();
                Ok(Response::Ack)
            }
            Request::Logout => {
                self.logout();
                Ok(Response::Ack)
            }
            Request::ClaimPoints { channel } => {
                self.claim_asked(channel);
                Ok(Response::Ack)
            }
            Request::ClaimDrop { id } => self.claim_drop(id).map(|()| Response::Ack),
            Request::GetRewards { channel } => {
                self.read_rewards(channel);
                Ok(Response::Ack)
            }
            Request::RedeemReward {
                channel,
                reward,
                cost,
                emote,
            } => {
                self.redeem_reward(channel, reward, cost, emote);
                Ok(Response::Ack)
            }
            Request::GetIdentity { channel } => {
                self.start_read::<Identity>(channel);
                Ok(Response::Ack)
            }
            Request::ChangeIdentity { channel, change } => {
                self.change_identity(channel, &change);
                Ok(Response::Ack)
            }
            Request::GetFollow { channel } => {
                self.read_follow(channel);
                Ok(Response::Ack)
            }
            Request::SetFollow { channel, follow } => {
                self.set_follow(channel, follow);
                Ok(Response::Ack)
            }
            Request::GetCheers { channel } => {
                self.start_read::<CheerList>(channel);
                Ok(Response::Ack)
            }
            Request::GetOwnEmotes { channel } => {
                self.read_own_emotes(channel);
                Ok(Response::Ack)
            }
            Request::GetEmotePictures { ids } => {
                self.want_emote_pictures(ids);
                Ok(Response::Ack)
            }
            Request::ClearError => {
                self.clear_error();
                Ok(Response::Ack)
            }
            Request::ApplyUpdate => {
                self.handle_apply_update();
                Ok(Response::Ack)
            }
            Request::PipelineStop { key, force } => {
                self.registry.stop_pipeline(&key, force);
                Ok(Response::Ack)
            }
            Request::RecordOnce { channel, quality } => self.apply_record_once(channel, quality),
            Request::StreamOpen { key, playback } => {
                return self.lane_request(conn, asker, key, LaneRequest::Open(playback));
            }
            Request::StreamUpdate { key, playback } => {
                return self.lane_request(conn, asker, key, LaneRequest::Update(playback));
            }
            Request::StreamClose { key } => self.stream_close(conn, key),
            Request::StreamSeek { key, target } => {
                return self.lane_request(conn, asker, key, LaneRequest::Seek(target));
            }
            Request::GetRecordings => {
                self.get_recordings(asker);
                return Ok(None);
            }
            Request::GetVods { channel } => {
                self.get_vods(asker, channel)?;
                return Ok(None);
            }
            Request::OpenVod { channel, stream_id } => {
                self.open_vod(asker, channel, stream_id)?;
                return Ok(None);
            }
            Request::GetVodPicture { channel, stream_id } => {
                self.get_vod_picture(asker, channel, stream_id);
                return Ok(None);
            }
            Request::GetPastChat {
                channel,
                stream_id,
                position_ms,
                at_ms,
            } => {
                self.get_past_chat(asker, channel, stream_id, position_ms, at_ms)?;
                return Ok(None);
            }
            Request::GetSnapshot => Ok(Response::Snapshot(Box::new(self.snapshot(&conn.lanes)))),
            Request::GetAvatar { id } => get_avatar(id).await,
            Request::GetEmoteImage { id } => crate::chat::get_emote_image(id).await,
            Request::GetPreview { channel } => return self.get_preview(asker, channel),
            Request::ChatSetRooms(channels) => {
                self.handle_chat_set_rooms(asker.conn, &channels);
                Ok(Response::Ack)
            }
            Request::ChatSend {
                channel,
                nonce,
                text,
                how,
            } => self.handle_chat_send(channel, nonce, &text, &how),
            Request::ChatPin {
                channel,
                message_id,
                duration_secs,
            } => self.handle_chat_pin(channel, &message_id, duration_secs),
            Request::ChatPinSetDuration {
                channel,
                duration_secs,
            } => self.handle_chat_pin_set_duration(channel, duration_secs),
            Request::ChatUnpin { channel } => self.handle_chat_unpin(channel),
            Request::GetChatEmotes { channel } => self.get_chat_emotes(channel),
            Request::ChatFollowThread {
                channel,
                root,
                follow,
            } => self.handle_chat_follow_thread(channel, root, follow),
            Request::PredictionPlaceBet {
                channel,
                prediction_id,
                outcome_id,
                points,
            } => self.handle_prediction_bet(channel, &prediction_id, &outcome_id, points),
            Request::PollVote {
                channel,
                poll_id,
                choice_id,
                points,
            } => self.vote_in_poll(channel, &poll_id, &choice_id, points),
            Request::RaidJoin {
                channel,
                raid_id,
                join,
            } => self.join_raid(channel, &raid_id, join),
            Request::SetThirdPartyEmotes(on) => {
                self.config.chat_third_party_emotes = on;
                self.publish_config();
                self.queue_save();
                self.chat_third_party_toggled(on);
                Ok(Response::Ack)
            }
            Request::SetSaveChat(on) => {
                self.config.save_chat = on;
                self.publish_config();
                self.queue_save();
                self.sync_chat_history();
                Ok(Response::Ack)
            }
            Request::GetChatAt { channel, at_ms } => {
                let room = self.chat_at(channel, at_ms)?;
                self.spawn_job(async move {
                    JobDone::Answer {
                        conn: asker.conn,
                        request: asker.request,
                        result: room.await,
                    }
                });
                return Ok(None);
            }
            Request::SetWatchpointsActive(on) => {
                self.set_watchpoints_active(on);
                self.publish_config();
                self.queue_save();
                Ok(Response::Ack)
            }
            Request::SetClaimDrops(on) => {
                self.config.claim_drops = on;
                self.publish_config();
                self.queue_save();
                if self.claim_finished_drops() {
                    self.publish_drops();
                }
                Ok(Response::Ack)
            }
        }
        .map(Some)
    }

    /// Answers a request for one lane, or puts it behind the one that is still
    /// being worked on.
    fn lane_request(
        &mut self,
        conn: &mut riffle::Conn,
        asker: Asker,
        key: StreamKey,
        request: LaneRequest,
    ) -> Result<Option<Response>, RpcError> {
        if let Some(work) = conn.lane_work.get_mut(&key) {
            if work.waiting.len() == LANE_WAITING_MAX {
                return Err(RpcError::Failed(
                    "too many requests wait for this stream".to_owned(),
                ));
            }
            work.waiting.push_back((asker.request, request));
            return Ok(None);
        }
        match request {
            LaneRequest::Open(playback) => self.stream_open(conn, asker, key, playback),
            LaneRequest::Update(playback) => self.stream_update(conn, &key, playback).map(Some),
            LaneRequest::Seek(target) => self.stream_seek(conn, asker, key, target),
        }
    }

    /// Fetches the preview of a live channel in its own task. It goes by the name
    /// Twitch last gave for the channel's id, so a rename is followed.
    fn get_preview(&self, asker: Asker, channel: u64) -> Result<Option<Response>, RpcError> {
        let login = self
            .channels_state
            .by_id
            .get(&channel)
            .filter(|channel| channel.live)
            .map(|channel| channel.login.clone())
            .ok_or(RpcError::NotFound)?;
        let client = Rc::clone(&self.client);
        self.spawn_job(async move {
            JobDone::Answer {
                conn: asker.conn,
                request: asker.request,
                result: crate::preview::fetch(&client, &login)
                    .await
                    .map(Response::Preview)
                    .ok_or(RpcError::NotFound),
            }
        });
        Ok(None)
    }

    fn recording_folders(&self) -> Vec<PathBuf> {
        crate::storage::folders(&self.config, self.registry.default_output())
    }

    /// Whose VODs are asked for: the channel's login now, and the sign-in.
    pub(crate) fn vod_channel(&mut self, channel: u64) -> Result<(String, Option<Auth>), RpcError> {
        let login = self
            .channels_state
            .by_id
            .get(&channel)
            .map(|channel| channel.login.clone())
            .ok_or(RpcError::NotFound)?;
        Ok((login, self.auth()))
    }

    fn answer_later(
        &self,
        asker: Asker,
        work: impl Future<Output = Result<Response, RpcError>> + 'static,
    ) {
        self.spawn_job(async move {
            JobDone::Answer {
                conn: asker.conn,
                request: asker.request,
                result: work.await,
            }
        });
    }

    fn get_vods(&mut self, asker: Asker, channel: u64) -> Result<(), RpcError> {
        let (login, auth) = self.vod_channel(channel)?;
        let live = self.channels_state.by_id.get(&channel);
        let live = live.and_then(|channel| channel.stream_id);
        let vods = Rc::clone(&self.vods);
        self.answer_later(asker, async move {
            let listed = vods.list(channel, &login, auth.as_ref(), live).await;
            vods.save();
            listed.map(Response::Vods).map_err(|error| {
                RpcError::Failed(format!("Couldn't get the VODs from Twitch: {error}"))
            })
        });
        Ok(())
    }

    fn open_vod(
        &mut self,
        asker: Asker,
        channel: u64,
        stream_id: NonZeroU64,
    ) -> Result<(), RpcError> {
        let (login, auth) = self.vod_channel(channel)?;
        let vods = Rc::clone(&self.vods);
        self.answer_later(asker, async move {
            let opened = vods.open(channel, &login, auth.as_ref(), stream_id).await;
            opened
                .map(Response::Vod)
                .map_err(|error| RpcError::Failed(vods::refusal(&error)))
        });
        Ok(())
    }

    fn get_vod_picture(&self, asker: Asker, channel: u64, stream_id: NonZeroU64) {
        let vods = Rc::clone(&self.vods);
        self.answer_later(asker, async move {
            let picture = vods.picture(channel, stream_id).await;
            picture.map(Response::Preview).ok_or(RpcError::NotFound)
        });
    }

    /// Opens the past broadcast `key` names, or says what to tell the user.
    fn open_past(
        &mut self,
        key: StreamKey,
    ) -> Result<impl Future<Output = Result<Past, String>> + 'static, RpcError> {
        let vod = match key.origin {
            Origin::Vod => Some(self.vod_channel(key.channel)?),
            Origin::Live | Origin::Recording => None,
        };
        let folders = self.recording_folders();
        let vods = Rc::clone(&self.vods);
        Ok(async move {
            let Some((login, auth)) = vod else {
                let opened = library::open(folders, key).await;
                return opened.map_err(|error| {
                    if error.kind() == io::ErrorKind::NotFound {
                        "This recording's files are gone.".to_owned()
                    } else {
                        format!("Couldn't open this recording: {error}")
                    }
                });
            };
            let opened = vods.play(&key, &login, auth.as_ref()).await;
            opened.map_err(|error| vods::refusal(&error))
        })
    }

    /// Looks through the recordings on a thread of its own.
    fn get_recordings(&self, asker: Asker) {
        let folders = self.recording_folders();
        let writing = self.registry.written_broadcasts();
        self.spawn_job(async move {
            let listed = blocking(move || library::list(&folders, &writing)).await;
            JobDone::Answer {
                conn: asker.conn,
                request: asker.request,
                result: Ok(Response::Recordings(listed)),
            }
        });
    }

    /// Runs the network half of a lane request in its own task. The loop writes
    /// the pipe and answers every other request, so it must not wait for it.
    fn start_lane_work(
        &self,
        conn: &mut riffle::Conn,
        asker: Asker,
        key: StreamKey,
        claimed: bool,
        work: impl Future<Output = LaneFound> + 'static,
    ) {
        let jobs = self.jobs_tx.clone();
        let lane = key.clone();
        let task = compio::runtime::spawn(async move {
            let found = work.await;
            let _ = jobs.send(Box::new(JobDone::Lane {
                conn: asker.conn,
                request: asker.request,
                key: lane,
                found,
            }));
        });
        conn.lane_work.insert(
            key,
            LaneWork {
                request: asker.request,
                claimed,
                waiting: VecDeque::new(),
                _task: task,
            },
        );
    }

    /// Goes on with a lane request whose network half is done, then with what
    /// the client asked of the lane meanwhile. The lane may have been closed, or
    /// the client may be gone: then nobody waits for this.
    fn complete_lane_work(
        &mut self,
        conns: &mut Conns,
        asker: Asker,
        key: &StreamKey,
        found: LaneFound,
    ) {
        let Some(conn) = conns.get_mut(&asker.conn) else {
            return;
        };
        if conn
            .lane_work
            .get(key)
            .is_none_or(|work| work.request != asker.request)
        {
            return;
        }
        let Some(LaneWork {
            claimed,
            mut waiting,
            ..
        }) = conn.lane_work.remove(key)
        else {
            return;
        };
        let mut request = asker.request;
        let mut answer = match found {
            LaneFound::Channel(playback, resolved) => self
                .registry
                .attach_resolved(key, resolved)
                .and_then(|_| self.open_attached(conn, asker, key.clone(), playback, true)),
            LaneFound::Past(playback, Ok((past, point))) => {
                conn.past.insert(key.clone(), past);
                self.finish_open(conn, key, playback, true, Some(point))
                    .map(|_| Some(Response::StreamStarted(point)))
            }
            LaneFound::Past(_, Err(error)) => Err(RpcError::Failed(error)),
            LaneFound::Open(playback, point) => self
                .finish_open(conn, key, playback, claimed, point)
                .map(Some),
            LaneFound::Seek(target, point) => self.finish_seek(conn, key, target, point).map(Some),
        };
        loop {
            if let Some(result) = answer.transpose() {
                if !conn.push(&ServerMessage::Response {
                    id: request,
                    result,
                }) {
                    self.close_conn(conns, asker.conn);
                    return;
                }
            } else {
                // More work: the rest waits for that.
                if let Some(work) = conn.lane_work.get_mut(key) {
                    work.waiting = waiting;
                }
                return;
            }
            let Some((next, ask)) = waiting.pop_front() else {
                return;
            };
            request = next;
            let asker = Asker { request, ..asker };
            answer = self.lane_request(conn, asker, key.clone(), ask);
        }
    }

    /// Attaches a lane, or updates one already attached on this connection,
    /// and starts the task that feeds it.
    ///
    /// Re-opening is idempotent: the lane set is checked before `attach`,
    /// because the registry counts claims on a pipeline and knows nothing about
    /// lanes, so a second `attach` would be a second claim that no close would
    /// ever release.
    ///
    /// `PlaybackPosition::Live` starts at the next published segment: there is
    /// nothing to align, because that segment has not arrived yet. An absolute
    /// position is a seek with no reply, so it is GOP-aligned exactly like one —
    /// the lane starts at the keyframe at or before the target, in the segment
    /// that holds it, and its producer is (re)started there.
    ///
    /// A connection whose carrier cannot send media at all is a typed refusal
    /// *before* the pipeline is attached: a lane that attached and then fed
    /// nothing would look like a live stream that produces no picture. Only a
    /// QUIC peer without DATAGRAM is that; the pipe carries class-1 frames on
    /// the connection the control plane is already using.
    ///
    /// Asking Twitch about the channel and reading the archive for the keyframe
    /// both take the network, so each is a [`LaneWork`] of its own.
    fn stream_open(
        &mut self,
        conn: &mut riffle::Conn,
        asker: Asker,
        key: StreamKey,
        playback: StreamPlayback,
    ) -> Result<Option<Response>, RpcError> {
        if conn.media(Rc::clone(&self.media_wake)).is_none() {
            return Err(quic_without_datagrams());
        }
        if conn.lanes.contains(&key) {
            return self.open_attached(conn, asker, key, playback, false);
        }
        if key.is_past() {
            let open = self.open_past(key.clone())?;
            self.start_lane_work(conn, asker, key, false, async move {
                let opened = async {
                    let past = open.await?;
                    let target_ms = match playback.position {
                        PlaybackPosition::Live => past.end_ms(),
                        PlaybackPosition::Absolute { pts_ms } => pts_ms,
                    };
                    let point = past.seek_point(target_ms).await;
                    let point = point.map_err(|error| format!("Couldn't play this: {error}"))?;
                    Ok((Rc::new(past), point))
                };
                LaneFound::Past(playback, Box::pin(opened).await)
            });
            return Ok(None);
        }
        if self.registry.attach(&key)?.is_some() {
            return self.open_attached(conn, asker, key, playback, true);
        }
        let Some(resolve) = self.registry.resolve_channel(key.channel) else {
            return Err(RpcError::NotFound);
        };
        self.start_lane_work(conn, asker, key, false, async move {
            LaneFound::Channel(playback, resolve.await)
        });
        Ok(None)
    }

    /// Opens a lane whose pipeline is claimed. `opened` says that this request
    /// claimed it, as opposed to one that opens the lane again.
    fn open_attached(
        &self,
        conn: &mut riffle::Conn,
        asker: Asker,
        key: StreamKey,
        playback: StreamPlayback,
        opened: bool,
    ) -> Result<Option<Response>, RpcError> {
        if let PlaybackPosition::Absolute { pts_ms } = playback.position
            && let Some(source) = self.lane_source(conn, &key)
        {
            self.start_lane_work(conn, asker, key, opened, async move {
                source.past_ready(pts_ms).await;
                LaneFound::Open(playback, source.seek_point(pts_ms).await)
            });
            return Ok(None);
        }
        self.finish_open(conn, &key, playback, opened, None)
            .map(Some)
    }

    /// What feeds `key`'s lane, or will: a past broadcast it has open, or else the
    /// pipeline.
    fn lane_source(&self, conn: &riffle::Conn, key: &StreamKey) -> Option<LaneSource> {
        if let Some(past) = conn.past.get(key) {
            return Some(LaneSource::Past(Rc::clone(past)));
        }
        self.registry
            .runtime(&conn.lanes.source(key))
            .map(LaneSource::Pipeline)
    }

    fn lane_place(&self, conn: &riffle::Conn, key: &StreamKey) -> Option<LanePlace> {
        self.lane_source(conn, key).map(|source| source.place())
    }

    /// Places the lane and starts its producer, at `point` if there is one.
    fn finish_open(
        &self,
        conn: &mut riffle::Conn,
        key: &StreamKey,
        playback: StreamPlayback,
        opened: bool,
        point: Option<StreamStarted>,
    ) -> Result<Response, RpcError> {
        let now = Instant::now();
        let place = self.lane_place(conn, key);
        let current_ms = conn.lanes.handle(key).map(|handle| handle.playhead_ms(now));
        let buffer_ms = u64::from(
            playback
                .buffer_ms
                .clamp(crate::lane::MIN_BUFFER_MS, crate::lane::MAX_BUFFER_MS),
        );
        let target_ms = position_of(playback.position, place, current_ms, buffer_ms);
        let live_edge_ms = place.and_then(|place| place.position_ms);
        // The estimate starts where the daemon will actually serve, so a starved
        // check and the push rule agree with the first access unit.
        let position_ms = point.map_or(target_ms, |point| point.start_pts_ms);
        conn.lanes
            .open(key.clone(), playback, position_ms, live_edge_ms, now);
        if opened {
            conn.lanes.set_ladder(key, self.registry.ladder(key));
            if point.is_none() {
                self.begin_lower(conn, key);
            }
        }
        if let Some(point) = point {
            conn.lanes.begin_at(
                key,
                Start {
                    sequence: point.start_sequence,
                    pts_ms: point.start_pts_ms,
                },
                live_edge_ms,
                now,
            );
        }
        pace(conn, key, position_ms);
        // A fresh lane needs a producer; so does one re-opened at an absolute
        // position, because where it starts moved.
        if (opened || point.is_some())
            && let Err(error) = self.start_producer(conn, key)
        {
            self.release_lane(conn, key);
            return Err(error);
        }
        if !Self::push_lane(conn, key, now, place) {
            return Err(RpcError::Disconnected);
        }
        Ok(Response::Ack)
    }

    /// Has a lane that was just opened begin in the quality it has a use for,
    /// before anything of a better one is fetched.
    fn begin_lower(&self, conn: &mut riffle::Conn, key: &StreamKey) {
        let Some(rung) = conn.lanes.needs_less(key) else {
            return;
        };
        let Some(id) = conn.lanes.rung_id(key, rung) else {
            return;
        };
        if let Some(lower) = self.registry.attach_rendition(key, id)
            && let Some(left) = conn.lanes.begin_lower(key, lower, rung)
        {
            self.registry.detach(&left);
        }
    }

    /// Starts, or restarts, what reads `key`'s pipeline for the lane.
    fn start_producer(&self, conn: &mut riffle::Conn, key: &StreamKey) -> Result<(), RpcError> {
        // The one that was changing the quality is replaced.
        self.stop_switch(conn, key);
        let Some(media) = conn.media(Rc::clone(&self.media_wake)) else {
            return Err(quic_without_datagrams());
        };
        let Some(handle) = conn.lanes.handle(key) else {
            return Err(RpcError::NotFound);
        };
        let wake = Rc::clone(&self.media_wake);
        if let Some(past) = conn.past.get(key).cloned() {
            conn.start_past(key.clone(), handle, past, Rc::new(media), wake);
            return Ok(());
        }
        let consumer = self
            .registry
            .runtime(&conn.lanes.source(key))
            .and_then(|runtime| runtime.lane_consumer());
        let started = consumer.is_some_and(|consumer| {
            conn.start_lane(key.clone(), handle, consumer, Rc::new(media), wake)
        });
        if started {
            Ok(())
        } else {
            Err(RpcError::Failed(
                "the stream stopped before it could be played".to_owned(),
            ))
        }
    }

    /// The periodic correction. A key this connection never opened is
    /// `NotFound`: an update states where a lane is, it does not attach one.
    fn stream_update(
        &self,
        conn: &mut riffle::Conn,
        key: &StreamKey,
        playback: StreamPlayback,
    ) -> Result<Response, RpcError> {
        if !conn.lanes.contains(key) {
            return Err(RpcError::NotFound);
        }
        let now = Instant::now();
        let place = self.lane_place(conn, key);
        let current_ms = conn.lanes.handle(key).map(|handle| handle.playhead_ms(now));
        let buffer_ms = u64::from(
            playback
                .buffer_ms
                .clamp(crate::lane::MIN_BUFFER_MS, crate::lane::MAX_BUFFER_MS),
        );
        // A live lane's estimate also trails the producer's own sent
        // frontier by one buffer: the window's edge can lag what the
        // producer already sent (segments dispatch to consumers before
        // the window publishes them), and anchoring to the lagging edge
        // balloons `ahead` and pauses the producer for the whole lag.
        // `position_of` already never moves the estimate backward, so
        // seeding `current` with the sent frontier keeps the estimate
        // glued to `sent - buffer` whenever the window lags behind it.
        let current_ms = match playback.position {
            PlaybackPosition::Live => {
                let sent_ms = conn.lanes.handle(key).map_or(0, |handle| handle.sent_ms());
                Some(
                    current_ms
                        .unwrap_or(0)
                        .max(sent_ms.saturating_sub(buffer_ms)),
                )
            }
            PlaybackPosition::Absolute { .. } => current_ms,
        };
        let position_ms = position_of(playback.position, place, current_ms, buffer_ms);
        let live_edge_ms = place.and_then(|place| place.position_ms);
        let (dropped_video, dropped_audio, sent_ms, ahead_ms) =
            conn.lanes.handle(key).map_or((0, 0, 0, 0), |handle| {
                (
                    handle.dropped_video(),
                    handle.dropped_audio(),
                    handle.sent_ms(),
                    handle.buffered_ahead_ms(now),
                )
            });
        tracing::debug!(
            target: "media",
            channel = key.channel,
            position_ms,
            live_edge_ms,
            dropped_video,
            dropped_audio,
            sent_ms,
            ahead_ms,
            media_failed = conn.media_failed(),
            "stream update"
        );
        conn.lanes
            .open(key.clone(), playback, position_ms, live_edge_ms, now);
        pace(conn, key, position_ms);
        if !Self::push_lane(conn, key, now, place) {
            return Err(RpcError::Disconnected);
        }
        Ok(Response::Ack)
    }

    /// Closes a lane, stops its producer and releases its claim. Closing twice
    /// is an ack, not an error: the lane is simply not there any more.
    fn stream_close(&self, conn: &mut riffle::Conn, key: StreamKey) -> Result<Response, RpcError> {
        // What was asked before the close has nothing left to happen to.
        if let Some(work) = conn.lane_work.remove(&key) {
            if work.claimed {
                self.registry.detach(&key);
            }
            let waiting = work.waiting.into_iter().map(|(request, _)| request);
            for id in std::iter::once(work.request).chain(waiting) {
                if !conn.push(&ServerMessage::Response {
                    id,
                    result: Ok(Response::Ack),
                }) {
                    return Err(RpcError::Disconnected);
                }
            }
        }
        if self.release_lane(conn, &key)
            && !conn.push(&ServerMessage::Update(Update::LaneRemove(key)))
        {
            return Err(RpcError::Disconnected);
        }
        Ok(Response::Ack)
    }

    /// Answers where the daemon will start serving, and moves the lane there.
    ///
    /// The answer is a keyframe, not the target: the last video keyframe at or
    /// before the target in the retained window, plus the playlist sequence of
    /// the segment that holds it. The lane's estimate moves to that keyframe and
    /// its producer is restarted from that segment, so the first access unit the
    /// client receives is the one the answer named.
    ///
    /// A target older than the window is clamped forward to the window's oldest
    /// segment and reported as `trimmed`, because the daemon cannot serve what it
    /// no longer retains. A gap between the served start and the target is the
    /// client's to discard, exactly as on a forward seek.
    ///
    /// [`LaneState::Starved`]: siphon_shared::riffle::LaneState::Starved
    fn stream_seek(
        &self,
        conn: &mut riffle::Conn,
        asker: Asker,
        key: StreamKey,
        target: PlaybackPosition,
    ) -> Result<Option<Response>, RpcError> {
        if !conn.lanes.contains(&key) {
            return Err(RpcError::NotFound);
        }
        let Some(source) = self.lane_source(conn, &key) else {
            return Err(RpcError::Failed(
                "the stream stopped before the seek could be served".to_owned(),
            ));
        };
        // A seek to live means the edge itself, not a buffer behind it.
        let target_ms = position_of(target, Some(source.place()), None, 0);
        self.start_lane_work(conn, asker, key, false, async move {
            if matches!(target, PlaybackPosition::Absolute { .. }) {
                source.past_ready(target_ms).await;
            }
            LaneFound::Seek(target, source.seek_point(target_ms).await)
        });
        Ok(None)
    }

    /// Moves the lane to where its seek begins.
    fn finish_seek(
        &self,
        conn: &mut riffle::Conn,
        key: &StreamKey,
        target: PlaybackPosition,
        point: Option<StreamStarted>,
    ) -> Result<Response, RpcError> {
        let now = Instant::now();
        let place = self.lane_place(conn, key);
        // A pipeline that retains nothing yet has no keyframe to name. The
        // answer is where it will start, and it is a clamp: the target was not
        // honored as asked.
        let started = point.unwrap_or_else(|| StreamStarted {
            start_pts_ms: position_of(target, place, None, 0),
            start_sequence: place.and_then(|place| place.sequence).unwrap_or(0),
            trimmed: true,
        });
        let start = Start {
            sequence: started.start_sequence,
            pts_ms: started.start_pts_ms,
        };
        let live_edge_ms = place.and_then(|place| place.position_ms);
        if !conn.lanes.begin_at(key, start, live_edge_ms, now) {
            return Err(RpcError::NotFound);
        }
        pace(conn, key, start.pts_ms);
        self.start_producer(conn, key)?;
        if !Self::push_lane(conn, key, now, place) {
            return Err(RpcError::Disconnected);
        }
        Ok(Response::StreamStarted(started))
    }

    /// Stops a lane and releases what it claims. `false` when it was not
    /// attached.
    fn release_lane(&self, conn: &mut riffle::Conn, key: &StreamKey) -> bool {
        self.stop_switch(conn, key);
        let source = conn.lanes.source(key);
        if !conn.lanes.remove(key) {
            return false;
        }
        conn.stop_lane(key);
        if conn.past.remove(key).is_none() {
            self.registry.detach(&source);
        }
        true
    }

    /// Looks after the qualities of every connection's adaptive lanes: see
    /// [`crate::adapt`].
    fn adapt(&self, conns: &mut Conns) {
        let now = Instant::now();
        for conn in conns.values_mut() {
            if !conn.lanes.adapts() {
                continue;
            }
            let moving: Vec<(StreamKey, Instant)> = conn
                .lanes
                .switching()
                .map(|(key, since)| (key.clone(), since))
                .collect();
            for (key, since) in moving {
                let late = now.saturating_duration_since(since) > SWITCH_LIMIT;
                if !self.finish_switch(conn, &key) && late {
                    warn!(
                        channel = key.channel,
                        "daemon: the other quality never came"
                    );
                    self.stop_switch(conn, &key);
                    conn.adapt.switch_failed(now);
                }
            }
            let switching = conn.lanes.switching().next().is_some();
            let loads = conn.lanes.loads(now);
            // The pipe has no link to measure: it is as fast as this machine.
            let actions = match conn.sender().and_then(MediaSender::link) {
                Some(link) => conn.adapt.tick(now, link, &loads, switching),
                None => refit(&loads),
            };
            for action in actions {
                match action {
                    Action::Switch { key, rung, urgent } => {
                        // One that is being placed is not disturbed, and the
                        // next pass asks again.
                        if !conn.lane_work.contains_key(&key)
                            && !self.start_switch(conn, &key, rung, urgent, now)
                        {
                            conn.adapt.switch_failed(now);
                        }
                        conn.lanes.forgive_debts(now);
                    }
                    Action::Probe { bytes } => {
                        if let Some(sender) = conn.sender() {
                            sender.probe(bytes);
                        }
                    }
                    Action::StopProbe => {
                        if let Some(sender) = conn.sender() {
                            sender.stop_probe();
                        }
                    }
                }
            }
        }
    }

    /// Has a lane go on with another rung of its ladder. It claims both
    /// pipelines until it has.
    fn start_switch(
        &self,
        conn: &mut riffle::Conn,
        key: &StreamKey,
        rung: usize,
        urgent: bool,
        now: Instant,
    ) -> bool {
        let Some(id) = conn.lanes.rung_id(key, rung) else {
            return false;
        };
        let source = conn.lanes.source(key);
        let Some(next) = self.registry.attach_rendition(&source, id) else {
            return false;
        };
        let consumer = self
            .registry
            .runtime(&next)
            .and_then(|runtime| runtime.lane_consumer());
        let started = consumer.is_some_and(|consumer| {
            conn.switch_lane(key, consumer, Rc::clone(&self.media_wake), urgent)
        });
        if !started {
            self.registry.detach(&next);
            return false;
        }
        info!(
            channel = key.channel,
            quality = ?next.quality,
            urgent,
            "daemon: a lane changes its quality"
        );
        conn.lanes.switch_begins(key, next, rung, urgent, now);
        true
    }

    /// Lets go of the pipeline a lane has left. `false` when it is still on it,
    /// or was not leaving.
    fn finish_switch(&self, conn: &mut riffle::Conn, key: &StreamKey) -> bool {
        if !conn.take_switched(key) {
            return false;
        }
        if let Some(left) = conn.lanes.switch_done(key) {
            self.registry.detach(&left);
        }
        let place = self.registry.place(&conn.lanes.source(key));
        // A connection that is full is closed by its next message.
        Self::push_lane(conn, key, Instant::now(), place);
        true
    }

    /// Leaves a lane on the pipeline that feeds it, if it was changing to
    /// another.
    fn stop_switch(&self, conn: &mut riffle::Conn, key: &StreamKey) {
        if self.finish_switch(conn, key) {
            return;
        }
        conn.cancel_switch(key);
        if let Some(next) = conn.lanes.switch_ends(key) {
            self.registry.detach(&next);
        }
    }

    /// Writes one lane row straight to the owning connection's queue.
    ///
    /// The update bus broadcasts the same encoded bytes to every client, so a
    /// lane update must never be published there: it would leak this
    /// connection's lanes into every other UI. Everything the bus carries is
    /// daemon-wide and identical for every connection; a lane is neither.
    fn push_lane(
        conn: &riffle::Conn,
        key: &StreamKey,
        now: Instant,
        place: Option<LanePlace>,
    ) -> bool {
        let window_start_ms = place.and_then(|place| place.window_start_ms);
        let Some(view) = conn.lanes.view(key, now, window_start_ms) else {
            return true;
        };
        conn.push(&ServerMessage::Update(Update::Lane(view)))
    }

    /// Snapshot built on demand from app state, the registry and metrics.
    ///
    /// `lanes` is the asking connection's own set: lanes are per connection, so
    /// there is no global list to read here.
    #[must_use]
    /// The row of a followed channel, also before Twitch has described it.
    pub(crate) fn channel_view(&self, channel: &siphon_shared::riffle::Channel) -> ChannelView {
        if let Some(detail) = self.channels_state.by_id.get(&channel.id) {
            return detail.view(Some(channel));
        }
        ChannelView {
            id: channel.id,
            followed: true,
            login: channel.login.clone(),
            display_name: channel
                .display_name
                .clone()
                .unwrap_or_else(|| channel.login.clone()),
            chat_color: gql::fallback_color(channel.id),
            avatar: None,
            live: false,
            title: None,
            game: None,
            viewers: None,
            collaboration_viewers: None,
            stream_start_ms: None,
            last_live_ms: None,
            stream_id: None,
            error: None,
            missing: channel.presence == Presence::Missing,
            record: channel.record,
            points: None,
        }
    }

    pub fn snapshot(&self, lanes: &Lanes) -> Snapshot {
        let mut channels = Vec::with_capacity(self.config.channels.len());
        for channel in &self.config.channels {
            channels.push(self.channel_view(channel));
        }
        channels.extend(self.visited().map(|detail| detail.view(None)));
        Snapshot {
            config: self.config.clone(),
            conn: self.conn,
            channels,
            pending: self.channels_state.pending.clone(),
            pipelines: self.registry.views(),
            lanes: lanes.views(Instant::now(), |key| self.registry.window_start_ms(key)),
            logs: self.bus.logs(),
            error: self.error.clone(),
            update: self.updates.offer.as_ref().map(update::update_view),
            auth: self.login_state.view.clone(),
            chat_rooms: self.chat_snapshot_rooms(),
            drops: self.drops.view(),
            bits: self.rewards.bits,
        }
    }

    pub fn publish_config(&self) {
        self.bus.publish(Update::Config(self.config.clone()));
    }

    pub fn publish_pending(&self) {
        self.bus
            .publish(Update::Pending(self.channels_state.pending.clone()));
    }

    pub fn set_error(&mut self, message: impl Into<String>) {
        let message = message.into();
        tracing::info!(target: "app", "{message}");
        self.bus
            .log(LogLevel::Error, LogSource::App, message.clone());
        self.error = Some(message.clone());
        self.bus.publish(Update::Error(Some(message)));
    }

    pub fn clear_error(&mut self) {
        // Always publish the clear: the registry and other spawned tasks
        // publish `Error` straight onto the bus without going through
        // `set_error`, so `self.error` can be `None` while the banner is up
        // — and a Dismiss that publishes nothing leaves it undismissible.
        self.error = None;
        self.bus.publish(Update::Error(None));
        // A channel's own resolve failure is not the global banner: a failed
        // refresh writes it on the row, and only the next success or this
        // explicit clear takes it off. Publishing the view without clearing
        // would leave a warning stuck on an otherwise healthy channel.
        let stale: Vec<u64> = self
            .channels_state
            .by_id
            .iter()
            .filter(|(_, detail)| detail.error.is_some())
            .map(|(&id, _)| id)
            .collect();
        for id in stale {
            let config = self.channel_config(id);
            if let Some(detail) = self.channels_state.by_id.get_mut(&id) {
                detail.error = None;
                self.bus.publish(Update::ChannelUpsert(Box::new(
                    detail.view(config.as_ref()),
                )));
            }
        }
    }

    /// Re-reads `peers.json` and `pairing.json` into the verifier's snapshot.
    ///
    /// The verifier cannot read a file — rustls calls it synchronously on this
    /// thread — so this tick is what makes the files live: an operator's edit to
    /// `peers.json` takes effect within a second, and revoking a device no
    /// longer needs a restart. `compio::fs`, never `std::fs`: this is the
    /// reactor.
    ///
    /// A file that does not parse keeps the previous snapshot. An edit in
    /// progress must not revoke every client, and a malformed allowlist is
    /// already an error at startup, where the operator is looking.
    pub(crate) fn refresh_trust(&mut self) {
        // The tick can be much faster than a second (a live connection's
        // keepalive and telemetry deadlines are shorter), so the snapshot has
        // its own due time rather than being re-read on every deadline.
        let due = |at: &mut Instant| Instant::now() >= *at;
        let Some(trust) = self.trust_state.trust.clone() else {
            return;
        };
        // The end of the read sets the next one.
        if self.trust_state.refresh_at.take_if(due).is_none() {
            return;
        }
        let shared = self.trust_state.shared.clone();
        self.trust_state.files.spawn(&self.jobs_tx, async move {
            JobDone::TrustRefreshed(trust.refresh(&shared).await)
        });
    }

    /// Writes changed credentials to disk, after any earlier change.
    pub(crate) fn store_credentials(
        &mut self,
        change: CredentialChange,
        write: impl Future<Output = Result<(), crate::auth::StoreError>> + 'static,
    ) {
        self.login_state.files.spawn(&self.jobs_tx, async move {
            JobDone::CredentialsStored(change, write.await)
        });
    }

    /// Publishes telemetry, so a UI showing live counters updates without polling.
    pub(crate) fn publish_telemetry(&mut self) {
        self.telemetry_at = Instant::now() + crate::constants::TELEMETRY_INTERVAL;
        let views = self.registry.views();
        for view in &views {
            if !self.published_pipelines.contains(view) {
                self.bus.publish(Update::PipelineUpsert(view.clone()));
            }
        }
        for old in &self.published_pipelines {
            if !views.iter().any(|view| view.key == old.key) {
                self.bus.publish(Update::PipelineRemove(old.key.clone()));
            }
        }
        self.published_pipelines = views;
    }

    pub fn publish_conn_health(&mut self) {
        let conn = if self.hermes_state.socket.welcomed() {
            ConnHealth::Connected
        } else {
            ConnHealth::Connecting
        };
        self.conn = conn;
        self.bus.publish(Update::Conn(conn));
    }

    pub fn publish_no_channels(&mut self) {
        self.conn = ConnHealth::NoChannels;
        self.bus.publish(Update::Conn(ConnHealth::NoChannels));
    }

    pub(crate) fn queue_save(&mut self) {
        if self.save.queue() {
            self.spawn_save();
        }
    }

    /// Whether a save of the config or the credentials is still running or owed.
    pub(crate) fn saving(&self) -> bool {
        matches!(self.save, Save::Running { .. }) || self.login_state.files.busy()
    }

    fn spawn_save(&self) {
        let stored = crate::config::Stored {
            config: self.config.clone(),
            private: self.private.clone(),
        };
        let path = self.config_path.clone();
        self.spawn_job(
            async move { JobDone::SaveFinished(crate::config::save(&path, stored).await) },
        );
    }

    /// Publishes one transition, with the row as it stands.
    ///
    /// A notification is an edge, and `ChannelUpsert` is coalesced per channel,
    /// so the event carries the whole view rather than relying on the update
    /// that accompanies it. The client applies its own switches and word filter.
    pub(crate) fn publish_event(
        &self,
        kind: StreamEventKind,
        previous: Option<String>,
        view: ChannelView,
    ) {
        // Nobody asked to hear about a channel that is only open.
        if !view.followed {
            return;
        }
        self.bus.publish(Update::StreamEvent(Box::new(StreamEvent {
            kind,
            at_ms: now_ms(),
            previous,
            view: Box::new(view),
        })));
    }

    /// Validates an add request and queues the single resolve. Duplicates,
    /// in-flight resolves and empty input are ignored without touching disk.
    pub fn request_add_login(&mut self, login: &str) {
        let login = login.trim().to_lowercase();
        if login.chars().count() > 25 {
            self.set_error("a Twitch login is at most 25 characters");
            return;
        }
        if login.is_empty()
            || self
                .config
                .channels
                .iter()
                .any(|channel| channel.login.eq_ignore_ascii_case(&login))
            || self
                .channels_state
                .pending
                .iter()
                .any(|pending| pending.eq_ignore_ascii_case(&login))
        {
            return;
        }
        self.channels_state.pending.push(login.clone());
        self.clear_error();
        self.publish_pending();
        let client = Rc::clone(&self.client);
        let client_id = self.client_id.clone();
        self.spawn_job(async move {
            let result = gql::fetch_channel(&client, client_id.as_deref(), &login).await;
            JobDone::AddResolved(login, Box::new(result))
        });
    }

    /// Follows a channel by its id, under whatever login it has now.
    fn request_add_channel(&mut self, id: u64) {
        self.clear_error();
        let client = Rc::clone(&self.client);
        let client_id = self.client_id.clone();
        self.spawn_job(async move {
            let result = gql::fetch_channels(&client, client_id.as_deref(), &[id]).await;
            JobDone::ChannelFound(id, result)
        });
    }

    fn complete_add_channel(&mut self, id: u64, result: Result<gql::FetchedChannels, GqlError>) {
        match result {
            Ok(fetched) => {
                self.report_impossibles(fetched.impossibles);
                match fetched.users.into_iter().find(|user| user.id == id) {
                    Some(user) => self.follow(user),
                    None => self.set_error(format!("Twitch no longer returns channel {id}")),
                }
            }
            Err(error) => {
                tracing::info!(target: "config", "channel resolution failed: {error}");
                self.set_error(format!("failed to add channel {id} again: {error}"));
            }
        }
    }

    pub(crate) fn complete_add_login(
        &mut self,
        login: &str,
        result: Result<gql::FetchedChannel, GqlError>,
    ) {
        if !self
            .channels_state
            .pending
            .iter()
            .any(|pending| pending.eq_ignore_ascii_case(login))
        {
            return;
        }
        self.channels_state
            .pending
            .retain(|pending| !pending.eq_ignore_ascii_case(login));
        self.publish_pending();
        match result {
            Ok(fetched) => {
                let gql::FetchedChannel { user, impossibles } = fetched;
                self.report_impossibles(impossibles);
                if let Some(user) = user {
                    tracing::info!(
                        target: "config",
                        "resolved {} to id {} ({})",
                        login,
                        user.id,
                        user.display_name
                    );
                    self.follow(user);
                } else {
                    tracing::info!(
                        target: "config",
                        "gql returned no channel named {login}, is it a typo?"
                    );
                    self.set_error(format!("channel {login} not found"));
                }
            }
            Err(error) => {
                tracing::info!(target: "config", "channel resolution failed: {error}");
                self.set_error(format!("failed to resolve {login}: {error}"));
            }
        }
    }

    /// Adds a channel to the followed ones, unless it is there.
    fn follow(&mut self, user: ChannelDetail) {
        if self
            .config
            .channels
            .iter()
            .any(|existing| existing.id == user.id)
        {
            return;
        }
        let id = user.id;
        self.bus.log(
            LogLevel::Info,
            LogSource::Channel,
            format!("added {} ({})", user.login, id),
        );
        self.config.channels.push(siphon_shared::riffle::Channel {
            rules: ChannelRules::default(),
            login: user.login.clone(),
            id,
            display_name: Some(user.display_name.clone()),
            record: false,
            presence: Presence::Found,
        });
        self.publish_config();
        self.track_channel(user);
        self.queue_save();
        self.ensure_subs(id);
        self.sync_channels();
        if self.hermes_state.socket.welcomed() {
            self.subscribe_channel(id);
        }
    }

    fn apply_remove_channel(&mut self, channel: u64) -> Result<Response, RpcError> {
        let Some(index) = self
            .config
            .channels
            .iter()
            .position(|candidate| candidate.id == channel)
        else {
            return Err(RpcError::NotFound);
        };
        let removed = self.config.channels.remove(index);
        self.registry.set_record(removed.id, false);
        self.visits.forget(channel);
        self.sync_channels();
        self.bus.log(
            LogLevel::Info,
            LogSource::Channel,
            format!("removed {} ({})", removed.login, removed.id),
        );
        self.channels_state.unseen.drop_item(&channel);
        let removed = self.drop_channel(channel);
        self.hermes_state.pending_unsubscribes.extend(removed);
        self.publish_config();
        self.bus.publish(Update::ChannelRemove(channel));
        self.queue_save();
        Ok(Response::Ack)
    }

    /// The user keeps a channel Twitch no longer returns.
    fn apply_keep_channel(&mut self, channel: u64) -> Result<Response, RpcError> {
        if self.set_presence(channel, Presence::Kept) {
            Ok(Response::Ack)
        } else {
            Err(RpcError::NotFound)
        }
    }

    /// Stores whether Twitch knows a followed channel and publishes its row.
    /// `false` when the channel is not followed.
    pub(crate) fn set_presence(&mut self, id: u64, presence: Presence) -> bool {
        let Some(channel) = self.config.channels.iter_mut().find(|c| c.id == id) else {
            return false;
        };
        if channel.presence != presence {
            channel.presence = presence;
            let channel = channel.clone();
            let view = self.channel_view(&channel);
            self.publish_config();
            self.bus.publish(Update::ChannelUpsert(Box::new(view)));
            self.queue_save();
        }
        true
    }

    fn apply_record_once(
        &self,
        channel: u64,
        quality: Option<siphon_shared::riffle::QualityRef>,
    ) -> Result<Response, RpcError> {
        if !self.config.channels.iter().any(|known| known.id == channel) {
            return Err(RpcError::NotFound);
        }
        if !self.registry.can_record(channel) {
            return Err(RpcError::Failed(
                "recording needs an output directory".to_owned(),
            ));
        }
        self.registry.record_once(StreamKey::new(channel, quality));
        Ok(Response::Ack)
    }

    /// Mirrors the followed and the visited channels onto the registry's table.
    pub(crate) fn sync_channels(&self) {
        let mut channels = self.config.channels.clone();
        channels.extend(self.visited().map(|detail| siphon_shared::riffle::Channel {
            login: detail.login.clone(),
            id: detail.id,
            display_name: Some(detail.display_name.clone()),
            ..Default::default()
        }));
        self.registry.sync_channels(&channels);
    }

    fn apply_set_record(&mut self, channel: u64, record: bool) -> Result<Response, RpcError> {
        let Some(entry) = self
            .config
            .channels
            .iter_mut()
            .find(|candidate| candidate.id == channel)
        else {
            return Err(RpcError::NotFound);
        };
        entry.record = record;
        let flags = entry.clone();
        let login = flags.login.clone();
        self.publish_config();
        self.publish_channel_flags(&flags);
        self.queue_save();
        self.bus.log(
            LogLevel::Info,
            LogSource::Channel,
            format!(
                "recording {} for {login}",
                if record { "enabled" } else { "disabled" }
            ),
        );
        if record && !self.registry.can_record(channel) {
            // The preference is kept, and choosing a directory starts it.
            self.sync_channels();
            self.set_error("recording needs an output directory");
        } else {
            self.registry.set_record(channel, record);
        }
        Ok(Response::Ack)
    }

    fn apply_channel_rules(
        &mut self,
        channel: u64,
        mut rules: ChannelRules,
    ) -> Result<Response, RpcError> {
        // An empty path is how a settings field clears itself.
        rules.folder = rules.folder.filter(|folder| !folder.trim().is_empty());
        let Some(entry) = self.config.channels.iter_mut().find(|c| c.id == channel) else {
            return Err(RpcError::NotFound);
        };
        entry.rules.clone_from(&rules);
        let could_record = self.registry.can_record(channel);
        self.registry.set_rules(channel, rules);
        self.rules_changed();
        if !could_record && self.registry.can_record(channel) {
            // It was set to record while there was nowhere to record to.
            self.monitor_live_channels();
        }
        Ok(Response::Ack)
    }

    fn rules_changed(&mut self) {
        self.storage.reschedule();
        self.publish_config();
        self.queue_save();
    }

    /// Re-sends one channel row after a switch moved, so a controlled toggle
    /// in the UI follows the backend rather than snapping back.
    fn publish_channel_flags(&self, flags: &siphon_shared::riffle::Channel) {
        if let Some(detail) = self.channels_state.by_id.get(&flags.id) {
            self.bus
                .publish(Update::ChannelUpsert(Box::new(detail.view(Some(flags)))));
        }
    }
}

/// The position a lane is at from what it reported.
///
/// `Live` is the pipeline's edge at that moment: the client cannot name a
/// number it does not have, so the daemon resolves it. When the pipeline
/// has no place yet — nothing published, or parked with its window
/// dropped while this lane's producer is paused — `Live` keeps the
/// lane's current estimate instead of zeroing it: zero would strand the
/// producer Paused against a playhead that then takes the whole
/// broadcast to catch up. (A producer anchoring at its first access unit
/// is what establishes the estimate a cold open starts from.)
fn position_of(
    position: PlaybackPosition,
    place: Option<LanePlace>,
    current_ms: Option<u64>,
    buffer_ms: u64,
) -> u64 {
    match position {
        // A live client consumes from the tail of its buffer, not at the
        // edge: anchoring at the edge itself makes every heartbeat jump
        // the playhead to the newest segment end, past access units the
        // producer has not sent yet — which then read as superseded and
        // drop whole (measured: 540 video AUs at the first heartbeat).
        // Anchoring one buffer behind the edge keeps the estimate
        // continuous while the push rule still forwards on arrival.
        PlaybackPosition::Live => {
            let current_ms = current_ms.unwrap_or(0);
            let edge_ms = place.and_then(|place| place.position_ms);
            edge_ms.map_or(current_ms, |edge_ms| {
                edge_ms
                    .saturating_sub(buffer_ms)
                    // Never move the estimate backward: the window's edge can
                    // lag what the producer already sent (segments dispatch
                    // to consumers before the window publishes them), and a
                    // backward re-anchor balloons `ahead` and pauses the
                    // producer for the whole regression (measured: 20 s).
                    .max(current_ms)
            })
        }
        PlaybackPosition::Absolute { pts_ms } => pts_ms,
    }
}

/// Paces a lane that plays a past broadcast from `position_ms`, on the clock
/// that the broadcast has for that.
fn pace(conn: &riffle::Conn, key: &StreamKey, position_ms: u64) {
    if let Some(past) = conn.past.get(key)
        && let Some(handle) = conn.lanes.handle(key)
    {
        handle.pace_from(past.paced_ms(position_ms));
    }
}

/// The refusal a QUIC connection that never negotiated DATAGRAM gets.
fn quic_without_datagrams() -> RpcError {
    RpcError::NoMediaCarrier("this connection did not negotiate QUIC DATAGRAM".to_owned())
}

#[cfg(all(test, not(miri)))]
pub mod tests {

    use super::*;
    use crate::arena::ArenaSet;
    use crate::gql::ChannelDetail;
    use crate::registry::Options as RegistryOptions;
    use crate::registry::Recording;

    pub fn app() -> App {
        let (downloaders, _downloaders_rx) = kanal::bounded(1);
        let (_accept, accept_rx) = kanal::unbounded();
        let (jobs_tx, jobs_rx) = kanal::unbounded();
        App::new(AppInit {
            config: Config::default(),
            private: crate::config::Private::default(),
            config_path: std::env::temp_dir().join("siphon-test-config.json"),
            broadcasts_path: None,
            chat_history_path: None,
            client: Rc::new(Client::new()),
            registry: Registry::new(
                Rc::new(Client::new()),
                Rc::new(ArenaSet::new()),
                downloaders.to_async(),
                RegistryOptions {
                    client_id: None,
                    device_id: None,
                    recording: Recording {
                        output: None,
                        dual_format: false,
                        quality: siphon_shared::settings::PreferredQuality::Source,
                    },
                    notify: None,
                    keep_runs: false,
                },
                Bus::new(),
                jobs_tx.clone(),
            ),
            bus: Bus::new(),
            accept: accept_rx.to_async(),
            jobs: jobs_rx.to_async(),
            jobs_tx,
            client_id: None,
            trust: None,
            trust_shared: SharedTrust::default(),
        })
    }

    pub fn channel(id: u64, login: &str) -> ChannelDetail {
        ChannelDetail {
            id,
            login: login.to_owned(),
            display_name: login.to_owned(),
            chat_color: siphon_shared::riffle::ChatColor::Twitch(0x00ff_0000),
            profile_image_url: String::new(),
            avatar: None,
            stream_id: None,
            last_stream_id: None,
            live_announced: false,
            announced_stream_id: None,
            stream_title: None,
            stream_start: None,
            last_live: None,
            viewers: None,
            collaboration_viewers: None,
            game: None,
            live: false,
            error: None,
            points_streak: None,
            points_due: false,
            points_credited: false,
            points_claim: false,
            points_balance: None,
        }
    }

    /// A job that finishes in the same pass as another event must survive that
    /// event winning: a startup baseline lost to a client connecting left the
    /// daemon following no channels until it was restarted.
    #[test]
    fn a_job_finishing_beside_another_event_is_kept() {
        compio::runtime::Runtime::new().unwrap().block_on(async {
            let (tx, rx) = kanal::unbounded();
            let rx = rx.to_async();
            let (wake, woken) = futures_util::future::abortable(std::future::pending::<()>());
            let mut ops: FuturesUnordered<Op> = FuturesUnordered::new();
            ops.push(Box::pin(async move {
                let _ = wake.await;
                Event::Bus
            }));
            ops.push(job_op(&rx));
            assert!(
                futures_util::future::poll_immediate(ops.next())
                    .await
                    .is_none(),
                "nothing is ready, so both ops are armed"
            );

            woken.abort();
            tx.send(Box::new(JobDone::SaveFinished(Ok(()))))
                .expect("send");

            let mut jobs = 0;
            let mut others = 0;
            for _ in 0..2 {
                // A fresh `next` each time, as every loop pass makes one.
                match futures_util::future::poll_immediate(ops.next()).await {
                    Some(Some(Event::Job(Some(_)))) => jobs += 1,
                    Some(Some(Event::Bus)) => others += 1,
                    _ => panic!("both events are ready"),
                }
            }
            assert_eq!((jobs, others), (1, 1));
        });
    }

    /// A sign-out right after a sign-in must not lose to the slower write of it.
    #[test]
    fn jobs_in_order_wait_for_the_one_before() {
        compio::runtime::Runtime::new().unwrap().block_on(async {
            let (tx, rx) = kanal::unbounded();
            let rx = rx.to_async();
            let mut files = InOrder::default();
            assert!(!files.busy());
            files.spawn(&tx, async {
                compio::time::sleep(Duration::from_millis(20)).await;
                JobDone::CredentialsStored(CredentialChange::SignedIn, Ok(()))
            });
            files.spawn(&tx, async {
                JobDone::CredentialsStored(CredentialChange::SignedOut, Ok(()))
            });
            assert!(files.busy());
            let first = rx.recv().await.expect("first");
            assert!(matches!(
                *first,
                JobDone::CredentialsStored(CredentialChange::SignedIn, _)
            ));
            let second = rx.recv().await.expect("second");
            assert!(matches!(
                *second,
                JobDone::CredentialsStored(CredentialChange::SignedOut, _)
            ));
            assert!(!files.busy());
        });
    }

    /// A change that arrives mid-write does not start a second write; it marks
    /// the running one dirty and the completion starts exactly one more.
    #[test]
    fn a_save_queued_while_running_is_coalesced() {
        let mut save = Save::Idle;
        assert!(save.queue(), "an idle save starts");
        assert!(matches!(save, Save::Running { dirty: false }));
        assert!(!save.queue(), "a second request only marks dirty");
        assert!(matches!(save, Save::Running { dirty: true }));

        assert!(save.finished(), "the dirty request is still owed");
        assert!(matches!(save, Save::Idle));
        assert!(save.queue(), "so exactly one more save starts");
        assert!(!save.finished(), "a clean finish owes nothing");
        assert!(matches!(save, Save::Idle));
    }

    /// The phase is one value, so the whole walk is one test: down, connecting,
    /// open, and back down with the attempt advanced.
    #[test]
    fn the_hermes_phase_walks_down_connecting_open_down() {
        compio::runtime::Runtime::new().unwrap().block_on(async {
            use crate::hermes::Hermes;

            let mut app = app();
            app.channels_state.by_id.insert(1, channel(1, "one"));
            assert!(matches!(app.hermes_state.socket, Hermes::Down { .. }));

            app.hermes_state.socket = Hermes::Connecting { attempt: 2 };
            let (socket, _server) = crate::http::ws::test_loopback().await;
            app.complete_connect(Some(Box::new(socket)));
            let Hermes::Open(open) = &app.hermes_state.socket else {
                panic!("a live socket opens the phase");
            };
            assert_eq!(open.attempt, 2);
            assert!(!open.welcomed, "the welcome has not arrived yet");

            app.on_disconnect("test");
            let Hermes::Down { attempt, .. } = app.hermes_state.socket else {
                panic!("a disconnect backs off");
            };
            assert_eq!(attempt, 3, "a short-lived socket advances the attempt");
        });
    }

    /// An app that follows one channel, with its row resolved.
    pub fn following(login: &str, record: bool) -> App {
        let mut app = app();
        app.config.channels.push(siphon_shared::riffle::Channel {
            rules: ChannelRules::default(),
            login: login.to_owned(),
            id: 1,
            display_name: None,
            record,
            presence: Presence::Found,
        });
        app.sync_channels();
        app.channels_state.by_id.insert(1, channel(1, login));
        app
    }

    /// Turning earning off stops the channels nobody watches, not the one on screen.
    #[test]
    fn a_watched_channel_sends_minutes_with_earning_off() {
        run(async {
            let mut app = following("one", false);
            app.login_state.access = Some("token".to_owned());
            app.config.account = Some(siphon_shared::riffle::Account {
                login: "me".to_owned(),
                user_id: 9,
                avatar: None,
            });
            let row = app.channels_state.by_id.get_mut(&1).expect("the row");
            row.live = true;
            row.stream_id = broadcast(7);
            assert_eq!(app.pick_credited(&[], 0), [1]);

            app.config.watchpoints_active = false;
            assert_eq!(app.pick_credited(&[], 0), [0; 0]);
            assert_eq!(app.pick_credited(&[1], 0), [1]);

            let mut open = channel(2, "two");
            open.live = true;
            open.stream_id = broadcast(8);
            app.channels_state.by_id.insert(2, open);
            assert_eq!(app.pick_credited(&[2, 1], 0), [1, 2], "one not followed");

            app.channels_state.by_id.get_mut(&1).expect("the row").live = false;
            assert_eq!(app.pick_credited(&[1], 0), [0; 0], "nothing is on air");
        });
    }

    const fn broadcast(id: u64) -> Option<NonZeroU64> {
        NonZeroU64::new(id)
    }

    /// Hands the app the answer to a baseline it starts now, after `meanwhile`
    /// happened to the app while the request was out.
    fn baseline(app: &mut App, users: Vec<ChannelDetail>, meanwhile: impl FnOnce(&mut App)) {
        let started = Instant::now();
        let epoch = app.hermes_state.baseline_epoch.bump();
        meanwhile(app);
        app.complete_baseline(BaselineOutcome {
            epoch,
            started,
            ids: vec![1],
            result: Ok(gql::FetchedChannels {
                users,
                impossibles: Vec::new(),
            }),
        });
    }

    fn notify(app: &mut App, kind: &str) {
        app.on_video_playback(1, &sonic_rs::json!({ "type": kind }));
    }

    fn run(test: impl Future<Output = ()>) {
        compio::runtime::Runtime::new().unwrap().block_on(test);
    }

    /// A daemon started with an empty list used to stay off Hermes until it was
    /// restarted, whatever was added later.
    #[test]
    fn the_first_channel_added_while_running_starts_hermes() {
        let mut app = app();
        assert!(app.reconnect_at().is_none(), "nothing to watch");
        app = following("one", false);
        assert!(app.reconnect_at().is_some());
        app.channels_state.by_id.clear();
        assert!(
            app.reconnect_at().is_none(),
            "a socket without a resolved channel has nothing to subscribe to"
        );
    }

    /// The switch was saved but never reached the registry, so nothing recorded
    /// until the next restart.
    #[cfg(unix)]
    #[test]
    fn recording_enabled_without_a_directory_starts_once_one_is_chosen() {
        run(async {
            let mut app = following("one", false);
            app.channels_state.by_id.get_mut(&1).unwrap().live = true;
            let variants = vec![crate::variant::debug_variant("mock")];
            app.registry
                .seed_channel("one", 1, false, variants, broadcast(7).unwrap());
            app.apply_set_record(1, true).unwrap();
            assert!(app.error.is_some());
            assert!(app.registry.views().is_empty(), "nowhere to record");

            let output = std::env::temp_dir().join(format!("siphon-dir-{}", std::process::id()));
            let (server, _client) = std::os::unix::net::UnixStream::pair().unwrap();
            let server = compio::net::UnixStream::from_std(server).unwrap();
            let mut conn = riffle::Conn::new(riffle::AdminStream::pipe(server));
            app.handle_request(
                Request::SetRecordDir(Some(output.to_string_lossy().into_owned())),
                &mut conn,
                Asker {
                    conn: 0,
                    request: 0,
                },
            )
            .await
            .unwrap();
            assert!(app.registry.views()[0].recording);
            std::fs::remove_dir_all(&output).ok();
        });
    }

    /// One answer that leaves a channel out used to delete it from the config.
    #[test]
    fn the_user_is_asked_about_a_channel_two_baselines_miss() {
        run(async {
            let mut app = following("one", true);
            let presence = |app: &App| app.config.channels[0].presence;
            let others = || vec![channel(2, "other")];
            baseline(&mut app, others(), |_| {});
            assert_eq!(presence(&app), Presence::Found, "one odd answer");
            assert!(matches!(app.channels_state.baseline, Baseline::Due { .. }));
            baseline(&mut app, others(), |_| {});
            assert_eq!(presence(&app), Presence::Missing);
            assert!(matches!(app.channels_state.baseline, Baseline::Idle));
            assert!(app.snapshot(&Lanes::default()).channels[0].missing);

            app.apply_keep_channel(1).unwrap();
            for _ in 0..2 {
                baseline(&mut app, others(), |_| {});
            }
            assert_eq!(presence(&app), Presence::Kept, "not asked again");
            assert!(app.config.channels[0].record);

            baseline(&mut app, vec![channel(1, "one")], |_| {});
            assert_eq!(presence(&app), Presence::Found);
        });
    }

    #[test]
    fn the_only_channel_can_be_missing_too() {
        run(async {
            let mut app = following("one", false);
            for _ in 0..2 {
                baseline(&mut app, Vec::new(), |_| {});
            }
            assert_eq!(app.config.channels[0].presence, Presence::Missing);
        });
    }

    #[test]
    fn a_renamed_channel_is_followed_under_its_new_login() {
        run(async {
            let mut app = following("one", false);
            app.channels_state.by_id.get_mut(&1).unwrap().points_due = true;
            baseline(&mut app, vec![channel(1, "renamed")], |_| {});
            assert_eq!(app.config.channels[0].login, "renamed");
            assert!(
                app.channels_state.by_id[&1].points_due,
                "points are not part of the answer that replaced the row"
            );
        });
    }

    /// Missed while the socket was down: without a stream-down the row stayed
    /// live and its recording never ended.
    #[test]
    fn a_baseline_that_finds_a_broadcast_over_takes_the_channel_offline() {
        run(async {
            let mut app = following("one", false);
            let row = app.channels_state.by_id.get_mut(&1).unwrap();
            row.live = true;
            row.live_announced = true;
            row.stream_id = broadcast(7);
            row.announced_stream_id = broadcast(7);
            baseline(&mut app, vec![channel(1, "one")], |_| {});
            assert!(!app.channels_state.by_id[&1].live);
            assert!(!app.channels_state.by_id[&1].live_announced);
        });
    }

    #[test]
    fn a_baseline_does_not_undo_a_notification_newer_than_it() {
        run(async {
            let mut app = following("one", false);
            baseline(&mut app, vec![channel(1, "one")], |app| {
                notify(app, "stream-up");
            });
            assert!(app.channels_state.by_id[&1].live);
            // GQL names a new broadcast late, so an offline answer that was
            // asked for after the notification does not end it either.
            baseline(&mut app, vec![channel(1, "one")], |_| {});
            assert!(app.channels_state.by_id[&1].live);

            let mut live = channel(1, "one");
            live.live = true;
            live.stream_id = broadcast(7);
            baseline(&mut app, vec![live.clone()], |app| {
                notify(app, "stream-down");
            });
            assert!(!app.channels_state.by_id[&1].live);
            app.complete_live_refresh(
                1,
                Ok(gql::FetchedChannels {
                    users: vec![live],
                    impossibles: Vec::new(),
                }),
            );
            assert!(
                !app.channels_state.by_id[&1].live,
                "a refresh the stream-down overtook"
            );
        });
    }

    #[test]
    fn a_resumed_session_resends_only_what_was_never_confirmed() {
        run(async {
            let mut app = following("one", false);
            app.ensure_subs(1);
            let [confirmed, unsent] = Topic::for_channel(1);
            app.hermes_state.sub_ids.get_mut(&confirmed).unwrap().state = SubState::Accepted;
            app.hermes_state.session_id = Some("s".to_owned());
            app.hermes_state.authenticated = true;
            app.hermes_state.socket = crate::hermes::Hermes::Connecting { attempt: 0 };
            let (socket, _server) = crate::http::ws::test_loopback().await;
            app.complete_connect(Some(Box::new(socket)));
            let before = app.hermes_state.sub_ids[&confirmed].sub_id;

            let welcome = |session: &str| {
                format!(
                    r#"{{"type":"welcome","welcome":{{"keepaliveSec":15,"sessionId":"{session}","recoveryUrl":"wss://r"}}}}"#
                )
            };
            app.handle_message(&welcome("s"), crate::hermes::SocketSource::Active);
            let entry = |app: &App, topic| app.hermes_state.sub_ids[&topic];
            assert!(entry(&app, confirmed).state == SubState::Accepted);
            assert_ne!(entry(&app, unsent).attempt, Generation::default());
            assert!(app.hermes_state.authenticated, "the session kept it");

            // Ending the session leaves nothing to resume.
            app.end_session("logout");
            assert!(app.hermes_state.recovery_url.is_none());
            assert!(!app.hermes_state.authenticated);
            app.hermes_state.socket = crate::hermes::Hermes::Connecting { attempt: 0 };
            let (socket, _server) = crate::http::ws::test_loopback().await;
            app.complete_connect(Some(Box::new(socket)));
            app.handle_message(&welcome("t"), crate::hermes::SocketSource::Active);
            assert!(entry(&app, confirmed).sub_id != before);
            assert!(entry(&app, confirmed).state == SubState::Pending);
        });
    }

    const fn playback() -> StreamPlayback {
        StreamPlayback {
            position: PlaybackPosition::Absolute { pts_ms: 1_000 },
            rate: 1.0,
            buffer_ms: 30_000,
            adaptive: false,
            lines: None,
            focused: false,
        }
    }

    /// Only a `Due` baseline runs, and only with no connect in flight and the
    /// clock reached: the other two states have no deadline to compare.
    #[test]
    fn the_baseline_clock_is_due_only_for_a_required_fetch() {
        let now = Instant::now();
        assert!(!Baseline::Idle.due(false, now));
        assert!(!Baseline::Fetching.due(false, now));
        let due = Baseline::Due { at: now };
        assert!(!due.due(true, now), "a connect carries the baseline");
        assert!(!due.due(false, now.checked_sub(Duration::from_millis(1)).unwrap()));
        assert!(due.due(false, now));
    }

    #[test]
    fn a_failed_baseline_retries_on_a_minute_clock() {
        let mut app = app();
        app.schedule_baseline_retry();
        let Baseline::Due { at } = app.channels_state.baseline else {
            panic!("a failure arms a retry");
        };
        assert!(at >= Instant::now() + Duration::from_secs(59));
        assert!(at <= Instant::now() + Duration::from_secs(61));
    }

    /// Spawned tasks publish `Error` straight onto the bus without setting
    /// `App::error`, so Dismiss must publish a clear even when the tracked
    /// field is already `None` — otherwise that banner can never be dismissed.
    #[test]
    fn clear_error_publishes_a_clear_for_a_bus_only_error() {
        let mut app = app();
        app.bus.publish(Update::Error(Some(
            "recording sm1: channel is offline".to_owned(),
        )));
        let _ = app.bus.take_pending();
        app.clear_error();
        let pending = app.bus.take_pending();
        assert!(
            pending
                .iter()
                .any(|broadcast| matches!(&broadcast.update, Update::Error(None))),
            "dismiss must publish Error(None): {pending:?}"
        );
        assert!(app.error.is_none());
    }

    /// A `Live` report against a pipeline with no place yet (parked, its
    /// window dropped) keeps the lane's current estimate instead of
    /// zeroing it — zero strands the producer Paused (see `position_of`).
    #[test]
    fn a_live_report_without_a_place_keeps_the_current_estimate() {
        let place = |position_ms: u64| {
            Some(LanePlace {
                position_ms: Some(position_ms),
                ..LanePlace::default()
            })
        };
        assert_eq!(
            position_of(
                PlaybackPosition::Live,
                Some(LanePlace::default()),
                Some(131_461),
                0
            ),
            131_461
        );
        // A live report anchors one buffer behind the edge, so a heartbeat
        // re-anchor cannot jump the playhead past unsent access units.
        assert_eq!(
            position_of(
                PlaybackPosition::Live,
                place(200_000),
                Some(131_461),
                10_000
            ),
            190_000
        );
        assert_eq!(
            position_of(PlaybackPosition::Live, place(200_000), Some(131_461), 0),
            200_000
        );
        // A lagging window edge never pulls the estimate backward.
        assert_eq!(
            position_of(
                PlaybackPosition::Live,
                place(200_000),
                Some(195_000),
                10_000
            ),
            195_000
        );
        assert_eq!(
            position_of(PlaybackPosition::Live, None, Some(131_461), 0),
            131_461
        );
        assert_eq!(position_of(PlaybackPosition::Live, None, None, 0), 0);
        assert_eq!(
            position_of(
                PlaybackPosition::Absolute { pts_ms: 42 },
                place(0),
                Some(131_461),
                999
            ),
            42
        );
    }

    /// Lanes are per connection, so the snapshot is built from the asking
    /// connection's set and never from a daemon-wide one.
    #[test]
    fn a_snapshot_carries_only_the_asking_connections_lanes() {
        let app = app();
        let mut mine = Lanes::default();
        mine.open(
            StreamKey::new(1, None),
            playback(),
            1_000,
            None,
            Instant::now(),
        );
        let mut theirs = Lanes::default();
        theirs.open(
            StreamKey::new(2, None),
            playback(),
            1_000,
            None,
            Instant::now(),
        );

        let mine_view = app.snapshot(&mine).lanes;
        assert_eq!(mine_view.len(), 1);
        assert_eq!(mine_view[0].key.channel, 1);

        let theirs_view = app.snapshot(&theirs).lanes;
        assert_eq!(theirs_view.len(), 1);
        assert_eq!(theirs_view[0].key.channel, 2);

        assert_eq!(app.snapshot(&Lanes::default()).lanes.len(), 0);
    }

    /// A connection nobody reads, whose answers stay in its out buffer.
    #[cfg(unix)]
    fn conn() -> riffle::Conn {
        let (server, _client) = std::os::unix::net::UnixStream::pair().expect("pair");
        let server = compio::net::UnixStream::from_std(server).expect("socket");
        riffle::Conn::new(riffle::AdminStream::pipe(server))
    }

    /// What was answered so far, and to which request.
    #[cfg(unix)]
    fn answers(conn: &riffle::Conn) -> Vec<(u64, Result<Response, RpcError>)> {
        let mut decoder = siphon_shared::riffle::FrameDecoder::new();
        decoder.push(&conn.out.borrow());
        let mut answers = Vec::new();
        while let Some(frame) = decoder.next_frame().expect("whole frames") {
            if let Ok(ServerMessage::Response { id, result }) =
                siphon_shared::riffle::codec::decode(frame.payload())
            {
                answers.push((id, result));
            }
        }
        answers
    }

    #[cfg(unix)]
    fn go_live(app: &App) {
        app.registry.seed_channel(
            "sunnys",
            7,
            false,
            vec![crate::variant::debug_variant("mock")],
            NonZeroU64::MIN,
        );
    }

    #[cfg(unix)]
    const LIVE: StreamPlayback = StreamPlayback {
        position: PlaybackPosition::Live,
        rate: 1.0,
        buffer_ms: 1_000,
        adaptive: false,
        lines: None,
        focused: false,
    };

    /// Asking Twitch about a channel does not hold the loop. What the client
    /// asks of the lane meanwhile is answered after the lane is open, in order.
    #[cfg(unix)]
    #[test]
    fn requests_for_a_lane_wait_until_its_channel_is_resolved() {
        crate::testing::run(async {
            let mut app = app();
            let key = StreamKey::new(7, None);
            let mut conns = Conns::new();
            conns.insert(1, conn());
            app.registry.seed_unresolved("sunnys", 7);

            for (request, ask) in [
                (10, LaneRequest::Open(LIVE)),
                (11, LaneRequest::Update(LIVE)),
            ] {
                let conn = conns.get_mut(&1).expect("connected");
                let asker = Asker { conn: 1, request };
                let answer = app.lane_request(conn, asker, key.clone(), ask);
                assert!(matches!(answer, Ok(None)), "answered later");
            }

            go_live(&app);
            let found = || LaneFound::Channel(LIVE, app.registry.seeded(7));
            let (stale, found) = (found(), found());
            for (request, found) in [(9, stale), (10, found)] {
                assert_eq!(answers(&conns[&1]).len(), 0, "another request's answer");
                let done = JobDone::Lane {
                    conn: 1,
                    request,
                    key: key.clone(),
                    found,
                };
                app.handle_job(done, &mut conns, &FuturesUnordered::new());
            }
            assert!(conns[&1].lanes.contains(&key));
            assert_eq!(
                answers(&conns[&1])
                    .iter()
                    .map(|(id, result)| (*id, result.is_ok()))
                    .collect::<Vec<_>>(),
                [(10, true), (11, true)]
            );

            app.close_conn(&mut conns, 1);
            assert_eq!(app.registry.views().len(), 0, "one claim, released");
        });
    }

    /// A lane that is closed while it opens is never opened, and every request
    /// gets its answer.
    #[cfg(unix)]
    #[test]
    fn closing_a_lane_ends_its_open() {
        crate::testing::run(async {
            let mut app = app();
            let key = StreamKey::new(7, None);
            let mut conns = Conns::new();
            conns.insert(1, conn());
            go_live(&app);

            let conn = conns.get_mut(&1).expect("connected");
            let playback = StreamPlayback {
                position: PlaybackPosition::Absolute { pts_ms: 5_000 },
                ..LIVE
            };
            let asker = |request| Asker { conn: 1, request };
            let open = LaneRequest::Open(playback);
            let answer = app.lane_request(conn, asker(10), key.clone(), open);
            assert!(matches!(answer, Ok(None)), "the archive is read first");
            let update = LaneRequest::Update(LIVE);
            let answer = app.lane_request(conn, asker(11), key.clone(), update);
            assert!(matches!(answer, Ok(None)));
            assert_eq!(app.registry.views().len(), 1, "claimed meanwhile");

            app.stream_close(conn, key.clone()).expect("closed");
            let answered: Vec<u64> = answers(conn).iter().map(|(id, _)| *id).collect();
            assert_eq!(answered, [10, 11]);
            assert_eq!(app.registry.views().len(), 0, "the claim is released");

            // The task's answer was already on its way.
            let done = JobDone::Lane {
                conn: 1,
                request: 10,
                key: key.clone(),
                found: LaneFound::Open(playback, None),
            };
            app.handle_job(done, &mut conns, &FuturesUnordered::new());
            assert!(!conns[&1].lanes.contains(&key));
            assert_eq!(answers(&conns[&1]).len(), 2);
        });
    }

    /// The claim of a lane that is still opening goes with its connection.
    #[cfg(unix)]
    #[test]
    fn a_client_that_leaves_during_an_open_releases_the_stream() {
        crate::testing::run(async {
            let mut app = app();
            let mut conns = Conns::new();
            conns.insert(1, conn());
            go_live(&app);
            let conn = conns.get_mut(&1).expect("connected");
            let playback = StreamPlayback {
                position: PlaybackPosition::Absolute { pts_ms: 5_000 },
                ..LIVE
            };
            let asker = Asker {
                conn: 1,
                request: 10,
            };
            let open = LaneRequest::Open(playback);
            let answer = app.lane_request(conn, asker, StreamKey::new(7, None), open);
            assert!(matches!(answer, Ok(None)));

            app.close_conn(&mut conns, 1);
            assert_eq!(app.registry.views().len(), 0);
        });
    }
}

/// Reads one cached avatar for a client.
///
/// The read is asynchronous, like every other file the daemon touches: the app
/// loop is the reactor's own task, and a picture is a disk read rather than a
/// `memcpy`. The id is checked against [`crate::picture::PictureCache::path_for`] first, because
/// it arrives from the client and becomes a path.
///
/// Nothing is re-encoded or resized: the daemon has no image encoder, so the
/// bytes are the ones it downloaded and the client scales them where it draws.
async fn get_avatar(id: u128) -> Result<Response, RpcError> {
    crate::avatar::CACHE
        .read(id, MAX_AVATAR)
        .await
        .map(Response::Avatar)
}
