# Machine daemon

`skyhook-daemon` makes a machine one that a Skyhook server can run sessions on. It is a small
program that connects out to the server and stays connected, so the machine needs no open port
and no SSH access, only a route to the server's URL. Only an `https` URL protects what crosses
that connection ([what crosses the link](server.md#what-crosses-the-link)).

The server opens a stream to the daemon for each [session on the
machine](server.md#sessions-on-machines), serving the workspace directory the session was
opened in, and the daemon serves every stream itself: `ps` shows one `skyhook-daemon` however
many sessions it serves, beside the commands they run. It runs each session's tools there
([scripts](server.md#scripts-on-a-machine-or-terminal), commands, file reads and writes,
searches, fetches, MCP servers but the [central](server.md#central-mcp-servers) ones the server
calls, and connections to further
[targets](execution-targets.md)) as the user the daemon runs as, with
that user's access. The server also opens a stream for a session that uses the
machine as a [target](server.md#machines-as-targets), serving the target's workspace, the user's
home directory unless the machine sets another. On a stream with no session, the daemon also
sends the names of the directories that [complete a
workspace](server.md#sessions-on-machines) being typed for the machine. When a session's
stream ends, the commands it started are stopped; other sessions on the machine are not
affected. The server ends a session's stream
when the session closes, and when the session's account may no longer use the machine: its
grant withdrawn, the machine revoked, or the account deleted. Nothing more starts on the
stream from that change on, the commands running there are stopped as an interrupt stops them,
and the stream ends once they have. An upgraded `skyhook-daemon` file is used once the daemon
restarts. Whatever ends the daemon ends every session's stream on the machine at once, the
kernel's out-of-memory killer among them. On Linux the daemon raises its soft limit of open
files to its hard limit as it starts, since every session shares it, and the commands sessions
run start with that limit too.

A session's stream stands apart from the daemon's control connection, on which the server asks
for it. While the control connection is lost the machine is offline: a session whose stream is
open runs on over it, a session rooted on the machine that needs a new stream waits for the
daemon and goes on once it connects again, and a call on the machine as a target fails at once.
If the stream drops, ordinary calls running on it fail. Scripts in a session rooted here
[reconnect](server.md#sessions-on-machines) while the same daemon and server are running.
A disconnected script can keep computing and reading local files it was authorized to read.
It waits if it needs the server or fills its output buffer, but a loop need not do either.
If the machine stays disconnected, it can keep using CPU until you stop the daemon.

Sessions keep files in the cache directory of the daemon's user, `~/.cache/skyhook`, or under
`$XDG_CACHE_HOME` when that is set (on Windows, `%LOCALAPPDATA%\skyhook`): in `spill`, output
from their tools, including
[script snapshots](../reference/job-output.md#script-calls-on-a-connected-root), and in `skills`,
a copy of each of the server's skills a session loaded
([where skills live](instructions-and-skills.md#host-owned-skills)).
Each session has a directory of its own in each. On Unix a spill directory that others
can enter is refused; on Windows it inherits access from its parent. All accounts using
a system machine run as the same user and can read or clear these files. Clearing a
[spill file](../reference/job-output.md#spill-files) loses the output kept there.

The daemon runs on Linux (x86_64 and aarch64) and Windows (x86_64).

## Configuration

The daemon takes no arguments but [`--help` and `--version`](../reference/cli.md#daemon). Its
environment configures it:

| Variable | Meaning |
| --- | --- |
| `SKYHOOK_SERVER` | Required. An `http://` or `https://` URL that reaches the server. If the server sets a [public URL](server.md#running-it), use that URL exactly. |
| `SKYHOOK_AUTO_UPDATE` | Linux only. `true` (default) [updates the executable](#automatic-updates) from `SKYHOOK_SERVER`; `false` disables checks and installation. The daemon image sets `false`. |
| `SKYHOOK_ENROLMENT_TOKEN` | An enrolment token: the server's system token, or your account's. Needed only until the server has enrolled this machine; see [enrolment](#enrolment). |
| `SKYHOOK_NAME` | The name the machine asks to be listed by: 1 to 128 ASCII letters, digits, `_`, `.` and `-`, never `root`; the daemon refuses to start with another. Default: the machine's host name, cut to the characters a name may hold. If another enrolled machine of its owner has that name, the server [refuses](server.md#machine-names) to enrol it. |
| `SKYHOOK_STATE_DIR` | The directory the daemon keeps its key in. Default: `$XDG_STATE_HOME/skyhook`, which is `~/.local/state/skyhook` unless `XDG_STATE_HOME` is set; on Windows, `%LOCALAPPDATA%\skyhook`. |
| `SKYHOOK_CONFIG` | The configuration file whose `targets` sessions on the machine are given, read in place of the daemon user's `config.yaml`. Default: that file. |

A variable set to nothing counts as not set.

A session rooted on the machine also gets the `targets` of a configuration file:
`SKYHOOK_CONFIG` where it is set, otherwise the daemon user's `config.yaml`, in the same
configuration directory the `skyhook` command reads: `$XDG_CONFIG_HOME/skyhook`, else
`~/.config/skyhook`, the first that has the file. The daemon reads the file once, as it starts,
before it connects to the server, and decodes its `targets` alone; the file's other settings
are neither applied nor checked. A file named by `SKYHOOK_CONFIG` must exist. A missing
optional file, an empty document or a null root supplies no targets. An unreadable file,
invalid YAML, a non-null value other than a mapping, an invalid target or a broken
[route within the file](execution-targets.md#targets-of-the-machine-a-session-is-rooted-on)
stops the daemon with diagnostics:

```text
skyhook-daemon: the configuration file its sessions would be given is refused:
  /home/build/.config/skyhook/config.yaml:3:11: `targets.db.host`: invalid target hostname `a b`
```

Every session is handed the targets as the daemon decoded them then: an edit to the file takes
effect once the daemon is restarted. A target may route through targets only the server
defines; whether such a route holds is judged per session. A session rooted on the machine also
gets the targets, MCP servers and modes of its workspace's `.skyhook/config.yaml`. See
[targets of the machine a session is rooted
on](execution-targets.md#targets-of-the-machine-a-session-is-rooted-on) and [a workspace file on
a server](../configuration/overview.md#a-workspace-file-on-a-server).

### HTTP proxy

The daemon and tethered command line read `HTTPS_PROXY`, `HTTP_PROXY`, `ALL_PROXY` and
`NO_PROXY` as curl does for the server's URL. Only an HTTP proxy (`http://`, optionally with
`user:password@`) is supported, even for an HTTPS server. The proxy must accept `CONNECT` with a
2xx response. Its status line and headers, through the terminating empty line, must fit in
8 KiB. An HTTPS server's certificate is checked against the Mozilla root list and the
machine's own certificate store.

## The machine's key

The server knows a machine by a key pair. The daemon generates one the first time it starts,
keeps it in `daemon.key` in its state directory, and uses it again at every later start: the
key is the machine. Keep the state directory across restarts and upgrades, or the daemon
returns as a machine the server does not know.

The file holds the private key, so whoever can read it can be the machine. The daemon creates
it readable by its own user only, in a state directory it creates the same way, and refuses to
start with a key file that other users could read or replace, or to write one into a state
directory that others can enter (`not a directory only its user can use`). The rule is the one for
[credential files](../configuration/authentication.md#credentials): on Linux the file is owned
by the daemon's user and gives no access to group or others (`chmod 600`); on Windows its owner
and everyone its access list allows are that user, SYSTEM, Administrators or TrustedInstaller.
On Windows the file takes its access from its directory, which under `%LOCALAPPDATA%` is the
user's alone; a state directory elsewhere must be as private.

Sessions on the machine run as the daemon's user too, so they can read the key: anyone whose
sessions the machine runs can keep a copy, connect as the machine with it, and be sent the
sessions other accounts open there, until the machine is revoked. A copy of an account's own
machine's key also [attaches](#attaching-a-command-line) a command line to that account's
sessions on the machine, whether or not the daemon is connected: it views, prompts and answers
them, and opens new ones there. It can also read the account's recent choices and update
[personal preferences](server.md#personal-preferences). It can manage the account's
[provider logins](server.md#provider-logins), including system providers if the owner is an
admin. Grant a machine only to accounts
you would give a shell as the daemon's user. Withdrawing a grant does not
take the copy away.

After withdrawing a grant from someone you no longer trust, revoke the machine on the server
and stop the daemon. If the daemon's user could write to the executable or its directory,
**reinstall the daemon from a trusted source before starting it again**. A session could have
replaced it even with automatic updates disabled.
[Changing the key alone is not enough](../development/trust-model.md#the-daemon-installation).

Remove `daemon.key` and start the daemon with a current enrolment token to enrol it under a
fresh key. Give the new machine the old one's name so targets that name it follow it, grant
it to the accounts that are to use it and configure its
[per-machine MCP servers](server.md#mcp-servers-per-machine) and defaults anew.
The [server guide](server.md#machines) lists the steps. See the
[trust model](../development/trust-model.md#known-limits) for what else sessions share.

## Enrolment

A server admits a machine whose key it knows, and enrols one it does not know when its daemon
presents an enrolment token. The token decides whose the machine is:

- The server's **system token** enrols a system machine, which an admin grants to the accounts
  that are to use it. An admin reads it with `GET /api/v1/machines/enrolment-token`.
- Your **account's token**, the one that also registers your command lines, enrols a machine
  of your own, which you alone use and nobody is granted. Read it with
  `GET /api/v1/account/enrolment-token`.

To add a machine to a [server](server.md#machines):

1. Read the token from the server, as an admin the system's or as yourself your account's.

   ```sh
   curl https://skyhook.example/api/v1/account/enrolment-token \
     -H "Authorization: Bearer $TOKEN"
   ```

2. On the machine, take the daemon from the server with the token, which
   [hands out](server.md#downloading-the-daemon) the one of its own version, and start it with
   the server's URL and the token.

   ```sh
   export SKYHOOK_SERVER=https://skyhook.example SKYHOOK_ENROLMENT_TOKEN=...
   curl -fLo skyhook-daemon "$SKYHOOK_SERVER/download/daemon/linux-x86_64" \
     -H "Authorization: Bearer $SKYHOOK_ENROLMENT_TOKEN"
   chmod +x skyhook-daemon
   ./skyhook-daemon
   ```

   The daemon prints the machine's key, and `connected as <name>` once the server has enrolled
   it and holds its connection, with the name the server lists the machine by.

3. The machine is now among the server's machines, `GET /api/v1/machines`, with the key the
   daemon printed, under the name it asked for; if another enrolled machine of its owner has
   that name, the daemon is [refused](server.md#machine-names) instead. A machine of your own is yours to use
   from now on. A system machine no account can use yet; an admin grants it to those that are
   to.

   ```sh
   curl -X PUT https://skyhook.example/api/v1/machines/1/grants/alice \
     -H "Authorization: Bearer $TOKEN"
   ```

From then on the key alone admits the machine, so remove the token from the daemon's
environment. Asking the server for a new token leaves enrolled machines as they are, and the
token before it enrols nothing more ([what replaces a token](server.md#enrolment-tokens)). The
daemon presents the token only until the server first admits it, and does not
pass it on to the commands sessions run.

## Automatic updates

On Linux the daemon checks the configured server at startup and whenever it dials its
control connection again. It never polls or checks for a session's stream. It uses the
[stable download API and authentication](server.md#downloading-the-daemon), independently
of the link handshake: an enrolment token while enrolling, otherwise a signed request with
the machine's key. If the server rejects a leftover token, the daemon retries with its key.

The daemon trusts `SKYHOOK_SERVER` to supply **code to run as its user**. Use HTTPS. With
plain HTTP, anyone able to change the traffic can supply both the executable and its digest.
A match means identical bytes, not the same version number. Rolling the server back can roll
the daemon back too, and the server's build replaces even a custom build of the same version.

The daemon verifies the download against the server's SHA-256 digest before replacing its
executable atomically, without keeping a backup. **A compatible daemon keeps running** and
uses the new build on its next normal start. A failed check does not prevent it from serving.
If the server refuses its version or the daemon cannot decode the initial link messages, and
a different build is installed, it exits with **status 2**. Restart it to run that build.
The daemon never restarts itself. A version refusal without a replacement is still status 1.

For an externally managed installation set `SKYHOOK_AUTO_UPDATE=false`. The daemon also
leaves the installation to you if it cannot write to its installation directory. On Windows
updates are always manual. Stop the daemon, replace its executable with the [server's
build](server.md#downloading-the-daemon), then start it again with the same state directory to
keep its enrolment. To keep a local build, leave updates off.

## What the daemon reports

The daemon writes plain lines to standard error when something changes:

```text
skyhook-daemon: this machine's key is 5b308be66d95dec6707ef9ff90ed8de8823de03c176176194893c5c0d1c768ea
skyhook-daemon: connecting to https://skyhook.example/
skyhook-daemon: not connected: Connection refused (os error 111); trying again
skyhook-daemon: connected as build-7
```

While it is not connected it keeps trying, waiting up to 30 seconds between attempts. It names
each reason once, not once for each attempt. Sessions it is already serving go on meanwhile.

It stops with exit status 1 when it cannot go on until someone acts: its environment or its key
file cannot be used, or the server refuses it without an [automatic update](#automatic-updates)
that calls for a restart. Its last line says which:

- **Not enrolled.** The server does not know the machine's key, and the daemon presented no
  enrolment token or one the server does not accept. Set `SKYHOOK_ENROLMENT_TOKEN` to a
  current token, the system's or your account's, and start the daemon again.
- **Name taken.** Another enrolled machine of the same owner has that name, or the account
  has settings for a granted machine under that name. Choose a different
  [machine name](server.md#machine-names) with `SKYHOOK_NAME` and start the daemon again.
- **Revoked.** The machine was revoked on the server, by an admin or, for a machine of an
  account's own, by that account, which told the daemon so, dropped its connection and refuses
  its key from then on. No token enrols a revoked key again until the revoked machine is deleted. To
  bring the machine back as a new one, remove `daemon.key` and enrol; a revoked machine's
  [name](server.md#machine-names) is free, so it can ask for the old one.
- **Already connected.** Another daemon with the machine's key is connected to the server and
  answers it, so the machine is served and this daemon is not wanted. A daemon whose connection
  has stopped answering, as one on a machine whose network is gone, is taken for lost instead,
  and the new one comes in. A daemon that is stopping still answers until it has exited, so
  start the daemon that replaces it only once it has.
- **Out of date.** The daemon and server must agree on the link and root protocol versions,
  not the release number. The line and the server's machine listing show both sides' protocol
  versions. If [automatic updates](#automatic-updates) installed a replacement, the daemon
  exits with status 2 instead: restart it. Otherwise install a
  [compatible daemon](server.md#downloading-the-daemon) and start it with the same state
  directory to keep the machine's key and enrolment.
- **Signature not verified.** `SKYHOOK_SERVER` must match the server's [public URL](server.md#running-it) if it sets one.

On SIGTERM or SIGINT, or Ctrl-C on Windows, the daemon tells the server it is
stopping; a second one ends it at once, as killing it would. The
server starts nothing more on the machine, stops the sessions rooted there as their quit would,
their viewers told "This session stopped: its machine's daemon stopped; continue it once the
machine is back", and stops what other sessions run there through their targets; each session's
stream ends once what ran on it has, and the server then acknowledges the stop. The daemon
exits with status 0 once that is done, even if work on a stream the server lost is still
cleaning up. On a stream still connected, a read stuck in the machine's kernel, as on a hung
network file system, keeps the session's stream from ending. The daemon stays stopping until
the read returns, a second stop request comes, or a service manager's stop timeout ends it.
If the daemon is disconnected before the server acknowledges the stop, it reconnects to tell
the server as long as a session's stream is still served, and exits as soon as none is.
The sessions it stopped wait, interrupted, until someone
continues them once the daemon is back. If the daemon is killed instead, or ends on a second
stop request, the commands and SSH agents its sessions started go on running on Linux and macOS
until something ends them, as the [systemd unit](#running-it-under-systemd) and the
[container](#running-it-in-a-container) below do.

## Attaching a command line

While it runs, a daemon whose user has a runtime directory (`$XDG_RUNTIME_DIR`, where it is
an absolute path of a directory the user owns, as a logged-in or lingering user has on Linux)
says so in it, in a file
`skyhook/daemons/<its key>` that names the server it serves and where its key is kept, never
the key itself. A `skyhook` command line of the same user on the same computer finds it there,
and any command line may be named it with `--attach`; it then
[attaches](tethering.md#attached-to-a-daemons-server) to that server with the daemon's key,
as [how the command line runs](../configuration/overview.md#how-the-command-line-runs) says:
it opens and resumes sessions on this machine, in its own directory, without being
registered. Only a machine of an account's own is attached to; a system machine's key is not
admitted for it.

The daemon writes the file once it holds its key, before it connects, and removes it as it
exits; a daemon that crashes leaves it, and a command line passes over a file no running
daemon holds. A second daemon of the same key writes none. A daemon with no runtime directory,
such as the systemd unit below, or one on Windows, writes no file. One whose file cannot be
written goes on, and says so:

```text
skyhook-daemon: no command line can attach through this daemon: its file in /run/user/1000 could not be written: Permission denied (os error 13)
```

## Running it under systemd

Sessions' tools run as the unit's `User`. For [automatic updates](#automatic-updates),
install into a dedicated directory writable by that user. For example, as root:

```sh
install -d -o skyhook -m 700 /opt/skyhook-daemon
install -o skyhook -m 700 skyhook-daemon /opt/skyhook-daemon/skyhook-daemon
```

The unit restarts the daemon on status 2, but not on an orderly stop (0) or a failure that
needs someone to act (1). For a package or other externally managed install, use its path in
`ExecStart` instead and add `Environment=SKYHOOK_AUTO_UPDATE=false` under `[Service]`.

```ini
[Unit]
Description=Skyhook daemon
Wants=network-online.target
After=network-online.target

[Service]
User=skyhook
Environment=SKYHOOK_SERVER=https://skyhook.example
Environment=SKYHOOK_STATE_DIR=/var/lib/skyhook
# Holds SKYHOOK_ENROLMENT_TOKEN=... until the machine is enrolled; readable by root only.
EnvironmentFile=-/etc/skyhook/daemon.env
StateDirectory=skyhook
StateDirectoryMode=0700
ExecStart=/opt/skyhook-daemon/skyhook-daemon
KillMode=mixed
Restart=on-failure
RestartPreventExitStatus=1

[Install]
WantedBy=multi-user.target
```

`KillMode=mixed` sends the stop signal to the daemon alone, which then ends its sessions in
order, and kills whatever the daemon's sessions left running once the daemon has ended, however
it ended. A service manager or container runtime kills a daemon still stopping when its stop
timeout ends, here the unit's `TimeoutStopSec`, which it inherits from the manager unless it
sets one. That ends the daemon, its sessions and their commands at once, and the server finds
the machine offline rather than stopped in order. The timeout is the deployment's to raise
where sessions take longer to stop.

## Running it in a container

`just image` builds the daemon as a container image, `skyhook-daemon`, tagged with its version,
such as `skyhook-daemon:0.8.4`, and `latest`; see
[release builds](../development/setup.md#release-builds). The image is built for `linux/amd64`
or `linux/arm64`. It holds `/bin/skyhook-daemon`, statically linked, and an empty `/state` that
its user alone can use, and nothing else. It sets `SKYHOOK_STATE_DIR` to `/state` and
`SKYHOOK_AUTO_UPDATE=false`: update by replacing the container with one from the new image.

Sessions' tools run inside the daemon's container: they work on its files and run its programs.
The image has no program but the daemon, so a session on a container of it works on the
directories mounted there and has no command to run. For sessions that are to build or test,
copy the daemon into an image that carries the toolchain:

```dockerfile
FROM docker.io/library/debian:trixie-slim
RUN apt-get update \
    && apt-get install --yes --no-install-recommends build-essential ca-certificates git \
    && rm -rf /var/lib/apt/lists/*
COPY --from=skyhook-daemon /bin/skyhook-daemon /usr/local/bin/skyhook-daemon
RUN install -d -m 700 /state
ENV SKYHOOK_STATE_DIR=/state
ENV SKYHOOK_AUTO_UPDATE=false
ENTRYPOINT ["/usr/local/bin/skyhook-daemon"]
```

A container of either image is started alike:

```sh
docker run --detach --init --name build-7 --hostname build-7 \
  --volume build-7-state:/state \
  --volume /srv/build-7:/work \
  --env SKYHOOK_SERVER=https://skyhook.example \
  --env SKYHOOK_ENROLMENT_TOKEN=... \
  skyhook-daemon
```

`--init` starts the runtime's init as the container's first process, with the daemon under it: a
container's first process must reap the processes left to it, such as a command's background
child once its shell exits, and the daemon does not.

The volume at `/state` keeps [the machine's key](#the-machines-key), so a container that
replaces this one is the same machine to the server. Without the volume, every new container is
a machine the server does not know. A new volume takes the image's `/state` as it is first
mounted, private to the container's user; one made elsewhere must be as private. Sessions run
as the container's user, so they can read `/state/daemon.key`, as [the machine's
key](#the-machines-key) says of every machine. The container's host name is the name the server lists the
machine by unless `SKYHOOK_NAME` gives another. Once the server has enrolled the machine, start
its containers without `SKYHOOK_ENROLMENT_TOKEN`.

What the daemon [reports](#what-the-daemon-reports) is the container's log, and stopping the
container stops the daemon as SIGTERM does, within the container's stop timeout (`docker run
--stop-timeout`), as [under systemd](#running-it-under-systemd).

## Running it on Windows

The daemon is an ordinary console program, not a Windows service. Run it as the user whose
access sessions should have:

```powershell
$env:SKYHOOK_SERVER = "https://skyhook.example"
$env:SKYHOOK_ENROLMENT_TOKEN = "..."   # only until the machine is enrolled
& "C:\Program Files\Skyhook\skyhook-daemon.exe"
```

To have it start with the user's logon, store its configuration in the user's environment and
register a scheduled task with no time limit:

```powershell
[Environment]::SetEnvironmentVariable("SKYHOOK_SERVER", "https://skyhook.example", "User")
$action = New-ScheduledTaskAction -Execute "C:\Program Files\Skyhook\skyhook-daemon.exe"
$trigger = New-ScheduledTaskTrigger -AtLogOn -User $env:USERNAME
$settings = New-ScheduledTaskSettingsSet -ExecutionTimeLimit ([TimeSpan]::Zero)
Register-ScheduledTask -TaskName "Skyhook daemon" -Action $action -Trigger $trigger -Settings $settings
```

However the daemon ends on Windows, Ctrl-C or the task being ended, the commands its sessions
started end with it.
