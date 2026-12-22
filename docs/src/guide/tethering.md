# Tethered command line

A tethered command line runs as a thin client of a Skyhook [server](server.md). The server
hosts your sessions. Other front ends on your account can join them while they run and read
their history afterwards. The terminal serves the session's root, runs its
[scripts](server.md#scripts-on-a-machine-or-terminal) and keeps
[snapshots of intermediate output](../reference/job-output.md#script-calls-on-a-connected-root)
in your Skyhook cache. History alone cannot retrieve those snapshots while the terminal is gone.

## Selecting the server

The user configuration file's `server` key tethers the command line:

```yaml
server: https://skyhook.example.com
```

Use a URL that reaches the server. If the server sets a [public URL](server.md#running-it),
use that URL exactly. Only an
`https` URL protects what crosses between the command line and the server ([what crosses the
link](server.md#what-crosses-the-link)). The file
is the one a local run reads: `--config <file>` if given, otherwise the first user
configuration file that exists (`$XDG_CONFIG_HOME/skyhook/config.yaml`, then
`~/.config/skyhook/config.yaml`). Without the key, the command line runs by itself or
[attaches to the server of a daemon](#attached-to-a-daemons-server), as [how the command line
runs](../configuration/overview.md#how-the-command-line-runs) says. A missing explicit file,
an unreadable file or invalid YAML stops even a command such as `stats` or `dump skills`.
When deciding whether to attach, a failure to load the configuration stops the command too.

The command line uses the same [HTTP proxy settings and limits](daemon.md#http-proxy) as
the daemon when connecting to the server.

When tethering, the terminal reads only `targets` and `mcp` from that file for sessions. It
checks them once when connecting and stops on errors. It does not load the invocation
directory's `.env`, your local skills or your instruction file. Providers, models, skills,
instruction text and provider logins come from your account on the server. A loaded skill is
[copied to your machine](instructions-and-skills.md#host-owned-skills) in the session's own
`skills` directory in your Skyhook cache.

New sessions start with the [MCP servers enabled for your account](server.md#mcp-servers-per-session).
Reopening uses the full current catalog for your account, product and place. In either case,
the terminal's targets and MCP servers replace same-named entries. They connect from your
machine as your user, reading credentials there. The server calls
[central MCP servers](server.md#central-mcp-servers) itself.

The server reads the [workspace file](../configuration/overview.md#a-workspace-file-on-a-server)
through the terminal for each draft, opening and reopening. Its `targets`, `mcp`, `modes` and
`default_mode` take precedence. Changes apply without tethering again. An invalid file stops
the operation with diagnostics.

What the server learns of the files: the terminal's display connection shows the server the
targets and MCP servers of its own file with their settings, each secret only as where it comes from (set in
the file, or read from an environment variable, a file or a command), never its value, the
variable's name, the path or the command; of the environment a server's command is started
with, the variables' names alone, never their values. The server keeps that while the terminal is
connected, shows it to your account, and to an admin the targets' and MCP servers' names
alone, and stores none of it. The server reads the
workspace's file whole as it drafts or opens a session there, and keeps nothing of it. Each
session the terminal roots, which the server hosts, is handed the targets and MCP servers'
settings as the files write them: a value written as itself crosses as itself, and an `env`,
`file` or `command` source as its description, read only on your machine. The server process
holds them while the session runs. The session's journal, in the server's data directory, keeps
each of the files' targets' settings but its password, as it keeps every configured target's;
nothing of an MCP server's settings is journalled, stored or put in an error.

## Registering

Before its first tethered run, register the command line once:

```sh
skyhook register
```

It reads the server from the `server` key (and fails, saying so, if there is none), asks for a
name, offering this machine's host name (`Name [laptop]:`, an empty answer takes it), and refuses
one that is not 1 to 128 ASCII letters, digits, `_`, `.` and `-`, or is `root`; and then
for your account's enrolment token, which it does not echo. It makes a key pair, enrols it as
a client of your account, and keeps the key in `credentials/client.key` beside the
configuration file, readable by your user alone. It prints the name the server lists the
command line under. `register` needs a terminal to ask in, and takes `--config <file>` as a
session does.

Your account's enrolment token is the one the server shows you at
`GET /api/v1/account/enrolment-token`. Once the command line is registered, its key alone
admits it: the token is not kept, and replacing it leaves registered command lines
registered. `skyhook-security register` registers the same way; both binaries can share one
key.

With a key kept already, `register` first asks the server about it. While the server accepts
the key, it refuses: the command line is registered. Once the server has revoked the key, or no
longer knows it because its client was deleted, `register` asks for a name and a token as
above, enrols a new key, and replaces the kept one only once the server has enrolled the new
one. If the server cannot be reached, or refuses the key for another reason (such as a version
mismatch), it stops with that reason and keeps the key.

## Starting

`skyhook` (or `skyhook-security`) starts as usual. It connects to the server with its key,
holding two connections, and opens its product's sessions there, rooted in its directory.
`--workspace` chooses another directory to serve. The terminal lists, as its own, the sessions
of its product this command line rooted in this directory, and resumes them with `--resume` or
`/sessions`. A session rooted by another registered command line, or in another directory, is
not resumed here: resume it from the command line and directory it was rooted in. Nor is
another product's session: `skyhook` lists and resumes only `skyhook` sessions, and
`skyhook-security` only its own.

If your account's configuration on the server cannot launch the command line's product, it
stops with the server's reason and the configuration's diagnostics.

These options carry over: `--model`, `--delegation`, `--mode` (`skyhook` alone has it),
`--block-capabilities`, `--resume`, `--prompt`, `--image` and `--script` (the script and images
are read from your machine). The mode names one of the modes your configuration on the server
or the directory's `.skyhook/config.yaml` defines, and the delegation one of its delegations;
what a session may do is always that mode's,
less what the session blocks. A model, delegation or mode the session does not offer stops the
command line before any prompt or script runs.

A product's own session options fill in the scope form of a new session: `skyhook-security
--workers 6` opens the form with 6 workers, and a prompt given with `--prompt` is sent with it.
They apply to a new session only: with `--resume` the command line stops, naming the option,
since a resumed session keeps the scope it has. A batch job sends the form as its options fill
it, with the server's values for the rest.

A product's settings file (such as `skyhook-security`'s `--security-config`), whose settings
the server keeps, is not available while tethered, and stops the command line naming the file.

Both tethered and [attached](#attached-to-a-daemons-server) terminals use only your
[server preferences](server.md#personal-preferences), never a local copy. New drafts use
your last accepted choices for this product and directory on this client or machine if
still available. Recent choices in the model picker span your account, including the web
client. The sidebar setting is shared across your connected terminals.

A draft starts with the server's [approval mode](server.md#approval-modes) unless you choose
another. Joining an open session keeps its live policy.

`batch` runs its job as a session the server hosts, rooted in this directory, as the
[headless guide](headless.md) describes.

## Reports and inspection

These commands ask the server about the sessions the terminal lists: sessions of the same
product rooted by this registered command line in the selected workspace. `--workspace` selects
the directory and defaults to the current one.

- [`stats`](../reference/cli.md#stats) reports on them in the same formats as untethered,
  `--list` listing those the server can read without upgrading them. A session the terminal
  does not list is refused.
- [`skyhook-security runs`](../reference/cli.md#security-runs) lists the security runs in that
  workspace. Pass a session ID to print the report. With `-o DIR`, the command writes the report
  to a local directory, not to the server.
- `dump config` prints the configuration a new session of the product launches with, as the
  server composes it from the system's layer and your account's, defaults included, with the
  modes and targets of the directory's `.skyhook/config.yaml` laid over it as a session there
  gets them. A file error stops the dump. It prints nothing else
  of that file, nothing of the terminal's own file and nothing of a machine's rows. Each
  entry or key your own layer or that file defines is printed in full, in the form an
  untethered `dump config` prints, but a credential written as its value and each value of an
  MCP server's `env`, which read as `{set: true}`. Each entry the system's layer defines is printed
  in another form, under its kind, as your sessions run with it:
  - a `provider` as its `models`, each with the model it is served as, its context size and
    whether it takes images;
  - a `mode` as its `capabilities`, `hint` and `description`;
  - a `delegation` as its `model` and the `children` it offers, with their hints;
  - an `mcp` server as the capabilities it `requires` and whether it starts by `default`;
  - a `target` as `targets` shows it on inspection: its host, port, user and operating system; its
    workspace, origin and via; the kind of its authentication and whether it forwards an
    agent; the kind of its TLS trust; and its KDC. No credential, key path, SSH option, CA
    path or fingerprint is among them.

  Each key the system's layer defines, each entry of a product's settings, and each delegation
  your sessions are not offered is printed by its name alone, with no value. A product's session option given to it stops it, naming the
  option.
- `dump skills` lists the skills a session in the directory is offered, in the form an
  untethered `dump skills` prints: the system's skills on the server, your account's own over
  them, and the workspace's own (`.agents/skills` in the directory and above it) over both.
  A skill on the server is listed with the layer that holds it, the system's or your
  account's, in place of a path, and a problem reading one names its place in that layer.

## Provider logins

Tethered or [attached](#attached-to-a-daemons-server), `auth login` and `auth status` work on
the login the server keeps for the provider your account uses: your own entry if your layer
defines one, otherwise the system's. When attached, the account is the machine's owner.

```sh
skyhook auth login work
skyhook auth status work --check
```

`auth login` signs the entry in on the server with the same flows as a local login. Without
`--headless` it opens the browser on this machine, or prints the address to open, and catches
the browser's return here. The server checks the return against the sign-in and exchanges it
with the service. With `--headless` the command prints where to go and the code to enter
there, then waits for the service to accept the code. Either way it then
says whether the server kept the login, and stops waiting if the server's sign-in ends first,
at its time limit, because another sign-in replaced it, or because it was cancelled. Its tokens stay on the server and
nothing is kept on this machine. Only an admin signs in a
system entry, whose login every account's sessions on that provider then use; anyone else is
told the provider is the system's, and may define an entry of their own of that name.

`auth status` reports the server's login and a sign-in under way or the last one's failure.
`--check` has the server present the login to the service, in a request that spends no quota,
and fails unless the service accepts it. Neither prints a token. A system entry's login is
shown to admins alone. There is no command to sign an entry out; the server's
[API](server.md#provider-logins) does that.

## Other viewers

A signed-in front end of the same account, such as a web page, lists your tethered sessions.
While a session runs, you can send prompts, answer questions and approvals, and interrupt
it from any viewer. The first answer wins. Leaving a view doesn't stop the session as long
as its terminal keeps serving the root. Unanswered questions wait for a viewer to return.
Other accounts cannot see the session.

After the session closes, you can still read its history in the browser without reconnecting
a terminal. To run the session again, close all views of its history, then resume it from the
same command line in the same directory.

## When the terminal or the server goes away

The terminal is its session's root. It holds two connections to the server: the control
connection, on which it serves its directory as the session's root, and the display
connection, on which it views and drives the session. When it quits, crashes, or loses either
connection, the session stops as an untethered session does when its terminal quits or
crashes, whoever else views it, and resumes later from this command line in this directory.
A second terminal of this command line in this directory that opens the session joins it:
quitting that terminal leaves the session running on the first, and nobody is told.

When the server stops, revokes this command line, or deletes its account, the terminal stops.
It shows the server's reason when the server gave one before the connection ended, and
otherwise that its connection to the server ended.
Revoking it ends its connections and the sessions its terminals root; a turn it started in
another open session of your account, one it had joined, runs on, as any viewer's turn does
once the viewer leaves.

## Version mismatches

The command line and the server must speak the same protocols. One of another version stops
with one message that names both ends' versions and says which to update: this command line,
or the server.

## Attached to a daemon's server

On a computer where a [daemon](daemon.md) runs, enrolled as one of your account's own
machines, the command line can use the daemon's server without registering, through the
daemon's own key: when its configuration names no `server` and defines no `providers` while
one daemon of yours runs, or whenever `--attach <file>` names a daemon's file, as [how the
command line runs](../configuration/overview.md#how-the-command-line-runs) says. The daemon's
own `targets` can stay in the shared `config.yaml`. A daemon run with no per-user runtime
directory, such as a system service, keeps no file, and no command line attaches through it
([the daemon guide](daemon.md#attaching-a-command-line)).

Attached, the command line holds one connection to the server, and roots nothing: the
sessions it opens are the daemon's machine's, rooted on it in the command line's directory.
They get the targets of the daemon's configuration file and the machine's rows of your
account's configuration, with the directory's `.skyhook/config.yaml` supplying modes,
targets and MCP servers, as any session on that machine does. They get nothing of the
command line's own file. The terminal's footer shows, beside the directory, `on <machine>`;
every other command first says on standard error `<command line>: attached to machine
<machine>`.

What it can do: open its product's sessions on that machine, list and resume them, the
`/sessions` switcher showing those of its directory, view and drive them (prompts, answers to
what they ask, interrupts), and read what opening one needs: the models, modes and
delegations offered. It can also read your account's recent choices and change the
terminal sidebar setting. Accepted messages and root continuations update your preferences.
[Provider logins](#provider-logins) work as on a registered command line, including for
system providers if the machine belongs to an admin.

`stats` and `skyhook-security runs` read the product's sessions on the
machine. `dump config` and `dump skills` print what a [tethered](#reports-and-inspection) one
prints, `dump config` for the machine its sessions launch on, with that machine's rows of
your account's configuration: the configuration a new session there launches with,
credentials and each MCP server's `env` value as `{set: true}`, and the skills it is offered. Quitting the terminal leaves its sessions running, as any viewer's leaving does; a
`--prompt` job shuts down the session it opened once it is done, as anywhere else.

What it cannot do: reach a session rooted anywhere else, on your account's other machines,
in the scratch place or in a terminal's directory, which is answered as one that is not your
account's; open a session on another machine; change your configuration; list accounts or
machines; or read tokens. `register` takes no `--attach`, and needs a `server` in
the configuration, as without a daemon. A product's settings file stops it, as tethered.

The daemon's machine lists each attached command line while it is connected. The key is the
machine's: whoever can read it, a session running on that machine among them, can attach
([the trust model](../development/trust-model.md#a-machines-key)). Revoking the machine ends
attached command lines, each told so once the sessions rooted on it have ended; so does the
daemon stopping in order, each told it stopped; changing the password or signing out
everywhere ends none.
