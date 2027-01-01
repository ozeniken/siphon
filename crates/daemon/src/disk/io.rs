//! Writers, copies and the `EXT-X-MAP` fetch.

use std::rc::Rc;

use compio::BufResult;
use compio::buf::IntoInner;
use compio::buf::IoBuf;
use compio::fs::File;
use compio::fs::OpenOptions;
use compio::io::AsyncReadAtExt;
use compio::io::AsyncWriteAtExt;
use compio::runtime::JoinHandle;
use kanal::AsyncSender;
use tracing::debug;
use tracing::debug_span;
use tracing::warn;
use xxhash_rust::xxh3::Xxh3;
use xxhash_rust::xxh3::xxh3_128;

use super::COPY_BLOCK;
use super::CopyJob;
use super::DiskOutputError;
use super::Event;
use super::MAX_INIT_BYTES;
use super::Pair;
use super::RunData;
use super::block_take;
use super::index::InitRecord;
use super::index::Record;
use super::index::SOURCE_LIVE;
use super::index::SegmentRecord;
use super::index::rebase_records;
use super::plan::Clock;
use super::plan::DiscontinuityMark;
use super::plan::HolePlan;
use crate::constants::DVR_SLOTS_MAX;
use crate::downloader::FetchOutcome;
use crate::downloader::FetchRequest;
use crate::http::Client;
use crate::media::dvr::DvrChunk;
use crate::metrics::DiskMetrics;
use crate::playlist::InitMap;
use crate::scheduler::LiveSegment;
use crate::spool::ArenaSet;
use crate::spool::ConsumerWake;
use crate::spool::Reader;
use crate::spool::Spool;
use crate::spool::WakeSet;

/// The smallest possible media fragment: a `moof` box header plus the `mdat`
/// header is 24 bytes (a TS packet is 188). Twitch closes a live playlist with a
/// `#EXTINF:1.000` entry whose body is a single 8-byte `skip` box carrying no
/// media at all, and it counts that second in its own `TOTAL-SECS` - the DVR does
/// not. Writing it would put a second in the index that no source can fill.
const MIN_FRAGMENT_BYTES: u64 = 24;

/// Append one live segment's bytes and its `Segment` record.
/// Returns `None` when the segment is a failed download or an empty placeholder;
/// the next timestamp gap then closes the run and the DVR fills the span.
pub(super) async fn append_live_segment(
    pair: &mut Pair,
    segment: LiveSegment,
    wake: &ConsumerWake,
    metrics: &DiskMetrics,
) -> Result<Option<SegmentRecord>, DiskOutputError> {
    let mut hasher = Xxh3::new();
    let Some(mut reader) = segment.data.open() else {
        return Ok(None);
    };
    let mut written = 0u64;
    while let Some(view) = reader.next_view(wake).await {
        let len = view.as_init().len() as u64;
        hasher.update(view.as_init());
        pair.segs
            .write_all_at(view, pair.segs_end + written)
            .await
            .0?;
        written += len;
    }
    if reader.is_failed() || written < MIN_FRAGMENT_BYTES {
        // The bytes were written past `segs_end` and are simply not indexed, so
        // the next segment overwrites them.
        debug!(
            bytes = written,
            failed = reader.is_failed(),
            "disk: segment carries no complete media, skipping"
        );
        return Ok(None);
    }
    let record = SegmentRecord::new(
        SOURCE_LIVE,
        &segment.meta,
        pair.segs_end,
        u32::try_from(written).unwrap_or(u32::MAX),
        hasher.digest128(),
    );
    pair.write_record(&Record::Segment(record.clone())).await?;
    pair.segs_end += written;
    metrics.note_written(&segment.meta, written);
    Ok(Some(record))
}

impl Pair {
    /// Append one record to the index. `segs` is the caller's: a record's bytes
    /// go in first.
    pub(super) async fn write_record(&mut self, record: &Record) -> Result<(), DiskOutputError> {
        let mut buffer = Vec::with_capacity(record.encoded_len() as usize);
        record.encode(&mut buffer);
        self.index.write_all_at(buffer, self.index_end).await.0?;
        self.index_end += u64::from(record.encoded_len());
        Ok(())
    }

    /// Write an init unless the same map is already active; returns its record if
    /// so. It is durable, bytes first, before any media that depends on it.
    pub(super) async fn write_init(
        &mut self,
        source: u8,
        bytes: Vec<u8>,
    ) -> Result<Option<InitRecord>, DiskOutputError> {
        let init = InitRecord {
            source,
            counter: self.init_counter,
            byte_offset: self.segs_end,
            byte_length: u32::try_from(bytes.len()).unwrap_or(u32::MAX),
            hash: xxh3_128(&bytes),
        };
        if self.active_init == Some(init.hash) {
            return Ok(None);
        }
        self.segs.write_all_at(bytes, init.byte_offset).await.0?;
        self.segs.sync_data().await?;
        self.write_record(&Record::Init(init.clone())).await?;
        self.index.sync_data().await?;
        self.segs_end += u64::from(init.byte_length);
        self.init_counter += 1;
        self.active_init = Some(init.hash);
        Ok(Some(init))
    }

    pub(super) async fn sync(&self) -> Result<(), DiskOutputError> {
        self.segs.sync_all().await?;
        self.index.sync_all().await?;
        Ok(())
    }
}

/// The whole of a live `EXT-X-MAP`, or `None` when its download failed or it is
/// not a plausible init. The scheduler fetches a failed one again.
pub(super) async fn read_init(reader: &mut Reader, wake: &ConsumerWake) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    while let Some(view) = reader.next_view(wake).await {
        let bytes = view.as_init();
        if out.len().saturating_add(bytes.len()) > MAX_INIT_BYTES {
            warn!("disk: ignoring an init segment that is too large");
            return None;
        }
        out.extend_from_slice(bytes);
    }
    if reader.is_failed() || out.is_empty() {
        warn!("disk: the live init segment did not arrive");
        return None;
    }
    Some(out)
}

/// The rebased records of a run's index range, for a place in `pair` where their
/// media starts at its current end; `pair`'s init state moves past them.
pub(super) async fn rebase_run_records(
    pair: &mut Pair,
    run: &RunData,
    plan: &HolePlan,
) -> Result<Vec<u8>, DiskOutputError> {
    let index = OpenOptions::new().read(true).open(&run.paths.index).await?;
    let len = usize::try_from(plan.record_len).unwrap_or(usize::MAX);
    let bytes = read_exact_at(&index, plan.source_index_offset, len).await?;
    let delta = pair
        .segs_end
        .wrapping_sub(plan.source_segs_offset)
        .cast_signed();
    let (rebased, active_init) = rebase_records(&bytes, delta, &mut pair.init_counter)
        .ok_or_else(|| DiskOutputError::Record(format!("run {} is unreadable", run.number)))?;
    pair.active_init = active_init.or(pair.active_init);
    Ok(rebased)
}

/// Read and verify the map in effect at `byte_offset` of a run's own `segs`.
pub(super) async fn read_run_init(
    run: &RunData,
    byte_offset: u64,
) -> Result<Option<Vec<u8>>, DiskOutputError> {
    let Some(init) = run
        .inits
        .iter()
        .rfind(|init| init.byte_offset < byte_offset)
    else {
        return Ok(None);
    };
    let file = OpenOptions::new().read(true).open(&run.paths.segs).await?;
    let bytes = read_exact_at(
        &file,
        init.byte_offset,
        usize::try_from(init.byte_length).unwrap_or(usize::MAX),
    )
    .await?;
    if xxh3_128(&bytes) != init.hash {
        return Err(DiskOutputError::Record(format!(
            "run {} init failed verification",
            run.number
        )));
    }
    Ok(Some(bytes))
}

fn map_error(message: impl Into<String>) -> DiskOutputError {
    DiskOutputError::Io(std::io::Error::other(message.into()))
}

pub async fn fetch_map(client: &Client, map: &InitMap) -> Result<Vec<u8>, DiskOutputError> {
    let range = map.byterange.map(|(offset, length)| {
        format!(
            "bytes={offset}-{}",
            offset.saturating_add(length).saturating_sub(1)
        )
    });
    let mut response = if let Some(range) = range.as_deref() {
        client.get_with(&map.uri, &[("Range", range)]).await?
    } else {
        client.get(&map.uri).await?
    };
    if !response.status.is_success() {
        return Err(map_error(format!("map fetch returned {}", response.status)));
    }
    let partial = response.status.as_u16() == 206;
    let body = response.body.read_to_end(MAX_INIT_BYTES).await?;
    match map.byterange {
        None => Ok(body),
        // A 206 already contains exactly the requested range.
        Some((_, length)) if partial => {
            if u64::try_from(body.len()).unwrap_or(u64::MAX) != length {
                return Err(map_error("map byte range returned the wrong length"));
            }
            Ok(body)
        }
        // A server that ignored Range returned the whole object.
        Some((offset, length)) => {
            let start =
                usize::try_from(offset).map_err(|_| map_error("map range offset is too large"))?;
            let length =
                usize::try_from(length).map_err(|_| map_error("map range length is too large"))?;
            let end = start
                .checked_add(length)
                .ok_or_else(|| map_error("map range overflows"))?;
            body.get(start..end)
                .map(<[u8]>::to_vec)
                .ok_or_else(|| map_error("map byte range is outside the object"))
        }
    }
}

/// Write a `Discontinuity` record for every mark the archive has reached.
/// The record's position in the index is the information: everything before it
/// belongs to the old timestamp domain.
pub(super) async fn write_discontinuities(
    canonical: &mut Pair,
    marks: &mut Vec<DiscontinuityMark>,
    upto: u64,
    clock: Clock,
    live_origin: Option<i64>,
) -> Result<(), DiskOutputError> {
    let reached = marks
        .iter()
        .take_while(|mark| mark.time(clock, live_origin) <= upto)
        .count();
    for _ in marks.drain(..reached) {
        canonical.write_record(&Record::Discontinuity).await?;
    }
    Ok(())
}

/// Read exactly `len` bytes at `offset`.
pub(super) async fn read_exact_at(
    file: &File,
    offset: u64,
    len: usize,
) -> std::io::Result<Vec<u8>> {
    let result = file.read_exact_at(vec![0u8; len], offset).await;
    result.0.map(|()| result.1)
}

/// Copy `len` bytes from one open file into a hole in another. On Linux this
/// runs through a kernel pipe, so the bytes never enter userspace and nothing
/// is allocated per block; a filesystem that refuses splice, and every other
/// platform, copies fixed-size blocks instead.
#[cfg(target_os = "linux")]
pub(super) async fn copy_between(
    source: &File,
    source_offset: u64,
    destination: &mut File,
    destination_offset: u64,
    len: u64,
) -> Result<(), DiskOutputError> {
    let mut done = 0u64;
    match splice_between(
        source,
        source_offset,
        destination,
        destination_offset,
        len,
        &mut done,
    )
    .await
    {
        Ok(()) => Ok(()),
        Err(error) if splice_unavailable(&error) => {
            debug!(%error, done, "disk: splice unavailable, copying in blocks");
            read_write_between(
                source,
                source_offset + done,
                destination,
                destination_offset + done,
                len - done,
            )
            .await
        }
        Err(error) => Err(error.into()),
    }
}

#[cfg(not(target_os = "linux"))]
pub(super) async fn copy_between(
    source: &File,
    source_offset: u64,
    destination: &mut File,
    destination_offset: u64,
    len: u64,
) -> Result<(), DiskOutputError> {
    read_write_between(source, source_offset, destination, destination_offset, len).await
}

/// Copy in fixed-size blocks through one buffer that is allocated once and
/// reused, and never zeroed: the read fills a slice of it and hands the length
/// back. Windows copies every hole this way; on Linux it is the fallback for a
/// filesystem without splice.
pub(super) async fn read_write_between(
    source: &File,
    source_offset: u64,
    destination: &mut File,
    destination_offset: u64,
    len: u64,
) -> Result<(), DiskOutputError> {
    let mut buffer = Vec::with_capacity(COPY_BLOCK);
    let mut position = 0u64;
    while position < len {
        let take = block_take(len - position);
        // The slice, not the buffer's capacity, is what the read fills, so the
        // last block can be a partial one.
        let BufResult(result, slice) = source
            .read_exact_at(buffer.slice(..take), source_offset + position)
            .await;
        result?;
        let BufResult(result, written) = destination
            .write_all_at(slice.into_inner(), destination_offset + position)
            .await;
        result?;
        buffer = written;
        buffer.clear();
        position += take as u64;
    }
    Ok(())
}

/// Bytes moved per pipe fill, and the pipe's size. One mebibyte is the largest
/// an unprivileged process may request (`/proc/sys/fs/pipe-max-size` defaults
/// to it, and asking for more fails with `EPERM`); a bigger copy would need a
/// ring of pipes with several chunks in flight, which a sequential file copy
/// does not need — 256 KiB already reached the knee of the loop.
#[cfg(target_os = "linux")]
const SPLICE_PIPE_BYTES: usize = 1024 * 1024;

/// Splice through a pipe: the same mechanism `copy_file_range` falls back to
/// when it cannot clone the range, owned here so it stays async. `done` is the
/// bytes fully copied, so the caller can resume with the block loop if the
/// filesystem turns out not to support splice.
#[cfg(target_os = "linux")]
async fn splice_between(
    source: &File,
    source_offset: u64,
    destination: &File,
    destination_offset: u64,
    len: u64,
    done: &mut u64,
) -> std::io::Result<()> {
    let (rx, tx) = compio::fs::pipe::anonymous().await?;
    if let Err(error) = rustix::pipe::fcntl_setpipe_size(&tx, SPLICE_PIPE_BYTES) {
        debug!(%error, "disk: pipe resize rejected, using the default size");
    }
    while *done < len {
        let want = usize::try_from((len - *done).min(SPLICE_PIPE_BYTES as u64))
            .unwrap_or(SPLICE_PIPE_BYTES);
        let position = *done;
        let filled = compio::fs::pipe::splice(source, &tx, want)
            .offset_in(offset_i64(source_offset + position)?)
            .await?;
        if filled == 0 {
            return Err(std::io::Error::from(std::io::ErrorKind::UnexpectedEof));
        }
        let mut written = 0usize;
        while written < filled {
            let at = destination_offset + position + u64::try_from(written).unwrap_or(u64::MAX);
            let moved = compio::fs::pipe::splice(&rx, destination, filled - written)
                .offset_out(offset_i64(at)?)
                .await?;
            if moved == 0 {
                return Err(std::io::Error::from(std::io::ErrorKind::WriteZero));
            }
            written += moved;
        }
        *done += u64::try_from(filled).unwrap_or(u64::MAX);
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn offset_i64(offset: u64) -> std::io::Result<i64> {
    i64::try_from(offset).map_err(|_| std::io::Error::other("copy offset exceeds i64"))
}

/// A filesystem without `splice_read`/`splice_write` refuses with `EINVAL`;
/// that is the only refusal worth retrying as a block copy.
#[cfg(target_os = "linux")]
fn splice_unavailable(error: &std::io::Error) -> bool {
    error.kind() == std::io::ErrorKind::Unsupported
        || error.raw_os_error() == Some(rustix::io::Errno::INVAL.raw_os_error())
}

/// Start the copy of one run's middle into its reserved hole. The destination
/// handle is a clone of the canonical `segs`; the copy writes only inside the
/// hole, while the DVR appends past it. Dropping the task cancels the copy.
pub(super) fn spawn_copy(
    job: &CopyJob,
    mut destination: File,
    events: AsyncSender<Event>,
) -> JoinHandle<()> {
    let run = job.run;
    let source = job.paths.segs.clone();
    let (source_offset, offset, len) = (job.source_segs, job.dst_segs, job.segs_len);
    compio::runtime::spawn(async move {
        let copied = async {
            let source = OpenOptions::new().read(true).open(&source).await?;
            copy_between(&source, source_offset, &mut destination, offset, len).await
        }
        .await;
        let error = copied.err().map(|error| error.to_string());
        let _ = events.send(Event::CopyDone { run, error }).await;
    })
}

pub(super) fn spawn_fetch(
    chunk: DvrChunk,
    arena: Rc<ArenaSet>,
    wakes: Rc<WakeSet>,
    downloaders: AsyncSender<FetchRequest>,
    events: AsyncSender<Event>,
) {
    compio::runtime::spawn(async move {
        let (writer, mut reader) = match Spool::open_with_cap(&arena, &wakes, DVR_SLOTS_MAX) {
            Ok(pair) => pair,
            Err(error) => {
                warn!(%error, "disk: DVR spool allocation failed");
                let _ = events.send(Event::ChunkDone(FetchOutcome::Failed)).await;
                return;
            }
        };
        let (done_tx, done_rx) = kanal::bounded(1);
        let span = debug_span!("dvr chunk", sequence = chunk.meta.sequence);
        let send = downloaders
            .send(FetchRequest {
                url: chunk.url.into(),
                map: chunk.map,
                writer,
                span,
                done: Some(done_tx),
            })
            .await;
        if send.is_err() {
            let _ = events.send(Event::ChunkDone(FetchOutcome::Failed)).await;
            return;
        }

        let wake = ConsumerWake::new();
        wakes.register(&wake);
        while let Some(view) = reader.next_view(&wake).await {
            if events.send(Event::ChunkPart(view)).await.is_err() {
                return;
            }
        }
        // The downloader sends `done` before it drops the writer, so waiting
        // for it is not optional -- but it must not be a blocking `recv()`, which
        // parks the only reactor thread the downloader needs to make progress.
        let outcome = done_rx
            .to_async()
            .recv()
            .await
            .unwrap_or(FetchOutcome::Failed);
        let _ = events.send(Event::ChunkDone(outcome)).await;
    })
    .detach();
}
