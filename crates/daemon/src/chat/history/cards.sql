-- The cards over a chat: predictions, polls, raids and hype trains.

-- A prediction or a poll, and what can be chosen in it.
CREATE TABLE ballot (
  id        INTEGER PRIMARY KEY,
  room      INTEGER NOT NULL,
  kind      INTEGER NOT NULL, -- 0 prediction, 1 poll
  uuid      BLOB    NOT NULL CHECK (length(uuid) = 16),
  several   INTEGER NOT NULL, -- whether one can vote for several choices
  vote_cost INTEGER,          -- in points, for each vote after the first
  title     TEXT    NOT NULL,
  UNIQUE (room, uuid)
) STRICT;
CREATE TABLE choice (
  id       INTEGER PRIMARY KEY,
  ballot   INTEGER NOT NULL REFERENCES ballot,
  position INTEGER NOT NULL,
  uuid     BLOB    NOT NULL CHECK (length(uuid) = 16),
  color    INTEGER, -- 0 blue, 1 pink, NULL for another
  title    TEXT    NOT NULL,
  UNIQUE (ballot, uuid)
) STRICT;

-- How it went. Each has a row for when it changed.
CREATE TABLE ballot_state (
  ballot INTEGER NOT NULL REFERENCES ballot,
  since  INTEGER NOT NULL,
  status INTEGER NOT NULL, -- see `cards.rs`
  ends   INTEGER,          -- when it takes no more, in milliseconds
  total  INTEGER NOT NULL, -- votes in a poll
  winner INTEGER REFERENCES choice,
  PRIMARY KEY (ballot, since)
) STRICT, WITHOUT ROWID;
CREATE TABLE choice_count (
  choice INTEGER NOT NULL REFERENCES choice,
  since  INTEGER NOT NULL,
  points INTEGER NOT NULL,
  votes  INTEGER NOT NULL, -- people in a prediction
  PRIMARY KEY (choice, since)
) STRICT, WITHOUT ROWID;
-- The leading bettors, all of them again when one changed.
CREATE TABLE choice_leader (
  choice   INTEGER NOT NULL REFERENCES choice,
  since    INTEGER NOT NULL,
  position INTEGER NOT NULL,
  points   INTEGER NOT NULL,
  won      INTEGER,
  name     TEXT    NOT NULL,
  PRIMARY KEY (choice, since, position)
) STRICT, WITHOUT ROWID;
-- What the account that was signed in bet, or how often it voted.
CREATE TABLE choice_stake (
  choice INTEGER NOT NULL REFERENCES choice,
  since  INTEGER NOT NULL,
  amount INTEGER, -- NULL when Twitch did not take it after all
  won    INTEGER, -- points
  result INTEGER, -- 0 won, 1 lost, 2 refunded
  PRIMARY KEY (choice, since)
) STRICT, WITHOUT ROWID;

-- When a room showed which.
CREATE TABLE ballot_shown (
  room   INTEGER NOT NULL,
  kind   INTEGER NOT NULL,
  since  INTEGER NOT NULL,
  until  INTEGER,
  ballot INTEGER NOT NULL REFERENCES ballot,
  PRIMARY KEY (room, kind, since)
) STRICT, WITHOUT ROWID;

-- A raid leaving a room, again whenever it changed.
CREATE TABLE raid (
  room    INTEGER NOT NULL,
  since   INTEGER NOT NULL,
  until   INTEGER,
  target  INTEGER NOT NULL,
  uuid    BLOB    NOT NULL CHECK (length(uuid) = 16),
  viewers INTEGER NOT NULL,
  goes    INTEGER NOT NULL, -- when it leaves, in milliseconds
  gone    INTEGER NOT NULL,
  name    TEXT    NOT NULL,
  login   TEXT, -- NULL when it is `name` in lower case
  PRIMARY KEY (room, since)
) STRICT, WITHOUT ROWID;

-- A hype train, again whenever it changed.
CREATE TABLE hype_train (
  room     INTEGER NOT NULL,
  since    INTEGER NOT NULL,
  until    INTEGER,
  level    INTEGER NOT NULL,
  progress INTEGER NOT NULL,
  goal     INTEGER NOT NULL,
  expires  INTEGER NOT NULL, -- in milliseconds
  golden   INTEGER NOT NULL,
  PRIMARY KEY (room, since)
) STRICT, WITHOUT ROWID;
