# Library architecture

The command line and the server both host the `skyhook` library. The terminal and browser
use the same display contract to interact with sessions, whether the runtime is in the
same process or on the other end of a connection.

See [embedding](embedding.md) for host API and replay contracts,
[remote transport and shims](remote-transport-and-shims.md) for execution transport, and
[jobs and agents](../scripting/jobs-and-agents.md) for delegation behavior.

## Crate layout

Each crate is `crates/<directory>`, and depends only on crates above it in this list.

- `skyhook-macros` (`macros`) and `skyhook-base` (`base`): the primitives every crate shares,
  each at one path, which every crate and host imports from `base` directly. Some are generic,
  with no role of their own: enums spelled once (`NamedEnum`, and `Kinds`, which names a data
  enum's variants so a journal dictionary and the data it classifies cannot drift apart),
  checked newtypes, the size limits tools share, digests, and blocking work run off the async
  workers. The rest are the facts of a target's work that every end reads, from the worker
  that reports them to a browser that shows them: job ids, a target's paths and what resolving
  one finds, how a process ended, directory entries, the names a directory is completed
  from and the rule a name is matched by, where a read starts and what a write expects, OS
  errors and what a failure carries, a machine's platform and load, and the workspace
  listings, diffs, searches and refusals a root returns.
- `skyhook-media` (`media`): images, attachments and the content-addressed blob references the
  journal and providers record. It decodes in memory and touches no files.
- `skyhook-worker` (`worker`): the code that runs wherever tools execute. It holds the operations
  a host runs on a machine, for a tool call or for a front end, each one call answering with
  typed facts, never rendered text. `Replace` matches and writes literal text, checks the
  count even for a no-op and atomically publishes only changed bytes. The worker also holds
  the `Target` trait the host runs every operation through, on the session's own machine or
  over a connection; the protocol, and the loop that serves a set of operations over it; and
  the origin role, the SSH and WinRM streams a machine opens to further targets. It builds for
  Linux and Windows, and every platform difference stays inside it. It never builds for a
  browser: the facts it reports are `base`'s.
  File reads, listings, globs and searches can wait for space in a bounded event queue.
  Their blocking readers run separately from the threads that render events and write
  captures, so even a full queue leaves its consumer able to run.
  The worker returns a file's search matches only after reading the whole file. If it detects
  binary data or a read fails, it reports the skipped path and reason instead.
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
  do. A file's MCP servers it holds by name, each as the file writes it (`mcp::FileMcp`), for the
  library to decode. It holds the one rule by which a configuration file is laid over another
  (`file::lay`), which the library's layers merge by too, and what a root keeps of its own
  file (`file::RootFile`). It reads a configuration file only as a regular
  file of bounded size, through the worker's guarded read, so a file planted in its place
  neither stalls nor exhausts its reader. It also says where a user's configuration is
  kept: the configuration directories, most preferred first, and the `config.yaml` among them
  that every program reading it shares; and a workspace's, in its `.skyhook`. Every file
  search (`file::discover`) takes the first user file present, skipping only missing files.
  When `--config` or the daemon's `SKYHOOK_CONFIG` names a file, only that file is read and
  it must exist.
  Which targets a session takes, and every other part of the configuration, stays in the
  library. It links only the worker and `base`. For a browser only the YAML reader, the names
  of targets and machines and a machine's id build, and it links only `base`.
- `skyhook-tools` (`tools`): the target tools as specs: each tool's schemas, its admission, the
  paths it resolves, the one operation it builds and how it renders that operation's events and
  end into its result, with argument validation, output captures and the one renderer of
  diagnostics, and where a call runs. A connected root can run an authorized local call
  with the same specs, path resolution and renderer the session uses. Both fit automatic
  previews with `output::preview`, which streams the JSON once for its exhaustive shape
  and a bounded pool of samples. They share the explicit page reader (`output::page`),
  which uses the same sampler for JSON values. For a browser its
  diagnostics and their renderer, output presentation, the result types of delegated reads
  and where a call runs build; the tools, their arguments and their output plumbing do not.
- `skyhook-script` (`script`): the native V8 runtime shared by `skyhook` and
  `skyhook-root`. It runs a submitted script with the supplied tool bindings, asynchronous
  host calls and console. It owns no session, tools or permissions.
- `skyhook-root` (`root`): the operations only a session's root serves, beside the worker's: a
  process run for as long as a call lasts, an HTTP exchange whose response comes back as it
  arrives and whose header credentials the root reads, the SSH agent the root offers the
  processes it runs, the SHA-256 of files, taken where they are so that only digests leave
  the root, staging and publishing a generated directory, the targets and MCP servers from
  the root's configuration file (targets only on a daemon), access to spilled streams and
  [script execution](remote-transport-and-shims.md#scripts-on-a-connected-root).
  Directory listings compare each entry with `HEAD` in the nearest repository at or above
  the directory within the workspace, falling back to the workspace's repository. Workspace
  diffs compare with `HEAD` in the workspace's repository and show up to three unchanged
  lines on either side of each change. Both use gitoxide in process, never `git`. They trust
  the index for unchanged files and compare worktree bytes directly, counting line-ending
  changes without applying Git's text conversions.
  The root declares its operations with the worker's as the
  [set](remote-transport-and-shims.md#protocol) a root's connection carries,
  and holds the machine that performs them, in the session's own process or wherever a host
  reaches its root. It is built on the worker's primitives and linked by the library and the
  daemon, never by the shim: the crate graph is what keeps a root's operations out of every
  shim. Viewers read workspace answers from `base` without linking the root or its engine.
  The repository is untrusted, and its reading is bounded and isolated:
  - **Bounds.** An object, the configuration and a file compared are read up to 16 MiB, the
    index up to 256 MiB, decoded within that bound and without its cached trees. Listings
    and diffs reject out-of-order index entries and split indexes, never following a link
    to a shared index. Only a file compared with `HEAD` needs a blob id: a larger one is
    hashed as it streams, while a diff of a new one reports its size limit without streaming
    it. A path is looked at one directory at a time from the worktree's top,
    and one with a link on its way is absent. What is untracked, and what a search finds in
    the worktree, follows the `.gitignore` files from its top down (a linked one's target
    too) and the repository's `info/exclude`, through the `ignore` library, as a session's
    own `glob` and `search` do: their size is not bounded, and every `.gitignore` above the
    top is opened and compiled too, though none of its rules applies. A diff answers at most
    10,000 files and 4 MiB of paths and lines, each line cut at 1 KiB, and 2,000 lines of
    hunks across its files, unchanged ones among them, and of each file as many more as its
    viewer asked of that file. A file whose sides differ in too much is answered by its
    line counts alone. A diff inventory omits unrequested details without changing which
    files or lines fit. Where even the maximum line text and all candidate paths fit, a
    marks-only inventory needs no lines. Otherwise the omitted lines still count against
    the same budget. For open files both kinds of diff include a digest only when they
    read the regular file in the worktree. A link's target name and an indexed blob can
    both differ from the bytes an editor reads. Git comparisons never follow the link
    for a digest. A listing and a search answer at most 10,000 entries.
  - **On the session's connection.** A viewer's reads, saves and workspace edits through
    `tool::RootFiles` resolve relative paths in the workspace. They reach any path the root's
    user can, except those outside the root that the session's policy keeps its viewers from
    (`Policy::viewers`, which bounds none unless a policy says so). A `WorkspaceEdit` creates
    an empty file or directory, renames an entry or deletes it, including a directory's tree.
    It acts on a final link itself. Neither creation nor rename replaces an existing entry.
    A rename resolves both paths together and checks write access to both before moving
    anything. Neither rename nor deletion can take the workspace or an ancestor with it.
    All these operations, and a viewer's reads of the job output the root keeps, run on the
    session's own connection to its root beside the session's calls, any number at once, each call's
    frames carried as the connection carries any call's. A viewer's call joins that
    connection, or starts it where none stands, as the session's own calls do, but never
    waits for a root that cannot be reached now. Either starts the same non-waiting attempt
    (`Caller::Viewer`). If the host offers no stream, the session alone asks it to wait
    (`Caller::Session`). Viewers get the host's refusal until it supplies the stream, then
    join the handshake. Dropping a read stops it on the root at its next check, but some
    stretches of reading a repository have none, so such a read holds a blocking thread of
    the process serving the root until it ends. Once the session takes an edit or the
    last piece of a save, it settles the change and journals what may have changed even if
    the viewer disconnects.
  - **Files of any size.** A file is read by pages of at most `display::READ_BYTES`, each
    from where the one before it ended, until one reaches the file's end as its read finds
    it, whatever length the file stated. One cut short ends on a line end, so the root reads
    each byte about once: what follows a page's last line end is read again by the next
    page, up to a page of it where a line is that long, and the worker reads a chunk or so
    past a page before its read stops. A save larger than one message is sent in
    pieces, streamed into the one staged write on the root that a single save makes: it
    commits as the last piece arrives, and pieces that stop leave the file as it was. A
    save that expects a digest has the root hash the whole destination as it commits,
    under the lock every commit in its process takes, whatever its size.
  - **Without a session.** What a front end asks of a machine with no session there
    (`Directories`, the directories a new session's workspace is completed from) runs on
    a connection of its own (`remote::Sessionless`), which fails at once while the machine
    is offline, to the root a new session of its product in that directory would have.
    Who may ask is read where a launch reads it: the library's `Sessions::sessionless`
    refuses a product the connection is not offered in that place, and the host's
    `Host::workspace_root` refuses as that session's launch would be refused. A front end
    can ask only for the worker's operations (`skyhook_worker::protocol::Wire`), never
    one only a root answers. Listing (`display::ops::sessions::directories`) is one call of
    the worker's `op::Subdirectories`, which the machine answers whole: it reads the
    directory there, looks at an entry only once its name matches, follows a link only
    where it would be among the names answered, and sends the first 50 names in name order
    and whether more may match. The host passes that answer on unchanged. A workspace's
    configuration file is read (`display::local::Aside::workspace`), on a machine or a
    terminal's own directory, in one `op::Read` of a regular file, dropped past
    `file::FILE_BYTES` and parsed where it arrives as every configuration file is; a
    host is handed the reader to draft, resume and answer `Account::Configuration`
    with (`local::Aside`), so it reads a root only on its front end's turn. A new session
    gets its own reader (`local::ForLaunch`), never a stream from any of those reads. A
    root refused or out of reach for it is said as such, never as a file that cannot be used
    (`config::workspace::Got`).
  - **The scratch place** reads no repository (`skyhook_root::Root::scratch`).
- `skyhook-link` (`link`): both ends of the [link](remote-transport-and-shims.md#links) between
  a server and the peers that connect out to it: a peer's key pair, the handshake that
  authenticates each of its WebSocket connections, and the control connection on which a server
  asks a peer for byte streams and a peer tells the server how loaded its host is. It links only the worker, `config` and `base`, so a peer carries
  no session code.
- `skyhook-schema` (`schema`): the proc macro that builds the session journal's schema image at
  compile time.
- `skyhook-markdown` (`markdown`): the parser, section boundaries and safe points to
  resume parsing growing prose, shared by the display contract, terminal, browser and
  documentation build. Reading Markdown needs no worker or session runtime.
- `skyhook-display` (`display`): the contract between a host and its front ends. It defines
  session records (including model messages and requests), catalogs, permissions and typed
  operations and replies. It owns the wire, codec and remote client. The serving host
  performs operations (`Perform`); the client hands its host the connection to drive.
  The crate builds for the browser without the session runtime, linking `base`, `media`,
  `config`, `tools` and `markdown`.

  The contract owns how to interpret its data, even for a feature only one client exposes.
  Its session folds apply records and live updates to [observations](#observation), turns,
  agent outlines and transcript facts. The terminal and browser use the same rules for
  agent names, status and timing, request phases and failures, job states and waiting
  reasons, tool arguments and output, reasoning sections and explicit answers to questions.
  Clients choose how to present those facts and how people interact with them.
- `skyhook` (`skyhook`): everything that needs a session: the agent runtime, providers, the
  journal and its store, the tool catalog, policy and admission, the host-only tools, the target
  registry, the protocol client that connects to shims and deploys them, and the display
  interface as a host performs and serves it.
- `skyhook-security` (`products/security`), `skyhook-chat` (`products/chat`) and
  `skyhook-apps` (`apps`): two products and the command line; see
  [products and hosts](#products-and-hosts). Each product is a crate of its own under
  `products`.
- `skyhook-server` (`server`): [the server](#the-server), a library and its binary. It links
  the library and the crates beneath it, the products it hosts and the link, never the
  applications. Its release binary embeds the web client.
- `skyhook-web` (`web`): the [web client](#web-client), a Leptos page that links `display`
  and its dependencies, never the session runtime. Trunk builds it into `target/web`.
  The page loads all its assets from its own origin. The editor and code blocks share
  CodeMirror grammars and highlighting, loaded on demand. The build checks links and
  headings in the documentation listed in `docs/src/SUMMARY.md` and embeds the pages for
  local rendering and search. The public `/docs` route and the standalone `skyhook-docs`
  site (`target/docs-site`) use the same reader and content.
- `skyhook-shim` (`shim`): the binary a remote target runs. Of the workspace it links only the
  worker and `base`, so it carries neither session code nor the JavaScript engine, tool
  schemas or rendering.
- `skyhook-daemon` (`daemon`): the binary a machine runs to connect out to a server, the
  [daemon](remote-transport-and-shims.md#daemon). It links `link` and `root`, including the
  JavaScript engine and the tool definitions the root needs to run local reads, but no
  session database, providers, agent runtime or display code. On Linux the daemon owns
  [automatic updates](../guide/daemon.md#automatic-updates).
  It checks the installed executable against the configured server on each control dial,
  alongside the link handshake, never on stream opens. It hashes the executable once, keeps
  the digest of each verified atomic replacement and uses that digest on the next check.
  A protocol mismatch with a different build installed requests a restart from the runtime
  by exit status 2. A compatible process continues serving until its next normal restart.

A worker wire type that a tool's schema or the configuration's embeds, such as a command line or
a credential, derives `JsonSchema` beside its one definition in the worker or `base`, so its doc comments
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
| `tool::executor::ToolExecutor` | Admission, routing, authorization and supervision of model and script calls, including which reads a connected root may handle locally. |
| `session::SessionStore` | Durable events, content-addressed blobs and saved job results, including references to captures kept on other machines. |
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
opening's for a new one and its journal's for a kept one, removed from every mode, once the
modes and MCP servers naming a host capability the product does not declare are left out
(`Config::offer`); then
root-mode admission and selection of the configured defaults; and a draft, new session or
reopen refused, as `Refusal::Required`, where the root's grant in its mode, after the blocks
and the delegation depth, lacks what the product's root cannot run without), the approval
policy and each
session's approval mode, and the prompt channel to whoever attends a session
(`interaction`), and prompt attachments.
It takes values, never the paths to read them from; the
front end applies any remembered choices, names the directory the sessions are kept in, and
supplies what a session runs on (`launch::Hosting`), none of which the library finds itself:
the root, the host's skills and instructions, the shim catalog, the spill directory and the
machines it links that a session may use as targets; how calls are approved it says as it
prepares each launch (`launch::Approvals`), so each catalog says it too. What belongs to the workspace, its instruction
file and its skills, a session reads through its root with the operations its tools run there,
never from the core's own disk; the `targets` of the configuration files its root reads, its
own and its workspace's, the root hands over as it decodes them, with why it skipped its
workspace's, which the session opens warning of, and the session judges them beside
its host's targets as it judges any later layer. One reader serves each kind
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
then. Viewing a reopened session, renaming it, recording a status and cancelling a job
require no root operations. Work that needs the root waits for the connector and fails
if it cannot connect.

`Launch::selecting` checks the mode and MCP server names in `Opening::New` against the
launch's catalog. A host that withholds a server from a place withholds it from every new
session there. Reopening uses the full current catalog for the account, product and place,
not the selection at creation.

For a machine, `config::Shared::rooted` overlays the `machines` rows selected by root id
from both layers. A tethered terminal supplies its own file's MCP servers alongside its
targets. On either root the workspace file adds the final layer. Each entry replaces any
same-named server in full. The server checks central, machine and workspace MCP requirements
against all hosted products' capability declarations before filtering for a session.

A product's `RootMode` determines the modes available to its root. A fixed root offers only
its configured default throughout the catalog, launch and session. Only a host's own layers
decode an MCP server's `default` (`McpDefault`). After the product configures the launch, the
server checks the account's `mcp_defaults`, then the entry's `default`, otherwise selecting
the server by default.

MCP placement (`mcp::config::Placed`) determines where a call runs. Only a host can make a
server central (`McpServerConfig::central`): an HTTP endpoint without a startup command. All
top-level `mcp` entries in the server's layers are central. The host makes their requests
and reads their header values locally, without involving the session's root.

Admins have every system server. Other accounts see only those granted to them
(`config::rows::Rows::beneath` excludes `Rows::withheld` by account in SQL). Grants refer to
entry ids (`mcp_grant`, `mcp_grant_every`) and change with configuration writes
(`config::Change::Grant`). The store initially grants every new system entry to all accounts
(`mcp_grant_every_made`).

MCP servers from configuration files, machine rows and product settings run on the session's
root (`skyhook-root`). It runs startup commands in the workspace unless the entry names
another directory. It makes HTTP requests on its network with its proxy settings and trusted
certificates. It reads header credentials once per connection; values resolved on a remote
root stay there rather than returning to the host. Servers start as the session reads its
workspace from the root, which is when its tools are fixed. A root that cannot be reached
then is no server's failure: the work that needed the read is refused with the connection's
error, and the next work starts them. A server's command ends with the root's connection it
runs over: a server whose command ended so, a stdio server or an HTTP server the session
started, answers nothing until the session is reopened, while an HTTP server it started no
command for is reached over the root's next connection.

MCP discovery reports and skips oversized tool definitions before registration. The whole
catalog must still fit the server's discovery limits across all pages and have unique names.
In a call result, each image block becomes a stored reference or an import error. All blocks
share one attachment budget; the first import error fails the job with the complete mapped
result, including images imported after that error.

The SSH agent a command on the root is given is the root's too, asked of it with another of
those operations each time such a command starts: see
[authentication](remote-transport-and-shims.md#authentication).

A product's own files are its session's root's too. A product reaches them only through the
root's files (`tool::RootFiles`), which its tools and its session hooks are handed beside its
tables: paths resolved in the root's workspace, and files written, copied and removed there
with the operations the built-in tools run, plus file digests and publication of generated
directories. They run alike on a root in the session's process and one over a connection, and ask
nobody: a product's tool runs them on its caller's capabilities. A product keeps nothing but
its tables in the directory its host keeps the session in.

Core's `display` module is what a front end opens those sessions from, reads them through and
sends them its commands with; what crosses it, and the client of sessions served elsewhere, are
`skyhook-display`'s. Its two levels are `Sessions`, a launch as its front end sees it (a
catalog in place of the configuration, personal preferences, saved sessions, product pages
and the opening of a session, which says whether anyone attends it and, for a new one, what
it blocks), and `Viewer`, one viewer of one open session. A request to either is a
type naming its reply (`Operation`, in the display crate), performed by one generic `call`,
which in this process is the operation's own function (the library's `Perform` of it). `Sessions` keeps the sessions opened through it, so a session opened
again is joined, one session with two viewers, and one being shut down or closed is opened
afresh once its viewers have left. What a command decides is decided there, not in the front
end: continuing chooses what the root's turn takes of the front end's model and mode, a
status is journaled or handed back to be shown, and a product's page is read one at a time,
bounded, again once the product's tables are written or a job of the session moves, and pushed
to whoever follows it only once it is another page. A follower rests 250 ms after each read,
so a run writing many times a second costs a few reads a second. Changes while it rests or
waits for its turn are answered by the next read. Those during a read prompt another. A subscription that asks to open
the first section takes that choice from the first successful read, reading again for the
records only if there is a section to open. What a session asks whoever attends it, an
approval or an agent's questions, is held there too, one holder for each open session: every
viewer observes the prompts still asked, the first answer any of them sends is the prompt's,
and a later one is refused to its sender alone. The browser and terminal start each
question with nothing picked. A recommendation is a hint, and moving focus neither
answers a question nor changes a confirmed answer. With `Approvals::Mode`, an attended session
shares one live mode across viewers. Switching to `Allow` settles pending approvals, not
questions. Neither the switch nor a draft's starting choice changes another session's default.
An unattended opening uses `AllowAll` regardless of that default. `Approvals::Policy` instead
uses the host's policy for either attendance. Sending a message leaves all questions and
approvals open.

Every viewer sees the root's queue. Any viewer can withdraw a row until a request boundary
claims it or a viewer edits it. An edit holds the original batch and all later rows in place.
A model named by the edit supersedes a choice made before the row was queued, not one made
since. Only the editor can save or cancel; losing that viewer cancels its edits. Queued rows
keep the session open even between releasing an edit and claiming the rows.

A stop holds input until continuation or redirection, even if the interrupted wait has
since ended. The sender's observation revision distinguishes input queued before it saw the
stop from a redirect sent afterwards. A redirect behind an edit waits for admission before
releasing any links. Another interrupt cancels the redirect, not the rows. A refusal leaves
the rows and links held and reports the reason to viewers. Ending an edit rechecks blocked
redirects. Continuing just the queue saves the selection until input is available; a stopped
turn can continue without the edited input.

The terminal and batch jobs interact with the session only through its viewer. Renaming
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
its caller's. A new session's opening may carry its first message, which is one step with
the creation: the message is checked as a request boundary would check it under the root's
profile before anything is journaled (`Harness::new_session_holding`), and commits with its
attachments and the root's start in the first transaction. The root rests short of an answer as
reading that journal would leave it. The product's `opened` hook runs, then the host is asked
to keep the session. A refusal removes the new session, including its directory even if
its journal could not be created. Deletion before publication refuses the opening as
deleted, without waiting for the host. If deletion has already won when the host answers,
the root starts no turn. Any other close waits for the answer and, once kept, gives the
opener a closed viewer, not a refusal to create the session. Only after the keep does the
root's first turn begin on the message (`FirstTurn::begin`, which only the opening holds, and
which runs once: the `Begin` command a child's call starts its invocation with), and whatever goes wrong from then on fails that turn, which `continue`
takes up again with the message the journal holds. An opening that lets go of its claim
unpublished tells the host `closed`, as the keeper does when an instance closes, so whatever
the host registered as it opened the session goes either way.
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
one closes automatically once it has no viewers, running work or queued input. Queued input
includes unread messages for an interrupted call that has yet to install its child. The keeper
decides under the lock a joining viewer takes, so the unload is never seen as a stop.
Its root going away is its host's to tell, through `end`: a front end that is its own place's
root stops each session before it exits, and the server ends a terminal's own-place session
once that terminal is gone.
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
and a large one holds back nothing else on its connection.

Opening a saved session for an interactive visit takes two round trips. The first opens
its viewer. With that viewer the client asks for `Begin`, an observation and the two
initial history reads (`Outline` and `Load`) together. The server admits and answers
each separately. It begins the session, including any requested model switch, before
observing it. Only then do the two reads start, while updates already flow from the
snapshot boundary. A lagged observation is replaced without beginning again. Callers
that need no history can still open and observe without reading it.

A terminal sends the display protocol version and one product's name as it connects.
The server ignores unknown fields in that greeting so it can still read the version and
product from a newer terminal. A browser sends the display version alone. For either
client, if the versions differ, the server replies with its own version and ends the
connection. The display version covers everything that crosses, including serialized
session records. That includes the result schemas shared by registered and delegated
`read`, `glob` and `search` (`skyhook_tools::reads`). Both ends know them, so a job's
output schema identical to one of them, down to the order of its fields, crosses by
reference. Every other schema crosses in full, including a different one saved for the
same tool by an earlier release. A change to a database format alone changes nothing on
the wire.

A slow connection delays only its own streams. A subscription replies with a snapshot,
then pushes changes from that boundary. Observations and subscriptions stream only if
the snapshot can be sent. A connection (`wire::Subscription`) can follow session lists
and activity, accounts, hosts, saved workspaces, recent choices, a selection for a product
and place, configuration and draft catalogs, subject to the caller's access.
A viewer (`wire::ViewerSubscription`) can follow a product page, workspace differences from
`HEAD` and a job's output. The client keeps the viewer for those subscriptions; the server
holds no extra viewer for them. They end when the session closes.

Each subject defines its updates. A list tracks its subscriber's last boundary, not its
rows (`skyhook_display::Window`). Activity starts empty. A changed draft catalog or product
page replaces the previous one. A workspace diff sends changed files and removals
(`Differences`); a job sends its output again as it writes or moves, or successive pages
of a selected field. After lag the client takes a fresh snapshot, including all requested
extensions for a list (`Window::resumed`). Activity starts again without replay.

The display wire and the execution protocol between a root and its workers share no
message type, no codec function and no connection; only the MessagePack library is common
to both.

A subject added to what a connection subscribes to writes its `wire::Subscription` variant,
its snapshot and push types, the rule that makes a push of a change for one subscriber (or
none), a host method that answers its snapshot with the changes from then on, the turns of
the store that push its changes once they commit (`Database::write_told`) and the snapshot
read in a snapshot pinned between commits (`Database::read_pinned`), an arm of
`display::serve`'s subscription stream, and its client's handle with how it subscribes
afresh once it lags; it uses each account's channels in `notices::Notices`. A subject added
to what a connection subscribes to of one viewer's session writes its
`wire::ViewerSubscription` variant, its first-held and push types, a subscription taken in
this process that takes no seat of the session, ends as the instance closes
(`Open.ending`) and takes every change told before a read with that one read, an arm of
`display::serve`'s subscription stream (`serve::Pushing`), a declaration of the method,
first answer and push (`display::subscription`) for both local and remote viewers, and its
client's handle, which keeps the viewer it was made by.
A new workspace subscription reads the root afresh: neither an external edit nor a
reconnection need advance the journal. Subsequent reads follow journaled changes on the
root, an `exec` job ending or a turn completing. Subscriptions to the same diff share one
read for all changes before it began. A failed read answers other diffs waiting for it,
including new subscriptions already waiting, but not ones begun after the failure. They
stay subscribed and get the next answer whole, even if unchanged. A session's
subscriptions, including those to job output, make one read of its root at a time
(`display::ops::files::Followed`).
Both reuse the wire's `Pushed`, `Unobserve` and `Ended` (over `Subscribe` or
`ViewerSubscribe`), each stream's bounded sending (`serve::Sending`) under the connection's
hush, so a hushed connection is pushed nothing more of either, what its client asks of it
(`Pushing::ask`), and the client's one subscription (`remote`'s `Subscribed`, which
subscribes afresh once it lags, as the viewer for one of a viewer's session), its kept pushes
and its letting go of a stream it drops (`Kept` and `Followed`). A job's output is told its
changes by its session, which keeps a channel for each job followed while anyone follows it.

The terminal shows local rows, submissions in flight and the queue in the root's activity.
A successful submission stays marked as sending until the terminal sees a returned row or
reaches the reply's revision. A refusal restores the rows in place and pauses delivery.
`/resume` releases the local queue with each row's captured choice and mode. `/retry` uses
the current selection for all stopped local rows and passes it in `Continue` for the rows
the session holds. A journal failure leaves locally unsent rows in the terminal.

Both clients keep drafts and their choices separate from edits and refused messages.
Every new message names the model or delegation and mode shown at send time, even
when both follow the root. At a boundary the last named model and mode win independently.
Editing a queued row preserves omitted choices unless the editor picks replacements.
`Continue` uses the draft’s selection even during an edit. Each
message, including an edit or opening, waits for its own attachment reads before submission.
The terminal edits local and shared rows in place. Leaving a browser edit releases the row
and keeps unsaved changes locally, letting attachment reads finish against that edit
before returning it to unsent messages. If Save or Cancel was already submitted, only a
failed save leaves local input after departure.

The terminal serializes notices, queue operations, scripts, interrupts, continuations and
activations through one task. The viewer can serve calls concurrently, so the terminal waits
for each reply before sending the next request. This ensures that nothing sent before an
interrupt reaches the session after it. A script the terminal started holds the root until the session
says how it ended, whatever the terminal observed or lost meanwhile; one that failed pauses
the queue. An interrupt takes back a script the terminal has not yet started, whether its
session is still being created or the task has not yet reached it. Every interrupt during
creation pauses the queue, even if it was resumed since the last, and stops the turn the
first input began as soon as the viewer arrives. Only an opening refusal returns that input
to the queue. The terminal takes the viewer before observing the session: a failed first
read recovers on that viewer just as a later read does. The answers land as work on its
event loop: a batch the session took or refused, and what it gave back of a row asked back.

`skyhook-apps` (`crates/apps`) is the terminal application: the TUI, clap admission, `.env`
loading, the configuration files, batch jobs, the `auth`, `dump` and `stats` commands, standalone
preferences, termination signals and the embedded shims. It keeps a workspace's sessions in the
workspace's `.skyhook/sessions`, and supplies each launch the user's skills and instruction
file. Its two binaries each dispatch their own
command line, and the security binary adds its options, the name of its settings file
(`security.yaml`), its `runs` command and its look. `runs` prints the product's pages of a
workspace's saved sessions, read through the `Sessions` of the product configured as a batch
job there would be, which launches nothing to read them, with the generic plain-text page
renderer.

Interactive clients apply personal preferences to new drafts without changing the launch's
catalog or the session journal. The last accepted selection belongs to a product in a
workspace, or to the product alone for Chats. `DraftCatalog::defaults` takes the last
listed model or delegation and the last still-offered mode independently, falling back
to the catalog's preselection and configured mode. Explicit choices take priority.
Both clients follow configuration and preference changes for untouched drafts. While a
person composes a message or chooses what it will run on, the model and mode stay as
shown. As soon as the draft is clear again, with no picker open or settings chosen,
it catches up to the latest defaults without waiting for another update. The current
catalog still determines which choices are available.
Resume uses the recorded selection instead of preferences. Batch jobs neither read nor
write preferences.

The standalone terminal uses a private `state.db` per user, with workspaces keyed by
resolved path. Web, tethered and attached clients use only the account's preferences in
`system.db` through the existing display connection. The server keys a workspace by peer
id and path. Both stores use the same schema and queries (`skyhook::db::preferences`); the
server adds foreign keys to accounts and peers.

The serving host remembers selections in acceptance order across all its viewers, not
in the order clients send requests or receive replies. An attended session counts its
first message once the host keeps it, the last selection in a batch once it queues the
rows, and a continuation once the root takes it. Refusals, empty batches, no-op retries
and child-only continuations leave preferences alone. Closing the viewer does not undo
an acceptance. Each selection also moves its model or delegation to the front of the
user's recent choices across all products and places. The terminal sidebar setting is
user-wide and saved independently. Neither changes approvals.

A terminal's drafts share one catalog (`tui::app::Drafts`), requested at startup for a new
attended session of its product in its workspace with the command line's blocks. An open
session reads its own from its viewer's facts. The command line's `--model` or
`--delegation`, and `--mode`, are checked against the drafts' catalog before anything opens,
and take precedence over preferences for the first session.
A batch job asks the catalog of its new session, nobody attending it, as it opens it, and
checks its `--model` or `--delegation`, and `--mode`, against that. A draft's catalog lists every mode a new session of
its product may start in (`Launch::start_modes`); a session's own lists those its root runs
in (`SessionHandle::modes`), which for a new batch job is the one its opening selected alone.
The session catalog gives each mode's effective root grants under the live ceiling and the
remaining delegation depth. Both clients use those grants and the root's journaled grants to
recognize the same widening as the runtime. The terminal and web pickers reorder
`Catalog::listed` with `Catalog::by_recency`: listed recent choices once, newest first, then
the rest in declaration order. This never changes the catalog's default. A draft retains an
explicit choice across catalog changes. An unavailable selection waits for restoration or
replacement. Both clients mark a missing mode unavailable by name, distinct from an
offered mode that needs reselection. The web form needs a listed choice and, for machine
sessions, a workspace on a machine that accepts starts. The selected workspace supplies
both the machine id and the resolved directory. Both clients and batch jobs use
`DraftCatalog::opening`, which names the mode even when it was not chosen. A new batch session uses
the catalog's default choice and mode unless the command line names others. In both interfaces,
`--mode` changes a resumed session with its next prompt, so it is refused with `--resume`
and `--script` together.
A batch job announces the open session's id before it reads a script or a resumed prompt's
images. Only once it has read that input does it switch a resumed session to the model
or delegation named on the command line.

Tethering is decided before anything starts (`skyhook_apps::tether::Mode`): a configuration
file with a `server` key tethers the command line, and then only the `targets` and `mcp` of
that file are read of the local configuration, nothing else, `.env` included; the server reads
the workspace's file through the terminal as it reads a machine's. A tethered terminal runs the same TUI over
`Sessions::Remote`, offered its product in its own place alone (and stopped with the
server's reason as its drafts' catalog is refused, where the configuration cannot launch
that product), from a `skyhook_link::Tether`:
its key from `credentials/client.key` beside the configuration file, its directory served
in-process by `skyhook_root::serve` with the file's `targets` and `mcp`, decoded once as it
tethers, the servers by the library and written out again as they decoded; a file whose
targets or servers do not hold stops it with their diagnostics. Its display
connection's `Offer` shows them, every secret as where it comes from alone
(`skyhook_config::shown::Shown`, made by `Shape::conceal_sources`), which the server keeps on
the terminal's record while it is connected and carries in its client's rows of its own
account (`display::Serving`).
`auth`, `stats`, `dump config`, `dump skills` and `runs` each use one display
connection opened by `tether::through`;
`dump skills` lays the workspace's own skills, discovered in the terminal, over the server's.
A missing explicit file or a file that cannot be read or parsed stops discovery even for
commands that do not load the rest of the configuration.
What would redefine a session on the command line (a product's settings file) is refused while
tethered. A batch job opens its session through the same `Sessions` a tethered terminal does,
on terms that say nobody attends it, and runs it with the code a job running by itself runs
(`batch::Job`), racing the connection's loss. A product's own session options fill
the server's scope form instead (`Product::fill`), for a new session only. The terminal stops
its session once either connection is lost: the link's `Tethered::control` ends at the
control connection's first loss rather than dialing it again. `register` enrols a new key at
the client control endpoint with the account's enrolment token, after the kept key, if any,
was refused there as revoked or unknown.

How a command line runs is decided before its runtime starts, since that decides whether the
invocation's `.env` is loaded (`tether::Mode::of`; the rule is the [configuration
overview's](../configuration/overview.md#how-the-command-line-runs)). A daemon's file named with
`--attach` attaches it. Otherwise the configuration file it reads (the one `--config` names, or
the first user file that exists) tethers it where it names a `server`. Otherwise it looks for
running daemons in its own user's runtime directory alone (`skyhook_link::attach::running`):
`attach::runtime`, which the daemon reads its directory by too, takes `$XDG_RUNTIME_DIR` only
where it is an absolute path of a directory the effective user owns, so no process reads or
writes another user's directory as its own. Only where it finds a daemon does it ask the loader
for its configuration, using the document already read: by itself where that defines a
provider, attached through a sole daemon where no file exists or the configuration defines
no provider. Errors stop the command without choosing another destination. The loader runs on
a runtime of the starting thread alone, which is dropped, its threads joined, before `.env` is
loaded; the files are read again by the loader where it then runs by itself, and only then.
`.env` cannot change the decision, as it cannot change which file tethers. A daemon's file is
one named by a public key, a regular file opened without following a link or waiting on a FIFO,
that a running daemon holds locked: a look through the directory passes over anything else,
and the daemon stages its file beside the directory before it takes its place. The key the file
names is read as its owner's, refused where that user does not own it or others may read it.
Attached (`skyhook_apps::attach`), the command line holds one display connection at
`/link/display`, whose offer names only its product; it roots nothing. The server tells it, as
it welcomes it, that its sessions are rooted on the daemon's machine (`wire::TerminalTold`),
and the handshake the machine's name, which crosses as a `MachineName`. The terminal's drafts,
openings, quit, footer and session switcher read where its sessions are rooted
(`tether::Rooting`): a new session is in the terminal's directory on that machine, quitting
leaves what it opened running (`crate::stops`, read by `leave` and `App::quit` alike), and the
switcher lists the machine's sessions of that directory by the list's filter. A batch job still
shuts down what it opened. `dump` reads what a tethered one reads, its configuration composed
for the machine. `auth` uses the same display calls as when tethered, on behalf of the
machine's owner. A display connection the server no longer holds, as one whose peer was
revoked meanwhile, is answered with the refusal before any welcome (`Greeting::Refused`,
`display::refuse`).

Configuration files are the applications' own (`skyhook_apps::config`): discovery of the user
and workspace files or the one a command line names, reading them, and reporting the file
and setting responsible for a failure. One loader reads both kinds: `config.yaml` as `Config`,
checked against the host capabilities of the product it is loaded to run, and the settings file a product's
binary names, as that product's `Settings`. A local launch looks for both files in the same
resolved workspace it uses for its sessions. Inspecting an explicit file alone needs no
workspace.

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

The applications share a workspace's `.skyhook/sessions`, the shims and the capability rules.
All products share one [session format](#database-formats-and-upgrades), even those that add
tables. See [launching products](embedding.md#products-and-launching-their-sessions).

### Chat product

`skyhook-chat` (`crates/products/chat`) needs no workspace: it is rooted in its host's scratch
place. Its configuration edit makes its one mode, `chat`, the configuration's only mode and its
default, as the security product replaces the configuration's modes with its own. The mode
holds the capabilities its settings (`ChatSettings`) keep of read, write, network, agents and
MCP, all five when the list is omitted, and their instructions. Children inherit it; without a hint
it is not offered as a choice. The product also replaces the configuration's delegation depth with
its own, one by default. Only the server hosts it, and only the system layer sets its
[product settings](../guide/server.md#chat-sessions).

### Security research product

`skyhook-security` (`crates/products/security`) owns the research settings (`SecurityConfig`),
launch overrides (`RunRequest`), modes, templates, delegation, tools and report writer. The
host supplies the settings; the terminal layers in `security.yaml`. Configured modes replace
same-named built-ins in full. Templates render instructions and a persona for each agent's
capabilities and modes. Model role assignments define the delegation.

A run is a session. A [session extension](embedding.md#products-and-launching-their-sessions)
keeps the research tables beside the journal in `session.db`. Resuming continues the run with
its original worker count and shortlist threshold and refuses overrides. Each embedded mode
states which capabilities it requires. The session omits modes that lack a required capability
and limits all modes to the capabilities of the configured root mode. Each time the session
opens, the run records which phases the root can delegate (`Phase::mode` maps phases to modes)
and which kinds of location the probe mode can read. Unavailable phases owe no work. A
read-only view of the run uses the same recorded capabilities.

The run's `artifacts/` and `reports/` directories live under `.skyhook/sessions/<session>/` in
the root's workspace. They stay on that machine even when a server hosts the journal. The
[security guide](../guide/security.md) describes the research pipeline. The store in
`crates/products/security/src/store` documents each table and derivation at its definition.

**Recorded.** The store is one graph and one audit log.

- A `node` has a kind (component, path, state, premise, flaw, candidate or finding), a title,
  a body and a detail row of its kind sharing its id. A `location` (a code region, a binary
  address range or an interface operation) also has a detail row of its kind. Edges join
  detail rows. A path has two ordered lists of steps, one before the entry and one starting
  at it. Each is set whole, independently, as are a candidate's chain of flaws and its actions.
  The first flaw in a chain is its root. Each state check replaces its current set of premises;
  earlier events still name their own premises. An edit leaves omitted fields alone and can
  clear a premise's location or a flaw's CWE.
- A duplicate of any kind but a finding merges into a live node of its kind. `merged_into` is
  one hop: a merge redirects edges and earlier merges to the survivor. A component stays in
  scope if either component was in scope. A merged path keeps its steps, and a merged candidate
  its chain and actions, as history. Writes resolve a merged id to the survivor; `research_node`
  reads the node named, even after a merge.
- A node recorded in error is retracted rather than deleted: a path is unswept, swept or
  retracted, and a state or component recorded or retracted. A retracted node remains visible
  but owes no work and holds none back. An input state's location stays reserved even
  when retracted. A duplicate create reports the existing state and whether the supplied fields
  differ, without writing an event or changing the record.
- A file or interface has one owner. Naming it on another component transfers it, and both
  components' histories name the item and its previous and new owners. Each item keeps the
  event that assigned it. Each state access keeps the event that recorded it; a state merge
  records the accesses it gives the survivor. Marking a component `inventoried` records
  that event as its inventory look.
- Each graph change records one `event` with the agent and its note. A write marks the nodes
  it affects directly. A common rule propagates those effects through the graph as it stands
  after the write. `event_node` records the strongest effect on each node (`concerns`,
  `disputes`, `standing`, `changed`, in increasing order).
- Premise and flaw statuses, assessments and verdicts keep their history. Each result names
  the event that recorded it and whether it came from the work responsible for deciding it.
  Only that work can replace the result. A different result recorded elsewhere is a proposal:
  it can trigger another look without replacing the decision. A proposal or contradicting
  evidence does not dispute a decision made by the same work, or an undecided node created
  by that work.
- An environment records instructions, the interfaces it serves and their addresses. It is
  either shared across the run or specific to one candidate. Unless explicitly assigned, an
  environment recorded during a test belongs to the candidate under test. A candidate's
  `research_node` view includes only its own environments. `research_list` with kind
  `environment` lists all environments, shared and candidate-specific, oldest first.

**Search.** `research_search` finds nodes by text or code location. When a query specifies
both, the same node must match both, but the matches can be in different fields. A merged
node's text and locations count towards its survivor. Results are paged by the survivor's id.
Each result shows up to five matching lines and counts the rest.

The index stores case-folded sequences of three characters (trigrams), not a copy of the
source text. It indexes locations and file names separately from the rest of a node's text.
A write updates the affected parts in the same transaction as the fields it changes. For
example, adding a note without a location leaves the location index alone. Search uses the
index only to rule out impossible matches, then checks the original fields against the query.
If it cannot infer any required trigrams or the index query would nest too deeply, it scans
nodes of the requested kinds from the page cursor. Common trigrams may narrow the search
very little.

**Derived.** The store maintains current state so readers need not reconstruct it from history
for every node. Each write declares which nodes its event names and which relations changed.
In the same transaction the store recomputes the affected rows using the same rules as a
full rebuild from the records. If the session reopens with different probe capabilities,
the store updates the affected rows then too.

- Each phase defines which events bear on its work on a subject (`bearing`). The latest such
  event is the work's **basis**. The store tracks the latest relevant event other than an
  environment change. Readers compare it with the latest applicable environment record.
  Changes by the task or its helpers do not advance the basis, except for merges.
- The store tracks the latest material edits, the standing of each premise and flaw, and
  which candidate results still stand. It also keeps each candidate's confidence and standing
  within its root group.
- For each phase the store keeps the subjects that still need work according to the research
  records. For tests it keeps only the set of possible candidates, not the choice among them.
- For the synthesis it tracks paths and candidates outside the scope, unswept paths with
  reads on uncovered interfaces, and deployment premises for the user to answer. An interface
  is uncovered if no shared environment serves it or the session cannot probe it.

**Scheduling.** The store records attempts, not a plan. Queue reads combine the derived state
with the phases the session can run, the tasks still live and the attempts the scheduler has
spent in this invocation. The scheduler also supplies work already running when it asks what
can start.

- A `task` belongs to the job of the agent that began it. It records the starting basis of
  each subject in the task. If the agent or a helper begins the same work again while the
  task is live, it gets the existing task. An attempt counts from task start and survives
  interruption and resume. A task is live while its job is. Ending the task does not by
  itself settle the work.
- Two attempts at the same basis exhaust the work once neither task is live. A launch that
  ends before task start counts only in that scheduler invocation, not in the stored task
  history or the Research tab.
- The queue selects tests at read time because the choice depends on live and exhausted
  attempts. It compares validated and conditional candidates within each root group, and
  unproven candidates that share a blocking code premise once attempts to settle it are
  exhausted. The most severe eligible candidate goes first, with ties going to the oldest.
- `research_startable` pages ready work in pipeline order, with the other ready subjects in
  each bundle. It skips live or exhausted work and work held back by running or earlier-stage
  work.
- The run's scope consists of the components marked in it. Nodes reached only by paths entering
  elsewhere stay recorded but owe no work, save the premises of such a path that a live
  candidate starting in scope performs.
- A component in scope that receives external input needs an inventory look until a look marks
  it `inventoried`. A new file, interface or shared environment serving one of its interfaces
  can trigger another look. So can a leftover: an input state at one of its locations that no
  path reads, or an unswept one-step path into it created or edited since its last look by
  work other than the path's own sweep or probe. A leftover does not advance the basis, so
  two looks that leave it exhaust the work.
- Inventory prioritises components by the number of unswept paths through them, then by map
  order. A path's sweep or probe waits for those components' looks to finish or exhaust their
  attempts. Settles prioritise premises blocking a review, then those a live flaw depends on,
  then the rest.

**Told.** The root agent receives the run's facts as host state with each request; the agents
below it get none, and what they need travels in their briefs. The Research tab renders the
same facts as a page of typed blocks, which the host lays out. Exhaustion is incomplete work,
not a completed stage. An empty queue can still leave work running or exhausted,
questions awaiting the user or interfaces uncovered. The page and host state share
one read of the facts, even when both ask at once. A research write or a change in the state
of a task's job calls for a fresh read, which need not wait for the old one to finish.
Each live refresh reads one committed snapshot, from the facts and counts through the
last open detail. A change during the read prompts another refresh rather than changing
part of the page. Until the research or its tasks move, opening or sorting a section can
reuse the others from the last page. The page carries the session's opening time. Each front
end shows elapsed time from its own clock without refreshing the page.

An agent receives a bounded digest of others' changes to each task subject as a host event.
The task log serves as the subscription. The digest covers events in the phase's `bearing`
after both the task's start and the agent's cursor, excluding link and unlink events. At task
start the agent gets a separate digest if the subject's basis has advanced. It covers changes,
including links and unlinks, since the latest basis used by a previous attempt in that phase.
Attempts on nodes merged into the subject count too.

**Reported.** `reports/` is a projection of the store, which `research_generate` renders from
one snapshot and publishes on the session's root: a folder for each root flaw whose finding
reports its scenarios as they stand, with a folder for each test
the report states holding a copy of each of its artifacts beside the digest the test recorded,
and a hardening list of the confirmed flaws no finding covers: no scenario standing
validated, noted or conditional holds them. A finding's scenarios include those standing
unproven, after the rest, and one whose scenarios all stand unproven is listed apart from the
findings. The index accounts once for each root with reportable scenarios. A root without
a current report is pending if none has been written or stale if the recorded report no
longer matches. Both lists identify the other flaws in those scenarios, even when no report
folder is published. Hardening depends on scenario standing, not on report publication.
From the same snapshot the index states what bounded the reports: the run's owed, running
and exhausted work, the phases the session cannot work, and the deployment premises asked
or left open.

Generations take turns, and one whose caller stops waiting still runs to its end in its
turn. Recording a test takes its artifacts' digests on the root. Generation stages a sibling
directory there and checks the copies themselves against those digests in batches. A
missing or changed artifact blocks the whole export. Until preparation succeeds, the
previous export stays in place, or nothing is published if there was none.

The root then removes the entire `reports/` directory, including edits and unrelated files,
and renames the staged directory into place. This works the same on local and attached
roots. Neither directory may itself be a link or hold a live database. Installation is not
atomic: removal can stop partway and a failed rename can leave no export. The host journals
publication as a write, or a removal if installation failed after removal began. A lost
reply leaves the outcome uncertain and is journaled as a possible write.

A journal failure stops the session and appears in its failed phase. It does not undo a
confirmed publication. If the journal refuses the append without failing, the host reports
a save error and that the destination was already replaced.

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
behind whatever terminates TLS for it. Unless the deployment sets a public URL, the server
reports HTTP at its listening IP and port and uses that for redirects, without requiring
a particular browser origin or binding peer proofs to a destination URL. The
[server guide](../guide/server.md) describes its behaviour, and the [trust model](trust-model.md)
what each credential lets its holder do. It is the one crate that logs, and its binary writes
that crate's events alone.

| Owner | Responsibility |
| --- | --- |
| `settings::Settings` | The deployment's environment variables that every start reads, parsed once into typed values, and refused by variable. How accounts are signed in to (`settings::SignInMethods`) is by password, with OIDC beside it where a provider is configured, or by OIDC alone, which carries the provider's settings. The first admin's (`settings::FirstAdmin`), a name and the Argon2id hash the store keeps of its password, are read by the store's first start alone, both or neither. |
| `store::Database` | The system store under the server's data directory: the connection that writes and the turn its writers take, the readers beside it, and admission and upgrade of the file. Its first start (`store::FirstStart`) is the `first_start` row the store is made with: the one write that takes what a deployment gives a new store, the first admin and the seed, deletes it. If that write creates no admin and OIDC maps no admin role, the server warns that later starts will not read the first-admin settings. |
| `account::Accounts` | The rules of accounts and sign-ins, each a read or one write transaction on the system store, with the hashing of passwords between them. It holds the hasher only where passwords are offered, and every password path and the making of a local account take it from there, so under OIDC alone each is refused at that one place. An account's kind (`account::Kind`, local or OIDC) is a column fixed when it is made; the `password` and `oidc_identity` rows refer to the account with their kind, so only a local account has a password and only an OIDC account an identity. |
| `oidc::Provider` | Sign-in by OpenID Connect: the provider's discovery and keys, a sign-in's flow, the code exchange and the checks an ID token passes before `Accounts` signs its identity in. |
| `link::Links` | The server's end of its [links](remote-transport-and-shims.md#links): the peers enrolled in the system store and the tokens that enrol more, whom a handshake admits, the control connections of the peers that are online, and the streams sessions on machines have to them. |
| `layer::Layers` | The two layers: their rows in the system store, the system's skills in the data directory's `skills/` and each account's in its directory's `skills/`, which is removed once the account's deletion has committed, or as the server next starts; and the turn at the system store every change to either takes. Their skills are read by the library's discovery and changed one file at a time (`skills`), with the instruction text, and an account's effective set of both. |
| `config::Configs` | The configuration of both layers: their rows per document, the check that a change leaves a configuration that decodes, which yields what the layers make (the configuration decoded, or a product's settings merged), and the seed, read for the store's first start. |
| `Server` (`sessions`) | The sessions the server hosts: each launched through the product registry from its account's configuration, in a place, kept in the system store's index and under its account's directory, and served to that account's display connections; the one `OpenSessions` per account they are held in; and the server's events and tasks. |
| `http` | The routes, who may call each, what a refusal answers, and the switch of a request's connection to a link's or a display connection's WebSocket. |
| `http::web` | The web client (`WebClient`), embedded in a release binary. Every path outside the server's own answers its page, with the base and build written in. The build is a digest of the files served. A debug server reads `target/web` at startup and on each page load, replacing the page, assets and build together. The server API and the display greeting report that same build. Its files are served under `assets/{build}/`, kept by browsers for good; the page and every file carry the content security policy that lets the page load and connect to nothing but the server. |

The system store uses the library's `db` primitives, as a session does. It syncs every commit:
a sign-in that was ended must not come back with the power. Under the data directory lock the
server [admits and upgrades](#database-formats-and-upgrades) the store before reconciling any
files with it. It refuses to initialise a missing or empty store over existing users. Only a
recorded deletion authorises recovery to remove an account or session directory. Startup
compares directories with all account and session rows, even for products not hosted by this
build. It logs and retains unrecorded account, session and spill directories without adopting
them. Before serving, it must be able to list `users/` if present. It advances the account id
sequence past retained account numbers so an older store cannot allocate them again.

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
again with the cookie. A start or an answer that signs nobody in sends the browser back to the
public URL's root with the refusal's kind, where the page says why, rather than answering a
navigation with a refusal it would never show. The ID token is verified with `jsonwebtoken` on the cryptography rustls
builds, by an algorithm the provider's discovery advertises and the server checks, never a
shared secret's; a token the keys as last fetched do not verify fetches them once more.
An account made for an identity is found by its issuer and subject alone: the identity is found
or made, its role and nickname set and its sign-in written in one transaction, so two first
sign-ins of it make one account and no account of its name made meanwhile is joined to it.

Each level of authorization is a request extractor, `SignedIn` and `Admin`, so a handler
cannot run for a caller it did not name; a read that also answers strangers takes an optional
`SignedIn`, which is absent where no sign-in stands. Both forms of `SignedIn` share one
admission: when a public URL is configured, a change by cookie requires its origin.
An extractor's read is the
request's first check, not its last: a change takes the caller's `account::Leave` and checks
in its own transaction that the sign-in, and for an admin's change the account's role, still
stand, so a change asked on a sign-in or a role that ended meanwhile changes nothing. The
server has one error type: every refusal a person reads, the extractors' and the body's
included, with its text, and the failures inside it, which are logged and answered with
nothing of their cause. One match gives each its status and kind over HTTP; a display
connection is told the same refusal as a `Refusal`, or that the server could not do it.

A peer is one row whose public key is unique among peers of both kinds, so a key is a machine
or a client and never both, and a revoked peer keeps its row, so its key cannot be enrolled
again until the peer is deleted. An enrolment token is found by its SHA-256, as a sign-in's
is, and kept in the clear beside it to be shown again; the system has one from the store's
creation and an account from its own. Who is online is held in memory alone (`link::Online`), and agrees with the store by one rule: a
control connection or a stream is taken into it during a turn for writing at the store, and
whatever ends a peer's enrolment or an account's use of it (a revocation, a withdrawn grant,
the deletion of a peer or an account) closes what it ends in the turn that commits it
(`Server::closing`). A client's display connection is kept as a stream on the client, and an
attached command line's on its machine, taken in by the same kind of turn. A peer therefore cannot be admitted anything past the end of its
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
store begins after the commit succeeds, before its notices or the next writer's turn. Each
session rooted there is ended with `closure` (`OpenSessions::end`), which its keeper turns into
the session's own shutdown, and every session's stream there is told how a call on it is now
refused (`remote::Closing`), which is what seeking it afresh answers in that turn
(`Sought::refused`, from the same `Sought::admits` that decides every stream), so nothing is
admitted past the commit and the refusals have one source. The store says what is admitted
after a revocation, a withdrawal or a deletion; the two closes it cannot say, the server's stop
and a daemon's orderly stop, are held in memory while they last, refusing every stream and
ending every session rooted in their scope as it is rooted. The future `close` returns waits,
on state and with no timer, for the sessions and streams it ended. Only then does it cut the
display connections and part with the peers it took as a whole: each is told its refusal, or
for a stopping daemon that its stop is complete. The daemon exits on that acknowledgement
rather than reconnecting to repeat the stop, even if a stream the server lost is still
cleaning up. A later connection or a session reopened under a new grant neither delays the
close nor ends with it.

A link's endpoints share the listener. The server answers the opening request itself and takes
the connection over once it is switched, with the WebSocket implementation the link dials
with, so both ends of a link frame and bound a message alike.

Configuration is kept as two layers in the same tables of `system.db`: the system's rows name no
account, and each account's name the account, whose deletion removes them in the same statement.
Every statement that reads or writes a layer's rows names the layer's account in its SQL. A
layer holds documents, the shared configuration and one per hosted product's settings, as rows: an
entry of a section of named entries, or a value set whole, of the document's top level or of one
machine's rows in the shared configuration's `machines`. A machine name in a write selects
an enrolled machine by id in that turn: for the system layer a system machine, for an account
its own before a granted one. Both entries and values reference the peer, not its name. They
are listed under its current name while enrolled and accessible to the layer, suspended on
withdrawal and removed on deletion. Enrolment, rename and grant cannot shadow an account's
rows for a granted machine with one of its own. A launch selects rows by root id in the same
snapshot as the layers, so even a concurrent rename cannot redirect them.

A row is kept as YAML text and read and
written as the value it writes, its secrets read as no more than that they are set, by where the
document's description (`Decode::describe`) places them; a refusal is placed by its row and the
path of the setting. Which sections are named comes
from the document's type, and a row of a product's settings in an account's layer is refused
as it is written where the product's `Settings::WRITER` is the system's layer. The rows of a layer become a node tree that the shared layering rule
merges, system then account, each machine's rows laid over the same machine's by the same rule
(`Merged::overlay_within`), and the library's decoder decodes. Each row has a revision, which
its document counts out: every write of a document's rows takes the document's next, and a put
or a rename gives it to the row, so no revision is one another state of the row had, a row
renamed or deleted and written again among them, and none is derived from what a row holds,
which may be a secret. A listing of a layer and a configuration subscription's entry of a row
read as written carry it (`Written::revision`); a built-in entry is no row and has none. A
change to one or more rows takes one turn at the system store. It checks the caller's rights
and any revision or absence conditions (`Rows::stands`, using the same `layer::Expected` as
skill file changes). A stale row refuses the whole change. Otherwise the server applies the
changes in order in memory and writes them only if the result decodes: for a system change,
the system layer alone; for an account's, its layer alone with credentials
confined to literal values (`Reach::Document`) but in its rows bound to a machine it owns
(`config::document::Reading`, read in the same turn), then over the system's; a row of the
account's that names a source and is bound to nothing is left out with the system's row of its
place, unless the change writes it. Since every change
takes that turn, the system's layer cannot change between the check and the write of an
account's. A read of both layers is one snapshot of the store, beside its writers.

The same layers hold skills and instruction text. An instruction text is a row of the layer.
A layer's skills are directories: the data directory's `skills/` for the system, and
`users/<account id>/skills/` for an account. The library discovers the system's skills and
then the account's (`HostSkills::kept_except`), omitting the server's staging directory but
otherwise reading each layer as the command line reads `~/.agents/skills`. A skill is whatever
discovery admits, however it was put there. A skill asked for by name is read alone, as the
entry its directory lists by that name. What discovery skipped is a `SkillWarning`: the path
relative to the directory it was given, the entry of that directory it skipped, and why,
as one `skyhook_display::config::skill::Skip`, decided where discovery meets the fault, which
is all a caller who may change the layer is told; the log has its whole diagnostic. A skipped
directory is addressed by its listed name (`skills::Directory`) and read only on a leave to
change its layer (`Layers::readable`). A file's revision is which file it is and when it last
changed (the library's `Stamp`, of the metadata the listing reads). A file save, rename or
removal checks any explicit `If-Match` or `If-None-Match` in the turn that makes the change.
A conditional rename or removal cannot affect a directory that replaced the file.
A path within a skill is resolved by the worker's `Resolve` on a `Local` rooted at the
skill's directory, and refused if resolving it left that directory. A skill's files are walked
with the listing the file tools read directories by (`target::files::list`), and a link among
them is resolved the same way.
An upload streams outside any turn into `.skyhook+staging/` in the layer's `skills/` or its
nearest existing ancestor (`StagedWriter::create_in`). This keeps staging on the layer's
volume but outside every skill: discovery, listings and session copies see only committed
files. No staging directory is required for startup or reads. Startup tries to discard
unfinished uploads. The turn at the system store checks the caller's leave and renames the
file into place, preserving the old file's execute bits. A create-only save uses a
non-replacing commit. Directories the upload made inside the skill are removed again when
the file does not land. A deletion is the worker's removal, made in the turn that checks
the leave.

An account's [saved workspaces](../guide/server.md#saved-workspaces) are independent of the
session index. The `workspace` table keys an optional title by account, peer and resolved
path. Deleting the peer or account removes its rows. An exact path already saved or rooted
in the account's sessions can be named without contacting the peer. No other client path
is accepted. For a new machine path, `sessions::workspaces` opens the same `Sought::Root`
stream as a sessionless read, without selecting a product. `display::local::resolve_workspace`
uses only the handshake's `authorization_root`, the same path a session records. The server
rechecks both sign-in and machine access in the write that saves that path. Omitting the
title preserves the title at that key, including one set while the machine was answering.

Only a sign-in can subscribe to saved workspaces or change them, never a machine or client
key. The management API and display calls use the same reads and changes. The subscription
starts with these rows in peer and path order and follows the account's changes from the
same snapshot. Each save pushes the resolved row, a forget its key, and deleting a peer
its id to each account losing rows to the cascade, even after withdrawal. Losing access to
a host alone changes no saved rows. A subscriber that falls behind takes a fresh snapshot.

A hosted session is launched as the command line launches one, from what the server supplies
in place of a user's home. The account's effective configuration is its layer's rows over the
system's, decoded (`config::Shared`); each provider and target carries the layer that wrote it,
which the merge marks on every value it places (`config::layer::Merged::overlay`) and decoding
reads from the entry's position: an account's entry replaces the system's of its name whole,
so each entry has exactly one. Each provider entry's home is
the login store of its layer (`provider_login`, keyed by the entry's row and gone with it, its
body the dialect's own bytes), so a login belongs to the layer that defines its provider. The
named product decodes and checks its settings once (`Hosted::admit`) and applies them to
the account's configuration with its default launch choices. The place then decides what
the product left. The scratch place's rules are the
host's, in one module (`sessions::scratch`), and hold for whatever product is rooted there:
every target is dropped, and every MCP server but the central ones; the root
is `Root::Scratch`; and the approvals
are `Approvals::Policy` with the confinement alone, which no viewer switches: it allows unasked
what it admits and refuses any path, as the root resolved it, outside the session's scratch directory (derived from the sessions directory and
the calling agent's session), but for reads of the skill directories the session is offered,
and any resource on a named target or route; a viewer's own file operations are held to the
same paths, by the same rule. For a terminal opening a session in the own place nothing is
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
end, own for a tethered command line's own product alone, and machines for an attached one's
own product alone, its own machine the only one it reaches (`Viewing::kind`, which a resume
consults too, and `Viewing::reaches`, which `Server::configured` reads for every launch and
draft), as it connects and without reading any configuration. A draft's catalog is
computed when it is asked (`Front::startup`), from the account's configuration as it is
then: nothing that hosts a session, no instruction text and no skill directory; one the
configuration does not launch is refused as opening it would be. A draft on a machine names
its workspace once known, and a draft, a launch and a resume, on a machine or a terminal, read
that workspace's file once each. A new session can keep the stream its opening used for
that read. The stream stays registered throughout; a close releases it without waiting for
the product to finish configuring the launch. When the session first needs its root the
server admits it again in a store turn (`RootConnector::initial`). The session can use
that stream only with the same control connection and if the workspace still resolves to
the same directory. Otherwise it connects as usual. A resume lets go of the stream after
the read: someone may only want the history. The library (`config::workspace::laid`)
judges the file's `targets`, `mcp` and modes on either root. `Configs::effective` lays
the modes over
the account's layer by the rule every file is laid by (`config::document::moded`, refusing
besides a default mode naming none). A file error refuses the draft, launch, resume or
configuration dump with its diagnostics; the host never retries without the layer.
The library's admission then runs unchanged; the launch hands
the session the file's targets and servers (`HarnessConfig::workspace`), which its seal lays
over its root's own file's as one more layer, reading nothing of the workspace again. A resume
whose root cannot be reached for the file keeps the mode its root runs in, as its journal
records it (`Startup::reopen`). Every server
launch sets `Backends::Of` the account's own providers, so its catalogs carry the API root
and codec of those alone.

Each change of a session's list row is pushed to its account's subscriptions to the list
(`notices::Notices`), in the order the changes commit: a turn of the system store that
changes rows tracks the before and after rows only for accounts some subscription follows.
For a session report the committed summary and how the session is held replace those fields
of the previous row. Peer changes can affect many rows (`index::Watching`). The first prompt
is needed only when it is itself being reported or a search follows the account. The turn
pushes its changes once it has committed, before the next turn begins (`Database::write_told`).
Rows change as a session is created or deleted, as what the list row of one open shows
beside its counters changes
(its title, its mode, its root's turn and since when it works, how many approvals and
questions it asks that nobody has answered, which change as each is asked and answered or
withdrawn, or, for a session its product presents as a chat, the start of its root's
newest answer), whether anyone views it or not, as it opens and closes, which its row says
it is held, as its first prompt is told, and as the machine it is rooted on is
renamed, granted to its account or withdrawn from it, which names the machine in its row
or no longer does, or as the machine or command line it was rooted on is deleted, after
which its row says its root was deleted. A subscription's first page is read in a snapshot
pinned between two commits, where it subscribes (`Front::subscribe_list`,
`Database::read_pinned`), so it holds every change pushed before it and none pushed after:
only the pinning waits on the writer, one pinning at a time keeping a read connection so
that other reads never wait on the writer, and the page is read beside it. The hosts an account
lists, the machines it may use and its own clients, or for an admin every peer, are pushed
the same way (`wire::Subscription::Hosts`): a turn that changes a peer (its enrolment, a
refusal for its version, an edit, a revocation, a deletion, a grant or a withdrawal, or its
account's deletion) reads, for the accounts some subscription follows, each row of it as
each account that lists it (its owner, the accounts a machine is granted to, and every
admin) sees it as the turn begins and as it ends, and once it has committed pushes each
account its row where that differs, or that the row left (`link::Watched`). A row of a peer
online also shows the totals its newest control connection last told of its host
(`skyhook_base::host::HostTotals`), which the peer's connector reads every five seconds
(`skyhook_link`'s `Sampler`, the storage off the async workers and never twice at once) and
tells only where a figure has moved by a hundredth of its whole from what it told
(`HostTotals::changed_from`), and nothing while its connection takes nothing. The server
keeps only the latest, and shows it on the row only of the connection that shows the peer
online (`Online::totals`): a machine's one, a client's
newest whose terminal is listed. As it changes, at most once each of those five seconds
however often the peer tells it (`skyhook_link::Reports`), the server pushes the peer's rows
as they are, holding the writer between two commits, while any subscription follows any
account's hosts (`Links::retotalled`). What the server holds online of a peer, when its
connection began and what each terminal serves, changes only holding the store's writer:
in such a turn as a control connection is held, and otherwise as it is let go or a display
connection of a terminal begins or ends, which write nothing, between two commits with no
transaction (`Links::changing`, `Database::between`). A connection is let go of only as the
one handle that holds it goes (`online::Holding`), which its holder lets go in such a turn
once the connection has ended, whatever ended it, a close's parting among them, or as a
machine's newer connection replaces it in the turn that holds that one. A change of what is
held online is made whatever the store does; where its rows cannot be read, every
subscription to the hosts reads them afresh. The first answer is every row, read where it
subscribes as a list's first page is, each peer's online state read with its row
(`Front::subscribe_hosts`): a change of it after the pinning is pushed, so what the
subscriber holds ends as the peer stands; a role that changes has the account's
subscriptions read the hosts afresh once it has committed (`Accounts::set_role`), each
host's later changes pushed to it by that role meanwhile.

The configuration of a document an account reads is pushed the same way
(`wire::Subscription::Configuration`), each entry made from its own row and what that row
depends on (`config::effective`): its layer, the built-in one, the system's or the account's
own, whether it takes the place of one beneath, and for the account's own rows whether a
secret may name a source there and why sessions cannot use the row, by the rule the layer's
listing reads (`config::effective::Judged`, which reads a target's or a machine's rows
alone). A signed-in admin's connection reads the system's rows as written, beside each row of
its own the system's it takes the place of (`EffectiveEntry::replaced`, what is left out of it
as the composition with the system's row in the place of the admin's leaves it out), and each
central server of the system's with whom it is granted to (`Written::granted`, one keyed read
of its grants), so a grant is pushed as a change of its server's entry, and each other
account's own rows as that account writes them, each secret as set, with nothing made of
them (`Origin::Account`, one read of every account's layer of the document,
`Rows::others`), which it changes none of; any other reads
each system entry as `Config::shared` projects it from its own row decoded alone, by its
name alone where that row does not decode by itself, a target as `targets` shows it on
inspection, reads a delegation as the models and delegations of the account's providers and
delegations laid over the system's offer it, with what that leaves out, and reads no system
machine's rows nor any central server not granted to the account (`config::Reader`,
`Rows::withheld`). One state of the system's layer, each row parsed and decoded once as it is
first asked, serves every reader of it, its targets judged once for every account's routes;
a turn editing configuration in another layer reuses the account's rows for both reads.
Both ends derive the same order for entries (`EffectiveEntry::place`: the
built-in ones, the system's, the account's, then each other account's by its name, each by
its row), so a push carries each entry alone, keyed by its row and whose it is
(`EffectiveEntry::slot`), and a subscriber's `Configuration::apply` puts it in its place, as
`Configuration::shown` puts each system entry an admin's own replaces in its own. A subscription's first
answer is every entry in a snapshot pinned between two commits, with each layer's
instruction text for the shared document, to a signed-in admin each other account's too, in
one read of every account's but its own (`Configs::follow`). A turn that changes a layer
(`Configs::change`), once the change is admitted, reads for each account and reader some
subscription of the document follows, the layer's account alone or, for the system's, every
account, the entries of the rows the change may alter as it begins and as it ends: those it
writes, and of a provider every delegation and the default delegation, of a delegation the
default delegation, of a target every target (`config::effective::Altered`), and, of an
account's layer, for every admin's reader of another account, those rows as the account
writes them, from one read of its layer as the turn begins and one as it ends
(`config::effective::Theirs`); once it has committed it pushes each the entries that differ
or left (`Notices::push_configuration`). An account's deletion has every admin's reader read
the configuration afresh (`Notices::reread_admins`). A
turn that changes a machine (`link::Watched`) reads so the rows bound to a machine or routed
through one, of every target and every machine's rows, for the readers of the machine's
owner or, for a system machine, of every account, and tells those accounts' draft
subscriptions (`Notices::push_hosts`). A grant or withdrawal concerns only the grantee's
configuration and drafts; admins also see the change in the machine's grants and in the
account's rows. Renames and revocations likewise update those rows for admin readers.
A turn that only holds a machine's connection reads
them only where the machine was out of date (`Links::hold`), and each reads them only once
it is admitted, a revoke once its scope is checked. A change of a layer's instruction text
pushes that text to the subscriptions of the shared document that read the layer, and an
account's to every admin's reader of another account as that account's
(`Layers::change_instructions`, `Notices::push_shared`, `Notices::push_admins`). The shared document's first answer
also holds, read after the pin, the login of each provider entry read that signs in
(`Logins::read`) and each layer's skill directories read, and, of a signed-in admin's
subscription that asks for them (`TheirSkills`), each other account's skills, of that
account's, read after one read of the other accounts (`Layers::held_skills`). Neither
changes in turns the pin orders: a sign-in's start, code and end, a cancel and a sign-out
each tell the entry once made (`Logins::tell`), as `Configs::change` does each provider entry
that signs in before or after it, and a skill's change tells the directory or the file it made, of an
account's layer to every subscription of another account that asked for them too, where it
is a skill, read for them only while one follows (`Layers::tell`,
`Notices::push_their_skills`), a change made by hand being read by the next subscription alone. Each tell
reads what it tells as it is then, from the entry's row decoded alone and the login's row, read
with no login's turn taken (`LoginStore::peek`), or the one directory, its blocking file reads
off the runtime's threads, a file gone since it was listed left out and a directory whose files
cannot be listed read with none, a skill still where discovery admits it and else skipped,
unreadable, and pushes it, in the turn of a provider's name or of the skill directories
the change made, which a skill's change is made in too (`Server::change_skill`, `turns::Turns`).
The server finishes each admitted skill edit and pushes the committed change even if the
request ends. Shutdown waits for both, not for uploads still staging. Both paths of a file
rename come from one listing. A subscriber's last push of each is what it is now. Changes of
other names and directories run beside it, none waiting on a refresh that holds a login's turn
across the network. A system provider's login reads to an account as whether a login is kept
(`logins::Standing`). A product reads to
an account what its settings declare of each system entry, as a view of a type of the
product's own carried with that type's description (`product::Settings::shared`,
`ProductShared::of`). A product that makes a delegation of its settings serves each reader of
them the one it makes for the reader's sessions, of the shared configuration and its settings
as the reader's layers over the system's make them (`Settings::delegation`); a turn that
changes its settings, or a provider or the default model of the shared configuration, reads it
for each reader following the settings as it begins and as it ends, and pushes it where it
differs (`config::Delegations`). A role that changes has the
account's subscriptions read it afresh as its turn commits, before any other turn. A
subscription to a draft's catalog (`wire::Subscription::Draft`) holds the encoding of the
catalog it last pushed: told by kind alone that the shared configuration or its draft's
product's settings changed for its account or the system, that a provider of its account's or
the system's was signed in or out, or that a machine changed for its account
(`Notices::redraft`), it asks the draft once for all changes already queued. Changes
told during a read trigger another read afterward. It pushes the answer, a catalog or the
refusal an opening would get, only where it is another (`local::DraftSubscription`). The
terminal follows its drafts' catalog by this subscription. A draft's catalog names the providers
that sign in and keep no login, where its host follows its providers' sign-ins, a fact the
store that keeps each provider's login states (`LoginStore::followed`): the server's does, so
its drafts follow each sign-in, and a configuration file's does not (`Config::signed_out`,
beside `Offered`). A picker lists no model of one, nor a delegation that runs on one
(`Catalog::lists`); the catalog still offers every configured model. A signed-out provider
can still be selected explicitly or by configuration and fails at its first request. What
agents are offered is not narrowed. Without a listed remembered choice a form preselects
the launch's choice if listed, then the listed default model, then the first listed choice, or
nothing if none is listed (`DraftCatalog::preselected`).

What a row shows beside its counters is one value the
session's core holds (`session::core::Listed`): the row reads it, and the core compares it
at its one change point, where it hands on the session's summary with its counters as
they then stand. An open session's keeper alone tells its host what it shows
(`Host::listed`: the summary, and whether it is held here), in order: as it opens, as
that value changes, and last as it closes, as its journal then leaves it or, where that
cannot be read, as its last summary shows closed (`SessionSummary::closed`: asking
nothing, a working turn interrupted). A quiet row's last activity is sent only with such
a change. The host makes the row from what it keeps of the session then, its site among
it, as a listing does (`Kept::row`). The start of an answer is its first line a reader
sees anything of, its control characters spaces, cut at 160 characters
(`skyhook_display::session::ReplyLine`), and the journal's read of it agrees with the
core's. The keeper also tells its host the first text the root was sent
(`Host::prompted`: each control character and line break a space, `FirstPrompt`), as
the session opens with
one and as it is first sent one, the last time once its loop ends; no row carries it.
The server writes each row and opening it is told to its index (`Server::listed`,
`Server::prompted`), never waiting on the store on the keeper's loop: what is told waits
in memory, the newest row and opening of each session replacing older ones, until the
write that takes it; one task at a time writes all that waits in one turn of the system
store, so a session's last row told is its last written, and its close row, told last,
is its row closed. Each session's part of a write is its own (a savepoint): a
session whose part fails is logged and put back, under what it told since, and so is all
of a write that fails as a whole; the writer then stops, rather than ask a failing store
again at once, and what waits is written with the next telling of any session. Until
then the index is behind for those sessions, as it is for what a crash loses between a
telling and its write.

A new session's row is provisional, shown free, until its first report. At startup
`Server::settle_rows` reads the journal for each provisional row and each left open, to
refresh the summary and first prompt. Where the product is unavailable or the journal cannot
be read, the last summary shows closed but the row stays provisional for another start.
A row already recorded closed can lack a newer title, mode, reply or last activity until the
session next opens and reports both summary and first prompt again.

A subscription is pushed only the rows its connection's listing holds (`Scope::presents`,
the rule a page reads in SQL), and an account is pushed nothing of another's. A list that
misses changes because it fell behind reads its first page again.

Live activity (`wire::Subscription::Activity`) follows the same row changes between commits,
without a page or a history read. It pushes changes of turn state and outstanding request
counts across the whole listing. Each includes the previous state and counts, so the web
client can choose a desktop notification even for a session outside its recent lists. The
browser applies its own switches to each transition before choosing one notification.
Connecting again or falling behind starts activity afresh, with nothing replayed.

A display connection holds at most one notice of each kind it has not been sent
(`display::serve`), so one that stops reading costs no more.

Each change of an account's record is pushed to the subscriptions that hold it
(`notices::Notices`), in the order the changes commit: a turn that creates an account,
changes its role, gives it a password where it had none, signs it in by OIDC with another
nickname or role, or deletes it pushes the record as the turn leaves it, or its removal, once
it has committed (`Accounts`'s writes, `Server::delete_account`); a turn that leaves a record
as it was pushes nothing of it. A change goes to two channels: the account's own, which the
subscriptions that hold it alone follow, and every account's, which the subscriptions that
hold every account follow; it is made, and the record before it read, only where one of
them has a subscriber. A subscription holds every account where an admin's connection
subscribes, a terminal's among them, and its own account alone otherwise
(`account::pushed`), read from its own account in a snapshot pinned between two commits, and
follows the channel that holds those: one whose own role changes which it holds, or that
falls behind, reads them afresh in such a snapshot and is pushed them as lagged. A record
(`skyhook_display::accounts::AccountRecord`, made by `Account::record`) is what the account
API answers too.

A display connection is hushed as what admitted it ends: in the turn that ends its sign-in, by
a sign-out or otherwise (`Online::signed_out`), or once its account's deletion has committed,
before anything of it is pushed and before any other turn begins (`Online::hush`), though the
deletion cuts it only once the account's sessions have closed. From then on `display::serve` pushes nothing
more on any of its subscriptions (`Served`'s `pushing`, checked as each push is posted), each
of which is sent its end, so a change that turn or a later one makes reaches none of them,
whatever it is of.

The server signs a provider entry in itself (`logins::Logins`, one per server, beside the
configuration and the sessions): the entry's login is the library's `Login` over that layer's
store, and its flow runs in a task among the server's own, keyed by the entry (the account's
own layer's, or the system's), which the server's stop ends, keeping nothing, and awaits.
`config::Configs` reads the named row alone (`logins::Defined`: its layer, the configuration
that row makes and the exact text the sign-in is bound to); the HTTP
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
signed-in front end's connection, where no loopback listens. A standalone command line
runs both halves in one process. The server accepts a return from a command line that may
sign in the same entry. A sign-in begun again for an entry replaces the one under
way, dropping its task; one that ends leaves its failure, or nothing once its login is kept.
After committing a change or deletion of a provider entry, `config::Configs` forgets its
sign-in before the next turn begins. The turn that keeps a login checks,
holding the sign-ins, that its sign-in is still the entry's current one, and keeps it only
where the entry's text is still the one the sign-in was bound to, so an entry changed between
the sign-in's read of it and its start gets no login from it. A wait for a sign-in to settle
(`Account::Login` with `Settle::Settled`, which names the sign-in) follows that sign-in's own state, never a
replacement's, and answers `Attempt::Replaced` when another took its place.
The store a sign-in keeps its login through carries who asked (`account::Asker`, a sign-in's
leave or an enrolled peer, whose `Asker::stands` says whether it still may ask and as
which account), and the turn that writes the login checks in the system store
that the asker still stands, an admin for the system's layer, as every write an API caller asks
for does; a session's refresh writes as the server. Signing an entry out forgets its login
under the login's turn, so a refresh in flight cannot write it back, in a write that checks the
caller's leave and forgets the entry's sign-in. A check is the library's `Login::check`, the
one a standalone `auth status --check` runs, its outcome the typed `skyhook_display::Checked`.
The configuration API and display's account chores (`skyhook_display::Account`) both reach
`Logins`, including for signing out. The API and a signed-in display name the layer. For every
provider operation `Front::signs_in` checks the display's current authority. Tethered and
attached command lines ask as the peer's owner (`Viewing::asker`): the user layer selects the
account's entry if present and the system's otherwise. Only an admin may manage a system
entry's login.

A connection takes its account's entry in the server (its open sessions, and the token the
account's deletion cancels) in a turn at the system store that finds its sign-in standing, or
its client enrolled, and makes the account's sessions directory in that turn; the turn
deleting the account is either after it, and ends the connection, or before it, and the
connection is refused. A new session the store refuses to index as it opens is shut down and
removed, journal and files.

For the machine place nothing is narrowed: the session's tools run on the machine, with the
approvals the product left (`Approvals::Mode`), and its targets and MCP servers but the central
ones start there. Its root is `Root::Remote` with the server's connector
(`Links::launch_root`), bound to the machine by id. Opening or resuming one checks the
machine against `Links::usable`, the one answer to which machines an account may use.
Anything else is refused as a machine that does not exist, and a new session on one that
is revoked, out of date or offline is refused at once. The workspace is the machine's
to resolve: its daemon serves the stream in it, one written from `~` or a
relative one in its user's home directory, and the session's root reports it as its authorization root, which the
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
own before the system's, its source the owner's layer. The root machine's id comes beside
those definitions even if another machine has its name. The root itself is never listed twice.

The library lays the configured targets over those names, and the session's own over those.
When a session takes a target, the journal keeps its `origin` as written and, if it names a
machine, that machine's id (`target_revision`). A configured entry from the same source with
an unchanged origin keeps that binding on reopen. A `target_add` resolves its origin anew.
A machine origin starts at the root if their ids agree, otherwise at the target of that id,
under its current name. A machine no longer available as a target cannot be replaced by
reusing its name, nor can removing a target turn an existing origin into the root. The route
and any output kept on it follow the revisions of the targets actually reached.
`connect` is asked with the machine's id, the target's workspace and its name,
`Sought::Target` to `Links::reach`, which fails it at once while the machine is offline. That a
system target leaves the session when its route passes through a target from anywhere else, an
account's own machine among them (the other target would be handed the system target's leg,
or carry its connection), is the library's, derived once from who defines each target the
definitions name on the route, whether or not the route holds (`target::registry::unusable`):
at start; from the moment a `target_add` makes it so,
where the registry judges a candidate against the same derivation it then applies, and leaves
such targets out of its usable routes; and in the server's check of an account's layer
over the system's, which judges only what that derivation keeps, so no layer is refused for a
target of another's. A configured password that one machine alone may read, as one of an
account's target bound to its own machine, is handed only to a connection that machine starts
(`target::ConfiguredPasswords::credential`), and `configure` leaves out a target whose origin,
among the machines and targets it reads, would not be handed it
(`target::ConfiguredTargets::readable`), whatever the name meant when the server bound it. A record that adds targets (`SessionStarted`, `TargetsUpserted`) names only
the revisions it pins. The journal writes their definitions in the same order, and the registry
adopts the whole transaction's definitions together. No viewer is sent a definition or a credential.
On reopen the registry takes the current
configuration with those origin bindings. It keeps no configured target the configuration
no longer gives it. Each configured target it holds
otherwise is journaled at its next revision as the session activates, or at once if it runs
already, so every route a run records names a journaled revision. A credential's form is checked where its target is defined; whether a
file path is one the reading machine takes is that machine's to judge, inside every read and
nowhere else (`Credential::resolve` admits by the reader's own rules first).
A target whose route fails is left out with everything routed through it. The registry keeps a
reason for an unavailable dependency separately from the usable definitions. Session warnings
name the affected targets when the configuration is read and update after a committed
replacement. A lookup reports the reason without putting aliases into saved tool diagnostics.
Neither the warnings nor the lookup expose credentials or their sources.
One rule decides route validity, `target::judged`, over the
configured targets laid over the machines: a session's `configure` leaves out what it judges
unusable, a server's write of a target entry is refused for what it judges of that entry's own
route (`config::document::Writing`, the writer's machines as their definitions), and reading a
layer marks each entry it judges unusable with a `fault` naming the next link at fault
(`config::document::Faults`). A server's layers take any route when changed
(`Config::refusals` with `Routes::Sessions`, as sealing does) but the first-start seed must define every
route itself (`Routes::Complete`). It cannot set machine rows: enrolment by token precedes
machine configuration.

The server lists `SKYHOOK_SHIMS_DIR` and `SKYHOOK_DAEMONS_DIR` once, at start (`binaries`).
It follows links to files named as their platform spells itself (`<os>-<arch>`, no alias of
an architecture). A daemon may instead carry a `.gz` suffix. Hidden entries are passed over
and anything else is logged as a warning. Each shim in the `EmbeddedShimCatalog` a session's
`Hosting` carries is read when a connection first needs it. `GET /api/v1/server` lists the
daemon platforms. The server holds each daemon as staged and hashes its executable once, so
even a later replacement cannot change the bytes served under that tag. A gzip file is
unpacked on demand for callers that do not take gzip.

The [stable daemon download API](../guide/server.md#downloading-the-daemon) authenticates
before checking `If-None-Match`. In addition to a sign-in or enrolment token, it accepts a
machine's Ed25519 proof over a timestamp and download path (`skyhook_link::download`).
The server checks the machine's current enrolment without the link handshake or a version
check. One GET thus suffices even across a change of protocol.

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
the session is open or not. A signed-in front end lists its account's sessions across
products and joins an open one on its existing root. It can reopen a closed terminal session
to read, without choosing a terminal or changing which client and directory may resume it.
A session whose machine or client was deleted keeps only its kind of place
(`session_root_deleted`) and reopens only for such a reader. In both cases `Root::Gone`
refuses activation before anything is journaled. The opening's `ViewerFacts::read_only`
tells every viewer why, independently of whether a client is online. Once the last viewer
leaves, a new opening settles its own root as usual.

The online set keeps the root of each session served by a machine or terminal:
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
The server answers `List` from the index alone (`index::page`), opening no journal: with
a first page of a list that asks to be counted (`ListQuery::counting`), counts of the
sessions its search finds, grouped by state, by machine, by client and in the scratch
place; a list not counted is read and pushed no counts; then the page's rows, from after the cursor's row in its
order, one more than the page holds telling whether another follows. A workspace scope
(`Filter::workspace`) narrows both counts and rows, including pushes, to the exact directory
on one machine or client by id, or to sessions without a host (`WorkspaceScope::Other`,
including deleted roots). Chat visibility still applies within that scope. A host filter
(`OnHost`), even one naming a machine's directory, narrows only rows. Both read a host's
sessions from its own index (`session_machine_account` by account and machine,
`session_client_root` by client, each then by directory). For a bounded host page the index
sorts the keys first and reads the details of only the page and its lookahead. A list filtered
to a session reads that row by its id.
Every listing and lookup of the index, a page and `kept` alike, a resume's lookup
(`index::find`, by `Scope::looked_up`, which a terminal's narrowing leaves to
`Front::resumed` so it can say where a session is rooted) too, reads by one rule
(`index::Scope`): the account's sessions, not being deleted, of the products the server
hosts, and for a connection narrowed (`index::Narrowed`), for a terminal its client's in its
directory, of its product, and for an attached command line its product's on its machine,
read from the account's index of its sessions on machines, each named in the SQL.
Each order has an index within an account, and each again within a
state (`session_by_*`): a row's state group is kept as the rank `StateGroup::of` gives it,
why a stopped root's turn stopped beside it (`session_stopped`),
a title sorts by all its bytes after folding ASCII case, even past a NUL, a place by columns of
what `PlaceOrder::of` reads of the row's `Site`, every letter in lower case and accents kept
(`index::placed`, which writes them in the turn that keeps a session and in each that
renames a machine, grants or withdraws it, or deletes a machine or a client, as each changes
what the rows rooted there say), and rows
alike sort by last activity, then id, so a page starts with a range of its index. Which sessions are
chats is read from the hosted products' profiles as each list is read: the scope binds the
products the list admits (`Chats::admits`, which the SQL follows), so no stored copy can
disagree with a profile. A list that hides chats reads its order's index past them without
searching their text. Without a search, a whole account's state counts are read from the
state index, which holds each row's product, and the host counts from the account's sessions
on machines and its clients' sessions, unless every match is in the scratch place. A search
matches in any ASCII case (`instr` on the title and on the first prompt). A search, a
workspace scope or a narrowed connection groups the matches once for all counts. A deleted
root counts towards its state but not towards any host or the scratch place.
A row is held here while its session is open in the account's `OpenSessions`, and free
otherwise.
`Account::Configuration` answers, of a product the connection opens (`Viewing::kind`) and no
other, with the product configured for the account (`Server::configure`),
written by `config::Hidden::shown`: both layers' rows of the shared document, each the
account's with its value, each entry of the system's as `Config::shared` projects it and
anything else of the system's by its name alone, and every secret written as a value read as
set, by the description a row is read through, with the modes and targets of the workspace an
attached command line names or a terminal serves laid over it as a session there gets them,
and a warning if its machine could not be reached. It holds no entry of a product's settings.

The display endpoint authenticates before anything is served: a bearer or a cookie, with the
same origin rule as a change by cookie. The account it serves is the one thing the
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
reason, and an account's deletion ends it as it does a signed-in one. An attached command
line's is kept as a stream of its machine alike: the machine's revocation or its daemon's
orderly stop cuts it once the sessions rooted there have ended. It is held as a terminal of the
machine (`Online::displaying`), shown on the machine's row while it lasts. Its asker is the
machine, which stands for the account that owns it (`Asker::Peer`, `Account::of_peer`); a
system machine stands for none, and its key is not admitted at the endpoint
(`link::peer::Kept::of`).

A signed-in, tethered or attached front end follows the account's last selection for a
product and place it is offered (`PreferencesFor`). Even a connection limited to one
product or machine follows account-wide recent choices. Both subscriptions start at a
pinned snapshot and follow the same committed submissions. The selection subscription
receives only matching selections; the account-wide one receives only models and
delegations, not their products, places or modes. A terminal reads its sidebar setting
separately (`Sidebar`, `SetSidebar`). A selection is bound to the product and resolved
place of the open session, including when another front end joins it. The server writes
accepted selections in order alongside pending list changes. The display connection
needs no authority to write selections outside the commands on its viewers.

An attached command line reads of its account what its sessions launch with, the
configuration of its product, composed for its machine (`Viewing::rooted_on`), and the skills
(`Account::Configuration`, `Account::Skills`). It manages provider logins as the machine's
owner but cannot subscribe to accounts, configuration or hosts (`Viewing::subscriber`).
The adapter between the WebSocket and `display::serve` is the
link's `messages`, as on a tethered command line's display connection: binary messages each
a frame, pieces within a link's message sent, a ping every 15 seconds, and 40 seconds of
silence, or of a client taking nothing sent, taken for a lost connection; the signed-in
endpoint reads frames up to 1 MiB. A new session is
written to the index (`session`: id, account, product, place kind from its seeded dictionary,
and its list row as a session that has told nothing yet;
`session_machine`: the machine by id and the workspace, for a session on a machine, its foreign
keys holding it to a machine session and to a machine) in a turn that checks the leave,
after the library creates it, and a session another account has
is refused as unknown, by the index read under the asking account. A revoked machine or client
is deleted in one turn that first moves the sessions rooted on it from `session_machine` or
`session_client` to `session_root_deleted` (`sessions::uproot`); the root tables' foreign keys
to `peer` have no cascade, so a peer with sessions still rooted on it cannot be deleted
otherwise. Once that turn commits, each such session open is ended
(`OpenSessions::end`, `Closure::MachineDeleted` or `Closure::ClientDeleted`); an open the store
admitted before the commit holds its session by then and is ended with it. Such a session's
index entry says so (`index::Kept::Deleted`), it reopens only to be read, and an open one's root connection finds no peer of its id, which no peer is ever
given twice, and fails as `Unreachable::Deleted`.

Deleting an account (`Server::delete_account`) removes its row and records its number in
`account_deleting` in the same transaction. Once its sessions have stopped, the server removes
its whole directory, then clears the mark. Startup retries marked removals, even if the
previous server stopped between removing a directory and clearing its mark.

Deleting a session (`Server::delete_session`) is durable. A turn that checks the leave marks its index
row (`session_deleting`), and from then on `index::find`, `index::list` and `index::page`
pass over it, so nothing lists or reopens it. The rest runs in a task of the server's, whatever becomes of the
request: the session is ended through `OpenSessions::delete`, which stops an opening of
it and closes an open instance, telling its viewers, and leaves it deleted for that owner; then
its directory and the account's spill for it are removed, and its row last, only once both
are gone, so the mark outlasts files that could not be removed. A repeated delete of a marked
session runs the rest again, as does a server that stopped first, which finds the marked rows
as it starts (`Server::finish_deletions`).

The turn that removes the row also returns the machine it was rooted on, if any. Only
after that commits, the server tries to discard that session's script snapshots on the
daemon (`display::local::forget_snapshots`), independently of the deletion's result. A
sessionless connection checks the account's current access to that machine, never waits for
it to come online and needs no session workspace. Only this host request can send the
root-only `ForgetSnapshots` on such a connection. Before removing snapshots, the daemon
waits for that session's scripts and their blocking writes to finish. The server's
sessionless timeout covers this wait. There is no retry on reconnect or restart.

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
model selections, and builds the model catalog. Sealing computes once what delegations the
configuration offers (`Config::offered_delegations`), leaving out what names an unconfigured
model; every host's launches, catalogs and harnesses read that answer of the sealed generation
(`RuntimeConfig::select`, `default_choice`, `delegations`, `left_out`), so none computes it again. It does not interpret provider entries. An entry's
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
`service_tier`, a body field on every codec, `explicit_caching`, the Responses selections
(`reasoning_summary`, `access_programs`) and `image_limits`, which replace the per-image limits
each dialect declares in its profile. A setting only some codecs carry is a `CodecSetting`, named
by its `settings!` field, which declares the codecs that carry its values and its null
(`CodecSetting::carriers`); a dialect declares
the codecs it speaks and any setting its service does not take (`DialectConfig::CODECS`,
`WITHHELD`: Codex withholds `explicit_caching`). Admission reads both: a model's codec is its own
or its entry's, else its dialect's only one; it inherits only the defaults its codec carries; and
its own choice its codec cannot carry, or an entry's that no codec of the dialect carries, is
refused. Each dialect's Responses preset declares its summary default.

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

Admission checks every provider, but each harness initializes a provider only when opening
its first conversation on it. A failure to read an environment credential or obtain a login
store fails that provider's contexts, not the catalog or other providers. Each model runs as
its own `HttpProvider` at its codec's endpoint under the shared API root; the models of one
provider build share its HTTP client, credential sources, command generations, and OAuth state.
The transport delivers SSE events in wire order, independent of HTTP chunk
boundaries. A later malformed frame cannot erase an earlier event, and a terminal event ends
the read without waiting for HTTP EOF. In Chat Completions, only deltas carry fragments;
a late ID can identify an unindexed call's repeated header, but does not change how indexed
name fragments join. A whole message can finish a partial call or add a new one. Its calls
match by ID first. A position (the explicit index, otherwise the list position) can identify
an anonymous call or finish a partial ID, but distinct complete IDs name separate calls.
A whole message does not authorize calls it omits.

Chat Completions dialects that replay thinking blocks or reasoning details show plain
reasoning until the first readable native text. A repeat of the plain stream or just its
latest item continues that item in place, even after answer text or a tool call. The repeat
can span interleaved fragments of the same kind or arrive in a whole message. A summary
does not continue a text detail's repeat, or vice versa. Distinct text stays visible.
A whole message that repeats the native objects already streamed adds only the objects
that follow them.
The decoder keeps the native objects whole and in order for replay, without a second
plain-text replay. A continuation replays with the plain item unless that would move it
ahead of another native object. In that case its text still continues the plain item,
but its replay stays in a separate item at the object's original position.

In Responses, the function name and call ID can arrive before the arguments. Missing or
empty arguments leave earlier input in force. Malformed input must be replaced by a nonempty
object that agrees with any earlier complete input. An empty terminal output leaves completed
items in force. A nonempty output authorizes only the calls it names, even when it lists only
hosted tools. Omitted or empty text parts preserve earlier readable text. A new ID restating
the same text of the same kind takes the place of one omitted occurrence, earliest first.

Both codecs compare argument objects, not their JSON spelling. A contradiction on a complete
call fails the response before any of its tools run.

The terminal and batch command resolve explicit `--image` paths from the workspace, including
paths outside it. Only the terminal picker requires the resolved path to stay inside. Both
read bounded regular files locally; the picker accepts text too. Text files imported as
attachments, instructions and skill text are limited to 1 MiB each because they enter context
whole. A text attachment supplied directly must fit one 8 MiB request blob before queuing.

An encoded image must fit the same 8 MiB blob limit and decode successfully (`media::Image`).
Even a small file can expand to a large canvas, so decoding has a separate 512 MiB budget for
pixel data, including animation canvases.
The journal keeps a still PNG, JPEG or WebP as attached. For animated WebP and every GIF, even
a still one, it keeps only the first frame; for APNG it keeps the default image. This still is
turned upright and fitted to the blob limit at import. The original animation is not stored.

A request and its agent share a snapshot of the loaded originals (`LoadedBlobs`). Updating
that set never changes a request still held by a provider. An `HttpProvider` context fits each
image to its profile's limits once while referenced. It keeps the fitted image's format and
base64 text, or the reason none could be made. Codecs send that text with the fitted format,
or an omitted image as a text part giving the reason, so an
image that cannot be fitted never fails the request. Only a fault in Skyhook's own fitting work,
such as a panic, fails it, as `ProviderErrorKind::Internal`.

The runtime retains the provider context across turns, tool work, questions, retries, and
compaction. A child whose invocation has resolved, with nothing left for it to take, parks: its
loop and context are released, and the input that resumes it opens a fresh context under the same
identity from its history. A model change prepares its replacement before committing the selection
and preserves journal history. Reselecting the current model keeps the current context. A mode
change also replaces the prompt and tool surface and invalidates earlier bound reasoning. What
an agent is offered for its children is its own: the delegation its parent was offered, or for
the root the one its session selects, journaled with its start and with the root's switches
(`ModelChanged`), and held in its contract. The `agent` tool's `model` choices are a computed
input of that offer, each surface is keyed by it, and a call is admitted against the surface of
the offer its caller's contract holds. Switching the root's delegation replaces its tools but
keeps its prompt. A restarted child uses its own delegation as configured now, or none if
withdrawn.

Each reopened agent gets a fresh prompt and the tools the current registry offers under
its grants. The root prepares them on its first work, so model activation alone needs no
workspace read. A prior request's context is reused only if it matches the new one in full.
A removed root mode or delegation requires a replacement. A mode adding capabilities other
than `interactive` requires explicit selection, even under the same name. Reopening warns
without rewriting history. On the next work, a change to the mode or its effective grants
is journaled as one `ModeChanged` with the applied edition and grants.

Resume opens a fresh provider context under the same context identity, or none for a root whose
model the configuration no longer has: the session still activates for writes, and only running the root
fails with `UnknownModel` until a selection, or `activate_on`, which journals the switch in the
activation commit, moves it to a configured model. A child whose own model is gone restarts on the
root's committed model, journaled as it starts. Before restarting children, `continue` checks
the selection for the root turn or held batch it would resume, even for a parked turn with no
queued input. A redirect checks before releasing held links. Direct prompts follow earlier
held rows just like viewer enqueues, waiting for earlier edits. The available rows and the
prompt are checked and committed as one submission, counting images retained in history,
including tool results, as well as those the input brings. The last model and the last mode
named win independently. A continuation follows the rows it resumes and precedes
later input. For a root waiting on a child it applies only while a resumed row remains. A
refusal or interrupt before the batch commits leaves the rows withdrawable as submitted.

Prompt text is embedded Tera templates (`prompts`). An agent's prompt renders when its contract
is fixed, as it starts, resumes or changes mode, from its typed context (role, available depth,
capabilities, mode, where its session is rooted and the `context` lines: workspace, target, and
the operating system, shell and time zone the target's machine reports). The library composes the system prompt from
fragments, each present exactly when what it describes is: the targets and agents fragments
with those capabilities, and, after the role, the paragraph of the place the session is rooted
in, a workspace's on how workspaces scope paths or the host's scratch place's on the session's
own directory. Products supply a persona and modes, never the composition. Only a root granted
`Interactive` takes the root role. An unattended root works its assigned task to a result,
but only a child must finish all its owned work before completing. A child inherits its parent's
mode, including instructions, unless the caller names a hinted mode within its grants. Neither
path can exceed the caller's capabilities, the host ceiling or the depth left. A mode with a
host template (`Instructions::Template`) renders it for the agent entering it into an `Edition`,
the text the journal records; the system prompt then places the host's persona, rendered for the
agent, that text, the user's instructions its host supplied and the workspace's instruction
file around the library's parts, and the
journal keeps the prompt as rendered. A journal holds text, never a template name, so replay
needs no templates. Drift compares the mode as it renders now for the reopened root
with its recorded edition. A host's `Templates` register beside the library's; each template is
checked against its context, refusing a top-level name it does not define: a host's read the
agent's context, and only the system template reads the parts placed
around an agent's context. A script a template shows the model is a verbatim source, included as
written.

Each harness opens only sessions of its `skyhook_display::identity::HostName`, the application
creating sessions. The session exposes that origin through its stats and `SessionStarted`.
The name does not partition the shared session root.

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

`Projection::messages()` exposes journal order. Building a request with `Projection::context`
remembers each exchange's call order and the rendered runtime entries, not a second copy of
the conversation. Changing a request's replay selection does not change the projection. A
`ToolResult` shares its `result` as `ToolJson`, constructed from and dereferencing to
`serde_json::Value`; serialization still emits the value. Codecs needing JSON text use its
`json()` or a call's `arguments_json()`. When the projection owns the only reference and the
text can reproduce the value exactly, it can release the tree. A provider reading typed JSON
can recover it on demand.

The journal records each request's tail. Both a tail state and a committed state refer to the
replacement or compaction checkpoint that supplied their todos, or to none for an empty list.
The agent captures that reference with the items, so an edit before the request commits cannot
change what the state replays. The projection gives each committed response the rendered state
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
   The first commits with the request; a retry commits its own. The commit authorizes the
   invocation but does not transmit the request. An interrupt before the first commit leaves
   the request unrecorded and unsent. One after it can end the attempt before the provider
   sends anything.
   The stream carries display-only `Delta`s for blocks, cumulative `Usage` snapshots, and one
   terminal `End` holding the `Completion`: the complete items in position order and how the
   response ended (an answer, tool use, or a cut). Item positions must be unique in the response,
   and block positions within each item. Only a completion built for tool use carries tool calls,
   so nothing else can authorize execution. `LiveResponse` gives the runtime and
   observers the same provisional view of the deltas until the end arrives. The observation
   fold replaces the provisional blocks with the completion's readable blocks and returns the
   completion with the reasoning spans measured while streaming. Observers then see each
   response settle as committed or failed, keyed by the journal sequence it produced.
   An interrupted stream journals its last valid usage snapshot with the attempt's
   interruption, including when cancellation of a child's owning job ends its turn.
3. Only an accepted response becomes model-visible history. Its message, usage, and outcome
   commit together before tool dispatch. The response's calls are then planned concurrently and
   their jobs created in call order, before any is marked pending, all in one commit. After a
   crash either every job of the response exists or none does. A call that fails planning settles
   without a job and without affecting its siblings. Each result commits as its call finishes;
   request projection merges results back into the original call order. If a job finished before a
   crash but its result did not commit, activation answers the open call from that invocation's
   saved output and claims its pending delivery in the same transaction. The call stays linked
   to its job even if a sibling inspection already claimed the delivery. It uses the normal
   model view, including images; a successful job inspection already saved the view it read,
   so its result is neither wrapped again nor read from the inspected job's current state.
   Committed results stand. No call runs again to recover a result.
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
a session read lifecycles from those rows rather than deriving them again. A session's statistics
count requests in one pass, attributing their usage to the agent that made them and the model
their context named, even after a model change. `stats --list` reads a summary per session
without those breakdowns, locally and over `StatsList`: the prompt preview, times and totals.

The core admits every command by the session's `SessionPhase` (viewing, running, shutting down,
failed, closed) in one table in `session/core/phase.rs`, which also decides when what a command
journals is dated. A reopened session is only viewed until the first call that changes it
activates it (`agent/activation.rs`), and shutdown stops a session as a crash would
(`SessionHandle::shutdown`, `agent/handle.rs`); the host contract for both is under
[interruption, continuation, and shutdown](embedding.md#interruption-continuation-and-shutdown).

Interrupt, continue and new input read three facts the core keeps: the session's flow
(open or paused), each agent's turn (`Turn` in `agent/agents.rs`), and the state of each
child invocation. `stop_turns`, `redirect` and `interrupt_tree` in
`agent/interrupt.rs` decide each agent from them. An interrupt cancels a stopped turn's
foreground jobs that are not child agents, and likewise those of an agent with no turn to
stop, which only its host can have started: a front end's script. A busy turn an interrupt
stops stays stopping until its loop has unwound the work it took: nothing claims it, or what it would hold,
and `continue` and new input wait for that (`settle_interrupts`), so one agent never runs two
commands at once. A held turn whose last child is cancelled commits the result. At its next
request boundary it either takes a redirect or continuation that reached it first, or stops
and parks interrupted. A later redirect starts a new turn. A held wait alone is continuable:
even a child that answered can still need a delivery to finish its work. A child keeps its
owner's queued input across a resumable stop. If a redirect interrupts a call before it
installs its child, `continue` waits for that interruption to publish before restarting
the call. The replacement takes the unread input before any follow-up that restarted it.
The child's first request takes that input in order after the launch prompt.
Only committed input survives closing the session. The host's observation is a display, never
an input to that decision.

Transient recovery belongs to the runtime, not the provider or transport. It classifies
normalized `ProviderErrorKind` values rather than error-message text: rate limits, timeouts,
transport failures, and unavailable servers repeat the frozen logical request. The failed
stream is dropped before backoff; server retry hints take precedence over capped exponential
delays. Recovery is cancellable and has no attempt limit.

An agent's available queued input or a pending switch of model or delegation wakes backoff,
including a summary's. The retry's attempt-start commit checks again, so steering that wins
that race returns the turn to its request boundary instead of sending the frozen request.
When a retry needs a fresh request, as after an invalid summary, steering also displaces the
request itself: neither the request nor its first attempt is journaled.
A batch still takes its explicit selection. A switch alone needs no message. Neither displaces
an attempt already started or changes the grants of calls already committed. Automatic job
deliveries do not wake backoff. The next request supersedes the interrupted one.

A failure is journaled with its retry and backoff, so a retrying request never appears
failed. After a crash it reopens interrupted. The request fold groups consecutive identical
failures, retaining only the changes and their counts.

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
`max_context - max_output`. Every size it uses is one a provider reported. A response's tool
calls are one batch: they publish together, and a wait can depend on its siblings. Compaction
normally precedes that batch. If it includes a todo edit or a script that could make one, the
batch runs first. The next request boundary settles any held wait and takes available input
before checking occupancy. The summary sees the committed list and the completed exchange
without waiting for background work. It is a separate journaled request with a structured
response schema and no callable tools. Its checkpoint installs the replacement history and the
reconciled todos in one commit, refused if the list changed after the summary's frontier. Normal
state snapshots show the complete list in the same order as positional status updates. Replay
uses the stored continuation rather than rerunning the summary.

When an overflow forces a shorter summary request, the opening and recent exchanges stay whole.
The intervening history keeps user and parent text and visible assistant replies in order, even
when a reply accompanied a tool call. The request records where full history resumes and tells
the summarizer that context may be missing. This reduction affects neither the journal nor the
exchanges the checkpoint retains.

An agent's context (`agent/context.rs`) opens with its history, read from the journal by
index: its latest checkpoint with the retained sources, then its records after the frontier
folded by `Projection::apply`, the fold that goes on to apply the records the core feeds it, and
reads its history again after a checkpoint. Changing providers keeps the projection and feed.
The core tracks whether the projection needs images from the opening history, then as messages
and checkpoints commit. The occupancy it compacts for is the core's. Compaction retains from
that history, with indexed reads of the agent's
requests completed since its checkpoint and of the exchanges its live calls opened, so neither
reads the whole journal. `agent/compact/` owns the summary request and how it shrinks
after an overflow (`mod.rs`), the summary's structured continuation, its schema, parser and
attempt (`summary.rs`), the retained tail (`retention.rs`), and the checkpoint
(`checkpoint.rs`). The user-visible behavior is under
[conversation compaction](../guide/sessions-and-context.md#conversation-compaction), and the
durable reference contract under
[model-call reconstruction](embedding.md#reconstructing-model-calls).

## Tools, jobs, and execution

Extending a `ToolRegistryBuilder` adds every registration or, on a name conflict, none.
Only MCP tools register a server-supplied JSON schema. Typed registrations generate input and
output schemas, and a unit registration completes its job without a result. A conditional
property must point to an object in the declared input or result schema. A registration
shares its fixed result schema across agents and calls whether the registry appends a compact
result type to the description or leaves the supplied text intact. Imported MCP tools share
the schema of the MCP result envelope and keep their adapted descriptions. Model and JavaScript
calls share tool definitions, capabilities and policy. The executor handles both, except where
it delegates [script reads](#script-execution) to the session's root. A registration admits a
call once, before authorization, turning its parsed input into the call it runs. Only model
arguments get a lossless repair, kept only if the whole call validates.
A JSON object or array sent as text stays text if any object in it repeats a key. Programs
must supply the declared types. Without read, `write` requires string `content` and offers no
copy source, and `fetch` offers no file body. With `targets`, workspace tools can select an
execution target, including the destination of `write`, `replace` and `remove`. A copy selects
its source independently; each selection defaults to the caller's location.
Only a target tool's call names path arguments.
These resolve in place where it runs; an admitted call also carries the permissions its input
derives, so an inadmissible call never asks for approval. Presentation and scripts read the
result schema offered to the caller unless admission chooses one for the particular action,
which tool descriptions leave out. The journal writer records a shared result schema once,
reusing its digest across commits without holding on to schemas of individual calls. A job
keeps the exact schema it ran with, including property order, even after a reopen.
A target's paths are `skyhook_base::path::TargetPath` text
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
allowed. If the policy would ask, the call and its job show the same neutral denial as a
refusal without a reason, disclosing neither the path error nor whether anyone was asked.
A capability the caller lacks makes the tool unavailable rather than denied.

A call's paths (its input's, its source's and its job's workspace) resolve in one step, each on
the machine holding it, before its permissions are assembled and approved. A call whose paths are
all on a root in the session's process resolves as it is planned, so a path that fails to
resolve fails it before its job exists, and it is approved once. A call that opens a connection
is approved for its routes alone before anything connects; once connected, its paths resolve, and
the rest of its permissions are approved together. Either request is skipped when held grants
already cover it. Calls with overlapping proposals wait and recheck their own permissions:
only validated grants carry over, never a refusal or one-time approval. Grants last until
unload or a route change; standard exec and network permissions propose none.
A job is created pending, unless its parent's cancellation was requested, which leaves it
queued until it fails cancelled. It stays pending until its call's last approval passes, and
only then runs. A call on a root over a connection is such a call with no route to approve: the
root is the session's own.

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
declares reads back without its declaration.

The executor coordinates host-owned jobs and their persistence. A job's lifecycle (queued,
pending, running, waiting for input, finished), its startup lease and its single
completion owner live in `job/lifecycle.rs` and `job/supervisor.rs`. A tool's placement says
how the executor routes its calls. A host tool runs in the session process without a target
or paths of its own to resolve. `targets` groups the effective registry by operating system and
then destination name. Each destination shows its resolved non-root origin and SSH jump when
set, or identifies a server-linked machine. Passing `target` selects one target's detailed
view and its result schema, not a machine to run on. Neither form connects. Both use the operating
system the root reported when the tools were prepared. `target_add` checks the definition before
approval and the route against the current registry when committing it. An MCP tool is a host
tool: its call goes to the session's connection to its server, which runs on the root, or for a
central server in the session's process, whichever target the caller works on. The `script` host
tool runs the JavaScript on the session's root, not the caller's target. A workspace tool's calls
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
view of it reveals or misstates what lies outside; the job runs where it resolves. The session
owns the jobs, permissions and journal, even when a remote machine holds the output. See
[remote transport and shims](remote-transport-and-shims.md) for connections, streaming and
shutdown.

A job belongs to the agent that issued the call, even when its parent is a script. The
`jobs` tool lists active work from the resident jobs and history from the journal. It
selects by owner or across the session, applying the tool name and exclusive job ID cursor
before taking the newest matches. A listing identifies other owners by their agent job IDs,
or `root` for the root agent. The parent job of a script call is not its owner.

Planning an `agent` call checks the caller's index of installed children before resolving the
workspace. A duplicate name fails without creating a job, even for a background call. The
error identifies the original job. Planning reserves nothing: the commit that starts the
child checks the name again, so the first installation wins. A background handle identifies
the job, not an installed child; later failures reach its owner as job events.

A call journals the files it may change in the transaction that starts it running
(`SessionEvent::JobChanging`): each path its input was admitted to write, as its target
resolved it, written, or removed where it names an entry to remove, a directory as one change.
A call approved in advance starts running before the flight that resolves its paths, which may
perform it, so it journals them as it spelled them, and journals them again as its target
resolved them once that flight answers, where they differ. Its job's status row names that
record while the invocation runs (`job_status.changing`), so a reopen reads it with the job.
Which paths count is read from each path argument's declared access, never from the tool, so
a call that writes through no path argument, as a command does, records none. The call journals
the files it may have changed in its finish's transaction (`SessionEvent::FilesChanged`, by its
job), by one rule (`JobFacts::changed`). That change keeps no paths of its own: it names the
launch's record that stands as it finishes (`file_change.files`), whose files are kept once
(`file_set`, `file_set_path`). Both `Edits` and the paths for a session-scoped diff
(`Base::Session`) read a job's files through that record. A change by the host or a viewer
names its own. A call records them however it ends, unless its end
proves its operation left them as they were, a failure whose effects say it did not start or
left its destination unchanged. So a failure that changed part of a tree, or replaced its
destination before failing, records them, and so does a call cancelled or interrupted with its
effects unknown once it ran: one approved in advance and cancelled while its flight was out,
by its paths as it spelled them, and one a stopped process left running, which the reopen that
ends it interrupted records (`JobManager::interrupt_running`), as it would have ended live. A
call refused before it ran records none, and a finish ends what its record holds, so nothing is
recorded twice. Nothing compares contents: a write that leaves a file as it was is still recorded, and so is
a call stopped, its effects unknown, before it reached the file. A product's writes, copies,
removals and directory publications through `RootFiles` are journaled as the host's by the
same rule, once the root answers or the call fails. Viewer saves and workspace edits are
journaled as the viewer's. A rename records the old path removed and the new path written
in one change. A save of the bytes the file was expected to hold proves it unchanged and
records nothing. The record is for viewers, except that the root agent is told which paths
a person edited. Those edits still untold are read from the journal alone: those after the
latest message that told it of edits (`AgentStates::untold`, from the latest edit and that
message, each read by index as the session opens and moved by its records). The delivery
before the root's next request tells it each path once, in path order (`JobEvent::Edited`);
an edit since makes that delivery stale, as a host event does, and a delivery at any other
boundary neither tells nor waits for them. No other agent is told, and nothing that decides
whether an agent has work to take reads it.

Tool failures are structured diagnostics: a typed cause plus the operation, subject, site, known
local effects, and, as a separate fact, whether a sent request may have executed, which only the
sender raises, as it sends. Operations fail with a failure's facts (`skyhook_base::failure`) where they fail, naming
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

For [HTTP downloads](../reference/http.md), the worker decides from the final method and
status whether to publish the body at the approved destination. It reports where the body
actually went: the committed download, inline data or a spill file. A response not eligible
for download follows the same inline and spill rules as a request without `save_to`.

The 4 MiB limit on `write` content, `replace`'s old and new text together, or MCP arguments
bounds what one call can supply for the host to hold or send. Operations that need a whole value
in memory have a separate 64 MiB limit: one MCP message, a JSON value parsed for a query, a
line scanned for a pattern, or a file before **and after** replacement. Checking the resulting
size before building the new text bounds expansion even when a short pattern matches many times.

`exec` decodes each stream as UTF-8 on the target, carrying partial characters across reads
and replacing invalid sequences with U+FFFD. Spilling a large field limits how much the
journal must hold, not how much the command can produce. The 4 MiB threshold counts decoded
text; the spill file keeps that same text, not the original bytes.

Saved output and model-visible presentation are separate. A finished result is saved once, as a
compact document with its large parts in captures (`job/output/saved.rs`). The session checks
streamed text for UTF-8 as it accepts the bytes, including characters split across writes.
A receipt names that session's capture, not just a field: the same run must still have that
capture at that field. Only valid receipts can install references. The schema determines
which complete text fields can be JSON (`skyhook_tools::output::json`).

A preview can use the decoded inline result directly when it fits unchanged. Otherwise
bounded streaming readers splice in the referenced fields for fitting. Large parts of an
ordinary result are staged before the finish. No reader lists them until the finish that
references them commits, so that transaction stays small whatever the result's size. A finish
that retries replaces what it staged before at the same field. Opening a session removes
captures staged for finishes that never committed.

A capture's rows name their bytes by SHA-256, and the journal
keeps each distinct chunk's bytes once, while a row names them. A capture's rows hold at most
4 MiB. Past that the bytes are in a spill file (`session::db::output::CaptureBytes`).
The session host reads a field it spilled through the same reader as rows. An unreadable
file is that field's loss alone: the snapshot (`job/output/saved.rs`) marks the field
unreadable, and a read that needs it fails as saved output no longer available.

A command's stream or a text file snapshot is spilled on the job's target. Except for
[delegated reads](#script-execution), the `read` threshold of 4 MiB applies to the bytes read,
not the file's size when opened. The target holds the prefix until it knows whether to send
the whole text or spill. For a large read
it validates, counts and stages the same bytes in one pass and sends only the preview
prefix and counts. Images still go to the host for bounded decoding. A later
page reads the spill, never reopening the source. The session and its root share the
line reader (`skyhook_tools::output::text`), which selects consecutive lines or matches with
context within the same page budget. A root sends the selected lines and continuation.
For a named target the session selects lines from a streamed range instead, keeping
search patterns off that target. A read that needs the field whole installs its bytes as the field's
value (`job/output/files.rs`).
The call carries its reach to the target (`job::output::Reach`): the executor connects as
any call does, but the saved output is the session's own, read as its database is.
A run records the route its connection was admitted along, each target at its journaled
revision (`job_output_route`), and any `fetch` body paths returned to the caller
(`job_output_spill`), in one step before its output is saved (`SessionStore::keep`).
A capture's file carries that route (`session::TargetFile`) and is reached only along the
same one. The session can also read a returned body by path (`session::OwnSpills`, which
opening a session loads) while its route stands. A saved output is resolved on one of
the session's readers and a target's file is read only once that reader is let go, so a target
that is slow to answer delays no other read. Host inspection tells where a field's bytes are
(`skyhook_display::job::FieldFile`): on the session host for a file the session moved its rows
to, whichever machine its job ran on, and on the job's target for a stream or snapshot
(`skyhook_display::job::FilePlace`). Spill
files are outside the session directory. A spill that cannot be kept is a typed failure of the
call or job that needed it (`skyhook_worker::fs::spill::SpillError`).
A whole read keeps the inline result and replaces only its referenced fields, reading each
as text or JSON as saved. JavaScript receives complete results, while the journal retains the
exact previews delivered to the model. [Saved job output](../reference/job-output.md) documents
the user-facing limits.

While a job runs, a whole `jobs` inspection takes recent lines from the ends of the
captures the session holds, including the latest stream tails reported by targets.
It needs no target connection. Each capture carries its own continuation, and the streams
share one page’s content budget. A clipped last line carries its starting byte offset within
the line, so a continuation still addresses the original stream.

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

### Script execution

The session owns the script job, its input, console captures and result. `tool/javascript`
prepares the calling agent's bindings. `RootMachine::Here` (standalone and scratch)
runs V8 in the session process. `RootMachine::Connected` runs it on the session's root,
including when the caller works on a named target. The
[root operation](remote-transport-and-shims.md#scripts-on-a-connected-root) calls back into
the same host executor as a local isolate. Choosing another target for a
call changes neither the script's location nor the authority of its caller.

On a daemon, the isolate, dispatcher and delegated reads belong to that process, not
any one connection. The server keeps one script job, including its outstanding callbacks,
and one [logical stream](remote-transport-and-shims.md#scripts-on-a-connected-root)
through transport failures. `link::Online` tracks the live scripts per machine. On every
control reconnect the daemon stops any the server no longer owns, even if no session
opens another stream. Neither process can recover a run after a restart. Tethered
scripts belong to the stream and do not resume.

For an agent working on the root, the host can delegate built-in `read`, `glob` and `search`
calls there. It supplies only the eligible tools in that agent's bindings, and only under a
policy allowing those reads without individual decisions. The standard policy delegates
reads in both Ask and Allow. A custom policy does not delegate by default. The root handles
only calls without a `target` whose paths resolve inside the authorization root. Explicit
targets, outside paths, images and failures go through the host, as do calls needing approval,
mutations, commands, network access and interactions.

The root resolves eligible calls with the worker. For text files it collects the whole
result from the worker's guarded handle, classifying the bytes as they arrive. Listings,
globs and searches use the same operations as ordinary calls. The session supplies the
settled job view, and the root applies the tool's result schema. JavaScript gets the whole
result. The root reports completed reads in batches without waiting for slower siblings.
An outstanding read still holds the agent while the foreground script is parked in a `wait`.
The session saves each batch in one transaction. Each call has one creation record
under the script, already completed and claimed. It counts toward the agent's progress and
its output is selectable without a second delivery. The root's start and end times describe
the run; the session dates the record on its own clock for last activity.

Each completed read reports a typed receipt identifying its built-in and the data to save.
Directory listings and skipped files stay inline. The session also keeps text, glob paths
and search matches inline up to 512 bytes per field, measured on the rendered text or JSON.
The receipt preserves the order of the paths, files and lines the script saw. The root saves
larger fields as immutable snapshots in the session's spill directory on that machine. The
session keeps the file references, counts and at most a 512-byte UTF-8 prefix of
`/result/content`. JSON snapshots of `/result/paths` and `/result/matches` have no prefix.
Selecting a job uses the normal preview budget, not the stored prefix as a limit.
The session fetches more text when needed. For a large JSON
capture the root can fit a preview or page where the snapshot is, including the search's
skipped files when selecting the enclosing result. It can resolve pointers within the
capture and answer patterns and JSONPath queries. Whole reads fetch the capture.
All read the snapshot, never the source. Only the recorded
prefix and inline data can be shown without the root. Host inspection omits an unavailable
JSON snapshot before fitting the preview and reports the failure in the capture, not an
empty array or object. Model previews keep the typed placeholder and incomplete descriptor.
Values the script logs or returns are saved independently as its own output.

`skyhook-script` accepts up to 16 MiB of submitted
JavaScript because the entire body is wrapped and compiled as one module. This source limit
is separate from the memory used to run it. Each script runs in a fresh V8 isolate on a thread of
its own, started from a per-process snapshot of the embedded runtime modules
(`script/src/js`), so one snapshot serves every mode: the runtime's `install` receives the
mode's tools. The isolate's heap and its ArrayBuffer storage are each limited to 512 MiB; reaching
the heap limit ends the script, and neither limit caps Rust-side bridge or job memory.
`engine.rs` owns the V8 platform, the snapshot and the memory limits, `isolate.rs` the script's
isolate and event loop. The embedding process supplies the calls and console. `console.log` and
`console.error` share a formatter but write to separate job captures (`/result/console` and
`/result/stderr`). The first stderr write opens its capture on the thread writing it, so a
connected script needs only one blocking thread for console output. Both streams flush when
the script waits or ends. The session keeps what it captured even if a cancellation
outlasts its grace and drops the writers. Logging a diagnostic does not change the script's
outcome; thrown errors are reported separately.
The web globals rest on host functions: V8's own UTF-8 and serialization for text coding
and `structuredClone`, and the `url` crate's WHATWG parser and form encoding for `URL` and
`URLSearchParams`. Sleeps and timers share the isolate's queue of deadlines. A delay beyond the
host clock's range fails at the call. Pending timers do not keep the script alive.
The submitted body is compiled as its own module, so failure reports keep only
its frames. Ending a script, including on failure, drops its pending requests. This
abandons startups but does not cancel independent jobs already launched for them.
For a remote call approved in advance, the supervisor takes over before sending
an operation the worker may perform immediately. If the worker instead holds it
for further approval, the script can still abandon it.
Explicit cancellation signals the whole tree and waits for the calls in flight within
the cancellation grace. One conversion turns tool arguments and returned values
into JSON at the JavaScript boundary. The host and root both use `skyhook_tools::output`
to apply a job view's presentation and fill declared absent fields with `null` according
to its schema. A whole inspection follows the inspected
job's result schema, not the listing's; a page carries no such result. A field whose schema declares what its absence
stands for (`x-skyhook-absent`) is not filled: the script reads that value from a non-enumerable
member, so the response's JSON still leaves it out. A field declares it with a shared transform
(`skyhook_tools::schema::Absence`, or one of its own for a value of its type); input schemas drop
the keyword, so a type that is also a tool's arguments declares it only as a result.

### Notifications and control

A notification budgets the job views the parent will actually read, including questions,
partial captures and diagnostics rendered for that parent. Each view travels with the claim
for the outcome or question it presents; a stale batch is prepared again, not acknowledged.
Only the owning agent's inspection, including one in its scripts, can hold or acknowledge
that delivery. Listings and other agents' inspections leave it for the owner.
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
pending. Input taken back after it was queued has already woken a wait parked then. Concurrent
model waits can all report the same event. Each script shares one cursor across its waits, so
only one reports the same pending work. Timing out or abandoning a wait leaves it unseen.
A wait without an explicit timeout defaults to 30 minutes; a caller can choose a longer wait.
Between-turn inbox commands retain their request-observation cursor. A direct root prompt
has a place in the queue, but only its command can start the turn that takes it. A host's events join only the delivery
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
threshold, once its agent has input or a background job's outcome or question pending, or once
every call has started and run the limit, it journals their release in one commit whose live
change marks each job with what moved it, which the call's returned view reports
(`JobManager::move_calls`). A child's final answer stays its
job's result until its owner acknowledges that completion; a restart before then supersedes the
result and queues the answer as a reply (`job/entry.rs`), which a read of the superseded result,
such as a script's own call, acknowledges in place of the restarted invocation's delivery. A job's
read holds the result in the change that captures it, before its output is collected: until that
job ends, the reply is held from its owner's notifications, and a notification read before a hold
landed commits nothing.

For both input and cancellation, `control` takes a numeric job id or a child name. A name
resolves to the same id through the calling agent's index of installed children, shared by its
scripts. This index survives the job leaving the resident set and is restored on reopen. Other
jobs' display names and launches that have not installed a child do not enter it.

A root presents a batch of questions to the host, a child through its agent job. Background
asks also take answers individually. The jobs begin asking in one commit. A header repeated
within the batch or already pending on the agent job rejects the whole batch.
What a job asks is held beside its phase, each question by the ask job waiting for its answer,
and only ever unanswered: a question leaves every job asking it in the commit that answers it, or that
ends its ask unanswered, which asks the rest again, so the owner is told once of each change and
never of an answered question, or lets the job run on. An agent job's child asks across the
job's invocations, so an interrupted job still asks, and a restart asks again what it asks.
Input sent to a job that asks is fitted to its questions as it is sent: a reply that does not fit
fails the send and reaches nothing, and one that fits goes to the asks' mailboxes, never the
job's own, in one commit with the restart of a job that ended resumably, which takes no input of
its own (`job/questions.rs`, `job/input.rs`). A lone question, even the last left in a batch,
takes the whole reply or the value keyed by just its header. With several questions pending,
a reply can answer any nonempty subset by header. An unknown header rejects the whole reply.

Process tools leave stdin unconnected, capture stdout and stderr, and detach from the controlling
terminal (the worker's `local/exec.rs`). A program that prompts fails unless the environment
Skyhook inherited provides a way to answer; only Skyhook's own SSH processes get a terminal,
which types configured target passwords; see
[authentication](remote-transport-and-shims.md#authentication).

## Database formats and upgrades

SQLite's `application_id` identifies the kind of database, `user_version` its format. These
are the first supported layouts. Earlier development snapshots are not upgrade sources,
even if their format numbers match.

| Database | `application_id` | First supported `user_version` |
| --- | --- | --- |
| Server `system.db` | `0x53485359` (`SHSY`) | 1 |
| `session.db`, every product | `0x53484A52` (`SHJR`) | 2 |
| Standalone `state.db` | `0x53485354` (`SHST`) | 1 |

The three database formats advance independently, one integer at a time. Server format 2
adds saved workspaces and personal preferences, initially empty. Server format 3 moves each
session's first prompt into `session_prompt`, separate from the changing list row. The journal
and every product's tables share one session format history, from the first supported version to the
current one. Session format 3 records [completed script calls](#script-execution) at creation
and supports JSON captures stored on the root. Upgrading preserves existing job histories.
New files start at the current format.

Existing files must be of the right kind and a supported format. A session's singleton
`session` row must also match the expected product (`host`), directory id (`public_id`) and table
family. `session.extension` is `NULL` for a bare journal or the product's stable name for its
tables, not a revision. Check these before changing the file, even to set WAL mode, or using
product tables. Keep the identity and discovery columns stable: ledger counters, the title and
first prompt must stay readable before upgrade. Read product names, titles and user message
text in full, even past embedded NULs.
Fixed dictionaries are filled from Rust enums on creation and checked against them on opening
at the current format, after any upgrade steps.

The server upgrades its system store at startup. If `users/` is not empty, it refuses a missing
or blank store, one with a `first_start` row or one that never allocated an account. It checks
first start and account history before and after migration. With no accounts left, a positive
`account` entry in `sqlite_sequence` proves only that an account existed. Only a deletion mark
authorises removal of its files.

A session upgrades on demand under its own writer lock, before resume reads the mode and
capability blocks for launch or prepares the product. Local listing and search alone use
`SessionStore::discover` to find sessions awaiting upgrade. The server keeps its own index.
`SessionStore::stats_row` reads the same accounting fields in every supported format for
`stats --list`. Full statistics, `SessionStore::summary`, `found`, archive and product inspection
require the current format. None of these reads upgrades a file. An inspector keeping a
connection checks the format in each new snapshot: another process can upgrade between reads.

An upgrade is one immediate transaction per database, with full commit durability before
ordinary use. Recheck the source in the transaction. Take every step in order. At each
session step apply the journal change first, then that product's change. A product-only change
advances the same number for every product, with no work for the others. Before committing the
new `user_version` with the changes, recheck the session identity or the system inventory and
check the destination dictionaries and foreign keys. Interruption leaves each file at its
source or destination, not necessarily every file at the same point.

### Writing a migration

Change the fresh schema and append one step to its format history. Include a journal step
even for a product-only change (`None`), with the product's conversion in its
[`ProductImage`](embedding.md#products-and-launching-their-sessions). The contract extends
beyond the DDL:

- Preserve ids and order. `entry.seq` counts from one, `agent_ordinal` from zero per agent,
  both without gaps. Timestamps need not increase. Keep parents before children, target pin
  order, child positions, `(job, generation)` and capture ids. A reader can hold a capture id
  past discard. Keep the high-water marks in `sqlite_sequence`, even for empty tables.
- Preserve the system store's inventory: account and OIDC identities, peers, session ids,
  owners, products, places, roots and deletion marks. Foreign keys alone cannot detect a
  lost session or an extra deletion mark. Keep saved workspaces and their titles, recent
  workspace order, personal selections, recent choice order, sidebar settings, document
  revisions, configuration entry ids and order, grants and login associations.
- Preserve or rebuild what opening reads besides the ledger: agent, request and job state,
  counters and list keys. Convert dictionary spellings, flags and ranks together with the rows
  that use them. `session.state` stores a rank, job terminal flags are part of foreign keys and
  activity flags decide last activity. Keep recorded capability names even if no product
  declares them now.
- Recreate dependent indexes, generated columns, composite keys, triggers and persistent views,
  including views generated in Rust. `Db::migrate` disables foreign key actions for rebuilds
  and checks the result; deferral alone would still cascade deletes. It restores enforcement
  even on unwind. Triggers still run: copying entries can grant a central MCP server to
  everyone again, and deleting a last chunk reference can discard a shared capture body.
- Preserve product history in its own event order. Security's `event_task`, ownership and
  merges cannot be inferred from the current graph. The phases and probes
  offered on open are not historical run options.
- Account for opaque encodings too: provider replay and logins, tool and response schemas,
  saved output as seen by the model and the exact bytes hashed for shared content.

Starting with the first production migration, retain a frozen fixture of each supported source
layout with data. Test upgrades from those fixtures, not fresh databases with their numbers
changed. Compare discovery, resume, reads and continued writes with a fresh database and
check rollback and retry after a step fails.

## Session core and transaction boundaries

Each durable session is one SQLite database, `session.db`, holding the append-only, normalized
event ledger beside its blobs, saved job results and captures of at most 4 MiB each. Larger
captures and [delegated script snapshots](#script-execution) use
[spill files](../reference/job-output.md#spill-files), which a session never needs to open,
resume or replay. The `schema` proc macro builds the current image in memory at compile time
from the frozen format 2 layout (`schema/src/session.sql`) and the same SQL that upgrades
older journals. The embedded image already selects write-ahead
logging. Creating a session writes it to a new `session.db` file, creates any product tables
and fills the dictionaries from Rust enums. Closing any descriptor of a file releases every
POSIX lock the process holds on it, SQLite's included, so one registry under one lock
(`skyhook_worker::fs::live`) records both
each database the process has open (its file, `-wal`, `-shm` and `-journal`, by identity and by
name) and every handle another in-process opener holds (`fs::OpenFile`, by identity). An opener
refuses a live database's file and holds the file its name reaches under the lock, then opens
outside it, so concurrent opens never queue on each other's syscalls; a descriptor that reached
another file by then is decided about under the lock, and one of a live database's is parked on
that database until its last connection closes. A database registers
before SQLite opens it, waiting at most the busy timeout for handles on its files to close.
File replacements, removals and renames check and act under the lock. A rename refuses a
tree containing a live database. A tree removal reserves it under the lock, so no database
registers inside it, then removes it outside; walks pass over live files. Each open session
has one core thread (`session/core/mod.rs`)
that owns the only writer and the one in-memory fold of what live work reads of the journal (each
agent's newest request, the resident jobs and agents, todos and targets, the next sequence and the
last activity, never the records themselves) and, never journaled, each running agent's turn and
inbox, the question asks each issuer is batching, and every registered wait.

Commands run on that thread in order. Each plans against the current state: a `Plan` names the
entries it journals, the attachments and output it saves with them, and what it changes live.
The writer journals them in one transaction. In that transaction it folds them into the state,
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

One user-visible operation is one plan. A submission is admitted when its messages commit
with their attachment bytes, once per digest. A queued batch's model and mode selection
commit in that same transaction. The commit that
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
row, which is final once the core lets the job go. A fresh bare journal starts with empty
state. After product initialization or on reopening, the core takes its state from the state
rows and a few counts by index; nothing is folded from history.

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
owner's. `continue` restarts what an agent launched that failed or was interrupted, and begins
an invocation an interrupt stopped before it began, but nothing beneath what a script issued
that it leaves ended. It decides top-down in the commit that restarts, from the journaled states
(`skyhook_display::job::continued`, which the front ends' `continuable` reads too). Of what a
script issued (its job's spec nests under the script) it restarts only an interruption while
the script still runs: the script reads any other end at once. Once that script has ended, the
child is an orphan (`JobSpec::orphaned`): nothing waits on it, so it is never held. Wherever the
session settles its held work (an interrupt, a redirect, a continue, a close, a reopen after a
close or a crash) one function settles it: it ends interrupted and the children it waited on are
cancelled, none of them released. Nothing beneath it restarts, and it reports to nobody. Input to
it, an answer to its question included, releases it in the commit that takes the input, so it
reports to its owner, who sent it. A cancellation requested of a child's job itself, or of a job it
runs under (the `control` tool or the host's `cancel_job`), is journaled as it is requested,
whether the child still runs or has ended otherwise than cancelled: before the end a running one
publishes, which may be a failure its worker met first, and before an interruption's cancelled
end, so a process that stops first still leaves it cancelled. A child call still in planning
when its parent's cancellation is recorded inherits that record at creation, so a crash before
it settles cannot let `continue` launch it. A recorded cancellation holds until input starts the
job again. An interrupt, an abandonment or a close records no cancellation: what it requests of
a finished job in a tree it cancels ends no invocation, so it takes nothing from what `continue`
restarts.

### Log and reads

The ledger is only appended to: the store's writer offers no update or delete of a ledger or
dictionary row. Decoding a record rejects rows of the wrong event kind or message role,
whether read alone, in a page or in the archive.
A write the journal cannot take stops the session as a crash does. Ordinary commits neither
sync the log nor copy it into the database; the core syncs it once per group of commands. The
core also copies the log into the database on the writer's own connection, so nothing ever
checkpoints beside the writer. A batch of commits, including writes to product tables or job
output even when the core has no commands, is copied after a tenth of a second of inactivity.
If the writer is busy, the core waits for another pause rather than holding up commands that
don't need the connection. If the log file grows past the 64 MiB it keeps, the core can wait
for the writer and copy a batch without that pause.
A copy holds the writer, so a commit made during one waits for it. A read in progress keeps a
copy from taking what was committed after the read began: the log grows for as long as such a
read lasts, and the core tries again at the pause after the next commit. The last connection
to close copies what remains and removes the log.
A pooled read shares its snapshot with reads nested inside it and releases it when the
outer read ends. Overlapping snapshots can keep the writer from reusing the start of the log
even as copies make progress, so the log can grow across many short reads. A writer
lock excludes competing session owners, not read-only inspection.

Reads that do not belong to the core, such as job output, the blobs a request sends, an agent's
history, history pages, request reconstruction, the title, the session list, statistics and
exports, run on read-only connections, each in one snapshot, so they never wait on the writer's
transactions. A session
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

An observation is a snapshot and a stream of updates at one revision boundary. Its size
depends on live state, not the length of the journal. For each agent the snapshot holds
its latest request, activity, queue, responses from its latest turn, context, usage and
transcript and job counts. It also holds resident jobs, pending prompts, approvals and
grants, session phase, viewer count, warnings and MCP status. The session remains
authoritative.

The display crate's `ObservationSnapshot::apply` folds each update in revision order.
It returns the changes a viewer needs beyond the new snapshot (`Applied`), including jobs
the core released and a request interrupted and replaced by a newer one. This lets a
viewer update historical rows even after the snapshot stops holding them.

Viewers observe before reading history. A page is at least as current as the snapshot.
Each later record has an ordinal in its agent's transcript, so a viewer can merge overlapping
pages and updates without gaps or duplicates. After lag a viewer observes again and
refreshes its windows from indexed reads rather than replaying the journal. A page also
settles earlier rows: job creations name the calls they took up, results without jobs
identify the calls they answered, and a request the page settled or superseded comes
with its latest state even if it had no reply.

The historical transcript includes the full journal records. Conversation pages keep
those same ordinals, even for entries with nothing to show, but omit runtime state,
request tails and provider replay data. A call with a job shows through that job, not
through a second copy of the call and its result. Calls are identified by assistant
message and call id, since a provider can reuse ids. A script's children come with it
in the order the session registered them, a page per script, parents before descendants.

When the session no longer runs, pages and observations alike show unfinished jobs and
requests as interrupted at the last activity, including each child's requests. State and
duration pages merge these rows into the indexed order at their interrupted values, so
the continuation matches what a viewer sees without writing to a viewed session.
A journal failure replaces the core's state with what reopening would show. No update
carries that replacement, so the stream ends as lagged and the same recovery applies.

Live updates the journal does not carry, such as streamed deltas and capture notices, never wait
on the core's commands, its state lock or the database, only on the observation's lock, which a
commit takes after COMMIT to fold its records into the views and publish them, and a subscriber
holds while it copies the views. A capture write notifies observers of its run once, then again
only after something reads that run's output or the run finishes; a streamed delta likewise
notifies observers of its response once, then again only after something reads that response or
a record of its agent applies, or a new observation copies the views. Such a notice changes
nothing an observer folds, so it takes no revision: an observer that has folded every record
and live update stands at the session's revision whatever notices it was spared.

Prompts are live, not journal records or inputs to the core's planning. The host
(`skyhook::display`) holds pending prompts and routes their answers. It publishes each
prompt's start and end under the observation lock, so a snapshot includes exactly the
prompts still open at its revision. The first answer ends the prompt atomically. A prompt
also ends when its caller stops waiting, for example on cancellation or interruption.
A session stopped by a journal failure keeps its pending prompts.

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

Both clients fold every piece, including provisional tool arguments, but refresh the transcript
only when the display fold reports a visible change. It names the blocks whose text or timing
changed, so an answer growing below finished reasoning does not require reading that reasoning
again. Arguments alone are not shown. Starting a call can still end the preceding reasoning
block or settle its duration. A whole response always refreshes the transcript, since it can
replace or reorder blocks even when their lengths stay the same.

Source: [agent runtime](https://github.com/kryesh/skyhook/tree/main/crates/skyhook/src/agent),
[providers](https://github.com/kryesh/skyhook/tree/main/crates/skyhook/src/provider),
[host tools](https://github.com/kryesh/skyhook/tree/main/crates/skyhook/src/tool),
[target tools](https://github.com/kryesh/skyhook/tree/main/crates/tools/src), and
[sessions](https://github.com/kryesh/skyhook/tree/main/crates/skyhook/src/session).

## Transcript responses

The terminal and browser label ordinary input to the root **You**, and a child's launch
prompt and subsequent parent input **Parent**. Both use the latest phase record for each
request, whether from a history page or the observation (`ResidentLedger::freshest`). The
observation wins ties: it can settle an interrupted attempt without another record. Both
clients distinguish retries from a final failure, even one before the first attempt.

Each text or reasoning block has its own Markdown, identified by the request and the
provider's item and block ids. A reasoning section keeps the reader's disclosure choice
when the committed blocks replace the stream, even when their final order differs from
arrival order. While an answer grows, both clients can retain leading paragraphs and headings
closed by blank lines. An unfinished construct can change earlier text, and a reference can
resolve against a definition anywhere in the block, so neither client treats arbitrary Markdown
as append-only.

Recorded job events take their headings and output from the delivery, not the current job.
A question says **Input requested** even after it has been answered. A viewer's changes
are counted by path, including both paths of a rename.

## Web client

The [server guide](../guide/server.md#the-web-client) describes the screens and controls.
The logic for grouping conversation entries, updating workbench rows and editing drafts
runs in plain Rust and is tested natively. Screens arrange reusable components. Controls,
tabs and table columns use typed keys rather than labels or positions. A segmented setting's
visible label names the group, and each button names its choice.

A screen at most 600 pixels wide uses the narrow layout and touch-sized controls.
Switchers also size for touch on a wide screen with a coarse primary pointer, without
changing the layout. Components adapt to their own space: the screen and tables share
a width observer and the table grid drops optional columns by priority.
`ListBeside` replaces the divider when the panes no longer fit side by side.
Files and Changes stack the list above the details even within a split workbench;
Skills keeps the editor in place and opens the list in a drawer.

**Signed-in tab.** One display connection serves the frame. Leaving the page closes it,
even if the browser caches the page. Before reconnecting the tab checks the sign-in over
HTTP. It refreshes the role and nickname in place, but a different account name or creation
time starts a fresh frame without the previous account's work. A build or protocol mismatch
triggers an automatic reload only if no work is unfinished and the tab can prevent a reload
loop. Otherwise local work stays available offline.

The frame follows hosts, sessions, chats, saved workspaces and recent choices across
screens. It groups sessions by host id and exact directory, separately from Chats and
sessions without a host. The frame asks for both inventories without counts. The Machines
screen uses the host totals the frame maintains from its complete non-chat inventory.
Pins and layout stay in the browser; saved paths and titles belong to the account.
History filters, sorts and counts the frame's rows locally. Only text search needs another
subscription because first prompts stay on the server.
Until a search answers, History keeps the previous rows and counts for that workspace
or Chats, but selection, deletion and loading more rows wait for the new results.

The browser owns navigation history. Links and shortcuts add one entry for a new
address, including a change of workspace or product in a draft. A default destination,
a resolved bare workspace address or a redirect after completing a form replaces the
current entry. Selecting the current address again still focuses the composer or reveals
a documentation heading, without discarding Forward. Navigation, including Back and
Forward, closes the narrow drawer and switcher and cancels a pending shortcut without
changing the wide sidebar. Live switchers keep the highlighted choice by key across
updates, not by its position in the matches.

The Machines page uses the same groups. It shows a host's directories by latest activity,
then saved directories without sessions in the catalog's path order. List filters leave
the selected peer's editor in place. Without a peer in the address, the first visible
peer is selected initially and again if the selected peer leaves the inventory. A named
peer that leaves is shown as unavailable instead.

The inline **New workspace** form keeps its edits across product changes. The session
cannot start until the form is saved or dismissed.

A draft follows its catalog and selection together for one product and place. A new query
or connection replaces the subscription. While waiting, a screen can show previous rows
but acts only on answers for the current query. If a session opens after the user has
changed the draft or its destination, the tab stays there, consuming the accepted message
and files but keeping later edits.

**Session visit.** Panes share one viewer and [observation](#observation). The visit
applies each record once and passes the record and its changes to the panes. Visited
transcript windows follow committed records; only the watched agent streams responses.
A delta changes only the response tail. The pane keeps each record's contribution and groups
adjacent calls and deliveries for display. A finished job updates its own row. A script child
appears under the script rather than adding a row to the turn. Loading older pages or filling
a gap regroups the ranges joined across the page boundary and updates earlier rows the page
settles, without rebuilding the intervening history.
After lag the visit keeps the windows, reads missed records forward and looks up jobs
that left the observation in one batch by id. Leaving drops windows and subscriptions.
Dismissing opening warnings hides those messages for the visit, across agent switches
and fresh observations. The tab keeps the selected agent and unfinished work by session,
including drafts, attachment reads and edited files. Pending submissions keep their viewer
until answered.

Jobs and Requests use the same display ordering (`SortedRow`) for indexed pages and live
changes. Scrolling near the end of the visible table reads the next page. The loaded
range ends at the last value and key read, even if that row moves.
Each read incorporates updates received while it was in flight. The Jobs table sorts
families by root, measuring durations at one instant across pages. Elapsed times sort
alongside finished durations, with unstarted jobs first in ascending order. Running
includes jobs whose invocation clock is still ticking, even during reapproval on restart,
and their enclosing scripts. Jobs and Conversation share script children and pending
page reads. Open views of a job share one output subscription until the last closes, but
page through longer fields independently.

**Editors.** The settings route selects a typed `Section`. Configuration lists share
`SettingsListPane` and keep drafts by entry and layer, independent of filtering, selection
and names being edited. Delete confirms and removes the saved row, not a pending rename.
After a stale save, Overwrite applies only to the submitted destination, even if the name
changed before the refusal arrived. Both named entries and table rows keep invalid names
as typed, with Save disabled and Revert available. Forms draw their rows from the server's
schema for that layer. Defaults and product delegation tables save all changed rows in one
request. Each row keeps the revision editing began from. A successful save advances those
revisions without discarding later typing. The saved values stand until the subscription
catches up. A refused save puts each diagnostic at the deepest matching setting and
shows the remaining reasons on the form. Deleting a product delegation submits only
saved assignments, separately from the edits. A stale deletion can overwrite only the
assignments submitted for deletion.

Files and Changes share one workspace diff subscription. While Changes is hidden, the
workbench follows the same paths, marks and truncation but asks for details only for open
files. Opening a file reads it immediately. Once the first page arrives, the workbench
asks for that file's details. It checks the digest against the editor's read so it sees a
command's edits even if the command hasn't finished yet. When the mark stays the same,
the editor keeps a read if the first digest matches. It also keeps its pages, even after
loading them all, if the first detail reports that the workspace file is too large and
the size the editor saw exceeds that limit. Otherwise acquiring detail supersedes the
editor's read, even one still in flight. After a failed comparison, the first successful
comparison refreshes open files and listings. Showing Changes subscribes to full detail
again. The tab retains its last detailed answer while offline, even if the inventory is
newer.
Even without Git, journaled changes on the root refresh the active search, the nearest
listed parent and any listings and open files at or below each changed path. A rename
covers both names. File operations, including reads of images named in messages, use
the viewer's access to the session root. Files and Skills
share tree actions and rules for open files. Save checks the workspace digest or skill
revision. For a new skill file it requires the path to be absent. Only **Overwrite**
after a conflict skips the check. A save supersedes reads already in flight. If refused,
it leaves their refresh pending. Changes announced during a save are followed on either
outcome once no edits remain.

The editor sends replacements to the browser draft in UTF-16 units, counting the file's
actual line endings. A break occupies one position on screen, even for CRLF. Undo restores
its original ending, and loading more text never changes breaks already in the draft.

## Terminal history window

The terminal builds its tree and agent menu from the session's agent outlines. A child takes
its name, when given, from its owner job and ends or resumes with it. A newly finished child
stays in the tree briefly; viewing it or a descendant keeps it visible. The session switcher
keeps a saved session selected by id as its position and status change.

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
lands the sidebar shows the capabilities the journal recorded. An export takes its plain text
from the same headings, bodies and cards as the screen; the window holds no separate plain
copy. A product's page is followed while it is shown and subscribed to afresh as what is open
on it changes. A table measures all its records to keep columns aligned on scroll, but formats
each record's cells only when it comes into view. Switching sessions drops the subscription,
pages and layout, keeping the user's choices and scroll position. On return the terminal fits
that position to the new page, not to the loading message.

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
