# Remote transport and shims

Remote execution changes where an operation runs, not who owns the agent or job. Provider calls,
agent loops, policy decisions, job state, saved output, and session blobs remain owned by the
Skyhook host. A shim runs individual operations and streams their output back; it does not create
a session database or run a second agent harness.

## Responsibility boundaries

- Target resolution selects a validated route and execution workspace. SSH configuration comes
  from target definitions, not the user's or system's SSH configuration.
- `RemoteManager` owns the session's connection pool: one connection per route, shared by calls
  in every workspace along it; for a session whose root its host connects, the one connection
  to that root; and one connection to the machine each route names that starts on a machine.
  It coordinates shared startup, invalidation, and shutdown.
- `ConnectionFactory` supplies the byte stream and lifetime owner. The backend handles SSH
  authentication and OpenSSH processes, WinRM connections, platform probing, and shim deployment;
  it does not implement job supervision or saved-output storage.
- A host's `RootConnector` supplies the byte stream to a worker serving the session's root,
  where the root is not in the session's process (see
  [the session's root](embedding.md#the-sessions-root)). Nothing is deployed over it: the
  host starts that worker, which serves a root's operations.
- A host's `MachineHost` gives a session the machines it links as targets and reaches them.
  `machines` answers, as the session reads its targets, each machine as a definition of an
  `Endpoint::Daemon` with the machine's id, and the machine the session is rooted on.
  `connect` does for a machine what `RootConnector` does for the root, under the same contract: asked with a `MachineRequest`, the machine's id, the workspace to serve and the
  target's name, it answers with a byte stream to a worker there, or at once with its reason
  for giving this session none. A machine's worker is sent only what a named target is sent,
  never a root's own operations: only the root's connection runs those.
- A host's reason, from either interface, is a `ConnectorError` made from a typed cause that
  implements `remote::Reason`: its `Display` is what a person reads, in a viewer's refusal,
  with what they can do about it, and `Reason::model` what the
  session's model reads in the failed call's result, a statement of what is so with nothing
  only a person acts on.
- The common client performs the shim handshake and runs typed operations on the shim's machine.
  The host's tools render their events into the job's output exactly as they render a local
  call's.
- The worker (`skyhook-worker`) performs operations and reports typed facts; it runs no tool,
  renders no text and asks for no permission. A relayed SSH or WinRM stream is one of its
  operations. The shim binary itself only reads its arguments, checks its own hash, prunes the
  shims its install replaced and serves one connection.

This division keeps transport-specific code below the tool/job boundary: a tool runs the same
operation whether its target is the session host or a connection.

## Protocol

A host and a shim exchange typed frames over one byte stream, the shim's standard input and
output.

- **Operation sets.** A connection carries one of two sets of operations. A shim serves the
  worker's own (`skyhook_worker::protocol::Operations`), which is all a named target is ever
  sent. The worker of a session's root serves the root's (`skyhook_root::Operations`): every
  operation of the worker's, named and encoded as a shim's are, and those only a root
  performs, which the host can run on the session's root and nowhere else. The frames, the
  handshake and the loop that serves a connection are the same for both.
- **Handshake.** Each end first states the version of the set it speaks, the worker and then
  the client. The worker's set and the root's each have a version of their own
  (`skyhook_worker::protocol::VERSION`, `skyhook_root::VERSION`). The worker's changes with
  every breaking change to the frames or to one of its operations, and the root's with each
  of those and with every breaking change to an operation of its own. Ends of different
  versions exchange no frame: each fails the connection, naming the other's version and its own.
  To a client of its own version the worker either reports what it is (its platform, time zone,
  and the authorization root it resolved) or refuses, naming the setting it cannot use.
- **Calls.** Every operation is a call. Its ID associates its events, input, cancellation and end,
  so any number of calls share the connection as independent streams, and none waits for another.
- **Flow control.** A call's events and its input each run at most one window of frames ahead of
  their acknowledgements, so a slow reader at either end bounds what the other buffers for that
  call alone.
- **Large frames.** A frame too large to send whole, such as a large inline write, travels in
  pieces on its call's stream, other calls' frames between them. No tool's data is limited by a
  frame's size, and no call's large frame holds up another's.
- **Unfinished frames.** Each end holds at most 256 MiB of frames whose pieces have begun and not
  ended, in at most 64 such frames, and takes room only for the pieces that have arrived. The
  client issues every call, so a piece of a call it never issued is a violation at the client;
  the worker takes a piece of a call it has not heard of, since a new call's frame may arrive in
  pieces. A peer over either bound, or sending a piece of a call never issued, is a protocol
  violation and the connection ends. A frame that needs pieces begins only once the frames
  already begun leave room for it whole, in bytes and in number, so many large frames at once
  wait their turn rather than end the connection. This bounds a frame in flight, never a tool: a
  tool's inline content is at most 4 MiB of model content, and files, command output, downloads
  and uploads stream as many frames. Only a list of millions of paths makes a single frame larger
  than 256 MiB, and such a frame is a protocol violation that ends the connection. A stream
  that ends while a frame's pieces are unfinished is a failed stream, as one that ends inside a
  frame is.
- **Workspaces.** The first call in a workspace has the worker resolve it (the `Workspace`
  operation), once for the connection: it joins a job's workspace as written to the target's, and
  refuses one it cannot use as it would the connection's root. The target's configured workspace
  is separately the authorization root, so a per-call working directory never redefines the
  target's permission boundary.
- **Contained calls.** A call the host approved in advance for paths inside the authorization
  root carries the paths it names. The worker resolves them, and when every one resolves inside
  the root it performs the operation on those resolutions in that same call. Otherwise it holds
  the operation and answers with the resolutions; the host approves the call as any other, then
  resumes or cancels it. Containment is the one decision a worker makes for the host.
- **Ending.** Dropping a call cancels it on the worker and takes back what the client had not
  begun to send of it; a call whose request was not yet sent is never sent. The client ends a
  connection, and the worker stops that connection's calls and acknowledges the end only once
  all their work has returned and the processes they started are killed, so nothing a connection
  started is still changing files when its end is acknowledged or the shim exits. On a
  stream a host lent the session, a root's or a machine's, the client waits for that
  acknowledgement with no time limit: the connection ends with it, or once the link takes the
  stream for lost. On a connection the session made itself to a target, it waits a short grace
  (longer by what a relayed WinRM leg needs to delete its shell) and then releases the
  transport, which ends the shim's calls as its departure does. A worker whose client departs
  without ending, or whose output fails, stops its calls the same way.

A peer that breaks this contract, for example with a contained call whose operation names other
paths than those it resolves, fails the connection with a typed `protocol::Violation`.

## Connection lifecycle

Connection startup is shared by the callers of a route. Cancelling one waiter stops its wait, and
the last waiter to leave stops the startup; redefining a target on the route stops it too, and its
callers plan again. Transport or protocol failure during execution discards the pooled connection
so later work establishes a new one, and so does a call that finds the connection failed since
it opened. It does not transparently replay the failed tool operation;
output a tool already captured remains inspectable.

The connection to a root its host connects is pooled as a route's is, on no route: its startup
is shared, the last waiter to leave stops it, a failure discards it, and the next work that
needs the root asks the connector for another. No redefinition stops it, and it asks for no
approval. A failing connector is a connection failure of its own kind, naming the connector.

Output too large for the session stays on the target. A shim keeps a fetched body over 4 MiB, and
a command's stream past its first 4 MiB, in files under `~/.cache/skyhook/spill/<session id>/`
(`$XDG_CACHE_HOME` when set; `%LOCALAPPDATA%\skyhook\spill\<session id>\` on Windows), beside its
own `shims` directory. The host chooses the limit and each file's name; the shim creates the
directory for its user alone, stages the file and publishes it only whole, and reports it as it
resolved there; a directory whose resolved path is not Unicode keeps nothing. Each write to a
staged file is blocking work the connection counts, so none outlives the connection's end. A
write its file took before a deadline ended the command's reading is in the file published and
in the counts reported with it; if that write fails, the stream is lost.
While a command whose stream it is keeping runs,
the shim reports the stream's latest bytes and the lines counted so far: at most the tail it
reports at the end, at most as often as the host asks, and only when the report before was
taken, so a slow connection never holds the command's output up. A stream that ends while its
command runs on is reported once more, and that report waits to be taken. A read of a text file
past the host's limit counts the file's bytes and lines before it sends any, stopping at a NUL
byte, at bytes that are not UTF-8 or once the read is dropped, so the host learns the size of a
text file it leaves where it is. A later
page of such a file, or of a stream the shim kept, is a read operation that starts at the page's
first line, which the shim finds, so nothing before that line crosses the connection; the shim
stops looking for the line once the page is dropped. A read that needs the whole field reads the
file from its start.

Dropping the last owner of a pooled connection ends it. Session shutdown cancels startups, admits
no new ones, and ends each connection once the connections its shim carries as their origin have
ended, so a shim finishes ending, killing the SSH processes it started and deleting the shells it
opened, before the origin's end stops the stream it runs on. It waits for startup and connection
work before the backend releases session-owned authentication resources, and is done once the
SSH processes and shells root itself started are killed and deleted.

### Origin versus jump hosts

[Routing](../guide/execution-targets.md#routing-origin-and-via) decides where a connection
starts: on root, or on the worker of the destination's `origin`, a shim or a
[machine](../guide/execution-targets.md#machines)'s, which carries the connection. Where the host connects the root,
starting on root means on the root's worker, as on any origin's shim: the connection to the root
is the origin's, so the session's own process starts no SSH, opens no WinRM connection and
reads no credential for such a session, and the root's connection ends last. Targets listed through `via` are
native `ProxyJump` hops of that SSH process, not additional shim workers; a WinRM destination has
none and is never one. A remote origin's shim can start SSH, or run a command over its own WinRM
client, and relay the stream over the existing host connection, while the host still runs the
destination's protocol client and supervises its jobs. Deployment travels that stream too: the
host probes the next hop and uploads its shim from its own catalog, so an origin needs no shim
binaries. A relayed connection retains its origin connection for as long as it lives.

A WinRM stream is a command in a WinRS shell: its standard input and output carry the bytes, as
an SSH session's do, and once it ends its exit status and the start of its error output explain
a failure, as SSH's own diagnostics do. Dropping the stream deletes its shell, one still being
created once the service has made it, and a connection's end and a session's shutdown each wait
for the shells they opened to be deleted. That wait has one bound from the drop, which what was
left of a shell's creation and its deletion share, and it is the time a host allows an origin's
end beyond its own.

### Shim deployment

The target's declared `os` chooses the language of the commands that deploy and start its shim:
POSIX sh, or Windows PowerShell 5.1 started from cmd.exe, the shell of both Windows OpenSSH and
WinRS, so one set of commands serves both transports. The probe's answer is checked against the
declaration: a shell that runs the declared system's commands and names the other system, as a
POSIX shell on Windows does, fails the connection before anything is installed. An installed shim
needs no such check, since the digest in its name is that of a shim built for the declared `os`.

A connection starts with one command, which starts the first shim of the declared `os` that is
installed and matches its digest, and otherwise prints a probe of the platform. A shim writes a
fixed preamble before its handshake, so the host tells a started shim from a probe and skips
whatever the shell printed before it, such as a login script's output. After a probe, the host
uploads the platform's shim, which is verified before it is installed, and starts it: a
connection takes one command once its shim is installed and three before.

A shim is installed as a digest-named file: `~/.cache/skyhook/shims/<sha256>` (under `$XDG_CACHE_HOME` when that is set), or on Windows
`%LOCALAPPDATA%\skyhook\shims\<sha256>.exe`. A shim that starts serving removes the other shims
there built for its platform that no connection has checked for a day, and the uploads an
interrupted install left there a day ago or more.

## Authentication

Each credential origin authenticates with the agent it inherited: root's own `SSH_AUTH_SOCK`, or
the agent forwarded to a remote origin's shim. Only an origin without one lazily owns a private
`ssh-agent`, which it starts when a route loads a key or forwards an agent; a route offering only
agent keys uses it only while it already runs. A root in the session's process keeps its private
agent for the session, and once the session shuts down that agent is never started again. A
remote origin keeps its own inside its shim, and a root its host connects inside its worker, each
for as long as its connection lasts. A connection forwards its agent only for a `forward_agent`
target. A Windows origin starts no private agent; see
[agents](../guide/execution-targets.md#agents).

An `exec` on root by a caller holding `targets` is given the agent the root offers the processes
it runs. The session asks its root for that agent's environment (the root's `Agent` operation)
each time such a command starts, in its own process or over the connection to a root its host
connects. A root that inherited an agent answers with nothing, since its commands inherit that
agent as it did, and so does a Windows root; any other answers with its private agent's socket,
starting the agent if need be, or with nothing where `ssh-agent` is not there to run; that root
asks again at the next command, which costs one failed program lookup, so an agent installed
meanwhile is offered from then on. Any other failure to start the agent fails the command. What a command such as `ssh-add` loads there is therefore what
the root's own connections authenticate with. A root over a connection answers for that
connection alone: one that replaces a failed connection starts with no private agent, and the
agent it starts holds none of the keys loaded into the one before.

A private agent's socket is made in a private directory under `XDG_RUNTIME_DIR` when that is set
and writable, otherwise under the temporary directory, and under `/tmp` when neither gives a path
short enough to bind.

Hops without a password run in `BatchMode`, so a connection that would need a password, a
keyboard-interactive answer, a key passphrase or a host-key confirmation fails, and OpenSSH's own
reason is the connection error. An SSH process has at most one hop with a
[password](../guide/execution-targets.md#passwords): the registry refuses a target whose
connection, the target and its `via` chain up to its origin, would need two, since telling two
prompts on one terminal apart would mean reading their text, and the route an origin receives
cannot express two.

The hop with the secret offers only OpenSSH's password method (with `key`, only that key), so
no server writes to the terminal its process is given. Skyhook types the password once, at the
terminal's first output, without reading it; a hop that never prompts is never typed. That output is always the secret's prompt,
since no hop asks about a host key: Skyhook writes each hop's `StrictHostKeyChecking` and
`UpdateHostKeys` from the target's options, `ask` becoming `yes` and `no`, and user and system
configuration set neither. Output after the answered line kills the process and fails the
connection, reporting the answered prompt. A root origin reads the password once per connection
attempt; a remote origin reads it for each SSH process it starts.

A WinRM connection reads its [password](../guide/execution-targets.md#winrm-targets), and a `ca`
file or Kerberos configuration, on the machine that connects: once per connection attempt on
root, and for each relayed command on a remote origin, never kept.

Processes Skyhook starts for tools get no terminal: a command that asks for a password, such as
`sudo` without cached credentials, fails by itself. Askpass and display variables Skyhook
inherited reach those processes unchanged.

## Links

A link joins a server to a peer that connects out to it, a machine's daemon or a tethered
command line. Every
connection of a link is a WebSocket the peer dials under the server's URL, so a link passes
through an ordinary reverse proxy. `skyhook-link` holds both ends, and knows nothing of what a
connection carries but its version.

- **Identity.** A peer is an Ed25519 key pair that it generates once and keeps. The server
  knows a peer by its public key alone.
- **Handshake.** Every connection starts the same way. The server sends a nonce made for that
  connection. The peer answers with its public key, a signature, the version it speaks, a name
  and platform to list it by, and an enrolment token if it has one. The server admits it,
  telling it the name it lists it by, or refuses it with the reason: a signature it cannot verify, an unknown key, an enrolment token
  it does not accept, a name taken, a revoked key, or another version, with the server's own.
- **What is signed.** A fixed tag, the server's URL as the peer was configured with it, the
  connection's purpose, the stated version and the nonce. A proof therefore answers one
  challenge, from the server the peer meant to reach, at one endpoint: it is refused at an
  endpoint of another purpose, and by a server that knows itself by another URL.
- **Enrolment.** The link checks the proof and hands the server what the peer presented; the
  server decides whose the key is, and the link stores no key and compares no token. A key the
  server knows is admitted as that peer, token or not. An unknown
  key is enrolled when it presents a token the server accepts, and from then on needs only
  its key. A revoked key stays refused whatever token it presents. A peer presents its token on
  its control connection only, and only until the server first admits it: it then forgets the
  token, and whatever keeps a copy for it can forget that too.
- **Versions.** A connection states the link's own version and that of the protocol it carries,
  which for a control connection is the protocol of the streams it opens, and for a display
  connection the display protocol. A peer that states
  other versions than the server's is identified first, so that the server learns which peer
  is out of date, and then refused.
- **Control and streams.** A peer keeps one control connection, at `/link/machine` or
  `/link/client` under the server's URL. A machine has one daemon: a control connection
  of a machine whose connection held answers a ping within 5 seconds is refused on it, and
  is held in place of one that does not. The server's first message on a control connection it
  holds says so. To open a stream, the server sends on it a directory
  for the peer to serve and a random ticket. The peer dials a new connection at `/link/stream`,
  authenticates there as on any other, presents the ticket, and serves the stream: a byte
  stream of the kind an SSH session gives, for the protocol above. Each stream is a socket of
  its own, so a slow stream holds up no other and a stream that ends ends alone. A ticket is
  redeemed once, and only by the peer it was sent to; it authorizes nothing by itself. The
  peer tells the server, on its control connection, of each ticket it serves no stream under:
  one whose handshake the server refused, and one whose serving has ended, which covers a
  stream lost after the ticket left the peer and before the server read it, once the peer's
  end of that stream finds it lost. The server's request fails when the peer tells it so, and
  when the control connection is lost before the stream arrives; the control connection serves
  on through the first, and the server asks again on it only once the peer's state changes.
- **Tethered command lines.** A command line runs in a terminal, and a client may run several
  terminals on one key. Each makes a random id for its run (`Terminal`) and holds two
  connections: its control connection, at `/link/client`, whose first message after the
  handshake is that id, and a display connection, at `/link/display`, whose first message is
  the same id, the directory the terminal serves as its sessions' root and the product whose
  sessions it opens (`Offer`). The
  display connection then carries the display protocol's frames, one binary message each,
  pinged as any connection is. `Tether` makes both: the control connection first, through a
  connector whose streams it serves on the directory the server names, then, once that is
  admitted, the display connection. The id admits nothing: both connections are the client's
  by its key, and the id only tells that client's terminals apart.
- **Liveness.** On an admitted connection each end pings every 15 seconds, which keeps an idle
  connection open through a proxy and tells the other end it is still there. An end that hears
  nothing at all for 40 seconds, neither a message nor a ping nor the answer to one of its own,
  takes the connection for lost, without waiting for the network to report it. A lost control
  connection fails the server's requests on it, those waiting and those made later; a lost
  stream fails its reads as timed out, rather than ending as a closed one does. A stream whose
  reads or writes fail is dead both ways: its reads fail as it did and its writes fail, so
  nothing waits on the other half. Shutting a stream's writing down closes its socket, which
  the other end reads as the stream's end. An end waiting
  for an answer, to its dialing or within the handshake, waits as long and no longer, whatever
  else the other end sends meanwhile. What an end sends, in a handshake or on any
  connection, the other has as long to take: one that takes nothing is lost as one that says
  nothing is.
- **Reconnection.** A peer that loses its control connection dials again, waiting longer after
  each failure in a row, up to 30 seconds; the streams it is serving go on. A stream it cannot
  dial ends its control connection, which paces the server's next request. A peer the server
  refuses stops and reports the reason instead of dialing again: refused in the handshake of a
  control connection, or told on the control connection it holds what a handshake would answer
  it from then on, which the server sends before it closes that connection. A tethered terminal closes
  its control connection once its display connection ends, and reads on to its end, so that a
  refusal told there is heard whichever connection the server closed first. Once its control
  connection has ended, it ends the streams it serves from its own end and reports the end
  only after their serving has returned, which stops their calls and cleans up after them as a
  shim does whose client departed.
- **State.** A peer's connector tells its owner each state its control connection enters:
  connecting; connected, once the server holds the connection, with the name its admission
  gave the peer; or waiting to dial again after a failure, which it names. A connector with nothing left
  to tell the server neither dials nor waits.
- **Proxies.** A peer dials through the HTTP proxy its environment names for the server's URL,
  reading `HTTPS_PROXY`, `HTTP_PROXY`, `ALL_PROXY` and `NO_PROXY` as curl does. It asks the
  proxy for a tunnel to the server, with the credentials the proxy's URL carries, and makes the
  connection through it, TLS included. A proxy of another kind than HTTP fails the dial, as does
  one that does not open the tunnel, with its answer.

The server's end of a link is [`skyhook-server`](architecture.md#the-server)'s:

- **Endpoints.** The four endpoints are on the server's one port. Each is a WebSocket that a
  request's connection is switched to, and the handshake is the first thing on it, so a
  connection whose peer proves nothing is closed when the handshake's time is up.
- **Registry.** A peer is a row of the system store: its public key, whether it is a machine or
  a client, whose it is (a machine the system's or an account's, a client always the account
  it acts as), its name and the platform it gave as it enrolled, and whether it is enrolled or
  revoked. `/link/machine` admits machines, and enrols one that presents the system's
  enrolment token as the system's, or an account's token as that account's own.
  `/link/client` admits clients, and enrols one that presents an account's token, as that
  account's. `/link/display` admits clients and enrols none. `/link/stream` admits a peer of
  either kind and enrols none. One lookup of the
  token's hash decides whose peer a new key becomes. A key is one peer of one kind and one
  owner until that peer, once revoked, is deleted: at the other kind's endpoint it is refused as an unknown key is, and with a
  token as a token that was not accepted. A new machine whose name an enrolled machine of its
  owner has is refused with a refusal of its own, decided in the same transaction as its
  enrolment, and a unique index per owner over enrolled machines' names backs that up.
- **Versions.** The server states the link's version and the root protocol's, as a daemon
  does, and the display protocol's on a display connection. The versions a refused peer stated
  on a control connection or a stream are kept with the peer until it next comes online; a display
  connection refused for its version is logged.
- **Online peers.** An admitted control connection is held until it ends. A machine's new
  connection replaces only a held one that does not answer, which the server closes: its
  requests for streams fail as lost, and a session waiting on one asks the new one. A
  client's are held side by side, each under the terminal it named. A client's display
  connection is kept as a stream on the client, in the same transaction that checks the client
  is enrolled.
  Revoking a peer, or deleting its owning account, closes it once that is committed (see
  **Closing a root** below), and once its streams have ended drops its connections,
  first telling each control connection what its key is from then on: revoked, or unknown.
  That is sent only if the socket takes it at once; nothing waits for the peer, and nothing it
  does afterwards keeps a connection.
- **Sessions' streams.** A session rooted on a machine asks for a stream to the machine's
  daemon each time it connects, serving its workspace there, after checking in the store that
  its account may still use the machine and that the machine is neither revoked nor out of
  date; while the machine is offline it waits for it. A connection to a machine as a session's
  target asks for a stream the same way, by the machine's id, serving the target's workspace;
  while the machine is offline it fails at once. The server keeps each stream it handed out under the machine and
  the account from the moment it asks, and withdrawing the account's grant, revoking the
  machine or deleting the account closes the streams it affects once that is committed, those
  the machine has yet to dial included, which then fail with that reason. Renaming a machine
  wakes whatever waits for a machine by name, as a machine coming online does.
- **Closing a root.** Every removal the server decides (its own stop, revoking a machine or a
  client, withdrawing a grant, deleting a peer or an account, and a daemon stopping in order)
  closes what it removes in one way. From the moment it is decided nothing new is admitted
  there: no stream, no session newly rooted there, and no call on a stream a session already
  holds, which is refused with the reason a new stream would be. Each session rooted there is
  stopped through its own shutdown, as its quit would stop it, and each other session holding a
  stream there, as a target or a target's origin, cancels the calls on that stream and on what it carries
  through its own jobs, as an interrupt would, and then ends the stream in order. Only once
  every such session has closed and every such stream has been let go of are the display
  connections there cut and its peers dropped. No timer cuts any of it short: a peer that stays
  connected and never finishes holds its own streams until its connection is lost, and nothing
  is admitted on it meanwhile. Hiding a machine is no removal: in the turn that hides it, each
  stream a session holds to it as a target is barred (`Closing::Barred`), so no call starts on
  it or on what it carries and the next is sought afresh and refused, while what runs there
  finishes and the stream ends with its last call.
- **Terminals' streams.** A session rooted in a tethered command line's directory asks for a
  stream to that command line's terminal each time it connects, after checking in the store
  that the client is enrolled; while the server holds no control connection of that terminal it
  waits for one, until the terminal is gone, when it fails with why the terminal's sessions end
  (a session being opened there is refused so). The stream is kept under the client and the
  account as a machine's is.
- **Shims.** A session on a machine starts its SSH and WinRM targets from the machine with the
  shims in the server's `SKYHOOK_SHIMS_DIR`, uploaded through the machine as any origin
  uploads them.

## Daemon

`skyhook-daemon` is a link's peer for a machine: the program a machine runs so that a server can
open execution streams on it. It links the link, the worker and the root's operations
(`skyhook-root`), and none of the session code, and is one executable in two roles. `cargo build -p skyhook-daemon` builds it for the machine at
hand.

- **Connector.** Run without arguments, it reads its
  [configuration](../guide/daemon.md#configuration) from its environment, loads the machine's
  key or creates it, and keeps the link's control connection for as long as it runs. It states
  the version of the root's operation set in its handshake, and reports each change of its
  connection as a line on standard error.
- **One process for each stream.** For each stream the server opens, the connector starts the
  image it is itself running (on Linux through `/proc/self/exe`, so a binary replaced under a
  running daemon is not mixed into its sessions) with `--serve` and the directory the server
  named. That process does what a
  shim does for the same arguments, for the root's operations where a shim serves the
  worker's: it serves one connection of the [protocol](#protocol) over its standard input and
  output, with the directory as its authorization root, so a session whose root is the
  machine runs its MCP servers there. The connector
  carries bytes between the stream and the process and reads none of them, so the protocol runs
  between the server and the process. A session's calls, and the commands they start, belong to
  its stream's process and to no other session's. A process that cannot be started, or that
  exits, ends its own stream only.
- **A stream's end.** When a stream ends, its process's input ends, and the process stops as a
  shim does whose client departed: it stops its calls, kills the process trees they started,
  and exits. The connector waits for that, then kills whatever is left of the process's own
  tree, and only then is done with the stream. A process that has not exited ten seconds after
  its input ended is killed with its tree. On Windows that tree holds every descendant; on unix
  a call's command leads a session of its own, which only its process ends, so the process is
  given that time before it is killed.
- **Stopping.** On SIGTERM or SIGINT, or Ctrl-C on Windows, the connector tells the server on its
  control connection that it is stopping (the link's one message from a peer), and serves its
  streams until the server, having closed the machine, closes that connection. Without a
  connection, or once it is lost, it dials again at once and tells the server there, for as
  long as it still serves a stream; once it serves none, and when the server refuses it, it
  ends every stream left as above and exits once their processes are gone. A Ctrl-C at the
  connector's terminal or console reaches the connector alone, so the processes are there for
  the server to end what they run: each stream's process leads a process group of its own,
  on Unix one that is not the terminal's foreground group, and on Windows a console process
  group with Ctrl-C disabled for it and everything it starts, so a program there cannot stop
  its own children with a Ctrl-C either. A connector that is killed takes its streams with
  it: each process sees its input end and stops by itself, and on Windows each process's tree
  ends with the connector.
- **Key.** The machine's key pair is the file `daemon.key` in the state directory, a PKCS#8
  private key. It is read by the rule for a private credential file, and a new one is checked
  by the same rule once written, never over a file already there.

## Building and packaging artifacts

Debug builds never build shims as a side effect: `just build-shims` builds every shim on this
machine with Cargo's `dev` profile. `just build-shims-release` builds them with the
size-optimised, stripped `shim-release` profile in the
[release image build](setup.md#release-builds), so it needs Docker or Podman rather than Zig. One
`shim` binary per platform serves every protocol that platform uses. It is cross-compiled with
`cargo zigbuild` for every target in the justfile's `worker_targets` and staged into
`target/shims/` as `<os>-<arch>`, replacing the previous variant. `just setup` installs
`cargo-zigbuild` and those targets for the debug recipes; Zig itself must be installed separately.

| Platform | Architecture | Rust target | Artifact |
| --- | --- | --- | --- |
| `linux` | `x86_64` | `x86_64-unknown-linux-musl` | `target/shims/linux-x86_64` |
| `linux` | `aarch64` | `aarch64-unknown-linux-musl` | `target/shims/linux-aarch64` |
| `windows` | `x86_64` | `x86_64-pc-windows-gnu` | `target/shims/windows-x86_64` |

The applications discover staged artifacts without checking which build profile produced them.
Debug builds (`just build`) read the directory live, so rebuilding shims needs no rebuild of the
applications; a running application keeps one read of each shim. A staged shim that speaks
another protocol version than the application fails its connection's handshake, which reports
both versions, so rebuild the shims after changing the protocol. Release builds
(`just build-release`) include the bytes at compile time and are self-contained: the image build
compiles the release shims from the same source and embeds those, whatever is staged in the
checkout. Debug shim artifacts are substantially larger than release artifacts.

Of the staged files named `*-*`, one with an extension is skipped, and any other must name a
supported platform as `<os>-<arch>` or the catalog fails. A missing or empty staging directory yields
an empty catalog; connecting to a remote target then reports an explicit missing-shim error,
distinct from an unsupported remote platform. Library hosts inject their own
[embedded catalog](embedding.md#embedded-shim-catalog) rather than inheriting the binaries'
catalog.

The daemon is built for the same targets by the same means: `just build-daemons` stages debug
builds into `target/daemons/` as `<os>-<arch>`, and `just build-daemons-release` stages the image
build's. A release daemon is built with the `release` profile, for speed rather than size: it is
installed on a machine once, where a shim is carried inside the applications and copied to each
target. The staged names are the ones a server
[hands daemons out](../guide/server.md#downloading-the-daemon) by, so a server started with
`SKYHOOK_DAEMONS_DIR=target/daemons` serves what is staged. The
[server image](../guide/server.md#the-image) carries the daemons its own image build compiled.

Git contains source only, not prebuilt shim binaries. To build a native shim without Zig or UI
dependencies:

```sh
cargo build -p skyhook-shim
```

This Cargo command builds the binary but does not stage it into `target/shims/`. See
[development setup](setup.md) for the recipe list, including the release build that compiles the
shims and the applications together.

Source: [remote client and deployment](https://github.com/kryesh/skyhook/tree/main/crates/skyhook/src/remote),
[protocol and serve loop](https://github.com/kryesh/skyhook/tree/main/crates/worker/src/protocol),
[a root's operations](https://github.com/kryesh/skyhook/tree/main/crates/root/src),
[SSH and WinRM origin](https://github.com/kryesh/skyhook/tree/main/crates/worker/src/origin),
[links](https://github.com/kryesh/skyhook/tree/main/crates/link),
[shim binary](https://github.com/kryesh/skyhook/tree/main/crates/shim),
[daemon binary](https://github.com/kryesh/skyhook/tree/main/crates/daemon),
[embedded catalog](https://github.com/kryesh/skyhook/blob/main/crates/apps/src/shims.rs), and
[build recipes](https://github.com/kryesh/skyhook/blob/main/justfile).
