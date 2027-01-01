# Video presets

How a decoded frame is scaled, debanded, dithered and tone mapped before it
reaches the window. Code: `crates/ui/src/presets.rs` (files, names, the folder),
`crates/ui/src/placebo.rs` (libplacebo's options, renderers, shaders, the shader
cache), `crates/ui/src/renderer.rs` (which preset a tile gets).

## Files

`presets/<name>.conf` in the UI's configuration folder (`%APPDATA%\com.iken.siphon`,
`~/.config/com.iken.siphon`), one preset per file, in mpv's configuration syntax.
User shaders usually sit beside it in `shaders/`. `~~/` is the configuration
folder, as it is mpv's in mpv; a relative path starts there too.

`ui.json` has two choices: `videoPreset` for the main stream (the wall's anchor,
or the only stream) and `tilePreset` for the other tiles, `fast` by default. They
are the UI's and not the daemon's, because the right one depends on the screen
and the GPU.

`profile=` names the starting point: `fast`, `default` (without a `profile=`),
`high-quality`, or another file. It applies first, wherever its line is, and only
the first one counts. The built-in names are taken: `fast.conf` is not listed.

The three built-in presets are libplacebo's own, except that `fast` also has the
`hermite` downscaler and dithering. They are therefore not exactly mpv's profiles
of the same names: `high-quality` debands here.

A line that cannot be used is skipped, and shown under the choice in Settings
with its number; the rest applies. Options that are not about the picture are one
problem between them, so a whole `mpv.conf` can be pasted in. Reading stops at
the first `[section]`: those are profiles with conditions in mpv, and here each
is a file.

## Options

mpv's names, checked by libplacebo's own option parser (`pl_options_set_str`), so
a value one libplacebo version lacks is reported instead of breaking the build.

| mpv | Here |
| --- | --- |
| `scale`, `dscale`, `cscale` with `-radius`, `-blur`, `-taper`, `-clamp`, `-antiring`, `-window`, `-wparam`, `-param1`, `-param2` | Same. Applied after the whole file, because a filter's own values would replace them. `cscale` follows `scale` unless named |
| `sigmoid-*`, `correct-downscaling`, `linear-*scaling` | Same; the two `linear-` switches are one in libplacebo, off when both are |
| `deband`, `deband-*` | Same numbers as mpv: threshold is divided by 16.384 and grain by 8.192 |
| `dither`, `error-diffusion`, `temporal-dither`, `dither-size-fruit` | `fruit` is blue noise. `dither-depth` takes only `auto` and `no` |
| `tone-mapping`, `tone-mapping-*`, `inverse-tone-mapping`, `gamut-mapping-mode`, `hdr-*` | Same, without `tone-mapping-visualize` and `tone-mapping-max-boost` |
| `target-peak`, `hdr-reference-white` | Set on the frames, not in the options. `auto` is what the display reports and the Windows SDR brightness. A peak over 203 nits is left out while the window is in SDR, and Settings says so |
| `brightness`, `contrast`, `saturation`, `gamma`, `hue` | mpv's -100 to 100 |
| `glsl-shader`, `glsl-shaders`, `glsl-shaders-append`, `glsl-shader-opts` | libplacebo reads mpv's shader format. An option may be `shader/name` |
| `libplacebo-opts` | libplacebo's own names, applied last |

Not there: `interpolation` and `tscale` (they need display-synced frame mixing,
and the player presents single frames), `vf` and everything NVIDIA.

SDR as HDR, for a display that is in HDR:

```
profile-desc="SDR as HDR, full range"
tone-mapping=bt.2446a
inverse-tone-mapping=yes
```

The inverse of BT.2446a goes by the peak alone: its output is a fraction of
`target-peak`, whatever `hdr-reference-white` is. Mid grey comes out at 8% of the
peak, so a low peak darkens the picture. With Windows' SDR white at 480 nits,
mid grey is 91 nits without a preset, 46 with `target-peak=600` and 107 at 1400.

## Following changes

`Library` watches both folders with the system's notifications (`notify`), whose
thread only sets a flag. The window's tick reads it, lists the folder again and
drops what was built. The renderer asks for its preset every frame and reloads
when it gets another `Rc`, so a save and a menu choice take the same path.

## Drawing

- Scaler tables, intermediate textures, shaders and the measured peak live in a
  `pl_renderer`, and tiles of different sizes would rebuild each other's every
  frame. SDR streams with the same preset, formats, colors, source size and tile
  size share one (`Filter` in `placebo.rs`); every other stream has its own. The
  interface keeps one too, without a preset.
- On an HDR target, SDR video is given the interface's white level. Without one
  libplacebo assumes 203 nits, whatever the Windows brightness slider says.
- libplacebo turns a step off for good when it fails once, so the errors are
  cleared whenever a preset changes.
- Compute shaders are on (peak detection, error diffusion, polar scalers and many
  user shaders use them). `SIPHON_NO_COMPUTE=1` turns them off for a driver that
  does not cope.
- Compiled shaders are kept in the cache folder (`%LOCALAPPDATA%\com.iken.siphon\shaders`,
  `~/.cache/com.iken.siphon/shaders`), 32 MiB at most, oldest out first.
- The window is put together again for every change in the interface, but a
  stream is only filtered for a new frame. `PictureRenderer` keeps the finished
  picture in a texture the size of the tile, in the window's own format and color
  space, and copies it until the frame, the preset, the tile's size, the display's
  color space or the SDR white changes. A tile that is changing size is drawn
  straight into the window, so a drag makes no textures. That is one extra copy
  per frame and 4 bytes per pixel of the tile in SDR and HDR alike.
- What changes with each draw (temporal dither, the smoothed peak) therefore moves
  with the video's frames, and stands still while it is paused.
- `RUST_LOG=ui=debug` logs every ten seconds how many windows with video were
  put together, how many new frames there were, and how many pictures were
  filtered and reused.

## Not measured

No preset has been timed on a real GPU, and none has been seen on Windows or on
an HDR display. The checks were a test that renders to a texture on Mesa's
software Vulkan (`presets_draw_what_they_say`) and the running UI there.
