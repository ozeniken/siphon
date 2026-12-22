# Emote rendering

Status: plan, written 2026-12-22. Built: the `ffzW` width and step 1 (protocol
16). Nothing here has been profiled; budgets are starting points to measure
against.

## Done means

- Twitch, 7TV, BTTV and FFZ emotes look as they do in their own clients,
  animated ones included.
- Any modifier works on any provider's emote.
- Emotes flow inline with text, and a picture landing never moves a line.
- Copies of one emote animate in step.
- A still chat costs no frames; a hidden one costs no decode or redraw.

## Gaps today

| Gap | Where |
|---|---|
| Stills only: every provider is asked for a static rendition | `chat/emote.rs` |
| FFZ `animated` is an object of URLs, read as a bool | `parse_ffz_list` |
| ZGUI decodes the first frame only | `zgui-image` |
| Each text run and emote is a flex item, so runs do not flow | `.chat-segments` |
| FFZ supporter effect sets (`users` map) are not loaded | `parse_ffz_global` |
| Slide, Appear, Leave, Shake, Rotate90, NoSpace are not drawn | `app.rs` |
| An effect animation replaces the static flip or filter | `css.rs` |
| Modifiers reach the base emote only; FFZ's handling of overlays is unchecked | `compose` |

## Model: provider-agnostic after parsing

Providers differ only in the daemon's parsers. It sends what was typed, in
order, and composes nothing:

```
Emote { picture: {image, code, width, height, animated}, zero_width }
Modifier { code, effects, picture? }
```

- `effects` is our own bitmask (today FFZ's bit values). Every provider's
  modifier syntax maps into it: FFZ suffix emotes, and BTTV's prefix codes
  (`w!`, `h!`, `v!`, …; confirm the list and behaviour before building).
  Prefix codes precede their target, so `compose` must handle both directions.
- The UI stacks overlays and applies effects (`ui/src/emote.rs`), so it can
  show which modifiers were used and choose not to apply them.
- The UI never branches on provider.

The daemon reads dimensions from the PNG, GIF or WebP header (`picture.rs`);
both are zero when it cannot, and the UI then lets the picture size itself.

## Assets (daemon)

- Fetch the animated rendition where one exists; keep the still as fallback.
- One scale per display density (2x now; 4x for large or high-DPI chat).
- `MAX_EMOTE_IMAGE` is 256 KiB. Measure the size spread of popular animated
  emotes before picking the new cap. An oversized one falls back to its still.

## Playback (ZGUI)

Belongs in ZGUI, so every `image` element gets it.

1. **Decode** off the frame thread into fully composited, premultiplied frames
   with delays (GIF disposal and WebP blending applied). Treat delays of 10 ms
   or less as 100 ms, as browsers do.
2. **Upload once.** All frames go to the atlas; showing the next one changes
   which tile the element draws. Paint only: no style, layout or decode.
3. **One clock.** Frame index is `now % loop_length`, so copies stay in step
   with no per-element state.
4. **Wake on the next boundary** of a visible emote, not every refresh. Snap
   boundaries to a shared tick so many emotes cost one redraw.
5. **Stop** when off screen, scrolled away, minimised or in the tray.
6. **Budget** decoded bytes. A 64×64 frame is 16 KiB, so 60 frames are about
   1 MiB. Evict least recently shown; over budget shows the first frame.

The redraw is the cost to watch: the UI renders to a texture that libplacebo
composites over video, on the same GPU (see `renderer.rs`). Measure dropped
video frames with a busy animated chat, not only chat CPU time.

## Layout

- Use ZGUI inline layout: text and atomic emote boxes in one inline flow.
  Test wrapping, baseline and selection there before switching.
- Box size comes from the protocol, at one chat line height.
- `ffzW` doubles the width, capped (done).

## Effects

- Static first, animation on top: flips and filters must be part of every
  keyframe of a motion effect, as FFZ does with `--ffz-effect-transforms` and
  `--ffz-effect-filters`. Compose two boxes (outer motion, inner static) if
  ZGUI lacks `var()` in keyframes.
- Port keyframes from FFZ's `src/modules/chat/emotes.js`, including its
  exclusions (Rotate with Slide, Appear with Leave). Slide scrolls the picture
  as a background and needs ZGUI support or a clipped pair of images.
- A CSS filter costs an offscreen group per emote. Measure a wall of
  `ffzRainbow`; a per-sprite colour matrix in ZGUI is the fix if it hurts.
- Load FFZ's supporter sets per sender, the way personal emotes are scoped.
- Check against FFZ whether effects also apply to overlays.

## Order

1. ~~Protocol shape, dimensions, composition in the UI.~~ Done.
2. Inline layout.
3. ZGUI decode and playback, then animated assets (including the FFZ parser).
4. Effect composition, the missing effects, supporter sets, BTTV prefixes.
5. Badge images, cheermotes.

## Checks

- Parser fixtures per provider; each modifier against each provider.
- Decode tests for disposal, blending and delays.
- Headless ZGUI renders of stacks and effects at fixed clock times.
- Side by side with each provider's own client on a live channel.
