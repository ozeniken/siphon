# VODs

What a channel broadcast before, played in the Watch tab with the chat from then.
The daemon does all of it: the window asks and shows.

- `crates/daemon/src/vods.rs`: the lists, opening one and its media.
- `crates/daemon/src/media/past.rs`: what is over and can be played, a recording or a
  VOD alike (`notes/riffle.md`, "Past lanes").
- `crates/daemon/src/chat/past.rs`: the chat at a moment.
- `crates/ui/src/app/vods.rs`: the page and what plays.

A VOD goes by its **broadcast's** ID, not by the ID of the video. The same broadcast can
then have a VOD, a recording and saved chat, and a private one has no video ID.

## The list

`FilterableVideoTower_Videos` gives the newest 100 past broadcasts. More pages need an
integrity token, so there are none. The answer names the broadcast of each VOD.

Each entry names its picture by a `PictureId`, so it is fetched, kept and drawn like any
other (`notes/riffle.md`, "Pictures"). Twitch's placeholder for a VOD it still works on is
left out.

**Private VODs.** Twitch lists them nowhere, but the files of one stay on its servers,
in a folder whose name follows from the login, the broadcast's ID and the second it
started. So the daemon writes down every broadcast it sees live (`broadcasts.json` in
the config folder), and looks for the files of those that Twitch does not list: every
domain in `VOD_DOMAINS`, with the start off by one second either way, since Twitch
rounds it. Broadcasts from before Siphon knew the channel can't be found. No other
site is asked for them.

**For subscribers only.** Twitch lists these, and hands out the playlist if the account
may watch it. If not, the page says so. They are never looked for in the folders.

## Playing

`OpenVod` reads the playlists and tells the qualities, the real start and the end. The
VOD's own times are not enough: seeking and the chat need the time of each segment, which
the media playlist has.

The next chunk is fetched while one plays.

## Muted chunks

After a broadcast Twitch takes the sound out of the chunks with music it may not play.
The silent chunk is always there as `N-muted`. The playlist of a public VOD names it so;
`index-dvr.m3u8`, which a private one has, names the same chunk `N-unmuted`.

`unmute.rs` downloads every segment there is: live ones, a rewind, a recording's and a
VOD's. For a muted name it looks for the sound first, and takes the first of these that
Twitch gives out:

1. the same quality, as `N-unmuted` and as plain `N`: that is the whole chunk;
2. `audio_only`, then 360p, 160p, 480p and 720p, under the same two names. Its sound is
   put into the silent chunk (`media/dub.rs`), so what is played or recorded is one
   ordinary segment, and nothing after the download knows of it;
3. the silent chunk.

A live segment is never muted, but would go the same way. Its address names no folder of
another quality, so only the first step could help.

Measured on 2026-12-31, signed out, 40 VODs with muted chunks of ten channels, three
chunks of each in every quality:

- Plain `N` answers only as long as the CloudFront edge has it in its cache; Twitch's own
  storage refuses it. That was so for VODs of the last day or so, for some qualities and
  not for others, and an edge in another city gave another answer for the same chunk.
- `N-unmuted` was open in every quality for all five VODs of two channels (fMP4), up to
  ten days old, and refused for the 35 others.
- So for most VODs older than a day there is nothing left to find, and they stay silent.
- All qualities have the same times and the same AAC format, muted or not.

**On the seek bar.** The parts that stay silent are yellow. Once a VOD plays, the window
asks for them (`GetSilentParts`), and the daemon looks for each muted chunk in the same
places as the download. That took about 35 seconds for a VOD of yesterday with 587 muted chunks,
so every answer holds what was found in about three seconds. The window then asks on from
where the VOD plays, also after a seek, to the end, and for what is before that last. Three days after the broadcast no cache has the sound any more, so then only
`N-unmuted` is asked for. A chunk that a cache drops later, or has only in some qualities,
can be silent without being yellow.

**Going to a moment.** `jump_to` takes a channel and a time, and plays the recording
that has it, or else the VOD (`follow_jump`). A message found in the saved chat uses it,
five seconds early.

**Going on where it was left.** The window keeps the place in each broadcast
(`crates/shared/src/places.rs`, `places.json` beside `ui.json`). It counts from the start
of the broadcast, as a VOD and every recording of it do, so they share one place. It is
written every 30 seconds, when something else plays, and when the window closes. The first
15 seconds change nothing, so a short look does not lose the place. With less than 30
seconds left the broadcast counts as watched and starts over. The 500 noted last are kept.

## Chat

The window asks for the chat at a moment, about once a second while it plays
(`GetPastChat`), and gets a whole room, as a live one looks.

- What Siphon saved comes first (`notes/chat-history.md`).
- Twitch's comes from `VideoCommentsByOffsetOrCursor`, by offset in blocks of about 60
  messages. The next block is asked for ten seconds before it is needed.
- Both name a message by the same ID. One that Siphon saved is not shown twice, and ours is
  kept, since it knows more: replies, rewards, colors of 7TV.

Twitch keeps no chat for a private VOD, so that has only what Siphon saved.

A live stream that is behind has the same chat. It goes back exactly when the controls
show the stream as behind (`Playback::behind_ms`), and the live chat returns with the
stream. The window knows that moment only by the clock, so it sends no position, and the
daemon counts from the start of the VOD that Twitch makes meanwhile. Where nothing was
saved, the open room's own messages count too, as far back as they go. The chat box is
away meanwhile; "Show live chat" brings it and the live chat back.
