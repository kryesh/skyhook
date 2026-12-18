# Library architecture

The `skyhook` crate is the library. The terminal and batch front end is a host of that
library, not a separate agent implementation. Provider protocols, terminal interaction, and
local or remote execution meet at shared runtime boundaries.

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
  errors and what a failure carries, and a machine's platform and load.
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
- `skyhook-root` (`root`): the operations only a session's root serves, beside the worker's: a
  process run for as long as a call lasts, an HTTP exchange whose response comes back as it
  arrives and whose header credentials the root reads, the SSH agent the root offers the
  processes it runs, the SHA-256 of files, taken where they are so that only digests leave
  the root, staging and publishing a generated directory, the targets and MCP servers from
  the root's configuration file (targets only on a daemon), and access to spilled streams.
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
  shim. For a browser only what it answers of its workspace builds (listings, diffs, searches
  and why it refused one), which `display` links, and it links only `base`.
  The repository is untrusted, and its reading is bounded and isolated:
  - **Bounds.** An object, the configuration and a file compared are read up to 16 MiB, the
    index up to 256 MiB, decoded within that bound and without its cached trees. Split
    indexes are unsupported: listings and diffs report an index error rather than following
    the link to a shared index. Only a file compared with `HEAD` needs a blob id: a larger one is
    hashed as it streams, while a diff of a new one reports its size limit without streaming
    it. A path is looked at one directory at a time from the worktree's top,
    and one with a link on its way is absent. What is untracked, and what a search finds in
    the worktree, follows the `.gitignore` files from its top down (a linked one's target
    too) and the repository's `info/exclude`, through the `ignore` library, as a session's
    own `glob` and `search` do: their size is not bounded, and every `.gitignore` above the
    top is opened and compiled too, though none of its rules applies. A diff answers at most
    10,000 files and 4 MiB of paths and lines, each line cut at 1 KiB, and 2,000 lines of
    hunks across its files, unchanged ones among them, and of each file as many more as its
    viewer asked of that file; a file whose
    sides differ in too much is answered by its line counts alone; a listing and a search
    answer at most 10,000 entries.
  - **On the session's connection.** A viewer's read (`tool::RootFiles`'s `tree`, `diff`,
    `read` and `find`) and its save (`save`) reach any path the root's user can, one that is
    not absolute resolving in the workspace, but those outside the root that the session's
    policy keeps its viewers from (`Policy::viewers`, which bounds none unless a policy says
    so). They, and a viewer's reads of the job output the root keeps, run on the session's
    own connection to its root beside the session's calls, any number at once, each call's
    frames carried as the connection carries any call's. A viewer's call joins that
    connection, or starts it where none stands, as the session's own calls do, but never
    waits for a root that cannot be reached now. Either starts the same non-waiting attempt
    (`Caller::Viewer`). If the host offers no stream, the session alone asks it to wait
    (`Caller::Session`). Viewers get the host's refusal until it supplies the stream, then
    join the handshake. Dropping a read stops it on the root at its next check, but some
    stretches of reading a repository have none, so such a read holds a blocking thread of
    the process serving the root until it ends. Once the session takes the last piece of a
    save (the only piece for a small file), it settles the write and journals what may have
    changed even if the viewer disconnects.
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
    `Host::workspace_root` refuses as that session's launch would be refused. Such a
    connection runs only the worker's operations (`skyhook_worker::protocol::Wire`), never
    one only a root answers. Listing (`display::ops::sessions::directories`) is one call of
    the worker's `op::Subdirectories`, which the machine answers whole: it reads the
    directory there, looks at an entry only once its name matches, follows a link only
    where it would be among the names answered, and sends the first 50 names in name order
    and whether more may match. The host passes that answer on unchanged. A workspace's
    configuration file is read (`display::local::Aside::workspace`), on a machine or a
    terminal's own directory, in one `op::Read` of a regular file, dropped past
    `file::FILE_BYTES` and parsed where it arrives as every configuration file is; a
    host is handed the reader to launch, draft, resume and answer `Account::Configuration`
    with (`local::Aside`), so it reads a root only on its front end's turn. A root refused
    or out of reach for it is said as such, never as a file that cannot be used
    (`config::workspace::Got`).
  - **The scratch place** reads no repository (`skyhook_root::Root::scratch`).
- `skyhook-link` (`link`): both ends of the [link](remote-transport-and-shims.md#links) between
  a server and the peers that connect out to it: a peer's key pair, the handshake that
  authenticates each of its WebSocket connections, and the control connection on which a server
  asks a peer for byte streams and a peer tells the server how loaded its host is. It links only the worker, `config` and `base`, so a peer carries
  no session code.
- `skyhook-tools` (`tools`): the target tools as specs: each tool's schemas, its admission, the
  paths it resolves, the one operation it builds and how it renders that operation's events and
  end into its result, with argument validation, output captures and the one renderer of
  diagnostics, and where a call runs. It starts no operation and touches no machine. For a
  browser its diagnostics and their renderer, output presentation and where a call runs build;
  the tools, their arguments and their output plumbing do not.
- `skyhook-schema` (`schema`): the proc macro that builds the session journal's schema image at
  compile time.
- `skyhook-display` (`display`): the display interface as data both of its ends share: a
  session's records and the folds of them into what a viewer observes, an agent's status as
  its pending prompts, owner job, turn and unfinished work leave it (`AgentDisplayState`),
  the time on that turn or owner job (`ObservationSnapshot::agent_timing`),
  the model-facing message and request types those records hold, job views, what every front
  end shows of a tool call
  (its summary, its arguments, what its output shows and in what order, how deep the jobs its
  script issued show under it, and the words that head its arguments and its output) and how it
  shows reasoning (a part per section, inline or folded under its title), capabilities and
  permissions, the operations a front end sends with the reply each names, the catalog, the wire and its codec,
  and the client of sessions served at the other end of a connection: what the server and
  every front end share, and nothing only one front end uses. It performs nothing: how
  an operation is performed is the host's (`Perform`), and the remote client hands the work of
  its connection to its host to run. It builds for a browser whole, runtime code there kept
  out by target, and links `base`, `media`, the configuration crate, `tools` and what `root`
  answers.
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
  applications. Its binary embeds the web client.
- `skyhook-web` (`web`): the web client, a Leptos page rendered in the browser. It links the
  display crate and what that links, never the library. Its page builds for a browser alone:
  Trunk builds it into `target/web`, with its stylesheets (each component's beside it, and each
  screen's layout beside its page, joined as one), its fonts, and the editor and the
  highlighter bundled from npm, the code they share and each language's grammar a module of
  its own, all of which the server embeds. Its logic that needs no browser is in modules of their
  own, which build on any target and are tested natively: a configuration entry's setting rows
  drawn from the served schema (`settings`), a table's order by typed keys (`table`), Markdown
  as nodes with links resolved and images shown as the reader says (`markdown`), what a
  session's row and a host's load say and the trend of a host's load the page keeps
  (`listing`), and what a person chose
  of a new session, kept as its draft's catalog changes (`draft`), what the account settings say of accounts and sign-ins and offer an
  admin on each account (`accounts`), the configuration's entries of a kind as a list shows
  them, all it is served or the account's own, each by whose the server says it is
  (`entries::Owner`, the one rule a list of machines keeps too), and the drafts of entries and
  values (`entries`), each change keyed by row and saved over the revision first edited.
  A save answers only its draft in its layer. It advances the revision under later typing,
  even typing back to the old value, and stands as read until the subscription catches up.
  The machine editor shows machine-specific servers only for enrolled hosts and excludes
  layers in which that name selects another host or is unavailable (`hosts::shadowed`).
  The page also holds what a person
  changed of a machine's general settings, which a save sends alone (`hosts`), a layer's skills
  as a tree with why discovery skipped a directory, names typed for it parsed by the server's
  own rule, and the files open, each kept while it holds typing, a save or a refusal, each
  answer finding only the file it was asked for (`skills`), what a session's conversation
  shows of an agent: its transcript as the pages read it and the observation's updates extend
  it, folded with what streams into messages, reasoning's parts, runs of tool rows or job
  events and failures, each script's calls held apart under its row a page at a time as the job's children
  are read and as it makes them, its chat fold, and the approvals and questions it asks as their
  cards show them (`conversation`), and what the panes beside it say of the session's agents,
  jobs, requests and product pages, with job rows read without their children and the lists
  paged in the order requested. A row the session moves keeps its place. Each page, the
  first or a replacement as well as a continuation, takes the latest change to each row
  while it was read. New rows lead a newest-first list; in another order the list is read
  again if the page did not place them. Jobs and requests continue from the key and sort
  value the index read, even if the row now shown has moved or was already held.
  The conversation and Jobs display the same tool details. The browser keeps values typed
  for its field and table views, separating source and command streams by the display crate's
  hints. Copying as JSON uses the original arguments or the received job view,
  not the rendered fields.
  The panes also show the workspace: the tree marked as it
  differs and where Git ignores an entry, the diffs a hunk at a time, each change with the
  unchanged lines around it, a file's "more" asking for more of that file alone, and the files open in the editor, which
  one rule for open files shares with the settings' editor: each saved over what it read, kept
  while it holds typing, and read again once nothing typed in it would be read over
  (`workbench`, `opens`). The editor keeps each line ending through edits and undo, using
  the first ending for new breaks or LF if there was none. Loading or extending a file adds
  nothing to the editor's undo history.
  On reconnect the browser subscribes to the differences before refreshing open files and
  directory listings, so a change during the refresh is followed too.
  A session's screen joins the session, begins and observes it, reads
  the watched agent's last page and folds each update, answering each read of an earlier page
  or of a script's calls beside the fold, never holding an update while a read is answered;
  once its stream ends lagged it observes the session again, replacing the observation it
  holds and keeping the transcript, whose missed records it reads forward from where it ends.
  The screen keeps the transcript windows it has visited and extends them with the session's
  records. Only the watched agent streams responses. Switching changes the agent and its
  transcript together, once that window is ready. Each agent keeps its reading positions
  and open rows. Jobs the old observation held for those windows and the new one no longer
  holds are read together by ID, without rereading their transcript pages.
  Its panes follow on the viewer it is joined by, and what they read beside the observation
  they read again, as far as they had read, each time it is observed again; what they read of
  the session's root they read again each time the root can be read again, and hold what was
  shown while it cannot. A screen's requests run under the screen and are dropped with it, so
  no answer touches what a screen held once it is gone (`page::Tasks`); what a session's visit
  holds, such as its open files, it asks for under the visit, so leaving a view loses no
  answer. A visit that asks to delete its chat or session waits for the answer even if its
  row leaves the list first. Only a successful answer takes that visit back to its list.
  The signed-in tab keeps only the selected agent and unfinished work by session:
  the composer draft, refused messages, pending submissions and attachment reads, and
  edited files with the versions they were read from. Subscriptions and transcript windows
  end with the visit. A submission already made, including a save or cancellation, keeps
  its original viewer until it answers. An image a session's screen shows, one the session
  holds or a file its text names, is read once while the screen shows the session, a file
  through the viewer's file reads, and drawn from the page's memory after.
  Navigating away closes the display connection even if the browser keeps the page in
  its back/forward cache. The same connection loop waits for the page to return, leaving
  the signed-in frame mounted. On load, on return or after losing its display connection
  the page immediately checks the sign-in over HTTP. A change of role updates the
  same frame. A different account (by name and creation time) gets a fresh frame and
  connection, without the previous account's work. The page opens the WebSocket as soon
  as the check succeeds. Failed attempts back off exponentially, retrying over HTTP first
  because repeated failed WebSocket handshakes can delay the browser's next connection
  even across a reload.
  When the server speaks another protocol or serves another build, the page reloads
  automatically only if its draft and editor owners report no unfinished work and the
  tab can guard against a reload loop. Otherwise the frame stays mounted, disconnected,
  with local work available to copy before a manual reload.
  The machines screen offers an out-of-date daemon's replacement only for a platform
  the server carries. Install commands use the configured public URL or a concrete
  listener address, falling back to the page's base for a wildcard listener.
  What a screen shows of the server it holds by subscription, each as its query
  asks: the first answer, then what is pushed, applied by the display crate's own `apply`;
  made again when its query changes or the connection is opened again, the rows it held shown
  meanwhile, and dropped as the screen leaves. A list of the newest holds only the first
  rows it asked for (`remote::ListSubscription::apply_newest`). If a row leaves that prefix
  and another may take its place, it keeps the last complete page until a fresh subscription
  replaces it, pinned as on lag. The rows follow the description the schema carries
  (`Decode::describe`): the groups a record's fields belong to, in order and each within the
  group it sits in, which the client shows as a tab for a group the record orders, a fold of
  that tab for one within it, and a fold for any other; a mapping of records drawn as a table of
  its columns whose other settings fall back to the record around it; a text written as words or
  as a long document; the sources a secret may be read from; the product that offers an
  option; and a text or a mapping's names that name a configured model or a target, offered
  the models its configuration subscription holds and the targets and machines it says a
  target of the layer may name, a jump those it may jump through. Its screens compose its
  components, which exist where something is reused or is a shared primitive of the design, one file each under `components/` with the stylesheet that
  owns its classes, each kind of control drawn by one of them and each taking its state from its
  holder; a screen may hold layout of its own. The design canvas is the source of how each
  looks. The editor is loaded on first use and mounted in a shadow root of its own, whose
  styles stay out of the page's. Code is coloured by one highlighter, CodeMirror's grammars and
  one colour style drawn in the page's tokens: the editor colours its text as it is typed, and
  the code block, the one place the page draws code, colours text without an editor, in the
  language its holder knows: a fence's, a file's by its name, or a tool's view's, which the
  tool's hints in the display crate decide for every front end (`Hints::language`). The
  highlighter's module and each grammar load the first time code needs them; until then code
  is plain, and a language with no grammar stays plain.
  The page shows the documentation (`docs/src`) at `/docs`, read signed in beside the rail or
  above a phone's tabs, or signed out under a header leading to the sign-in. Where the page
  and its searchable contents cannot fit side by side, a Contents button switches between
  them without losing the reader's place. The crate's build script reads each page
  `SUMMARY.md` lists with the crate's own `markdown` and `docs`, which it compiles in, its
  links resolved as the docs' and its headings named, and fails on a link that leads to no
  page or heading; the library embeds what it writes: the contents with each page's headings,
  and each page's Markdown. The page converts a page's Markdown with
  the conversion model text uses as it shows it, and indexes every page on its first search;
  nothing of the docs is fetched. How a link resolves, how headings are named and nest, the
  contents tree's open rows and mark (`docs::tree`) and search matching (`docs::search`) are
  the crate's logic, tested natively. A second binary, `skyhook-docs`, is the documentation
  alone, drawn by the same components from the same embedded documentation and coloured by the
  same highlighter: `Trunk.docs.toml` builds it into `target/docs-site` for the path it is
  published at, its page again as `404.html` for a host to serve at any other path.
- `skyhook-shim` (`shim`): the binary a remote target runs. Of the workspace it links only the
  worker and `base`, so the compiler keeps host-only code (the session database, providers, the
  agent runtime, the JavaScript engine, tool schemas and rendering) out of every shim.
- `skyhook-daemon` (`daemon`): the binary a machine runs to connect out to a server, the
  [daemon](remote-transport-and-shims.md#daemon). Of the workspace it links only the link, the
  root, the configuration crate, the worker and `base`, so it carries no host-only code
  either, and no display code. On Linux the daemon owns [automatic updates](../guide/daemon.md#automatic-updates).
  It checks the installed executable against the configured server on each control dial,
  alongside the link handshake, never on stream opens. It hashes the executable once, keeps
  the digest of each verified atomic replacement and uses that digest on the next check.
  A protocol mismatch with a different build installed requests a restart from the runtime
  by exit status 2. A compatible process continues serving until its next normal restart.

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
front end keeps any remembered choices, names the directory the sessions are kept in, and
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
catalog in place of the configuration, the saved sessions, the product's pages of them, and
the opening of one, which says whether anyone attends the session and, for a new one, what it
blocks), and `Viewer`, one viewer of one open session. A request to either is a
type naming its reply (`Operation`, in the display crate), performed by one generic `call`,
which in this process is the operation's own function (the library's `Perform` of it). `Sessions` keeps the sessions opened through it, so a session opened
again is joined, one session with two viewers, and one being shut down or closed is opened
afresh once its viewers have left. What a command decides is decided there, not in the front
end: continuing chooses what the root's turn takes of the front end's model and mode, a
status is journaled or handed back to be shown, and a product's page is read one at a time,
bounded, again once the product's tables are written or a job of the session moves, and pushed
to whoever follows it only once it is another page. Changes while a read waits for its turn
are answered by that read. Those during it prompt another. A subscription that asks to open
the first section takes that choice from the first successful read, reading again for the
records only if there is a section to open. What a session asks whoever attends it, an
approval or an agent's questions, is held there too, one holder for each open session: every
viewer observes the prompts still asked, the first answer any of them sends is the prompt's,
and a later one is refused to its sender alone. With `Approvals::Mode`, an attended session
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

A terminal sends the display protocol version and one product's name as it connects.
The server ignores unknown fields in that greeting so it can still read the version and
product from a newer terminal. A browser sends the display version alone. For either
client, if the versions differ, the server replies with its own version and ends the
connection. The display version covers everything that crosses, including serialized
session records. A change to a database format alone changes nothing on the wire.

A viewer's updates are forwarded with the lag of an in-process stream: a slow connection lags
its own streams and nothing else. What a connection subscribes to (`wire::Subscription`: the
session list, live session activity, the accounts, the hosts, the configuration of a document,
a draft's catalog), and what it subscribes to of one viewer's session
(`wire::ViewerSubscription`: a product's page, how its workspace differs from `HEAD`, and a
job's output), is one more kind of stream: its snapshot is the subscription's reply, and
the stream pushes what changes of it, by the rule its
subject owns (`skyhook_display::Window` for the list, which keeps where the rows its
subscriber holds end and no row; an empty snapshot for live activity; every row the account
lists for the hosts; every entry the account reads for the configuration; for a draft's
catalog or a page, the catalog or the page again once it is another; for the workspace,
`skyhook_display::Differences`, the files
whose difference changed and those no longer changed; for a job's output, the selection read
again each time the job writes or moves, a field's page moving on past each page pushed);
one that lags is pushed a fresh snapshot instead of what it missed (a list read again with
as many rows as its subscriber asked for, including extensions still awaiting an answer,
`Window::resumed`), and one the client lets
go of ends as an observation does. A viewer's subscription
ends as its session closes; where the session is served it holds nothing of the viewer, and
a client's keeps the viewer it was made by, through which it subscribes afresh.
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
How the workspace differs is read again as the session journals a change of files, an
`exec` job ends or a turn completes, by one read at a time for all of a session's
subscriptions (`display::ops::files::Followed`), whose answer each subscription to its diff
takes whose changes came before the read began, and whose failure, the root not answering,
each such subscription takes whatever its diff: they read each change once. The first answer
following a failure is pushed whole, even if unchanged, to clear the failure. A followed job's
output is read in a turn of that one read too, so a session's subscriptions of every kind make
one read of its root at a time.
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
loading, the configuration files, batch jobs, the `auth`, `dump` and `stats` commands, the saved
UI state, termination signals and the embedded shims. It keeps a workspace's sessions in the
workspace's `.skyhook/sessions`, and supplies each launch the user's skills and instruction
file. Its two binaries each dispatch their own
command line, and the security binary adds its options, the name of its settings file
(`security.yaml`), its `runs` command and its look. `runs` prints the product's pages of a
workspace's saved sessions, read through the `Sessions` of the product configured as a batch
job there would be, which launches nothing to read them, with the generic plain-text page
renderer.

Only the terminal reads and writes workspace UI preferences. Its drafts apply remembered
choices over configured defaults; the catalogs themselves have no saved preferences.
A terminal's drafts read one catalog, asked as it starts for a new attended session of its
product in its own place blocking what its command line blocks (`tui::app::Drafts`), and
an open session reads its own, from its viewer's facts. The command line's `--model` or
`--delegation`, and `--mode`, are checked against the drafts' catalog before anything opens,
and name what the first session opens on; later drafts inherit the composer's selection.
A batch job asks the catalog of its new session, nobody attending it, as it opens it, and
checks its `--model` or `--delegation`, and `--mode`, against that. A draft's catalog lists every mode a new session of
its product may start in (`Launch::start_modes`); a session's own lists those its root runs
in (`SessionHandle::modes`), which for a new batch job is the one its opening selected alone.
The session catalog gives each mode's effective root grants under the live ceiling and the
remaining delegation depth. Both clients use those grants and the root's journaled grants to
recognize the same widening as the runtime. The terminal and the web client read one list
of what a session may run on (`Catalog::listed`). A draft retains a selected delegation,
model or mode across catalog changes. Only an absent selection defaults; an unavailable one
waits for restoration or replacement. The web form needs a listed choice and a machine that
accepts starts. A typed workspace pins the selected machine by id, including a default machine;
choosing a different machine clears the path. Both clients and batch jobs use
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
account (`display::Serving`). It keeps the model and mode in
the workspace's state file as an untethered terminal does; the server's catalogs start on
the configured defaults, so the terminal supplies the remembered selections itself.
`auth`, `stats`, `dump config`, `dump skills` and `runs` are one display
call each over a connection `tether::through` opens;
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
for the machine; `auth` acts as the account, and is refused attached. A display connection the
server no longer holds, as one whose peer was revoked meanwhile, is answered with the refusal
before any welcome (`Greeting::Refused`, `display::refuse`).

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

`skyhook-security` (`crates/products/security`) owns its settings (`SecurityConfig`, which a
host stores and hands in; the terminal layers `security.yaml` into it), what one launch chooses
over them (`RunRequest`), its research modes, templates, delegation, tools and report writer.
Configured modes replace same-named built-ins in full. Templates render instructions and a
persona for each agent's capabilities and modes. Model role assignments define the delegation.

A session is the run. A session [extension](embedding.md#products-and-launching-their-sessions)
keeps the research tables beside the journal in `session.db`. Resuming continues the run with
its original worker count and shortlist threshold and refuses overrides. Each embedded mode states
what it cannot work without; a mode the session's modes leave short of it is not offered, and
a configured root mode's lacks are removed from every mode as a block would remove them. Each
time the session opens, the run records what its modes can then work (the phases whose mode
its root is offered, by `Phase::mode`, the one phase-to-mode mapping, and the kinds of location
its probe mode can read), and work they cannot do is not owed, so a session opened read-only
owes what the run does.

The run's `artifacts/` and `reports/` directories live under `.skyhook/sessions/<session>/` in
the root's workspace. They stay on that machine even when a server hosts the journal. The
[security guide](../guide/security.md) describes the research
behaviour. This section says what the store records, what is derived from it and who may write
it; each table and derivation is documented where it is defined, in
`crates/products/security/src/store`.

**Recorded.** The store is one graph and one audit log.

- Every object is a `node` of one kind (component, path, state, premise, flaw, candidate,
  finding) with a title, a body and a detail row of its kind sharing its id. A `location` (a
  code region, an address range of a binary image, or an operation of a named interface) has
  the same shape. Edges join detail rows. A path's steps, a candidate's chain of flaws, whose
  first is its root, and a candidate's actions are ordered lists, each set whole. Each state
  check replaces its current set of premises; earlier events still name their own premises.
  An edit leaves omitted fields alone and can clear a premise's location or a flaw's CWE.
- A duplicate of any kind but a finding merges into a live node of its kind. `merged_into` is
  one hop and a merge repoints the duplicate's edges to the survivor, so readers never resolve
  merges; a merged path keeps its steps, and a merged candidate its chain and actions, as
  history. An id argument naming a merged node resolves to the survivor at the boundary.
- A node recorded in error is retracted rather than deleted: a path is unswept, swept or
  retracted, and a state or component recorded or retracted. Nothing derived reads a retracted
  node, and setting its status back restores it. An input state's location stays reserved even
  when retracted. A duplicate create reports the existing state and whether the supplied fields
  differ, without writing an event or changing the record.
- A file or interface has one owner. Naming it on another component transfers it, and both
  components' histories name the item and its previous and new owners. Each item keeps the
  event that assigned it. Each state access keeps the event that recorded it; a state merge
  records the accesses it gives the survivor. Marking a component `inventoried` records
  that event as its inventory look.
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
  begin returns that task. An attempt is recorded at task start and survives interruption
  and resume. A task is live while its job is. Its work is done only when the subject no
  longer owes the phase. A launch that ends before task start counts only in that scheduler
  invocation, not in the stored task history or the Research tab.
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
same facts as a page of typed blocks, which the host lays out. Exhaustion is incomplete work,
not a completed stage. A plan with no queued work can still have running or exhausted work,
questions awaiting the user or uncovered interfaces. The page and host state share
one read of the facts, even when both ask at once. A research write or a change in the state
of a task's job calls for a fresh read, which need not wait for the old one to finish.
Each live refresh reads one committed snapshot, from the facts and counts through the
last open detail. A change during the read prompts another refresh rather than changing
part of the page. Until the research or its tasks move, opening or sorting a section can
reuse the others from the last page. The page carries when the session was opened as a
moment. Each front end paints how long ago that was from its own clock, so no minute
passing changes the page. An agent with tasks is told of others' changes
to its subjects as a host event: one bounded digest for each changed subject, of the events of
the bearing relation after the task began and after the agent's cursor, leaving out those the
agent or one beneath it recorded. Nothing is stored for this: the subscription is the task log.
Beginning a task returns the same digests for each subject a task of that phase worked before.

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
| `http::web` | The web client: the files a build of it staged (`WebClient`, embedded by the binary in a release build and read from `target/web` as a debug one starts), its build, a digest of those files taken once, and the page every path outside the server's own answers, its base and build written in as the server starts. Its files are served under `assets/{build}/`, kept by browsers for good; the page and every file carry the content security policy that lets the page load and connect to nothing but the server. The display endpoint tells each signed-in front end it welcomes this build. |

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
that workspace's file once through the front end's `Aside` (`Viewing::workspace`). The one
reader of it is the library's (`config::workspace::laid`): it judges every key it reads, the
`targets`, `mcp` and modes on either root. `Configs::effective` lays the modes over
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
changes rows reads, for the accounts some subscription follows alone, each row it changes
as it begins and as it leaves it (`index::Watching`), and pushes the changes once it has
committed, before the next turn begins (`Database::write_told`). Rows change as a session is
created or deleted, as what the list row of one open shows beside its counters changes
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
name alone where that row does not decode by itself, a target as the `targets` tool shows
it, reads a delegation as the models and delegations of the account's providers and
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
(`Notices::redraft`), it asks the draft again and pushes the answer, a catalog or the
refusal an opening would get, only where it is another (`local::DraftSubscription`). The
terminal follows its drafts' catalog by this subscription. A draft's catalog names the providers
that sign in and keep no login, where its host follows its providers' sign-ins, a fact the
store that keeps each provider's login states (`LoginStore::followed`): the server's does, so
its drafts follow each sign-in, and a configuration file's does not (`Config::signed_out`,
beside `Offered`). A picker lists no model of one, nor a delegation that runs on one
(`Catalog::lists`); the catalog still offers every configured model. A signed-out provider
can still be selected explicitly, by the terminal's preferences or by configuration, and
fails at its first request. What agents are offered is not narrowed. A form preselects the
launch's choice if listed, then the default model, then the first listed model, or nothing
if none is listed (`DraftCatalog::preselected`).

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
signed-in front end's connection, where no loopback listens. The untethered command line
runs both halves in one process. The task waits for the return only from the account that
began the sign-in. A sign-in begun again for an entry replaces the one under
way, dropping its task; one that ends leaves its failure, or nothing once its login is kept.
After committing a change or deletion of a provider entry, `config::Configs` forgets its
sign-in before the next turn begins. The turn that keeps a login checks,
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
that is not an admin. Both interfaces also support signing out.

A connection takes its account's entry in the server (its open sessions, and the token the
account's deletion cancels) in a turn at the system store that finds its sign-in standing, or
its client enrolled, and makes the account's sessions directory in that turn; the turn
deleting the account is either after it, and ends the connection, or before it, and the
connection is refused. A new session the store refuses to index as it opens is shut down and
removed, journal and files.

For the machine place nothing is narrowed: the session's tools run on the machine, with the
approvals the product left (`Approvals::Mode`), and its targets and MCP servers but the central
ones start there. Its root is `Root::Remote` with the server's connector (`Links::root`), bound to
the machine by id. Opening or resuming one checks the machine against `Links::usable`, the
one answer to which machines an account may use; anything else is refused as a machine that
does not exist, and a new session on one that is revoked, out of date or offline is refused
at once. The workspace is
the machine's to resolve: its daemon serves the stream in it, one written from `~` or a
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
order, one more than the page holds telling whether another follows. A list filtered to
one host, which narrows its rows and not its counts, reads that host's sessions from the
host's own index (`session_machine_account` by account and machine, `session_client_root`
by client). For a bounded host page the index sorts the keys first and reads the details of
only the page and its lookahead. A list filtered to a session reads that row by its id.
Every listing and lookup of the index, a page and `kept` alike, a resume's lookup
(`index::find`, by `Scope::looked_up`, which a terminal's narrowing leaves to
`Front::resumed` so it can say where a session is rooted) too, reads by one rule
(`index::Scope`): the account's sessions, not being deleted, of the products the server
hosts, and for a connection narrowed (`index::Narrowed`), for a terminal its client's in its
directory, of its product, and for an attached command line its product's on its machine,
read from the account's index of its sessions on machines, each named in the SQL. A list may
filter to one workspace of a machine (`OnHost::Workspace`), read from the same index. Each order has an index within an account, and each again within a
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
matches in any ASCII case (`instr` on the title and on the first prompt). A search or a
narrowed connection groups the matches once for all counts. A deleted root counts towards
its state but not towards any host or the scratch place.
The workspaces an account last worked in on a machine
are read from that account's sessions there alone (`session_machine` keeps each session's
account, held to the session's by a foreign key, indexed with the machine and the
workspace), a page at a time: each page groups those sessions once by workspace, in the
index's order, for both the page and the count of every workspace. Workspaces sort by newest
session creation first, ties by which session was recorded later. `session.recorded` keeps
that order through a table rebuild and gives the page cursor its second key. A row
is held here while its session is open in the account's `OpenSessions`, and free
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
(`link::peer::Kept::of`). It reads of its account what its sessions launch with, the
configuration of its product, composed for its machine (`Viewing::rooted_on`), and the skills
(`Account::Configuration`, `Account::Skills`), and acts as it in
nothing: logins and sign-ins, and the subscriptions to accounts, the configuration and hosts,
are answered as a host keeping no account answers them (`Viewing::holder`, which every sign-in
reads through `Front::signs_in`). The adapter between the WebSocket and `display::serve` is the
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

An `HttpProvider` context fits each image a request references to its profile's limits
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
   response ended (an answer, tool use, or a cut). Item positions must be unique in the response,
   and block positions within each item. Only a completion built for tool use carries tool calls,
   so nothing else can authorize execution. `LiveResponse` gives the runtime and
   observers the same provisional view of the deltas until the end arrives. Observers then see
   each response settle as committed or failed, keyed by the journal sequence it produced.
   An interrupted stream journals its last valid usage snapshot with the attempt's
   interruption, including when cancellation of a child's owning job ends its turn.
3. Only an accepted response becomes model-visible history. Its message, usage, and outcome
   commit together before tool dispatch. The response's calls are then planned concurrently and
   their jobs created together, in call order, in one commit: after a crash either every job of
   the response exists or none does, and a call that fails planning settles without a job and
   without affecting its siblings. Each tool result commits as its call finishes; request
   projection merges results back into the original call order. If a job finished before a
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
a session read lifecycles from those rows rather than deriving them again. Statistics count
requests in one pass, attributing their usage to the agent that made them and the model their
context named, even after a model change.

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
output schemas, and a unit registration completes its job without a result. Registry metadata
also supplies compact result documentation to the model and JavaScript runtime. Both call
paths use the same executor, capability checks, authorization coordinator, and job supervision
rather than separate tool implementations. A registration admits a call once, before
authorization, turning its parsed input into the call it runs. Only model arguments get a
lossless repair, kept only if the whole call validates.
A JSON object or array sent as text stays text if any object in it repeats a key. Programs
must supply the declared types. Without read, `write` requires string `content` and offers no
copy source, and `fetch` offers no file body. With `targets`, workspace tools can select an
execution target, including the destination of `write`, `replace` and `remove`. A copy selects
its source independently; each selection defaults to the caller's location.
Only a target tool's call names path arguments.
These resolve in place where it runs; an admitted call also carries the permissions its input
derives, so an inadmissible call never asks for approval. Presentation and scripts read the
result schema offered to the caller unless admission chooses one for the particular action,
which tool descriptions leave out. A target's paths are `skyhook_base::path::TargetPath` text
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
A job is pending until its call's last approval passes, and only then runs. A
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
declares reads back without its declaration.

The executor coordinates host-owned jobs and their persistence. A job's lifecycle (queued,
pending, running, waiting for input, finished), its startup lease and its single
completion owner live in `job/lifecycle.rs` and `job/supervisor.rs`. A tool's placement says
where its calls run. A host tool's calls run in the session's own process, on no machine: they
name no paths to resolve. `targets` lists the registry without connecting, using the operating
system the root reported when the tools were prepared. `target_add` checks the definition before
approval and the route against the current registry when committing it. An MCP tool is a host
tool: its call goes to the session's connection to its server, which runs on the root, or for a
central server in the session's process, whichever target the caller works on. Any other tool's calls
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
(`file_set`, `file_set_path`), and every read of the session's changes, its Edits and the
paths its Changes diff, reads a job's through it; a change by the host or a viewer names its
own. A call records them however it ends, unless its end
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
same rule, once the root answers or the call fails, and a viewer's saves (`RootFiles::save`)
as the viewer's; a save
of the bytes the file was expected to hold, which proves it unchanged, records none. The
record is for viewers, but for what a person saved, which the root agent is told. Which
saves it was not told of is read from the journal alone: those after the latest message
that told it of saves (`AgentStates::untold`, from the latest save and that message, each
read by index as the session opens and moved by its records). The delivery before the
root's next request tells it each path they saved once, in path order (`JobEvent::Edited`);
a save since makes that delivery stale, as a host event does, and a delivery at any other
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
compact document with its large parts in captures (`job/output/saved.rs`), and read back through
bounded streaming readers, which the tools crate's JSON detection builds (`skyhook_tools::output::json`). The large parts are written before the finish,
staged: no reader lists them until the finish that references them commits, so that transaction
stays small whatever the result's size. A finish that prepares its output again, as a stale
finish retries, replaces what it staged before at the same field, and opening a session removes
those a finish never committed. A capture's rows name their bytes by SHA-256, and the journal
keeps each distinct chunk's bytes once, while a row names them. A capture's rows hold at most
4 MiB. Past that the bytes are in a spill file (`session::db::output::CaptureBytes`).
The session host reads a field it spilled through the same reader as rows. An unreadable
file is that field's loss alone: the snapshot (`job/output/saved.rs`) marks the field
unreadable, and a read that needs it fails as saved output no longer available.

A command's stream or a text file snapshot is spilled on the job's target. For `read`, the
4 MiB threshold applies to the bytes read, not the file's size when opened. The target
holds the prefix until it knows whether to send the whole text or spill. For a large read
it validates, counts and stages the same bytes in one pass and sends only the preview
prefix and counts. Images still go to the host for bounded decoding. A later
page reads the spill from its first requested line, never reopening the source. A read that
needs the field whole installs its bytes as the field's value (`job/output/files.rs`).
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

The `script` tool's runtime lives in `tool/javascript`. It accepts up to 16 MiB of submitted
JavaScript because the entire body is wrapped and compiled as one module. This source limit
is separate from the memory used to run it. Each script runs in a fresh V8 isolate on a thread of
its own, started from a per-process snapshot of the embedded runtime modules
(`tool/javascript/js`), so one snapshot serves every mode: the runtime's `install` receives the
mode's tools. The isolate's heap and its ArrayBuffer storage are each limited to 512 MiB; reaching
the heap limit ends the script, and neither limit caps Rust-side bridge or job memory.
`engine.rs` owns the V8 platform, the snapshot and the memory limits, `isolate.rs` the script's
isolate and event loop, and `runtime.rs` supplies its tool calls and console. The web globals rest on host functions: V8's own UTF-8 and serialization for text coding
and `structuredClone`, and the `url` crate's WHATWG parser and form encoding for `URL` and
`URLSearchParams`. Sleeps and timers share the isolate's queue of deadlines. A delay beyond the
host clock's range fails at the call. Pending timers do not keep the script alive.
The submitted body is compiled as its own module, so failure reports keep only
its frames. Calls the script left unawaited are aborted when it ends; on cancellation, the calls
in flight are driven to their end first. One conversion turns tool arguments and returned values
into JSON at the host boundary (`bridge.rs`), where the host fills a response's declared absent
fields with `null` from the schema its job stores. A whole inspection follows the inspected
job's result schema, not the listing's; a page carries no such result. A field whose schema declares what its absence
stands for (`x-skyhook-absent`) is not filled: the script reads that value from a non-enumerable
member, so the response's JSON still leaves it out. A field declares it with a shared transform
(`skyhook_tools::schema::Absence`, or one of its own for a value of its type); input schemas drop
the keyword, so a type that is also a tool's arguments declares it only as a result.

A notification budgets the job views the parent will actually read, including questions,
partial captures and diagnostics rendered for that parent. Each view travels with the claim
for the outcome or question it presents; a stale batch is prepared again, not acknowledged.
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

| Database | `application_id` | First `user_version` |
| --- | --- | --- |
| Server `system.db` | `0x53485359` (`SHSY`) | 1 |
| `session.db`, every product | `0x53484A52` (`SHJR`) | 1 |

The two formats advance independently, one integer at a time. New files start at the current
format. Existing files must be of the right kind and a supported format. A session's singleton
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
`SessionStore::discover` to find sessions awaiting upgrade. The server keeps its own index:
`SessionStore::summary` and `found` require the current format, as do archive, statistics and
product inspection. None of these reads upgrades a file. An inspector keeping a connection
checks the format in each new snapshot: another process can upgrade between reads.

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
  lost session or an extra deletion mark. Keep workspace order, document revisions,
  configuration entry ids and order, grants and login associations.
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
- Preserve product history in its own event order. Security's `event_work`, `event_bearing`,
  ownership and merges cannot be inferred from the current graph. The phases and probes
  offered on open are not historical run options.
- Account for opaque encodings too: provider replay and logins, tool and response schemas,
  saved output as seen by the model and the exact bytes hashed for shared content.

Starting with the first production migration, retain a frozen fixture of each supported source
layout with data. Test upgrades from those fixtures, not fresh databases with their numbers
changed. Compare discovery, resume, reads and continued writes with a fresh database and
check rollback and retry after a step fails.

## Session core and transaction boundaries

Each durable session is one SQLite database, `session.db`, holding the append-only, normalized
event ledger beside its blobs, saved job results and captures of at most 4 MiB each (a larger
field is a [spill file](../reference/job-output.md#spill-files), which a session never needs to
open, resume or replay); `schema/src/session.sql`
documents the tables and the few JSON columns, and sets the format the journal's identity
carries. The `schema` proc macro runs that DDL
in an in-memory database at compile time and embeds the serialized result: creating a session
writes those bytes to a new `session.db` file, creates any product tables and fills the
dictionaries, whose rows come from Rust enums. Closing any descriptor of a file releases every POSIX lock the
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
end, so a process that stops first still leaves it cancelled; it holds
until input starts the job again. An interrupt, an abandonment or a close records no
cancellation: what it requests of a finished
job in a tree it cancels ends no invocation, so it takes nothing from what `continue` restarts.

### Log and reads

The ledger is only appended to: the store's writer offers no update or delete of a ledger or
dictionary row. Decoding a record rejects rows of the wrong event kind or message role,
whether read alone, in a page or in the archive.
A write the journal cannot take stops the session as a crash does. Ordinary commits do not
sync the log; the core syncs it once per group of commands. SQLite's automatic checkpoint copies
the log into the database as it grows, and the last connection to close copies and removes it.
A pooled read shares its snapshot with reads nested inside it and releases it when the
outer read ends. Overlapping snapshots can keep SQLite from reusing the start of the log
even as checkpoints make progress, so the log can grow across many short reads. A writer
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
A failed journal replaces the core's state with what reopening shows, which no update carries,
so a viewer's stream ends there as lagged rather than yield the failed phase: a host holds what
a fresh observation does by observing again as it does for any lag, never by knowing the phase.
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
