# Video decode

Where decoded frames come from, per OS, and how they reach libplacebo without a
copy. The renderer does not change: `pl_render_image` still draws one `pl_frame`
per video frame into the swapchain (`notes/linux-port.md` for the Windows and
Wayland chains).

**Decision: VA-API on Linux, D3D12 Video on Windows. Vulkan Video and D3D11VA
are not used.** Both backends are implemented.

## Vulkan Video is out

Measured on `shivering` (Intel N97, ADL-N `8086:46d1`, i915, Mesa 26.2.6,
Vulkan 1.4.354):

- ANV advertises a decode-capable queue family (`QUEUE_VIDEO_DECODE_BIT_KHR` is
  printed for it) and the `IMAGE_LAYOUT_VIDEO_DECODE_*` layouts, but **no**
  `VK_KHR_video_queue` / `VK_KHR_video_decode_h264|h265|av1` extension. The queue
  bit is core Vulkan 1.3; the codec extensions are what a decoder actually needs,
  and Mesa does not expose them for this GPU.
- `MESA_VK_ENABLE_VIDEO_DECODE=1` changes nothing (`notes/linux-port.md`
  recorded the same on 26.2.5).

That alone rules it out here. The wider argument holds too: Vulkan Video decode
would be a third backend to keep working per driver and per codec, on top of the
two the OS vendors already ship and test. Twitch is H.264, which both VA-API and
D3D11VA have covered since forever. The Vulkan decode path in the spike
(`crates/video/src/gpu.rs`, `hw.rs`, `AV_PIX_FMT_VULKAN`) went away with the
crate.

## The box decodes; Fedora's driver build does not

The earlier "this box cannot decode" was a packaging artifact, not hardware:

- Fedora's `libva-intel-media-driver` is the **free** build. `vainfo` lists only
  MPEG2, VP8, VP9 and JPEG, and FFmpeg's VA-API path dies with
  `No support for codec h264 profile 100`.
- RPM Fusion's `intel-media-driver` (nonfree) installs
  `/usr/lib64/dri-nonfree/iHD_drv_video.so`, which libva prefers. With it,
  `vainfo` reports H.264 Main/High/ConstrainedBaseline, HEVC Main/Main10/Main12
  and AV1 decode, and a test H.264 MPEG-TS decodes cleanly.
- Media engine state is healthy: GuC 70.49.4 and HuC 7.9.3 loaded and
  authenticated, VP9 hardware decode worked even under the free driver.

So a failure to open the device must name the package, not just fail:
"install intel-media-driver from RPM Fusion" is the whole fix for a Fedora box.

## Linux: VA-API, imported by libplacebo

FFmpeg decodes into `AV_PIX_FMT_VAAPI` surfaces on `/dev/dri/renderD128`, and
libplacebo maps them itself:

- `pl_test_pixfmt_caps` accepts `AV_PIX_FMT_VAAPI`/`AV_PIX_FMT_DRM_PRIME` when the
  GPU's `import_caps.tex` has `PL_HANDLE_DMA_BUF`
  (`src/include/libplacebo/utils/libav.h`, `libav_internal.h:647`).
- `pl_map_avframe_derived` runs `av_hwframe_map(…, AV_PIX_FMT_DRM_PRIME,
  AV_HWFRAME_MAP_DIRECT)` on any other hwaccel format, then
  `pl_map_avframe_drm` creates one `pl_tex` per plane with
  `.import_handle = PL_HANDLE_DMA_BUF`, the layer's fourcc and
  `object->format_modifier` (`libav_internal.h:1165-1205`).
- `pl_avframe_params.tex` is only required for non-hwdec formats, so the VA-API
  path passes the frame alone; `pl_unmap_avframe` after the render returns it.

**Device prerequisites**, both already present on ANV here:
`VK_EXT_external_memory_dma_buf` and `VK_EXT_image_drm_format_modifier`, plus the
`drmFormatModifier` feature. libplacebo only advertises DMA_BUF import when
`vk->GetImageDrmFormatModifierPropertiesEXT` exists (`src/vulkan/gpu.c:315`), and
it can only be enabled at device creation — which the UI already controls through
the wgpu-hal create callback used to add the FFmpeg extensions.

Risks to check with real frames: iHD exports surfaces with vendor tiling
modifiers, and `pl_fmt_has_modifier` must accept them for NV12; a rejected
modifier fails the map, which the decoder must treat as "this backend cannot feed
the renderer", not as a broken frame.

## libav: yes, dynamically linked, LGPL accepted

The UI decodes through FFmpeg; `libplacebo-sys` builds libplacebo's glue for it.

Two separate decisions were in play, and only one of them changes:

- **Patents — unchanged.** Hardware decode keeps the codec implementation in the
  GPU driver, which the vendor licenses. libavcodec still parses the bitstream,
  but a hand-written parser would be just as exposed, so nothing about the patent
  position moves either way.
- **LGPL — now accepted, because it is cheap to discharge.** The earlier plan
  avoided FFmpeg only to keep the license obligation off the Windows
  distribution. Keeping it is a one-time packaging cost: dynamic linking only
  (ship the FFmpeg DLLs unmodified beside the exe), the license text, and a
  pointer to the corresponding source. Static linking is the case that would
  force shipping object files for relinking — not doing that. Use an **LGPL
  shared** build (BtbN's `lgpl-shared`), never a "full" one: those link
  x264/x265 and make the whole distribution GPL.

What tipped it was effort, not law. Driving VA-API and D3D12 Video by hand still
means owning an H.264 parser, DPB and reference-list management — weeks of work
that buys nothing, since the licensing answer is the same either way. libavcodec
is the orchestration every player uses.

## Windows: D3D12 Video

`decode/d3d12.rs`. libplacebo draws through Vulkan, so D3D12 only
decodes, on a device opened on the Vulkan adapter's LUID, and each frame
crosses into Vulkan:

1. `FFmpeg` decodes into `AV_PIX_FMT_D3D12` textures (`AVD3D12VADeviceContext`
   gets our `ID3D12Device`; the structs are spelled out by hand).
2. A compute queue waits on the frame's decode fence and copies both planes into
   a pooled pair of single-plane textures (`R8`/`R8G8`, or `R16`/`R16G16` for
   P010), then signals its own shared fence.
3. The renderer imports each pooled texture once by NT handle
   (`VK_EXTERNAL_MEMORY_HANDLE_TYPE_D3D12_RESOURCE_BIT`), wraps it with
   `pl_vulkan_wrap`, and releases it to libplacebo behind the fence, imported as
   a timeline semaphore. `pl_frame_from_avframe` supplies color and layout.

libplacebo has no D3D12 handle type, hence the raw `ash` import.

### Why the planes are copied (measured 2026-12-25, RTX 3060 Ti + 7950X iGPU)

- A shared NV12 texture imported as `G8_B8R8_2PLANE_420_UNORM` reads back
  exactly on AMD. On NVIDIA luma is exact and **chroma is wrong at every size**
  (640x368 to 3840x2160) and flag combination tried: the two APIs place the
  second plane at different offsets.
- Single-plane textures agree on both, but only when written by a direct or
  compute queue. Written by the **copy** queue, AMD reads the chroma texture
  back scrambled after its first row.

So there is one path for every vendor: one GPU copy per frame. A side effect is
that decoder surfaces return to `FFmpeg` at once, so queued frames pin pool
textures (grown on demand, at most 96) and not the decoder's.

A pair of textures is 3.1 MB at 1080p, and a playing 60 fps stream uses about 16
of them (`DEFER_BOUND` waiting for the clock, a few in the slot, one mapped).
Holding 24 instead took 37 MB more per stream on an RTX 3060 Ti. In normal playback
neither skipped a frame, with one stream or four. With decoding slowed down in six
spells of 0.5 to 3 s, 12 skipped 72 of 2,000 frames and 24 skipped 39.
A stream that is not drawn (Settings is open, the window is hidden) used to fill
the slot, which more than doubled that for good. The slot now keeps only the
newest frame once nothing was drawn for 250 ms, and the pool lets go of a pair
that 240 frames went by without.
From then on its frames also no longer count towards `DEFER_BOUND`. Until 2027-01-01
they did. At 60 fps and more the bound was reached before the 250 ms were over, so
no frame was decoded and none could clear the slot. The position stood still, and
catch-up sped the sound up until it ran dry.

The decoder reuses surfaces as references on its own queue, so `push` waits for
outstanding copies before sending the next packet. At live pace they are long
done.

`decode::d3d12::tests` decodes H.264 and HEVC Main10 clips, reads the imported
planes back through libplacebo and compares them byte for byte with `FFmpeg`'s
software decode. `VK_LOADER_DRIVERS_SELECT=*amd*` (or `*nv*`) picks the GPU.

### Measured live (2026-12-25, RTX 3060 Ti, one 1080p60 channel, ~40 s)

- Packet to decoded and copied, waited for on the CPU: 1.9 ms mean, 5.1 ms max.
  The decode thread's wait before the next packet never passed 0.04 ms.
- Queued for the renderer: 1.5 ms mean, 6 ms max, never more than one frame
  behind. 60 presented/s, 0 late, 0 underruns.
- A frame is drawn about 43 ms ahead of the audio clock: `flush_pending`
  releases frames up to 50 ms early (shared with Linux).
- Behind the daemon's newest live edge: roughly 1.6-2.6 s.

Not measured: present-to-photon, and audio device latency.

### Building it

`cargo build --workspace`, with `FFMPEG_DIR` naming a shared FFmpeg whose `bin` is on
`PATH` at run time.

The Nix payload and installer ship FFmpeg: `nix/sources.nix` pins BtbN's
`win64-lgpl-shared` 9.1 build, `nix/msvc.nix` exports it as `FFMPEG_DIR` (so
`nix develop .#windows` has it too), and `siphon.exe` gets `avcodec-63.dll`,
`avutil-61.dll` and `swresample-7.dll` beside it. That build is configured
`--enable-version3`, so it is LGPL-**3.0**-or-later, and it links a long list of
third-party codec libraries into `avcodec` that Siphon never calls (`avcodec` is
about 91 MB uncompressed). BtbN ships no notices for those; a decode-only
FFmpeg of our own would drop both the size and that gap.

On a pin bump, take a month-end `autobuild-*` tag (the daily ones are deleted
after two weeks) and re-check `AVD3D12VADeviceContext` and the leading fields of
`AVD3D12VAFrame` in `hwcontext_d3d12va.h` against `decode/d3d12.rs`. Both match
n9.1-70.

**No fallback.** Old GPUs and some IGP drivers expose D3D11 decode with no
usable D3D12 video device. That is reported at open time, not worked around.

## Software decode stays refused

Unchanged: no libavcodec H.264/HEVC decode on licensing grounds. A codec the GPU
cannot decode in hardware means no video, reported at open time — never a silent
software fallback.

## Shape in the code

Not in a separate crate: the spike is gone (`notes/linux-port.md`). It lands in
`crates/ui` as `decode/`, picked by `#[cfg]` like `Chain`, not a trait object
(only one backend is ever linked):

| item | linux | windows |
|---|---|---|
| `HwDevice::open()` | VA-API on the render node | D3D12 on the Vulkan adapter |
| `Mapper::map` | `pl_map_avframe_ex` (+ libplacebo's DRM derivation) | NT handle per plane → `pl_vulkan_wrap` |
| `Mapper::unmap` | `pl_unmap_avframe` | destroy the two wrapped textures |

Above the seam: demuxer, decoder, the stream clock (`clock.rs`), and the
container-color fix-up (`player.rs` — HEVC overwrites `avctx->color_*` from a VUI
that says nothing while the container says BT.2020/PQ). Audio decode plus
`cpal` output lives in the same module (`AudioDecoder`, the ring and the
audio-master clock in `clock.rs`, the way from a packet to the ring in
`sound.rs`); `output.rs` finds the device it plays on.

The decode thread (`Runner` in `player.rs`) has one value for each thing that
changes: `Flow` says whether it plays, `Seek` (`seek.rs`) how far a seek is, and
`Picture` and `Sound` hold the two tracks. What the window reads is in `Shared`
(`shared.rs`).

## Measured live (2026-12-14)

End to end on this box (ADL-N iGPU): a real Twitch 60 fps stream at 720p60
(anonymous-token variant cap) plays sustained at exactly 60.0 fps of puts
(300 frames per 5 s), 0 late, 0 seek-dropped, 0 producer drops, audio at
realtime with underruns confined to startup. A generated 1920x1080@60 mock
fixture (120×2 s TS segments through `servermock`) reaches the same steady
state at release speed — verified over a full 240 s fixture runway:
12227 puts vs 12224 presented (gap ≤5, the mapped frame in flight),
0 late / seek-dropped / feed / sample drops, underruns frozen at
their startup value (4) for the whole broadcast. Getting there took
three more fixes beyond the slot queue. The presented gap that
preceded the queue was put bursts landing between draws and
overwriting the one-deep slot unseen (measured: ~15–25 presented/s
against 60 puts/s). Slot eviction at segment bursts (gap 5528 by
run end) and a ~123 draws/s composite churn traced to two places:
puts raced in bursts because the bound-wait throttle either slept
the decode thread (starving the audio it waited for, underruns past
100; a covered wait once slept ~10 s realtime toward a far-ahead
frame) or escaped into early puts that evicted queued frames; and
every present returned the inner wgpu renderer's `Skipped` outcome,
which asks zgui for an immediate retry frame — doubling draw and
composite work on the shared iGPU. Admission deferral (below), a
timed flush, and returning `Presented` on chain success brought
presented to parity; the lane-open supply freeze (producer pause
closing its registration, scheduler parking and clearing its
window, ~15–20 s gaps with underruns in the hundreds) is fixed by
the pause drain-drop in `notes/riffle.md`.
What it took, beyond the path
above:

- The VA-API surface pool must have room for every frame held outside the
  decoder (`extra_hw_frames`, on top of what FFmpeg sizes for the codec). At
  the default pool the decoder stalls on surface exhaustion, coupling decode
  rate to the present rate (~4 fps of puts with the decode thread blocked
  in the driver, not computing).
- The client's read future must never be dropped mid-flight (split
  reader/writer halves, pinned read): cancelling a submitted socket read
  loses the bytes the kernel already copied and desyncs the frame stream
  (measured: garbage 1.24 GB length after ~85 s of media traffic).
- The TS audio config's `timescale` must be the TS clock (90 kHz), not the
  AAC sample rate the parser reports — the parser's value inflated the
  audio clock by 90000/sample_rate and every video frame read as late.
- Producer replay dedup keys on (segment, per-track index), not scalar-max
  pts: video pts are non-monotonic in decode order, so a pts frontier
  falsely skips B-frames behind a P-frame.
- The media sender's held frame needs a retry flag, not just a wake: the
  park latch watches the queues, and a held item is in neither (see
  `notes/riffle.md`). Without it the pipe lane wedges at the first full
  out buffer.
- The audio output stream starts on the first produced samples (and
  pauses across a seek) instead of at thread start: an empty ring waiting
  on the lane open counted as underruns, dozens before the first packet.
- Decoded frames queue pending and flush to the slot as the audio clock
  reaches them: putting frames as decoded presents each producer batch
  seconds early, then freezes — measured as slot pts frozen for seconds,
  then jumping ~10 s. The throttle is now at packet admission, not a
  sleep: past `DEFER_BOUND` held frames the loop defers compressed
  video packets (no surfaces pinned) and decodes audio first — FIFO on
  one thread starved the ring whenever a burst arrived video-first —
  draining deferred packets FIFO before what arrives, below the bound
  (once any packet is held, all later video queues behind it: decoding
  a later packet first loses its references, measured as h264 POC
  errors). Flush puts every clock-due frame, with a 4 ms timed flush
  when nothing arrives: packet-arrival pacing alone caps puts at
  the audio packet rate (~47/s), and the backlog then ages into late
  drops (measured: late storm past 1000 after the open freeze).
  Sleeping the decode thread to pace puts was tried and rejected: it
  stalls the audio decoding the clock runs on.
- The feed into the decoder queues and drains with backpressure instead
  of dropping on a full channel (and the client's media queue awaits
  space instead of `try_send`): the lane-open burst overflowed both and
  dropped ~560 packets / ~118k audio samples that now arrive whole.
- Video has its own way to the screen. `siphon-present` (`window_renderer.rs`)
  waits for each refresh of the display (`refresh.rs`), takes from every slot the
  frame that belongs there, and has libplacebo draw it under the interface texture
  as ZGUI last left it. ZGUI is not asked, so it only draws when the interface
  changes, and a window thread that is busy does not hold the video up. Without a
  new frame nothing is presented. Until 2026-12-31 a 16 ms timer flipped a hidden
  element to make ZGUI draw: it ran beside the display's refreshes, and could not
  show more than 62 frames a second.
  * Both ways to the screen are behind one lock (`Shared`), which also covers
    ZGUI's uploads: wgpu and libplacebo share one Vulkan queue.
  * Settings, presets and tile places are the window thread's.
    `UiRenderer::follow` copies them over, for every frame of ZGUI's and at every
    watch tick. A tile that moves takes its picture along in the same frame.
  * While a border is dragged on Windows, a size step is answered by the window's
    thread, video included, and the video thread keeps out of its way until DWM has
    it. Between steps it goes on at every refresh, at the size of the last one, as
    ikenaim's render thread does. Until 2027-01-01 the watch tick showed the video in
    a drag, but Windows' own loop hardly runs the tick while the pointer rests.
    A minimized window takes its frames but draws none.
  * On Windows the refreshes are those of the monitor the window is on
    (`IDXGIOutput::WaitForVBlank`), asked anew at every refresh, as a full screen
    window is shown at exactly those. `DCompositionWaitForCompositorClock` follows
    one monitor wherever the window is (measured with 320 and 144 Hz ones: the
    320 Hz one, which is also the main one), so it is only used where no graphics
    card has the monitor. A thread is sometimes woken late, so `Rhythm` smooths the
    times. On Linux they are worked out from what the compositor last reported,
    which is about the window's own display.
  * Full screen on the 144 Hz monitor still went through Windows' compositor for
    every frame (2026-12-31), so when a frame really lights up there is not known.
- Which frame belongs to a refresh is up to `VideoSlot::take`: the one meant for the
  time nearest to it. The sound's clock goes in steps of a buffer, so it is
  smoothed first (`Steady`), and the line between two refreshes keeps away from
  the frames (`Cadence`), or 60 fps on 60 Hz would double and drop frames around
  every moment where the two drift past each other. A live 60 fps stream in the
  cloud, software drawing, 24 s at normal speed each: frames shown 8 ms or more
  away from their place went from 8.6% to 0.6%.
- `present()` must return `Presented` when the libplacebo chain succeeds: passing
  the inner wgpu renderer's `Skipped` outcome through asks zgui for an immediate
  retry frame, doubling draws and GPU composite work on the shared iGPU.
- The watch tick (50 ms while a stream plays) opens and closes streams, steers
  catch-up, and updates the controls. A tick is timed from when the last one was
  due, not from its end, and what all streams need of the wall (`Look`: the live
  members, the main stream, the live edges) is looked up once per tick, never
  once per stream.
- The slot is a bounded queue (56), filled 50 ms before frames are due. The frames
  in it count towards the 12 held ones. When several are due, the newest is shown,
  however late it is, and the others make way. Without that, frames that piled up
  while the window was held up, or on a display a little slower than the stream
  (59.94 Hz), kept the picture up to 0.9 s behind the sound.
- One stream is one thread (`siphon-decode`), besides the sound output's own.
  Its feed and its commands are two channels it looks into itself, and a `Bell`
  that both ring wakes it when there is nothing to do. While frames wait on the
  clock it sleeps 4 ms at a time instead: only `thread::sleep` is that exact on
  Windows, a timed wait there takes up to 16 ms.
- Closing a player does not wait for its thread, which can be in the middle of a
  frame. `join_closed` waits for them all when the program ends. On
  Windows the tray's handler holds the players and the graphics device, so it is
  dropped first: left to the end of the process, closing the device crashed.
- A replaced frame is unmapped once the GPU is done with it, which the window
  waits up to 2 s for (`GPU_WAIT`). A card that takes longer hangs: the videos
  then stand still, the window says so and goes on, and every draw looks again.
- Raw decode capacity of this iGPU (ffmpeg VA-API, looping 1080p60 file):
  aggregate throughput saturates at ~350 fps — 1 stream 171 fps, 2×~127,
  3×~96, 4×~80, 6×~57 (borderline), 9×~38. Four 1080p60 streams are
  comfortable; nine (540 fps) are not possible on this hardware.

- Audio clock counts interleaved samples, not mono frames: the ring counters are
  in f32 values, so stereo playback needs `consumed / channels`. Treating them as
  frames made the audio clock run at 2× wall time — video raced through pending
  frames at ~90 fps then starved for 0.5 s at segment cadence (measured on
  denny/1jdab1; fixed with a stereo-clock unit test). The clock now also queues
  speed-tagged anchors per stretched chunk.
- Zero-buffer live join: the UI sends `buffer_ms: 0` (forward on arrival, no
  producer pause), the scheduler's first reload sends only the newest playlist
  segment to a non-backlog live lane, and the fresh lane anchors there. Measured
  on real denny and 1jdab1: live latency dropped from ~29–30 s (whole 15-segment
  window replay) to 2.6–3.7 s (then ~1.5–2 s under Catch-up), 60 puts/s =
  60 presented/s, 0 put/frame gaps, 0 late/resyncs/drops; 4×mock 1080p30 wall
  locked 30 puts/s = 30 presented/s with 0 put gaps and one startup frame gap.

### Wall mixer and sync groups (2026-12-15)

Each wall strip now has Mute, Solo, a gain fader and a pan fader, and audio is
routed independently of the focused anchor. Mute is applied in the output
callback by ramping the target gain to zero while still popping the ring: the
audio clock, video pacer and sync tap keep running, so mute/unmute does not
seek or drop frames and a mixer-muted stream still participates in group
listening (which taps pre-fader samples).

Measured on two real 60 fps streams (`ThePrimeagen`, `Wirtual`; the other two
configured channels were offline at test time): both held 60 puts/s = 60
presented/s across mute, multi-solo, mute-wins-over-solo and unmute routing
changes, with 0 late frames, 0 sample drops and audio underruns flat at their
startup values (19 and 54). The routing log matched the expected transition
sequence, and fader clicks reached the callbacks (`gain 0.15`, `pan 0.10`).
Syncing those unrelated streams took one 5.25 s listening pass and reported
`Could not sync: no shared audio between ThePrimeagen and Wirtual.` rather
than applying a bogus offset (group status `Not synced`).

Measured on the four-channel 30 fps mock wall (`mocka`–`mockd`, `SPEED=1`):
all four held 30 puts/s = 30 presented/s, 0 late, 0 sample drops, underruns
flat at their startup values (6, 14, 5, 7) through two sync passes. Grouping
`mocka + mockb` measured `mockb` late by 1307 ms and delayed it that much
(`Group synced. mockb delayed by 1.31 s.`); unsync then resync measured the
residual at 27 ms and delayed `mockb` by 0.03 s, confirming the first pass
aligned them. During the 1.31 s output delay the stream paused transport
(no frames put for the delay interval, then resumed at the same rate) with 0
late/dropped frames and 0 sample drops.

## Open

- Whether ANV accepts iHD's NV12 modifier on ADL-N. One frame answers it; if not,
  the fallback is a VA-API surface copy into a linear export, which is still one
  copy fewer than a host round trip.
- 10-bit: HEVC Main10/P010 for HDR, and whether the container metadata path
  carries over unchanged.
- Whether the player wants `AV_HWFRAME_MAP_DIRECT` only, or also a read mapping
  for the CPU-side color probing that `player.rs` does today.
