# Channel points, watch streaks, and Drops

Status: points, watch streaks and bonus chests are implemented in
`crates/daemon/src/watchpoints.rs`, redeeming rewards and the Bits balance in
`crates/daemon/src/rewards.rs` (with cheers in `cheers.rs` and the account's look
in chat in `identity.rs`), and Drops progress and claiming in
`crates/daemon/src/drops.rs`. Farming Drops on channels nobody watches is design
only. The rules and constants are ported from measured behaviour.

## Goal

The daemon already pulls streams (UI attach or recording), but Twitch credits
channel points, watch streaks and Drop progress only to a client that reports
it. Earn all three without disturbing the pipeline: points and
streaks from the heartbeat alone, Drops from segment traffic the pipeline
either already produces (genuine watching) or a headers-only HEAD watcher
produces on its own (farming).

## Do we need segment fetches to get the claims?

Split by reward. The claim *mutations* never need segments; two of the three
*earning* paths do not either, and the third does:

| Reward | Earn progress needs segment requests? | Claim needs segments? |
|---|---|---|
| Passive `WATCH` points | **No.** One GQL `sendSpadeEvents` `minute-watched` per minute with `player: "site"` and input `{data, repository: "twilight", encoding: "GZIP_B64"}`. Subtractive runs earned with no player and no segments; segment HEADs alone never earn points. | n/a (automatic) |
| Watch streaks | **No.** The same `minute-watched`. Counts after 3–5 events (~4 min, with the first `WATCH +10`); the first broadcast of a streak counts but pays nothing. | n/a (automatic) |
| Bonus chest (`ClaimCommunityPoints`) | n/a | **No.** It is a GQL mutation. Its gate is integrity/client identity (see Auth), not playback. |
| Timed Drops | **Yes.** Since ~Oct 2026 Twitch credits Drop minutes only while the account actually pulls the stream. A `HEAD` per new segment on a **user-bound** playback token is enough; no body is downloaded. Telemetry-only left progress flat (3→3 min in 5 min); playlist polling + deduplicated segment HEADs moved it 3→7 in the same window. | **No**, but there is nothing to claim until progress exists. |

So: points and streaks ship with **zero segment traffic**. The HEAD watcher
below exists only for Drops, and even there it is belt-and-braces for points
(miners pair one HEAD with the heartbeat; the measured requirement is only
for Drops). The design still pairs a HEAD touch with farm-mode heartbeats
where it is free, because Twitch already moved the goalposts once (Oct 2026)
and the next move would most plausibly extend the playback-session
requirement from Drops to points. Genuine pipeline watching satisfies the
playback side with real segment GETs either way — provided the playback
token is user-bound (it is, when the TV access token is sent:
`variant.rs` sends `Authorization` on `PlaybackAccessToken`).

Never trust a `204` (Spade, `sendSpadeEvents`, rufio all accept events they
discard) or a `200` from a HEAD as proof of credit. Confirmation is always
authoritative: Hermes `points-earned` pushes, `BatchGetWatchStreaks`, and
`CurrentDrop`/Inventory for Drops.

## Credit model (the constants)

From the measurements:

- **Two credited channels at most.** Twitch credits watch events on two
  channels at once; a third silently earns nothing (all requests still 204).
  Segment requests alone use no slot and do not slow Drop progress. A
  genuinely watched channel (UI pipeline or recording) consumes a slot.
- **Slot gate:** ≥55 s between events on one channel; a channel holds its
  slot 60 s after its last event; reservations lapse after 150 s.
- **Points:** `+10` in 5-minute steps per credited channel.
- **Streak attempts:** rounds of 15 events, 30 min rest between rounds, max
  3 rounds per broadcast, 24 h retry reset. Confirm window 10 min after the
  last event; confirmation normally arrives as a `viewer-milestones` push,
  with the streak list re-read every 45 s (instead of the ordinary 5 min)
  only as a fallback, and only until 40 min after the last event: a channel
  that stays offline settles neither way. A new attempt starts from the streak
  Twitch already counts, since it settles when that number goes up. A resting
  or suspended channel is not due and gives its slot up. Ordering: the
  user's Watch streaks list (step 3 below), whatever the streaks are worth. One attempt is
  kept per channel; a new broadcast or a newer Twitch stamp restarts it.
- **HLS watcher:** media playlist poll every 10 s, HEADs the newest ≤6
  unseen segments, successful-only dedup capped at 256 per broadcast, poll
  budget 8 s / per-request 3 s, playback-token failures back off 60 s
  doubling to 10 min. Segment 401/403 or playlist 401/403/404/410 means the
  playback session is spent: re-resolve next poll. Segment 404 alone is
  edge roll-off and does not invalidate the session.

## Auth: TV credential only, via the UI login

Decision (2026-12-14, superseding the earlier web-first draft): the
traditional web session token is **not needed at all** — not for this
subsystem, and not as a fallback. Every login goes through the TV
device-flow path, initiated from the UI. One
credential to store and refresh, no Kasada anywhere, and every operation
below has now been exercised under the TV credential live. The web token
field remains in `auth.json` v2 only as legacy carry-over for installs that
already have one (see the migrated-schema paragraph); nothing new should
mint, prompt for, or depend on it.

- **Legacy web session token** (`auth.rs`'s `token` field, no refresh path): not
  required by anything in this note. It is loaded only for installs that already
  stored one, and the UI never prompts for one.
- **TV device-flow credential** (`login.rs`; stored in `auth.json`, schema v2, see
  below): the primary credential
  for Hermes `authenticate`, all points/streak GQL (`BatchGetWatchStreaks`,
  `RewardList`, `ChannelPointsContext`, `SendEvents`), `PlaybackAccessToken`
  minting, and the claim mutations, under the Nintendo Switch client id
  `ue6666qo983tsx6so1t0vnawi233wa`, which has no integrity gate (Android
  TV's `kd1unb4b3q4t58fwlpcbzcbnm76a8fp` is a passport-login client, not
  an OAuth device client — the device endpoint answers `invalid client`
  for it, probed live. No secret is needed for the Switch client either:
  polls carrying miner-style session headers (`Client-ID`, `X-Device-Id`,
  a browser UA) are accepted as the public-client device flow
  (`authorization_pending`, probed live 2026-12-14 — an early scopeless
  curl probe drew a transient `missing client secret` that does not
  reproduce):
  `ClaimCommunityPoints` and `ClaimDropRewards`. Probed live 2026-12-14: the
  TV token also authenticates Hermes (web client id in the socket URL) and
  subscribes to `viewer-milestones`/`community-points-user-v1`, its validate
  shows `expires_in: 0` with a refresh token issued, and its heartbeat credits
  points — so Hermes authenticates with the TV credential: refresh once on
  auth failure, and on continued failure fall back to public topics only
  until the user logs in again. Both tokens persist in `auth.json`. The daemon
  validates the stored access token at start and spends the refresh token only
  when Twitch rejects it. A check that gets no answer (autostart before the
  network is up) is repeated with backoff, and only Twitch naming the refresh
  token itself as invalid clears the stored login.
  This is the route the vendor
  Channel Points Miner v2 and the current miners converged on after Kasada
  made web-client claims require a browser-minted token (minting from Node
  returns a flagged `is_bad_bot` token Twitch rejects). No
  `Client-Integrity` token is minted, captured or needed anywhere in this
  subsystem. **Live-verified 2026-12-14**: bonus claims under the TV token
  (persisted mutation `46aaeebe…`, payload
  `{claim {id pointsEarnedTotal} currentPoints error}` — there is no
  `status` field) succeeded on caedrel and notdianalim, +50 each, no
  integrity token. A real Drop claim under the TV token is still the
  outstanding acceptance test (see Testing).
- **Device id:** one stable `X-Device-Id` per install, stored in daemon
  config (persistence below) and sent on every authed GQL request and every playback-token
  request of a farm session. (Today `variant.rs` generates a random device
  id per fetch; that is fine for anonymous playback but farm sessions must
  keep one per session, and the heartbeat must use the configured one.)

**One file, migrated schema.** The TV refresh token lives in `auth.json` —
there is no second credential file, and no web token is ever written there
again. `auth.rs` schema v1 (`{version, protection, token}`) became v2 by
adding `tvRefresh` and `tvAccess` (additive: v1 files parse as v2 with them
absent, next save rewrites at v2; the legacy `token` field is retained in the format
only so v1 files load, and new saves write it empty). Each value keeps its
own DPAPI wrapping (0600 fallback) under the file-wide `protection` flag,
so one unreadable blob loses only its own credential (if DPAPI refuses to wrap
one value, the save wraps none, because the flag covers them all), and saving the TV
token preserves whatever legacy web token an old file carried.

No TV credential, no account (`config.account` unset): every feature in this
note stays off and the daemon behaves exactly as today. That degradation
rule already exists in `auth.rs`; keep it.

## Hermes changes (`hermes.rs`)

1. New `Topic::CommunityPointsUser(user_id)` and
   `Topic::ViewerMilestones(user_id)` (`viewer-milestones.<user_id>`, OAuth),
   subscribed only when a TV credential and account user id are present.
2. `authenticate` on `welcome`, before subscribing the OAuth topics, and gate
   those subscribes on `authenticateResponse: ok`. Public topics keep
   today's immediate-subscribe behaviour. (Protocol reference:
   `../twitch-hermes-docs/docs/protocol.md`.)
3. `handle_notification` arms for the new topics:
   - Both nest their fields under `data` as far as is known from the topic
     (`data.balance.balance`, `data.point_gain.reason_code`, `data.claim.id`);
     no real frame has been captured here yet. The mock edge sends them flat,
     and the parser takes either.
   - `community-points-user-v1`: `points-earned` (`WATCH` = ledger + slot
     evidence; `WATCH_STREAK` = confirm the attempt immediately),
     `points-spent` (ledger), `claim-available` (enqueue a claim job;
     idempotent by claim id, persisted like the TS CLI's `claim_events`).
   - `viewer-milestones`: this is what updates the web client's streak list
     live (verified in the client bundle, `useViewerWatchStreaks`):
     `viewer-milestones-update` with `event_type: "achieved"`, `channel_id`,
     `watch_streak_value` — remove the channel from `NEEDS_PROGRESS`, or set
     its row to `{value: watch_streak_value, achievedAt: now, state: ACTIVE,
     isSuspended: false, expiresAt: null}` in `ALL`; and `streak-recovered`
     with the same value fields after a break. Subscribing here makes streak
     confirmation a push, so the 45 s confirm re-reads of the list are only a
     fallback for a dead socket, not the normal path.
   Skip `onsite-notifications` in v1: the streak list supersedes break
   notices, and the TS CLI's notice-regex path was the brittle part.

## GraphQL (`query.rs`)

Every GraphQL request goes through `query.rs`, Twitch's and 7TV's. A request is
an `Operation`: Twitch's own go by their hash (`Operation::new`), and ours carry
their text (`Operation::written`). Use Twitch's where one gives exactly what is
needed. Ours are `UsersByIds` and `UserByLogin` (one document, the same fields),
`SiphonChatJoin`, `SiphonChatArt`, and `SendEvents`, which has no hash. Each of
the first four saves requests.

`Auth` signs with the TV login: `Client-Id`, `Authorization: OAuth <token>`,
`X-Device-Id`, no `Client-Integrity` header anywhere. `read` runs one query,
`read_all` several in one request (Twitch takes an array of operations and
answers with an array), and `change` a mutation, which is never sent twice.
Signed out, `ask` sends the web client's ID.

Prefer a Hermes push to asking again. A read is for how things are at the start,
and after events were lost.

- `BatchGetWatchStreaks($filter)` — filters `ALL` and `NEEDS_PROGRESS`.
  `NEEDS_PROGRESS` can name a channel that just went offline; cross-check
  `ChannelDetail.live`/`stream_id` before farming it. `expiresAt` was empty
  on every streak in the reference account sample, due or not — do not build
  deadlines on it; due-ness is the filter.
- Spade telemetry — the client path, and the only one. GQL mutation
  `SendEvents($input: SendSpadeEventsInput!) { sendSpadeEvents(input: $input) { statusCode } }`
  (verified in the twilight bundle: operation `SendEvents`, field
  `sendSpadeEvents`, input type `SendSpadeEventsInput` — there is no
  operation named `SendSpadeEvents`, and no persisted hash, raw query text
  only) with `input {data, repository: "twilight", encoding: "GZIP_B64"}`.
  `data` is gzip→base64 of `[{event: "minute-watched", properties: {...}}]`
  in the bundle's shape (`client_time` numeric epoch seconds, the
  transmitter-merged fields), which needs a `flate2` dependency — accepted
  as a one-time cost for using the same path the actual client uses.
  Required credited fields include `player: "site"`, `user_id`,
  `channel_id`, `broadcast_id`, `channel`, `game`/`game_id`, `logged_in`.
  The direct `spade.twitch.tv/track` POST the vendor miner uses is legacy
  client residue (still in settings, never POSTed to by the current
  transmitter) and is not implemented.
- `PlaybackAccessToken` — lives in `variant.rs`.
  Farm sessions must check the token JSON actually carries a non-null
  `user_id`; an anonymous token earns no Drops and must not count as healthy.
- `ChannelPointsContext` for balance
  and `availableClaim` catch-up on `stream-up`/baseline.
- Drops (deferred, unscheduled): `CurrentDrop` for authoritative progress
  and `ClaimDropRewards` for claiming. Campaign discovery (`Inventory`)
  hashes live in the sibling `../twitch-gql-queries` catalog; verify each
  live before use rather than trusting the catalog blindly.

## Rewards and Bits (`rewards.rs`)

The balance at the bottom left of chat opens the channel's rewards. The list is
read when the panel opens (`Request::GetRewards`) and kept current by the
`custom-reward-*` and `automatic-reward-updated` messages on
`community-points-channel-v1`. The Bits balance is read once after login and
then follows `user-bits-updates-v1.<account>`. Bits are only shown: buying them
stays on Twitch's website.

A reward that takes only a message is written in the chat box itself: the
window shows a strip above the box (`ui/src/app/tray.rs`), and sending redeems.
Cheers, a gigantified emote and the message effects go through the same strip.
It is then a chat message like any other: see "Sending and replies" in `chat.md`.
The strip works out the price or what is wrong; the daemon checks it again.
On-screen celebrations are neither offered nor drawn.

Every operation is Twitch's own persisted query, sent under the TV credential.
Twitch's site only ships the query documents, so a hash is computed the way the
site does it: SHA-256 of graphql-js `print()` over the operation **with its
fragments** and with `__typename` added to every selection set. A hash with a
fragment left out answers `PersistedQueryNotFound`.

- `ChannelPointsContext`: rewards, unlockable emotes, balance. Lives in
  `watchpoints.rs`.
- `CommunityPointsRewardRedemptionContext`: whether the account is subscribed,
  and its Bits.
- `RewardCenter_BitsBalance`: Bits alone.
- `RedeemCustomReward`, `SendHighlightedChatMessage`, `SendSubsOnlyMessage`,
  `UnlockRandomSubscriberEmote`, `UnlockChosenSubscriberEmote`,
  `UnlockModifiedEmote`: the redemptions. They spend points, so they are never
  sent again after an unclear answer (`Replay::Never`).

Checked live on 2026-12-27, signed out: Twitch knows every one of these hashes
under the TV client ID. Not checked: a real redemption, and a real
`user-bits-updates-v1` message.

### Rewards in chat

A message sent with a reward names it in its IRC tags: `custom-reward-id`, or
`msg-id` `highlighted-message`, `skip-subs-mode-message`,
`gigantified-emote-message` or `animated-message` (with `animation-id`:
`simmer` is Emote Party). The tags carry no title or price. Those come from the
`reward-redeemed` push for a custom reward, in either order, and otherwise from
the channel's reward list, which is read once when it is first needed and only
while signed in. A push for a reward that took a message adds no row of its own.

### Cheers, badges and emotes

- `menu.rs`: how the rewards, cheermotes, badges and emotes of one channel are
  read (`ChannelRead`), kept, and sent again as their pictures land (`Menu`).
- `cheers.rs`: `BitsConfigContext_Global` and `BitsConfigContext_Channel` name
  the cheermotes and the channel's minimums, `ChatInput_SendCheer` sends. A
  typed `cheer100` is a cheer only while the strip says so; otherwise it is an
  ordinary message and costs nothing.
- `identity.rs`: `ChatSettings_Badges` and `ChatSettings_CurrentUser` read the
  account's look in one channel, and five mutations change its name color and
  badges. Everything is read again after a change.
- `follows.rs`: `FollowButton_User` reads whether the account follows a channel
  on Twitch, `FollowButton_FollowUser` and `FollowButton_UnfollowUser` change
  it. The button is on the bar under the video, for the focused stream, and is
  left out while Twitch has not said whether the account can follow. It changes
  at once, and changes back if Twitch refuses. One click
  is one request for one channel, never sent again: nothing follows by itself,
  and there is no request for several channels, on purpose. Unfollowing asks
  first, because the follow date is lost. A follow leaves Twitch's own
  notifications on, as its page does. Siphon's list of channels is separate and
  is not touched. Signed out, Twitch knows the hashes; whether it takes a follow
  from the TV login is not known.
- `own_emotes.rs`: `AvailableEmotesForChannelPaginated` lists the Twitch emotes
  the account can use in a channel, by id and name. The window asks for the
  pictures it is about to draw (`Request::GetEmotePictures`). A modified emote
  is only named as a `modifiers` code of the emote it changes; its id and name
  are `<id>_BW` and `<name>_BW`. The lists are read again, two seconds later,
  whenever points are spent (a redemption here, or a `points-spent` push for one
  on Twitch's site), because the push does not say what was bought. A `GRANT`
  on `user-emote-entitlements-v1.<account>` names the emotes, and is added to
  the lists at once; other actions are ignored.

Not checked against real Twitch: a cheer, a power-up, a follow or unfollow, and a change of color or
badge. The payloads follow Twitch's own page.

Known gap: the emote pickers also list emotes the account already has.

## The watchpoints module (new `crates/daemon/src/watchpoints.rs`)

Owned by the app loop like `Baseline` and the registry: state on `App`,
work as `spawn_job`s returning new `JobDone` variants, deadlines checked from
the loop tick. One 20 s cycle:

1. Maybe refresh the streak list (5 min ordinary, 45 s while an attempt
   awaits confirmation). Settle attempts only against a successful read —
   while reads fail, attempts keep counting locally (the user may have
   watched on another device) and never expire on a local timer. A
   `SUSPENDED` row settles its attempt dead: clear it and stop farming that
   channel until the list shows it `ACTIVE` again (recovery methods are
   deferred, see Risks). An answer with `errors` or no `data` is a failed read,
   whatever its status. Persist changes. A logout or a new login drops all of
   this state, and answers to jobs started before it.
2. Compute due streak channels (list-driven; local credit-age fallback only
   when the list read fails). Reserve their slots.
3. Pick the channels to send for: the live channels with a due streak, in the
   order of `Config.priorities.streaks`, then the live channels a window plays
   (recording is not watching), then the rest in the order of `points`. That is
   two channels, with one exception: while no streak is due, every channel a
   window plays is sent, as Twitch's own player reports each stream it plays. A
   due streak keeps it at two, so that no third channel takes the streak's
   place; it lasts a few minutes, and an attempt that does not count rests after
   15 events. With `watchpointsActive` off only the played channels are sent. A followed channel that a list lacks comes after the ones it has,
   in the order channels were added. A changed list starts a cycle at once.
4. Per credited channel: claim a slot and send the Spade heartbeat ≤1/min. No
   segment is requested for it. If the channel is streak-due, record the event
   on its attempt and persist.

A channel whose `rules.claimChests` is off keeps its bonus chests unclaimed,
until the user claims one from its row.

Segment-dispatch evidence: the scheduler already dispatches live segments
for pipeline channels; the watcher only needs "segments flowed for this
channel since the last heartbeat" from the registry/scheduler counters, not a
new polling path. Farm mode (no pipeline) is driven by the tick alone.

Persistence: daemon `config.json` via schema migration (new version;
attempts, claim ids and the stable device id alongside channels — daemon
state in the daemon's config file, not new wire `Channel` fields unless a
snapshot needs them). Writes are low-frequency (per event/round/claim) and
go through the existing async save pattern. No secrets live there: the TV
refresh token is in `auth.json` (v2, above; legacy web-token field aside).
There is no `points.json`.

## The HLS farm watcher (`hlsWatch` equivalent, inside `watchpoints.rs`) — deferred

Deferred with Drops (unscheduled): retained design for when Drops are picked
back up. No farm watcher is built: points and streaks need none, and
genuine pipeline watching already produces the segment traffic.

For credited channels with no pipeline:

- Resolve once per broadcast: `PlaybackAccessToken` (authed) → usher v2
  master with `variant.rs`'s full web-player parameter set
  (`supported_codecs`, `transcode_mode=cbr_v1`, `include_unavailable`, … —
  a bare `sig`/`token` URL can hide renditions) → lowest-bandwidth.
  Quality entitlement rides on the user-bound playback token and is
  preserved under the TV credential: tested 2026-12-14, a Turbo/Prime-class
  account's TV token returns the `1440p60` variant on recrent and caedrel
  where anonymous returns capped at `1080p60`, with identical lists
  otherwise. Do not "simplify" the usher URL or drop the auth header.
  *video* variant. `Variant` has no bandwidth field today; add one to the
  parse (or choose by kind/resolution) — do not take the last line, usher's
  order is not by quality.
- Every 10 s: GET the media playlist through the existing `http::Client`
  (it already has `head_with` and timeouts), parse segment URIs with a
  strict little parser beside `playlist.rs` (tag-paired URIs only, CDN host
  allowlist `*.ttvnw.net`/`*.jtvnw.net`/`*.twitch.tv`, signed URLs never
  logged), HEAD the newest ≤6 unseen segments. No spool, no arena, no
  downloader involvement.
- Budgets are checked *between* requests against an 8 s deadline so the
  single reactor thread is never stalled; per-request timeouts reuse the
  existing `http::timeout` helper. All of this runs as a job, never inline
  in the tick.
- Reset on broadcast change or `stream-down`; token backoff state lives in
  the session, exactly as measured (a suppressed poll must not re-arm the
  backoff — bug found and fixed in the TS port's tests).

## Drops: progress and claiming

`drops.rs` shows what the account has in progress and claims each drop as soon as
it is finished. `Config::claim_drops` (`claimDrops`, default on) turns that off;
the Claim button works either way. All of it runs under the TV credential.

- **Reads.** `Inventory` (campaigns of timed drops) and
  `ViewerRewardDropInventory` (the newer campaigns of reward groups, of which
  only started or claimable groups are listed). Every 15 minutes, 3 s after a
  push that finishes a drop, and 3 s after a claim, which is how long Twitch's
  own page waits. A failed read is tried again after a minute.
- **Pushes.** `user-drop-events.<user id>`: `drop-progress`
  (`data.drop_id`, `current_progress_min`, `required_progress_min`) and
  `drop-claim` (`data.drop_id`, `drop_instance_id`).
- **Claim.** `DropsPage_ClaimDropRewards` with `input.dropInstanceID`. While the
  inventory names no instance it is `<user id>#<campaign id>#<drop id>`, as
  Twitch's page builds it. The accepted statuses are also the page's.
- **Refused claims.** The reason stays on the row. Siphon tries again by itself
  after an hour, or at the next read once a missing game account is linked. The
  button tries at once.
- **Stale reads.** A drop claimed less than a minute ago is left out of a read
  that still lists it.
- **Hashes.** Twitch's scripts carry the query documents, not their hashes: a
  hash is the SHA-256 of the document printed by graphql-js with `__typename`
  added to every selection set below the top one. That reproduces the hashes in a
  real capture.

Not yet seen live: a push, a reward-group campaign, and a claim under the TV
credential.

## Farming Drops (deferred)

Unscheduled. The HLS farm watcher above with `CurrentDrop` progress reads for a
chosen channel or game would switch away when the channel goes offline or progress
stays flat while polls succeed: rotate the channel before the transport. Choosing
campaigns and priority rules is a product feature of its own; keep it out of the
watchpoints module.

## Config, settings, UI

`Config::watchpoints_active` (`watchpointsActive`, default on) is the active
earning/claim switch: off stops minute-watched heartbeats for channels nobody
watches, streak attempts and bonus claims (`ClaimCommunityPoints`). The streak
list and points balance are still read for display, and the channels a window
plays still send their minutes.

Login is the TV device flow (`login.rs`): the daemon gets the code and the address,
the UI shows them, and the refresh token ends up in `auth.json`. If that token stops
working, the UI says to log in again and every feature here stays off. There is no
web-token prompt anywhere.

## Testing

- Pure unit tests beside the module, mirroring the TS CLI's suites: slot
  gate timing, streak attempt transitions (rounds/rest/max, settle on count
  move, payout-less first count), playlist parsing (malformed/off-host
  rejection), HLS session behaviour against a fake transport (dedup, poll
  budget, token backoff timing).
- `servermock/`: extend the mock edge with the points GQL operations (the
  mock decodes `SendEvents` GZIP_B64 payloads with node's zlib and credits
  simulated events), a Hermes points topic pushing
  `points-earned`/`claim-available`, and usher/playlist/segment routes, so
  the offline dev loop (`--debug`, `SIPHON_HERMES_URL`) exercises the whole
  path without Twitch. Mock coverage gates the watchpoints state machine;
  live smoke remains the acceptance test for crediting itself.
- Live smoke checklist, in order, each against authoritative reads:
  1. SendEvents-only: `WATCH +10` push within ~5 min on one credited channel.
  2. Streak: `BatchGetWatchStreaks` count moves after 3–5 events on a due
     channel; a second channel credited concurrently; a third earns nothing.
  3. Bonus claim: `+50 CLAIM` under the TV credential, no integrity token.
  4. (Deferred with Drops) Drops A/B: `CurrentDrop` minutes flat with
     telemetry only, advancing with the HEAD watcher on; then a real claim
     lands in Inventory.
  5. Genuine watch: watch/record a channel in Siphon, confirm points accrue
     and no extra farm channel is credited beyond the two slots.

## Risks and open questions

- Twitch changes this server-side without notice (the Oct 2026 Drops change
  is the precedent). Every loop here therefore confirms against
  authoritative reads and treats transport success as a hint, never proof.
- `BatchGetWatchStreaks.expiresAt` semantics for an at-risk streak are
  unknown; due-ness from the filter is the only reliable signal today.
- The TV-credential claim path is live-verified (Auth, above).
- Streak recovery is deferred: a `SUSPENDED` streak settles dead in v1.
  Whatever Twitch allows to revive one is future attempt-lifecycle work.
- Multi-view genuine watching: if the UI pulls 3+ channels, only two can be
  credited — settled: due streaks first, then the Channel points order among
  the watched ones (watchpoints step 3). The
  slot gate owns the precedence so no lane double-sends.
- `Variant` needs a bandwidth field for lowest-variant selection (see
  above); `get_variants`' authed token path already exists for genuine
  watching.
- Account safety: this is the same grey area as every miner referenced
  above. Everything is gated on the user having logged in via the TV
  device flow at all, and bonus/Drops claims stay behind the TV credential
  only — never a minted-from-Rust Kasada token, and no web-token or
  manual-integrity fallback path to retain.
