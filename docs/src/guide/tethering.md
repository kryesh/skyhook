# Tethered command line

A command line can run as a thin client of a Skyhook [server](server.md): the terminal is the
same, but its sessions are hosted by the server, configured by the server, and visible to
your account's other front ends while they run. The session's root is still the terminal's
own directory: its commands, file tools, targets and MCP servers run on your machine, in the
directory you started it in.

## Selecting the server

The user configuration file's `server` key tethers the command line:

```yaml
server: https://skyhook.example.com
```

The value is the server's public URL, as its administrator set `SKYHOOK_PUBLIC_URL`. Only an
`https` URL protects what crosses between the command line and the server ([what crosses the
link](server.md#what-crosses-the-link)). The file
is the one a local run reads: `--config <file>` if given, otherwise the first user
configuration file that exists (`$XDG_CONFIG_HOME/skyhook/config.yaml`, then
`~/.config/skyhook/config.yaml`). There is no flag for a local run: a file without the key, or
`--config` naming one, runs the command line by itself, as does no file at all. A file that
exists but cannot be read, or holds no mapping of settings, stops every command with that
error, even one that never reads the rest of the configuration, such as `stats` or `dump
skills`; such a command still does not check the file's other settings.

When the key is present, nothing else of the local configuration is read for sessions: not the
file's other keys, not the invocation directory's `.env`, not the workspace's
`.skyhook/config.yaml`, not your own skills directory or instruction file. Providers, models,
modes, targets, MCP servers, skills, instruction text and provider logins all come from your
account's configuration on the server, but for the file's own `targets`, which a session also
gets and which [connect from your
machine](execution-targets.md#targets-of-the-machine-a-session-is-rooted-on). A skill a session
loads is copied onto your machine first, into the session's own directory in `skills` in your
Skyhook cache directory ([where skills live](instructions-and-skills.md#host-owned-skills)).
A new session gets the MCP servers that are [on for your
account](server.md#mcp-servers-per-session).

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

Your account's enrolment token is shown when you rotate it on the server. Once the command
line is registered, its key alone admits it: the token is not kept, and rotating it leaves
registered command lines registered. `skyhook-security register` registers the same way; both
binaries can share one key.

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

These options carry over: `--model`, `--mode` (`skyhook` alone has it), `--block-capabilities`,
`--resume`, `--prompt`, `--image` and `--script` (the script and images are read from your
machine). The mode names one of the modes your configuration on the server defines; what a
session may do is always that mode's, less what the session blocks. A model or
mode the session does not offer stops the command line before any prompt or script runs.

A product's own session options fill in the scope form of a new session: `skyhook-security
--workers 6` opens the form with 6 workers, and a prompt given with `--prompt` is sent with it.
They apply to a new session only: with `--resume` the command line stops, naming the option,
since a resumed session keeps the scope it has. A batch job sends the form as its options fill
it, with the server's values for the rest.

A product's settings file (such as `skyhook-security`'s `--security-config`), whose settings
the server keeps, is not available while tethered, and stops the command line naming the file.
A session a tethered terminal opens starts in the approval mode the server's configuration sets
([approval modes](server.md#approval-modes)); one it joins runs as it was opened.

`batch` runs its job as a session the server hosts, rooted in this directory, as the
[headless guide](headless.md) describes.

## Reports and inspection

These commands ask the server, about the sessions the terminal lists in the directory
`--workspace` names (the current one by default): those of its product this command line
rooted there.

- `stats` reports on them in the same formats as untethered, `--list` listing them all, as the
  session list does. A session the terminal does not list is refused.
- `skyhook-security runs` lists the security runs among them, and `skyhook-security runs <id>`
  shows one as its Research page, as untethered.
- `dump config` prints the configuration a new session of the product launches with, as the
  server composes it from the system's layer and your account's, in the form an untethered
  `dump config` prints, defaults included: each entry or key your own layer defines in full,
  credentials included; each the system's layer defines by its name alone, with no value. A
  product's session option given to it stops it, naming the option.
- `dump skills` lists the skills a session in the directory is offered, in the form an
  untethered `dump skills` prints: the system's skills on the server, your account's own over
  them, and the workspace's own (`.agents/skills` in the directory and above it) over both.
  A skill on the server is listed with the layer that holds it, the system's or your
  account's, in place of a path, and a problem reading one names its place in that layer.

## Provider logins

`auth login` and `auth status` work on the provider's login the server keeps, of the entry your
account's configuration on the server uses for that name: your own entry if your layer defines
one, otherwise the system's.

```sh
skyhook auth login work
skyhook auth status work --check
```

`auth login` signs the entry in on the server with the same flows as untethered. Without
`--headless` it opens the browser on this machine, or prints the address to open, and catches
the browser's return here, as an untethered `auth login` does; it hands that return to the
server, which checks it is this sign-in's and exchanges it with the service. With `--headless`
it prints where to go and the code to enter there, as an untethered `auth login --headless`
does, and waits while the server waits for the service to accept the code. Either way it then
says whether the server kept the login, and stops waiting if the server's sign-in ends first,
at its time limit or because another sign-in replaced it. Its tokens stay on the server and
nothing is kept on this machine. Only an admin signs in a
system entry, whose login every account's sessions on that provider then use; anyone else is
told the provider is the system's, and may define an entry of their own of that name.

`auth status` prints what the server keeps of the login, as an untethered one prints what the
credentials file holds, and a sign-in under way or the last one's failure; `--check` has the
server present the login to the service, in a request that spends no quota, and fails, as
untethered, unless the service accepts it. Neither prints a token. A system entry's login is
shown to admins alone. There is no command to sign an entry out; the server's
[API](server.md#provider-logins) does that.

## Other viewers

A signed-in front end of the same account, such as a web page, lists a tethered session while
it runs, views it, and drives it: prompts, answers to what the session asks, interrupts. The
first answer to arrive is the session's. No viewer's leaving stops a session, the terminal's
included: what it asks while nobody views it waits for a viewer to answer it. Another account
sees nothing of the session.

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
