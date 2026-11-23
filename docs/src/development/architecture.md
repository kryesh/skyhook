# Library architecture

The `skyhook` crate is the library. The terminal and batch front end is a host of that
library, not a separate agent implementation. Provider protocols, terminal interaction, and
local or remote execution meet at shared runtime boundaries.

See [embedding](embedding.md) for host API and replay contracts,
[remote transport and shims](remote-transport-and-shims.md) for execution transport, and
[jobs and agents](../scripting/jobs-and-agents.md) for delegation behavior.

## Crate layout

Each crate is `crates/<directory>`, and depends only on crates above it in this list.

- `skyhook-macros` (`macros`) and `skyhook-base` (`base`): generic primitives with no role of
  their own, each at one path, which every crate and host imports from `base` directly: enums
  spelled once (`NamedEnum`, and `Kinds`, which names a data enum's variants so a journal
  dictionary and the data it classifies cannot drift apart), checked newtypes, the size limits
  tools share, digests, and blocking work run off the async workers.
- `skyhook-media` (`media`): images, attachments and the content-addressed blob references the
  journal and providers record. It decodes in memory and touches no files.
- `skyhook-worker` (`worker`): the code that runs wherever tools execute. It holds the operations
  a tool call runs on a machine, each one call answering with typed facts, never rendered text;
  the facts a failure carries; the `Target` trait the host runs every operation through, on the
  session's own machine or over a connection; the protocol, and the loop that serves a set of
  operations over it; and the origin role, the SSH and WinRM streams a machine opens to further
  targets. It builds for Linux and Windows, and every platform difference stays inside it. For
  a browser only its facts build (job ids, paths, OS errors, platforms and what a failure
  carries); nothing that runs does.
- `skyhook-config` (`config`): what a configuration file's text says of its targets, as far as
  the file alone can say: the YAML reader that places every value where the file writes it,
  the target a file defines and what it is made of, the names of targets, each target's own
  checks, the definition a session holds of a target (its source and revision among it), the
  one implementation of the rules of a route through targets (`target::route`,
  which the library's registry builds its routes with), and a file's targets decoded and
  checked, each by itself and on its routes as a layer that may name what another layer
  defines is judged: a route reaching a target the file does not define is judged per
  session, any other fault laid at the target is refused. Deserializing a
  file's targets checks them as decoding does, so targets a peer hands over hold as a file's
  do. It also says where a user's configuration is kept: the configuration directories, most
  preferred first, and the `config.yaml` among them that every program reading it shares.
  Which targets a session takes, and every other part of the configuration, stays in the
  library. It links only the worker and `base`. For a browser only the YAML reader, the names
  of targets and machines and a machine's id build, and it links only `base`.
- `skyhook-root` (`root`): the operations only a session's root serves, beside the worker's: a
  process run for as long as a call lasts, an HTTP exchange whose response comes back as it
  arrives and whose header credentials the root reads, the SSH agent the root offers the
  processes it runs, the SHA-256 of files, taken where they are so that only digests leave
  the root, and the targets of the configuration file the root was given, as the machine
  decoded them when it started. It declares them with the worker's as the
  [set](remote-transport-and-shims.md#protocol) a root's connection carries, and holds the
  machine that performs them, in the session's own process or wherever a host reaches its
  root. It is built on the worker's primitives and linked by the library and the daemon, never
  by the shim: the crate graph is what keeps a root's operations out of every shim.
- `skyhook-link` (`link`): both ends of the [link](remote-transport-and-shims.md#links) between
  a server and the peers that connect out to it: a peer's key pair, the handshake that
  authenticates each of its WebSocket connections, and the control connection on which a server
  asks a peer for byte streams. It links only the worker and `base`, so a peer carries no
  session code.
- `skyhook-tools` (`tools`): the target tools as specs: each tool's schemas, its admission, the
  paths it resolves, the one operation it builds and how it renders that operation's events and
  end into its result, with argument validation, output captures and the one renderer of
  diagnostics, and where a call runs. It starts no operation and touches no machine. For a
  browser its diagnostics and their renderer, output presentation and where a call runs build;
  the tools, their arguments and their output plumbing do not.
- `skyhook-schema` (`schema`): the proc macro that builds the session journal's schema image at
  compile time.
- `skyhook-display` (`display`): the display interface as data both of its ends share: a
  session's records and the folds of them into what a viewer observes, the model-facing message
  and request types those records hold, job views, capabilities and permissions, the
  operations a front end sends with the reply each names, the catalog, the wire and its codec,
  and the client of sessions served at the other end of a connection. It performs nothing: how
  an operation is performed is the host's (`Perform`), and the remote client hands the work of
  its connection to its host to run. It builds for a browser whole, runtime code there kept
  out by target, and links `base`, `media`, the worker, the configuration crate and `tools`.
- `skyhook` (`skyhook`): everything that needs a session: the agent runtime, providers, the
  journal and its store, the tool catalog, policy and admission, the host-only tools, the target
  registry, the protocol client that connects to shims and deploys them, and the display
  interface as a host performs and serves it.
- `skyhook-security` (`products/security`), `skyhook-chat` (`products/chat`) and
  `skyhook-apps` (`apps`): two products and the front ends; see
  [products and hosts](#products-and-hosts). Each product is a crate of its own under
  `products`.
- `skyhook-server` (`server`): [the server](#the-server), a library and its binary. It links
  the library and the crates beneath it, the products it hosts and the link, never the
  applications.
- `skyhook-shim` (`shim`): the binary a remote target runs. Of the workspace it links only the
  worker and `base`, so the compiler keeps host-only code (the session database, providers, the
  agent runtime, the JavaScript engine, tool schemas and rendering) out of every shim.
- `skyhook-daemon` (`daemon`): the binary a machine runs to connect out to a server, the
  [daemon](remote-transport-and-shims.md#daemon). Of the workspace it links only the link, the
  root, the configuration crate, the worker and `base`, so it carries no host-only code
  either, and no display code.

A worker wire type that a tool's schema or the configuration's embeds, such as a command line or
a credential, derives `JsonSchema` in the worker beside its one definition, so its doc comments
there are model- and config-facing text written for every schema that embeds it; what differs
per use, such as whose shell runs a command, the embedding field says.

## Ownership boundaries

| Owner | Responsibility |
| --- | --- |
| `config::RuntimeConfig` | An admitted, immutable configuration generation. A selected model retains the configuration that admitted it. |
| `agent::Harness` | Configured models with their provider factories; policy and interaction handlers, configured tools, instructions, and modes, which with the interaction handler make the capability ceiling every session it opens runs under. |
| `agent::SessionHandle` / session runtime | One agent tree, its registry and jobs, target routing, MCP connections, observation stream, and session store. |
| `AgentContext` | One agent loop's projected history, request settings (its `ModelContext`), and owned provider context. |
| `provider::ProviderContext` | Conversation-scoped provider resources and one-attempt model invocations, not authoritative conversation history or retry policy. |
| `tool::executor::ToolExecutor` | Shared admission, routing, authorization, and supervised execution for model and script tool calls. |
| `session::SessionStore` | Durable events, content-addressed blobs, and saved job outputs and captures. |
| `display::Sessions` / `display::Viewer` | The sessions a launch has open, in this process or another serving them over a connection, and one front end's view of one of them: the catalog, the saved sessions, the reads of a session's history, grants and product pages, and the commands a front end sends it. |

A session's isolated runtime state does not imply filesystem isolation. Execution locations
select machines and workspaces; tools still operate on those machines' files.

## Products and hosts

Products are libraries; the applications are one package of front ends over them.

```text
skyhook            core library: the configuration type, the product API (skyhook::product),
                   launch, approvals and the plain Skyhook product
  ↑
skyhook-security   the security product, on the library crates alone
skyhook-chat       the chat product, on the library crates alone
  ↑
skyhook-apps       the terminal, command line, configuration files and batch jobs; the
                   skyhook and skyhook-security binaries
skyhook-server     the server, hosting skyhook, skyhook-security and skyhook-chat
```

A product implements `skyhook::product::Product`: a `Profile` (host name, display name,
capabilities, whether the root's mode is fixed, where its sessions may be rooted, and what its
root cannot run without, which no session of it may block), the
schema of its sessions, its `Settings`, which a host stores and hands in decoded, what one
`Launch` chooses beside them, a
configuration edit applied before admission, and a `SessionFactory` that prepares each of its
own sessions, may ask for a scope form before the first message, whose answers the launch
admits only as the form offers them, whichever front end sent them, and reads its saved
sessions as pages without opening them: one page of them all, and one saved session as one of
its views shows it. The settings' type says which of their maps layer by name
(every top-level map of named entries) and the least trusted layer that writes them
(`Settings::WRITER`), and the settings say what their parts refuse of each other, so every
host layers and checks them alike. Any host can serve it.

Where a product's sessions may be rooted is its `Rooting`: in a workspace (a front end's own
directory, or a machine's), as the plain and security products are, or in no workspace, in
its host's scratch place, as the chat product is. A host offers a product, and opens it, only
in the kinds of place it may be rooted in. A product rooted in the scratch place runs in its
host's process, so its modes hold no capability that starts a process or reaches a target:
the capability type its settings decode into guarantees it, and the host adds no check of its
own. Which paths, targets and MCP servers a scratch session reaches is the host's to decide.

A host that serves several products holds each as a `product::Hosted`, which every `Product`
is, in a `product::Products` registry keyed by host name. Only the binary that builds the
registry names a product; whatever asks for one by name is answered with it or with an
`Unhosted` refusal naming what is hosted.

Core's `launch` module is what any front end opens sessions with: the product's edit of the
configuration the front end hands in (the library's `Config`), the launch of each opening
(`startup::Startup::new_session` and `Startup::reopen`: what the session blocks, the
opening's for a new one and its journal's for a kept one, removed from every mode; then
root-mode admission, model and mode selection by attendance; and a draft, new session or
reopen refused, as `Refusal::Required`, where the root's grant in its mode, after the blocks
and the delegation depth, lacks what the product's root cannot run without), the approval
policy and each
session's approval mode, and the prompt channel to whoever attends a session
(`interaction`), and prompt attachments.
It takes values, never the paths to read them from; the
front end keeps any remembered choices, names the directory the sessions are kept in, and
supplies what a session runs on (`launch::Hosting`), none of which the library finds itself:
the root, the host's skills and instructions, the shim catalog, the spill directory and the
machines it links that a session may use as targets; how calls are approved it says as it
prepares each launch (`launch::Approvals`), so each catalog says it too. What belongs to the workspace, its instruction
file and its skills, a session reads through its root with the operations its tools run there,
never from the core's own disk; the `targets` of the configuration file its root was given,
the root hands over as it decoded them when it started, and the session judges them beside its
host's targets as it judges any later layer. One reader serves each kind
wherever it is kept: an instruction file or a skill of the host's is read with the same
operations on the host's own machine. A skill of the host's is on the root only while the root
is the host's machine. On a root over a connection, the `skill` call that asks for one brings
the session's copy on the root in step with the host's directory first, and reports the copy's
path: `skills/<session>/<name>` in the Skyhook cache directory the root reports among its
facts, laid out by session as `spill` is. It uses the operations the file tools run there: a
listing, `Digest` on both sides for files both hold, `Remove` for what the host does not hold,
and `Write` with the host's file's permission bits for each file that differs; `CreateDirs`
with a private mode makes or checks the session's directory of copies as a spill's is before
any of those, so no other user reaches a copy whatever its bits. The
checks that a skill can be kept file for file on a Windows root, among its entries and beside
the copies of the host's other skills, are the host's, from the names and the root's platform.
These are the session's own operations on its root, as a spill is, so they create no job and
ask nobody.

A session's root is where its root agent works (`agent::Root`): a directory of the host's own
machine, served in the session's process, or a machine the host reaches with a
`remote::RootConnector`, which hands over a byte stream to a worker serving a directory there.
Nothing else tells the two apart: an agent on either has the same tools, and everything it is
told of its surroundings, its workspace, operating system, shell and time zone, its
workspace's instructions and skills, is what its root reports and holds. A root over a
connection is reached when a session is created on it, and from then on by the work that needs
it: a call on the root, a read of a file kept there, a mode its root agent enters, and the
first work of a session reopened on it, which reads the workspace's instructions and skills
then. Viewing a reopened session,
renaming it, recording a status and cancelling a job reach nothing, unless the root agent
never made a request, whose prompt its activation then renders. Work that needs the root
waits while the connector connects, and fails with the connector as a call fails with a target
that cannot be reached.

A session gets the configured MCP servers its `Opening::New` names, which `Launch::selecting`
admits against the launch's configuration as it admits the mode: a name the configuration
does not hold is refused, so a host that withholds a server from a place withholds it from
every opening there. A root runs in the modes its product's `RootMode` gives it, a fixed one
in its configured default alone: the catalog, a launch and the session hold that one set, so
another mode is unknown wherever it is named. A server's `default` (`McpDefault`) is decoded only by a host's own
layers; the server computes it per account, once the product has configured the launch, from
the account's `mcp_defaults`, then the entry's `default`, then on. A session's MCP servers run on its root, through the operations only a root serves
(`skyhook-root`), on a root in the session's process as on one over a connection. A server's
command is a process the root runs for as long as the session keeps its call open, in the
workspace there unless its entry names a directory, and each HTTP exchange with a server is
made from the root: on its network, with its proxy settings and trusted certificates, and with
the header values it reads from their configured sources, once for its connection, so a header
secret never reaches the session's process. The servers start as the session reads its
workspace from the root, which is when its tools are fixed. A root that cannot be reached
then is no server's failure: the work that needed the read is refused with the connection's
error, and the next work starts them. A server's command ends with the root's connection it
runs over: a server whose command ended so, a stdio server or an HTTP server the session
started, answers nothing until the session is reopened, while an HTTP server it started no
command for is reached over the root's next connection.

The SSH agent a command on the root is given is the root's too, asked of it with another of
those operations each time such a command starts: see
[authentication](remote-transport-and-shims.md#authentication).

A product's own files are its session's root's too. A product reaches them only through the
root's files (`tool::RootFiles`), which its tools and its session hooks are handed beside its
tables: paths resolved in the root's workspace, and files written, copied and removed there
with the operations the built-in tools run, plus the digests of files the root holds. They
are performed alike on a root in the session's process and one over a connection, and ask
nobody: a product's tool runs them on its caller's capabilities. A product keeps nothing but
its tables in the directory its host keeps the session in.

Core's `display` module is what a front end opens those sessions from, reads them through and
sends them its commands with; what crosses it, and the client of sessions served elsewhere, are
`skyhook-display`'s. Its two levels are `Sessions`, a launch as its front end sees it (a
catalog in place of the configuration, the saved sessions, the product's pages of them, and
the opening of one, which says whether anyone attends the session and, for a new one, what it
blocks), and `Viewer`, one viewer of one open session. A request to either is a
type naming its reply (`Operation`, in the display crate), performed by one generic `call`,
which in this process is the operation's own function (the library's `Perform` of it). `Sessions` keeps the sessions opened through it, so a session opened
again is joined, one session with two viewers, and one being shut down or closed is opened
afresh once its viewers have left. What a command decides is decided there, not in the front
end: continuing chooses what the root's turn takes of the front end's model and mode, a
status is journaled or handed back to be shown, and a product's page is read one at a time,
bounded, and sent again only once it changed. What a session asks whoever attends it, an
approval or an agent's questions, is held there too, one holder for each open session: every
viewer observes the prompts still asked, the first answer any of them sends is the prompt's,
and a later one is refused to its sender alone. The prompts any viewer queues for the
root's next request boundary are the session's: the root's facts keep them as rows, which its
observed activity lists for every viewer, and any viewer takes one back by its row until a
boundary claims it. A stop holds them for `continue` or a new prompt while the root's own turn
is stopped or any agent is held on a link an interrupt kept, read from those facts, not kept
beside them; a submission is told apart by the revision its sender had folded, against the
first publication that showed the stop. The terminal
and batch jobs open their sessions, read them, observe them, send their input and commands
and answer what they ask through it, and hold nothing of a session but its viewer. Renaming
a session is the terminal's own prompt, which the session never asks.

What crosses the interface is the display crate's types, each able to cross to another process
as itself through that crate's one codec (MessagePack, structs as maps of their field names),
so a front end elsewhere runs the same folds. Nothing in this process is encoded: the codec is
for a connection, and a value it decodes is checked as the type checks one it constructs.
What only this process can hold crosses as what another reads of it, as a journal failure the
session met crosses as the text it is told as. A request either level refuses is answered
with a `Refusal`: a typed reason with what a front end acts on as its data, worded once in the
display crate, which a front end shows as it reads or with a remedy of its own; what an
error's owner words itself (such as a product's refusal and a provider's or a file's error)
crosses as `Refusal::Said`.

Each level is `Local`, performed in this process, or `Remote`, performed by the process at
the other end of a connection; one match in each method chooses, and nothing that uses them
asks which. `display::local::Sessions` are launched by a `Host`: the front end itself, which
opens one launch's product in its own place, or a host such as the server, which launches
each session of a product in a place as it opens, keeps it, and admits every call of the front
end it serves. The sessions open for one host are shared by every `Sessions` over them
(`OpenSessions`), so a session is joined whichever of them opens it again. `OpenSessions` is
the one owner of their lifecycle: each session is being opened or live there, every move is
made under its one lock, its viewers are counted with it, and each live instance has one
task, its keeper, which alone closes it and lets go of it; that task, and the task a creation
runs in, are the owner's, which `stopped` awaits, and none is started once the owner has
stopped. A creation waits for its root only while its caller does: a session not yet made is
its caller's. An opening that lets go of its claim unpublished tells the host `closed`, as the
keeper does when an instance closes, so whatever the host registered as it opened the
session goes either way.
Whatever ends an instance, a viewer's `Shutdown` among them, raises under that lock why it
closes, a typed `Closure` held once beside it and never lowered, so where reasons compete the
greatest stands whichever came first (`Closure` is ordered, a deletion last): each viewer's
stream ends with `Missed::Closed` and each later call of it is refused with
`Refusal::Closed`, checked before any call of the viewer is performed, in this process or
from a connection; to look again a front end opens the session again. So a viewer either joins an instance that
stays live for it or waits only for that instance to close, and no viewer outlives what it
viewed. Every resume asks the host first (`Host::resume`), whether the session is open or
not, and again after any wait, and the host's answer holds every rule of who may view what:
it refuses it, lets it be joined only (`Resumed::Joined`, a session whose root that front end
does not serve), or says the product and kind of place it would be opened afresh in
(`Resumed::Reopened`). Joining an open session launches nothing; only a session found closed
has its launch run. Whether a closed session may be
opened again is its host's to say, with one exception the owner keeps: `delete` ends a session
as deleted, an opening of it publishing nothing, and refuses every open of it while the
`Deleting` it returns is kept, which a host keeps until it has no record of the session, so an
open its host admitted just before the deletion began cannot reopen it while it is removed;
nothing of it stays once that is dropped. `end` ends one session for another reason, and `stop`
ends every one and opens none from then on. No viewer holds a session, whatever its place:
one closes once it has neither viewers nor work under way, which its keeper decides under the
lock a joining viewer takes, so the unload is never seen as a stop. Its root going away is its
host's to tell, through `end`: a front end that is its own place's root stops each session
before it exits, and the server ends a terminal's own-place session once that terminal is gone.
A `Place` carries what it needs (a
machine's id and the workspace there); its kind, `PlaceKind`, is what a catalog offers and a
host's records spell. `display::serve` serves a process's `Sessions` over one connection and
`remote::Sessions::connect` is its client, both over any transport of binary messages the host
adapts, so neither crate holds a transport; the client hands its host the work of reading and
writing its connection, which the host runs and which ends once every handle to the connection
is gone or the connection is lost, with why the server said it ended the connection, where it
said so before the connection ended. A tethered terminal shows that reason, and the
lost-connection sentence otherwise. The display wire is its own protocol: one list of
each level's operations, from which the client's requests and the server's dispatch both
follow; a request, an opening among them, as its own encoding, decoded inside its call, so
one that does not decode is refused (`Refusal::Undecodable`) and the connection goes on; a
reply as its own encoding, decoded as the operation's reply where it was asked; and
frames that carry a message whole or in pieces, so no message is too large for a transport
and a large one holds back nothing else on its connection. A client names one product as it
connects, and the display interface's own number and the number of that product's session
journal are checked; a product the server does not offer is checked by the display
interface's number alone. Ends that differ do not talk. A viewer's updates are
forwarded with the lag of an in-process stream: a slow connection lags its own streams and
nothing else. The display wire and the execution protocol between a root and its workers
share no message type, no codec function and no connection; only the MessagePack library is
common to both.

The terminal's queue is what it has not given its session, which waits while delivery is
paused, failed on its way, or is being edited; a batch on its way, shown as being sent until
the session's rows show it; and what it gave, which is the session's, shown from the root's
activity and asked back by row to edit or remove. A batch refused on its way waits for
`/retry` where its rows were queued; what the session itself refused is never sent again and
goes to the composer, in the order it was submitted, once every batch on its way is answered.
Everything the terminal
tells a session and asks of its work, its notices, its queue's batches and withdrawals,
scripts, interrupts, continuations and activations, goes through one task, each request once
the one before it is answered. The interface performs one viewer's calls side by side, so only an answer orders
them, and each of those answers once its call took effect: nothing sent before an interrupt
reaches the session after it. A script the terminal started holds the root until the session
says how it ended, whatever the terminal observed or lost meanwhile; one that failed pauses
the queue. What the terminal still waits to start is not the session's yet, so an interrupt
takes it back in the terminal: a script that task has not yet reached, which is dropped, and
what a draft's session is being created for. Every interrupt while that session is created pauses the queue,
whatever was resumed since the last: the input it was created for returns to the queue's head,
a script is dropped, and the session opens to the queue as it then stands. The answers land as work on its event
loop: a batch the session took or refused, and what it gave back of a row asked back.

`skyhook-apps` (`crates/apps`) is the terminal application: the TUI, clap admission, `.env`
loading, the configuration files, batch jobs, the `auth`, `dump` and `stats` commands, the saved
UI state, termination signals and the embedded shims. It keeps a workspace's sessions in the
workspace's `.skyhook/sessions`, and supplies each launch the user's skills and instruction
file. Its two binaries each dispatch their own
command line, and the security binary adds its options, the name of its settings file
(`security.yaml`), its `runs` command and its look. `runs` prints the product's pages of a
workspace's saved sessions, read through the `Sessions` of the product configured as a batch
job there would be, which launches nothing to read them, with the generic plain-text page
renderer.

A terminal's drafts read one catalog, asked as it starts for a new attended session of its
product in its own place blocking what its command line blocks (`tui::app::Drafts`), and
an open session reads its own, from its viewer's facts. The command line's `--model` and
`--mode` are checked against the drafts' catalog before anything opens, and name what the
first session opens on; each later draft keeps them where its catalog offers them. A batch
job asks the catalog of its new session, nobody attending it, as it opens it, and checks
its `--model` and `--mode` against that. A draft's catalog lists every mode a new session of
its product may start in (`Launch::start_modes`); a session's own lists those its root runs
in (`Launch::root_modes`), which for a new batch job is the one its opening selected alone,
as its harness is given (`Launch::root_mode`).

Tethering is decided before anything starts (`skyhook_apps::tether::Mode`): a configuration
file with a `server` key tethers the command line, and then nothing else of the local
configuration is read, `.env` included. A tethered terminal runs the same TUI over
`Sessions::Remote`, offered its product in its own place alone (and stopped with the
server's reason as its drafts' catalog is refused, where the configuration cannot launch
that product), from a `skyhook_link::Tether`:
its key from `credentials/client.key` beside the configuration file, its directory served
in-process by `skyhook_root::serve` with the file's `targets`, decoded once as it tethers; a
file whose targets do not hold stops it with their diagnostics. It keeps the model and mode in
the workspace's state file as an untethered terminal does; the server's catalogs start on
the configured defaults, so the terminal starts a new session on the remembered ones where
its drafts' catalog offers them. `auth`, `stats`, `dump config`, `dump skills` and `runs` are one display
call each over a connection `tether::through` opens;
`dump skills` lays the workspace's own skills, discovered in the terminal, over the server's.
A configuration file that exists but cannot be read, or holds no mapping of settings, stops
every command, whether or not it reads the rest of the file; a missing one runs untethered.
What would redefine a session on the command line (a product's settings file) is refused while
tethered. A batch job opens its session through the same `Sessions` a tethered terminal does,
on terms that say nobody attends it, and runs it with the code a job running by itself runs
(`batch::Job`), racing the connection's loss. A product's own session options fill
the server's scope form instead (`Product::fill`), for a new session only. The terminal stops
its session once either connection is lost: the link's `Tethered::control` ends at the
control connection's first loss rather than dialing it again. `register` enrols a new key at
the client control endpoint with the account's enrolment token, after the kept key, if any,
was refused there as revoked or unknown.

Configuration files are the applications' own (`skyhook_apps::config`): discovery of the user
and workspace files or the one a command line names, reading them, and the diagnostics of
files passed over. One loader reads both kinds: `config.yaml` as `Config`, checked against
the host capabilities of the product it is loaded to run, and the settings file a product's
binary names, as that product's `Settings`.

How documents layer is the library's (`skyhook::config::layer`), whatever a host keeps them
in: an entry of a map the schema names comes whole from the last document that defines it, and
any other top-level value is replaced.

Each file is read into a tree of nodes (`skyhook_base::decode`) that places every value at its
file, line and column, and layers merge on those trees. One pass then decodes the merged tree
through the `Decode` trait and collects every refusal at the position of the value it refuses.
A type's own validation and the checks of what the parts say of each other (target routes,
undeclared host capabilities) run in that same pass; the default mode and model are checked
when the configuration is sealed, after the product's edits. A type that also
crosses a serde boundary, such as a target's settings as a tool's arguments, keeps its serde
form for that boundary.

A session database's header carries one number, its product's: the library builds it from the
journal's format and the revision of the product's own tables, so a product never states the
journal's. Its `session` row names the product that made it. A build opens, lists and reads
only sessions its own products made, at their numbers; any other is refused before anything of
it is read, and a listing leaves it out. In the applications all
products share a workspace's `.skyhook/sessions`, the shims and the capability rules; see [products and launching their sessions](embedding.md#products-and-launching-their-sessions).

### Chat product

`skyhook-chat` (`crates/products/chat`) needs no workspace: it is rooted in its host's scratch
place. Its configuration edit makes its one mode, `chat`, the configuration's only mode and its
default, as the security product replaces the configuration's modes with its own. The mode
holds the capabilities its settings (`ChatSettings`) keep of read, write, network, agents and
MCP, all five when they name none, and their instructions; it has no hint, so no agent chooses
it for a child. Its settings are written by a host's system layer alone. Only the server hosts
it.

### Security research product

`skyhook-security` (`crates/products/security`) owns its settings (`SecurityConfig`, which a
host stores and hands in; the terminal layers `security.yaml` into it), what one launch chooses
over them (`RunRequest`; a resumed run refuses what only a new run chooses), embedded
research modes, each replaced whole by a configured mode of its name, instructions and a persona
rendered from templates for each agent's capabilities and modes, model-role hints, the
research tools, a report writer, and the research tables it keeps in each of its sessions' own
`session.db` beside the journal as a session
[extension](embedding.md#products-and-launching-their-sessions). A session is the run: it
records the run as it opens, and a resumed session continues it. Each embedded mode states
what it cannot work without; a mode the session's modes leave short of it is not offered, and
a configured root mode's lacks are removed from every mode as a block would remove them. Each
time the session opens, the run records what its modes can then work (the phases whose mode
its root is offered, by `Phase::mode`, the one phase-to-mode mapping, and the kinds of location
its probe mode can read), and work they cannot do is not owed, so a session opened read-only
owes what the run does.
The run's test artifacts and its reports are files of the session's root: `artifacts/` and
`reports/` under `.skyhook/sessions/<session>/` in its workspace, where the applications keep
the session itself, so they are on the root's machine wherever the session's process runs. The
[security guide](../guide/security.md) describes the research
behaviour. This section says what the store records, what is derived from it and who may write
it; each table and derivation is documented where it is defined, in
`crates/products/security/src/store`.

**Recorded.** The store is one graph and one audit log.

- Every object is a `node` of one kind (component, path, state, premise, flaw, candidate,
  finding) with a title, a body and a detail row of its kind sharing its id. A `location` (a
  code region, an address range of a binary image, or an operation of a named interface) has
  the same shape. Edges join detail rows. A path's steps, a candidate's chain of flaws, whose
  first is its root, and a candidate's actions are ordered lists, each set whole.
- A duplicate of any kind but a finding merges into a live node of its kind. `merged_into` is
  one hop and a merge repoints the duplicate's edges to the survivor, so readers never resolve
  merges; a merged path keeps its steps, and a merged candidate its chain and actions, as
  history. An id argument naming a merged node resolves to the survivor at the boundary.
- A node recorded in error is retracted rather than deleted: a path is unswept, swept or
  retracted, and a state or component recorded or retracted. Nothing derived reads a retracted
  node, and setting its status back restores it.
- Each file and interface a component owns keeps the event that gave it to the component, and
  each access of a state the event that recorded it, a state merge recording the accesses it
  gives the survivor. A component's inventory look is recorded by marking it `inventoried`,
  which keeps that event.
- Every write is one `event` by the journal's agent row, with the actor's note. `event_node`
  names each node the event bears on with the strongest of four ordered effects (`concerns`,
  `disputes`, `standing`, `changed`): a write names its direct marks, and one rule carries them
  along the graph as it stands after the write.
- Premise and flaw statuses, assessments and verdicts are histories of rows keyed by the event
  recording each, and each row records whether the work owning that result recorded it. The
  standing result is the latest owned one. A different result recorded elsewhere is a proposal:
  it disputes its node and owes the owning phase its work again, and replaces nothing. Neither a
  proposal nor contradicting evidence disputes a result the work recording it set, or, while
  none is set, a node that work recorded.

**Derived.** Scheduling is derived; nothing is planned, and no aggregate is stored.

- What a phase's work on a node rests on is that phase's arm of one relation (`bearing`). Its
  latest event on the node is the work's basis, and the work is owed while its result predates
  its basis. A phase's own work on a node, its helpers' included, never moves what it rests on.
- Work started is a log. A `task` belongs to the journal job of the agent that began it, and
  names each subject with the basis it began on, several subjects for a bundle. A subject a
  live task of the phase already holds, the agent's own or one above it, is not begun again: the
  begin returns that task, so a try is one agent the scheduler launched. A task has no end of
  its own: it is live while its job is, and its work is done when its subject no longer owes
  the phase.
- A subject is offered while its phase owes it, no task of it is live, and fewer than two of
  its tasks began at its current basis. `startable` pages the offered work in pipeline order,
  each entry with the ready work its agent takes with it, leaving out what running work or
  earlier-stage work holds back.
- A mapped component that receives external input owes an inventory look until one is recorded
  within a look, and again once it is given a file or interface or an interface of it is
  served. A leftover owes it a look as well: an input state at one of its locations that no path
  reads, or an unswept path of one step into it created or edited since its last look other
  than by its own sweep or probe. A leftover moves no basis, so two looks that leave it exhaust
  it. Looks go to the component the most unswept paths step through first, then in map order,
  and settles to the premises an owed review waits on, then those a live flaw depends on, then
  the rest. A path's sweep or probe is ready only once no component it steps through owes a
  look still to be tried.
- The run's scope is the components recorded outside every task. What only paths entering
  elsewhere reach owes no work, and stays recorded.
- Candidate standing and confidence, the synthesis and the run's facts are views over the
  results, the task log and the state of the agents' jobs.

**Told.** The root agent receives the run's facts as host state with each request; the agents
below it get none, and what they need travels in their briefs. The Research tab renders the
same facts as a page of typed blocks, which the host lays out. The facts depend on the state of
agent jobs, which changes without a research write, so a cached read of them is read again when
a job moves as well as when research is written. An agent with tasks is told of others' changes
to its subjects as a host event: one bounded digest for each changed subject, of the events of
the bearing relation after the task began and after the agent's cursor, leaving out those the
agent or one beneath it recorded. Nothing is stored for this: the subscription is the task log.
Beginning a task returns the same digests for each subject a task of that phase worked before.

**Reported.** `reports/` is a projection of the store, which `research_generate` renders from
the store alone and writes on the session's root in place of whatever it held: a folder for
each root flaw whose finding reports its scenarios as they stand, with a folder for each test
the report states holding a copy of each of its artifacts beside the digest the test recorded,
and a hardening list of the confirmed flaws no finding's scenario holds. Each file is a write
on the root and each artifact a copy there. Generations take turns, and one whose call is
cancelled still runs to its end in its turn, since what it asked of the root goes on there. Recording a test takes its artifacts' digests on
the root, where the files are.

**Permitted.** Each research action is a tool, and the host capabilities gate which an agent
is offered: `security.research` recording research, with `security.verdict` a verdict;
`security.verdict` with Write a report; `security.test` a test; `security.scheduled` beginning
assigned work; and `security.coordinate` scheduling (`research_startable`) and report
generation. The store refuses nothing but boundary parsing, unknown ids and integrity, so
unwanted work is prevented by not scheduling it. Read-only tools, the host state and host
events read beside the session's one writer; a tool that works on the root's files (recording
a test, generating reports) holds the writer's turn only for its own transactions, and one
generation runs at a time.

## The server

`skyhook-server` (`crates/server`) is the central server: one process on one plain-HTTP port,
behind whatever terminates TLS for it. The [server guide](../guide/server.md) describes its
behaviour, and the [trust model](trust-model.md) who it trusts with what and where each rule
is enforced. It is the one crate that logs, and its binary writes that crate's events alone.

| Owner | Responsibility |
| --- | --- |
| `settings::Settings` | The deployment's environment variables that every start reads, parsed once into typed values, and refused by variable. The first admin's (`settings::FirstAdmin`), a name and the Argon2id hash the store keeps of its password, are read by the store's first start alone, both or neither. |
| `store::Database` | The system store under the server's data directory: the connection that writes and the turn its writers take, the readers beside it, and the check that the file is that database in this build's format. Its first start (`store::FirstStart`) is the `first_start` row the store is made with: the one write that takes what a deployment gives a new store, the first admin and the seed, deletes it. |
| `account::Accounts` | The rules of accounts and sign-ins, each a read or one write transaction on the system store, with the hashing of passwords between them. An account's kind (`account::Kind`, local or OIDC) is a column fixed when it is made; the `password` and `oidc_identity` rows refer to the account with their kind, so only a local account has a password and only an OIDC account an identity. |
| `oidc::Provider` | Sign-in by OpenID Connect: the provider's discovery and keys, a sign-in's flow, the code exchange and the checks an ID token passes before `Accounts` signs its identity in. |
| `link::Links` | The server's end of its [links](remote-transport-and-shims.md#links): the peers enrolled in the system store and the tokens that enrol more, whom a handshake admits, the control connections of the peers that are online, and the streams sessions on machines have to them. |
| `layer::Layers` | The two layers: their rows in the system store, the system's skills in the data directory's `skills/` and each account's in its directory's `skills/`, which is removed once the account's deletion has committed, or as the server next starts; and the turn at the system store every change to either takes. Their skills are read by the library's discovery and changed one file at a time (`skills`), with the instruction text, and an account's effective set of both. |
| `config::Configs` | The configuration of both layers: their rows per document, the check that a change leaves a configuration that decodes, which yields what the layers make (the configuration decoded, or a product's settings merged), and the seed, read for the store's first start. |
| `Server` (`sessions`) | The sessions the server hosts: each launched through the product registry from its account's configuration, in a place, kept in the system store's index and under its account's directory, and served to that account's display connections; the one `OpenSessions` per account they are held in; and the server's events and tasks. |
| `http` | The routes, who may call each, what a refusal answers, and the switch of a request's connection to a link's or a display connection's WebSocket. |

A store is a database on the library's `db` primitives, as a session's is. Its SQLite
`application_id` and `user_version` say which store it is and in which format; a file that
holds nothing becomes one in a single transaction, and a file of another format is refused,
never converted. Its dictionaries are filled from the Rust enums when it is created and checked
against them at every open. Unlike a session's journal, it syncs every commit: a sign-in that
was ended must not come back with the power.

Whatever follows work done outside a transaction, hashing above all, names its account by id,
which no later account of the same name has.

A sign-in is a random token of which the store keeps the SHA-256; a request's token is hashed
and looked up, so no secret is compared byte by byte. A password is kept as an Argon2id hash
that carries its own cost, so the cost can be raised without converting what is stored.
Hashing runs off the async workers, one hash at a time, which bounds what the sign-in route
lets anyone make the server spend, and a sign-in to no account does the work of one to an
account.

The server keeps nothing of a sign-in by OIDC in progress. The browser that began it holds a
random secret in a cookie named by its `state`, which lasts ten minutes; the `state`, the nonce
and the PKCE verifier are each a labelled SHA-256 of that secret. So an answer without that
cookie finishes nothing, nobody who learns the `state` or the nonce can make a secret that
matches them, and anyone may begin sign-ins without displacing another's. Every answer to a
flow clears its cookie; a code is spent at the provider, so an answer counts once even sent
again with the cookie. The ID token is verified with `jsonwebtoken` on the cryptography rustls
builds, by an algorithm the provider's discovery advertises and the server checks, never a
shared secret's; a token the keys as last fetched do not verify fetches them once more.
An account made for an identity is found by its issuer and subject alone: the identity is found
or made, its role and nickname set and its sign-in written in one transaction, so two first
sign-ins of it make one account and no account of its name made meanwhile is joined to it.

Each level of authorization is a request extractor, `SignedIn` and `Admin`, so a handler
cannot run for a caller it did not name, and the rule that a cookie's request must come from
the public URL's origin to change anything is part of `SignedIn`. An extractor's read is the
request's first check, not its last: a change takes the caller's `account::Leave` and checks
in its own transaction that the sign-in, and for an admin's change the account's role, still
stand, so a change asked on a sign-in or a role that ended meanwhile changes nothing. The
server has one error type: every refusal a person reads, the extractors' and the body's
included, with its text, and the failures inside it, which are logged and answered with
nothing of their cause. One match gives each its status and kind over HTTP; a display
connection is told the same refusal as a `Refusal`, or that the server could not do it.

A peer is one row whose public key is unique among peers of both kinds, so a key is a machine
or a client and never both, and a revoked peer keeps its row, so its key cannot be enrolled
again until the peer is deleted. An enrolment token is kept as a sign-in's is, by its SHA-256, and is found by that. Who
is online is held in memory alone (`link::Online`), and agrees with the store by one rule: a
control connection or a stream is taken into it during a turn for writing at the store, and
whatever ends a peer's enrolment or an account's use of it (a revocation, a withdrawn grant,
the deletion of a peer or an account) closes what it ends in the turn that commits it
(`Server::closing`). A client's display connection is kept as a stream on the client, taken
in by the same kind of turn. A peer therefore cannot be admitted anything past the end of its
enrolment, whichever of the two came first. Each such event (revoking or deleting a peer,
withdrawing a grant, deleting an account or a session) is one function, run in a task the
server owns whatever becomes of the request that asked for it, so an abandoned request never
ends an enrolment and leaves its connections, and a turn that fails ends nothing. The request is answered once the
turn has committed; what follows runs on in a task of the server's. None starts once the server
is stopping; the request that asked is ended with the others in hand.

`Online` is the one handle on what the server holds of its roots: each peer's control
connections, every stream with the peer, account and what it carries (`online::Carries`: a
display connection, or a session's stream with the `Sought` it was sought by), and every open
session rooted on a machine or a terminal, registered as it opens and let go of as it closes
(`Online::root`, `Online::unroot`). A new session is rooted in the store turn that admits it,
so a close of its root commits in a turn before, which refuses it, or after, which ends it.
Its one operation, `Online::close(scope, closure, why)`, takes away what a scope covers (every
root as the server stops, an account, a peer, one account's use of one machine) and is the
only code that cancels a stream's cut, which module privacy enforces. A close that changes the
store runs its first part in the very turn that commits the change: every session rooted in
the scope is ended with `closure` (`OpenSessions::end`), which its keeper turns into the
session's own shutdown, and every session's stream there is told how a call on it is now
refused (`remote::Closing`), which is what seeking it afresh answers in that turn
(`Sought::refused`, from the same `Sought::admits` that decides every stream), so nothing is
admitted past the commit and the refusals have one source. The store says what is admitted
after a revocation, a withdrawal or a deletion; the two closes it cannot say, the server's stop
and a daemon's orderly stop, are held in memory while they last, refusing every stream and
ending every session rooted in their scope as it is rooted. The future `close` returns waits,
on state and with no timer, until no session rooted in the scope is open and no session holds
a stream there; only then does it cut what is left there (display connections) and part with
the peers the scope takes as a whole: told their refusal, or for a stopping daemon its
connection closed, which the daemon awaits before it exits.

A link's endpoints share the listener. The server answers the opening request itself and takes
the connection over once it is switched, with the WebSocket implementation the link dials
with, so both ends of a link frame and bound a message alike.

Configuration is kept as two layers in the same tables of `system.db`: the system's rows name no
account, and each account's name the account, whose deletion removes them in the same statement.
Every statement that reads or writes a layer's rows names the layer's account in its SQL. A
layer holds documents, the shared configuration and one per hosted product's settings, as rows: an
entry of a section of named entries, or a value set whole, each the YAML text it was written
in, so a refusal is placed by line and column within that text. Which sections are named comes
from the document's type, and a row of a product's settings in an account's layer is refused
as it is written where the product's `Settings::WRITER` is the system's layer. The rows of a layer become a node tree that the shared layering rule
merges, system then account, and the library's decoder decodes. A change is decided in a turn
at the system store: the caller's leave is checked, the change
is applied to the layer's rows in memory, and it is written only if the result decodes: the
system's layer alone for a system change; for an account's, its layer alone with credentials
confined to literal values (`Reach::Document`), then over the system's. Since every change
takes that turn, the system's layer cannot change between the check and the write of an
account's. A read of both layers is one snapshot of the store, beside its writers.

The same layers hold skills and instruction text. An instruction text is a row of the layer.
A layer's skills are directories: the data directory's `skills/` for the system, and
`users/<account id>/skills/` for an account. Every read of them is the
library's discovery (`HostSkills::kept`), given the system's directory and then the account's,
as the command line gives it the user's `~/.agents/skills`, so a skill is whatever discovery
admits, however it was put there; one skill asked for by name is read alone, as the entry its
directory lists by that name, and no other entry of the layer is inspected or read. What discovery skipped is a `SkillWarning`: the path it
skipped relative to the directory it was given, and the reason, which is all a caller who may
change the layer is told; the log has its whole diagnostic. A path within a skill is resolved by
the worker's `Resolve` on a `Local` rooted at the skill's directory, and refused if resolving it
left that directory; a skill's files are walked with the listing the file tools read
directories by (`target::files::list`), and a link among them is resolved the same way.
An upload streams into a staging file in the data directory's `staging/` (`StagedWriter::create_in`),
outside any turn and inside no skill, so discovery, the listing and a session's copy only ever
see committed files; the turn at the system store then checks the caller's leave and renames
the file into place, or drops it. Directories the upload made are removed again when the file
does not land, and `staging/` is emptied when the server starts. A deletion is the worker's
removal, made in the turn that checks the leave.

A hosted session is launched as the command line launches one, from what the server supplies
in place of a user's home. The account's effective configuration is its layer's rows over the
system's, decoded (`config::Shared`); each provider and target carries the layer that wrote it,
which the merge marks on every value it places (`config::layer::Merged::overlay`) and decoding
reads from the entry's position: an account's entry replaces the system's of its name whole,
so each entry has exactly one. Each provider entry's home is
the login store of its layer (`provider_login`, keyed by the entry's row and gone with it, its
body the dialect's own bytes), so a login belongs to the layer that defines its provider. The
product named is taken
from the registry (`Hosted::configure`, with its default launch choices) and configured over
that, and the place then decides what the product left. The scratch place's rules are the
host's, in one module (`sessions::scratch`), and hold for whatever product is rooted there:
every target is dropped, and every MCP server whose process the root would start; the root
is `Root::Scratch`; and the approvals
are `Approvals::Policy` with the confinement alone, which no viewer switches: it allows unasked
what it admits and refuses any path, as the root resolved it, outside the session's scratch directory (derived from the sessions directory and
the calling agent's session), but for reads of the skill directories the session is offered,
and any resource on a named target or route. For the own place nothing is
narrowed: the root is `Root::Remote`, whose connector asks the terminal's control connection
for a stream on the directory the terminal offered (waiting until the server holds that
connection), and approvals follow the session's approval mode. The server process is then only the session host:
its files are reached through the `skill` tool alone, which reads nothing outside the offered
skill directories and gives each the location of the copy it brings in step on the root. Its skills are both layers'
directories through `HostSkills::kept`, its instructions both layers' text, its spill
directory the account's own `spill/`. A front end opens a session in one of the launch's
modes and names no capabilities, so what a session in the scratch place holds is what its
mode lists there. A connection is offered each product in the one kind of place it is
opened in from there, by its `Rooting`: the scratch place or machines for a signed-in front
end, and own for a command line's own product alone (`Viewing::kind`, which a resume
consults too), as it connects and without reading any configuration. A draft's catalog is
computed when it is asked (`Front::startup`), from the account's configuration as it is
then: nothing that hosts a session, no instruction text and no skill directory; one the
configuration does not launch is refused as opening it would be. Every server
launch sets `Backends::Of` the account's own providers, so its catalogs carry the API root
and codec of those alone.

Each account's display connections are told, by kind alone, what of the account's changed
(`notices::Notices`, `wire::Changed`), told by what owns each event: its sessions as one
is opened or closed, as what the list row of one open shows beside its counters changes
(its title, its mode, its root's turn, or whether a prompt it asked stands unanswered,
which changes as its first prompt is asked and its last answered or withdrawn), whether
anyone views it or not,
or as one is deleted, or the machine or command line it was rooted on is; its machines as
one it may use comes online or goes offline, is edited, revoked, granted or withdrawn,
each account that may use it found by a keyed read of the machine's owner and grants
(`peer::users`); and its configuration as its layer changes, and every account's as the
system's does (`Configs::change`). What a row shows beside its counters is one value the
session's core holds (`session::core::Listed`): the row reads it, and the core compares it
at its one change point. The open sessions tell their host as one opens or closes, or as
that value changes (`Host::listed`). Nothing names what changed, and an account is told
nothing of another's. A display connection holds at most one notice of each kind it has
not been sent (`display::serve`), so one that stops reading costs no more.

The server signs a provider entry in itself (`logins::Logins`, one per server, beside the
configuration and the sessions): the entry's login is the library's `Login` over that layer's
store, and its flow runs in a task among the server's own, keyed by the entry (the account's
own layer's, or the system's), which the server's stop ends, keeping nothing, and awaits.
`config::Configs` reads the entry for it (`logins::Defined`: the layer that defines it, the
shared configuration, and the entry's text there, which the sign-in is bound to); the HTTP
routes and the server's display connections hand that to `Logins`, and the server gives its
sessions' providers `Logins::home` as their store. Each sign-in has an identity
(`skyhook_display::AttemptId`) and one state, a `watch` of its phase (starting, pending with its code,
waiting for a browser, ended: kept, failed, replaced or withdrawn), from which its first
answer, a status read and a wait for its outcome are all read. The device flow answers
whoever began it with the code its presenter shows. The browser flow is the library's two
halves split across machines: `Login::authorize` and `Login::redeem` on the server, which hold
the state and the PKCE verifier, check a return against them and exchange its code for the
authorization's own redirect address; `Loopback` on the front end's machine, which waits past
any request but a return naming the state the server tells it (`Authorizing::state`) and hands
that over (`Account::Returned`), where the server checks it again; both are refused on a
signed-in front end's connection, where no loopback listens. The untethered command line
runs both halves in one process. The task waits for the return only from the account that
began the sign-in. A sign-in begun again for an entry replaces the one under
way, dropping its task; one that ends leaves its failure, or nothing once its login is kept.
The turn in which `config::Configs` changes or deletes a provider entry forgets the entry's
sign-in, so nothing is held for an entry that is gone; the turn that keeps a login checks,
holding the sign-ins, that its sign-in is still the entry's current one, and keeps it only
where the entry's text is still the one the sign-in was bound to, so an entry changed between
the sign-in's read of it and its start gets no login from it. A wait for a sign-in to settle
(`Account::Login` with `Settle::Settled`, which names the sign-in) follows that sign-in's own state, never a
replacement's, and answers `Attempt::Replaced` when another took its place.
The store a sign-in keeps its login through carries who asked (`account::Asker`, a sign-in's
leave or an enrolled client, whose one `Asker::stands` says whether it still may ask and as
which account), and the turn that writes the login checks in the system store
that the asker still stands, an admin for the system's layer, as every write an API caller asks
for does; a session's refresh writes as the server. Signing an entry out forgets its login
under the login's turn, so a refresh in flight cannot write it back, in a write that checks the
caller's leave and forgets the entry's sign-in. A check is the library's `Login::check`, the
one an untethered `auth status --check` runs, its outcome the typed `skyhook_display::Checked`. Both
ways in reach the one implementation in `Logins`: routes beside the entry in the configuration API
name the layer, and the display's account chores (`skyhook_display::Account`), which a host serves
through `Host::account`, take the layer that defines the
provider for the connection's account (the provider entry's own), and refuse the system's to an account
that is not an admin. Signing out is the API's alone.

A connection takes its account's entry in the server (its open sessions, and the token the
account's deletion cancels) in a turn at the system store that finds its sign-in standing, or
its client enrolled, and makes the account's sessions directory in that turn; the turn
deleting the account is either after it, and ends the connection, or before it, and the
connection is refused. A new session the store refuses to index as it opens is shut down and
removed, journal and files.

For the machine place nothing is narrowed: the session's tools run on the machine, with the
approvals the product left (`Approvals::Mode`), and its targets and process-backed MCP servers
start there. Its root is `Root::Remote` with the server's connector (`Links::root`), bound to
the machine by id. Opening or resuming one checks the machine against `Links::usable`, the
one answer to which machines an account may use; anything else is refused as a machine that
does not exist, and a new session on one that is revoked, out of date or offline is refused
at once. The workspace is
the machine's to resolve: its daemon serves the stream in it, a relative one under its user's
home directory, and the session's root reports it as its authorization root, which the
library's `open` puts in the place it hands `Host::created`, so the index keeps the resolved
path. Each `connect`
asks `Links::reach` for the machine it seeks (`link::Sought`), which reads the account's usable
machines (the same query) in a turn for writing at the system store and fails at once for an
unusable, revoked or out-of-date machine. For an online one it registers the stream in `Online`
in that turn, then asks the machine's control connection for a stream serving the workspace
(`Control::open`), from the first connection on the directory that connection resolved, which
the library hands the connector (`RootConnector::resolved`), so a live session, its index row
and a resume name one directory. For an offline one it waits on a watch `Online` keeps for that
peer and the session's account, told whenever that peer comes online, a close covers it, its
daemon is out of date or done stopping, or a terminal of it is gone, and reads again: no
account's session is told of another account's peers.
Withdrawing a grant, revoking a machine and deleting an account each close the registered
streams they affect in the turn that commits them. Hiding a machine bars the streams held to it
as a target in its turn, which lets what runs there finish; every stream is told how it is taken
back through its `remote::Lender`, where a barring never replaces a close's refusal or loss. A close that comes while the stream is
still being asked for ends the asking, and `reach` reads again, meeting the store's answer;
once the stream has arrived it is handed to the session with its closing, and the session's
next connect meets the store's answer. Its transport is wrapped so that the close's cut, which
comes only once the session has let go of it, ends its reads, fails its writes and drops the
socket.

In the session, the remote manager keeps the same model for the connections it pools. Every
call reads its connection's closing, its own host's or its origin's, as it registers, under
the lock calls register under: once the host has said it takes the stream back, no call starts
on it or on what it carries, and each is refused as the host said (`client::Taken`). The
root's is then left to the session's shutdown, which the server's close has begun. A
machine's leaves the pool with what it carries; the jobs whose calls run there are cancelled
through the session's jobs as a closing session's running work is (scope `Running`, nothing
recorded but how it ended), and once the connections it carried have ended, it ends itself,
in order. A stream a host lent ends on its worker's acknowledgement of the end, with no time
limit, or by the loss of its transport; a connection the session made itself to a target is
released once the end grace is over, since its shim stops its calls once its transport ends.

The machines a session uses as targets are reached the same way. A session whose root is not
the server's own process, on a machine or in the own place, gets a `MachineHost` of the
server's (`sessions::origins`) as `Hosting.machines`, holding its account and the machine it is
rooted on; one in the scratch place gets none, having no targets. `machines` answers, as the
session reads what configures its targets, each enrolled machine the account may use as a
definition of `Endpoint::Daemon` holding the machine's id, one name one machine, the account's
own before the system's, its source the owner's layer, and the name of the machine the session
is rooted on beside them, which no target of the session is. The library lays them beneath the
host's configured targets and the root's file, each of which replaces one of its name whole,
and starts from the root any target whose origin is the root machine's name while nothing else
has it (`target::registry`). The definition holds the id, so a machine renamed or
remade reaches no session that read another, and saved output kept on it is never read from
another machine. `connect` is asked with the machine's id, the target's workspace and its name,
`Sought::Target` to `Links::reach`, which fails it at once while the machine is offline. That a
system target leaves the session when its route passes through a target from anywhere else, an
account's own machine among them (the other target would be handed the system target's leg,
or carry its connection), is the library's, derived once from who defines each target the
definitions name on the route, whether or not the route holds (`target::registry::rerouted`):
at start; from the moment a `target_add` makes it so,
where the registry judges a candidate against the same derivation it then applies, and leaves
such targets out of everything it answers; and in the server's check of an account's layer
over the system's, which judges only what that derivation keeps, so no layer is refused for a
target of another's. A record that adds targets (`SessionStarted`, `TargetsUpserted`) names only
the revisions it pins, and the journal keeps their definitions beside it for the registry alone,
so no viewer is sent a definition or a credential. A reopened session's configured targets are
what `configure` gives it as its root is read, never what its journal last held: the registry
keeps the configuration it was given beside the journal's definitions and takes no configured
target that configuration defines otherwise or not at all, nor any target routed through one, and each configured target it holds
otherwise is journaled at its next revision as the session activates, or at once if it runs
already, so every route a run records names a journaled revision. A credential's form is checked where its target is defined; whether a
file path is one the reading machine takes is that machine's to judge, inside every read and
nowhere else (`Credential::resolve` admits by the reader's own rules first).
A target a session cannot use is left out of it silently, with everything routed through it;
neither the session nor its warnings say so. One rule decides it, `target::judged`, over the
configured targets laid over the machines: a session's `configure` leaves out what it judges
unusable, a server's write of a target entry is refused for what it judges of that entry's own
route (`config::document::Writing`, the writer's machines as their definitions), and reading a
layer marks each entry it judges unusable with a `fault` naming the next link at fault
(`config::document::Faults`). A server's layers take any route when changed
(`Config::refusals` with `Routes::Sessions`, as sealing does) and, when seeded, a route through
a target they do not define (`Routes::Layer`), since a machine may be named.

The server reads its shims from `SKYHOOK_SHIMS_DIR` at start into the
`EmbeddedShimCatalog` every session's `Hosting` carries, each shim read when a connection first
needs it. A file whose name does not parse as a `ShimArtifact` (`<os>-<arch>`) is skipped, and
logged as a warning unless it is hidden.

A tethered command line's terminal holds two link connections authenticated by its key: its
control connection, whose first message names the terminal (a random id the terminal makes for
its run), and a display connection at `/link/display`, whose first message names the terminal
again, the directory it serves as a root and its product. The terminal binds the two: the
server's host for that display connection opens own sessions on the control connection the online
set holds under the same client and terminal, sought through `Links::reach` as a machine is
(`Sought::Terminal`, which checks the client's enrolment in place of a machine's use), so it
picks among one client's terminals and never across clients. The host lists only own sessions
of that client, directory and product (`session_client`: session, client, workspace, keyed to
`session`'s own place by a composite foreign key) and resumes one only for that client and
directory, refusing another product's as the session store refuses it, and the same whether
the session is open or not; a signed-in host joins any while it is open, lists every
product's, and opens one only once its client was deleted. A session whose machine or client was
deleted keeps only its kind of place (`session_root_deleted`), and opens, to its account's
signed-in front ends alone, on a root that refuses every connection (`link::deleted`): a viewed
session's activation reaches its root before anything is journaled, so whatever would begin
work is refused with `Unreachable::Deleted` and the session stays viewed. The online set keeps the root of each open session on a machine or in the own place:
once the last control connection it holds of a terminal ends, each session that terminal
roots ends as `Closure::Left`; a close ends the sessions in its scope with its closure
(`Closure::Revoked` for a client, `MachineRevoked`, `MachineWithdrawn`, `MachineStopped`,
`MachineDeleted`, `ClientDeleted`, `AccountDeleted`), and a stopping server's sessions keep its
reason. What that
listing holds bounds the connection's reads of saved sessions too (`Stats`, `StatsList`,
`Survey`, `Inspect`), which the library performs over the host's `kept` alone. One query
reads each listed session's place with it (`skyhook_display::Site`), naming its machine or client
only through a join that admits a peer of the session's account or a system machine granted
to it, so a row names nothing its account may not see.
`Account::Configuration` answers with the product configured for the account (`Server::configure`),
written by `config::Hidden::shown`: both layers' rows of the shared document and the product's,
each the account's with its text or the system's by its name alone.

The display endpoint authenticates before anything is served: a bearer, or the cookie from the
public origin, as a change by cookie must come. The account it serves is the one thing the
rest depends on: the connection is served the `local::Sessions` of a host made for that
caller, over the `OpenSessions` the server keeps per account, so two connections of one account
share their open sessions and no other account's are reachable. Every call is admitted as it
arrives, through the connection's asker (its sign-in's leave, or its client), in a read of the
system store, and a connection is cut in the turn that ends its sign-in. Once an account's
deletion has committed, its sessions are stopped (`OpenSessions::stop`,
`Closure::AccountDeleted`) and its use of every root is closed; its peers' connections are
dropped once that is done, and its display connections are ended, told why, only once those
sessions are closed, their viewers' streams ended with the deletion. The server's stop ends
every display connection the same way: a tethered terminal's once the close of every root is
done, and every other once every session has closed. A tethered
terminal's display connection is kept as a stream of its client (`online::Carried`): a close of
the client cuts it only once the sessions its terminal roots have ended with the close's
reason, and an account's deletion ends it as it does a signed-in one. The adapter between the WebSocket and `display::serve` is the
link's `messages`, as on a tethered command line's display connection: binary messages each
a frame, pieces within a link's message sent, a ping every 15 seconds, and 40 seconds of
silence, or of a client taking nothing sent, taken for a lost connection; the signed-in
endpoint reads frames up to 1 MiB. A new session is
written to the index (`session`: id, account, product, place kind from its seeded dictionary;
`session_machine`: the machine by id and the workspace, for a session on a machine, its foreign
keys holding it to a machine session and to a machine; `session_mcp`: each MCP server it was
opened with, which `configured` narrows a resume's configuration to) in a turn that checks the leave, after the library creates it, and a session another account has
is refused as unknown, by the index read under the asking account. A revoked machine or client
is deleted in one turn that first moves the sessions rooted on it from `session_machine` or
`session_client` to `session_root_deleted` (`sessions::uproot`); the root tables' foreign keys
to `peer` have no cascade, so a peer with sessions still rooted on it cannot be deleted
otherwise. Once that turn commits, each such session open is ended
(`OpenSessions::end`, `Closure::MachineDeleted` or `Closure::ClientDeleted`); an open the store
admitted before the commit holds its session by then and is ended with it. Such a session's
index entry says so (`index::Kept::Deleted`), it reopens only to be read, and an open one's root connection finds no peer of its id, which no peer is ever
given twice, and fails as `Unreachable::Deleted`.

Deleting a session (`Server::delete_session`) is durable. A turn that checks the leave marks its index
row (`session_deleting`), and from then on `index::find` and `index::list` pass over it, so
nothing lists or reopens it. The rest runs in a task of the server's, whatever becomes of the
request: the session is ended through `OpenSessions::delete`, which stops an opening of
it and closes an open instance, telling its viewers, and leaves it deleted for that owner; then
its directory and the account's spill for it are removed, and its row last, only once both
are gone, so the mark outlasts files that could not be removed. A repeated delete of a marked
session runs the rest again, as does a server that stopped first, which finds the marked rows
as it starts (`Server::finish_deletions`).

The server holds its data directory for its life with an exclusive `File::try_lock` (a BSD
`flock`, the lock a session store takes on its directory) on `<data>/lock`, taken before
anything under the directory is touched. A `flock` belongs to the open file description, so
SQLite closing its own descriptors, which drops POSIX `fcntl` locks, does not release it.
Every connection a request is switched to, a link's or the display's, is served by a task the
server owns (`http::Connections`). On its stop signal the server accepts nothing new; it then
stops every account's sessions (`Server::stop`: each is shut down as an untethered quit leaves
it while its root still answers, and the roots' connections are closed once nothing of any
session runs), closes every connection, which ends the requests in hand rather than waiting
for them, waits for their tasks and for every task the server and the sessions' owners run,
and only then releases the data directory. It waits on state alone: a root that answers
nothing holds only what is left of closing it, which the closing connections end. A closed connection
reads as ended and is written only as far as its socket takes at once, so each connection's
task ends by itself without waiting on its client. A WebSocket's reads end first, as though its
peer had closed it, so what serves it closes it with a close while it still can send one; and
a link's WebSocket sends its close as it is dropped, however its connection ended, so a peer
reads an ordinary end as closed rather than reset. A display connection ends the same way
whatever ends it (its client leaving, the server stopping, its account deleted, its sign-in
ended, its command line revoked): `display::serve` lets go of its viewers, ends each stream at
once with why its session closed, or as disconnected if it has not, writes what is left, the
endings included, and only then closes.

## Configuration and provider entries

`config` is the configuration a host parses from text it holds (`Config::from_yaml`), decodes
from a tree (`config::process`) or builds in code (`Config::builder`); it admits it, resolves
model selections, and builds the model catalog. It does not interpret provider entries. An entry's
`ConfigHome` is where the host says it was defined, and so where the login a dialect that
signs in keeps is kept: in private files beside the file that defined it, or in a store the
host provides (`LoginStore`), through which the dialect reads its login under a turn, refreshes
it and saves it as bytes only it reads; the private files are the library's one store, behind
the file home. One a host leaves unfiled keeps none, and nothing consults the user's own
Skyhook directory.
`provider::dialect` owns the entries
(`RawProviderConfig`, `ProviderSettings`, `ProviderModels`): each dialect module declares its
provider-only `Options` (connection rules and any Skyhook-managed `Login`, which refuses an `api_key`) and its
inheritable request settings. Request defaults and model settings are typed partial declarations
(`provider::settings`) that keep inheritance intent until admission resolves each model into a
complete, independently validated codec and transport profile. The shared `Request` also carries
`service_tier`, a body field on every codec, `explicit_caching` for Chat and Responses, and the
Responses-only selections (`reasoning_summary`, `access_programs`); admission refuses an effective
one on any other codec, and a dialect refuses one its service does not take (Codex refuses
`explicit_caching`). Each dialect's Responses preset declares its summary default. Its
`image_limits` replace the per-image limits each dialect declares in its profile.

## Provider boundary and lifetime

`provider::Provider` is a shared factory. `open_context(id)` creates an independently owned
`ProviderContext` for one conversation without making a model request; `invoke(&mut self,
request)` returns an owned asynchronous response stream that does not borrow the context. A
startup failure is the stream's first and only item. Providers may send the context identity as
cache-affinity metadata. Custom providers implement both traits. The three inference API
families live under `provider::codec`: each codec encodes requests and decodes native streams
under a typed dialect that names the conventions varying between servers of that family (field
placements, tool-name rules, schema constraint, replay spelling, terminal-event shape), while the
codec keeps the correctness rules and reads error bodies with its API's own codes. Vendor modules
under `provider::dialect` own provider-only settings, the codecs they speak and the dialect
presets for each, credentials (header values layered on the shared `secret::Credential`), and the transport conventions (fixed headers, per-turn session
headers, body fields the vendor takes whatever the codec, and typed readers that map their
servers' own error codes and wording onto error kinds); configured models run through `provider::http::HttpProvider`. Shared request,
message, and response types live in the display crate, under `skyhook_display::provider::protocol`.

Each model runs as its own `HttpProvider` at its codec's endpoint under the shared API root; the
models of one provider build share its HTTP client, credential sources, command generations, and
OAuth state.

Images are admitted only when they decode whole (`media::Image`) through `image`'s own decoders,
with an allocation limit that also covers an animation's canvas, and turned upright by their EXIF
orientation. The journal keeps a still PNG, JPEG or WebP as attached; an animated PNG or WebP, and
any GIF, is kept as its decoded default image or first frame, fitted to the stored size. An `HttpProvider` context fits each image a request references to its profile's limits
once, and keeps the outcome (`media::Prepared`) while the context still references the image: a
fitted copy, or the reason none could be made. Codecs read these through a read-only view and
encode a copy with its own format, or an omitted image as a text part giving the reason, so an
image that cannot be fitted never fails the request. Only a fault in Skyhook's own fitting work,
such as a panic, fails it, as `ProviderErrorKind::Internal`.

The runtime retains the provider context across turns, tool work, questions, retries, and
compaction. A child whose invocation has resolved, with nothing left for it to take, parks: its
loop and context are released, and the input that resumes it opens a fresh context under the same
identity from its history. A model change prepares its replacement before committing the selection
and preserves journal history. Reselecting the current model keeps the current context. A mode
change also replaces the prompt and tool surface and invalidates earlier bound reasoning. A host's
persona renders into every agent's prompt; a resumed agent keeps its recorded prompt until a mode
change rebuilds it. A root reopened under a ceiling that changes the grant its prompt was rendered
for, such as a host without the user, changes into its own mode under the new grant as its next
work starts. Resume opens a fresh provider context under the same context identity, or none for a root whose
model the configuration no longer has: the session still activates for writes, and only running the root
fails with `UnknownModel` until a selection, or `activate_on`, which journals the switch in the
activation commit, moves it to a configured model. A child whose own model is gone restarts on the
root's committed model, journaled as it starts. `continue` restarts retryable children in one
commit, then claims and admits the root's held batch in one step, so nothing withdraws from it
meanwhile and a refused batch is held again unchanged while the children run on.

Prompt text is embedded Tera templates (`prompts`). An agent's prompt renders when its contract
is fixed, as it starts or changes mode, from its typed context (role, available depth,
capabilities, mode, where its session is rooted and the `context` lines: workspace, target, and
the operating system, shell and time zone the target's machine reports). The library composes the system prompt from
fragments, each present exactly when what it describes is: the targets and agents fragments
with those capabilities, and, after the role, the paragraph of the place the session is rooted
in, a workspace's on how workspaces scope paths or the host's scratch place's on the session's
own directory. Products supply a persona and modes, never the composition. Only a root granted
`Interactive` takes the root role; a root no one can ask is instructed as a child, working its task to a result. One render path serves both: a mode whose instructions are a host
template (`Instructions::Template`) renders them for the agent entering it into an `Edition`,
the text the journal records; the system prompt then places the host's persona, rendered for the
agent, that text, the user's instructions its host supplied and the workspace's instruction
file around the library's parts, and the
journal keeps the prompt as rendered. A journal holds text, never a template name, so resume and
replay need no templates, and drift compares the mode as it renders now for the reopened root
with its recorded edition. A host's `Templates` register beside the library's; each template is
checked against its context, refusing a top-level name it does not define: a host's read the
agent's context, and only the system template reads the parts placed
around an agent's context. A script a template shows the model is a verbatim source, included as
written.

Each harness is built for one `skyhook_display::identity::HostName`, the application creating sessions; the
session stores that origin and exposes it through its stats and `SessionStarted`. Which sessions
a harness opens is decided by its schema's number, not by the host name; neither partitions the
shared session root.

What a reopened session reads from a root over a connection, its workspace's instructions and
skills and so the tools it offers, is waited for in an order the core keeps (`agent/resume.rs`;
its contract is in [embedding](embedding.md#interruption-continuation-and-shutdown)). Each call
waiting on it joins a set in the core, in the change that also arms what leaves it, so a call
abandoned as it joins leaves too. An interrupt empties that set in the same change that stops
turns, counting what it withdrew, and so does the shutdown transition. A call is let in only by
leaving that set in a core change after the read finished, whether it succeeded or failed, so an
interrupt that lands as the read finishes still withdraws it. Read once, it stays as read while
the session is open.

The session owns the durable conversation (`skyhook_display::session::Message`): user text and attachments, job
events (child replies and presented job views), parent input and compaction summaries, assistant
items, tool results, and the agent's state (date, live jobs, todos, and a host-supplied section)
as a message of its own. Providers receive it rendered:
state becomes a context state entry and job events runtime text, so the provider layer knows
nothing about jobs or todos, and those renderers are part of the session format.

Providers receive complete provider-neutral requests; they do not privately replay failed
submissions. A `response_schema` must be transmitted as a structured-output constraint or
rejected with `InvalidRequest`, not silently ignored or replaced with prompting. Input images
must be encoded or rejected explicitly; generated image outputs are not supported. Reasoning
replay carries provider/model provenance: replay from another model or API is omitted from
encoding, and so is sealed (signed or encrypted) replay from another provider configuration,
without deleting the durable transcript.

### History, transient state, and caching

A `ModelRequest` carries its context as one ordered list of typed entries: messages, and runtime
state the harness wrote, with how long the state stays in the model's view (`StateLifetime`). A
profile's `state_mode` sends each request's own state (`current`, `dynamic`), commits it to the
conversation unless it equals the latest committed one (`persisted`, `persist`), or omits it
(`none`). Everything before the first current state is a prefix later requests extend under the
same context settings until compaction replaces it. Only a state whose request produced no
response later drops out of it, since nothing is bound to it.

The journal records each request's tail. The projection gives each committed response the state
its request sent, the request of the attempt that completed with it, and later requests send
it again before that response as `superseded` state, back to the latest checkpoint or mode switch
(where bound reasoning ends). A superseded state never reaches the model, so the model always
reads only the latest dynamic state. Each codec places state in its dialect's `StateRole`: the
protocol's harness role, or user content where a server has none mid-conversation; never inside
tool output. A Messages dialect may make system-role state turn-scoped, which lets that codec
resend superseded state hidden from the model and keep the conversation unchanged for reasoning
bound to it; every other placement omits superseded state, so the wire request stops extending
the previous one where that state was, which `persist` avoids. A state not followed by a response
or the end of the context is omitted everywhere: its request produced nothing bound to it.

`history_lifetime` communicates cache reuse without prescribing a provider implementation:

- `extends` is the default: later requests extend this history.
- `detached` marks one-off settings, such as a compaction summary request, with no reusable
  history prefix under those settings.

Messages, Chat dialects that send `cache_control`, and Chat and Responses under
`explicit_caching` (`prompt_cache_options: {mode: "explicit"}`, marked with
`prompt_cache_breakpoint`) mark cache breakpoints: the cached segments of the system prompt (on
Messages and Chat), the end of the history prefix, and the point before each earlier assistant
response in it, where each prior request's prefix ended, so that prefix stays reusable. Each
dialect caps the breakpoints of one request, system segments included, at four by default, the
documented limit of each codec's API (four cache breakpoints on Messages, four cache writes per
explicit-cache request on Chat and Responses); over the cap, the oldest history breakpoints are
left out, and a request whose system segments leave no room for its history is refused. Responses
sends `cache_control` top-level instead, so the server places the breakpoint itself, and only under
automatic caching; Chat and Responses otherwise use automatic prefix caching. A detached request
marks no history, and the current state and the rest of the request carry no marker. Responses
sends the system prompt as top-level `instructions`, or, where the dialect selects it (`codex`), as
a `developer` message opening `input`, inside the prefix the service caches. Responses
sends every tool output as a text-block array in explicit mode, so it can carry a marker; Chat
gives that form only to a tool output it marks.

## Request, response, and recovery lifecycle

1. At a request boundary, the runtime applies accepted input and model/mode selections, every
   batch queued by then committed with its selection as one submission, refreshes history from the
   journal, and builds the request. Shared settings are recorded in
   `model_context`; `model_requested` freezes the exact history range and inline tail.
2. Each provider invocation gets a `model_attempt_started` record for that logical request.
   The stream carries display-only `Delta`s for blocks, cumulative `Usage` snapshots, and one
   terminal `End` holding the `Completion`: the complete items in position order and how the
   response ended (an answer, tool use, or a cut). Only a completion built for tool use carries
   tool calls, so nothing else can authorize execution. `LiveResponse` gives the runtime and
   observers the same provisional view of the deltas until the end arrives. Observers then see
   each response settle as committed or failed, keyed by the journal sequence it produced.
3. Only an accepted response becomes model-visible history. Its message, usage, and outcome
   commit together before tool dispatch. The response's calls are then planned concurrently and
   their jobs created together, in call order, in one commit: after a crash either every job of
   the response exists or none does, and a call that fails planning settles without a job and
   without affecting its siblings. Each tool result commits as its call finishes; request
   projection merges results back into the original call order. This preserves completed work
   after a crash without making completion order part of the next model request.
4. Once a tool exchange is closed, the runtime can compact history or build the next request.
   An agent with no further work returns to its idle loop rather than discarding its context,
   until, as a child, it parks.

The session core keeps each agent's newest request with its `RequestPhase`, the calls its
responses left without results and whether its input awaits the model; that is what turns,
activity, resume settlement and the observation read, and `skyhook_display::session::Turns`
folds each agent's turns. The fold also decides what presenting a record reads beyond it
(`skyhook_display::session::Fact`): the
request an answer committed under, the call a result answered, and that a failed turn ended on
its request's failure. The core folds requests and each agent's state as records commit, and
writes their rows, with what it decided of answers and failed turns, in that transaction, so
request pages, statistics, the session list, agent summaries, compaction's retention and opening
a session read lifecycles from those rows rather than deriving them again.

The core admits every command by the session's `SessionPhase` (viewing, running, shutting down,
failed, closed) in one table in `session/core/phase.rs`, which also decides when what a command
journals is dated. A reopened session is only viewed until the first call that changes it
activates it (`agent/activation.rs`), and shutdown stops a session as a crash would
(`SessionHandle::shutdown`, `agent/handle.rs`); the host contract for both is under
[interruption, continuation, and shutdown](embedding.md#interruption-continuation-and-shutdown).

Interrupt, continue and new input read three facts the core keeps, and nothing else: the
session's flow (open or paused), each agent's turn (`Turn` in `agent/agents.rs`), and
whether each child invocation has begun. `stop_turns`, `redirect` and `interrupt_tree` in
`agent/interrupt.rs` decide each agent from them. An interrupt cancels a stopped turn's
foreground jobs that are not child agents, and likewise those of an agent with no turn to
stop, which only its host can have started: a front end's script. A busy turn an interrupt
stops stays stopping until its loop has unwound the work it took: nothing claims it, or what it would hold,
and `continue` and new input wait for that (`settle_interrupts`), so one agent never runs two
commands at once. The host's observation is a display, never an input to that decision.

Transient recovery belongs to the runtime, not the provider or transport. It classifies
normalized `ProviderErrorKind` values rather than error-message text: rate limits, timeouts,
transport failures, and unavailable servers repeat the frozen logical request. Input
and selection changes wait for the next request boundary. The failed stream is dropped before
backoff; server retry hints take precedence over capped exponential delays. Recovery remains
cancellable and continues until success or interruption. A failure is journaled with its retry
and backoff, so a request never reads failed while it retries, and one a crash leaves retrying
reopens interrupted. The request fold keeps its retried failures as runs of consecutive identical
failures, written with its state, so an endless retry holds only its distinct changes.

A retry starts a fresh live response while retaining the attempt audit records and any reported
usage. A stream that fails or closes before its end never authorizes tool execution, and
transient recovery does not rerun completed tools. An expired credential from a command or file is
transient: the provider discards it on a 401 and the retry fetches a fresh one, and so is a
completed response with no nonblank text or call, unless it is a refusal or an output cut. Other
authentication failures, invalid requests, and protocol errors do not enter this retry loop.
Context-window recovery and unusable compaction summaries have their own bounded recovery path;
a checkpoint that breaks a journal invariant is not retried. Which cut or empty responses commit
is decided in `agent/turn.rs`.

## Compaction and context accounting

The journal is authoritative; compaction replaces the model-visible projection, not old records.
Automatic compaction is decided from a completed response's reported occupancy, at 90% of
`max_context - max_output`. Every size it uses is one a provider reported. Summarization is a separate journaled request with a structured response
schema and no callable tools. Its checkpoint installs the replacement history and the reconciled
todos in one commit, which is refused when it would overwrite newer todo state, and replay uses
the stored continuation rather than rerunning the summary.

An agent's context (`agent/context.rs`) opens with its history, read from the journal by
index: its latest checkpoint with the retained sources, then its records after the frontier
folded by `Projection::apply`, the fold that goes on to apply the records the core feeds it, and
reads its history again after a checkpoint. The occupancy it compacts for is the core's. Compaction retains from that history, with indexed reads of the agent's
requests completed since its checkpoint and of the exchanges its live calls opened, so neither
reads the whole journal. `agent/compact/` owns the summary request and how it shrinks
after an overflow (`mod.rs`), the summary's structured continuation, its schema, parser and
attempt (`summary.rs`), the retained tail (`retention.rs`), and the checkpoint
(`checkpoint.rs`). The user-visible behavior is under
[conversation compaction](../guide/sessions-and-context.md#conversation-compaction), and the
durable reference contract under
[model-call reconstruction](embedding.md#reconstructing-model-calls).

## Tools, jobs, and execution

`ToolRegistryBuilder` registrations are typed; only MCP tools register a server-supplied JSON
schema. Typed registrations generate input and output schemas, and a unit registration completes
its job without a result; registry metadata also supplies compact result documentation to the
model and JavaScript runtime. Both call paths use the same executor, capability checks, authorization
coordinator, and job supervision rather than separate tool implementations. Every call is admitted
once, before authorization: a registration's admission turns its parsed input into the call it
runs, so its checks run at the boundary rather than in the handler. Only a target tool's call
names path arguments, which are resolved in place where it runs; an admitted call also carries
the permissions its input derives, so an inadmissible call never asks for approval. It may also
choose the schema its job's result follows, which presentation and scripts read and tool
descriptions leave out, for a tool whose result shape varies by action. A target's paths are `op::TargetPath` text
everywhere the host holds them, in arguments, locations, diagnostics and the journal; their
components come from the target's resolution, and a path that resolves to one that is not text
is refused with the target's own bytes, undecoded. Path admission (`skyhook_tools::path`)
resolves a requested path where the call runs: relative to the workspace, through existing
symbolic links, as the tool will use it (an existing entry, a write target, or a removal). The
resolved path, not the spelling the caller gave, is what the call asks permission for, over the
exact file or a directory's descendants. A relative path continues the workspace's own resolution,
so every entry looked up on the way counts. A path refused outside the authorization root (one
that does not resolve, or a removal of the root, the workspace or a directory holding either) is
asked for as the path it would be, under a decision that may not ask anyone, and fails only once
allowed, so no prompt or error reveals what lies outside. A capability the caller lacks makes the
tool unavailable rather than denied.

A call's paths (its input's, its source's and its job's workspace) resolve in one step, each on
the machine holding it, before its permissions are assembled and approved. A call whose paths are
all on a root in the session's process resolves as it is planned, so a path that fails to
resolve fails it before its job exists, and it is approved once. A call that opens a connection
is approved for its routes alone before anything connects; once connected, its paths resolve, and
the rest of its permissions are approved together. Either request is skipped when held grants
already cover it. A job is pending until its call's last approval passes, and only then runs. A
call on a root over a connection is such a call with no route to approve: the root is the
session's own.

A connected call whose paths would need no permission of their own inside its target's
authorization root, and that reads no source and places no job, is pre-approved when the request
it makes once they resolve inside the root is allowed without asking anyone; that request is then
the call's own, so no later decision can refuse what the pre-approval allowed. A pre-approved call
runs, then builds its operation once and sends it in a contained call, which resolves its paths:
when every one resolves inside the authorization root, the target performs the operation on their
resolutions in that call; otherwise it holds the operation and answers with the resolution, the
call is approved as any other, and the held operation then performs on that resolution, or is
cancelled. Containment is the one decision a worker makes for the host, read from the resolution
it already computes, so a link or `..` that leaves the root holds the operation. A call stopped
while its operation may be performing ends with its effects unknown, unless it may only read.

`Capability::Host(HostCapability)` extends the built-in permission vocabulary with namespaced
`namespace.name` identifiers a host declares in its harness configuration; modes, native tools and
MCP requirements may only use declared names, and every authorization gate treats them like
built-ins. The journal records capability names as data, so a name the product no longer
declares reads back without its declaration. Session database formats are clean breaks without migration.

The executor coordinates host-owned jobs and their persistence. A job's lifecycle (queued,
pending, running, waiting for input, finished), its startup lease and its single
completion owner live in `job/lifecycle.rs` and `job/supervisor.rs`. A tool's placement says
where its calls run. A host tool's calls run in the session's own process, on no machine: they
name no paths to resolve, and a host tool that reads a machine says which, as `targets` reads
what the `root` target reports about itself. An MCP tool is a host tool: its call goes to the
session's connection to its server, which runs on the root whichever target the caller works
on. Any other tool's calls
run on a machine, the one its caller works on or its `target` selects: the `root` target, in the
session's process or over the connection its host supplies, or a named target over a
connection. A tool may declare a source argument, a
`TargetedPath` on any target: the executor selects its location like a tool target, authorizes
the read with the call, and opens it for the call's context. A host tool whose input places its
job on a machine, such as a child agent's target and workspace, has that location selected
before the job exists, so every view of the job reports it; a workspace on the root is resolved
and authorized there as one of the call's paths, and made when it is missing, while a named
target's is resolved by its worker as the job's connection opens, and refused there when it
cannot be used. A job shows that workspace as written, `..` kept and no link followed, so no
view of it reveals or misstates what lies outside; the job runs where it resolves. Workers run operations only: the host keeps tools, job
ownership, policy decisions and saved output, so remote workers never become second agent
runtimes. See [remote transport and shims](remote-transport-and-shims.md) for connections,
streaming and shutdown.

Tool failures are structured diagnostics: a typed cause plus the operation, subject, site, known
local effects, and, as a separate fact, whether a sent request may have executed, which only the
sender raises, as it sends. Operations fail with the worker's facts where they fail, naming
what only they know; tools annotate the rest, such as which argument failed, and
`skyhook_tools::diagnostic` owns the one renderer. Facts chosen nearest
the failure win, and each boundary (planning, dispatch, rendering) only fills what is still unset:
a failure carries a partial context in process and is resolved once, when it is persisted or
rendered. A target that could not be reached, or whose connection failed under a call, fails with
a connection cause that names what kept it: SSH, WinRM, the protocol, deployment, a setting the
worker refused, a password the configuration no longer gives, the startup, or the host's
connector to the root. The remote client
keeps that fault typed beside the facts its call reports until the call ends. A failure an origin
reports names the machine it happened on. Diagnostics are persisted with the job and rendered
per viewer; [saved job output](../reference/job-output.md#diagnostics) describes what a viewer
sees.

Saved output and model-visible presentation are separate. A finished result is saved once, as a
compact document with its large parts in captures (`job/output/saved.rs`), and read back through
bounded streaming readers, which the tools crate's JSON detection builds (`skyhook_tools::output::json`). The large parts are written before the finish,
staged: no reader lists them until the finish that references them commits, so that transaction
stays small whatever the result's size. A finish that prepares its output again, as a stale
finish retries, replaces what it staged before at the same field, and opening a session removes
those a finish never committed. A capture's rows name their bytes by SHA-256, and the journal
keeps each distinct chunk's bytes once, while a row names them. A capture's rows hold at most
4 MiB. Past that the bytes are in a file and the capture names it
(`session::db::output::CaptureBytes`): one the session moved its rows to in the session host's
spill directory, one a command's target wrote its whole stream to,
or a file a read named. The first is read by the same reader as rows, and one that fails its
reader is that field's loss alone: the snapshot (`job/output/saved.rs`) marks the field
unreadable, and a read that needs it fails as saved output no longer available. The other two are on the job's target, where `job/output/files.rs` reads them through the read operation: a page from its
first line, and whole, installed as the field's value, for a read that needs the field whole.
The call that reads carries its reach to that target (`job::output::Reach`): the executor's
connects as any call does and authorizes a file a read named as a read of it; a stream the
target wrote is the session's own, read as its database is. A run that keeps a file on its
target records the route its connection was admitted along, each target as a row of its
journaled revision (`job_output_route`), and the spill files that target created for its result
(`job_output_spill`), in one step of the session core before its output is saved
(`SessionStore::keep`). A capture's file carries that route (`session::TargetFile`) and is
reached only along the same one; a spill file is the session's own to read
(`session::OwnSpills`, which opening a session loads) while its route stands. A saved output is resolved on one of
the session's readers and a target's file is read only once that reader is let go, so a target
that is slow to answer delays no other read. Host inspection tells where a field's bytes are
(`skyhook_display::job::FieldFile`): on the session host for a file the session moved its rows
to, whichever machine its job ran on, and on the job's target for the other two
(`skyhook_display::job::FilePlace`). Spill
files are outside the session directory. A spill that cannot be kept is a typed failure of the
call or job that needed it (`skyhook_worker::fs::spill::SpillError`).
JavaScript receives complete results, while the journal retains the exact previews
delivered to the model. [Saved job output](../reference/job-output.md) documents the user-facing
limits.

How a preview shows each field is saved with the result (`job/output/projection.rs`): what its
schema declares, complete fields and text keeping both ends, joined with what its producer
marks. Whether a value is shortened again follows one rule for every tool: a presentation
already is marked complete at its root; anything else is raw data, previewed by its fields'
presentations. A `jobs` listing, and a view fitted for a model or paging a field, are
presentations. A script's whole read of a result is raw data: its view carries that result's
saved presentations, while its own fields stay whole as the view's schema declares. Scripts
receive each response with the presentations its job saved, and these follow the values a
script returns, so a view returned by a script, or read again as the `jobs` call's own saved
output, shows its result as a direct read would.

The `script` tool's runtime lives in `tool/javascript`. Each script runs in a fresh V8 isolate on a thread of
its own, started from a per-process snapshot of the embedded runtime modules
(`tool/javascript/js`), so one snapshot serves every mode: the runtime's `install` receives the
mode's tools. The isolate's heap and its ArrayBuffer storage are each limited to 512 MiB; reaching
the heap limit ends the script, and neither limit caps Rust-side bridge or job memory.
`engine.rs` owns the V8 platform, the snapshot and the memory limits, `isolate.rs` the script's
isolate and event loop, and `runtime.rs` supplies its tool calls and console. The web globals rest on host functions: V8's own UTF-8 and serialization for text coding
and `structuredClone`, and the `url` crate's WHATWG parser and form encoding for `URL` and
`URLSearchParams`. The submitted body is compiled as its own module, so failure reports keep only
its frames. Calls the script left unawaited are aborted when it ends; on cancellation, the calls
in flight are driven to their end first. One conversion turns tool arguments and returned values
into JSON at the host boundary (`bridge.rs`), where the host fills a response's declared absent
fields with `null` from the schema its job stores. A field whose schema declares what its absence
stands for (`x-skyhook-absent`) is not filled: the script reads that value from a non-enumerable
member, so the response's JSON still leaves it out. A field declares it with a shared transform
(`skyhook_tools::schema::Absence`, or one of its own for a value of its type); input schemas drop
the keyword, so a type that is also a tool's arguments declares it only as a result.

Child messages and job notifications commit to the parent's history together with their
acknowledgment, as a model call's result does with the outcome it reports, so an event that never
reaches committed history stays pending for delivery
(`agent/wait/delivery.rs`, `job/delivery.rs`). A model's `wait` also returns once another call
of its own response has ended, with or without a job, so that call's outcome reaches the model
with whatever is pending. Queued input wakes a wait while a boundary has not taken it and
its viewer has not taken it back. What arrives from elsewhere (a child's message, a job's event, a delivery)
coalesces: an idle or waiting agent takes it once a burst has been quiet for 100 ms, or 500 ms
after the burst began. Input to an agent goes at once, whoever sends it, as do its own tool
results: queued input and the results wake a wait and release the next request, which carries
whatever is pending with them. A command, such as a direct prompt, wakes a wait so the turn
can end, ends a turn that answered while it arrived, and the turn it begins carries whatever is
pending. Input taken back after it was queued has already woken a wait parked then. Script waits keep a cursor so the same pending work resolves them only once.
Between-turn inbox commands retain their request-observation cursor; they are not the
request-boundary input queue. A host's events join only the delivery
before a request, read under the turn's cancellation: the agent's cursor is journal state, a
pointer from `agent_state` to the message holding its latest host event, moved by that commit,
and nothing that decides whether an agent has work to take or a wait has resolved reads them. A foreground child's replies stay queued
for its call instead. Its completed result saves them: the finish drops them from the queue, and
journals only while the replies queued are those its prepared output saves, preparing the output
again otherwise (`job/lifecycle.rs`). A call let go of before it returns, or returning anything
else, leaves them to delivery (`job/entry.rs`). A question is the owner's, whoever waits on the
job: while it is pending, it and the replies queued before it are pending for the owner
together, and a foreground wait keeps waiting for the outcome. Folding the ask record also
releases the model-level foreground call blocked on the job, the job's own or that of the
script whose calls wait on it, which then returns the job unfinished, presenting and
acknowledging neither (`job/persistence.rs`, `job/delivery.rs`). A turn moves its response's
blocked foreground calls aside the same way (`agent/foreground.rs`): past the event
threshold, once its agent has input or a background job's outcome or question pending, or at the
limit, it journals their release in one commit whose live change marks each job with what moved
it, which the call's returned view reports (`JobManager::move_calls`). A child's final answer stays its
job's result until its owner acknowledges that completion; a restart before then supersedes the
result and queues the answer as a reply (`job/entry.rs`), which a read of the superseded result,
such as a script's own call, acknowledges in place of the restarted invocation's delivery. A job's
read holds the result in the change that captures it, before its output is collected: until that
job ends, the reply is held from its owner's notifications, and a notification read before a hold
landed commits nothing. What a
waiting job asks is part of its phase, each question by the ask job waiting for its answer: an
ask's end retires its question in the same commit, which asks the rest again or lets the job run
on, and a reply is accepted into each ask's mailbox at most once, so a repeated reply answers
nothing again (`job/questions.rs`).

Process tools leave stdin unconnected, capture stdout and stderr, and detach from the controlling
terminal (the worker's `local/exec.rs`). A program that prompts fails unless the environment
Skyhook inherited provides a way to answer; only Skyhook's own SSH processes get a terminal,
which types configured target passwords; see
[authentication](remote-transport-and-shims.md#authentication).

## Session core and transaction boundaries

Each durable session is one SQLite database, `session.db`, holding the append-only, normalized
event ledger beside its blobs, saved job results and captures of at most 4 MiB each (a larger
field is a [spill file](../reference/job-output.md#spill-files), which a session never needs to
open, resume or replay); `schema/src/session.sql`
documents the tables and the few JSON columns, and sets the format the journal's identity
carries. The `schema` proc macro runs that DDL
in an in-memory database at compile time and embeds the serialized result: creating a session
writes those bytes as its file (or copies them into memory), creates any product tables over
them, and only fills the dictionaries, whose rows come from Rust enums. Closing any descriptor of a file releases every POSIX lock the
process holds on it, SQLite's included, so one registry under one lock (`skyhook_worker::fs::live`) records both
each database the process has open (its file, `-wal`, `-shm` and `-journal`, by identity and by
name) and every handle another in-process opener holds (`fs::OpenFile`, by identity). An opener
refuses a live database's file and holds the file its name reaches under the lock, then opens
outside it, so concurrent opens never queue on each other's syscalls; a descriptor that reached
another file by then is decided about under the lock, and one of a live database's is parked on
that database until its last connection closes. A database registers
before SQLite opens it, waiting at most the busy timeout for handles on its files to close;
replacing or removing a file decides and acts under the lock, and removing a tree reserves it
under the lock, so no database registers inside it, then removes it outside; walks pass over live
files. Each open session has one core thread (`session/core/mod.rs`)
that owns the only writer and the one in-memory fold of what live work reads of the journal (each
agent's newest request, the resident jobs and agents, todos and targets, the next sequence and the
last activity, never the records themselves) and, never journaled, each running agent's turn and
inbox, the question asks each issuer is batching, and every registered wait.

Commands run on that thread in order. Each plans against the current state: a `Plan` names the
entries it journals, the output it saves with them, and what it changes live. The writer
journals them in one transaction. In that transaction it folds them into the state,
refusing a transition the state does not admit, and writes the current-state rows of the jobs,
requests and agents they changed; the ledger stays the only source of history and exports. No
reader sees the state ahead of the journal or a record the state does not reflect, and a rule a
concurrent change can break, such as the stale-todos check on a compaction checkpoint, is decided
against the state it commits to.

The commands already queued when the core takes one run with it as a group, and one sync of the
write-ahead log after the last makes the group durable; the core never waits for more to arrive.
Each command still plans against the state the ones before it leave and commits its own
transaction, so a refused plan leaves the rest of the group as it would be without it. What a
command leaves to happen once it commits, such as its reply, the waits it resolves and its
deferred effects, runs after the sync: until then the state and observers may reflect a commit,
but nothing the session does in response has happened. A failed sync stops the session; each
command of the group that committed, and any drain or close behind it, reports that failure. A
stopped session holds what reopening it reads, so a transaction that failed leaves nothing of its
fold. A committed record is shared, not copied, by the observation stream, the agent contexts and every
observer, and an agent's context is fed only the records of its own agent that its history folds.

One user-visible operation is one plan. A submission is admitted when its messages commit, a
queued batch commits with its model and mode selection in one transaction, and the commit that
ends a turn also closes the calls it left without results and journals the failure that ended
it, right ahead of the turn's end, which is how the request ledger tells a turn that failed on a
request from one that failed before any. The core's turn state is the single
authority for model work: an interrupt changes it in the core, and every commit that starts work
(a request, a model attempt, a response, a delivery, queued input, a compaction, or a job a model
call starts) is refused unless the agent's turn is busy. A turn's cancellation token decides
nothing; it only aborts the I/O in flight, such as a provider stream or a process.

A registered wait declares the agents and jobs it reads, and decides from the state alone before
it takes anything. A change decides again only the waits whose agents or jobs it touched,
repeating while what they take touches more, and every wait on a session-wide change (phase, flow,
activation or a resume withdrawal); each agent's activity is likewise read again only when the change touched that
agent. A wait nobody awaits stands until it decides: a question batch is presented by one once
none of its issuer's other asks is left to join it or end, so dropping any one ask presents the
rest regardless.

### Resident set

The core holds only the resident set, so what it holds and what a change, a request or a tool
call reads of it are bounded by live work, not by the session's history. A job is resident while
it is unfinished or interrupted, has a delivery or a reply pending, is a child that input can
resume, or launched a resident job; the resident jobs are indexed by owner and by parent. A job
let go of keeps a cancellation requested of it that the journal does not record for the rest of
the session, so a job created under it is cancelled whenever it is made; a reopen forgets it.
Every
agent's state is held; its contract and the children it has started are held while it is the
root or its loop runs, and read from the records its state names as its loop starts. A job that
leaves the set is let go with its indexes and handles: a job holds its input mailbox and
cancellation token only while it can still run, and what runs an agent job again is built only as
it restarts. Whatever addresses a job by id reads it as the core last held it, from its status
row, which is final once the core lets the job go. Opening a session reads the state rows and a
few counts by index; nothing is folded from history.

### Parking

A child's loop runs only while it has something to do or something to deliver to. Once its
invocation has resolved, its turn is idle or failed with nothing queued or held, it owns no live,
interrupted or pending job and none of its children runs, it parks in the change that finds it
so. The next change that needs it (input to its job, a `continue` that restarts it, or the restart of a job it
owns) starts its loop again, and that of each parked child above it, in that same change, so an
agent never runs two loops and none parks between that check and the work it was started for. It
starts as its journal leaves it: under the contract it ran under, with the children it started,
stopped on its failure if its last turn failed, and with a fresh context opened at a request
boundary under the same identity, so `continue` and input go on as they would have had it never
parked. A child whose job was cancelled, or whose cancellation was requested, is not started
again by `continue`, live or after a reopen, only by input to its job, and its name stays its
owner's. A cancellation requested of a child's job itself, or of a job it runs under (the
`control` tool or the host's `cancel_job`), is journaled as it is requested, whether the
child still runs or has ended otherwise than cancelled: before the end a running one
publishes, which may be a failure its worker met first, and before an interruption's cancelled
end, so a process that stops first still leaves it cancelled; it holds
until input starts the job again. An interrupt, an abandonment or a close records no
cancellation: what it requests of a finished
job in a tree it cancels ends no invocation, so it takes nothing from what `continue` restarts.

### Log and reads

The ledger is only appended to: the store's writer offers no update or delete of a ledger or
dictionary row. A write the journal cannot take stops the session as a crash does. Commits do not
sync the log; the core syncs it once per group of commands. SQLite's automatic checkpoint copies
the log into the database as it grows, and the last connection to close copies and removes it.
A read holds its snapshot for that read alone, so the log stays bounded by what commits during the
longest read. A writer lock excludes competing session owners, not read-only inspection.

Reads that do not belong to the core, such as job output, the blobs a request sends, an agent's
history, history pages, request reconstruction, the title, the session list, statistics and
exports, run on read-only connections, each in one snapshot, so they never wait on the writer's
transactions; a session held in memory reads through its writer's connection instead. A session
keeps a fixed few read connections, each on a thread of its own, and a read waits for one rather
than opening another. Reads are async, and one waiting for
a connection holds no thread. The core reads on a connection of its own, so its reads never wait
behind other reads. Each connection to a session's database keeps a page cache larger than
SQLite's default, sized for reads that revisit the same pages many times over, and the read-only
ones also read through a memory map as large as the build of SQLite allows: after a commit
empties a connection's cache, a mapped read takes the kernel's cached page for a page fault where
an unmapped one pays a read call and a copy. A database larger than that map is read through the
file past it, and a read I/O error on a mapped page, or the file truncated or rewritten in place
by anything but SQLite, raises SIGBUS, ending the process, where it would fail only the read. The pool and the turn it takes are `db` primitives; the journal, the
security store and the [server's stores](#the-server) each supply how their readers open. The library turns SQLite's allocation
statistics off for the process before its first connection: counting takes one global mutex,
which would serialise readers that otherwise run in parallel.

### Observation

Observation is a host view of durable records, the jobs the session state folds from them, and
live state; it is not a second source of conversation history or job state. An observation copies
only what the core holds live: the phase, each agent's newest request and activity, the resident
jobs, the responses of each agent's latest turn, context gauges, each agent's transcript
length and usage, and the prompts the session asks whoever attends it. It costs the same
however long the session is, and since the core reports the
jobs it lets go of, an observer holds what the core holds. History is read in pages on read-only
snapshots, by index. A page reads at least what the observation applied, and every later record
is an update at the next ordinal of its agent, so a host placing updates by ordinal misses nothing
and repeats nothing; a lagging host observes again and reads its pages again, never the history.
Live updates the journal does not carry, such as streamed deltas and capture notices, never wait
on the core's commands, its state lock or the database, only on the observation's lock, which a
commit takes after COMMIT to fold its records into the views and publish them, and a subscriber
holds while it copies the views. A capture write notifies observers of its run once, then again
only after something reads that run's output or the run finishes; a streamed delta likewise
notifies observers of its response once, then again only after something reads that response or
a record of its agent applies, or a new observation copies the views. Such a notice changes
nothing an observer folds, so it takes no revision: an observer that has folded every record
and live update stands at the session's revision whatever notices it was spared.

The prompts a session asks whoever attends it are live views too: no record carries one, and
nothing the core plans reads them. `display` holds each open session's prompts with where
their answers go, and publishes a prompt into the observation as it is asked and again as it
ends, folded and published under the one lock as any live update is, so a snapshot holds
exactly the prompts its stream has yet to end. A prompt ends with the first answer to reach
it, or once whoever asked no longer waits, as a cancelled or interrupted call does not; the
answer and the end it publishes are one step, so no second answer finds the prompt. A session
that stops on a failed journal keeps what it still asks.

A viewer's stream of updates answers a response's notice itself: where the viewer watches the
response's agent, it reads the response as it reaches the notice and yields that in the notice's
place, so the text keeps its place among the updates and may run ahead of those behind it, never
behind one before it; for any other agent it reads nothing until the viewer watches that agent.
Since one viewer's read has the session tell every viewer of what streams next, each stream
takes a response's notice in once while one waits in it, and again only behind a record of the
response's agent, which can replace what the response folds to. A burst of deltas therefore
costs each viewer a bounded number of updates whatever the others read, and a token stream
alone does not make a viewer that takes its updates lag. A read sends the response whole the
first time, once it has ended, and whenever the copy the viewer holds may not be the one the
session holds: behind a record of its agent the viewer has taken, or once a new attempt or a
failed journal replaced it. Every other read sends only what grew: how much text the copy it
was cut from holds, pieces (an appended one saying its block and the byte it starts at, a
begun one its index) and which block still streams, so a long response costs a viewer what
streamed rather than what streamed times its reads. A growth cut from a copy of another length
than the viewer's, or a piece that does not start where the viewer's copy ends, means its
stream is out of step: the viewer folds none of it and observes again, as a lagged one does.

Source: [agent runtime](https://github.com/kryesh/skyhook/tree/main/crates/skyhook/src/agent),
[providers](https://github.com/kryesh/skyhook/tree/main/crates/skyhook/src/provider),
[host tools](https://github.com/kryesh/skyhook/tree/main/crates/skyhook/src/tool),
[target tools](https://github.com/kryesh/skyhook/tree/main/crates/tools/src), and
[sessions](https://github.com/kryesh/skyhook/tree/main/crates/skyhook/src/session).

## Terminal history window

The terminal shows the viewed agent's tab from a window of its history, so drawing reads only
memory and what the terminal holds is bounded by the view, not by the history. Each tab is one
run of a list loaded a page at a time from either end: the conversation's entries by ordinal,
keeping only the kinds it can show, so a run of records that never show costs reads but nothing
held, each page with the facts presenting it reads, which later updates extend, so an entry
shows the same whatever else is loaded; requests, an owner's jobs, and a card's children. Loads
run off the event loop, each one read of the display interface, at most one in flight above the
view and one below, and land as work;
what is not loaded past either end of the run shows as a loading row. The conversation's
scrollbar spans the transcript's records, each entry's rows its own record and records that show
nothing none, so what loads or is let go moves it only when a load finds an end of the
transcript, which the entry nearest that end then reaches; a list's spans the rows it loaded.
What streams after the last record spans one record more, as its reply will once committed, so
the thumb moves through a long reply as it streams. Rows that show no record lie where the next
one starts, and a position there finds the first of them, so the start of the track shows what
precedes the first entry. The track maps a position to the record there, whatever the view
shows. A position beyond the run (the scrollbar, `Home`, `End`) reads there instead, at once,
in a window of its own: what the one it replaces had in flight lands unused, and until the position is laid out, scrolling
moves it rather than the rows shown. A reading position is an anchor (an entry key and rows into
it, and the tab's own entry it belongs to: a transcript entry, a request or a root job, or the
start or end where it belongs to none), never a row, so it is found again whatever a new page,
width or recovered observation lays out; the children still to read where it belongs load
whatever their distance, and it is given up only once a page read where it lies shows it is not
there. Entries beyond a fixed budget on either side of those the view needs (what it shows and
those up to the next entry each way that shows, so scrolling reaches the next row) are let go
with what presenting them read, and with the outputs of the cards they show. A job the session
lets go of, and a request a newer one replaces, keep the view they were left with while the
window shows them, whatever order that and the pages reading them arrive in. A frame lays out
only what the window holds, and never waits on a commit. The text of a reply still streaming
arrives in the session's updates, for the conversation in view only; a frame that brings
another conversation into view first takes from the stream what streamed for it meanwhile, so
it shows that reply as far as the session has it. What the viewed agent holds, and what
each mode would grant the root, is one read off the event loop when the viewed agent, its
start or its mode changes: choosing a mode looks it up in the answer, and until the answer
lands the sidebar shows the capabilities the journal recorded. A product's page is read the same way while it is shown, and laid out again only
when the read brings another page. A session out of view keeps only
its live part and its agents' summaries.

## Terminal transcript selection

The terminal lays out transcript entries into rows. Each row's layout separates what it paints
as decoration (wrap continuations, code padding, disclosure glyphs, spinner gutters, diff markers,
table borders and padding) from the source text it shows. A row's source is described by spans:
which logical line they belong to, which bytes of that line's text, and which bytes of the row
show them. A table cell is a logical line of its own, so the fragments of a wrapped cell share
one line. Spans also keep the source that a row shows differently or not at all, such as a cell's
trimmed separators, a replaced wide grapheme, or an empty cell.

A selection is anchored to source, not to rows: each end is an entry key, a logical line identity
within that entry, and a byte in that line's text. Line identities come from the source and do
not depend on width, but they are identities only. A Markdown line is identified by its source
position; within a tool document, also by all the text before its Markdown block. A tool document
or plain line after an entry's header is identified by all the text before it, so inserting a
line gives every line below it a new identity; the header's own text is the entry's state, so it
takes no part. Document order is the order in which the
layout first shows each line, which reads a table's cells row by row even when their fragments
interleave on screen. Endpoints, copying and highlighting all read the same spans. Copying joins
each selected line's parts in that order, one line per table cell. Each layout of an entry orders
its lines once, when a selection first needs them, so dragging across a long entry reads only
the rows of the lines it selects.

Whenever entries are laid out again (new text, a reply settling, a resize), the selection is
re-resolved against the new rows. It survives only if its endpoints still exist and the text they
select is unchanged; otherwise it is dropped rather than moved to other text.

Source: [rendering](https://github.com/kryesh/skyhook/tree/main/crates/apps/src/tui/render).
