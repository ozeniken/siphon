//! The folders of finished recordings: finding and deleting them, and the free
//! space recording has left. Only the user deletes a recording.

use std::ffi::OsStr;
use std::fs;
use std::io;
use std::num::NonZeroU64;
use std::path::Path;
use std::path::PathBuf;
use std::time::Duration;
use std::time::Instant;

use serde::Deserialize;
use serde::Serialize;
use siphon_shared::riffle::Config;
use siphon_shared::riffle::RecordedChannel;

use crate::app::App;
use crate::app::Asker;
use crate::app::InOrder;
use crate::app::JobDone;

const ABOUT: &str = "recording.json";
/// Between two looks at the free space while something records.
const SPACE_EVERY: Duration = Duration::from_secs(20);
const GIB: u64 = 1024 * 1024 * 1024;

/// Which channel a recorded broadcast belongs to.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct About {
    pub channel: u64,
    pub login: String,
    pub title: String,
}

impl About {
    /// Leaves this in `broadcast`'s folder, unless an earlier recorder did.
    pub async fn write(&self, broadcast: &Path) -> io::Result<()> {
        let path = broadcast.join(ABOUT);
        if compio::fs::metadata(&path).await.is_ok() {
            return Ok(());
        }
        let bytes = sonic_rs::to_vec(self).map_err(io::Error::other)?;
        compio::fs::write(&path, bytes).await.0
    }

    pub fn read(broadcast: &Path) -> Option<Self> {
        sonic_rs::from_slice(&fs::read(broadcast.join(ABOUT)).ok()?).ok()
    }

    pub fn channel(&self) -> RecordedChannel {
        RecordedChannel {
            id: self.channel,
            login: self.login.clone(),
            title: self.title.clone(),
        }
    }
}

/// Every folder recordings go to. `output` is the one for channels without a
/// folder of their own.
pub fn folders(config: &Config, output: Option<PathBuf>) -> Vec<PathBuf> {
    let own = config
        .channels
        .iter()
        .filter_map(|channel| channel.rules.folder.as_ref().map(PathBuf::from));
    let mut folders: Vec<PathBuf> = output.into_iter().chain(own).collect();
    folders.sort();
    folders.dedup();
    folders
}

/// A broadcast's folder among the recordings.
pub struct Broadcast {
    pub id: NonZeroU64,
    /// Whose folder it is in. A broadcast that an older Siphon or the `record`
    /// command recorded is in none.
    pub channel: Option<u64>,
    pub path: PathBuf,
}

/// Where `broadcast` of `channel` is recorded: `<channel>/<broadcast>` in
/// `output`. What an older Siphon began without the channel goes on there, so
/// that an update in the middle of a broadcast does not split it.
pub fn broadcast_folder(output: &Path, channel: u64, broadcast: u64, variant: &str) -> PathBuf {
    let begun = output.join(broadcast.to_string());
    if begun.join(variant).is_dir() {
        return begun;
    }
    output.join(channel.to_string()).join(broadcast.to_string())
}

/// Every broadcast `folder` has. A folder named with a number is a channel's when
/// it holds such folders itself, and a broadcast's otherwise: no quality of
/// Twitch's is a bare number. Blocks on the disk.
pub fn broadcasts(folder: &Path) -> Vec<Broadcast> {
    let mut found = Vec::new();
    for (id, path) in numbered(folder) {
        let inside = numbered(&path);
        if inside.is_empty() {
            found.push(Broadcast {
                id,
                channel: None,
                path,
            });
        }
        found.extend(inside.into_iter().map(|(broadcast, path)| Broadcast {
            id: broadcast,
            channel: Some(id.get()),
            path,
        }));
    }
    found
}

/// The folders in `folder` that are named with an ID.
fn numbered(folder: &Path) -> Vec<(NonZeroU64, PathBuf)> {
    subfolders(folder)
        .filter_map(|(name, path)| Some((name.parse().ok()?, path)))
        .collect()
}

pub fn subfolders(folder: &Path) -> impl Iterator<Item = (String, PathBuf)> + use<> {
    fs::read_dir(folder)
        .into_iter()
        .flat_map(Iterator::flatten)
        // Not through a link: `file_type` describes the entry itself.
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
        .filter_map(|entry| Some((entry.file_name().into_string().ok()?, entry.path())))
}

/// The files recorders wrote for one variant of a broadcast. The indexes are last:
/// while one is there, a recording that could not be deleted whole is still listed.
fn variant_media(variant: &Path) -> Vec<PathBuf> {
    let mut files: Vec<PathBuf> = fs::read_dir(variant)
        .into_iter()
        .flat_map(Iterator::flatten)
        .filter(|file| {
            file.file_type().is_ok_and(|kind| kind.is_file()) && is_media(&file.file_name())
        })
        .map(|file| file.path())
        .collect();
    files.sort_by_key(|file| file.file_stem().is_some_and(|name| name == "index"));
    files
}

/// Whether a recorder gives a file this name: `segs`, `index`, either one set
/// aside as `.bad-<ms>`, or a `live.NNN` run.
fn is_media(name: &OsStr) -> bool {
    let digits = |text: &str| !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit());
    let Some(name) = name.to_str() else {
        return false;
    };
    match name.split_once('.') {
        None => matches!(name, "segs" | "index"),
        Some(("segs" | "index", rest)) => rest.strip_prefix("bad-").is_some_and(digits),
        Some(("live", rest)) => rest
            .strip_suffix(".segs")
            .or_else(|| rest.strip_suffix(".index"))
            .is_some_and(digits),
        Some(_) => false,
    }
}

/// Deletes one variant of a broadcast, whose folder is `variant`, and with the
/// last one the broadcast. The channel's folder stays: a recorder may be about to
/// use it. Anything else in them is not ours, so it stays, and so does what says
/// whose it was. Blocks on the disk.
pub fn delete_variant(broadcast: &Path, variant: &Path) -> io::Result<()> {
    for file in variant_media(variant) {
        fs::remove_file(file)?;
    }
    for variant in fs::read_dir(broadcast)?.flatten() {
        if variant.file_type()?.is_dir() {
            // Fails when it is not empty, which is the point.
            let _ = fs::remove_dir(variant.path());
        }
    }
    let about = broadcast.join(ABOUT);
    let left = fs::read_dir(broadcast)?.count();
    if left == usize::from(about.exists()) {
        if left == 1 {
            fs::remove_file(about)?;
        }
        fs::remove_dir(broadcast)?;
    }
    Ok(())
}

/// Which of `folders` have less than `min_gb` free. One whose disk does not
/// answer is not reported: the recorder there finds out by itself.
pub fn short_of_space(folders: Vec<PathBuf>, min_gb: u32) -> Vec<PathBuf> {
    folders
        .into_iter()
        .filter(|folder| free_bytes(folder).is_ok_and(|free| free < u64::from(min_gb) * GIB))
        .collect()
}

#[cfg(unix)]
fn free_bytes(folder: &Path) -> io::Result<u64> {
    let stat = rustix::fs::statvfs(folder)?;
    Ok(stat.f_bavail.saturating_mul(stat.f_frsize))
}

#[cfg(windows)]
fn free_bytes(folder: &Path) -> io::Result<u64> {
    use std::os::windows::ffi::OsStrExt as _;

    use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;

    let path: Vec<u16> = folder.as_os_str().encode_wide().chain([0]).collect();
    let mut free = 0;
    // SAFETY: the path is nul-terminated and outlives the call, `free` is
    // writable, and the two totals nobody asks for may be null.
    let answered = unsafe {
        GetDiskFreeSpaceExW(
            path.as_ptr(),
            &raw mut free,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    if answered == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(free)
    }
}

/// What the app loop has going on with the recordings.
pub struct Storage {
    /// Deletes recordings, one after the other.
    changes: InOrder,
    space_at: Instant,
}

impl Default for Storage {
    fn default() -> Self {
        Self {
            changes: InOrder::default(),
            space_at: Instant::now(),
        }
    }
}

impl App {
    /// When [`Self::storage_tick`] has something to do next.
    pub(crate) fn storage_deadline(&self) -> Option<Instant> {
        self.watches_space().then_some(self.storage.space_at)
    }

    fn watches_space(&self) -> bool {
        self.config.recording.min_free_gb > 0 && !self.registry.written_folders().is_empty()
    }

    /// Looks at the free space when that is due.
    pub(crate) fn storage_tick(&mut self) {
        let now = Instant::now();
        if now >= self.storage.space_at && self.watches_space() {
            self.storage.space_at = now + SPACE_EVERY;
            let folders = self.registry.written_folders();
            let min_gb = self.config.recording.min_free_gb;
            self.spawn_job(async move {
                JobDone::ShortOfSpace(blocking(move || short_of_space(folders, min_gb)).await)
            });
        }
    }

    /// Deletes a recording and then answers `asker`. `delete` blocks on the disk.
    pub(crate) fn delete_recording(
        &mut self,
        asker: Asker,
        delete: impl FnOnce() -> io::Result<()> + Send + 'static,
    ) {
        self.storage.changes.spawn(&self.jobs_tx, async move {
            let deleted = compio::runtime::spawn_blocking(delete).await;
            let deleted = deleted.unwrap_or_else(|_| Err(io::Error::other("it panicked")));
            JobDone::RecordingDeleted(asker, deleted)
        });
    }

    pub(crate) fn on_short_of_space(&mut self, folders: Vec<PathBuf>) {
        for folder in folders {
            self.registry.stop_recording_to(&folder);
            self.set_error(format!(
                "recording stopped: less than {} GB free in {}",
                self.config.recording.min_free_gb,
                folder.display()
            ));
        }
    }
}

/// Runs `work` off the loop; nothing when it panicked.
pub async fn blocking<T: Send + Default + 'static>(work: impl FnOnce() -> T + Send + 'static) -> T {
    compio::runtime::spawn_blocking(work)
        .await
        .unwrap_or_default()
}

#[cfg(all(test, not(miri)))]
mod tests {

    use super::*;

    struct Folder(PathBuf);

    impl Folder {
        fn new(name: &str) -> Self {
            let path =
                std::env::temp_dir().join(format!("siphon-storage-{name}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).expect("folder");
            Self(path)
        }

        /// A recording with every kind of file a recorder leaves.
        fn recording(&self, broadcast: &str, channel: Option<u64>) -> PathBuf {
            let dir = self.0.join(broadcast);
            let variant = dir.join("chunked");
            fs::create_dir_all(&variant).expect("variant");
            for name in ["segs", "index", "live.003.segs", "index.bad-17"] {
                fs::write(variant.join(name), "media").expect("media");
            }
            if let Some(channel) = channel {
                let about = About {
                    channel,
                    login: "alice".to_owned(),
                    title: "a title".to_owned(),
                };
                fs::write(dir.join(ABOUT), sonic_rs::to_vec(&about).unwrap()).expect("about");
            }
            dir
        }
    }

    impl Drop for Folder {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn a_broadcast_goes_with_its_last_variant() {
        let folder = Folder::new("variant");
        for channel in [None, Some(1)] {
            let dir = folder.recording("7/100", channel);
            let (source, other) = (dir.join("chunked"), dir.join("chunked-portrait"));
            fs::create_dir_all(&other).expect("variant");
            fs::write(other.join("segs"), "media").expect("media");
            let last = &variant_media(&source)[2..];
            assert!(last.iter().all(|file| file.file_stem().unwrap() == "index"));
            delete_variant(&dir, &source).expect("deleted");
            assert!(!source.exists() && other.join("segs").exists());
            assert_eq!(dir.join(ABOUT).exists(), channel.is_some());
            delete_variant(&dir, &other).expect("deleted");
            assert!(!dir.exists() && folder.0.join("7").exists());
        }
    }

    #[test]
    fn a_channels_folder_holds_its_broadcasts() {
        let folder = Folder::new("channels");
        let old = folder.recording("100", None);
        folder.recording("7/200", Some(7));
        folder.recording("7/300", None);
        folder.recording("holiday/400", Some(7));
        let mut found: Vec<_> = broadcasts(&folder.0)
            .into_iter()
            .map(|broadcast| (broadcast.id.get(), broadcast.channel))
            .collect();
        found.sort_unstable();
        assert_eq!(found, [(100, None), (200, Some(7)), (300, Some(7))]);

        let place = |broadcast, variant| broadcast_folder(&folder.0, 7, broadcast, variant);
        assert_eq!(place(500, "chunked"), folder.0.join("7").join("500"));
        assert_eq!(place(100, "chunked"), old, "it goes on where it began");
    }

    #[test]
    fn what_siphon_did_not_write_stays() {
        let folder = Folder::new("foreign");
        let dir = folder.recording("200", Some(1));
        let variant = dir.join("chunked");
        let export = variant.join("segs.mp4");
        fs::write(&export, "mine").expect("export");
        delete_variant(&dir, &variant).expect("deleted");
        assert!(export.exists() && !variant.join("segs").exists());
    }

    #[test]
    fn a_full_disk_is_told_from_one_with_room() {
        let here = vec![std::env::temp_dir()];
        assert_eq!(short_of_space(here.clone(), u32::MAX), here);
        assert_eq!(short_of_space(here, 0).len(), 0);
        let gone = vec![PathBuf::from("/no/such/folder")];
        assert_eq!(short_of_space(gone, u32::MAX).len(), 0);
    }
}
