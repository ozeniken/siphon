//! Canonical open/create and the resume repair path.

use std::collections::BTreeSet;
use std::io::ErrorKind;
use std::path::Path;
use std::path::PathBuf;
use std::time::SystemTime;
use std::time::UNIX_EPOCH;

use compio::fs::File;
use compio::fs::OpenOptions;
use compio::io::AsyncReadAtExt;
use compio::io::AsyncWriteAtExt;
use tracing::info;
use tracing::warn;
use xxhash_rust::xxh3::xxh3_128;

use super::DiskOutputError;
use super::Pair;
use super::RunData;
use super::RunPaths;
use super::index::HEADER_LEN;
use super::index::ParsedRecord;
use super::index::RUN_BODY;
use super::index::RUN_COMPLETE_OFFSET;
use super::index::Record;
use super::index::RunRecord;
use super::index::SOURCE_DVR;
use super::index::SOURCE_LIVE;
use super::index::SegmentRecord;
use super::index::encode_header;
use super::index::parse_header;
use super::index::parse_records;
use super::index::rebase_records;
use super::io::copy_between;
use super::io::read_exact_at;
use super::plan::Clock;
use super::plan::Resume;
use super::plan::RunRecordMeta;
use super::plan::origin_of;
use crate::media::BroadcastMs;
use crate::media::WallMs;

/// What the canonical holds after its repair.
#[derive(Default)]
pub(super) struct Snapshot {
    /// The top-level records.
    pub(super) records: Vec<ParsedRecord>,
    pub(super) index_end: u64,
    pub(super) segs_end: u64,
    pub(super) init_counter: u64,
    pub(super) active_init: Option<u128>,
    pub(super) next_run: u32,
    pub(super) live_origin: Option<i64>,
    /// The newest live record.
    pub(super) last_live: Option<SegmentRecord>,
    /// The canonical is the DVR file. Its `Run` markers say so too: a promoted
    /// recording has none.
    pub(super) has_dvr: bool,
    end_pdt: u64,
    end_elapsed: u64,
    /// What the media covers, as `(start, end)` in broadcast time.
    pub(super) covered: Vec<(u64, u64)>,
    /// Bytes of that media, without reserved holes.
    pub(super) media_bytes: u64,
}

impl Snapshot {
    /// Account for one record, in index order. A complete hole's own records
    /// count like any other: they are part of the archive.
    fn add(&mut self, record: &Record) {
        self.segs_end = self.segs_end.max(record.segs_end());
        match record {
            Record::Segment(segment) => {
                let duration = u64::from(segment.duration_ms);
                let elapsed = u64::from(segment.elapsed_ms);
                self.covered.push((elapsed, elapsed + duration));
                self.media_bytes += u64::from(segment.byte_length);
                if let Some(pdt) = segment.pdt() {
                    self.end_pdt = self.end_pdt.max(pdt.saturating_add(duration));
                } else {
                    self.end_elapsed = self.end_elapsed.max(elapsed.saturating_add(duration));
                }
                if segment.source == SOURCE_LIVE {
                    self.live_origin = self.live_origin.or_else(|| {
                        origin_of(segment.pdt().map(WallMs::new), BroadcastMs::new(elapsed))
                    });
                    self.last_live = Some(segment.clone());
                } else {
                    self.has_dvr = true;
                }
            }
            Record::Init(init) => {
                self.has_dvr |= init.source == SOURCE_DVR;
                self.init_counter = self.init_counter.max(init.counter.saturating_add(1));
                self.active_init = Some(init.hash);
            }
            Record::Run(run) => {
                self.has_dvr = true;
                self.next_run = self.next_run.max(run.run.saturating_add(1));
            }
            Record::Discontinuity => {}
        }
    }

    /// Where the DVR continues.
    pub(super) const fn resume(&self) -> Resume {
        if self.end_pdt != 0 {
            Resume {
                at: self.end_pdt,
                clock: Some(Clock::Pdt),
            }
        } else if self.end_elapsed != 0 {
            Resume {
                at: self.end_elapsed,
                clock: Some(Clock::Elapsed),
            }
        } else {
            Resume { at: 0, clock: None }
        }
    }
}

/// Read and repair the canonical: drop a torn tail, redo pending holes.
/// `None` when there is nothing to resume.
pub(super) async fn read_canonical(
    dir: &Path,
    broadcast_id: u64,
    keep_runs: bool,
) -> Result<Option<Snapshot>, DiskOutputError> {
    let (Some(mut segs), Some(mut index)) = (
        open_existing(&dir.join("segs")).await?,
        open_existing(&dir.join("index")).await?,
    ) else {
        return Ok(None);
    };
    let mut bytes = read_all(&index).await?;
    if bytes.is_empty() {
        return Ok(None);
    }
    if parse_header(&bytes)? != broadcast_id {
        return Err(DiskOutputError::InvalidHeader);
    }
    let mut records = parse_records(&bytes, HEADER_LEN);
    drop_torn_tail(&segs, &mut records).await?;

    let index_end = records
        .last()
        .map_or(HEADER_LEN as u64, |last| last.offset + last.len);
    let segs_end = records
        .iter()
        .map(|parsed| parsed.value.segs_end())
        .max()
        .unwrap_or(0);
    truncate(&index, index_end, "index").await?;
    truncate(&segs, segs_end, "segs").await?;
    // A trailing marker's reserved area may be missing after a crash; the file
    // was just extended over it with zeros, and so is this copy.
    bytes.resize(usize::try_from(index_end).unwrap_or(usize::MAX), 0);

    let mut snapshot = Snapshot::default();
    for parsed in &mut records {
        if let Record::Run(run) = &mut parsed.value {
            let area = parsed.offset + u64::from(1 + RUN_BODY);
            let area = usize::try_from(area).unwrap_or(usize::MAX)
                ..usize::try_from(parsed.offset + parsed.len).unwrap_or(usize::MAX);
            if run.complete == 0 {
                if let Some(rebased) = redo_hole(dir, run, &mut segs, snapshot.init_counter).await?
                {
                    bytes[area.clone()].copy_from_slice(&rebased);
                    index.write_all_at(rebased, area.start as u64).await.0?;
                    segs.sync_data().await?;
                    info!(run = run.run, "disk: recovered pending run hole");
                } else {
                    // Its bytes and records stay zero.
                    warn!(run = run.run, "disk: pending run has no source; abandoned");
                }
                index
                    .write_all_at(vec![1u8], parsed.offset + RUN_COMPLETE_OFFSET)
                    .await
                    .0?;
                index.sync_data().await?;
                run.complete = 1;
            }
            // Also covers a crash between flipping `complete` and deleting the
            // pair.
            if !keep_runs {
                run_paths(dir, run.run).remove().await;
            }
            // An abandoned hole's reserved area is zeros, which read as records
            // of no bytes.
            for nested in parse_records(&bytes[area], 0) {
                if nested
                    .value
                    .hashed_range()
                    .is_some_and(|(_, len, _)| len > 0)
                {
                    verify_init(&segs, &nested.value).await?;
                    snapshot.add(&nested.value);
                }
            }
        }
        verify_init(&segs, &parsed.value).await?;
        snapshot.add(&parsed.value);
    }
    snapshot.records = records;
    snapshot.index_end = index_end;
    Ok(Some(snapshot))
}

/// Verify the newest record that has bytes, and drop it and what follows while
/// it is torn. A `Run` marker or a discontinuity after it carries no hash but is
/// written only once what it depends on is durable, so it stays.
async fn drop_torn_tail(
    segs: &File,
    records: &mut Vec<ParsedRecord>,
) -> Result<(), DiskOutputError> {
    let mut end = records.len();
    for position in (0..records.len()).rev() {
        let Some((offset, len, expected)) = records[position].value.hashed_range() else {
            continue;
        };
        if hash_range(segs, offset, len).await? == Some(expected) {
            break;
        }
        end = position;
    }
    records.truncate(end);
    Ok(())
}

async fn truncate(file: &File, len: u64, name: &str) -> Result<(), DiskOutputError> {
    let before = file.metadata().await?.len();
    if before > len {
        warn!(
            bytes = before - len,
            file = name,
            "disk: dropping a torn tail"
        );
    }
    file.set_len(len).await?;
    Ok(())
}

/// Copy a pending hole's media again and return its rebased records. `None` when
/// the run pair cannot supply them any more.
async fn redo_hole(
    dir: &Path,
    run: &RunRecord,
    segs: &mut File,
    mut init_counter: u64,
) -> Result<Option<Vec<u8>>, DiskOutputError> {
    let paths = run_paths(dir, run.run);
    let (Some(source), Some(source_index)) = (
        open_existing(&paths.segs).await?,
        open_existing(&paths.index).await?,
    ) else {
        return Ok(None);
    };
    let len = usize::try_from(run.record_len).unwrap_or(usize::MAX);
    let records = match read_exact_at(&source_index, run.source_index_offset, len).await {
        Ok(records) => records,
        Err(error) if error.kind() == ErrorKind::UnexpectedEof => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let delta = run
        .dst_segs_offset
        .wrapping_sub(run.source_segs_offset)
        .cast_signed();
    let Some((rebased, _)) = rebase_records(&records, delta, &mut init_counter) else {
        return Ok(None);
    };
    match copy_between(
        &source,
        run.source_segs_offset,
        segs,
        run.dst_segs_offset,
        run.segs_len,
    )
    .await
    {
        Ok(()) => Ok(Some(rebased)),
        Err(DiskOutputError::Io(error)) if error.kind() == ErrorKind::UnexpectedEof => Ok(None),
        Err(error) => Err(error),
    }
}

/// A torn init must not be played as garbage. There are few, so check them all.
async fn verify_init(segs: &File, record: &Record) -> Result<(), DiskOutputError> {
    if let Record::Init(init) = record
        && hash_range(segs, init.byte_offset, init.byte_length).await? != Some(init.hash)
    {
        return Err(DiskOutputError::Record(format!(
            "init {} failed verification",
            init.counter
        )));
    }
    Ok(())
}

/// The hash of a byte range, or `None` when the file ends inside it. Any other
/// read error is the disk's, and says nothing about the recording.
async fn hash_range(file: &File, offset: u64, len: u32) -> Result<Option<u128>, DiskOutputError> {
    let len = usize::try_from(len).unwrap_or(usize::MAX);
    match read_exact_at(file, offset, len).await {
        Ok(bytes) => Ok(Some(xxh3_128(&bytes))),
        Err(error) if error.kind() == ErrorKind::UnexpectedEof => Ok(None),
        Err(error) => Err(error.into()),
    }
}

/// Open a file for repair; `None` when it does not exist.
async fn open_existing(path: &Path) -> Result<Option<File>, DiskOutputError> {
    match OpenOptions::new().read(true).write(true).open(path).await {
        Ok(file) => Ok(Some(file)),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

async fn read_all(file: &File) -> Result<Vec<u8>, DiskOutputError> {
    let (result, bytes) = file.read_to_end_at(Vec::new(), 0).await.into();
    result?;
    Ok(bytes)
}

/// Rename an index this version cannot read, and its media, out of the way, so
/// one bad pair costs neither the recording nor the bytes. Returns the suffix.
pub(super) async fn set_aside(dir: &Path) -> Result<String, DiskOutputError> {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_millis());
    let suffix = format!("bad-{now}");
    for name in ["segs", "index"] {
        compio::fs::rename(dir.join(name), dir.join(format!("{name}.{suffix}"))).await?;
    }
    Ok(suffix)
}

/// The numbers of the `live.NNN` files in `dir`.
pub(super) fn run_numbers(dir: &Path) -> BTreeSet<u32> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return BTreeSet::new();
    };
    entries
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name();
            let rest = name.to_str()?.strip_prefix("live.")?;
            rest.strip_suffix(".segs")
                .or_else(|| rest.strip_suffix(".index"))?
                .parse()
                .ok()
        })
        .collect()
}

pub(super) fn scan_run_number(dir: &Path) -> u32 {
    run_numbers(dir)
        .last()
        .map_or(0, |last| last.saturating_add(1))
}

/// The runs that ended without a hole: the daemon stopped before the DVR reached
/// them, or before they were promoted. In broadcast order.
pub(super) async fn recover_runs(
    dir: &Path,
    broadcast_id: u64,
    canonical: Option<&Snapshot>,
) -> Vec<RunData> {
    let placed: BTreeSet<u32> = canonical
        .into_iter()
        .flat_map(|snapshot| &snapshot.records)
        .filter_map(|parsed| match &parsed.value {
            Record::Run(run) => Some(run.run),
            _ => None,
        })
        .collect();
    let mut runs = Vec::new();
    for number in run_numbers(dir).difference(&placed) {
        let paths = run_paths(dir, *number);
        match read_run(paths.clone(), *number, broadcast_id).await {
            Ok(Some(run)) => {
                info!(run = number, "disk: recovered a live run");
                runs.push(run);
            }
            Ok(None) => paths.remove().await,
            Err(error) => warn!(run = number, %error, "disk: leaving an unreadable run"),
        }
    }
    runs.sort_by_key(|run| run.records.first().map(|meta| meta.value.elapsed_ms));
    runs
}

/// `None` when the run holds no media.
async fn read_run(
    paths: RunPaths,
    number: u32,
    broadcast_id: u64,
) -> Result<Option<RunData>, DiskOutputError> {
    let (Some(segs), Some(index)) = (
        open_existing(&paths.segs).await?,
        open_existing(&paths.index).await?,
    ) else {
        return Ok(None);
    };
    let bytes = read_all(&index).await?;
    if bytes.is_empty() {
        return Ok(None);
    }
    if parse_header(&bytes)? != broadcast_id {
        return Err(DiskOutputError::InvalidHeader);
    }
    let mut records = parse_records(&bytes, HEADER_LEN);
    drop_torn_tail(&segs, &mut records).await?;
    let run = RunData::from_records(number, paths, &records);
    Ok(run.has_media().then_some(run))
}

/// Create (or truncate) a `segs`+`index` pair and write the index header, which
/// has to survive a power loss for the pair to be resumable.
pub(super) async fn create_pair(
    paths: &RunPaths,
    broadcast_id: u64,
) -> Result<Pair, DiskOutputError> {
    let mut options = OpenOptions::new();
    options.read(true).write(true).create(true).truncate(true);
    let segs = options.open(&paths.segs).await?;
    let mut index = options.open(&paths.index).await?;
    index.write_all_at(encode_header(broadcast_id), 0).await.0?;
    index.sync_all().await?;
    Ok(Pair {
        segs,
        index,
        segs_end: 0,
        index_end: HEADER_LEN as u64,
        init_counter: 0,
        active_init: None,
    })
}

pub(super) fn canonical_paths(dir: &Path) -> RunPaths {
    RunPaths {
        segs: dir.join("segs"),
        index: dir.join("index"),
    }
}

pub(super) async fn open_canonical(
    dir: &Path,
    snapshot: &Snapshot,
) -> Result<Pair, DiskOutputError> {
    let paths = canonical_paths(dir);
    let mut options = OpenOptions::new();
    options.read(true).write(true);
    Ok(Pair {
        segs: options.open(&paths.segs).await?,
        index: options.open(&paths.index).await?,
        segs_end: snapshot.segs_end,
        index_end: snapshot.index_end,
        init_counter: snapshot.init_counter,
        active_init: snapshot.active_init,
    })
}

/// Turn a promoted recording into an ordinary run, now that there is a DVR to
/// fill what surrounds it.
pub(super) async fn rename_canonical_to_run(
    dir: &Path,
    number: u32,
    snapshot: &Snapshot,
) -> Result<RunData, DiskOutputError> {
    let from = canonical_paths(dir);
    let to = run_paths(dir, number);
    compio::fs::rename(&from.segs, &to.segs).await?;
    compio::fs::rename(&from.index, &to.index).await?;
    Ok(RunData::from_records(number, to, &snapshot.records))
}

impl RunData {
    fn from_records(number: u32, paths: RunPaths, parsed: &[ParsedRecord]) -> Self {
        let mut run = Self::new(number, paths);
        for parsed in parsed {
            match &parsed.value {
                Record::Segment(segment) => run.records.push(RunRecordMeta {
                    value: segment.clone(),
                    offset: parsed.offset,
                    len: parsed.len,
                }),
                Record::Init(init) => run.inits.push(init.clone()),
                Record::Discontinuity | Record::Run(_) => {}
            }
        }
        run
    }
}

pub(super) fn run_paths(dir: &Path, number: u32) -> RunPaths {
    RunPaths {
        segs: dir.join(format!("live.{number:03}.segs")),
        index: dir.join(format!("live.{number:03}.index")),
    }
}

impl RunPaths {
    pub(super) async fn remove(&self) {
        let paths: [&PathBuf; 2] = [&self.segs, &self.index];
        for path in paths {
            let _ = compio::fs::remove_file(path).await;
        }
    }
}
