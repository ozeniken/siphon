//! Where the window's output goes.
//!
//! A release build has no console (`windows_subsystem`), so its events go to
//! `ui.log` beside the daemon's log, in [`siphon_shared::riffle::state_dir`]. The
//! file is JSONL like the daemon's, so one `jq` reads both, and it is rotated at
//! startup past the same size.

use std::io::IsTerminal as _;
use std::sync::Arc;

use tracing_subscriber::EnvFilter;
use tracing_subscriber::fmt;
use tracing_subscriber::prelude::*;

/// Installs the subscriber: JSON events are appended to the log, and the same
/// JSON events go to stdout when it is a terminal. The default filter is
/// `info`, matching the daemon's: the file exists to be read back after
/// something went wrong, and a notification that failed to show is exactly
/// the kind of thing nobody can report without it.
pub fn init() {
    let console = std::io::stdout().is_terminal();
    let path = siphon_shared::riffle::state_dir(crate::service::APP_ID).join("ui.log");
    let file = siphon_shared::riffle::open_log(&path);
    let failed = file.is_none();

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
            .json()
            .flatten_event(true)
            .with_current_span(true)
            .with_span_list(false)
            .with_ansi(false)
            .with_writer(std::io::stdout)
            .with_filter(filter)
    });

    tracing_subscriber::registry()
        .with(file_layer)
        .with(console_layer)
        .init();

    if failed {
        // Nothing to fall back to: keep running, it is a log. The failure is
        // itself one of the JSON events, not a stray text line.
        tracing::error!(target: "logging", path = %path.display(), "could not open the ui log; output is discarded");
    }
    log_panics();
    tracing::info!(target: "logging", path = %path.display(), "ui log");
}

/// Writes a panic's message to the log before the process aborts: the default
/// hook prints to stderr, which a release build does not have. wgpu reports a
/// fatal GPU error this way, so this is where its description lands.
fn log_panics() {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let thread = std::thread::current();
        tracing::error!(
            target: "panic",
            thread = thread.name().unwrap_or("<unnamed>"),
            location = info.location().map(tracing::field::display),
            "{}",
            info.payload_as_str().unwrap_or("non-string panic payload"),
        );
        previous(info);
    }));
}
