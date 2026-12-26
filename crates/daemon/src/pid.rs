//! PID file for the UI's process-level restart.
//!
//! The UI cannot rely on RPC to restart a daemon that is frozen, so it records
//! the PID here at startup and terminates the process directly.

pub fn write(app_id: &str) -> std::io::Result<()> {
    let path = siphon_shared::riffle::pid_path(app_id);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(path, std::process::id().to_string())
}
