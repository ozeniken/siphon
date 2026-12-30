//! The picture of what a live channel shows right now. Twitch takes a new one
//! about every five minutes, always at the same address, so it is fetched when
//! a client asks and never cached here.

use std::time::Duration;

use siphon_shared::riffle::MAX_PREVIEW;

use crate::http::Client;
use crate::http::timeout;
use crate::query::GqlError;

const TIMEOUT: Duration = Duration::from_secs(10);

/// Twice the width a client draws it at, for screens at 200%.
const SIZE: &str = "480x270";

/// Fetches the preview of the live channel with this login.
///
/// Twitch has none in the first minutes of a stream, and redirects to a
/// placeholder then. That one is not worth showing, so it is `None` as well.
pub async fn fetch(client: &Client, login: &str) -> Option<Vec<u8>> {
    let url = format!("https://static-cdn.jtvnw.net/previews-ttv/live_user_{login}-{SIZE}.jpg");
    match download(client, &url).await {
        Ok(picture) => picture,
        Err(error) => {
            tracing::info!(target: "picture", "could not fetch the preview of {login}: {error}");
            None
        }
    }
}

/// The picture at `url`, or `None` when Twitch sends a placeholder instead.
pub async fn download(client: &Client, url: &str) -> Result<Option<Vec<u8>>, GqlError> {
    let mut response = timeout(TIMEOUT, client.get(url))
        .await
        .map_err(|_| GqlError::Timeout)??;
    if response.redirected {
        return Ok(None);
    }
    if !response.status.is_success() {
        return Err(GqlError::Status(response.status));
    }
    let picture = timeout(TIMEOUT, response.body.read_to_end(MAX_PREVIEW))
        .await
        .map_err(|_| GqlError::Timeout)??;
    Ok(Some(picture))
}
