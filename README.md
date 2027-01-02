# Siphon

A desktop app for Twitch that you leave running instead of a dozen browser tabs.
It keeps your channels in one list and handles the rest:

- **Watch**: up to 32 streams at once, with audio sync, rewind, HDR and a mini player.
- **Chat**: Twitch, 7TV, BTTV and FFZ emotes, rewards, predictions, polls and raids.
- **Record**: a complete copy of a broadcast while it airs, ready to rewatch or clip.
- **Notify**: know the moment a channel goes live or changes its title with <5 second latency, better than Chatterino or Twitch itself.
- **Earn**: watch streaks, channel points and Drops, in the background.

The background process uses about 11 MB of memory while no stream is open.

**Contents:** [Install](#install) · [First steps](#first-steps) ·
[Watch](#watch) · [Keyboard and mouse](#keyboard-and-mouse) · [Chat](#chat) ·
[VODs](#vods) · [Recordings and clips](#recordings-and-clips) ·
[Notifications](#notifications) ·
[Streaks, points and Drops](#streaks-points-and-drops) ·
[Remote daemon](#remote-daemon) · [Files](#files) · [License](#license)

## Install

### Windows

Download the installer or the portable zip from
[Releases](https://github.com/ozeniken/siphon/releases).

- The installer adds Siphon for your user only, and starts it in the tray when you
  sign in to Windows. Siphon tells you once about each new version and can install it.
- The portable zip does not start by itself, and an update opens the release page.

The Windows build uses the dynamic MSVC runtime: the UCRT is part of Windows
10/11, and the [Microsoft Visual C++ v14 Redistributable
(x64)](https://aka.ms/vc14/vc_redist.x64.exe) provides the VCRuntime
and C++ runtime. The installer downloads and installs it when it is missing
(one UAC prompt); the portable zip expects it to be present. Nothing is bundled
with either artifact.

### Linux

Build it with Nix: `nix build .#linux`. Linux has no tray icon, no desktop
notifications and no HDR.

## First steps

1. On **Home**, type a channel's login and press **Add channel**.
2. Press **Log in** and approve the code on Twitch. You can watch and read chat
   without an account. You need one to write in chat and to earn streaks, points
   and Drops.
3. Press **Watch** on a live channel.

Right-click a channel on Home to pin it to the top, open its settings or remove it.

On Windows, the close button puts Siphon in the tray, where it continues to record,
notify and earn. To stop it, use **Quit** in the tray menu or **Quit Siphon** in
Settings.

## Watch

**Add stream** puts one more stream beside the others. You can also type any
channel's name or its twitch.tv link there, and watch it without adding it to your
list. **Chat** opens only the chat of a channel.

### Many streams

Siphon finds the best layout by itself, for up to 32 streams, vertical ones too. The chat
gets wider where the videos leave black.

- **Primary** makes a stream larger than the others. You can have three primary
  streams.
- Drag a stream onto another to swap their places.
- Double-click a small stream to swap it with a primary one.
- **Solo** lets you hear only that stream. When you swap a primary stream that has Solo,
  the new primary one gets it. Volume is remembered for each channel, and
  the settings menu of a stream goes up to 150% and has left and right balance.

### Audio sync

When several streamers are at the same event, Siphon can listen to their sound and
line the streams up, so that you see and hear the same moment in all of them.

- Right-click and drag one stream onto another to sync them. Drag more streams in to
  add them. If both already have a group, the two groups become one.
- Do the same with two streams that are already in sync to take out the one you drag. The
  others stay in sync.
- Or open the settings menu (gear) of each stream and pick the same color under
  **Audio sync**. Click the color again to take the stream out.

Siphon keeps the streams in sync all the time. **Catch up** moves the whole group.

### Live, rewind and catch up

- Drag the seek bar to go back in a live broadcast, and press **Skip to live** to
  return. You can also pause.
- **Catch up** plays a little faster until you are close to live again, without a jump.
  It is on by default. Set its top speed in Settings.
- Right-click the time behind live to stay 2 to 30 seconds behind. Siphon remembers it
  for each channel.
- **Speed** in the settings menu goes from 0.5× to 8×.

### Mini player

Press <kbd>I</kbd>, or the button beside full screen. The window becomes a small player
for the stream under the pointer. On Windows it stays above all other windows.

- Drag the picture to move it. Drag an edge to resize it.
- It has all the controls of the normal player, but no chat.
- Your other streams continue without sound.
- Press <kbd>I</kbd> or <kbd>Esc</kbd>, or double-click, to go back.

### Picture and sound

- **Quality** is automatic, or the one you pick. Automatic is source quality: the smallest one that fills the picture, when the channel has more than one. With **Transcodes for smaller streams** on, streams that are not primary may use a transcode too. **Audio only** downloads no video.
- **Sound output** selects the device for Siphon's sound.
- **HDR** works on Windows, on a display that is in HDR.
- **Presets** control scaling, debanding and tone mapping. There are three: `fast`,
  `default` and `high-quality`. Streams beside a primary one have their own preset. You
  can add your own as `.conf` files with mpv's option names and shaders. Press **Copy
  this preset** under Settings > Video and sound to start with one.

## Keyboard and mouse

The keys act on the stream under the pointer. If there is none, they act on the first
primary stream.

| Key | Action |
|---|---|
| <kbd>Space</kbd> or <kbd>K</kbd> | Pause or play |
| <kbd>←</kbd> <kbd>→</kbd> | Back or forward 5 seconds |
| <kbd>J</kbd> <kbd>L</kbd> | Back or forward 10 seconds |
| <kbd>End</kbd> | Skip to live |
| <kbd>↑</kbd> <kbd>↓</kbd> | Volume |
| <kbd>M</kbd> | Mute |
| <kbd>I</kbd> | Mini player |
| <kbd>F</kbd> | Full screen for one stream |
| <kbd>Shift</kbd>+<kbd>F</kbd> | Full screen for all streams |
| <kbd>Esc</kbd> | Leave full screen or the mini player |
| <kbd>Shift</kbd>+<kbd>P</kbd> | Next video preset |
| <kbd>Ctrl</kbd>+<kbd>F</kbd> | Search saved chat |
| <kbd>Ctrl</kbd>+<kbd>+</kbd> or <kbd>-</kbd> | Larger or smaller text, also in Settings > Appearance |
| <kbd>Ctrl</kbd>+<kbd>0</kbd> | Normal text size |

| Mouse | Action |
|---|---|
| Drag a stream onto another | Swap the two |
| Right-click and drag a stream onto another | Sync their audio, or take the dragged one out of their group |
| Double-click a stream | Swap it with a primary stream, or make it primary. With only one stream: full screen |
| Right-click the time behind live | Choose how far behind live to stay |
| Right-click a found chat message | Watch that moment |

In the chat box, type `:` and two letters for an emote or `@` for a name, and press
<kbd>Tab</kbd> to complete it. <kbd>↑</kbd> brings back what you sent before, and <kbd>Ctrl</kbd>+<kbd>Enter</kbd> sends a message and keeps
the text.

## Chat

- Emotes from Twitch, 7TV, BTTV and FFZ, and 7TV badges and name paints. Point at an
  emote to see it larger, with its name and source.
- Replies, threads and pinned messages. Follow a thread to get a notification for new
  answers.
- Predictions, polls, raids and hype trains show in a bar above the chat, where you can
  bet, vote and join. When a stream you watch raids a channel, Siphon goes along. You can
  press **Stay here**, or turn this off in Settings.
- Redeem channel point rewards, cheer with Bits, and choose your name color and badges.
- Click a name for a card with the person's account age, subscription and saved messages.
- Settings can hide people you blocked on Twitch, near-repeats and repeated timeouts.

**Saved chat.** Siphon saves the chats you have open on your computer, with their
emotes and badges. Press <kbd>Ctrl</kbd>+<kbd>F</kbd> to search them by words or by
person. Right-click a message and choose **Watch this moment** to open the VOD or the
recording there. To save no chat, turn off **Save chat** in Settings.

When you rewind a stream, the chat goes back with it.

## VODs

Press **VODs** on a channel. The list has its VODs on Twitch and your recordings.
It also has VODs that are not public, if their files are still on Twitch and Siphon
saw the broadcast live.

- The chat plays beside the video, from Twitch and from your saved chat.
- A VOD or recording continues where you stopped.
- Siphon looks for the sound of muted parts, and plays it if Twitch still has it. Parts
  that stay silent are yellow on the seek bar.

## Recordings and clips

- Press **Record** on a live channel to record this broadcast, or turn on **Record when
  live** in the channel's settings to record every one.
- When Twitch keeps an archive of the broadcast, the recording also has the part before
  you started, and has no ads and no gaps.
- Each channel can have its own quality and folder. Siphon can also record the vertical
  picture of a stream that sends one.
- Recordings go to `Videos/Siphon` and play in Siphon. Siphon never deletes one by
  itself, but it can stop recording when the disk has little free space.

**Save a clip** in the settings menu of any live stream, VOD or recording saves a part of
it as an MP4 file. It starts with the last 30 seconds, and you can set any start and end.

## Notifications

Siphon shows a Windows notification when a channel goes live, when an offline channel
changes its title or game, and when someone mentions or answers you in chat while you
are in another window.

- Turn live alerts, title alerts and their sound on or off for each channel.
- Add words to ignore title changes that contain them.
- Choose if a click opens the stream in Siphon or on Twitch.

## Streaks, points and Drops

When you are logged in, Siphon tells Twitch that you watch the channels in your list
that are live. It downloads no video for this, and you do not need to open the streams.

- **Watch streaks** go first. Each one needs a few minutes per broadcast.
- **Channel points** come after the streaks and the streams you watch.
- **Bonus chests** are claimed for you.
- **Drops** show their progress on Home and are claimed when they are finished. Twitch
  only counts a Drop while you watch or record a stream that has it.

Twitch gives credit for two channels at a time. Settings > **Priorities** shows which
two earn now. Drag the channels there to choose which ones go first, or turn off **Earn
points and streaks** and **Claim finished drops**.

## Remote daemon

Siphon is two programs: the window, and a daemon that records, notifies and earns. The
daemon can run on another computer, such as a server that is always on.

1. On the other computer, set the address to listen on in the daemon's `config.json`
   (see [Files](#files)), then start `siphon-daemon daemon`:

   ```json
   "network": { "listen": ["0.0.0.0:7777"] }
   ```

   `7777` is an example; any free port works. The connection uses UDP.
2. Run `siphon-daemon pair` there. It prints the daemon's key and waits two minutes.
3. In the window, open Settings > **Connections** and enter the address and the key.
4. Compare the code on both sides, approve it in the terminal, and type it in the window.

## Files

| | Windows | Linux |
|---|---|---|
| Settings and video presets | `%APPDATA%\com.iken.siphon` | `~/.config/com.iken.siphon` |
| Login, saved chat and logs | `%LOCALAPPDATA%\com.iken.siphon` | `~/.local/state/com.iken.siphon` |

## License

Licensed under either of

- Apache License, Version 2.0, ([LICENSE-APACHE](LICENSE-APACHE))
- MIT license, ([LICENSE-MIT](LICENSE-MIT))

at your option.

### Contribution

Unless you explicitly state otherwise, any contribution intentionally submitted
for inclusion in this project by you, as defined in the Apache-2.0 license,
shall be dual licensed as above, without any additional terms or conditions.

### Third party

`crates/daemon/src/media/h264.rs` and `aac.rs` are ported from
[mediacommon](https://github.com/bluenviron/mediacommon) and
[gortsplib](https://github.com/bluenviron/gortsplib) (MIT, Copyright (c) 2023
and 2020 aler9); `crates/daemon/src/media/dvr.rs` ports the DVR playlist
discovery from [twitch-dlp](https://github.com/DmitryScaletta/twitch-dlp) (MIT,
Copyright (c) DmitryScaletta).

The window links [libplacebo](https://github.com/haasn/libplacebo)
(LGPL-2.1-or-later) statically; its sources and the pinned flake that builds it
are in this repository. Every third-party license text ships beside the
binaries, listed in `THIRD-PARTY-NOTICES.txt` and opened by the tray's
**Third-party licenses** entry:

| component | license | text |
|---|---|---|
| libplacebo | LGPL-2.1-or-later | `LICENSE-libplacebo.txt` |
| FFmpeg (Windows: DLLs beside the executables) | LGPL-3.0-or-later | `LICENSE-FFmpeg.txt`, `LICENSE-GPL-3.0.txt` |
| shaderc | Apache-2.0 | `LICENSE-shaderc.txt` |
| glslang | BSD-style (see the text) | `LICENSE-glslang.txt` |
| SPIRV-Tools | Apache-2.0 | `LICENSE-SPIRV-Tools.txt` |
| SPIRV-Headers | Apache-2.0 / MIT | `LICENSE-SPIRV-Headers.txt` |
| fast_float | Apache-2.0 | `LICENSE-fast_float.txt` |
| Vulkan-Headers | Apache-2.0 | `LICENSE-Vulkan-Headers.txt` |

Archivo is bundled under the SIL Open Font
License ([`crates/ui/fonts/Archivo-OFL.txt`](crates/ui/fonts/Archivo-OFL.txt));
colour emoji come from the platform's emoji face. Chillax is fetched at build
time under the ITF Free Font License and is not redistributed.
