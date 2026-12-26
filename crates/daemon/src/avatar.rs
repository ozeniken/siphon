//! Channel avatars, cached once per picture and named by its content.
//!
//! The UI's image element reads a local file, not a URL, and the client may
//! be on another machine, so the picture cannot cross the RPC as a path. The
//! daemon downloads each avatar once into the app's data directory under the
//! hash of its bytes and publishes that id in the row; the client fetches the
//! bytes by id and caches them itself.
//!
//! The cache itself is [`crate::picture`], shared with emote images.

use crate::http::Client;
use crate::picture::PictureCache;

/// The avatar cache: one [`PictureCache`] under `avatars/`.
pub static CACHE: PictureCache = PictureCache::new("avatars");

/// Returns the content id of a channel's picture, downloading it first when
/// the URL is not in the cache.
pub async fn ensure(client: &Client, url: &str) -> Option<u128> {
    // The same cap the RPC serves under: caching a picture that cannot be
    // framed would only report a failure later.
    CACHE
        .ensure(client, url, siphon_shared::riffle::MAX_AVATAR)
        .await
}
