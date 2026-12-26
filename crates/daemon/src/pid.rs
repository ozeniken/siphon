//! PID file for the UI's process-level restart.

/// Records this process at [`siphon_shared::riffle::pid_path`].
pub fn write(app_id: &str) -> std::io::Result<()> {
    let path = siphon_shared::riffle::pid_path(app_id);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(path, std::process::id().to_string())
}
