//! The content-addressed picture cache both avatars and emotes share.
//!
//! A picture is downloaded once into a per-kind subdirectory of the app's
//! data directory, named by the xxh3-128 hash of its bytes, with a `.url`
//! marker beside it recording which URL produced which id. The id is a
//! `u128` everywhere except at the filename boundary, where it renders as
//! zero-padded hex — a value a client sends can therefore only ever name a
//! plain file in this directory.
//!
//! Content naming is what makes serving cheap on both sides: the same
//! picture is one file however many rows show it, and a repaint never
//! depends on which URL an older row came from.

use std::path::Path;
use std::path::PathBuf;
use std::time::Duration;

use crate::http::Client;

/// Delays before the retry attempts of a picture whose first download
/// failed. A connect can lose a race with a slow DNS answer or a CDN edge —
/// a 5 s connect timeout on one attempt reports `http: timed out: io`, and
/// the same URL answers in 40 ms a moment later.
const RETRIES: [Duration; 2] = [Duration::from_secs(2), Duration::from_secs(5)];

/// Suffix of the file recording which id a URL produced.
const URL_MARKER: &str = ".url";

/// The content id of a picture, from its bytes: xxh3-128 (an identity
/// within this cache, not a signature).
#[must_use]
pub fn id(bytes: &[u8]) -> u128 {
    xxhash_rust::xxh3::xxh3_128(bytes)
}

/// The pixel size of a PNG, GIF or WebP, from its header.
#[must_use]
pub fn dimensions(bytes: &[u8]) -> Option<(u16, u16)> {
    let at = |start: usize, len: usize| bytes.get(start..start + len);
    let le = |start: usize, len: usize| {
        at(start, len).map(|field| {
            field
                .iter()
                .rev()
                .fold(0_u32, |value, byte| (value << 8) | u32::from(*byte))
        })
    };
    let (width, height) = if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        let be = |start| at(start, 4)?.try_into().ok().map(u32::from_be_bytes);
        (be(16)?, be(20)?)
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        (le(6, 2)?, le(8, 2)?)
    } else if bytes.starts_with(b"RIFF") && at(8, 4)? == b"WEBP" {
        match at(12, 4)? {
            b"VP8X" => (le(24, 3)? + 1, le(27, 3)? + 1),
            b"VP8 " if at(23, 3)? == [0x9d, 0x01, 0x2a] => {
                (le(26, 2)? & 0x3fff, le(28, 2)? & 0x3fff)
            }
            b"VP8L" if at(20, 1)? == [0x2f] => {
                let bits = le(21, 4)?;
                ((bits & 0x3fff) + 1, ((bits >> 14) & 0x3fff) + 1)
            }
            _ => return None,
        }
    } else {
        return None;
    };
    Some((u16::try_from(width).ok()?, u16::try_from(height).ok()?))
}

/// One picture cache in its own subdirectory (`avatars`, `emotes/img`, ...).
pub struct PictureCache {
    subdir: &'static str,
}

impl PictureCache {
    pub const fn new(subdir: &'static str) -> Self {
        Self { subdir }
    }

    /// The directory pictures are cached in.
    fn dir(&self) -> Option<PathBuf> {
        Some(
            dirs::data_local_dir()?
                .join(crate::config::APP_ID)
                .join(self.subdir),
        )
    }

    /// The file a picture id is cached as.
    #[must_use]
    pub fn path_for(&self, id: u128) -> Option<PathBuf> {
        Some(self.dir()?.join(format!("{id:032x}")))
    }

    /// Whether the picture named by `id` is actually in the cache. A stored
    /// id whose file has gone (cache cleared, install moved) is useless to
    /// the client, so callers that hold an id from persisted state check
    /// this before trusting it.
    #[must_use]
    pub fn cached(&self, id: u128) -> bool {
        self.path_for(id).is_some_and(|path| path.exists())
    }

    /// The marker recording which id a URL produced.
    fn url_marker(&self, url: &str) -> Option<PathBuf> {
        let key = xxhash_rust::xxh3::xxh3_128(url.as_bytes());
        Some(self.dir()?.join(format!("{key:032x}{URL_MARKER}")))
    }

    /// Reads a marker, but only when the picture it names is still there.
    async fn read_marker(&self, marker: &Path) -> Option<u128> {
        let bytes = compio::fs::read(marker).await.ok()?;
        let text = std::str::from_utf8(&bytes).ok()?.trim();
        let id = u128::from_str_radix(text, 16).ok()?;
        let path = self.path_for(id)?;
        compio::fs::metadata(&path).await.ok()?;
        Some(id)
    }

    /// Writes the picture under its content id and records the URL,
    /// returning the id. The file first and the marker second: a marker
    /// without its picture would claim a picture for a URL that then has
    /// none. Both writes are idempotent, so two rows sharing a picture may
    /// race without harm.
    async fn store(&self, marker: &Path, bytes: Vec<u8>) -> std::io::Result<u128> {
        let id = id(&bytes);
        let path = self.path_for(id).ok_or_else(|| {
            std::io::Error::other(format!("picture id {id:032x} has no cache directory"))
        })?;
        for file in [&path, marker] {
            if let Some(dir) = file.parent() {
                compio::fs::create_dir_all(dir).await?;
            }
        }
        if compio::fs::metadata(&path).await.is_err() {
            compio::fs::write(&path, bytes).await.0?;
        }
        compio::fs::write(marker, format!("{id:032x}").into_bytes())
            .await
            .0?;
        Ok(id)
    }

    /// Returns the content id of a picture, downloading it first when the
    /// URL is not in the cache. `None` is a failed or impossible download.
    /// `limit` is the byte cap the picture is served under.
    pub async fn ensure(&self, client: &Client, url: &str, limit: usize) -> Option<u128> {
        let marker = self.url_marker(url)?;
        if let Some(id) = self.read_marker(&marker).await {
            return Some(id);
        }
        for attempt in 0..=RETRIES.len() {
            if attempt > 0 {
                compio::time::sleep(RETRIES[attempt - 1]).await;
            }
            match crate::gql::fetch_bytes(client, url, limit).await {
                Ok(bytes) => match self.store(&marker, bytes).await {
                    Ok(id) => {
                        if attempt > 0 {
                            tracing::info!(
                                target: "picture",
                                "cached {url} on attempt {}",
                                attempt + 1
                            );
                        }
                        return Some(id);
                    }
                    Err(error) => {
                        tracing::info!(target: "picture", "could not cache {url}: {error}");
                        return None;
                    }
                },
                Err(error) => {
                    if attempt == RETRIES.len() {
                        tracing::info!(target: "picture", "could not cache {url}: {error}");
                    }
                }
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::dimensions;

    fn webp(kind: [u8; 4], body: &[u8]) -> Vec<u8> {
        [b"RIFF\0\0\0\0WEBP".as_slice(), &kind, &[0; 4], body].concat()
    }

    #[test]
    fn dimensions_come_from_each_formats_header() {
        let png = [
            b"\x89PNG\r\n\x1a\n\0\0\0\x0dIHDR".as_slice(),
            &112_u32.to_be_bytes(),
            &56_u32.to_be_bytes(),
        ]
        .concat();
        assert_eq!(dimensions(&png), Some((112, 56)));
        assert_eq!(dimensions(b"GIF89a\x70\0\x38\0"), Some((112, 56)));
        let extended = webp(*b"VP8X", &[0, 0, 0, 0, 111, 0, 0, 55, 0, 0]);
        assert_eq!(dimensions(&extended), Some((112, 56)));
        let lossy = webp(*b"VP8 ", &[0, 0, 0, 0x9d, 0x01, 0x2a, 112, 0, 56, 0]);
        assert_eq!(dimensions(&lossy), Some((112, 56)));
        let bits = (0x6f_u32 | (0x37 << 14)).to_le_bytes();
        let lossless = webp(*b"VP8L", &[&[0x2f], bits.as_slice()].concat());
        assert_eq!(dimensions(&lossless), Some((112, 56)));
        assert_eq!(dimensions(&png[..18]), None);
        assert_eq!(dimensions(b"not a picture"), None);
    }
}
