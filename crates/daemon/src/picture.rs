//! Downloading pictures: profile pictures, emotes, badges, rewards and drops.
//!
//! A picture's id is a hash of its URL, so whatever shows a picture is sent to
//! the windows with the id at once, and a window asks for the picture itself
//! when it draws it. The answer waits for the download. That is why every id
//! has to be made known here before it is sent: [`App::know_picture`] keeps
//! what it stands for.

use std::collections::HashMap;
use std::rc::Rc;
use std::sync::LazyLock;
use std::time::Duration;

use siphon_shared::picture::PictureCache;
use siphon_shared::riffle::MAX_PICTURE;
use siphon_shared::riffle::PictureId;
use siphon_shared::riffle::Response;
use siphon_shared::riffle::RpcError;

use crate::app::App;
use crate::app::Asker;
use crate::app::JobDone;
use crate::chat::emote::smaller_urls;
use crate::chat::image::ImageKey;
use crate::http::Client;
use crate::http::StatusCode;
use crate::query::GqlError;

pub static CACHE: LazyLock<PictureCache> =
    LazyLock::new(|| PictureCache::new(crate::config::APP_ID));

/// Delays before the retry attempts of a picture whose first download
/// failed. A connect can lose a race with a slow DNS answer or a CDN edge —
/// a 5 s connect timeout on one attempt reports `http: timed out: io`, and
/// the same URL answers in 40 ms a moment later.
const RETRIES: [Duration; 2] = [Duration::from_secs(2), Duration::from_secs(5)];

/// Every picture whose id was sent to a window or may be.
#[derive(Debug, Default)]
pub struct Pictures(HashMap<PictureId, Picture>);

impl Pictures {
    pub fn cached(&self, key: &ImageKey) -> bool {
        let known = self.0.get(&key.id());
        known.is_some_and(|picture| matches!(picture.state, State::Cached))
    }

    #[cfg(test)]
    pub fn loading(&self) -> Vec<PictureId> {
        let loading = self
            .0
            .iter()
            .filter(|(_, picture)| matches!(picture.state, State::Loading(_)));
        loading.map(|(id, _)| *id).collect()
    }
}

#[derive(Debug)]
struct Picture {
    key: ImageKey,
    state: State,
}

#[derive(Debug)]
enum State {
    /// Not asked for yet, or it could not be had.
    Absent,
    /// The requests wait for it.
    Loading(Vec<Asker>),
    Cached,
}

/// Whether another attempt at a download could end differently. A missing
/// picture, or one over the limit, stays that way.
fn worth_retrying(error: &GqlError) -> bool {
    match error {
        GqlError::Http(error) => error.retryable(),
        GqlError::Status(status) => {
            !status.is_client_error()
                || matches!(
                    *status,
                    StatusCode::REQUEST_TIMEOUT | StatusCode::TOO_MANY_REQUESTS
                )
        }
        _ => true,
    }
}

async fn download(client: &Client, url: &str) -> Option<Vec<u8>> {
    for wait in RETRIES.into_iter().map(Some).chain([None]) {
        match (
            crate::gql::fetch_bytes(client, url, MAX_PICTURE).await,
            wait,
        ) {
            (Ok(bytes), _) => return Some(bytes),
            (Err(error), Some(wait)) if worth_retrying(&error) => {
                tracing::debug!(target: "picture", "{url} failed, trying again: {error}");
                compio::time::sleep(wait).await;
            }
            (Err(error), _) => {
                tracing::info!(target: "picture", "could not download {url}: {error}");
                return None;
            }
        }
    }
    None
}

/// Has the picture in the cache, downloading it if need be. Returns whether it
/// is there. An animation that cannot be had is replaced by a smaller one, or by
/// its still picture.
pub async fn ensure(client: &Client, key: &ImageKey) -> bool {
    let id = key.id();
    if CACHE.has(id).await {
        return true;
    }
    let url = key.to_string();
    let mut bytes = download(client, &url).await;
    for smaller in smaller_urls(&url) {
        if bytes.is_some() {
            break;
        }
        bytes = download(client, &smaller).await;
    }
    let Some(bytes) = bytes else {
        return false;
    };
    let written = CACHE.write(id, bytes).await;
    if let Err(error) = &written {
        tracing::info!(target: "picture", "could not cache {url}: {error}");
    }
    written.is_ok()
}

async fn read(id: PictureId) -> Result<Response, RpcError> {
    let bytes = CACHE.read(id).await.map_err(|_| RpcError::NotFound)?;
    if bytes.len() > MAX_PICTURE {
        return Err(RpcError::Failed(format!(
            "the picture is {} bytes, over the {MAX_PICTURE} byte cap",
            bytes.len()
        )));
    }
    Ok(Response::Picture(bytes))
}

impl App {
    /// Keeps what a picture's id stands for, so that a window can ask for it.
    /// Returns the id.
    pub(crate) fn know_picture(&mut self, key: &ImageKey) -> PictureId {
        let id = key.id();
        self.pictures.0.entry(id).or_insert_with(|| Picture {
            key: key.clone(),
            state: State::Absent,
        });
        id
    }

    /// Downloads a picture before a window asks for it. Returns whether it is
    /// on its way.
    pub(crate) fn want_picture(&mut self, key: &ImageKey) -> bool {
        let id = self.know_picture(key);
        match self.pictures.0.get_mut(&id) {
            Some(picture) if matches!(picture.state, State::Absent) => {
                picture.state = State::Loading(Vec::new());
                self.load_picture(key.clone());
                true
            }
            Some(picture) => matches!(picture.state, State::Loading(_)),
            None => false,
        }
    }

    fn load_picture(&self, key: ImageKey) {
        let client = Rc::clone(&self.client);
        self.spawn_job(async move {
            let cached = ensure(&client, &key).await;
            JobDone::PictureLoaded(key.id(), cached)
        });
    }

    pub(crate) fn get_picture(&mut self, asker: Asker, id: PictureId) {
        // One that is not known can still be in the cache: the account's own
        // picture, whose id the config keeps.
        if let Some(picture) = self.pictures.0.get_mut(&id) {
            match &mut picture.state {
                State::Absent => {
                    picture.state = State::Loading(vec![asker]);
                    let key = picture.key.clone();
                    self.load_picture(key);
                    return;
                }
                State::Loading(askers) => {
                    askers.push(asker);
                    return;
                }
                State::Cached => {}
            }
        }
        self.answer_picture(asker, id);
    }

    fn answer_picture(&self, asker: Asker, id: PictureId) {
        self.spawn_job(async move {
            JobDone::Answer {
                conn: asker.conn,
                request: asker.request,
                result: read(id).await,
            }
        });
    }

    /// A picture is in the cache now, or could not be had.
    pub(crate) fn on_picture_loaded(&mut self, id: PictureId, cached: bool) {
        let Some(picture) = self.pictures.0.get_mut(&id) else {
            return;
        };
        let key = picture.key.clone();
        let now = if cached { State::Cached } else { State::Absent };
        if let State::Loading(askers) = std::mem::replace(&mut picture.state, now) {
            for asker in askers {
                self.answer_picture(asker, id);
            }
        }
        if cached {
            self.record_landed(&key);
        }
        self.on_preloaded(id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_missing_or_oversize_picture_is_not_retried() {
        assert!(!worth_retrying(&GqlError::Status(StatusCode::NOT_FOUND)));
        assert!(!worth_retrying(&GqlError::Http(
            crate::http::Error::TooLarge(1)
        )));
        assert!(worth_retrying(&GqlError::Status(StatusCode::BAD_GATEWAY)));
        assert!(worth_retrying(&GqlError::Timeout));
    }

    /// Everybody who asks while a picture loads waits for the one download.
    #[test]
    fn requests_for_a_picture_wait_for_its_download() {
        crate::testing::run(async {
            let mut app = crate::app::tests::app();
            let id = app.know_picture(&ImageKey::from("http://127.0.0.1:1/a.png"));
            for request in [1, 2] {
                app.get_picture(Asker { conn: 1, request }, id);
            }
            let waiting = |app: &App| match &app.pictures.0[&id].state {
                State::Loading(askers) => Some(askers.len()),
                State::Absent | State::Cached => None,
            };
            assert_eq!(waiting(&app), Some(2));
            app.on_picture_loaded(id, false);
            assert_eq!(waiting(&app), None);
            app.get_picture(
                Asker {
                    conn: 1,
                    request: 3,
                },
                id,
            );
            assert_eq!(waiting(&app), Some(1), "a failed one is tried again");
        });
    }
}
