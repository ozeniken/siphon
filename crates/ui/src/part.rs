//! Saves a part of a recording as a file on this machine.
//!
//! The daemon cuts the part and sends the file, because the recording is on its
//! disk and that may be another machine's.

// compio is thread-per-core: this runs on the RPC thread, so its futures are
// deliberately !Send.
#![allow(clippy::future_not_send)]

use std::cell::Cell;
use std::io;
use std::path::Path;
use std::path::PathBuf;
use std::rc::Rc;

use compio::io::AsyncWriteAtExt as _;
use siphon_shared::riffle::Client;
use siphon_shared::riffle::Request;
use siphon_shared::riffle::Response;
use siphon_shared::riffle::StreamKey;

use crate::format::format_duration_ms;

/// Which part of which recording, in broadcast milliseconds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cut {
    pub key: StreamKey,
    pub from_ms: u64,
    pub to_ms: u64,
    /// What the file is called, before the moments.
    pub name: String,
}

/// How saving a part goes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Saving {
    /// This much of it is done.
    Percent(u64),
    /// The file it is in.
    Saved(PathBuf),
    /// Why it is not saved. `None` when it was called off.
    Failed(Option<String>),
}

/// Where saved parts go: `Siphon` in this machine's videos.
fn folder() -> io::Result<PathBuf> {
    dirs::video_dir()
        .or_else(dirs::home_dir)
        .map(|folder| folder.join("Siphon"))
        .ok_or_else(|| io::Error::other("this computer has no folder for videos"))
}

/// The file's name without its ending, of nothing a file system refuses.
fn file_name(cut: &Cut) -> String {
    let moment = |ms| format_duration_ms(ms).replace(':', ".");
    let name: String = cut
        .name
        .chars()
        .filter(|letter| !letter.is_control() && !r#"<>:"/\|?*"#.contains(*letter))
        .collect();
    format!(
        "{} {}-{}",
        name.trim(),
        moment(cut.from_ms),
        moment(cut.to_ms)
    )
}

/// A path in `folder` that no file has yet.
async fn free_path(folder: &Path, name: &str) -> PathBuf {
    let mut path = folder.join(format!("{name}.mp4"));
    let mut copy = 2;
    while compio::fs::metadata(&path).await.is_ok() {
        path = folder.join(format!("{name} ({copy}).mp4"));
        copy += 1;
    }
    path
}

/// Saves the part, telling `progress` the percentage. `None` when `stop` was set.
pub async fn save(
    client: &Client,
    cut: &Cut,
    stop: &Rc<Cell<bool>>,
    progress: impl FnMut(u64),
) -> Result<Option<PathBuf>, String> {
    let folder = folder().map_err(|error| error.to_string())?;
    let file = |error: io::Error| format!("Couldn't write to {}: {error}", folder.display());
    compio::fs::create_dir_all(&folder).await.map_err(file)?;
    let path = free_path(&folder, &file_name(cut)).await;
    // Nobody takes it for the whole file before it is.
    let partial = path.with_extension("mp4.part");
    let saved = receive(client, cut, stop, progress, &partial, &file).await;
    let saved = match saved {
        Ok(true) => compio::fs::rename(&partial, &path)
            .await
            .map(|()| Some(path))
            .map_err(file),
        Ok(false) => Ok(None),
        Err(error) => Err(error),
    };
    if !matches!(saved, Ok(Some(_))) {
        let _ = client.request(Request::DropPart).await;
        let _ = compio::fs::remove_file(&partial).await;
    }
    saved
}

/// Writes the part to `path`. `false` when `stop` was set.
async fn receive(
    client: &Client,
    cut: &Cut,
    stop: &Rc<Cell<bool>>,
    mut progress: impl FnMut(u64),
    path: &Path,
    failed: &impl Fn(io::Error) -> String,
) -> Result<bool, String> {
    let request = Request::CutPart {
        key: cut.key.clone(),
        from_ms: cut.from_ms,
        to_ms: cut.to_ms,
    };
    client
        .request(request)
        .await
        .map_err(|error| error.to_string())?;
    let mut file = compio::fs::File::create(path).await.map_err(failed)?;
    let mut written = 0;
    let mut told = None;
    while !stop.get() {
        let answer = client.request(Request::ReadPart).await;
        let answer = answer.map_err(|error| error.to_string())?;
        let Response::Part { bytes, at_ms } = answer else {
            return Err("the daemon gave another answer".to_owned());
        };
        if bytes.is_empty() {
            file.sync_all().await.map_err(failed)?;
            file.close().await.map_err(failed)?;
            return Ok(true);
        }
        let len = bytes.len() as u64;
        file.write_all_at(bytes, written).await.0.map_err(failed)?;
        written += len;
        let done = at_ms.clamp(cut.from_ms, cut.to_ms) - cut.from_ms;
        let percent = done * 100 / (cut.to_ms - cut.from_ms).max(1);
        if told.replace(percent) != Some(percent) {
            progress(percent);
        }
    }
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_file_name_has_nothing_a_file_system_refuses() {
        let cut = Cut {
            key: StreamKey::new(7, None),
            from_ms: 62_000,
            to_ms: 3_720_000,
            name: r"..\some/one: 2026-12-30".to_owned(),
        };
        assert_eq!(file_name(&cut), "..someone 2026-12-30 01.02-1.02.00");
    }
}
