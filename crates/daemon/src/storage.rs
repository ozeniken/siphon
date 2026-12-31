//! What finished recordings cost: deleting those past their keep time, and the
//! free space recording has left.
//!
//! Only a recording that says what it is gets deleted. [`About`] is written
//! beside every one the daemon makes; a folder without it was made by an older
//! Siphon, by the `record` command or by the user, and stays.

use std::collections::HashMap;
use std::ffi::OsStr;
use std::fs;
use std::io;
use std::num::NonZeroU64;
use std::path::Path;
use std::path::PathBuf;
use std::time::Duration;
use std::time::Instant;
use std::time::SystemTime;

use serde::Deserialize;
use serde::Serialize;
use siphon_shared::riffle::Config;
use siphon_shared::riffle::Keep;
use siphon_shared::riffle::LogLevel;
use siphon_shared::riffle::LogSource;
use siphon_shared::riffle::RecordedChannel;
use siphon_shared::riffle::Update;
use siphon_shared::store;

use crate::app::App;
use crate::app::Asker;
use crate::app::InOrder;
use crate::app::JobDone;

const ABOUT: &str = "recording.json";
const DAY: Duration = Duration::from_hours(24);
/// Between two looks for old recordings, and before the first one after a start
/// or a changed rule.
const SWEEP_EVERY: Duration = Duration::from_hours(1);
const SWEEP_AFTER_CHANGE: Duration = Duration::from_mins(10);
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
    /// The user wants it to stay when its time is over.
    #[serde(default)]
    pub keep: bool,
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

    /// Notes in `broadcast`'s folder whether it stays. Blocks on the disk.
    pub fn set_keep(broadcast: &Path, keep: bool) -> io::Result<()> {
        let about = Self::read(broadcast).ok_or(io::ErrorKind::NotFound)?;
        store::write(&broadcast.join(ABOUT), &Self { keep, ..about }).map_err(io::Error::other)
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

/// One pass over the recording folders.
pub struct Sweep {
    folders: Vec<PathBuf>,
    /// Channels with a keep time of their own.
    channels: HashMap<u64, Keep>,
    keep: Keep,
    /// Broadcasts a recorder is still writing.
    writing: Vec<u64>,
}

impl Sweep {
    /// `None` when every recording is kept for good. `output` is where
    /// recordings go that have no folder of their own.
    pub fn new(config: &Config, output: Option<PathBuf>, writing: Vec<u64>) -> Option<Self> {
        let channels: HashMap<u64, Keep> = config
            .channels
            .iter()
            .filter_map(|channel| Some((channel.id, channel.rules.keep?)))
            .collect();
        let keep = config.recording.keep;
        keep.days()
            .or_else(|| channels.values().find_map(|keep| keep.days()))?;
        Some(Self {
            folders: folders(config, output),
            channels,
            keep,
            writing,
        })
    }

    /// Deletes what is past its time and says what that was. Blocks on the disk.
    pub fn run(&self, now: SystemTime) -> Vec<About> {
        self.folders
            .iter()
            .flat_map(|folder| broadcasts(folder))
            .filter_map(|broadcast| self.expire(&broadcast, now))
            .collect()
    }

    fn expire(&self, broadcast: &Broadcast, now: SystemTime) -> Option<About> {
        if self.writing.contains(&broadcast.id.get()) {
            return None;
        }
        let dir = &broadcast.path;
        let about = About::read(dir).filter(|about| !about.keep)?;
        let keep = self.channels.get(&about.channel).unwrap_or(&self.keep);
        let days = u32::try_from(keep.days()?).ok()?;
        let files = media(dir);
        let newest = files
            .iter()
            .filter_map(|file| fs::metadata(file).ok()?.modified().ok())
            .max()?;
        if now.duration_since(newest).ok()? < DAY * days {
            return None;
        }
        if let Err(error) = delete(dir, &files) {
            tracing::warn!(target: "storage", "could not delete {}: {error}", dir.display());
            return None;
        }
        Some(about)
    }
}

/// The files recorders wrote for one broadcast, across its variants.
fn media(broadcast: &Path) -> Vec<PathBuf> {
    fs::read_dir(broadcast)
        .into_iter()
        .flat_map(Iterator::flatten)
        .filter(|variant| variant.file_type().is_ok_and(|kind| kind.is_dir()))
        .flat_map(|variant| variant_media(&variant.path()))
        .collect()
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

/// Deletes the recording and the folders it leaves empty, but for the channel's:
/// a recorder may be about to use that one. Anything else in them is not ours, so
/// it stays, and so does what says whose it was.
fn delete(broadcast: &Path, files: &[PathBuf]) -> io::Result<()> {
    for file in files {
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

/// Deletes one variant of a broadcast, whose folder is `variant`, and with the
/// last one the broadcast.
pub fn delete_variant(broadcast: &Path, variant: &Path) -> io::Result<()> {
    delete(broadcast, &variant_media(variant))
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

/// When the app loop looks at the recordings again.
pub struct Schedule {
    /// What changes finished recordings, one thing after the other: one that is to
    /// be kept from now on must not go meanwhile.
    changes: InOrder,
    sweep_at: Instant,
    space_at: Instant,
}

impl Default for Schedule {
    fn default() -> Self {
        let now = Instant::now();
        Self {
            changes: InOrder::default(),
            sweep_at: now + SWEEP_AFTER_CHANGE,
            space_at: now,
        }
    }
}

impl Schedule {
    /// A rule changed. Nothing is deleted for a while, so that a wrong pick can
    /// be taken back.
    pub fn reschedule(&mut self) {
        self.sweep_at = Instant::now() + SWEEP_AFTER_CHANGE;
    }
}

impl App {
    /// When [`Self::storage_tick`] has something to do next.
    pub(crate) fn storage_deadline(&self) -> Instant {
        if self.watches_space() {
            self.storage.space_at.min(self.storage.sweep_at)
        } else {
            self.storage.sweep_at
        }
    }

    fn watches_space(&self) -> bool {
        self.config.recording.min_free_gb > 0 && !self.registry.written_folders().is_empty()
    }

    /// Starts whichever of the two checks is due. Both block on the disk, so
    /// they run on a thread of their own.
    pub(crate) fn storage_tick(&mut self) {
        let now = Instant::now();
        if now >= self.storage.sweep_at {
            self.storage.sweep_at = now + SWEEP_EVERY;
            let output = self.registry.default_output();
            let writing = self.registry.written_broadcasts();
            if let Some(sweep) = Sweep::new(&self.config, output, writing) {
                self.storage.changes.spawn(&self.jobs_tx, async move {
                    let deleted = blocking(move || sweep.run(SystemTime::now())).await;
                    JobDone::Swept(deleted)
                });
            }
        }
        if now >= self.storage.space_at && self.watches_space() {
            self.storage.space_at = now + SPACE_EVERY;
            let folders = self.registry.written_folders();
            let min_gb = self.config.recording.min_free_gb;
            self.spawn_job(async move {
                JobDone::ShortOfSpace(blocking(move || short_of_space(folders, min_gb)).await)
            });
        }
    }

    /// Deletes a recording, or keeps it or not, and then answers `asker`. `change`
    /// blocks on the disk.
    pub(crate) fn change_recording(
        &mut self,
        asker: Asker,
        change: impl FnOnce() -> io::Result<()> + Send + 'static,
    ) {
        self.storage.changes.spawn(&self.jobs_tx, async move {
            let changed = compio::runtime::spawn_blocking(change).await;
            let changed = changed.unwrap_or_else(|_| Err(io::Error::other("it panicked")));
            JobDone::RecordingChanged(asker, changed)
        });
    }

    pub(crate) fn on_swept(&self, deleted: Vec<About>) {
        if !deleted.is_empty() {
            self.bus.publish(Update::RecordingsChanged);
        }
        for about in deleted {
            self.bus.log(
                LogLevel::Info,
                LogSource::Recording,
                format!(
                    "deleted an old recording of {}: {}",
                    about.login, about.title
                ),
            );
        }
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
    use siphon_shared::riffle::Channel;
    use siphon_shared::riffle::ChannelRules;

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
                    keep: false,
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

    fn config(keep: Keep, own: &[(u64, Keep)]) -> Config {
        let mut config = Config::default();
        config.recording.keep = keep;
        config.channels = own
            .iter()
            .map(|&(id, keep)| Channel {
                id,
                rules: ChannelRules {
                    keep: Some(keep),
                    ..ChannelRules::default()
                },
                ..Channel::default()
            })
            .collect();
        config
    }

    fn in_days(days: u32) -> SystemTime {
        SystemTime::now() + DAY * days
    }

    #[test]
    fn a_recording_goes_when_its_channels_time_is_over() {
        let folder = Folder::new("expire");
        let week = folder.recording("100", Some(1));
        let forever = folder.recording("200", Some(2));
        let other = folder.recording("300", Some(3));
        let writing = folder.recording("400", Some(1));
        let rules = config(Keep::Month, &[(1, Keep::Week), (2, Keep::Forever)]);
        let sweep = Sweep::new(&rules, Some(folder.0.clone()), vec![400]).expect("sweep");

        assert_eq!(sweep.run(in_days(6)).len(), 0);
        assert!(week.exists());
        assert_eq!(sweep.run(in_days(8)).len(), 1);
        assert!(!week.exists());
        assert!(other.exists(), "a month for the rest");
        assert_eq!(sweep.run(in_days(31)).len(), 1);
        assert!(!other.exists());
        assert!(forever.exists() && writing.exists());
    }

    #[test]
    fn a_recording_that_is_kept_outlives_its_time() {
        let folder = Folder::new("kept");
        let kept = folder.recording("100", Some(1));
        About::set_keep(&kept, true).expect("a recording");
        let sweep = Sweep::new(&config(Keep::Week, &[]), Some(folder.0.clone()), Vec::new())
            .expect("sweep");
        assert_eq!(sweep.run(in_days(99)).len(), 0);
        About::set_keep(&kept, false).expect("a recording");
        assert_eq!(sweep.run(in_days(99)).len(), 1);
        assert!(!kept.exists());

        let unmarked = folder.recording("200", None);
        assert!(About::set_keep(&unmarked, true).is_err());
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

        let sweep = Sweep::new(&config(Keep::Week, &[]), Some(folder.0.clone()), Vec::new())
            .expect("sweep");
        assert_eq!(sweep.run(in_days(8)).len(), 1);
        assert!(!folder.0.join("7/200").exists());
        assert!(folder.0.join("7/300").exists() && old.exists());
    }

    #[test]
    fn what_siphon_did_not_record_stays() {
        let folder = Folder::new("foreign");
        let unmarked = folder.recording("100", None);
        let named = folder.recording("holiday", Some(1));
        let mixed = folder.recording("200", Some(1));
        let export = mixed.join("chunked").join("segs.mp4");
        fs::write(&export, "mine").expect("export");
        let sweep = Sweep::new(&config(Keep::Week, &[]), Some(folder.0.clone()), Vec::new())
            .expect("sweep");

        assert_eq!(sweep.run(in_days(99)).len(), 1);
        assert!(unmarked.join("chunked").join("segs").exists());
        assert!(named.join("chunked").join("segs").exists());
        assert!(export.exists() && !mixed.join("chunked").join("segs").exists());
        assert_eq!(sweep.run(in_days(99)).len(), 0, "nothing is left to delete");
    }

    #[test]
    fn nothing_is_swept_while_everything_is_kept() {
        let keep = config(Keep::Forever, &[(1, Keep::Forever)]);
        assert!(Sweep::new(&keep, None, Vec::new()).is_none());
        let one = config(Keep::Forever, &[(1, Keep::Forever), (2, Keep::Week)]);
        assert!(Sweep::new(&one, None, Vec::new()).is_some());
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
