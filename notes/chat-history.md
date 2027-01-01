# Chat history

The daemon saves the chats that are open to `chat.db`, an SQLite database in the
state folder, so that a chat can be shown again as it was at any moment. "Save
chat" in Settings turns it off. Only the daemon opens the file: the window can be
on another machine, so it asks (`GetChatAt`, `SearchChat`).

The code is `crates/daemon/src/chat/history.rs` and the folder beside it:

- `schema.sql` and `cards.sql` are the database. `schema.rs` is the same for the
  query builder, and a test compares them.
- `code.rs` turns kinds, rewards, picture ids and so on into numbers and bytes.
  The numbers are part of the file: add to them, never change one.
- `write.rs` writes one `Event` down. `replay.rs` reads a room back.
- `search.rs` finds messages (`SearchChat`), with what `search.sql` adds.
- `cards.rs` does both for the cards over a chat: predictions, polls, raids and
  hype trains.
- `upgrade.rs` brings a file from an older Siphon up to date.
- `history.rs` has the events, the thread, and what the app calls (`record_*`).

## Design

**Events, not states.** The app tells what happened, and when nothing changed the
writer writes nothing. So the callers may tell the same thing twice, which keeps
them simple: `publish_room_state` tells the room each time.

**Moments.** Time is an integer: milliseconds times 1024, plus a count. No two
events share one, so it orders everything, also within a millisecond, and is the
primary key of what happened at it. A message needs no other id and no index on
its time.

**What lasts has `since` and `until`.** Emotes, badges and cheermotes are rows of
what they are (`emote`, `badge_art`, `cheermote`) and rows of where they held and
when (`scope_*`). A set that changes by one emote adds one row. A chatter's 7TV
paint is a row each time it changed.

**Looks.** A chatter's name, color and badges in a room are one `look`, and a
message names its look by number. A new one is written only when something about
it changed, and one that comes back is used again. That costs a message about
three bytes for its badges, and what somebody wore then stays known.

**Cards** are a row of what does not change (the title, the choices) and a row
each time a number did. A prediction and a poll are the same tables.

**Pictures** go by their provider's id. One that is only known by its URL goes by
the hash of it, with the URL beside it. Either is 16 bytes. The bytes are kept once,
by their hash. Only pictures that something drew are kept. When the picture cache
has lost one, reading a moment that draws it puts it back.

**Playing back runs the live code.** `replay.rs` puts the rows of a visit through
the same `Room` the live chat goes through, and has the same `Viewer` draw it. It
starts as many rows back as a room holds, since nothing older can be left. What a
timeout or a cleared chat takes down is not stored: the same code works it out
again. When you change what a room does with a message, playback follows. When you
add something to a message or a room, add it to the schema, or the test
`every_moment_plays_back_as_it_was` fails once its stage has it.

**Finding messages** is one query for everybody: by words, by who wrote them, by
channel, in pages. SQLite's own full-text index (FTS5) has the words and reads the
text from `message`, and triggers keep it up to date. It makes the file about half as
large again (217 to 337 MB for two million made-up messages), and most searches take a
few milliseconds there. A word finds those that start with it, not those that have it in
the middle. A found message is drawn by the live code, too, with only the emotes and
badges it names read from the database. Whether a timeout took it down is worked out
when it is read. The window's side is `crates/ui/src/app/chat_search.rs`: the search in
the chat dock (Ctrl+F), and `FoundList`, which draws found messages as chat rows for whoever asks.

**Its own thread.** SQLite blocks, and the loop must not. Events gather for up to
a second and are written in one transaction. The daemon is killed rather than
closed, so that second can be lost. The next start ends the visits that were open.

**The library** is Diesel, used as a query builder with types: a wrong column or a
`NULL` that is not expected does not compile. SQLite is compiled in.

## What is not the same

- What only concerned the account is left out: its bans and roles, and who it
  blocks.
- A message sent from here is saved as Twitch sent it back, so the moment before
  that shows Twitch's copy.
- Whether a message was for the account is saved as it came. Following a thread
  marks older messages live, but not here.
- Pictures are there from the start, also in the second they took to download.
- When a room opens again, its emotes are there at once, and not when their list
  has loaded.
- The switch for third-party emotes counts as it is now, not as it was.

## Changing the schema

Every table is `STRICT`. An id is an INTEGER or a BLOB of 16 bytes, never text. A
person is their Twitch id, with the name they had at that time beside it. A
badge's name and version are text, because that is all Twitch says of a badge; other
rows name the badge by number.

`PRAGMA user_version` is the version, `VERSION` in `history.rs`. Siphon 1.0 has 5.
To change the schema:

1. Change `schema.sql`, `cards.sql` or `search.sql`, and `schema.rs`.
2. Raise `VERSION`.
3. Add a step to `STEPS` in `upgrade.rs`. Without it the code does not compile.
   Never change a step that was released.

A step is a function, mostly some SQL. All steps run in one transaction on the
thread that writes, before it writes anything, and a file that fails stays as it was.
Foreign keys are off until the end and are checked then, so a step can make a new
table, copy the rows, drop the old table and rename the new one. Dropping a table
drops its indexes and triggers too: make them again.

`tests/version-5.sql` is a database of 1.0 with some chat in it. The tests upgrade it,
compare the result with a new database, and play it back. Never change that file. When
a release has a new version, a file like it for that version is worth adding.

A file from a newer Siphon is left alone. When chat cannot be opened or written, the
window shows why in the error bar, and a search answers with the same words.
