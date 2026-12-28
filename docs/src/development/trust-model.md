# Trust model

What each credential lets its holder do, whether it changes server settings, and what it might
be wrongly assumed kept from. The [server guide](../guide/server.md) describes each part.

## The server's data directory

Held by whoever runs the server. Server settings: all, the deployment's environment among
them. The server process hosts every session. A [connected root](#a-connected-root) runs its scripts.

Whoever reads the data directory or a backup of it reads, unencrypted: password and sign-in
hashes, enrolment tokens, literal credentials, provider logins, every layer's configuration,
instruction text and skills, saved workspace paths and titles, personal preferences, every
session's journal, output spilled on the server and the files of scratch sessions. Even without
the journals, `system.db` holds session summaries and a searchable copy of first prompts.
The server directory does not include snapshots kept on other machines. Server settings: those
of what it enrols with each [enrolment token](#an-enrolment-token) it reads, until that token
is replaced.

A separately mounted `skills/` belongs to the same trust boundary as the rest of the data
directory. On writable layers, `.skyhook+staging/` holds private uploads before publication
and is not a skill or accessible through the skills API. A file put through that API is
readable and writable only by the server's user; editing a script preserves its execute bits.

The server trusts `system.db` for ownership and explicit account and session deletions. A
journal's product, table family and session id do not establish account ownership. Startup
retains and logs unrecorded directories without assigning their contents to anyone. New
accounts do not inherit retained account numbers. A valid store need not be current: its
ownership records and deletion marks still apply, including deletion of a whole account
directory. Restore the [data directory](../guide/server.md#the-data-directory) as a whole.

## An admin's sign-in

Held by a browser's cookie or a bearer token of an admin account. Server settings: all but the
deployment's environment.

Can, beside what an [account's sign-in](#an-accounts-sign-in) can:
- read and change the system layer as written, its chat settings among it, and sign its
  providers in and out
- read every other account's configuration as that account writes it, its products' settings
  and its machines' entries among it, a secret written as its value only as set and one read
  from elsewhere as where it is read from
- read every other account's skills and instruction text
- while the server signs in by password, create local accounts and set their passwords
- delete accounts and set their roles
- read and replace the system's enrolment token, and replace any account's
- list every account, machine and client, rename, hide, revoke and delete every machine, revoke
  and delete every client, and grant system machines and the system's central MCP servers

Limits
- It reads no other account's sessions, saved workspaces, preferences or logins, and changes
  no other account's configuration, skills or instruction text, but sees the directory each
  account's terminals serve and the names of their files' targets and MCP servers; it uses
  every system central MCP server, and machines as any account does; and it can sign in as
  a local account by setting its password, while the server signs in by password, and enrol
  a command line or a machine as any account with its token, which the account sees.
- What a system entry starts runs on every root it reaches, an account's own machine and
  terminal included; a system provider's or central MCP server's credential naming an
  environment variable, a file or a command is read in the server process as the server's
  user, and any other system credential where its connection starts.

## An account's sign-in

Held by a browser's cookie or a bearer token, got by password or single sign-on. Server
settings: none.

Can
- read and change its own configuration, skills and instruction text, and sign its providers in
  and out
- read of the system layer what its sessions run with: entry names, models, modes, each system
  target's host, user and route, whether a system provider holds a login, instructions, skills
- follow live activity across its own sessions, including those outside the page it lists
- follow its own [personal preferences](../guide/server.md#personal-preferences) and change
  the terminal sidebar setting. An accepted message or root continuation updates those
  preferences even in a tethered session it joins
- save and name directories on machines it may use and name its own session roots. Its
  [saved workspaces](../guide/server.md#saved-workspaces) stay private to the account even
  on shared machines. Only sign-ins to that account can follow or change its saved
  directories and titles, not a machine or command line key. A saved path gives no access
  to the host
- open, view, prompt and delete its own sessions, in the scratch place and on the machines it
  may use. A viewer can read and save files and create, rename and delete files and directories
  as the root's user on those machines. In a scratch session, viewers can write only in the
  session's scratch directory and read only there and in the skill directories it is offered.
  These are the viewer's actions, not tool calls subject to model approvals. Deleting a
  directory removes its tree; renaming or deleting a link acts on the link, not its target
- join and drive its own live tethered sessions. A signed-in viewer joining one can list
  and search directories, read and save files, and create, rename and delete files and
  directories as the terminal's user, even outside the workspace, without model approvals.
  After the session closes, the viewer can read its history but the sign-in alone cannot
  supply a terminal to run it again
- list the directory names of a machine it may use, and read the modes a workspace's
  `.skyhook/config.yaml` there sets and why that file cannot be used, as its daemon's user,
  without a session
- read and replace its enrolment token, and so enrol its own machines and clients
- list its own sign-ins and end any of them
- rename, hide, revoke and delete its own machines, and revoke and delete its own clients
- use the system machines and central MCP servers granted to it

Cannot
- reach another account's sessions, preferences, configuration, machines or clients
- make the server process run a command: a credential source it names is read by one of its
  own machines, in an entry bound to it

Limits
- On a system machine every granted account runs as the daemon's user: one account's session
  can read and write another's files there, including its script snapshots, read the daemon's
  key and end the daemon, and with it every account's sessions there. Anyone who can act as
  the machine can also act for [scripts it runs](#a-connected-root) for other accounts.
- A workspace History link contains the host id and directory path. Sharing the address
  reveals both but grants no access to the workspace or sessions.
- A disconnected browser tab can still show what it already read and hold unfinished
  work in memory. On reconnect it checks the account name and creation time before
  reusing that work. A role change alone does not clear the tab.
- A sign-in lasts until it goes 30 days unused. A password change ends every other sign-in and
  replaces the enrolment token, and leaves enrolled clients and machines.
- The cookie goes to every service on the server's host at any port, and to a page of another
  application served from the server's origin.
- A page of the server's site (its host at any port, or a host of the same registrable domain)
  can frame the client signed in and steer a person's clicks and typing in it.
- Switching the deployment to single sign-on alone ends nothing made before: a local account's
  sign-ins, its enrolment token, and the clients and machines enrolled with it stand.

## A registered command line's key

Held by a tethered command line, and whoever can read its key. Server settings: none, except
that an admin account's command line signs the system's providers in and out.

Can: act as its account, reading its configuration for each terminal's product and its skills,
listing its account, its clients
and the machines it may use, and signing its providers in and out; and open and view the
sessions its terminals root in their directories, with the account's configuration and the
machines it may use as targets, the targets and MCP servers of its own files, and the modes its
directory's file sets, whose secrets written as values reach the server process;
an admin account's lists every account, machine and client, with what each terminal serves.

It can follow the account's preferences for its product and directory, follow recent choices
across all products and workspaces without their modes or locations, and change the terminal
sidebar setting. Selections its interactive sessions accept update those preferences and recents.

As [a connected root](#a-connected-root), the terminal also runs its sessions' scripts.

Cannot: change the account's configuration, delete a session, or reach its other sessions.

Limits: a password change or ending every sign-in ends none of it; revoking the client does.
Resuming another of the account's sessions by its id is refused naming that session's product,
directory or kind of place.

## An enrolment token

Held by admins for the system's, and by every sign-in to an account for the account's. Server
settings: none. An account's token enrols a [command line](#a-registered-command-lines-key) or a
[machine](#a-machines-key) of that account, the system's a system machine, and any downloads the
daemon. It stands until replaced, however often used, and what it enrolled outlives it.

A token registers a new machine, not a claim to settings under a name. The seed cannot
preconfigure a machine. In both layers, machine-specific MCP servers and defaults follow
the enrolled machine's id through a rename. A withdrawn grant suspends the account's rows;
a replacement under the same name never receives them. Target `origin` names are separate
[route references](#credentials-a-configuration-holds).

## A machine's key

Held by a machine's daemon, and whoever can read its key: the daemon's user, root, and every
session on that machine, unasked. Server settings: an admin's own machine key can sign the
system's providers in and out.

Can
- [download the daemon](../guide/server.md#downloading-the-daemon) for any platform while
  enrolled, even when out of date, through the stable HTTP API without a link connection
- connect as the machine and be sent what runs on it, for the sessions rooted on it and those
  that use it as a target, with the credentials of the targets and MCP servers reached from it
- run scripts as [a connected root](#a-connected-root) for any session rooted there, even on
  a system machine, with the authority of the agent running each script
- set the modes, targets and root-side MCP servers of the sessions opened on it, as their
  workspace's file would
- on an account's own machine, read the credential sources of the entries bound to it, and
  attach a command line: view, prompt, answer, shut down and open the account's sessions there,
  list the machine's directory names, and read the configuration and skills a session of the
  product it attaches as launches with there, credentials withheld
- through that attachment, manage [provider logins](../guide/server.md#provider-logins) as
  the machine's owner: sign providers in and out, cancel sign-ins, read status and check
  logins with the service. This includes system providers only while the owner is an admin
- through that attachment, follow preferences for that product on that machine,
  follow recent choices across the account and change the terminal sidebar setting.
  Interactive submissions accepted there update those preferences and recent choices

Cannot: reach the account's sessions elsewhere, change its configuration, list its peers or
read its tokens, including provider tokens. A system machine's key attaches no command line.

Limits
- A download proof can be replayed for the same path while the key remains enrolled and the
  signed time is within five minutes of the server's clock. It does not bind a server URL or
  admit a link. The digest comes from the same server as the executable: trust that server,
  its staged files and the HTTPS connection, including the terminating proxy.
- A copy connects as the machine while its daemon is offline or silent, and on an account's own
  machine attaches a command line at any time. A password change or a withdrawn grant ends none
  of it; [revoking](../guide/server.md#machines) the machine does.
- On an account's own machine, a session that may run a command can attach through the key.
- A session opened through the key runs with the account's configuration, and reaches the other
  machines the account may use as targets.

## A connected root

A session rooted on a daemon or a tethered terminal entrusts that peer with **every script**,
including a workflow supplied by a user and scripts of agents working on other targets. The
root sees the source, script input and tool results, not just the previews shown to the model.
This can disclose data from the session, other machines and central services even if the
script returns nothing. For example, a script counting matches on a private target gives the
root the matches, not just the count.

While the script runs, the root can ask the server to make tool calls as the originating
agent. The server applies that agent's tools, capabilities, approvals and policy. It cannot
tell whether the source actually asked for the call. A dishonest root can initiate other
allowed work, supply false results or misreport what it ran locally. This is not a sign-in,
a lasting right to call back, or authority to act as another agent. A machine used only as a
named target and a shim have no such role.

A daemon can keep computing and performing already delegated local reads while disconnected,
up to the space available for unacknowledged output. A loop producing no output can use
CPU indefinitely. Cancellation, closing the session and withdrawing access cannot stop
work on an unreachable machine. The server stops accepting new requests for an ended
script. On reconnect the daemon stops runs the server no longer owns. Reattaching a script
uses the session's normal access to its root. Script and process identifiers help the two
ends resume the right run; they confer no authority and cannot prove the peer kept that run.

The root also keeps [snapshots](../reference/job-output.md#script-calls-on-a-connected-root)
of local script reads in its user's cache: text, glob paths and search matches over 512 bytes
per field. The server keeps smaller fields in full, along with directory listings and skipped files.
The session trusts the root to preserve and serve the recorded bytes and to preview and
page its own results faithfully. When paging them the root can receive the selected JSON
Pointer, search pattern or JSONPath query. For a search result the server can send back
the list of skipped files the root reported. Anyone with that user's access can
read, change or remove the snapshots.
The server keeps the call records, including arguments and some output, and whatever the
script sent back.

[Deleting the session](../guide/server.md#deleting-a-session) lets the server ask its root
daemon to discard that session's script snapshots, only while the account may still use the
machine. The server takes the machine from its own session record and sends a session id,
not a path from a tool result or the workspace. Cleanup is best effort: even on an online
machine, snapshots can remain. Ending the script, disconnecting the root and deleting an
account do not request cleanup. A tethered terminal keeps its own cache.

## The daemon installation

[Automatic updates](../guide/daemon.md#automatic-updates) on Linux trust the configured
server to replace the program that runs as the daemon's user. Anyone who can publish its
binaries or change the download in transit can supply that code, including a rollback. The
[stable download authentication](../guide/server.md#downloading-the-daemon) proves the
requester's authority, not the publisher's. Plain HTTP accepts this risk on the entire path.
A session running as the daemon's user can also replace the program directly if that user
can write to its installation directory. Disabling updates does not remove that access.

After a compromise, changing the server URL, disabling updates or replacing only the machine's
key cannot be trusted to undo an installed replacement. Revoke the old machine, restore a
clean installation from a trusted source and enrol with a fresh key. Rotate other credentials
that were exposed to the daemon's user.

## Credentials a configuration holds

A credential written as a value, and an MCP server's `env` value, reads as set, to everyone, its
writer included; whoever may change its entry can change where it is sent and keep it.

| Credential | Read where | Used by |
| --- | --- | --- |
| A provider's login, key or header | In the server process, which sends it to its provider. A session reads environment values on first opening a conversation on that provider, commands and files on first request needing them. | Every session with its entry: for a system provider, every account's, on one quota. |
| A target's password or key passphrase | On the machine that starts the target's connection, sent there each time as written: a value, or where it is read from. | Every session with the target. |
| An SSH key | As a path on that machine. | The same. |
| A `target_add` credential | In the session's journal, and by every viewer of the call. | That session. |
| A central MCP server's header | In the server process, which sends it to the server's address. | Its account's sessions, or every admin's and every granted account's. |
| Any other MCP server's header or `env` | On the session's root. | Its sessions. |

Limits
- A system target connected from the root hands the root its credential, an account's own too.
- A new session resolves a target's `origin` by name. A literal password can therefore go
  to a different machine in a new session, as to a system machine while the account's own
  is hidden. Within a session a machine origin stays bound to its id across reopen; a
  `target_add` resolves the name afresh.
- A workspace's `.skyhook/config.yaml` is read whole by the server process at each draft and
  opening there, whatever it holds. A new session may use the stream its own opening read
  the file on, never a draft's. The server checks access again before the session uses it.
- A system route cannot pass through a non-system target. Replacing a dependency can make
  that route and those through it unavailable. Session warnings identify affected targets,
  not the credentials or where they are read.
- A target that sets `forward_agent` lets what runs at its destination use its origin's SSH
  agent while it is connected. OpenSSH adds file keys only to a private agent Skyhook starts,
  never to an inherited or forwarded agent. Using a file key alone does not start one.

## Without a credential

- **A session's model** is trusted with nothing, and what it reads can steer it. Its mode lists
  what it may do. Without read, the model cannot `copy` and cannot name a file as the request
  body of a `fetch`. Selecting a target for `write`, `replace` or `remove`, or for either end of
  a `copy`, requires `targets` in addition to the operation's own capabilities. Path
  permissions are scoped to the machine holding the path. A `copy` of a directory is approved
  by the directory's path at each end, not file by file, and follows no link below either.
  Saved output includes snapshots of reads, even outside the workspace. Paging a snapshot
  needs no new grant to the source. The route to its target still needs approval.
  A session's root receives the position and any search pattern when asked to page
  text it keeps. A named target receives only a file range, never the search pattern
  or JSONPath query used to inspect saved output.
  In standard `ask`, reads (even outside the workspace), agent operations and workspace
  writes run unasked. Execution, network access, targets, host permissions and other writes
  need approval. `interactive` and `mcp` are availability gates. Standard unattended sessions
  use `allow` regardless of `default_approvals`. Neither `allow` nor batch attendance bypasses
  capabilities or an explicit host policy. The scratch place allows its confined operations
  unasked and runs no command and reaches no target. [Chat](../guide/server.md#chat-sessions)
  uses only this place. Its mode capabilities and delegation depth come from the system's
  Chat settings or the product defaults, not the account's modes or depth.
- **Command-line attachments** are user input. `--image` can name a local file outside the
  workspace. The session receives the image and its resolved path, even when tethered. This
  grants no tool permission to read that path. The terminal file picker stays in the workspace.
- **Providers** receive every request sent them, and their answers reach the account whole.
  Tools run only after a response completes. If the provider gives conflicting identities,
  function names or arguments for a complete call, none of that response's calls run.
  Crash recovery uses saved outcomes to answer open calls without repeating the operations.
  An interruption without a saved outcome does not mean an operation had no effect.
- **MCP servers** receive the calls made to them, a central one from the server process.
  [Discovery limits](../configuration/mcp.md#using-imported-tools) cover the whole catalog a
  server sends, including entries skipped before registration.
- **Targets** run what a session sends, as the configured user. With `tls: insecure` or `off`,
  nothing checks which machine answers a WinRM target, unless its `auth` is `kerberos`.
- **Products** are compiled in and trusted as the server's own code.
- **The single sign-on provider** vouches for identity and, where roles follow it, for admins.
  Without an admin role mapping it creates only users. The server can start that way without
  a local admin and warns that [local bootstrap](../guide/server.md#the-first-admin) is over.
- **The reverse proxy** sees everything that crosses it in the clear.
- **The web client** is part of the release binary. A debug server trusts `target/web` on
  every page load: whoever can write there can supply the code that runs in a signed-in browser.
- **A visitor** gets the web client, its documentation, and how the server signs in.

## Known limits

- The server process has no egress filtering: scratch sessions' fetches, central MCP servers and
  providers, an account's own among them, reach whatever its network reaches.
- Nothing bounds an account's sessions, scripts, disk use or sign-in attempts.
- Agents in one session are not isolated from each other's job output. An agent with
  [`jobs`](../reference/tools.md) can list jobs across the session and inspect another agent's
  saved results. Selecting an owner does not grant that agent's tools or capabilities.
- Over plain `http` everything crosses in the clear, and peers cannot authenticate the server.
- Without a configured [public URL](../guide/server.md#running-it), the server accepts a
  cookie from any origin the browser sends it from, including for changes and display
  connections. A page on another origin of the same site can then act with the sign-in.
  Peer signatures still prove possession of the key but do not bind the proof to the
  destination URL, so they do not protect against a relay through another server.
- Every viewer of a session answers its approvals: any signed-in connection of its account, and
  a command line that reaches it. Where approvals are switchable, any viewer can select
  `allow` for the live session, approving pending calls too. The approval mode and scoped grants
  are shared, never saved as preferences. Unloading clears both; changing a route also clears
  grants on that route. Viewers share queued messages and attachments. Any viewer can remove or
  edit a waiting message. While one edits it,
  its batch and later messages, including direct prompts to the root, wait for that viewer
  to save, cancel, remove the message or disconnect.
  Sending a message from either client can select the model or delegation and mode for the
  whole batch at the next request boundary, including earlier messages from other viewers.
  A terminal viewer using `/retry` also selects them for all messages it retries.
  Leaving does not clear queued input. Even input held for a child that has not yet started
  keeps the session open after the last viewer leaves, unless the host stops it.
  Any viewer can steer a retry by sending a message or switching the root’s model or delegation.
  The new provider receives the request history, including work committed before the switch.
- A system machine's own file gives its targets and credentials to every session rooted there.
- Anyone who can write a workspace's `.skyhook/config.yaml`, `AGENTS.md` or `.agents/skills`,
  including a session there, can influence later sessions, even another account's. Targets
  can run programs at their origins. Workspace modes can grant capabilities absent from
  the account's own modes. MCP commands can start unasked as the machine or terminal user,
  not the hosting server's user, subject to the session's capability checks.
  Invalid workspace settings, including an MCP requirement no hosted product declares,
  stop opening rather than falling back to account settings.
- On reopen, a missing root mode needs a replacement. A mode adding capabilities requires
  explicit reselection even in Chat, except for `interactive`, which follows attendance.
  The root retains its original delegation depth ceiling on reopen. A workspace
  can still change instructions or narrow a mode.
- A [registered command line's key](#a-registered-command-lines-key) or an account's own
  [machine key](#a-machines-key) can influence a later draft in another client through an
  accepted message or root continuation in a session it can reach. A preference names a mode, not
  the capabilities it had when saved. A new draft uses its current definition. Standalone,
  whoever can write the user's preferences database can make the same choices. Batch jobs
  ignore preferences.
- An exported security report includes the agents' descriptions of the target and its exploits.
  The HTML pages display those descriptions as text. Their content security policy allows only
  the report's own scripts, styles and other resources. Test files stay with the run. The report
  names the models used and shows workspace paths relative to the workspace root. Text recorded
  by agents can still reveal other paths on the machine where the run took place.
- What an account's sessions left on machines stays when the account is deleted.
- A central MCP server withdrawn or changed stays connected to open sessions until each reopens.
  Reopening takes the current workspace instructions and all MCP servers now available to the
  account in that place, including new servers and those not selected at creation. The defaults
  for new sessions are not access controls. Server startup and individual calls remain subject
  to their capability requirements.
- A machine or command line that stays connected but never finishes what it runs holds back the
  end of its revocation, and the server's stop, for as long as it does.
