//! The clock the two sources are compared in, and the hole arithmetic.

use super::index::Located;
use super::index::SegmentRecord;
use super::index::add_signed;
use crate::media::BroadcastMs;
use crate::media::WallMs;
use crate::media::dvr::DvrChunk;
use crate::media::dvr::DvrTimeline;

/// How far two playlists' clocks may disagree about the same instant. Each side
/// rounds its own times to milliseconds; anything well under a segment's length
/// is the same edge.
pub(super) const SEAM_MS: u64 = 100;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Clock {
    Pdt,
    Elapsed,
}

/// Where a resumed recording continues: an absolute time and, when the index
/// said which clock it is in, that clock. They are one value because applying
/// half a resume cursor is meaningless.
#[derive(Clone, Copy, Debug)]
pub(super) struct Resume {
    pub(super) at: u64,
    pub(super) clock: Option<Clock>,
}

/// A source's time in the selected clock. Without a program date time of its own
/// the elapsed time is moved onto that clock by the source's origin.
fn time_in(clock: Clock, pdt: Option<u64>, elapsed: u64, origin: Option<i64>) -> u64 {
    match clock {
        Clock::Pdt => pdt
            .or_else(|| origin.map(|origin| add_signed(elapsed, origin)))
            .unwrap_or(elapsed),
        Clock::Elapsed => elapsed,
    }
}

/// The `time` of a live record in the selected clock.
pub(super) fn record_time(record: &SegmentRecord, clock: Clock, live_origin: Option<i64>) -> u64 {
    time_in(clock, record.pdt(), record.elapsed_ms.into(), live_origin)
}

/// Whether media at `(pdt, elapsed)` starts before `last` ends, i.e. it is a
/// replay of what `last` closed.
pub(super) fn is_recorded(last: &SegmentRecord, pdt: Option<u64>, elapsed: u64) -> bool {
    let (end, start) = match (last.pdt(), pdt) {
        (Some(last), Some(pdt)) => (last, pdt),
        _ => (last.elapsed_ms.into(), elapsed),
    };
    start.saturating_add(SEAM_MS) < end.saturating_add(record_duration(last))
}

pub(super) fn record_duration(record: &SegmentRecord) -> u64 {
    u64::from(record.duration_ms)
}

pub(super) fn origin_of(pdt: Option<WallMs>, elapsed: BroadcastMs) -> Option<i64> {
    Some(pdt?.as_i64() - i64::try_from(elapsed.get()).ok()?)
}

/// Where the DVR resumes after a run that ends at `time`: the start of the chunk
/// that contains it, so that chunk is written whole. A run that outlasts a
/// finished DVR has no such chunk, and its hole reaches the run's own end.
pub(super) fn hole_end(
    timeline: &DvrTimeline,
    time: u64,
    clock: Clock,
    dvr_origin: Option<i64>,
) -> Option<u64> {
    let chunk_time = |chunk: &DvrChunk| chunk_time_of(chunk, clock, dvr_origin);
    if timeline.ended
        && timeline_end(timeline, clock, dvr_origin)
            .is_some_and(|end| time > end.saturating_add(SEAM_MS))
    {
        return Some(time);
    }
    let index = timeline
        .segments
        .partition_point(|chunk| chunk_time(chunk) <= time);
    timeline
        .segments
        .get(index.saturating_sub(1))
        .map(chunk_time)
}

/// End of the newest chunk in the selected clock.
pub(super) fn timeline_end(
    timeline: &DvrTimeline,
    clock: Clock,
    dvr_origin: Option<i64>,
) -> Option<u64> {
    let last = timeline.segments.last()?;
    Some(chunk_time_of(last, clock, dvr_origin).saturating_add(last.meta.duration_ms))
}

pub(super) fn chunk_time_of(chunk: &DvrChunk, clock: Clock, dvr_origin: Option<i64>) -> u64 {
    time_in(
        clock,
        chunk.meta.pdt_ms.map(WallMs::get),
        chunk.meta.start_ms.get(),
        dvr_origin,
    )
}

#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct HolePlan {
    /// Byte offset of the first kept record inside the run's `segs`.
    pub(super) source_segs_offset: u64,
    /// Bytes in the run's uncovered middle.
    pub(super) segs_len: u64,
    /// Index offset of the first kept record inside the run's `index`.
    pub(super) source_index_offset: u64,
    /// Bytes reserved for the rebased records.
    pub(super) record_len: u64,
}

/// Pick the run records that the DVR's whole-chunk edges do not already cover.
/// Trimming is by the selected clock (PDT whenever both sides have it).
pub(super) fn plan_hole(
    records: &[RunRecordMeta],
    hole_start: u64,
    hole_end: u64,
    clock: Clock,
    live_origin: Option<i64>,
) -> HolePlan {
    let kept = |meta: &RunRecordMeta| {
        let time = record_time(&meta.value, clock, live_origin);
        let end = time.saturating_add(record_duration(&meta.value));
        time.saturating_add(SEAM_MS) >= hole_start && end <= hole_end.saturating_add(SEAM_MS)
    };
    if hole_end <= hole_start {
        return HolePlan::default();
    }
    let (Some(first), Some(last)) = (
        records.iter().find(|meta| kept(meta)),
        records.iter().rfind(|meta| kept(meta)),
    ) else {
        return HolePlan::default();
    };
    span(first, last)
}

/// The range from `first` to `last`. It is not the sum of the records: a promoted
/// file that became a run can carry an init between two segments, and the copy
/// moves the whole range.
pub(super) fn span(first: &RunRecordMeta, last: &RunRecordMeta) -> HolePlan {
    HolePlan {
        source_segs_offset: first.value.byte_offset,
        segs_len: last.value.byte_end() - first.value.byte_offset,
        source_index_offset: first.offset,
        record_len: last.offset + last.len - first.offset,
    }
}

/// A live record plus where it sits in the run's pair.
pub(super) type RunRecordMeta = Located<SegmentRecord>;

/// A `#EXT-X-DISCONTINUITY` from the live playlist, not yet placed in the
/// canonical. Both clocks are kept so it can be ordered against a DVR chunk or a
/// live record whichever clock the recording settled on.
#[derive(Clone, Copy, Debug)]
pub(super) struct DiscontinuityMark {
    pub(super) pdt_ms: Option<u64>,
    pub(super) elapsed_ms: u64,
}

impl DiscontinuityMark {
    pub(super) fn time(self, clock: Clock, live_origin: Option<i64>) -> u64 {
        time_in(clock, self.pdt_ms, self.elapsed_ms, live_origin)
    }
}
