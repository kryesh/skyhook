# Machine daemon

`skyhook-daemon` makes a machine one that a Skyhook server can run sessions on. It is a small
program that connects out to the server and stays connected, so the machine needs no open port
and no SSH access, only a route to the server's URL. Only an `https` URL protects what crosses
that connection ([what crosses the link](server.md#what-crosses-the-link)).

The server opens a stream to the daemon for each [session on the
machine](server.md#sessions-on-machines), serving the workspace directory the session was
opened in, and the daemon serves each stream with a process of its own. That process runs the
session's tools there (commands, file reads and writes, searches, fetches, MCP servers, and
connections to further [targets](execution-targets.md)) as the user the daemon runs as, with
that user's access. The server also opens a stream for a session that uses the
machine as a [target](server.md#machines-as-targets), serving the target's workspace, the user's
home directory unless the machine sets another. When a session's stream ends, its process ends and the commands it started
are stopped; other sessions on the machine are not affected. The server ends a session's stream
when the session closes, and when the session's account may no longer use the machine: its
grant withdrawn, the machine revoked, or the account deleted. Nothing more starts on the
stream from that change on, the commands running there are stopped as an interrupt stops them,
and the stream ends once they have. On Linux each session's
process runs the program the daemon itself is running, so an upgraded `skyhook-daemon` file is
used once the daemon restarts, never by a running daemon's sessions. On Windows a session's
process is started from the file the daemon was started from. Windows refuses to replace or
delete that file while the daemon runs, but it can be renamed, and the sessions opened after
that run whatever file is then at its path.

A session's stream stands apart from the daemon's control connection, on which the server asks
for it. While the control connection is lost the machine is offline: a session whose stream is
open runs on over it, a session rooted on the machine that needs a new stream waits for the
daemon and goes on once it connects again, and a call on the machine as a target fails at once.
A session whose stream is lost, as when the daemon is killed or the network drops, has the
calls running on it fail, as they do when an SSH connection drops; its next call opens a new
stream.

Sessions keep files in the cache directory of the daemon's user, `~/.cache/skyhook`, or under
`$XDG_CACHE_HOME` when that is set (on Windows, `%LOCALAPPDATA%\skyhook`): in `spill`, output
of their tools too large for their journals
([spill files](../reference/job-output.md#spill-files)), and in `skills`, a copy of each of the
server's skills a session loaded ([where skills live](instructions-and-skills.md#host-owned-skills)).
Each session has a directory of its own in each, readable by the daemon's user alone: one that
others can enter is refused, failing what needed it. That user may clear them.

The daemon runs on Linux (x86_64 and aarch64) and Windows (x86_64).

## Configuration

The daemon takes no arguments but [`--help` and `--version`](../reference/cli.md#daemon). Its
environment configures it:

| Variable | Meaning |
| --- | --- |
| `SKYHOOK_SERVER` | Required. The server's URL, `http://` or `https://`, as the server knows itself: its [`SKYHOOK_PUBLIC_URL`](server.md#running-it). The daemon proves who it is for this URL, so a server reached under another name refuses it. |
| `SKYHOOK_ENROLMENT_TOKEN` | An enrolment token: the server's system token, or your account's. Needed only until the server has enrolled this machine; see [enrolment](#enrolment). |
| `SKYHOOK_NAME` | The name the machine asks to be listed by: 1 to 128 ASCII letters, digits, `_`, `.` and `-`, never `root`; the daemon refuses to start with another. Default: the machine's host name, cut to the characters a name may hold. If another enrolled machine of its owner has that name, the server [refuses](server.md#machine-names) to enrol it. |
| `SKYHOOK_STATE_DIR` | The directory the daemon keeps its key in. Default: `$XDG_STATE_HOME/skyhook`, which is `~/.local/state/skyhook` unless `XDG_STATE_HOME` is set; on Windows, `%LOCALAPPDATA%\skyhook`. |

A variable set to nothing counts as not set.

A session rooted on the machine also gets the `targets` of the daemon user's `config.yaml`, in
the same configuration directory the `skyhook` command reads: `$XDG_CONFIG_HOME/skyhook`, else
`~/.config/skyhook`, the first that has the file. The daemon reads the file once, as it starts,
before it connects to the server, and decodes its `targets` alone; the file's other settings
are neither applied nor checked. A missing file gives no targets. A file that cannot be read,
is not a mapping of settings, or defines targets that do not hold by themselves or [on their
routes between them](execution-targets.md#targets-of-the-machine-a-session-is-rooted-on)
stops the daemon with each refusal, the file, line and column first:

```text
skyhook-daemon: the configuration file its sessions would be given is refused:
  /home/build/.config/skyhook/config.yaml:3:11: `targets.db.host`: invalid target hostname `a b`
```

Every session is handed the targets as the daemon decoded them then: an edit to the file takes
effect once the daemon is restarted. A target may route through targets only the server
defines; whether such a route holds is judged per session. See [targets of the machine a
session is rooted on](execution-targets.md#targets-of-the-machine-a-session-is-rooted-on).

The daemon reaches the server through an HTTP proxy when its environment names one for the
server's URL: `HTTPS_PROXY`, `HTTP_PROXY`, `ALL_PROXY` and `NO_PROXY` are read as curl reads
them. The proxy must be an HTTP proxy (`http://`, with `user:password@` if it asks for them);
the daemon asks it for a tunnel to the server. An `https` server's certificate is checked
against the Mozilla root list and the machine's own certificate store.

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
sessions other accounts open there, until the machine is revoked. Grant a machine only to
accounts you would give a shell as the daemon's user. Withdrawing a grant does not
take the copy away. After withdrawing a grant from someone you no longer trust, re-key the
machine: revoke it on the server, stop the daemon, remove `daemon.key`, start the daemon again
with a current enrolment token so it enrols as a new machine, and give the new machine the old
one's name if it did not take it, so the targets that name it follow it, and grant it to the
accounts that are to use it. The server's guide
[lists the steps](server.md#machines), and the
[trust model](../development/trust-model.md#known-limits) what else a machine's sessions share.

## Enrolment

A server admits a machine whose key it knows, and enrols one it does not know when its daemon
presents an enrolment token. The token decides whose the machine is:

- The server's **system token** enrols a system machine, which an admin grants to the accounts
  that are to use it. An admin asks for it with `POST /api/v1/machines/enrolment-token`.
- Your **account's token**, the one that also registers your command lines, enrols a machine
  of your own, which you alone use and nobody is granted. Ask for it with
  `POST /api/v1/account/enrolment-token`.

To add a machine to a [server](server.md#machines):

1. Ask the server for the token, as an admin for the system's or as yourself for your
   account's. It is shown once.

   ```sh
   curl -X POST https://skyhook.example/api/v1/account/enrolment-token \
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
token before it enrols nothing more; a change of an account's password ends that account's
token too. The daemon presents the token only until the server first admits it, and does not
pass it on to the commands sessions run.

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
file cannot be used, or the server refuses it. Its last line says which:

- **Not enrolled.** The server does not know the machine's key, and the daemon presented no
  enrolment token or one the server does not accept. Set `SKYHOOK_ENROLMENT_TOKEN` to a
  current token, the system's or your account's, and start the daemon again.
- **Name taken.** Another enrolled machine of the same owner on the server has the name the
  daemon asked for, so it was not enrolled. Set `SKYHOOK_NAME` to a name none of them has, or
  have that machine revoked or renamed, and start the daemon again.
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
- **Out of date.** The daemon and the server are of different versions, and the line names
  both, as the server's list of machines does. A server refuses a daemon of another version
  than its own, so nothing runs on the machine, and it is no target of a session, until the
  `skyhook-daemon` of the server's version is installed, which the server hands out. The
  machine keeps its key and its enrolment.
- **Signature not verified.** `SKYHOOK_SERVER` is not the URL the server knows itself by.

On SIGTERM or SIGINT, or Ctrl-C on Windows, the daemon tells the server it is
stopping; a second one ends it at once, as killing it would. The
server starts nothing more on the machine, stops the sessions rooted there as their quit would,
their viewers told "This session stopped: its machine's daemon stopped; continue it once the
machine is back", and stops what other sessions run there through their targets; each session's
stream ends once what ran on it has, and the server then closes the daemon's connection. The
daemon exits with status 0 once that is done and every session's process is gone. Asked to
stop while it is not connected, it connects again at once to tell the server, as long as a
session's stream is still served, and exits as soon as none is. The sessions it stopped wait, interrupted, until someone
continues them once the daemon is back. A session's process does not depend on that: if the
daemon is killed instead, each process stops the commands it started and exits.

## Running it under systemd

Sessions' tools run as the unit's `User`. Exit status 1 means the daemon needs someone to act,
so the unit does not restart it then.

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
ExecStart=/usr/local/bin/skyhook-daemon
KillMode=mixed
Restart=on-failure
RestartPreventExitStatus=1

[Install]
WantedBy=multi-user.target
```

`KillMode=mixed` sends the stop signal to the daemon alone, which then ends its sessions in
order. A service manager or container runtime kills a daemon still stopping when its stop
timeout ends, here the unit's `TimeoutStopSec`, which it inherits from the manager unless it
sets one. That ends the daemon, its sessions and their commands at once, and the server finds
the machine offline rather than stopped in order. The timeout is the deployment's to raise
where sessions take longer to stop.

## Running it in a container

`just image` builds the daemon as a container image, `skyhook-daemon`, tagged with its version,
such as `skyhook-daemon:0.8.0`, and `latest`; see
[release builds](../development/setup.md#release-builds). The image is built for `linux/amd64`
or `linux/arm64`. It holds `/bin/skyhook-daemon`, statically linked, and an empty `/state` that
its user alone can use, and nothing else, and sets `SKYHOOK_STATE_DIR` to `/state`.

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

However the daemon ends on Windows, Ctrl-C or the task being ended, every session's process and
the commands it started end with it.
