# Chat

Status: implemented 2026-12-15, driven over the daemon's
IRC socket, Hermes pin/prediction/poll topics, and GQL snapshots/actions.
The Watch dock renders live messages with badges/emotes, replies and
thread view, the pin card, prediction/poll cards with betting, and the
composer. Worth knowing:

- Twitch emote ranges count Unicode code points (an emoji before an emote
  counts one) and, for a `/me` message, start after the `ACTION` wrapper.
  `chat/irc.rs` pins it with unit tests; no live line has been captured.
- Live emote updates are wired: the 7TV `EventAPI`
  (`wss://events.7tv.io/v3`) subscribes to each room's channel set
  (`emote_set.update` by object id) and to `entitlement.*` for chatters'
  personal sets; BTTV's live-updates socket
  (`wss://sockets.betterttv.net/ws`) joins every room and refetches its
  BTTV set on channel events. Both refetch whole on dispatch and
  republish the ring (incremental ChangeMap application is a later
  optimization). On join a set's disk copy is shown first and then fetched
  again; a fetch that fails is retried with backoff (`chat/sets.rs`).
- In a poll, the free vote and votes for channel points; no Bits.
- A link carries its whole address and opens in the browser. Only `http(s)`
  addresses, `www.` ones and bare names with a common ending count, and an
  address that could read as another one (a user name before an `@`, text
  direction characters) stays text (`chat/address.rs`).
- Twitch refuses a message that repeats the last one for 30 seconds. The
  daemon sends a repeat with its first space doubled, or an invisible mark at
  its end, as Chatterino does, and shows it as typed. The mark is cut from
  messages that come in.
- The badge names come with the badge pictures (`title` in both queries), the
  7TV badge's from its style.
- Up and Down in the composer walk the last 50 messages sent from the window;
  Ctrl+Enter sends and keeps the text (`ui/src/app/composer.rs`).
- Sending needs `chat:edit`: tokens enrolled before it was added get a
  "needs a fresh sign-in" composer notice, never a silent no-op. The
  composer is disabled when `AuthView.chat_edit` is false.
- Signed out, the daemon reads chat under Twitch's anonymous login
  (`NICK justinfan<number>`, no `PASS`; tried live 2026-12-27). There is no
  history then. Pins/predictions/polls come from the public Hermes topics
  and unauthenticated GQL snapshots (web client id). Betting/sending are
  gated (UI shows "Sign in to bet" and disables the actions; the daemon
  rejects the requests too).
  Logout keeps the public cards and clears only the own bet.
- Live smoke test: `crates/daemon/tests/live_chat.rs` (ignored) joins
  yugi2x's real chat through a spawned daemon and asserts messages with
  resolved emote segments.

## Goal

Chat for the channels on the wall, from the daemon that already holds the
signed-in TV credential:

- read every message in the watched channels' rooms (normal, `/me`,
  announcements, subs/raids and other `USERNOTICE`s, deletions);
- send messages, including replies, from the dock composer;
- show the channel's pinned message card and, for moderators/the
  broadcaster, pin/unpin/re-time it;
- show the live prediction (and, later, poll) card with totals, countdown,
  top predictors, result — and the signed-in user's own bet when known;
- render Twitch emotes (from IRC tag ranges), cheers as plain text for now,
  and third-party emotes from 7TV, BTTV and FFZ, animated where the provider
  offers an animation.

## Transport decisions

Three transports, each doing what it is good at. No second Hermes socket and
no EventSub socket in v1.

| What | Transport | Why |
|---|---|---|
| Chat messages, replies, deletions, room state | Twitch IRC over WebSocket (`irc-ws.chat.twitch.tv:443`), reusing `http/ws.rs` | One socket joins up to 100 rooms; `PRIVMSG` tags already carry badges, emote ranges, reply/thread parents, shared-chat source and bits. EventSub would mean a REST subscription lifecycle per channel (welcome-window subscribes, revocations, cost accounting) for the same data, and needs the `user:read:chat` scope the TV client may not issue. The normalized message model below keeps an EventSub swap cheap later. |
| Pinned-message and prediction/poll events | Hermes topics on the existing socket | `pinned-chat-updates-v1.<channel>`, `predictions-channel-v1.<channel>` and `polls.<channel>` are public Hermes topics carrying the full pin/prediction/poll objects — no broadcaster token needed to *watch* them. Hermes owns the socket and subscription registry; chat owns interpretation (the established split). |
| Pin/prediction/poll actions and the join query | Twitch GQL (`gql.twitch.tv/gql`), the web client's own surface, through `query.rs` | Everything viewer/moderator-side in the web client is GQL: `MakePrediction`, the pin mutations, poll voting. They go by Twitch's own hashes; the join query is ours, because it replaces a dozen of them. Helix is not used anywhere in this design: its pin/prediction endpoints are broadcaster-token-shaped and the web client never calls them for these features. |

### Sending: IRC `PRIVMSG` (the web client's own path)

- IRC is how twitch.tv itself sends chat. It needs `chat:edit` on the token.
- Twitch never echoes your own `PRIVMSG` back (you get `USERSTATE`
  instead), so an IRC-sent own message has no real id: the daemon publishes
  it under a synthetic `local:<nonce>` id and the UI must not offer Reply on
  it.
- Send-and-pin for `/pin <text>` is the GQL `sendPinnedChatMessage`
  mutation (below), not an IRC form.

### Auth and scopes

- `TV_SCOPES` (`constants.rs`) gains `chat:edit` only. The GQL actions need
  no Helix-style scopes at all — GQL checks account + role server-side,
  exactly like the points mutations that already work on this identity
  (live-probed 2026-12-15: `makePrediction` and the pin mutations pass the
  authenticated TV identity; see Predictions/Pins).
- `auth::validate` currently returns only the `Account`; it must also return
  the granted scopes into `LoginState` (runtime-only, never persisted) so
  the send gate can tell a pre-`chat:edit` token from a live one.
- Existing stored tokens predate `chat:edit`. When it is missing the dock
  says chat sending needs a fresh sign-in (the existing login-again
  surfacing), never a silent no-op. Reading needs `chat:read`, which the
  current token already has.
- Signed out, chat is read under an anonymous login and cannot be written.

## Daemon design

A new subsystem in the established shape: `App.chat: ChatState`, handlers as
`impl App` blocks in `crates/daemon/src/chat/`, completions through the
central `JobDone`. Direct same-turn calls into Hermes/login/gql — no
message passing between subsystems.

```
crates/daemon/src/chat.rs              ChatState, the maintain pass, sign-in and sign-out
crates/daemon/src/chat/room.rs         one room and its ring of messages
crates/daemon/src/chat/rooms.rs        opening and leaving rooms, publishing what changed in one
crates/daemon/src/chat/message.rs      one message, and reading it from Hermes and GQL
crates/daemon/src/chat/socket.rs       the IRC socket and its JOINs
crates/daemon/src/chat/irc.rs          IRC line parser + tag decoding (pure, unit-tested)
crates/daemon/src/chat/lines.rs        what each IRC line does
crates/daemon/src/chat/send.rs         the send gate and sending
crates/daemon/src/chat/pins.rs         the pinned message
crates/daemon/src/chat/predictions.rs  predictions and bets
crates/daemon/src/chat/redemptions.rs  redeemed rewards
crates/daemon/src/chat/art.rs          badges and cheermotes
crates/daemon/src/chat/emote.rs        provider structs, set loading/caching, resolution
crates/daemon/src/chat/events.rs       the 7TV socket
crates/daemon/src/chat/bttv.rs         the BTTV socket
```

### `ChatState`

```rust
pub struct ChatState {
    socket: Link<Irc>,             // down | connecting | open, link.rs
    rooms: HashMap<u64, Room>,     // by channel id; each lists the connections that have it open
    send_gate: SendGate,           // one send per 1.5 s, inside Twitch's 20/30 s
    account_login: Option<String>, // NICK, from login_state/config.account
}
```

`Link<T>` is the life of one socket, shared by Hermes, IRC, the 7TV `EventAPI`
and BTTV: attempts with exponential backoff, which starts over once a connection
stayed up 30 s, and a check for peers that went away. After 60 s without a
byte the peer is asked for an answer (an IRC `PING` on Twitch, a WebSocket ping
on BTTV; 7TV and Hermes have their own heartbeat) and has 30 s to give one. `T`
is the protocol's own state, for IRC the last `JOIN` sent per room, and says how
long a welcome (001) may take. When Hermes names a new address, the link connects
it beside the current socket, which serves until the new one is welcomed.
Owners call `step` on every pass and act on its answer: connect, lost, ready. A
connect attempt that has not come back after 20 s is given up and the next one
follows: one that hung used to keep chat off until a restart. With no room open
all three chat sockets close. The app loop reads every link's `next()`, Hermes
first, and one job (`JobDone::Connected`) brings the outcome of every attempt.
Sends are queued, see "Sends do not wait" in `architecture.md`.

Connect flow: `WsStream::connect(CHAT_URL)` → send `PASS oauth:<tv access>`
then `NICK <login>` (order matters) → `CAP REQ :twitch.tv/commands
twitch.tv/tags` (no membership: `JOIN`/`PART` floods are useless at our
scale and Twitch suppresses them above 1000-user rooms) → on `001` +
`GLOBALUSERSTATE`, `JOIN` every desired room (batched, respecting the
20-joins/10 s limit — desired is the wall, ≤9 per client).

`SIPHON_CHAT_URL` overrides the endpoint in dev builds, exactly like
`SIPHON_HERMES_URL`, so servermock can stand in.

### Rooms and the desired set

- The UI owns the wall; the daemon owns the joins. The UI sends
  `Request::ChatSetRooms { channels }` with **that connection's** desired
  set (its wall members) whenever membership or the snapshot changes. A
  member stays when its stream ends, and an offline channel can be put on the
  wall for its chat alone.
  Idempotent and self-healing on reconnect.
- Each room lists the connections that have it open. It joins with the first one
  and parts with the last one. `close_conn` takes a connection out of every room.
- Cap: Twitch allows 100 concurrent rooms per account. The wall caps at 9,
  but the daemon still guards: past 100 the extras stay
  `ChatRoomStatus::Failed("chat room limit")` and it logs.
- A room's login comes from `channels_state.by_id` at join time. When the
  channel is renamed, the room is parted and joined again under the new login.
  Lines are matched to rooms by their `room-id` tag, and the few without one by
  the login the room was joined under.
- `Topic::for_room` lists the Hermes topics of an open room, `Topic::for_account`
  those of the signed-in account. They are registered and dropped with them
  (`chat/live.rs`). `Topic::Follows(account_id)` and
  `Topic::Subscriptions(account_id)` say when the account follows or
  subscribes anywhere.
- Nothing in chat is polled. The join query says how a room is, and a topic
  each says what changes. Only after events were lost is the join query sent
  again.
- `drop_channel` (Hermes) and logout both call into chat teardown: part the
  room, drop topics, or full teardown on logout (socket closes, rooms
  clear, statuses publish `SignedOut`).

### Room state

```rust
struct Room {
    status: ChatRoomStatus,        // Joining | Joined | Failed(String)
    ring: VecDeque<String>,        // message ids, oldest first, cap 200
    messages: HashMap<String, ChatMsg>,  // by message id
    room_state: RoomStateView,     // slow/emote-only/followers/sub-only/r9k from ROOMSTATE
    own: OwnState,                 // mod/vip/subscriber from USERSTATE (pin menu gating)
    pinned: Option<PinnedChat>,
    prediction: Option<Prediction>,
    poll: Option<Poll>,
    emotes: RoomEmotes,            // provider sets + load generations (emote.rs)
    emote_gen: Generation,
}
```

`ChatMsg` is the daemon-internal form (raw text + Twitch emote ranges kept
verbatim); `ChatMsg::view(&self, emotes)` builds the protocol
`ChatMessageView` with segments resolved. Keeping the raw form is what lets
a late-arriving emote set re-segment the ring and republish enriched
messages (below).

### IRC handling (`chat/irc.rs`)

One text frame can carry many CRLF-delimited lines (and one line can only
arrive whole — `WsStream` reassembles frames; split on `\r\n`, tolerate
bare `\n`, cap line length). Parser: `@tags` (IRCv3 unescaping: `\:` is a
`;`, then `\s` `\\` `\r` `\n`), `:prefix`, command, params, trailing. Unknown tags and
commands are ignored, never errors.

Commands handled:

- `PING` → `PONG` with the same argument, immediately. Twitch sends one only
  every few minutes, so we ping it ourselves in a quiet room.
- `PRIVMSG` → build `ChatMsg`; publish `Update::ChatRow`. `/me` arrives
  as `\x01ACTION …\x01`: strip the wrapper, `kind = Action`, and emote
  ranges are relative to the text after it ("emote positions should be
  considered to begin after `\001ACTION `", Twitch's IRC guide).
- `USERNOTICE` → system/notice rows: `msg-id` (`sub`, `resub`, `subgift`,
  `raid`, `announcement`, `viewermilestone`, `sharedchatnotice`, …) with
  `system-msg` and any trailing custom text; `msg-param-*` kept in a capped
  map. Shared-chat copies carry `source-*` tags.
- `CLEARMSG` (`target-msg-id`) → mark that ring message deleted, republish.
- `CLEARCHAT` (optional trailing user + `target-user-id`, `ban-duration`) →
  room clear, or tombstone that user's messages; either way the room gets a
  `ChatRow::Moderation` of its own, whose words the window writes.
- `ROOMSTATE` → modes into `RoomStateView`, republish room status.
- `USERSTATE` → own role flags for the room (enables the pin menu);
  `GLOBALUSERSTATE` → own emote-set ids (informational in v1).
- `NOTICE` → send failures by `msg-id` (`msg_ratelimit`, `msg_duplicate`,
  `msg_slowmode`, `msg_banned`, `msg_requires_verified_phone_number`, …)
  become `Update::ChatNotice` for the composer plus a log line. Never
  compare message strings, only `msg-id`s.
- `RECONNECT` → reconnect (rejoin desired rooms on the new socket).
- `001`/`366`/`USERSTATE`+`ROOMSTATE` after a `JOIN` mark the room
  `Joined`; the ordering is not guaranteed, so any of them counts, and so does
  a message. A room still `Joining` 10 s after its `JOIN` is parted and joined
  again on the same socket, and each further try waits twice as long, up to
  5 min; the other rooms are left alone.

`PRIVMSG` tags read: `id`, `user-id`, `display-name`, `color`, `badges`,
`badge-info`, `emotes` (ranges), `bits`, `first-msg`, `returning-chatter`,
`mod`, `subscriber`, `vip`, `turbo`, `user-type`, `room-id` (sanity-check
against the room), `tmi-sent-ts`, `client-nonce` (own-send correlation, see
Sending), and the reply set: `reply-parent-msg-id/-user-id/-user-login/
-display-name/-msg-body` (direct parent; body may be truncated by Twitch)
and `reply-thread-parent-msg-id/-user-login` (thread root). Shared chat:
`source-room-id` — the message is stored per room under its room-local `id`
with the other channel as its `source`; replies use the room-local id of the
copy being answered.

Emote range indices count the Unicode code points of the message text;
`irc::byte_range` is the one helper that knows, and the unit tests pin it.

### Sending and replies

`Request::ChatSend { channel, nonce, text, how }`. Every message takes this one
way, and `SendAs` says how it goes out: plain or as a reply, as a cheer, or with
a reward. Only how it is submitted and how Twitch answers depend on that.

- Validate: signed in, room joined, scope present, 1..=500 chars, no CR/LF
  (`/me …` text passes through as the action form). Synchronous failures are
  `RpcError::BadRequest`; rate-limit queueing is internal (the send gate
  spaces or briefly queues, then sends; it never blocks the loop waiting).
- IRC send: `@client-nonce=<nonce>` + `reply-parent-msg-id=<id>` when
  replying, then `PRIVMSG #login :text`. The id is the **direct parent's**
  room-local id (in shared chat, the copy in the room being answered — ids
  differ per room; never a `source-id`, never a synthetic `local:` id).
  Replying to a reply still names that reply as parent; Twitch derives the
  thread root server-side. The body is sent as typed — no `@Name` prefix
  added (the tag alone makes it a reply, per Twitch's own example; a
  prepended mention would double-notify). The own message is published
  under id `local:<nonce>`; Reply stays disabled on it
  while it has that one (no server id exists to reply to). `NOTICE` `msg-id`s for refused sends
  become the composer notice.
- The window makes the nonce and shows the message itself in the same moment
  (`UiState::show_sent`), under the newest row, and scrolls the chat to it. The
  daemon's copy has the same id and replaces it, with badges and emotes.
- `Delivery` on the message says what became of it, and the row shows it in a few
  words: "Held by AutoMod", "Not sent", "May not have been sent". The reason
  stands once, over the message box (`notice_text`, "Slow mode 9 seconds"), in
  place of the room modes. A refused message goes back into the empty box with
  the cheer, reward or reply it was written for. One that may have gone out does
  not, because it may be paid for.
- `chat/outbox.rs` keeps each room's messages until it is known what became of
  them:

  | | plain, reply | cheer, reward |
  | --- | --- | --- |
  | submitted | IRC, behind the send gate | the mutation that pays for it |
  | taken | `USERSTATE` with an `id` | an answer without an error |
  | refused | `NOTICE`, which names no message: the oldest unanswered one | an error code |
  | no answer | 10 s, or a lost connection | the request fails |
  | held | `NOTICE` `msg_rejected` | `AUTOMOD_HELD`, `AUTO_MOD_PENDING`, or nothing |
  | comes back over IRC | never | like anybody's message |

- What comes back takes the place of the row (`Update::ChatEchoed`), so the
  message has Twitch's id from then on. It is recognized by the account, the
  reward and the words.
- `user-moderation-notifications.<account>.<channel>` tells of held messages:
  `automod_caught_message` with a `message_id` and a `status`. `PENDING` marks a
  message held, whoever was asked first; `ALLOWED` makes it sent and anything
  else "Not sent". For a streamer's own reward this is the only sign, because
  that mutation has no error for it. The topic and statuses were read from
  Twitch's page script on 2026-12-30; no real payload has been seen yet.
- Whether a denied message costs its points is not known. The balance is read
  again after every answer and every decision, and only Twitch's number is shown.
- Replies render from the tag snapshot, enriched from the ring when the
  parent is present: protocol carries both `parent_id` and the resolved
  parent summary (sender + body), so a quote renders even when the parent
  scrolled out of the 200-ring (tag bodies may be truncated by Twitch).
  Thread root id groups replies for the thread view. Web clients prepend
  `@ParentDisplayName ` to the body text itself; segment building strips
  that one leading mention for display (raw text stays in `text` for
  search), the same courtesy Chatterino's strip-reply-mention makes.

Other things that cost points follow the same rule through `spending.rs`:
redemptions, messages sent with a reward, and bets are taken off the balance the
moment they are asked for, and a bet is on the prediction card at once. What
Twitch last said is kept as it is and what is on its way is laid over it where
it is shown, so a refusal has nothing to undo. A `points-spent` or
`predictions-user-v1` push that comes before the answer takes its place in the
overlay. "Claim bonus" goes away and pays when it is pressed; if the claim fails,
it comes back and its points go.

### Pins

Display comes from Hermes `pinned-chat-updates-v1.<channel>` (public):

- `pin-message` → `PinnedChat { message id, sender, content fragments,
  pinned_by, starts/ends/updated }`. If the pinned message is in the ring,
  the segment rendering is enriched from the ring copy (full badges/emotes);
  otherwise the Hermes fragments build a segments-only view (Twitch emotes
  in fragments resolve by id range the same way).
- `update-message` → new `ends_at`. `unpin-message` → clear. (Live cycle
  captured 2026-12-15 on pooshy1k: pin → update → unpin by the broadcaster
  with `reason: "UNPIN"` → re-pin of the same message under a new pin id;
  `ends_at` was `starts_at + 1200` for the default 20-minute pin.)
- Paid cheer pins arrive as ordinary `PRIVMSG`s with `pinned-chat-paid-*`
  tags; v1 renders them as messages with a bits chip (the Hermes topic is
  for moderator pins). Whether the topic also carries cheer pins is a probe.

The join query reads the pin a room starts with from
`channel.pinnedChatMessages`. Twitch answers that signed out too. Hermes then
carries live changes.

Actions are Twitch's own mutations, sent through `query.rs` (job-run, result
lands as `JobDone::ChatPinActionDone`). The card shows the change at once
(`Room::pin_asked`, over the pin Twitch sent last). Twitch's push takes its place,
and a refusal takes it away. Until then there is no second change. Each takes one
`input` and answers `error { code }` when it refuses:

- `PinChatMessage` `{channelID, messageID, type: MOD, durationSeconds?}` — pin
  (replaces any current pin; 30..1800, or left out for until the stream ends).
- `UpdatePinnedChatMessage` `{id, durationSeconds?}` — re-time the pinned
  message (id is the pin's, from the join query or the Hermes payload).
- `unpinChatMessage` `{id, reason: UNPIN}`.
- `SendPinnedChatMessage` `{channelID, messageText}` — the `/pin <text>`
  send-and-pin form. Unauthenticated it fails an integrity check before
  anything else; under the TV identity that gate was not hit, but a real
  success needs a moderator or broadcaster channel (see Open questions).
  Server-side role checks (broadcaster, or moderator where the channel allows
  mod pins) are the web client's enforcement too; the UI mirrors eligibility
  from `USERSTATE` and surfaces typed errors when the server refuses.

Hide-for-yourself is client-local UI state (below), never a daemon request.

### Predictions and polls

Display comes from Hermes (`predictions-channel-v1`, `polls`), whose payloads
carry the whole object on every update — interpretation is upsert-whole,
exactly like a channel row:

- Prediction: `id`, `title`, `status`
  (`ACTIVE|LOCKED|RESOLVE_PENDING|RESOLVED|CANCEL_PENDING|CANCELED`),
  `created_at`, `prediction_window_seconds`, `locked_at`, `ended_at`,
  `winning_outcome_id`, outcomes `{id, title, color(Blue/Pink/Other),
  total_points, total_users, top_predictors[]}`. One active prediction per
  channel; the room keeps the latest, resolved/cancelled included until the
  next begins or the room parts.
- The join query reads the one a room starts with, from
  `channel.activePredictionEvents` and `lockedPredictionEvents`. Signed in,
  `self.prediction` is our own bet. Verified 2026-12-15 against a real locked
  prediction, unauthenticated and with the TV token.
- Own bet live: `predictions-user-v1.<account>` (OAuth topic) emits
  `prediction-made/updated/result`. Captured 2026-12-15: `prediction-result`
  carries `data.prediction {id, event_id, outcome_id, channel_id, points,
  predicted_at, updated_at, user_id, result {type: WIN|LOSE|REFUND-ish,
  points_won, is_acknowledged}, user_display_name}`. Merged into the room's
  prediction as `your_bet {outcome_id, points, points_won}` so the card can
  mark "your pick". Displaying a result should ack it via the
  `acknowledgePredictionResult` GQL mutation (web clients jitter 0–60 s;
  schema-documented, not yet probed).
- Placing a bet: Twitch's `MakePrediction` mutation, input `{eventID!,
  outcomeID!, points!, transactionID!}`. The bet is put on the card when Twitch
  takes it, and the pushes follow; nothing is read again. Only when it fails or
  the answer is lost does the join query say how it stands. Live probe
  2026-12-15 with our TV token: the mutation
  executes and answers typed domain errors — specifically
  `MUST_ACCEPT_TOS` before any other validation. That is account-level
  prediction-terms state (accepted once on twitch.tv), not an
  auth/integrity rejection; every other outcome (`NOT_FOUND`,
  `EVENT_NOT_ACTIVE`, `NOT_ENOUGH_POINTS`, `MULTIPLE_OUTCOMES`,
  `REGION_LOCKED`, `RATE_LIMITED`, `DUPLICATE_TRANSACTION`, …) is behind
  it in precedence. **Confirmed 2026-12-15**: after the account accepted
  the TOS on web, a 10-point bet on a live test prediction (`test 2` on
  pooshy1k, outcome `yes`) returned `error: null`, and
  `self.prediction` showed the bet (10 points on the chosen outcome).
  Betting on the TV identity works; the error mapping above is the
  failure surface. Full lifecycle captured on Hermes the same day:
  `event-created` (ACTIVE) → bet → `event-updated` LOCKED at window expiry
  (top_predictors includes the bet) → broadcaster delete → `CANCEL_PENDING`
  → user-topic `prediction-result` REFUND → channel `event-updated`
  CANCELED. Cancelled events leave both snapshot lists.
- Management (create/lock/resolve/cancel) exists as GQL mutations too
  (`createPredictionEvent`, `lockPredictionEvent`, `resolvePredictionEvent`,
  `cancelPredictionEvent`) and is broadcaster-gated server-side. Out of v1
  scope; the card reserves the action area but renders no create form.
- Polls (`chat/poll.rs`): the Hermes `polls` topic carries the whole poll under
  `data.poll`, in snake case with `poll_id` and `choice_id`, and the counts and
  settings nested (`votes.total`, `settings.multi_choice.is_enabled`,
  `settings.channel_points_votes.cost`). That shape is from the reducer in
  Twitch's own script (2026-12-29); none has been recorded live. `ARCHIVED` and
  `MODERATED` take the card down, `COMPLETED` and `TERMINATED` leave the result
  up. A push says nothing about our own votes, and one with fewer votes than the
  last was overtaken on its way and is dropped, as on Twitch's page.
- The join query's `viewablePoll` finds a poll already under way and, signed in,
  our votes in it (`self.voter`).
- Voting is the page's own `ChannelPollContext_VoteInPoll`, input `{pollID,
  choiceID, userID, voteID (a new UUID), tokens}`. The first vote is free with
  `tokens: null`; where the streamer allows more, each costs
  `tokens.channelPoints`, and goes to another choice only in a multiple choice
  poll. The request carries the price the button showed, so the daemon never
  spends another amount. The vote and its price show at once, and go back if
  Twitch refuses. Not tried on real Twitch.

### Raids, hype trains, shared chat and own bans

`chat/live.rs` reads four Hermes topics. Raid and hype train payloads were
recorded live on 2026-12-27; shared chat and own
moderation payloads are known only from Twitch's own script.

- Raids (`raid.<channel>`): `raid_update_v2` every second or so while it
  gathers, then `raid_go_v2` or `raid_cancel_v2`. It leaves by itself 90 s
  after it was made, or earlier if the streamer says so. A raid already under
  way when the room is joined shows with its next update.
- Joining a raid is the page's own `JoinRaid`/`LeaveRaid` (`{raidID}`), which
  only tells Twitch to count the account. Like Twitch's page, the window joins
  the raids of the streams on its wall by itself, and the card's button stays
  behind. With "Join raids automatically" off, the button joins instead. The
  window remembers each choice (`app/raid.rs`), and when `raid_go_v2` comes the
  raided channel takes the raiding one's place on the wall, whatever page is
  open. Signed out it still moves along. A channel with only its chat open is
  never joined by itself.
- Hype trains (`hype-train-events-v2.<channel>`): start, progression, level up,
  end. The UI hides a train when its time is up, whether or not an end came.
- Shared chat (`shared-chat-channel-v1.<channel>`): the payloads name channels
  by ID only. The daemon knows those it follows, and asks `UsersByIds` once for
  each of the others. A message from another channel starts with that channel's profile picture, round because
  badges are square; the name is on its hover card. The room's own messages
  have no picture.
- Own timeouts and bans (`chatrooms-user-v1.<account>`): the composer is off
  and says how long is left. A `CLEARCHAT` naming the account says the same, in
  case Hermes is down. Only the topic tells of an unban.

The join query reads the hype train, the shared chat and the ban.

### Emotes

Resolution happens in the daemon (one provider implementation serves local
and remote UIs); the UI only draws segments and image files, fetched like
avatars.

Message → segments (`ChatMsg::view`):

1. Twitch emote ranges from the tag are authoritative and positional.
2. Text runs between them are tokenized on whitespace for third-party
   codes, resolved in priority order: the sender's 7TV personal emotes →
   BTTV personal emotes → FFZ channel → BTTV channel → 7TV channel → FFZ
   global → BTTV global → 7TV global.
3. Zero-width/modifier emotes (7TV `ZeroWidth` flag, BTTV `modifier`, FFZ
   modifiers) are sent in the order typed: `Emote { zero_width }` and
   `Modifier { effects, picture }`. The UI composes them (`ui/src/emote.rs`):
   each lands on the emote before it, hidden modifiers (`Hidden` bit) draw no
   picture, and one with no target draws as an ordinary emote, matching the
   FFZ docs. The UI maps flips to an initial `transform`, grow to a doubled
   layout width (capped), filters to `filter`, and animation flags to CSS
   animations.

The channel provider sets are merged into one dense priority table per room
(FFZ > BTTV > 7TV), and the globals into one table with the same order;
both rebuild whenever a set loads or a live update lands. Resolution is thus
personal map → room table → global table instead of probing every provider
per token.

Providers (concrete structs, no trait — the established chat design):

- **Twitch**: no fetch for ranges; images at
  `static-cdn.jtvnw.net/emoticons/v2/{id}/default/light/2.0` (`default` is
  the animation when the emote has one). Cheermotes are drawn from the pictures below.
- **7TV**: all REST reads use the current v4 GraphQL API
  (`POST https://api.7tv.app/v4/gql`, no auth; the v3 REST API is
  maintenance mode), through `query.rs`. One request reads a set with all its
  emotes: `emoteSets.global`, `users.userByConnection(platform:TWITCH,
  platformId:<twitch id>).style.activeEmoteSet` for a channel, or
  `emoteSets.emoteSet(id)`; only a set of more than 1000 needs another page. It
  is normalized to `{id, emotes:[{name,url,animated,zero_width}]}` and cached
  under `7tv5-*` keys. The query does not ask for the pictures, which were nine
  tenths of the answer (2.2 MB against 0.2 MB for 969 emotes): the 2x WebP is
  always `cdn.7tv.app/emote/<emote id>/2x.webp` (3,632 of 3,633 emotes checked
  on 2026-12-30; the odd one had `imagesPending`, and those are left out).
  Zero-width is the OR of
  `EmoteSetEmote.flags.zeroWidth` and `Emote.flags.defaultZeroWidth`;
  the chat code is `alias` or `emote.defaultName`. Own personal set ids
  come from `userByConnection.emoteSets[] {id kind}` filtered to
  `kind == PERSONAL` (plus `personalEmoteSet`). Live updates stay on
  EventAPI v3 (`wss://events.7tv.io/v3`) — it remains 7TV's live transport
  and has no v4 equivalent: subscribe `emote_set.update` by `object_id`
  for each room's active channel set and every known personal set, and
  `entitlement.*` with `{ctx:"channel",platform:"TWITCH",id:<channel>}`
  for personal entitlements (`entitlement.create/delete` with
  `object.kind == "EMOTE_SET"`, `ref_id` the set id, user connections the
  owners). Sets are merged per owning Twitch id (many-to-many, FIFO cap
  256 sets that never evicts our own) and only resolve codes in that owner's messages. On any
  dispatch refetch that set through v4 GQL and republish the affected
  ring messages.
- **BTTV**: `GET api.betterttv.net/3/cached/emotes/global` and
  `…/cached/users/twitch/{id}` (channel + shared). Images
  `cdn.betterttv.net/emote/{id}/2x.webp`.
  Live updates: `wss://sockets.betterttv.net/ws` with `join_channel` /
  `part_channel` per room (`twitch:<channel id>`); `emote_create` /
  `emote_update` / `emote_delete` for a room refetch that channel's BTTV
  set (the docs say events miss some edits) and republish; reconnect
  refetches every joined room.
  Personal emotes come from `lookup_user` events (the user's `emotes`
  array; verified live 2026-12-15 with a `broadcast_me` probe). The client
  queues `broadcast_me` for active chatters and our own account in joined
  rooms, one per 5.1 s per socket (the server's budget), and stores the
  result per owning Twitch id in the same sender-scoped map as 7TV
  personal emotes (7TV wins a code collision, BTTV next, then channel).
- **FFZ**: `GET api.frankerfacez.com/v1/room/id/{channel_id}` (all sets for
  the room) and `/v1/set/global`. Images `cdn.frankerfacez.com/emote/{id}/2`.
  No live channel; refetch on join.

Each set is loaded by its own background job (`JobDone::ChatEmoteSet`), keyed
by provider and scope: global, one room, or one personal 7TV set. Global and
room sets are kept on disk (data dir `emotes/sets/*.json`): load disk → resolve
→ fetch → republish the ring. A set that changes while it is fetched is fetched
once more, and a failed fetch is retried after 15 s, doubling to 10 min. A
channel the provider does not know (404) has no emotes, which is not a failure.
A provider that is down never blocks chat or the other providers: its codes
stay text until a retry succeeds.

The pin, poll and prediction are read with the join query and then follow
Hermes. A Hermes session that could not be resumed has lost events, so every
room is queried again; what Hermes said since the query went out wins.

Every picture goes the way of "Pictures" in `riffle.md`: a row names it by the
hash of its URL, whether or not it is downloaded yet. Inside the daemon a
picture is an `ImageKey` (`chat/image.rs`): a Twitch emote by its id, a Twitch
badge by the UUID in its URL (badges have no numeric id), anything else by its
URL. The daemon asks for each provider's animated rendition; one over the cap
falls back to a smaller animation and then to the first frame
(`emote::smaller_urls`), under the id of the one asked for. ZGUI plays the frames (see `emote-rendering.md`).

Join: a new room makes one GQL query (`chat/join.rs`) for its badges,
cheermotes, points icon, poll, pin, predictions and history. Signed out, or
when the token is refused, it leaves history out and asks anonymously. The
points balance stays on its own query (`watchpoints.rs`), and the
global badges and cheermotes are loaded once and cached on disk.

History: IRC replays nothing, so on creating a room the daemon asks GQL for
`channel.recentChatMessages` under the signed-in token (it refuses anonymous
callers) and puts the reply behind whatever arrived live. A signed-out daemon
has no history. Replies, `/me` and bits are not carried over.

Redemptions: the public `community-points-channel-v1.<channel>` Hermes topic
(`reward-redeemed`) makes a row per redemption. A reward that takes a message
is followed by that message over IRC. History has no redemptions.

Points icon: `communityPointsSettings.image`, loaded with the channel's badges
and sent on the room as `points_icon`.

Badges: the `badges` tag parses into `{set, version}` pairs. The daemon adds
each one's picture from GQL (`badges`, `user.broadcastBadges`); until it is here
the UI shows a text chip for the sets it names. Cheermotes (`cheerConfig`,
`user.cheer`) become `Cheer` segments in messages that carried bits.

Every emote is fetched before anybody uses it (`chat/preload.rs`): the
channel's and the global sets as they load, and the account's own Twitch
emotes. The pictures are on disk once, so all chats share them.
A few are fetched at a time, and one that a message on screen waits for goes
ahead of the queue. `GetChatEmotes` lists what a channel's third-party
providers offer; `ChatEmotesChanged` says to ask again.

When a set is replaced, only messages that use a code whose picture came, went
or changed are sent again, each once. The same set read from the disk and then
from the network sends nothing.

When a set changes while we run, the chat gets a row that names what was added
or removed (`ChatKind::EmoteChange`). The first load of a set says nothing.

### 7TV paints and badges

`chat/cosmetics.rs` asks v4 GQL what each chatter wears, 25 to a request, one
request at a time, and remembers the answer until the cache passes 4096
chatters. After a failed request it pauses for a minute, and those chatters
are asked about when they next speak. A change made while we run is therefore not seen; live updates need
the presence post below. Each is a UI setting (`sevenTvBadges`,
`sevenTvPaints`), and neither is looked up with third-party emotes off.

Every listed paint has one layer: a linear or radial gradient, or a picture
(mostly animated). A gradient becomes CSS on the name
(`--zgui-text-fill: background`); a picture is fetched like an emote and named
on the name as `text-fill-src`, which the ZGUI fork stretches over the letters
on top of their chat colour. Both need the name to be an inline-block, so that
it has its own line box, and ZGUI's vector rasteriser attached to our renderer:
without it, filled text is blank.

#### Notices and highlights

`USERNOTICE` keeps Twitch's `system-msg` as a line above what the chatter
attached. `CLEARCHAT` grays the messages and adds a row saying what happened.
A shared chat's mirrored notices are dropped, except announcements. One
highlight per row, in this order: mention, announcement, event, channel
points, first message.

The daemon marks a message as a mention (`ChatMessageView.mention`) when it
names the account, answers it, or is written in a followed thread. A thread is
followed with the button on its panel, or by answering in it. Followed threads
last until the daemon stops. The window puts each mention in its notification
list, and shows a toast on Windows when another window is in front.

`ui/src/app/chat_rows.rs` decides which rows are shown; the daemon always sends
all of them. Timeouts of one person within a minute fold into one line with a
count. A message that is nine tenths the same as one of its sender's last three
from the past five seconds is left out, except mentions, own messages and those
of moderators. Both have a switch in Settings, like the emote rows.

People the account has blocked on Twitch are left out: their messages, notices,
redemptions, mentions, timeouts and bans, and their names in the completion. A reply to one
of them says so in place of the quote. The pinned message always shows. The daemon only marks them
(`ChatUserView.blocked`, `chat/blocks.rs`) and `hide_blocked` in Settings decides,
so turning it off brings them back at once. As on Twitch, nobody is
hidden where the account moderates. No Hermes topic tells of a block, so the
list (`BlockedUsers`, Twitch's own hashed query) is read at sign-in, whenever a
chat is opened, and after Hermes lost events.

Gifted subs are `ChatKind::Gift`. A gift to the community arrives as one
`submysterygift` with the total, then one `subgift` for each person, and each
gets its own row: the first with a large gift, the others with a small one.

#### What a paint is (investigated 2026-12-15)

A 7TV **Paint** is a *user nametag cosmetic* — it recolors a chatter's
**username**, never an emote image or message body. Assignment is a
user-style field (`style.paint_id` in v3 REST, `User.style.activePaintId`
+ `activePaint` in v4 GQL); the emote-author paint shown in the 7TV
extension is still the author's username paint. No `Paint` field exists on
`Emote`/`ActiveEmote`/`EmoteSet`.

Definition (v4 GQL `POST https://api.7tv.app/v4/gql`, works
unauthenticated):

- `PaintData { layers: [PaintLayer!]!, shadows: [PaintShadow!]! }`
- `PaintLayer { id, opacity: Float, ty: union }` where `ty` is
  `PaintLayerTypeLinearGradient { angle, repeating, stops: [{ at: Float,
  color: { hex, r, g, b, a } }] }` (most), `PaintLayerTypeRadialGradient`
  (~25%), or `PaintLayerTypeImage { images: [{ url }] }` (animated
  GIF/WebP variants exist). `PaintShadow { color, offsetX, offsetY,
  blur }`. 1,090 paints live at probe time, mostly one layer.
- User lookup by Twitch id, batched/aliased:
  `users { userByConnection(platform: TWITCH, platformId: "<id>") { style
  { activePaintId activePaint { id name data { ... } } } } }`.
  the legacy v3 user lookup also carries `style.paint_id`, but Siphon
  reads cosmetics through v4 GQL only.
- Rendering: gradient/image **clipped to the glyph mask** (CSS
  `background-clip: text` + transparent fill) with drop shadows; no
  dark/light variants; "animated" paints are image-backed. Chatterino7
  rasterizes the username to a pixmap; Siphon's cheap fit would be a
  daemon-side pre-rendered painted username image texture (matching the
  emote-segment image model) or a solid first-stop color fallback.
- Live updates need a 7TV login (presence post); a TTL cache of
  per-user `activePaintId` is adequate for a third-party client.
- v3 flat fields use signed int32 RGBA colors and are deprecated in favor
  of `layers`; the v3 docs' `paints` query no longer exists (use v4).

## Protocol (`crates/shared`)

Types in `protocol.rs`, all ids typed (channel `u64`, message ids
`MessageId`, which holds Twitch's UUID as a number, image ids `u128`):

```rust
pub struct ChatBadge { pub set: String, pub version: String }
pub struct ChatUserView { id: Option<NonZeroU64>, login, display_name, color: Option<ChatColor>,
                          badges: Vec<ChatBadge>, is_mod/vip/subscriber derived }
pub enum ChatSegment { Text(String),
                       Emote { picture: EmotePicture, zero_width: bool },
                       Modifier { code: String, effects: u32,
                                  picture: Option<EmotePicture> },
                       // EmotePicture { image, code, source }
                       Mention { login: String, display_name: String },
                       Link { address: String } }  // as typed; see chat/address.rs
pub struct ReplyRef { parent_id: MessageId, thread_root_id: Option<MessageId>,
                      sender: Option<NonZeroU64>, sender_display_name, body: String }
pub struct ChatMessageView { channel, id, sender, sent_at_ms, kind: ChatKind
                             (Normal|Action|Announcement|Notice{..}), text: String (raw, for search/copy),
                             segments, reply: Option<ReplyRef>, bits: Option<u32>,
                             first_msg: bool, deleted: bool,
                             source: Option<SharedSource{display_name, picture}> }
pub enum ModerationAction { Clear, Timeout { user, seconds: NonZeroU32 }, Ban(user) }
pub struct ModerationView { channel, at_ms, action }
pub struct RedemptionView { channel, id: u128, at_ms, user, reward, title, cost }
pub enum ChatRow { Message, Moderation, Redemption }   // one row of the chat
pub struct PinnedChatView { message: ChatMessageView,
                            pinned_by_display_name, ends_at_ms: Option<i64> }
pub enum PredictionStatus { Active, Locked, ResolvePending, Resolved, CancelPending, Canceled }
pub struct PredictionOutcomeView { id, title, color: OutcomeColor, points: u64, users: u64,
                                   top_predictors: Vec<TopPredictor{display_name, points, won: Option<u64>}> }
pub struct PredictionView { id, title, status, outcomes, winning_outcome_id: Option<String>,
                            locks_at_ms: Option<i64>,
                            your_bet: Option<YourBet{outcome_id, points, won}> }
pub struct PollView { id, title, active: bool, choices: Vec<PollChoiceView{id,title,
                             votes_total}>,
                      total_votes }
pub enum ChatRoomStatus { Joining, Joined, Failed(String), SignedOut }
pub struct ChatRoomView { channel, status, room_state: RoomModes, pinned, prediction, poll }
pub struct ChatRoomSnapshot { view: ChatRoomView, recent: Vec<ChatRow> }
```

Updates (entity-level, coalescing keys in `bus.rs`): `ChatRow` keyed by
`(channel, ChatRowId)` so enrich/delete republishes replace in place;
`ChatPin(channel, Option<PinnedChatView>)`, `ChatPrediction(channel,
Option<PredictionView>)`, `ChatPoll(channel, Option<PollView>)`,
`ChatRoomState(channel, ChatRoomStatus + modes)` — all keyed by channel.
Everything is broadcast to every ready connection (the bus already
broadcasts composite frames to all; per-connection filtering is a later
optimization if fast chats ever make it matter — the wall is ≤9 rooms).

Requests: `ChatSetRooms(Vec<u64>)`, `ChatSend { channel, text,
reply_to: Option<MessageId> }`, `ChatPin { channel, message_id,
duration_secs: Option<u32> }`, `ChatUnpin { channel }`,
`ChatPinSetDuration { channel, duration_secs: Option<u32> }`,
`PredictionPlaceBet { channel, prediction_id, outcome_id, points }`,
`GetPicture { id }` →
`Response::Picture(Vec<u8>)` (see "Pictures" in riffle.md).

Snapshot gains `chat_rooms: Vec<ChatRoomSnapshot>`: recent = last 100 ring messages, so a reconnected UI resyncs
without replays. Append-only messages that raced the snapshot dedupe by id
in the UI.

## UI design

State in `crates/ui/src/riffle.rs` (`UiState`): one
`ChatRooms` (`chat_rooms.rs`), where each room has its rows apart from the rest
of its view and shares each row, so a new message copies and compares no other
one, plus the `Pictures` that everything drawn shares. Wall-local state stays on
`Wall` in `app/wall.rs`: `chat` has what the chat column shows and the unread
counts per channel; `room` has the draft, the reply, the open thread and the
hidden pin of the room that shows.

Rendering (Watch dock, `app/chat*.rs` + `css.rs` SHEET additions):

- **Messages**: `ScrollArea` (existing `.chat-messages` becomes one) with a
  keyed `for` over the room's messages. Row: optional timestamp, badge
  chips, colored sender name (the `color` tag → existing `ChatColor`
  `Twitch(u32)`; empty → dim grey), `:`, then segments. Mixed text/image
  flow is the main rendering probe (ZGUI inline flow vs flex-wrapping
  runs); the fallback is wrapping flex runs, accepting that a long text run
  wraps as one block. The list is `app/chat_list.rs`, see below. Deleted
  messages render a dimmed placeholder, never vanish silently.
  Highlights (own mention, reply-to-you, first-message) get a tinted row.
- **Scrolling** (`app/chat_list.rs`): the list follows its newest row until the
  reader scrolls up. Only the reader ends that: the wheel, or the list moving up
  while its size stays the same. Scroll anchoring is off while it follows,
  because with a full ring every new row drops the oldest one, and the
  anchoring then moves the list up exactly as a reader would. While the reader
  is away, anchoring keeps what they see in place. Each row is a box of whole
  device pixels around its measured content, 0 until it is measured in the same
  frame: layout rounds edges from their distance to the top of the list, so
  heights with fractions shift rows by a pixel whenever another one goes. The
  row is keyed by its id and its content by what it shows, so a changed message
  is built again without losing its place. The scrollbar's gutter is always
  there; ZGUI at 05c18f38 fails a debug assertion (`rigid/walk.rs`) when the
  width changes in the frame that builds the rows. `chat_list/tests.rs` runs it
  in a headless window.
- **Only what shows is built** (`Rows` in `app/chat_list.rs`): opening another
  chat used to build all 200 rows in one frame, which held the window, video
  included, for over 100 ms. Now the rows in view and eight beyond each edge
  exist; `Gap` stands in for the others, at their measured height or an
  estimate. It uses ZGUI's `measured_window` and not its `KeyedVirtualize`,
  which decides by itself when to follow the end and would end a scroll that
  has just begun. `Gap` is many small boxes because one tall one is not a whole
  number of device pixels, which brings the pixel of jitter back.
- **Composer**: the existing `Input` becomes controlled (draft signal);
  Enter sends, button mirrors it. A reply strip above the composer shows
  the reply target (sender + truncated body) with a clear button. Failure
  notices (`Update::ChatNotice`) render as a status line in the input row
  for a few seconds. `/me ` prefix sends an action; `/pin <text>` uses the
  send-and-pin path when available. A line
  above the box names the room modes (`RoomModes`), and the Chat button counts
  down while slow mode makes the account wait. Followers-only and
  subscribers-only are named only while they keep the account out
  (`OwnStanding`), and no mode is named to the streamer, moderators and VIPs.
  The join query says since when the account follows and whether it
  subscribes. A `follows` push changes that at once, and a
  `user-subscribe-events-v1` push sends the join query again, since it does not
  say what changed (`chat/standing.rs`). Followers-only with zero minutes is on, for any follower.
- **Completion and picker** (`app/emotes.rs`): typing `:` and a word, or `@`,
  opens a list over the box. Tab or Enter takes the marked entry, the arrows
  move, Escape closes it. The smiley button in the box opens the picker: a
  search and one virtual list, this channel's emotes first, then other
  channels', then global ones. It draws files that are already on disk.
- **Replies/threads**: right-click (or hover action) on a message →
  ContextMenu: Reply, View thread (when the message has replies or is a
  reply), Pin/Unpin (when allowed). Thread view is an overlay panel in the
  dock listing root + replies (ring-filtered by thread root id), live
  appending while open, composer replies into the thread.
- **User cards** (`app/user_card.rs`): a click on a name in the chat, or on one
  that a message mentions, opens a card over the messages. It says when the
  account was made, for how long they subscribed, and what they said there. The
  daemon reads the first two with Twitch's own `ViewerCardHeader`
  (`daemon/src/user_card.rs`), each time a card is opened. Signed out, Twitch
  refuses the `relationship` in it, which holds the subscription, and answers the
  rest, so an error in the answer does not count while there is an account.
  Follow dates are left out: Twitch gives them only to moderators. It
  has no moderation tools, whispers or ignoring, on purpose.
  Their messages are the search of the saved chat (`SearchChat`) by their id, in
  that channel. Somebody who was only mentioned has an id once Twitch answered.
- **Bar above the chat** (`highlights.rs`, `ChatHighlights`): the pin,
  prediction, poll, raid, hype train and shared chat share one bar and show one
  at a time. A chevron on each side goes through them, and a third hides all
  but the bar's one line, which `ui.json` remembers. What has just started comes to the front, except
  while a bet is being typed or a poll choice is picked.
- **Pin card**: "Pinned by X", sender +
  text (segments, clamped), expiry countdown, dismiss button (client-local,
  keyed by pin message id; a new pin un-hides), and for moderators the
  Unpin / Unpin-after menu. The pinned message also stays in the scrollback
  where it was sent.
- **Prediction/poll card**: title, countdown to
  lock, outcome rows (name, % bar from points, users/points counts, your
  pick marked), top predictors after lock, winner highlight + points won
  when resolved. Resolved/cancelled cards stay until dismissed or the next
  event. Bet placement: outcome click opens an inline
  amount field with quick amounts, validated against the channel points
  balance the daemon already tracks.
- **Poll card** (`app/poll.rs`): choosing a row marks it, and the button under
  the rows votes, because a vote can't be taken back. The button names the price
  of a vote after the free one. The account's own votes are marked on their row.
- **Pills**: unread count dot when messages land in a non-active channel.

Settings split by who acts on the preference: third-party emotes are the
daemon's to resolve, so `chatThirdPartyEmotes: bool = true` lives in the
daemon config (surfaced in the Settings panel like Record dir; off still
resolves Twitch ranges, it only drops the third-party segments).
`saveChat` is there too (`notes/chat-history.md`).
Timestamps are purely presentational and stay client-local:
`ClientSettings.chat.show_timestamps: bool = true` in `ui.json`, switched
in the same panel.

## Testing

- Pure unit tests with recorded fixtures: IRC lines (tags, replies,
  shared-chat source tags, `ACTION`, astral-plane emote ranges), Hermes
  pin/prediction/poll payloads, segment resolution priority and zero-width
  stacking, send-gate spacing, protocol round-trips, bus coalescing keys.
- Loop integration over the existing loopback `WsStream` test helper and
  servermock: join → `PRIVMSG` in → `ChatRow` update out; `ChatSend`
  → captured `PRIVMSG`; Hermes pin event → `ChatPin` update.
- UI state tests in `riffle.rs` style: message upsert/dedupe, deleted
  tombstone, pin replace/clear, snapshot ring reset, emote ensure-once.
- Live probes: real channel with replies, a reply
  thread, a moderator pin/unpin, a running prediction, each provider's
  emotes incl. a zero-width stack. Log lines are the evidence, as with the
  points work.

## Open questions

- Pin actions end-to-end: shapes recovered and auth/integrity gates pass
  under the TV identity, but bogus ids only earn generic service errors.
  Confirming pin/unpin/re-time needs a channel the user moderates (or
  their own).
- EventSub migration trigger: if Twitch deprecates IRC login for
  third-party clients, the message model swaps transport behind
  `chat/irc.rs`'s seam — the protocol and UI do not change.
