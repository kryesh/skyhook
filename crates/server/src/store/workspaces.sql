-- An account's saved directories, independent of any sessions there. A replacement
-- peer with the same name or key must not inherit the old one's directories.
CREATE TABLE workspace (
  account INTEGER NOT NULL REFERENCES account (id) ON DELETE CASCADE,
  peer INTEGER NOT NULL REFERENCES peer (id) ON DELETE CASCADE,
  path TEXT NOT NULL,
  title TEXT,
  PRIMARY KEY (account, peer, path)
) STRICT, WITHOUT ROWID;
CREATE INDEX workspace_peer ON workspace (peer);
