//! Unit tests for the index format, the hole arithmetic and the repair path.

use std::fs;
use std::path::Path;

use xxhash_rust::xxh3::xxh3_128;

use super::index::*;
use super::plan::*;
use super::*;
use crate::media::SegmentMeta;
use crate::spool::Reader;
use crate::spool::Spool;
use crate::variant::debug_variant;

pub(super) fn segment(
    source: u8,
    pdt: u64,
    elapsed: u64,
    duration: u64,
    offset: u64,
    len: u32,
) -> SegmentRecord {
    SegmentRecord {
        source,
        sequence: 0,
        elapsed_ms: ms_u32(elapsed),
        pdt_ms: pdt,
        duration_ms: ms_u32(duration),
        byte_offset: offset,
        byte_length: len,
        hash: 0,
        flags: 0,
    }
}

/// The bytes on disk, spelled out: recordings made by earlier builds, and
/// `index.hexpat`, depend on every offset.
#[test]
fn v4_records_have_a_fixed_layout() {
    let mut media = segment(
        SOURCE_DVR,
        0x0807_0605_0403_0201,
        0x1413_1211,
        7,
        9,
        0x2423_2221,
    );
    media.sequence = 5;
    media.hash = 6;
    media.flags = 1;
    let cases: [(Record, Vec<&[u8]>); 4] = [
        (
            Record::Segment(media),
            vec![
                &[0, 1],
                &[5, 0, 0, 0, 0, 0, 0, 0],
                &[0x11, 0x12, 0x13, 0x14],
                &[1, 2, 3, 4, 5, 6, 7, 8],
                &[7, 0, 0, 0],
                &[9, 0, 0, 0, 0, 0, 0, 0],
                &[0x21, 0x22, 0x23, 0x24],
                &[6, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
                &[1],
            ],
        ),
        (
            Record::Init(InitRecord {
                source: SOURCE_DVR,
                counter: 7,
                byte_offset: 10,
                byte_length: 20,
                hash: 42,
            }),
            vec![
                &[1, 1],
                &[7, 0, 0, 0, 0, 0, 0, 0],
                &[10, 0, 0, 0, 0, 0, 0, 0],
                &[20, 0, 0, 0],
                &[42, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
            ],
        ),
        (Record::Discontinuity, vec![&[2], &[0; 8]]),
        (
            Record::Run(RunRecord {
                run: 3,
                dst_segs_offset: 1,
                segs_len: 2,
                source_segs_offset: 3,
                source_index_offset: 4,
                record_len: 5,
                complete: 1,
            }),
            vec![
                &[3],
                &[3, 0, 0, 0],
                &[1, 0, 0, 0, 0, 0, 0, 0],
                &[2, 0, 0, 0, 0, 0, 0, 0],
                &[3, 0, 0, 0, 0, 0, 0, 0],
                &[4, 0, 0, 0, 0, 0, 0, 0],
                &[5, 0, 0, 0],
                &[1],
            ],
        ),
    ];
    for (record, layout) in cases {
        let mut encoded = Vec::new();
        record.encode(&mut encoded);
        assert_eq!(encoded, layout.concat());
        assert_eq!(encoded.len(), record.encoded_len() as usize);
        assert_eq!(Record::decode(encoded[0], &encoded[1..]), Some(record));
    }
}

#[test]
fn a_segment_meta_projects_into_its_record() {
    let meta = SegmentMeta {
        sequence: 7,
        start_ms: BroadcastMs::new(1_500),
        duration_ms: 2_000,
        pdt_ms: Some(WallMs::new(1_700_000_000_000)),
    };
    let record = SegmentRecord::new(SOURCE_DVR, &meta, 100, 200, 42);
    assert_eq!(record.sequence, 7);
    assert_eq!(record.pdt(), Some(1_700_000_000_000));
    assert_eq!(record_time(&record, Clock::Elapsed, None), 1_500);
    assert_eq!(record_duration(&record), 2_000);
    assert_eq!((record.byte_offset, record.byte_length), (100, 200));

    let absent = SegmentMeta {
        pdt_ms: None,
        ..meta
    };
    assert_eq!(
        SegmentRecord::new(SOURCE_LIVE, &absent, 0, 0, 0).pdt(),
        None,
        "the format's zero encoding is an Option above it"
    );
}

#[test]
fn header_round_trips_and_rejects_old_versions() {
    let header = encode_header(123);
    assert_eq!(parse_header(&header).expect("header"), 123);
    let mut old = header;
    old[8..12].copy_from_slice(&3u32.to_le_bytes());
    assert!(parse_header(&old).is_err());
}

#[test]
fn the_phase_only_moves_its_live_side_inside_dvr() {
    let mut phase = Phase::Discovering;
    assert_eq!(phase.live(), Live::Recording);
    assert!(!phase.dvr() && !phase.promoted());
    phase.set_live(Live::Draining); // no-op: there is no DVR yet
    assert_eq!(phase.live(), Live::Recording);

    let mut phase = Phase::following();
    assert!(phase.dvr());
    phase.set_live(Live::Draining);
    assert_eq!(phase.live(), Live::Draining);

    let parked = Parked {
        run: 3,
        hole_start: 1_000,
        crossing: None,
    };
    phase.park(parked);
    assert_eq!(phase.live(), Live::Draining, "parking keeps the live side");
    assert!(phase.parked().is_some());
    assert_eq!(phase.unpark().map(|parked| parked.run), Some(3));
    assert_eq!(phase.live(), Live::Draining, "unparking keeps it too");
    assert!(phase.unpark().is_none(), "a run is parked once");

    let mut promoted = Phase::Promoted;
    assert!(promoted.promoted());
    assert_eq!(promoted.live(), Live::Recording);
    promoted.set_live(Live::Done);
    assert_eq!(promoted.live(), Live::Recording);
}

#[test]
fn prefill_and_hole_boundaries_follow_chunk_edges() {
    let mut timeline = timeline(3, false);
    // Mid-chunk end: resume at the chunk's start.
    assert_eq!(
        hole_end(&timeline, 1_015_000, Clock::Pdt, Some(1_000_000)),
        Some(1_010_000)
    );
    assert_eq!(
        hole_end(&timeline, 1_020_000, Clock::Pdt, Some(1_000_000)),
        Some(1_020_000)
    );
    // Past the last chunk: more of the DVR may come, unless it has ended.
    let after = 1_034_000;
    let end = |timeline: &DvrTimeline| hole_end(timeline, after, Clock::Pdt, None);
    assert_eq!(end(&timeline), Some(1_020_000));
    timeline.ended = true;
    assert_eq!(end(&timeline), Some(after));
}

#[test]
fn plan_trims_the_records_the_dvr_edges_supply() {
    let records: Vec<RunRecordMeta> = [
        (1_000_000, 0u64, 2_000u64, 100u32),
        (1_002_000, 100, 2_000, 100),
        (1_004_000, 200, 2_000, 100),
        (1_006_000, 300, 2_000, 100),
        (1_008_000, 400, 2_000, 100),
    ]
    .into_iter()
    .map(|(pdt, offset, duration, len)| RunRecordMeta {
        value: segment(SOURCE_LIVE, pdt, pdt - 1_000_000, duration, offset, len),
        offset: HEADER_LEN as u64 + offset / 100 * u64::from(1 + SEGMENT_BODY),
        len: u64::from(1 + SEGMENT_BODY),
    })
    .collect();

    // DVR covers [0, 1_004_000) and [1_010_000, ...): keep only the records
    // fully inside the hole.
    let plan = plan_hole(&records, 1_004_000, 1_010_000, Clock::Pdt, Some(1_000_000));
    // Records at 1_004_000, 1_006_000, 1_008_000.
    assert_eq!(plan.source_segs_offset, 200);
    assert_eq!(plan.segs_len, 300);
    assert_eq!(plan.record_len, 3 * (1 + u64::from(SEGMENT_BODY)));

    // Either playlist may round the same instant the other way.
    let skewed = plan_hole(&records, 1_004_001, 1_009_999, Clock::Pdt, Some(1_000_000));
    assert_eq!(skewed, plan);
}

#[test]
fn plan_is_empty_when_the_run_fits_in_one_chunk() {
    let records = vec![RunRecordMeta {
        value: segment(SOURCE_LIVE, 1_000_000, 0, 2_000, 0, 100),
        offset: HEADER_LEN as u64,
        len: u64::from(1 + SEGMENT_BODY),
    }];
    assert_eq!(
        plan_hole(&records, 1_010_000, 1_010_000, Clock::Pdt, None),
        HolePlan::default()
    );
}

#[test]
fn rebase_offsets_and_renumbers_init_counters() {
    let mut init = Record::Init(InitRecord {
        source: SOURCE_LIVE,
        counter: 9,
        byte_offset: 100,
        byte_length: 10,
        hash: 0,
    });
    let mut counter = 3;
    init.rebase(50, &mut counter);
    assert_eq!(
        init,
        Record::Init(InitRecord {
            source: SOURCE_LIVE,
            counter: 3,
            byte_offset: 150,
            byte_length: 10,
            hash: 0,
        })
    );
    assert_eq!(counter, 4);

    let mut segment = Record::Segment(segment(SOURCE_LIVE, 0, 0, 2_000, 500, 10));
    segment.rebase(-100, &mut counter);
    let Record::Segment(segment) = segment else {
        unreachable!()
    };
    assert_eq!(segment.byte_offset, 400);
}

#[test]
fn a_torn_tail_is_ignored_by_the_parser() {
    let mut bytes = encode_header(0);
    let record = Record::Segment(segment(SOURCE_DVR, 1, 0, 2_000, 0, 10));
    record.encode(&mut bytes);
    let complete = bytes.len();
    record.encode(&mut bytes);
    bytes.truncate(bytes.len() - 3);

    let parsed = parse_records(&bytes, HEADER_LEN);
    assert_eq!(parsed.len(), 1);
    assert_eq!(parsed[0].len, u64::from(1 + SEGMENT_BODY));
    assert!(bytes.len() > complete);
}

#[test]
fn a_run_marker_skips_its_reserved_area() {
    let mut bytes = encode_header(0);
    let run = Record::Run(RunRecord {
        run: 1,
        dst_segs_offset: 0,
        segs_len: 0,
        source_segs_offset: 0,
        source_index_offset: 0,
        record_len: 20,
        complete: 0,
    });
    run.encode(&mut bytes);
    bytes.extend_from_slice(&[0u8; 20]);
    let after = Record::Segment(segment(SOURCE_DVR, 2, 0, 2_000, 0, 5));
    after.encode(&mut bytes);

    let parsed = parse_records(&bytes, HEADER_LEN);
    assert_eq!(parsed.len(), 2);
    assert_eq!(parsed[0].len, u64::from(1 + RUN_BODY) + 20);
    assert_eq!(parsed[1].offset, parsed[0].offset + parsed[0].len);
}

#[cfg(not(miri))]
#[test]
fn copies_fill_a_hole_without_touching_their_neighbours() {
    // The copy is longer than a block, so the reusable buffer is cycled and the
    // last block is partial.
    const PREFIX: usize = 1_003;
    const SOURCE_OFFSET: usize = 1_234;
    const LEN: usize = 600_000;
    const HOLE: usize = 700_000;
    const TAIL: usize = 1_000;

    let source: Vec<u8> = (0..HOLE).map(|n| u8::try_from(n % 251).unwrap()).collect();
    let mut destination = vec![0xAAu8; PREFIX];
    destination.resize(PREFIX + HOLE, 0);
    destination.extend_from_slice(&[0xBBu8; TAIL]);

    // `true` runs the block copy (Windows' only path); `false` the splice one.
    for blocks_only in [false, true] {
        let dir = TempDir::new();
        let dir = dir.path();
        fs::write(dir.join("source"), &source).expect("source");
        fs::write(dir.join("destination"), &destination).expect("destination");

        compio::runtime::Runtime::new()
            .expect("runtime")
            .block_on(async {
                let source = compio::fs::OpenOptions::new()
                    .read(true)
                    .open(dir.join("source"))
                    .await
                    .expect("source");
                let mut destination = compio::fs::OpenOptions::new()
                    .write(true)
                    .open(dir.join("destination"))
                    .await
                    .expect("destination");
                // Unaligned on both sides, inside a hole with data after it.
                let source_offset = SOURCE_OFFSET as u64;
                let destination_offset = PREFIX as u64;
                let len = LEN as u64;
                if blocks_only {
                    io::read_write_between(
                        &source,
                        source_offset,
                        &mut destination,
                        destination_offset,
                        len,
                    )
                    .await
                    .expect("blocks");
                } else {
                    copy_between(
                        &source,
                        source_offset,
                        &mut destination,
                        destination_offset,
                        len,
                    )
                    .await
                    .expect("splice");
                }
            });

        let written = fs::read(dir.join("destination")).expect("destination");
        assert_eq!(written.len(), destination.len());
        assert_eq!(&written[..PREFIX], &[0xAAu8; PREFIX]);
        assert_eq!(
            &written[PREFIX..PREFIX + LEN],
            &source[SOURCE_OFFSET..SOURCE_OFFSET + LEN]
        );
        assert!(
            written[PREFIX + LEN..PREFIX + HOLE]
                .iter()
                .all(|&byte| byte == 0)
        );
        assert_eq!(&written[PREFIX + HOLE..], &[0xBBu8; TAIL]);
    }
}

/// Five 10 s DVR chunks at most, on a broadcast that began at PDT 1 000 000.
fn timeline(chunks: u64, ended: bool) -> DvrTimeline {
    DvrTimeline {
        segments: (0..chunks)
            .map(|chunk| DvrChunk {
                meta: meta(chunk, 10_000),
                url: chunk.to_string(),
                map: None,
            })
            .collect(),
        maps: Vec::new(),
        end_ms: chunks * 10_000,
        ended,
    }
}

fn meta(sequence: u64, duration_ms: u64) -> SegmentMeta {
    let start = sequence * duration_ms;
    SegmentMeta {
        sequence,
        start_ms: BroadcastMs::new(start),
        duration_ms,
        pdt_ms: Some(WallMs::new(1_000_000 + start)),
    }
}

/// What the edge does with a DVR chunk's request.
enum Edge {
    Serve,
    /// The connection drops halfway through.
    Break,
    /// No answer.
    Hang,
}

/// One recording of one broadcast, from start to end.
struct Session {
    dvr: Option<DvrTimeline>,
    live: Vec<SegmentMessage>,
    edge: fn(chunk: &str, request: usize) -> Edge,
    keep_runs: bool,
    /// Ask it to stop, rather than letting the broadcast end.
    stop: bool,
}

impl Default for Session {
    fn default() -> Self {
        Self {
            dvr: None,
            live: Vec::new(),
            edge: |_, _| Edge::Serve,
            keep_runs: false,
            stop: false,
        }
    }
}

thread_local! {
    static SPOOLS: (Rc<ArenaSet>, Rc<WakeSet>) = (Rc::new(ArenaSet::new()), WakeSet::new());
}

/// A finished download of `bytes`.
fn spool(bytes: &[u8]) -> Reader {
    SPOOLS.with(|(arena, wakes)| {
        let (mut writer, reader) = Spool::open(arena, wakes).expect("spool");
        let tail = writer.tail().expect("slot");
        tail[..bytes.len()].copy_from_slice(bytes);
        writer.commit(bytes.len());
        writer.finish();
        reader
    })
}

/// How long each of the segments of [`live`] is.
const LIVE_BYTES: usize = 40;

/// The 2 s live segments `range`, each with its own bytes.
fn live(range: std::ops::RangeInclusive<u64>) -> Vec<SegmentMessage> {
    range
        .map(|sequence| {
            SegmentMessage::Segment(LiveSegment {
                meta: meta(sequence, 2_000),
                data: spool(&[100 + u8::try_from(sequence).unwrap(); LIVE_BYTES]).into(),
                discontinuity: false,
            })
        })
        .collect()
}

fn init(bytes: &[u8]) -> SegmentMessage {
    SegmentMessage::Init {
        reader: spool(bytes),
    }
}

impl Session {
    /// Run it and return its error and its metrics.
    fn run(self, dir: &Path) -> (Option<String>, Rc<DiskMetrics>) {
        compio::runtime::Runtime::new()
            .expect("runtime")
            .block_on(async {
                compio::time::timeout(Duration::from_secs(20), self.record(dir))
                    .await
                    .expect("the recording ends")
            })
    }

    async fn record(self, dir: &Path) -> (Option<String>, Rc<DiskMetrics>) {
        let variant = debug_variant("mock");
        let dvr = self.dvr.map_or_else(
            || Dvr::absent(&variant),
            |timeline| {
                let dvr = Dvr::new(&variant, Some("mock".to_owned()));
                dvr.set_timeline(timeline);
                dvr
            },
        );
        let (requests, received) = kanal::unbounded::<FetchRequest>();
        let edge = self.edge;
        compio::runtime::spawn(async move {
            let received = received.to_async();
            let mut count = 0;
            while let Ok(mut request) = received.recv().await {
                count += 1;
                let bytes = [request.url.parse::<u8>().expect("chunk"); 100];
                let (len, outcome) = match edge(&request.url, count) {
                    Edge::Serve => (100, FetchOutcome::Complete),
                    Edge::Break => (50, FetchOutcome::Failed),
                    Edge::Hang => {
                        std::mem::forget(request);
                        continue;
                    }
                };
                request.writer.tail().expect("slot")[..len].copy_from_slice(&bytes[..len]);
                request.writer.commit(len);
                let _ = request.done.expect("done").send(outcome);
                if len == 100 {
                    request.writer.finish();
                }
            }
        })
        .detach();

        let metrics = Rc::new(DiskMetrics::default());
        let (register, registered) = kanal::unbounded();
        let wakes = SPOOLS.with(|(_, wakes)| Rc::clone(wakes));
        let output = spawn_disk_output(
            DiskOptions {
                output: dir.to_owned(),
                broadcast_id: 7,
                about: None,
                variant: "v".into(),
                keep_runs: self.keep_runs,
                notifier: None,
                dvr,
                client: Rc::new(Client::new()),
                metrics: Rc::clone(&metrics),
            },
            &wakes,
            &requests.to_async(),
            &register,
        );
        let consumer = registered.recv().expect("registration");
        let live_bytes = u64::try_from(self.live.len() * LIVE_BYTES).unwrap();
        for message in self.live {
            consumer.tx.send(message).expect("queued");
        }
        if self.stop {
            while metrics.bytes.get() < live_bytes {
                compio::time::sleep(Duration::from_millis(1)).await;
            }
            output.stop();
        } else {
            drop(consumer);
        }
        (output.wait().await, metrics)
    }
}

fn canonical(dir: &Path) -> RunPaths {
    canonical_paths(&dir.join("7").join("v"))
}

/// Every record of the archive in order, those inside holes included. All media
/// is checked against its hash.
fn records(dir: &Path) -> Vec<Record> {
    fn walk(bytes: &[u8], start: usize, segs: &[u8], out: &mut Vec<Record>) {
        for parsed in parse_records(bytes, start) {
            if let Some((offset, len, hash)) = parsed.value.hashed_range() {
                let offset = usize::try_from(offset).unwrap();
                assert_eq!(xxh3_128(&segs[offset..offset + len as usize]), hash);
            }
            out.push(parsed.value.clone());
            if let Record::Run(run) = &parsed.value {
                assert_eq!(run.complete, 1);
                let start = usize::try_from(parsed.offset).unwrap() + 1 + RUN_BODY as usize;
                walk(&bytes[start..start + run.record_len as usize], 0, segs, out);
            }
        }
    }
    let paths = canonical(dir);
    let mut out = Vec::new();
    let index = fs::read(&paths.index).expect("index");
    walk(
        &index,
        HEADER_LEN,
        &fs::read(&paths.segs).expect("segs"),
        &mut out,
    );
    out
}

/// The archive's media: `c3` is DVR chunk 3, `l14` is live segment 14.
fn media(dir: &Path) -> String {
    let names: Vec<String> = records(dir)
        .iter()
        .filter_map(|record| match record {
            Record::Segment(segment) if segment.source == SOURCE_DVR => {
                Some(format!("c{}", segment.sequence))
            }
            Record::Segment(segment) => Some(format!("l{}", segment.sequence)),
            _ => None,
        })
        .collect();
    names.join(" ")
}

fn run_files(dir: &Path) -> usize {
    fs::read_dir(dir.join("7").join("v"))
        .expect("dir")
        .flatten()
        .filter(|entry| entry.file_name().to_string_lossy().starts_with("live."))
        .count()
}

fn saved(metrics: &DiskMetrics) -> Vec<(u64, u64)> {
    siphon_shared::riffle::DiskView::from(metrics)
        .saved
        .iter()
        .map(|span| (span.start_ms, span.end_ms))
        .collect()
}

/// Joined 12 s in, recorded until 42 s: the DVR supplies the start and the whole
/// chunks at both edges, the run the middle.
const COMPLETE: &str = "c0 c1 l10 l11 l12 l13 l14 l15 l16 l17 l18 l19 c4";

fn complete() -> Session {
    Session {
        dvr: Some(timeline(5, true)),
        live: live(6..=20),
        ..Session::default()
    }
}

#[cfg(not(miri))]
#[test]
fn a_run_fills_the_hole_the_dvr_leaves_and_a_broken_chunk_is_fetched_again() {
    let dir = TempDir::new();
    let (error, metrics) = Session {
        edge: |chunk, request| match (chunk, request) {
            ("1", 2) => Edge::Break,
            _ => Edge::Serve,
        },
        ..complete()
    }
    .run(dir.path());
    assert_eq!(error, None);
    assert_eq!(media(dir.path()), COMPLETE);
    assert_eq!(run_files(dir.path()), 0);
    assert_eq!(
        metrics.position_ms.get(),
        40_000,
        "DVR chunks count as progress"
    );
    assert_eq!(saved(&metrics), [(0, 50_000)]);
    let segs = fs::metadata(canonical(dir.path()).segs)
        .expect("segs")
        .len();
    assert_eq!(
        segs,
        3 * 100 + 10 * 40,
        "nothing of the broken attempt is left"
    );
}

/// A chunk the edge refuses for good must not take the run's start with it.
#[cfg(not(miri))]
#[test]
fn a_run_supplies_its_own_start_when_the_crossing_chunk_is_lost() {
    let dir = TempDir::new();
    let (error, _) = Session {
        edge: |chunk, _| {
            if chunk == "1" {
                Edge::Break
            } else {
                Edge::Serve
            }
        },
        ..complete()
    }
    .run(dir.path());
    assert_eq!(error, None);
    assert_eq!(
        media(dir.path()),
        "c0 l6 l7 l8 l9 l10 l11 l12 l13 l14 l15 l16 l17 l18 l19 c4"
    );
}

#[cfg(not(miri))]
#[test]
fn a_run_past_the_end_of_the_dvr_is_kept() {
    let dir = TempDir::new();
    let session = Session {
        dvr: Some(timeline(1, true)),
        live: live(3..=7),
        ..Session::default()
    };
    assert_eq!(session.run(dir.path()).0, None);
    assert_eq!(media(dir.path()), "c0 l5 l6 l7");
}

/// A restart replays the live window; what it repeats is already recorded.
#[cfg(not(miri))]
#[test]
fn restarting_a_live_only_recording_repeats_nothing() {
    let dir = TempDir::new();
    for range in [0..=5, 3..=8] {
        let session = Session {
            live: live(range),
            ..Session::default()
        };
        assert_eq!(session.run(dir.path()).0, None);
    }
    assert_eq!(media(dir.path()), "l0 l1 l2 l3 l4 l5 l6 l7 l8");
}

/// Stopped while the DVR was still behind the run: no marker names it yet. The
/// next session finds it whether or not there still is a DVR.
#[cfg(not(miri))]
#[test]
fn a_run_without_a_marker_survives_a_restart() {
    for (dvr, expected) in [
        (
            None,
            "l6 l7 l8 l9 l10 l11 l12 l13 l14 l15 l16 l17 l18 l19 l20",
        ),
        (Some(timeline(5, true)), COMPLETE),
    ] {
        let dir = TempDir::new();
        let interrupted = Session {
            live: live(6..=15),
            edge: |_, _| Edge::Hang,
            stop: true,
            ..complete()
        };
        assert_eq!(interrupted.run(dir.path()).0, None);
        assert_eq!(run_files(dir.path()), 2);
        let resumed = Session {
            dvr,
            live: live(14..=20),
            ..Session::default()
        };
        assert_eq!(resumed.run(dir.path()).0, None);
        assert_eq!(run_files(dir.path()), 0);
        assert_eq!(media(dir.path()), expected);
    }
}

/// The interrupted part of a recording: its last chunk's record is torn off, so
/// a filled hole is the newest thing in the index.
#[cfg(not(miri))]
#[test]
fn a_filled_hole_at_the_tail_survives_a_restart() {
    let dir = TempDir::new();
    assert_eq!(complete().run(dir.path()).0, None);
    let index = canonical(dir.path()).index;
    let bytes = fs::read(&index).expect("index");
    fs::write(&index, &bytes[..bytes.len() - 5]).expect("truncate");

    let resumed = Session {
        live: Vec::new(),
        edge: |chunk, _| {
            assert_eq!(chunk, "4", "only the lost chunk is fetched");
            Edge::Serve
        },
        ..complete()
    };
    assert_eq!(resumed.run(dir.path()).0, None);
    assert_eq!(media(dir.path()), COMPLETE);
}

#[cfg(not(miri))]
#[test]
fn a_pending_hole_is_copied_again_on_resume() {
    let dir = TempDir::new();
    let kept = Session {
        keep_runs: true,
        ..complete()
    };
    assert_eq!(kept.run(dir.path()).0, None);

    // As a crash during the copy leaves it: a pending marker over zeros.
    let RunPaths { segs, index } = canonical(dir.path());
    let mut bytes = fs::read(&index).expect("index");
    let (marker, run) = parse_records(&bytes, HEADER_LEN)
        .into_iter()
        .find_map(|parsed| match parsed.value {
            Record::Run(run) => Some((usize::try_from(parsed.offset).unwrap(), run)),
            _ => None,
        })
        .expect("marker");
    let area = marker + 1 + RUN_BODY as usize;
    bytes[marker + usize::try_from(RUN_COMPLETE_OFFSET).unwrap()] = 0;
    bytes[area..area + run.record_len as usize].fill(0);
    fs::write(&index, bytes).expect("index");
    let mut bytes = fs::read(&segs).expect("segs");
    let hole = usize::try_from(run.dst_segs_offset).unwrap();
    bytes[hole..hole + usize::try_from(run.segs_len).unwrap()].fill(0);
    fs::write(&segs, bytes).expect("segs");

    let resumed = Session {
        live: Vec::new(),
        ..complete()
    };
    let (error, metrics) = resumed.run(dir.path());
    assert_eq!(error, None);
    assert_eq!(media(dir.path()), COMPLETE);
    assert_eq!(saved(&metrics), [(0, 50_000)]);
    assert_eq!(metrics.bytes.get(), 3 * 100 + 10 * 40);
    assert_eq!(run_files(dir.path()), 0);
}

/// A live-only recording with a map change in it becomes one run of the DVR file
/// once there is a DVR. The change stays between the same two segments.
#[cfg(not(miri))]
#[test]
fn a_live_only_recording_becomes_a_run_when_a_dvr_appears() {
    let dir = TempDir::new();
    let mut messages = vec![init(b"first")];
    messages.extend(live(6..=14));
    messages.push(init(b"other"));
    messages.extend(live(15..=20));
    let session = Session {
        live: messages,
        ..Session::default()
    };
    assert_eq!(session.run(dir.path()).0, None);
    let resumed = Session {
        live: Vec::new(),
        ..complete()
    };
    assert_eq!(resumed.run(dir.path()).0, None);
    assert_eq!(media(dir.path()), COMPLETE);
    let records = records(dir.path());
    let inits: Vec<(usize, u64)> = records
        .iter()
        .enumerate()
        .filter_map(|(position, record)| match record {
            Record::Init(init) => Some((position, init.counter)),
            _ => None,
        })
        .collect();
    // c0 c1 [init] Run l10..l14 [init] l15..
    assert_eq!(inits, [(2, 0), (9, 1)]);
}

/// The discontinuity separates the live segments it was announced between, also
/// when the run around it ends up in a hole.
#[cfg(not(miri))]
#[test]
fn a_discontinuity_is_placed_before_the_segment_it_announces() {
    for (dvr, before) in [(None, "l13"), (Some(timeline(5, true)), "l15")] {
        let dir = TempDir::new();
        let mut messages = live(6..=20);
        let at = if dvr.is_some() { 14 } else { 13 };
        let Some(SegmentMessage::Segment(segment)) = messages.get_mut(at - 6) else {
            unreachable!()
        };
        segment.discontinuity = true;
        let session = Session {
            dvr,
            live: messages,
            ..Session::default()
        };
        assert_eq!(session.run(dir.path()).0, None);
        let records = records(dir.path());
        let mark = records
            .iter()
            .position(|record| *record == Record::Discontinuity)
            .expect("mark");
        let next = records[mark..]
            .iter()
            .find_map(|record| match record {
                Record::Segment(segment) => Some(format!("l{}", segment.sequence)),
                _ => None,
            })
            .expect("media");
        assert_eq!(next, before);
    }
}

#[cfg(not(miri))]
#[test]
fn an_unreadable_index_is_set_aside_and_recording_starts_over() {
    let dir = TempDir::new();
    let RunPaths { segs, index } = canonical(dir.path());
    fs::create_dir_all(segs.parent().expect("parent")).expect("dir");
    fs::write(&segs, b"old media").expect("segs");
    fs::write(&index, [0; 11]).expect("index");
    let session = Session {
        live: live(0..=2),
        ..Session::default()
    };
    assert_eq!(session.run(dir.path()).0, None);
    assert_eq!(media(dir.path()), "l0 l1 l2");
    let kept = fs::read_dir(segs.parent().expect("parent"))
        .expect("dir")
        .flatten()
        .find(|entry| entry.file_name().to_string_lossy().starts_with("segs.bad-"))
        .expect("the old media is kept");
    assert_eq!(fs::read(kept.path()).expect("old"), b"old media");
}

/// An event that lands in the same pass as a live segment must survive the
/// segment winning: a lost `Stop` or `ChunkDone` leaves the recording waiting
/// for something that already happened.
#[test]
fn an_event_landing_beside_a_live_message_is_kept() {
    use futures_util::future::poll_immediate;

    compio::runtime::Runtime::new().unwrap().block_on(async {
        let (live_tx, live_rx) = kanal::bounded(1);
        let live_rx = live_rx.to_async();
        let (events_tx, events_rx) = kanal::bounded(1);
        let mut events = event_stream(events_rx.to_async());
        {
            let next = next_incoming(Some(&live_rx), &mut events);
            pin_mut!(next);
            assert!(
                poll_immediate(next.as_mut()).await.is_none(),
                "nothing is ready, so both receives are armed"
            );
            assert!(live_tx.try_send(SegmentMessage::Discontinuity).unwrap());
            assert!(events_tx.try_send(Event::Stop).unwrap());
            assert!(matches!(
                poll_immediate(next).await,
                Some(Some(Incoming::Live(Ok(SegmentMessage::Discontinuity))))
            ));
        }
        assert!(matches!(
            poll_immediate(next_incoming(Some(&live_rx), &mut events)).await,
            Some(Some(Incoming::Event(Event::Stop)))
        ));
    });
}

/// A directory of its own, removed when the test ends however it ends.
pub struct TempDir(PathBuf);

impl TempDir {
    pub fn new() -> Self {
        let path =
            std::env::temp_dir().join(format!("siphon-disk-{:032x}", rand::random::<u128>()));
        fs::create_dir_all(&path).expect("temp dir");
        Self(path)
    }

    pub fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}
