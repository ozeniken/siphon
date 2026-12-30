# Emote rendering

Status: written and built 2026-12-22, all five steps (protocol 17). Nothing
has been looked at on screen or profiled; budgets are starting points.

## Done means

- Twitch, 7TV, BTTV and FFZ emotes look as they do in their own clients,
  animated ones included.
- Any modifier works on any provider's emote.
- Emotes flow inline with text, and a picture landing never moves a line.
- Copies of one emote animate in step.
- A still chat costs no frames; a hidden one costs no decode or redraw.

## What is left

- **See it.** Side by side with each provider's own client on a live channel:
  wrapping, baseline, the size of the box before a picture lands, every effect.
- **ZGUI** is pinned to the fork's `animated-images` branch, not yet upstream.
  Its headless playback tests are on the local
  `animated-images-headless-tests` branch in `../zgui`, set aside for now.
- **Profile** dropped video frames with a busy animated chat, and a wall of
  `ffzRainbow`.
- One scale (2x) for every display density.
- Playback frames are not snapped to a shared tick, and a decoded animation is
  held whole (16 MiB cap each) rather than budgeted as a group.
- CSS effect animations start when their element does, so copies of an effect
  are not in step the way copies of an animated picture are.
- Rotate90 and NoSpace are not drawn; FFZ's client draws neither.

## Model: provider-agnostic after parsing

Providers differ only in the daemon's parsers. It sends what was typed, in
order, and composes nothing:

```
Emote { picture: {image, code, source}, zero_width }
Modifier { code, effects, picture?, before }
Cheer { picture, bits }
```

- `effects` is our own bitmask (FFZ's bit values, BTTV's extras above them).
  FFZ modifiers are suffix emotes. BTTV's prefix codes (`w!` wide, `h!` `v!`
  flips, `c!` cursed, `l!` `r!` quarter turns, `p!` party, `s!` shake, `z!` no
  space; from its `modules/chat/index.js`) are sent with `before` set.
- The UI stacks overlays and applies effects (`ui/src/emote.rs`), so it can
  show which modifiers were used and choose not to apply them.
- The UI never branches on provider.

The UI reads a picture's dimensions from the PNG, GIF or WebP header of the file
(`ui/src/pictures.rs`), and lets it size itself when it cannot. A message can be
here before its pictures: an emote shows its code until then, and one that was
not in the folder yet can wrap its line anew when it arrives.

## Assets (daemon)

- The animated rendition where one exists; `smaller_urls` names what each
  provider has instead of one over the cap: the 1x animation, then the first
  frame.
- Every emote somebody could use in a watched room is fetched ahead
  (`chat/preload.rs`), so the picker and new messages draw from disk.
- `MAX_EMOTE_IMAGE` is 960 KiB (under `MAX_FRAME`). Across 598 animated 7TV
  emotes from cached channel sets: median 93 KiB, p90 315, p99 765, max 1703.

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
- A stack is as wide as its widest emote, as in Chatterino, and all of it is
  centred. Modifiers change the base, wherever they stand among the zero-width
  emotes, and never those.
- The hover card shows the base unchanged with its name and its service's logo,
  then a line with a plus for each modifier and zero-width emote.

## Effects

- The base emote sits in two wrappers: the outer one carries flips, quarter
  turns, rainbow and party; the inner one a single motion and the still filter;
  so none replaces another. Overlays get no effects, as in FFZ.
- A later motion replaces an earlier one, as in FFZ's `emotes.js`: appear,
  leave, rotate, shake, jam, bounce. Slide excludes rotate. Slide is a clipped
  pair of pictures.
- FFZ's supporter sets (the global payload's `users` map, by login) are merged
  into that chatter's personal emotes.
- Badges and cheermotes come from Twitch GQL (`chat/twitch_art.rs`) and are
  cached like emote pictures. They ignore the third-party switch.

## Checks

- Parser fixtures per provider; each modifier against each provider.
- Decode tests for disposal, blending and delays.
- Headless ZGUI renders of stacks and effects at fixed clock times.
- Side by side with each provider's own client on a live channel.
