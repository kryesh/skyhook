# Trust model

Who the server trusts with what, and what enforces each rule. Each rule is one sentence a
reviewer can try to break. Under it, **Enforced by** names the mechanism that keeps it: a
type, a check, or a row of the store, with its crate and module. **Not protected against**
says what the rule deliberately leaves open. Modules are `skyhook-server`'s
(`crates/server/src`) unless another crate is named. The guides describe how each part
behaves for its user: the [server](../guide/server.md), the [daemon](../guide/daemon.md), the
[tethered command line](../guide/tethering.md), [permissions](../guide/permissions.md) and
[execution targets](../guide/execution-targets.md). The [architecture](architecture.md#the-server)
says who owns what.

## Parties

| Party | Trusted with | Bounded by |
| --- | --- | --- |
| The operator and the server process | Everything in the data directory and the process: password and sign-in token hashes, every layer's configuration with its literal credentials, provider logins, and every session's journal, scratch directory and saved output. Every hosted session runs in the server process, whatever its root. | Nothing: whoever runs the server or reads its data directory holds all of it. |
| Admins | The system layer (its configuration, skills, instruction text and its providers' logins), every account's role, every local account's password, every enrolment token, every peer's listing, renaming, revocation and deletion, and the grants of system machines. | [AC-3](#accounts): no read of another account's data through their own sign-in. Admins can still act as any account. |
| Accounts | Their own layer, skills, instruction text, provider logins, sessions, clients and own machines, and the use of the system machines granted to them. They are trusted users, kept apart for privacy, not isolated as tenants. | Everything below. |
| Products | Compiled into the binary that builds the `product::Products` registry (`skyhook`), trusted as its own code. Their tools, hooks and tables run in the server process with their sessions. | They reach a root only through `skyhook::tool::RootFiles`, on the calling agent's capabilities. |
| Models | Nothing. Their output is untrusted, and so is everything they read. | Their session's mode, approval mode and place ([capabilities and approvals](#capabilities-and-approvals)). |
| Providers | Every request a session sends them: prompts, tool output, and the files read into either. | Their own login or key alone ([CR-5](#credentials)). |
| MCP servers | The calls a session's agents make to them. What they answer reaches the model as untrusted input. A process-backed one runs on the session's root as the root's user. An HTTP one is reached from the root, with header values the root reads. | [CF-1](#configuration-layers), [CA-3](#capabilities-and-approvals). |
| Machines and their daemons | The sessions rooted on them and everything those sessions read and run. A system machine is trusted by every account granted it, and an account's own machine by that account alone. | [The link](#the-link). The server decodes what a machine sends as protocol data, within the link's bounds. |
| Tethered command lines | Acting as their account: its own layer in full, its provider sign-ins, and the sessions they root in their directory. | [SV-2](#sessions-and-viewers): no other session of the account, no configuration change, no session deletion. |
| Browsers | A sign-in's cookie. | [SI-4](#sign-in): no change, and no display connection, from another origin. |
| The reverse proxy | TLS, WebSocket upgrades, rate limiting, and every byte that crosses it in the clear. | The server reads no forwarding header the proxy adds. It takes its origin and the URL peers prove themselves to from `SKYHOOK_PUBLIC_URL` alone (`settings::PublicUrl`). |
| Targets over SSH and WinRM | What a session runs on them, as the configured user. | Authenticated by host key against the origin user's `known_hosts`, or by certificate as `tls` says. A WinRM target with `tls: insecure` or `off` is not authenticated. |

## Accounts

**AC-1. An account reaches only its own sessions.** It lists, opens, joins, resumes, reads
(statistics, outlines, pages, job output) and deletes its own. Another account's session, an
admin's included, is answered as one that does not exist.

- **Enforced by:**
  - Every session query names the asking account in its SQL (`sessions::index::{find, list, mark, mcp}`).
  - A display connection is served by a host made for its one caller (`sessions::Front`), over the `OpenSessions` the server holds for that account alone (the `Server`'s `held` map, keyed by `AccountId`). No other account's open session is there to join.
  - The library reads saved sessions only from what the host lists (`Host::kept`).
  - A scratch session's paths stay inside its own scratch directory ([CA-4](#capabilities-and-approvals)).

**AC-2. An account reads and changes only its own configuration layer, skills, instruction text
and provider logins.** Only an admin reads the system layer's rows, and no admin reads
another account's.

- **Enforced by:**
  - `account::Caller::leave_in` takes an admin's leave for the system layer and the caller's own for a user layer.
  - `AccountId::owning` scopes every statement on a layer's rows to one account, or to none for the system.
  - An account's skills are the directory `users/<id>/skills` (`layer::Layers::skills`).
  - A provider login is a row of its entry: `provider_login.entry` → `named_entry` → `document.account`.

**AC-3. Being an admin adds no read of another account's data and no use of a machine.** An
admin's own sessions, layer and machines are like any account's.

- **Enforced by:** [AC-1](#accounts) and [AC-2](#accounts). `link::Links::usable` has no role term.
- **Not protected against:** an admin can become any account.
  - It can set a local account's password and sign in with it.
  - It can make any account's enrolment token (`POST /accounts/{name}/enrolment-token`) and register a client with it. That client acts as the account: it reads the account's own layer with its credentials (`display::Account::Configuration`), signs its providers in, and roots sessions that run on the account's configuration.
  - With the same token it can enrol a daemon as one of the account's own machines.

  The account can see each of these: its sign-ins end, its token stops enrolling, and a new peer is listed. Nothing prevents them, because admins are trusted.

**AC-4. Deleting an account removes everything the store keeps of it in the transaction that
commits the deletion.** That is its password, OIDC identity, sign-ins, enrolment token, clients,
own machines, grants, its sessions' records, its layer's rows with their provider logins, and
its instruction text. Once its open sessions have closed, the server removes `users/<id>/`:
its skills, journals, scratch directories and saved output.

- **Enforced by:**
  - `ON DELETE CASCADE` from `account` throughout `store/system.sql`.
  - `Server::delete_account`, whose close ends what the account held on any root ([removal](#removal)).
  - `Layers::forget`, and `Server::finish_deletions` for a server that stopped between the commit and the files.
- **Not protected against:** whatever the account's sessions left on machines stays there: workspace files, and saved output and skill copies in the daemon's or terminal's user cache directory. On a system machine, every account's sessions there can still read them ([KL-2](#known-limits)).

## Configuration layers

**CF-1. Nothing an account's layer defines starts a process in the server process.**

- **Enforced by:**
  - A session is rooted in the server process only in the scratch place. There, `sessions::scratch::place` drops every target and every MCP server whose process the root would start (`skyhook::mcp::McpServerConfig::starts_process`: a `stdio` server, or an HTTP one with a command to start).
  - An opening that names one of those servers is refused (`skyhook::launch::Launch::selecting`).
  - Only a product whose `Rooting` is `Scratch` is opened there (`display::local::Sessions::offered`, from `sessions::Viewing::kind`). Such a product's modes hold no `exec` or `targets`. The chat product's capability type has neither (`skyhook_chat::ChatCapability`), and its configuration edit makes its one mode the configuration's only mode (`ChatSettings::install`), so no mode an account defines runs there.
  - An account's credentials are values, never commands ([CR-1](#credentials)).
  - Skills and instruction text are read, never run.
- **Not protected against:**
  - The system layer's provider credentials are read in the server process wherever its sessions run, the scratch place included: a provider's key or header that the system layer writes as a `command` runs that command there as the server's user, and one that names an environment variable or a file reads the server's ([CR-1](#credentials)). Where each other credential is read is [CR-2](#credentials)'s. The system layer is trusted.
  - The `Rooting::Scratch` rule is stated, not checked: a product rooted there is trusted to give its modes neither capability.
  - An account's layer makes the server process connect where it says ([KL-1](#known-limits)).
  - Every hosted session's scripts run in the server process, in a JavaScript isolate with its own heap limit (`skyhook::tool::javascript`). Their tool calls go through the session's admission like any other call.

**CF-2. A session on a machine or in a terminal's directory is handed the account's effective
configuration whole, the system layer's entries included.** So whatever a system entry starts
runs on that root: a `stdio` MCP server, a target's `command` credential, an SSH `ProxyCommand`.

- **Enforced by:** `Server::configured` narrows the configuration only for `PlaceKind::Scratch`.
- **Not protected against:** the system layer can run processes on an account's own machine and in its terminal's directory. Accounts trust the system layer.

**CF-3. A product's settings that its `Settings::WRITER` gives to the system layer are written in
the system layer alone.** The chat product's settings are such settings.

- **Enforced by:**
  - `config::document::Document::place` refuses the row in an account's layer (`Misplaced::Layer`) before anything is decoded or written.
  - `skyhook_chat::ChatSettings` sets `WRITER = Layer::System`.

**CF-4. A change to a layer is kept only if what it makes decodes.** A system change must
decode as the system layer alone. An account's change must decode as the account's layer over
the system's, as the same transaction reads it. A system change is never refused for what an
account's layer lays over it.

- **Enforced by:** `config::Configs::change`, run in the one turn at the system store that every layer change takes (`layer::Layers::turn`). The system layer cannot change between the check of an account's change and its write.
- **Not protected against:** a system change can leave an account's configuration refused. The account is told so when it asks a product's catalog, with the refusal opening it would get, and at its next change.

**CF-5. An account reads of the system layer only the names of its entries and what its sessions
run with.** It never reads a system provider's API address, a credential, or a system row's text
through the configuration API or a refusal, nor a credential's source through a failure to read
it: such a failure names no source to anyone.

The account's catalogs and sessions carry these parts of the system's entries:

- each model's provider and alias, served model name, context size, and whether it takes images;
- each mode's capabilities;
- each MCP server's name, the capabilities it needs, and whether it starts on;
- each system target's settings other than its password: host, user, port, workspace, origin, via, the kind of authentication, TLS and KDC. The model sees them through the `targets` tool, and the journal records them;
- the system's instruction text and skills, in full;
- whatever a system mode's instructions or the chat product's settings write into a system prompt.

Each of these is something a session runs with, or something its model reads.

- **Enforced by:**
  - `config::Hidden::shown` writes every system row with no value in the composed configuration (`display::Account::Configuration`, a tethered `dump config`).
  - `launch::Backends::Of` holds the account's own providers alone, so `display::CatalogModel::backend` is none for a system provider.
  - A refusal of an account's change carries the layer, row, line and column, and the checks' messages, which name entries (`config::document::admit`).
  - A failure to read a credential, whoever wrote it and whichever machine read it, says only that it could not be read (`skyhook_worker::secret::ResolveError`), and a value no header can carry only that (`ValueProblem::InvalidHeaderValue`); each path frames that with its entry alone, never the field or header: ``provider `sys` could not be initialized: its credential could not be read`` as a session opens, `Authentication: its credential could not be read` as a request needs it, `MCP its credential could not be read`, and ``connect db failed: target `db`: its credential could not be read``.
  - A configured target's password is held as `skyhook_config::target::Password::Configured` (`skyhook::target::config::split`).
- **Not protected against:** what a system provider's service answers is told whole, as an account's own provider's is: a service that names a masked key or an internal address in its errors tells the account so.

## Credentials

**CR-1. An account's layer holds every credential as its literal value.** A credential that
names an environment variable, a file or a command is refused where it is written and at every
launch.

- **Enforced by:**
  - `skyhook_worker::secret::Credential`'s decode refuses those three sources wherever `skyhook_base::decode::Context::reach` gives `Reach::Document`.
  - A value an account's layer writes gets `Reach::Document` whenever the server decodes with `Reach::Document`. It does so on every write (`config::document::Document::decode`, `Hosted::admit`) and at every launch (`config::Configs::effective`, through `config::document::configuration`, and the product's settings in `Server::configure`).
  - A value with no layer stamped counts as the user's (`Layer`'s default), so a missing stamp narrows what is allowed rather than widening it.
- **Not protected against:** the system layer may name any source. A system provider's key or header, and a system HTTP MCP server's header in the scratch place, are read in the server process with its environment, files and user: a `command` among them runs there, for a chat session too ([CF-1](#configuration-layers), [CA-5](#capabilities-and-approvals)).

**CR-2. Each credential is read where its connection starts, and nowhere else.**

| Credential | Read |
| --- | --- |
| A provider's key or header | In the server process. |
| A target's password, key passphrase or WinRM credential | On the machine that starts the target's connection: the session's root, or the target its `origin` names. |
| An SSH key | As a path on that same machine. |
| An MCP server's header | On the session's root, once for its connection. |
| A credential of a target in a machine's own configuration file | On that machine. |

- **Enforced by:**
  - A credential crosses to its reader as a `Credential` description and is resolved there (`Credential::resolve`, which admits a file path by the reading machine's own rules).
  - MCP headers are resolved by the root operation `Exchange` (`skyhook-root`).
  - Providers run only in the library (`skyhook::provider`), which neither the daemon nor the shim links.

**CR-3. A credential crosses the link as a value only when it is written as one.** These cross
as values:

- a literal password, key passphrase or MCP header value, to the machine that reads it, each time its connection starts;
- a literal in a machine's own file, from the machine to the server and back;
- a `target_add` credential;
- an account's own literal credentials, to its own client when it reads its configuration;
- an enrolment token, from the peer to the server.

These never cross:

- a peer's private key;
- an SSH private key;
- a provider login, and a credential of the system layer's providers;
- the value of an `env`, `file` or `command` credential.

The [server guide](../guide/server.md#what-crosses-the-link) lists the same.

- **Enforced by:** [CR-2](#credentials). A key pair only signs ([LK-1](#the-link)).

**CR-4. A system target is part of an account's session only while every target its route
passes through is the system's too.** That covers its `origin`, every `origin` along that chain,
and every `via`, a system machine among them. When the account's layer, the root's own file or
a `target_add` redefines one of them, or a machine of the account's own has the name of a system
machine among them, that system target and every target routed through it leave the session.

- **Enforced by:** `skyhook::target::registry::rerouted`, derived from who defines each target on the route (`skyhook::target::Source`), whether or not the route holds. It applies:
  - as the session starts;
  - on every `target_add`, where the registry judges a candidate against the same derivation and leaves such targets out of everything it answers;
  - in the server's check of an account's layer over the system's.

  A resume of a session that once journaled a system machine's definition is guarded a second time: the registry leaves out a target whose route passes through one it left out (`skyhook::target::registry`'s `taken`), so a system target routed through that stale definition leaves the session even where the judgement would keep it.
- **Not protected against:** a system target whose connection starts at the session's root hands its credential to that root, wherever the session is rooted. That includes a machine of the account's own and its terminal's directory as well as a system machine.

**CR-5. Provider logins never leave the server, and each login belongs to the layer whose entry
defines its provider.** An account's entry with the same name as a system entry has its own
login.

- **Enforced by:**
  - Logins are kept in `provider_login`, keyed by the entry's row, and a session's provider reads and refreshes them through `logins::Logins::home` (`skyhook::provider::dialect::ConfigHome::Store`). Nothing reads the server user's own Skyhook directory or environment for a login.
  - The display and HTTP answers carry a login's state and expiry, never a token.
  - The browser flow's code exchange runs on the server (`Login::redeem`).
- **Not protected against:** every account's sessions on a system provider spend that one login's quota.

**CR-6. A login is kept only for an asker who may still sign the entry in, and only for an entry
still as it was when the sign-in began.**

- **Enforced by:**
  - `logins::store::Keeper::stands` in the turn that writes the login: the asker still stands (`account::Asker::stands`), and for the system layer's entry its account is still an admin, as that turn reads the role. A sign-in begun on a display connection asks on its holder's leave, not an admin's, so this role check is what keeps it.
  - The entry's text is bound to the sign-in (`logins::Defined`), and `config::Configs::change` forgets an entry's sign-in in the turn that changes the entry.

**CR-7. A session's journal records a configured target's password as configured, never its
value.** A `target_add` credential is recorded as given. No viewer is sent a configured target's
definition or credential; a `target_add` call's arguments, a literal password among them, are
shown as every call's are, in the approval prompt, the job view and the transcript.

- **Enforced by:**
  - `skyhook::target::config::split` and `Password::Configured`. A target of a root's own file is a configured target.
  - `SessionStarted` and `TargetsUpserted` name only the target revisions they pin (`SessionEvent::pins`); the definitions are saved beside them (`Plan::defining`) and read only by the session's target registry.
- **Not protected against:** the data directory holds credentials unencrypted: the layers' literal values in `system.db`, provider logins as their dialects' bytes, and `target_add` credentials in journals.

## Capabilities and approvals

**CA-1. Nothing a front end sends widens what a session may do.** An opening names a product,
a place, a model, one of the modes the host offers, an approval mode and MCP servers, and
never a capability to grant. When it creates a session it may name capabilities to block,
which only take away and are the session's from then on: nothing an opening of it sends
changes them. It may open a session nobody attends, which asks nobody: under the approval
modes that runs as `allow` does, which an opening may choose already, and where the host's
policy decides the approvals it changes nothing. Each field is checked against what the host
offers that account.

- **Enforced by:**
  - `display::Opening::New` names capabilities only in what it blocks, a `ModeCapabilities`, which holds what a mode may list and never `interactive`; `launch::startup::Startup::new_session` refuses one its product does not declare, by the rule a mode's list is admitted by (`UnknownCapability::among`). `Opening::Resume` names none. `Startup::new_session` and `Startup::reopen`, through which every launch is prepared, the command line's own and each the server hosts, remove a new session's blocks, or the ones a kept session's journal holds (`SessionStore::blocked`), from every mode of the configuration before admitting it, so no agent of the session is granted one. A new session's start journals them (`SessionEvent::SessionStarted`). A session already open is joined as it runs.
  - An opening that says nobody attends (`Attendance::Batch`) gets no prompt channel, so no question handler and no `interactive` in its ceiling ([CA-2](#capabilities-and-approvals)), and no approval mode (`Launch::create`, `Launch::new_approvals`).
  - `display::local::Sessions::create` refuses a product, or a kind of place, that the connection does not offer (`Sessions::offers`), and a draft's catalog is refused alike.
  - `Launch::selecting` refuses a model (`LaunchError::UnknownModel`), mode or MCP server that the launch's configuration does not hold, and an approval mode where the launch's approvals are not a choice (`Launch::new_approvals`, which the catalog reports too), and the harness refuses a mode its configuration does not define as it applies it (`skyhook::agent`'s `SessionRuntime::applied`, `HarnessError::UnknownMode`).
  - A machine place is checked against `Links::usable` (`sessions::machine::root`).
  - A scope form's answers are admitted only as the form offers them.

**CA-2. A session may do only what its mode's capabilities grant.** A mode's list is exact.
Approvals never add to it. The session's ceiling is what the modes its root can run in grant,
with `interactive` only where someone can be asked; no host or front end configures it. A
child agent's capabilities are narrowed further by the ceiling and the delegation depth.

- **Enforced by:**
  - The capability gate of `skyhook::tool::executor::ToolExecutor`, under the ceiling the session computes as it opens (`SessionRuntime::build`, `Mode::ceiling`): every capability of the configured modes the root runs in (`RootMode::runs_in`; `Launch::create` fixes a new batch job's root in the mode it was launched in), and `interactive` only where the harness has a question handler, which `Launch::create` gives only an attended opening.
  - A resumed agent's journaled grants, narrowed under the live ceiling and the depth it has left (`skyhook::agent`'s `resumed_grants`).
  - The root's mode, read from the live configuration and applied again at each prompt (`SessionRuntime::mode_change`), never taken from the journal: a mode narrowed in the configuration narrows the sessions made before it.

**CA-3. In `ask`, some calls run unasked and the rest wait for a viewer's answer; in `allow`,
every call the capabilities grant runs unasked.** In `ask`, reads, agent operations and writes
inside a workspace run unasked. Commands, network requests, target connections and changes,
host capabilities, and other writes wait. A call to an MCP server's tool waits for exactly the
capabilities its server's entry lists that ask.

- **Enforced by:**
  - `skyhook::interaction::policy::HostApprovalPolicy` and its `requires_prompt`, for a session on a machine or in a terminal's directory (`launch::Approvals::Mode`).
  - The open session holds the mode in memory. A new session starts at the mode its opening names or the configuration's `default_approvals`, a loaded one at `default_approvals`, and any viewer switches it (`display::SetApprovals`).
- **Not protected against:**
  - In `ask`, a read is never asked, wherever its path resolves. On a system machine a session reads whatever the daemon's user can, including the daemon's key and other accounts' workspaces.
  - Switching to `allow` also allows every approval already pending.

**CA-4. In the scratch place, a call is admitted only for paths inside the session's own scratch
directory, plus reads of the skill directories it is offered, whatever the mode says.** Paths
count as the root resolved them. Nothing reaches a target or a route, everything admitted runs
unasked, and no viewer switches this.

- **Enforced by:** `sessions::scratch::Confinement`, the place's one policy. The account's sessions directory and the offered skill directories are made canonical. `sessions::scratch::place`, which `Server::configured` calls for every scratch place in an exhaustive match on the kind of place, narrows the configuration and installs the confinement together, as the `launch::Approvals::Policy` that `startup::Startup` requires of every launch. A session created or resumed there is under it whatever its opening names: `SetApprovals` refuses to switch it, and an opening that names a mode is refused.
- **Not protected against:** a fetch reaches any address ([KL-1](#known-limits)).

**CA-5. A chat session starts no process that an account or a model chooses.**

- **Enforced by:** [CF-1](#configuration-layers). The chat product's `Rooting::Scratch` means it is opened in no other place, and [CA-4](#capabilities-and-approvals) holds for every call it makes.
- **Not protected against:** a credential the system layer writes as a `command`, for a provider or an HTTP MCP server, runs in the server process as a chat session reads it ([CR-1](#credentials)).

**CA-6. A session nobody views keeps doing what its mode grants and its approvals admit.**
Anything that asks a person waits for a viewer, with no time limit. A session in `allow`, a
session its opening says nobody attends, and every session in the scratch place, ask nobody.

- **Enforced by:**
  - `display::local::OpenSessions` closes a session only once it has neither viewers nor work under way.
  - Whether anyone attends a session is its opening's (`Opening::attendance`), which `Launch::create` gives a prompt channel only where someone does.

## What a model is told

**MO-1. A model is shown nothing its session cannot use.** Targets left out of the session, MCP
servers the session was not opened with, and models and modes its agent may not choose for a
child are absent from its tools, their schemas and its prompt.

- **Enforced by:**
  - `sessions::scratch::place`.
  - `skyhook::target::registry::rerouted`, and the registry leaving such targets out of every answer.
  - `Launch::selecting`: only the MCP servers the opening names are started.
  - `skyhook::agent::child`: the agent tool offers only hinted models, and hinted modes within what the agent holds.
- **Not protected against:** a machine hidden, revoked or withdrawn while a session is open stays in that session's listing until the session is next opened; calls on it are refused.

**MO-2. Nothing a provider says reaches a model.** A parent whose child's provider failed is
told the failure's class alone.

- **Enforced by:** the one rendering of a child's failure (`skyhook_display::session::TurnFailure::told_parent`: `the child's model request failed: {class}`).
- **Not protected against:** a child whose model declined to respond is told to its parent with a bounded excerpt of the text that child's response showed (`skyhook::agent::turn`), which is the child model's own output, a refusal field its response carried included.

**MO-3. A failure the model reads about its root states no remedy and names no account or
machine.** The person reads the full reason: of a machine the account owns or was granted, that
it was revoked.

- **Enforced by:** `skyhook::remote::Reason::model`, beside the person's text, as `link::Unreachable` implements it.
- **Not protected against:**
  - What a model reads (files, fetched pages, tool and MCP output) can steer what it does next. The only boundaries are [CA-2](#capabilities-and-approvals) to [CA-4](#capabilities-and-approvals).
  - What a target host or a machine's daemon writes into a connection failure reaches the model as it is: SSH's standard error with the server's banner and PAM messages, keyboard-interactive prompts, and WinRM fault text. A daemon relays any text there.

## The link

**LK-1. A peer is whoever holds its private key.** Every connection of a link is admitted by an
Ed25519 signature over the handshake's tag, the server's URL as the peer was configured with
it, the endpoint's purpose, the versions the peer speaks, and a nonce the server made for that
connection.

- **Enforced by:** `skyhook_link::handshake` (the server compares nothing secret), `link::Links::admit`, and `Links::decide` in `link::enrolment`.
- **Not protected against:** the server has no key of its own. A peer authenticates the server only through TLS on an `https` URL ([LK-6](#the-link)).

**LK-2. A key is one peer, of one kind and one owner, until that peer is deleted.** A revoked
key is refused whatever token comes with it.

- **Enforced by:**
  - `peer.public_key` is unique across both kinds of peer.
  - `link::peer::Kept::of` decides by the stored row first, so a known key presented with a token enrols nothing new.
  - A revoked peer keeps its row until it is deleted.

**LK-3. An enrolment token stands until it is replaced.** The system's token enrols system
machines alone. An account's token enrols that account's clients and own machines. Each is
kept as its SHA-256. A new token replaces the old one, and a password change deletes the
account's.

- **Enforced by:** one row each in `system_enrolment` and `account_enrolment`, `link::enrolment::enrols`, and `account::end_other_ways_in`.
- **Not protected against:**
  - A token is not single-use and does not expire.
  - Whoever holds an account's token can enrol a client that acts as the account until the token is replaced.
  - Enrolled peers outlive both a new token and a password change. Whoever held a stolen password could ask for the account's token and enrol a command line or a machine with it, which a password change leaves enrolled: the account's holder lists its clients and machines and revokes any it did not register ([server guide](../guide/server.md#signing-in)).
  - Any current token also downloads the daemon (`http::auth::Downloads`).

**LK-4. From the commit of a peer's revocation or deletion, the peer is admitted nothing.** Its
handshakes are refused, every stream it carries is told how calls on it are refused, and no
session is newly rooted on it. A client's display calls are refused. Once what ran on the peer
has ended, its connections are dropped and it is told why.

- **Enforced by:**
  - `link::online::Online::close`, called in the turn that commits the change ([RM-2](#removal)).
  - `Kept::Revoked`, or an unknown key, in a handshake whose read follows the commit. One whose read came first is admitted, and then meets a check in a write turn: `Links::hold`'s status check before a control connection is held, `link::Sought::settle` in `Links::reach`'s turn before a stream is registered, with the `closing` its `Lent` carries read as each call starts, and `account::Asker::stands` in the turn that keeps a display connection (`Server::hold`).
  - `account::Asker::stands`, read by the display host's admission of every call.

**LK-5. A machine has one control connection.** A second daemon on its key is refused while the
held connection answers a ping within five seconds, and replaces it only when it does not. A
client may hold any number of control connections for a terminal, and the newest is asked for
the terminal's streams (`Online::terminal`).

- **Enforced by:** `link::online::Online::hold` hands a machine's held connection back as `Contested`. `link::Links::control` challenges it with `skyhook_link::Control::alive` (`CHALLENGE`) and refuses the newcomer with `Refusal::Connected`.
- **Not protected against:** a copy of a machine's key connects as the machine while its daemon is offline or silent ([KL-3](#known-limits)).

**LK-6. Plain `http` is warned of, not refused.** The server logs a warning at start when its
public URL is `http` and not on a loopback address. Over such a URL, everything on the link and
the API crosses in the clear.

- **Enforced by:** `settings::PublicUrl::is_plain`, checked in `run`. An `https` URL gives `wss`, with the server's certificate checked by the peer.

**LK-7. A peer of another link or protocol version than the server's is refused.** The versions
it stated are recorded until it next connects at the server's version. A display client of
another protocol version is told the server's, and its connection ends.

- **Enforced by:** the versions are signed in the proof ([LK-1](#the-link)), and `Links::decide` refuses with `Refusal::Version`, recording the versions in `outdated`.

**LK-8. A stream reaches only the session that asked its peer for it.** A stream connection is
matched by its key to a ticket the server issued for that key, and a terminal's sessions are
opened only on that client's own terminals.

- **Enforced by:** `skyhook_link::Tickets::redeem`, and `link::Sought::Terminal`, which carries the client's id.

**LK-9. A connection's unfinished messages are bounded.** It may hold at most 256 MiB, in at
most 64 messages, on the display wire and on the worker protocol alike, and reserves no more
than the ceiling while they are unfinished. A peer over either bound is disconnected.

- **Enforced by:** `skyhook_base::limits::Unfinished::CONNECTION`, held by the display wire's assembler (`skyhook_display::wire`) and the worker protocol's frames (`skyhook_worker::protocol::frame`), each of which counts the room it reserves, not the bytes it holds. The display wire grows one buffer for each message, doubling as far as the ceiling leaves room, giving back every message's spare room before it refuses a piece, and hands the buffer on whole. The worker protocol keeps each piece in room of its own, or of a few KiB that pieces of a few bytes share, so that no buffer is grown in place and leaves an unzeroed copy; it puts a message together once its last piece has arrived, in room reserved whole, each piece dropped as it is copied.
- **Not protected against:**
  - The bound covers the unfinished messages a connection receives, and nothing else: the replies the server queues for a display client that reads nothing, and how many calls and streams one connection holds at once, are not bounded ([KL-4](#known-limits)).
  - Before it is authenticated, a connection costs a task, the store reads of its key and of a token it presents, and a log line: only a token that enrols takes a turn of the system store's writer (`link::enrolment`). Nothing bounds how often a peer tries ([KL-4](#known-limits)).

## Removal

**RM-1. Every removal of a root that the server makes goes through one call:
`link::online::Online::close(scope, closure, why)`.** It closes (admits nothing new), drains
(ends running work), then cuts.

- **Enforced by:** module privacy. Only `close` cancels the cut of a stream a peer carries. A sign-in's display connection, which no peer carries, is cut by `Online::signed_out` for exactly the sign-ins a turn deletes ([SI-8](#sign-in)).

**RM-2. Admission ends at the commit.** A close that changes the store runs its first part in
the transaction that commits the change, before the commit: should the commit fail, the
sessions that part ended stay ended, and the peer stays enrolled, the grant standing or the
account there. A stream, a new session's rooting, or a viewer's call either comes before that
transaction and is ended by it, or comes after and meets the store's refusal.

- **Enforced by:**
  - Revoking, withdrawing a grant, deleting a peer and deleting an account each call `close` inside their write.
  - A new session is rooted in the turn that admits it (`sessions::Front::created`, `link::Sought::settle`).
  - `link::Links::reach` registers a stream in a write turn.
  - The two closes the store cannot record, the server's stop and a daemon's orderly stop, are held in memory while they last (`Held::stopping`, `Held::halting`). They refuse every stream, and end each session rooted in their scope as it is rooted.
- **Not protected against:** a resume is rooted after its launch, outside a turn (`sessions::Front::roots`). A resume whose launch read the store before a revocation, a withdrawal or a deletion committed, and that is rooted after that close ran, stays rooted, and the close does not end it. Each connection it makes meets `Sought::settle` and is refused, so nothing runs on the root, but its viewers are not told a closure.

**RM-3. Work in flight ends through each session's own path while the root still answers.**
Each session rooted in the scope shuts down as a quit shuts it down: a running call ends
cancelled, and a child agent is interrupted and can be resumed. Each session that holds a
stream in the scope through its targets cancels the jobs running on it.

- **Enforced by:**
  - `display::local::OpenSessions::end`, with the close's `Closure`.
  - `skyhook::remote::Closing`, told to each stream. On it, the remote manager starts no further call (`client::Taken`) and cancels the jobs running there.

**RM-4. No timer cuts a drain short.** Streams are cut, and peers taken as a whole are parted,
only once no session rooted in the scope is open and no session holds a stream there, or the
connection is lost.

- **Enforced by:** `Online::drained`, which waits on state. The link's own liveness tells a lost connection: 40 seconds of silence (`skyhook_link` `SILENCE`).
- **Not protected against:** a root that stays connected and answers pings but never finishes holds its close, and a server stop, indefinitely. Nothing new is admitted on it meanwhile.

**RM-5. A removal is answered once the change has committed, and the rest runs in a task the
server owns, whatever becomes of the request.** No such task starts once the server is
stopping.

- **Enforced by:** `Server::closing` and `Server::event`.

**RM-6. Each removal has one scope and one closure.**

| Event | Scope, closure | What is parted |
| --- | --- | --- |
| A machine revoked | its peer, `MachineRevoked` | The daemon, told it was revoked. |
| A client revoked | its peer, `Revoked` | Each terminal, told it was revoked, before its display connection is cut. |
| A grant withdrawn | one account's use of one machine, `MachineWithdrawn` | Nothing; the machine stays connected. |
| A revoked peer deleted | its peer, `MachineDeleted` or `ClientDeleted`, after `sessions::uproot` moved its sessions to `session_root_deleted` | Its connections. |
| An account deleted | the account, `AccountDeleted` | Its own peers, told they are unknown. Its display connections are cut once its sessions have closed. |
| The server stopping | every root, `Stopping`, after every session was told to stop | Each display connection is told, once the sessions it views have closed; then every connection. The data directory is released last. |
| A daemon stopping in order | its peer, `MachineStopped`, held in memory | Its connection, closed with no refusal, which the daemon awaits before it exits. |
| A terminal's last control connection lost | that terminal, `Left` | Nothing; each session it roots ends. |

- **Not protected against:** a second stop signal exits at once, and nothing above is guaranteed after it.

**RM-7. A connection to an SSH or WinRM target that a session made itself ends within a bounded
grace.** A stream a daemon or terminal lent ends only on its worker's acknowledgement, or on the
loss of its transport.

- **Enforced by:** the end grace in `skyhook::remote::client`, which applies only to connections the session made.

**RM-8. A root that is lost rather than closed cannot be asked.** Its calls fail with the lost
connection. The daemon's process for each session stops the commands it started when its stream
ends, however the daemon ends.

## Sign-in

**SI-1. A local password is checked against its Argon2id hash, one hash at a time.** A wrong
password, a name with no account, and an account with no password get the same answer after the
same work.

- **Enforced by:** `account::password::Hasher` and `Accounts::holder`.
- **Not protected against:**
  - The answers take the same work only while every stored hash carries today's cost (`account::password`'s `COST`): a hash is checked at the cost it carries and is not made again as its holder signs in, so after the cost is raised a wrong password for an older account answers sooner than a name with no account. The first admin's hash is the one the deployment gives (`SKYHOOK_ADMIN_PASSWORD`), at whatever cost it was made with.
  - With OIDC, a sign-in at the provider claiming a name an account has is refused as `name_taken`: whoever can sign in there and choose the name it claims learns that the name exists.

**SI-2. A sign-in is a random token that the store keeps as its SHA-256.** It lasts until it has
gone unused for 30 days, with no absolute limit; a display connection it opened records a use of
it once a day while it stands. Signing out, ending it from the holder's list of sign-ins, a
password change, going unused that long and the account's deletion each end it; a password change
ends every sign-in to the account but the one that made the change.

- **Enforced by:** `account::sign_in`'s `IDLE`, `Accounts::displaying`, and `end_other_ways_in`.
- **Not protected against:** a password change keeps the account's enrolled clients and machines ([LK-3](#the-link)).

**SI-3. A change asked on a sign-in changes nothing if, by the time its own transaction runs, the
sign-in has ended, or the route is an admin's and the account is no longer an admin.**

- **Enforced by:** `account::Leave::stands`, read first in every write. An admin's leave exists only from `Caller::admin`. The request extractors (`http::auth::{SignedIn, Admin}`) are the first check, not the last.

**SI-4. A cookie authorizes a change, or a display connection, only from the server's own origin.**
A bearer token is judged alone, whatever cookie comes with it.

- **Enforced by:**
  - `http::auth::Presented::admitted_for` checks `Origin` against the public URL's origin for every method that is not safe (any but `GET`, `HEAD`, `OPTIONS` and `TRACE`), and for every upgrade (`upgrading`).
  - The cookie is `HttpOnly` and `SameSite=Strict`, and on `https` it is also `Secure` with the `__Host-` prefix.
- **Not protected against:**
  - On a plain `http` public URL the cookie has no `__Host-` prefix: a sibling host can set one in its place with `Domain=`, and every service of the server's host receives it.
  - Cookies are not scoped by port: on `https` too, another service on the server's host, at another port, is sent `__Host-skyhook_sign_in`.

**SI-5. An OIDC answer finishes a sign-in only in the browser that began it, and only once.**

- **Enforced by:**
  - `oidc::flow::Flow`. The browser holds a random secret in a cookie named by the flow's `state` (`Lax`, ten minutes).
  - The `state`, nonce and PKCE verifier are each a labelled SHA-256 of that secret. An answer without the cookie matches nothing, and the ID token's nonce must be the flow's.
  - Every answer clears the cookie, and the provider spends a code once.

**SI-6. An ID token signs someone in only when every claim and the signature check out.** Its
issuer must be the configured one, its audience must hold the client (and name it as `azp` when
it holds others), it must not have expired, its nonce must be the flow's, and it must be signed
by an asymmetric algorithm that the discovery document advertises and the server accepts.

- **Enforced by:** `oidc::id_token` (`verify`, `check`) on `jsonwebtoken`. When the keys as last fetched do not verify a token, they are fetched once more.

**SI-7. An OIDC account is its identity at the provider, its issuer and subject, and is never
joined to an identity by name.** Its name is the verified email, else `preferred_username`, and
a name already taken refuses the sign-in. It never has a password. Where an admin role is
configured, its role follows the role claim at every sign-in, except that the last admin stays
one.

- **Enforced by:**
  - `oidc_identity`'s unique `(issuer, subject)`.
  - `password.kind = 'local'` and `Account::local`.
  - The identity is found or made, its role set and its sign-in written, in one transaction.

**SI-8. A display connection is admitted by a sign-in that stands at the upgrade and at the
start of every call, and ends as its sign-in ends.** Its streams end with it, and its client is
told why. It is ended too when its account is deleted.

- **Enforced by:**
  - `http::display` (`upgrading`) and `sessions::Front::admit`.
  - The connection is kept as a stream of its sign-in in the peers online (`link::online::Carries::SignedIn`), registered in the turn that admits it (`Server::hold`). Every sign-in the store deletes goes through one ending (`account::sign_in::end`): a sign-out, a password change (`end_other_ways_in`) and the letting go of idle sign-ins at a sign-in. It cuts the connections of exactly the sign-ins it deleted, in the deleting turn.
  - While it is open, the connection records a use of its sign-in each day only while the sign-in stands, and ends once it does not (`Accounts::displaying`): a sign-in that went idle while the host was suspended, or whose clock stepped forward, is ended by that day's record at the latest.
  - The connection's last message tells its client why it ended (`ServerMessage::Departed`, here `Refusal::SignedOut`), written after every frame of what was posted before it and followed by nothing (`skyhook_display::wire::Outbox::end`): a call that finished before the connection ends keeps its answer, posted ahead of the departure (`skyhook::display::serve`), and those still awaited then, and every later one, are refused with it.
  - An account's deletion ends its connections ([RM-6](#removal)), and a role change takes from a connection only what each call's admission reads again.
- **Not protected against:**
  - A call admitted just before its sign-in ends performs after it.
  - Nothing limits sign-in attempts or locks an account; rate limiting is the proxy's job. Password checks queue without bound, one at a time.
  - The OIDC provider is trusted to vouch for identity and for the roles it claims. Where it has no verified email, a `preferred_username` can take a name that no account has yet.
  - A stolen token works while it keeps being used.

## Sessions and viewers

**SV-1. No viewer holds a session open, and none owns it.** A session runs until it completes,
waits on a person, or loses its root. A viewer leaving, signing out or timing out stops, cancels
and refuses nothing.

- **Enforced by:**
  - The session's keeper in `display::local::OpenSessions` closes a live instance only once it has neither viewers nor work under way, decided under the lock a joining viewer takes.
  - What a session asks is held by the session's one prompt holder, not by a viewer.

**SV-2. Who may open a session depends on the connection.**

| Connection | Lists | Opens new | Resumes | Joins while open |
| --- | --- | --- | --- | --- |
| A signed-in front end | every session of its account, of every product | in the scratch place, and on a machine its account may use | sessions in the scratch place and on machines; a session whose root was deleted, to read it | any session of its account |
| A terminal | its own product's sessions that its client rooted in its directory | in its own directory | those sessions | those sessions |

- **Enforced by:**
  - `sessions::Front::resumed`, `Front::read` and `Viewing::kind`.
  - `sessions::index::list`, narrowed for a terminal by `session_client` (client and directory) and by product.

**SV-3. Every viewer of a session is equal.** Any viewer may prompt, edit or withdraw any queued
row, answer what the session asks (the first answer stands), interrupt, continue, cancel a job,
rename the session, switch its approval mode, or shut it down. A call naming what the session
does not have, such as an agent it never started, is refused to its caller alone: the session
runs on for every viewer.

- **Enforced by:** the journal writer's admission of each entry against the session's started agents (`skyhook::session::core`, `SessionError::NoAgent`), ahead of anything that could fail the journal; jobs, prompts and queued rows are looked up in the session's state by the operation that names them.

**SV-4. Only the account's holder deletes a session, through `DELETE /api/v1/sessions/{id}`.**
From the mark, the session is neither listed nor opened. An open instance is ended. The record,
journal, scratch directory and saved output are removed. Nothing on the machine or command line
it was rooted on is touched.

- **Enforced by:** `Server::delete_session` (in `sessions::delete`, with the mark in `session_deleting`), and `index::find` and `index::list` passing over marked rows. No display operation deletes a session.

**SV-5. A session whose machine or client was deleted can be read but never runs again.** Only
its account's signed-in front ends open it, and whatever would change it is refused before
anything is journaled.

- **Enforced by:** `session_root_deleted`, `sessions::index::Kept::Deleted`, and its root, `agent::Root::Gone` (`link::deleted`), which activation refuses before it prepares anything (`SessionHandle::running_on`): every call that journals, its title and a status note included, activates the session first. Its product tables (`session::ExtensionDb::write`) refuse every write while the session does not run, and a product sets a reopened session up only as the last step of its activation, which every call waits for.

**SV-6. A session on a machine its account may no longer use is listed without the machine's
name.** It is not opened until the account may use that machine again.

- **Enforced by:** the listing's join, which names a machine only for a peer of the session's account or a system machine granted to it, and `sessions::machine::root` through `Links::usable`.

**SV-7. No viewer outlives the instance it views.** Whatever closes an instance raises its typed
`Closure` once. Each viewer's stream ends with it, and each later call is refused.

- **Enforced by:** `display::local::OpenSessions`, `Missed::Closed`, and `Refusal::Closed` checked in `Viewer::call`.

**SV-8. A connection is told only that something of its own account's changed.** A change
notice names a kind (sessions, machines, configuration) and nothing else: no id, no content.
An account is told of its own sessions, of its own configuration layer and the system's, and
of the machines it may use.

- **Enforced by:** `notices::Notices::tell`, which tells the accounts named alone: a session's events its own account, a configuration change its layer's account or, for the system's, every account (`Configs::change`), and a machine's events the accounts its owner and grants name (`link::peer::users`, read by key for that machine).

## Machines as targets

**MT-1. A machine is a target only of the sessions of an account that may use it, and only while
it is visible and its daemon is not out of date.** Its own machines and the system's granted to
it, enrolled, not hidden and not out of date; the scratch place gets none, and a tethered
terminal is never one.

- **Enforced by:** `sessions::origins` (`Usable::read`, through `Links::usable` and `Machine::is_target`), handed to a session only where `Server::launch` roots it off the server process.

**MT-2. A session reaches a machine as a target by its id, admitted afresh at every connection.**
A machine renamed or remade never reaches a session that read another under its name.

- **Enforced by:** `Endpoint::Daemon` holding the id in the journaled definition, and `link::root::Sought::Target` settled in a store turn (`Among::Id` of the account, then hidden and revoked; an out-of-date machine is not online), its stream kept by the online set and closed by its closes ([RM-1](#removal)).

**MT-3. One name is one machine in a session, the account's own before the system's.** A system
target whose route passes through an account's own machine of the name leaves the session
([CR-4](#credentials)), so a system target's credential reaches only a system machine.

- **Enforced by:** `sessions::origins` choosing one machine per name, its source the owner's layer, and `skyhook::target::registry::rerouted`. The machine the session is rooted on is judged among the others as the machine it is (`Machines::root`, in `TargetRouter::configure`); only once the judgement has left out what it leaves out does its name, as an origin, mean the session's root.

**MT-4. A machine as a target is sent only what any named target is sent.** A root's own
operations go only to the session's root.

- **Enforced by:** the server's types alone: a connection to a target runs only the worker's operations, and only the root's connection (`ConnectedRoot`) runs a root's.
- **Not protected against:** a daemon cannot tell a target's stream from a root's, and serves every root operation on each (`skyhook_root::Operations`), `Targets` among them, which answers its configuration file's targets with their credentials.

**MT-5. A hidden machine is no target from the change on.** A new call on a stream a session holds
to it as a target is refused; what runs there finishes. Sessions rooted there go on.

- **Enforced by:** `Links::set`, which in the turn that hides it bars those streams (`Online::bar`, `Closing::Barred`), and `Sought::Target`'s settling, which refuses a hidden machine.

**MT-6. A target in the server's layers is written routed only through the layers' targets and
the machines its writer may name.** In the system layer the system's machines, in an account's
those it may use, hidden ones excepted; a `via` names an SSH target, never a machine.

- **Enforced by:** `config::document::Writing`, judging the entry with `skyhook::target::judged` over the layers' targets and `link::machine_targets`, in the turn that writes the entry.
- **Not protected against:** a machine renamed, revoked, withdrawn or hidden later, or a target the entry is routed through changed or deleted, leaves the entry as it is; the target is left out of each session, and reading the layer marks it with a `fault`.

**MT-7. Nothing of a machine the account may not use is told to its model.** A failure names
the target as the session knows it, and says neither whether a machine has that name nor whether
the account may use one. Of a machine it owns or was granted that was then revoked, the person
reads that it was revoked, and the model only that no machine of that name is available
([MO-3](#what-a-model-is-told)).

- **Enforced by:** `link::root::Unreachable`'s target texts (`Unavailable`, `Offline`, `Hidden`), and its model text (`Reason::model`), which tells a revoked target as `Unavailable`.
- **Not protected against:** a session keeps reaching a renamed machine under its old name until it next opens.

## Known limits

**KL-1. The server process has no egress filtering.** These reach whatever the server's network
reaches, internal addresses included:

- a scratch session's fetches;
- its HTTP MCP servers;
- every provider's `base_url` and `auth_url`, including those an account's layer names.

What a model reads on one page can steer what it fetches next.

**KL-2. Every account's sessions on a system machine run as one user, the daemon's.** Each can
read and change the others' workspaces, saved output and skill copies. The daemon's key is
readable by every session on its machine, so whoever may use a machine can connect as it
([KL-3](#known-limits)): grant a machine only to accounts you would give a shell as the daemon's
user ([daemon guide](../guide/daemon.md#the-machines-key)).

**KL-3. A copied key is the peer.** A copy of a machine's key connects as the machine while its
daemon is offline or does not answer within five seconds. It is then sent the streams of new
sessions there, and the credentials of the targets those sessions connect from it, until the
machine is revoked. A copy of a client's key acts as the account until the client is revoked. A
password change ends neither. The [server guide](../guide/server.md#machines) gives the
re-keying steps.

**KL-4. There are no aggregate limits and no rate limiting.** Nothing bounds an account's
sessions, concurrent scripts, disk use (skills, journals, saved output) or sign-in attempts.
The only bounds are each connection's limit on the messages it has not finished receiving
([LK-9](#the-link)) and each script's heap: nothing bounds the replies the server queues for a
client that reads nothing, or how many calls and streams one connection holds at once. A flood of password checks delays everyone's. A connection that has not authenticated
costs a task, store reads and a log line, and takes a turn of the system store's writer only
with a token that enrols.

**KL-5. Admins can act as any account** ([AC-3](#accounts)).

**KL-6. Plain `http` sends everything in the clear** ([LK-6](#the-link)): sign-ins, enrolment
tokens, literal credentials, and everything sessions read and run.

**KL-7. Data at rest is unencrypted** ([CR-7](#credentials)). A backup of the data directory
holds every credential the server keeps.

**KL-8. Every connection of an account is the account.** Any of its browser tabs, terminals or
clients answers every approval of every one of its sessions ([SV-3](#sessions-and-viewers)).

**KL-9. A system machine's own configuration file is given to every session rooted there,
whatever its account.** The `targets` in the daemon user's `config.yaml`, with their
credentials, are part of each such session.

**KL-10. The system layer runs on accounts' own roots** ([CF-2](#configuration-layers)), and a
system target's settings other than its password are visible to the accounts that use it
([CF-5](#configuration-layers)).

**KL-11. A product is trusted to keep the rules of the place it is rooted in**
([CF-1](#configuration-layers)). A product's root files are digested with no containment rule of
their own (`Digest`).
