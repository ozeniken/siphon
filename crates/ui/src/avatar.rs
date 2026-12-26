//! The client's picture cache: avatars and emotes fetched from the daemon by content id.
//!
//! ZGUI's image element reads a local file, and the daemon may be on another
//! machine, so the only path the window can be handed is one of its own. A row
//! carries the avatar's content id (`ChannelView::avatar`); this module turns
//! that id into a file here, fetching the bytes over the control plane when the
//! picture is not already cached.
//!
//! The name *is* the id, so two channels with the same picture share one file
//! and nothing has to be invalidated: a changed picture is a changed id. No
//! extension is kept — ZGUI's decoder guesses the format from the bytes.

// compio is thread-per-core: this runs on the RPC worker thread, so the future
// is deliberately !Send.
#![allow(clippy::future_not_send)]

use std::path::PathBuf;

use siphon_shared::riffle::Client;
use siphon_shared::riffle::Request;
use siphon_shared::riffle::Response;

use crate::service::APP_ID;

/// What a picture is of. Each kind has its own request and directory.
#[derive(Clone, Copy)]
pub enum PictureKind {
    Avatar,
    Emote,
}

impl PictureKind {
    /// The directory name. On the daemon's own machine this is the directory
    /// the daemon caches into, which is harmless: a file is named by its
    /// contents, so either side may have put it there.
    const fn dir(self) -> &'static str {
        match self {
            Self::Avatar => "avatars",
            Self::Emote => "emotes",
        }
    }
}

/// The local file one picture id is cached as.
///
/// The id arrives from the daemon and becomes a file name, but as a `u128`
/// it only renders to hex digits: no separator, no dot, no way out of the
/// directory. The name is the zero-padded hex the daemon uses, so on the
/// daemon's own machine both sides share one file.
fn path_for(kind: PictureKind, id: u128) -> Option<PathBuf> {
    let dir = dirs::data_local_dir()?.join(APP_ID).join(kind.dir());
    Some(dir.join(format!("{id:032x}")))
}

/// The local path of a picture this client already has, if any.
///
/// One metadata check per id, not per frame: a row asks once when its id first
/// appears, so a cached picture is drawn without a round trip.
#[must_use]
pub fn cached(kind: PictureKind, id: u128) -> Option<String> {
    let path = path_for(kind, id)?;
    std::fs::metadata(&path).ok()?;
    path.into_os_string().into_string().ok()
}

/// Fetches one picture into this client's cache, returning its local path.
///
/// Runs on the RPC worker, so the frame loop never waits on a picture. `None` is
/// a request that failed or a body that could not be written; the row keeps its
/// initials, the message its code.
pub async fn fetch(client: &Client, kind: PictureKind, id: u128) -> Option<String> {
    let path = path_for(kind, id)?;
    if compio::fs::metadata(&path).await.is_ok() {
        return path.into_os_string().into_string().ok();
    }
    let request = match kind {
        PictureKind::Avatar => Request::GetAvatar { id },
        PictureKind::Emote => Request::GetEmoteImage { id },
    };
    let name = kind.dir();
    let bytes = match client.request(request).await {
        Ok(Response::Avatar(bytes) | Response::EmoteImage(bytes)) => bytes,
        Ok(_) => {
            tracing::info!(target: "picture", "the daemon answered {name}/{id:032x} with the wrong response");
            return None;
        }
        Err(error) => {
            tracing::info!(target: "picture", "could not fetch {name}/{id:032x}: {error}");
            return None;
        }
    };
    if let Some(dir) = path.parent()
        && let Err(error) = compio::fs::create_dir_all(dir).await
    {
        tracing::info!(target: "picture", "could not create {dir:?}: {error}");
        return None;
    }
    if let Err(error) = compio::fs::write(&path, bytes).await.0 {
        tracing::info!(target: "picture", "could not cache {name}/{id:032x}: {error}");
        return None;
    }
    path.into_os_string().into_string().ok()
}
