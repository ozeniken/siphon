# UI design direction

Status: the `16-manage-b2` design is ported to the ZGUI window
(`crates/ui/src/app.rs`, `app/`, `crates/ui/src/css.rs`). Home is the notifier desk;
Watch is the viewing stage.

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
  On Windows a close request hides a visible window, and quits a window that is
  already in the tray, because then only another program can be asking. A close
  or end-of-session message to the tray's own hidden window quits as well.
  So does a close sent to winit's event window, which is the window `taskkill`
  picks while the main one is hidden.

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

**Text size.** One setting (Settings > Appearance, and Ctrl with +, - or 0) goes from
80% to 200%. `app/text_size.rs` sets two variables on `:root`. In `css.rs`, write each
length of text as `calc(13px * var(--text))`, for `font-size` and for a `line-height`
in pixels. A box with a fixed height that holds text adds `var(--text-room)` for each
line. Pictures, icons and the space between things keep their size, and so do the
letters drawn in place of a missing picture.

## Top bar

- 44px, paper background, one hairline bottom border. It holds only what is acted
  on, or what is unusual right now:
  - Left: logo (embedded `icons/icon-small.png` through `ImageBytes`) and "Siphon"
    wordmark; on Watch, `Channels`, which is `Back` while that page is open;
    `Connecting…` with an amber dot, only once a connection has been missing for
    two seconds; a violet dot with how many streams are being recorded, only while
    one is, which opens Recordings on Home. A working connection and the number of
    pipelines are not shown; the log under Notifications on Home has them.
  - Center: Home / Watch / Settings segmented pill in a grey-4 track with the
    active segment paper-on-ink. It moves left when the right side needs the room.
  - Right: on Watch, `Add stream`, chat and full screen; then the account, which
    is in the same place on every page; then 46px minimize / maximize-restore /
    close caption buttons. Signed in, the account is only its picture, with the
    name in a tooltip, and a click opens it in Settings. Signed out it is only
    `Log in`. While a login waits, its code (a click copies it) and `Cancel` are there.
  - At 1100px and below, the buttons and marks drop their words and keep their
    icons. At 1000px and below the wordmark goes too.
- The logo/window icon source stays in `crates/ui/icons/`. `icon-small.png` and the
  16 to 48px images in `icon.ico` are a simplified drawing; the larger ones are
  detailed.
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
  - live rows end in `Watch`, offline ones in `Chat`, which opens the channel's
    chat on the Watch page;
  - a `Settings` button opens the channel under Settings, where recording every
    stream (`Request::SetRecord`) and its notification switches are;
  - live rows show `▶ Watch` (promotes the stream to the Watch anchor and
    switches mode); offline/error rows show the status word; `×` removes with
    an 8s Undo toast (a real re-add, at once from the row it had; pref switches are kept, and `Record` is
    sent again);
  - pin control on hover/focus (amber when pinned, adds a `Pinned` tag) plus a
    right-click ContextMenu accelerator for Pin/Settings/Remove.
- Right rail pills: **Recordings**, **Drops**, **Notifications**.
  - Recordings: live `PipelineView` rows (channel avatar/edge, name, title,
    status Recording / Complete / Failed, Stop). Under it a timeline as wide as
    the row, from the start of the broadcast to where it is now, with what is
    on disk (`DiskView::saved`) filled in and the gaps left dark, then where
    the recording and the stream are, how much is saved, size, quality, and
    how much is missing or behind (`crates/ui/src/app/recording.rs`). Past
    recordings are on the Watch page. Then the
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
  Priorities, Channels, then Recording, Notifications, Appearance, Video and sound, Chat, then
  Connections (Twitch account and remote daemon pairing).
- A setting that is not built yet has no row.
- **Priorities** (`crates/ui/src/app/priorities.rs`): the channels that send
  minutes watched, streams on screen included, the `Earn points and streaks` and `Claim finished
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
  quality, vertical copy, folder (`SetChannelRules`), notifications and
  their sound, claiming chests. A select follows the setting for all channels
  as `Default (…)`; Vertical copy set to the same as all channels follows it
  too. `Use defaults` undoes all of it. Undo after removing a channel brings
  its rules back.
- **Recording**: recording directory with inline edit + Save/Disable
  (`SetRecordDir`), vertical copy (`SetRecordDualFormat`), quality and
  the free space to stop at (`SetRecordingRules`), and the Record button's own
  quality. **Notifications**: title and game changes, mentions in chat, silent (inverse of the
  sound switch), how long title changes are ignored after a stream, hidden
  words. **Video and sound**: HDR Off/Auto/On, the sound output (the
  system's default or one device, for every stream), and the watch quality, which is
  the most a stream on Auto plays in until its player picks another
  (`watchQuality`, never the recording's). **Chat**: third-party
  emotes, 7TV badges and paints, timestamps, and which rows are folded or left
  out.

## Watch

The code, in `crates/ui/src`:

- `app/watch.rs` is the page. Each part of it has a file in `app/watch/`: a tile
  (`tile.rs`, with its two strips in `tile/`), the chat column (`dock.rs`), which
  streams show and where (`streams.rs`), dragging (`drag.rs`), keys (`keys.rs`).
- `app/wall.rs` holds the state, `Wall`. Each part of the state is a struct that
  `Wall` owns, with a file in `app/wall/`: sound, chat, past broadcast, controls,
  screen, tiles. The functions of a part change only that part. `Wall` has what changes
  more than one part.
- The chat views are in `app/chat*.rs`.
- `app/watch/tests.rs` opens the page in a window without a screen
  (`app/headless.rs`), then points, clicks and presses keys.

- Two columns: the wall, and a 340px chat dock (in flow, never an overlay). There
  is no bar: what is about one stream is on its picture, and what is about the
  whole wall (`Add stream`, full screen with every stream) is in the top bar. With
  nothing being watched, the page is a picker: a card for each live channel with
  Twitch's preview of it, refreshed every five minutes, and no dock.
- Any channel can be watched without adding it: the picker and `Add stream` have a
  field that takes a name or a twitch.tv link. Such a channel is in no list, and
  closing its tile forgets it. The top of its picture offers `Add to channels`.
  There is no search and no browsing. In code, `ViewState::open_channel` opens any
  channel by id or login.
- A channel stays on the wall when its stream ends. Its chat goes on, as a pill
  with a hollow dot and a × that closes it. The grid shows live channels only;
  while none is live it shows the one whose chat is open with a note that it is offline. The
  stream starts again by itself. Past the limit a channel takes the place of an
  offline one.
- A chat can be open without its video (`Wall.chats`): `Chat` in the picker and in
  `Add stream`. Nothing of the stream is fetched, and it does not count towards
  the limit. Its pill has a play button that adds the video, and a ×.
- Until a stream has shown a picture, its tile shows that preview blurred under
  `Starting <name>…`. The tile asks for it itself, because a channel can be opened
  from Home, where no preview was fetched. Without one, the tile keeps the
  gradient of the channel's color.
- The interface is drawn over the video. The renderer draws every tile's frame,
  then blends the interface on top, so `.app.over-video` and everything between
  it and a playing tile paint no background. `:root` paints none either. A new
  element over the wall must stay transparent wherever the picture should show.
  ZGUI draws only on damage, so a one pixel `.frame-pulse` changes color with
  each video frame.
- **Layout** (`app/layout.rs`, a pure function): tiles are placed absolutely, each
  in the shape of its video (9:16 ones too, so nothing is black beside them), with
  nothing between them or around the wall. Without a primary stream it is the grid
  with the largest tiles. A `Primary` button makes up to three streams primary, and
  the layout follows from that; there is no layout picker. It joins the streams in
  rows of one height and columns of one width, and such blocks again, and takes the
  way with the best sizes of both parts and the least black. A row that is not full
  stands in the middle.
- The chat is 340 to 600 px wide: it takes what the videos beside it would leave
  black. Closing it makes a primary stream much smaller only where the videos then
  fill at least 90 % of the wall. Beside the chat two primary ones always stand on
  top of each other. A fourth primary stream takes the place of the one made primary
  last. At most 32 streams.
- **No stream is selected.** A click on a picture does nothing. The chat tabs alone
  pick the chat. The keys act on the stream under the pointer, or else on the first
  primary one, or else on the first (`subject`). A stream beside a primary one is
  *auxiliary*: those have a video preset of their own. Without a primary stream
  none is auxiliary.
- Buttons for the whole wall never sit on a stream: `Add stream`, chat and full
  screen are in the top bar. Full screen hides that, so there they are in a small
  strip at the right edge, beside the middle of the tallest stream there, or in the
  chat's header while the chat is open. The strip hides with the other controls.
- Dragging a tile onto another has the two trade places, which also trades which
  one is primary (`Wall::swap`), and takes the solo along when a soloed primary one
  gives up its place. Meanwhile a label with its name follows the pointer, and
  over another tile all but the two are dimmed. A double click on a stream trades it
  with the one made primary last, or makes it primary when none is; on the only
  stream it is full screen.
- Dragging with the right button puts the two in sync (`Wall::link_sync`), with all
  that are in sync with either. The label then says with whom, beside the color the
  group gets, and the whole group stays bright. If they are in sync already, the
  dragged one leaves the group.
- Every stream is decoded. Each tells the daemon how high its tile is, and its
  quality on Auto goes by that (see `riffle.md`).
- Everything that belongs to one stream is on that stream's picture, shown while
  the pointer is there: profile picture, title, name, game, viewers and uptime,
  Follow, `Primary` and remove on top; seek bar, pause, mute, volume, Solo,
  time behind live, `Skip to live`, `Catch up`, settings and full screen
  at the bottom. They fade 2.5 s after the last pointer move or key. On small tiles
  `Skip to live` and `Catch up` become icons, and the volume slider, Solo, the
  mini player button and at last mute go, so that the row always fits. Pause, catch up, settings and the time behind live are on every
  tile, however small. That time is measured against an edge that moves on between Twitch's segment
  lists, so it does not swing.
- The numbers that move all the time (time behind live, catch-up speed, place on
  the seek bar) are in their own signal, `Wall.readouts`, and change with each
  drawn video frame, unthrottled. ZGUI only lays out and paints what shows them,
  but every change makes the renderer compose the window again, video included.
  So they never change without a frame to go with, apart from a look every 500 ms,
  and hidden controls do not follow them.
- Pause stops one stream where it is, and its controls stay on screen. Playing on
  goes on from the same place and never skips to live by itself. A seek while
  paused shows the picture it lands on and stays paused; `Skip to live` plays. A
  quality picked while paused is applied when it plays on. A pause ends with the
  broadcast, or when the stream leaves the wall.
- The volume of each channel is remembered (`ui.json`, in percent). A channel that
  has none starts at the volume last set on any stream, at most 100%. Mute,
  silence, Solo and balance are not remembered.
- The settings menu (`app/player_menu.rs`) opens from the gear and works like
  YouTube's: a row for each setting with its value (`MenuRow`), and a page of
  choices behind it (`MenuPage`, `MenuChoice`) that stays open after a choice, so
  that several can be compared. The controls stay on screen while it is open. It
  holds the quality, the sync colors (from two streams on, in the row itself: a click
  picks one and a second click leaves it), volume up to 150% and
  balance, and the sound output, which is the one from Settings and so the same for
  every stream. Quality lists what Twitch offers for this broadcast and lasts until the
  window closes. Its last entry is Audio only: the tile then shows the channel's
  picture and "Audio only". Auto comes first and is what a stream starts in: it goes lower
  while the connection to a remote daemon is too slow, without a break, and the row
  then reads "Auto (480p)". Any other choice is kept however slow it is. A change by
  hand keeps the place in the broadcast and shows the starting picture for a moment.
- Sync groups are four vivid colors. A stream is in one or none, its color shows
  in the settings menu, and picking the color is the whole gesture: the group lines
  itself up (see `riffle.md`).
- A right-click on the time behind live opens the targets: as little as possible, or 2 to
  30 s. With a target the time is black on white, as Solo is while it is on.
- The seek bar runs from the start of the broadcast to the live edge. A drag
  shows the time it would land on and seeks once, when it is let go. Presses of
  the arrow keys add up for 250 ms before the seek is sent. A target within 4 s
  of the edge goes live.
- The page of every channel (`StreamPicker`) is what Watch shows while nothing plays, and
  what `Channels` in the top bar opens while something does (`Wall.browse`); `Back`
  returns to it. Live channels come first, as cards that watch when clicked, then the
  offline ones, then the recordings of every channel (`crates/ui/src/app/recordings.rs`).
  Each channel has `Chat` and `VODs`.
- A recording's row has a bin, which asks first. Recordings are never cleaned up by
  themselves (Ozen, 2026-12-31), so there is nothing to pin.
- `Save a clip` in the settings menu of any stream, live or past, saves an MP4 on this PC.
  It starts with the last 30 seconds; buttons take more, and `Now` takes the moment on
  screen as the start or the end.
- `VODs` opens a page of its own (`crates/ui/src/app/vods.rs`): what Twitch lists, the
  private VODs and Siphon's recordings together, newest first, 50 at a time. A mark in
  the corner of the picture tells what is not public. Closing a VOD comes back here.
- A past broadcast plays in place of the wall (`Wall.past`). The live streams close, and
  come back when it is closed. Its seek bar runs over the broadcast, the time reads
  `01:30 / 06:00`, and everything about live (time behind, `Skip to live`, `Catch up`)
  is gone. A VOD keeps the choice of quality. It stops on its last picture; Play then
  starts over.
- The chat beside it is the one from then, and follows the seek bar. There is no box to
  write in.
- Keys, for the stream under the pointer or else the first primary one: Space or K pause (Space on a button reached with Tab presses it; after a click on a
  button Space still belongs to the player, and after one on a control of a video so do
  End and the arrows), Left and Right 5 s, J and L 10 s, Up and Down
  volume, End live, M mute, F full screen, Shift+F full screen with every stream, I the mini player, Shift+P
  the next video preset, Escape out of full screen and the mini player. Text fields keep
  their keys. Other letters with Shift are left free.
- Local wall state (`Wall` in `app/wall.rs`): which
  channels, primary ones and chats without a video; the four sync groups with their members; per-stream pause, mute, solo, gain, pan and catch up; the
  active chat.
- Chat reads like Twitch's own: 13px lines, no box around a message, a light
  background under the pointer. Copy, Reply, Thread and Pin stand on top of the
  message at the right, or hang under it where the list ends above it, so they
  never cover it.
  Name colors are lightened to 4.5:1 against the dock, and a chatter without one
  gets one of Twitch's fifteen defaults by name. One bar above the list shows one
  card at a time (pin, poll, prediction, raid, hype train, shared chat; see
  `chat.md`), with a chevron on each side and one that hides the body. Bits,
  points, the Drops button, the streak and the bonus chest sit under the
  composer. The dock's width is fixed, so that row is short on purpose: balances
  from 10,000 are cut (`62K`, `1.2M`), the chest is only an icon, and the full
  numbers and "earning now" show on hover. If it still does not fit, whole items
  drop out from the end; the chest and Chat never shrink. Scrolling
  up pauses the list and offers a way back.
- A link opens in the browser on a click. An emote or badge under the pointer
  shows larger with its name, on one card the whole dock shares
  (`app/hover.rs`). Message text can be selected, and each message has a copy
  button.
- The message box holds the identity button on the left and the cheer and emote
  buttons on the right. The focus ring is on the box, not on the field in it.
  The emote picker opens above the box and takes room from the message list, so
  chat stays readable while picking. Reply puts the cursor in the box.
- There are two full screens. The button on a video has that video fill the screen
  (`Wall.screen.filled`), with only its sound; the one in the top bar has the whole wall
  fill it. From the wall, the button on a video goes to that video and back.
  Escape goes one step back. The chat opens beside both.
- Full screen uses `window.set_fullscreen(Some(FullscreenMode::Borderless))`
  and observes `window.fullscreen()` to drive the `immersive` class, which leaves
  the wall alone. The strip brings the dock back beside it, and the
  dock's own button hides it. On Windows,
  winit keeps an undecorated window that is maximized inside the work area also
  in full screen, so the taskbar's strip stays uncovered. The window is restored
  first and maximized again on the way out.

### Mini player

`crates/ui/src/app/mini.rs`. The button beside full screen, or I, turns the window
itself into a small one above all others: one stream with every control it
has in the full window, the settings menu included. Only the chat is left out. It is
not a second window, so there is one renderer and one swap chain, and the stream
plays on without a break.

- The others on the wall play on without sound and are there again afterwards. The
  same happens to them as to the whole wall while Home is open.
- Dragging the picture moves it, its edges resize it, and a double click, Escape, I
  or the button at the top right gives the full window back, with the size, the
  place and the maximized state it had. F goes on to full screen.
- On Windows it stays 16:9: `chain/drags.rs` changes a resize as it goes on
  (`WM_SIZING`), and a window snapped to an edge gets the shape 200 ms later. Wayland
  has no way to ask for a shape. Asking for a size after a resize made the window jump
  between the two for good (sway), so there the video gets black bars instead.
- It goes down to 160 by 90. Below 400 px the volume slider is only in the settings
  menu, which stays inside the window and scrolls. Below 240 px the menu, the title and
  "Skip to live" go too.
- `ui.json` remembers its size and place. The place is in physical pixels, because a
  CSS position means something else on a screen with another scale. A place on a
  screen that is gone is not used. The first time it opens at the bottom right.
- The desktop may maximize a window dragged to the top edge. The mini player undoes
  that.
- winit starts no drag or resize until the last one has reported its end, and Windows
  reports none for one it never began, for example because the button was already up.
  `chain/drags.rs` makes up for that, or the window could not be moved any more.
- When the last stream ends or is closed it stays small and says so, instead of opening the
  picker over what somebody is doing.
- Wayland lets no window choose its level or its place, so there it only gets small.

## ZGUI notes for this window

- `vector` elements with `prop:svg` need explicit width/height (for example
  `.icon { width:14px; height:14px }`); unstyled vectors collapse to nothing.
- `row`/`column` are flex; `text` defaults inline, so width/ellipsis rules
  belong on a block/box wrapper (the stream title does this).
- `:has()` is out of reach in this revision; keep hover behaviour that crosses
  elements in signals. `background-position` animation is unread, so the
  recording bar is a solid amber fill rather than a moving stripe.
- Do not animate `scale()` on glyphs; status pulses are on drawn boxes, and
  title motion is translation-only. The old hover-scroll title marquee is not
  part of this port.
- A smooth animation that never ends redraws the whole window every frame.
  Loops use `steps()` on opacity or color; anything smooth must be a transition
  that finishes.
- Every set of tabs uses `app/tabs.rs`: one pill that slides to the chosen tab
  in 180ms. New tabs use `TabBar`, or `TabPill` when they need their own markup.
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

- A guest/watch-without-following API; any texture/pattern pass is still not
  started.
