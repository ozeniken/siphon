# Windows presentation

`crates/ui/src/chain/windows.rs` picks the chain: the composition swapchain
(`chain/composition.rs`), or the Vulkan one Linux uses (`chain/wsi.rs`) where
that is unavailable. `SIPHON_PRESENT=vulkan` forces the second, to compare.

CI presents two frames through the private interfaces on Windows 11 at every push
(`presented_frames_reach_the_window`). It does not run Siphon's window on them, or
a resize (`nix-build.md`, "Checks"). The design was measured in a prototype
(`vk-dxgi-fps --comp`, outside this repository) on one PC, Windows build 26100
with an NVIDIA card. Siphon 1.0 runs it on the same PC.

## Why not `IDXGISwapChain`

A DXGI swapchain cannot tie a frame to the window's new size, so a border drag
shows one without the other. The composition swapchain API
(`IPresentationManager`) and DirectComposition can.

## At rest

Three buffers of exactly the window's size, presented by the manager. They are
allocated `ALLOW_DISPLAY`, so they can reach independent flip. libplacebo draws
into them through Vulkan (`interop.rs`). Two shared fences order the two APIs on
the GPU, as in ikenaim (`render.rs`, `docs/PROOF.md`):

1. The buffer's event says that the compositor let go of it.
2. The D3D12 queue signals `ready`, and Vulkan waits for it before it draws.
3. Vulkan hands the buffer to the external queue family and signals `rendered`.
4. The D3D12 queue waits for `rendered`, then presents.

Siphon left out step 2 until 2027-01-01. Vulkan could then draw while the queue
still had work for earlier presents. Measured on 1.0 that day with one 1080p60
stream and the window at rest (SDR, 144 Hz): the buffer's own last present had
finished in all 7,239 frames. So step 2 guards against a case that did not occur
there, at a cost of 0.01 ms a frame, 3.8 ms at most. The horizontal bands seen on
1.0 have another cause, or come up while the window moves or resizes, in full
screen or in HDR, which were not measured.

## In a border drag

The same manager, with three buffers of the monitor's size, which grow in steps
of 256 if the window outgrows them. They are made on the first `WM_SIZING` of the
drag, before the window has changed size, and go when it ends. The window clips
what it does not cover.

DWM hands out a synchronization object for each size step. The window procedure
takes it and has the toolkit draw the new size. The frame is then shown like this:

1. `SetSynchronization(object)` on the composition device: its next commit
   belongs to the resize step.
2. `NtDCompositionSynchronize` names that commit with a new id.
3. `SetSyncId(id)`, present, `SetSyncId(0)`: the present belongs to the commit.
4. `Commit`, then `SetSynchronization(null)`.

Windows makes no object for a window whose client area is the whole window
(`DoesQualifyForResizeOptimization` in win32k, build 26100), and Siphon's is one,
because it has no system frame. From the first `WM_SIZING` to the end of the drag
`WM_NCCALCSIZE` therefore makes the client area one pixel taller than the window.
That row is never seen. ikenaim has a system frame and needs nothing like it. A
drag without an object is in the log.

DWM then applies the frame and the new size together. An id is good for one
commit, and there has to be a commit before the next is asked for. A frame that
answers no step carries none. A step waits at most 100 ms for its frame, then lets
the window go without it.

This is what ikenaim does (`crates/ikenaim/src/comp.rs`, 293766b), which grew out
of the same prototype. Until 2026-12-27 Siphon used composition textures in a
drag, as the prototype once did, because the prototype's drag on the manager let
frames run ahead of the window. The cause was one id reused for a whole drag. With
a new one per step, ikenaim's scripted drags cut no frames in SDR, and 3 in one
left-edge drag in HDR. Two sets of buffers, their hand-over at both ends of a drag
and the textures' reuse rules are gone with them.

Each step is let go with `LayoutCompleted`, from a message posted to the window
right after `WM_SIZE`. The window has a redirection bitmap, and for such a window
doing it inside `WM_SIZE` leaves the step's one second timeout running. A pause in
the drag then lets it fire, and the rest of the drag is not synchronized.

ikenaim creates its window without that bitmap (`WS_EX_NOREDIRECTIONBITMAP`) and
measured about twice the peak `WM_SIZE` rate. Siphon keeps the bitmap: the
maintainer decided on 2026-12-27 that the difference is not worth a ZGUI change.

The surface is set to premultiplied alpha during a drag. That keeps it off a
display plane, where a present once got stuck when a drag started, and where one
with an id is never released. The frames are opaque either way.

Buffers wider than 4096 clipped 3 to 36% of a drag's frames in the prototype, on
composition textures. The cause is unknown and the manager's buffers were not
measured that wide, so they only get wider than that when the window is.

## What the disassembly says

A reading of the 26100 binaries (dcomp, dwmcore, win32k, dxgkrnl; nothing was
run) backs the points above, and these:

- A commit tagged with the resize object has to be made before the step is let
  go. One made later is shown untagged.
- The kernel holds the present until its commit is delivered, and the commit until
  the present has finished on the GPU.
- A second id for the same commit is refused. Composition textures take one for
  themselves, so they cannot share a commit with a present that has one.
- An ordinary manager's present waits for DWM's previous frame on the GPU before
  it frees a buffer, so the buffers need nothing more than their event.
- No 4096 limit was found that explains the clipping.

## Private interfaces

The resize object (user32 ordinals 2614, 2615, 2538), the D3D12 present and sync
id calls (slots of two undocumented COM interfaces), `NtDCompositionSynchronize`
and where the composition device keeps its channel handle are not documented by
Microsoft and can change in any Windows release. `BUILDS` in `composition.rs` lists the builds
that may use them: 26100, where they were tested, and 26200, which shares its
system files but was not tested. Every other build gets the Vulkan chain. To add
one, check those ordinals and slots against its symbols first.

A composition swapchain that fails while running, or that gives no buffer back for
half a second in a drag, is replaced by the Vulkan chain. That one has no step of a
resize in sync, so it only stands in: the first frame after a second, outside a
drag, goes back to a new composition swapchain. Each further failure doubles the
wait, up to about nine minutes, unless five good ones came before it. Until 2027-01-01 it stayed for the life of the
window, and one hitch in a drag made every later resize lag until a restart.

## HDR and SDR brightness

`chain/display.rs` subscribes to WinRT's `AdvancedColorInfoChanged` for the
monitor the window is on, and subscribes again when the window changes monitor or
the monitors change. The event reports the SDR white level, the peak and whether
HDR is on; nothing polls. Every report asks for a frame.

A new window waits up to 500 ms for the first report, so its first frame is
already in the display's format. A display that is not in HDR is given SDR white
as its peak, because Windows shows nothing brighter there.

`wants_hdr` decides before each frame: never when the setting is `Off`, always
when it is `On`, and with `Auto` when that monitor is in HDR. When the answer
flips, the composition chain makes new buffers (`B8G8R8A8` sRGB, or `R10G10B10A2`
PQ/BT.2020) and the Vulkan chain hints libplacebo to pick a new surface format.
The composition chain leaves it until the end of a resize.

Compared with ikenaim (2026-12-27): both read the same event and present the same
PQ format. The first report, the SDR peak and `On` came from there. Siphon already
did more on two points: it asks again when the monitors change, and drops late
events from a monitor the window has left. ikenaim's Gran Turismo 7 tone mapper is
for its own rendered light; a stream is mastered video, which libplacebo maps. Its
scRGB output takes twice the memory for no gain here.

## Corners and border

`chain/corners.rs` asks DWM for round corners (`DWMWA_WINDOW_CORNER_PREFERENCE`),
which bring the 1 pixel border and the shadow with them. DWM does the clipping, so
frames stay full rectangles. It squares a maximized or snapped window by itself,
but not a full screen one, so the request is dropped while the window has no
caption style. The app asks for the dark theme, which makes the border the dark
one on a light desktop too.

## To check on a PC

- Drag every border and corner, slowly and fast.
- Hold still for two seconds in the middle of a drag, then go on. The frame and
  the window should still move together.
- Resize by the left and top edges with HDR on, watching the opposite edge.
- Move the window between an HDR and an SDR monitor, both ways.
- Set HDR to On with the window on an SDR monitor.
- Turn HDR on and off in Windows settings, and move the SDR brightness slider.
- Maximize, minimize, restore, sleep and wake the display.
