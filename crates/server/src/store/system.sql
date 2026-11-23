-- The server's system store. Tables are STRICT, every connection that writes enforces
-- foreign keys, and times are milliseconds since the Unix epoch. Any change here is a
-- new format in `store/mod.rs`: stores are not migrated.

-- Each filled from its Rust enum when the store is created and checked against it at
-- every open.
CREATE TABLE role (name TEXT PRIMARY KEY) STRICT, WITHOUT ROWID;
CREATE TABLE account_kind (name TEXT PRIMARY KEY) STRICT, WITHOUT ROWID;
CREATE TABLE peer_kind (name TEXT PRIMARY KEY) STRICT, WITHOUT ROWID;
CREATE TABLE peer_owner (name TEXT PRIMARY KEY) STRICT, WITHOUT ROWID;
CREATE TABLE peer_status (name TEXT PRIMARY KEY) STRICT, WITHOUT ROWID;
CREATE TABLE machine_target (name TEXT PRIMARY KEY) STRICT, WITHOUT ROWID;
CREATE TABLE os (name TEXT PRIMARY KEY) STRICT, WITHOUT ROWID;
CREATE TABLE arch (name TEXT PRIMARY KEY) STRICT, WITHOUT ROWID;
CREATE TABLE place (name TEXT PRIMARY KEY) STRICT, WITHOUT ROWID;

-- An id is never given twice, so nothing kept under one comes to mean a later account.
-- Its `kind` is fixed when it is made: a local account is signed in to with its password,
-- and an OIDC account through the identity it was made for alone. `nickname` is what the
-- account's OIDC provider last called its holder, and NULL when it called them nothing
-- or never signed them in.
CREATE TABLE account (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  name TEXT NOT NULL UNIQUE,
  role TEXT NOT NULL REFERENCES role (name),
  kind TEXT NOT NULL REFERENCES account_kind (name),
  created INTEGER NOT NULL,
  nickname TEXT,
  -- What a table that holds accounts of one kind alone refers to.
  UNIQUE (id, kind)
) STRICT;
CREATE INDEX account_role ON account (role);

-- The identity at an OIDC provider an OIDC account was made for, by the provider's issuer
-- and the subject it knows its holder by. One identity is one account's alone.
CREATE TABLE oidc_identity (
  account INTEGER PRIMARY KEY,
  kind TEXT NOT NULL DEFAULT 'oidc' CHECK (kind = 'oidc'),
  issuer TEXT NOT NULL,
  subject TEXT NOT NULL,
  UNIQUE (issuer, subject),
  FOREIGN KEY (account, kind) REFERENCES account (id, kind) ON DELETE CASCADE
) STRICT;

-- A local account's password, as its Argon2id hash in PHC text. A local account with no
-- row has none, and nobody signs in to it until it is given one.
CREATE TABLE password (
  account INTEGER PRIMARY KEY,
  kind TEXT NOT NULL DEFAULT 'local' CHECK (kind = 'local'),
  hash TEXT NOT NULL,
  FOREIGN KEY (account, kind) REFERENCES account (id, kind) ON DELETE CASCADE
) STRICT;

-- A sign-in, known by the SHA-256 of the token its holder presents. `used` trails its
-- real last use by up to the interval the server refreshes it at.
CREATE TABLE sign_in (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  account INTEGER NOT NULL REFERENCES account (id) ON DELETE CASCADE,
  token_hash BLOB NOT NULL UNIQUE CHECK (length(token_hash) = 32),
  created INTEGER NOT NULL,
  used INTEGER NOT NULL
) STRICT;
CREATE INDEX sign_in_account ON sign_in (account);
CREATE INDEX sign_in_used ON sign_in (used);

-- The token that enrols the system's machines, known by its SHA-256 as a sign-in's is.
-- With no row nothing enrols one, and a new token takes the row, so the one before it
-- enrols nothing more.
CREATE TABLE system_enrolment (
  singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
  token_hash BLOB NOT NULL UNIQUE CHECK (length(token_hash) = 32)
) STRICT;

-- The token that enrols an account's peers, its clients and its own machines, kept
-- likewise.
CREATE TABLE account_enrolment (
  account INTEGER PRIMARY KEY REFERENCES account (id) ON DELETE CASCADE,
  token_hash BLOB NOT NULL UNIQUE CHECK (length(token_hash) = 32)
) STRICT;

-- A peer the server enrolled: whoever holds the private key of `public_key`, as a
-- machine, the system's or `account`'s own, or as a client of the account it acts as. A
-- key is one peer of one kind and one owner until the peer is deleted: a revoked peer
-- keeps its row, so no token enrols its key again, and only a revoked one is deleted,
-- after which a token may enrol its key as a new peer. `os`, `arch` and `name` are the
-- peer's own words as it enrolled; whoever administers a machine may give it another
-- name, a `workspace` its calls as a target run in (none is its daemon user's home
-- directory) and whether it is a target at all (`target`), which a client has not.
CREATE TABLE peer (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  kind TEXT NOT NULL REFERENCES peer_kind (name),
  owner TEXT NOT NULL REFERENCES peer_owner (name),
  account INTEGER REFERENCES account (id) ON DELETE CASCADE,
  public_key BLOB NOT NULL UNIQUE CHECK (length(public_key) = 32),
  name TEXT NOT NULL,
  os TEXT NOT NULL REFERENCES os (name),
  arch TEXT NOT NULL REFERENCES arch (name),
  status TEXT NOT NULL REFERENCES peer_status (name),
  enrolled INTEGER NOT NULL,
  workspace TEXT CHECK (kind = 'machine' OR workspace IS NULL),
  target TEXT REFERENCES machine_target (name) CHECK ((kind = 'machine') = (target IS NOT NULL)),
  -- What a table that holds peers of one kind, or of one kind and one kind of owner,
  -- alone refers to.
  UNIQUE (id, kind),
  UNIQUE (id, kind, owner),
  CHECK ((owner = 'account') = (account IS NOT NULL)),
  CHECK (kind = 'machine' OR owner = 'account')
) STRICT;
CREATE INDEX peer_account ON peer (account);
-- No two enrolled machines of one owner have one name. A revoked machine's is free.
CREATE UNIQUE INDEX system_machine_name ON peer (name)
  WHERE owner = 'system' AND status = 'enrolled';
CREATE UNIQUE INDEX account_machine_name ON peer (account, name)
  WHERE kind = 'machine' AND owner = 'account' AND status = 'enrolled';

-- An account an admin granted one of the system's machines to, all of it.
CREATE TABLE machine_grant (
  machine INTEGER NOT NULL,
  kind TEXT NOT NULL DEFAULT 'machine' CHECK (kind = 'machine'),
  owner TEXT NOT NULL DEFAULT 'system' CHECK (owner = 'system'),
  account INTEGER NOT NULL REFERENCES account (id) ON DELETE CASCADE,
  PRIMARY KEY (machine, account),
  FOREIGN KEY (machine, kind, owner) REFERENCES peer (id, kind, owner) ON DELETE CASCADE
) STRICT, WITHOUT ROWID;
CREATE INDEX machine_grant_account ON machine_grant (account);

-- The versions a peer stated when the server last refused it for speaking others than
-- its own. The row goes when the peer next comes online, which takes the server's.
CREATE TABLE outdated (
  peer INTEGER PRIMARY KEY REFERENCES peer (id) ON DELETE CASCADE,
  link INTEGER NOT NULL,
  protocol INTEGER NOT NULL
) STRICT;

-- A session the server keeps for the account that opened it: the product that created
-- it, by its host name, and where its root works. Its journal and files are in
-- `users/<account>/sessions/<id>/`, which go with the account or the session.
CREATE TABLE session (
  id TEXT PRIMARY KEY CHECK (length(id) = 32),
  account INTEGER NOT NULL REFERENCES account (id) ON DELETE CASCADE,
  product TEXT NOT NULL,
  place TEXT NOT NULL REFERENCES place (name),
  created INTEGER NOT NULL,
  -- What a table that holds sessions of one place alone refers to.
  UNIQUE (id, place)
) STRICT;
CREATE INDEX session_account ON session (account);

-- The machine a session in the machine place is rooted on, by its id, which no other
-- machine ever takes, and the directory there it works in, as the machine resolved it. A
-- machine is deleted only once its sessions here are moved to `session_root_deleted`.
CREATE TABLE session_machine (
  session TEXT PRIMARY KEY,
  place TEXT NOT NULL DEFAULT 'machine' CHECK (place = 'machine'),
  machine INTEGER NOT NULL,
  kind TEXT NOT NULL DEFAULT 'machine' CHECK (kind = 'machine'),
  workspace TEXT NOT NULL,
  FOREIGN KEY (session, place) REFERENCES session (id, place) ON DELETE CASCADE,
  FOREIGN KEY (machine, kind) REFERENCES peer (id, kind)
) STRICT, WITHOUT ROWID;
CREATE INDEX session_machine_machine ON session_machine (machine, kind);

-- The client whose terminal roots an `own` session, and the directory that terminal
-- served, which a terminal of that client serving the same directory resumes it in. A
-- client is deleted only once its sessions here are moved likewise.
CREATE TABLE session_client (
  session TEXT PRIMARY KEY,
  place TEXT NOT NULL DEFAULT 'own' CHECK (place = 'own'),
  client INTEGER NOT NULL,
  kind TEXT NOT NULL DEFAULT 'client' CHECK (kind = 'client'),
  owner TEXT NOT NULL DEFAULT 'account' CHECK (owner = 'account'),
  workspace TEXT NOT NULL,
  FOREIGN KEY (session, place) REFERENCES session (id, place) ON DELETE CASCADE,
  FOREIGN KEY (client, kind, owner) REFERENCES peer (id, kind, owner)
) STRICT, WITHOUT ROWID;
CREATE INDEX session_client_root ON session_client (client, workspace);

-- A session in the machine place whose machine was deleted, or in the own place whose
-- client was: it is kept and read as it was, and never runs again.
CREATE TABLE session_root_deleted (
  session TEXT PRIMARY KEY,
  place TEXT NOT NULL CHECK (place IN ('machine', 'own')),
  FOREIGN KEY (session, place) REFERENCES session (id, place) ON DELETE CASCADE
) STRICT, WITHOUT ROWID;

-- An MCP server, by its name, that a session was opened with: a resumed session gets
-- these of the servers still configured, and no other.
CREATE TABLE session_mcp (
  session TEXT NOT NULL REFERENCES session (id) ON DELETE CASCADE,
  server TEXT NOT NULL,
  PRIMARY KEY (session, server)
) STRICT, WITHOUT ROWID;

-- A session being deleted: from its mark on it is neither listed nor opened, and its
-- record goes once its files have. A server that stopped first finishes it as it starts.
CREATE TABLE session_deleting (
  session TEXT PRIMARY KEY REFERENCES session (id) ON DELETE CASCADE
) STRICT, WITHOUT ROWID;

-- A layer: the system's, whose rows name no account, or an account's, laid over it and
-- deleted with it. Its configuration rows are the documents' entries, each as the text it
-- was written in, so that what is refused of it is placed by line and column within that
-- text.

-- A document of a layer: the shared configuration, which no product has, or a product's
-- settings.
CREATE TABLE document (
  id INTEGER PRIMARY KEY,
  account INTEGER REFERENCES account (id) ON DELETE CASCADE,
  product TEXT
) STRICT;
-- One of each per layer: no account's id is 0 and no product's name is empty. Only a
-- query that writes these expressions searches it, so lookups by `IS` and the account's
-- cascade search the plain index.
CREATE UNIQUE INDEX document_of ON document (ifnull(account, 0), ifnull(product, ''));
CREATE INDEX document_account ON document (account, product);

-- An entry of one of a document's sections of named entries, which a later layer
-- replaces whole. Its id keeps the place it was first written in.
CREATE TABLE named_entry (
  id INTEGER PRIMARY KEY,
  document INTEGER NOT NULL REFERENCES document (id) ON DELETE CASCADE,
  section TEXT NOT NULL,
  name TEXT NOT NULL,
  body TEXT NOT NULL,
  UNIQUE (document, section, name)
) STRICT;

-- A document's key whose value is not named entries, which a later layer replaces
-- whole.
CREATE TABLE value (
  id INTEGER PRIMARY KEY,
  document INTEGER NOT NULL REFERENCES document (id) ON DELETE CASCADE,
  key TEXT NOT NULL,
  body TEXT NOT NULL,
  UNIQUE (document, key)
) STRICT;

-- Present from the store's making until its first start, whose one write takes what a
-- deployment gives a new store, the first admin and the seed, and deletes the row.
CREATE TABLE first_start (
  pending INTEGER PRIMARY KEY CHECK (pending = 1)
) STRICT;
INSERT INTO first_start (pending) VALUES (1);

-- A layer's instruction text, the server's counterpart of a user's `AGENTS.md` on the
-- command line. With no row the layer has none.
CREATE TABLE instruction (
  id INTEGER PRIMARY KEY,
  account INTEGER REFERENCES account (id) ON DELETE CASCADE,
  body TEXT NOT NULL
) STRICT;
-- One per layer, as a document is.
CREATE UNIQUE INDEX instruction_of ON instruction (ifnull(account, 0));
CREATE INDEX instruction_account ON instruction (account);

-- The login a provider entry of a layer's shared configuration signs in with, as its
-- dialect writes it: a record only the dialect reads, which goes with the entry. A
-- provider's login is the layer's whose entry defines it, so an entry of the same name
-- in another layer never signs in with it.
CREATE TABLE provider_login (
  entry INTEGER PRIMARY KEY REFERENCES named_entry (id) ON DELETE CASCADE,
  body BLOB NOT NULL
) STRICT;
