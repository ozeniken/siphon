//! The Siphon backend: configuration, GQL, Hermes, the stream registry and the
//! admin connections.
//!
//! Everything that owns state runs in this one loop: admin connections, the
//! registry and the snapshot projection. Spawned components (schedulers, disk,
//! downloaders) publish through the [`Bus`], which the loop drains into every
//! connection. A snapshot is therefore a plain `&self` function, not a request.

use std::collections::HashMap;
use std::future::Future;
use std::num::NonZeroU64;
use std::path::PathBuf;
use std::rc::Rc;
use std::time::Duration;
use std::time::Instant;

use futures_util::FutureExt as _;
use futures_util::StreamExt as _;
use futures_util::stream::FuturesUnordered;
use siphon_shared::riffle::AuthView;
use siphon_shared::riffle::Config;
use siphon_shared::riffle::ConnHealth;
use siphon_shared::riffle::LogLevel;
use siphon_shared::riffle::LogSource;
use siphon_shared::riffle::LoginPhase;
use siphon_shared::riffle::Snapshot;
use siphon_shared::riffle::Update;
use siphon_shared::riffle::quic::SharedTrust;
use siphon_shared::riffle::quic::Trust;

use crate::bus::Bus;
use crate::gql;
use crate::gql::Baseline;
use crate::http::Client;
use crate::lane::Lanes;
use crate::link::Peer;
use crate::link::Side;
use crate::login::CredentialChange;
use crate::registry::Registry;
use crate::riffle;
use crate::update;
use crate::utils::Generation;
use crate::vods::Vods;
mod channels;
mod conns;
mod jobs;
mod lanes;
mod requests;
mod save;
mod telemetry;

use self::conns::Conns;
use self::conns::Serving;
use self::conns::accept_op;
pub use self::jobs::InOrder;
pub use self::jobs::JobDone;
use self::lanes::ADAPT_EVERY;
pub use self::requests::Asker;
use self::save::Save;
use self::telemetry::Telemetry;

/// One thing the daemon loop wakes for.
#[expect(
    clippy::large_enum_variant,
    reason = "there is one at a time, and a box would be allocated per pipe read"
)]
enum Event {
    /// One admin connection produced input or finished a write.
    Conn(riffle::ConnEvent),
    /// A websocket brought a message, or is gone and says why.
    Link(Peer, Side, Result<String, &'static str>),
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

/// The next finished job. It lives in the op set rather than in the loop's
/// select: kanal hands a value straight to a waiting receive, so dropping that
/// receive because another branch won the pass would drop the job with it.
fn job_op(jobs: &kanal::AsyncReceiver<Box<JobDone>>) -> Op {
    let jobs = jobs.clone();
    Box::pin(async move { Event::Job(jobs.recv().await.ok()) })
}

fn bus_op(bus: Rc<Bus>) -> Op {
    Box::pin(async move {
        bus.wait().await;
        Event::Bus
    })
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
    serving: Serving,
    telemetry: Telemetry,
    /// When the lanes' qualities are looked at next.
    adapt_at: Instant,
    pub(crate) storage: crate::storage::Storage,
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
    /// What each picture id stands for, and which are downloaded.
    pub pictures: crate::picture::Pictures,
    /// The chat subsystem's state (IRC socket, rooms, emote images); its
    /// handlers live in `chat/`.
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

    save: Save,
    /// The pairing-trust subsystem's state (allowlist, verifier
    /// snapshot, refresh due); its handlers live in `riffle.rs`.
    trust_state: riffle::TrustState,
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
                .is_none_or(|id| crate::picture::CACHE.find(*id).is_none())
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
            serving: Serving::default(),
            telemetry: Telemetry::new(),
            adapt_at: Instant::now(),
            storage: crate::storage::Storage::default(),
            client_id,
            // Due at startup: the first tick fetches the baseline before the
            // socket has anything to subscribe to.
            pictures: crate::picture::Pictures::default(),
            channels_state: gql::Channels {
                by_id: HashMap::new(),
                removed: HashMap::new(),
                pending: Vec::new(),
                unseen: Vec::new(),
                baseline: Baseline::Due { at: Instant::now() },
            },
            visits: crate::visits::Visits::default(),
            conn,
            error: None,
            hermes_state: crate::hermes::HermesState::new(),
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
            save: Save::Idle,
            trust_state: riffle::TrustState {
                trust,
                shared: trust_shared,
                refresh_at: Some(Instant::now()),
                files: InOrder::default(),
            },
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
            self.hermes_maintain();
            if Instant::now() >= self.updates.check_at {
                self.push_update_check();
            }

            let deadline = self.next_deadline(&conns);
            let due = Instant::now() + deadline;
            // An owned clone, so the select does not borrow `self` twice.
            let media_wake = Rc::clone(&self.serving.media_wake);
            let event = {
                // Biased, sockets first: a busy pipe must not keep a message
                // waiting. They stay outside the op set, because one socket
                // serves both directions and a send must not wait for a read.
                let hermes = &mut self.hermes_state.socket;
                let irc = &mut self.chat.socket;
                let seven_tv = &mut self.chat.events;
                let bttv = &mut self.chat.bttv.socket;
                let hermes_fut = hermes.next().fuse();
                let irc_fut = irc.next().fuse();
                let seven_tv_fut = seven_tv.next().fuse();
                let bttv_fut = bttv.next().fuse();
                let ops_fut = ops.next().fuse();
                let media_fut = media_wake.wait().fuse();
                let timer = compio::time::sleep(deadline).fuse();

                futures_util::pin_mut!(
                    hermes_fut,
                    irc_fut,
                    seven_tv_fut,
                    bttv_fut,
                    ops_fut,
                    media_fut,
                    timer
                );
                futures_util::select_biased! {
                    (side, read) = hermes_fut => Event::Link(Peer::Hermes, side, read),
                    (side, read) = irc_fut => Event::Link(Peer::Irc, side, read),
                    (side, read) = seven_tv_fut => Event::Link(Peer::SevenTv, side, read),
                    (side, read) = bttv_fut => Event::Link(Peer::Bttv, side, read),
                    some = ops_fut => match some {
                        Some(event) => event,
                        None => break,
                    },
                    () = media_fut => Event::Media,
                    () = timer => Event::Deadline,
                }
            };

            match event {
                Event::Conn(event) => self.handle_conn(event, &mut conns, &ops),
                Event::Link(peer, side, read) => self.on_link(peer, side, read),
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

    /// Takes in what one websocket brought.
    fn on_link(&mut self, peer: Peer, side: Side, read: Result<String, &'static str>) {
        match (peer, read) {
            (Peer::Hermes, Ok(text)) => self.handle_message(&text, side),
            (Peer::Hermes, Err(cause)) if side == Side::Spare => {
                self.hermes_state.socket.drop_spare(cause);
            }
            (Peer::Hermes, Err(cause)) => self.on_disconnect(cause),
            (Peer::Irc, Ok(text)) => self.handle_chat_text(&text),
            (Peer::Irc, Err(cause)) => self.chat_disconnect(cause),
            (Peer::SevenTv, Ok(text)) => self.handle_chat_events_text(&text),
            (Peer::SevenTv, Err(cause)) => self.chat.events.lose(cause),
            (Peer::Bttv, Ok(text)) => self.handle_chat_bttv_text(&text),
            (Peer::Bttv, Err(cause)) => self.chat.bttv.socket.lose(cause),
        }
    }

    /// Starts one connect attempt. [`JobDone::Connected`] brings its outcome.
    pub(crate) fn connect(&self, peer: Peer, generation: Generation, url: String) {
        self.spawn_job(async move {
            JobDone::Connected(peer, generation, crate::link::connect(peer, &url).await)
        });
    }

    fn next_deadline(&self, conns: &Conns) -> Duration {
        let now = Instant::now();
        let mut at = now + Duration::from_mins(1);
        if let Baseline::Due { at: due } = self.channels_state.baseline
            && !self.hermes_state.socket.is_connecting()
        {
            at = at.min(due);
        }
        if let Some(due) = self.hermes_deadline() {
            at = at.min(due);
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
        at = at.min(self.updates.check_at);
        if let Some(due) = self.storage_deadline() {
            at = at.min(due);
        }
        if conns.values().any(riffle::Conn::is_ready) {
            at = at.min(self.telemetry.at);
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

    pub(crate) fn chat_notice(&self, channel: u64, what: &str, error: String) {
        tracing::info!(target: "chat", "{what} in {channel}: {error}");
        self.bus.publish(Update::ChatNotice {
            channel,
            message: error,
        });
    }

    /// Snapshot built on demand from app state, the registry and metrics.
    ///
    /// `lanes` is the asking connection's own set: lanes are per connection, so
    /// there is no global list to read here.
    #[must_use]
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
}

#[cfg(all(test, not(miri)))]
pub mod tests {
    use siphon_shared::riffle::ChannelRules;
    use siphon_shared::riffle::PlaybackPosition;
    use siphon_shared::riffle::Presence;
    use siphon_shared::riffle::StreamPlayback;

    use super::*;
    use crate::arena::ArenaSet;
    use crate::gql::ChannelDetail;
    use crate::hermes::BaselineOutcome;
    use crate::hermes::SubState;
    use crate::hermes::Topic;
    use crate::link::Step;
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
            avatar: "https://p/avatar.png".into(),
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

    /// The phase is one value, so the whole walk is one test: down, connecting,
    /// open, and back down with the attempt advanced.
    #[test]
    fn the_hermes_phase_walks_down_connecting_open_down() {
        compio::runtime::Runtime::new().unwrap().block_on(async {
            let mut app = app();
            app.channels_state.by_id.insert(1, channel(1, "one"));
            assert!(app.hermes_state.socket.is_down());

            let _server = open_hermes(&mut app).await;
            assert!(!app.hermes_state.socket.welcomed(), "no welcome yet");
            assert!(app.hermes_state.socket.open().is_some());

            app.on_disconnect("test");
            assert!(app.hermes_state.socket.is_down());
            let retry_at = app.hermes_deadline().expect("the next attempt");
            assert!(retry_at > Instant::now(), "a short-lived socket backs off");
        });
    }

    /// Connects Hermes to a loopback server, which stays open as long as the
    /// returned end of it.
    async fn open_hermes(app: &mut App) -> compio::net::TcpStream {
        let Step::Connect(generation) = app.hermes_state.socket.step(true, Instant::now()) else {
            panic!("an attempt is due");
        };
        let (socket, server) = crate::http::ws::test_loopback().await;
        app.complete_connect(generation, Some(Box::new(socket)));
        server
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

    #[test]
    fn a_removed_channel_is_back_at_once_and_is_no_news() {
        run(async {
            let mut app = following("one", false);
            let row = app.channels_state.by_id.get_mut(&1).expect("the row");
            row.live = true;
            row.stream_id = broadcast(7);
            row.last_stream_id = row.stream_id;
            row.live_announced = true;
            row.announced_stream_id = row.stream_id;
            app.apply_remove_channel(1).expect("removed");
            assert!(app.channels_state.by_id.is_empty());
            drop(app.bus.take_pending());

            app.request_add_channel(1);
            assert_eq!(app.config.channels.len(), 1);
            assert!(app.channels_state.by_id[&1].live);
            let sent = app.bus.take_pending();
            let news = |update: &Update| matches!(update, Update::StreamEvent(_));
            assert!(!sent.iter().any(|sent| news(&sent.update)));
        });
    }

    pub const fn broadcast(id: u64) -> Option<NonZeroU64> {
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

    pub fn run(test: impl Future<Output = ()>) {
        compio::runtime::Runtime::new().unwrap().block_on(test);
    }

    /// A daemon started with an empty list used to stay off Hermes until it was
    /// restarted, whatever was added later.
    #[test]
    fn the_first_channel_added_while_running_starts_hermes() {
        let mut app = app();
        assert!(app.hermes_deadline().is_none(), "nothing to watch");
        app = following("one", false);
        assert!(app.hermes_deadline().is_some());
        app.channels_state.by_id.clear();
        assert!(
            app.hermes_deadline().is_none(),
            "a socket without a resolved channel has nothing to subscribe to"
        );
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
            app.hermes_state.socket.retry_now();
            let _server = open_hermes(&mut app).await;
            let before = app.hermes_state.sub_ids[&confirmed].sub_id;

            let welcome = |session: &str| {
                format!(
                    r#"{{"type":"welcome","welcome":{{"keepaliveSec":15,"sessionId":"{session}","recoveryUrl":"wss://r"}}}}"#
                )
            };
            app.handle_message(&welcome("s"), Side::Current);
            let entry = |app: &App, topic| app.hermes_state.sub_ids[&topic];
            assert!(entry(&app, confirmed).state == SubState::Accepted);
            assert_ne!(entry(&app, unsent).attempt, Generation::default());
            assert!(app.hermes_state.authenticated, "the session kept it");

            // Ending the session leaves nothing to resume.
            app.end_session("logout");
            assert!(app.hermes_state.recovery_url.is_none());
            assert!(!app.hermes_state.authenticated);
            app.hermes_state.socket.retry_now();
            let _server = open_hermes(&mut app).await;
            app.handle_message(&welcome("t"), Side::Current);
            assert!(entry(&app, confirmed).sub_id != before);
            assert!(entry(&app, confirmed).state == SubState::Pending);
        });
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

    pub const fn playback() -> StreamPlayback {
        StreamPlayback {
            position: PlaybackPosition::Absolute { pts_ms: 1_000 },
            rate: 1.0,
            buffer_ms: 30_000,
            adaptive: false,
            height: None,
            less: 0,
            transcodes: false,
            focused: false,
        }
    }
}
