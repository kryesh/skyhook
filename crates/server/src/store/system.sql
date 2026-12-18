-- The server's system store. Tables are STRICT, every connection that writes enforces
-- foreign keys, and times are milliseconds since the Unix epoch. Any change here is a
-- new format in `store/mod.rs`. Supported earlier formats are upgraded at startup.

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
CREATE TABLE title_source (name TEXT PRIMARY KEY) STRICT, WITHOUT ROWID;
CREATE TABLE root_turn (name TEXT PRIMARY KEY) STRICT, WITHOUT ROWID;
CREATE TABLE turn_failure (name TEXT PRIMARY KEY) STRICT, WITHOUT ROWID;
CREATE TABLE failure_kind (name TEXT PRIMARY KEY) STRICT, WITHOUT ROWID;
CREATE TABLE provider_error_kind (name TEXT PRIMARY KEY) STRICT, WITHOUT ROWID;
-- Ranked as the enum orders them, which a session's `state` holds, so an index sorts by it.
CREATE TABLE state_group (name TEXT PRIMARY KEY, rank INTEGER NOT NULL UNIQUE) STRICT, WITHOUT ROWID;

-- An id is never given twice, so nothing kept under one comes to mean a later account.
-- Its `kind` is fixed when it is made: a local account is signed in to with its password,
-- and an OIDC account through the identity it was made for alone. `nickname` is what the
-- account's OIDC provider last called its holder, and NULL when it called them nothing
-- or never signed them in. `enrolment_token` enrols the account's peers, its clients and
-- its own machines, from the account's creation until a new one takes its place; it is
-- kept so that its holder can read it again, and found by its SHA-256, as a sign-in's is.
CREATE TABLE account (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  name TEXT NOT NULL UNIQUE,
  role TEXT NOT NULL REFERENCES role (name),
  kind TEXT NOT NULL REFERENCES account_kind (name),
  created INTEGER NOT NULL,
  nickname TEXT,
  enrolment_token BLOB NOT NULL CHECK (length(enrolment_token) = 32),
  enrolment_token_hash BLOB NOT NULL UNIQUE CHECK (length(enrolment_token_hash) = 32),
  -- What a table that holds accounts of one kind alone refers to.
  UNIQUE (id, kind)
) STRICT;
CREATE INDEX account_role ON account (role);

-- The account row is gone, so this mark cannot reference it. It survives until the
-- server has removed the account's directory, including its sessions and skills.
CREATE TABLE account_deleting (
  account INTEGER PRIMARY KEY
) STRICT;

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

-- The token that enrols the system's machines, kept as an account's is. The store is
-- made with its row, and a new token takes the row, so the one before it enrols nothing
-- more.
CREATE TABLE system_enrolment (
  singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
  token BLOB NOT NULL CHECK (length(token) = 32),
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
-- `recorded` orders sessions created in the same millisecond for workspace pages.
--
-- With it, its list row as the session last told it: what its journal says once it is
-- closed. `first_prompt` is the first text its root was sent, as the session tells it,
-- which a search finds it by. `state` is the row's group, by its rank,
-- as `StateGroup::of` reads it from the turn and what the session asks. `root_name` and
-- `root_path` are where it stands in a list sorted by place, as `PlaceOrder::of` reads
-- where its row says its root works: written in the turn that keeps it, and in each that
-- changes what its row says there. `open` is whether it is open here as it last told,
-- NULL for a provisional row: before its first report or when its journal could not be
-- read at startup. A provisional row shows as free but still needs settling.
CREATE TABLE session (
  recorded INTEGER PRIMARY KEY,
  id TEXT NOT NULL UNIQUE CHECK (length(id) = 32),
  account INTEGER NOT NULL REFERENCES account (id) ON DELETE CASCADE,
  product TEXT NOT NULL,
  place TEXT NOT NULL REFERENCES place (name),
  created INTEGER NOT NULL,
  title TEXT,
  title_source TEXT REFERENCES title_source (name),
  -- Fold ASCII case, then compare all bytes: NOCASE stops at an embedded NUL.
  title_order TEXT GENERATED ALWAYS AS (lower(ifnull(title, ''))) VIRTUAL,
  root_name TEXT,
  root_path TEXT,
  first_prompt TEXT,
  last_activity INTEGER NOT NULL,
  entries INTEGER NOT NULL CHECK (entries >= 0),
  mode TEXT,
  turn TEXT NOT NULL REFERENCES root_turn (name),
  working_since INTEGER CHECK ((turn = 'working') = (working_since IS NOT NULL)),
  approvals INTEGER NOT NULL CHECK (approvals >= 0),
  questions INTEGER NOT NULL CHECK (questions >= 0),
  reply TEXT,
  state INTEGER NOT NULL REFERENCES state_group (rank),
  open INTEGER CHECK (open IN (0, 1)),
  CHECK ((title IS NULL) = (title_source IS NULL)),
  -- What a table that holds sessions of one place, or of one turn, alone refers to.
  UNIQUE (id, place),
  UNIQUE (id, turn),
  -- What a table that holds an account's sessions refers to.
  UNIQUE (id, account)
) STRICT;
-- One per order a list is sorted in, each within one account and each again within one
-- state, as a list filtered by state reads it; rows alike sort by last activity, then id.
CREATE INDEX session_by_last ON session (account, last_activity, id);
CREATE INDEX session_by_title ON session (account, title_order, last_activity, id);
CREATE INDEX session_by_product ON session (account, product, last_activity, id);
CREATE INDEX session_by_place ON session (account, root_name, root_path, last_activity, id);
-- Holding the product too, it counts each state's sessions of a list, whatever chats it
-- holds, from itself alone.
CREATE INDEX session_by_state ON session (account, state, last_activity, id, product);
CREATE INDEX session_by_state_title ON session (account, state, title_order, last_activity, id);
CREATE INDEX session_by_state_product ON session (account, state, product, last_activity, id);
CREATE INDEX session_by_state_place ON session (account, state, root_name, root_path, last_activity, id);
-- The sessions in the server's own place, which a list counts.
CREATE INDEX session_by_kind ON session (account, place);
-- The few open or provisional, which a start settles.
CREATE INDEX session_unsettled ON session (id) WHERE open IS NOT 0;

-- Why the turn of a session whose root's turn stopped stopped: interrupted, cancelled,
-- or failed with a failure of `failure`'s kind.
CREATE TABLE session_stopped (
  session TEXT PRIMARY KEY,
  turn TEXT NOT NULL DEFAULT 'stopped' CHECK (turn = 'stopped'),
  stop TEXT NOT NULL REFERENCES turn_failure (name),
  failure TEXT REFERENCES failure_kind (name) CHECK ((stop = 'failed') = (failure IS NOT NULL)),
  provider TEXT REFERENCES provider_error_kind (name)
    CHECK ((failure IS 'provider') = (provider IS NOT NULL)),
  detail TEXT
    CHECK (coalesce(failure IN ('refused', 'provider', 'other'), 0) = (detail IS NOT NULL)),
  FOREIGN KEY (session, turn) REFERENCES session (id, turn) ON DELETE CASCADE
) STRICT, WITHOUT ROWID;

-- The machine a session in the machine place is rooted on, by its id, which no other
-- machine ever takes, and the directory there it works in, as the machine resolved it. A
-- machine is deleted only once its sessions here are moved to `session_root_deleted`.
-- With it, the session's account, held to the session's own, so the workspaces one
-- account worked in on a machine are read from that account's sessions there alone.
CREATE TABLE session_machine (
  session TEXT PRIMARY KEY,
  place TEXT NOT NULL DEFAULT 'machine' CHECK (place = 'machine'),
  account INTEGER NOT NULL,
  machine INTEGER NOT NULL,
  kind TEXT NOT NULL DEFAULT 'machine' CHECK (kind = 'machine'),
  workspace TEXT NOT NULL,
  FOREIGN KEY (session, place) REFERENCES session (id, place) ON DELETE CASCADE,
  FOREIGN KEY (session, account) REFERENCES session (id, account) ON DELETE CASCADE,
  FOREIGN KEY (machine, kind) REFERENCES peer (id, kind)
) STRICT, WITHOUT ROWID;
CREATE INDEX session_machine_machine ON session_machine (machine, kind);
CREATE INDEX session_machine_account ON session_machine (account, machine, workspace);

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

-- A session being deleted: from its mark on it is neither listed nor opened, and its
-- record goes once its files have. A server that stopped first finishes it as it starts.
CREATE TABLE session_deleting (
  session TEXT PRIMARY KEY REFERENCES session (id) ON DELETE CASCADE
) STRICT, WITHOUT ROWID;

-- A layer: the system's, whose rows name no account, or an account's, laid over it and
-- deleted with it. Its configuration rows are the documents' entries and values, each as
-- YAML text.

-- A document of a layer: the shared configuration, which no product has, or a product's
-- settings. `revision` counts the writes of its rows: each takes the next, and a put or a
-- rename gives it to the row it writes, so no revision of a row is one another state of it
-- had, a row deleted and written again or renamed among them. It is never of what a row
-- holds, which may be a secret.
CREATE TABLE document (
  id INTEGER PRIMARY KEY,
  account INTEGER REFERENCES account (id) ON DELETE CASCADE,
  product TEXT,
  revision INTEGER NOT NULL
) STRICT;
-- One of each per layer: no account's id is 0 and no product's name is empty. Only a
-- query that writes these expressions searches it, so lookups by `IS` and the account's
-- cascade search the plain index.
CREATE UNIQUE INDEX document_of ON document (ifnull(account, 0), ifnull(product, ''));
CREATE INDEX document_account ON document (account, product);

-- An entry of one of a document's sections of named entries, which a later layer
-- replaces whole: of its top level, or of the rows it holds for the machine `machine`
-- identifies, independent of the name it has now. The entry's id keeps
-- the place it was first written in, and what is kept of the entry by it, a provider's
-- login, through a rename.
CREATE TABLE named_entry (
  id INTEGER PRIMARY KEY,
  document INTEGER NOT NULL REFERENCES document (id) ON DELETE CASCADE,
  machine INTEGER REFERENCES peer (id) ON DELETE CASCADE,
  section TEXT NOT NULL,
  name TEXT NOT NULL,
  body TEXT NOT NULL,
  revision INTEGER NOT NULL
) STRICT;
-- One of each per document and machine: no machine has id 0. A lookup by section
-- and name searches its prefix.
CREATE UNIQUE INDEX named_entry_of ON named_entry (document, section, name, ifnull(machine, 0));

-- Who may use a central MCP server of the system's: an entry of the system layer's shared
-- configuration, of its top-level `mcp`, which only that is granted. An account's sessions
-- are offered it while the account is an admin, has a row here, or the entry has its row in
-- `mcp_grant_every`; an entry with neither is offered to admins alone. An entry is made with
-- its row in `mcp_grant_every`, which an admin may then take away. The rows go with the
-- entry or the account, and stay with the entry by its id through a change of its body
-- and a rename.
CREATE TABLE mcp_grant (
  entry INTEGER NOT NULL REFERENCES named_entry (id) ON DELETE CASCADE,
  account INTEGER NOT NULL REFERENCES account (id) ON DELETE CASCADE,
  PRIMARY KEY (entry, account)
) STRICT, WITHOUT ROWID;
CREATE INDEX mcp_grant_account ON mcp_grant (account);

CREATE TABLE mcp_grant_every (
  entry INTEGER PRIMARY KEY REFERENCES named_entry (id) ON DELETE CASCADE
) STRICT;
-- However the entry is written, by a change or the seed. An upsert that keeps an entry's
-- row updates it, which inserts nothing, so a change of an entry keeps its grants.
CREATE TRIGGER mcp_grant_every_made AFTER INSERT ON named_entry
  WHEN NEW.section = 'mcp' AND NEW.machine IS NULL
    AND (SELECT account IS NULL AND product IS NULL FROM document WHERE id = NEW.document)
BEGIN
  INSERT INTO mcp_grant_every (entry) VALUES (NEW.id);
END;

-- A document's key whose value is not named entries, which a later layer replaces
-- whole: of its top level, or of a machine's rows as `named_entry`'s are.
CREATE TABLE value (
  id INTEGER PRIMARY KEY,
  document INTEGER NOT NULL REFERENCES document (id) ON DELETE CASCADE,
  machine INTEGER REFERENCES peer (id) ON DELETE CASCADE,
  key TEXT NOT NULL,
  body TEXT NOT NULL,
  revision INTEGER NOT NULL
) STRICT;
CREATE UNIQUE INDEX value_of ON value (document, key, ifnull(machine, 0));

CREATE INDEX named_entry_machine ON named_entry (machine, document) WHERE machine IS NOT NULL;
CREATE INDEX value_machine ON value (machine, document) WHERE machine IS NOT NULL;

-- Names address rows only while the layer may use the registered machine. Withdrawing
-- a grant suspends the account's rows; granting the same machine restores them.
-- Include the document in each branch so layer reads use the document indexes.
CREATE VIEW document_row AS
SELECT d.account, d.product, e.id, e.machine, e.section, e.name, e.body, e.revision
FROM named_entry e JOIN document d ON d.id = e.document
UNION ALL
SELECT d.account, d.product, v.id, v.machine, NULL, v.key, v.body, v.revision
FROM value v JOIN document d ON d.id = v.document;

CREATE VIEW configuration_row AS
SELECT r.*, p.name AS machine_name
FROM document_row r LEFT JOIN peer p ON p.id = r.machine
WHERE r.machine IS NULL OR (p.status = 'enrolled' AND (
  p.account IS r.account OR EXISTS (
    SELECT 1 FROM machine_grant g WHERE g.machine = r.machine AND g.account = r.account
  )
));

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
