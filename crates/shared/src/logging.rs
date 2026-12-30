//! Where a program's log goes.
//!
//! The UI is a windowed program and starts the daemon without a console, so
//! what either prints, a panic message included, would be lost. Both write a
//! JSONL file in [`state_dir`](crate::riffle::state_dir) instead: one object
//! per event, with fields flattened and the current span attached, so `jq` can
//! pull one stream's lines out of either. When stdout is a terminal the same
//! events are printed there too.

use std::fs::File;
use std::io::IsTerminal as _;
use std::io::Write;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::MutexGuard;
use std::sync::PoisonError;

use tracing_subscriber::EnvFilter;
use tracing_subscriber::fmt;
use tracing_subscriber::prelude::*;

/// A log this large is moved to `<name>.log.old`. One generation is enough to
/// debug a crash that came with a restart.
const MAX_LOG_BYTES: u64 = 4 * 1024 * 1024;

/// Installs the subscriber and the panic hook. A log that cannot be opened is
/// reported on the terminal and otherwise ignored: it is only a log.
pub fn init(path: &Path) {
    let log = LogFile::open(path.to_owned(), MAX_LOG_BYTES);
    let failed = log.file.is_none();
    // Without a directive the default is `error` only, which would make the
    // file useless: it exists to be read back after something went wrong.
    // The PulseAudio client calls every ordinary disconnect an error.
    let filter =
        EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info,pulseaudio=off"));
    let file_layer = fmt::layer()
        .json()
        .flatten_event(true)
        .with_current_span(true)
        .with_span_list(false)
        .with_ansi(false)
        .with_writer(Writer(Mutex::new(log)))
        .with_filter(filter.clone());
    let console_layer = std::io::stdout()
        .is_terminal()
        .then(|| fmt::layer().with_filter(filter));
    tracing_subscriber::registry()
        .with(file_layer)
        .with(console_layer)
        .init();
    log_panics();
    if failed {
        tracing::error!(target: "logging", path = %path.display(), "could not open the log; output is discarded");
    } else {
        tracing::info!(target: "logging", path = %path.display(), "log opened");
    }
}

/// Writes a panic's message to the log before the process aborts. The default
/// hook prints to stderr, which is nowhere, or the log a rotation has already
/// moved away.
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

/// The open log and how full it is.
struct LogFile {
    path: PathBuf,
    file: Option<File>,
    len: u64,
    cap: u64,
}

impl LogFile {
    fn open(path: PathBuf, cap: u64) -> Self {
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let mut log = Self {
            path,
            file: None,
            len: 0,
            cap,
        };
        log.reopen();
        if log.len > cap {
            log.rotate();
        }
        log
    }

    fn reopen(&mut self) {
        self.file = File::options()
            .create(true)
            .append(true)
            .open(&self.path)
            .ok();
        self.len = self
            .file
            .as_ref()
            .and_then(|file| file.metadata().ok())
            .map_or(0, |meta| meta.len());
    }

    fn rotate(&mut self) {
        let _ = std::fs::rename(&self.path, self.path.with_extension("log.old"));
        self.reopen();
        // A rename that failed is tried again a whole log later, not on every
        // line.
        self.len = 0;
    }

    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if self.len > self.cap {
            self.rotate();
        }
        // Best-effort: a full disk must not stop playback.
        let Some(file) = &mut self.file else {
            return Ok(buf.len());
        };
        let written = file.write(buf)?;
        self.len += written as u64;
        Ok(written)
    }
}

/// The lock is held for one event line: any thread of the UI may log.
struct Writer(Mutex<LogFile>);

struct Line<'a>(MutexGuard<'a, LogFile>);

impl Write for Line<'_> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.write(buf)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.0.file.as_mut().map_or(Ok(()), Write::flush)
    }
}

impl<'a> fmt::MakeWriter<'a> for Writer {
    type Writer = Line<'a>;

    fn make_writer(&'a self) -> Self::Writer {
        Line(self.0.lock().unwrap_or_else(PoisonError::into_inner))
    }
}

#[cfg(all(test, not(miri)))]
mod tests {
    use super::*;

    #[test]
    fn a_log_that_fills_up_while_running_moves_aside_and_starts_over() {
        let dir = std::env::temp_dir().join(format!("siphon-log-{}", std::process::id()));
        let path = dir.join("daemon.log");
        let mut log = LogFile::open(path.clone(), 10);
        for line in ["first line\n", "second\n", "third\n"] {
            log.write(line.as_bytes()).unwrap();
        }
        assert_eq!(
            std::fs::read_to_string(dir.join("daemon.log.old")).unwrap(),
            "first line\n"
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "second\nthird\n");
        std::fs::remove_dir_all(&dir).ok();
    }
}
