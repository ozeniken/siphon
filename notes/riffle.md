# Riffle: the daemon↔UI protocol

Status: Part I is designed and the **media lane is built** — the per-connection
state machine behind `StreamOpen`/`StreamUpdate`/`StreamClose`/`StreamSeek`, the
playhead estimate, the `LaneView` rows, and the path that actually pushes media:
one producer task per lane demuxes the pipeline's segments, packs access units
into objects and hands them to one datagram sender per connection, which drains
audio and edge-lane traffic first. The UI's receive half reassembles those
datagrams into whole access units and counts what it loses. Seek and an absolute
join are GOP-aligned from the retained window (a live open starts at the next
published segment). The UI decodes and plays them (`video-decode.md`). What is
*not* built yet: the best-effort live join that starts a GOP back and runs above
1× (the daemon does not pace above 1×), and the zero-copy pipe path. Parts II and III are implemented, and so is the
**QUIC carrier for the control plane**: self-signed certificates on both sides, a
pin per key, mutual authentication against `peers.json` and the typed-code
pairing that fills it. The ALPN is `riffle/1`.
It is one protocol: the RPC is the control plane (`Class::Control`) and media is
the same framing with media classes, over a carrier that can lose datagrams.

Part I is the transport and the media model. Part II is the control plane the
daemon and UI already speak. Part III is the UI's presentation path.

## Why not RTSP

RTSP/RTP is built for a client across a network: SDP negotiation, a session state
machine, RTP timestamps mapped to NTP, sender reports and a jitter buffer. It also
splits each access unit into datagrams that the UI has to put back together. The
UI wants one thing: the next access unit, or an older one when it is behind.

## Two carriers, one transport

| carrier | when | what it gives |
|---|---|---|
| pipe / domain socket | same machine | reliable ordered bytes, no loss, no reorder |
| QUIC over UDP | any other machine | streams + DATAGRAM, ACKs, pacing, congestion control, PMTU |

`compio-quic` 0.8.x (quinn-proto 0.11 + rustls 0.23) on the compio reactor,
pinned. The pipe is not the second-class path — it is the fast one, and the only
one that can hand over arena slots.

The datagram channel is what media rides on over QUIC: `quic::Datagrams`
(`session.datagrams()`) sends, receives and reports the payload budget, and both
endpoints advertise DATAGRAM in their `TransportConfig`
(`max_datagram_frame_size` derived from a 256 KiB receive buffer, so 65535 on the
wire). `max_size()` is quinn's per-path budget — the peer's parameter and the
current MTU, minus the DATAGRAM frame header and the QUIC/IP overhead — 1162
bytes on loopback after a default handshake. **The packer is driven by that
number, never by a constant**: `media::wire::Packer` is built from it and
re-reads it per segment, because it moves with PMTU discovery, and the
loopback figure is below the 1200-byte reference `DATAGRAM_BUDGET` (a fragment
sized from 1200 is refused by the carrier as `TooLarge`). `send` copies the
payload because quinn frees it only after transmission; `TooLarge` carries the
size and the budget, `Unsupported` means the peer never advertised DATAGRAM,
`Closed` means the connection is gone. A QUIC `Client` keeps the same handle
(`Client::datagrams()`), so the control stream and the media lane share one
connection.

**The pipe carries media on the same connection as the control plane.** Both
carriers use one frame — `u32` payload length, a one-byte class, then the
payload (`riffle::codec`) — where class 0 is a `postcard` control message and
class 1 is one object in the datagram form. On the pipe the daemon's media sender appends class-1 frames to the
connection's own out buffer, the one `Conn::push` writes control frames into, so
one writer carries both and there is no second ordering to keep. Media stops at
half of `MAX_OUT`, so a lane can never be why a connection overflows and loses
its control frames; the sender asks the loop to write through `PipeSignal`
rather than waiting for the next tick, and `MediaSender::resume` lets it refill
once the loop has swapped the buffer into a write. `resume` sets a retry flag
as well as waking: a frame the carrier had no room for is held outside the
queues, invisible to the sender task's park latch, so a bare wake re-parks it
forever — measured as a lane wedged after the first full out buffer (frames
frozen while the scheduler dropped segments for a lagging consumer).

The datagram path is still the only one for a remote client, and `NoMediaCarrier`
is now only the QUIC peer that never advertised DATAGRAM. The zero-copy pipe
path — a frame naming an arena slot instead of a byte range — is still a later
task; today's pipe frame is a copy, and a local one.

## The media lane

Two tasks per connection, and the split is what makes priority decidable in one
place:

- **a lane producer** per attached lane (`media::lane::LaneProducer`) registers
  as a spool consumer, reads each published segment into a reusable buffer,
  demuxes it with `SegmentSource` (TS or fMP4, detected from the bytes; fMP4
  uses the `EXT-X-MAP` init segment the scheduler delivers as
  `SegmentMessage::Init`), packs each access unit with a `Packer` and offers the
  fragments to the sender. One demuxer and one packer per lane, so the MPEG-TS
  PMT, the fMP4 running decode time and the object ids are per lane.
- **one media sender** per connection (`media::lane::MediaSender`) owns the
  carrier — the `Datagrams` handle over QUIC, the connection's out buffer on the
  pipe — and two bounded queues. Everything that sends media goes through it, so
  the ordering is in one place: `high` (audio, and video from a lane at the edge)
  is looked at before every datagram taken from `low` (video from a lane that is
  catching up). The task ends with the last producer and the connection. A
  caught-up burst fills a queue, and the producer waits for room rather than
  dropping: a fragment of a keyframe is not cheaper than the whole access unit,
  it is a broken picture. On the pipe the sender writes class-1 frames straight
  into `Conn::out` until media holds half of `MAX_OUT`, then holds the frame and
  waits — so control frames are never behind a picture, and nothing is dropped.
  `PipeSignal` wakes the loop, which is the only writer, to arm the write.

`StreamOpen` over either carrier attaches the pipeline, spawns the producer and
starts the sender lazily; `StreamClose`, a closed connection and
`Registry::detach` stop both. A producer stops when its segment channel closes, which is the same signal
the scheduler sees: a closed consumer, never a full one.

Only elementary stream crosses either carrier. No MPEG-TS, no fMP4: containers
exist on disk and inside the fetch path only. The demuxer is incremental and
emits an access unit as soon as the AU is complete, never waiting for a whole
segment. The AU is the atomic unit; within one, the transport fragments at
~1200 bytes.

## Connection, lane, object

- **connection** — one per UI. Control and media share it; QUIC multiplexing
  removes the head-of-line blocking that argued for a second one.
- **lane** — one per watched stream, unlimited. A lane is a reader position and a
  rate, not a queue.
- **object** — one access unit or one audio frame. The unit the flags apply to.

### One header

Datagram: 20 B, ~1.7% of a 1200-byte payload.

```
u8 class | u16 lane | u8 flags | u64 obj_id | u32 total_len | u32 frag_offset | payload
```

A pipe or control-stream frame is `u32 payload_len | u8 frame_class | payload`:
five bytes of framing, then the same object bytes as a datagram's payload
(frame class 1) or a `postcard` message (class 0). So an object on the pipe is
25 B of framing rather than 20. `lane` is
what a QUIC DATAGRAM frame has none of: the frame carries no stream association,
so the header names the lane. A lane's number is the same one its `obj_id` range is seeded from. `obj_id` is monotonic
per lane for the life of the connection and **never reset**, so a seek needs no
epoch field and "drop if `obj_id <= last_delivered`" survives one. `flags` has
one bit, `keyframe`; `total_len` tells which fragment is the last.

The header carries no timestamp, so a media object's payload opens with one:
`pts` then `dts`, two big-endian `i64`s in the track's own timescale (the one
`StreamConfig` carries — 90 kHz for MPEG-TS, the `mdhd` timescale for fMP4).
The 16 bytes count toward `total_len` and fragment like any other payload
byte, so they arrive with the access unit they time and the header needs no
field for it.

### Policy, not delivery classes

Reliability and ordering are per object, not per connection.

| class | retransmit incomplete | cross-object | note |
|---|---|---|---|
| video AU | no | newer replaces older | datamosh on loss |
| audio frame | no — sent twice | newer replaces older | absolute priority in the lane |
| control, acks | yes | ordered | bidi stream 0 |
| state update | yes | newer replaces older | coalesced before it is sent |

That is the whole taxonomy. Neither "reliable unordered" nor "unreliable ordered"
needs to exist as a delivery class: order *inside* an object is free, and order
*between* objects follows from `obj_id`.

## Push, not pull

The daemon pushes; a UI cannot ask for what has not been sent. It reports where
it is:

```
StreamPlayback { position, rate, buffer_ms }    // on change, plus a 5 s heartbeat
```

The daemon keeps one estimate — reported position advanced by rate and elapsed
time — and pushes while

```
sent_position < predicted_playhead + buffer_ms
```

and never faster than data exists. That single rule produces all three
behaviors:

- **at the edge** — "data exists" is the binding constraint, so AUs leave as the
  demuxer emits them. Chunk by chunk, no lookahead, no added latency.
- **below 1×** — the playhead falls behind, `sent_position` runs ahead until the
  buffer is full, and the daemon stops reading until it catches up.
- **a DVR seek** — it fills `buffer_ms` forward from the seek point.

`buffer_ms` clamps to 0–120 s, and is **the client's RAM**: the daemon retains
nothing per lane. The UI sends 0 — forward on arrival, the local-socket
`cache-pause=no` path. With 0 the push rule is disabled (`may_send` always true)
and the producer never pauses; the client's audio clock paces playback at 1× and
the daemon simply turns fetched segments into access units as they arrive. The
5 s heartbeat still reports the consumed position for lane state and supersede,
and exists for clock drift between the two estimates, not for liveness — a stall
at the edge is already known to the daemon, because it has nothing more to send.

A paused stream goes on receiving for 5 s, which the player holds, so that a short
pause ends at once. After that the UI reports `buffer_ms` 1 with the position it
stopped at, which stops the producer, and playing on is a seek to that position.

There is no credit protocol and no window on the wire. This rule *is* the flow
control, which is also why "unlimited lanes" is cheap on the daemon side.

### How it is enforced

`sent_position` is per lane and per track, in broadcast milliseconds: the media
timestamp of the last access unit handed to the carrier, with the container's
clock mapped onto the playlist's by a per-track offset taken from the first
access unit seen. The producer checks the rule before every access unit, and when
it fails there is no queue to fill: the rest of the segment is dropped and the
lane pauses **without** tearing its registration down — incoming segment
messages are drained and dropped while paused (Init/discontinuity still
apply), so the scheduler never sees an empty reader set mid-pause. (Closing
the registration instead let the scheduler park and clear its window on
every pause, and each resume restarted from the edge with a pts gap and
seconds of fetch latency: measured ~15–20 s supply freezes at lane open.)
It waits on a computed deadline (capped at 500 ms, so a `StreamUpdate` is
noticed), then re-registers with the retained window — the new
registration is adopted before the old one closes, for the same reason —
because a lane that was paused is behind by construction. Access units it
already sent are recognized and skipped, so the replay neither duplicates
nor counts as loss.

That is why `LaneState::Paused` is real now: it is a lane whose producer has
pushed the whole buffer and is waiting, which is exactly what
`LaneHandle::buffered_ahead_ms` says once it reaches `buffer_ms`. `Starved` still outranks it.

## Video: unreliable ordered, and it never gives up

Drops are whole AUs. A truncated AU is not a broken picture, it is a broken
bitstream — CABAC desync, garbage, or a hard error.

On loss the UI keeps decoding against a stale reference and lets the picture
smear: it does not freeze and does not flush. Concretely, `AV_EF_EXPLODE` off,
`FF_EC_GUESS_MVS | FF_EC_DEBLOCK` on, and **no** `avcodec_flush_buffers`. At
Twitch's ~2 s GOP a smear heals itself within a GOP, and live Twitch has no
keyframe-request API anyway, so gating on the next IDR buys a freeze and nothing
else.

There is no drift threshold. The picture may look wrong for a while after a bad
patch and recovers at the next IDR.

Keyframes are one `keyframe` bit — the same fact `AV_PKT_FLAG_KEY` carries, set on
any IRAP including HEVC CRA. The UI drops RASL pictures itself when it starts at a
CRA; the transport does not model IDR vs CRA vs BLA.

### The supersede drop, as built

An access unit more than a moment behind the playhead is skipped whole and
counted: `dropped_video` in `LaneView`. The margin is one
second — an AU that just went by is the one the client is about to present, so
dropping it would stutter far more often than it saves a byte, and one second of
slack covers a report interval and a segment's jitter. Nothing else is trimmed:
an object is shipped or not shipped. A `Live` report anchors the estimate one
`buffer_ms` behind the live edge (the client consumes from the tail of its
buffer, not at the edge), and never moves it backward: the window's edge can
lag what the producer already sent, and re-anchoring to it directly would jump
the playhead past unsent access units — measured at 540 video AUs dropped at
the first heartbeat before this fix. The estimate is also seeded from the
producer's own sent frontier (one buffer behind it) before that max, so a
lagging window edge cannot balloon `ahead` and pause the producer for the
whole lag (measured at 20–25 s on the mock; bounded by one buffer after). Datagram send
failures are counted too, and the daemon logs them with every lane report.

### The receive half, as built

The UI's `MediaReceiver` takes one object in its datagram form from whichever
carrier the connection has — a QUIC DATAGRAM frame, or the payload of a class-1
frame on the pipe (`media::Source`) — and demultiplexes by `(lane, class)`,
reassembling each object by `obj_id` and `frag_offset`, so fragments may arrive
out of order and two objects or two lanes may interleave. An object is never
delivered partial:
if a fragment is missing when a newer `obj_id` on the lane completes, or its
newest fragment is 500 ms old, the whole object is dropped and counted by class. An
`obj_id` at or below its class's high-water mark is discarded, which is also what
makes the duplicated audio object arrive once. The mark is per class, not per
lane: object ids are lane-global but completion order across classes is not
(the sender drains audio ahead of low-priority, behind-edge video), so a
per-lane mark would silently doom in-flight video objects whenever an audio
object completed first. Delivered and dropped counts and
the last unit's lane/`pts` live in the UI; they are not the daemon's numbers. Completed units queue in the sink and
the receiver task awaits feed space before reading more, so a decoder-side
backlog backpressures the carrier instead of dropping whole units (the
drop-on-full behaviour it replaced lost ~560 packets to the lane-open
burst; the queue is bounded in practice by the daemon's buffer-ahead cap).

## Audio

Separate class, same lane, never sharing video's fate. ~400 B per AAC frame, so it
is **sent twice** rather than retransmitted: +16 KB/s buys near-zero loss without
a round trip, and a round trip is the only thing that could make it late.

Audio has absolute priority inside the lane: when the congestion window cannot
carry both, a video AU is dropped. Audio also drives the playback clock; video is
presented to match it.

Both halves are built: the producer offers every audio fragment twice into the
high queue, and the sender drains high before low.

### Tempo catch-up (WSOLA)

The Watch controls carry a **Catch up** toggle for the anchor player. Audio runs
through `decode/tempo.rs`, which changes the tempo in two ways:

- **Within 5% of normal speed it only resamples.** The pitch follows the speed, by
  less than a semitone. This is most of the time spent close to live, where the
  speed moves all the time, and it leaves no splices.
- **Beyond that it is WSOLA**, with the lengths of mpv's `scaletempo2`: 6 ms chunks
  and crossfades, 12 ms compared, a search of 20 ms to each side. The source plays
  on untouched until it is 20 ms from the wanted position; then it jumps to the
  most similar place around that position.

The resampling rate moves by at most 0.1 a second and WSOLA makes up the
difference, so passing 1.05× is not a step in pitch. At normal speed it is a plain
copy of the source. The reported time is the wanted position, so the picture runs
evenly and the sound is within 20 ms of it; back near normal speed the two meet
within a second.

The search was once bounded by the tempo (under 1 ms at 1.2×), out of fear that it
would find the previous frame's continuation and play at 1×. It cannot: the wanted
position moves on by itself. That bound made nearly every 8 ms crossfade join
sounds out of phase, heard as a rough, hollow voice at all speeds but 1×.

A backlog waits decoded in front of the stretcher and only 300 ms of stretched
audio waits in the ring (`RING_AHEAD`), or two of the largest buffers the output
asked for: ALSA's null device takes 2 s at once. With the whole backlog stretched on
arrival, a new speed was heard only once all of it had played at the old one:
12 s later when 12 s behind.

When a timeline ends with more waiting than that (a gap, a new origin, another
decoder), the rest is stretched at once, since the stretcher forgets it, and waits
in `Runner::stretched` for the ring. The ring itself holds five seconds: once it has
gone round, all of its memory is in use for each stream.

The ring can hold chunks stretched at different speeds during a catch-up, so
the clock queues one anchor per pushed chunk (`out_pos`, media `pts`, timescale,
sample rate, channels, speed) and picks the anchor covering the consumed sample
position. The video clock schema uses the same speed for video-only/muted
playback. Speeding up makes frames due faster than the display draws them; the
slot drops the late ones, as it does at 1× (`notes/video-decode.md`).

The speed controller decides with every 50 ms tick. It steers by the **least media
there was to play in the last 4 s**, and wants that near a floor. Media comes in
pieces: about 0.1 s at a time where the daemon can fetch prefetch segments as they
are made, and a whole 2 s segment at once on channels that list none. How much
there is saws up and down with it, but the least of it holds still, and is what the
sound would run dry by. Samples have the seconds gained since taken off, so that
those from before a change of speed count as well.

- The target is the floor plus a fifth of the up and down: about 0.2 s of media
  at least with small pieces, 0.55 s with segments.
- The floor starts at 0.15 s, rises 0.1 s each time the audio underruns (cap 1.5 s),
  and comes back 0.05 s after 20 s without one.
- The first change of speed waits for 2 s of samples. The hysteresis deadzones are
  0.08 s outer (plus a tenth of the up and down, as no two segments are equally
  late) and 0.02 s inner, the speed moves in steps of at least 0.01.
- The media is what was received. Listed media counts only when it is more than 3 s
  past that, as after going back.

Up to 10 s behind, the curve is `1 + 0.5 * error / (error + 2)`, so 1.17× at 1 s too
far behind, 1.36× at 5 s and 1.42× at 10 s. It is tuned to take about 30 s from 10 s
behind. Further back it goes on to the top speed in Settings (1.5× by default, up to
8×), along `1 - exp(-((error - 10) / 60)²)`: with 3.2×, 2.3× a minute behind and
3.2× from about three. Close to live a higher top speed changes nothing. Too close to
the edge it slows down, to 0.9× at most. The speed climbs by at most a quarter of
itself a second but may fall at once.

**A picked speed** (`CatchUpWish::At`, the Speed page of a stream's menu) goes from
0.5× to 8×. On a live stream one above normal is a catch-up of its own: it plays at just
that speed and slows down over the last seconds, `1 + error / 4` at most, and is
forgotten once it is there. A VOD or recording plays at it to the end.

The Catch up button shows the time of day at which it is live again (`Pace::time_to_live`).
Live moves on meanwhile, so at 2× an hour behind takes an hour, and the last seconds
take longer than that.

**Keeping up at high speed.** The client reports its speed (`StreamPlayback::rate`), also
between heartbeats when it changed by a tenth. A VOD lane keeps that many times more
media ahead. Above 1.5× the decode thread decodes sound first, half a second of playing
ahead, and video after it. Decoded in the order it comes, video that is slower than the
clock would hold the sound back. Video packets that are already late are passed over up
to the next keyframe, and from then on the decoder leaves out the frames that no other
frame needs, until the speed is a tenth lower or a seek.

It used to steer by an average, with a target of 0.15 s or 1.5 s by whether the
newest video was past the listed edge. That changed many times a segment: with whole
segments, each is there before it is listed, and with small pieces the listing
sometimes gets ahead. On a live channel without prefetch segments the speed swung
between 0.9× and 1.2× every 2 s for as long as it played. Replaying what arrived
there, the rule above holds 1× from about 25 s on, with no underrun in 6 minutes.

Every stream is caught up by itself (`CatchUpWish`). It holds at 1× after the
user goes back (unless they picked a speed), or when the stream stays more than 30 s behind, until
`Skip to live` or `Catch up` is pressed; a stream whose catch-up was turned off
stays off.

**A target of the user's own.** A right-click on the time behind live sets how many
seconds behind live a stream stays. It is kept for each channel
(`ChannelPrefs::live_target`), and the time shows filled while there is one. The servo
then takes the smaller of two errors: the media there is over the floor, and the time
behind live over the target. So a target closer than the stream can manage gives the
same as none. A stream that is too close plays at 0.9× until it is there. Nothing is
played twice, and 5 s take about 50 s.

**A sync group catches up as one stream.** Streams that a pass lined up
(`SyncGroup::aligned`) share one speed: each has its own servo, and all play at the
lowest speed that one of them asks for (`WatchContext::share_speeds`). The group gets as
close to live as the stream with the least media ahead can, and stays together on the
way. `Catch up`, a picked speed and a hold go to every stream of the color. A stream of a
color that is not lined up yet plays at 1× to be measured, unless the user asked it to
catch up. It then does so on its own, and is measured once it is there.

### Wall mixer and sync groups

Every wall stream is its own mixer strip. Audibility is routed per channel:
`audible = !muted && (no member is soloed || this member is soloed)`; all
members default unmuted, mute wins over solo, and any number of members may be
soloed. The anchor is only the focused tile (seek, status, chat, catch-up), not
the audio owner. Each player still owns one cpal output stream; its callback
reads the strip's atomic routing, gain and pan and applies them with a
per-buffer ramp so a fader or mute move does not click. Gain is linear (0–4
internally, 0–1 on the video's own slider, 0–1.5 in its settings menu, unity
1.0); pan is stereo balance (−1
left .. 1 right) that attenuates the opposite channel. Routing is applied in
the callback, not by stopping the transport: a muted player still pops the
ring and advances its audio clock and video pacer, with its effective target
gain ramped to zero, so muting drops no frames and unmute resumes at the live
point with no seek/resync. The `Wall` stores mute/solo/gain/pan per channel in
`LocalStorage`, and `Player::set_gain`/`set_pan` store them where the callback
reads them.

A sync group is a set of wall streams that carry shared audio (co-streams,
watch-party feeds) and should play that audio together. There are four, each a
color, and a stream is in one or none (`app/sync.rs`). The user picks the color in a
stream's settings menu, or drags one stream onto another with the right button. Such a
link joins both groups in the color of the stream it ends on, or else in the one of the
other. Two streams without a color get a free one. Between streams of one color, the drag
takes out the one it starts on. While two members play, the group listens
all the time, one pass after another, and corrects what each pass finds. A pass
starts 1.5 s after anything that moved one. It hears the members that play at normal
speed with no seek or delay on their way, and waits for those that were lined up. Those
may also share a speed within 5% of normal, which only resamples them, all alike:

1. Each member's output tap asks its audio callback to record a mono
   downmix resampled to 8 kHz: 8.5 s at first, and 5 s once the group is lined up. The tap is taken from the samples actually
   handed to the device, before the strip's gain/pan, and reserves its capture
   buffer up front so the real-time callback never allocates. Every capture
   starts with what is heard at one shared instant, because each player has its
   own output stream and callback phase.
2. A quarter of a second after that the tick finds each member's lag against the first member
   (`decode/align.rs`) with GCC-PHAT over ±4 s, because two streams opened at
   different moments are easily a segment or two apart: one real FFT per
   capture, the
   reference's shared by every member, and the cross-spectrum whitened over
   100–3800 Hz so that each frequency votes equally on the delay. The result
   is accepted only if the whitened peak reaches 0.04 (unrelated audio gives
   about 0.02) and the waveforms correlate by at least 0.15 at that lag;
   anything else is reported as unrelated audio instead of applying a bogus
   offset. An underrun during the pass voids that member's capture, since
   what follows it plays later than before. Captures shorter than the full 8.5 s
   shrink the search range so that more than half of the capture still
   overlaps: 5 s reach 2.25 s. A positive lag `d` means `other[n + d] == reference[n]`, so
   `other` is late.

   This runs on the window thread, once per pass: 2.6 ms for a pair and 8.4 ms
   for a nine-stream group, against 22 ms per member for the waveform search
   it replaced. That was measured with 5 s captures and ±2 s; the transforms
   are twice as long now. On synthetic speech (200 trials a case) that search was also
   off by up to 40 samples in 61 trials with 0.3 s of room reverb, and accepted
   16 of 200 unrelated pairs; PHAT had no wrong lag in either. A plain
   correlation over the full window is not a substitute: with this many lags to
   choose from, it found 0.15 somewhere in every unrelated pair tried.
3. The group's latest stream is the anchor (largest lag); every earlier member
   gets an output delay of `latest - lag`, unless all are within 10 ms. Up to 150 ms
   the member plays 3% slower until it has fallen back that far, which only resamples
   and leaves no hole. For more, the callback emits exactly that much silence
   without popping the ring, which freezes that player's audio clock and therefore its
   video pacer; the early stream resumes where it left off, aligned with the latest one.

Passes that go on for hours will sometimes hear wrong or nothing:

- A group at rest that is suddenly more than 150 ms off needs a second pass that
  agrees within 20 ms. After an underrun or dropped samples one pass is enough, since a
  step is expected.
- A pass without common audio (a quiet scene, an ad on one stream) changes nothing at
  first. The group counts as out of sync after 12 in a row, or after 3 when there was a
  gap. The menu then gives the reason, and the group tries again every 5 s.
- A stranger among three or more does not stop the others: they are corrected, and
  another stream is the reference in the next pass.

A seek, a pause and a player that opens or closes take that stream out of the lined up
ones until a pass hears it again. A gap does not: the group plays within 5% of normal
speed until the next pass has corrected it. A stream that leaves does not disturb the others.
Alignment only delays early streams, and the shared catch-up takes that back where there
is media for it. Because the tap records pre-fader samples, a muted member still has a
running audio callback and takes part normally.

### Which device plays it

One choice for every stream, kept by the client (`ClientSettings::sound_output`):
a device by the id its driver gives it, or the system's default. It is in
Settings and in each stream's menu (`crates/ui/src/app/sound.rs`).

- The player keeps the channels and the rate of the device it started on. The
  ring, the resampler and the clock are built on them, so another device only
  needs a new output stream: what is in the ring goes on there, and WASAPI or
  the sound server converts it to what that device wants.
- cpal reports when a stream is lost, and on Windows also when the system's
  default becomes another device. Both open the output again.
- While the chosen device is missing, the sound is on the system's default, and
  the player looks for the chosen one every two seconds.
- An output that does not open, or fails as soon as it has, is tried again after
  100 ms, and after twice as long each time up to two seconds: a driver that sets
  its devices up anew refuses for a moment.
- Without any device the ring is emptied at the pace it would play at, so that
  the clock, and the picture with it, goes on.
- On Linux cpal uses the PulseAudio protocol (PipeWire speaks it too), whose
  devices have names for people, and ALSA only when nothing answers.

### Sound without a picture

"Audio only" is one more entry in a stream's quality menu. It opens Twitch's
`audio_only` rendition, about 160 kbit/s, so neither the daemon nor the client
downloads or decodes a picture. `PipelineView::audio_only` says that a broadcast
has it. Auto never picks it.

What a picture otherwise carries falls to the sound: the origin of the clock is
in `AudioConfig::origin_ms`, a seek starts at the audio unit that holds its target
instead of at a keyframe, and the player reports the clock as its position. Such
a stream takes no place among the four that get a video decoder.

## Seek, join and the window

- **Seek** is GOP-aligned by the daemon and precise by the client. `StreamSeek {
  target }` → `StreamStarted { start_pts, start_segment }`; the client discards
  decoded frames before its target. Trimming in the daemon would remove the
  keyframe needed to decode the target, so it is not merely expensive — it is
  wrong.
- **Joining live** starts at the *previous* IDR from the window, runs above 1×
  until it reaches the edge, then settles to 1×. Join is instant; the cost is
  being one GOP behind, which is invisible on a live stream.
- **A position outside the retained window** is clamped forward to the oldest
  retained segment and reported through `StreamStarted`, so the client knows it
  jumped. This is a rare path: a DVR 403, or a DVR URL that cannot be resolved.

As built:

- **The window seeks by itself where it can.** `decode/tape.rs` keeps the packets that
  arrived: all that are still to play, and 30 s behind the playhead (48 MiB at most).
  Smaller streams beside a primary one keep nothing behind it. A seek to a moment on the
  tape decodes again from the keyframe before it, and the daemon only learns the new
  position from the next report. The tape holds one quality, and a seek to the daemon
  clears it. A seek to live goes 3 s behind the newest media, when that is near the
  edge the daemon reports. All other seeks go to the daemon, the first one at once and
  those right after it once no key was pressed for 250 ms.
- After a seek the sound starts at the target too. The picture goes by the clock of the
  sound, so sound from the keyframe on would hold it back by up to a GOP. The origin in
  the lane's configuration anchors the clock before the first packet.
- Measured in the cloud on one live stream, with software decoding, the same eight seeks
  took 1.2 s on average from key press to picture before this, and 0.17 s after. On the
  tape they took 0.02 to 0.07 s.
- The lane plays the archive chunk that the daemon downloaded to find the keyframe
  (`SoughtChunk`, `Past::play_media`), so it is downloaded once. A replay stays 12 s
  ahead of the playhead, which keeps a seek of 5 or 10 s forward on the tape.
- A seek reads the pipeline's live window (the scheduler's `Segments` snapshot).
  A target before it is looked up in the DVR archive: that chunk is downloaded to
  find the keyframe, in a task and not in the loop. Only a target neither holds is
  clamped to the live window's oldest segment and reported `trimmed`.
- `registry::seek_point` copies the window out (a `RefCell` borrow never crosses
  an await), reads one segment's spool and demuxes it with `SegmentSource`, then
  asks `SegmentSource::seek_keyframe` for the last video keyframe at or before
  the target — or the segment's first when the target precedes them all. Twitch's
  fMP4 segments carry several IRAPs, so a segment boundary is not a GOP boundary
  and the answer must come from the access units.
- The newest window segment is usually still arriving, and is not demuxed: reading
  it would wait for the rest of the broadcast; the last keyframe before it is a
  GOP-aligned start the client's discard covers.
- **The window keeps addresses, not bytes.** Twitch lists the last half minute,
  some 30 MB at source quality, and a viewer at the edge reads a few seconds of it.
  The scheduler lets go of the bytes of segments that ended 8 s before the edge
  (`EDGE_KEPT_MS`), and never fetches those a new pipeline finds already listed.
  `SegmentData::open` downloads one again for whoever wants it: a seek, a saved
  clip, a lane that is behind, or a recording that starts. Once an old segment was
  read nothing is let go for a minute, so a viewer who stays behind the edge does
  not download everything twice. With one 720p60 stream the daemon holds 20 MB
  instead of 34 (Linux, no huge pages).
- The reply's `start_pts_ms` is the keyframe on the broadcast timeline (the same
  anchor rule the producer uses, so the first unit it sends agrees exactly) and
  `start_sequence` is that segment's playlist sequence. The lane's estimate moves
  to the keyframe and its producer is stopped and restarted through
  `Conn::start_lane`, which reuses the lane's object-id range. The new producer
  registers with `backlog`, skips whole segments before the one it was given, and
  drops access units before the keyframe: the first unit the client receives is
  the one the reply named. A start whose segment rotated out of the window
  degrades to the first replayed segment after it.
- Opening a lane at `PlaybackPosition::Live` starts at the newest segment of the
  playlist window, not at its oldest: a fresh scheduler's first reload marks the
  newest media item and skips the older window for non-backlog (live) consumers,
  while backlog (recording) consumers still receive the retained tail. The
  producer anchors at the first access unit of that newest segment, and the
  fresh pipeline therefore joins at the live edge with no 30 s window replay.
  When the segment after it, which is being broadcast, begins to arrive as a
  prefetch within half a second, the lane only reads the newest listed one for its
  clock and starts with that prefetch (`LaneProducer::joins_after`). Measured on
  four live channels (2026-12-29): the newest listed segment began 3 s before the
  playlist named it (5 s with 4 s segments), the prefetch one segment later, and
  its first bytes came at most 0.2 s after the listed one was whole. MPEG-TS only,
  as every prefetch. A viewer that joins a pipeline that already runs is handed
  the newest segment and the prefetches at once, so it does not wait for the next
  listing.
  Opening at an absolute position is treated as a seek with no reply and is
  GOP-aligned the same way.

## Codecs

- v1: H.264 over MPEG-TS.
- Then: H.265, which Twitch carries **only in fMP4**, so it needs an fMP4 demuxer
  (`moof`/`trun`/`mdat`, init-segment `hvcC`, length-prefixed NALs converted to
  Annex-B). That is a deliverable of its own and is not allowed to block the
  transport. The same path later carries AV1.
- Codec config is one opaque blob — the raw `avcC` / `hvcC` / `av1C` record —
  which is bit-for-bit what `avcodec_open2` takes as `extradata`. No per-codec
  parameter-set modeling.

`StreamConfig { video: { codec, extradata, timescale, width, height }, audio: {
extradata, timescale, sample_rate, channels } }`, sent once, reliably, before any
object.

## Multiple lanes

Unlimited, bounded by the network, the client's decoder, and the arena. Two
streamers in the same room means two lanes with independent playheads, and the
client's playback modulator nudges each with small rate corrections (0.98–1.02) —
which is why a rate change must never cause a burst or a gap.

Edge lanes get strict priority over catching-up lanes. A catch-up has no deadline;
a live lane does. As built, that is one bit at offer time — `Priority::of(class,
at_edge)`, where `at_edge` is "within 2 s of the newest published segment" — and
two queues in the connection's sender, drained high first. It is not a scheduler
and it is not preemptive: an access unit already handed to quinn cannot be
reordered, which is enough because the only thing that matters is that audio and
the live lane never queue behind a catch-up burst.

`StreamKey` becomes `{ channel, stream_id, quality }`. The stream id (Twitch's
`BROADCAST-ID`) is the identity, so a restream is a different stream and an old
lane never inherits a new broadcast. The channel rides along for attribution,
because a lane whose broadcast just ended must still be able to name its channel.

Object ids are unique per connection: each lane's packer starts at a disjoint
range (`lane << 40`), so two lanes can never emit the same `obj_id`. The header
also carries the lane itself, so a client watching two lanes on one connection
demultiplexes by `(lane, class)` and never has to infer the lane from the id
range — a received object names its lane directly.

## Past lanes

`StreamKey.origin` says what plays: the live stream, a finished recording, or a VOD.
`GetRecordings` lists the recordings, `GetVods` a channel's VODs (`notes/vods.md`),
and `OpenVod` tells the qualities and the length of one before it plays. `StreamOpen`, `StreamSeek` and `StreamClose` work as for
a live stream, except that the open is answered with `StreamStarted`, as a seek is, so
the player knows its place without a seek of its own. No pipeline exists: the connection holds the open `Past`, and
its producer reads segments from disk or from Twitch into the same demuxer, packer and pacing.

- Flow control is the live one: the playhead plus the buffer the client asked for.
- After a hole the container clock jumps, so the segment counts as a discontinuity: a
  configuration with a new origin goes out and the player moves its offset. The lane
  is paced over the media there is (`Past::paced_ms`), or it would wait out the
  length of the hole.
- The channel is 0 when the recording names none.

`DeleteRecording` and the three requests that save a clip (`CutPart`,
`ReadPart`, `DropPart`) are in `disk-complete-recording.md`. A connection has one part at
a time, and its bytes go as answers on the control stream, one at a time, so they never
hold up more than one 256 KiB answer.
- A lane that reached the end stays open. The client knows the end from the list, and
  a seek plays on.

## Pictures

Profile pictures, emotes, badges, rewards, drops and the pictures of VODs are all
one thing to the protocol. A row names a picture by a `PictureId`, the xxh3-128
hash of the URL it is downloaded from, so the name is known before the picture is
and a row is not sent again when its picture arrives. `GetPicture { id }` returns
the bytes, once the download is done; everybody who asks meanwhile waits for the
same one.

- Only the daemon fetches from Twitch and the emote providers (`picture.rs`). An
  id says nothing about its URL, so the daemon keeps what each id it sent stands
  for (`App::know_picture`). An id it does not know is still answered from the
  folder.
- The pictures lie in one folder, `pictures` in the app's data directory
  (`shared/src/picture.rs`), which daemon and window share. A window on the
  daemon's machine finds them there and asks for nothing. A window elsewhere puts
  what it was sent into its own machine's folder. Files are written under a
  temporary name and renamed, so whatever is there is whole.
- Drawing a picture asks for it (`ui/src/pictures.rs`): each has its own signal,
  so its arrival touches only what shows it. A failed one is asked for again by
  the next element that draws it, or on a new connection.

ZGUI's image element reads files and not URLs, which is why a picture has to be
on the window's machine. The daemon has no image encoder: it serves the picture
as Twitch did and the client scales it where it draws.

`GetPreview { channel }` returns what a live channel shows right now, the picture
Twitch lists streams with. It sits at one address per username and Twitch replaces
it about every five minutes, so nobody caches it on disk: the daemon fetches it
under the name it last read for that channel id, and the UI holds it in memory. The
list of live channels asks when it opens and again every five minutes while it is
on screen. Twitch redirects to a placeholder in a stream's first minutes; the
daemon answers `NotFound` and the UI asks again a minute later.

## Zero copy ends at the pipe

The spool is a chain of 192 KiB arena slots with cursor readers. On the same
machine a message can carry a slot range instead of bytes, so the media path
copies nothing. That is what the pipe is for, and it is why the local path is not
"QUIC over loopback".

QUIC copies by construction — it encrypts — so the handle path is a carrier
property, not a protocol assumption.

## Trust: pinned keys, typed code

TLS 1.3, a self-signed certificate on each side, no CA. The pin is the SPKI's
SHA-256, i.e. the key rather than the certificate wrapper, so a renewal is not a
false alarm.

Pairing, once per client:

1. `siphon-daemon pair` opens a 120 s window: one attempt at a time, no RPC
   served.
2. The UI connects, and both sides derive a short authentication string from the
   TLS exporter and both keys. An active MITM produces two different strings.
3. The daemon prints its string; the user types it into the UI; the UI sends it
   back over the provisional connection.
4. Match: the daemon pins the client's SPKI in `peers.json` and the UI pins the
   daemon's. Mismatch: everything is torn down and forgotten.

The typed code is proof, not comparison — an MITM on the UI's leg cannot produce
the daemon's string. Revocation is deleting an entry from `peers.json`, which the
daemon's refresh applies within a second, to open connections too: the operator of
a remote daemon is someone who edits JSON.

No session resumption and no 0-RTT. Resumption skips certificate verification, so
it would bypass the pin on exactly the reconnects it exists to speed up, and 0-RTT
early data is replayable. What a roamed UI needs is QUIC connection migration,
which needs neither.

Keys are plain DER files: 0600 on Unix, and on Windows protected by the profile
directory's ACL (not DPAPI). They are never regenerated by an update, or because
one could not be read: a new daemon key is an explicit re-pair for every client.

## Reaching the daemon

`network.listen: Vec<String>` in `config.json`, already in the schema and already
migrated. Empty means no UDP listener at all, and a local install uses the pipe.
Non-empty binds those `host:port`s, and **remote clients get full capability** —
`ApplyUpdate` and `SetRecordDir` included, because the operator of a remote daemon
is the same person. `network.remoteControl` and `RemoteCapability` are deleted;
the gate is `listen.is_empty()`.

The pipe stays bound regardless. `ui.json`'s `Connection::Remote { endpoint,
fingerprint, label }` and `active_connection` are what the UI worker resolves its
target from: `Target::of(settings.active(), APP_ID)` is the pipe for `Local` and
`Client::connect_quic(endpoint, fingerprint, identity)` for `Remote`, read once
at startup and replaced when the person picks another daemon — the settings file
is not polled. Pairing and "Use the local daemon" are what they can pick, and both
work while the current daemon is unreachable: they never leave the worker, which
answers them between connection attempts too. The window remains local-start-only:
`service::ensure_running` still spawns a local daemon.

A request made while there is no connection is refused with a notice, never kept:
by the time a daemon is back the person has moved on, and it may be another
daemon. Leaving a connection closes it (`Client::close`), so its lanes cannot feed
players of the next one.

## Telemetry

Datamosh makes drops normal, so they have to be visible, or "smearing because
lossy" is indistinguishable from "smearing because broken". The daemon reports
what it skipped per lane; the UI counts what did not arrive.

`Update::Lane(LaneView)` and `Update::LaneRemove(StreamKey)`, coalesced per key:

```
LaneView { key, state, position_ms, dropped_video, lowered, slow }
```

The snapshot carries `lanes: Vec<LaneView>` for this connection's lanes only.

## Open

- **AV1** — the same fMP4 path, a different config record and OBU framing.
- **Cross-lane alignment** — the client's modulator owns it and is audio-driven; a
  manual offset knob first. The protocol carries no anchor for it.
- **Frame-accurate seek** — the daemon is GOP-accurate; going finer needs an AU
  index in the demuxer.
- **DVR 403** — the one path that turns a clamp into a restart.

## Rejected

- **TQUIC** — a better `!Send` shape than quinn, but DATAGRAM exists only on an
  unmerged branch, there is no custom certificate verifier and no way to require a
  client certificate, no TLS exporter, the peer certificate is unreachable from a
  connection, TLS config takes file paths only, and a git dependency cannot build
  because BoringSSL is a submodule. It is an HTTP/3 client, not a transport.
- **quiche** — sans-IO, and the only option with RFC 7250 raw public keys, i.e.
  literally "present a key, no certificate". Killed by BoringSSL in a hermetic
  Nix cross-build to MSVC.
- **A hand-rolled protocol over UDP** — that is a congestion controller, ACK
  ranges, RTT estimation, flow control and PMTU discovery to own and debug, for a
  6–40 Mbps workload that every library serves at 6–13 Gbps.
- **Noise instead of TLS** — dropping TLS was the goal, not the mechanism. QUIC
  makes the handshake mandatory, and the SAS falls out of the exporter.
- **SRT / RIST** — reliable ordered only, which deletes latest-wins and datamosh.
- **A subchannel per channel for RPC ordering** — versions make order irrelevant;
  `Update` is already an idempotent entity value.
- **Four delivery classes** — two policy bits on an object cover every class.
- **Credit, or any window on the wire** — the playhead estimate is the flow
  control.
- **A daemon-side lookahead buffer** — the buffer is the client's RAM.
- **A datamosh drift threshold** — it recovers at the next IDR.

---

# Part II: the control plane

Status: implemented. `crates/shared` (`siphon-shared`) owns the typed protocol,
postcard framing and client in its `riffle` module, the per-client settings schema
in `settings`, and the JSON file layer in `store`; `crates/daemon` owns config,
GQL, Hermes, the daemon loop, the stream registry, telemetry and the admin RPC
server. The UI
is `crates/ui` (ZGUI, binary `siphon`) and talks only over the RPC. It presents
through a composition swapchain on Windows (`windows-present.md`) and a Vulkan WSI
one on Linux, starts the daemon
when the admin port is idle and restarts it at the process level (PID file +
terminate), never through the socket: a frozen daemon must still be restartable
from the tray.

## Goal

The whole app is Siphon. The long-lived process is the **Siphon backend** (today
`daemon`); the tray/window is the **Siphon UI**. The backend owns all behavior
and the UI is a dumb renderer:

- backend: config load/save/migrate, GQL resolution, Hermes, live/title
  transitions, monitor list, pipelines, disk, telemetry;
- UI: render the latest state, send user intents, decide and show notifications,
  own the notification center and the tray. No GQL, no Hermes, no daemon-config
  writes.

The two talk over one typed RPC. The protocol types live in one crate so the
compiler catches drift; no field layout is duplicated between client and server.

```
Siphon UI (ZGUI)  ── typed RPC ──  Siphon backend (compio)
                                      ├─ app state (config, channels, transitions)
                                      ├─ GQL + Hermes
                                      └─ channels (record flags) → pipelines
```

## Transport

- A Windows named pipe (`\\.\pipe\siphon-<app id>-<user hash>`) or a Unix domain
  socket (`$XDG_RUNTIME_DIR/siphon-<app id>.sock`, 0600).
  Holding it is what makes a process the daemon: the first pipe instance on
  Windows, a lock on `<socket>.lock` on Unix. A second daemon exits with an
  error instead of recording into the first one's files.
  `daemon --admin <endpoint>` overrides it; `--no-admin` disables it.
  OS access control is the process user's.
- No HTTP, WebSocket or gRPC: the client and server are both compio in this
  workspace, and the only missing part is an envelope. No auth beyond the
  pipe/socket permissions.
- Frame: `u32` big-endian payload length, then a one-byte class, then the
  payload — `postcard` for class 0, one object's datagram form for class 1.
  Each class is capped (1 MiB for control,
  `object::MAX_OBJECT` for media) and rejected before the payload is read. The
  codec is one module, so the encoding can be swapped without touching the
  message types.
- First exchange is `Hello`/`Welcome`: magic, `PROTOCOL_VERSION`, app version.
  A mismatched version is rejected with a typed error, not a decode panic.
  `app_version` and `server_version` are `<version> (<short commit>)`
  (`siphon_shared::build`); Settings shows the window's, and the daemon's where
  the two are different builds.

```text
ClientMessage::Hello { magic, protocol, app_version }
ServerMessage::Welcome { protocol, server_version }
ClientMessage::Request { id, request }
ServerMessage::Response { id, result: Result<Response, RpcError> }
ServerMessage::Update { revision, update }
```

## State model

The UI is fine-grained reactive (ZGUI), so the steady state is **entity-level
updates**, not whole snapshots and not per-field patches:

- On connect: `Welcome`, then one full `Snapshot`. The daemon's bus has an
  internal revision for coalescing; it is **not** on the wire, so there is no
  client-side gap detection.
- Then `Update`s. Each update carries a complete entity value (a channel row, a
  pipeline row, the config, the arena summary), so it is idempotent and can be
  coalesced by entity without losing correctness.
- On reconnect the Hello snapshot replaces every row. Mid-connection `GetSnapshot`
  is a real request with a registered waiter: a fire-and-forget send would have
  its `Response::Snapshot` discarded by the client's response demux. The UI uses
  it to repair dropped events; without a wire revision the overflow is the only
  signal that a resync is needed.
- The snapshot is the resync mechanism; it is not sent on every change. A full
  UI queue holds the worker's snapshot send rather than dropping it — a window
  in the tray draws no frames, so the old rows must not survive the reconnect.

```rust
struct Snapshot {
    config: Config,
    conn: ConnHealth,
    channels: Vec<ChannelView>,
    pending: Vec<String>,
    pipelines: Vec<PipelineView>,
    /// This connection's lanes only.
    lanes: Vec<LaneView>,
    logs: Vec<LogEntry>,
    error: Option<String>,
    update: Option<UpdateView>,
}

enum Update {
    Config(Config),
    Conn(ConnHealth),
    ChannelUpsert(Box<ChannelView>),
    ChannelRemove(u64),
    Pending(Vec<String>),
    PipelineUpsert(PipelineView),
    PipelineRemove(StreamKey),
    /// Per connection, written straight to its own queue, never broadcast.
    Lane(LaneView),
    LaneRemove(StreamKey),
    /// Append-only: never coalesced, because the transition is the value. The
    /// client decides whether it is worth a toast.
    StreamEvent(Box<StreamEvent>),
    Log(LogEntry),
    Error(Option<String>),
    Update(Option<UpdateView>),
}
```

`ChannelView` carries what the UI renders: id, login, display name, the resolved
switch color (`chatColor`, or a generated `oklch(...)` fallback), the avatar's
picture id, live, title, game, viewers, stream start as
milliseconds, when it was last live
(`last_live_ms`), Twitch's `BROADCAST-ID`, the last per-channel failure
(`error`), and the per-channel `record` switch — the notification switches are
the client's and never cross this boundary. `last_live_ms` is Twitch's
`lastBroadcast.startedAt`, and the name is
a misnomer: while the channel is live it is roughly the broadcast's start,
which Twitch reports about five seconds after the real one, and while offline
it is when that broadcast *ended*. `stream_start_ms` (from `stream.createdAt`)
is the accurate start, so an uptime or a duration reads that and never
`last_live_ms`. `stream-down` writes the local end time first so the row never
shows the start of a stream that just ended, and the next baseline poll
overwrites it with Twitch's own end time; they differ by seconds, which the
UI's minute-granular relative text hides. That makes the field an ordering key:
newest live first for the live tier, most recently live first for the offline
tier — which is what puts a channel that has been dark for weeks at the bottom.
`error` is the channel's own resolve failure, cleared by the next successful
refresh; pipeline and disk failures stay on their own entities and the UI
merges them by login. The workspace version (`0.5.0`) is shared by `daemon`,
`siphon-shared` and `siphon-ui` because the Hello/Welcome carries it;
`libplacebo-sys` and the
`video` prototype keep their own `0.1.0`. `PipelineView` carries key, title, variant,
state (starting/live/failed), recording, live edge, last error and the attached
recorder's `disk` counters. It also carries `qualities`: the pictures a viewer can pick
between, best first, of the orientation that plays by default.

A viewer's quality is part of the `StreamKey` it opens, and `None` is the best
one. Picking another later keeps the key and the lane (`StreamQuality`, below). Two keys that come to the same variant share a pipeline; any other quality
gets its own, so what is watched never changes what is recorded. A recording
that joins a viewer's pipeline keeps the quality it was asked for
(`Consumers::recorded_as`), which its vertical copy is found by.

### Quality that follows the connection

The daemon is taken to have a good connection to Twitch. What runs short is the
way from the daemon to a remote client, so the daemon decides, once a second and
per connection (`crates/daemon/src/adapt.rs`). The pipe never adapts to that, and
neither does a recording.

- `StreamPlayback::adaptive` says that a stream is on Auto, and `focused` that it
  is the one being looked at. The quality in its `StreamKey` stays what was
  asked for and is the most it gets; `LaneView::lowered` names what it is
  served in when that is less.
- **Size**: `StreamPlayback::height` says how high the picture is drawn. Where the
  broadcaster encoded the lower qualities too (`IVS-VARIANT-SOURCE="source"`, an
  enhanced broadcast), an adaptive lane opens in, and moves to, the lowest one with
  at least that many lines, over the pipe too. Transcodes reach the viewer later
  (`hls-transport-probe.md`), so only a picture under 200 pixels gets one. With
  "Transcodes for smaller streams" on, those that are not primary get them by the
  same rule as source qualities (`StreamPlayback::transcodes`). When the
  height grows the lane goes up at the next segment. That quality is then the most
  the connection's rules give it.
- **A slow PC**: the client counts the frames that came too late to be shown. With
  one in ten late for three seconds, it lowers the streams beside the main one, and
  then the main one, by `StreamPlayback::less` qualities, one at a time
  (`crates/ui/src/app/strain.rs`). It tries a better one after a minute without late
  frames, and waits longer each time that fails. `LaneView::slow` tells a lane that is lower
  because of the connection from one that is lower because it is small.
- **Down**: a lane that needs longer to send its media than the media plays
  builds up debt. Past one second, the lanes share what the connection was
  measured to carry: all of them their lowest first, then the focused one as
  much as fits, then the rest. This does not wait for the end of a segment.
- **Up**: live media says nothing about spare room, because it arrives at the
  speed it plays. After 10 s of calm the sender adds filler (`Class::Probe`,
  which the client ignores) worth the extra bits for two seconds, behind all
  media. It stops as soon as the round trip grows or packets go missing, since
  a full link costs the picture. If it fits, the lane goes one quality up at the
  end of a segment. If not, or if the step has to be taken back within 30 s,
  the wait doubles, up to 5 minutes.
- **The change itself** (`media/lane/quality.rs`): the producer
  registers with the other quality's pipeline beside the old one, and goes on
  from there once the segment it needs has arrived. That is often a little later
  than the old quality has it, so the producer waits for as long as the client has
  enough to play, and sends the old one's after that. That works because all of a
  broadcast's qualities share segment numbers and timestamps, and each segment
  starts on a keyframe. The new quality has a lane number of its own,
  announced by a `StreamConfig` with `seamless` set, and the client moves each
  track at its first packet under that number (`decode/lanes.rs`). The sound
  and the clock go on.
- **Picking a quality** by hand, and back to Auto, makes the same change
  (`Request::StreamQuality`), and the lane keeps its key. A VOD changes at its next
  chunk, which can be 10 s later. A change to or from sound alone still opens another
  lane, and has a gap.

A lost video datagram is still not sent again, so a link that is too slow smears
the picture until the lane is lower and a keyframe has arrived.

Pins are the one ordering fact the daemon never sees: `ui.json`'s `channels`
map holds a `pinned` flag per channel id (`siphon_shared::settings`), and a
snapshot only decides which rows are drawn, not what is pinned — an entry for a
channel that is no longer followed is inert rather than pruned. Ordering
therefore differs per window, which is the point. There is no separate
`pins.json`.

`LogEntry` is the daemon's bounded event ring (`LOG_CAP`, 512): `seq`, `at_ms`,
level, `LogSource`, message, and the stream identity beside it (`channel`, which is
set only when the message does not name the channel, and `stream_id`) so the Notifications tab's Logs section can correlate a line with the recording on disk. `Update::Log` is append-only and never coalesced. The ring lives on the bus, not the app, so the registry can log a recording start/stop
and the snapshot still carries the whole history.

Requests:

- intents: `AddLogin { login }` for a name somebody typed, `AddChannel(id)` for
  putting a removed channel back, `RemoveChannel`, `SetRecordDir(Option<String>)`,
  `SetRecordDualFormat(bool)`, `SetRecord { channel, record }`,
  `SetRecordingRules(RecordingRules)`, `SetChannelRules { channel, rules }`,
  `SetPriorities(Priorities)`, `ClearError`,
  `ApplyUpdate`, `PipelineStop { key, force }`,
  `RecordOnce { channel, quality }`, `VisitChannel(ChannelRef)` and
  `LeaveChannel(id)`. The
  notification switches and the word filter are not here: they are client
  settings, written to the client's own `ui.json`;
- queries: `GetSnapshot`, `GetPicture { id }`.

`VisitChannel` opens a channel without following it, by id or by login, and is
answered with its row (`Response::Channel`). The row has `followed` off. It gets
updates like any other, and `StreamOpen` and `ChatSetRooms` take its id. It
belongs to the connection that asked: `LeaveChannel` or the end of the connection
closes it, and with the last one the row goes. A window opens its visited
channels again after a reconnect. Visiting a followed channel only returns its
row.

An intent returns an ack or a typed `RpcError`; the resulting state change
arrives as an `Update`. The UI may optimistically render a toggle, but the
backend remains authoritative.

## Ordering and backpressure

- Connections are slots in the daemon loop, not tasks: each `riffle::Conn` owns its
  frame decoder and outbound `Vec<u8>`, and the loop arms one read op and one
  write op at a time. A request is handled inline with `&mut` access to the
  backend state, so the response is queued before the next loop pass. A snapshot
  is a plain function returning an owned value.
- The listener is a task that only accepts; it hands the raw stream to the loop
  through one kanal queue.
- The bus is one coalesced queue, not one per connection. The loop encodes each
  update once and appends the same bytes to every ready connection. Append-only
  updates (`Segment`, `Log`) are never coalesced.
- A connection whose outbound buffer exceeds `riffle::MAX_OUT` is dropped. It
  reconnects and resyncs from `Snapshot`; nothing is queued indefinitely.
- **Lanes are per connection.** Each `riffle::Conn` owns its lane set, the
  snapshot carries only that connection's rows, and `Update::Lane` /
  `Update::LaneRemove` are written straight to the owning connection's outbound
  queue. They never go through the bus: the bus encodes one frame and appends it
  to every client, so a lane update there would leak one UI's lanes into every
  other. A lane is also a claim on its pipeline (`Registry::attach`/`detach`,
  counted per runtime), and closing a connection releases every claim it held, so
  a UI that goes away cannot leave a watch-only runtime running.
- The playhead estimate is the reported position advanced by rate × elapsed time,
  recomputed from the last `StreamOpen`/`StreamUpdate`; nothing is
  buffered ahead until the media lane pushes, and `Paused` is never reported until then.
  `Starved` is decided against the DVR archive's front, else the live playlist's
  oldest segment.
- Background jobs (GQL refresh, saves, update checks, pictures) finish on their
  own task and post through one kanal queue the loop drains. The loop's biased
  select puts the Hermes socket read first, so a completed websocket read is
  never dropped for a queued event.
- No `RefCell` borrow is held across an `.await` in a handler.

## Backend app

`App` (`app.rs`) owns everything except the pipelines, which are the registry's.

### Config

- The daemon owns `Config` (the follow list with each channel's `record`
  switch and `rules`, the recording defaults, the `priorities` lists, the cached `account` and the `network` section) and its
  migrations. Everything a notification is made of moved out of it.
- Two files, one owner each: `config.json` in `%APPDATA%\com.iken.siphon`
  (`$XDG_CONFIG_HOME` on Unix) is the daemon's, `ui.json` in the same directory
  is a client's — display, notification policy, the per-channel switches and
  pins, and `connections`/`activeConnection`. The one secret is `auth.json` in
  the state directory (`%LOCALAPPDATA%` / `$XDG_STATE_HOME`), which the daemon
  reads and never puts on a command line. The module docs in `settings.rs` and
  `auth.rs` own the details.
- Reuse Siphon's config path so existing installs keep their channels; the UI
  stops touching the daemon's file.
- Save asynchronously on compio. The UI receives config in the snapshot and
  mutates it only through intents.

### GQL, Hermes and notifications

- Port Siphon's GQL and Hermes code into the daemon. compio already has
  `ws`/`ws-connect`; no second runtime.
- Hermes `stream-up` activates the desired monitor; `stream-down` stops the
  pipeline but keeps the monitor; title/game/viewcount events update
  `ChannelView`s.
- The GQL baseline is a **separate job from the socket connect**. A connect uses
  the channels already cached, so a failing first HTTP request does not block
  live notifications. A baseline is owed at startup and at every Hermes
  `welcome`; a failed one retries every minute **until a fetch succeeds**, even
  across a healthy socket. Success parks the clock, so a stable connection is
  never polled — but a reconnect always owes a fresh successful baseline.
- A baseline brings the rows up to date and nothing else. A followed channel that
  is missing from two of them in a row (the second a minute later) stays in the
  config, and its row offers Remove and Keep. Siphon never removes one by itself.
  The answer is stored as the channel's `presence`; after Keep the user is asked
  again only once the channel was back. A channel that answers with another login was
  renamed and is followed under the new one. A broadcast that ended while the
  socket was down goes through the same steps as `stream-down`. A notification
  that arrived after the request was sent wins over its answer.
- A session that ends on purpose (a new login, a logout, an unconfirmed topic)
  forgets its resume URL: resuming it would bring the old state back. A resumed
  one keeps its subscriptions and only resends what was never confirmed.
- `ChannelDetail` carries the last broadcast id we announced, not just the
  active one: `stream-down` clears `stream_id`, but the last-seen id survives
  on the same detail (no side map). A GQL fetch that names a different id
  publishes a `Live` event with the fresh title even if the row already read
  live; repeating the same id does not.
- States we cannot verify against Twitch's backend (a notification on an
  unconfirmed or rejected topic, an event for an untracked channel, a malformed
  GQL user, a `stream-up` refresh that reports the channel offline) are logged
  as errors with an `impossible:` prefix. They are invariants, not assertions:
  the log is the only evidence when a row looks wrong.
- The daemon **publishes** transitions rather than deciding notifications:
  `stream-up`, `stream-down` and a title/game move each publish one
  `StreamEvent` (kind, `previous`, and the row as it stood), uncoalesced. The
  client owns the switches, the word filter and the mute window and raises the
  OS toast itself, so the notification center is client state and does not
  survive a window restart. This is safe because the UI autostarts at login and
  owns the daemon. The webhook in `notify.rs` stays: it reports
  the disk output's own conditions, not the user's notifications.
- The toast is raised from a dedicated thread the RPC worker feeds with
  clones of the `StreamEvent`s, never from the window's event pump: that pump
  is a reactive task polled by a frame's flush, and a window hidden in the
  tray (or started `--minimized`) draws no frames, so a toast raised there
  would wait for the window to be shown again. Both consumers call the one
  pure `notify::decide`, so center and toast agree. The thread initializes
  its own COM apartment on Windows (the toast crate initializes none) and
  re-reads `ui.json` per transition. The window logs to `ui.log` beside the
  daemon's log — a release build's stdout goes nowhere — and the daemon logs
  `rpc: client disconnected` beside its connected line. The tray likewise
  owns a thread (its window, pump and modal menu), posting actions to the UI
  thread; the fork's reactive wake flushes even a tray-hidden window, so
  posted work there does not wait for a paint.
- A click on a toast goes where `notifications.openIn` says at that moment: the
  channel's page on Twitch, or this window. The click arrives on a WinRT thread,
  which posts to the UI thread like the tray does (`TrayAction::Watch`, or `Chat`
  for a mention), so it also works from the tray: the window is shown first,
  because its graphics device has to be open before a stream is.

### Record state and pipelines

There is no monitor set. The key is `(channel id, quality)`, the same pair `StreamKey` carries.

- A followed channel is a row with `record: bool` (mirrored from config),
  `stopped: Option<NonZeroU64>` (the broadcast id the user stopped) and lazily
  fetched variant data. `set_record` writes the bool; `monitor_live` is what
  Hermes `stream-up` and the reconnect baseline call.
- A one-shot recording is a pipeline started now and not persisted:
  `RecordOnce` resolves the channel and records the live broadcast. It is
  answered then. The window shows the recording from the click on
  (`record_asked`), and takes it back after a refusal.
- Stop writes the current broadcast id into `stopped`. A restream has a new id,
  so it is not suppressed; `stream-down` clears the latch and the fetched
  variant data.
- No capacity check and no eviction: a runtime goes away when the last viewer
  leaves and nothing is recording. A scheduler with no consumers parks, so an
  idle stream costs neither polls nor fetches.
- Offline at activation: publish the error; the next Hermes event retries. No polling loop.

### Lifecycle

- `PipelineStop` stops the pipeline and remembers the broadcast in `stopped`; the
  channel keeps its `record` switch. `force` is the only thing that disconnects
  viewers.
- Turning `record` off stops the recording. A pipeline somebody watches goes on,
  and the last viewer releases it.

## Telemetry

- `StreamMetrics`, one per runtime: the segment tail, the variant and the last
  error. The live edge is read from the live window at snapshot time.
- Never copy a `Segment` or a `Reader` into metrics: `Segment` contains a
  `Reader`, and cloning it pins arena slots. Copy scalars.
- The snapshot is built on demand from app state + registry + metrics; the
  update bus emits at the mutation sites.

## Crates

- `crates/shared` (package `siphon-shared`): everything both sides agree on. The
  `riffle` module holds the serde message types, the `postcard` codec, the frame
  decoder and the compio client — no ZGUI and no daemon internals. `settings`
  is the per-client schema a UI persists for itself, `store` the versioned-JSON
  file layer it and the daemon's config both read and write through.
- `crates/daemon`: the backend app and the RPC server module; `registry.rs`
  owns pipelines, `app.rs` owns everything else.
- `crates/ui` (`siphon-ui`, binary `siphon`): the ZGUI window presented through
  the libplacebo renderer, the native tray and the Riffle worker. It owns the daemon lifecycle (`service.rs`): auto-start on launch and
  a process-level restart (`daemon.pid` in the app data dir, image-name check,
  `taskkill` fallback).
- `record` keeps its current pipeline and needs no protocol types.

## Tests

- Codec: roundtrip, partial header/payload, oversized frame, bad version,
  truncated postcard.
- Loopback server/client: Hello, GetSnapshot, intent ack, update delivery,
  slow-client disconnect.
- State projection: apply a snapshot plus a sequence of updates and compare
  against a freshly built snapshot (debug hash).
- `cargo clippy -p daemon --all-targets`, `cargo +nightly fmt`.
  No new unsafe in the RPC path, so no Miri requirement.

## Remote clients

Status: implemented. `config.json`'s `network.listen` binds QUIC listeners when
non-empty, and a client is admitted only after pairing (see "Identity and
pinning"). `ui.json`'s `connections` and `activeConnection` name the daemon the UI
talks to.

### Local

The pipe/socket stays the local transport. It *is* the access control (pipe
DACL, 0600 socket), there is no listener on a machine that does not need one,
and `probe`, `ensure_running` and restart are built on it. `Connection::Local`
means "this install's endpoint", not "a URL that says loopback": trusting
loopback would let any local process impersonate a daemon.

### Remote

One QUIC connection per UI carries both planes: the control plane on a
bidirectional stream, media as datagrams on the same connection. No second
credential, no second listener.

The carrier is built in `siphon_shared::riffle::quic`. The daemon's identity is
one self-signed certificate and one key in the state directory
(`quic-cert.der`, `quic-key.der`, 0600 on Unix), made on first use and **stable
across restarts**: a new key is a new pin for every client. It logs the pin
once per bound address. The pin is the SPKI's SHA-256 as lowercase hex, so a
re-issued certificate with the same key would not be a false alarm.

The client installs a `rustls` `ServerCertVerifier` that accepts a certificate
only if its SPKI hashes to the pin; the TLS handshake signature is still checked
against the presented certificate through rustls' own verifier. The pin is 64
hex characters, with an optional `sha256:` prefix. A mismatch is a
typed `quic::Error::PinMismatch` carrying both pins; an empty pin is
`PinMissing` before any packet is sent. `Client::connect_quic(endpoint, pin,
identity, version)` takes the pin as a parameter; the pairing screen keeps it,
and `Client::connect_quic`'s sibling `riffle::Pairing` is the flow that produces
it (below).

One bidirectional stream is the control plane. On accept, the daemon wraps the
read and write halves in the same `AdminStream` the pipe uses and puts it on the
same kanal queue, so the app loop, the handshake, the snapshot and the intents
run unchanged; a connection that opens no stream costs one waiting task and
nothing else. The `--no-admin` flag disables both carriers.

`network.listen: Vec<String>` is the only switch. Empty means no UDP listener at
all, and a local install uses the pipe. Non-empty binds those `host:port`s, and
**remote clients get full capability** — `ApplyUpdate` and `SetRecordDir`
included, because the operator of a remote daemon is the same person. There is
no per-intent capability gate; the gate is `listen.is_empty()`, and
`RemoteCapability` is deleted. Nothing binds loopback QUIC on the daemon's
behalf: the pipe is the local transport.

A subtlety worth keeping: quinn does not announce a bidirectional stream to the
peer until the stream carries bytes. The client writes its `Hello` immediately
after `open_bi`, which is what completes the server's `accept_bi`.

### Identity and pinning

- A self-signed certificate per side, no CA. The pin is the SPKI's SHA-256: the
  key, not the certificate wrapper, so a renewal is not a false alarm. The
  daemon's is in its state directory (`quic-cert.der`, `quic-key.der`); the
  client's is in its own app data directory (`quic-client-cert.der`,
  `quic-client-key.der`), both 0600.
- The client presents its certificate on every connection and the daemon
  demands one (`ClientCertVerifier`, `client_auth_mandatory`). Its SPKI must be
  in `peers.json` in the daemon's state directory:
  `{ "peers": [ { "id", "name", "spki", "added_ms", "last_seen_ms" } ] }`,
  written pretty so editing it by hand is the supported path. Deleting an entry
  is revocation; the daemon re-reads the file once a second into the verifier's
  snapshot, refuses the key from then on and closes the connections it still
  has, without a restart — and adding one by hand works the same way. Only the
  loop writes the file: every write is a read-modify-write, and two at once
  could undo a revocation. The verifier never touches a file:
  rustls calls it synchronously on the reactor thread, so it reads an in-memory
  snapshot (`TrustSnapshot`) and the loop's tick (`Trust::refresh`, `compio::fs`)
  publishes a new one when the parsed value changes. A refresh that cannot
  parse `peers.json` logs and keeps the previous snapshot; only startup treats
  it as fatal.
  `id` is the first 16 hex of `spki`; `last_seen_ms` is refreshed at most once a
  minute. A malformed file is a startup error, never a silent empty allowlist.
- Pairing is a typed code, not a pasted string, and it exists because the
  allowlist starts empty: while a window is open the verifier also admits a key
  that is *not* in `peers.json`, and that provisional connection may send
  exactly one `ClientMessage::PairConfirm { sas, name }` and nothing else.
- The window is `pairing.json` in the state directory — a file, because
  `siphon-daemon pair` is a second process from the daemon that owns the
  listener. `pair` writes the window (120 s by default), prints
  `network.listen` and the daemon's pin, and waits. The daemon's listener
  publishes the attempt's code there as the handshake completes and logs it;
  `pair` prints it, asks `y/n`, and writes the answer back. The daemon adds the
  key only if the client's code repeats its own **and** the operator approved
  that exact code from that exact key, so approve in the terminal before
  confirming in the UI; either answer ends the attempt. Until it is answered, a
  different handshake replaces the attempt and `pair` asks again with the new
  code. A client that speaks as soon as it is connected is not pairing (it is a
  UI that thinks it is paired, retrying) and never becomes an attempt.
- The code (`XXX-XXX`, Crockford base32 so no letter is ambiguous) is derived
  from the TLS exporter (`export_keying_material`, label
  `EXPORTER-siphon-riffle`, context `riffle/1 pairing`) with both SPKI hashes
  mixed in, then truncated to 30 bits. The exporter covers the handshake up to
  the server's Finished, so an active MITM — two handshakes, two transcripts —
  produces two different codes and cannot relay the comparison. A code made from
  the two keys alone would be equal on both of its legs. The exporter does not
  cover the client's certificate, so a client can try keys until it gets a code
  it has seen; that is why an approval names the key as well.
- A provisional connection that has not confirmed by the window's end is
  dropped, and so is any message on it other than `PairConfirm`. A successful
  pairing closes the window and the connection becomes an ordinary one
  (`Welcome` plus the snapshot).
- A `y` with a matching code is the whole enrollment: afterward the client
  stores the daemon's pin in `ui.json`'s `Connection::Remote::fingerprint`
  (`ClientSettings::remember_remote`), and a mismatch there is a refusal, never
  a "connect anyway". The client half is `riffle::Pairing` — `begin` completes
  the handshake and stops so the code can be shown, `sas()` is what the screen
  displays, `confirm(name)` sends it — over an identity from
  `service::identity()`.
- The screen is the **Remote daemon** section of Settings, under Connections.
  Three fields (address, daemon key, code) and one button,
  because two facts come from the terminal and one from the handshake: `pair`
  prints `daemon key:` and the `address:`, and only after the UI has connected
  does it print `pairing code:`. So the button is a **two-step** one — the first
  press queues `Intent::PairBegin` (spawned, so the update stream keeps flowing),
  the worker answers `UiEvent::PairCode`, the panel shows the code and relabels
  the button `Confirm`, and the second press sends the typed code as
  `Intent::PairConfirm`. The worker compares it with its own `sas()` before
  spending the one attempt, so a mistyped code tears the provisional connection
  down and nothing reaches the daemon. A success is `UiEvent::Paired`: the
  window calls `remember_remote` and saves `ui.json`, and the worker returns
  `End::Paired(Target::Remote)` from the served connection and reconnects there.
  The client identity's public key is what the daemon pins in `peers.json`; the
  daemon key is not optional input, because `Pairing::begin` verifies the
  daemon's SPKI against it — there is no first-use trust.

### What remote costs

- `ensure_running` must not spawn, and `restart` cannot be process-level: the
  tray Restart degrades to an RPC exit request, or to "go restart it there".
- `probe` needs a connect plus handshake with a timeout, and "unreachable" must
  be distinguishable from "wrong fingerprint".
- Applying an update runs an installer on the daemon's machine. That is the
  operator's own machine, so it is allowed; the blast radius is still different
  from a local update's.
- No NAT traversal, no rendezvous. An address and a port, plus "use a tailnet or
  forward a port", is the honest scope.

### Version skew

One build today, two machines later. Because every install carries a daemon, a
mismatch is never a dead end — the UI can fall back to its own local daemon. So
the contract is exact-match `PROTOCOL_VERSION` with both versions named in the
refusal, rather than compatibility shims.

The protocol version now gates framing as well as messages, so a mismatch that
slipped through would be a corrupt picture rather than a clean error: gate on
the handshake, never open media before `Welcome`, and carry a capability set
(media framing, HDR, what the client can decode) because the two machines'
renderers genuinely differ.


## Open questions

- Update checking/applying: daemon or UI? Applying an installer restarts processes.
- Launch model: settled — the UI autostarts at login and starts the daemon.
  There is no service and nothing runs while the user is logged out; the
  installer's Run value and `--minimized` are in `notes/windows-installer.md`.
- Multiple UI clients: the protocol supports it, but only one tray/window is
  expected; decide whether to enforce single-instance at the RPC layer.

## Gotchas

- One thread, one reactor. A blocking send is a deadlock. `try_send` + writer
  task + control queue.
- Never hold a registry/app `RefCell` borrow across an `.await`.
- Updates are complete entity values; do not turn them into per-field patches.
  Coalesce by entity, never drop a revision silently.
- Do not put `Rc<Stream>` or `Reader` in events or snapshots; copy scalars and
  use `Weak` subscribers.
- `StreamKey` is `{ channel, stream_id, quality }` and names no login: the UI
  resolves that for display from its channel list.
- Quality is part of `StreamKey`. A change to or from sound alone is remove + add, with
  `force` if the old viewer must go.
- The UI never writes config; the daemon acks an intent and publishes the
  resulting config update.
- Hermes viewcount traffic can be frequent; coalesce `ChannelUpsert` per channel
  before the writer.


# Part III: the UI

## UI and video context

What the pages look like is in `ui-design-direction.md`, how frames reach the
screen in `windows-present.md` and `linux-port.md`, and where they come from in
`video-decode.md`.

The UI is ZGUI (fine-grained `reactive_graph` signals), and the protocol stays
free of ZGUI types. An `Update` names one entity and carries it whole, so the
signals *are* the state: `riffle::UiState` holds one per thing the view draws and
applies an update to the signal it names. A snapshot exists only for the first
connect and a reconnect. That is what makes ZGUI's reactivity pay: a viewer count
touches `channels` alone.

ZGUI renders the interface into a `Bgra8Unorm` texture, and libplacebo draws the
video and that texture into the chain's buffer. Both use one Vulkan device
(`pl_vulkan_import`).

### Resizing

The interface texture and the inner renderer are rebuilt for the exact window
extent at every resize event. A rebuild replaces nothing until its replacement
exists. It used to free the interface view first; when the renderer for the new
extent could not be built, the next frame composited through the freed texture
and libplacebo took the process down. A lost device reaches that failure.

The inner renderer's atlas textures are moved onto the replacement: the atlas
*policy* (which tile holds which glyph) lives in the window's content cache, above
the renderer, and it believes every tile it placed is resident. A fresh empty
atlas would draw the rectangles and nothing else.

The dev profile optimizes the dependencies and `siphon-ui`, because a drag is a
CPU-bound frame loop.

### The tray and a hidden window

Closing the window puts it away in the tray: ZGUI's close request is vetoed and
the surface hidden, and the tray's Open (or a second launch of the program, which
posts the same message) shows it again. Two facts about Windows decide how the
hidden state is handled:

- ZGUI's `occluded` signal never comes true, because winit's Windows backend emits
  no `Occluded` event.
- A hidden window is handed no frames at all, so nothing that runs in a frame runs
  while the window is in the tray.

Hiding therefore ends with `SetProcessWorkingSetSize(-1, -1)`. What a window makes
resident is mostly driver code and first-frame work it never touches again: the
measured private working set goes from 134 MB to about 1 MB while hidden, and only
~2-5 MB faults back when the tray shows the window. Only a hidden window asks: on
a visible one the same call would turn the next pointer move into faults.

A window in the tray also closes its graphics device (`window_renderer.rs`),
because what the device holds (the window's buffers, the interface's textures,
shaders) is video memory another program could use. The tray's Open builds it
again before it shows the window.

A stream that is open there plays on as sound alone (`Player::set_picture`). Its
decoder closes at the next keyframe, and from there on the player only keeps the
compressed packets, always from the last keyframe that the clock has passed: two
seconds on Twitch, 1 to 4 MB. Open starts a decoder on them, and drops the frames
before the clock, so the picture returns after one such stretch is decoded, in
step with the sound. Closing at a keyframe is what makes that possible: earlier
ones are decoded already and gone. A paused stream closes at once and is sought to
where it is on Open, since its packets are held. Until a frame is there, the tile
shows its blurred preview.

No frame runs the watch tick in the tray, so ten times a second the tray's
timer thread asks the UI thread to look (`tick_in_tray`): it steers and reports the
streams like the tick does, and closes those that have ended. It opens none.

ZGUI never learns of this. It holds a stand-in for the renderer, and its glyphs
and pictures are read back into memory (`atlas_copy.rs`), since ZGUI rasterises
them once and would draw from an empty atlas otherwise. Uploads made while there
is no device go to that copy. The first frame on the new device answers
`Recovered`, which makes ZGUI draw everything again.

The decoder's own D3D12 device closes with the last picture, also in an open
window.

Not covered: a minimized window, and one that is covered by another, keep the
device.

Tray actions run in the tray's window procedure, not through a channel, for the
same no-frames reason: an action queued for a frame would wait for the window it
was meant to open.

### The icon

The executable carries `icon.ico` as an `RT_GROUP_ICON` resource, linked in by
`crates/ui/build.rs` (`llvm-rc` writes a `.res`, `rustc-link-arg-bins` puts it on
the link line). Explorer, the installer's shortcuts, a pinned taskbar button, the
Apps & features entry and Task Manager read the image's resources rather than the
running window's.

The window sets its own with `WM_SETICON` (`tray::set_window_icon`), a small and a
large one: the taskbar's window preview shows the window's icon, never the
executable's.

The tray and the window pick an image from the file's own directory (16-byte entries naming
width, height, length and offset), not with `LookupIconIdFromDirectoryEx`, which
parses a resource *group* directory (14-byte entries) and answers an id that
indexes nothing in the file. The bits are copied to a heap buffer first:
`CreateIconFromResourceEx` wants them DWORD-aligned and an entry begins wherever
the directory says.

### Memory

Measured on a debug build before the composition swapchain; private working set is
what Task Manager's Memory column reports:

| what | private working set | commit | VRAM |
| --- | --- | --- | --- |
| a process that creates only this wgpu Vulkan device | 45 MB | 260 MB | 200 MB |
| the same window on ZGUI's own wgpu renderer | 133 MB | 466 MB | — |
| this window, `MemoryHints::Performance` (the default) | 138 MB | 418 MB | 474 MB |
| this window, `MemoryHints::Manual { 4..8 MiB }` | 134 MB | 228 MB | 247 MB |
| the same window hidden in the tray | ~1 MB | 228 MB | 247 MB |

Almost all of it is what a GPU UI is: the Vulkan instance and device, and ZGUI's
renderer, text engine and scene. `Performance` has gpu-allocator carve 128 MiB
device and 64 MiB host blocks, which is the difference between the two rows.
