-- A NULL provider names a delegation; a model always has a nonempty provider.
-- Reusing a choice changes its order, not the id other workspaces remember.
CREATE TABLE preference_choice (
  id INTEGER PRIMARY KEY,
  account INTEGER NOT NULL {account},
  provider TEXT,
  name TEXT NOT NULL,
  last_used INTEGER NOT NULL,
  UNIQUE (account, id),
  UNIQUE (account, last_used)
) STRICT;
CREATE UNIQUE INDEX preference_choice_of ON preference_choice (account, ifnull(provider, ''), name);

-- A standalone directory and the server's scratch place have no peer. Peer ids
-- start at one. The account owns each selection through its choice.
CREATE TABLE preference_selection (
  account INTEGER NOT NULL,
  peer INTEGER {peer},
  path TEXT NOT NULL,
  product TEXT NOT NULL,
  choice INTEGER NOT NULL,
  mode TEXT NOT NULL,
  FOREIGN KEY (account, choice) REFERENCES preference_choice (account, id) ON DELETE CASCADE
) STRICT;
CREATE UNIQUE INDEX preference_selection_of
  ON preference_selection (account, ifnull(peer, 0), path, product);
CREATE INDEX preference_selection_peer ON preference_selection (peer) WHERE peer IS NOT NULL;
CREATE INDEX preference_selection_choice ON preference_selection (account, choice);

CREATE TABLE preference_sidebar (
  account INTEGER PRIMARY KEY {account},
  shown INTEGER NOT NULL CHECK (shown IN (0, 1))
) STRICT;
