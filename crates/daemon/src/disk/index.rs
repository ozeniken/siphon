//! Index v4: the on-disk record format. `index.hexpat` mirrors it.

use super::DiskOutputError;

pub(super) const INDEX_MAGIC: [u8; 8] = *b"OZENIKEN";
pub(super) const INDEX_VERSION: u32 = 4;
pub(super) const HEADER_LEN: usize = 8 + 4 + 8;

pub(super) const TAG_SEGMENT: u8 = 0;
pub(super) const TAG_INIT: u8 = 1;
pub(super) const TAG_DISCONTINUITY: u8 = 2;
pub(super) const TAG_RUN: u8 = 3;

pub(super) const SEGMENT_BODY: u32 = 1 + 8 + 4 + 8 + 4 + 8 + 4 + 16 + 1;
pub(super) const INIT_BODY: u32 = 1 + 8 + 8 + 4 + 16;
pub(super) const DISCONTINUITY_BODY: u32 = 2 + 2 + 2 + 2;
pub(super) const RUN_BODY: u32 = 4 + 8 + 8 + 8 + 8 + 4 + 1;

/// Offset of the `complete` byte inside a serialized `Run` record.
pub(super) const RUN_COMPLETE_OFFSET: u64 = 1 + 4 + 8 + 8 + 8 + 8 + 4;

pub(super) const SOURCE_LIVE: u8 = 0;
pub(super) const SOURCE_DVR: u8 = 1;

/// Sanity cap for a `Run` marker's reserved record area. A torn marker cannot
/// make the resume path reserve an unbounded index range.
pub(super) const MAX_RUN_RECORDS: usize = 64 * 1024 * 1024;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct SegmentRecord {
    pub(super) source: u8,
    pub(super) sequence: u64,
    pub(super) elapsed_ms: u32,
    pub(super) pdt_ms: u64,
    pub(super) duration_ms: u32,
    pub(super) byte_offset: u64,
    pub(super) byte_length: u32,
    pub(super) hash: u128,
    pub(super) flags: u8,
}

impl SegmentRecord {
    /// Project one playlist segment into its index record.
    pub(super) fn new(
        source: u8,
        meta: &crate::media::SegmentMeta,
        byte_offset: u64,
        byte_length: u32,
        hash: u128,
    ) -> Self {
        Self {
            source,
            sequence: meta.sequence,
            elapsed_ms: ms_u32(meta.start_ms.get()),
            pdt_ms: meta.pdt_ms.map_or(0, crate::media::WallMs::get),
            duration_ms: ms_u32(meta.duration_ms),
            byte_offset,
            byte_length,
            hash,
            flags: 0,
        }
    }

    /// The offset after the record's last media byte.
    pub(super) fn byte_end(&self) -> u64 {
        self.byte_offset.saturating_add(u64::from(self.byte_length))
    }

    /// The program date time, if the playlist published one. Zero is the
    /// record's "absent" encoding; everything above the format sees an Option.
    pub(super) const fn pdt(&self) -> Option<u64> {
        if self.pdt_ms == 0 {
            None
        } else {
            Some(self.pdt_ms)
        }
    }
}

/// A millisecond count narrowed to a record's `u32` field, saturating.
pub(super) fn ms_u32(value: u64) -> u32 {
    u32::try_from(value).unwrap_or(u32::MAX)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct InitRecord {
    pub(super) source: u8,
    pub(super) counter: u64,
    pub(super) byte_offset: u64,
    pub(super) byte_length: u32,
    pub(super) hash: u128,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct RunRecord {
    pub(super) run: u32,
    pub(super) dst_segs_offset: u64,
    pub(super) segs_len: u64,
    pub(super) source_segs_offset: u64,
    pub(super) source_index_offset: u64,
    pub(super) record_len: u32,
    /// 0 while the copy is pending, 1 when it is done (or was abandoned).
    pub(super) complete: u8,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Record {
    Segment(SegmentRecord),
    Init(InitRecord),
    /// Its position is the information. The geometry the format reserves is
    /// written as zeros and skipped.
    Discontinuity,
    Run(RunRecord),
}

impl Record {
    pub(super) const fn tag(&self) -> u8 {
        match self {
            Self::Segment(_) => TAG_SEGMENT,
            Self::Init(_) => TAG_INIT,
            Self::Discontinuity => TAG_DISCONTINUITY,
            Self::Run(_) => TAG_RUN,
        }
    }

    pub(super) const fn encoded_len(&self) -> u32 {
        match self {
            Self::Segment(_) => 1 + SEGMENT_BODY,
            Self::Init(_) => 1 + INIT_BODY,
            Self::Discontinuity => 1 + DISCONTINUITY_BODY,
            Self::Run(_) => 1 + RUN_BODY,
        }
    }

    /// Bytes the record occupies in the index, including a `Run`'s reserved
    /// record area.
    pub(super) fn span(&self) -> u64 {
        match self {
            Self::Run(run) => u64::from(1 + RUN_BODY) + u64::from(run.record_len),
            other => u64::from(other.encoded_len()),
        }
    }

    pub(super) fn encode(&self, out: &mut Vec<u8>) {
        out.push(self.tag());
        match self {
            Self::Segment(segment) => {
                out.push(segment.source);
                out.extend_from_slice(&segment.sequence.to_le_bytes());
                out.extend_from_slice(&segment.elapsed_ms.to_le_bytes());
                out.extend_from_slice(&segment.pdt_ms.to_le_bytes());
                out.extend_from_slice(&segment.duration_ms.to_le_bytes());
                out.extend_from_slice(&segment.byte_offset.to_le_bytes());
                out.extend_from_slice(&segment.byte_length.to_le_bytes());
                out.extend_from_slice(&segment.hash.to_le_bytes());
                out.push(segment.flags);
            }
            Self::Init(init) => {
                out.push(init.source);
                out.extend_from_slice(&init.counter.to_le_bytes());
                out.extend_from_slice(&init.byte_offset.to_le_bytes());
                out.extend_from_slice(&init.byte_length.to_le_bytes());
                out.extend_from_slice(&init.hash.to_le_bytes());
            }
            Self::Discontinuity => out.extend_from_slice(&[0; DISCONTINUITY_BODY as usize]),
            Self::Run(run) => {
                out.extend_from_slice(&run.run.to_le_bytes());
                out.extend_from_slice(&run.dst_segs_offset.to_le_bytes());
                out.extend_from_slice(&run.segs_len.to_le_bytes());
                out.extend_from_slice(&run.source_segs_offset.to_le_bytes());
                out.extend_from_slice(&run.source_index_offset.to_le_bytes());
                out.extend_from_slice(&run.record_len.to_le_bytes());
                out.push(run.complete);
            }
        }
    }

    /// Decode the body of a `tag` record. `None` when the tag is unknown or the
    /// body is short.
    pub(super) fn decode(tag: u8, mut body: &[u8]) -> Option<Self> {
        let body = &mut body;
        Some(match tag {
            TAG_SEGMENT => Self::Segment(SegmentRecord {
                source: u8::from_le_bytes(take(body)?),
                sequence: u64::from_le_bytes(take(body)?),
                elapsed_ms: u32::from_le_bytes(take(body)?),
                pdt_ms: u64::from_le_bytes(take(body)?),
                duration_ms: u32::from_le_bytes(take(body)?),
                byte_offset: u64::from_le_bytes(take(body)?),
                byte_length: u32::from_le_bytes(take(body)?),
                hash: u128::from_le_bytes(take(body)?),
                flags: u8::from_le_bytes(take(body)?),
            }),
            TAG_INIT => Self::Init(InitRecord {
                source: u8::from_le_bytes(take(body)?),
                counter: u64::from_le_bytes(take(body)?),
                byte_offset: u64::from_le_bytes(take(body)?),
                byte_length: u32::from_le_bytes(take(body)?),
                hash: u128::from_le_bytes(take(body)?),
            }),
            TAG_DISCONTINUITY => {
                take::<{ DISCONTINUITY_BODY as usize }>(body)?;
                Self::Discontinuity
            }
            TAG_RUN => Self::Run(RunRecord {
                run: u32::from_le_bytes(take(body)?),
                dst_segs_offset: u64::from_le_bytes(take(body)?),
                segs_len: u64::from_le_bytes(take(body)?),
                source_segs_offset: u64::from_le_bytes(take(body)?),
                source_index_offset: u64::from_le_bytes(take(body)?),
                record_len: u32::from_le_bytes(take(body)?),
                complete: u8::from_le_bytes(take(body)?),
            }),
            _ => return None,
        })
    }

    /// The offset in `segs` after the last byte the record accounts for.
    pub(super) fn segs_end(&self) -> u64 {
        match self {
            Self::Segment(segment) => segment.byte_end(),
            Self::Init(init) => init.byte_offset.saturating_add(init.byte_length.into()),
            Self::Run(run) => run.dst_segs_offset.saturating_add(run.segs_len),
            Self::Discontinuity => 0,
        }
    }

    /// Hash-covered byte range, for resume integrity checks.
    pub(super) const fn hashed_range(&self) -> Option<(u64, u32, u128)> {
        match self {
            Self::Segment(segment) => {
                Some((segment.byte_offset, segment.byte_length, segment.hash))
            }
            Self::Init(init) => Some((init.byte_offset, init.byte_length, init.hash)),
            Self::Discontinuity | Self::Run(_) => None,
        }
    }

    /// Rebase a run's record into the canonical file.
    pub(super) fn rebase(&mut self, delta: i64, init_counter: &mut u64) {
        match self {
            Self::Segment(segment) => {
                segment.byte_offset = add_signed(segment.byte_offset, delta);
            }
            Self::Init(init) => {
                init.byte_offset = add_signed(init.byte_offset, delta);
                init.counter = *init_counter;
                *init_counter += 1;
            }
            Self::Discontinuity | Self::Run(_) => {}
        }
    }
}

pub(super) fn add_signed(value: u64, delta: i64) -> u64 {
    i64::try_from(value)
        .ok()
        .and_then(|value| value.checked_add(delta))
        .and_then(|value| u64::try_from(value).ok())
        .unwrap_or(value)
}

/// The next `N` bytes of `body`, which moves past them.
fn take<const N: usize>(body: &mut &[u8]) -> Option<[u8; N]> {
    let (head, rest) = body.split_first_chunk()?;
    *body = rest;
    Some(*head)
}

pub(super) fn encode_header(broadcast_id: u64) -> Vec<u8> {
    let mut out = Vec::with_capacity(HEADER_LEN);
    out.extend_from_slice(&INDEX_MAGIC);
    out.extend_from_slice(&INDEX_VERSION.to_le_bytes());
    out.extend_from_slice(&broadcast_id.to_le_bytes());
    out
}

pub(super) fn parse_header(bytes: &[u8]) -> Result<u64, DiskOutputError> {
    if bytes.len() < HEADER_LEN {
        return Err(DiskOutputError::InvalidHeader);
    }
    if bytes[..8] != INDEX_MAGIC {
        return Err(DiskOutputError::InvalidHeader);
    }
    let version = u32::from_le_bytes(bytes[8..12].try_into().unwrap());
    let broadcast_id = u64::from_le_bytes(bytes[12..20].try_into().unwrap());
    if version != INDEX_VERSION {
        return Err(DiskOutputError::InvalidHeader);
    }
    Ok(broadcast_id)
}

/// One record and where it sits in the index file.
///
/// Both the canonical index and a run's index are read back this way, so the
/// location lives with the record instead of in a parallel struct per caller.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Located<T> {
    pub(super) offset: u64,
    /// Bytes the record occupies, including a `Run`'s reserved area.
    pub(super) len: u64,
    pub(super) value: T,
}

pub(super) type ParsedRecord = Located<Record>;

/// Structurally parse the records in `bytes`, starting at `start`; their offsets
/// are positions in `bytes`. A truncated tail is not an error: the caller
/// truncates at the end of the last complete record.
pub(super) fn parse_records(bytes: &[u8], start: usize) -> Vec<ParsedRecord> {
    let mut records = Vec::new();
    let mut position = start;
    while position < bytes.len() {
        let tag = bytes[position];
        let Some(record) = bytes
            .get(position + 1..)
            .and_then(|body| Record::decode(tag, body))
        else {
            break; // torn tail: no valid tag, or a partial body
        };
        // A Run marker may be followed by a reserved record area that a crash
        // left missing; keep the marker so resume can redo it.
        if let Record::Run(run) = &record
            && usize::try_from(run.record_len).is_ok_and(|len| len > MAX_RUN_RECORDS)
        {
            break;
        }
        let len = record.span();
        records.push(ParsedRecord {
            offset: position as u64,
            len,
            value: record,
        });
        let Some(next) = usize::try_from(len)
            .ok()
            .and_then(|len| position.checked_add(len))
        else {
            break;
        };
        position = next;
    }
    records
}

/// Move a run's encoded records to their place in the canonical: byte offsets by
/// `delta`, `Init` counters from `init_counter` on. Every record keeps its
/// length. Also returns the hash of the last `Init` among them, which is the map
/// in effect after them. `None` when the bytes are not whole records.
pub(super) fn rebase_records(
    bytes: &[u8],
    delta: i64,
    init_counter: &mut u64,
) -> Option<(Vec<u8>, Option<u128>)> {
    let mut out = Vec::with_capacity(bytes.len());
    let mut active_init = None;
    for mut parsed in parse_records(bytes, 0) {
        parsed.value.rebase(delta, init_counter);
        if let Record::Init(init) = &parsed.value {
            active_init = Some(init.hash);
        }
        parsed.value.encode(&mut out);
    }
    (out.len() == bytes.len()).then_some((out, active_init))
}
