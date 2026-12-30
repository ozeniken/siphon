//! The pictures the window draws: profile pictures, emotes, badges, rewards.
//!
//! ZGUI's image element reads a local file, and the daemon may be on another
//! machine, so each picture has to be in this machine's folder first. On the
//! daemon's own machine that is the folder the daemon downloads into, and a
//! picture that is there needs no request.
//!
//! Drawing a picture is what asks for it: reading one of [`Pictures`]' values
//! looks for the file, and else sends its id to the RPC worker. Each picture
//! has a signal of its own, so one that arrives wakes only what shows it.

// compio is thread-per-core: the worker's half runs on the RPC thread, so its
// futures are deliberately !Send.
#![allow(clippy::future_not_send)]

use std::collections::HashMap;
use std::io::Read as _;
use std::num::NonZeroU16;
use std::path::PathBuf;
use std::sync::LazyLock;

use siphon_shared::picture::PictureCache;
use siphon_shared::riffle::Client;
use siphon_shared::riffle::PictureId;
use siphon_shared::riffle::Request;
use siphon_shared::riffle::Response;
use zgui::reactive::ArcRwSignal;
use zgui::reactive::LocalStorage;
use zgui::reactive::StoredValue;
use zgui::reactive::prelude::*;

use crate::riffle::IntentSender;

pub static CACHE: LazyLock<PictureCache> =
    LazyLock::new(|| PictureCache::new(crate::service::APP_ID));

/// Width and height in pixels.
pub type Size = (NonZeroU16, NonZeroU16);

/// A picture in this machine's folder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Picture {
    pub path: String,
    /// `None` when its header could not be read.
    pub size: Option<Size>,
}

struct Entry {
    picture: ArcRwSignal<Option<Picture>>,
    /// The worker has it on its list.
    asked: bool,
}

struct Known {
    pictures: HashMap<PictureId, Entry>,
    intents: IntentSender,
}

impl Known {
    fn ask(&mut self, id: PictureId) {
        let asked = self.intents.fetch_picture(id);
        if let Some(entry) = self.pictures.get_mut(&id) {
            entry.asked = asked;
        }
    }
}

/// Every picture that something wanted to draw.
#[derive(Clone, Copy)]
pub struct Pictures(StoredValue<Known, LocalStorage>);

impl Pictures {
    pub fn new(intents: IntentSender) -> Self {
        Self(StoredValue::new_local(Known {
            pictures: HashMap::new(),
            intents,
        }))
    }

    /// The local file of a picture, once it is here. Tracks this picture alone.
    pub fn path(self, id: PictureId) -> Option<String> {
        self.want(id)
            .with(|picture| picture.as_ref().map(|picture| picture.path.clone()))
    }

    pub fn has(self, id: PictureId) -> bool {
        self.want(id).with(Option::is_some)
    }

    pub fn size(self, id: PictureId) -> Option<Size> {
        self.want(id).with(|picture| picture.as_ref()?.size)
    }

    /// Makes sure a picture is here or on its way. One that could not be had is
    /// asked for again: by then the daemon may have it.
    pub fn want(self, id: PictureId) -> ArcRwSignal<Option<Picture>> {
        let known = self.0.try_update_value(|known| {
            let entry = known.pictures.entry(id).or_insert_with(|| Entry {
                picture: ArcRwSignal::new(None),
                asked: false,
            });
            let missing = !entry.asked && entry.picture.with_untracked(Option::is_none);
            (entry.picture.clone(), missing)
        });
        // The window is closing.
        let Some((picture, missing)) = known else {
            return ArcRwSignal::new(None);
        };
        if missing {
            if let Some(here) = find(id) {
                picture.set(Some(here));
            } else {
                self.0.update_value(|known| known.ask(id));
            }
        }
        picture
    }

    /// Asks a new connection for everything that is still missing: what the
    /// one before it had not answered, or could not.
    pub fn ask_again(self) {
        self.0.update_value(|known| {
            let missing = known
                .pictures
                .iter()
                .filter(|(_, entry)| entry.picture.with_untracked(Option::is_none));
            let missing: Vec<PictureId> = missing.map(|(id, _)| *id).collect();
            for id in missing {
                known.ask(id);
            }
        });
    }

    /// Takes what came of a request.
    pub fn answer(self, id: PictureId, picture: Option<Picture>) {
        let signal = self.0.try_update_value(|known| {
            let entry = known.pictures.get_mut(&id)?;
            entry.asked = false;
            Some(entry.picture.clone())
        });
        if let (Some(Some(signal)), Some(picture)) = (signal, picture) {
            signal.set(Some(picture));
        }
    }
}

/// Looks for a picture in this machine's folder. It opens one small file, once
/// for each picture and not once a frame.
fn find(id: PictureId) -> Option<Picture> {
    let path = CACHE.path(id);
    let mut header = Vec::with_capacity(HEADER);
    let file = std::fs::File::open(&path).ok()?;
    file.take(HEADER as u64).read_to_end(&mut header).ok()?;
    picture(path, &header)
}

fn picture(path: PathBuf, bytes: &[u8]) -> Option<Picture> {
    Some(Picture {
        path: path.into_os_string().into_string().ok()?,
        size: dimensions(bytes),
    })
}

/// The file of a picture that is here, for what is not drawn by the window.
#[cfg(windows)]
#[must_use]
pub fn file(id: PictureId) -> Option<String> {
    CACHE.find(id)?.into_os_string().into_string().ok()
}

/// Has a picture in this machine's folder, asking the daemon for it if need be.
/// `None` is one that cannot be had now.
pub async fn fetch(client: &Client, id: PictureId) -> Option<Picture> {
    if let Ok(bytes) = CACHE.read(id).await {
        return picture(CACHE.path(id), &bytes);
    }
    let bytes = match client.request(Request::GetPicture { id }).await {
        Ok(Response::Picture(bytes)) => bytes,
        Ok(_) => {
            tracing::info!(target: "picture", "the daemon answered {id:032x} with the wrong response");
            return None;
        }
        Err(error) => {
            tracing::info!(target: "picture", "could not fetch {id:032x}: {error}");
            return None;
        }
    };
    let here = picture(CACHE.path(id), &bytes);
    // On the daemon's machine it is there by now.
    if !CACHE.has(id).await
        && let Err(error) = CACHE.write(id, bytes).await
    {
        tracing::info!(target: "picture", "could not cache {id:032x}: {error}");
        return None;
    }
    here
}

/// The bytes at the start of a file that [`dimensions`] reads.
const HEADER: usize = 32;

/// The pixel size of a PNG, GIF or WebP, from its header.
fn dimensions(bytes: &[u8]) -> Option<Size> {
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
    let side = |length| NonZeroU16::new(u16::try_from(length).ok()?);
    Some((side(width)?, side(height)?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::riffle::Intent;
    use crate::riffle::intent_channel;

    /// A picture is asked for once, however many rows draw it, and again after
    /// an attempt that failed or a connection that ended.
    #[test]
    fn a_picture_is_asked_for_once_until_it_fails() {
        // Not a picture of any cache this runs beside.
        const ID: PictureId = 7;
        let owner = zgui::reactive::Owner::new();
        owner.with(|| {
            let (intents, sent, _wake) = intent_channel();
            let pictures = Pictures::new(intents);
            let asked = || {
                std::iter::from_fn(|| sent.try_recv().ok().flatten())
                    .filter(|intent| matches!(intent, Intent::Picture(ID)))
                    .count()
            };
            assert_eq!(pictures.path(ID), None);
            assert!(!pictures.has(ID));
            assert_eq!(asked(), 1);
            pictures.answer(ID, None);
            assert_eq!(asked(), 0, "nothing draws it now");
            assert!(!pictures.has(ID));
            assert_eq!(asked(), 1);
            pictures.ask_again();
            assert_eq!(asked(), 1);

            let here = Picture {
                path: "/tmp/7".to_owned(),
                size: None,
            };
            pictures.answer(ID, Some(here));
            assert_eq!(pictures.path(ID).as_deref(), Some("/tmp/7"));
            pictures.ask_again();
            assert_eq!(asked(), 0);
        });
    }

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
        let measured =
            |bytes: &[u8]| dimensions(bytes).map(|(width, height)| (width.get(), height.get()));
        assert_eq!(measured(&png), Some((112, 56)));
        assert_eq!(measured(b"GIF89a\x70\0\x38\0"), Some((112, 56)));
        let extended = webp(*b"VP8X", &[0, 0, 0, 0, 111, 0, 0, 55, 0, 0]);
        assert_eq!(measured(&extended), Some((112, 56)));
        let lossy = webp(*b"VP8 ", &[0, 0, 0, 0x9d, 0x01, 0x2a, 112, 0, 56, 0]);
        assert_eq!(measured(&lossy), Some((112, 56)));
        let bits = (0x6f_u32 | (0x37 << 14)).to_le_bytes();
        let lossless = webp(*b"VP8L", &[&[0x2f], bits.as_slice()].concat());
        assert_eq!(measured(&lossless), Some((112, 56)));
        assert_eq!(measured(&png[..18]), None);
        assert_eq!(measured(b"not a picture"), None);
    }
}
