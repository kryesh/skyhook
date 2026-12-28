# Embedding

The `skyhook` crate is the Rust library. Hosts supply configuration,
a root, the directory sessions are kept in, skills, the user's instructions, model
selection, and interaction handlers rather than depending on terminal UI
state. See [library architecture](architecture.md) for responsibility boundaries and the internal
request lifecycle. What a session records and a front end reads of it, its identifiers
(`skyhook_display::identity`), messages, jobs and capabilities among them, comes from
`skyhook-display`. The tools' vocabulary, such as diagnostics and execution locations, comes from
`skyhook-tools`, the YAML reader, target names and a configuration file's targets from
`skyhook-config`, types the library shares with the remote shim, such as operations and
credentials, from `skyhook-worker`, and the primitives every crate shares, generic ones such as
`enums::NamedEnum` and `bounded::Bounded` and the facts of a target's work such as job identifiers,
from `skyhook-base`; a host depends on them beside `skyhook`.

## Configuration

`skyhook::config::Config` is the configuration: public sections a host parses or builds, then
seals with `into_runtime()`. The library reads no configuration file of the host's; where a
configuration comes from is the host's own. The one file it reads is the configuration file a
root on another machine was given, and only its `targets`, through that root (see
[the session's root](#the-sessions-root)).

- `Config::from_yaml(text)` parses one document the host holds and refuses every bad value
  in it, each at its line and column. Each section also parses on its own
  (`RawProviderConfig`, `Mode`, `TargetConfig`, `McpServerConfig`) with
  `skyhook_config::yaml::parse`.
- A host that layers documents reads each with `skyhook_config::yaml::read(text, file)` into a tree
  of nodes that remember where they were written, overlays them in order on a
  `skyhook::config::layer::Merged`, each as `Written` by a `Layer` (`System`, whose entries
  someone other than the session's user controls, or `User`; a host whose documents are all its
  user's writes each as `User`), and decodes the result with its `decode`, which reports each
  refusal at the file, line and column of the value it refuses. An entry of a top-level map of
  named entries, which the schema's type says (`skyhook_base::decode::named_keys`), comes whole
  from the last document that defines it, and any other top-level value is replaced; `config`
  decodes the configuration with each provider and target given the layer that wrote it, and
  refuses one no layer is recorded as writing rather than give it a layer, which a
  target's `Source` carries into the session as `Source::Host(layer)` (a target of the
  configuration file a root was given is `Source::RootFile`, and one `target_add` makes is
  `Source::Session`). A configuration document's target names no machine. A target of the
  `System` layer whose route passes through one from anywhere else is no part of a session.
  A target decoded within a value bound to a machine names that machine
  (`TargetEntry::reader`), and its password, where it names a source, is handed only to a
  connection that machine starts; a session leaves out a target it would not be handed.
  The check is the host's: `Config::refusals` is what `from_yaml` checks, and takes
  the host capabilities a product declares. `decode` also takes a `Reach`: `Process` for a
  document the host's own, `Document` for one whose author may not have the host read
  anything for it, where a credential that names an environment variable, a file or a
  command is refused and only a literal value is admitted, but within a value the decode is
  told is bound to a machine (`Merged::bind`, `skyhook_base::decode::Bound`): one that machine
  alone reads, as it reads its own. `skyhook::config::process` decodes one tree the same way.
- Every type a document decodes as also describes what a document may write for it
  (`skyhook_base::decode::Decode::describe`, under a `Reach`), for a form to be drawn from: each
  field with its label and group, whether it may be left out and what it then takes, whether
  null is a choice of its own rather than the same as leaving it out, and where it applies; a
  text, or the names of a mapping, that names a configured model, a target, or a target to
  jump through (`Shape::Names`);
  and a tag's variant by its words and, where a table or a title names it, a word (`short`). A
  provider entry is described per dialect: its `base_url` the dialect's own service, or
  required where there is none; each setting under the codecs that dialect speaks and carry it,
  a required one as given on the entry or on each model; and its `api_key` under the dialects
  that take one. A credential lists the sources its `Reach` admits (`Sources`); `Shape::bind`
  marks them admitted only in a value bound to a machine its writer owns.
- `Config::builder()` builds one in code from `Config::default()`, what an empty document
  configures. It declares the named entries (`provider`, `mode`, `target`) and selects among
  them (`default_model`, `default_mode`); `build()` refuses what a document of it and sealing
  would. Every other
  setting (`mcp`, `max_child_depth`) is a public field.
- `Config::validate()` runs the same checks on a configuration a host edited or merged.
  `Config::defaults()` is sealing's check of `default_mode` and `default_model` alone, which
  a host that keeps the configuration its products launch from runs where it is changed.

The mode and model new sessions start with are checked when the configuration is sealed, not
when a document is parsed, so a host may declare the mode or configure the model a document
names before it seals.

```rust,ignore
use skyhook::config::{Config, mode::Instructions};
use skyhook::provider::dialect::RawProviderConfig;
use skyhook_config::yaml::parse;
use skyhook_display::config::mode::Mode;

let local: RawProviderConfig = parse(
    "{dialect: compatible, codec: chat_completions, base_url: 'http://127.0.0.1:8080/v1', \
     models: {main: {model: served-name, max_context: 128000, max_output: 4096}}}",
)?;
let review: Mode<Instructions> = parse("{capabilities: [read]}")?;
let mut config = Config::builder()
    .provider("local".parse()?, local)
    .mode("review".parse()?, review)
    .default_model("local/main".parse()?)
    .build()?;
config.max_child_depth = 2;
let runtime = config.into_runtime()?;
```

A provider entry's public `home` (`ConfigHome`) says where it was defined, and so where the
login a dialect that signs in keeps is kept: `File(path)` keeps it in private files in
`credentials/` beside that file and names the file in login hints; `Store(store)` keeps it in
a store the host provides, a `provider::dialect::LoginStore` (`saved` reads a provider's login
under its turn and creates nothing, `open` takes the turn for a login about to save one, and a
`LoginTurn` saves the login as the dialect wrote it, which only the dialect reads; `remedy`
says what a person does about a missing login); `Unfiled`, what parsing and building leave,
keeps none, so such a provider fails as having nowhere to keep a login. Nothing consults the
user's own Skyhook directory: a host that has one names it with `File`, and a host that lays
documents of several owners over each other sets each entry's home to its own owner's store. An MCP server's relative `cwd` resolves against the directory of the
file its node was read from, and stays as written for a document read without one, which
names a directory within the session's workspace on its root.

Before sealing a `Config`, hosts can assign the public `default_model: Option<ModelRef>`, which
`into_runtime()` validates, and set `delegations` and `default_delegation`, which
`into_runtime()` offers by `Config::offered_delegations`: what names a model that is not
configured is left out, and each `LeftOut` it leaves is a warning `HarnessConfig::configured`
gives every session it opens. Edits affect the new runtime generation only, not previously
sealed configurations.

## Products and launching their sessions

A product is a library on `skyhook` alone. It implements `skyhook::product::Product` with two
types of its own beside the shared configuration, the `tables` of its sessions (see below;
the journal's alone unless it keeps tables of its own), and a `Profile`, what it is to every
host and front end: the `HostName` its sessions are tagged with, display name, a `RootMode`
(`Switchable`, or `Fixed` to run the root in the configured default mode alone, the one mode
its front ends are offered), its `Rooting`
(`Workspace`, rooted in a front end's own directory or on a machine, or `Scratch`, needing no
workspace and rooted in its host's scratch place), the `HostCapabilityDeclaration`s its
modes grant, which every session the product opens declares, and what its root cannot run
without (`required`, a `Requires` of clauses each met by any one of its capabilities): a
command line's block that names any of it is refused for it (`Profile::blocks`), and so is a
draft, a new session or a reopen whose root's grant lacks any of it, whatever withdrew it
(`Refusal::Required`), the `badge` a front end tags it and its sessions with, a short label in
a `BadgeTone` (none for a product shown as no other's), its `Presentation`: `Workbench`,
its sessions shown with their agents, jobs and files, or `Chat`, the conversation alone, and
its own `delegation`, where it makes one of its settings (`OwnDelegation`: the delegation's
name and the section of its settings that is its table, the delegation itself made by
`Settings::delegation`). A
front end tells a chat product by its presentation, never by where it is rooted. A host offers
and opens a product only in a kind of place its `Rooting` names.
`skyhook::product::Skyhook` is the plain coding-agent product. Any
host can serve it.

- `Settings` (`skyhook::product::Settings`) is what a host stores for the product. It decodes
  from a document as `Config` does, its top-level maps layering by name, and refuses what its
  parts say of each other (`check`), so a host keeps the documents wherever it likes, layers
  them with `skyhook::config::layer` and hands in the decoded value. `WRITER` is the least
  trusted `skyhook_base::decode::Layer` that writes them, `User` unless the product says `System`; a host
  that layers documents of differing trust refuses them in any layer after it. A product with
  none uses `NoSettings`.
- `Launch` is what one launch chooses beside the settings, as a command line's flags do.

A host that serves several products holds them without their types: every product is a
`skyhook::product::Hosted`, and `Products::default().with(Skyhook)?.with(...)?` registers them
by host name, refusing a name given twice; a product registers only if its `Launch` has a
`Default`. `Products::get` answers the product of a name, or `Unhosted`, which names it and
every product hosted. A hosted product tells its `profile` and `schema`,
the sections of its settings that layer by name (`named`), the least trusted layer that
writes them (`writer`), and whether a merged document decodes as its settings
(`admit`), consulting nothing beyond what they write. On success `admit` returns a
`product::Admitted` with the checked settings. Call it once with `product::Launching`:
the host's `Config`, the sessions directory and the request. It takes the product's
default launch choices and configures it as `launch::configure` does.

A front end opens a product's sessions through `skyhook::launch`:

- `launch::configure(&product, settings, launch, Config, sessions, &ExecutionRequest)` takes the product's settings and this launch's choices with the configuration
  the front end read or built and applies the product's edit. The returned `ConfiguredHost`
  holds the edited `config`, which the host may narrow further before it is admitted, and the
  `product` (`launch::ConfiguredProduct`) the launch carries unchanged. `sessions` is the
  directory the front end keeps the sessions
  in, named here once: the product is told it, and the launch creates and resumes its sessions
  there. The request
  (`launch::request::ExecutionRequest`) names a session to resume.
  The product's `warnings` are what it said of its settings, for the front
  end to show with where it read them.
- `launch::startup::Startup { host, approvals, workspace }` is the product as the
  front end started it, `workspace` being what its workspace's configuration file gives its
  sessions beside the modes laid in its configuration, or why it gives nothing
  (`config::workspace::Workspace`), and `new_session(attendance, &blocked)` the launch of a new
  session; the
  display interface reopens a kept one from it, with the blocks its journal holds. Either
  leaves out of the configuration each mode and MCP server naming a host capability the
  product does not declare, removes what the session blocks from every mode of
  the configuration, then admits the configuration and offers the configured defaults.
  The front end applies any remembered choices against the draft catalog and names the
  model and mode in the opening. Every launch is prepared there, once for each opening;
  a kept session this product cannot open is refused there.
  A `Fixed` root's only mode is the configured default. The host says how the launch's
  sessions are approved (`launch::Approvals`): `Mode`, where each session's
  [approval mode](#what-a-session-asks) decides and a batch job allows every call its capabilities permit, or
  `Policy(policy)`, its own policy alone, which no viewer switches: what it allows runs
  unasked. A policy may also bound what the session's viewers reach outside its root with
  their own file operations (`Policy::viewers`); none bounds them by default.
- `launch::Hosting` is what the front end supplies every session the launch opens; the library
  finds none of it itself. It holds the `root` the root agent works at (see
  [the session's root](#the-sessions-root)), the host's own
  `skills` (`HostSkills`), which the `skill` tool offers under the workspace's, the host's
  `instructions` (`HostInstructions`: `load` reads the user's from the first of some
  directories holding an instruction file, `written` takes the system's and the user's text
  the host keeps), which every agent is given before the workspace's, the shim `catalog`
  remote targets bootstrap with, the
  `spill` directory, if any, for output spilled on the session host, and the
  `machines` (`remote::MachineHost`), if the host links machines a session may use as
  targets: `machines` answers them as definitions of `Endpoint::Daemon` as the session reads its
  targets, the lowest layer beneath the configured ones. Include the root among them where
  its name denotes it, and give its id separately even where another machine has its name.
  `connect` is asked with a `MachineRequest` (a machine's id, the
  workspace to serve and the target's name) for a byte stream to a worker there under
  `RootConnector`'s contract. Without it, a session has no machines as targets. What belongs to the workspace, its instruction file and the `.agents/skills` of
  it and the directories above it, each session reads itself: through its root, with the
  operations its tools run there, and so are the `targets` of the configuration file a root
  was given (`skyhook_root::Root::configured`), which a session takes as a layer over the host's.
- `skyhook::attachment::read_attachment` reads a workspace file as a prompt attachment;
  `skyhook_media::Attachment::of` makes one of a file's bytes a front end already holds,
  by the same rule and within the same limits.

The `Launch` that `Startup::new_session` returns describes what a front end is offered;
with a `Hosting` it is what a session is opened on, through
[the display interface](#the-display-interface): `Sessions::own(product, startup, hosting)`
opens the sessions of `product` (an `Arc<dyn Hosted>`) in the front end's own place, each on a
launch prepared for its opening, as is each catalog a draft of one asks for. An opening says
whether anyone attends the session (`skyhook_display::Attendance`): one someone attends has
viewers who answer what it asks; in a batch job's, which nobody attends, a question is
refused and a call needing approval is allowed under `Approvals::Mode`. A host that serves
several products in several places implements `display::local::Host`, which starts each
session as it opens, the sessions preparing its launch, for an opening that says whether
anyone attends it, from the `Startup` the host gives
(`launch` for a new one, with its hosting, given the product and place as `local::ForLaunch`;
`startup` for a draft's catalog in a place, which reads what `launch` reads of a machine,
its workspace's configuration file among it, before there is a session, and reaches
nothing that would host it; `resume`, asked before every resume whether the session is
open or not, answering with the product, the kind of place, and
the startup and hosting it is opened afresh on if it is closed, `Resumed::Reopened`, or
letting it be joined only while open, `Resumed::Joined` with the reason it is not reopened,
and refusing one it keeps none of as one it never heard of), keeps a new one (`created`), lists those
it keeps (`kept`, each with the product
that created it: every read of saved sessions, their accounting and pages included, is of
these alone) and the directory it keeps them in (`sessions`), may answer a list's page from
an index it keeps of their rows (`page`; without one, each kept session's row is read and
the page is taken from them all), may answer a subscription to a list where it tells what
changes of its rows (`subscribe_list`: a `Listing` of the first page, the changes of its
rows from then on with none the page holds, and how its front end presents a row of a
session it lists; without one, a subscription is its first page alone),
says whether its front end may still act (`admit`, asked before every call),
lists the machines it may root a session on (`machines`, none by default), performs the
account's chores, its provider logins, configuration and skills (`account`, refused by default
with `Refusal::NoAccount`), and is told as each closes, or an opening of one is given up (`closed`),
each row of one open here as it changes (`listed`), and its first prompt as it opens with
one and as it is first sent one (`prompted`). A `skyhook_display::Place` is
`Own`, `Scratch` (the host's own, a directory of the session's own in its process, where
the host decides what the session may reach), or `Machine { machine, workspace }`, whose root
is the host's to supply, such as a `RootConnector` reaching that machine; the catalog names
only the place's kind (`PlaceKind`);
`local::Sessions::hosted(host, products, open)` serves the sessions of `products`, each in
the kind of place it is paired with, reading what is kept of them whether or not its
configuration launches them, and joining the sessions `open` (`local::OpenSessions`) holds, which every
`Sessions` of one host shares. `delete(session)` ends one as deleted, stopping an opening
of it, which publishes nothing, and shutting down and closing an open one; its viewers are
told, and it is not opened there while the `Deleting` it returns is kept, which the host
keeps until it no longer has a record of the session. `end(session, closure)` ends one for
another `skyhook_display::Closure`, after which only the host decides whether it opens again.
`stop(closure)` ends every one as it is called and refuses every open from then on, and
`stopped` waits for every task the owner runs. `delete` and `stop` resolve once what they
ended has closed; the closing is the owner's, whatever becomes of their caller. Where several
reasons end one session, its viewers are told the greatest, as `Closure` orders them: a
deleted session is deleted, whatever else ended it first. No viewer holds a session open,
whatever its place: one nobody views closes once nothing of it runs and no queued input
remains, including input held for a child that has yet to start. A session's root going
away is its host's to tell, with `end`;
`display::Sessions::close` stops every session still open in this process, as the process that
roots them leaves. Each session is created or resumed in a directory
of its own under `sessions`, with the product's factory. A new session's `created` is given
its place as its root settled it, a machine's workspace as the machine resolved it; one whose
`created` is refused is shut down and removed. What the product warned of its settings
(`ConfiguredProduct::warnings`) begins each session's warnings, unless the host takes them to
show itself. A host states whose backends its catalogs disclose by setting
`ConfiguredProduct::backends` (`Backends::All` unless it says otherwise, or `Backends::Of` some
providers) before it prepares a launch (`startup::Startup::new_session`, or
`Startup::reopen` for a kept session).

The `skyhook` and `skyhook-security` binaries are thin front ends over these, in the
`skyhook-apps` package; product options join their shared command line at the root, under
`batch` and for `dump config`. A binary's options give the launch's choices and name the
product's settings file, which the applications discover and layer as they do `config.yaml`.
They keep a workspace's sessions in its `.skyhook/sessions`,
and when they start they read the user's skills with `HostSkills::user()` and load the
user's instruction file from `skyhook_config::paths::user_config_directories()` with
`HostInstructions::load`. `dump skills` lays a workspace's skills over the user's with
`HostSkills::with_workspace`, as a session does.

The extension points are:

- `Product::configure(&self, &mut Config, Settings, Launch, SessionContext<'_>).await` returns
  `Configured`: the product's `warnings` of the settings it was handed, which a host shows
  with where it read them, and an `Arc<dyn SessionFactory>`. It edits the configuration before
  runtime admission (product settings, model defaults, modes, MCP entries), and refuses a
  launch choice the opening does not take, such as one only a new session makes when the
  context resumes one: a host need not have parsed a command line that rules it out. A front
  end that inspects configuration calls it directly and
  serializes the result, as `dump config` does; a session runs with it.
- `Product::fill(&self, &Launch, &mut ScopeForm)` shows what a launch chooses as the values of
  a scope form another host of the product made, such as a server's catalog form: a tethered
  terminal fills it with its command line's options before showing or sending it. A product
  whose form is not made from its launch choices keeps the default, which fills nothing.
- `Product::survey(&self, sessions: &Path, Vec<SessionId>, Disclosed)` returns a `page::Page`
  for the product's own sessions among the supplied IDs. `Disclosed` specifies which records and
  details to include (see [Per-session views and actions](#per-session-views-and-actions)).
  The display interface's `Survey` filters IDs by product and by what the host lists for the
  front end. In contrast, an untethered `skyhook-security runs` calls `survey` directly with
  all workspace IDs from `SessionStore::ids`. The security product lists only its own sessions
  in the current format.
- `Product::report(&self, sessions: &Path, SessionId)` returns a JSON document for one session.
  The product defines the format and its front end renders it. For example,
  `skyhook-security runs SESSION` renders a single run's report. It calls `report` directly
  when untethered and uses the display interface's `Report` otherwise.
  Neither `survey` nor `report` needs configuration or opens a session, so both work even when
  the product can't launch. The plain product uses the default implementations, which reject
  both requests.
- `SessionFactory::form(&self, SessionContext<'_>) -> Option<ScopeForm>` is the scope a new
  session's draft is written with (`skyhook_display::product::form`): choice and integer fields with defaults, and a
  message used when the draft is submitted empty. The terminal shows it at the top of the root's
  conversation beside the composer, sends its values with the first message and freezes it once
  the session starts; a failed start leaves it editable. The values reach `prepare` in the
  context's `Opening::New`, and only values the form offers do: whichever front end sent
  them, a launch refuses answers that do not answer each of its fields in order with one of
  its options or a number in its range, or that answer a product with no form, before it
  prepares anything (`ScopeForm::admit`, which says why as a `form::Mismatch`). A front end
  reads the form from the display interface's catalog, and may check its own values with
  `FieldKind::admits` to point at a field before it sends them. A batch run sends the form as
  the catalog holds it (`ScopeForm::reply`), its values as the command line filled them.
- `SessionFactory::prepare(&self, &mut HarnessConfig, SessionContext<'_>)` returns
  `HookFuture<'_, ()>`: it edits what the session runs with, its prompts, tools and
  `extension` (an `Arc<dyn SessionExtension>`) among them.
  `SessionContext` holds the `sessions` directory the host keeps the launch's sessions in and
  its `Opening`: `New` with the
  form's answers, if any, or `Resume(SessionId)`. A draft calls it on first submission; the host
  sets the configuration's host name and schema to the product's.
- `SessionExtension::opened(&self, &SessionHandle, SessionContext<'_>) -> HookFuture<'_, ()>`
  sets up what the session runs with: a new session's as it is begun; a reopened one's as the
  last step of its activation, before the work of any call, every call waiting for it, while
  calls through the handle the hook is given, or a clone of it, run at once. Associate a session with its product
  resources here, and finish a setup an interruption left undone. A session only viewed never
  runs it, and its product tables refuse every write. A failure refuses the call that ran it (a
  new session's `Begin`, or the call that activated a reopened one, the session then running
  unset), and the next such call runs it again before its work; or the opening that carried a
  new session's first message, which then leaves nothing of the session.
- `SessionExtension::scope(&self, &SessionHandle) -> HookFuture<'_, Option<ScopeForm>>` is the
  scope a session runs under, as the factory's form holding those values. The terminal
  reads it as it begins a session it opens rather than starts from a draft (a resume, or a
  switch to another session) and shows it frozen at the top of the root's conversation. The
  default is none.

Hooks before `opened` create no sessions and write nothing to stdout; a batch run prints the
session ID first.

A host sets `HarnessConfig::schema` to `skyhook::product::schema(&product)` (`Hosted::schema`
for a hosted product). It combines `Product::tables` with the presentation in the product's
profile. `Product::tables` returns a `session::Schema`, by default `Schema::JOURNAL`.
A product with tables of its own returns `Schema::extended(image, seed)`: a `ProductImage`
and a function that fills their dictionaries in a new session (`Seeding::Fill`) and checks
them on opening (`Seeding::Check`).

`ProductImage::layered(name, ddl)` takes a stable name for your family of tables and the DDL
that creates them in a new session. Choose a name distinct from other table families and keep
it as the DDL changes. It is not a revision: all products share one
[session format](architecture.md#database-formats), `Schema::version()`. The DDL runs only
on creation.

Before using product tables the harness checks the session's application, format, host,
public id and table family. `SessionError::Unsupported` distinguishes another application,
format, product or table family (`Foreign`); a public id different from the directory's is
corrupt data.

The harness hands the extension's state and events the tables as an `ExtensionDb` on the
session's own writer and read pool. Tools reach them through `ToolContext::extension()`,
and the extension's terminal hooks through `SessionStore::extension()`. `HookFuture` is a
boxed `Send` future returning `Result<T, skyhook::product::Error>`.

`ExtensionDb::read` and `write` take synchronous closures over `&skyhook::db::Db`. A read
takes one snapshot. On an open session, run read-only work with `ExtensionDb::reading` to
use a pooled reader; outside it, `read` uses the writer's connection. A `write` runs in one
transaction and reports `Unconfirmed` if the commit failed but may have taken effect.
`ExtensionDb::inspect` gives read-only access on a separate connection without opening the
session for writing.

A statement binds, in order, the parameters it names: a value past those is ignored, and a
parameter given no value is NULL. `Db::query` calls your mapper with a borrowed
`skyhook::db::Row` for each result. Read borrowed text or bytes inside the callback.
`Db::select` decodes rows by type (`Selected`) in column order, not by name. For example, a
query selecting an integer followed by text can yield `(i64, String)`. Use `Option<String>`
for nullable text. A text read ends at the first NUL. To preserve embedded NULs in a column
such as `name`, select `CAST(name AS BLOB)` and decode the bytes as UTF-8.

Inside `ExtensionDb::read`, `session::agent_job_briefs(db, jobs, project)` reads launch
briefs in the same snapshot as the product's rows. It returns the projection of each brief
in job order, with `None` for a job that did not launch a child. `ExtensionDb::agent_job_texts`
reads one child's full brief and latest reply.

Files of the product's own are files of the session's [root](#the-sessions-root), and
`tool::RootFiles` is the product's one way to them: a tool takes it from `ToolContext::root()`,
and the extension's state and events are handed it beside the tables, as a `HostSession`. It
offers file operations performed alike on a root in the session's process and on one its host
connects:

- `resolve(paths)` resolves each path in the root's workspace as its `PathKind` is used (an
  existing entry, a file to write, an entry to remove), and gives for each the path as asked,
  made absolute, and the entry found or why none was. The others take the paths it found.
- `create_dirs(path)` creates a directory and its missing parents, unless it is there.
- `write(path, bytes)` creates or replaces a file, its missing parents created.
- `copy(source, path)` copies a file or a directory tree as the
  [`copy` tool](../reference/tools.md#copying-files-and-directories-with-copy) does; nothing
  of it leaves the root.
- `remove(path, recursive)` removes a file, a link itself or a directory.
- `digest(files)` takes the SHA-256 of regular files where the root holds them, so only
  digests cross to the host, and names the first it cannot read.

None of them is a tool call: they create no job and ask nobody, so a product's tool runs them
on the capabilities its caller was admitted with, and it is the product that keeps them to its
own directories. Each write, copy or removal that may have changed its path is journaled as the host's change to it, beside the records of the agent it was handed for. Each
waits for a root that is being connected, and fails as a call on an unreachable target does.

### Per-session views and actions

`SessionExtension::views()` returns the stable titles of the session's read-only views. In the
terminal they are tabs after Conversation, Requests, and Jobs, sharing their keyboard cycling and
clickable headers, and each takes the frame below the tab strip, keeping only the footer, any
prompt awaiting an answer and the live agents: a column beside the page on a terminal at least
100 columns wide, the usual band below it on a narrower one.

`refresh(view, SessionHandle, Disclosed) -> HookFuture<'_, Arc<page::Page>>` loads
`views()[view]` off the UI thread, as the extension's own session sees it; a view `views()`
does not offer is read once, for what its subscription answers first, and never again (the
default answers `skyhook::product::unoffered()`). A page equal to the one last sent is not
sent again, and
returning the same `Arc` for an unchanged page also spares comparing it and laying it out
again. A `Page` is a list of typed blocks: `Facts` (label and value pairs, a value a cell or a
moment, which each front end shows with how long ago it was from its own clock, so the page
stays the same as time passes), a `Pipeline` of stages, `Panels` of labelled
values and meters, and `Section`s, collapsible tables of records that each open to their detail,
each column keeping its cells to the side its `Align` names (`Right` for numbers). A panel row's
`depth` places it under the nearest shallower row above it, and its meter is its share of the
whole it is part of: that row's count, or the panel's `total` for a row at the top. Front ends
draw each meter as a bar beside the row's values, empty when the total is zero. A section's
`summary` is a cell of its own, toned where it needs the person. A column with a `sort`
(`Text`, `Number` or `Time`) is one the product orders its records by, as `Disclosed::sort`
asks: ascending at its first `Toggle::Sort`, then the other way at each. Cells
carry a `Tone` and a `Weight`, not a colour or a font. The host lays the page out with its own
theme, reflowing panels
and dropping section columns by priority as the width shrinks, and owns disclosure and
scrolling, so a product needs no terminal code. `Disclosed` says which sections are open, how
many of their records to supply (`Disclosed::PAGE` at a time), and which records are open,
each with how many of its detail's continued entries to supply, likewise a page at a time: supply
records and detail only for those, and mark a detail that has more entries than it shows. A
front end follows a view with its viewer's `subscribe_page`; the terminal follows the shown one,
and subscribes afresh when the viewer opens or closes something. A followed page is read again
once the product's tables are written or a job of the session moves, and pushed only when it is
another page, so a page shows only what those move. One of a session's pages is read at a
time, a read that takes longer than ten seconds supplies `Refusal::RefreshTimedOut` in place of
the page, and one its front end no longer waits for is dropped: futures must be
cancellation-safe. Sanitize
untrusted text before returning it.

## The display interface

`skyhook::display` is what a front end opens a launch's sessions from, reads them through and
sends them its commands with. It has two levels: `Sessions` is a launch as its front end sees
it, `Sessions::own(product, startup, hosting)` for the front end's own, each opened on the terms its
`Opening` names; and a `Viewer` is one viewer of one open session. A request
to either is a type that names its reply, an `Operation` of the `skyhook-display` crate, which
`call` performs: `viewer.call(Load { .. }).await`. Every type that crosses the interface is that
crate's, which a front end uses beside the library's `Sessions` and `Viewer`, and which builds
for a browser; performing an operation is the library's (`Perform`). Each level is performed in this process (`display::local`),
where a call is the operation's own function with nothing encoded between, or by another
process at the other end of a connection (`skyhook_display::remote`, see
[The display interface on a connection](#the-display-interface-on-a-connection)); `Sessions`,
`Viewer` and the `Updates` of an observation are each one or the other, and nothing that uses
them asks which. A request fails with a `Refusal`: a typed reason whose text is the sentence
a front end shows, with what a front end acts on as its data. Among those a front end tells
apart: `AlreadyOpen` (another process holds the session), `UnknownModel` (the configuration
has no such model, which the reason names), `Interrupted` (an interrupt withdrew the
request), `JournalFailed` (the session's journal failed, which the session shows itself),
`Answered` (the prompt an answer names is no longer asked), `Closed` (what the viewer
viewed of its session closed, and why) and `Disconnected` (the connection to the process
that performs it ended before it answered).

Everything that crosses the interface can also cross to another process: every operation and
its reply, every `Refusal`, the catalog, a viewer's facts, the observation's snapshot and every
update, with everything they carry, are the display crate's types and serialize as such, so a
front end elsewhere runs the same folds on what it receives. `skyhook_display::codec` is their one
encoding: `encode` and `decode` write and read MessagePack with structs as maps of their
field names, since several of these types are told apart by their fields' names or by which
are absent. It bounds no value's size, so a prompt crosses with every attachment it carries.
Raw bytes, such as an image's, travel as MessagePack binary. A decoded value is as valid as one the library constructs: a
scope form's `Choice` whose selection is none of its options, an image whose bytes do not
decode as the format they are sent as (or would be stored as a copy, as an animation is), a
live response whose current block is none of its blocks, and an approval's resource whose
segments name none are refused. A request refused so is refused with the value's own reason:
an attachment's image as the command line refuses that file when it attaches it. What only
this process can hold crosses as what another
reads of it: a journal failure the session met is told as its text (`JournalFailure`, while
the session keeps the cause), an MCP server's failed start as its message, and an attachment's
file as its name.

`Sessions` offers:

- `offered()`, each product whose sessions these are, an `Offered` of its `Profile` and the
  kind of place a new session of it is opened in, whether or not its configuration launches
  it there now: `open` refuses a new session of anything else as `NotOffered`.
- `catalog(Draft { product, place, attendance, blocked })`, what a front end reads in place
  of the configuration as it drafts a new session: a `DraftCatalog`, the `Catalog` a session
  opened so would be offered, from the same preparation that opening has, as configured now,
  with what it starts with, or the refusal that opening would get. The `Catalog` holds the
  product's `Profile`, the `place`, the `approvals` mode a new session starts in (none where its approvals are not a choice: its host's own
  policy decides them, or nobody attends it), every configured model (the model its provider
  is asked for, its context size, whether it takes images, and its provider's API root and
  codec where the launch's `Backends` disclose them), every configured mode (its
  capabilities without what the draft blocks, what a new session's root is granted in it,
  and the text people choosing it are shown: its `description`, else its `hint`), each
  configured MCP server with what an agent must hold to use it and whether a new session gets
  it unless its opening says otherwise (`default`, which only a host's own layers turn `Off`;
  `default_mcp()` collects those `On`). Beside it the draft holds the `choice` the launch
  selected for a new session's root, a `ModelChoice` of a delegation or a model, the
  `preselected` fallback for a form, if the catalog lists any, the configured `default_mode`
  and the product's scope `form`. It holds no provider settings. Across a connection the call is
  `Draft`, and a remote
  client's `filled` form is applied to each catalog it answers.
- On a remote connection, `subscribe_selection(PreferencesFor { product, place })` gives
  the account's last `Option<Selection>` here (a `ModelChoice` and `ModeName`), then its
  replacements. `subscribe_recent()` follows the account's recent choices across all
  products and places (`RecentPush::apply`). `Catalog::by_recency` orders the listed
  choices by that list, then catalog order, without duplicates. `DraftCatalog::defaults`
  checks the last selection's model or delegation and mode independently. Use these
  defaults for untouched drafts, never over explicit picks or a resumed selection.
- A serving host can register `local::Sessions::on_selection` once. It receives the
  product, resolved place and selection as an attended session accepts its first
  message, queues a batch with a named selection or continues the root. Hand the
  selection to the writer without blocking the session. On reopen, supply `rooted`
  in `Resumed::Reopened` unless opening only for history.
- `call(Sidebar)` reads the terminal sidebar setting and `call(SetSidebar(shown))`
  changes it. The host methods `subscribe_selection`, `subscribe_recent`, `sidebar`
  and `set_sidebar` default to `Refusal::NoAccount`.
- `call(List { query })`, a page of saved sessions (`ListPage`): its rows and, if any
  remain, the `Cursor` the next page starts after. Only the first page carries
  `FilterCounts` by state, by host and for the server's own places. `ListQuery::uncounted()`
  omits counts from that page and from subscription updates.

  Three choices in `ListQuery` narrow both rows and counts:

  - `Search` matches a title or first prompt in any ASCII case and accepts no control
    characters.
  - `Filter.chats` treats chats like other sessions (`Chats::Shown`), hides them (`Hidden`),
    includes only chats awaiting an answer alongside non-chat sessions (`OnlyAsking`), or
    lists chats alone (`Only`).
  - `Filter.workspace` defaults to `None` (no restriction). Set it to
    `Some(WorkspaceScope::Host { host, path })` for an exact directory on one machine or
    client by id, or `Some(WorkspaceScope::Other)` for sessions without a host, including
    those whose host was deleted. To match a row's workspace, use
    `Some(WorkspaceScope::of(&row.site))`.

  The remaining filters narrow only the rows: `groups` (`Groups` holds at least one `StateGroup`),
  `host` (an `OnHost`, even when `OnHost::Workspace` names a directory on a machine) and `session`
  (one session by id). The query also specifies where it starts (`Start::First` in an `Order`, a
  `SortKey` and a direction, or `Start::After` a cursor, in that page's order) and how many rows a
  page holds at most (`PageRows`, at least one; `PageRows::EVERY` every row). The groups are
  `NeedsYou`, a session asking what nobody has answered, then `Working`, `Stopped` and `Idle` by its
  root's turn, which a list sorted by state shows in that order; a list sorts by title, product,
  place (as the list names where a row's root works, `Shelter`: its host's name, then its directory
  there, `PlaceOrder`, in any case, accents counting), state or last activity, rows alike in that by
  last activity, then by id. `List::newest()` is every session, the newest first. Each row is a
  `SessionRow`: the product that created it, its `Site` (where its root works: the own place, the
  scratch place, a machine by id, with its name while the account may use it, and the workspace
  there, a command line by id and name with the directory its terminal served, or `Deleted` with
  what was deleted, a machine or a command line), its `SessionSummary`, and who held it open when
  the list was read (`Held::Here` for this process, while it is opened, live or closing, `Elsewhere`
  for another, `Free`, or `Unknown`). A session live here has its row as its session holds it now:
  its title, its mode, its root's `turn` as its activity says (`Idle`, `Working` since its turn
  began, or `Stopped` with how), not as its journal leaves it, which reads a turn still running as
  one a resume would continue, and how many approvals and questions it is `asking` that stand
  unanswered. Any other session's root is `Idle` or `Stopped`, and it asks nothing. Local discovery
  leaves out unreadable journals and other products' sessions. A server lists from its index
  instead, even where it cannot read the journal.
- `subscribe_list(query)`, a list kept current: the page `query` asks for, and a
  `ListSubscription`
  whose `recv` yields each `ListPush` after it. The subscriber holds every row the query
  shows from where it starts up to the last row of its page, wherever rows go: a push
  `Changed` names each row that comes among them or changes there (`RowDelta::Upsert`, in
  its place by the order) and each session that leaves them, by its filter, its search, or
  moving past that last row (`RowDelta::Removed`), with the counts as they change; `extend`
  asks for more rows, which follow as `Extended`, read as the list stands then, so they
  may hold a row it holds, which takes that row's place; and one that fell behind what
  changed is pushed its first page as the list is then (`Lagged`), which answers every
  extension asked before it. `SessionList::apply` keeps that range. For only the first page,
  use `remote::ListSubscription::apply_newest` instead and never extend: when a row leaves
  and another may replace it, the next `recv` subscribes afresh and yields `Lagged`.
  Both methods return a `ListEdit` for maintaining indexes over the rows: unchanged
  positions, one replacement with its old and new positions and the previous row, or a
  reset requiring a fresh index. Counts can change independently.
  The subscription holds no row, only where the rows its subscriber holds end and its
  counts (`Window`), so each change costs it a few
  comparisons; a host that tells nothing of its rows (`Host::subscribe_list` answering none)
  pushes only what is extended.
- `call(Stats { session })` returns the full `SessionStats` of one saved session.
  `call(StatsList)` returns a `StatsRow` for each saved session whose journal can be read:
  its ID, host, prompt preview, times and the totals `stats --list` shows.
- `call(Survey { product, open })` returns a page of saved sessions for `product`. Its `survey`
  method uses `open` to select the records and details to include.
  `call(Report { session })` returns a JSON report from the product that created the session.
  The front end renders it in the requested format.
  Both calls read only sessions the host lists for the front end. A request for any other
  session fails as if the host didn't keep it. Neither call opens a session, imposes a time
  limit or tracks revisions. Request a fresh result when displaying it. `skyhook-security runs`
  prints the survey or a single run's report.
- `subscribe_hosts()`, the hosts kept current: every `Machine` the front end's account may
  use, or for an admin every one, with whether the account uses it (`uses`), since when it
  is connected, and whether a new session can be rooted on it now (`Machine::roots`, which
  a picker offers by), and every `Client` of its own, or for an admin everyone's, with each
  terminal connected now and what that terminal serves; and a
  `HostsSubscription` whose `recv` yields each `HostsPush` after them: `Changed`, each row
  that changed for the account as it is now, or that it left, and `Lagged`, every row
  afresh, once it fell behind or its account's role changed. `Hosts::apply` applies them. A
  host that links none (`Host::subscribe_hosts` answering none) lists none.
- `subscribe_draft(draft)`, a draft's catalog kept current: the catalog `call(Draft)`
  answers, and a `DraftSubscription` whose `recv` yields what the draft answers again, the
  catalog or the refusal an opening would get, each time that is another as what new
  sessions launch from changes, which the host tells (`Host::reconfigured`); a host whose
  configuration does not change while it serves tells nothing, and its subscription yields
  nothing more.
- `subscribe_configuration(document, theirs)` on a connection's `remote::Sessions`, the
  configuration of the shared document or a product's settings that the front end's account
  runs its sessions with, kept current: a `Configuration`, saying whether it is read as a
  signed-in admin reads it (`admin`), which a change of the account's role reads afresh, each
  `EffectiveEntry` with the layer it comes from (`Origin`), whether it takes the place of one
  beneath, of an MCP server whether the account's new sessions start it unless their opening
  says otherwise (`starts`), and how it is `Shown`: as `Written` for the account's own rows,
  built-in ones, and the system's to a signed-in admin, saying whether a secret may name a
  source there and why sessions cannot use it, and of a central MCP server of the system's
  whom it is granted to, or as what an account reads of a system entry (`Shared`); to a
  signed-in admin, each entry of its own that takes the place of a system entry carries that
  entry (`replaced`), which `Configuration::shown` lists in its place, and each other
  account's own rows are entries of that account's (`Origin::Account`), as written, which it
  changes none of; with each layer's
  instruction text and skill directories for the shared document, to a signed-in admin each
  other account's instruction text too, and its skills where `theirs` shows them
  (`TheirSkills`), each of that account's (`account`), and, of
  each layer the account writes, what a
  target written there may name as the one its connection starts from and as a jump
  (`Routes`), and for a product's settings the delegation the product makes for the account's
  sessions (`Delegated`), its entries in the order `EffectiveEntry::place` gives; and a
  `ConfigurationSubscription` whose `recv` yields each `ConfigurationPush`: `Changed`, each
  entry that changed or left, each instruction text and skill that changed, what targets may name and
  the delegation where they changed, and `Lagged`, all of it afresh. `Configuration::apply`
  applies them, each entry in its place. A host that keeps no accounts refuses it
  (`Host::subscribe_configuration`).
- `subscribe_saved_workspaces()` on a connection's `remote::Sessions`, the signed-in
  account's `SavedWorkspace` rows, and a `SavedWorkspacesSubscription` whose `recv` yields
  each `WorkspacePush`. `SavedWorkspace::apply` keeps the rows in order through saves,
  title changes, forgetting a directory and peer deletion, replacing them after lag.
  `call(SaveWorkspace { host, path, title })` returns the resolved row. A missing title
  leaves an existing one in place; `Some(None)` clears it. `call(ForgetWorkspace { host,
  path })` forgets that exact saved directory. Neither changes the host or any session.
- `call(Account::Configuration { product, workspace })`, the configuration a new session of
  the product launches with for the front end's account, with what the workspace `workspace`,
  where one is named, sets of it on the machine its sessions are rooted on, as
  `Accounted::Configuration { document, skipped }`: a YAML document in the form a
  configuration dump takes, each entry
  the host's own layer defines as the account may read it and each value it defines named
  with no value, and why the workspace's file was not used, where it was not;
  and `call(Account::Skills)`, the skills the host holds for the account, `Described` by name, each by
  the layer that holds it rather than a path on the host (`Shown::Held`). The account's
  provider logins are `Account` chores too. Hosts that keep nothing for an account, such as a
  terminal's own launch, refuse every one.
- `open(Opening)`, which creates a session (`Opening::New`, with its product and place, the
  root's `choice`, one of the catalog's modes for it to start in, the scope form's answers, if
  any, the approval mode it starts in, the catalog's when it names none, and the catalog's
  MCP servers it gets, of which a name the catalog does not list is refused, a model as
  `UnknownModel`, a delegation as `UnknownDelegation` and a mode as `UnknownMode`, as a draft
  whose configuration changed since its catalog was asked may name them, and an approval mode
  where the catalog offers no choice, or nobody attends
  the session, as `Unswitched`; a front end names a mode and never capabilities to grant) or
  resumes one (`Opening::Resume`), and returns its `Viewer`. Reopening uses all MCP servers in
  the current launch, regardless of the selection at creation. A new session may carry its
  first `message` (`FirstMessage`, text and attachments on the opening's choice and mode):
  opening it is one step, which either refuses and leaves nothing of the session, its journal
  and files removed, or opens it holding the message. The message is refused as a request
  boundary would refuse it, in the same words, before anything is journaled; it commits with
  the session's first record, the session is begun as `Begin` with no choice would begin it,
  and its host is asked to keep it, a refusal of either leaving nothing. Once the host keeps it,
  the root's first turn is running on the message before anyone can view the session, so a
  viewer observes it busy until it ends, and what goes wrong from then on fails that turn, as
  any failed turn shows, and `Continue` tries it again with the message the session holds; a
  front end that waits for the turn, as a batch job does, follows the root's activity in its
  observation until the root is no longer busy. Either says whether anyone attends the session.
  A new one names what it blocks, as a mode may list it: removed from
  every mode for its root and children, and journaled, so each resume, from any front end,
  blocks the same. Resuming a session already open through the same `Sessions` joins it, as
  another viewer of the one session, as it runs, whatever the joining opening says; opened
  anywhere else it is refused as already open.
  A session being opened or closed is not joined: it is opened afresh once that is done,
  whatever its old viewers hold; the host is asked again after every wait.

`Viewer::facts()` is what never changes while the session stays open: its id, root agent, its
own `catalog` (that of the launch that opened it, its product among it, its modes without
what it blocks, renewed only as it is opened again, and none of a draft's starting values:
its root runs on the model and mode its outline names). Each mode's `root_grants` reflect
this session's ceiling and remaining depth. `AgentOutline::mode_status` checks whether the
root's recorded mode can still be used implicitly. The facts also give attendance, what
the session blocks (`blocked`, as its opening named or its journal holds on reopen),
and the titles of the product's views. Where the host opened it without a root to run on, `read_only` says why
it cannot run for the life of this opening. A viewer that joins it is told the same.
`Viewer::entry()` says whether its opening launched the session (`Entry::Launched`) or joined it
where it was open (`Entry::Joined`): a front end that roots the sessions it launches, such as a
tethered terminal, stops only those as it quits.
A viewer follows its session with `observe()`, its live part and the stream of what follows
it (see [Host observation API](#host-observation-api)). How many viewers the session has is in
each snapshot's `views.viewers`, and the stream says `RuntimeEvent::Viewers(count)` as one
joins or leaves. It follows a product's view of the session with `subscribe_page(view, open)`
(see [Per-session views and actions](#per-session-views-and-actions)): the page as the product
supplies it, or why it could not (`Supplied`), then the same again each time it is another.
A viewer reads the session with:

- `Outline`, `Load` and `Title`, which read the session's history (see
  [Reading history in pages](#reading-history-in-pages)), and `Output`, which inspects a
  job's output (see [Inspection and host records](#inspection-and-host-records)).
- `Blob { blob }`, the bytes of an attachment or an image its records reference, read from
  the session's own journal and checked against the reference, at most 8 MiB as a request's
  blobs are: one the journal does not hold is refused as missing.
- `Grants { agent }`, what an agent holds as the session holds it now: `running`, its
  journaled capabilities narrowed by the session's ceiling and depth limit, and, for the
  root, `sent`, what each mode the catalog offers would grant it, of those that sending its
  next message in would change what it runs (another mode, a configured redefinition of its
  own, or different grants). The answer stands until the agent starts or changes mode, so a
  front end asks once for each and looks a chosen mode up in what it holds.

and sends it its commands with:

- `Begin { choice }`, once the session is opened and before its first input. It runs a new
  session's extension `opened` hook, once however many begin it, an opening that carried
  its first message among them, switches the root to `choice`, a `ModelChoice` of a model or a
  delegation, if one is named, and answers with the extension's `scope` once what it
  journaled is in the session. A root in the middle of a turn runs the next work it takes that
  names no choice on `choice`, which `Begin` does not wait for: the turn may wait on a question
  only a viewer can answer. Work that names a choice runs on that one, as it was selected when
  sent. The newest such choice stands until a prompt, queued prompt or `Continue` that names
  its own replaces it. One the session cannot take is the refusal of that next work, as
  for a prompt sent on it.
  A viewer whose `Begin` fails leaves, and the next `Begin` runs the hook again. A front end
  opening a session calls `Begin`, then `observe()`, so its first snapshot holds what
  beginning did, and the first message an opening carried, then reads `Outline` side by side
  with every page it shows first, holding the outlines it read as `Outlines`, which folds only
  the records that read did not cover.
- `Prompt { text, attachments, choice, mode }`, which submits a user message and waits for
  the root's answer to it, and `StartScript { source }`, which starts a workflow and answers
  `Scripted { job }` once the session has taken it on, as `Enqueue` answers of a prompt: an
  `Interrupt` asked after that answer stops the script, and `Outcome` answers how it ended.
  What they send is read by the front end, on its own machine.
- `Outcome { job }`, which answers how a job ended and why (`Ended`: its `JobEnd` and the
  diagnostic its end left) once it has, at once where it already has, whether the session
  still holds the job or only its journal tells of it, and for a session that does not run,
  one reopened to view or one its failed journal stopped, as its reopen reads the job. Only
  a connection that went leaves it unanswered. A front end that must act on the end of a job
  it started asks this rather than inferring it from what it observed: updates it lost, or a
  job the session let go of before it knew the job's id, change nothing of the answer.
- `Enqueue`, `EditRow`, `FinishEdit` and `Withdraw`, which queue, edit and remove prompts
  for the root's next request boundary (see [Queued prompts](#queued-prompts)).
- `Interrupt`, which answers how many turns, unbegun child agents, agents' scripts and
  waiting calls it stopped, and `Continue { choice, mode }`, which continues failed or interrupted
  work
  for a front end whose next message would go out on that choice in that mode: the root's
  turn takes each only where the root runs another, and both where a stop holds what is
  queued, which it tries under them. It answers once the continuation is taken:
  `Continued::Nothing` when there was no turn, held queue or child to continue,
  `Children { resumed, unapplied, revision }` when only child agents restarted (a root still running or waiting on them
  keeps its model and mode, which `unapplied` says the front end's differ from), and
  `Root { revision }` when the root's turn went on or its queue resumed. This includes
  releasing a held wait on a child that answered but still has work open, even with no
  prompts queued or children to restart. A viewer that has folded `revision` has seen
  the continuation take effect. How a continued turn ends, the session's updates say,
  as they say of every turn.
- `Activate { choice }`, which runs the session with its root on `choice`, as one whose root's
  model is no longer configured must before the root runs again; a root in the middle of a
  turn runs the next work it takes that names no choice on it, as for `Begin`. A change of
  model or delegation through either command, like an available queued message, interrupts
  model retry backoff: the turn prepares a fresh request without waiting for another prompt.
- `Note { agent, message }`, a host status in an agent's conversation. It answers
  `Noted::Journaled`, or `Noted::Shown` when the session journals nothing, being only viewed
  or no longer running: the note is then the front end's to show. Where nobody attends the
  session there is nobody to show it to, and the note runs a session only viewed, as any
  call that changes it does.
- `SetTitle { title }` and `Rename { title }`, the automatic and the user's title, and
  `CancelJob { job }`, which answers the state cancelling left the job in. Asking the user
  for a title is the front end's own doing: the session asks nothing for it.
- `Answer { prompt, answer }`, an answer to one of the prompts the session asks (see
  [What a session asks](#what-a-session-asks)), and `SetApprovals { mode }`, which switches
  whether it asks approval at all (same section).
- `Shutdown`, which stops the session for every viewer: its work stops and what it accepted
  drains, its journal is closed, releasing it to be opened again at once, and each viewer's
  stream ends as `Closure::Stopped`, the asking viewer's included. It answers once that is
  done, with how stopping the work went; a front end journals its last statuses before
  asking. See
  [Interruption, continuation, and shutdown](#interruption-continuation-and-shutdown).

A session being shut down is no longer joined, and an open of it meanwhile waits only for
it to close, never for its viewers to leave.

A viewer hands out nothing of the session itself: everything a front end reads of a session
or asks of it is an operation or the observation.

### Queued prompts

`Enqueue { prompts, seen }` queues prompts in order for the root's next request boundary.
Each `Queued` includes text, attachments and any model and mode the sender names. An unknown
model or mode refuses the whole call (`UnknownModel` or `UnknownMode`). On success,
`Enqueued { rows, revision }` identifies the rows and the first revision that shows them.
The boundary commits all available prompts together or none at all. An idle root starts a
turn with them. A prompt that was queued when the root committed a response with visible
text, a direct `Prompt` waiting for its turn included, commits behind a
`UserPart::SentBeforeReply`: the model reads, as harness text ahead of the prompt, that it
was sent before its last reply, and `UserPart::block` gives front ends that note to show
above it. A replacement saved with `FinishEdit` is sent when it is saved.

Sending a prompt leaves pending questions and approvals open. Use `Answer` to respond to them.

A text attachment supplied directly or over the wire must fit the 8 MiB request blob
limit. Importing a text file still accepts at most 1 MiB. Neither bound applies to the
prompt text itself.

What is queued is the session's, not the viewer's that sent it: the root's `activity` in the
observation lists each prompt as a `QueuedRow`, with its `RowId`, its text, how many
attachments it carries, the model and mode it names, and its `QueueState`. Any viewer may
take a `Waiting` row back with `Withdraw { row }`, which answers the original prompt or none
if the row is gone, `Claimed` by a boundary, or `Editing`. A withdrawn prompt never enters
the history.

`EditRow { row }` answers the `Queued` prompt and holds the row for that viewer. A boundary
can still take earlier submissions, but not this row's batch or anything behind it. If a
boundary took it first or it is gone the call returns `RowTaken`; if already being edited,
`RowEditing`. `FinishEdit { row, end }` ends the edit: `EditEnd::Save` puts a replacement in
place, `Cancel` leaves the original unchanged and `Remove` takes the row out of the queue
with no boundary able to take it first. A replacement naming a model supersedes a choice
made with `Activate` before the row was queued, not a later choice for messages naming no
model. A different viewer gets `NoEdit`. A refused replacement leaves the edit
open. Leaving cancels that viewer's edits. Ending an edit alone does not resume a stopped
queue.

The root's activity shows `held` when an interruption or failure stops its turn, or an
interrupt holds a link at any depth, even while the root is idle. Cancelling the last child
an agent is waiting on leaves that agent interrupted.

`seen` determines whether queued prompts redirect the root. With `Seen::Held` or a
`Seen::At(revision)` from before the front end saw the stop, prompts wait with the held
rows. A later revision requests a redirect: run the prompts and earlier rows as one
submission, breaking held links only if admitted. An immediate refusal queues nothing.
Behind an edit, the prompts queue first. A later refusal appears as a status and leaves the
queue and links stopped. Another interrupt cancels a waiting redirect but keeps the rows.

A direct `Prompt` follows earlier rows and waits for edits ahead of it, even if an earlier
submission was refused. It is checked with those rows before releasing links. A refusal goes
back to its caller. `Continue` can resume a stopped turn without edited input. If only the
queue was stopped and nothing is available, it resumes the queue without starting a turn;
the selection waits for input.

The last model and last mode named in a batch win independently. `Continue` selects after
the prompts it resumes but before any later prompts. For a root waiting on a child, taking
back all the resumed prompts also removes that selection. What a stop holds keeps a session
nobody views open; closing the session drops it.

### What a session asks

A session someone attends asks them to approve what its policy does not settle, and the
questions its agents put to the user. Each is a prompt: a `skyhook_display::interaction::PromptId`
and what it asks, an `Asked`, either `Approval` with the `AuthorizationRequest` or
`Questions` with the batch, the agent asking, and whether it asks in the background (see
`QuestionHandler::ask`). The prompts a session asks and nobody has answered are part of what
every viewer of it observes: they are in each snapshot's `views.prompts`, in the order asked,
and the stream says `RuntimeEvent::Asked { prompt, asked }` as one is asked and
`RuntimeEvent::Unasked(prompt)` once it no longer is. A viewer that joins a session, or
observes it again, is therefore shown what it still asks. A batch job's session asks nobody,
and has no prompts.

With `Approvals::Mode`, an attended session starts in the `interaction::ApprovalMode` named
by its opening, otherwise the catalog's `default_approvals`. Reopening after unload restores
that default. The mode is never journaled. Any viewer can switch it for the live session
with `skyhook_display::SetApprovals { mode }`. Switching from `Ask` to `Allow` also approves
pending calls. Every viewer sees the mode in `views.approvals` and changes as
`RuntimeEvent::Approvals(mode)`. Unattended sessions and sessions with an explicit host policy
have no switchable mode (`views.approvals` is `None`) and refuse `SetApprovals`.

What approving a proposed scope granted is in each snapshot's `views.grants` while it stands,
until the session unloads or a target on the approved route is redefined: the stream says
`RuntimeEvent::Granted(grant)` as one is granted and `RuntimeEvent::Lapsed(grants)` as those
end.

A viewer answers with `Answer { prompt, answer }`, where the `PromptAnswer` is
`Approval(ApprovalReply)` (`Allow`; `Deny { reason }`, whose reason, if given, the agent
that asked reads in the call's refusal: a `DenyReason`, not blank; or `Grant` for the
scope the request proposes),
`Questions(QuestionReply)`, or `Dismiss(Dismissed)`, which leaves the prompt unanswered for
the reason whoever asked is told: a dismissed approval is denied. The first answer to reach
the session is the prompt's answer, whichever viewer sent it, and the prompt is then
`Unasked` for all of them. An answer that arrives after it, or after whoever asked gave up,
as a cancelled or interrupted call does, is refused with `Refusal::Answered`: only the
viewer that sent it is told, and nothing is journaled. An answer of another kind than the
prompt asks for is refused too, and leaves the prompt asked. A viewer that leaves answers
nothing: what the session asks stays asked for its other viewers, and for one that joins
later. Once the session has none left, its prompts are dropped unanswered, which denies an
approval. A prompt's id is never used again while the session stays open, so an answer
reaches the prompt it was written for or none.

### The display interface on a connection

`display::serve::<H, _, _>(sessions, told, incoming, outgoing, (departure, hushed))` serves a
`local::Sessions` to the client at the other end of one connection, telling it `told` as it
welcomes it, until the client leaves or `departure` completes with why the server ends the
connection, which the client is told last; once `hushed` is cancelled, no subscription pushes
anything more. What the client shows of its account it subscribes to. The connection is any
transport of binary messages, which the host adapts: `incoming` is a stream of the messages
received, as `bytes::Bytes`, and `outgoing` a sink that sends them; the library has no
transport of its own. `remote::Sessions::connect(incoming, outgoing, hello)` is the client's
end: its `Sessions`, and every `Viewer` and `Updates` it opens, are `Remote` and are used as
local ones are. It answers with those sessions, what the server told it as it welcomed it
(`Hello::Told`), and the work of the connection, a future that reads and writes it, which the
host runs (the terminal spawns it) and which completes once the connection is lost or the last
handle to it is gone, with why the server said it ended the connection, if it said; neither the
client nor its work needs to
be `Send` beyond what its transport is. Calls on one connection are performed side by side as they arrive, so the
order they are sent in is not the order they take effect in: a front end that needs one call
to take effect before another sends the second once the first has answered.

Each binary message is a frame. A message is one MessagePack value as `skyhook_display::codec`
encodes it; one larger than a frame carries crosses as pieces, each its own frame, and is
whole again before it is decoded, so a prompt with several images crosses whatever limit the
transport has on what it carries. Every frame an end sends fits one message of a link
(`skyhook_base::limits::MESSAGE_BYTES`), and a frame of any size is taken in. An end takes a frame of each message waiting in turn, so a large upload
holds back no reply or update by more than one piece, in either direction; the updates of
one stream stay in order. An end holds at most 256 MiB of messages whose pieces have begun and
not ended, in at most 64 such messages, room taken only for what has arrived: a peer over
either breaks the protocol and the connection ends with `Violation`. No end sends what its peer
must refuse: a message larger than 256 MiB is never sent, and the call it belongs to is refused
in its place, with the connection and everything else on it carrying on. A client's call is
refused where it is made, a prompt whose attachments come to more than that among them; a
reply the server cannot send is that call's refusal, which a `Load` of large pages can meet;
an update that cannot be sent ends its stream as `Missed::Disconnected`. A message that needs
pieces begins only once those already begun leave room for it whole, in bytes and in number,
so many large messages at once wait their turn. A message large enough to carry an image is
decoded off the async workers, or in place in a browser, which has no other thread.

The host chooses which first message the connection takes (`display::serve::<H, _, _>`,
where `H` is a `display::Hello`) and supplies the extra information that client receives
on welcome (`Hello::Told`).

- A terminal sends `wire::TerminalHello::new(product)`: the display protocol version
  (`wire::VERSION`) and the product's host name. The server requires `display` and
  `product` but ignores unknown fields so it can report a version mismatch to a newer
  terminal. Its welcome tells the terminal where the sessions it opens are rooted
  (`wire::TerminalTold`): in its own process (`Roots::Own`) or on the machine whose
  daemon serves them (`Roots::Machine`). A product the server does not offer yields no
  sessions, not a version mismatch.
- A signed-in front end such as a browser sends `wire::BrowserHello::SPOKEN`: the display
  version alone. Its welcome identifies the page the server serves (`wire::ServedPage`)
  by its `wire::Build`, a digest of the page's files. A page of another build loads the
  server's in its place.

A server of another display version answers with its own (`Greeting::Mismatch`) and ends
the connection (`ServeError::Mismatch`). The client stops with `ConnectError::Mismatch`;
both errors name both versions. Otherwise the server welcomes the client with what it
offers and what the client is told (`Greeting::Welcome { offered, told }`), whose fields
cross beside `offered`. `wire::VERSION` changes when an end would read what crosses
differently, including serialized session records and the delegated reads' result schemas.
The binary encoding of `JobSpec` can refer to those schemas by their place in that version;
its JSON always carries the full schema. The first messages and mismatch replies must remain
readable across versions; a test pins their bytes.

A viewer's updates are sent as the connection takes them. A stream whose connection is slower
than its session stops taking the session's updates meanwhile, and lags as an in-process
stream does once it misses more than the session keeps for it: the client gets
`Missed::Lagged` once the updates sent before it arrive, and observes again. Nothing waits on
it, so it costs the session and its other viewers nothing. A client keeps as many updates its
viewer has not taken as the session would, and past that its stream lags too. `watch` on a
remote stream returns nothing: the server reads what streamed of the newly watched agent and
sends it as updates, after which the stream goes on as one in this process does.

A subscription's pushes are sent the same way: one whose connection is slower than its list
changes stops taking the changes meanwhile, and once it misses more than its host keeps for
it, it is pushed its first page afresh as `Lagged` and goes on from there. A client keeps as
many pushes as it keeps updates; one that falls behind them subscribes afresh and yields
what it is answered as `Lagged` too, as it does a push it cannot read. Dropping the
`ListSubscription` ends it at the server.

A connection that ends refuses every call waiting on it as `Disconnected`, ends every stream
with `Missed::Disconnected`, and refuses each call after it. Its server lets go of every viewer
and stream the client opened, which leaves each session as its viewer leaving leaves it; a
stream holds nothing of its viewer, so a client that leaves a viewer and keeps its stream has
let go of the viewer. No viewer holds a session open, whatever its place: one nobody views
finishes the turn it is in and closes once nothing of it runs and no queued input remains.
A session in its front end's own place (`Place::Own`) stops when that front end goes, as its
host ends it.

A connection's transport is the host's: `remote::Sessions::connect` and `display::serve` take
any stream and sink of binary messages that carries a link's message whole.
A tethered command line connects with
`skyhook_link::Tether`, whose display connection's messages these take, and serves the streams
its server opens with `skyhook_root::serve`. A call its caller gives up on is withdrawn before
its message is whole, or else cancelled.

## Constructing a harness and session

The configuration-backed entry point is:

```rust,ignore
let choice = config.into_runtime()?.select(&ModelChoice::Model(name))?;
let config = HarnessConfig::configured(&choice, Root::Local(workspace), sessions, host);
let harness = Harness::new(config).await?;
let session = harness.new_session().await?;
```

`into_runtime()` admits an immutable configuration generation, including any edits the host made
to the `Config`; `select(&choice)` binds the host's explicit choice, a `ModelChoice` naming a
`provider/model` or an offered delegation, to that generation, and `default_choice()` is the
configured default delegation where it is offered, else the default model. Admission and selection
precede provider construction, credential lookup, and workspace access. The harness builds each
provider the first time it opens a conversation on one of its models. An initialization failure
is a `HarnessError::Provider` then, not a configuration error.
`HarnessConfig::configured(&choice, root, sessions, host)`
returns what the sessions of the application `host` run with under that configuration, a
struct whose fields the host edits before `Harness::new(config).await` checks it; hosts
supplying their own providers and model profiles can instead start with
`HarnessConfig::new(root, sessions, host, models, starts)`, `starts` a `ModelChoice` or a
`ModelRef`, beside `delegations`. `Harness::new` refuses a start choice, or a delegation's model
or child, it does not serve, a model's invalid limits, a starting mode the modes do not
declare, an undeclared host capability and a target unsound by itself, leaves each session the
targets' routes, and warns of a model that reserves half its context for output. Each session is kept in a directory of its own
under `sessions`, which is used as given: a relative path is relative to the process working
directory, not the workspace. The host's skills and instructions are its to set
(`skills: HostSkills`, `instructions: HostInstructions`): the harness looks for neither, so an
embedder decides whether `HostSkills::user` and `HostInstructions::load` run.
`HostInstructions::load(&directories)` takes the file of the first directory on the host's
machine that holds one; its error names every location that failed when none loaded. A session
reads its workspace's own instruction file and skills through its root, as it opens on a root
in its own process. Agents are given the system's text, the user's and the workspace's file,
in that order, each under its source (`system AGENTS.md:`, `user AGENTS.md:`, `workspace
AGENTS.md:`) unless one before it says the same; a workspace skill is offered in
place of a host skill of its name, and the `skill` tool reads either where it is kept. A
workspace instruction file that cannot be read fails `new_session` or `resume_session`, and the
session that was being created is removed.
A provider that needs a login reports it as a typed `LoginRequired` whose remedy names the host's
own `auth login` command (`host`, or the `program` passed to `Config::login`), including in a
session's request errors; a `LoginFlow` signs in through a host-supplied `LoginPresenter` rather
than the terminal. A host that keeps logins away from the machine with the browser splits the
browser flow: `Login::authorize` and `Login::redeem` where the login is kept, `Loopback` where
the browser is, awaiting the `Authorization::state` it is told, and the `Returned` it catches
carried between them.

`HarnessConfig::configured` carries the configured modes and starts new sessions in the
configured default; `HarnessConfig::new` starts them in the built-in `general`, an empty
configuration's one mode. A host selects others by setting `modes` (`Modes::of(modes, default)`);
`Harness::new` rejects a starting mode the modes do not declare. A session's capability ceiling
is every capability of the modes its root runs in, with `interactive` exactly when `questions` is
set.
A `Prompt`, a queued prompt and a `Continue` may name the `ModelChoice` and the mode the root
takes them on; one the session does not have is refused before anything is stored, and an
omitted one retains the active model, delegation or mode. A delegation is what the root's agent
tool offers for children; switching it rebuilds the root's tools under the prompt it holds, and
the agents already running, and those they start, keep what they were offered. Naming the
delegation the root already runs in keeps the model it runs on. A front end preselects a root by
`AgentOutline::choice`, which preserves a missing delegation. `AgentOutline::mode_status`
distinguishes a mode that can still be sent (`Ready`) from one that is missing
(`Unavailable`) or needs a fresh choice (`Reselect`). For an explicit pick, check
`Catalog::mode_status` with no prior grants. A product with a `Fixed` root offers only
its default mode. A mode change applies to the root at the boundary that consumes it,
not retroactively to children it already started.

A reopened session uses the current harness's modes and capability ceiling. Its observation's
`warnings` identify redefined or removed modes. Viewing the session or activating it with
`rename`, `record_status` or `cancel_job` does not apply a change. The next prompt, continuation,
job delivery or `run_script` uses the selected mode or the recorded mode as configured now.
A removed mode requires a replacement. A mode that would add capabilities requires a fresh
selection, which can name that same mode. This excludes `interactive`, which follows attendance.

A message's `ModelChanged` and `ModeChanged` commit with its `MessageCommitted`; a
script's precede the script. Each `ModeChanged` or `AgentStarted` whose definition
differs from that mode's latest journaled one records a new edition, which the journal keeps for
auditing, and so does each `ModelChanged` or `AgentStarted` offering a delegation defined
otherwise than its latest edition. On its next work the root adopts the current definition
of its delegation. If that delegation is gone, the root needs a new selection. The session
warns of either change on open. A viewer's `Grants` read shows what the agent holds now and,
for the root, what each mode that would change its configuration or grants would give it.

Each `SessionEvent::TitleSet` records its `TitleSource`: `Prompt`, `User` or `Generated`.
`SessionHandle::set_title(title)` gives an automatic title to a session that has neither a title
nor a first prompt to take one from, and leaves any other alone. `run_script` titles nothing: the
terminal titles a session its script starts with the script's path, and a headless `--script`
leaves the session untitled. `rename(Some(title))` sets the user's title, and
`rename(None)` journals a `TitleCleared` that returns the session to its automatic title.
`SessionStore::title().await` reads the title the session list shows, as a `SessionTitle` with its text and
`TitleSource`: the user's newest title unless cleared since, otherwise the newest `Prompt` or
`Generated` title, otherwise the first text the user sent the root agent, as a `Prompt` title.
A `Prompt` title is the prompt with each control character and line break a space
(`SessionTitle::of`).

Before building, hosts can supply policy and question handlers, additional tools, and an embedded
shim catalog. A `Policy` answers `Approval::Decided` for what it settles by itself
and `Approval::Ask` for what it asks someone, asking nothing until that future is polled. A call
that may not ask anyone, because a path it names outside the workspace does not exist, drops an
`Ask` unpolled and is refused with `PolicyDecision::refused()`, the reason a person's denial
should carry so the two cannot be told apart. A remote call whose paths would need nothing of their
own inside the workspace is requested before they resolve, as it would be once they resolve inside
it, without asking anyone: a `Decided` allowance starts its operation in the flight that resolves
them, saving a round trip, and should they resolve outside, the call is requested again with what
they need. Core `Config` loading does not load `.env`; environment setup belongs
to the host (the CLI performs its own startup loading).

### The session's root

`agent::Root` is where the root agent of a harness's sessions works. `Root::Local(directory)`
is a directory of the host's own machine, which the session serves in its own process;
`Harness::new` makes it canonical and refuses one that is not text. `Root::Scratch` is a directory
of each session's own in the host's process, `agent::SCRATCH` beside its journal, which the
session makes, for the host's user alone, as it first opens. `Root::Remote(connector)` is
wherever the host's `remote::RootConnector` reaches: its `connect` hands over one byte stream
(a `skyhook_worker::origin::transport::Transport`) to a worker serving a directory there, from
the worker's opening, as `skyhook_worker::protocol::serve::serve` writes it for a root's
operations (`skyhook_root::Operations`, at `skyhook_root::VERSION`). A worker serving only
the operations a shim does fails the connection at its handshake. The host names no
workspace for such a root: the worker says which directory it serves, as it resolved it, and
the session runs there from its first connection on. The library hands the connector that
directory after each connection's handshake (`RootConnector::resolved`), so a host whose
spelling of the root may resolve elsewhere later names it from then on.
Dropping the `connect` future, or the transport's `owner`, must release everything the stream
holds. `connect` is told whether it may wait for an offline root (`remote::Caller`), not
which calls the stream will carry. A pooled connection first asks without waiting (`Viewer`)
so either caller can join it. Only a session asks again with `Session` if refused a stream;
viewers never wait for an offline root (see [crate layout](architecture.md#crate-layout)).

For a new session only, `local::ForLaunch::workspace` can read its workspace file on a
fresh stream the host supplies and return that connection (`remote::Initial`) with the
host's evidence of its origin. The connector for this launch alone may offer it once
(`RootConnector::initial`) instead of a new stream. Apply the same admission as `connect`
and verify the directory with `Initial::serving`; return `None` to connect afresh. A draft,
configuration query or resume uses `local::Aside`, which keeps no connection.

A `Root::Remote` must be [trusted to run scripts](trust-model.md#a-connected-root) for the
session. It receives their source, input and tool results and can request calls as the agent
running the script. `Policy::delegates_script_reads` defaults to false: a custom policy
sees the calls as usual. Returning true lets the root perform the agent's built-in reads
inside the authorization root without consulting `authorize` per call. This choice controls
[local reads](architecture.md#script-execution), not where JavaScript runs.
By default the stream owns the script. The server's daemon connector instead supplies a
`RootConnector::script` lease and identifies the serving process in `Lent::daemon`. This
requires [reconciling live scripts](remote-transport-and-shims.md#scripts-on-a-connected-root)
with the daemon independently of session streams.

The machine serving the root hands over the targets of its own configuration file: a
`skyhook_root::Root` made `From<Local>` has none, and `Root::configured(local, file)` has the
`skyhook_config::file::RootFile` it decoded from its file as it started, its targets and MCP
servers (a daemon's holds its `FileTargets` alone, converted with `RootFile::from`), which each
session rooted there takes as a layer over the host's, replacing a host target of the same
name whole. What a root hands over is checked as it is deserialized, as a file's targets are
decoded, and judged beside the host's targets per session. A root in the host's process has
none. A host that reads a workspace's configuration file for its sessions
passes its hosted products' capability declarations to `config::workspace::laid`. It hands
each session the file's targets and MCP servers as `HarnessConfig::workspace`, on both
machines and terminals, as one more layer over the root's own file.

An agent cannot tell the two apart. Its tools are the same, a call on the `root` target runs
on the root wherever it is, and its workspace, operating system, shell and time zone, with the
workspace's instruction file and skills, are the root's. A target that names no `origin`
connects from the root, so with a connector SSH and WinRM start on the root's machine, where
the target's credentials are read too; the host's shim `catalog` still supplies the shims.
The configured MCP servers run on the root as well: a server's command starts there, its
endpoint is reached from there, and the values of its `headers` are read there. A central one
(`McpServerConfig::central`) is the exception: the host reaches it from its own process, and
reads its `headers` there. A product's files are the root's too, reached through
[`RootFiles`](#products-and-launching-their-sessions). The
host's own skills and the user's instructions stay the host's: a skill it supplies is read on
its machine, and the `skill` call that asks for one first brings the session's copy on the
root, in its user's Skyhook cache directory, in step with it, and gives the copy's location on
the root. The machine serving the root reports that directory as it opens the connection: its
user's, unless `Local::caching_in` names another, or none, in which case no copy can be made.

The session keeps one connection to such a root and asks the connector for another once that
one failed. It needs the root:

- to create a session, whose `new_session` fails with the connector's error, or waits while
  `connect` stays pending;
- for the first work of a session it reopened (a prompt, queued prompts, a continuation or a
  script), which reads the workspace's instruction file and skills and the `targets` of the
  configuration file the root was given, and starts the MCP servers, and so fixes the tools
  and configured targets the session offers, once for
  as long as the session stays open. A read that fails refuses that work, and the next work
  reads again; a root lost while the servers start fails the read the same way, and starts
  none. The observation's `mcp` and `warnings` report what the read found from then on, one
  `RuntimeEvent::Prepared` telling its viewers as it ends; before it, each server the session
  will start is `McpServerStatus::Unstarted`;
- for each call on the root, each read of a file kept there, and, where modes are
  configured, whenever the root agent adopts a selection (with input, a job delivery or
  `Activate`): its mode renders with what the root reports.

`resume_session`, `rename`, `record_status`, `set_title` and `cancel_job` reach no remote root.
A wait for the root ends with the work that waits: an interrupt withdraws a call waiting
to begin work, and cancelling a job ends its call's. A connector that fails, fails that work: a
call's job fails with a connection cause that names the connector, nothing started. Which root
a saved session belongs to is the host's to keep: the journal records the workspace the root
reported and nothing of how it was reached.

## Persona and prompt templates

A host keeps its persona and mode instructions as embedded Tera templates, which the library
renders for each agent. `skyhook::templates!` embeds each named file from the invoking crate's
`src/prompts`, as a `Source::Template`, rendered by Tera, or a `Source::Verbatim`, such as a
script shown to the model, included as written and never parsed. A file's final newline is not
part of it, so an include can sit mid-line. `Templates::with(sources, declared, modes)`
registers them beside the library's templates, which they can include by name, with the host
capabilities its product declares (its `Profile::capabilities`) and the modes its templates may
name.

`Prompts::host(&templates, persona)`, set as `HarnessConfig::prompts`, gives a session the
host's persona template, placed in every agent's system
prompt after the built-in role text and before the runtime's workspace, tool, capability and
mode instructions. Templates are named by a `TemplateName`, the name they are registered under.
A mode whose `instructions` is `Instructions::Template(name)` is told that template; configuration spells only text, and `dump config` leaves a template out. Each template
renders from the agent's context (`role`, `available_depth`, `mode`, `rooting`, `context`,
`job_view`, and a flag per capability and per mode), when the agent's contract
is fixed: `Prompts::edition` renders a mode's instructions for an agent entering it. `job_view`
gives the full generated `JobView` type; the built-in prompt summarizes the envelope instead.
The role is `root` for a root with `Interactive` and `child` for an agent working an assigned task,
including an unattended root. Only actual children receive the active-work completion rule.
`capability_<name>` says whether the agent holds each built-in and declared capability
(`capability_agents`, `capability_security_research` for `security.research`); `mode_<name>` says
whether the agent tool offers the agent each mode, false for one its templates name that
the session does not configure (`mode_sweep_part` for `sweep-part`). Each character of a
name but an ASCII letter or digit is spelt `_`.

The journal keeps what rendered: a mode's edition records its instructions' text, and an
agent's prompt as sent. A resumed agent gets a fresh prompt with the current host and workspace
instructions, and the tools now available under its grants. A child launched without a mode
inherits the parent's mode; its template renders for the child. A reopened root whose mode now
renders otherwise warns of a changed mode. One whose mode
no longer renders for it opens all the same, warning with the error, which the work that next runs
the root in that mode returns.

Registration refuses a template that reads, in any branch, a name its context does not
define, counting the names its includes read, so a misspelled capability or mode fails at
registration rather than rendering as false. A name read as a component's implicit
argument (`@capability_agents`) is not checked: a misspelled one fails at render. Registration
also refuses two capabilities or two modes spelt as one name.

## Host state

`SessionExtension::state` lets the product add its own section to an
agent's runtime state. The harness asks for the section before each request and before a
compaction summary, places it inside the state block beside the date, live jobs and todos, and
journals it with the state. It is asked with the session, a `HostSession` of the host's tables
in it (its `schema`, so only the host's own sessions have a section) and the files of
its root, and the agent, so it can read what the host keeps in the session and answer per
agent. The host renders the text itself;
`None` adds nothing to that request. Use it for facts an agent needs current, such as a
workflow's identity, policy and progress, rather than prefixing them to the user's first
message. Keep it to the agents that act on it: the state changes between requests, so every
character of it is input a provider's prompt cache cannot reuse.

`SessionExtension::events` gives an agent news from the host's own ordered log instead: what it holds
for the agent after `since`, the `HostCursor` the agent's last host event went `through`, or from
its start. A cursor is any non-negative `i64` position (`HostCursor::try_from`), stored as it is.
The harness asks only as a request is about to be made, so a host event never starts a turn,
reopens an answered one, keeps an invocation open or ends a `wait`: it joins the job events
delivered with that request, as `{"kind":"host", …view}` with the view the host built
(`HostView::try_from` an object naming no `kind` of its own), and commits in one transaction
with its cursor. Each event is given once, across retries, compaction and reopening; an
interrupt during the read commits nothing, and a failed read fails the request
(`HarnessError::HostEvents`). The default gives none.

## Session origin and host capabilities

`HarnessConfig::host` names the application creating a session.
`HostName` (in `skyhook_display::identity`) is nonblank; choose a stable tag such as the binary's name,
not a session title or mode. Tags do not change where sessions are kept: hosts given the same
`sessions` directory share it.

`SessionHandle::host()` and `SessionStore::host()` expose the persisted origin;
`SessionStats::host` and `SessionEvent::SessionStarted::host` retain it for accounting and
journal exports. A harness opens only sessions its own host tag made, of its schema.

Declare application-specific capabilities in `HarnessConfig::host_capabilities`. Declaration
alone does not grant authority: include `Capability::Host(name)` in the modes that need it,
just like built-ins.

```rust,ignore
use skyhook_display::tool::policy::{Capability, HostCapability, HostCapabilityDeclaration};

let verdict: HostCapability = "security.verdict".parse()?;
config.host_capabilities = vec![HostCapabilityDeclaration {
    name: verdict.clone(),
    title: "Decide verdicts".into(),
}];
let options = ToolOptions::default().requires(Capability::Host(verdict));
```

`Capability::title` names a capability for the user: a built-in label, a host capability's
declared title, or the name of one the given declarations leave out. The
terminal shows a product's capabilities under the titles its `Profile` declares.

Names have exactly two components, `<namespace>.<name>`, each starting with a lowercase ASCII
letter and continuing with lowercase letters, digits, or underscores. `Harness::new` rejects
undeclared host names in any mode, native tool requirements, or MCP requirements with
`HarnessError::UndeclaredHostCapability`. Host capabilities use the existing mode, ceiling,
delegation subset, and tool gates.

## Host observation API

For a first interactive view, `Viewer::visit(begin, load)` returns the scope from `Begin`,
the observation and the answers to `Outline` and `Load`. On a remote viewer the requests
travel together, but each is admitted separately. The observation starts before either
history read. If updates lag, observe and read again without repeating `Begin`.

A viewer's `observe()` returns an `Observation`: the session's live part, an
`ObservationSnapshot`, and `Updates`, the stream of what follows it, sharing an atomic revision
boundary. It copies only what the session holds live, so it costs the same however long the
session is, and a front end may call it whenever it needs a fresh start. `SessionHandle::store()`
is the session's journal, whose `applied()` is the newest record the session has applied, without
observing. The snapshot holds:

- `applied`, the newest record it folds, after which every record arrives as an update, and
  `last_activity`, when the newest record that is the session's activity was journaled.
- `requests`, each agent's newest request, with its lifecycle phase, outcome and usage.
- `jobs`, the jobs the session holds: their owner, call arguments, state, failure, current
  invocation, and when that invocation ran. A job's update arrives just before the record that
  moved it. `RuntimeEvent::JobsUnheld` names the jobs the session let go of, which the snapshot
  drops; a job's last update is its final view until a record moves it again.
- `activity`, each agent's current activity, with when its turn began (or, once it is no longer
  busy, when that turn ended), what is queued for its next request boundary and whether a
  stop holds that (see [Queued prompts](#queued-prompts)); an agent that stops running, as a
  parked child does, gets an update with none.
- `views`, what the records fold into beside the committed state: `responses`, the live
  responses keyed by agent and logical request (their streamed blocks in arrival order, each
  with when it began on the host's clock, then the authoritative blocks once the response has
  ended; the `ResponseCompleted` record that commits one carries how long each reasoning item
  of it streamed, its `ReasoningSpan`, as observers saw it; an agent's responses are its latest turn's,
  and one that settled without committing, failed or interrupted, stays until the agent's next
  agent request, as a reopened session also shows it); `context`, the context gauge, each agent's
  occupancy as its last committed response reported it, cleared by a checkpoint; `entries`,
  how many entries each agent's transcript holds; `jobs`, how many jobs each agent created
  that its list of jobs holds, nesting under no parent, and how many of them run a tool,
  wherever they nest; and `prompts`, what the session asks whoever attends it and nobody has
  answered (see [What a session asks](#what-a-session-asks)), `viewers`, how many viewers it
  has, and `grants`, what approvals granted that stands, which no record carries.
- `usage`, the usage each agent's requests reported.
- `mcp`, what each MCP server the session gets came to on its root, and `warnings`, what
  starting the session warned of: until its root's tools are prepared, each server it will start
  unstarted and its host's warnings, then what the read found, which one
  `RuntimeEvent::Prepared` tells.

`Updates::recv` yields each `Update` in the order the session published it, and `try_recv` one
that is already waiting. Fold an `Update::Event` with `ObservationSnapshot::apply`, in the order
it arrives. A failed journal replaces the session's state with what reopening shows, which no
update carries: the stream ends there with `Missed::Lagged`, so a front end that observes again,
as it does whenever its stream lags, holds what the session does. Once the session no longer runs
(viewed, failed or closed), the snapshot reads every request, response, job and turn it left going
as interrupted at its last activity. `apply` returns what an update changed beyond what it
carries: `entry`, the ordinal its record took in its agent's transcript (none for a record the
snapshot already folds); `stopped`, the jobs and requests read as interrupted that way, which no
update of their own reports; `requests`, the requests its record changed; `superseded`, the
request of its agent that a newer one replaced, as it left it; `fact`, what the fold decided of
its record that presenting it reads (a `skyhook_display::session::Fact`: the request an assistant message
committed under, the message whose call a result answered, or that a failed turn ended on its
request's failure); and `unheld`, the jobs the session let go of, as they left them.

Live response text arrives in the stream, for the one agent whose conversation the front end
presents: `Updates::watch(agent)` names it, or none. Where a response of the watched agent
streams, the stream yields an `Update::Response`, a `Streamed`, which
`ObservationSnapshot::streamed` folds into `views.responses`. On success it returns
`Refresh::Whole` for a replacement or `Refresh::Blocks` with the indices of blocks whose
visible text or timing changed. An empty list still updates the copy: for example, provisional
tool arguments can grow without changing any visible block. The `change` is the response whole
as it streamed so far (`Change::Whole`) where the viewer holds no copy of it that it can extend:
the first time, once it has ended, behind a record of its agent, which can replace it, and
once a new attempt or a failed journal replaced it. Otherwise it is what grew since the
viewer was last sent it (`Change::Grew`), a `Growth`: how many bytes of text the copy it was
cut from holds, pieces (an appended one naming its block and the byte it starts at, a begun
one its index) and which block still streams. `streamed` refuses a growth cut from a copy of
another length than its own, or with a piece that does not start where its copy ends,
leaving the copy as it was and answering `Missed::Lagged`: the stream is out of step with the
copy, which follows it no more, so the front end observes again as a lagged one does. A read may run ahead of updates still to come,
which fold after it. A response that streams for any other agent is not
read; `watch` returns the responses of a newly watched agent if any streamed while it was not,
read as it is called, so a front end that calls it before laying out a frame never shows that
agent behind. A stream takes a response in once however much of it streams before the viewer
gets to it, whatever the session's other viewers read meanwhile, so a token stream alone does
not make a viewer that takes its updates lag. Live responses are provisional, not additional
committed messages. A new attempt of the same logical request resets its live response without
removing durable attempt records.

A viewer that falls further behind than the session keeps for it gets `Missed::Lagged` from its
stream, which yields nothing more. Observe again and replace **both** the snapshot and the
stream, then read again the pages on display; continuing with only one can leave a gap or apply
stale live state. `Missed::Closed(closure)` says what the viewer viewed of the session closed,
and why (`skyhook_display::Closure`): it was stopped, the front end running it left or was revoked, its
machine was revoked, withdrawn from its account or its daemon stopped, it, its root or its
account was deleted, or its server is stopping. Each later call of that viewer is
refused with `Refusal::Closed(closure)`, in this process as through a connection; open the
session again to view it as it is. `Missed::Disconnected` says the connection the stream came
over ended.

### Reading history in pages

History is read in pages after observing, through the handle's `store()` (a `SessionStore`) and
`jobs()` (a `JobManager`), each in one snapshot of the journal. A front end reads them through
its viewer: `Outline` is `agents()` with the jobs that own those agents; `JobViews(ids)`
returns the jobs those IDs name in ID order, without their children. `Replies(job)`
returns what a child told its owner in delivery order, each with when it was committed.
`Load { agent, want, page, list }` reads an agent's history (`Want::Conversation`
for display, `Transcript` for full records, `TranscriptAt` a record,
such as a completed request's reply, `Requests`, `Roots`, or the `Children` of the parents it
names) with what showing it reads, which is the jobs a transcript page's records show and a
bounded number of child pages, nearest first, under each script among the jobs read.
`Title` is the session's title. A `Page` is the first or
last of a list, or the entries after or before a key, which it never includes. An agent's
requests and root jobs are read as a `SortedPage`. Its `SortedStart` names the column
(`RequestColumn`, `JobColumn`) at either end (`First`, `Last`). Where more rows follow, the
read returns a bound (`RequestAt`, `JobAt`): the key and sort value the index read, not what
the row shows now. Pass that bound to `After` to continue forward or `Before` to continue
backward. The bound determines the column. Keep the same `Direction`, which applies to ties
by key too. `SortedRow` places a live job or request in that same order. For
`JobColumn::Took(now)`, supply epoch milliseconds. The bound carries that instant through
continuations. Jobs still running sort by elapsed time alongside finished durations. Jobs
that haven't started sort first ascending and last descending. While the session is only
viewed, failed or closed, pages and their bounds read work left open as interrupted at
the last activity, just like the observation. A `Page` by key converts to a `SortedPage` by
number ascending:

- `Want::Conversation(page)` returns a `ConversationPage` that preserves every ordinal,
  including positions with nothing to show. It omits provider replay and leaves admitted
  calls to their job cards. Use `PageFacts::observe_conversation` for incoming records
  and `merge_conversation` for overlapping pages. An admission can settle an earlier call.
- `transcript(agent, page, limit)` returns consecutive entries of one agent's transcript by
  ordinal, and `transcript_at(agent, record, limit)` those from a record's entry on, with the
  page they are, with their `facts`: what presenting them reads beyond them (the requests
  they make or answer, each answer's request and when its turn began,
  the result of each call they made and the calls that started a job, and the failed turns a
  request's failure reports), so a host can show any page on its own. `PageFacts::observe`
  folds an update's record and its `fact` into them. `PageFacts::merge` joins overlapping
  pages, keeping the newest known phase of each request.
- `jobs().roots(owner, sorted, limit)` returns an owner's jobs that do not nest under a parent
  (`JobSpec::nests`: a job its owner's script issued) in the sorted page's order.
  `jobs().children(parent, page, limit)` returns a parent's children whoever created them, in
  id order; `jobs().views(ids)` returns jobs by id.
- `requests(agent, sorted, limit)` returns an agent's requests, each with the mode its
  agent ran in when it was made, the delay before each retried attempt, and,
  once it completed, the message it committed.
- `replies(job)` returns what the child a job runs told its owner.
- `agents()` returns every agent the session started as the records that say what a host shows
  of it (its start, the first user message it was given with text, which is its brief,
  latest model and mode changes, latest todos and the latest record that ended a turn), when
  the turn that record ended began and ended, when its open turn began, and its owner job,
  read through `through`: a summary's records repeat any update through it.

A page sees at least what the observation applied. A host places an update's record at the
ordinal `apply` reports, counted on from the snapshot's `views.entries`: a record at an ordinal a page
holds is one the page already shows, and every later one is news. Requests and jobs read as the
snapshot holds them where it holds them, and as their page read them otherwise; a page in flight
when the session lets a job go may have read it before its final view, which `apply` hands over in
`unheld`, as it hands over a request a newer one replaced in `superseded`.

### Inspection and host records

A viewer's `Output` inspects a job's output for the host: the whole of it
(`Output::whole(job)`), or a page of one field as a model's `jobs` read selects one (its
`field`, `start`, `unit`, `offset`, `limit` and `pattern`). It does not claim jobs or consume
agent notifications. Its `files` name each file a field of the job is kept in and the machine
holding it (`job::FilePlace`): the session host, or the job's target. A page of a field kept on
a target can use the part the session holds. For delegated script calls even the preview
in `Output::whole` may need a read from
[the root's snapshots](../reference/job-output.md#script-calls-on-a-connected-root). A viewer
reaches the root's files over the session's connection, without waiting for an offline root.
When a snapshot is unavailable the preview can still show retained text, but not JSON held
only on the root. A text page tells how many lines the field has. Its `next_byte` says where in the
field's bytes the page that follows begins, which that page passes as `Output::byte`, so it
reads only its own. Past the held part of what a target beyond the root keeps, a page is
refused `Refusal::Unheld`, which names where the rest is kept and how large it is. A finished
job's `JobEnvelope.outcome` is what its result says of how it went, where its tool's hints
name such a field: a command's exit status.

`Viewer::follow_output(output)` follows what `output` selects: it answers that read, then an
`OutputSubscription` whose `recv` yields an `OutputPush` each time the job writes output or
moves, however often it did meanwhile. Following the whole, each push is the whole again
(`Replaced`); following a page of a field, each is the page that follows the last one held,
from where that page said the field goes on (`Followed`), until the job ends and the field with
it. A read refused for good, of a job that has ended or past what the session holds of a field
the viewer does not reach, is pushed as `Ended` with its refusal, after which nothing more is
pushed. Its reads take their turn of the one a session's subscriptions make at a time. Across
a connection, a subscription that falls behind follows afresh, its next push `Replaced` with
the page it first asked for. Like `Updates`, it ends with `Missed::Closed` once
what the viewer viewed of the session closes; as a product's page does, it holds nothing of
the viewer where the session is served, and a client's keeps the viewer it was made by.
`cancel_job` is the separate operation that requests
cancellation, a viewer's `CancelJob`. The observation's `warnings` and `mcp` expose startup
diagnostics and MCP discovery outcomes without inserting diagnostics into model context or writing directly to a
terminal; neither changes once the session has read its workspace, which one on a root in its
own process has as it opens.
`record_status` likewise records host-facing status, not a user message; a viewer's `Note`
calls it where the session journals.

`TodoItem` and `TodoStatus` are exported by `skyhook_display::session`. Hosts projecting
checklists from records apply `SessionEvent::TodosReplaced` and the reconciled todos in
`SessionEvent::Compaction` checkpoints in sequence. Both replace the owning agent's entire list;
child-agent lists remain independent.

## Interruption, continuation, and shutdown

A front end sends `Prompt`, [queue operations](#queued-prompts), `StartScript`, `Interrupt`,
`Continue` and `Shutdown` through its [viewer](#the-display-interface).

`Prompt` submits input and waits for its turn. `Interrupt` stops active
turns while retaining child jobs for continuation, and returns how many turns and unstarted child
agents it stopped, and calls it withdrew from waiting on what a reopened session reads from a
[root its host connects](#the-sessions-root). It also stops a script a front end started
with `StartScript`, whether or not its agent has a turn to stop, and counts that agent once:
the script's job ends cancelled, with every job and child agent it launched that still runs.
A script
a turn called ends the same way if it is still running in the foreground when its turn is
interrupted; one started in the background (`bg: true`), or moved there, is not that turn's
work to give up and runs on. If it stopped any turn, agent or script, job deliveries start no
turn until
`Continue` or new input: they stay pending for that request. An interrupt also hands
back a pending `Prompt`, which returns `Interrupted`, and holds what is queued for the root
(see [Queued prompts](#queued-prompts)). A stopped child keeps any input accepted from its
owner that it had yet to take, even if a redirect stopped its call before it installed the
child. In the same session it takes that input once, after its launch prompt and before any
follow-up that restarts it. Queued prompts are checked when a request boundary takes them,
all of them as one batch. A batch the session refuses fails the turn, whose `AgentFailed`
record says why, and the stop holds it: each prompt can still be withdrawn until `Continue`
takes the batch to try again under its selection, together with anything queued since. It
checks the batch as a request boundary would before it changes anything, and from then on
the root runs it as a turn: a batch those checks or the selection refuse is held again
unchanged, together with anything queued meanwhile, and the call returns why; so is one an
interrupt stops first. A turn the batch began rests once every held prompt is withdrawn; one
it stopped mid tool loop stays failed for `Continue`. Closing the session drops what is
held. A job cancelled by `cancel_job` or a model's `control` is not restarted by `Continue`,
then or after a reopen; a cancelled child agent still resumes when it is sent input. The
request is journaled as it is made, of a child still running too, so it holds whatever end
the child then publishes, a failure its work met first included, and though the process stops
before the cancellation settles. An interrupt or a closed process journals no cancellation,
so it takes nothing from what `Continue` restarts. `Continue` restarts a child a script launched
only while that script still runs and only if it was interrupted, so never after a reopen, and
nothing beneath such a child that it leaves ended. Otherwise it resumes when it is sent input.
`Continue` continues failed or interrupted work without duplicating its input and can
select a model or mode for the continued root turn. Before restarting children it checks the
root selection it would apply, including on a reopened turn without queued prompts. A missing
model or a model that cannot take the retained or incoming images refuses the continuation.
A child-only continuation needs no root selection. A later failure, such as a provider failing
to open, does not undo restarts. When the root takes a new turn, `Continue` returns once it
has begun, before it ends, so a later interrupt stops it. The answer distinguishes that turn
from resumed children alone. A root waiting on them can still take a selection with a held
batch when the wait ends.

The first prompt, queued prompts, continuation or script of a session reopened on a
[root its host connects](#the-sessions-root) waits for what the session reads there;
`SessionHandle::resume_work` waits for it on its own, for work the host prepares before sending
it. An interrupt withdraws every call still waiting on it, even one whose read finished as the
interrupt landed: each returns `Interrupted`, starts nothing, and counts in what `interrupt`
returns. The interrupt leaves its turns continuable as any interrupt does. `shutdown` withdraws
the calls waiting in the same way and returns only once each has ended.

Use `Harness::resume_session` to reopen durable state. The session opens to view: it journals
nothing, and its observation reads it stopped at its last activity, until the first call that
changes it, such as a prompt, a continuation, a script, a status, a title or a job
cancellation. That call first prepares the root agent; if that fails, for example because its
provider cannot open a conversation, the call fails and the session stays viewed. Otherwise the
runtime reconciles interrupted work in one transaction before starting agents. If a call
still lacks a result but its job has a saved outcome, activation uses it to answer that call
instead of also delivering a job event. Shutting down a viewed session stops nothing and
journals nothing: it closes the session, releasing it for another open, and later calls that
would change it are refused. Work the previous process left open is
recorded as ending when that process last did something, so reopening a session is not activity;
record times therefore need not increase with sequence. It opens fresh provider contexts and does
not reuse old network resources.
A root turn that failed or was interrupted before the session closed can still be continued. A root
that closed idle with job deliveries pending resumes interrupted too, so `Continue` or new
input delivers them.
Journaled agent settings remain the baseline, subject to restrictions imposed by current host
configuration.
A session whose root's recorded model is no longer configured still opens and activates, and
`warnings` says so: calls that only write, such as a title, a status or a job
cancellation, work as usual. Only running the root fails, with `HarnessError::UnknownModel` and
before anything is journaled: a script, or a `Prompt`, a `Continue` or an
`Enqueue` of which no prompt names a configured model. A selection naming one
replaces the model, as does `Activate`, which a viewed session journals in the
commit that activates it. Job deliveries that would wake the root before then begin a turn that
fails as any failed turn does, journaled, and stay pending for the input that names a model. A child whose own model is gone restarts
on the root's, journaled as a model change; with the root's gone too, its restart fails alone.

Await `SessionHandle::shutdown()` before releasing the host's session owner. Shutdown stops runtime
producers, drains accepted job and journal work, and closes MCP and remote resources. It interrupts
the session as a crash would: child agents still running end interrupted and can be continued once
the session is resumed, and other running jobs are cancelled. Once it has
begun, new prompts, `continue`, host scripts, new jobs, and input that would restart a finished
job are refused with `SessionError::Refused`; input to a running job and answers to its questions
are still accepted. The
journal remains available so the host can append a final status after observing shutdown errors;
await that append, then `SessionHandle::close()`, which releases the session so it can be opened
again at once rather than once every handle has dropped; closing a closed session does nothing. Closing also prevents retained output
handles from writing to the session; already saved output remains readable. Dropping the last
`SessionHandle` without shutting down closes the session as a crash would leave it and stops its
agents and jobs; resuming it settles what was running. A session closed with nothing journaled, such as one
whose `new_session` caller gave up, is removed.
A write the session journal cannot take stops the session as a crash would: the call that met it,
calls it cut short and every later call return `SessionError::JournalFailed` with the first
cause; `shutdown` and `close` report it too and still release the session. Its observation reads
the phase as failed and otherwise shows what reopening the session would; an observation attached
before then no longer follows it once it folds that phase, and observes again.
A session belongs to the Tokio runtime that created or resumed it: use it only from that runtime,
and keep the runtime running until the session is closed.

## Embedded shim catalog

The library's shim catalog is empty by default. Supply `remote::EmbeddedShimCatalog` through
`HarnessConfig::shims`, or as `launch::Hosting`'s `catalog`, to enable execution on
named targets.
The binaries embed their own catalog; library hosts do not inherit their artifacts.

`EmbeddedShimCatalog::from_embedded_assets` accepts names of the form `platform-arch` (for
example, `linux-aarch64`), skipping names with an extension and refusing any other, and a loader
that returns a named artifact's bytes, which may read them from wherever the host keeps them,
such as a directory named at run time; `platforms` lists the platforms it holds a shim for. The catalog calls the loader when a connection first
needs an artifact, and keeps one read of it: each artifact of the destination's declared `os`, to learn what may be
installed there, and the one for the destination's platform and architecture, which it deploys as
read. A missing matching artifact produces an explicit deployment error.
See [remote transport and shims](remote-transport-and-shims.md) for build, packaging, and deployment
behavior.

## Reading a session archive

`SessionStore::read_records(root, id, host, schema).await` returns every record of a session
`host` made, of `schema`, in sequence order, from a
read-only database snapshot without acquiring the session's writer lock: an explicit export of the
whole journal. A live owner may continue writing; archive inspection neither takes ownership nor
resumes unfinished work. These archive reads check the [session format](architecture.md#database-formats)
just as opening the session does.

`SessionStore::summary(root, id, host, schema).await` reads a session list row without
decoding the whole journal, including its title as `SessionStore::title`
reads it, in `last_millis` the time of its newest record that `SessionEvent::is_activity` (closing
a session is not), and, in `turn`, the failed or interrupted turn that resuming the root agent
would continue, as `Stopped`, or else `Idle`. `turn` reads only the root's journaled turns, so a
session that closed idle with job deliveries pending is `Idle`, yet resumes interrupted.
`SessionStore::stats(root, id, host, schema).await` reads, the same way, the statistics `skyhook stats` reports:
aggregates over the whole journal, with memory for the agents, models and tools it reports, not
for the requests it counts. `SessionStore::stats_row(root, id, host, schema).await` reads
just that session's `stats --list` row, without the breakdowns. `SessionStore::found` reads
the summary and, when asked for prompts, the first prompt, if any.

`SessionStore::is_open(root, id).await` checks the lock, not the journal or its format. It
reports whether a store in any process holds the session. It takes the session lock shared
for an instant; an open racing it retries once before failing with `AlreadyOpen`.

If you build the host in a separate workspace, copy the `LIBSQLITE3_FLAGS` setting from
Skyhook's `.cargo/config.toml` into yours so [SQLite connections](architecture.md#sqlite-connections)
use separate page caches and do not contend over allocation counts.

## Reconstructing model calls

Reconstruction reproduces the exact inputs at the shared `Provider` boundary, not
codec-specific request bodies or authentication headers.

- `model_context` stores a `ModelContext`: the purpose, named model-profile snapshot, assembled
  system segments (including harness instructions and location), tool descriptions and schemas,
  and optional response schema. Its `template()` derives the history-free `ModelRequest`,
  including the model ID, reasoning setting, and output limit. Context records describe request
  settings, not the lifetime of a `ProviderContext` resource.
- `model_requested` identifies one frozen logical request before its first invocation. It references
  the context record and stores the checkpoint it opens with, its history as the agent's commits
  through a message sequence, `tail` as exact inline messages, and `history_lifetime`. When a summary
  records `from` after overflow, keep the opening exchange and all messages starting at `from`.
  Between them keep only user and parent text and assistant text, in the original order and
  roles. Omit messages left without content. The omission notice is part of `tail`.
  Retries refer back to this
  request using `model_attempt_started`, with separate failure/interruption or completion outcomes.
  Ordinary requests reuse a context record while their settings remain applicable; summarization
  has a separate context with its structured response schema.
- `compaction` stores the summary's sections with each entry as the summarizer wrote it, the
  selected jobs as handed over, the agent's jobs under way during the summary that no model
  call started, retained original message references, covered frontier, the summary attempt
  that produced it, the reported occupancy that triggered it (none after an overflow), and
  reconciled owner todos.
  `CompactionCheckpoint::message` renders the message that opens the replacement history from
  them, and `CompactionCheckpoint::parts` gives what a person is shown of them.
  History and todos become active together after persistence.
- The journal stores runtime state and job events as structured data. A reconstructed context
  places the state recorded with each request before its response, back to the latest checkpoint
  or mode switch. Codecs decide whether to send it.
- Reconstruction resolves those references and inline values. It does not consult current
  configuration or live jobs. Runtime state, job events and a checkpoint's opening message are
  rendered by the current state renderer, job-view and job-creation serialization and checkpoint
  renderer, which are therefore part of the session format: a change to any of them is a
  database version bump. Failed and interrupted
  requests keep their recorded inputs; usage identifies the originating request, including summary
  requests and failed attempts.

Attachments and tool images reference content-addressed blobs by SHA-256;
`SessionStore::load_blobs(&mut request, &mut cache)` loads their contents for provider
encoding, reusing and then keeping exactly this request's blobs in `cache`. It needs an owning
`SessionStore`; unlike `read_records`, opening a store acquires the session's writer lock.
Reconstruction does not repeat the external call.

The `ModelRequest` contract preserves the typed context entries and `history_lifetime` cache hints.
See [history, transient state, and caching](architecture.md#history-transient-state-and-caching)
for their semantics and provider rationale.

Source: [configuration admission](https://github.com/kryesh/skyhook/blob/main/crates/skyhook/src/config/runtime.rs),
[session handle](https://github.com/kryesh/skyhook/blob/main/crates/skyhook/src/agent/handle.rs), and
[observation](https://github.com/kryesh/skyhook/blob/main/crates/display/src/session/observation.rs).
