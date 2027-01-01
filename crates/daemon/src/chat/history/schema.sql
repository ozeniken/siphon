-- The saved chat. Only the daemon opens it. `notes/chat-history.md` explains it.
--
-- A *moment* is an INTEGER: milliseconds since the unix epoch, times 1024, plus
-- a count that tells apart what happened in the same millisecond. No two events
-- share one, and later events have higher ones, so moments order everything here
-- and stand in as the primary key of whatever happened at one. In SQL,
-- `datetime(moment / 1024000, 'unixepoch')`.
--
-- What changes over time is written when it changes: `since` is the moment it
-- began, `until` the one it ended, NULL while it lasts.
--
-- People and channels are Twitch's numeric ids. UUIDs and hashes are 16 bytes.

-- Pictures, once each, whoever uses them.
CREATE TABLE picture (
  id     INTEGER PRIMARY KEY,
  hash   BLOB    NOT NULL UNIQUE CHECK (length(hash) = 16), -- XXH3-128 of `bytes`
  bytes  BLOB    NOT NULL
) STRICT;

-- What names a picture: whose it is (`source`, see `code.rs`) and its id there,
-- or the XXH3-128 of `text` for one that has no id.
CREATE TABLE image (
  id      INTEGER PRIMARY KEY,
  source  INTEGER NOT NULL,
  key     BLOB    NOT NULL CHECK (length(key) = 16),
  picture INTEGER REFERENCES picture, -- NULL until something drew it
  text    TEXT,                       -- a URL, or an odd name of a Twitch emote
  UNIQUE (source, key),
  CHECK ((text IS NOT NULL) = (source IN (2, 99)))
) STRICT;

-- Where emotes and badges hold: one room, one chatter, or (both NULL) everywhere.
CREATE TABLE scope (
  id      INTEGER PRIMARY KEY,
  room    INTEGER UNIQUE,
  chatter INTEGER UNIQUE,
  CHECK (room IS NULL OR chatter IS NULL)
) STRICT;
INSERT INTO scope (id) VALUES (1);

CREATE TABLE emote (
  id         INTEGER PRIMARY KEY,
  image      INTEGER NOT NULL REFERENCES image,
  code       TEXT    NOT NULL,
  provider   INTEGER NOT NULL, -- 0 7TV, 1 BTTV, 2 FFZ
  animated   INTEGER NOT NULL,
  zero_width INTEGER NOT NULL,
  effects    INTEGER NOT NULL, -- FFZ's modifier flags
  UNIQUE (image, code, provider, animated, zero_width, effects)
) STRICT;
CREATE TABLE scope_emote (
  scope INTEGER NOT NULL REFERENCES scope,
  emote INTEGER NOT NULL REFERENCES emote,
  since INTEGER NOT NULL,
  until INTEGER,
  PRIMARY KEY (scope, emote, since)
) STRICT, WITHOUT ROWID;

-- A badge as messages name it, and as it is drawn somewhere.
CREATE TABLE badge (
  id      INTEGER PRIMARY KEY,
  name    TEXT NOT NULL,
  version TEXT NOT NULL,
  UNIQUE (name, version)
) STRICT;
CREATE TABLE badge_art (
  id    INTEGER PRIMARY KEY,
  badge INTEGER NOT NULL REFERENCES badge,
  image INTEGER NOT NULL REFERENCES image,
  title TEXT,
  UNIQUE (badge, image, title)
) STRICT;
CREATE TABLE scope_badge (
  scope INTEGER NOT NULL REFERENCES scope,
  art   INTEGER NOT NULL REFERENCES badge_art,
  since INTEGER NOT NULL,
  until INTEGER,
  PRIMARY KEY (scope, art, since)
) STRICT, WITHOUT ROWID;

-- One tier of a cheermote: what `prefix` draws from `bits` on.
CREATE TABLE cheermote (
  id     INTEGER PRIMARY KEY,
  image  INTEGER NOT NULL REFERENCES image,
  bits   INTEGER NOT NULL,
  prefix TEXT    NOT NULL,
  UNIQUE (image, bits, prefix)
) STRICT;
CREATE TABLE scope_cheermote (
  scope     INTEGER NOT NULL REFERENCES scope,
  cheermote INTEGER NOT NULL REFERENCES cheermote,
  since     INTEGER NOT NULL,
  until     INTEGER,
  PRIMARY KEY (scope, cheermote, since)
) STRICT, WITHOUT ROWID;

-- How a chatter looks in one room: name, color and badges. A message names one
-- of these, and a new one is only written when something about it changed.
CREATE TABLE look (
  id      INTEGER PRIMARY KEY,
  room    INTEGER NOT NULL,
  chatter INTEGER, -- NULL when Twitch did not say
  color   INTEGER, -- 0xRRGGBB
  name    TEXT NOT NULL,
  login   TEXT     -- NULL when it is `name` in lower case
) STRICT;
CREATE INDEX look_of ON look (chatter, room);
CREATE TABLE look_badge (
  look     INTEGER NOT NULL REFERENCES look,
  position INTEGER NOT NULL,
  badge    INTEGER NOT NULL REFERENCES badge,
  PRIMARY KEY (look, position)
) STRICT, WITHOUT ROWID;

-- 7TV's name paints and badges, and who wore which when.
CREATE TABLE paint (
  id       INTEGER PRIMARY KEY,
  image    INTEGER REFERENCES image,
  gradient TEXT, -- CSS
  shadow   TEXT  -- CSS
) STRICT;
CREATE TABLE paint_badge (
  id    INTEGER PRIMARY KEY,
  image INTEGER REFERENCES image,
  title TEXT
) STRICT;
CREATE TABLE cosmetic (
  chatter INTEGER NOT NULL,
  since   INTEGER NOT NULL,
  paint   INTEGER REFERENCES paint,
  badge   INTEGER REFERENCES paint_badge,
  PRIMARY KEY (chatter, since)
) STRICT, WITHOUT ROWID;

-- When a room was open. Nothing is known of the time between.
CREATE TABLE visit (
  room   INTEGER NOT NULL,
  opened INTEGER NOT NULL,
  closed INTEGER,
  PRIMARY KEY (room, opened)
) STRICT, WITHOUT ROWID;

-- The room itself, whenever it changed during a visit.
CREATE TABLE room_state (
  room        INTEGER NOT NULL,
  since       INTEGER NOT NULL,
  joined      INTEGER NOT NULL, -- 0 while messages were being missed
  slow        INTEGER,          -- seconds
  followers   INTEGER,          -- minutes, 0 for any follower
  emote_only  INTEGER NOT NULL,
  subs_only   INTEGER NOT NULL,
  unique_only INTEGER NOT NULL,
  points_icon INTEGER REFERENCES image,
  PRIMARY KEY (room, since)
) STRICT, WITHOUT ROWID;

-- The channels a room shared its chat with.
CREATE TABLE shared_chat (
  room     INTEGER NOT NULL,
  since    INTEGER NOT NULL,
  position INTEGER NOT NULL,
  partner  INTEGER NOT NULL,
  until    INTEGER,
  PRIMARY KEY (room, since, position)
) STRICT, WITHOUT ROWID;
-- What those channels are called.
CREATE TABLE channel (
  id      INTEGER NOT NULL,
  since   INTEGER NOT NULL,
  picture INTEGER REFERENCES image,
  name    TEXT NOT NULL,
  PRIMARY KEY (id, since)
) STRICT, WITHOUT ROWID;

-- One message. `id` is the moment it came.
CREATE TABLE message (
  id     INTEGER PRIMARY KEY,
  room   INTEGER NOT NULL,
  uuid   BLOB    NOT NULL CHECK (length(uuid) = 16),
  lag    INTEGER NOT NULL, -- milliseconds it was sent before that moment
  look   INTEGER REFERENCES look, -- NULL for a line nobody wrote
  flags  INTEGER NOT NULL, -- see `code.rs`
  kind   INTEGER NOT NULL, -- see `code.rs`
  detail INTEGER,          -- what `kind` says it is
  bits   INTEGER,
  source INTEGER,          -- the other channel of a shared chat it came from
  text   TEXT    NOT NULL
) STRICT;
CREATE INDEX message_of ON message (room);
-- Twitch's own emotes in it, as byte ranges of `text`.
CREATE TABLE message_emote (
  message INTEGER NOT NULL REFERENCES message,
  start   INTEGER NOT NULL,
  length  INTEGER NOT NULL,
  image   INTEGER NOT NULL REFERENCES image,
  PRIMARY KEY (message, start)
) STRICT, WITHOUT ROWID;
-- What Twitch says about it, for a sub, a raid or a gift.
CREATE TABLE message_notice (
  message   INTEGER PRIMARY KEY REFERENCES message,
  words     TEXT NOT NULL,
  recipient INTEGER, -- who got the gift, NULL when Twitch did not say
  name      TEXT     -- what they were called then
) STRICT;
CREATE TABLE message_reward (
  message INTEGER PRIMARY KEY REFERENCES message,
  reward  INTEGER NOT NULL REFERENCES reward
) STRICT;
-- What it answers: a message in here, or what Twitch quoted of one that is not.
CREATE TABLE message_reply (
  message INTEGER PRIMARY KEY REFERENCES message,
  parent  INTEGER REFERENCES message,
  quote   INTEGER REFERENCES quote,
  thread  BLOB CHECK (length(thread) = 16), -- the uuid of its first message
  CHECK ((parent IS NULL) <> (quote IS NULL))
) STRICT;
CREATE TABLE quote (
  id      INTEGER PRIMARY KEY,
  uuid    BLOB NOT NULL CHECK (length(uuid) = 16),
  chatter INTEGER,
  name    TEXT NOT NULL,
  text    TEXT NOT NULL
) STRICT;
-- When a moderator took it down. A timeout or a cleared chat takes down what was
-- on screen, which `moderation` already says.
CREATE TABLE message_deletion (
  message INTEGER PRIMARY KEY REFERENCES message,
  at      INTEGER NOT NULL
) STRICT;
-- What became of a message sent from here.
CREATE TABLE message_delivery (
  message  INTEGER NOT NULL REFERENCES message,
  since    INTEGER NOT NULL,
  delivery INTEGER NOT NULL, -- 0 sent, 1 held, 2 refused, 3 unconfirmed
  PRIMARY KEY (message, since)
) STRICT, WITHOUT ROWID;
-- A message from an earlier visit that Twitch's history brought back.
CREATE TABLE recall (
  id      INTEGER PRIMARY KEY,
  room    INTEGER NOT NULL,
  message INTEGER NOT NULL REFERENCES message
) STRICT;
CREATE INDEX recall_of ON recall (room);

-- A timeout, a ban (no `seconds`) or a cleared chat (no `chatter` either).
CREATE TABLE moderation (
  id      INTEGER PRIMARY KEY,
  room    INTEGER NOT NULL,
  lag     INTEGER NOT NULL,
  chatter INTEGER,
  seconds INTEGER,
  name    TEXT,
  CHECK ((chatter IS NULL) = (name IS NULL)),
  CHECK (seconds IS NULL OR chatter IS NOT NULL)
) STRICT;
CREATE INDEX moderation_of ON moderation (room);

-- A reward of a room: one the streamer made, or one every channel has.
CREATE TABLE reward (
  id        INTEGER PRIMARY KEY,
  room      INTEGER NOT NULL,
  uuid      BLOB CHECK (length(uuid) = 16),
  automatic INTEGER,
  UNIQUE (room, uuid),
  UNIQUE (room, automatic),
  CHECK ((uuid IS NULL) <> (automatic IS NULL))
) STRICT;
CREATE TABLE reward_label (
  reward INTEGER NOT NULL REFERENCES reward,
  since  INTEGER NOT NULL,
  cost   INTEGER,
  title  TEXT,
  PRIMARY KEY (reward, since)
) STRICT, WITHOUT ROWID;
-- One redeemed without a message.
CREATE TABLE redemption (
  id     INTEGER PRIMARY KEY,
  room   INTEGER NOT NULL,
  uuid   BLOB    NOT NULL CHECK (length(uuid) = 16),
  lag    INTEGER NOT NULL,
  look   INTEGER NOT NULL REFERENCES look,
  reward INTEGER NOT NULL REFERENCES reward -- its label then says what it cost
) STRICT;
CREATE INDEX redemption_of ON redemption (room);

-- The message pinned over a room.
CREATE TABLE pin (
  id      INTEGER PRIMARY KEY,
  room    INTEGER NOT NULL,
  until   INTEGER,
  message INTEGER NOT NULL REFERENCES message,
  uuid    BLOB    NOT NULL CHECK (length(uuid) = 16),
  ends    INTEGER, -- when it was due to end, in milliseconds
  pinner  INTEGER, -- who pinned it, NULL when Twitch did not say
  name    TEXT NOT NULL -- what they were called then
) STRICT;
CREATE INDEX pin_of ON pin (room);
