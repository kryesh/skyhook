# Embedding

The `skyhook` crate is the Rust library. Hosts supply configuration,
a root, the directory sessions are kept in, skills, the user's instructions, model
selection, and interaction handlers rather than depending on terminal UI
state. See [library architecture](architecture.md) for responsibility boundaries and the internal
request lifecycle. What a session records and a front end reads of it, its identifiers
(`skyhook_display::identity`), messages, jobs and capabilities among them, comes from
`skyhook-display`. The tools' vocabulary, such as diagnostics and execution locations, comes from
`skyhook-tools`, the YAML reader, target names and a configuration file's targets from
`skyhook-config`, types the library shares with the remote shim, such as operations, credentials
and job identifiers, from `skyhook-worker`, and generic primitives, such as `enums::NamedEnum` and
`bounded::Bounded`, from `skyhook-base`; a host depends on them beside `skyhook`.

## Configuration and model hints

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
  The check is the host's: `Config::refusals` is what `from_yaml` checks, and takes
  the host capabilities a product declares. `decode` also takes a `Reach`: `Process` for a
  document the host's own, `Document` for one whose author may not have the host read
  anything for it, where a credential that names an environment variable, a file or a
  command is refused and only a literal value is admitted. `skyhook::config::process`
  decodes one tree the same way.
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

Before sealing a `Config`, hosts can edit a configured model's profile through
`model_profile_mut(&ModelRef)`, which returns `ConfigError::Model` for an unknown provider or
model. Clearing a hint removes that model from the choices offered to agents, not from the
configured catalog. Hosts can also assign the public `default_model: Option<ModelRef>` before
calling `into_runtime()`, which validates the selection. Edits affect the new runtime generation
only, not previously sealed configurations.

## Products and launching their sessions

A product is a library on `skyhook` alone. It implements `skyhook::product::Product` with two
types of its own beside the shared configuration, the `schema` of its sessions (see below;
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
(`Refusal::Required`). A host offers and opens a
product only in a kind of place its `Rooting` names.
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
every product hosted. A hosted product tells its `profile` and `schema`, the sections of its
settings that layer by name (`named`), the least trusted layer that writes them (`writer`),
and whether a merged document decodes as its settings
(`admit`), and is `configure`d for a launch from `product::Launching`: the host's
`Config`, the merged settings document, the sessions directory and the request. It decodes the settings, consulting nothing beyond what they write, takes
the product's default launch choices, and configures it as `launch::configure` does.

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
- `launch::startup::Startup { host, remembered, approvals }` is the product as the front end
  started it, and `new_session(attendance, &blocked)` the launch of a new session; the
  display interface reopens a kept one from it, with the blocks its journal holds. Either
  removes what the session blocks from every mode of the configuration, then admits the
  configuration and selects the model and mode a new session's root is offered: the front
  end's `remembered` choices while configured and someone attends, else the configured
  defaults. The model and mode a session starts on are its opening's to name. Every launch
  is prepared there, once for each opening; a kept session this product cannot open is
  refused there.
  A `Fixed` root's only mode is the configured default, so no other is remembered or named.
  Persisting the remembered choices is the front end's own. The host says how the launch's
  sessions are approved (`launch::Approvals`): `Mode`, where each session's
  [approval mode](#what-a-session-asks) decides and a batch job allows every call, or
  `Policy(policy)`, its own policy alone, which no viewer switches: what it allows runs
  unasked.
- `launch::Hosting` is what the front end supplies every session the launch opens; the library
  finds none of it itself. It holds the `root` the root agent works at (see
  [the session's root](#the-sessions-root)), the host's own
  `skills` (`HostSkills`), which the `skill` tool offers under the workspace's, the host's
  `instructions` (`HostInstructions`: `load` reads the user's from the first of some
  directories holding an instruction file, `written` takes the system's and the user's text
  the host keeps), which every agent is given before the workspace's, the shim `catalog`
  remote targets bootstrap with, the
  `spill` directory, if any, where job output too large for a journal is kept, and the
  `machines` (`remote::MachineHost`), if the host links machines a session may use as
  targets: `machines` answers them as definitions of `Endpoint::Daemon` as the session reads its
  targets, the lowest layer beneath the configured ones, with the name of the machine the
  session is rooted on; `connect` is asked with a `MachineRequest` (a machine's id, the
  workspace to serve and the target's name) for a byte stream to a worker there under
  `RootConnector`'s contract. Without it, a session has no machines as targets. What belongs to the workspace, its instruction file and the `.agents/skills` of
  it and the directories above it, each session reads itself: through its root, with the
  operations its tools run there, and so are the `targets` of the configuration file a root
  was given (`skyhook_root::Root::configured`), which a session takes as a layer over the host's.
- `skyhook::attachment::read_attachment` reads a workspace file as a prompt attachment.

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
(`launch` for a new one of a product in a place, with its hosting; `startup` for a draft's
catalog of one in a kind of place, which reaches nothing that would host it; `resume`, asked before every
resume whether the session is open or not, answering with the product, the kind of place, and
the startup and hosting it is opened afresh on if it is closed, `Resumed::Reopened`, or
letting it be joined only while open, `Resumed::Joined` with the reason it is not reopened,
and refusing one it keeps none of as one it never heard of), keeps a new one (`created`, told the MCP servers it was opened with, which a host that keeps
them narrows the launch it resumes the session on to), lists those it keeps (`kept`, each with the product
that created it: every read of saved sessions, their accounting and pages included, is of
these alone) and the directory it keeps them in (`sessions`), says whether its front end may still act (`admit`, asked before every call),
lists the machines it may root a session on (`machines`, none by default), performs the
account's chores, its provider logins, configuration and skills (`account`, refused by default
with `Refusal::NoAccount`), and is told as each closes, or an opening of one is given up (`closed`). A `skyhook_display::Place` is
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
whatever its place: one nobody views closes once nothing of it runs and no stop holds what is
queued for it. A session's root going away is its host's to tell, with `end`;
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
- `Product::survey(&self, sessions: &Path, Vec<SessionId>, Disclosed)` and
  `Product::inspect(&self, view, sessions: &Path, SessionId, Disclosed)` return the
  product's `page::Page` of the given sessions kept in `sessions` (those its host keeps for
  the front end, of which a session of another product is not among its own), and one saved
  session as its extension's view `view` shows it, both read without opening a session or
  configuring anything, so they are read where the product cannot be launched, and
  supplying what the `Disclosed` shows (see
  [Per-session views and actions](#per-session-views-and-actions)). A front end reads them
  through the display interface's `Survey` and `Inspect`. The default refuses both: the plain
  product has neither. The security product's survey lists its runs, and its inspection is a
  run's Research page.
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
  unset), and the next such call runs it again before its work.
- `SessionExtension::scope(&self, &SessionHandle) -> HookFuture<'_, Option<ScopeForm>>` is the
  scope a session runs under, as the factory's form holding those values. The terminal
  reads it as it begins a session it opens rather than starts from a draft (a resume, or a
  switch to another session) and shows it frozen at the top of the root's conversation. The
  default is none.

Hooks before `opened` create no sessions and write nothing to stdout; a batch run prints the
session ID first. A product that keeps its own data in each session declares it as
`Product::schema`, a `session::Schema` the host sets as `HarnessConfig::schema`: the
harness creates every session from it and opens only sessions of it. `Schema::extended(image,
seed)` takes the tables as a `ProductImage` and a function that fills their dictionaries in a new
session (`Seeding::Fill`) and checks them on an open (`Seeding::Check`).
`ProductImage::layered(ddl, revision)` runs the product's DDL over the journal's image as each
session is created; the revision is the product's alone, and any change to its tables takes a new
one. A plain host passes `Schema::JOURNAL`. A session database's header carries one number, its
schema's (`Schema::version`): the library builds it from the journal's format and the product's
revision, so a change to the journal moves every product's number and a change to a product's
tables moves that product's alone. A session also records the host name of the product that
made it. Every open, summary, statistics read and inspection is given a host name and a schema
and refuses a session whose number is not that schema's, or that another host made, with
`SessionError::Unsupported`, whose `Foreign` says which: another product's session, at its
number or at the same one, or one a build of another journal format left, is refused before
anything of it is read. The session switcher leaves such a session
out and `--resume` refuses it before `prepare`. The harness hands the extension's state and
events the tables as an `ExtensionDb` on the session's own writer and read pool;
tools reach them through `ToolContext::extension()`, and the extension's terminal hooks through
the session (`SessionStore::extension()`); a write whose commit failed reports `Unconfirmed`, since it may have committed.
`ExtensionDb::inspect` reads them read-only without opening the session. `HookFuture` is a boxed `Send` future returning
`Result<T, skyhook::product::Error>`.

Files of the product's own are files of the session's [root](#the-sessions-root), and
`tool::RootFiles` is the product's one way to them: a tool takes it from `ToolContext::root()`,
and the extension's state and events are handed it beside the tables, as a `HostSession`. It
offers the file operations the built-in tools run, performed alike on a root in the session's
process and on one its host connects:

- `resolve(paths)` resolves each path in the root's workspace as its `PathKind` is used (an
  existing entry, a file to write, an entry to remove), and gives for each the path as asked,
  made absolute, and the entry found or why none was. The others take the paths it found.
- `write(path, bytes)` and `copy(source, path)` create or replace a file, its missing parents
  created; a copy's bytes never leave the root.
- `remove(path, recursive)` removes a file, a link itself or a directory.
- `digest(files)` takes the SHA-256 of regular files where the root holds them, so only
  digests cross to the host, and names the first it cannot read.

None of them is a tool call: they create no job and ask nobody, so a product's tool runs them
on the capabilities its caller was admitted with, and it is the product that keeps them to its
own directories. Each waits for a root that is being connected, and fails as a call on an
unreachable target does.

### Per-session views and actions

`SessionExtension::views()` returns the stable titles of the session's read-only views. In the
terminal they are tabs after Conversation, Requests, and Jobs, sharing their keyboard cycling and
clickable headers, and each takes the frame below the tab strip, keeping only the footer, any
prompt awaiting an answer and the live agents: a column beside the page on a terminal at least
100 columns wide, the usual band below it on a narrower one.

`refresh(view, SessionHandle, Disclosed) -> HookFuture<'_, Arc<page::Page>>` loads
`views()[view]` off the UI thread, as the extension's own session sees it; returning the same
`Arc` for an unchanged page spares the host laying it out again. A `Page` is a list of typed blocks:
`Facts` (label and value pairs), a `Pipeline` of stages, `Panels` of labelled values and
meters, and `Section`s, collapsible tables of records that each open to their detail, each
column keeping its cells to the side its `Align` names (`Right` for numbers). Cells
carry a `Tone` and a `Weight`, not a colour or a font. The host lays the page out with its own
theme, reflowing panels
and dropping section columns by priority as the width shrinks, and owns disclosure and
scrolling, so a product needs no terminal code. `Disclosed` says which sections are open, how
many of their records to supply (`Disclosed::PAGE` at a time), and which records are open,
each with how many of its detail's continued entries to supply, likewise a page at a time: supply
records and detail only for those, and mark a detail that has more entries than it shows. A
front end reads a view through its viewer's `Paged` operation; the terminal reads the shown one
about once a second and again at once when the viewer opens or closes something. One of a
session's pages is read at a time, a read that takes longer than ten seconds is refused, and
one its front end no longer waits for is dropped: futures must be cancellation-safe. Sanitize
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
  capabilities without what the draft blocks, and what a new session's root is granted in
  it), each configured MCP server with what an agent must hold to use it and whether a new
  session gets it unless its opening says otherwise (`default`, which only a host's own
  layers turn `Off`; `default_mcp()` collects those `On`). Beside it the draft holds the
  `model` the launch selected for a new session's root, the configured `default_mode` and
  the product's scope `form`. It holds no provider settings. Across a connection the call is `Draft`, and a remote
  client's `filled` form is applied to each catalog it answers.
- `call(List)`, every saved session as a `SessionRow`: the product that created it, its
  `Site` (where its root works: the own place, the scratch place, a machine by id, with its
  name while the account may use it, and the workspace there, a command line by id and name
  with the directory its terminal served, or `Deleted` with what was deleted, a machine or a
  command line), its `SessionSummary`, and who held it
  open when the list was read (`Held::Here` for this process, while it is opened, live or
  closing, `Elsewhere` for another, `Free`, or `Unknown`). A session live here has its row as
  its session holds it now: its title, its mode, its root's `turn` as its activity says
  (`Idle`, `Working`, or `Stopped` with how), not as its journal leaves it, which reads a
  turn still running as one a resume would continue, and whether it is `asking`: a prompt
  it asked stands unanswered. Any other session's root is `Idle` or `Stopped`, and it is
  never asking. A session whose summary cannot be read, or that the product could not open as
  its own, is left out.
- `call(Stats { session })` and `call(StatsList)`, the `SessionStats` of one saved session,
  or of every one whose journal can be read, as `stats` reports them.
- `call(Survey { product, open })` and `call(Inspect { session, view, open })`, a product's
  pages of the saved sessions, which its product's `survey` (of that product's sessions among
  those listed) and `inspect` (of the product that created the session) read, with what
  `open` discloses. Neither opens a session, and neither is bounded or revised: a front end
  reads them when it shows them. `skyhook-security runs` prints the survey, or a run's
  inspection with `Disclosed::whole()`, as plain text. Each of these reads only a session the
  host lists for the front end, and refuses any other as one it does not keep.
- `call(Machines)`, the machines a new session may be rooted on, each a `Machine` with its
  id, name, owner, platform and whether it is connected now; none where the host links none.
- `call(Account::Configuration { product })`, the configuration a new session of the product
  launches with for the front end's account, as a YAML document in the form a configuration
  dump takes, each entry and value the host's own layer defines named with no value;
  and `call(Account::Skills)`, the skills the host holds for the account, `Described` by name, each by
  the layer that holds it rather than a path on the host (`Shown::Held`). The account's
  provider logins are `Account` chores too. Hosts that keep nothing for an account, such as a
  terminal's own launch, refuse every one.
- `open(Opening)`, which creates a session (`Opening::New`, with its product and place, the
  root's model, one of the catalog's modes for it to start in, the scope form's answers, if
  any, the approval mode it starts in, the catalog's when it names none, and the catalog's
  MCP servers it gets, of which a name the catalog does not list is refused, a model as
  `UnknownModel` and a mode as `UnknownMode`, as a draft whose configuration changed since its
  catalog was asked may name them, and an approval mode where the catalog offers no choice, or nobody attends
  the session, as `Unswitched`; a front end names a mode and never capabilities to grant) or
  resumes one (`Opening::Resume`), and returns its `Viewer`. Either says whether anyone
  attends the session. A new one names what it blocks, as a mode may list it: removed from
  every mode for its root and children, and journaled, so each resume, from any front end,
  blocks the same. Resuming a session already open through the same `Sessions` joins it, as
  another viewer of the one session, as it runs, whatever the joining opening says; opened
  anywhere else it is refused as already open.
  A session being opened or closed is not joined: it is opened afresh once that is done,
  whatever its old viewers hold; the host is asked again after every wait.

`Viewer::facts()` is what never changes while the session stays open: its id, root agent, its
own `catalog` (that of the launch that opened it, its product among it, its modes without
what it blocks, renewed only as it is opened again, and none of a draft's starting values:
its root runs on the model and mode its outline names), whether anyone attends it, as the
opening that opened it said, what it blocks (`blocked`, as it was opened: the blocks its
opening named, or that its journal holds as it is opened again), and the titles of the
product's views. A viewer that joins it is
told the same.
`Viewer::entry()` says whether its opening launched the session (`Entry::Launched`) or joined it
where it was open (`Entry::Joined`): a front end that roots the sessions it launches, such as a
tethered terminal, stops only those as it quits.
A viewer follows its session with `observe()`, its live part and the stream of what follows
it (see [Host observation API](#host-observation-api)), and reads it with:

- `Outline`, `Load` and `Title`, which read the session's history (see
  [Reading history in pages](#reading-history-in-pages)), and `Output`, which inspects a
  job's output (see [Inspection and host records](#inspection-and-host-records)).
- `Grants { agent }`, what an agent holds as the session holds it now: `running`, its
  journaled capabilities narrowed by the session's ceiling and depth limit, and, for the
  root, `sent`, what each mode the catalog offers would grant it, of those that sending its
  next message in would change what it runs (another mode, a configured redefinition of its
  own, or different grants). The answer stands until the agent starts or changes mode, so a
  front end asks once for each and looks a chosen mode up in what it holds.
- `Paged { view, open, known }`, the product's view `view` of the session
  (see [Per-session views and actions](#per-session-views-and-actions)) with what `open`
  discloses. The reply is `PageRead::Changed { rev, page }`, or `Unchanged` when the page is
  the one sent at revision `known`: a product that returns the same `Arc` for a page that
  did not change has it sent once.

and sends it its commands with:

- `Begin { model }`, once the session is opened and before its first input. It runs a new
  session's extension `opened` hook, once however many viewers begin, switches
  the root to `model` if one is named, and answers with the extension's `scope` once what it
  journaled is in the session. A root in the middle of a turn runs the next work it takes that
  names no model on `model`, which `Begin` does not wait for: the turn may wait on a question
  only a viewer can answer. Work that names a model runs on that one, as it was selected when
  sent. The newest such choice stands until a prompt, queued prompt or `Continue` that names
  its own model replaces it. One the session cannot take is the refusal of that next work, as
  for a prompt sent on it.
  A viewer whose `Begin` fails leaves, and the next `Begin` runs the hook again. A front end opening a session calls `Begin`, then `observe()`, so its first
  snapshot holds what beginning did, then reads `Outline` side by side with every page it shows
  first.
- `Prompt { text, attachments, model, mode }`, which submits a user message and waits for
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
- `Enqueue` and `Withdraw`, which queue prompts for the root's next request boundary and
  take one back (see [Queued prompts](#queued-prompts)).
- `Interrupt`, which answers how many turns, unbegun child agents, agents' scripts and
  waiting calls it stopped, and `Continue { model, mode }`, which continues failed or interrupted work
  for a front end whose next message would go out on that model in that mode: the root's
  turn takes each only where the root runs another, and both where a stop holds what is
  queued, which it tries under them. It answers once the continuation is taken:
  `Continued::Nothing` when no retained turn was failed or interrupted,
  `Children { resumed, unapplied, revision }` when only child agents restarted (a root still running or waiting on them
  keeps its model and mode, which `unapplied` says the front end's differ from), and
  `Root { revision }` when the root's turn went on; a viewer that has folded `revision` has
  seen what it restarted run. How a continued turn ends, the session's updates say, as they
  say of every turn.
- `Activate { model }`, which runs the session with its root on `model`, as one whose root's
  model is no longer configured must before the root runs again; a root in the middle of a
  turn runs the next work it takes that names no model on it, as for `Begin`.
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

A front end that takes input while its session works queues it: `Enqueue { prompts, seen }`
queues each `Queued` (its text, attachments, and the model and mode to send it on, where
named), in order, for the root's next request boundary, and answers `Enqueued { rows,
revision }`: the rows they are, which the session's observation shows from `revision` until a
boundary takes them. Everything queued when a boundary takes it is
one submission, committed whole or not at all, and a root at rest starts a turn with it. A
prompt that names a model or a mode the session does not have refuses the whole call,
which queues nothing: the refusal is `UnknownModel` for a model and `UnknownMode` for a mode.

What is queued is the session's, not the viewer's that sent it: the root's `activity` in the
observation lists each prompt as a `QueuedRow`, with its `RowId`, its text, how many
attachments it carries, the model and mode it names, and whether a boundary is taking it.
Any viewer may take one back with `Withdraw { row }`, which answers the prompt as it was
queued, or none where a boundary is already taking it or it is gone; a prompt taken back
never enters the history. A viewer that leaves takes nothing back.

A stop holds what is queued: the root's own turn an interrupt or a failure stopped, or a
link an interrupt held at any depth, even one a background agent holds while the root is at
rest. The root's activity says so in `held`, to every viewer, and the stop lasts until a
`Continue` or a new prompt takes it up; cancelling the last child a held agent waits on runs
that agent on. `seen` says what the front end had seen when the prompts were written:
`Seen::At(revision)`, the revision of the observation it had folded, or `Seen::Held` for
prompts it took back from what a stop held, to edit. Prompts written before the front end saw
the stop wait with what it holds, so input written behind a turn is never taken for new, and
breaks no held link; prompts written after it are a new prompt, which runs what is held and
then them as one submission, breaking the held links, and is refused up front, queueing
nothing, where the session would refuse that, as a `Continue` would be. A `Prompt` runs
ahead of what a stop holds, which joins its first request, and is refused up front where
that request could not take what is held under the model and mode the prompt selects. What a
stop holds keeps a session nobody views open; closing the session drops it.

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

Whether it asks approval at all is the session's `interaction::ApprovalMode`: `Ask`, or `Allow`,
in which the host's approval policy allows every call unasked. A session of a launch whose
approvals are `Approvals::Mode` starts in the mode its opening names, or else in the
configuration's `default_approvals`, which its catalog offers, when it is created, and in
`default_approvals` whenever it is loaded again; it holds the mode in memory only, never in
its journal. A front end that keeps one choice of mode for the sessions it opens, as the
terminal does, starts it at the catalog's `approvals` and passes it in each opening: that is
all it needs. Any viewer switches it with
`skyhook_display::SetApprovals { mode }`, which allows and withdraws the approvals pending when it
becomes `Allow`; every viewer observes it in `views.approvals`, and the stream says
`RuntimeEvent::Approvals(mode)` as it changes. A session whose host's own policy approves its
calls, or a batch job's, has none (`views.approvals` is `None`) and refuses `SetApprovals`.

A viewer answers with `Answer { prompt, answer }`, where the `PromptAnswer` is
`Approval(ApprovalReply)` (`Allow`, `Deny`, or `Grant` for the scope the request proposes),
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

`display::serve(sessions, incoming, outgoing, departure, changes)` serves a `local::Sessions` to the
client at the other end of one connection, until the connection ends or `departure` completes,
telling it each `wire::Changed` that `changes` says, the kind of what of its account's changed
and nothing more, and every kind where the connection fell behind; a client follows them
with `remote::Sessions::changes()` and asks again what it shows. The connection is any
transport of binary messages, which the host adapts: `incoming` is a stream of the messages
received, as `bytes::Bytes`, and `outgoing` a sink that sends them; the library has no
transport of its own. `remote::Sessions::connect(incoming, outgoing, versions)` is the client's
end: its `Sessions`, and every `Viewer` and `Updates` it opens, are `Remote` and are used as
local ones are. It answers with those sessions and the work of the connection, a future that
reads and writes it, which the host runs (the terminal spawns it) and which completes once the
connection is lost or the last handle to it is gone; neither the client nor its work needs to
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

The client's first message is its `wire::Versions`: `wire::VERSION`, the display protocol's,
and the product whose sessions it reads with the number they carry (`schema.versions(product)`),
since their records cross. A server that offers that product at another number, or speaks
another display protocol, answers with its own and ends the connection
(`ServeError::Mismatch`), and the client stops with `ConnectError::Mismatch`; each message
names the product and both ends' numbers, and there is no talking across versions. A product
the server does not offer is compared by the display protocol alone, and the client is
offered none of its sessions. A server that speaks the client's versions welcomes it with
what it offers (`Greeting::Welcome { offered }`).
`wire::VERSION` changes deliberately, with any change to what crosses. The encoding of
`wire::Versions` and of `Greeting::Mismatch` never changes, and a test pins their bytes.

A viewer's updates are sent as the connection takes them. A stream whose connection is slower
than its session stops taking the session's updates meanwhile, and lags as an in-process
stream does once it misses more than the session keeps for it: the client gets
`Missed::Lagged` once the updates sent before it arrive, and observes again. Nothing waits on
it, so it costs the session and its other viewers nothing. A client keeps as many updates its
viewer has not taken as the session would, and past that its stream lags too. `watch` on a
remote stream returns nothing: the server reads what streamed of the newly watched agent and
sends it as updates, after which the stream goes on as one in this process does.

A connection that ends refuses every call waiting on it as `Disconnected`, ends every stream
with `Missed::Disconnected`, and refuses each call after it. Its server lets go of every viewer
and stream the client opened, which leaves each session as its viewer leaving leaves it; a
stream holds nothing of its viewer, so a client that leaves a viewer and keeps its stream has
let go of the viewer. No viewer holds a session open, whatever its place: one nobody views
finishes the turn it is in and closes once nothing of it runs and no stop holds what is queued
for it. A session in its front end's
own place (`Place::Own`) stops when that front end goes, as its host ends it.

A connection's transport is the host's: `remote::Sessions::connect` and `display::serve` take
any stream and sink of binary messages that carries a link's message whole.
A tethered command line connects with
`skyhook_link::Tether`, whose display connection's messages these take, and serves the streams
its server opens with `skyhook_root::serve`. A call its caller gives up on is withdrawn before
its message is whole, or else cancelled.

## Constructing a harness and session

The configuration-backed entry point is:

```rust,ignore
let model = config.into_runtime()?.select_model(&name)?;
let config = HarnessConfig::configured(&model, Root::Local(workspace), sessions, host)?;
let harness = Harness::new(config).await?;
let session = harness.new_session().await?;
```

`into_runtime()` admits an immutable configuration generation, including any edits the host made
to the `Config`; `select_model(&name)` binds the host's explicit choice, a `ModelRef` parsed from
`provider/model`, to that generation. Admission and selection precede provider construction,
credential lookup, and workspace access.
`HarnessConfig::configured(&model, root, sessions, host)`
returns what the sessions of the application `host` run with under that configuration, a
struct whose fields the host edits before `Harness::new(config).await` checks it; hosts
supplying their own providers and model profiles can instead start with
`HarnessConfig::new(root, sessions, host, models, default_model)`. `Harness::new` refuses a
default model it does not serve, a model's invalid limits, a starting mode the modes do not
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
A `Prompt`, a queued prompt and a `Continue` may name the `provider/model` and the mode the root
takes them on; one the session does not have is refused before anything is stored, and an
omitted one retains the active model or mode. The root of a product whose `RootMode` is
`Fixed` has no mode but the default. A mode change applies to the root agent from the boundary that
consumes it, not retroactively to children it already started. A session runs the harness's modes
and the ceiling they make, whatever it ran under before. A reopened session reports modes the
configuration redefined or removed among its observation's `warnings` and changes nothing while
viewed, nor when calls such as `rename`, `record_status` or `cancel_job` activate it. The next
work that runs
the root (a prompt, continue, job delivery or `run_script`) decides its mode once: the selected
one, else its own as configured now, or the default mode once its own is gone. A message's
`ModelChanged` and `ModeChanged` are journaled in one transaction with its `MessageCommitted`; a
script's precede the script. Each `ModeChanged` or `AgentStarted` whose definition
differs from that mode's latest journaled one records a new edition, which the journal keeps for
auditing. A viewer's `Grants` read says which modes the root's next message would change what
it runs in.

Each `SessionEvent::TitleSet` records its `TitleSource`: `Prompt`, `User` or `Generated`.
`SessionHandle::set_title(title)` gives an automatic title to a session that has neither a title
nor a first prompt to take one from, and leaves any other alone. `run_script` titles nothing: the
terminal titles a session its script starts with the script's path, and a headless `--script`
leaves the session untitled. `rename(Some(title))` sets the user's title, and
`rename(None)` journals a `TitleCleared` that returns the session to its automatic title.
`SessionStore::title().await` reads the title the session list shows, as a `SessionTitle` with its text and
`TitleSource`: the user's newest title unless cleared since, otherwise the newest `Prompt` or
`Generated` title, otherwise the first text the user sent the root agent, as a `Prompt` title.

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
wherever the host's `remote::RootConnector` reaches: its `connect()` hands over one byte stream
(a `skyhook_worker::origin::transport::Transport`) to a worker serving a directory there, from
the worker's opening, as `skyhook_worker::protocol::serve::serve` writes it for a root's
operations (`skyhook_root::Operations`, at `skyhook_root::VERSION`). A worker serving only
the operations a shim does fails the connection at its handshake. The host names no
workspace for such a root: the worker says which directory it serves, as it resolved it, and
the session runs there from its first connection on. The library hands the connector that
directory after each connection's handshake (`RootConnector::resolved`), so a host whose
spelling of the root may resolve elsewhere later names it from then on.
Dropping the `connect()` future, or the transport's `owner`, must release everything the stream
holds. The machine serving the root hands over the targets of its own configuration file: a
`skyhook_root::Root` made `From<Local>` has none, and `Root::configured(local, targets)` has the
`skyhook_config::target::FileTargets` it decoded from its file as it started, which each
session rooted there takes as a layer over the host's, replacing a host target of the same
name whole. What a root hands over is checked as it is deserialized, as a file's targets are
decoded, and judged beside the host's targets per session. A root in the host's process has
none.

An agent cannot tell the two apart. Its tools are the same, a call on the `root` target runs
on the root wherever it is, and its workspace, operating system, shell and time zone, with the
workspace's instruction file and skills, are the root's. A target that names no `origin`
connects from the root, so with a connector SSH and WinRM start on the root's machine, where
the target's credentials are read too; the host's shim `catalog` still supplies the shims.
The configured MCP servers run on the root as well: a server's command starts there, its
endpoint is reached from there, and the values of its `headers` are read there, never by the
host. A product's files are the root's too, reached through
[`RootFiles`](#products-and-launching-their-sessions). The
host's own skills and the user's instructions stay the host's: a skill it supplies is read on
its machine, and the `skill` call that asks for one first brings the session's copy on the
root, in its user's Skyhook cache directory, in step with it, and gives the copy's location on
the root. The machine serving the root reports that directory as it opens the connection: its
user's, unless `Local::caching_in` names another, or none, in which case no copy can be made.

The session keeps one connection to such a root and asks the connector for another once that
one failed. It needs the root:

- to create a session, whose `new_session` fails with the connector's error, or waits while
  `connect()` stays pending;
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

`resume_session`, `rename`, `record_status`, `set_title` and `cancel_job` reach no root, except
that activating a session whose root agent never made a request renders its prompt, which
does. A wait for the root ends with the work that waits: an interrupt withdraws a call waiting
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
is fixed: `Prompts::edition` renders a mode's instructions for an agent entering it.
`capability_<name>` says whether the agent holds each built-in and declared capability
(`capability_agents`, `capability_security_research` for `security.research`); `mode_<name>` says
whether the agent tool offers the agent each mode, false for one its templates name that
the session does not configure (`mode_sweep_part` for `sweep-part`). Each character of a
name but an ASCII letter or digit is spelt `_`.

The journal keeps what rendered: a mode's edition records its instructions' text, and an
agent's prompt as sent. A resumed agent keeps its recorded prompt until a mode change rebuilds
it, and a reopened root whose mode now renders otherwise warns of a changed mode. One whose mode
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
  responses keyed by agent and logical request (their streamed blocks in arrival order, then the
  authoritative blocks once the response has ended; an agent's responses are its latest turn's,
  and one that settled without committing, failed or interrupted, stays until the agent's next
  agent request, as a reopened session also shows it); `context`, the context gauge, each agent's
  occupancy as its last committed response reported it, cleared by a checkpoint; `entries`,
  how many entries each agent's transcript holds; and `prompts`, what the session asks whoever
  attends it and nobody has answered (see [What a session asks](#what-a-session-asks)), which
  no record carries.
- `usage`, the usage each agent's requests reported.
- `mcp`, what each MCP server the session gets came to on its root, and `warnings`, what
  starting the session warned of: until its root's tools are prepared, each server it will start
  unstarted and its host's warnings, then what the read found, which one
  `RuntimeEvent::Prepared` tells.

`Updates::recv` yields each `Update` in the order the session published it, and `try_recv` one
that is already waiting. Fold an `Update::Event` with `ObservationSnapshot::apply`, in the order
it arrives. Once the session no longer runs
(viewed, failed or closed), the snapshot reads every request, response, job and turn it left going
as interrupted at its last activity. `apply` returns what an update changed beyond what it
carries: `entry`, the ordinal its record took in its agent's transcript (none for a record the
snapshot already folds); `stopped`, the jobs and requests read as interrupted that way, which no
update of their own reports; `requests`, the requests its record changed; `superseded`, the
request of its agent that a newer one replaced, as it left it; `fact`, what the fold decided of
its record that presenting it reads (a `skyhook_display::session::Fact`: the request an assistant message
committed under, the message whose call a result answered, or that a failed turn ended on its
request's failure); and `unheld`, the jobs the session let go of, as they left them.

`RuntimeEvent::OutputChanged { job, invocation }` reports that a run captured output after its
output was last read, by any reader. It is a notice: it carries no output, folds to nothing and
takes no revision of its own, so a snapshot that has folded every other update stands at the
session's revision. Read it with the viewer's `Output`. No further one is posted for that run
until its output is read again or the run finishes, whose job update reports the final output.

Live response text arrives in the stream, for the one agent whose conversation the front end
presents: `Updates::watch(agent)` names it, or none. Where a response of the watched agent
streams, the stream yields an `Update::Response`, a `Streamed`, which
`ObservationSnapshot::streamed` folds into `views.responses`. Its `change` is the response whole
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
its viewer: `Outline` is `agents()` with the jobs that own those agents; `Load { agent, want,
page, list }` is one page of an agent's history (`Want::Transcript`, `Requests`, `Roots`, or
the `Children` of the parents it names) with what showing it reads, which is the jobs a
transcript page's records show and a bounded number of child pages, nearest first, under each
script among the jobs read; and `Title` is the session's title. A `Page` is the first or last of a list, or the entries after or before a key, which it
never includes:

- `transcript(agent, page, limit)` returns consecutive entries of one agent's transcript by
  ordinal, with their `facts`: what presenting them reads beyond them, as the journal leaves it
  (the requests they make or answer, each answer's request and when its turn began, the result
  of each call they made and the calls that started a job, and the failed turns a request's
  failure reports), so a host can show any page on its own. `PageFacts::observe` folds an
  update's record and its `fact` into them.
- `jobs().page(JobScope::Roots(owner) | JobScope::Children(parent), page, limit)` returns an
  owner's jobs that do not nest under a parent (`JobSpec::nests`: a job its owner's script
  issued), or a parent's children whoever created them, in id order; `jobs().views(ids)` returns
  jobs by id.
- `requests(agent, page, limit)` returns an agent's requests as the journal leaves them.
- `agents()` returns every agent the session started as the records that say what a host shows
  of it (its start, latest model and mode changes, latest todos and the latest record that ended
  a turn), when the turn that record ended began and ended, when its open turn began, and its
  owner job, read through `through`: a summary's records repeat any update through it.

A page sees at least what the observation applied. A host places an update's record at the
ordinal `apply` reports, counted on from the snapshot's `views.entries`: a record at an ordinal a page
holds is one the page already shows, and every later one is news. Requests and jobs read as the
snapshot holds them where it holds them, and as their page read them otherwise; a page in flight
when the session lets a job go may have read it before its final view, which `apply` hands over in
`unheld`, as it hands over a request a newer one replaced in `superseded`.

### Inspection and host records

A viewer's `Output { job }` inspects a job's output for the host. It does not
claim jobs or consume agent notifications. Its `files` name each file a field of the job is kept
in and the machine holding it (`job::FilePlace`): the session host, or the job's target.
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

A front end asks for these through its viewer's `Prompt`, `Enqueue`, `Withdraw`, `StartScript`, `Interrupt`, `Continue` and `Shutdown` (see
[The display interface](#the-display-interface)); this is what the session does for each.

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
(see [Queued prompts](#queued-prompts)); what a stopped child's owner sent it and it had yet
to take goes with its turn. Queued prompts are checked when a request boundary takes them,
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
so it takes nothing from what `Continue` restarts: a child that had already failed under a
script an interrupt cancelled is restarted like any other.
`Continue` continues failed or interrupted work without duplicating its input and can
select a model or mode for the continued root turn. It always restarts the interrupted or failed
children first; a root turn or batch refused afterwards returns why without undoing that. It
returns once the root's turn has begun, before it ends, so an interrupt asked after it stops
that turn. Its answer distinguishes a root that went on from resumed children alone: only a
continued root turn applies the selection, and restarting children does not imply that a
waiting or live root also ran.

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
runtime reconciles interrupted work in one transaction before starting agents. Shutting down a
viewed session stops nothing and journals nothing: it closes the session, releasing it for another
open, and later calls that would change it are refused. Work the previous process left open is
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

Session database formats are clean breaks (`crates/schema/src/session.sql` sets the current
one): earlier formats are not migrated and cannot be resumed; retain a
compatible Skyhook version to inspect them, or start a new session.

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
resumes unfinished work. `SessionStore::is_open(root, id).await` reports whether a store in any
process holds the session. It takes the session lock shared for an instant; an open racing it
retries once before failing with `AlreadyOpen`. `SessionStore::summary(root, id, host, schema).await`
reads a session list row of such a session without decoding it, including its title as `SessionStore::title`
reads it, in `last_millis` the time of its newest record that `SessionEvent::is_activity` (closing
a session is not), and, in `turn`, the failed or interrupted turn that resuming the root agent
would continue, as `Stopped`, or else `Idle`. `turn` reads only the root's journaled turns, so a
session that closed idle with job deliveries pending is `Idle`, yet resumes interrupted.
`SessionStore::stats(root, id, host, schema).await` reads, the same way, the statistics `skyhook stats` reports:
aggregates over the whole journal, its requests read a page at a time, so its memory does not grow
with the session.

The SQLite layout is versioned. Opening a database validates its identity and version; there is no
migration or compatibility layer for earlier layouts.

Before its first connection the library turns off SQLite's allocation statistics for the
process, whose global mutex serialises parallel readers. That also disables SQLite memory
accounting and heap limits for any other SQLite user sharing the process; such a user must not
start SQLite before the library's first connection opens.

## Reconstructing model calls

The journal records inputs at the shared `Provider` boundary, not codec-specific request bodies
or authentication headers:

- `model_context` stores a `ModelContext`: the purpose, named model-profile snapshot, assembled
  system segments (including harness instructions and location), tool descriptions and schemas,
  and optional response schema. Its `template()` derives the history-free `ModelRequest`,
  including the model ID, reasoning setting, and output limit. Context records describe request
  settings, not the lifetime of a `ProviderContext` resource.
- `model_requested` identifies one frozen logical request before its first invocation. It references
  the context record and stores the checkpoint it opens with, its history as the agent's commits
  through a message sequence (a summary that overflowed resumes `from` a later one), `tail` as
  exact inline messages, and `history_lifetime`. Retries refer back to this
  request using `model_attempt_started`, with separate failure/interruption or completion outcomes.
  Ordinary requests reuse a context record while their settings remain applicable; summarization
  has a separate context with its structured response schema.
- `compaction` stores the exact replacement message, retained original message references, covered
  frontier, the summary attempt that produced it, the reported occupancy that triggered it (none
  after an overflow), and reconciled owner todos.
  History and todos become active together after persistence.
- Runtime state and job-event content are stored structurally and rendered for the model on
  reconstruction, so a request replays the text the model was sent. A reconstructed context
  carries, before each response since its checkpoint or the agent's latest mode switch, the state
  the request that produced it sent; codecs decide whether to send it.
- Reconstruction resolves those references and inline values. It does not consult current
  configuration, live jobs, or the current compaction renderer. Runtime state and job events are
  rendered by the current state renderer and job-view serialization, which are therefore part of
  the session format: a change to either is a database version bump. Failed and interrupted
  requests keep their recorded inputs; usage identifies the originating request, including summary
  requests and failed attempts.

Attachments and tool images reference content-addressed blobs by SHA-256;
`SessionStore::load_blobs(&mut request, &mut cache)` loads their contents for provider
encoding, reusing and then keeping exactly this request's blobs in `cache`. It needs an owning
`SessionStore`; unlike `read_records`, opening a store acquires the session's writer lock.
Reconstruction reproduces Skyhook's provider-neutral input, not an API-specific wire encoding or a
replay of the external call.

The `ModelRequest` contract preserves the typed context entries and `history_lifetime` cache hints.
See [history, transient state, and caching](architecture.md#history-transient-state-and-caching)
for their semantics and provider rationale.

Source: [configuration admission](https://github.com/kryesh/skyhook/blob/main/crates/skyhook/src/config/runtime.rs),
[session handle](https://github.com/kryesh/skyhook/blob/main/crates/skyhook/src/agent/handle.rs), and
[observation](https://github.com/kryesh/skyhook/blob/main/crates/display/src/session/observation.rs).
