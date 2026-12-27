# UI design direction

Status: the `16-manage-b2` design is ported to the ZGUI window
(`crates/ui/src/app.rs`, `crates/ui/src/css.rs`). Home is the notifier desk;
Watch is the viewing stage. The video decoder/player, Twitch chat and channel
points are not wired yet, so Watch is a shell over live channels with honest
empty states for those three. The follow-ups requested after the port
(TV device-flow login/logout, Preferred quality, 1280x720 default size, real
points/streaks) are specified in `notes/ui-settings-login-points.md`.

The target is a dense desktop tool: square panels, rounded controls and chips,
color where it carries meaning, and functional first. No em dashes in UI copy;
plain tool labels, no explanatory narration.

## System approach

- Keep ZGUI's token system (`ThemeProvider`, `Theme::with_css`). `THEME_CSS`
  themes zgui-ui controls (inputs, selects, switches, tooltips, context menus,
  toasts); `SHEET` styles the hand-written classes. Every color in both is
  OKLCH. No hex literals.
- The palette follows the Twitch desktop surfaces measured live:
  - body / paper / top bar / video surround: hinted grey 1
    `oklch(0.165 0.004 285.9)`;
  - panels / chat dock: hinted grey 2 `oklch(0.210 0.006 285.9)`;
  - inputs: hinted grey 3 `oklch(0.241 0.008 285.8)`;
  - raised controls, hover and points bar: hinted grey 4
    `oklch(0.271 0.011 285.6)`;
  - borders: hinted grey 6 `oklch(0.356 0.015 285.6)`; hairlines grey 4;
  - text: grey 14 `oklch(0.953 0.003 286.3)`, grey 11
    `oklch(0.869 0.008 286.2)`, dim grey 9 `oklch(0.751 0.016 286.0)`.
- Semantic hues stay distinct: live red, recording violet, error amber, synced
  green, focus blue, channel hues for avatars/edges/swatches/switches. Channel
  display names stay neutral; color lives in the avatar, edge bar and swatch.
- Square cards, rows, panels, inputs? Cards and panels are square (radius 0);
  switches, buttons, chips and the chat box use rounded radii. Switches are
  rebuilt as 37×21 pills with a 16px round thumb; checked track is grey 14 with
  a paper thumb.
- Chrome is drawn client-side (`Decorations::None`): the top bar is the drag
  handle with eight resize grips, custom minimize/maximize/close buttons, and
  the close button replicates the Windows tray-hide veto rather than calling
  `window.close()` there. ZGUI does not expose Snap Layouts.

## Typography

- **Archivo** variable (`UIFont`) for UI text: axes `wght` 100–900 and `wdth`
  62–125, set through `font-variation-settings` because `font-weight` alone
  does not drive the axes. Root is `wght` 400, `wdth` 92; dense metadata uses
  `wdth` 85. Primary Emoji faces are prepended to the fallback stack at runtime
  (see `emoji_family`).
- **Chillax** variable (`BrandFont`, ITF Free Font License 2.0) for the brand
  wordmark, Home/Watch/Settings segmented control, right-rail tabs and channel names.
  `crates/ui/build.rs` downloads it into `OUT_DIR`; `SIPHON_CHILLAX_TTF`
  overrides; it is never committed.

## Top bar

- 44px, paper background, one hairline bottom border. Left: logo (embedded
  `icons/icon.png` through `ImageBytes`), "Siphon" wordmark, divider, daemon
  status (pulsing green dot when connected, amber while connecting, pipeline
  and recording counts — hidden below 900px). Center: Home / Watch /
  Settings segmented pill in a grey-4 track with the active segment paper-on-ink. Right: account
  login/avatar from `config.account` (dim grey avatar when signed out), then
  46px minimize / maximize-restore / close caption buttons. The logo/window
  icon source stays in `crates/ui/icons/`.
- Below the bar: the dismissible error strip (`Update::Error`) and update
  banner (`UpdateView`) when present; both run in either mode.

## Home

- Two bounded columns inside a 1440px max-width wrap: channels panel grows,
  right rail is fixed 352px; both scroll internally, never the page. At
  ≤1020px channel rows wrap (name block first, switches/actions second line).
- Channels panel: head ("Channels", `N live · M total`), toolbar (filter input
  — login/display-name match only, Escape clears; add-login field capped at 25
  chars and Enter submits; `Add channel`), then the keyed channel list.
- One channel row:
  - 3px left edge in the channel hue; 32px avatar (cached Twitch picture, else
    initials on a muted hue circle);
  - one status ball: solid amber error (resolve or pipeline/disk failure),
    pulsing violet recording, pulsing red live, solid grey offline; title
    "Resolve failed" only for a channel resolve error, otherwise the stream
    title or "No title";
  - meta line: game · viewers · `Collab X` · uptime while live, or game · last
    live while offline; error text in amber when the row has an error;
  - live rows show a `Record` button that records only the current stream
    (`Request::RecordOnce`, at the Record once quality) and is `Stop` while it
    records;
  - a `Settings` button opens the channel under Settings, where recording every
    stream (`Request::SetRecord`) and its notification switches are;
  - live rows show `▶ Watch` (promotes the stream to the Watch anchor and
    switches mode); offline/error rows show the status word; `×` removes with
    an 8s Undo toast (a real re-add; pref switches are kept, and `Record` is
    sent again);
  - pin control on hover/focus (amber when pinned, adds a `Pinned` tag) plus a
    right-click ContextMenu accelerator for Pin/Settings/Remove.
- Right rail pills: **Recordings**, **Drops**, **Notifications**.
  - Recordings: live `PipelineView` rows (channel avatar/edge, name, title,
    status Recording / Complete / Failed, Stop). Under it a timeline as wide as
    the row, from the start of the broadcast to where it is now, with what is
    on disk (`DiskView::saved`) filled in and the gaps left dark, then where
    the recording and the stream are, how much is saved, size, quality, and
    how much is missing or behind (`crates/ui/src/app/recording.rs`). Then the
    empty row, and the pinned ad hoc form at the bottom:
    `Record once` login, free-text quality (Twitch variant id, optional; left
    empty for the default), `Portrait also` bound to `SetRecordDualFormat`, and
    Record. The form shows the daemon's config directory requirement error
    through the normal error strip.
  - Drops: the account's unclaimed drops (`crates/ui/src/app/drops.rs`): picture,
    reward, game and campaign, progress line, when the campaign ends, and Claim
    once it is finished. What can be claimed comes first and is counted in the
    pill's name. A refused claim says why and can be tried again; a drop that
    needs a linked game account has a button to the page that links it. The daemon
    claims finished drops itself unless that is switched off, so Claim mostly
    shows after a refusal. Claimed and refused drops go to Notifications.
  - Notifications: the client's live notices (newest first, sorted with
    relative time; icons for live/title changes) and the daemon log ring as
    `[target] message` monospace lines (error lines amber), with connection,
    pipeline and writing counts in the Logs subhead.

## Settings

- A third page beside Home and Watch (`crates/ui/src/app/settings_page.rs`):
  a 150px list of sections on the left, one section on the right. Sections:
  Priorities, Channels, then Recording, Notifications, Video, Chat, then
  Connections (Twitch account and remote daemon pairing).
- A setting that is not built yet is a dim row with the value it will start
  from and a `Planned` tag. It has no control, so nothing looks usable that is
  not. When one is built, the row becomes a normal one in the same place.
- **Priorities** (`crates/ui/src/app/priorities.rs`): the channels that hold
  the two credited places, the `Earn points and streaks` and `Claim finished
  drops` switches, then two lists, Watch streaks and Channel points. Each holds every channel, in the
  order they were added until rows are dragged. A new channel goes last. The
  whole row drags, and the Up and Down keys move a focused one. Below 1020px
  one list shows at a time.
  - The lists are the daemon's (`Config.priorities`, `SetPriorities`); how it
    earns by them is in `points-and-drops.md`. The page applies a change to its
    own copy of the config first, so a dropped row does not jump back.
- Some settings are the daemon's and some this window's (`config.json` and
  `ui.json`). A small `Daemon` or `This PC` tag stands beside each heading, and
  the bottom of the section list says what the two mean.
- **Channels**: a filterable channel list with what differs from a new channel
  under each name, and that channel's settings beside it: record when live,
  quality, vertical copy, keep, folder (`SetChannelRules`), notifications and
  their sound, claiming chests. A select follows the setting for all channels
  as `Default (…)`; Vertical copy set to the same as all channels follows it
  too. `Use defaults` undoes all of it. Undo after removing a channel brings
  its rules back.
- **Recording**: recording directory with inline edit + Save/Disable
  (`SetRecordDir`), vertical copy (`SetRecordDualFormat`), quality, keep and
  the free space to stop at (`SetRecordingRules`), and the Record button's own
  quality. **Notifications**: title and game changes, silent (inverse of the
  sound switch), how long title changes are ignored after a stream, hidden
  words. **Video**: HDR Off/Auto/On. **Chat**: third-party
  emotes, 7TV badges and paints, timestamps.

## Watch

- Fullscreen-first stage: video column (flex) plus 320px chat dock (in-flow,
  never an overlay), bottom functional strip, and a 36px fullscreen button at
  the wall's top right. The wall is flex rows (no CSS grid): 1 stream 1×1,
  2 streams 2×1, 3–4 2×2, 5–6 2×3, 7–9 3×3; exact 16:9 tiles sized from the
  wall-wrap border observation, max 9 streams, centered and top-aligned.
- Each tile is a placeholder video surface (channel-hue radial/linear gradient
  with initials — the honest stand-in until the decoder exists), 1px
  channel-hue underline, or a 14px group-color segment plus channel hue when
  the stream belongs to a sync group. Clicking a tile promotes it to anchor.
  The first live channel is the anchor only while nothing was ever chosen; a
  chosen anchor that ends is replaced by the next selected stream.
- Local wall state (`Wall` in `app.rs`): anchor + selected live channels, sync
  groups (multiple independent groups, each with a color, members, synced and
  syncing flags, shift table; `Sync as group` / `Update group` / `Sync` /
  `Unsync` / delete / load group, 900ms `Listening. Comparing audio.` pass,
  then `Group synced. X shifted by N seconds.`), selection for grouping,
  per-stream mute override (non-anchor streams mute by default), last action
  status, active chat pill.
- Functional strip rows: Row A sync groups/empty hint; Row B status text, wall
  chips (swatch, neutral name, selection check, group dot, speaker mute toggle,
  remove ×), `Sync as group`/`Update group`, Clear, progress bar while
  listening; then the horizontal candidate strip of live off-wall channels
  (`Add` video card + `+ Add`), disabled at 9 with `Wall full. 9 streams max.`.
  The guest-login form from the prototype is omitted: the daemon has no
  watch-without-following API.
- Chat dock: header + numbered wall-channel pill switcher (active follows the
  anchor unless chosen), points bar with the honest "Points are not tracked
  yet." state, messages area with "Chat is not connected yet.", disabled
  composer. No mock messages/points ship.
- Fullscreen uses `window.set_fullscreen(Some(FullscreenMode::Borderless))`
  and observes `window.fullscreen()` to drive the `immersive` class:
  top bar/chat/strip hide; the strip is translated below the bottom edge and
  peeks up when the pointer enters the 24px hover zone; an edge button appears
  on wall hover to reopen the chat dock in flow (shrinking the wall); the
  fullscreen and edge buttons fade after 2.5s without pointer movement.
  Escape closes the chat first, then exits fullscreen; exiting fullscreen
  resets chat/peek/idle state. The hover strip auto-hides with no pin control.

## ZGUI notes for this window

- `vector` elements with `prop:svg` need explicit width/height (for example
  `.icon { width:14px; height:14px }`); unstyled vectors collapse to nothing.
- `row`/`column` are flex; `text` defaults inline, so width/ellipsis rules
  belong on a block/box wrapper (strip label and action status do this).
- `:has()` is out of reach in this revision; keep the hover-strip behaviour in
  signals (`strip_peek`). `background-position` animation is unread, so the
  recording bar is a solid amber fill rather than a moving stripe.
- Do not animate `scale()` on glyphs; status pulses are on drawn boxes, and
  title motion is translation-only. The old hover-scroll title marquee is not
  part of this port.
- The channel row status ball, settings switches, selects, tooltips and
  context menus come from zgui-ui; their overrides are scoped with `.app ...`
  and the toast overrides use the portal's class directly.

## Iteration loop

Visual changes do not need a rebuild. `app::run` reads `SIPHON_SHEET` and
`SIPHON_THEME_CSS` at startup as replacement CSS text, and `SIPHON_FONT_UI` /
`SIPHON_FONT_BRAND` register local font files. A checkpoint is: edit the dev
CSS (extract `SHEET` from `css.rs`), restart the binary, screenshot. Only
view-structure, Rust state or data-model changes need a compile.

## Open

- Real video decode/player in Watch tiles (see `video-decode.md`); real audio
  sync for sync groups; Twitch chat and points/streak data in the chat dock
  (see `points-and-drops.md` and `ui-settings-login-points.md`); a
  guest/watch-without-following API; account TV device-flow login/logout and
  Preferred quality (see `ui-settings-login-points.md`); the 1280x720 default
  window size; any texture/pattern pass is still not started.
