//! Where the daemon's admin surface lives.
//!
//! Windows uses a named pipe, Unix a domain socket. Neither is a TCP port, so
//! the admin surface can never follow `--bind 0.0.0.0`, and the OS access
//! check is the process user's.

use std::path::PathBuf;

/// Whether this build goes by the debug id: every debug build, and a release
/// build made with the `debug-id` feature.
pub const DEBUG_ID: bool = cfg!(any(debug_assertions, feature = "debug-id"));

/// Names this program's directories, endpoint and window. A build with the
/// debug id runs beside the installed app without sharing its daemon, login or
/// channels.
///
/// `nix/windows-installer.nix` looks for the debug id in the executables it
/// packages, so the two have to be changed together.
pub const APP_ID: &str = if DEBUG_ID {
    "com.iken.siphon.debug"
} else {
    "com.iken.siphon"
};

/// What this program calls itself. Siphon Dev can be installed beside Siphon, so
/// everything a person or Windows tells the two apart by has to differ.
pub const APP_NAME: &str = if DEBUG_ID { "Siphon Dev" } else { "Siphon" };

/// The endpoint for one app id: a pipe name on Windows, a socket path on Unix.
///
/// Fixed for one user, so there is one daemon to find and only one can have it.
/// Pipe names are shared by everybody logged in to a Windows machine, so that
/// name carries a hash of the user's own data directory.
#[must_use]
pub fn admin_endpoint(app_id: &str) -> String {
    #[cfg(windows)]
    {
        let user = crate::fnv1a(data_dir(app_id).to_string_lossy().as_bytes());
        format!(r"\\.\pipe\siphon-{app_id}-{user:016x}")
    }
    #[cfg(unix)]
    {
        let dir =
            std::env::var_os("XDG_RUNTIME_DIR").map_or_else(std::env::temp_dir, PathBuf::from);
        dir.join(format!("siphon-{app_id}.sock"))
            .to_string_lossy()
            .into_owned()
    }
}

/// Where one app id keeps its state that is not configuration: the log, and
/// later anything else that is rewritten rather than edited by a person.
///
/// Windows uses `%LOCALAPPDATA%`; Unix uses `XDG_STATE_HOME` (`~/.local/state`)
/// for the same reason — a log is per-machine and per-user, and must not travel
/// with a synced config directory.
#[must_use]
pub fn state_dir(app_id: &str) -> PathBuf {
    #[cfg(windows)]
    let base = std::env::var_os("LOCALAPPDATA").map_or_else(std::env::temp_dir, PathBuf::from);
    #[cfg(unix)]
    let base = std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".local/state")))
        .unwrap_or_else(std::env::temp_dir);
    base.join(app_id)
}

/// Where one app id keeps its per-user data: the avatar cache and this
/// client's QUIC identity.
///
/// Windows uses `%LOCALAPPDATA%`; Unix uses `XDG_DATA_HOME` (`~/.local/share`).
/// The same directory on both sides of one machine is harmless — a cache is
/// named by content — but not the *same* path on a remote UI, hence the split
/// from [`state_dir`]: state is per-daemon, data belongs to the client.
#[must_use]
pub fn data_dir(app_id: &str) -> PathBuf {
    dirs::data_local_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join(app_id)
}

/// The daemon's log: everything it prints, plus the panic message that would
/// otherwise be lost when the UI spawned it with no console.
#[must_use]
pub fn log_path(app_id: &str) -> PathBuf {
    state_dir(app_id).join("daemon.log")
}

/// Where the daemon records its process id: a frozen daemon answers no RPC, so
/// the UI restarts it by terminating the process.
#[must_use]
pub fn pid_path(app_id: &str) -> PathBuf {
    data_dir(app_id).join("daemon.pid")
}

/// Whether a daemon is listening on `endpoint`, without blocking.
///
/// Used by the UI before it spawns the daemon and by the restart path while it
/// waits for the old process to release the endpoint.
#[must_use]
pub fn probe(endpoint: &str) -> bool {
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::Pipes::WaitNamedPipeW;

        let name: Vec<u16> = endpoint.encode_utf16().chain([0]).collect();
        // A zero timeout only checks whether an instance is available now.
        // SAFETY: `name` is nul-terminated and live for the call.
        unsafe { WaitNamedPipeW(name.as_ptr(), 0) != 0 }
    }
    #[cfg(unix)]
    {
        std::os::unix::net::UnixStream::connect(endpoint).is_ok()
    }
}

/// Opens the client side of `endpoint`.
#[cfg(windows)]
pub(crate) async fn connect(
    endpoint: &str,
) -> std::io::Result<compio::fs::named_pipe::NamedPipeClient> {
    compio::fs::named_pipe::ClientOptions::new()
        .open(endpoint)
        .await
}

/// Opens the client side of `endpoint`.
#[cfg(unix)]
pub(crate) async fn connect(endpoint: &str) -> std::io::Result<compio::net::UnixStream> {
    compio::net::UnixStream::connect(endpoint).await
}
