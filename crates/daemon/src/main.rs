// compio tasks are deliberately !Send (one thread-per-core reactor).
#![allow(clippy::future_not_send)]

mod adapt;
mod app;
mod arena;
mod auth;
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
mod link;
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
mod segment_data;
mod sha1;
mod spending;
mod spool;
mod storage;
#[cfg(test)]
mod testing;
mod time;
mod unmute;
mod update;
mod user_card;
mod utils;
mod variant;
mod visits;
mod vods;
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
use tracing::error;

use crate::app::App;
use crate::app::AppInit;
use crate::arena::ArenaSet;
use crate::bus::Bus;
use crate::http::Client;
use crate::registry::Options as RegistryOptions;
use crate::registry::Recording as RegistryRecording;
use crate::registry::Registry;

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
    /// Run the backend: pipelines, the stream registry and the Riffle listener
    Daemon(Daemon),
    /// Open a window in which one remote UI can pair, and approve it by code
    Pair(Pair),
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
        Command::Daemon(args) => daemon(&cfg, args).await,
        Command::Pair(args) => pair(args),
    };
    // Returning it prints it, but a daemon the UI started has no console.
    if let Err(error) = &result {
        error!(%error, "stopped");
    }
    result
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
    let (stored, config_problem) = config::load(&config_path);
    let config::Stored { config, private } = stored;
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
            device_id: private.device_id,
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
    compio::runtime::spawn_blocking(|| siphon_shared::picture::remove_old_folders(config::APP_ID))
        .detach();
    let mut app = App::new(AppInit {
        config,
        broadcasts_path: Some(config_path.with_file_name("broadcasts.json")),
        private,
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
    app.look_for_unfinished_update();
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

    let config::Stored { config, .. } =
        config::read(&config::default_path(config::APP_ID))?.unwrap_or_default();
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
