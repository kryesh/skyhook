# Server

`skyhook-server` is the central Skyhook server: one process that listens on one plain-HTTP port
and keeps everything it stores under one data directory. Run it behind a reverse proxy that
terminates TLS. It keeps accounts and signs their holders in, by password or through an
[OIDC provider](#signing-in-with-oidc), keeps their [configuration](#configuration), enrols the
[machines and clients](#machines-and-clients) that connect out to it, hosts their
[sessions](#sessions), and is managed through a JSON API.

## Running it

```sh
SKYHOOK_DATA_DIR=/var/lib/skyhook \
SKYHOOK_PUBLIC_URL=https://skyhook.example \
SKYHOOK_ADMIN_NAME=root \
SKYHOOK_ADMIN_PASSWORD='$argon2id$v=19$m=65536,t=3,p=1$<salt>$<hash>' \
skyhook-server
```

From a checkout, `cargo run -p skyhook-server` builds and runs it.

The server is configured by environment variables alone:

| Variable | Default | Meaning |
| --- | --- | --- |
| `SKYHOOK_DATA_DIR` | required | The [data directory](#the-data-directory). |
| `SKYHOOK_PUBLIC_URL` | required | The URL its users reach the server at, through the proxy: `http` or `https` and a host, with a port and a path if the deployment has them. The server cannot learn it from the requests the proxy hands it, and takes from it whether browsers reach it over TLS and which origin its own pages have. It is also the URL machines and clients connect to, which [each must name exactly](#what-crosses-the-link). |
| `SKYHOOK_HTTP_IP` | `127.0.0.1` | The address to listen at. The default is reachable from the server's own machine only; set `0.0.0.0` or `::` where the proxy is on another. |
| `SKYHOOK_HTTP_PORT` | `8080` | The port to listen at. |
| `SKYHOOK_ADMIN_NAME`, `SKYHOOK_ADMIN_PASSWORD` | unset | The [first admin](#the-first-admin)'s name and the Argon2id hash of its password, read together at a new data directory's first start alone. |
| `SKYHOOK_DAEMONS_DIR` | unset | The directory of the [daemon binaries](#downloading-the-daemon) the server hands out. |
| `SKYHOOK_SHIMS_DIR` | unset | The directory of the [shims](#shims) the SSH and WinRM targets of [sessions on machines](#sessions-on-machines) are started with, each named `<os>-<arch>`, such as `linux-x86_64`. |
| `SKYHOOK_SEED_CONFIG` | unset | A `config.yaml` the system configuration is [first set from](#the-seed). |
| `SKYHOOK_OIDC_ISSUER` | unset | The issuer of the [OIDC provider](#signing-in-with-oidc) browsers sign in with, exactly as its ID tokens name it: an `https` URL, or an `http` one to a loopback address, with no query or fragment. |
| `SKYHOOK_OIDC_CLIENT_ID`, `SKYHOOK_OIDC_CLIENT_SECRET` | unset | The client the server is registered as at that provider. Set these and the issuer together, or none of them. |
| `SKYHOOK_OIDC_ROLE_SCOPE` | unset | A scope to ask the provider for as well, for the [role claim](#admins-by-role). Only with the issuer, client id and client secret. |
| `SKYHOOK_OIDC_ROLE_CLAIM` | `groups` | The ID token claim that carries [roles](#admins-by-role). Only with the issuer, client id and client secret. |
| `SKYHOOK_OIDC_ADMIN_ROLE` | unset | The role in that claim that signs in an [admin](#admins-by-role). Only with the issuer, client id and client secret. |

A variable set to nothing counts as unset. The server does not start on a value it cannot use,
and says which variable it is.

The server serves its paths from the root: a proxy that publishes it under a path removes that
path from the requests it passes on. Machines, clients and front ends connect by WebSocket, so
the proxy must pass WebSocket upgrades through for the paths under `/link/`, which include a
command line's display connection, and for `/display`.

`--json` writes the log as JSON lines instead of text; `--hash-password` prints the hash the
[first admin](#the-first-admin) is given; `--help` and `--version` print and exit.

The log goes to standard output, a line for each event: the address listened at, every request
with its method, path, status, duration in milliseconds and the account it acted as, every
sign-in and every refused sign-in, with the reason, every account an OIDC sign-in creates or
gives another role, every new enrolment token, every machine and client that is enrolled,
with whose it is, every machine renamed, every peer that connects, disconnects, is revoked or
is deleted, and every one that is refused, with the reason, every file of the
[shims directory](#shims) skipped, every change to a configuration layer and every
one refused, with the paths refused, and the seed's import. A configuration change is logged
by its account, layer, document and entry, never by what it wrote, which may hold a credential.
No password, token, cookie, enrolment token, client secret or code from the OIDC provider is
ever logged, nor the name of a refused sign-in that matched no account, which may be a password
typed in the wrong field.

`GET /healthz` answers `200` once the server is serving. On `SIGTERM` or `SIGINT` the server
accepts nothing new, tells every session's viewers that the server is stopping, and stops
each session as a terminal that quits stops its own, while the machine or terminal it runs on
still answers: a turn under way and the work it started in the background end as a quit ends
them, and once the session is opened again it waits for a continue. A session's connection to
a machine or terminal ends once the machine or terminal has said that what ran on it has
ended. Then the server tells every display connection that it is stopping, closes every
connection, ending the requests still in hand rather than
waiting for them, waits for everything it started to end, and exits, letting go of its data
directory last. Nothing in this is timed: a machine or terminal that stays connected but never
says its work has ended holds the stop until its connection is lost, and the server logs what
it is waiting for. A second stop signal ends the server at once.

## The image

`just image` builds the server as a container image, `skyhook-server`, tagged with its version,
such as `skyhook-server:0.8.0`, and `latest`, for the platform of the machine that builds it;
see [release builds](../development/setup.md#release-builds). The image holds the server,
which is one statically linked program, the [daemons](#downloading-the-daemon) and
[shims](#shims) of its own version, and an empty `/data`. It has no shell and no other program.

The image sets what its containers have in common, so a container is given the public URL, a
volume and, on a new volume, the hash of the first admin's password:

```sh
docker run --detach --name skyhook \
  --volume skyhook-data:/data \
  --publish 127.0.0.1:8080:8080 \
  --env SKYHOOK_PUBLIC_URL=https://skyhook.example \
  --env SKYHOOK_ADMIN_PASSWORD='$argon2id$v=19$m=65536,t=3,p=1$<salt>$<hash>' \
  skyhook-server
```

Stopping the container stops the server as `SIGTERM` does. A runtime kills a server still
stopping when the container's stop timeout ends (`docker run --stop-timeout`), which ends it at
once, as a second stop signal does, before every session has stopped in order; the timeout is the
deployment's to raise where its machines and terminals take longer to say their work has ended.

| Variable | In the image |
| --- | --- |
| `SKYHOOK_DATA_DIR` | `/data`. Everything the server keeps is there, so mount a volume at it: without one, all of it goes with the container. |
| `SKYHOOK_DAEMONS_DIR` | `/daemons`, which holds the daemon for every platform. |
| `SKYHOOK_SHIMS_DIR` | `/shims`, which holds the shim for every platform. |
| `SKYHOOK_HTTP_IP` | `0.0.0.0`, every address of the container: nothing outside a container reaches its loopback. |
| `SKYHOOK_HTTP_PORT` | `8080`, the port the image exposes. |
| `SKYHOOK_ADMIN_NAME` | `admin`, the name of the [first admin](#the-first-admin). The image sets no password: a container on a new volume is given `SKYHOOK_ADMIN_PASSWORD`, the [OIDC](#signing-in-with-oidc) variables, or both. |

The server runs as the container's root user, with `--json`, so the container's log is JSON
lines; started with `--entrypoint /bin/skyhook-server`, which drops the image's `--json`, it
writes text lines.

A file the server is to read is mounted into its container, the [seed](#the-seed) among them,
at the path `SKYHOOK_SEED_CONFIG` names. The image holds no certificate store, so the server
checks an [OIDC provider](#signing-in-with-oidc)'s certificate against the Mozilla root list it
carries. For a provider whose certificate another authority signed, mount that authority's
certificate and name the file in `SSL_CERT_FILE`.

A container serves plain HTTP as any `skyhook-server` does. Publish its port where the proxy
reaches it and nothing else does, as the example does for a proxy on the container's host, or
put the two on a network of their own and publish nothing.

## The data directory

The server creates the directory if it is missing, for its own user only, and keeps in it the
following; `lock` and `system.db` are made as it first starts, the rest as each is first needed:

| File | Holds |
| --- | --- |
| `system.db` | Accounts, the hashes of their passwords and of their sign-in tokens, the OIDC identity each was made for; the machines and clients enrolled, with their public keys; which accounts each machine is granted to; the hashes of the enrolment tokens; the system layer and each account's layer: its [configuration](#configuration), [instruction text](#skills-and-instruction-text) and provider logins; which account each [session](#sessions) is of, its product and its place, and for a session on a machine, the machine and the workspace there, or that the machine was deleted. |
| `lock` | Nothing: a running server holds a lock on it. |
| `skills/` | The system layer's [skills](#skills-and-instruction-text), a directory each. |
| `staging/` | Files the API is receiving for a skill, each until it lands in its skill; emptied when the server starts. |
| `users/<id>/` | One account's files, in a directory named by the account's number, which no other account is ever given: its layer's skills in `skills/`, its [sessions](#where-sessions-are-kept) in `sessions/`, and output of their tools too large for their journals in `spill/`. It is removed once the account's deletion is done; a server that stopped between the two removes it as it next starts. |

One server at a time uses a data directory. A second server started on a directory another
holds does not start, and names the directory. The lock ends with the process that holds it,
however it ends, so there is never a stale lock to clear.

While the server runs, SQLite keeps a `-wal` and a `-shm` file beside each database,
`system.db` and each session's, and what was last written may be in those alone. A copy of
the directory made while the server runs is no backup to rely on: the databases and their
`-wal` files change while they are copied, so the copy can hold parts of different moments
that do not fit together. Stop the server and copy the directory, or copy it from an atomic
snapshot of the filesystem it is on, which holds every file as it was at one moment, as a
crash then would have left them; leave out the `-shm` files, which SQLite makes again.
Keep the directory from other users: a password hash can be guessed against offline, and a
configuration can hold credentials.

A store is written in the format of the build that created it. A server finding one in another
format does not start, and names the file and both formats: stores are never converted. Run
the build that wrote it, or start from an empty directory.

## Accounts

An account has a name, a role, and a kind, which it keeps for good and which says how it is
signed in to: a **local** account with its password, once it has one, and an **OIDC** account
through the OIDC identity it was made for, never with a password.

- A **name** is 1 to 254 lowercase ASCII letters, digits, `.`, `_`, `-`, `+` and `@`, the first
  a letter or a digit, so an email address is a name: `root`, `alice@corp.example` and
  `first.last+tag@sub.example.org` all are. It never changes.
- A **role** is `admin` or `user`. An admin manages every account; a user manages its own
  password and sign-ins. A request from a sign-in that has ended, or one only an admin makes
  from an account that is no longer an admin, changes nothing, even if it was already on its
  way when that happened.
- A **password** is any text but none. The server keeps only its Argon2id hash. Checking one
  takes about a tenth of a second of one processor and 64 MiB of memory, and the server
  checks one at a time.

### The first admin

When `SKYHOOK_ADMIN_NAME` and `SKYHOOK_ADMIN_PASSWORD` are both set, the server creates that
account as an admin at its first start on a new data directory, in the one write that imports
the [seed](#the-seed); one set alone is not read. A later start reads neither: an admin's
password is changed through [the account API](#the-account-api).

`SKYHOOK_ADMIN_PASSWORD` is the Argon2id hash of the admin's password, never the password,
which the admin signs in with as any account does. `skyhook-server --hash-password` prints the
hash of the password on its standard input, all of it but one final line ending; with the image:

```sh
podman run --rm -i skyhook-server --hash-password < password.txt
```

Quote the hash in a shell, as the examples here do, and double every `$` in it in a compose
file, which otherwise reads `$argon2id` as a variable. A value that is not such a hash, the
password itself above all, does not start the server:

```text
SKYHOOK_ADMIN_PASSWORD must be an Argon2id hash, as `skyhook-server --hash-password` prints one
```

A new data directory given no first admin and no [OIDC provider](#signing-in-with-oidc), which
nobody could sign in to, does not start either:

```text
/var/lib/skyhook is new and nobody could sign in to it: set SKYHOOK_ADMIN_NAME and SKYHOOK_ADMIN_PASSWORD, or the SKYHOOK_OIDC_* variables
```

Nothing of the directory is used up then, and its next start is still its first. A server none
of whose admins can sign in is entered again by an OIDC account given [the admin
role](#admins-by-role), where a provider and an admin role are configured, and otherwise only
by starting on a new data directory.

### Signing in

```sh
curl -X POST https://skyhook.example/api/v1/sign-in \
  -H 'Content-Type: application/json' \
  -d '{"name": "root", "password": "correct horse battery staple"}'
```

```json
{
  "token": "9bed738da6571e40dfa2dc1cf5461dc3e741ed8542a034b3771ffd63ac39a373",
  "account": {"name": "root", "role": "admin", "created": "2026-11-13T08:03:41.313Z", "nickname": null, "kind": "local", "password": true}
}
```

The token is the sign-in. Send it with every request as `Authorization: Bearer`:

```sh
curl https://skyhook.example/api/v1/account -H "Authorization: Bearer $TOKEN"
```

The server keeps only a hash of the token, so it is shown this once. A wrong password, a name
with no account and an account with no password get the same answer, after the same work.

A sign-in lasts until it has gone unused for 30 days, or is ended: by `sign-out`, by its
account's holder from the list of sign-ins, by a change of the account's password, or by the
account's deletion. Every request made with it uses it, and so does a display connection it
opened, for as long as the connection stays open. The time of a sign-in's last use is kept to
within the hour, and to within the day while a display connection holds it.

A change of an account's password, by its holder or by an admin, ends every sign-in to the
account but the one that made the change, and the account's
[enrolment token](#enrolment-tokens). The clients and machines already enrolled stay enrolled:
whoever held the password could have asked for the account's token and enrolled one with it.
After changing a password that may have been stolen, list your clients (`GET /clients`) and
machines (`GET /machines`) and revoke any you did not register ([clients](#clients),
[machines](#machines)).

The answer to `sign-in` also sets the token as a cookie, for browsers: `skyhook_sign_in`,
`HttpOnly` and `SameSite=Strict`; when the public URL is `https` it is `Secure` as well and
named `__Host-skyhook_sign_in`. A request that presents the cookie, not a bearer token, and
changes anything (any method but `GET`, `HEAD`, `OPTIONS` and `TRACE`) must carry an `Origin` header equal to the
public URL's origin, as a browser sends from the server's own pages; otherwise it is refused
as `cross_origin`. A request with an `Authorization: Bearer` header is judged by that header
alone, whatever cookie comes with it.

### Signing in with OIDC

With `SKYHOOK_OIDC_ISSUER`, `SKYHOOK_OIDC_CLIENT_ID` and `SKYHOOK_OIDC_CLIENT_SECRET` set,
browsers can sign in through that OpenID Connect provider. Register the server there as a
confidential client using the authorization-code flow, with this redirect URI, the public URL
followed by the callback's path:

```text
https://skyhook.example/sign-in/oidc/callback
```

A browser signs in by opening `/sign-in/oidc`. The server sends it to the provider, asking for
the scopes `openid email profile`, and the one `SKYHOOK_OIDC_ROLE_SCOPE` names when it is set,
and the provider sends it back to the redirect URI. If the provider vouches for someone, the
server sets the same sign-in cookie a password sign-in sets and sends the browser to the root of
the public URL. If not, it answers with a [refusal](#refusals). A sign-in must be finished
within ten minutes, in the browser that began it, and its answer counts once.

The server asks the provider for its discovery document at the first sign-in, and keeps what
it says until it restarts; the provider's keys it fetches again when those it has do not
verify an ID token. The provider must name itself in that document exactly as
`SKYHOOK_OIDC_ISSUER` does, reach its endpoints over `https` (or `http` on a loopback address,
when the issuer is there too), take the client secret by HTTP Basic or in the request's form,
and sign ID tokens with RSA, ECDSA or EdDSA: RS256, RS384, RS512, PS256, PS384, PS512, ES256,
ES384 or EdDSA. Register the server's client for `client_secret_basic`, the default: the
secret is posted in the request's form only where the provider takes nothing else.

OIDC needs no local account: a server with only the OIDC variables set starts with no accounts
at all, and [the admin role](#admins-by-role), where it is set, decides who is an admin. Local
accounts and the first admin work beside it.

An OIDC account is found by its identity at the provider, the issuer and the subject the
provider knows its holder by, never by its name. The first sign-in of an identity creates an
account for it, which no password signs in to:

- Its **name** is the provider's `email` claim, provided the provider has verified the address
  (`email_verified` is `true` or `"true"`), or if there is none or it makes no account name, its
  `preferred_username`. A user can usually edit their `preferred_username` but not choose
  their verified address, so nobody can take another's name by it. Only ASCII letters are
  lowercased: a claim with any other character outside the name rule makes no name. With
  neither, the sign-in is refused as `oidc_unnamed`. The name is taken once and kept: later
  sign-ins do not rename the account.
- Its **nickname** is the `nickname` claim, or else the `name` claim, as display text: its
  first 64 printable characters, without the spaces around them. Control, format (such as
  bidirectional overrides and zero-width spaces), line and paragraph separator, private-use
  and unassigned characters are left out. It is updated at each sign-in.

A naming or display claim of the wrong type, such as a `nickname` that is a list, counts as
absent and refuses nothing; an `email_verified` of anything but `true` or exactly `"true"`
leaves the email unverified.

If another account already has that name, a local account or one made for another identity,
the sign-in is refused as `name_taken` and nothing is created or changed: an account is never
joined to an identity by its name. To let the identity in, an admin deletes the other account,
and the next sign-in creates the identity's own.

An OIDC account is signed in to through OIDC alone. Neither an admin nor its holder can give it
a password: either request is refused as `oidc_account`.

#### Admins by role

With `SKYHOOK_OIDC_ADMIN_ROLE` set, such as to `skyhook-admins`, an ID token whose role claim,
`groups` unless `SKYHOOK_OIDC_ROLE_CLAIM` names another, is that string, or a list of strings
that holds it, signs in an admin, and any other signs in a user. The role claim must be in the
ID token: where the provider sends it only when a scope is asked for, that scope is named in
`SKYHOOK_OIDC_ROLE_SCOPE`. The role follows the claim at every sign-in: an account the claim no
longer gives the admin role becomes a user at its next sign-in, unless it is the last admin,
which stays one and is logged. A role an admin gives an OIDC account therefore lasts only until
its next sign-in. Without an admin role, OIDC sign-ins create users and never change a role.

### The account API

Every path is under `/api/v1`. Bodies are JSON, sent with `Content-Type: application/json`,
of at most 64 KiB, and a field a request does not take is refused.

| Request | Who | Body | Answer |
| --- | --- | --- | --- |
| `POST /sign-in` | anyone | `{"name", "password"}` | `200`, the token and the account |
| `POST /sign-out` | signed in | | `204`; the sign-in has ended |
| `GET /account` | signed in | | `200`, the caller's account |
| `PUT /account/password` | signed in | `{"current", "password"}` | `204` |
| `GET /sign-ins` | signed in | | `200`, the sign-ins to the caller's account |
| `DELETE /sign-ins/{id}` | signed in | | `204`; that sign-in to the caller's account has ended |
| `GET /accounts` | admin | | `200`, every account, by name |
| `POST /accounts` | admin | `{"name", "role"}`, and `"password"` if it is to have one | `201`, the account, a local one |
| `DELETE /accounts/{name}` | admin | | `204`; the account is gone, with its password, its sign-ins, its enrolment token, its clients, its own machines, its grants and its configuration layer |
| `PUT /accounts/{name}/role` | admin | `{"role"}` | `200`, the account |
| `PUT /accounts/{name}/password` | admin | `{"password"}` | `204`; a local account |

An account is `{"name", "role", "created", "nickname", "kind"}`, where `nickname` is `null`
unless an OIDC provider gave one and `kind` is `"local"` or `"oidc"`; a local account also has
`"password"`, `true` or `false` as it has one or not. A sign-in is
`{"id", "created", "used", "current"}`, where `current` marks the one that asked. Times are
RFC 3339 in UTC.

An admin cannot delete its own account, and the last admin can be neither deleted nor made a
user. A local account created without a password cannot sign in until an admin sets one.

## Machines and clients

Two kinds of peer connect out to the server and stay connected, so neither needs an open port:

- A **machine** is a computer that runs the [daemon](daemon.md). A **system machine** belongs
  to the system: an admin grants accounts the use of it, and a grant covers the whole machine.
  An account's **own machine** belongs to that account, which alone uses it; nobody is granted
  it.
- A **client** is a program enrolled for one account. It belongs to that account and acts as
  it.

A peer does not sign in. It has a key pair of its own, and the server knows it by the public
key. A key the server does not know is enrolled when its peer presents an
[enrolment token](#enrolment-tokens) that enrols it; from then on the key alone admits it. A
key is one peer of one kind and one owner until the peer is deleted: a machine's key is refused
as a client's and a client's as a machine's, a machine that presents another owner's token
stays the machine it is, and a revoked key is refused whatever token comes with it.

A revoked peer can be deleted, by whoever may revoke it; an enrolled one is refused as
`enrolled`, so revoke it first. Its key is forgotten: presented again with a current
enrolment token, it enrols a new peer, with a new `id`. The sessions rooted on a deleted
machine, or in the directory of a deleted client's terminal, stay in their accounts' lists. A
signed-in front end of the account opens one to read its conversation, jobs and pages, but it
cannot run again: a prompt, a queued prompt or a continue is refused, saying that the machine or
command line it is rooted on was deleted, and nothing is recorded. A terminal opens none.

A peer is `{"id", "name", "key", "platform", "status", "enrolled", "online", "out_of_date"}`:

| Field | Meaning |
| --- | --- |
| `id` | The number the API names the peer by. No two peers are ever given the same. |
| `name` | The name the peer asked for as it enrolled, such as its host name: 1 to 128 ASCII letters, digits, `_`, `.` and `-`, and never `root`, as a target's name. Two clients may share a name; two enrolled machines of one owner never do (see [machine names](#machine-names)). |
| `key` | Its public key, as the daemon prints it when it starts. |
| `platform` | `{"os", "arch"}`, as the peer reported them: `linux` or `windows`, `x86_64` or `aarch64`. |
| `status` | `enrolled` or `revoked`. |
| `enrolled` | When it was enrolled. |
| `online` | Whether it is connected now. |
| `out_of_date` | `null`, or `{"speaks", "server"}` while the peer is not connected because the server last refused it for its version: the versions it stated and the server's own, each `{"link", "protocol"}`. The server admits only a peer of its own version, so install that version on the peer. |

A machine has three fields more: `owner`, `"system"` or `{"account": "<name>"}` for an account's
own machine; `workspace`, the directory its calls as a [target](#machines-as-targets) run in, a
path or `null` for its daemon user's home directory; and `target`, `"visible"` or `"hidden"`,
whether it is a target at all. A client has an `account` field, the name of the account it acts
as.

### What crosses the link

A daemon and a tethered command line connect to the server's public URL, the one
`SKYHOOK_PUBLIC_URL` sets, and must name it exactly: each proves itself to the URL it was
given, so one given another spelling of the same server, such as `http://localhost:8080` for
`http://127.0.0.1:8080`, is refused as a signature the server could not verify. The public URL
must therefore be one that every machine and command line resolves to the server, a container
on the server's own host among them, whose loopback is not the host's: a name in DNS, or a
proxy's. Their key pair proves who they are; it encrypts nothing. Only an
`https` URL protects what they send: the connection is then TLS, with the server's certificate
checked. Over an `http` URL all of it crosses the network in the clear, and the server warns
of that as it starts, unless the URL is to its own machine.

Never sent over the link:

- a peer's private key;
- SSH private keys: a target's `key` is a path on the machine that starts its connections, and
  an SSH agent stays on its own machine;
- provider logins, and the credentials of the system layer's providers, which stay on the
  server;
- the value of a credential written as `env`, `file` or `command`: only the variable, file or
  command crosses, and the machine that starts the connection reads the value there.

Sent as the values themselves:

- a password or key passphrase written as its value, to the machine that starts the
  connection, each time it connects: from the server's layers to a session's machine, or to the
  machine a target names as its origin (an account's layer takes credentials only as values);
- a value written in a machine's own configuration file, which the machine hands to its
  session on the server and is sent back each time it connects;
- a credential given to `target_add`, which the session's journal also keeps;
- an account's own credentials written as values, to that account's own command line when it
  reads its configuration, as `dump config` does;
- an MCP server's header written as its value, to the session's machine;
- the enrolment token, once, to the server, which keeps only its hash; it enrols peers until it
  is replaced.

Besides credentials, everything a session reads, writes and runs on a machine crosses, and so
does everything a tethered command line shows of its sessions. So write a credential as `env`,
`file` or `command` where its value should not leave its machine, and give the server an
`https` URL. The [trust model](../development/trust-model.md#credentials) says where each
credential is read and what enforces it.

### Enrolment tokens

There is one enrolment token for the system, and one for each account. None exists until it is
first asked for:

```sh
curl -X POST https://skyhook.example/api/v1/machines/enrolment-token \
  -H "Authorization: Bearer $TOKEN"
```

```json
{"token": "0d6d1f8a3c0f4f0e9a5b7c2d4e6f8091a2b3c4d5e6f708192a3b4c5d6e7f8091"}
```

Each such request makes a new token, shows it this once, and keeps only its hash. The token
before it enrols nothing from then on; the peers it enrolled stay enrolled. An admin asks for
the system's token and for any account's, and an account for its own. A change of an account's
password ends its token too, so ask for a new one after it.

- The **system's token** enrols system machines, presented by a daemon. It enrols no client.
  Whoever holds it can add a system machine, which no account can use until an admin grants
  it.
- An **account's token** enrols peers of that account: presented by a command line it enrols
  a client that acts as the account, and presented by a daemon a machine of the account's own.
  Keep it as you keep the account's password.

### Machines

To add a system machine, an admin asks for the system's token and starts the daemon on the
machine with it, as the [daemon's guide](daemon.md#enrolment) describes. To add a machine of
your own, ask for your account's token and start the daemon with that instead. The machine then
shows in `GET /machines`. Check that its `key` is the one its daemon printed. A system machine
is used by the accounts an admin grants it to:

```sh
curl -X PUT https://skyhook.example/api/v1/machines/1/grants/alice \
  -H "Authorization: Bearer $TOKEN"
```

Only system machines are granted; an account's own machine is refused as `no_machine`.

Who may do what with a machine:

| | System machine | Your own machine | Another account's machine |
| --- | --- | --- | --- |
| A user | is listed it and uses it once granted it | lists, uses, renames, revokes and deletes it | is told nothing of it |
| An admin | lists, renames, revokes, deletes and grants it, and uses it once granted it | lists, uses, renames, revokes and deletes it | lists it, with its owner, renames, revokes and deletes it |

An admin is listed every machine, the system's first, then each account's by its owner. A
user is listed the system machines granted to it and its own. Being an admin lets an account
use no machine it would not use otherwise: it uses the system machines granted to it and its
own.

Revoking a machine refuses its key from then on and starts nothing more on it. Its sessions
stop, as a terminal's quit stops its own, their viewers told "This session stopped: its
machine was revoked", and what other sessions run on it through their targets is cancelled;
once all of that has ended while the machine still answers, its connection is dropped and its
daemon stops, saying so. The request answers once the revocation is recorded, without
waiting for that. The machine stays listed as `revoked` until it is deleted,
`DELETE /machines/{id}`. To use the computer again, enrol it as a new machine: under a new key,
or under its old one once the revoked machine is deleted. Deleting an account removes its own
machines, stops its sessions the same way, and then drops their connections; their daemons
stop, told the server does not know them.

A grant hands over the machine's identity too. A session on the machine runs as the daemon's
user, who can read [the daemon's key](daemon.md#the-machines-key), so anyone granted the
machine can keep a copy of the key. With it, after their grant is withdrawn, they can connect
as the machine, and be sent the sessions other accounts open there and their calls on it as a
target, until the machine is revoked. When you withdraw a grant from someone you
no longer trust, re-key the machine:

1. Revoke the machine, `POST /machines/{id}/revoke`.
2. On the machine, stop the daemon, remove `daemon.key` from its state directory, and start it
   again with a current enrolment token: the system's for a system machine. It enrols as a new
   machine under a new key.
3. If the new machine was not enrolled under the old one's name, give it that name, as
   [machine names](#machine-names) shows, so the targets that name it follow it at each
   session's next opening. A revoked
   machine's name is free, so a daemon that asks for the old name is enrolled under it.
4. Grant the new machine to the accounts that are to use it.

Sessions opened on the old machine stay bound to it; open new ones on the new machine.

One daemon runs for each machine. If a second connects with the same key while the first still
answers the server, the second is [refused](daemon.md#what-the-daemon-reports) and the first
keeps the machine; a connection that has stopped answering is replaced.

#### Machine names

Each owner's machines have names of their own: no two enrolled system machines share a name,
nor do two enrolled machines of one account, while a system machine and an account's may. A
machine is enrolled under the name its daemon asks for, `SKYHOOK_NAME` or its host name; a host
name is cut to the letters, digits, `_`, `.` and `-` it holds, the first 128 of them. A
daemon that asks for a name another enrolled machine of its owner has is refused: it is not
enrolled, and it stops, saying the name is taken and to set `SKYHOOK_NAME` to another.

From then on its name is changed with `PATCH /machines/{id}`, by its owner for an account's
own machine, and by an admin for any machine. A name another enrolled machine of the same owner
has is refused as `name_taken`. The same change sets its `workspace`, which is never empty, and
`target`; each field it leaves out stays as it is:

```sh
curl -X PATCH https://skyhook.example/api/v1/machines/2 \
  -H "Authorization: Bearer $TOKEN" -H "Content-Type: application/json" \
  -d '{"workspace": "/srv/build", "target": "hidden"}'
```

A hidden machine is no target from that change on: a session's next call on it is refused, a
call already running there finishes, no session opened or resumed after the change lists it,
and a target routed through it is left out. A session already running still lists it. Sessions
are still rooted on it, and those rooted there go on: in such a session its name still means
the root, so a target whose `origin` is that machine is part of the session, though the
configuration API marks the entry with a [`fault`](#the-configuration-api).

A revoked machine's name is free. To replace a machine with a remade one, such as a new
computer or a daemon whose state directory was lost, revoke the old one and enrol the new one
under the old name. Or, to keep the old one working until the new one is ready, enrol the new
one under another name, then revoke the old one and give the new one the old name:

```sh
curl -X POST https://skyhook.example/api/v1/machines/1/revoke \
  -H "Authorization: Bearer $TOKEN"
curl -X PATCH https://skyhook.example/api/v1/machines/2 \
  -H "Authorization: Bearer $TOKEN" -H "Content-Type: application/json" \
  -d '{"name": "build-7"}'
```

The listing keeps the revoked machine, under the name it had, with `status` `revoked` and its
own `id` and `key`, until it is deleted.

### Clients

An account is listed its own clients, and an admin every account's. A client is a
[tethered command line](tethering.md): each terminal running with its key holds two
connections, a control connection on which the server opens streams to the terminal's
directory, and a display connection to the account's sessions, and a client may run several
terminals at once. A client is revoked by its account or by an admin, which stops the sessions
its terminals root as each terminal's quit would, their viewers told "This session stopped:
the command line running it was revoked", and once those have ended tells each terminal it was
revoked and drops every connection the client has. A turn it started in another open
session of its account, one it had joined, runs on, as any viewer's turn does once the viewer
leaves. A revoked client is deleted by its account or by an admin, `DELETE /clients/{id}`.
Deleting an account removes its clients and drops their connections.

### Downloading the daemon

```sh
curl -fLo skyhook-daemon https://skyhook.example/download/daemon/linux-x86_64 \
  -H "Authorization: Bearer $SKYHOOK_ENROLMENT_TOKEN"
chmod +x skyhook-daemon
```

`GET /download/daemon/<os>-<arch>` answers with the daemon for that platform to a caller that
presents either a sign-in, as the API takes one, by bearer token or by cookie, or a current
[enrolment token](#enrolment-tokens), the system's or an account's, as its bearer token, so a
machine being set up needs nothing but the token it enrols with. Any other caller, one with a
token since replaced among them, is refused as `signed_out`. The request
changes nothing, so a cookie's request for it is not held to the server's origin. The server
reads the daemon from the file of that name in `SKYHOOK_DAEMONS_DIR`, where each file is the
`skyhook-daemon` executable for one platform: `linux-x86_64`, `linux-aarch64` or
`windows-x86_64`. Put there the daemons of the server's own version, since a daemon of another
is refused. A platform the directory has no file for answers `404`, as every platform does
while the variable is unset, and a name that is none of the three is refused as
[`request`](#refusals). The
[image](#the-image) carries all three.

### The machine and client API

These paths are under `/api/v1` like the account API's, and take and answer JSON the same way.

| Request | Who | Body | Answer |
| --- | --- | --- | --- |
| `POST /machines/enrolment-token` | admin | | `200`, `{"token"}`: the system's new token |
| `POST /account/enrolment-token` | signed in | | `200`, `{"token"}`: the caller's account's new token |
| `POST /accounts/{name}/enrolment-token` | admin | | `200`, `{"token"}`: that account's new token |
| `GET /machines` | signed in | | `200`, the machines the caller may see |
| `PATCH /machines/{id}` | signed in | any of `{"name", "workspace", "target"}` | `204`; a machine of the caller's own, or for an admin any, has those settings |
| `POST /machines/{id}/revoke` | signed in | | `204`; a machine of the caller's own, or for an admin any |
| `DELETE /machines/{id}` | signed in | | `204`; a revoked machine of the caller's own, or for an admin any revoked machine, is gone |
| `GET /machines/{id}/grants` | admin | | `200`, the names of the accounts the system machine is granted to |
| `PUT /machines/{id}/grants/{account}` | admin | | `204`; the system machine is granted to the account |
| `DELETE /machines/{id}/grants/{account}` | admin | | `204`; the system machine is granted to the account no more |
| `GET /clients` | signed in | | `200`, the caller's clients, or for an admin everyone's |
| `POST /clients/{id}/revoke` | signed in | | `204`; a client of the caller's, or for an admin anyone's |
| `DELETE /clients/{id}` | signed in | | `204`; a revoked client of the caller's, or for an admin anyone's, is gone |

## Configuration

The server keeps Skyhook's configuration itself, in two layers: the **system** layer, which an
admin sets, and each account's own **user** layer over it. Where both set the same entry, the
account's wins for that account, exactly as a workspace's `config.yaml` is laid over the user's
on the command line. The server reads no configuration file but the [seed](#the-seed).

Each layer holds documents: `config`, the [configuration](../configuration/overview.md) every
product shares, and one for each product the server hosts, with that product's own settings
(the `skyhook-security` product's are what its `security.yaml` holds on the command line; the
`skyhook-chat` product's [settings](#chat-sessions) are the system layer's alone). A document
is kept as rows:

- An **entry**: one named entry of a section of them, such as the provider `local` of
  `providers`, or a mode, a target or an MCP server. An account's entry replaces the system's of
  the same name whole, in its place; the system's other entries stay.
- A **value**: any other top-level key, such as `default_model`, `default_approvals` or
  `max_child_depth`, which an account's value replaces.

A row is YAML text: the entry's or the value's own, without its key. The server keeps it as it
was written and answers it so, and says where in it anything is refused. A section, an entry's
name and a key are 1 to 200 printable characters with no space at either end, in a request's
path and in the [seed](#the-seed) alike.

### What each layer may hold

Every change is checked before it is kept: a change to the system layer must leave that layer
decoding on its own; a change to an account's layer must leave that layer, and the system layer
under it, decoding as that account's configuration. Either way `default_mode` and
`default_model` must still name a configured mode and model, as a launch requires, whether the
change sets them or takes away what they name. A change that does not is refused, with what is
refused and where, and changes nothing. A change is judged by the row it writes: deleting or
changing a target that another is routed through is not refused, in either layer, and the
target it leaves unusable is marked with a [`fault`](#the-configuration-api) and left out of
sessions.

A target's `origin` may name a target of the layers or a [machine](#machines-as-targets) the
writer may name as it is written: in the system layer a system machine, and in an account's
layer a machine the account may use; its `via` names an SSH target of the layers. A target
written naming anything else is refused, such as
``targets.lab-db.origin: no target or machine named `buld-1` `` or, for a `via` naming a
machine, ``targets.db.via: target `db`: `via` must name a target of type `ssh`; `build-1` is `daemon` ``. A machine renamed, revoked or
withdrawn later leaves the layer as it is: no launch and no change is refused for it, the target
is no part of the account's sessions, and reading the layer marks the entry with a `fault`.

A credential in an account's layer must be written as its value. One that names an environment
variable (`env`), a file (`file`) or a command (`command`) is refused there, as
``providers.mine.api_key.env: only a literal value is admitted here, not `env` ``, since one entry
serves all of the account's sessions: a credential is read where its connection starts, which
for a provider, and for anything of a session in the scratch place, is the server process,
holding the server's own environment and every account's data. (For a session on a machine or
in a terminal's directory, a target's or MCP server's credential would be read on the machine
that starts the connection.) The system layer may use any of them.

An admin reads and changes the system layer, and only its own user layer: no account reads
another's, and only an admin reads the system's rows. An account's sessions run with the
system's providers, models, modes and targets, so their names are not kept from it: a refusal
of its change can name a system entry, its section and name and where within it, and can list
the names of the system's entries that a setting could take. Nothing else of a system row's
text, and no credential, is in any refusal. An account's layer is kept in `system.db` and
deleted with the account.

A target's credential goes to the root of each session that uses it: a root that connects to
the target is handed the credential to connect with. A target in the system layer therefore
shares its credential with every account whose sessions use it, on the machines those sessions
are rooted on. A session's record of a configured target says that it has a password without
holding it. A target added during a session with a credential of its own is recorded as it was
given, in the session's own database. No viewer of a session receives a configured target's
definition or credential: what viewers are sent names a session's targets and nothing more. A
`target_add` call's arguments, a literal password among them, are shown as every call's are: in
its approval prompt, its job and the session's transcript. Where sharing a credential with
roots is not acceptable, give the target no credential of its own and authenticate it with an
SSH agent, forwarded with
[`forward_agent`](execution-targets.md#agents), or have accounts define their own targets in
their layers. The [trust model](../development/trust-model.md#configuration-layers) lists what
each layer may make a session do and what enforces it.

### MCP servers per session

Of the [MCP servers](../configuration/mcp.md) an account's configuration holds, each new
session gets those its front end names as it opens it; a front end offers the ones on for the
account, which the person may change. Two keys, valid in the server's layers alone, say which
are on:

```yaml
# An entry of `mcp`, in either layer: off for every account unless its choice says otherwise.
mcp:
  search:
    transport: streamable_http
    url: https://search.example/mcp
    default: false

# A value, set whole: this account's choice, by server name, of the system's servers, its own and a product's.
mcp_defaults:
  search: true
  files: false
```

A server is on for an account by its entry in the account's `mcp_defaults` if it has one, else
by its own `default`, else on. An entry still replaces the system's of its name whole, so an
account turns a system server on or off with `mcp_defaults`, never by redefining it, and a
server a product defines the same way. A name in `mcp_defaults` that no server has is left alone. A configuration file, on the command line, a
tethered terminal or a daemon, that sets either key is refused at load.

A session opened naming a server the account does not have, or, in the
[scratch place](#the-scratch-place), one whose process the server would start, is refused. A
server the session does not get is not started, and nothing of it reaches the model. Resumed,
a session gets again the servers it was opened with, of those still configured, and none the
account has configured or turned on since.

### The seed

With `SKYHOOK_SEED_CONFIG` naming a `config.yaml`, the server imports it into the system layer
at its first start on a new data directory; each product's settings come from the file beside
it named after the product, such as `skyhook-security.yaml`, if there is one. Each entry and
value of the files becomes a row, written out again as YAML, without the files' comments. The
files are checked as any change is, and each target's route among the seed's targets too: a
route the seed breaks is refused wherever it is, but for a name the seed does not define, which
may be a machine linked later and is [marked](#the-configuration-api) until one is. The seed is
imported at the data directory's first start, with the [first admin](#the-first-admin): a server
whose seed is refused does not start, saying where, and creates no admin either, so its next
start is still the first. From then on the files are never read again, however the system
layer is changed later, and a start that names a seed says in its log that it is not read:
change the configuration through the API. A seed need hold no credential: a provider entry is
accepted without its key, a key written as `env` is read only when a session uses the provider,
and a seed may be the empty mapping `{}`, so its entries can be completed through the API later.
An empty file is no mapping, and is refused.

### The configuration API

These paths are under `/api/v1` like the others. `{layer}` is `system` or `user`, the caller's
own; `{product}` is a hosted product's name. A product's settings are at
`/products/{product}/{layer}` where the shared configuration is at `/config/{layer}`.

| Request | Who | Body | Answer |
| --- | --- | --- | --- |
| `GET /config/{layer}` | admin for `system` | | `200`, `{"entries": [{"section", "name", "body", "fault"?}], "values": [{"key", "body"}]}` |
| `PUT /config/{layer}/{section}/{name}` | admin for `system` | `{"body"}` | `204`; the entry has the text |
| `DELETE /config/{layer}/{section}/{name}` | admin for `system` | | `204`; the layer has the entry no more |
| `PUT /config/{layer}/{key}` | admin for `system` | `{"body"}` | `204`; the value has the text |
| `DELETE /config/{layer}/{key}` | admin for `system` | | `204` |
| `GET`, `PUT`, `DELETE /products/{product}/{layer}/…` | admin for `system` | as above | as above, for the product's settings |
| `POST /config/{layer}/providers/{name}/login` | admin for `system` | | `200`, `{"url", "code", "attempt"}`: a [sign-in](#provider-logins) of the entry has begun |
| `GET /config/{layer}/providers/{name}/login` | admin for `system` | | `200`, the entry's [login](#provider-logins) and its sign-in |
| `DELETE /config/{layer}/providers/{name}/login` | admin for `system` | | `204`; the entry is [signed out](#provider-logins) |
| `POST /config/{layer}/providers/{name}/login/check` | admin for `system` | | `200`, what the service made of the entry's [login](#provider-logins) |

```sh
curl -X PUT https://skyhook.example/api/v1/config/user/providers/local \
  -H "Authorization: Bearer $TOKEN" -H 'Content-Type: application/json' \
  -d '{"body": "dialect: compatible\ncodec: chat_completions\nbase_url: http://gpu:8000/v1\nmodels:\n  qwen: {model: qwen, max_context: 131072, max_output: 8192}\n"}'
```

A target entry that a session would leave out for its route carries a `fault`, absent
otherwise, naming the link of its route that is at fault:

| Fault | When |
| --- | --- |
| `{"unknown_origin": "ci-1"}` | Its `origin` names neither a target of the layers nor a machine the layer may name now. |
| `{"unknown_via": "jump-2"}` | Its `via` names neither a target of the layers nor a machine the layer may name now. |
| `{"unjumpable_via": "gpu"}` | Its `via` names a machine, or a target no SSH connection jumps through, such as a WinRM target. |
| `{"unroutable_origin": "loop-b"}` | Its `origin` leads back to the entry: the route is a cycle. |
| `{"unroutable_via": "jump"}` | Its `via` names a jump the route cannot pass through: the route leads back to the entry through it, the jump starts from another origin than the entry, or the jump and the entry each need a secret in one SSH connection, where only one can be typed. |
| `{"unusable_origin": "lab-db"}` | Its `origin` names a target that is itself left out of sessions. |
| `{"unusable_via": "deep"}` | Its `via` names a target that is itself left out of sessions. |

Following each name leads to the cause. The system layer is judged against the system's targets
and machines, and an account's against its layer over the system's and the machines the
account may use.

A refused change answers `422` `invalid_config` with `diagnostics`, one for each refusal:
`{"layer", "section", "name", "line", "column", "path", "message"}`, or `"key"` in place of
`"section"` and `"name"` for a value, and neither for what is refused of a document as a whole. The line and column are within that row's text, and the
layer is the one whose row is refused, which for a change to an account's layer can be the
system's when the two do not fit together.

## Skills and instruction text

The server keeps what the command line reads from a user's home beside its configuration: the
[skills](instructions-and-skills.md) of `~/.agents/skills` and the instruction text of the user's
`AGENTS.md`, in the same two layers. An account's instruction text follows the system's, as a
workspace's `AGENTS.md` follows the user's on the command line, and is left out when it says the
same.

A layer's skills are ordinary directories in the data directory, one per skill, named after it:

```text
<data>/skills/                  the system's
  review/SKILL.md
  review/checklist.png
<data>/users/<id>/skills/       the account's
  review/SKILL.md               replaces the system's review for this account
```

They are read exactly as the command line reads `~/.agents/skills`: a skill's name is its
directory's, ASCII letters, digits, `-`, `_` and `.`; its `SKILL.md` is UTF-8 text of at most
1 MiB whose front matter, if any, is a mapping, with a `description` or prose to describe the
skill by; anything else in its directory is a file of the skill, of any size. Where both layers
have a skill of one name, an account has its own; it has the system's others as well. A
directory that is not a skill is skipped: a listing of a layer tells a caller who may change
that layer, an admin for the system's and an account for its own, which directory or file it
skipped, by its path within the layer's `skills/`, and why, and the server's log records each in
full. Each listing reads the directories as they are then, so a change made by any means shows
at once.

An admin may manage the system's skills as files: put directories under `<data>/skills` by
hand. The server only reads them, and nothing depends on a skill having been made through the
API. Keep them on the data directory's own volume: a file put through the API is staged in the
data directory and committed into its skill by a rename, so a server whose `<data>/skills` is
on another filesystem stops as it starts, saying so. A file left by an upload a crash interrupted is removed when
the server next starts.

Every account reads the system's skills and instruction text, which only an admin changes, and
its own, which no other account reads, an admin's included. They are kept as they were put and
never run by the server.

### The skills API

These paths are under `/api/v1` like the others. `{layer}` is `system` or `user`, the caller's
own. `{path}` is a file's path within its skill: relative, without `..`, and leading nowhere
outside the skill's directory, through a link either. A skill's files are its regular files;
a link is not one of them, wherever it leads, so it is not listed, as a skill's copy on a
machine holds no link. A `SKILL.md` that is a link is the file it leads to: a `PUT` to either is
checked as a `SKILL.md`, and neither the link, nor that file, nor a directory holding it is
deleted alone. A file's bytes are the whole body of its
`PUT`, of any length, and of the answer to its `GET`; an instruction text travels as the
configuration's rows do, as `{"body"}`.

| Request | Who | Body | Answer |
| --- | --- | --- | --- |
| `GET /skills` | signed in | | `200`, the caller's skills from both layers: `{"skills": [{"name", "description"}]}` |
| `GET /skills/{layer}` | signed in | | `200`, the layer's skills, the same way; to a caller who may change the layer, also what was skipped there: `"skipped": [{"path", "reason"}]` |
| `GET /skills/{layer}/{skill}` | signed in | | `200`, `{"name", "description", "files": [{"path", "bytes"}]}`: each of its files by the `{path}` its routes take, `SKILL.md` first and the rest in path order |
| `DELETE /skills/{layer}/{skill}` | admin for `system` | | `204`; the skill's directory and all it holds are gone |
| `GET /skills/{layer}/{skill}/{path}` | signed in | | `200`, the file's bytes |
| `PUT /skills/{layer}/{skill}/{path}` | admin for `system` | the file's bytes | `204`; the file has them, in the directories the path names, made if missing |
| `DELETE /skills/{layer}/{skill}/{path}` | admin for `system` | | `204`; the file or directory is gone, unless it is or holds the skill's `SKILL.md` |
| `GET /instructions` | signed in | | `200`, the caller's instruction texts in order: `[{"layer", "body"}]` |
| `GET /instructions/{layer}` | signed in | | `200`, `{"body"}` |
| `PUT /instructions/{layer}` | admin for `system` | `{"body"}` | `204` |
| `DELETE /instructions/{layer}` | admin for `system` | | `204`; the layer has none |

A `SKILL.md` that would not be read as one is refused, and leaves the skill as it was. A file is
either all there or as it was before: a reader never sees part of an upload, the skill holds
no file of it until it lands, so neither its listing nor a session loading it meanwhile sees
it, and an upload abandoned before it ends leaves nothing. What the API writes is readable by the server's user
alone.

```sh
curl -X PUT https://skyhook.example/api/v1/skills/user/review/SKILL.md \
  -H "Authorization: Bearer $TOKEN" --data-binary @review/SKILL.md
```

An instruction text is at most 1 MiB, the most the command line reads of an `AGENTS.md`, counted
as the text itself however its JSON escapes it.

## Sessions

The server hosts each account's sessions of the products it was built with, `skyhook`,
`skyhook-security` and `skyhook-chat`, launched from the account's
[configuration](#configuration) as it stands when the session opens. A front end, a browser
page or a terminal, reaches them through the [display endpoint](#the-display-endpoint).
Sessions are private to their account: an account lists, opens and resumes its own alone, and
another account's session, an admin's included, is refused exactly as one nobody has.

A session is opened in a place, which decides where its root works: the server's
[scratch place](#the-scratch-place), a [machine](#sessions-on-machines), or a tethered command
line's [own](#own-sessions) directory. Each product says where it can be rooted, and is
offered and opened only there: `skyhook` and `skyhook-security` work in a workspace, on a
machine or in a command line's directory; [`skyhook-chat`](#chat-sessions) needs none, and is
opened in the scratch place alone. A front end opens a new session by naming a product, a
place, a model, one of the modes the catalog of that product in that place offers, the
[approval mode](#approval-modes) it starts in where that catalog offers one, and the
[MCP servers](#mcp-servers-per-session) it gets; a machine place also names the machine and the
workspace. The server checks each against what it
offers the account as the session opens, and a session resumed is opened in the place it was
kept with.

### The scratch place

In the scratch place, the session's root is the server's own process, working in a scratch
directory of the session's own. Whatever product is rooted there, a session in the scratch
place

- reads, writes and fetches to files inside its scratch directory, and reads the skills it is
  offered; any other path, however it is spelled, through a link or with `..`, is refused,
  whatever the session's mode says;
- fetches from the web and runs scripts without asking anyone: what the place admits runs
  unasked, and the session has no [approval mode](permissions.md#approval-policy) a viewer
  could switch. A fetch starts from the server's process, so it reaches every address the
  server's network reaches, internal ones included, and what the model reads on one page can
  steer what it fetches next: run the server where that reach is acceptable;
- runs no command and reaches no target: the products rooted there offer neither, and no
  target of either layer is handed to the session;
- is handed no MCP server whose process the server would start, of either layer: a `stdio`
  server, or an HTTP one with a command to start while it is unreachable. Those servers are
  left out of the session, not shown to it as failed. An HTTP MCP server is handed to it, and
  is reached from the server's process: at an address an account's own layer names, that is
  whatever the server's network reaches, as with the session's own fetches.

The [trust model](../development/trust-model.md#capabilities-and-approvals) says what enforces
each of these.

Its skills are the system's and its account's, as the [skills](#skills-and-instruction-text)
section says, offered at their directories on the server, so a session copies a skill's file
into its scratch directory with `write` and a `source`. Its agents are given the instruction
text of both layers.

A session in the scratch place has no owner. A viewer leaving, or its connection ending, stops
nothing: a session no viewer is left on finishes the turn it is in, and then closes once
nothing of it runs. A question it asks while nobody views it waits, with no time limit, for a
viewer to connect and answer it. Resuming it opens it again.

### Chat sessions

`skyhook-chat`, shown as Skyhook Chat, is the product for conversations that need no
workspace: its sessions are opened in the [scratch place](#the-scratch-place) by a signed-in
front end, never on a machine or from a command line. They run in its one mode, `chat`, the
default, which reads, writes, fetches, starts agents and uses MCP servers. The configuration's
modes are not the chat product's: they are not offered to its sessions, and the `chat` mode is
offered to no other product's.

Its settings are the `skyhook-chat` product document (`/products/skyhook-chat/system/…` in the
[configuration API](#the-configuration-api)), which only the system layer sets: a change to it
in an account's layer is refused.

```yaml
# What the chat mode may do, of read, write, network, agents and mcp; all five when left out.
capabilities: [read, write, network]
# Added to the system prompt of every agent in the chat mode.
instructions: Answer in the language the user writes in.
# How deep a chat session's agents may delegate; 1 when left out.
max_child_depth: 2
```

Naming any other capability, such as `exec`, is refused where it is written.

A chat session's agents delegate one deep unless the product's `max_child_depth` says
otherwise: the session's own agent starts children, which start none. The configuration's
`max_child_depth`, the system's or an account's, is not the chat product's.

### Sessions on machines

A session on a machine is rooted on a [machine](#machines) the account may use, in a workspace
directory the account names there: an absolute path as the machine writes it, or a relative
one, which the machine resolves under the home directory of the user its daemon runs as
(`%USERPROFILE%` on Windows), `..` included, as it would resolve any path. The session is kept
at the absolute path the machine resolved, so it goes on naming that directory whatever later
changes on the machine. Its tools run on
the machine, as the daemon's user, as they would on a computer of the account's own: it runs
commands, reaches the targets its configuration names, which connect from the machine or from
their [origin](#machines-as-targets), and starts its MCP servers there,
each as its mode allows and as its [approval mode](#approval-modes) says. It is offered the configuration's own
modes, `general` included, as a terminal is. Its provider logins, skills and instruction text
come from the server's layers, as for a session in the scratch place. A skill the session loads is copied onto
the machine first, into the session's own directory in the daemon's user's cache directory, so
its location is on the machine
([where skills live](instructions-and-skills.md#host-owned-skills)). The sessions of every
account that uses the machine run as that same user, so a skill an account loads on a system
machine can be read by other accounts' sessions there.

The machines an account may use are the system machines granted to it and its own; being an
admin adds none. On the display connection, a front end is listed them, each with its id, name,
owner, platform and whether it is online; a revoked machine is not listed, an offline one is.
A new session on a machine that is offline is refused at once, with
``The machine `<name>` is offline: open a session on it once its daemon is connected``, and one on
a machine that was revoked, or whose daemon is out of date, with ``the machine `<name>` was
revoked`` or with the versions as below; a session already rooted there resumes, and its work
waits for the machine or fails as below. Opening or resuming a
session on any other machine, such as another account's own machine, an ungranted system
machine or one that does not exist, is refused alike, with `You may use no machine <id>`,
which tells nothing of the machine.

A session is bound to its machine by the machine's id: renaming the machine, or another taking
its name, does not move it. Every time the session connects to its machine, the server checks
the machine afresh:

- **Offline**: the session's work waits for the machine's daemon, with no time limit, and goes
  on once it connects; interrupting the session stops the waiting.
- **Revoked**: an open session stops, its viewers told "This session stopped: its machine was
  revoked". Opened again it rests interrupted, and its work fails at once, saying the machine
  was revoked.
- **Out of date**: its work fails at once. A viewer's prompt is refused naming the link and
  protocol versions its daemon speaks and the server's; a call its model makes fails saying
  only that the machine is no longer available to the session. Update the daemon.
- **Not usable by the account**, its grant withdrawn: an open session stops, its viewers told
  "This session stopped: its account may no longer use its machine". It is not opened again
  until an admin grants the machine again; then it rests interrupted until a continue.
- **Its daemon stopped in order**: an open session stops, its viewers told "This session
  stopped: its machine's daemon stopped; continue it once the machine is back". Opened again it
  rests interrupted, and its work waits for the daemon as for an offline machine.
- **Deleted**: an open session stops, its viewers told "This session stopped: its machine was
  deleted; it can be read but not run again". The session stays listed and opens to be read; whatever would run it is refused,
  saying the machine was deleted.

Losing a machine starts nothing more there from the moment of the change: a call a session
makes on it from then on fails with the reason. What already runs there ends as a quit ends
it, while the machine still answers: a call running there reads as cancelled, and a child
agent is interrupted, to run again on a continue. Only then do the session's connections to the
machine end.

A session reaches its machine over a stream of its own, which the server asks the daemon for
on the daemon's control connection and which then stands apart from it:

- **The control connection is lost**: the machine is offline. A session whose stream is open
  runs on over it, and what runs there goes on. A session that needs a new stream finds the
  machine offline: one rooted there waits for the daemon, as above, and a call on the machine
  as a [target](#machines-as-targets) fails at once.
- **A session's stream is lost**, as when the daemon is killed or the network drops: the calls
  running on it fail, as an SSH connection that drops fails a terminal session's, and the
  session's next call opens a new stream.

Like a session in the scratch place, a session on a machine has no owner: a viewer leaving stops nothing, and
the session closes once no viewer is left and nothing of it runs. A question or approval it asks
while nobody views it waits, with no time limit, for a viewer to connect and answer it.

What a session on a machine reaches of the server's own files is the skills it is offered,
through the `skill` tool, inside each skill's directory, and the copies of those it loads,
which hold a skill's regular files and none of its links: none of the server's stores, its
own journal, or another account's skills, whatever a skill's links say, a mode grants or a
viewer answers. Its other tools name paths on the machine.

#### Machines as targets

Every machine the session's account may use, the system's granted to it and its own, is a
[target](execution-targets.md#machines) of each of its sessions whose mode grants targets,
named as the machine, wherever the session is rooted but the scratch place; the machine the
session is rooted on is its `root`, and is listed no second time, unless a machine of the
account's own has its name, which is then the target of that name. Its agents see each one as
`{"name": "build-1", "type": "daemon", "os": "linux", "source": "server", "workspace": "."}`:
nothing of how it is reached. A call on one runs on the machine as its daemon's user, in its
user's home directory unless the machine sets another workspace, and the machine serves only what any
target is sent. The built-in `general` mode does not grant
[`targets`](permissions.md#capabilities): a session is given machines as targets only in a mode
of the layers that grants it.

One name is one machine in a session. A target that any layer, the file of the machine the
session is rooted on, or the session itself defines takes a machine's name in its place, and an
account's own machine comes before a system machine of the same name. A target names a machine
as its `origin`, and the machine is handed the target's settings and passwords, as an origin
is. Another account's own machine is never a target and never named.

The machines are read as a session opens and as it is resumed. A session reaches a machine by
its id, so a renamed machine is reached under its old name until the session next opens, and a
machine given that name meanwhile is not reached by it. Every call reaches the machine afresh:

- **Offline**: the call fails at once, saying the machine is offline, and so does a call on a
  target whose `origin` it is. A session's own root waits for its daemon instead.
- **Out of date**: the machine is not connected, so calls fail as on an offline machine; the
  versions it speaks and the server's are in the machine's listing (`out_of_date`). It is no
  target of a session opened or resumed while it is out of date, nor is a target routed
  through it, as for a hidden one.
- **Revoked, or its grant withdrawn**: nothing more starts on the machine from that change on; a
  call running there ends cancelled, and then the connections end. Later calls fail, saying no
  machine of the name is available to the session.
- **Its daemon stopping in order**: as when it is revoked, but later calls fail as on an offline
  machine.
- **Hidden**: later calls fail, saying the machine is not available as a target; a call
  running there finishes.

#### Targets routed through an account's own

Every target a connection passes through is handed what follows it: the target named as
`origin` starts the next connection and is handed that connection's settings and passwords, and
a `via` target carries the connection to the target beyond it. So a target of the system's
layer is part of an account's sessions only while every target it is routed through is the
system's too: its `origin`, every `origin` along that chain, and every `via` target, a system
machine among them. Where the account's own layer, or the configuration file of the machine the
session is rooted on, redefines one of them, or the account's own machine has the name of a
system machine among them, the system's target is left out of the session, with every target
routed through it. Nothing is said of it in the session: it is simply not there.

The account's own `bastion` is part of the session, for the account's own use. It may be
anything a target of the account's own may be, a WinRM target or one with a password of its own
among them, though the system's route through it would then not hold: the account's layer is
refused only for what is wrong with its own entries, never for a system target it leaves out,
whichever was written first. A session that
redefines such a target itself, with `target_add`, leaves the system's target out from then on,
with every target routed through it: the session no longer lists, connects to or names any of
them.

The other way round is allowed: an account's own target may start from, or jump through, a
system target, such as a shared bastion, and reaches it as the system target is reached.

A system target with no `origin` or `via` connects from the session's root, which is handed
its credential, wherever the session is rooted: on a system machine, on a machine of the
account's own or in a tethered terminal's directory. To keep a system target's credential on
system machines, give it a system machine as its `origin`, and route it only through system
targets.

#### Shims

The SSH and WinRM targets of a session on a machine are started with the shims in
`SKYHOOK_SHIMS_DIR`, sent from the server through the machine, as a terminal starts its targets
with the shims it carries. Every file there named `<os>-<arch>` is a shim; hidden files are
passed over, and any other file is skipped with a warning in the server's log. With the variable unset the server
offers no shims, and a target that needs one fails saying none is available.

### Own sessions

A [tethered command line](tethering.md) opens its product's sessions in the own place: the
session's root is the directory its terminal serves, on the user's machine, reached over that
terminal's control connection. Since nothing of it runs in the server's process, the account's
configuration is handed to it whole: its commands, targets and MCP servers, process-backed ones
included, run on that machine, and its calls are approved as its
[approval mode](#approval-modes) says, as in a terminal. Its providers and their logins are the server's, as in the scratch place. Its skills and
instruction text are the server's layers', with the workspace's skills and `AGENTS.md` read
through the root; of the server's files, the session reads only the skills it is offered,
through the `skill` tool, which reads nothing outside them. A skill the session loads is
copied onto the user's machine first, into their Skyhook cache directory, and its location is
the copy's ([where skills live](instructions-and-skills.md#host-owned-skills)).

The terminal that opens or resumes an own session is its root. No viewer holds it: what it asks
while nobody views it waits for a viewer to answer. When the terminal's control connection is
lost, the terminal ends the streams it serves and the session stops at once, whoever else views
it and though the terminal's display connection stands, its viewers told "This session stopped:
the command line running it left". A stream of the session lost while the control connection
stands fails the calls running on it, and the session's next call opens a new one. A stopped
session resumes only from a terminal of
the same client and product serving the same directory: another client, another product's
command line, or another directory, does not list or resume it. A signed-in front end of the account lists such a session, joins it while it runs
and drives it as a guest, and does not open one or resume one that has stopped. Once the client
is deleted, its own sessions stay listed to signed-in front ends, which open them to be read,
and they run no more, as a deleted machine's do; one open then stops, its viewers told why.

### Approval modes

A session on a machine or in a command line's directory starts in the
[approval mode](permissions.md#approval-policy) its opening names, or else in the one
`default_approvals` sets in the account's configuration, the account's value over the
system's, and `ask` when neither sets it; the terminal's own configuration file plays no part.
The catalog of each product in those places tells a front end that mode, so it can show and
choose one before the session exists. A session starts in `default_approvals` again each time
it is loaded, after closing for want of viewers too. While it is loaded, any viewer of it, a connection of
its account or its command line, switches the mode for every viewer, and every viewer is shown
the mode it is in; in `allow` its calls run without anyone being asked, an approval already
pending included. A session in the scratch place has no approval mode: its catalog offers
none, and an opening that names one is refused.

### Where sessions are kept

A session is kept in its account's directory, `users/<id>/sessions/<session>/`: its journal,
`session.db`, and for a session in the scratch place its scratch directory, `scratch/`. A session on a machine
keeps its files in its workspace there. Deleting an account
stops its open sessions and removes its sessions with its directory.

### Deleting a session

`DELETE /api/v1/sessions/{id}` deletes one of the caller's own sessions and answers `204`. Only
the account the session belongs to deletes it, an admin no other account's; another account's
session is refused as one nobody has, `404` `no_session`. A session whose machine or client
was deleted is deleted alike.

A session that is open is ended first: its work stops as a shutdown stops it, and each viewer's
stream of it ends, its next call refused with `This session was deleted`. From the moment the
deletion is accepted it is not listed, and opening it is refused as opening a session nobody
has. The deletion then runs to its end even if the request is abandoned, and a server that
stops first finishes it when it next starts. Deleting it again meanwhile does what is left
again and answers `204` once that is done. Where its files cannot all be removed, the request
is answered `500` `internal`; the session is still neither listed nor opened, and its record
is kept until a deletion asked again, or the server's next start, removes the rest. Deleting
removes:

- the server's record of the session;
- its directory, `users/<id>/sessions/<session>/`: its journal and, for a session in the scratch place, its scratch
  directory;
- the output the server saved for it in `users/<id>/spill/<session>/`.

Nothing on the machine or command line it was rooted on is touched: a product's reports and
other files in its workspace stay, and so do the output saved there for it and its copies of
skills, under the Skyhook cache directory of the user its daemon or terminal runs as.

### Provider logins

A provider whose dialect signs in, such as `codex`, keeps its login in the layer whose entry
defines it: the system's entry's login in the system store, an account's entry's in the
account's. An account's entry of the same name as a system entry is its own entry with its own
login, so the system's login is never sent to an address the account chose. A session's
provider reads its login there and refreshes it there, and never reads the server user's own
Skyhook directory or environment. A session on a provider with no login fails, saying who signs
it in: ``"`work` is not logged in; sign it in on the server: `auth login work` from a tethered
command line"`` for an account's own entry, and that an admin signs it in for the system's.

The server signs an entry in itself and keeps the login in the entry's layer, with either of
the provider's flows. In the device flow, whoever begins the sign-in is told where to go and
the code to enter there, and the server waits for the service to accept the code. In the
browser flow, begun from a [tethered command line](tethering.md#provider-logins), the server
makes the authorization and the command line opens it in a browser and catches the browser's
return on its own machine; the server accepts that return only from the account
that began the sign-in, and only if it is the return of the authorization it made, and then
exchanges it with the service itself. A front end signed in at the [display
endpoint](#the-display-endpoint) is refused the browser flow, as the browser's return could
never reach it, and signs in with the device flow. Either way the tokens never leave the server. An admin
signs in the system's entries, and the login then serves every account's sessions on that
provider, which all spend the quota of the one service account that signed in. An account
signs in its own entries. A sign-in is begun from a tethered command line with `auth login`,
or through the API, with the device flow:

```sh
curl -X POST https://skyhook.example/api/v1/config/user/providers/work/login \
  -H "Authorization: Bearer $TOKEN"
# {"url":"https://auth.openai.com/codex/device","code":"ABCD-1234","attempt":7}
curl https://skyhook.example/api/v1/config/user/providers/work/login \
  -H "Authorization: Bearer $TOKEN"
```

The second request answers the entry's login and its sign-in:
`{"kept": {"logged_in": {"expires_at": 1767225600}}, "attempt": null}` once it is signed in,
where `expires_at` is the Unix time its access token expires, which the server refreshes when
it needs to; `{"required": "logged_out"}` while it has no login, or `"other_issuer"` when the
login it has is of another `auth_url`. `attempt` is `{"pending": {"url", "code", "attempt"}}`
while a sign-in waits for its code, where `attempt` names the sign-in, as the answer that began
it did, so a sign-in begun elsewhere since is told apart from one's own; `"browser"` while a browser sign-in waits for its return,
`{"failed": "reason"}` once one has ended without a login, until another begins or the entry
changes, `"replaced"` where the answer is of one sign-in, named by its `attempt`, that another
sign-in of the entry has replaced, and `null` otherwise.

A check presents the entry's login to its service, from the server, in a request that spends
no quota, as an untethered `auth status --check` does, and answers what the service made of
it: `{"accepted": {"plan", "windows": [{"used_percent", "length"}]}}` with what the service
reported of the account, where it omits nothing; `{"required": "logged_out"}`,
`"other_issuer"` or `"rejected"` when there is no login the service accepts; or
`{"failed": "reason"}` when the service could not be asked or failed to answer.

```sh
curl -X POST https://skyhook.example/api/v1/config/user/providers/work/login/check \
  -H "Authorization: Bearer $TOKEN"
# {"accepted":{"plan":"plus","windows":[{"used_percent":41.0,"length":{"secs":18000,"nanos":0}}]}}
curl -X DELETE https://skyhook.example/api/v1/config/user/providers/work/login \
  -H "Authorization: Bearer $TOKEN"
```

Signing an entry out forgets the login the server keeps for it and ends its sign-in under way;
the entry stays. Its sessions find no login at their next request and fail as any session on a
provider with no login does. Whoever may sign an entry in may sign it out, and check it.

One sign-in of an entry is under way at a time: beginning another replaces it. One whose code
is never entered, or whose browser never returns, ends at the sign-in's time limit, fifteen
minutes for `codex`, and the server then holds nothing of it but that it failed. A sign-in lasts only while its entry stands as it
was when the sign-in began: changing or deleting the entry ends the sign-in under way, which
keeps nothing, and forgets a failed one's reason. One begun in the instant its entry changed
ends without a login once its code is accepted. A sign-in under way when the server stops ends
with it and keeps nothing; a command line waiting for it loses its connection. A command line
waiting for its sign-in is told the outcome of that sign-in, never another's: when it was
replaced, or ended so, whatever another sign-in did since. A sign-in, its code and its outcome are seen only by the account that began it, and
for a system entry by admins. The login is kept only if whoever began the sign-in may still
sign the entry in when the service accepts the code: a sign-in that has ended, an admin no
longer one, or a revoked command line keeps nothing. The entry must be one the layer defines,
of a dialect that signs in; any other is refused. The server talks to the entry's `auth_url`
from its own network, as its sessions talk to its `base_url`. The server logs each sign-in
begun and how it ended, with the account's number, the layer and the provider, and never a
token or a code.

### The display endpoint

`GET /display` is switched to a WebSocket, which carries the display protocol a terminal's
sessions speak, in binary messages. It is served only to a sign-in, presented as a browser's
[cookie](#signing-in) or an `Authorization: Bearer` header: never in the URL. A request with
the cookie must come from the server's own origin, as a change by cookie must, since a browser
sends its cookie with a WebSocket opened from any page. A request without a sign-in, with the
cookie from another origin, or that asks for no WebSocket is refused as the
[API](#refusals) refuses it, and nothing it sends is read.

A tethered command line's display connection is `/link/display`, which its key admits by the
link's handshake, as its control connection is, with no sign-in. It carries the same protocol,
and says first which of the client's terminals it is and which directory that terminal serves.
Each of its calls is admitted only while the client is enrolled, and revoking the client or
deleting its account drops it. A command line's own sessions are those its client
rooted in that directory.

On the connection the account's front end is offered each product in the kind of place it
may open it (of those it can be rooted in, the scratch place and machines for a signed-in
front end; for a command line, its own product in its own place), with that product's
profile. What a new session would be offered it asks as the session is drafted, naming the
product, the place, whether anyone attends the session and the capabilities it blocks: the
product's modes and what each grants, its MCP server names and which of them are on for the
account, and its models: each one's provider and name, the model its provider is asked for,
its context size and whether it takes images, and the API address and codec only of a provider
the account's own layer defines. It is given none of the system layer's bodies, and no
credentials. A product the configuration cannot launch is offered like any other, and asking
what a session of it would be offered is refused as opening it would be, with the
configuration's diagnostics. A session's viewers are told what that session itself is offered,
as it was when the session was opened, whether anyone attends it, and, beside its own
warnings, what its product warned of the settings it was configured with. The connection is
told when the account's sessions, its machines or its configuration change, by kind and with
nothing of what changed, and the front end asks again for what it shows. The front end lists the
account's sessions, each with its product and where it is rooted: the scratch place; a
machine, by id and by name while the account may use it, and the workspace there; a command
line, by id and name, and the directory its terminal served; or a machine or command line
that was deleted. It opens a new one, and resumes
or joins one of its own: two connections of one account viewing one session are two viewers
of it, each shown what the session asks, and the first answer to arrive is the session's.

Of the sessions it lists, and of no other, a front end also reads, without opening them: each
one's accounting, as `stats` reports it; a product's page of its sessions among them, such as
the security product's runs; and one session's page, such as a run's Research page. A command
line's listing is its own sessions in its directory, so it reads nothing of a session another
client, or the same client in another directory, rooted. A front end also reads the
configuration its account's sessions of a product run with, as one YAML document in which each
entry and value the system's layer defines is named with no value, which is all a user may
read of the system's layer.

The server sends messages in frames of at most 64 KiB, within the message limits of common
reverse proxies, whatever size a message is: a prompt carries several files and images, each of
the size a session admits. A connection holds at most 256 MiB of messages still arriving, in at
most 64 of them, and a client that sends more is disconnected. One message is at most 256 MiB,
and a client that sends a larger one is disconnected. The command line refuses a prompt whose
attachments come to more before sending it, saying so, and its connection and other sessions
carry on; send fewer or smaller attachments. It reads frames of at most
1 MiB, and pings the client every 15 seconds; a connection on which it hears nothing for 40
seconds, or that takes nothing it is sent for as long, is taken for lost.

A connection that reaches the server after its sign-in ended, its client was revoked or its
account was deleted is refused. A connection ends as its sign-in ends: at once by signing out,
from the list of sign-ins or by a new password, and within a day of its going unused for 30
days; as its account is deleted; and as the server stops. In each of these, and where the
server fails to record the connection's daily use, its last message tells its client why, and
its calls awaited then, and every later one, are refused saying so. A connection that is lost, or that
breaks the display protocol, ends with no reason told, and so does one whose sign-in ends, or
whose server begins to stop, between its upgrade and its greeting. A client of another display
protocol version is told the server's, and the connection ends.
The server logs each connection's start and end, with the account and why it ended, each session
opened, resumed and closed, with the account, product, place and session, and each refused
upgrade with why.

## Refusals

A request that is not served answers `{"error", "message"}`, where `error` is one of the
following; a refused configuration change also carries
[`diagnostics`](#the-configuration-api).

| Status | `error` | When |
| --- | --- | --- |
| `401` | `signed_out` | No sign-in was presented, or it has ended. |
| `401` | `credentials` | `sign-in` with a wrong name or password. |
| `401` | `oidc_unverified` | The provider's ID token did not verify: another issuer's or client's, expired, of another sign-in, or not signed by the provider. |
| `403` | `cross_origin` | A cookie's request that changes something, or its display connection, from another origin. |
| `403` | `not_admin` | Only an admin does this. |
| `403` | `current_password` | `current` is not the account's password. |
| `403` | `oidc_flow` | The provider's answer is to no sign-in in progress in this browser: it was answered already, began over ten minutes ago, or began in another browser. |
| `403` | `oidc_denied` | The provider did not sign anybody in; the message gives its error code. |
| `403` | `oidc_unnamed` | The provider's claims give no name an account can have. |
| `403` | `name_taken` | An OIDC sign-in's name is another account's; the message names it. |
| `404` | `no_route` | The server serves nothing at the path. |
| `404` | `no_oidc` | The server has no OIDC provider. |
| `404` | `no_account`, `no_sign_in`, `no_machine`, `no_client`, `no_session` | The path names none, or none that the caller may act on. |
| `404` | `no_daemon` | The server has no daemon binary for the platform. |
| `404` | `unhosted` | The server hosts no product of that name; the message names those it does. |
| `404` | `no_entry` | The layer has no such entry or value to delete, or no such provider to sign in. |
| `404` | `no_skill`, `no_skill_file`, `no_instructions` | The layer has no such skill, the skill no such file, or the layer no instruction text. |
| `405` | `no_method` | The server serves the path, but not by the request's method; `Allow` names those it does. |
| `409` | `name_taken`, `oneself`, `last_admin` | The account exists already, or another enrolled machine of the machine's owner has the name; it is the caller's own; it is the last admin. |
| `409` | `enrolled` | The machine or client to delete is enrolled; revoke it first. |
| `409` | `oidc_account` | A password for an OIDC account, which is signed in to through OIDC alone. |
| `409` | `keyed_provider` | The provider's dialect takes an `api_key` and signs nothing in. |
| `409` | `login_replaced` | Another sign-in of the entry began, or the entry changed, before this one showed its code. |
| `400`, `413`, `415`, `422` | `request` | The path or the body cannot be read as what the request takes, is larger than the route takes, names a value as an entry or a section of entries as a value, or sets in an account's layer settings only the system layer sets; a skill's path leads outside it, or names a directory or nothing a file can be put at; a WebSocket endpoint is asked for no WebSocket. |
| `413` | `too_large` | The instruction text would be larger than 1 MiB. |
| `422` | `invalid_config` | The configuration the change would make is refused, or the provider entry to sign in is not one a session could use. |
| `422` | `invalid_skill` | The `SKILL.md` would not be read as one, or is the skill's own to delete; the message says why. |
| `500` | `internal` | The server failed; its log says how. |
| `502` | `oidc_provider` | The OIDC provider could not be asked, or answered with something unusable; the message says which. |
| `502` | `login_failed` | The provider's service refused to begin a sign-in, or could not be asked; the message says why. |
