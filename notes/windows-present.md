# Windows presentation

`crates/ui/src/chain/windows.rs` picks the chain: the composition swapchain
(`chain/composition.rs`), or the Vulkan one Linux uses (`chain/wsi.rs`) where
that is unavailable. `SIPHON_PRESENT=vulkan` forces the second, to compare.

**Status: compiled, never run.** The design was measured in a prototype
(`vk-dxgi-fps --comp`, outside this repository) on one PC, Windows build 26100
with an NVIDIA card. The port has not been on a screen yet.

## Why not `IDXGISwapChain`

A DXGI swapchain cannot tie a frame to the window's new size, so a border drag
shows one without the other. The composition swapchain API
(`IPresentationManager`) and DirectComposition can.

## At rest

Three buffers of exactly the window's size, presented by the manager. They are
allocated `ALLOW_DISPLAY`, so they can reach independent flip. libplacebo draws
into them through Vulkan (`interop.rs`), and a shared fence makes the present
wait for the drawing on the GPU.

## In a border drag

From the first new size, frames go into four DirectComposition textures of the
monitor's size instead, which grow in steps of 256 if the window outgrows them.
Four is one on screen, one being drawn, and the two the compositor was counted
holding after they were replaced.

They are reused strictly oldest first, and a new one is not drawn until DWM has
taken the last commit. A texture's available fence is not enough by itself. DWM
raises it when it starts the frame that no longer shows the texture, and the GPU
can still be reading it for the frame before. On two monitors of unequal rate
(320 and 144 Hz, say) DWM plans for that overlap, so it is not only a late
frame's problem. At one commit per DWM frame, the oldest texture is at least one
frame past its fence. The cost is that a second commit inside one refresh waits
for the next.

DWM hands out a synchronization object for each size step. The window procedure
takes it, has the toolkit draw the new size, and the commit of that frame carries
the object. DWM then applies the frame and the new size together. A step waits at
most 100 ms for its frame, then lets the window go without it.

The step is let go from a message posted to the window, not from `WM_SIZE`. The
window has a redirection bitmap, and for such a window a step that completes
inside `WM_SIZE` leaves its one second timeout running. A pause in the drag then
lets it fire, and the rest of the drag is not synchronized. A window made with
`WS_EX_NOREDIRECTIONBITMAP`, as the prototype's was, does not have the problem;
ZGUI has no option for it.

The rest surface is set to premultiplied alpha during a drag. That keeps it off a
display plane: a present once got stuck when a drag started on one. The frames
are opaque either way.

Buffers wider than 4096 clipped 3 to 36% of a drag's frames in the prototype. The
cause is unknown, so a drag's buffers only get wider than that when the window is.

## What the disassembly says

A reading of the 26100 binaries (dcomp, dwmcore, win32k, dxgkrnl; nothing was
run) backs the points above, and these:

- A commit tagged with the resize object has to be made before the step is let
  go. One made later is shown untagged.
- Composition textures can never reach independent flip. A drag is always
  composed.
- A sync id (`SetSyncId` on the presentation manager) names one commit and stays
  set until it is changed. A present that carries one into independent flip is
  never released. This chain sets none. A drag on the manager itself would need a
  new id for each step, cleared after each present.
- An ordinary manager's present waits for DWM's previous frame on the GPU before
  it frees a buffer, so the buffers at rest need nothing more than their event.
- No 4096 limit was found that explains the clipping.

## Private interfaces

The resize object (user32 ordinals 2614, 2615, 2538) and the D3D12 present calls
(slots of three undocumented COM interfaces) are not documented by Microsoft and
can change in any Windows release. `BUILDS` in `composition.rs` lists the builds
that may use them: 26100, where they were tested, and 26200, which shares its
system files but was not tested. Every other build gets the Vulkan chain. To add
one, check those ordinals and slots against its symbols first.

A composition swapchain that fails while running, or whose buffers stop coming
back in a drag, is replaced by the Vulkan chain for the life of the window.

## HDR and SDR brightness

`chain/display.rs` subscribes to WinRT's `AdvancedColorInfoChanged` for the
monitor the window is on, and subscribes again when the window changes monitor or
the monitors change. The event reports the SDR white level, the peak and whether
HDR is on; nothing polls. Every report asks for a frame.

A chain presents in HDR when the setting is not `Off` and that monitor is in HDR
(`wants_hdr`), checked before each frame. When the answer flips, the composition
chain makes new buffers (`B8G8R8A8` sRGB, or `R10G10B10A2` PQ/BT.2020) and the
Vulkan chain hints libplacebo to pick a new surface format.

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
- Move the window between an HDR and an SDR monitor, both ways.
- Turn HDR on and off in Windows settings, and move the SDR brightness slider.
- Maximize, minimize, restore, sleep and wake the display.
