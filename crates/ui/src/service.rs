//! Finding, starting and restarting the daemon process.
//!
//! A frozen daemon cannot answer an RPC restart, so this path is strictly
//! process-level: the daemon records its PID, the UI terminates that process and
//! starts a fresh one. Nothing is ever killed by name: `siphon-daemon record`
//! and another build's daemon run under the same one.

use std::path::PathBuf;
use std::process::Command;
use std::process::Stdio;
use std::time::Duration;

pub use siphon_shared::riffle::APP_ID;
use siphon_shared::riffle::DEBUG_ID;
use siphon_shared::riffle::quic;
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

fn endpoint() -> String {
    siphon_shared::riffle::admin_endpoint(APP_ID)
}

/// This client's QUIC identity: the certificate a paired daemon remembers.
///
/// Made on first use and stable across restarts, exactly like the daemon's: a
/// new key is a fresh pairing on every daemon this client talks to, so the file
/// is never regenerated on purpose. It lives in the app data directory beside
/// the avatar cache, not in the daemon's state directory, because it is this
/// client's own.
///
/// Runs on the RPC worker or the pairing screen, never the frame loop: it is a
/// one-off file read that may generate a key the first time.
pub fn identity() -> Result<quic::Identity, quic::Error> {
    quic::Identity::load_or_create_client(&siphon_shared::riffle::data_dir(APP_ID))
}

/// Whether the daemon's admin endpoint accepts a connection.
#[must_use]
pub fn reachable() -> bool {
    siphon_shared::riffle::probe(&endpoint())
}

/// Starts the daemon when the UI comes up and nothing is listening yet.
pub fn ensure_running() {
    if !reachable() {
        start();
    }
}

/// Stops the daemon: the window's exit runs this synchronously, so quitting the
/// UI never leaves a headless daemon holding the recordings. Returns whether
/// none is left.
///
/// The common case is one or two waits; the rest are for a frozen daemon, which
/// is killed.
pub fn stop() -> bool {
    let Some(pid) = read_pid().filter(|pid| is_daemon(*pid)) else {
        // A daemon that crashed leaves its PID file behind, and there is
        // nothing to stop.
        let stopped = !reachable();
        if !stopped {
            tracing::error!(target: "service", "a daemon is listening but its pid is unknown");
        }
        return stopped;
    };
    tracing::info!(target: "service", "stopping daemon pid {pid}");
    terminate(pid);
    if wait_until(STOP_WAITS, || !is_daemon(pid)) {
        return true;
    }
    tracing::warn!(target: "service", "daemon pid {pid} did not stop, killing it");
    kill(pid);
    let stopped = wait_until(KILL_WAITS, || !is_daemon(pid));
    if !stopped {
        tracing::error!(target: "service", "daemon pid {pid} did not stop");
    }
    stopped
}

/// Force-restarts the daemon. Runs on its own thread: the UI thread must never
/// block, and a frozen daemon may take a few seconds to go away.
pub fn restart() {
    if !stop() {
        return;
    }
    for _ in 0..START_ATTEMPTS {
        start();
        if wait_until(START_WAITS, reachable) {
            tracing::info!(target: "service", "daemon is up");
            return;
        }
    }
    tracing::error!(target: "service", "daemon did not come up after restart");
}

/// How long between probes.
const RETRY: Duration = Duration::from_millis(100);
/// Probes before concluding the terminated daemon is still up.
const STOP_WAITS: u32 = 40;
/// Probes after the forced kill.
const KILL_WAITS: u32 = 20;
/// Probes per start attempt.
const START_WAITS: u32 = 40;
/// Start attempts before giving up.
const START_ATTEMPTS: u32 = 3;

/// Probes `done` up to `waits` times, and returns whether it came true.
fn wait_until(waits: u32, done: impl Fn() -> bool) -> bool {
    for _ in 0..waits {
        if done() {
            return true;
        }
        std::thread::sleep(RETRY);
    }
    done()
}

/// Spawns the daemon next to this executable (or `SIPHON_DAEMON`).
pub fn start() {
    let path = daemon_path();
    let mut command = Command::new(&path);
    command.arg("daemon").stdin(Stdio::null());
    inherit_log(&mut command);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt as _;

        command.creation_flags(CREATE_NO_WINDOW);
    }
    // Its own process group, so a Ctrl-C on the UI — or the terminal that started
    // it being closed — is not also a signal to the daemon this UI started.
    #[cfg(not(windows))]
    {
        use std::os::unix::process::CommandExt as _;

        command.process_group(0);
    }
    match command.spawn() {
        Ok(child) => tracing::info!(
            target: "service",
            "started {} (pid {})",
            path.display(),
            child.id()
        ),
        Err(error) => tracing::error!(
            target: "service",
            "failed to start {}: {error}",
            path.display()
        ),
    }
}

/// Points the child's stdout and stderr at the daemon's log file.
///
/// The daemon logs through tracing, which writes to that file itself; this
/// catches what bypasses it — the message a panic prints before `abort`, and
/// anything a startup warning writes before the subscriber exists.
fn inherit_log(command: &mut Command) {
    let path = siphon_shared::riffle::log_path(APP_ID);
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let opened = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path);
    match opened {
        Ok(file) => {
            let copy = file.try_clone();
            command.stdout(Stdio::from(file));
            match copy {
                Ok(copy) => {
                    command.stderr(Stdio::from(copy));
                }
                Err(error) => {
                    tracing::warn!(target: "service", %error, "daemon stderr is discarded");
                    command.stderr(Stdio::null());
                }
            }
        }
        Err(error) => {
            tracing::warn!(
                target: "service",
                path = %path.display(),
                %error,
                "cannot open the daemon log; its output is discarded"
            );
            command.stdout(Stdio::null()).stderr(Stdio::null());
        }
    }
}

fn read_pid() -> Option<u32> {
    std::fs::read_to_string(siphon_shared::riffle::pid_path(APP_ID))
        .ok()?
        .trim()
        .parse()
        .ok()
}

/// Whether `pid` is a running daemon. A stale PID may have been reused, so the
/// process has to be running the daemon's executable.
#[cfg(windows)]
fn is_daemon(pid: u32) -> bool {
    use windows_sys::Win32::System::Threading::PROCESS_QUERY_LIMITED_INFORMATION;
    use windows_sys::Win32::System::Threading::QueryFullProcessImageNameW;

    with_process(pid, PROCESS_QUERY_LIMITED_INFORMATION, |handle| {
        let mut buffer = [0u16; 1024];
        let mut length = buffer.len() as u32;
        // SAFETY: the handle is open, the buffer is live and `length` starts at
        // its capacity.
        let read =
            unsafe { QueryFullProcessImageNameW(handle, 0, buffer.as_mut_ptr(), &raw mut length) };
        // An exited process some handle still names has no image to report.
        read != 0
            && String::from_utf16_lossy(&buffer[..length as usize])
                .to_ascii_lowercase()
                .rsplit('\\')
                .next()
                .is_some_and(is_daemon_name)
    })
}

/// Whether `pid` is a running daemon. A stale PID may have been reused, so the
/// process has to be running the daemon's executable.
#[cfg(not(windows))]
fn is_daemon(pid: u32) -> bool {
    std::fs::read_link(format!("/proc/{pid}/exe")).is_ok_and(|exe| is_daemon_exe(&exe))
}

/// Whether a `/proc/<pid>/exe` target is the daemon's executable. The kernel
/// marks one that was replaced since it started, as every rebuild does.
#[cfg(not(windows))]
fn is_daemon_exe(exe: &std::path::Path) -> bool {
    exe.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| is_daemon_name(name.strip_suffix(" (deleted)").unwrap_or(name)))
}

/// Whether a file name is one the daemon goes by. Cargo builds `siphon-daemon`,
/// and `nix/windows-installer.nix` packages a test build as `siphon-dev-daemon`.
fn is_daemon_name(name: &str) -> bool {
    let name = name.strip_suffix(std::env::consts::EXE_SUFFIX);
    matches!(name, Some("siphon-daemon" | "siphon-dev-daemon"))
}

/// Asks the daemon to exit. Windows has no such request for a process without a
/// window, so there it is the same as [`kill`].
fn terminate(pid: u32) {
    #[cfg(windows)]
    kill(pid);
    #[cfg(not(windows))]
    signal(pid, "-TERM");
}

fn kill(pid: u32) {
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::Threading::PROCESS_TERMINATE;
        use windows_sys::Win32::System::Threading::TerminateProcess;

        with_process(pid, PROCESS_TERMINATE, |handle| {
            // SAFETY: the handle is open with the right this call needs.
            unsafe { TerminateProcess(handle, 1) != 0 }
        });
    }
    #[cfg(not(windows))]
    signal(pid, "-KILL");
}

#[cfg(not(windows))]
fn signal(pid: u32, signal: &str) {
    if let Err(error) = Command::new("kill")
        .args([signal, &pid.to_string()])
        .status()
    {
        tracing::error!(target: "service", "could not run kill: {error}");
    }
}

/// Runs `with` on a handle to `pid`, or returns `false` when it cannot be
/// opened.
#[cfg(windows)]
fn with_process(
    pid: u32,
    access: u32,
    with: impl FnOnce(windows_sys::Win32::Foundation::HANDLE) -> bool,
) -> bool {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::OpenProcess;

    // SAFETY: the returned handle is owned by this function and closed below.
    let handle = unsafe { OpenProcess(access, 0, pid) };
    if handle.is_null() {
        return false;
    }
    let result = with(handle);
    // SAFETY: the handle is valid and owned here.
    unsafe { CloseHandle(handle) };
    result
}

fn daemon_path() -> PathBuf {
    if let Some(path) = std::env::var_os("SIPHON_DAEMON") {
        return PathBuf::from(path);
    }
    let name = |name: &str| format!("{name}{}", std::env::consts::EXE_SUFFIX);
    let Ok(exe) = std::env::current_exe() else {
        return PathBuf::from(name("siphon-daemon"));
    };
    let packaged = exe.with_file_name(name("siphon-dev-daemon"));
    if DEBUG_ID && packaged.exists() {
        packaged
    } else {
        exe.with_file_name(name("siphon-daemon"))
    }
}

#[cfg(all(test, not(windows)))]
mod tests {
    use std::path::Path;

    use super::*;

    #[test]
    fn only_the_daemons_executable_is_a_daemon() {
        assert!(is_daemon_exe(Path::new("/opt/siphon/siphon-daemon")));
        assert!(is_daemon_exe(Path::new(
            "/opt/siphon/siphon-daemon (deleted)"
        )));
        assert!(is_daemon_exe(Path::new("/opt/siphon/siphon-dev-daemon")));
        assert!(!is_daemon_exe(Path::new("/opt/siphon/siphon")));
        assert!(!is_daemon_exe(Path::new("/opt/siphon/siphon-dev")));
        assert!(!is_daemon(std::process::id()));
    }
}
