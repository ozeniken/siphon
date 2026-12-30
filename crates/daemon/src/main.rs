// compio tasks are deliberately !Send (one thread-per-core reactor).
#![allow(clippy::future_not_send)]

mod adapt;
mod app;
mod arena;
mod auth;
mod avatar;
mod bus;
mod chat;
mod cheers;
mod config;
mod constants;
mod disk;
mod downloader;
mod drops;
mod follows;
mod gql;
mod hermes;
// The client exposes a slightly wider surface than this binary uses.
#[allow(dead_code)]
mod http;
mod identity;
// Two accessors only its tests read.
#[allow(dead_code)]
mod lane;
mod login;
mod media;
mod menu;
mod metrics;
mod notify;
mod own_emotes;
mod picture;
mod pid;
mod playlist;
mod preview;
mod query;
mod registry;
mod rewards;
mod riffle;
mod scheduler;
mod sha1;
mod spending;
mod spool;
mod storage;
#[cfg(test)]
mod testing;
mod time;
mod update;
mod utils;
mod variant;
mod visits;
mod watch;
mod watchpoints;

use std::rc::Rc;

use clap::Args;
use clap::CommandFactory;
use clap::FromArgMatches;
use clap::Parser;
use clap::Subcommand;
#[cfg(not(miri))]
use mimalloc::MiMalloc;
use sonic_rs::JsonValueTrait as _;
use tracing::error;

use crate::app::App;
use crate::app::AppInit;
use crate::arena::ArenaSet;
use crate::bus::Bus;
use crate::constants::HERMES_WELCOME_TIMEOUT;
use crate::http::Client;
use crate::http::timeout;
use crate::http::ws::WsStream;
use crate::metrics::DiskMetrics;
use crate::registry::Options as RegistryOptions;
use crate::registry::Recording as RegistryRecording;
use crate::registry::Registry;
use crate::spool::ConsumerWake;
use crate::spool::WakeSet;
use crate::variant::Master;
use crate::variant::Variant;
use crate::variant::VariantKind;
use crate::variant::resolve_variants;

// Miri cannot execute a foreign allocator, so it runs on the system allocator.
#[cfg(not(miri))]
#[global_allocator]
static GLOBAL: MiMalloc = MiMalloc;

#[derive(Parser, Debug)]
#[command(author, version, about = "Siphon backend")]
struct Config {
    /// Twitch client id used for GQL requests
    #[arg(long, global = true)]
    client_id: Option<String>,

    /// Replay a mock edge at this base URL instead of fetching Twitch
    /// (dev builds only)
    #[cfg(debug_assertions)]
    #[arg(short, long, global = true, value_name = "BASE")]
    debug: Option<String>,

    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand, Debug)]
enum Command {
    /// Record one channel to disk, exit when its broadcast ends
    Record(Record),
    /// Run the backend: pipelines, the stream registry and the Riffle listener
    Daemon(Daemon),
    /// Open a window in which one remote UI can pair, and approve it by code
    Pair(Pair),
}

/// Which side of a broadcast a recording takes.
#[derive(Clone, Copy, Debug, Default, clap::ValueEnum)]
enum RecordMode {
    /// Live and DVR: the complete archive, as the daemon makes it.
    #[default]
    Both,
    /// The live playlist only, with no DVR backfill.
    Live,
    /// The DVR playlist only, with no live consumer.
    Dvr,
}

/// One channel, no UI: wait for it to go live, record it, exit when it ends.
#[derive(Args, Debug)]
struct Record {
    /// Channel login to record
    channel: String,

    /// STABLE-VARIANT-ID (`720p60`, `chunked`, `1920p`, ...); defaults to the
    /// highest-scoring variant
    variant: Option<String>,

    /// live, dvr, or both
    #[arg(long, value_enum, default_value_t)]
    mode: RecordMode,

    /// List the channel's variants and exit (the channel must be live)
    #[arg(long)]
    list: bool,

    /// Write to <dir>/<broadcast id>/<variant>/
    #[arg(long)]
    output: Option<std::path::PathBuf>,

    /// Webhook to notify about skipped DVR chunks and alignment problems
    #[arg(long)]
    notify: Option<String>,

    /// Keep `live.NNN` run pairs after their holes are filled
    #[arg(long)]
    keep_runs: bool,

    /// Twitch token used for GQL and usher; also stored in `auth.json` so a
    /// later daemon start does not need it again
    #[arg(long)]
    auth_token: Option<String>,
}

#[derive(Args, Debug)]
struct Daemon {
    /// Admin RPC endpoint: a named pipe on Windows, a socket path on Unix.
    /// Defaults to the per-app endpoint derived from the app id.
    #[arg(long)]
    admin: Option<String>,

    /// Do not listen for the UI
    #[arg(long)]
    no_admin: bool,

    /// Record into this directory instead of the configured recordDir (dev override)
    #[arg(long)]
    output: Option<std::path::PathBuf>,

    /// Webhook to notify about skipped DVR chunks and alignment problems
    #[arg(long)]
    notify: Option<String>,

    /// Keep `live.NNN` run pairs after their holes are filled
    #[arg(long)]
    keep_runs: bool,
}

#[derive(Args, Debug)]
struct Pair {
    /// How long the window stays open, in seconds
    #[arg(long, default_value_t = 120)]
    timeout: u64,
}

#[compio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    siphon_shared::logging::init(&siphon_shared::riffle::log_path(config::APP_ID));

    let command = Config::command().after_help(format!(
        "Build: {}",
        siphon_shared::build::version_with_commit()
    ));
    let matches = command.get_matches();
    let cfg = Config::from_arg_matches(&matches)?;
    // `--debug <base>` is only "the endpoints are the mock edge": no subsystem
    // below this point knows the difference.
    #[cfg(debug_assertions)]
    if let Some(base) = cfg.debug.as_deref() {
        constants::use_edge(base);
    }

    let result = match &cfg.command {
        Command::Record(args) => record(&cfg, args).await,
        Command::Daemon(args) => daemon(&cfg, args).await,
        Command::Pair(args) => pair(args),
    };
    // Returning it prints it, but a daemon the UI started has no console.
    if let Err(error) = &result {
        error!(%error, "stopped");
    }
    result
}

/// Whether `--debug` named a mock edge. A release build has no such flag, so
/// this is `false` there and the branches below fold away.
#[cfg(debug_assertions)]
const fn debug_mode(cfg: &Config) -> bool {
    cfg.debug.is_some()
}

#[cfg(not(debug_assertions))]
const fn debug_mode(_: &Config) -> bool {
    false
}

/// The live and portrait variant groups `--debug` pretends to serve, under
/// broadcast id `0`.
#[cfg(debug_assertions)]
fn debug_channel(cfg: &Config) -> Option<Vec<Variant>> {
    let base = cfg.debug.as_deref()?.trim_end_matches('/');
    Some(vec![
        variant::debug_variant(base),
        variant::debug_portrait_variant(base),
    ])
}

#[cfg(not(debug_assertions))]
const fn debug_channel(_: &Config) -> Option<Vec<Variant>> {
    None
}

/// One channel, recorded to disk with no control plane and no viewer.
async fn record(cfg: &Config, args: &Record) -> Result<(), Box<dyn std::error::Error>> {
    let login = args.channel.to_ascii_lowercase();
    let client = Rc::new(Client::new());
    let debug = debug_mode(cfg);
    // The flag is the ad-hoc mode's token; it is also written to `auth.json`,
    // which is how a daemon start learns it without a command-line secret.
    let auth_token = auth::resolve(args.auth_token.clone()).await;

    let Master {
        channel_id,
        variants,
        broadcast_id,
        unavailable,
    } = resolve_record_variants(cfg, auth_token.as_deref(), &client, &login, args).await?;
    if args.list {
        list_variants(&login, &variants);
        return Ok(());
    }

    let Some(output) = args.output.clone() else {
        return Err("record needs --output".into());
    };
    let variant = match &args.variant {
        Some(id) => variants
            .iter()
            .find(|variant| variant.id.as_ref() == id.as_str())
            .ok_or_else(|| format!("no variant {id}; --list shows the live master's"))?,
        None => variants.first().ok_or("the live master has no variants")?,
    };

    let want_live = !matches!(args.mode, RecordMode::Dvr);
    let want_dvr = !matches!(args.mode, RecordMode::Live);

    // The DVR side: discovery when recording one, otherwise known to be absent (the
    // disk then promotes the live recording straight into the canonical file).
    let dvr = if want_dvr {
        let dvr = media::dvr::Dvr::new(variant, variant::mock_dvr_url(variant));
        media::dvr::spawn(
            Rc::clone(&client),
            (!debug).then(|| media::dvr::Owner {
                channel: channel_id,
                login: login.clone(),
            }),
            Rc::clone(&dvr),
        );
        dvr
    } else {
        media::dvr::Dvr::absent(variant)
    };

    let arena = Rc::new(ArenaSet::new());
    let wakes = WakeSet::new();
    let (downloaders_tx, downloaders_rx) = kanal::bounded(32);
    downloader::spawn_downloaders::<{ constants::DOWNLOAD_TASKS }>(&client, &downloaders_rx);

    let notifier = args
        .notify
        .as_ref()
        .map(|url| notify::Notifier::new(Rc::clone(&client), url.clone()));
    // A withheld higher rendition (the anonymous cap keeping 1440p back) is
    // worth saying out loud at recording start, on stdout and the webhook:
    // logging in with the TV credential is the fix, and silence reads as
    // "this is all there is".
    if let Some(message) =
        variant::withheld_message(&login, &unavailable, variant, auth_token.is_some())
    {
        let message = format!("record: {message}");
        println!("{message}");
        if let Some(notify) = &notifier {
            notify.notify(message);
        }
    }
    // One registration for the disk consumer (and one per lane the record
    // command serves): structurally bounded by the consumers, not by traffic.
    let (registration_tx, registration_rx) = kanal::unbounded();
    let dir = output
        .join(if debug {
            "0".to_owned()
        } else {
            broadcast_id.to_string()
        })
        .join(&*variant.id);
    let disk = disk::spawn_disk_output(
        disk::DiskOptions {
            output: output.clone(),
            broadcast_id: if debug { 0 } else { broadcast_id.get() },
            about: None,
            variant: variant.id.clone(),
            keep_runs: args.keep_runs,
            notifier,
            dvr,
            client: Rc::clone(&client),
            metrics: Rc::new(DiskMetrics::default()),
            live: want_live,
        },
        &wakes,
        &downloaders_tx.clone().to_async(),
        want_live.then_some(&registration_tx),
    );

    if want_live {
        let live_window = Rc::new(std::cell::RefCell::new(Vec::new()));
        let reader_wake = ConsumerWake::new();
        let scheduler = scheduler::StreamScheduler::new(
            Rc::clone(&client),
            arena,
            wakes,
            variant.url.clone(),
            downloaders_tx.to_async(),
            registration_rx,
            reader_wake,
        )
        .with_live_window(live_window);
        compio::runtime::spawn(scheduler.main()).detach();
    } else {
        drop(registration_rx);
    }
    // The sender stays alive for as long as the recording runs: the scheduler
    // treats a closed registration channel as "no consumers left". The disk's
    // live channel closes when the scheduler drops the registration it adopted.

    println!(
        "record: {login} {} ({}) -> {}",
        variant.id,
        match args.mode {
            RecordMode::Both => "live+dvr",
            RecordMode::Live => "live",
            RecordMode::Dvr => "dvr",
        },
        dir.display()
    );

    if let Some(error) = disk.wait().await {
        return Err(error.into());
    }
    // An empty canonical (header only) means the broadcast ended before the
    // recording could take anything: `--mode live` against an ended playlist.
    let written = std::fs::metadata(dir.join("index")).map_or(0, |file| file.len());
    if written <= 20 {
        return Err(format!("nothing was recorded into {}", dir.display()).into());
    }
    println!("record: {login} finished");
    Ok(())
}

/// Resolve the live master, waiting for `stream-up` when the channel is offline
/// (an error with `--list`).
async fn resolve_record_variants(
    cfg: &Config,
    auth_token: Option<&str>,
    client: &Rc<Client>,
    login: &str,
    args: &Record,
) -> Result<Master, Box<dyn std::error::Error>> {
    if let Some(variants) = debug_channel(cfg) {
        return Ok(Master {
            channel_id: 0,
            variants,
            broadcast_id: std::num::NonZeroU64::MIN,
            unavailable: Vec::new(),
        });
    }
    let resolve = || {
        resolve_variants(
            client,
            cfg.client_id.as_deref(),
            auth_token,
            None,
            login,
            None,
        )
    };
    match resolve().await {
        Ok(resolved) => return Ok(resolved),
        Err(error) if error.is_offline() => {}
        Err(error) => return Err(error.into()),
    }
    if args.list {
        return Err(format!("{login} is not live").into());
    }
    // No UI bus in record mode: any `impossible:` notes were already
    // logged at parse time, which is this mode's notification.
    let detail = gql::fetch_channel(client, cfg.client_id.as_deref(), login)
        .await?
        .user
        .ok_or_else(|| format!("no channel named {login}"))?;
    println!("record: waiting for {login} to go live");
    wait_for_stream_up(detail.id, async || {
        gql::fetch_channel(client, cfg.client_id.as_deref(), login)
            .await
            .is_ok_and(|fetched| fetched.user.is_some_and(|user| user.live))
    })
    .await;
    tracing::info!(target: "record", %login, "stream-up");
    // StreamMetadata lags the notification; retry until the master has
    // the first variant. A just-started broadcast's first master
    // often carries only the audio rendition — video variants appear
    // seconds later — so an audio-only resolve is kept as the
    // fallback while the loop keeps looking for video. A genuinely
    // audio-only stream costs the full wait, then falls back.
    let mut audio_only = None;
    for _ in 0..30 {
        if let Ok(resolved) = resolve().await {
            if variant::has_video(&resolved.variants) {
                return Ok(resolved);
            }
            audio_only = Some(resolved);
        }
        compio::time::sleep(std::time::Duration::from_secs(1)).await;
    }
    audio_only.ok_or_else(|| format!("{login} went live but its master never resolved").into())
}

/// Waits until the channel goes live, across as many sockets as that takes: an
/// armed recorder may wait for days. `is_live` is asked once per subscription,
/// for the broadcast that started while there was none.
async fn wait_for_stream_up(id: u64, is_live: impl AsyncFn() -> bool) {
    let mut url = hermes::url();
    let mut delay = std::time::Duration::from_secs(1);
    loop {
        let since = std::time::Instant::now();
        match watch_stream_up(&url, id, &is_live).await {
            Ok(None) => return,
            // The server rotates its sockets and names the next one.
            Ok(Some(next)) => {
                url = next;
                continue;
            }
            Err(error) => {
                if since.elapsed() >= constants::HERMES_STABLE_UP {
                    delay = std::time::Duration::from_secs(1);
                }
                tracing::warn!(target: "record", %error, "lost hermes, reconnecting in {delay:?}");
            }
        }
        compio::time::sleep(delay).await;
        delay = (delay * 2).min(constants::HERMES_MAX_RECONNECT_DELAY);
        url = hermes::url();
    }
}

/// One Hermes socket's worth of waiting: `None` once the channel is live, or the
/// URL the server wants the next socket on. Only the notification matters: the
/// master is fetched again afterward.
async fn watch_stream_up(
    url: &str,
    id: u64,
    is_live: &impl AsyncFn() -> bool,
) -> Result<Option<String>, Box<dyn std::error::Error>> {
    let mut socket = timeout(HERMES_WELCOME_TIMEOUT, WsStream::connect(url)).await??;
    // A dead path never fails a read, so silence has to: the welcome's own
    // deadline first, then missed keepalives.
    let mut patience = HERMES_WELCOME_TIMEOUT;
    loop {
        let Some(message) = timeout(patience, socket.next_text()).await?? else {
            return Err("hermes closed the socket".into());
        };
        let Ok(value) = sonic_rs::from_str::<sonic_rs::Value>(&message) else {
            continue;
        };
        match value["type"].as_str() {
            Some("welcome") => {
                patience = hermes::welcome_keepalive(&value) * constants::HERMES_KEEPALIVE_MISSES;
                let subscription = format!("record-{id}");
                let subscribe = sonic_rs::json!({
                    "type": "subscribe",
                    "id": subscription,
                    "subscribe": {
                        "id": subscription,
                        "type": "pubsub",
                        "pubsub": { "topic": format!("video-playback-by-id.{id}") },
                    },
                    "timestamp": time::now_iso(),
                });
                socket.send_text(&sonic_rs::to_string(&subscribe)?).await?;
            }
            Some("PING") => socket.send_text(r#"{"type":"PONG"}"#).await?,
            Some("reconnect") => {
                if let Some(next) = value["reconnect"]["url"].as_str() {
                    return Ok(Some(next.to_owned()));
                }
            }
            Some("subscribeResponse") => {
                if value["subscribeResponse"]["result"].as_str() != Some("ok") {
                    return Err("hermes refused the subscription".into());
                }
                if is_live().await {
                    return Ok(None);
                }
            }
            Some("notification") => {
                let stream_up = value["notification"]["pubsub"]
                    .as_str()
                    .and_then(|pubsub| sonic_rs::from_str::<sonic_rs::Value>(pubsub).ok())
                    .is_some_and(|payload| payload["type"].as_str() == Some("stream-up"));
                if stream_up {
                    return Ok(None);
                }
            }
            _ => {}
        }
    }
}

/// One line per variant: id, what it is, and the score a recording ranks by.
fn list_variants(login: &str, variants: &[Variant]) {
    let best = variants.first().map(|variant| variant.id.as_ref());
    println!("{login}: {} variant(s)", variants.len());
    for variant in variants {
        let resolution = variant
            .res
            .map_or_else(|| "?".to_owned(), |(w, h)| format!("{w}x{h}"));
        let score = variant.score.map_or(0, std::num::NonZeroU16::get);
        let kind = match variant.kind {
            VariantKind::Landscape => "landscape",
            VariantKind::Portrait => "portrait",
            VariantKind::Audio => "audio",
            VariantKind::ERmtp => "ertmp",
        };
        println!(
            "  {:<20} {:<10} {:<9} score {:>2}{}",
            variant.id,
            resolution,
            kind,
            score,
            if Some(variant.id.as_ref()) == best {
                "  (best)"
            } else {
                ""
            }
        );
    }
}

/// The backend: every channel, the recorder, notifications and the admin RPC.
async fn daemon(cfg: &Config, args: &Daemon) -> Result<(), Box<dyn std::error::Error>> {
    let client = Rc::new(Client::new());
    // First of all, because it is what makes this the only daemon: a second one
    // would record the same broadcasts into the same files. `--no-admin` is the
    // way to run one beside it on purpose, and it leaves the pid file alone too.
    let admin = if args.no_admin {
        None
    } else {
        let endpoint = args
            .admin
            .clone()
            .unwrap_or_else(|| siphon_shared::riffle::admin_endpoint(config::APP_ID));
        let listener = riffle::AdminListener::bind(endpoint.clone())
            .await
            .map_err(|error| format!("cannot listen on {endpoint}: {error}"))?;
        if let Err(error) = pid::write(config::APP_ID) {
            error!(%error, "failed to write the daemon pid file");
        }
        Some(listener)
    };

    let arena = Rc::new(ArenaSet::new());

    // Global: one client, one slot pool, one downloader queue for every stream.
    let (downloaders_tx, downloaders_rx) = kanal::bounded(32);
    downloader::spawn_downloaders::<{ constants::DOWNLOAD_TASKS }>(&client, &downloaders_rx);

    let notifier = args
        .notify
        .as_ref()
        .map(|url| notify::Notifier::new(Rc::clone(&client), url.clone()));

    let bus = Bus::new();
    // Loaded before the registry because the recording settings live in the
    // persisted config: a `--output` on the command line is a dev override only.
    let config_path = config::default_path(config::APP_ID);
    let (config, config_problem) = config::load(&config_path);
    // No token either: the credential is in `auth.json`, and the app loop
    // validates and refreshes it.
    // Unbounded by design: every producer is a job already in flight (one
    // connect, one baseline, one save or update at a time, one timeout per
    // subscription, one avatar per channel), and the app loop drains this on
    // every pass. A bound would have to drop completions, which loses state; a
    // few boxes queued is the lesser cost.
    let (jobs_tx, jobs_rx) = kanal::unbounded();
    let registry = Registry::new(
        Rc::clone(&client),
        arena,
        downloaders_tx.to_async(),
        RegistryOptions {
            client_id: cfg.client_id.clone(),
            device_id: config.device_id,
            recording: RegistryRecording {
                output: args
                    .output
                    .clone()
                    .or_else(|| config.record_dir.as_deref().map(std::path::PathBuf::from)),
                dual_format: config.record_dual_format,
                quality: config.recording.quality,
            },
            notify: notifier,
            keep_runs: args.keep_runs,
        },
        Rc::clone(&bus),
        jobs_tx.clone(),
    );
    registry.sync_channels(&config.channels);

    let (accept_tx, accept_rx) = kanal::bounded(constants::ACCEPT_QUEUE);
    let mut trust = None;
    let mut trust_shared = siphon_shared::riffle::quic::SharedTrust::default();
    if let Some(admin) = admin {
        compio::runtime::spawn(admin.serve(accept_tx.clone())).detach();
        // The pipe is the local transport and is always bound. QUIC exists for
        // another machine, so `network.listen` empty means no UDP listener at
        // all — that emptiness is the whole remote gate.
        if !config.network.listen.is_empty() {
            let dir = siphon_shared::riffle::state_dir(config::APP_ID);
            let daemon_trust = siphon_shared::riffle::quic::Trust::new(&dir);
            // A malformed allowlist is a startup error: the alternative is a
            // daemon that trusts nobody for a reason nobody can see. The same
            // read seeds the snapshot the verifier starts with; the loop's tick
            // keeps it current from here, so the verifier never reads a file.
            let snapshot = daemon_trust.snapshot()?;
            trust_shared = siphon_shared::riffle::quic::SharedTrust::new(snapshot);
            match siphon_shared::riffle::quic::Identity::load_or_create(&dir) {
                Ok(identity) => {
                    let identity = Rc::new(identity);
                    riffle::spawn_quic_listeners(
                        &identity,
                        &daemon_trust,
                        &trust_shared,
                        &config.network.listen,
                        &accept_tx,
                    );
                    trust = Some(daemon_trust);
                }
                Err(error) => {
                    error!(%error, "quic: no pinned identity, the remote listener is off");
                }
            }
        }
    }
    let mut app = App::new(AppInit {
        config,
        config_path,
        chat_history_path: Some(siphon_shared::riffle::state_dir(config::APP_ID).join("chat.db")),
        client: Rc::clone(&client),
        registry,
        bus,
        accept: accept_rx.to_async(),
        jobs: jobs_rx.to_async(),
        jobs_tx,
        client_id: cfg.client_id.clone(),
        trust,
        trust_shared,
    });
    if let Some(problem) = config_problem {
        app.set_error(problem);
    }
    compio::runtime::spawn(app.run()).detach();

    // Nothing else owns the process now: the app loop and the downloaders run
    // detached, so park here rather than returning and tearing them down.
    std::future::pending::<Result<(), Box<dyn std::error::Error>>>().await
}

/// Opens a pairing window and approves one client by the code both sides
/// derived from its handshake.
///
/// The window is a file, because the daemon that owns the QUIC listener is a
/// separate process: this writes `pairing.json` into the state directory, the
/// running daemon's verifier reads it to admit one unknown key, the daemon
/// writes the attempt's code back, and this prints it and writes the answer. An
/// attempt that is replaced while the operator is looking at it is asked about
/// again, with the new code.
/// Nothing else is started — no registry, no HTTP client, no UI.
///
/// Deliberately synchronous: nothing else runs in this process, so the one
/// thread it owns can block on the console. It never touches the daemon's
/// reactor, which is in the other process.
fn pair(args: &Pair) -> Result<(), Box<dyn std::error::Error>> {
    use std::io::Write as _;

    use siphon_shared::riffle::quic::Identity;
    use siphon_shared::riffle::quic::PairingAttempt;
    use siphon_shared::riffle::quic::PairingWindow;
    use siphon_shared::riffle::quic::Trust;

    /// How often the window file is looked at. A person is typing at one end,
    /// so this is the cheap half of a two-process handshake, not a hot loop.
    const POLL: std::time::Duration = std::time::Duration::from_millis(200);

    let config = config::read(&config::default_path(config::APP_ID))?.unwrap_or_default();
    if config.network.listen.is_empty() {
        return Err(
            "network.listen is empty in config.json: this daemon has no remote listener to pair with"
                .into(),
        );
    }
    let state = siphon_shared::riffle::state_dir(config::APP_ID);
    std::fs::create_dir_all(&state)?;
    let trust = Trust::new(&state);
    // The same key the daemon presents: the client pins it, and printing it
    // here is what lets an operator compare what the UI remembered.
    let identity = Identity::load_or_create(&state)?;
    // The same allowlist the daemon's verifier reads, and the same rule: a
    // malformed file is an error, not "everybody is revoked".
    let peers = siphon_shared::riffle::quic::Peers::load(trust.peers())?;

    println!("daemon key: {}", identity.pin());
    for addr in &config.network.listen {
        println!("address:    {addr}");
    }
    println!("paired:     {} client(s)", peers.entries().len());
    let window = std::time::Duration::from_secs(args.timeout.max(1));
    let opened = PairingWindow::open(trust.pairing(), window)?;
    println!(
        "window open for {} s; waiting for a client to connect...",
        window.as_secs()
    );

    let deadline = std::time::Instant::now() + window;
    let mut asked: Option<PairingAttempt> = None;
    loop {
        std::thread::sleep(POLL);
        let Some(current) = PairingWindow::read(trust.pairing()) else {
            return Err("the pairing window was removed".into());
        };
        // Another `pair` replaced the window: this one is no longer the window
        // the daemon is looking at.
        if current.expires_ms() != opened.expires_ms() {
            return Err("another pairing window replaced this one".into());
        }
        let Some(attempt) = current.attempt().cloned() else {
            if std::time::Instant::now() >= deadline {
                let _ = PairingWindow::close(trust.pairing());
                println!("no client connected before the window closed");
                return Ok(());
            }
            continue;
        };
        if attempt.decision != siphon_shared::riffle::quic::Decision::Pending {
            // Answered by another `pair` that shares this window.
            return Ok(());
        }

        println!();
        if let Some(asked) = &asked {
            println!("another client connected; your answer was not used");
            if asked.sas == attempt.sas {
                println!("WARNING: it has the same code but another key. Refuse it.");
            }
        }
        println!("pairing code: {}", attempt.sas);
        println!("client key:   {}", attempt.spki);
        print!("approve this client? [y/N] ");
        std::io::stdout().flush()?;
        let mut answer = String::new();
        std::io::stdin().read_line(&mut answer)?;
        let approve = matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes");
        if !PairingWindow::decide(trust.pairing(), &attempt, approve)? {
            asked = Some(attempt);
            continue;
        }
        if approve {
            println!("approved: the client finishes the handshake on its side");
        } else {
            println!("refused; the client is dropped");
            let _ = PairingWindow::close(trust.pairing());
        }
        return Ok(());
    }
}

#[cfg(all(test, not(miri)))]
mod tests {
    use super::*;

    #[test]
    fn cli_parses_the_modes() {
        let daemon = Config::try_parse_from(["app", "daemon"]).expect("daemon");
        let Command::Daemon(args) = daemon.command else {
            panic!("expected daemon");
        };
        assert!(args.admin.is_none());
        assert!(!args.no_admin);

        // `-c` is not a daemon option.
        assert!(Config::try_parse_from(["app", "daemon", "-c", "sunnys"]).is_err());
        // Nor is the token: it reaches the daemon through `auth.json` only, so
        // no startup entry ever carries a secret.
        assert!(Config::try_parse_from(["app", "daemon", "--auth-token", "t"]).is_err());

        let record = Config::try_parse_from(["app", "record", "sunnys", "--auth-token", "t"])
            .expect("record token");
        let Command::Record(args) = record.command else {
            panic!("expected record");
        };
        assert_eq!(args.auth_token.as_deref(), Some("t"));

        let pair = Config::try_parse_from(["app", "pair"]).expect("pair");
        let Command::Pair(args) = pair.command else {
            panic!("expected pair");
        };
        assert_eq!(args.timeout, 120);
        let pair = Config::try_parse_from(["app", "pair", "--timeout", "30"]).expect("pair");
        let Command::Pair(args) = pair.command else {
            panic!("expected pair");
        };
        assert_eq!(args.timeout, 30);
    }
}
