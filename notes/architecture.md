# Architecture

Status: implemented. This is the detail behind `AGENTS.md`'s one-line module
list: the pipeline, the scheduler, the downloader, the daemon and the
listeners. The arena/spool rationale is in the `arena.rs`/`spool.rs` module
docs; the HTTP, TS and disk details have their own notes
(`tls-client-api.md`, `ts-demux.md`, `disk-complete-recording.md`), and the
registry's own is `daemon-mode.md`.

## One thread

`#[compio::main]` starts a single-threaded completion reactor. Every component
is a task on that thread: there are no locks, no atomics and no `Send` bounds,
and `!Send` futures are intentional (`clippy::future_not_send` is allowed
crate-wide). The driver owns the threads (IOCP on Windows, io_uring on Linux).

## The daemon loop

`app.rs` has the loop and `App`, which owns the state; the handlers are `impl App`
blocks in one file per part: `app/conns.rs` (admin connections), `app/requests.rs`,
`app/lanes.rs`, `app/channels.rs`, `app/jobs.rs`, `app/save.rs` and
`app/telemetry.rs`. A part with state of its own keeps it in a struct that is one
field of `App`. Everything that owns state runs in one loop: config, channels, the
stream registry, the admin connections, Hermes, chat, points and timers. Only
what has a life of its own is a task: a stream's scheduler, `Dvr`, disk recorder
and lane producers, the downloader workers, HTTP requests. Tasks report back as a
`JobDone` on a queue or through the bus, never by touching the loop's state.
Because there is one owner, `snapshot` is a plain function: no reply channel, no
timeout.

The loop waits in one place, its select. What handles an event is a plain `fn`,
not an `async fn`, so nothing in it can wait for a disk or a socket: a file or a
request that a handler needs goes into a job, and the rest of the work into the
handler of its `JobDone`. Files that more than one job writes, the credentials
and the trust files, go through an `InOrder`.

- **Sockets.** Each pass selects, sockets first, over the reads of Hermes (and
  its replacement while one is swapped in), chat, 7TV and BTTV, then a
  `FuturesUnordered` of connection reads and writes, jobs and the bus wake, then
  one deadline. The sockets are not in the set because one `WsStream` serves both
  directions.
- **Sends do not wait.** `WsStream::send_text` queues a frame, and the next
  `next_text()`, which every pass polls, writes it out before it reads. A write
  that fails or takes longer than `IO_TIMEOUT` is an error of that read, so there
  is one path for a lost socket. `close` finishes in a task of its own.
- **Reads must be cancel-safe.** Whenever another branch wins, the loop drops
  `next_text()`. The transport read therefore lives in the `WsStream`, and a
  frame is consumed only once it is whole. Otherwise a dropped TLS read loses its
  bytes, the next frame is garbage and the socket reconnects.
- **Connections** are slots in the loop, each with at most one read and one write
  in flight. Those operations own the stream half and the buffer and hand both
  back, so nothing is borrowed across an `.await`. `riffle.md` ("Ordering and
  backpressure") has the bus and the overflow rule.
- **Slow requests.** Opening a lane and seeking resolve the channel and read the
  archive in a task. `JobDone::Lane` brings the answer back with the
  connection's id and the request's. What the client asks of the same lane
  meanwhile waits in `Conn::lane_work`; a close, or a client that leaves, ends
  the work.
- **Timers.** There is no tick. The loop sleeps until the nearest deadline
  (`next_deadline`), at most a minute, and checks for due ones on every pass,
  whichever event won it: a loop that always has another event ready would
  otherwise never reach its timer. Telemetry has a deadline only while a UI is
  connected.
- **Hermes liveness.** HTTP reads keep `IO_TIMEOUT`; the upgraded WebSocket
  relies on missed keepalives instead (`HERMES_KEEPALIVE_MISSES`). Of the
  subscription errors, ERR001, ERR002 and SUB006 are retried, SUB004 adopts the
  subscription that already exists, and the rest are marked rejected.
- **`--debug`** only points the endpoints at `servermock`. It changes no
  behavior and is compiled out of release builds.

## Pipeline

`play` and `daemon` build one `Stream` per variant:

```
manifest poll (scheduler) ──► downloader queue ──► spool ──► consumers
       │                                             ├─ Riffle media lane
       └─ variant resolution (GQL + usher)           └─ disk recorder
```

The scheduler polls the media playlist, parses Twitch's tags, dispatches
segment/prefetch/init fetches and fans the resulting spools out to registered
consumers. A consumer registers over a channel and owns a bounded
`Sender<SegmentMessage>`; the queue bound is the lag policy (a full queue can
drop the consumer or, for a lossy consumer such as a media lane, one message).

A Riffle media lane is the consumer that a viewer is
(`media::lane`, `notes/riffle.md` "The media lane"): one producer task per lane
demuxes each spool and packs access units into QUIC datagrams, and the
connection's one sender drains audio and edge-lane traffic first. It re-registers
whenever the push rule pauses it, so a lane holds a reader only while it reads.

## `scheduler.rs`

- One manifest poll per iteration; the manifest is fetched through the shared
  `Client` and parsed by `playlist.rs`.
- `reload` parses the whole playlist before it applies any of it: media
  sequence, init, discontinuity, checkpoints, media, prefetch. A playlist that
  does not arrive or parse therefore changes nothing; only a failure while
  dispatching resets the window. `segment_tail` is the next undispatched
  sequence; ads consume a sequence number but are never fetched.
- A playlist that answers 403/404/410 for `PLAYLIST_GONE_AFTER` ends the stream,
  for a broadcast whose `#EXT-X-ENDLIST` was missed.
- `#EXT-X-DISCONTINUITY` travels as a flag on the segment it precedes, so it
  applies once however long the tag stays listed. `SegmentMessage::Discontinuity`
  is only the scheduler starting over.
- Fetch URLs are shared as `Rc<str>` between the fetch message and the prefetch
  entry; a prefetched segment is dispatched from its spool instead of being
  fetched again, unless that download failed.
- Consumer registration is also the life signal: when the last registration
  sender is gone and the channel is empty, the scheduler returns instead of
  waiting for a consumer that can never arrive.
- `variant.rs` resolves the master playlist through Twitch GQL + usher;
  `utils::query_string` percent-encodes the signed usher URL.

## `downloader.rs`

`constants::DOWNLOAD_TASKS` worker tasks pull `FetchRequest`s from a bounded
queue and stream the body into the segment's spool. `Writer::finish` marks a whole
segment; a writer dropped without it leaves the reader reporting `is_failed`. Retries back off
only while the spool is still empty: retrying after bytes were written would
append a second copy onto the same segment.

## `registry.rs`

The stream registry behind `daemon` mode; `daemon-mode.md` has the lifecycle,
URI and resolver. In short: one
global `Client`, `ArenaSet` and downloader queue; a pipeline serves one quality of
one broadcast, and lanes and the disk recorder are its consumers. There is no stream cap and no eviction: the arena bounds memory, and a
missing slot fails one segment (`ArenaFull`) instead of aborting.

A followed channel is one row with `record: bool`, `stopped: Option<broadcast
id>` and the lazily fetched variant data. `monitors`, `once` and `suppressed` are
gone: `record` is the persisted intent, a one-shot recording is just a pipeline
that starts now, and Stop latches the broadcast id so it cannot survive a
restream. With a recording directory set a recording keeps its stream entry
after the last viewer leaves; the registry releases it when the recorder
finishes. `recordDualFormat` adds a second pipeline for the other orientation,
keyed by its variant id, started and stopped with the primary recording.

## `disk/`

A recording directory records one complete, ad-free archive per broadcast:
`<dir>/<stream_id>/<variant>/{segs,index}` — the variant is a directory because a
dual-format broadcast can be recorded in both orientations.  Live segments are recorded immediately into
numbered runs, the DVR playlist fills the pre-join span and every ad gap, and
each run's uncovered middle is copied into a reserved hole; see
`disk-complete-recording.md` for the file format, the hole arithmetic and the
resume repair.  The DVR fetch and the copies run as their own tasks, so neither
source ever waits on the other; only the canonical assembly waits for a hole,
never for the network.

## Listeners

- The admin endpoint is a named pipe on Windows and a Unix socket elsewhere, so it
  is never reachable from the network.
- QUIC binds exactly the addresses in `network.listen`. It is empty by default, so
  a local install has no network listener.
