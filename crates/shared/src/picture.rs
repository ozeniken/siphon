//! The pictures one machine has: profile pictures, emotes, badges and the rest.
//!
//! The daemon downloads them from Twitch and the emote providers. A window
//! that finds one here draws it without asking; a window on another machine
//! asks the daemon once with [`crate::riffle::Request::GetPicture`] and puts it
//! into its own machine's folder.
//!
//! A file is named by its [`PictureId`], without an extension. The id often
//! comes from the other side of the connection, but as a number it only
//! renders to hex digits: no separator, no dot, no way out of the folder.

// compio is thread-per-core: its futures are deliberately !Send.
#![allow(clippy::future_not_send)]

use std::io;
use std::path::Path;
use std::path::PathBuf;
use std::sync::atomic::AtomicU32;
use std::sync::atomic::Ordering;

use crate::riffle::PictureId;
use crate::riffle::endpoint::data_dir;

/// The folder of the pictures, which every program on the machine shares.
#[derive(Debug, Clone)]
pub struct PictureCache {
    folder: PathBuf,
}

impl PictureCache {
    #[must_use]
    pub fn new(app_id: &str) -> Self {
        Self::at(data_dir(app_id).join("pictures"))
    }

    #[must_use]
    pub const fn at(folder: PathBuf) -> Self {
        Self { folder }
    }

    #[must_use]
    pub fn path(&self, id: PictureId) -> PathBuf {
        self.folder.join(format!("{id:032x}"))
    }

    /// The file of a picture that is here. One metadata check.
    #[must_use]
    pub fn find(&self, id: PictureId) -> Option<PathBuf> {
        let path = self.path(id);
        path.exists().then_some(path)
    }

    pub async fn has(&self, id: PictureId) -> bool {
        compio::fs::metadata(self.path(id)).await.is_ok()
    }

    pub async fn read(&self, id: PictureId) -> io::Result<Vec<u8>> {
        compio::fs::read(self.path(id)).await
    }

    /// Writes a picture under a temporary name and renames it into place. The
    /// other program may look at any moment, a write can be cut off and the
    /// disk can fill up, and what is there under the real name passes for the
    /// whole picture from then on.
    pub async fn write(&self, id: PictureId, bytes: Vec<u8>) -> io::Result<()> {
        compio::fs::create_dir_all(&self.folder).await?;
        let temporary = self.temporary(id);
        let written = async {
            compio::fs::write(&temporary, bytes).await.0?;
            compio::fs::rename(&temporary, self.path(id)).await
        }
        .await;
        if written.is_err() {
            let _ = compio::fs::remove_file(&temporary).await;
        }
        written
    }

    /// [`Self::write`] for a thread without a runtime.
    pub fn write_blocking(&self, id: PictureId, bytes: &[u8]) -> io::Result<()> {
        std::fs::create_dir_all(&self.folder)?;
        let temporary = self.temporary(id);
        let written = std::fs::write(&temporary, bytes)
            .and_then(|()| std::fs::rename(&temporary, self.path(id)));
        if written.is_err() {
            let _ = std::fs::remove_file(&temporary);
        }
        written
    }

    /// Two programs, or two jobs of one, may write the same picture.
    fn temporary(&self, id: PictureId) -> PathBuf {
        static WRITES: AtomicU32 = AtomicU32::new(0);
        self.path(id).with_extension(format!(
            "{}-{}.tmp",
            std::process::id(),
            WRITES.fetch_add(1, Ordering::Relaxed)
        ))
    }
}

/// Deletes the picture folders of older versions, which named a picture
/// by its bytes. Waits for the disk.
pub fn remove_old_folders(app_id: &str) {
    remove_old(&data_dir(app_id));
}

fn remove_old(data: &Path) {
    let emotes = data.join("emotes");
    for folder in [data.join("avatars"), emotes.join("img")] {
        let _ = std::fs::remove_dir_all(folder);
    }
    // The window kept its own beside the daemon's folders, which stay.
    let files = std::fs::read_dir(emotes).into_iter().flatten().flatten();
    for file in files.filter(|file| file.file_type().is_ok_and(|kind| kind.is_file())) {
        let _ = std::fs::remove_file(file.path());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn folder(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!("siphon-{name}-{}", std::process::id()))
    }

    #[test]
    fn any_id_names_a_plain_file() {
        let cache = PictureCache::at(PathBuf::from("pictures"));
        for id in [0, 1, u128::MAX] {
            let path = cache.path(id);
            let name = path.file_name().expect("a name").to_string_lossy();
            assert_eq!(name.len(), 32);
            assert!(name.bytes().all(|byte| byte.is_ascii_hexdigit()));
        }
    }

    #[test]
    fn a_written_picture_is_found_and_leaves_nothing_else() {
        let folder = folder("pictures");
        let cache = PictureCache::at(folder.clone());
        compio::runtime::Runtime::new()
            .expect("a runtime")
            .block_on(async {
                assert!(!cache.has(7).await);
                for bytes in [b"old".to_vec(), b"a whole picture".to_vec()] {
                    cache.write(7, bytes).await.expect("written");
                }
                assert_eq!(cache.read(7).await.expect("read"), b"a whole picture");
            });
        assert_eq!(cache.find(7), Some(cache.path(7)));
        assert_eq!(std::fs::read_dir(&folder).expect("a folder").count(), 1);
        std::fs::remove_dir_all(folder).expect("cleanup");
    }

    #[test]
    fn only_the_old_pictures_are_removed() {
        let data = folder("old-pictures");
        for file in [
            "avatars/1",
            "emotes/img/1",
            "emotes/1",
            "emotes/sets/1",
            "log",
        ] {
            let path = data.join(file);
            std::fs::create_dir_all(path.parent().expect("a folder")).expect("made");
            std::fs::write(path, "x").expect("written");
        }
        remove_old(&data);
        let left = |file: &str| data.join(file).exists();
        assert!(left("emotes/sets/1") && left("log"));
        assert!(!left("avatars") && !left("emotes/img") && !left("emotes/1"));
        std::fs::remove_dir_all(data).expect("cleanup");
    }
}
