//! Where the daemon's output goes.
//!
//! The UI starts the daemon with no console, so without this everything it
//! prints — including the message a panic prints before `abort` — is lost. The
//! log lives in [`siphon_shared::riffle::state_dir`], next to nothing the user edits, and
//! is rotated at startup so a daemon left running for weeks cannot fill a disk.
//!
//! The file is JSONL: one object per event, with fields flattened and the
//! current span attached, so a stream's logs can be pulled out with `jq`.
//! A console is still a console: when stdout is a terminal the same events are
//! printed in the normal multi-line format, which is what makes
//! `cargo run -p daemon -- play` read like a normal program.

use std::io::IsTerminal as _;
use std::sync::Arc;

use tracing_subscriber::EnvFilter;
use tracing_subscriber::fmt;
use tracing_subscriber::prelude::*;

/// Installs the subscriber: JSON events are appended to the log, and the same
/// events are printed in full when stdout is a terminal.
pub fn init(app_id: &str) {
    let console = std::io::stdout().is_terminal();
    let path = siphon_shared::riffle::log_path(app_id);
    let file = siphon_shared::riffle::open_log(&path);
    let failed = file.is_none();

    // The default is `error` only, which would make the file useless: it exists
    // to be read back after something went wrong. One filter per layer, so a
    // `RUST_LOG` directive means the same thing in both places.
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    let file_layer = file.map(|file| {
        fmt::layer()
            .json()
            .flatten_event(true)
            .with_current_span(true)
            .with_span_list(false)
            .with_ansi(false)
            // A write that fails is dropped: a full disk must not stop anything.
            .with_writer(Arc::new(file))
            .with_filter(filter.clone())
    });
    let console_layer = console.then(|| {
        fmt::layer()
            .with_ansi(true)
            .with_writer(std::io::stdout)
            .with_filter(filter)
    });

    tracing_subscriber::registry()
        .with(file_layer)
        .with(console_layer)
        .init();

    if failed {
        // Nothing to fall back to: keep running, it is a log.
        eprintln!("could not open {}; output is discarded", path.display());
    }
    tracing::info!(target: "logging", path = %path.display(), "daemon log");
}
