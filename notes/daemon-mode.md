# Daemon mode

Status: implemented (`registry.rs`, the Riffle control plane).

## Goal

One long-lived daemon; the stream is chosen by the control plane — a
`StreamOpen` carrying a `StreamKey`. Nothing remote is fetched at startup: no
GQL, no variant resolution, no DVR discovery, no scheduler. Startup is: tracing,
the claim on the admin endpoint, `Client`, one `ArenaSet`, the downloader workers,
the remote listeners.

A `config.json` that cannot be read, or that a newer Siphon wrote, is moved to
`config.json.bad` and the UI shows where it went. The daemon then runs on a new
one. `config/file.rs` holds every form the file has had and turns it into the
`Config` the rest of the code knows; the hex spelling of ids, zeros that mean
"none" and missing fields stay in there. `daemon.log` moves to `daemon.log.old` when it passes 4 MiB, at startup and
while running.

## CLI

`daemon daemon [--admin <endpoint>] [--no-admin] [--output <dir>] [--notify <url>]
[--keep-runs]`. The admin endpoint defaults to the per-app pipe/socket. There is
no address to bind: a remote listener exists only when `network.listen` is set in
the config, and it is empty — no network surface — by default. There is no stream
limit (`--max-streams` went with RTSP). `pair` opens the window that approves a
remote client's certificate.

## Stream key

`StreamKey { channel, quality }`

- `channel` is the Twitch **channel id**, not the login: the daemon owns the
  login↔id mapping (`config.channels[].id`), the pipeline is keyed by
  `(channel id, quality)`, and a login the daemon cannot resolve is `NotFound`.
  The registry's channel rows are keyed by id too. The stored login is only a
  cache, for the Twitch requests that take no id (playback token, points
  context, private DVR, IRC). A channel can be renamed on Twitch: any GQL answer
  that shows another login replaces the stored one, on disk too. A request whose
  answer is empty or names another channel id reads the channel by its id and
  tries once more with the login it has now.
- `quality` is a `STABLE-VARIANT-ID` (`chunked`, `720p60`, `audio_only`, ...).
  Missing means the first variant; an id the master playlist does not carry is a
  `BadRequest` naming the login.

## Resolution and lifetime

A pipeline (`StreamRuntime`) serves one `(channel id, quality)` of one broadcast.

1. A channel is resolved with one GQL and usher round trip, and what that
   returns (broadcast id, variants) is shared by every quality while the channel
   has a pipeline. It is dropped with the last pipeline, on `stream-down`, when
   the playlist ends, and when the playback token changes, because the list
   depends on the account. "Is offline" is said only when the edge says so (an
   empty master, or a 404); any other failure is "couldn't resolve".
2. A recording resolves in its own task and continues from a `registry::Job`, so
   the loop does not wait for it. It asks again every `RESOLVE_RETRY` while the
   master lists no video (the first one of a broadcast may have only the audio)
   or still names the broadcast that just ended.
3. The variant is picked by id and gets its own `WakeSet`, consumer-registration
   channel, `Dvr` and scheduler task.
4. A lane claims the runtime with `attach`; a key already attached takes a second
   claim instead of spawning a second pipeline. The lane set itself is per
   connection.
5. **The last consumer drops the pipeline**: no lane, and nothing recording. The
   record preference does not keep one alive. `StreamRuntime::stop` stops the
   `Dvr` and the disk output and drops the registration sender; the scheduler
   sees its consumer gone and returns.
6. When the playlist ends the runtime is marked ended: nobody can join it, but it
   stays while its recorder copies the end of the broadcast from the DVR. The next
   broadcast gets a runtime of its own next to it, so two can share a
   `(channel id, quality)` for a while.
7. A recorder that was stopped is still writing until it has closed its files. A
   new recording of the same broadcast and variant waits for it
   (`Consumers::waiting`): two recorders in one directory would overwrite each
   other.
8. A followed channel keeps its row. An entry created by an ad-hoc request for an
   unfollowed channel is dropped with its last pipeline. There is no expiry timer.
   A channel that is open without being followed (`visits.rs`) has a row, its
   Hermes topics and an entry until the last connection that opened it leaves. It
   is never in the config and raises no notifications.

## Sharing

- Global: `Client`, one `ArenaSet` (already sized as a pool), the downloader
  queue, the admin listener (and the QUIC listener when `network.listen` is set).
- Per channel: login, title, variant list.
- Per stream (one variant): scheduler, `Dvr`, `StreamRuntime`, `WakeSet`, the
  consumer-registration channel, stop flags.

`Dvr` is per variant, not per channel: it stores the chosen `live_variant` and
resolves that variant's archive media playlist. That playlist lists the whole
broadcast, so it is fetched every five minutes, and every ten seconds only while
something holds a `Following`: a recording, a lane that plays from the archive, a
seek to before the live window. The first `Following` fetches it at once, and a
seek past its end waits for that.

## Capacity

- No cap, no eviction. `SEGMENT_SLOTS_MAX` bounds one spool, the arena bounds the
  process, and a failed allocation is one failed segment (`ArenaFull`).
- A runtime is created by `StreamOpen`, by `record` on a live channel, by
  `RecordOnce`, or by the record preference (`monitor_live`); it goes away when
  the last lane leaves and nothing is recording.
- The fixed per-stream cost is the manifest poll (and, while somebody reads, the
  segment fetches). A parked scheduler does neither, so a recording-only stream
  costs the DVR refresh rate.

## Naming

`StreamRuntime` is one variant's pipeline; "broadcast" keeps its meaning from
`AGENTS.md`: one channel's live stream.

## Gotchas

The media path has its own traps in `riffle.md`; these are the ones that live in
this layer.

- A consumer unregisters only on a closed channel: "full" is not "closed"
  (`AGENTS.md` rule 2). The lane registers lossy, so a full queue drops the
  individual message instead of disconnecting, and `MAX_CONSUMER_LAG` only bites
  a strict consumer.
- Never block the reactor. Every send on the media path is `try_send` or an
  `AsyncSender`; a blocking send parks the only thread, so the task that would
  free the slot can never be polled.
- Debug mode resolves every login to the mock playlist, so an unknown channel
  cannot be exercised offline.

## Open questions

- Per-stream spans for tracing (the scheduler/media spans are currently
  stream-agnostic). Approved; the formatter must also print span context for
  the fields to appear in `daemon.log`.

Decided: no per-stream or global arena cap. Slots are bounded per spool
(`SEGMENT_SLOTS_MAX`, `DVR_SLOTS_MAX`); adding a reservation would be accounting
over that pool, not preallocation, and is not worth the plumbing.
