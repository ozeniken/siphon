# Disk output: complete-broadcast recording

Status: implemented in `crates/daemon/src/disk/` (v4 index).  The daemon's
directory is `recordDir` in the config (`--output` is a dev override, and the
only setting `record` has); `recordDualFormat` asks for the second orientation.
`index.hexpat` mirrors the format.  `mod.rs` is the
state machine, `index.rs` the format, `plan.rs` the clock and hole arithmetic,
`io.rs` the writers and copies, `resume.rs` the open and repair path.
The control state is `Phase` (`Discovering` / `Dvr` / `Promoted`) crossed with
`Live`; the DVR fetch, its stall generation and the resume cursor are grouped in
`DvrWork` and `Resume`, so a stale timer or a half-applied resume cannot be
represented.

Goal: with a recording directory set, produce one **contiguous, ad-free archive** of a
broadcast at `<dir>/<broadcast_id>/<variant>/segs` + `.../index` (debug uses stream
id `0`); the variant is a directory because one broadcast can be recorded in both
orientations: the part before the client joined, every ad break, and any live
downtime are all filled from the DVR playlist.  The recording has no gaps and no
timestamp jumps when the DVR is available.

## Two sources, one file

- **Live** — the scheduler's consumer fan-out, recorded from the moment the
  client starts.  It is the safety net: if no DVR URL ever appears, the live
  recording *is* the archive.  It is split into **runs** (`live.NNN`) at every
  gap in the live playlist (ads, reconnects).
- **DVR** — the archive playlist (`media/dvr.rs`),
  which chunks the *source* stream: it has content for ad spans the live
  playlist replaced with ads.  A chunk is whole live segments grouped until it
  reaches `#EXT-X-TARGETDURATION`, so it is a multiple of the live segment's
  length and at least target duration long (10 s for 2 s segments, 12 s for 3 s
  or 6 s segments); only the last chunk is shorter.  The two orientations chunk
  independently and can end a few tens of milliseconds apart.  The DVR owns the canonical file: it writes every
  span the live path cannot record and leaves a **hole** where each live run
  sits; each run is copied into its hole in the background.

The DVR download never waits on a copy, and the live recorder never waits on the
DVR; only the canonical assembly waits, and it waits for a hole, not for the
network.

## Files

| path | role |
| --- | --- |
| `segs`, `index` | canonical; the DVR file, holes filled from runs |
| `live.NNN.segs`, `live.NNN.index` | one pair per live run |
| `../recording.json` | the daemon's recordings only: channel id, login, title |

A run pair is deleted only after its `Run` record is durable, so the source of
every hole is always on disk while the hole is pending.  `--keep-runs` keeps the
pairs instead of deleting them.

## Flow

1. **Live first.** The disk consumer registers immediately with `backlog: true`
   (the last 18 segments, ~36 s) and records **run 0** from `live_start`.  There
   is no discovery wait, no in-memory hold and no arena reservation.
2. **Discovery in parallel.** A DVR URL is probed at 0, 30, 45 and 120 s after the
   recorder starts, and not after that (`media/dvr.rs`): the object is not
   ephemeral, so there is nothing to poll for.  The first chunk cannot exist
   before ~10 s and the measured publication on a fresh broadcast was 26.7 s.  The
   disk waits for the answer rather than for a clock of its own: `Dvr` is *found*,
   or *absent* once the last probe came back empty.  The private DVR is probed in
   the live rendition's own directory (`chunked` for the landscape source), never
   in another one's.
   - No URL: close the current run, **promote** every run into a fresh
     canonical (init, media, then its records rebased) and write the live stream
     directly into the canonical from then on.  A rename only works for a single
     run; a promotion after an ad has several to concatenate, so the general path
     is a copy.  No assembly happens in this mode, so a gap (an ad, a long
     reconnect) cannot be filled: the index simply has no records for it.
     Segments that start before the newest recorded one ends are skipped, because
     a restart replays the live window.
   - URL found: the canonical is the DVR file from now on.
3. **Pre-fill.** The DVR downloader writes `[0, chunk boundary covering
   live_start)` into the canonical, keeping the chunk that crosses `live_start`
   whole.  The live recorder keeps recording run 0.
4. **Runs become holes.** The DVR's position jumps over each live run: it writes
   the whole chunks for the spans not covered by a run (the pre-fill and each ad
   gap), skips the run, and continues at the chunk boundary at the run's end.
   The canonical gets a byte hole of the run's *uncovered middle* in both `segs`
   and `index`; the DVR writes everything after it at the reserved offset.  A run
   that outlasts an ended DVR supplies the end of the broadcast the same way.
5. **Ads.** An ad during the pre-fill ends the current run, the DVR downloads the
   whole chunks covering the ad (content the live playlist never had), the next
   run starts, and the same hole/copy happens for it.  An ad is just a gap: no
   special message and no special record.
6. **Handoff.** When the DVR's position reaches the live playlist's newest
   segment, it tells the live recorder to stop: the last run closes, its hole is
   copied, and the DVR follows the publication edge from then on.  The live
   recorder never resumes on its own; a DVR failure after the handoff ends the
   recording (see *Errors*).
7. **Background copies.** Each run's uncovered middle is copied into its hole
   while the DVR keeps downloading.  Copies are independent of network
   progress and independent of each other.  On Linux the copy is a `splice(2)`
   loop through a 1 MiB pipe, so the bytes never enter userspace and nothing
   is allocated per block; Windows, and any filesystem that rejects splice, use
   the fixed-block read/write loop, which allocates one buffer per copy and
   reuses it.  The detached copy owns a clone of the canonical `segs` handle
   and writes only inside the hole.

## Holes and trimming

The DVR writes **whole chunks only**: a chunk that overlaps a run's edge is
written in full.  Therefore:

- a hole starts and ends on DVR chunk boundaries;
- the run's leading and trailing records outside those boundaries are trimmed
  and are supplied by the DVR's chunks (the DVR downloads them anyway);
- the copy is exactly the run's uncovered middle, `run_len - leading - trailing`,
  i.e. up to two chunks shorter than the run — which is also why it is fast;
- nothing is duplicated and nothing is lost: the DVR supplies the edges, the live
  run supplies the middle;
- times from the two playlists are compared with 100 ms of tolerance (`SEAM_MS`),
  because each rounds the same instant to a millisecond in its own way;
- when the chunk that crosses a run's start is lost, the hole starts at that
  chunk's own start, so the run supplies what it has of it.

The hole's size is computed from the run's index (first to last kept record) when
the run closes, i.e. when the trailing chunk is chosen, and it is reserved in
both the `segs` file (bytes) and the `index` (records) before the DVR writes
anything past it.

## Index v4

`index.hexpat` mirrors this.  Backward compatibility is deliberately dropped: a
v3 index (or any header mismatch) on the target stream is renamed to
`segs.bad-<time>` / `index.bad-<time>`, reported, and the recording starts over.

```
Header { magic: "OZENIKEN", version: u32 = 4, broadcast_id: u64 }
```

| tag | record |
| --- | --- |
| 0 | `Segment { source: u8, sequence: u64, elapsed_ms: u32, pdt_ms: u64, duration_ms: u32, byte_offset: u64, byte_length: u32, hash: u128, flags: u8 }` |
| 1 | `Init { source: u8, counter: u64, byte_offset: u64, byte_length: u32, hash: u128 }` |
| 2 | `Discontinuity { width: u16, height: u16, rate_num: u16, rate_denom: u16 }` — a boundary marker; its position is the information |
| 3 | `Run { run: u32, dst_segs_offset: u64, segs_len: u64, source_segs_offset: u64, source_index_offset: u64, record_len: u32, complete: u8 }` |

`Run.run` is the one field beyond the original table: without it a resume has no
way to name the `live.NNN` pair that backs a pending hole.  It sits immediately
after the tag, so the rest of the layout is unchanged.

- `source`: `0` live, `1` DVR.  Each record stores **its own source's sequence
  number**.  There is no mapping between DVR and live numbering — the
  inconsistencies make it unrecoverable, so nothing tries.
- `pdt_ms` is the absolute `EXT-X-PROGRAM-DATE-TIME` (Unix epoch ms) and is the
  alignment key.  `elapsed_ms` is the playlist's broadcast-relative time (what
  NPT uses).  Both are stored because neither alone is enough: the reader needs
  NPT, and the merge needs an absolute clock.
- `duration_ms` is the record's length, so `end = start + duration` is exact on
  resume and for any reader.
- `hash` is xxh3-128 over the record's bytes; resume uses it to detect a
  half-written tail.
- `flags` bit 0 = muted (Twitch mutes DVR/VOD segments *after* a broadcast ends,
  never during; a resume can race the mute detection, so record it rather than
  skip it.  Detecting it is a TODO; the bit is clear until then).
- No `Gap` record: a successful run/hole leaves no gap, and an unfilled hole is
  visible as a timestamp jump in the index (no records) with zeros in `segs`.
  Ads are announced by the scheduler as an internal `SegmentMessage::Ad` (from
  the `EXTINF` title) and force a run split even when the timestamp jump is
  ambiguous; nothing about the ad is written to the index.
- A run that lies entirely inside one DVR chunk, or one that is abandoned, still
  gets a `Run` marker: zero bytes and zero reserved records in the first case, the
  abandoned run's planned length in the second.  It is `complete`, so it is final,
  and the index stays self-describing about a span it will not fill.
- `Discontinuity` is written when the archive reaches the time of a live
  `#EXT-X-DISCONTINUITY` — before the promoted segment itself, or before the first
  DVR chunk at or past it.  The tag carries no payload, so the time comes from the
  segment that follows it.  It also closes the current run, so a mark always falls
  between two runs and is written before the later one's `Run` marker.  Its geometry fields are reserved (zero): the record's
  position says "the timestamp domain restarts here", and a reader rebuilds codec
  config from the media.
- No live↔DVR sequence field: nothing can populate it and nothing consumes it.

DVR records are ~10 s chunks, live records ~2 s segments; mixed granularity is
accepted, `timestamp`/`pdt` is the ordering key.

### `Run` record

Sits at the start of the reserved index hole and makes the assembly
crash-recoverable without a progress cursor:

- `dst_segs_offset` — where the copied middle goes; new DVR bytes start at
  `dst_segs_offset + segs_len`.
- `segs_len` — bytes in the run's uncovered middle.
- `source_segs_offset` — source offset in `live.NNN.segs`.
- `source_index_offset` — source offset in `live.NNN.index` of the first kept
  record, so the reserved records can be regenerated without rescanning.
- `record_len` — bytes reserved in the canonical index for the rebased records.
- `complete` — 0 pending, 1 done, at a fixed offset for a one-byte flip.

While pending, a reader stops at the marker.  The copy writes the rebased,
renumbered run records into the index hole and the middle bytes into the segs
hole; on completion the segs are fsynced, `complete` is flipped, the index is
fsynced and the run pair deleted (unless `--keep-runs`).

### `Init` records and map changes

An init is a prefix, not a timed segment, so it cannot be trimmed by `pdt`.  The
canonical tracks the **active init hash** (the last top-level `Init` record).
Every insertion point compares the incoming map hash and writes the init only
when it differs:

- **DVR chunk:** before `dst_offset` is taken in `start_fetch`.  The chunk's
  `EXT-X-MAP` (URI + optional `BYTERANGE`) is fetched once and cached; the init
  bytes and `Init` record are written first, so the chunk and everything after
  it shift by the init size.
- **Live run hole:** before the `Run` marker is reserved.  A map change in the
  live playlist closes the current run, so every run has at most one leading
  init.  If its hash differs from the active hash, the init is written first;
  the run's `dst_segs_offset` is after it, and the DVR restart becomes
  `init_len + segs_len`.
- **Promoted live:** the check runs when the `Init` message arrives, which the
  scheduler sends only when the map *URI* changes.  That is the correct trigger:
  HLS requires a map URI's bytes to be stable (a player caches the object and
  never refetches it), so different bytes always come with a different URI.

`Run.segs_len` remains the media middle; the inserted init sits outside the
reserved hole and outside the copied records.  Dedupe is by hash, never by URI:
Twitch's live map is a rotating signed CDN path while the bytes are the same
object as `chunked/init-0.mp4` in the VOD/DVR playlists.  On resume the active
hash is the last top-level `Init`, and every init record's bytes are
hash-verified (there are few), so a torn map is detected rather than played.

## Alignment and the sanity check

- The trim is by `pdt_ms` (a lexer event, below).  PDT is the only absolute clock
  and survives playlist re-chunking; `elapsed_ms` is per-playlist and must not be
  used to align the two sources.
- `pdt - elapsed` is the broadcast's wall-clock origin and should be the same
  constant on both sides.  At every hole boundary compare the DVR chunk's offset
  with the live record's offset; if they differ by more than **1 s**, do not
  merge that hole: notify, leave it zero-filled (sparse), and write no records
  for it, so the archive has an honest hole rather than a silent splice.
- Content hashing at the boundary is unnecessary: the DVR writes the whole
  chunk, so no bytes are ever copied over bytes from the other source.  Segment
  hashes remain for resume integrity only.

## Resume

1. Parse the header.  A mismatch, or an init that fails its hash, sets the pair
   aside (see *Index v4*).
2. Repair a torn tail: verify the xxh3 of the newest `Segment` or `Init`, walking
   back while it fails, then truncate the index after the last record kept and
   `segs` to the end of what the kept records and `Run` markers account for.
   Markers and discontinuities after the newest hashed record stay: a marker is
   only written once what it needs is durable.  Only a mismatch or the end of the
   file counts as torn; any other read error ends the recording without touching
   the files.
3. Pending `Run` → redo it in place: write the rebased records into the index
   hole and the middle bytes into the segs hole, fsync, flip `complete`, delete
   the pair (unless `--keep-runs`).  Later DVR records are left untouched (the
   hole is below them), so a crash during a background copy costs only that
   copy.  A complete `Run` (even an abandoned, zero-filled one) is final; a
   missing source pair turns a pending marker into exactly that abandoned hole.
4. Complete `Run` → delete any leftover run pair unless `--keep-runs`.  The
   records inside it count for the resume time and the active init.  Then collect
   the `live.NNN` pairs that no marker names: runs the DVR had not reached yet.
   They are queued like runs of this session.
5. Decide the mode from the index:
   - DVR records or `Run` markers → continue the DVR from the last record
     (re-chunked or not, matching by `pdt_ms`).  In a real run the URL is found by
     a separate task, so it is *never* present when the recorder starts.  If the
     DVR turns out absent, notify and stop.  DVR → live is deliberately not
     automatic: that would mean a wrong assumption about Twitch.  The live run of
     this session stays on disk for the next resume.
   - Only live records (a promoted live recording) → wait for discovery.  A DVR:
     **rename the canonical pair to a run** (`live.NNN`), start a fresh canonical,
     prefill `[0, live_start)`, and treat the renamed pair as that run.  No DVR:
     append this session's runs to it and go on live-only.
   - No records → as on a first start.

## Errors and notifications

- An error never ends the daemon: the recording stops, syncs what it has, says so,
  and every other pipeline goes on.  Any write error to the canonical or a run ends
  it, a full disk included.
- **A DVR chunk** that fails is fetched up to four times, five seconds apart.
  Early chunks can 403 for good when dropout protection fires often: then skip it,
  notify, leave the gap; recent chunks still work, which is what makes the
  run/hole model viable.
- **A map** that cannot be fetched is retried every five seconds; the DVR waits.
- **No DVR progress** for a minute is reported.  It ends the recording only after
  fifteen minutes, and only when the live side is not recording either, so an
  outage costs what the outage costs.
- **A hole's copy** that fails is retried every 30 s, up to ten times: its source
  and its marker are intact.
- `notify()` is for anything that contradicts the assumptions about Twitch:
  skipped 403s, a PDT/elapsed mismatch, a DVR that stops making progress, a DVR gone on resume, and the disk subsystem stopping.  It must
  not block the reactor: hand it to a channel/task.  `--notify <url>` is a flag
  on `daemon`, not a config field, and the recorder notifies
  whenever it stops for any reason other than being finished.

## Muted segments

DVR playlists only become muted **after the broadcast ends**: a segment such as
`384-muted.ts` carries video but no audio until Twitch restores it. The recorder
only follows live broadcasts today, so non-live (VOD/ended) recording is a
prerequisite for ever reaching this state.

The index reserves `flags` bit 0 for muted, but the bit is clear until detection
exists. Detection runs at DVR fetch time and tries, in order:

1. strip the `-muted` suffix from the segment URL (`384-muted.ts` → `384.ts`)
   and fetch that;
2. if that fails, try the `audio_only` playlist;
3. if that fails, try the 360p variant, then 160p, and extract the audio from
   those segments — lower quality, but it keeps an audio track in the archive.

The `ertmpaudio1` rendition parsed from `com.amazon.ivs.unavailable-media` is
always withheld in the *live* master; a VOD/ended master is the likely place for
it to become reachable, so the `audio_only` rung should reuse that parsed
variant rather than grow a second path.

## Twitch quirks the format has to absorb

- **The trailing live entry claims a second that has no media.** When Twitch
  closes a live playlist it appends an entry with `#EXTINF:1.000` whose body is a
  single 8-byte `skip` box, and it adds that second to its own
  `#EXT-X-TWITCH-TOTAL-SECS`.  The DVR does not: measured on a 45.301 s
  broadcast, the closing live playlist said 46.301 s.  `MIN_FRAGMENT_BYTES`
  drops a fragment smaller than a `moof`/`mdat` pair, so the index never claims
  time the DVR cannot fill.
- **`pdt - elapsed` is the only clock to trust.** The manifest's PDT is on
  Twitch's clock and the box was within a second of it, but the PDT appears on a
  segment up to seconds before the notification; `pdt - elapsed` is
  broadcast-relative and agrees between live and DVR to the millisecond.

## Daemon

- `recordDir` applies to daemon streams: one folder per channel, named with its
  ID, and in it one per broadcast (`<recordDir>/<channel id>/<broadcast
  id>/<variant>/`), several recorders at once.  Until 2026-12-30 the broadcast's
  folder was in `recordDir` itself.  What was recorded there stays there, is
  listed, played and deleted for its age like the rest, and a broadcast that
  began there goes on there (`storage.rs`, `broadcasts` and `broadcast_folder`).
- Changing `recordDir` affects the next recording only, so one broadcast is never
  split across two directories.  A channel's `rules.folder` takes its place for
  that channel.
- `recording.quality`, or a channel's `rules.quality`, caps the height that
  "record when live" records.  Record once names its own.
- `recording.keep`, or a channel's `rules.keep`, deletes a broadcast that many
  days after its files last changed (`storage.rs`).  It looks ten minutes after
  a start or a changed rule, then every hour.  Only a folder with a
  `recording.json` is ever deleted, and only the files a recorder names, so
  recordings from before that file existed stay.  So does one with `keep` in its
  `recording.json`, in every quality.
- `recording.minFreeGb` stops the recordings of a folder whose disk has less
  than that free, looked at every 20 s, and shows an error.  The channel's next
  broadcast is tried again.
- `recordDualFormat` records *both* orientations of a dual-format broadcast: the
  primary recording is the best variant as always, and the other orientation is
  a second pipeline keyed by that variant's id (`1080p-portrait`). A
  channel's `rules.verticalCopy` goes before it.  It only ever adds a recording: a single-format
  broadcast is recorded whichever orientation it carries, portrait included, so
  the toggle cannot cause a portrait-only channel to be skipped.  The second
  pipeline is started when the primary recording starts and stopped with it,
  unless a viewer asked for that quality directly.
- A recording keeps the stream entry alive (its URLs stored), but it does **not** keep the live manifest
  poller alive by itself: the poller may pause once the pre-fill is finished and
  nobody is watching.  It may **not** pause while the pre-fill is incomplete, so a
  no-DVR recording keeps the poller alive for its whole life (and that is the
  only way it can keep recording).
- After the handoff the recording is DVR-only, so a paused poller costs the
  archive nothing.

## Playing a recording

`disk/library.rs` reads what the recorder wrote. `list` walks both layouts for the
past recordings. One in a channel's folder is that channel's, also without a
`recording.json`; one that has neither names no channel.
The daemon reads the media and sends it over the normal media lane
(`notes/riffle.md`, "Past lanes"), so the window never needs the files, which
may be on another machine.

- The index is read once, when the recording is opened. What is still recorded is
  not in the list: watch the live stream and seek back.
- An open recording is a list of pieces (`segs` file, extent, broadcast time, init),
  the runs that were never merged included, in time order.
- A hole that was never filled is skipped, not waited for. The pieces keep their
  broadcast time, so the seek bar shows the jump.
- A segment that can't be read or demuxed is skipped with a warning. A recording
  whose files are gone is an error the Watch page shows.

## Managing recordings

The window asks (`KeepRecording`, `DeleteRecording`) and the daemon changes the disk,
one change after another (`Schedule.changes`). `Update::RecordingsChanged` then has every
window ask for the list again; the sweep sends it too.

- Keeping writes `keep` into `recording.json`. Without that file there is nothing to
  write, and the recording is never cleaned up anyway. No longer keeping starts the
  sweep's ten minutes again, so a recording whose time is long over doesn't go at once.
- Deleting takes one quality, and the broadcast's folder with the last one. Only the
  files a recorder names go, the indexes last, so what a crash leaves is still listed. A
  broadcast that is still recorded is refused.

## Saving a part

`media/part.rs` cuts a part of a recording into an MP4 without encoding anything again,
and `media/mp4.rs` writes the file. The daemon has the recording and the window's PC gets
the file, so it goes over the connection: `CutPart` opens it, each `ReadPart` answers with
the next 256 KiB at most, and none is the end. `crates/ui/src/part.rs` writes them to
`Videos/Siphon`, as `.mp4.part` until it is whole.

- The file is made front to back: a `mdat` for about each second, the `moov` last. Neither
  side holds the media in memory, only the tables.
- It begins at the keyframe before the start. An edit list hides what comes before the
  start and after the end, so players show the exact part.
- Picture and sound share one offset from the container clock to the file's. The audio
  track's clock is its sample rate: with 90 kHz, FFmpeg cut the sound in the wrong place.
- A hole takes no time in the file: what follows it comes right after what was before.

## Testing

- Unit: the v4 bytes; whole recordings against a scripted live side and DVR
  (holes, lost chunks, restarts, a tail past the DVR); the hole arithmetic (`run_len - leading - trailing`), the
  trim by `pdt_ms`, the copy transform (rebase `byte_offset`, renumber `Init`
  counters), `Run` recovery, discontinuity placement (a mark is written only once
  the archive's time reaches it).
- **Mock integration:** `SPEED=1`, join at a non-zero offset (`START_MS`),
  kill and restart the client; assert the canonical index is contiguous and
  monotonic, every pending `Run` was completed, and the run pairs are gone (or
  kept with `--keep-runs`).  `NO_DVR=1` exercises the promotion path.  Checked
  with prefill + hole copies, a mid-prefill kill + restart, and a promoted-live
  restart with the DVR back on.
- **Late join against a waiting daemon:** `scripts/test-late-join-dvr.sh`
  automates the common case — the daemon is already running (recording armed)
  when a broadcast that is already `START_MS` old appears, past the 30 s live
  window, with the DVR playlist additionally held back by `DVR_LAG_MS` of
  simulated publish delay. It polls `scripts/check-recording-index.py` until
  the canonical index starts at elapsed 0 with no holes, then re-verifies
  after stopping the daemon. Discovery probes at 0/30/45/120 s bound how late
  a publish can land and still backfill.
- **fMP4 maps:** a local mock serving an `EXT-X-MAP` live playlist and a DVR
  playlist with a different map produced the expected canonical order: DVR init
  A at 0, live init B before the `Run` marker (`Run.dst = B.offset + B.len`),
  then DVR init A again at the resume point.  With identical maps there is one
  init at 0 and the `Run` is preceded by a normal segment.  The real 1440p HEVC
  broadcast checked earlier has the same 1218-byte init
  (`sha256 082d5b2e…786f0c6`) on live, public VOD and private DVR, so its hole
  copies insert nothing.
- `ffprobe` the `segs`; `cargo +nightly miri test -p daemon` for the
  arena/spool changes.

## Deferred

- **Disk-backed seeking in a live stream**: a finished recording plays from disk, a
  live stream that is also recorded still fetches from Twitch.  Reading the
  index/`segs` there would let the DVR timeline refresh stop.
- **Non-live (VOD/ended) recording**: the recorder follows live broadcasts only;
  this is the prerequisite for the muted-segment path above, since DVR
  playlists only go muted once the broadcast has ended.
- **Muted-segment detection**: set `flags` bit 0 via the unmute ladder in
  "Muted segments" above.  After the current round of work.
- DVR → live automatic fallback (deliberately manual).

## Rejected alternatives

- **`copy_file_range` / reflink for a hole fill**: the hole's two ends are sums
  of packed record lengths, so `src_off ≢ dst_off (mod 4096)`; btrfs and XFS
  only clone when the source offset, the destination offset and the length are
  block-aligned, and they refuse otherwise. `copy_file_range` hides that by
  falling back to `do_splice_direct` — an internal pipe copy — so the clone can
  never fire here and the call is just the splice loop without an owned pipe.
- **Merging at the DVR's published edge**: re-downloads the live window.
- **Truncating the live tail to avoid a copy**: loses recorded bytes; the whole
  DVR chunk is written and the run's edges are trimmed instead.
- **Content hashing at a hole boundary**: nothing overlaps, so there is nothing
  to compare; the elapsed/PDT check catches a wrong alignment.
- **Chained part files**: every reader would have to follow the chain; one
  canonical file is the point.
- **A `Gap` record**: no gaps are produced; an unfilled hole is a timestamp jump.
- **Mapping DVR sequence numbers to live ones**: the numbering is inconsistent;
  store each source's own number and never convert.
- **An `Ad` record in the index**: the timestamp jump still identifies the gap,
  and the DVR supplies its content. The internal `SegmentMessage::Ad` is only a
  run-split signal, not a persisted record.
- **Waiting for DVR discovery before recording**: the live recording must start
  immediately in case no URL ever arrives.
