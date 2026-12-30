//! The recordings on disk, for playing them: which there are, and the media of
//! one of them in order.
//!
//! Nothing here repairs or writes anything. What a crash left half done is read
//! around: the media of a hole that was never filled, and of runs that were
//! never placed, still comes from their own files (`notes/disk-complete-recording.md`,
//! "Playing a recording").

use std::fs;
use std::io;
use std::num::NonZeroU64;
use std::path::Path;
use std::path::PathBuf;
use std::time::UNIX_EPOCH;

use compio::fs::File;
use siphon_shared::riffle::QualityRef;
use siphon_shared::riffle::RecordedChannel;
use siphon_shared::riffle::RecordingView;
use siphon_shared::riffle::StreamKey;
use siphon_shared::riffle::StreamStarted;

use super::index::HEADER_LEN;
use super::index::InitRecord;
use super::index::RUN_BODY;
use super::index::Record;
use super::index::RunRecord;
use super::index::SegmentRecord;
use super::index::parse_header;
use super::index::parse_records;
use super::io::read_exact_at;
use super::plan::SEAM_MS;
use super::resume::canonical_paths;
use super::resume::run_numbers;
use super::resume::run_paths;
use crate::media::wire::Container;
use crate::media::wire::SegmentSource;
use crate::registry::LanePlace;
use crate::storage::About;
use crate::storage::Broadcast;
use crate::storage::broadcasts;
use crate::storage::subfolders;

/// The most recordings that are listed. A view is about a hundred bytes, so this
/// many stay well within a frame.
const LISTED_MAX: usize = 2_000;

/// Some bytes of one of a recording's files.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Extent {
    file: usize,
    offset: u64,
    len: u32,
}

impl Extent {
    fn end(self) -> u64 {
        self.offset.saturating_add(self.len.into())
    }
}

/// One segment or archive chunk of a recording.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Piece {
    media: Extent,
    /// Which of the recording's init segments it needs.
    pub init: Option<usize>,
    /// Where it is in the broadcast.
    pub start_ms: u64,
    pub end_ms: u64,
    /// What is missing between the start of the recording and this piece.
    pub missing_ms: u64,
    /// The media's own clock starts over with it.
    pub discontinuity: bool,
}

/// What a recording holds, in broadcast order.
#[derive(Default)]
struct Layout {
    /// The files that hold media, and how long each is.
    files: Vec<(PathBuf, u64)>,
    inits: Vec<Extent>,
    pieces: Vec<Piece>,
    /// The next piece starts a new clock.
    discontinuity: bool,
    init: Option<usize>,
    recorded_at_ms: Option<i64>,
}

impl Layout {
    /// Reads the index of `dir`, one variant of a broadcast. It is empty when
    /// there is nothing to play.
    fn read(dir: &Path) -> Self {
        let mut layout = Self::default();
        let mut placed = Vec::new();
        let paths = canonical_paths(dir);
        if let Some((bytes, file)) = layout.open(&paths.index, &paths.segs) {
            for parsed in parse_records(&bytes, HEADER_LEN) {
                let Record::Run(run) = parsed.value else {
                    layout.add(&parsed.value, file);
                    continue;
                };
                placed.push(run.run);
                if run.complete == 0 {
                    layout.add_pending(dir, &run);
                    continue;
                }
                let area = parsed.offset + u64::from(1 + RUN_BODY)..parsed.offset + parsed.len;
                let area = usize::try_from(area.start)
                    .ok()
                    .zip(usize::try_from(area.end).ok())
                    .and_then(|(start, end)| bytes.get(start..end));
                // An abandoned hole is zeros, which read as records of no bytes.
                for nested in parse_records(area.unwrap_or_default(), 0) {
                    layout.add(&nested.value, file);
                }
            }
        }
        for number in run_numbers(dir) {
            if placed.contains(&number) {
                continue;
            }
            let paths = run_paths(dir, number);
            if let Some((bytes, file)) = layout.open(&paths.index, &paths.segs) {
                for parsed in parse_records(&bytes, HEADER_LEN) {
                    layout.add(&parsed.value, file);
                }
            }
        }
        layout
    }

    /// An index this version can read, and its media as one of the files.
    fn open(&mut self, index: &Path, segs: &Path) -> Option<(Vec<u8>, usize)> {
        let bytes = fs::read(index).ok()?;
        parse_header(&bytes).ok()?;
        let len = fs::metadata(segs).ok()?.len();
        self.files.push((segs.to_owned(), len));
        Some((bytes, self.files.len() - 1))
    }

    /// The media of a hole whose copy did not finish, from where it was to be
    /// copied from.
    fn add_pending(&mut self, dir: &Path, run: &RunRecord) {
        let paths = run_paths(dir, run.run);
        let Some((bytes, file)) = self.open(&paths.index, &paths.segs) else {
            return;
        };
        let Some(records) = usize::try_from(run.source_index_offset)
            .ok()
            .zip(usize::try_from(run.record_len).ok())
            .and_then(|(start, len)| bytes.get(start..start.checked_add(len)?))
        else {
            return;
        };
        for parsed in parse_records(records, 0) {
            self.add(&parsed.value, file);
        }
    }

    fn add(&mut self, record: &Record, file: usize) {
        match record {
            Record::Segment(segment) => self.add_segment(segment, file),
            Record::Init(init) => self.add_init(init, file),
            Record::Discontinuity => self.discontinuity = true,
            Record::Run(_) => {}
        }
    }

    fn add_init(&mut self, init: &InitRecord, file: usize) {
        let extent = Extent {
            file,
            offset: init.byte_offset,
            len: init.byte_length,
        };
        if init.byte_length > 0 && extent.end() <= self.files[file].1 {
            self.inits.push(extent);
            self.init = Some(self.inits.len() - 1);
        }
    }

    fn add_segment(&mut self, segment: &SegmentRecord, file: usize) {
        let media = Extent {
            file,
            offset: segment.byte_offset,
            len: segment.byte_length,
        };
        // A torn tail: the index got to the disk and the media did not.
        if segment.byte_length == 0 || media.end() > self.files[file].1 {
            return;
        }
        let start_ms = u64::from(segment.elapsed_ms);
        let last = self.pieces.last();
        // What two runs both hold is played once.
        if last.is_some_and(|last| start_ms + SEAM_MS < last.end_ms) {
            return;
        }
        let missing_ms = last.map_or(0, |last| {
            last.missing_ms + start_ms.saturating_sub(last.end_ms)
        });
        if self.recorded_at_ms.is_none() {
            self.recorded_at_ms = segment.pdt().and_then(|pdt| i64::try_from(pdt).ok());
        }
        self.pieces.push(Piece {
            media,
            init: self.init,
            start_ms,
            end_ms: start_ms + u64::from(segment.duration_ms),
            missing_ms,
            discontinuity: std::mem::take(&mut self.discontinuity),
        });
    }

    fn view(
        &self,
        stream_id: NonZeroU64,
        variant: &str,
        source: Option<RecordedChannel>,
    ) -> Option<RecordingView> {
        let (first, last) = (self.pieces.first()?, self.pieces.last()?);
        let recorded_at_ms = self.recorded_at_ms.or_else(|| {
            let written = fs::metadata(&self.files.first()?.0).ok()?.modified().ok()?;
            i64::try_from(written.duration_since(UNIX_EPOCH).ok()?.as_millis()).ok()
        });
        Some(RecordingView {
            stream_id,
            variant: variant.into(),
            source,
            recorded_at_ms: recorded_at_ms.unwrap_or_default(),
            start_ms: first.start_ms,
            end_ms: last.end_ms,
            bytes: self
                .pieces
                .iter()
                .map(|piece| u64::from(piece.media.len))
                .sum(),
        })
    }
}

/// Every recording in `folders` that can be played, but for the broadcasts in
/// `writing`. The newest is first. Blocks on the disk.
pub fn list(folders: &[PathBuf], writing: &[u64]) -> Vec<RecordingView> {
    let mut views: Vec<RecordingView> = Vec::new();
    for folder in folders {
        for Broadcast { id, channel, path } in broadcasts(folder) {
            if writing.contains(&id.get()) {
                continue;
            }
            // Its folder says whose it is, also when nothing else does.
            let source = About::read(&path).map(|about| about.channel()).or_else(|| {
                channel.map(|id| RecordedChannel {
                    id,
                    login: String::new(),
                    title: String::new(),
                })
            });
            for (variant, dir) in subfolders(&path) {
                let listed = views
                    .iter()
                    .any(|view| view.stream_id == id && *view.variant == *variant);
                if !listed {
                    views.extend(Layout::read(&dir).view(id, &variant, source.clone()));
                }
            }
        }
    }
    views.sort_by_key(|view| std::cmp::Reverse(view.recorded_at_ms));
    views.truncate(LISTED_MAX);
    views
}

/// The layout of the recording `key` names. Blocks on the disk.
///
/// The names of the folders are compared with what the client sent, which is
/// never made into a path.
fn find(folders: &[PathBuf], key: &StreamKey) -> Option<Layout> {
    let Some(QualityRef::Exact(wanted)) = &key.quality else {
        return None;
    };
    folders
        .iter()
        .flat_map(|folder| broadcasts(folder))
        .filter(|broadcast| Some(broadcast.id) == key.stream_id)
        .flat_map(|broadcast| subfolders(&broadcast.path))
        .filter(|(name, _)| **name == **wanted)
        .map(|(_, dir)| Layout::read(&dir))
        .find(|layout| !layout.pieces.is_empty())
}

/// A recording that is being played.
pub struct Recording {
    files: Vec<File>,
    inits: Vec<Extent>,
    pieces: Vec<Piece>,
}

impl Recording {
    /// Opens the recording `key` names in one of `folders`.
    pub async fn open(folders: Vec<PathBuf>, key: StreamKey) -> io::Result<Self> {
        let layout = compio::runtime::spawn_blocking(move || find(&folders, &key))
            .await
            .ok()
            .flatten()
            .ok_or(io::ErrorKind::NotFound)?;
        let mut files = Vec::with_capacity(layout.files.len());
        for (path, _) in &layout.files {
            files.push(File::open(path).await?);
        }
        Ok(Self {
            files,
            inits: layout.inits,
            pieces: layout.pieces,
        })
    }

    pub fn pieces(&self) -> &[Piece] {
        &self.pieces
    }

    async fn read(&self, extent: Extent) -> io::Result<Vec<u8>> {
        let len = usize::try_from(extent.len).unwrap_or(usize::MAX);
        read_exact_at(&self.files[extent.file], extent.offset, len).await
    }

    pub async fn read_media(&self, piece: &Piece) -> io::Result<Vec<u8>> {
        self.read(piece.media).await
    }

    pub async fn read_init(&self, init: usize) -> io::Result<Vec<u8>> {
        self.read(self.inits[init]).await
    }

    /// `position_ms` on a clock that stands still where media is missing. A lane
    /// is paced by it, because playing over a gap takes no time.
    #[must_use]
    pub fn paced_ms(&self, position_ms: u64) -> u64 {
        let after = self
            .pieces
            .partition_point(|piece| piece.start_ms <= position_ms);
        after.checked_sub(1).map_or(position_ms, |at| {
            let piece = &self.pieces[at];
            position_ms
                .min(piece.end_ms)
                .saturating_sub(piece.missing_ms)
        })
    }

    #[must_use]
    pub fn end_ms(&self) -> u64 {
        self.pieces.last().map_or(0, |piece| piece.end_ms)
    }

    #[must_use]
    pub fn place(&self) -> LanePlace {
        LanePlace {
            position_ms: Some(self.end_ms()),
            window_start_ms: None,
            sequence: self.pieces.len().checked_sub(1).map(|last| last as u64),
        }
    }

    /// Where playing from `target_ms` begins: the last keyframe before it, or
    /// what follows when the recording has nothing there.
    pub async fn seek_point(&self, target_ms: u64) -> io::Result<StreamStarted> {
        let after = self
            .pieces
            .partition_point(|piece| piece.start_ms <= target_ms);
        let within = after
            .checked_sub(1)
            .filter(|at| target_ms < self.pieces[*at].end_ms || after == self.pieces.len());
        let at = within.unwrap_or(after);
        let piece = &self.pieces[at];
        let media = self.read_media(piece).await?;
        let init = match piece.init {
            Some(init) if Container::detect(&media) == Some(Container::Fmp4) => {
                Some(self.read_init(init).await?)
            }
            _ => None,
        };
        let keyframe = SegmentSource::open(&media, init.as_deref())
            .ok()
            .and_then(|source| source.seek_keyframe(piece.start_ms, target_ms));
        let start_pts_ms = keyframe.unwrap_or(piece.start_ms);
        Ok(StreamStarted {
            start_pts_ms,
            start_sequence: at as u64,
            trimmed: start_pts_ms > target_ms,
        })
    }
}

#[cfg(test)]
pub mod tests {
    use super::super::index::SOURCE_DVR;
    use super::super::index::SOURCE_LIVE;
    use super::super::index::encode_header;
    use super::super::tests::TempDir;
    use super::super::tests::segment;
    use super::*;
    use crate::testing::run;
    use crate::testing::ts;

    const PDT: u64 = 1_700_000_000_000;

    /// Two seconds of media at `start_ms`, whose bytes are ten at `offset`.
    fn media(start_ms: u64, offset: u64) -> Record {
        Record::Segment(segment(
            SOURCE_DVR,
            PDT + start_ms,
            start_ms,
            2_000,
            offset,
            10,
        ))
    }

    fn encode(records: &[Record]) -> Vec<u8> {
        let mut bytes = Vec::new();
        for record in records {
            record.encode(&mut bytes);
        }
        bytes
    }

    fn write(paths: &super::super::RunPaths, records: &[u8], segs: &[u8]) {
        fs::create_dir_all(paths.index.parent().expect("a folder")).expect("folder");
        fs::write(&paths.index, [&encode_header(42)[..], records].concat()).expect("index");
        fs::write(&paths.segs, segs).expect("segs");
    }

    fn key(broadcast: u64, variant: &str) -> StreamKey {
        StreamKey {
            stream_id: NonZeroU64::new(broadcast),
            recorded: true,
            ..StreamKey::new(7, Some(QualityRef::Exact(variant.into())))
        }
    }

    fn starts(layout: &Layout) -> Vec<(u64, u64)> {
        let piece = |piece: &Piece| (piece.start_ms, piece.missing_ms);
        layout.pieces.iter().map(piece).collect()
    }

    /// A hole of one segment for run 1, as a crash leaves it.
    fn hole(complete: u8) -> Record {
        Record::Run(RunRecord {
            run: 1,
            dst_segs_offset: 10,
            segs_len: 10,
            source_segs_offset: 0,
            source_index_offset: HEADER_LEN as u64,
            record_len: u32::try_from(encode(&[media(0, 0)]).len()).expect("a length"),
            complete,
        })
    }

    #[test]
    fn a_recording_is_listed_with_what_it_holds() {
        let temp = TempDir::new();
        let broadcast = temp.path().join("42");
        let records = encode(&[media(4_000, 0), media(6_000, 10)]);
        write(
            &canonical_paths(&broadcast.join("1080p60")),
            &records,
            &[0; 20],
        );
        fs::write(
            broadcast.join("recording.json"),
            r#"{"channel":7,"login":"sunnys","title":"Hello"}"#,
        )
        .expect("about");
        // What is not a recording is no reason to fail.
        fs::create_dir_all(temp.path().join("0/1080p60")).expect("folder");
        fs::create_dir_all(temp.path().join("43/chat")).expect("folder");
        fs::write(temp.path().join("notes.txt"), "x").expect("file");

        let folders = [temp.path().to_owned(), temp.path().join("absent")];
        let listed = list(&folders, &[]);
        assert_eq!(listed.len(), 1);
        let view = &listed[0];
        assert_eq!(view.stream_id.get(), 42);
        assert_eq!(&*view.variant, "1080p60");
        assert_eq!(
            view.source.as_ref().map(|source| &*source.title),
            Some("Hello")
        );
        assert_eq!(view.recorded_at_ms, 1_700_000_004_000);
        assert_eq!((view.start_ms, view.end_ms, view.bytes), (4_000, 8_000, 20));

        assert!(list(&folders, &[42]).is_empty(), "it is still written");
    }

    #[test]
    fn a_recording_in_a_channels_folder_is_that_channels() {
        let temp = TempDir::new();
        for place in ["41/source", "7/42/source", "7/42/source-portrait"] {
            let paths = canonical_paths(&temp.path().join(place));
            write(&paths, &encode(&[media(0, 0)]), &[0; 10]);
        }
        let folders = [temp.path().to_owned()];
        let mut listed: Vec<_> = list(&folders, &[])
            .iter()
            .map(|view| {
                (
                    view.key().channel,
                    view.stream_id.get(),
                    view.variant.clone(),
                )
            })
            .collect();
        listed.sort_unstable();
        assert_eq!(
            listed,
            [
                (0, 41, "source".into()),
                (7, 42, "source".into()),
                (7, 42, "source-portrait".into()),
            ]
        );
        for (broadcast, variant) in [(41, "source"), (42, "source"), (42, "source-portrait")] {
            assert!(find(&folders, &key(broadcast, variant)).is_some());
        }
        assert!(find(&folders, &key(7, "42")).is_none(), "a channel");
    }

    #[test]
    fn the_newest_recording_is_first() {
        let temp = TempDir::new();
        for (broadcast, at) in [("1", 0), ("2", 60_000), ("3", 30_000)] {
            let dir = temp.path().join(broadcast).join("source");
            write(&canonical_paths(&dir), &encode(&[media(at, 0)]), &[0; 10]);
        }
        let listed = list(&[temp.path().to_owned()], &[]);
        let order: Vec<_> = listed.iter().map(|view| view.stream_id.get()).collect();
        assert_eq!(order, [2, 3, 1]);
    }

    #[test]
    fn a_hole_is_read_from_where_its_media_is() {
        let temp = TempDir::new();
        let dir = temp.path();
        let unfilled = vec![0; encode(&[media(0, 0)]).len()];
        let around = |complete, filled: &[u8]| {
            [
                encode(&[media(0, 0), hole(complete)]),
                filled.to_vec(),
                encode(&[media(4_000, 20)]),
            ]
            .concat()
        };

        // Filled.
        let filled = around(1, &encode(&[media(2_000, 10)]));
        write(&canonical_paths(dir), &filled, &[0; 30]);
        assert_eq!(starts(&Layout::read(dir)), [(0, 0), (2_000, 0), (4_000, 0)]);

        // Given up: the reserved bytes stay zeros.
        write(&canonical_paths(dir), &around(1, &unfilled), &[0; 30]);
        assert_eq!(starts(&Layout::read(dir)), [(0, 0), (4_000, 2_000)]);

        // Never copied: the run still has it.
        write(&canonical_paths(dir), &around(0, &unfilled), &[0; 30]);
        write(&run_paths(dir, 1), &encode(&[media(2_000, 0)]), &[0; 10]);
        let layout = Layout::read(dir);
        assert_eq!(starts(&layout), [(0, 0), (2_000, 0), (4_000, 0)]);
        assert_eq!(layout.pieces[1].media.file, 1);
        assert_eq!(layout.pieces[2].media.file, 0);
    }

    #[test]
    fn a_run_that_was_never_placed_follows_what_was() {
        let temp = TempDir::new();
        let dir = temp.path();
        write(&canonical_paths(dir), &encode(&[media(0, 0)]), &[0; 10]);
        // The first segment is one the canonical file has as well.
        let run = encode(&[media(0, 0), Record::Discontinuity, media(9_000, 10)]);
        write(&run_paths(dir, 1), &run, &[0; 20]);
        let layout = Layout::read(dir);
        assert_eq!(starts(&layout), [(0, 0), (9_000, 7_000)]);
        assert!(layout.pieces[1].discontinuity);
    }

    #[test]
    fn media_that_did_not_reach_the_disk_is_left_out() {
        let temp = TempDir::new();
        let dir = temp.path();
        let records = encode(&[media(0, 0), media(2_000, 10)]);
        write(&canonical_paths(dir), &records, &[0; 15]);
        assert_eq!(starts(&Layout::read(dir)), [(0, 0)]);
        write(
            &canonical_paths(dir),
            &records[..records.len() - 3],
            &[0; 20],
        );
        assert_eq!(starts(&Layout::read(dir)), [(0, 0)]);
        fs::write(canonical_paths(dir).index, "not an index").expect("index");
        assert_eq!(starts(&Layout::read(dir)), []);
    }

    #[test]
    fn a_key_only_names_a_recording_in_the_folders() {
        let temp = TempDir::new();
        let inside = temp.path().join("in");
        write(
            &canonical_paths(&inside.join("42/source")),
            &encode(&[media(0, 0)]),
            &[0; 10],
        );
        write(
            &canonical_paths(&temp.path().join("secret")),
            &encode(&[media(0, 0)]),
            &[0; 10],
        );
        let folders = [inside];
        assert!(find(&folders, &key(42, "source")).is_some());
        assert!(find(&folders, &key(43, "source")).is_none());
        for escape in ["../../secret", "..", ".", "", "source/../source"] {
            assert!(find(&folders, &key(42, escape)).is_none(), "{escape}");
        }
        assert!(find(&folders, &StreamKey::new(7, None)).is_none());
    }

    /// Three segments of a second, on a clock of their own, with ten seconds
    /// missing before the last.
    pub fn playable(dir: &Path) {
        let (mut records, mut segs) = (Vec::new(), Vec::new());
        for (start_ms, clock) in [(5_000, 90_000), (6_000, 91_000), (17_000, 102_000)] {
            let bytes = ts::segment(clock, 10);
            records.push(Record::Segment(segment(
                SOURCE_LIVE,
                PDT + start_ms,
                start_ms,
                1_000,
                segs.len() as u64,
                u32::try_from(bytes.len()).expect("a length"),
            )));
            segs.extend(bytes);
        }
        write(&canonical_paths(dir), &encode(&records), &segs);
    }

    #[test]
    fn a_seek_lands_on_media() {
        let temp = TempDir::new();
        playable(&temp.path().join("42/source"));
        run(async {
            let folders = vec![temp.path().to_owned()];
            let recording = Recording::open(folders, key(42, "source"))
                .await
                .expect("a recording");
            let mut landed = Vec::new();
            for target in [0, 5_500, 6_000, 12_000, 17_500, 99_000] {
                let point = recording.seek_point(target).await.expect("a point");
                landed.push((point.start_pts_ms, point.start_sequence, point.trimmed));
            }
            assert_eq!(
                landed,
                [
                    (5_000, 0, true),
                    (5_000, 0, false),
                    (6_000, 1, false),
                    (17_000, 2, true),
                    (17_000, 2, false),
                    (17_000, 2, false),
                ]
            );
            assert_eq!(recording.end_ms(), 18_000);
            // The clock that paces it stands still over the gap.
            let paced = |at| recording.paced_ms(at);
            assert_eq!(paced(6_500), 6_500);
            assert_eq!(
                (paced(7_000), paced(12_000), paced(17_000)),
                (7_000, 7_000, 7_000)
            );
            assert_eq!(paced(17_500), 7_500);
        });
    }
}
