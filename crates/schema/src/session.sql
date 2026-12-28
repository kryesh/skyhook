-- Skyhook session database. The identity below sets the shared format of the journal
-- and all products' tables. Tables are STRICT;
-- subtype rows reference entry(seq), whose kind the decoder requires them to match.
-- The ledger is append-only because its writer offers no update or delete: only the
-- current-state rows the folds write change. u64 values saturate to i64::MAX.
--
-- Skyhook-typed data is normalized. The only JSON text columns hold shapes a model, a
-- tool's own schema or a provider defines: tool_call.arguments, tool_result.result,
-- job.arguments, tool_definition.input_schema, model_context.response_schema,
-- reasoning_replay.payload, job_output.result, user_part_job_event.view and
-- compaction_handover.view. Job output schemas are JSON blobs, stored once per distinct
-- schema.

PRAGMA application_id = 0x53484A52; -- SHJR
PRAGMA user_version = 5;

-- ───────────────────────── Ledger, session, agents ─────────────────────────

-- Stable identity for admission before any product-specific reads.
CREATE TABLE session (
  singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
  public_id BLOB NOT NULL CHECK (length(public_id) = 16),
  host TEXT NOT NULL,
  extension TEXT -- stable table family, NULL for the journal alone
) STRICT;

-- Dictionaries hold stable wire names. Built-ins are seeded; host capability names
-- are recorded as grants and mode editions use them.
CREATE TABLE capability (name TEXT PRIMARY KEY) STRICT, WITHOUT ROWID;

-- What no agent of the session is granted, chosen as it was created.
CREATE TABLE session_blocked (
  capability TEXT PRIMARY KEY REFERENCES capability(name)
) STRICT, WITHOUT ROWID;

-- 'root' has no revision rows.
CREATE TABLE target (
  id INTEGER PRIMARY KEY,
  name TEXT NOT NULL UNIQUE
) STRICT;

CREATE TABLE agent (
  id INTEGER PRIMARY KEY,
  parent INTEGER REFERENCES agent(id),
  child_index INTEGER CHECK (child_index >= 0),
  owner_job INTEGER UNIQUE REFERENCES job(id),
  available_depth INTEGER NOT NULL CHECK (available_depth >= 0),
  UNIQUE (parent, child_index),
  CHECK ((parent IS NULL) = (child_index IS NULL)),
  CHECK (parent IS NOT NULL OR owner_job IS NULL)
) STRICT;
CREATE UNIQUE INDEX agent_single_root ON agent((parent IS NULL)) WHERE parent IS NULL;

-- Activity kinds are the session's activity; closing it, which interrupts its agents, is not.
CREATE TABLE entry_kind (
  name TEXT PRIMARY KEY,
  activity INTEGER NOT NULL CHECK (activity IN (0,1))
) STRICT, WITHOUT ROWID;

CREATE TABLE entry (
  -- Statistics scan every timestamp because the clock can go backwards. Keep it
  -- first and the rowid alias last so SQLite decodes fewer column headers.
  created_millis INTEGER NOT NULL,
  agent INTEGER NOT NULL REFERENCES agent(id),
  -- The entry's place among its agent's entries, counting from 0 without gaps.
  agent_ordinal INTEGER NOT NULL CHECK (agent_ordinal >= 0),
  kind TEXT NOT NULL REFERENCES entry_kind(name),
  seq INTEGER PRIMARY KEY,
  -- What a row naming an entry keeps of its agent, beside it, references.
  UNIQUE (seq, agent)
) STRICT;
CREATE UNIQUE INDEX entry_one_agent_start ON entry(agent) WHERE kind = 'agent_started';
-- An agent's latest entry of a kind, for state read without decoding the journal.
CREATE INDEX entry_agent_kind ON entry(agent, kind);
-- An agent's transcript in order: its pages and its outline.
CREATE UNIQUE INDEX entry_agent_ordinal ON entry(agent, agent_ordinal);

-- Status text. agent_completed / agent_interrupted / session_started / title_cleared carry
-- no subtype row.
CREATE TABLE entry_text (
  entry INTEGER PRIMARY KEY REFERENCES entry(seq),
  text TEXT NOT NULL
) STRICT;

CREATE TABLE title_source (name TEXT PRIMARY KEY) STRICT, WITHOUT ROWID;

-- A title_cleared entry drops the user's earlier titles; db/summary.rs TITLE applies the rule.
CREATE TABLE title (
  entry INTEGER PRIMARY KEY REFERENCES entry(seq),
  source TEXT NOT NULL REFERENCES title_source(name),
  text TEXT NOT NULL
) STRICT;

-- ───────────────────────── Targets ─────────────────────────

CREATE TABLE target_source (name TEXT PRIMARY KEY) STRICT, WITHOUT ROWID;
CREATE TABLE transport (name TEXT PRIMARY KEY) STRICT, WITHOUT ROWID;
CREATE TABLE ssh_auth (name TEXT PRIMARY KEY) STRICT, WITHOUT ROWID;
CREATE TABLE winrm_auth (name TEXT PRIMARY KEY) STRICT, WITHOUT ROWID;
CREATE TABLE winrm_tls (name TEXT PRIMARY KEY) STRICT, WITHOUT ROWID;
CREATE TABLE os (name TEXT PRIMARY KEY) STRICT, WITHOUT ROWID;

-- A NULL origin starts at root. A named origin keeps its spelling and, where it
-- named a machine, that machine's id. The transport's settings are in the
-- target_ssh, target_winrm or target_daemon row its name selects; a 'daemon' is a machine
-- the session's host links and connects, with no host or route of its own.
CREATE TABLE target_revision (
  id INTEGER PRIMARY KEY,
  target INTEGER NOT NULL REFERENCES target(id),
  entry INTEGER NOT NULL REFERENCES entry(seq),
  revision INTEGER NOT NULL CHECK (revision > 0),
  source TEXT NOT NULL REFERENCES target_source(name),
  host TEXT,
  os TEXT NOT NULL REFERENCES os(name),
  workspace TEXT NOT NULL,
  transport TEXT NOT NULL REFERENCES transport(name),
  via INTEGER REFERENCES target(id),
  origin INTEGER REFERENCES target(id),
  origin_machine INTEGER CHECK (origin_machine IS NULL OR origin IS NOT NULL),
  CHECK ((transport = 'daemon') = (host IS NULL)),
  CHECK (transport <> 'daemon' OR (via IS NULL AND origin IS NULL)),
  UNIQUE (target, revision)
) STRICT;
CREATE INDEX target_revision_entry ON target_revision(entry);

-- machine is the host's id for it, which it never gives another.
CREATE TABLE target_daemon (
  revision INTEGER PRIMARY KEY REFERENCES target_revision(id),
  machine INTEGER NOT NULL
) STRICT;

CREATE TABLE target_ssh (
  revision INTEGER PRIMARY KEY REFERENCES target_revision(id),
  user TEXT,
  port INTEGER CHECK (port BETWEEN 1 AND 65535),
  auth TEXT NOT NULL REFERENCES ssh_auth(name),
  key_path TEXT,
  forward_agent INTEGER NOT NULL CHECK (forward_agent IN (0,1)),
  CHECK ((auth = 'key') = (key_path IS NOT NULL))
) STRICT;

CREATE TABLE target_ssh_option (
  revision INTEGER NOT NULL REFERENCES target_ssh(revision),
  key TEXT NOT NULL,
  value TEXT NOT NULL,
  PRIMARY KEY (revision, key)
) STRICT, WITHOUT ROWID;

-- A 'kerberos' user is its principal as written; kdc is the KDC as written.
CREATE TABLE target_winrm (
  revision INTEGER PRIMARY KEY REFERENCES target_revision(id),
  user TEXT NOT NULL,
  auth TEXT NOT NULL REFERENCES winrm_auth(name),
  kdc TEXT,
  tls TEXT NOT NULL REFERENCES winrm_tls(name),
  ca_path TEXT,
  fingerprint BLOB CHECK (length(fingerprint) = 32),
  port INTEGER CHECK (port BETWEEN 1 AND 65535),
  CHECK (auth = 'kerberos' OR kdc IS NULL),
  CHECK ((tls = 'ca') = (ca_path IS NOT NULL)),
  CHECK ((tls = 'fingerprint') = (fingerprint IS NOT NULL))
) STRICT;

CREATE TABLE credential_source (name TEXT PRIMARY KEY) STRICT, WITHOUT ROWID;

-- The password a revision reads (an ssh 'password' or a 'key' passphrase, or a winrm
-- password). A target the configuration defines reads the one the configuration gives
-- it, which is never copied here: its source is NULL. A target the session added holds
-- its own as given: the text of a 'literal', the name of an 'env' variable, a
-- 'command''s shell text, or a 'file''s path. A 'command' without shell text is an
-- argument vector in target_password_argument.
CREATE TABLE target_password (
  revision INTEGER PRIMARY KEY REFERENCES target_revision(id),
  source TEXT REFERENCES credential_source(name),
  text TEXT,
  file TEXT,
  CHECK (source IS NOT NULL OR (text IS NULL AND file IS NULL)),
  CHECK ((source IN ('literal', 'env')) <= (text IS NOT NULL)),
  CHECK (source IN ('literal', 'env', 'command') OR text IS NULL),
  CHECK ((source = 'file') = (file IS NOT NULL))
) STRICT;

CREATE TABLE target_password_argument (
  revision INTEGER NOT NULL REFERENCES target_password(revision),
  position INTEGER NOT NULL CHECK (position >= 0),
  value TEXT NOT NULL,
  PRIMARY KEY (revision, position)
) STRICT, WITHOUT ROWID;

-- ───────────────────────── Pinned contract ─────────────────────────

CREATE TABLE state_mode (name TEXT PRIMARY KEY) STRICT, WITHOUT ROWID;
CREATE TABLE reasoning_effort (name TEXT PRIMARY KEY) STRICT, WITHOUT ROWID;

-- A configured model, as `provider/name`.
CREATE TABLE model (
  id INTEGER PRIMARY KEY,
  provider TEXT NOT NULL,
  name TEXT NOT NULL,
  UNIQUE (provider, name)
) STRICT;

CREATE TABLE model_profile (
  id INTEGER PRIMARY KEY,
  model INTEGER NOT NULL REFERENCES model(id),
  served TEXT NOT NULL,
  reasoning TEXT REFERENCES reasoning_effort(name),
  max_context INTEGER NOT NULL CHECK (max_context > 0),
  max_output INTEGER NOT NULL CHECK (max_output > 0),
  supports_images INTEGER NOT NULL CHECK (supports_images IN (0,1)),
  state_mode TEXT NOT NULL REFERENCES state_mode(name),
  digest BLOB NOT NULL UNIQUE CHECK (length(digest) = 32),
  CHECK (max_output < max_context)
) STRICT;

-- An agent's settings belong to the entry that applied them; the latest one holds.
CREATE TABLE agent_start (
  entry INTEGER PRIMARY KEY REFERENCES entry(seq),
  profile INTEGER NOT NULL REFERENCES model_profile(id),
  location_target INTEGER NOT NULL REFERENCES target(id),
  location_workspace TEXT NOT NULL
) STRICT;

CREATE TABLE agent_capability (
  entry INTEGER NOT NULL REFERENCES entry(seq),
  capability TEXT NOT NULL REFERENCES capability(name),
  PRIMARY KEY (entry, capability)
) STRICT, WITHOUT ROWID;

-- Each edition of a mode the session applied, recorded by the entry that first applied
-- it. The session runs the configured definitions; earlier editions are kept so every
-- entry still shows what it ran under. Versions count up from 1 per name.
CREATE TABLE mode (
  name TEXT NOT NULL,
  version INTEGER NOT NULL CHECK (version > 0),
  entry INTEGER NOT NULL UNIQUE REFERENCES entry(seq),
  instructions TEXT,
  hint TEXT,
  PRIMARY KEY (name, version)
) STRICT, WITHOUT ROWID;

-- What the edition lists, which may exceed what the live ceiling allows; agent_capability
-- rows hold what an agent was actually granted.
CREATE TABLE mode_capability (
  mode_name TEXT NOT NULL,
  mode_version INTEGER NOT NULL,
  capability TEXT NOT NULL REFERENCES capability(name),
  PRIMARY KEY (mode_name, mode_version, capability),
  FOREIGN KEY (mode_name, mode_version) REFERENCES mode(name, version)
) STRICT, WITHOUT ROWID;

-- The agent's mode edition as of this entry.
CREATE TABLE agent_mode (
  entry INTEGER PRIMARY KEY REFERENCES entry(seq),
  mode_name TEXT NOT NULL,
  mode_version INTEGER NOT NULL,
  FOREIGN KEY (mode_name, mode_version) REFERENCES mode(name, version)
) STRICT;

-- Each edition of a delegation the session offered: what its agents are offered for
-- their children, recorded by the entry that first offered it. The session offers the
-- configured definitions; earlier editions are kept so every entry still shows what it
-- was offered. Versions count up from 1 per name.
CREATE TABLE delegation (
  name TEXT NOT NULL,
  version INTEGER NOT NULL CHECK (version > 0),
  entry INTEGER NOT NULL UNIQUE REFERENCES entry(seq),
  PRIMARY KEY (name, version)
) STRICT, WITHOUT ROWID;

-- The models an edition offers, in the order offered, each with the hint it is offered
-- with. An edition may offer none.
CREATE TABLE delegation_child (
  delegation_name TEXT NOT NULL,
  delegation_version INTEGER NOT NULL,
  position INTEGER NOT NULL CHECK (position >= 0),
  model INTEGER NOT NULL REFERENCES model(id),
  hint TEXT NOT NULL CHECK (trim(hint) <> ''),
  PRIMARY KEY (delegation_name, delegation_version, position),
  UNIQUE (delegation_name, delegation_version, model),
  FOREIGN KEY (delegation_name, delegation_version) REFERENCES delegation(name, version)
) STRICT, WITHOUT ROWID;

-- The delegation an agent is offered from this entry on: its start's, or a model
-- change's. A start or a model change without a row offers no model.
CREATE TABLE agent_delegation (
  entry INTEGER PRIMARY KEY REFERENCES entry(seq),
  delegation_name TEXT NOT NULL,
  delegation_version INTEGER NOT NULL,
  FOREIGN KEY (delegation_name, delegation_version) REFERENCES delegation(name, version)
) STRICT;

CREATE TABLE model_selection (                   -- ModelChanged only
  entry INTEGER PRIMARY KEY REFERENCES entry(seq),
  profile INTEGER NOT NULL REFERENCES model_profile(id)
) STRICT;

CREATE TABLE system_prompt (
  id INTEGER PRIMARY KEY,
  digest BLOB NOT NULL UNIQUE CHECK (length(digest) = 32)
) STRICT;

CREATE TABLE system_segment (
  prompt INTEGER NOT NULL REFERENCES system_prompt(id),
  position INTEGER NOT NULL CHECK (position >= 0),
  text TEXT NOT NULL,
  cache INTEGER NOT NULL CHECK (cache IN (0,1)),
  PRIMARY KEY (prompt, position)
) STRICT, WITHOUT ROWID;

CREATE TABLE tool_definition (
  id INTEGER PRIMARY KEY,
  name TEXT NOT NULL,
  description TEXT NOT NULL,
  input_schema TEXT NOT NULL CHECK (json_valid(input_schema)),
  digest BLOB NOT NULL UNIQUE CHECK (length(digest) = 32)
) STRICT;

CREATE TABLE model_purpose (name TEXT PRIMARY KEY) STRICT, WITHOUT ROWID;

-- provider/model/reasoning/max_output_tokens derive from profile.
-- The agent's first purpose='agent' context is written in its agent_started transaction.
CREATE TABLE model_context (
  entry INTEGER PRIMARY KEY REFERENCES entry(seq),
  purpose TEXT NOT NULL REFERENCES model_purpose(name),
  profile INTEGER NOT NULL REFERENCES model_profile(id),
  system_prompt INTEGER NOT NULL REFERENCES system_prompt(id),
  response_schema_name TEXT,
  response_schema TEXT CHECK (response_schema IS NULL OR json_valid(response_schema)),
  CHECK ((response_schema_name IS NULL) = (response_schema IS NULL))
) STRICT;

CREATE TABLE model_context_tool (
  context INTEGER NOT NULL REFERENCES model_context(entry),
  position INTEGER NOT NULL CHECK (position >= 0),
  tool INTEGER NOT NULL REFERENCES tool_definition(id),
  PRIMARY KEY (context, position),
  UNIQUE (context, tool)
) STRICT, WITHOUT ROWID;

-- ───────────────────────── Blobs and messages ─────────────────────────

CREATE TABLE blob (
  sha256 BLOB PRIMARY KEY CHECK (length(sha256) = 32),
  bytes BLOB NOT NULL
) STRICT;

CREATE TABLE message_role (name TEXT PRIMARY KEY) STRICT, WITHOUT ROWID;
CREATE TABLE image_format (name TEXT PRIMARY KEY) STRICT, WITHOUT ROWID;

CREATE TABLE message (
  id INTEGER PRIMARY KEY,
  role TEXT NOT NULL REFERENCES message_role(name)
) STRICT;

-- job_events parts hold their content in user_part_job_event. A sent_before_reply part
-- holds none: the parts after it were sent before their agent's last reply.
CREATE TABLE user_part_kind (name TEXT PRIMARY KEY) STRICT, WITHOUT ROWID;

CREATE TABLE user_part (
  id INTEGER PRIMARY KEY,
  message INTEGER NOT NULL REFERENCES message(id),
  position INTEGER NOT NULL CHECK (position >= 0),
  kind TEXT NOT NULL REFERENCES user_part_kind(name),
  text TEXT,
  blob BLOB REFERENCES blob(sha256),               -- AttachmentRef
  image_format TEXT REFERENCES image_format(name),
  file TEXT,                                       -- NULL = no file name
  UNIQUE (message, position),
  CHECK ((kind = 'attachment') = (blob IS NOT NULL)),
  CHECK (kind = 'attachment' OR (image_format IS NULL AND file IS NULL))
) STRICT;

-- The agent's state as a request sent it: its time in Unix milliseconds, its unfinished
-- jobs and todos, and the host's own section when the host supplies one.
CREATE TABLE message_state (
  message INTEGER PRIMARY KEY REFERENCES message(id),
  time INTEGER NOT NULL,
  host TEXT,
  -- The replacement or checkpoint captured with this state; NULL for an empty list.
  todos INTEGER REFERENCES entry(seq)
) STRICT;

-- The agent's own jobs. An agent job has turns/tool_calls, its progress, and agents, how many
-- unfinished agents work under it; any other job names its tool. A target is one other than
-- the agent's own.
CREATE TABLE message_state_job (
  message INTEGER NOT NULL REFERENCES message_state(message),
  position INTEGER NOT NULL CHECK (position >= 0),
  job INTEGER NOT NULL REFERENCES job(id),
  tool TEXT,
  name TEXT,
  state TEXT NOT NULL REFERENCES job_state(name),
  target INTEGER REFERENCES target(id),
  age_seconds INTEGER NOT NULL CHECK (age_seconds >= 0),
  turns INTEGER CHECK (turns >= 0),
  tool_calls INTEGER CHECK (tool_calls >= 0),
  agents INTEGER CHECK (agents >= 0),
  PRIMARY KEY (message, position),
  CHECK ((turns IS NULL) = (tool_calls IS NULL)),
  CHECK ((turns IS NULL) = (agents IS NULL)),
  CHECK ((tool IS NULL) = (turns IS NOT NULL))
) STRICT, WITHOUT ROWID;

CREATE TABLE job_event_kind (name TEXT PRIMARY KEY) STRICT, WITHOUT ROWID;

-- A job-events notification: a child's reply (message), a job's presented view (job), the
-- host's view of what its log held for the agent through `cursor` (host), or the files a
-- person saved (edited, each a user_part_job_event_path row). Like a tool result, a view is
-- the JSON document the model received.
CREATE TABLE user_part_job_event (
  part INTEGER NOT NULL REFERENCES user_part(id),
  position INTEGER NOT NULL CHECK (position >= 0),
  kind TEXT NOT NULL REFERENCES job_event_kind(name),
  job INTEGER REFERENCES job(id),
  name TEXT,
  source INTEGER REFERENCES message_commit(entry),
  text TEXT,
  view TEXT CHECK (view IS NULL OR json_valid(view)),
  cursor INTEGER,
  PRIMARY KEY (part, position),
  CHECK ((kind = 'message') = (source IS NOT NULL AND text IS NOT NULL)),
  CHECK ((kind IN ('job', 'host')) = (view IS NOT NULL)),
  CHECK ((kind IN ('host', 'edited')) = (job IS NULL)),
  CHECK ((kind = 'host') = (cursor IS NOT NULL)),
  CHECK (kind = 'message' OR name IS NULL)
) STRICT, WITHOUT ROWID;

-- The messages that told the root agent of a person's saves: the latest, by its part's
-- number, read as a session opens.
CREATE INDEX user_part_job_event_edited ON user_part_job_event(part) WHERE kind = 'edited';

-- Each file an edited event names, in its order. The decoder refuses a row under another
-- kind of event, and an edited event with none.
CREATE TABLE user_part_job_event_path (
  part INTEGER NOT NULL,
  position INTEGER NOT NULL,
  ordinal INTEGER NOT NULL CHECK (ordinal >= 0),
  path TEXT NOT NULL,
  PRIMARY KEY (part, position, ordinal),
  FOREIGN KEY (part, position) REFERENCES user_part_job_event(part, position)
) STRICT, WITHOUT ROWID;

-- Assistant items are text, reasoning (with optional replay), or one tool call each.
CREATE TABLE item_kind (name TEXT PRIMARY KEY) STRICT, WITHOUT ROWID;

CREATE TABLE assistant_item (
  id INTEGER PRIMARY KEY,
  message INTEGER NOT NULL REFERENCES message(id),
  position INTEGER NOT NULL CHECK (position >= 0),
  provider_id TEXT NOT NULL CHECK (trim(provider_id) <> ''),
  kind TEXT NOT NULL REFERENCES item_kind(name),
  UNIQUE (message, position)
) STRICT;

-- How tightly a replay is bound to the history that produced it.
CREATE TABLE replay_binding (name TEXT PRIMARY KEY) STRICT, WITHOUT ROWID;

-- The native shape of a replay payload.
CREATE TABLE replay_format (name TEXT PRIMARY KEY) STRICT, WITHOUT ROWID;

CREATE TABLE reasoning_replay (
  item INTEGER PRIMARY KEY REFERENCES assistant_item(id),
  format TEXT NOT NULL REFERENCES replay_format(name),
  model TEXT NOT NULL,
  scope TEXT NOT NULL CHECK (trim(scope) <> ''),
  payload TEXT NOT NULL CHECK (json_valid(payload)),
  binding TEXT NOT NULL REFERENCES replay_binding(name)
) STRICT;

-- Readable blocks of text and reasoning items.
CREATE TABLE assistant_block (
  item INTEGER NOT NULL REFERENCES assistant_item(id),
  position INTEGER NOT NULL CHECK (position >= 0),
  provider_id TEXT NOT NULL CHECK (trim(provider_id) <> ''),
  text TEXT NOT NULL,
  PRIMARY KEY (item, position)
) STRICT;

CREATE TABLE tool_call (
  item INTEGER PRIMARY KEY REFERENCES assistant_item(id),
  call_id TEXT NOT NULL,
  name TEXT NOT NULL,
  arguments TEXT NOT NULL CHECK (json_valid(arguments) AND json_type(arguments) = 'object')
) STRICT;
CREATE INDEX tool_call_id ON tool_call(call_id);

-- One result per tool message; name derives from the call. History merges a turn's
-- result messages into one Message::Tool ordered by the call's item position.
CREATE TABLE tool_result (
  message INTEGER PRIMARY KEY REFERENCES message(id),
  call INTEGER NOT NULL UNIQUE REFERENCES tool_call(item),
  result TEXT NOT NULL CHECK (json_valid(result)),
  is_error INTEGER NOT NULL CHECK (is_error IN (0,1))
) STRICT;

CREATE TABLE tool_result_image (
  result INTEGER NOT NULL REFERENCES tool_result(message),
  position INTEGER NOT NULL CHECK (position >= 0),
  blob BLOB NOT NULL REFERENCES blob(sha256),
  format TEXT NOT NULL REFERENCES image_format(name),
  file TEXT,
  PRIMARY KEY (result, position)
) STRICT, WITHOUT ROWID;

CREATE TABLE message_commit (
  entry INTEGER PRIMARY KEY REFERENCES entry(seq),
  message INTEGER NOT NULL UNIQUE REFERENCES message(id)
) STRICT;

CREATE TABLE todo_status (name TEXT PRIMARY KEY) STRICT, WITHOUT ROWID;

CREATE TABLE todo_item (
  entry INTEGER NOT NULL REFERENCES entry(seq),
  position INTEGER NOT NULL CHECK (position >= 0),
  text TEXT NOT NULL,
  status TEXT NOT NULL REFERENCES todo_status(name),
  PRIMARY KEY (entry, position)
) STRICT, WITHOUT ROWID;

-- ───────────────────────── Model requests, attempts, compaction ─────────────────────────

-- Whether later requests in a context extend a request's history.
CREATE TABLE history_lifetime (name TEXT PRIMARY KEY) STRICT, WITHOUT ROWID;

CREATE TABLE model_request (
  entry INTEGER PRIMARY KEY REFERENCES entry(seq),
  context INTEGER NOT NULL REFERENCES model_context(entry),
  -- History is the checkpoint, its retained sources, then the agent's commits after the
  -- checkpoint's frontier up to history_through. Between the opening exchange and
  -- history_from an overflowing summary keeps only dialogue.
  checkpoint INTEGER REFERENCES compaction(entry),
  history_through INTEGER REFERENCES message_commit(entry),
  history_from INTEGER REFERENCES message_commit(entry),
  history_lifetime TEXT NOT NULL REFERENCES history_lifetime(name)
) STRICT;

CREATE TABLE model_request_tail (
  request INTEGER NOT NULL REFERENCES model_request(entry),
  position INTEGER NOT NULL CHECK (position >= 0),
  message INTEGER NOT NULL REFERENCES message(id),
  PRIMARY KEY (request, position)
) STRICT, WITHOUT ROWID;

CREATE TABLE model_attempt (
  entry INTEGER PRIMARY KEY REFERENCES entry(seq),
  request INTEGER NOT NULL REFERENCES model_request(entry),
  attempt INTEGER NOT NULL CHECK (attempt > 0),
  UNIQUE (request, attempt),
  UNIQUE (entry, request)
) STRICT;

-- How an attempt ended: at most one outcome each. A kind's detail row shares the entry.
CREATE TABLE attempt_outcome (
  entry INTEGER PRIMARY KEY REFERENCES entry(seq),
  attempt INTEGER NOT NULL UNIQUE REFERENCES model_attempt(entry)
) STRICT;

-- How an agent turn or a model attempt failed; detailed kinds keep their detail.
CREATE TABLE failure_kind (name TEXT PRIMARY KEY) STRICT, WITHOUT ROWID;
CREATE TABLE provider_error_kind (name TEXT PRIMARY KEY) STRICT, WITHOUT ROWID;
CREATE TABLE failure (
  entry INTEGER PRIMARY KEY REFERENCES entry(seq),
  failure TEXT NOT NULL REFERENCES failure_kind(name),
  detail TEXT,
  -- A provider failure's class; its detail is the provider's message.
  provider TEXT REFERENCES provider_error_kind(name),
  -- The backoff before a retried model failure's next attempt; only a provider failure retries.
  retry_millis INTEGER CHECK (retry_millis >= 0),
  CHECK ((failure = 'provider') = (provider IS NOT NULL)),
  CHECK (retry_millis IS NULL OR provider IS NOT NULL)
) STRICT;

-- How a completed response ended; a refusal is a model failure instead.
CREATE TABLE response_outcome (name TEXT PRIMARY KEY) STRICT, WITHOUT ROWID;
CREATE TABLE cut_reason (name TEXT PRIMARY KEY) STRICT, WITHOUT ROWID;

CREATE TABLE model_response (
  entry INTEGER PRIMARY KEY REFERENCES attempt_outcome(entry),
  message INTEGER NOT NULL UNIQUE REFERENCES message_commit(message),
  outcome TEXT NOT NULL REFERENCES response_outcome(name),
  cut_reason TEXT REFERENCES cut_reason(name),
  CHECK ((outcome = 'cut') = (cut_reason IS NOT NULL))
) STRICT;

-- How long a response's reasoning item streamed, on its host's clock in Unix milliseconds,
-- written with the response that committed the item's message.
CREATE TABLE reasoning_span (
  item INTEGER PRIMARY KEY REFERENCES assistant_item(id),
  began INTEGER NOT NULL,
  ended INTEGER NOT NULL CHECK (ended >= began)
) STRICT;

-- A count is NULL when the provider did not report it.
CREATE TABLE usage (
  entry INTEGER PRIMARY KEY REFERENCES entry(seq),
  request INTEGER NOT NULL REFERENCES model_request(entry),
  input_tokens INTEGER CHECK (input_tokens >= 0),
  cached_input_tokens INTEGER CHECK (cached_input_tokens >= 0),
  cache_write_input_tokens INTEGER CHECK (cache_write_input_tokens >= 0),
  output_tokens INTEGER CHECK (output_tokens >= 0),
  CHECK (cache_write_input_tokens <= input_tokens)
) STRICT;

-- The summary attempt is the entry's attempt_outcome. The message that opens the history
-- after it is rendered from its summary entries, handed-over jobs and launches.
CREATE TABLE compaction (
  entry INTEGER PRIMARY KEY REFERENCES attempt_outcome(entry),
  frontier INTEGER NOT NULL REFERENCES entry(seq),
  -- The occupancy that triggered compaction; NULL when an overflow did.
  reported_tokens INTEGER CHECK (reported_tokens >= 0),
  CHECK (frontier < entry)
) STRICT;

CREATE TABLE compaction_retained (
  compaction INTEGER NOT NULL REFERENCES compaction(entry),
  source INTEGER NOT NULL REFERENCES message_commit(entry),
  PRIMARY KEY (compaction, source)
) STRICT, WITHOUT ROWID;

CREATE TABLE summary_section (name TEXT PRIMARY KEY) STRICT, WITHOUT ROWID;

-- What the summary wrote: each entry of each section, in the section's order. A section
-- the summary left empty has no row.
CREATE TABLE compaction_entry (
  compaction INTEGER NOT NULL REFERENCES compaction(entry),
  section TEXT NOT NULL REFERENCES summary_section(name),
  position INTEGER NOT NULL CHECK (position >= 0),
  text TEXT NOT NULL,
  PRIMARY KEY (compaction, section, position)
) STRICT, WITHOUT ROWID;

-- The jobs the summary selected, as handed over. Like a job event's, a view is the JSON
-- document the model received; the arguments beside it are the job's own.
CREATE TABLE compaction_handover (
  compaction INTEGER NOT NULL REFERENCES compaction(entry),
  position INTEGER NOT NULL CHECK (position >= 0),
  job INTEGER NOT NULL REFERENCES job(id),
  view TEXT NOT NULL CHECK (json_valid(view)),
  PRIMARY KEY (compaction, position)
) STRICT, WITHOUT ROWID;

-- The agent's jobs under way during the summary that no model call started, whose
-- creations the opening message recounts.
CREATE TABLE compaction_launch (
  compaction INTEGER NOT NULL REFERENCES compaction(entry),
  job INTEGER NOT NULL REFERENCES job(id),
  PRIMARY KEY (compaction, job)
) STRICT, WITHOUT ROWID;

CREATE TABLE compaction_fault (name TEXT PRIMARY KEY) STRICT, WITHOUT ROWID;
CREATE TABLE checkpoint_error (name TEXT PRIMARY KEY) STRICT, WITHOUT ROWID;
CREATE TABLE compaction_failure (              -- CompactionFailed only
  entry INTEGER PRIMARY KEY REFERENCES entry(seq),
  request INTEGER REFERENCES model_request(entry),
  -- The summary attempt this round used. It may also hold a model failure, so it is a
  -- reference rather than an attempt_outcome.
  attempt INTEGER,
  fault TEXT NOT NULL REFERENCES compaction_fault(name),
  detail TEXT,
  -- A checkpoint fault's detail names the checkpoint error, a summary fault its failure.
  checkpoint TEXT GENERATED ALWAYS AS (CASE fault WHEN 'checkpoint' THEN detail END) VIRTUAL,
  summary TEXT GENERATED ALWAYS AS (CASE fault WHEN 'summary' THEN detail END) VIRTUAL,
  CHECK (attempt IS NULL OR request IS NOT NULL),
  FOREIGN KEY (attempt, request) REFERENCES model_attempt(entry, request),
  FOREIGN KEY (checkpoint) REFERENCES checkpoint_error(name),
  FOREIGN KEY (summary) REFERENCES failure_kind(name)
) STRICT;

CREATE TABLE request_phase (name TEXT PRIMARY KEY) STRICT, WITHOUT ROWID;

-- Each request as the request fold leaves it, written in the transaction of the records
-- that change it. `phased` moved it to its phase: the request itself, its attempt's start,
-- or what settled it or failed the attempt it retries, whose time and failure the phase
-- carries. Counts are NULL when no report gave them.
CREATE TABLE request_state (
  request INTEGER PRIMARY KEY REFERENCES model_request(entry),
  -- Its entry's, so that an agent's requests are indexed by what they sort on.
  agent INTEGER NOT NULL,
  -- Its place among its agent's requests; every attempt keeps it.
  number INTEGER NOT NULL CHECK (number > 0),
  phase TEXT NOT NULL REFERENCES request_phase(name),
  phased INTEGER NOT NULL REFERENCES entry(seq),
  attempts INTEGER NOT NULL CHECK (attempts >= 0),
  -- The attempt its phase names.
  attempt INTEGER CHECK (attempt > 0),
  -- What the open attempt committed before its outcome, or the completed one committed.
  message INTEGER REFERENCES message_commit(entry),
  -- Every report, over all its attempts.
  input_tokens INTEGER,
  cached_input_tokens INTEGER,
  cache_write_input_tokens INTEGER,
  output_tokens INTEGER,
  -- Whether the open or completed attempt reported, and what.
  reported INTEGER NOT NULL CHECK (reported IN (0,1)),
  reported_input_tokens INTEGER,
  reported_cached_input_tokens INTEGER,
  reported_cache_write_input_tokens INTEGER,
  reported_output_tokens INTEGER,
  -- From the request to when it settled.
  took_millis INTEGER CHECK (took_millis >= 0),
  -- What a list of the agent's requests sorts by: a count not reported as none, and
  -- an unsettled request before every settled one.
  input INTEGER GENERATED ALWAYS AS (coalesce(input_tokens, 0)) VIRTUAL,
  output INTEGER GENERATED ALWAYS AS (coalesce(output_tokens, 0)) VIRTUAL,
  took INTEGER GENERATED ALWAYS AS (coalesce(took_millis, -1)) VIRTUAL,
  FOREIGN KEY (request, agent) REFERENCES entry(seq, agent),
  CHECK (phase IN ('requested', 'failed', 'interrupted') OR attempt IS NOT NULL),
  CHECK (phase <> 'requested' OR attempt IS NULL),
  CHECK (message IS NULL OR phase IN ('open', 'completed')),
  CHECK ((took_millis IS NULL) = (phase IN ('requested', 'open', 'retrying'))),
  CHECK (reported = 0 OR phase IN ('open', 'completed')),
  CHECK (reported = 1 OR coalesce(reported_input_tokens, reported_cached_input_tokens,
    reported_cache_write_input_tokens, reported_output_tokens) IS NULL)
) STRICT;
-- An agent's requests a page at a time, by each column its list sorts on; the number
-- follows the request's own order. The implicit rowid orders ties by request.
CREATE INDEX request_state_number ON request_state(agent);
CREATE INDEX request_state_phase ON request_state(agent, phase);
CREATE INDEX request_state_attempts ON request_state(agent, attempts);
CREATE INDEX request_state_input ON request_state(agent, input);
CREATE INDEX request_state_output ON request_state(agent, output);
CREATE INDEX request_state_took ON request_state(agent, took);

-- Each run of a request's consecutive attempts, `first` through `last`, that failed alike
-- and were retried, as the request fold leaves it: the first attempt's failure is the run's.
CREATE TABLE retried_run (
  request INTEGER NOT NULL,
  first INTEGER NOT NULL,
  last INTEGER NOT NULL,
  PRIMARY KEY (request, first),
  FOREIGN KEY (request, first) REFERENCES model_attempt(request, attempt),
  FOREIGN KEY (request, last) REFERENCES model_attempt(request, attempt),
  CHECK (last >= first)
) STRICT, WITHOUT ROWID;

CREATE TABLE agent_last (name TEXT PRIMARY KEY) STRICT, WITHOUT ROWID;
CREATE TABLE agent_outcome (name TEXT PRIMARY KEY) STRICT, WITHOUT ROWID;

-- Each started agent as the agent fold leaves it, written in the transaction of the
-- records that change it. Pointers name the records whose rows hold each fact: the start
-- or the latest model change (profile) and mode change (grants), the todos the latest
-- replacement or checkpoint set, the message holding the latest host event it was given,
-- the message or failure its last turn stands on, and what ended its work since its
-- latest request.
CREATE TABLE agent_state (
  agent INTEGER PRIMARY KEY REFERENCES agent(id),
  profiled INTEGER NOT NULL REFERENCES entry(seq),
  granted INTEGER NOT NULL REFERENCES entry(seq),
  todos INTEGER REFERENCES entry(seq),
  checkpoint INTEGER REFERENCES compaction(entry),
  host_events INTEGER REFERENCES message_commit(entry),
  request INTEGER REFERENCES model_request(entry),
  -- Its newest history is input its model has yet to answer.
  awaiting INTEGER NOT NULL CHECK (awaiting IN (0,1)),
  -- The completed request whose reported occupancy the next request compacts for, while
  -- no checkpoint answered it and its model and mode are unchanged since.
  occupancy INTEGER REFERENCES model_request(entry),
  -- The completed request whose occupancy its context shows, until a checkpoint.
  gauged INTEGER REFERENCES model_request(entry),
  last TEXT REFERENCES agent_last(name),
  last_entry INTEGER REFERENCES entry(seq),
  outcome TEXT REFERENCES agent_outcome(name),
  outcome_entry INTEGER REFERENCES entry(seq),
  -- The agent request that began its open turn.
  turn INTEGER REFERENCES model_request(entry),
  -- The latest record that ended a turn, whether or not one was open.
  ended INTEGER REFERENCES entry(seq),
  -- Its latest finished turn: the agent request that began it and the record that ended it.
  finished INTEGER REFERENCES model_request(entry),
  finished_entry INTEGER REFERENCES entry(seq),
  input_tokens INTEGER NOT NULL CHECK (input_tokens >= 0),
  cached_input_tokens INTEGER NOT NULL CHECK (cached_input_tokens >= 0),
  cache_write_input_tokens INTEGER NOT NULL CHECK (cache_write_input_tokens >= 0),
  output_tokens INTEGER NOT NULL CHECK (output_tokens >= 0),
  -- The jobs it created that its list of jobs holds, and those that run a tool.
  roots INTEGER NOT NULL CHECK (roots >= 0),
  tools INTEGER NOT NULL CHECK (tools >= 0),
  CHECK ((last IS NULL) = (last_entry IS NULL)),
  CHECK ((outcome IS NULL) = (outcome_entry IS NULL)),
  CHECK ((finished IS NULL) = (finished_entry IS NULL))
) STRICT;

-- Each agent's newest model context of each purpose: the only one its next request of
-- that purpose may name.
CREATE TABLE agent_context (
  agent INTEGER NOT NULL REFERENCES agent(id),
  purpose TEXT NOT NULL REFERENCES model_purpose(name),
  context INTEGER NOT NULL REFERENCES model_context(entry),
  PRIMARY KEY (agent, purpose)
) STRICT, WITHOUT ROWID;

-- An answer's request, and the agent request that began the turn it answers, as the
-- fold decided them when it committed.
CREATE TABLE answer_turn (
  answer INTEGER PRIMARY KEY REFERENCES message_commit(entry),
  request INTEGER NOT NULL REFERENCES model_request(entry),
  turn INTEGER REFERENCES model_request(entry)
) STRICT;

-- A failed turn that ended on its request's failure, which reports it.
CREATE TABLE failed_turn (entry INTEGER PRIMARY KEY REFERENCES entry(seq)) STRICT;

-- ───────────────────────── Jobs and outputs ─────────────────────────

CREATE TABLE job_role (name TEXT PRIMARY KEY) STRICT, WITHOUT ROWID;

CREATE TABLE job_state (
  name TEXT PRIMARY KEY,
  terminal INTEGER NOT NULL CHECK (terminal IN (0,1)),
  UNIQUE (name, terminal)
) STRICT, WITHOUT ROWID;

CREATE TABLE job (
  id INTEGER PRIMARY KEY CHECK (id > 0),         -- JobId
  created INTEGER NOT NULL UNIQUE,
  -- The agent whose job it is: its creating entry's.
  agent INTEGER NOT NULL,
  parent INTEGER REFERENCES job(id),
  origin_call INTEGER REFERENCES tool_call(item),
  tool TEXT NOT NULL,
  name TEXT,
  role TEXT NOT NULL REFERENCES job_role(name),
  -- NULL when they are the origin call's arguments; a model call's repaired
  -- arguments, and a script's, are the job's own.
  arguments TEXT CHECK (arguments IS NULL OR json_valid(arguments)),
  output_schema BLOB REFERENCES blob(sha256),
  accepts_input INTEGER NOT NULL CHECK (accepts_input IN (0,1)),
  background INTEGER NOT NULL CHECK (background IN (0,1)),
  location_target INTEGER NOT NULL REFERENCES target(id),
  location_workspace TEXT NOT NULL,
  -- It nests under no parent: its agent's list of jobs holds it. A job nests when a
  -- script issued it: one with a parent that no model call launched.
  root INTEGER GENERATED ALWAYS AS (parent IS NULL OR origin_call IS NOT NULL) VIRTUAL,
  -- When a script call the root completed and delivered before it was journaled ran.
  recorded_start_millis INTEGER,
  recorded_end_millis INTEGER,
  CHECK ((recorded_start_millis IS NULL) = (recorded_end_millis IS NULL)),
  FOREIGN KEY (created, agent) REFERENCES entry(seq, agent),
  UNIQUE (id, agent, root),
  CHECK (origin_call IS NOT NULL OR arguments IS NOT NULL)
) STRICT;
-- A model call launches at most one job. Jobs a script issues have no call to index.
CREATE UNIQUE INDEX job_origin ON job(origin_call) WHERE origin_call IS NOT NULL;
-- Count every job by owner and role, including those nested under a script.
CREATE INDEX job_roles ON job(agent, role);
-- A parent's children in id order, a page at a time.
CREATE INDEX job_parent ON job(parent);
CREATE INDEX job_tool ON job(agent, tool) WHERE root;

CREATE TABLE job_answer (name TEXT PRIMARY KEY) STRICT, WITHOUT ROWID;

-- Each job as the job fold leaves it, written in the transaction of the records that
-- change it. While its state is a finish's, the job's latest finish holds the outcome.
CREATE TABLE job_status (
  job INTEGER PRIMARY KEY,
  -- Its job's, so that an agent's list of jobs is indexed by what it sorts on.
  agent INTEGER NOT NULL,
  root INTEGER NOT NULL,
  state TEXT NOT NULL,
  -- Its state's, so that the live jobs are indexed.
  terminal INTEGER NOT NULL,
  invocation INTEGER NOT NULL CHECK (invocation >= 0),
  background INTEGER NOT NULL CHECK (background IN (0,1)),
  cancel_recorded INTEGER NOT NULL CHECK (cancel_recorded IN (0,1)),
  -- The record that made its delivery pending; NULL once acknowledged.
  pending INTEGER REFERENCES entry(seq),
  first_run_millis INTEGER,
  ended_millis INTEGER,
  -- A child's text-only answer: held, released, or the result its owner has yet to see.
  answer INTEGER REFERENCES message_commit(entry),
  answer_kind TEXT REFERENCES job_answer(name),
  -- An agent job's child progress, committed turns and jobs it created, set for agent jobs
  -- alone.
  turns INTEGER CHECK (turns >= 0),
  tool_calls INTEGER CHECK (tool_calls >= 0),
  -- A lifecycle rule can still change it without its being addressed.
  resident INTEGER NOT NULL CHECK (resident IN (0,1)),
  -- What the invocation running now may change, as it launched: NULL once its finish
  -- journaled them, or before one launched that may change any.
  changing INTEGER REFERENCES job_changing(entry),
  -- What a list of the agent's jobs sorts by: a job not yet started or ended before
  -- every one that has.
  started INTEGER GENERATED ALWAYS AS (coalesce(first_run_millis, -1)) VIRTUAL,
  -- Reserve -1 for missing durations even if the wall clock steps back.
  took INTEGER GENERATED ALWAYS AS (coalesce(max(0, ended_millis - first_run_millis), -1)) VIRTUAL,
  CHECK (ended_millis IS NULL OR first_run_millis IS NOT NULL),
  CHECK ((answer IS NULL) = (answer_kind IS NULL)),
  CHECK ((turns IS NULL) = (tool_calls IS NULL)),
  CHECK (answer IS NULL OR turns IS NOT NULL),
  FOREIGN KEY (job, agent, root) REFERENCES job(id, agent, root),
  FOREIGN KEY (state, terminal) REFERENCES job_state(name, terminal)
) STRICT;
CREATE INDEX job_status_resident ON job_status(job) WHERE resident;
CREATE INDEX job_status_live ON job_status(job) WHERE NOT terminal;
-- An agent's list of jobs a page at a time, by each column it sorts on; the number
-- is the job's id. The implicit rowid orders ties by job.
CREATE INDEX job_status_number ON job_status(agent) WHERE root;
CREATE INDEX job_status_state ON job_status(agent, state) WHERE root;
CREATE INDEX job_status_started ON job_status(agent, started) WHERE root;
CREATE INDEX job_status_took ON job_status(agent, took) WHERE root;

-- A child's replies queued for its owner, each with the record that queued it.
CREATE TABLE job_reply (
  job INTEGER NOT NULL REFERENCES job_status(job),
  message INTEGER NOT NULL REFERENCES message_commit(entry),
  stamp INTEGER NOT NULL REFERENCES entry(seq),
  PRIMARY KEY (job, message)
) STRICT, WITHOUT ROWID;

CREATE TABLE job_transition (
  entry INTEGER PRIMARY KEY REFERENCES entry(seq),
  job INTEGER NOT NULL REFERENCES job(id),
  state TEXT NOT NULL REFERENCES job_state(name)
) STRICT;

-- Did a child's owner run again after the child failed?
CREATE INDEX job_running ON job_transition(job) WHERE state = 'running';

-- Output belongs to one run, saved once with its finish: a reset never presents an
-- earlier run's output. A generation counts the job's restarts after a finish.
CREATE TABLE job_output (
  job INTEGER NOT NULL REFERENCES job(id),
  generation INTEGER NOT NULL CHECK (generation >= 0),
  -- Every capture the producer finished was admitted into the result.
  captures_complete INTEGER NOT NULL CHECK (captures_complete IN (0,1)),
  -- A successful inspection saves the target's view, already fitted for its caller.
  inspection INTEGER NOT NULL CHECK (inspection IN (0,1)),
  -- The tool's result, NULL when the run produced none ('null' is a literal null);
  -- referenced captures are emptied placeholders.
  result TEXT CHECK (result IS NULL OR json_valid(result)),
  PRIMARY KEY (job, generation)
) STRICT;

CREATE TABLE capture_kind (name TEXT PRIMARY KEY) STRICT, WITHOUT ROWID;
CREATE TABLE capture_detection (name TEXT PRIMARY KEY) STRICT, WITHOUT ROWID;

-- Streamed or offloaded bytes at one JSON Pointer. A row exists from reservation, so
-- partial output stays readable; an abandoned builtin capture deletes its row.
-- A reader may still hold the id after deletion, between reads of its chunks.
CREATE TABLE job_capture (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  job INTEGER NOT NULL REFERENCES job(id),
  generation INTEGER NOT NULL CHECK (generation >= 0),
  pointer TEXT NOT NULL CHECK (pointer = '' OR pointer LIKE '/%'),
  capture_kind TEXT NOT NULL REFERENCES capture_kind(name),
  -- What a finished text capture its schema declares as JSON holds.
  detection TEXT REFERENCES capture_detection(name),
  CHECK (detection IS NULL OR capture_kind = 'text'),
  UNIQUE (job, generation, pointer),
  UNIQUE (id, job, generation)
) STRICT;

-- first_line = newlines before byte_offset; chunks are contiguous from offset 0. A
-- capture's rows hold at most the saved-field limit: past it the bytes are in a file,
-- which is never part of the session and which nothing here removes. A row names its
-- bytes by their SHA-256.
CREATE TABLE job_capture_chunk (
  capture INTEGER NOT NULL REFERENCES job_capture(id) ON DELETE CASCADE,
  byte_offset INTEGER NOT NULL CHECK (byte_offset >= 0),
  first_line INTEGER NOT NULL CHECK (first_line >= 0),
  sha256 BLOB NOT NULL REFERENCES job_capture_body(sha256),
  PRIMARY KEY (capture, byte_offset)
) STRICT, WITHOUT ROWID;
CREATE INDEX job_capture_line ON job_capture_chunk(capture, first_line);
CREATE INDEX job_capture_chunk_body ON job_capture_chunk(sha256);

-- Chunk bytes, each distinct body once, kept while a chunk row names it. Apart from
-- blob, whose rows are written ahead of the records that reference them and are
-- never removed.
CREATE TABLE job_capture_body (
  sha256 BLOB PRIMARY KEY CHECK (length(sha256) = 32),
  data BLOB NOT NULL CHECK (length(data) BETWEEN 1 AND 1048576)
) STRICT;

-- The one removal of a body, for every way its last row goes: directly, or by
-- cascade from its capture.
CREATE TRIGGER job_capture_body_unnamed AFTER DELETE ON job_capture_chunk
WHEN NOT EXISTS (SELECT 1 FROM job_capture_chunk WHERE sha256 = OLD.sha256)
BEGIN
  DELETE FROM job_capture_body WHERE sha256 = OLD.sha256;
END;

-- Captures of a result's large parts, written ahead of the finish that references
-- them; the finish removes the row, so a row left is a finish that never committed.
CREATE TABLE job_capture_staged (
  capture INTEGER PRIMARY KEY REFERENCES job_capture(id) ON DELETE CASCADE
) STRICT;

-- A capture the session moved to a file in its host's spill directory as it passed
-- the limit, with what it counted; it has no chunk rows.
CREATE TABLE job_capture_spill (
  capture INTEGER PRIMARY KEY REFERENCES job_capture(id) ON DELETE CASCADE,
  path TEXT NOT NULL,
  bytes INTEGER NOT NULL CHECK (bytes >= 0),
  newlines INTEGER NOT NULL CHECK (newlines >= 0),
  ends_line INTEGER NOT NULL CHECK (ends_line IN (0,1))
) STRICT;

-- The route of the connection a run's operation ran over, outermost target first,
-- each as it was defined then: the machine that holds the files the run's output
-- keeps on its target, which are read only where the same route reaches. Only a run
-- that keeps such a file has rows, and one on the session host has none.
CREATE TABLE job_output_route (
  job INTEGER NOT NULL REFERENCES job(id),
  generation INTEGER NOT NULL CHECK (generation >= 0),
  position INTEGER NOT NULL CHECK (position >= 0),
  revision INTEGER NOT NULL REFERENCES target_revision(id),
  PRIMARY KEY (job, generation, position)
) STRICT, WITHOUT ROWID;

-- A file a run's target created in its spill directory, which the run's result
-- names: the session's own, read unasked on the run's route. Its path's components
-- as that target splits them, outermost first; file counts the run's files.
CREATE TABLE job_output_spill (
  job INTEGER NOT NULL REFERENCES job(id),
  generation INTEGER NOT NULL CHECK (generation >= 0),
  file INTEGER NOT NULL CHECK (file >= 0),
  position INTEGER NOT NULL CHECK (position >= 0),
  component TEXT NOT NULL,
  PRIMARY KEY (job, generation, file, position)
) STRICT, WITHOUT ROWID;

-- A capture whose job's target wrote the whole stream to a file in its own spill
-- directory, with what it counted and the stream's last bytes; its chunk rows hold
-- the stream's first bytes.
CREATE TABLE job_capture_written (
  capture INTEGER PRIMARY KEY REFERENCES job_capture(id) ON DELETE CASCADE,
  path TEXT NOT NULL,
  bytes INTEGER NOT NULL CHECK (bytes >= 0),
  newlines INTEGER NOT NULL CHECK (newlines >= 0),
  ends_line INTEGER NOT NULL CHECK (ends_line IN (0,1)),
  tail BLOB NOT NULL CHECK (length(tail) <= 65536)
) STRICT;

-- Captures the terminal document references; only these are complete results.
CREATE TABLE job_output_field (
  job INTEGER NOT NULL,
  generation INTEGER NOT NULL,
  capture INTEGER NOT NULL,
  PRIMARY KEY (job, generation, capture),
  FOREIGN KEY (job, generation) REFERENCES job_output(job, generation),
  FOREIGN KEY (capture, job, generation) REFERENCES job_capture(id, job, generation)
) STRICT, WITHOUT ROWID;
CREATE INDEX job_output_field_capture ON job_output_field(capture);

CREATE TABLE field_presentation (name TEXT PRIMARY KEY) STRICT, WITHOUT ROWID;

-- Fields of a saved result whose presentation is declared: by its schema, or
-- carried by a script's returned tool results.
CREATE TABLE job_field_presentation (
  job INTEGER NOT NULL,
  generation INTEGER NOT NULL,
  pointer TEXT NOT NULL,
  presentation TEXT NOT NULL REFERENCES field_presentation(name),
  PRIMARY KEY (job, generation, pointer),
  FOREIGN KEY (job, generation) REFERENCES job_output(job, generation)
) STRICT, WITHOUT ROWID;

CREATE TABLE job_finish (
  entry INTEGER PRIMARY KEY REFERENCES entry(seq),
  job INTEGER NOT NULL REFERENCES job(id),
  state TEXT NOT NULL REFERENCES job_state(name)
) STRICT;

CREATE TABLE exit_kind (name TEXT PRIMARY KEY) STRICT, WITHOUT ROWID;

-- How the process a finished run ran ended, where its result says: its exit code, or
-- the signal that ended it.
CREATE TABLE job_exit (
  finish INTEGER PRIMARY KEY REFERENCES job_finish(entry),
  kind TEXT NOT NULL REFERENCES exit_kind(name),
  value INTEGER NOT NULL
) STRICT;
CREATE INDEX job_finish_job ON job_finish(job);

-- Diagnostics retain typed terminal facts, never rendered errors.
CREATE TABLE diagnostic_operation (name TEXT PRIMARY KEY) STRICT, WITHOUT ROWID;

CREATE TABLE diagnostic_subject (name TEXT PRIMARY KEY) STRICT, WITHOUT ROWID;

CREATE TABLE diagnostic_site (name TEXT PRIMARY KEY) STRICT, WITHOUT ROWID;

CREATE TABLE diagnostic_effects (name TEXT PRIMARY KEY) STRICT, WITHOUT ROWID;

CREATE TABLE diagnostic_request_effects (name TEXT PRIMARY KEY) STRICT, WITHOUT ROWID;

CREATE TABLE diagnostic_cause (name TEXT PRIMARY KEY) STRICT, WITHOUT ROWID;

CREATE TABLE diagnostic_connection_fault (name TEXT PRIMARY KEY) STRICT, WITHOUT ROWID;

CREATE TABLE diagnostic_io_kind (name TEXT PRIMARY KEY) STRICT, WITHOUT ROWID;

CREATE TABLE diagnostic_path_role (name TEXT PRIMARY KEY) STRICT, WITHOUT ROWID;

CREATE TABLE job_finish_diagnostic (
  finish INTEGER PRIMARY KEY REFERENCES job_finish(entry),
  operation TEXT NOT NULL REFERENCES diagnostic_operation(name),
  subject TEXT NOT NULL REFERENCES diagnostic_subject(name),
  subject_path TEXT,
  subject_text TEXT,
  -- The subject may be an unsuccessful lookup of a job that does not exist.
  subject_job INTEGER CHECK (subject_job > 0),
  site TEXT NOT NULL REFERENCES diagnostic_site(name),
  location_target INTEGER REFERENCES target(id),
  location_workspace TEXT,
  effects TEXT NOT NULL REFERENCES diagnostic_effects(name),
  request TEXT NOT NULL REFERENCES diagnostic_request_effects(name),
  cause TEXT NOT NULL REFERENCES diagnostic_cause(name),
  connection_fault TEXT REFERENCES diagnostic_connection_fault(name),
  io_kind TEXT REFERENCES diagnostic_io_kind(name),
  io_code INTEGER CHECK (io_code BETWEEN -2147483648 AND 2147483647),
  io_detail TEXT,
  cause_text TEXT,
  cause_job INTEGER CHECK (cause_job > 0),
  -- A path that is not text, as its target's native bytes.
  cause_native BLOB,
  CHECK ((subject = 'job') = (subject_job IS NOT NULL)),
  CHECK ((site = 'execution') = (location_target IS NOT NULL)),
  CHECK ((site = 'execution') = (location_workspace IS NOT NULL)),
  CHECK ((cause = 'connection') = (connection_fault IS NOT NULL)),
  CHECK ((cause = 'io') = (io_kind IS NOT NULL)),
  CHECK (cause = 'io' OR io_code IS NULL),
  CHECK (cause = 'io' OR io_detail IS NULL),
  CHECK ((cause = 'unspelled') = (cause_native IS NOT NULL))
) STRICT;

-- Path facts retain caller order separately from the attempted subject.
CREATE TABLE diagnostic_path (
  finish INTEGER NOT NULL REFERENCES job_finish_diagnostic(finish),
  position INTEGER NOT NULL CHECK (position >= 0),
  role TEXT NOT NULL REFERENCES diagnostic_path_role(name),
  path TEXT NOT NULL,
  PRIMARY KEY (finish, position)
) STRICT, WITHOUT ROWID;

CREATE TABLE job_finish_image (
  finish INTEGER NOT NULL REFERENCES job_finish(entry),
  position INTEGER NOT NULL CHECK (position >= 0),
  blob BLOB NOT NULL REFERENCES blob(sha256),
  format TEXT NOT NULL REFERENCES image_format(name),
  file TEXT,
  PRIMARY KEY (finish, position)
) STRICT, WITHOUT ROWID;

CREATE TABLE job_delivery (
  entry INTEGER PRIMARY KEY REFERENCES entry(seq),
  job INTEGER NOT NULL REFERENCES job(id),
  -- A delivered child reply and the runtime message that carried it, if one did: a
  -- result a call read before a restart superseded it has none.
  source INTEGER REFERENCES message_commit(entry),
  notification INTEGER REFERENCES message_commit(entry),
  CHECK (source IS NOT NULL OR notification IS NULL)
) STRICT;
-- What a child told its owner, in delivery order.
CREATE INDEX job_delivery_job ON job_delivery(job) WHERE source IS NOT NULL;

-- A cancellation requested of a finished job that could still restart.
CREATE TABLE job_cancel (
  entry INTEGER PRIMARY KEY REFERENCES entry(seq),
  job INTEGER NOT NULL REFERENCES job(id)
) STRICT;

-- ───────────────────────── File changes ─────────────────────────

CREATE TABLE change_author (name TEXT PRIMARY KEY) STRICT, WITHOUT ROWID;
CREATE TABLE change_kind (name TEXT PRIMARY KEY) STRICT, WITHOUT ROWID;

-- Files on one target that the record `entry` names: those a job launched to change, or
-- those the host or a viewer changed.
CREATE TABLE file_set (
  entry INTEGER PRIMARY KEY REFERENCES entry(seq),
  target INTEGER NOT NULL REFERENCES target(id)
) STRICT;

-- Each path as its target resolved it, or as a call spelled it before it came back
-- resolved, in the order the record named them.
CREATE TABLE file_set_path (
  entry INTEGER NOT NULL REFERENCES file_set(entry),
  position INTEGER NOT NULL CHECK (position >= 0),
  kind TEXT NOT NULL REFERENCES change_kind(name),
  path TEXT NOT NULL,
  PRIMARY KEY (entry, position)
) STRICT, WITHOUT ROWID;
-- The distinct paths a session changed, read in path order for a diff of them.
CREATE INDEX file_set_path_by_path ON file_set_path(path, entry);

-- Files a job's invocation may change, journaled as it launches.
CREATE TABLE job_changing (
  entry INTEGER PRIMARY KEY REFERENCES file_set(entry),
  job INTEGER NOT NULL REFERENCES job(id)
) STRICT;

-- Files changed, by a job, the host or a viewer: a job's are those its launch named, as
-- the record that stands when it finishes names them; any other change names its own.
CREATE TABLE file_change (
  entry INTEGER PRIMARY KEY REFERENCES entry(seq),
  author TEXT NOT NULL REFERENCES change_author(name),
  files INTEGER NOT NULL UNIQUE REFERENCES file_set(entry),
  CHECK ((author = 'job') = (files <> entry))
) STRICT;
-- A person's saves, by when each was journaled: the latest, read as a session opens, and
-- those after the root agent was last told of them, read for its next request.
CREATE INDEX file_change_saves ON file_change(entry) WHERE author = 'viewer';
