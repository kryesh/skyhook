# Remote transport and shims

The session host owns provider calls, agent loops, policy decisions, jobs and the journal.
A shim performs individual operations. A connected session root also runs
[JavaScript](#scripts-on-a-connected-root) and can perform reads for it locally. Neither
hosts a second session. Output files can stay on the machine that produced them; the
session records where to read them.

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
- `skyhook-root` adds operations to the worker's, including `Script`. Only the connection to
  the session's root can carry a script and its callbacks, even when a daemon also serves
  as a named target.
- The worker (`skyhook-worker`) performs operations and reports typed facts; it runs no tool,
  renders no text and asks for no permission. A relayed SSH or WinRM stream is one of its
  operations. The shim binary itself only reads its arguments, checks its own hash, prunes old
  shims and uploads and serves one connection.

This division keeps transport-specific code below the tool/job boundary: a tool runs the same
operation whether its target is the session host or a connection.

## Protocol

A host and a worker exchange typed frames over one byte stream, the shim's standard input
and output or a stream supplied by a connector.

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
  of those and with every breaking change to an operation of its own. A connected root runs
  scripts with its own JavaScript runtime, so changing the script API changes the root version even
  if the Script operation's wire fields stay the same. Ends of different versions exchange no
  frame: each fails the connection, naming the other's version and its own.
  To a client of its own version the worker either reports what it is (its platform, time zone,
  and the authorization root it resolved) or refuses, naming the setting it cannot use.
  Opening the workspace and reading those facts run off the async workers, so a slow file
  system does not hold up other connections.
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
  wait their turn rather than end the connection. Files, command output, downloads and uploads
  stream as many frames. A single frame larger than 256 MiB is a protocol violation that ends
  the connection. A stream
  that ends while a frame's pieces are unfinished is a failed stream, as one that ends inside a
  frame is.
- **Workspaces.** Calls naming the same workspace share one resolution (`Workspace`). The
  worker joins a job's workspace as written to the target's and refuses one it cannot use as it
  would the connection's root. A resolution pins the canonical path for the connection:
  retargeting a symlink in the workspace spelling takes effect on a new connection. A refusal
  reaches those waiting but a later call can try again. The target's configured workspace is separately the
  authorization root, so a per-call working directory never redefines the target's permission
  boundary.
- **Contained calls.** A call the host approved in advance for paths inside the authorization
  root carries the paths it names. The worker resolves them, and when every one resolves inside
  the root it performs the operation on those resolutions in that same call. Otherwise it holds
  the operation and answers with the resolutions; the host approves the call as any other, then
  resumes or cancels it. Containment is the one decision a worker makes for the host.
- **Ending.** Dropping a call cancels it on the worker and takes back what the client had not
  begun to send of it; a call whose request was not yet sent is never sent. The client ends a
  connection, and the worker stops that connection's calls and acknowledges the end only once
  all their work has returned and the processes they started are killed. For a daemon
  script the call owns only the attachment, not the isolate or its local reads. On a
  stream a host lent the session, a root's or a machine's, the client waits for that
  acknowledgement with no time limit: the connection ends with it, or once the link takes the
  stream for lost. On a connection the session made itself to a target, it waits a short grace
  (longer by what a relayed WinRM leg needs to delete its shell) and then releases the
  transport, which ends the shim's calls as its departure does. A worker whose client departs
  without ending, or whose output fails, stops its calls the same way.

A peer that breaks this contract, for example with a contained call whose operation names other
paths than those it resolves, fails the connection with a typed `protocol::Violation`.

### Scripts on a connected root

`ConnectedRoot` starts a script on the session's pooled root connection, as `Script`
on a tether or `Attach` on a daemon. It sends the source, runtime configuration for the
calling agent and, where the session
[delegates reads](architecture.md#script-execution), their scope. The root runs the isolate.
All exchanges belong to that run:

- Events carry console output, requests for host calls and batches of completed local reads.
  Console lines stream into the script's captures in UTF-8 chunks. Each batch and the
  script's return or failure can span many flow-controlled events. The session assembles
  them within that script before issuing calls, recording reads as child jobs or settling it.
  It checks the reported tools against the delegated set and the spill names against the
  session. The root supplies the arguments and results, not the owning agent or job identities.
  Snapshots stay on the root in the session's spill directory. Inspection reaches them over
  the pooled connection, not through the script, so a viewer can read them after the script
  ends as long as the root is reachable and still holds them.
  For a large glob or search, the root-only `Sample` operation reads the spill
  up to its recorded length. The request includes any page selectors and, when reading
  the enclosing result, its inline parts. The root returns the fitted preview or page,
  including any shape, cuts and continuation. For small snapshots or when sending the
  selectors and inline parts would cost more, the session reads the snapshot instead.
- Each time JavaScript yields, the root checks the calls issued together. If any is not a
  delegated read without a target, the whole turn goes to the host in issue order, as one
  batch. The host registers all siblings before starting any, so a `wait` sees its siblings.
  Otherwise the root starts the reads locally. A read that needs the host only after the
  local attempt goes back on its own. If local reads overlap host calls, the root signals
  outstanding work when the overlap begins, before forwarding any new requests. It clears
  the signal after reporting or handing back the last read.
- The root sends completed reads in issue order within each batch, skipping pending reads.
  It sends at 64 completions, 25 ms after the first or before a host request, so `jobs` can
  see prior results. Replies can arrive in any order on the call's input, each identified by
  request id and length, and can span many input chunks.
- `receive()` takes input from that script's job. Tool requests go through the session's
  script executor as the originating agent, with its workspace, capabilities and
  approvals. They can themselves use the same connection. No peer acquires a general way to
  start calls on the host. The host does [trust the root](trust-model.md#a-connected-root)
  to issue the calls the source requested and to see the replies.
- To cancel, the host closes the script's input, even mid-reply, and stops accepting
  requests. On a daemon the input closure travels as an explicit cancellation packet.
  The root stops the isolate and outstanding reads and sends completed reads. The host
  drains events within the job's cancellation grace. Work may have taken effect even
  when the corresponding records never reach the host.
- The end reports the script's return or failure. A tether loses the run with the stream.

**Resuming a daemon script.** A session keeps one logical stream per script. It reattaches
on a new pooled connection after a transport loss, even when only the daemon's input
was cut. The first retry is immediate, as is any retry after the session receives a new
chunk or learns the daemon accepted another reply chunk. Without such progress, retries
for that script start at least 100 ms apart. Cancellation ends the wait.
Other calls on the lost connection, including commands issued by the script, fail as
usual and are not repeated. The same JavaScript can receive those failures. The daemon
owns the isolate and all its local work; losing an attachment neither cancels it nor
makes the connection wait for its work to end.

The server numbers runs within a random server incarnation. The daemon starts each at most
once, including if the first acknowledgement is lost. It keeps the end until the server
releases the run. A newer attachment supersedes the previous one, even if they arrive out
of order. Both ends count the chunks they have received, exchanging counts on attachment
and acknowledging as they go. Each keeps up to one window of unacknowledged chunks in
memory, retransmitting only the missing suffix. A partial packet is discarded with the
connection; a partial batch, reply or return stays with the run. The host's callback tasks
and the daemon's pending promises stay in place. Neither the source nor the calls execute
again. A stream from a different daemon process fails the run.

On each control connection and when a run is released, the server sends the machine's live
script set and the number through which it is current. Releases can share a single update,
which reaches the daemon before any later request to open a stream. This retires missing
runs, even without another session stream, and prevents late starts from reviving them.
A new server retires every previous run. A start can arrive ahead of the current set over
an existing stream. If control is still offline when the start is sent, it carries the
current set too, so finished scripts need not accumulate. Older sets cannot supersede
newer ones. A detached run can compute and perform delegated reads until it needs more
space or a host response; [a disconnected machine can keep using CPU](trust-model.md#a-connected-root).

## Connection lifecycle

Connection startup is shared by the callers of a route. Cancelling one waiter stops its wait, and
the last waiter to leave stops the startup; redefining a target on the route stops it too, and its
callers plan again. Transport or protocol failure during execution discards the pooled connection
so later work establishes a new one, and so does a call that finds the connection failed since
it opened. It does not transparently replay the failed tool operation;
the session keeps what it received, but reading bytes held only on a target requires that
target to be reachable again.

The connection to a root its host connects is pooled as a route's is, on no route: its startup
is shared, the last waiter to leave stops it, a failure discards it, and the next work that
needs the root asks the connector for another. No redefinition stops it, and it asks for no
approval. A failing connector is a connection failure of its own kind, naming the connector.

A worker spills text snapshots, unsaved fetch bodies and command streams over 4 MiB on the
target. For local script reads a root spills text, glob paths and search matches when the
field exceeds 512 bytes.
Each file holds the whole field, not just the excess. The files are under
`~/.cache/skyhook/spill/<session id>/`
(`$XDG_CACHE_HOME` when set; `%LOCALAPPDATA%\skyhook\spill\<session id>\` on Windows).
For a shim the host chooses the limit and file name. The worker uses a private directory
on Unix and inherited access on Windows. A script reports a snapshot only after saving it.
For ordinary spills the worker stages each file, publishes it only
when complete and reports the resolved path, which must be Unicode. Each write to a
staged file is blocking work the connection counts, so none outlives the connection's end. A
write its file took before a deadline ended the command's reading is in the file published and
in the counts reported with it; if that write fails, the stream is lost.
While a command whose stream it is keeping runs, the shim reports the stream's latest bytes,
line count and byte offset of the first retained character within its line. This locates a
fragment even when the preceding newline is outside the reported tail. The shim sends at
most the tail it reports at the end, at most as often as the host asks, and only when the
previous report was taken, so a slow connection never holds the command's output up. A
stream that ends while its command runs on is reported once more, and that report waits to
be taken. For a text file past the host's limit the shim counts and validates the bytes as it
stages them, sending only a preview prefix. It drops the staged copy on invalid UTF-8, a NUL
byte or cancellation.
A viewer names a spill under the root’s current cache. A model call reads the recorded
path on the admitted route, even if the machine now uses a different cache directory.
A later page of a snapshot or command stream starts at its first line or at the byte the
previous page reached. The root can select lines there and return just the page and
continuation. A shim sends a range instead: the requested lines with a byte of lookahead,
or for a search as much of the remaining field as the session needs to match the pattern.
Both stop looking if the page is dropped. A preview can request only a prefix;
the opening still reports the whole file's length so the session can reject a short file.
A whole read starts at the beginning.

For [session deletion](../guide/server.md#deleting-a-session) the server can send a daemon
`ForgetSnapshots` with the 16-byte session id. The daemon looks only in that session's
directory under its current spill root, not at recorded paths. It removes regular files
named for script snapshots, leaving other tools' spills alone. It does not follow links
at the spill root, session directory or file, or descend into subdirectories.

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
`%LOCALAPPDATA%\skyhook\shims\<sha256>.exe`. An upload beside it is named `.upload-` followed
by 16 lowercase hexadecimal digits and, on Windows only, `.exe`. When a shim starts serving,
it removes other shims last checked more than a day ago and uploads last written more than
a day ago. It only removes files whose names match these formats for its platform.

## Authentication

An origin uses the agent it inherited through `SSH_AUTH_SOCK`, including one forwarded to a
remote shim. Without one, a Unix origin starts a private `ssh-agent` for forwarding or when
a hop needs agent keys after a file-key hop. A file key alone, even with a passphrase, needs
no agent. An agent-only route can use a private agent already running but won't start one.
A local root keeps its private agent for the session. A connected root or remote shim keeps
it for the connection. Only a target with `forward_agent` receives a forwarded agent.
A Windows origin starts no private agent; see [agents](../guide/execution-targets.md#agents).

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
through an ordinary reverse proxy. `skyhook-link` holds both ends. It carries script leases
on control connections without interpreting the operations that streams carry.

- **Identity.** A peer is an Ed25519 key pair that it generates once and keeps. The server
  knows a peer by its public key alone.
- **Handshake.** Every connection starts the same way. The server sends a nonce made for that
  connection and says whether the proof must include the URL. The peer answers with its
  public key, a signature, the version it speaks, a name
  and platform to list it by, and an enrolment token if it has one. The server admits it,
  telling it the name it lists it by, or refuses it with the reason: a signature it cannot verify, an unknown key, an enrolment token
  it does not accept, a name taken, a revoked key, or another version, with the server's own.
- **What is signed.** A fixed tag, the URL if required, the connection's purpose, the stated
  version and the nonce. Every proof answers one challenge for one purpose. A server with a
  configured public URL requires the peer to sign the URL it dialed, not a URL supplied by
  the challenge. Otherwise the URL field is empty and peers may use different addresses.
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
  authenticates there as on any other, presents the ticket and, for a machine, a random
  identifier for this daemon process, and serves the stream: a byte
  stream of the kind an SSH session gives, for the protocol above. Each stream is a socket of
  its own, so a slow stream holds up no other and a stream that ends ends alone. A ticket is
  redeemed once, and only by the peer it was sent to; it authorizes nothing by itself. The
  peer tells the server, on its control connection, of each ticket it serves no stream under:
  one whose handshake the server refused, and one whose serving has ended, which covers a
  stream lost after the ticket left the peer and before the server read it, once the peer's
  end of that stream finds it lost. The server's request fails when the peer tells it so, and
  when the control connection is lost before the stream arrives; the control connection serves
  on through the first, and the server asks again on it only once the peer's state changes.
  The peer also tells the server on it how loaded its host is: its processor's, memory's and
  home directory's storage's totals, as the connection begins and then, read every 5 seconds,
  each time a figure has moved by a hundredth of its whole from what it told last. None is
  read while the connection takes nothing, and the server keeps only the latest, which it
  follows at most once each 5 seconds however often the peer tells it.
- **Tethered command lines.** A command line runs in a terminal, and a client may run several
  terminals on one key. Each makes a random id for its run (`Terminal`) and holds two
  connections: its control connection, at `/link/client`, whose first message after the
  handshake is that id, and a display connection, at `/link/display`, whose first message is
  the same id, the directory the terminal serves as its sessions' root, the product whose
  sessions it opens, and the targets and MCP servers of the file it was started with and of
  the directory's own file laid over it, each with
  its settings but every secret as where it comes from alone, never its value or source
  (`Offer`). The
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
  connection through it, TLS included. Only `http://` proxy endpoints are supported, even for
  `HTTPS_PROXY`. The `CONNECT` response must have a 2xx status and its head, from the status
  line through the terminating empty line, must fit in 8 KiB. These are limits of the link
  dialer, not of the fetch tool or a reverse proxy serving Skyhook.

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
- **Sessions' streams.** A new session on a machine or terminal can keep the stream that
  read its workspace file if the same control connection still serves it and the workspace
  resolves afresh to the same directory. Every connection to a machine's daemon, including
  that first stream, serves the session's workspace after checking in the store that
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
- **Terminals' streams.** A session rooted in a tethered command line's directory connects
  to that command line's terminal, each time after checking in the store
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
(`skyhook-root`), and none of the session code. `cargo build -p skyhook-daemon` builds it for
the machine at hand.

- **Connector.** Run without arguments, it reads its
  [configuration](../guide/daemon.md#configuration) from its environment, loads the machine's
  key or creates it, and keeps the link's control connection for as long as it runs. It states
  the version of the root's operation set in its handshake, and reports each change of its
  connection as a line on standard error. Before its runtime starts it takes
  `SKYHOOK_ENROLMENT_TOKEN` out of its environment, which every session's commands inherit,
  and on Linux raises its soft limit of open files to the hard limit, as every session on the
  machine draws on that one limit.
- **Streams.** Each stream the server opens is served as a task of the daemon's own process,
  as a tethered terminal serves its streams: one connection of the [protocol](#protocol), with
  the directory the server named as its authorization root, for the root's operations where a
  shim serves the worker's. A session rooted on the machine runs its scripts and its MCP
  servers there, except for central MCP servers, which the session host calls.
  Each stream's root is given what the targets of the connector's configuration file are
  decoded from, as the connector read and checked it when it started
  (`FileTargets::written_in`). Asked for its file (`RootFile`), the root answers those targets
  alone: the directory's `.skyhook/config.yaml` is read by the server, through the root, and
  handed to the session it opens there. Other than [scripts](#scripts-on-a-connected-root),
  a session's calls and the commands they start belong to its stream and no other session's.
  A panic in a call ends its own stream; a fault that ends the process (an
  abort, a fault in memory or the kernel's out-of-memory killer) ends every stream on the
  machine.
- **A stream's end.** When a stream ends, its serving stops as a shim does whose client
  departed: it stops its calls and kills the process trees they started, then waits for the
  file work they left on the blocking pool. A read blocked in the kernel holds its thread, and
  keeps its stream's serving from finishing, until it returns.
- **Stopping.** On SIGTERM or SIGINT, or Ctrl-C on Windows, the connector tells the server on its
  control connection that it is stopping, and serves its streams until the server, having
  closed the machine, acknowledges the stop. A connection lost before that acknowledgement
  is dialed again while a stream is still served, as one lost before the stop is. Once the
  server acknowledges the stop, or refuses the connector, it exits without dialing again,
  giving work blocked on the pool a short grace even on a stream the server has lost. A
  second stop request exits at once. A Ctrl-C at the connector's terminal or console reaches the
  connector alone, so what a session runs is there for the server to end: each command, MCP
  server and SSH agent leads a process group of its own, on Unix one that is not the terminal's
  foreground group, and on
  Windows a console process group with Ctrl-C disabled for it and everything it starts, so a
  program there cannot stop its own children with a Ctrl-C either. On Windows every command's
  tree ends with the daemon however it ends; on Unix a daemon that is killed leaves its
  sessions' commands and SSH agents running, for a service manager to end.
- **Key.** The machine's key pair is the file `daemon.key` in the state directory, a PKCS#8
  private key. It is read by the rule for a private credential file, and a new one is checked
  by the same rule once written, never over a file already there.

## Building and packaging artifacts

A debug build of the applications never builds shims as a side effect: `just build-shims` builds
every shim on this machine with Cargo's `dev` profile. `just build-shims-release` builds them
with the size-optimised, stripped `shim-release` profile in the
[release image build](setup.md#release-builds), so it needs Docker or Podman rather than Zig. One
`shim` binary per platform serves every protocol that platform uses. It is cross-compiled with
`cargo zigbuild` for each target below and staged into `target/shims/` as `<os>-<arch>`,
replacing the previous variant. `just setup` installs
`cargo-zigbuild` and those targets for the debug recipes; Zig itself must be installed separately.

| Platform | Architecture | Rust target | Artifact |
| --- | --- | --- | --- |
| `linux` | `x86_64` | `x86_64-unknown-linux-musl` | `target/shims/linux-x86_64` |
| `linux` | `aarch64` | `aarch64-unknown-linux-musl` | `target/shims/linux-aarch64` |
| `windows` | `x86_64` | `x86_64-pc-windows-gnu` | `target/shims/windows-x86_64` |

The applications discover staged artifacts without checking which build profile produced them.
Debug builds (`just build-cli`) read the directory live, so rebuilding shims needs no rebuild of the
applications; a running application keeps one read of each shim. A staged shim that speaks
another protocol version than the application fails its connection's handshake, which reports
both versions, so rebuild the shims after changing the protocol. Release builds
(`just build-cli-release`) include the bytes at compile time and are self-contained: the image build
compiles the release shims from the same source and embeds those, whatever is staged in the
checkout. Debug shim artifacts are substantially larger than release artifacts.

Of the staged files named `*-*`, one with an extension is skipped, and any other must name a
supported platform as `<os>-<arch>` or the catalog fails. A missing or empty staging directory yields
an empty catalog; connecting to a remote target then reports an explicit missing-shim error,
distinct from an unsupported remote platform. Library hosts inject their own
[embedded catalog](embedding.md#embedded-shim-catalog) rather than inheriting the binaries'
catalog.

The daemon uses `cargo zigbuild` for the same platforms and shares the shim's Linux targets.
V8 publishes its Windows archive for `x86_64-pc-windows-msvc`, so the Windows daemon targets
MSVC and links its runtime statically. `just build-daemons` stages debug builds into
`target/daemons/` as `<os>-<arch>`, and `just build-daemons-release` stages the image build's.
A release daemon is built with the `release` profile, for speed rather than size: it is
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
