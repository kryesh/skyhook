# Server

`skyhook-server` is the central Skyhook server: one process that listens on one plain-HTTP port
and keeps everything it stores under one data directory. Run it behind a reverse proxy that
terminates TLS. It keeps accounts and signs their holders in, by password or through an
[OIDC provider](#signing-in-with-oidc), keeps their [configuration](#configuration), enrols the
[machines and clients](#machines-and-clients) that connect out to it, hosts their
[sessions](#sessions), serves its [web client](#the-web-client), and is managed through a JSON
API.

## Running it

To listen on `127.0.0.1:8080` for direct access from the same machine:

```sh
SKYHOOK_DATA_DIR=/var/lib/skyhook \
SKYHOOK_HTTP_IP=127.0.0.1 \
SKYHOOK_HTTP_PORT=8080 \
SKYHOOK_ADMIN_NAME=root \
SKYHOOK_ADMIN_PASSWORD='$argon2id$v=19$m=65536,t=3,p=1$<salt>$<hash>' \
skyhook-server
```

From a checkout, `cargo run -p skyhook-server` builds and runs a debug server. Run
[`just build-web`](../development/setup.md#common-tasks) to build or update its web
client, then refresh the page. `just build-server-release` leaves a
[release build](../development/setup.md#release-builds) of it in `bin/`.

The server is configured by environment variables alone:

| Variable | Default | Meaning |
| --- | --- | --- |
| `SKYHOOK_DATA_DIR` | required | The [data directory](#the-data-directory). |
| `SKYHOOK_HTTP_IP` | `127.0.0.1` | The address to listen at. The default is reachable from the server's own machine only; set `0.0.0.0` or `::` where the proxy is on another. |
| `SKYHOOK_HTTP_PORT` | `8080` | The port to listen at. |
| `SKYHOOK_PUBLIC_URL` | unset | The `http` or `https` URL browsers, machines and clients must use, including any port and path. It does not change where the server listens. |
| `SKYHOOK_ADMIN_NAME`, `SKYHOOK_ADMIN_PASSWORD` | unset | The [first admin](#the-first-admin)'s name and the Argon2id hash of its password, read together at a new data directory's first start alone. |
| `SKYHOOK_DAEMONS_DIR` | unset | The directory of the [daemon binaries](#downloading-the-daemon) the server hands out. |
| `SKYHOOK_SHIMS_DIR` | unset | The directory of the [shims](#shims) the SSH and WinRM targets of [sessions on machines](#sessions-on-machines) are started with, each named `<os>-<arch>`, such as `linux-x86_64`. |
| `SKYHOOK_SEED_CONFIG` | unset | A `config.yaml` the system configuration is [first set from](#the-seed). |
| `SKYHOOK_OIDC_ISSUER` | unset | The issuer of the [OIDC provider](#signing-in-with-oidc) browsers sign in with, exactly as its ID tokens name it: an `https` URL, or an `http` one to a loopback address, with no query or fragment. |
| `SKYHOOK_OIDC_CLIENT_ID`, `SKYHOOK_OIDC_CLIENT_SECRET` | unset | The client the server is registered as at that provider. Set these and the issuer together, or none of them. |
| `SKYHOOK_OIDC_ROLE_SCOPE` | unset | A scope to ask the provider for as well, for the [role claim](#admins-by-role). Only with the issuer, client id and client secret. |
| `SKYHOOK_OIDC_ROLE_CLAIM` | `groups` | The ID token claim that carries [roles](#admins-by-role). Only with the issuer, client id and client secret. |
| `SKYHOOK_OIDC_ADMIN_ROLE` | unset | The role in that claim that signs in an [admin](#admins-by-role). Only with the issuer, client id and client secret. |
| `SKYHOOK_SIGN_IN` | unset | `oidc` to sign in through the OIDC provider [alone](#oidc-alone), with no passwords. Unset, accounts sign in by password, and through OIDC as well where it is configured. |

A variable set to nothing counts as unset. The server does not start on a value it cannot use,
and says which variable it is.

Without `SKYHOOK_PUBLIC_URL`, browsers and peers can use any address that reaches the server.
For example, `SKYHOOK_HTTP_IP=0.0.0.0 just run-server` accepts both `http://localhost:8080`
and a LAN address such as `http://192.168.1.10:8080`. The server does not check the origin of
requests signed in by cookie or bind [peer signatures](#what-crosses-the-link) to a URL. It
still uses HTTP at the listening IP and port for the address it reports and for OIDC redirects.

Set `SKYHOOK_PUBLIC_URL` to require one address, such as `https://skyhook.example` or
`https://skyhook.example/hosted` behind a reverse proxy. That URL determines the required
browser origin and peer URL, secure cookies, the web client's base path and OIDC redirects.

The server serves its paths from the root: a proxy that publishes it under a path removes that
path from the requests it passes on. The server serves its web client itself, so the proxy
serves no page of its own for it. Machines, clients and front ends connect by WebSocket, so
the proxy must pass WebSocket upgrades through for the paths under `/link/`, which include a
command line's display connection, and for `/display`. Give the server an origin of its own,
a host name the proxy serves nothing else at: to a browser, every page of another application
on the same origin, such as one the proxy serves under another path, is one of the server's
own pages, and acts with the full reach of whoever is signed in, reading every answer, the
enrolment token among them, and making every change.

`--json` writes the log as JSON lines instead of text; `--hash-password` prints the hash the
[first admin](#the-first-admin) is given; `--help` and `--version` print and exit.

The log goes to standard output, a line for each event: the address listened at, every request
with its method, path, status, duration in milliseconds and the account it acted as, every
sign-in and every refused sign-in, with the reason, every account an OIDC sign-in creates or
gives another role, every enrolment token made on request, every machine and client that is
enrolled, with whose it is, every machine renamed, every peer that connects, disconnects, is
revoked or is deleted, and every one that is refused, with the reason, every entry but a hidden
one that the [shims](#shims) and [daemons](#downloading-the-daemon) directories skip, every
change to a
configuration layer and every one refused, with the paths refused, and the seed's import. A configuration change is logged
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
such as `skyhook-server:0.9.0`, and `latest`, for the platform of the machine that builds it;
see [release builds](../development/setup.md#release-builds). The image holds the server,
which is one statically linked program with its [web client](#the-web-client) inside, the
[daemons](#downloading-the-daemon) and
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
| `SKYHOOK_DAEMONS_DIR` | `/daemons`, with one gzip-compressed file per platform (`<os>-<arch>.gz`) for [authenticated downloads](#downloading-the-daemon). |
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

**Moving from 0.8 to 0.9 requires a new, empty data directory.** Point `SKYHOOK_DATA_DIR` at
it (in a container, mount a new volume at `/data`) and set up accounts, machines, clients and
configuration again. Keep the whole old directory and the build that wrote it to read or
resume its sessions. Version 0.9 cannot open them. A `system.db` in another
[format](../development/architecture.md#database-formats) stops startup and is left unchanged.

The server creates the directory if it is missing, for its own user only, and keeps in it the
following; `lock` and `system.db` are made as it first starts, the rest as each is first needed:

| File | Holds |
| --- | --- |
| `system.db` | Accounts, the hashes of their passwords and of their sign-in tokens, the OIDC identity each was made for; the machines and clients enrolled, with their public keys; which accounts each machine is granted to; the enrolment tokens, each beside its hash; the system layer and each account's layer: its [configuration](#configuration), [instruction text](#skills-and-instruction-text) and provider logins; each account's [personal preferences](#personal-preferences), [saved workspaces](#saved-workspaces) and their titles; which account each [session](#sessions) is of, its product and its place, and for a session on a machine, the machine and the workspace there, or that the machine was deleted; what the session list shows: title, mode, state and, for a chat, the start of the newest answer; and the first prompt for search, with ASCII letters in lower case. |
| `lock` | Nothing: a running server holds a lock on it. |
| `skills/` | The system layer's [skills](#skills-and-instruction-text), a directory each. |
| `.skyhook+staging/` | Private uploads in progress, in the layer's `skills/` or its nearest existing parent. |
| `users/<id>/` | One account's files, in a directory named by the account's number, which no other account is ever given: its layer's skills in `skills/`, its [sessions](#where-sessions-are-kept) in `sessions/`, and [spill files](../reference/job-output.md#spill-files) held on the server in `spill/`. It is removed once the account's deletion is done; a server that stopped between the two removes it as it next starts. |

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
Keep the directory from other users: a password hash can be guessed against offline, a
configuration can hold credentials, and the [enrolment tokens](#enrolment-tokens) are kept as
they are, so whoever reads the directory or a backup of it can enrol peers as any account. If
a copy may have leaked, replace the system's token and each account's, one by one
(`POST /machines/enrolment-token`, and `POST /accounts/{name}/enrolment-token` for every
account): nothing replaces them all at once.

When `users/` is not empty, a missing or blank `system.db` stops startup, as does a store that
has not finished its first start or has never held an account. After deletion of the last account,
the server can still finish removing its files on the next start. It must be able to list `users/`
if present, so it can avoid reusing account numbers.

Restore the whole directory together, not just `system.db`. An older copy in the same format
can pass these checks. The server still trusts the owners and pending deletions in that store.
Deleting an account removes its whole directory. If removal fails, the server logs the
failure and retries at the next start.

If the log warns of an unrecorded account, session or spill directory, the server has left
it in place. It does not list those sessions or give that account number to a new account.
Check the backup before restoring: the journals alone cannot tell the server who owns them.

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

Nothing of the directory is used up then, and its next start is still its first. Where
accounts sign in through [OIDC alone](#oidc-alone), `SKYHOOK_ADMIN_PASSWORD` is refused at every
start.

**OIDC can start without an admin.** If you supply neither a first admin nor
`SKYHOOK_OIDC_ADMIN_ROLE`, the server logs a warning when the first start completes. OIDC
creates only users, including the first person to sign in. Setting the first admin's name and
password on a later start will not create an account. To give someone admin access later on
that data directory, configure an [OIDC admin role](#admins-by-role) and have them sign in
with that role.

### Signing in

```sh
curl -X POST https://skyhook.example/api/v1/sign-in \
  -H 'Content-Type: application/json' \
  -d '{"name": "root", "password": "correct horse battery staple"}'
```

```json
{
  "token": "9bed738da6571e40dfa2dc1cf5461dc3e741ed8542a034b3771ffd63ac39a373",
  "account": {"name": "root", "role": "admin", "created": 1794557021313, "nickname": null, "kind": "local", "password": true}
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
account but the one that made the change, and [replaces](#enrolment-tokens) the account's
enrolment token. The clients and machines already enrolled stay enrolled: whoever held the
password could have read the account's token and enrolled one with it.
After changing a password that may have been stolen, list your clients (`GET /clients`) and
machines (`GET /machines`) and revoke any you did not register ([clients](#clients),
[machines](#machines)). Ending a sign-in that may have been stolen leaves the account's
enrolment token as it is, though that sign-in could have read it, and under
[OIDC alone](#oidc-alone) no password change replaces it: replace the token too
(`POST /account/enrolment-token`).

The answer to `sign-in` also sets the token as a cookie, for browsers: `skyhook_sign_in`,
`HttpOnly` and `SameSite=Strict`; when the public URL is `https` it is `Secure` as well and
named `__Host-skyhook_sign_in`. When `SKYHOOK_PUBLIC_URL` is set, a request signed in by cookie
that changes anything (any method but `GET`, `HEAD`, `OPTIONS` and `TRACE`) must carry an
`Origin` header equal to that URL's origin. A missing or different origin is refused as
`cross_origin`. With no public URL configured, the server does not check `Origin`. A request
with an `Authorization: Bearer` header is judged by that header alone, whatever cookie comes
with it.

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
the public URL. If not, or if the sign-in cannot begin, it sends the browser to the root of the
public URL as well, with the [refusal](#refusals)'s `error` in the query, such as
`https://skyhook.example/?sign_in=oidc_denied`, and nothing else of why: the log has the rest.
A sign-in must be finished within ten minutes, in the browser that began it, and its answer
counts once.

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
accounts and the first admin work beside it, unless OIDC signs in [alone](#oidc-alone).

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

#### OIDC alone

With `SKYHOOK_SIGN_IN=oidc`, accounts are signed in to through the OIDC provider alone. The
server does not start without the OIDC variables, nor with `SKYHOOK_ADMIN_PASSWORD` set:

```text
SKYHOOK_SIGN_IN is `oidc`, but OIDC sign-in is not configured: set SKYHOOK_OIDC_ISSUER, SKYHOOK_OIDC_CLIENT_ID and SKYHOOK_OIDC_CLIENT_SECRET
SKYHOOK_SIGN_IN is `oidc`, under which no password signs in: unset SKYHOOK_ADMIN_PASSWORD
```

Any other value of `SKYHOOK_SIGN_IN` does not start it either. Once it runs, no password signs
in, not even one a local account was given before, and none is set or changed: `sign-in`,
`PUT /account/password` and `PUT /accounts/{name}/password` are refused as `no_passwords`. An
admin creates no account, which is made by its holder's first sign-in instead: `POST /accounts`
is refused as `no_local_accounts`. The local accounts the data directory already holds stay, and
none is signed in to again; what they had before the switch stands until it ends as it would
otherwise, or an admin deletes the account: their sign-ins, their
[enrolment tokens](#enrolment-tokens), and the clients and machines enrolled with them.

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
| `GET /server` | anyone | | `200`, what the server tells of itself |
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

An account is `{"name", "role", "created", "nickname", "kind"}`, where `created` is when it
was made, in milliseconds since the Unix epoch, `nickname` is `null` unless an OIDC provider
gave one and `kind` is `"local"` or `"oidc"`; a local account also has `"password"`, `true` or
`false` as it has one or not. A sign-in is `{"id", "created", "used", "current"}`, where
`current` marks the one that asked, and its times are RFC 3339 in UTC.

An admin cannot delete its own account, and the last admin can be neither deleted nor made a
user. A local account created without a password cannot sign in until an admin sets one. Where
OIDC signs in [alone](#oidc-alone), no password request and no account creation is served.

`GET /server` tells anyone how to sign in: `{"sign_in": {"oidc", "password"}}`, each `true`
when the server offers that way, and `build`, the build of the [web client](#the-web-client)
it serves. To the holder of a sign-in it also gives `version`, the
server's; `public_url`, the [configured URL](#running-it) or HTTP at the listening IP and
port (`null` for an unconfigured wildcard listener); and
`daemons`, the platforms it has a [daemon](#downloading-the-daemon) for, each
`{"os", "arch"}`. To an admin it also gives `roles_follow_oidc`, whether each OIDC sign-in sets
its account's role from [the role claim](#admins-by-role), over any role an admin gave it:

```json
{
  "sign_in": {"oidc": true, "password": false},
  "build": "5c1f0e9a2b7d4386",
  "version": "0.9.0",
  "public_url": "https://skyhook.example",
  "daemons": [{"os": "linux", "arch": "x86_64"}, {"os": "windows", "arch": "x86_64"}],
  "roles_follow_oidc": true
}
```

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
at a client's control endpoint and a client's at a machine's, a machine that presents another
owner's token stays the machine it is, and a revoked key is refused whatever token comes with
it. An account's own machine's key is also admitted at the display endpoint, for a command line
[attached](tethering.md#attached-to-a-daemons-server) through it. It reaches only sessions on
that machine and can manage [provider logins](#provider-logins) as the machine's owner.
A system machine's key is not known there.

A revoked peer can be deleted, by whoever may revoke it; an enrolled one is refused as
`enrolled`, so revoke it first. Its key is forgotten: presented again with a current
enrolment token, it enrols a new peer, with a new `id`. The sessions rooted on a deleted
machine, or in the directory of a deleted client's terminal, stay in their accounts' lists. A
signed-in front end of the account opens one to read its conversation, jobs and pages, but it
cannot run again: a prompt, a queued prompt or a continue is refused, saying that the machine or
command line it is rooted on was deleted, and nothing is recorded. A terminal opens none.

A peer is `{"id", "name", "key", "platform", "status", "enrolled", "out_of_date", "totals"}`,
listed in the order of its `id`:

| Field | Meaning |
| --- | --- |
| `id` | The number the API names the peer by. No two peers are ever given the same. |
| `name` | The name the peer asked for as it enrolled, such as its host name: 1 to 128 ASCII letters, digits, `_`, `.` and `-`, and never `root`, as a target's name. Two clients may share a name; two enrolled machines of one owner never do (see [machine names](#machine-names)). |
| `key` | Its public key, as the daemon prints it when it starts. |
| `platform` | `{"os", "arch"}`, as the peer reported them: `linux` or `windows`, `x86_64` or `aarch64`. |
| `status` | `enrolled` or `revoked`. |
| `enrolled` | When it was enrolled, in milliseconds since the Unix epoch. |
| `out_of_date` | `null`, or `{"speaks", "server"}` while disconnected after a protocol mismatch. Each is `{"link", "protocol"}`: the versions the peer stated and those the server requires. Both protocol versions must match; release numbers need not. |
| `totals` | How loaded the peer's machine is, as its daemon, or a client's newest connected terminal, last told: `{"cpu": {"share", "cores", "load"}, "memory": {"used", "total", "swap"}, "storage": {"used", "total"}}`. `share` is the thousandths of all its cores' time spent busy since it last read them, which for the first it tells is since it started; `load` is the one-minute load average in hundredths. Memory, swap and storage are in bytes, the storage being the filesystem that holds the home directory of the user the daemon or command line runs as. `load` and `swap` are `null` on Windows, and `storage` until it has been read, or while a read of it has not answered, when it shows the last one that did. A peer reads them every 5 seconds and tells them again once a figure has moved by a hundredth of its whole. `null` while the peer is offline, and until that daemon or terminal has told any. |

A machine has seven fields more: `owner`, `"system"` or `{"account": "<name>"}` for an account's
own machine; `connected`, when the server's connection to its daemon began, in milliseconds
since the Unix epoch, or `null` while it is offline; `workspace`, the directory its calls as a
[target](#machines-as-targets) run in, a path written as a
[session's](#sessions-on-machines) is, or `null` for its daemon user's home directory;
`target`, `"visible"` or `"hidden"`, whether it is a target at all; `uses`, whether the caller
may use it, its own or granted it, which a revoked or offline one may still be; and `grants`,
the names of the accounts a system machine is granted to, in an admin's listing, and `null`
otherwise; and `terminals`, each command line attached through its key now,
`{"connected", "serving"}`, when its connection began, `serving` always `null`. A new
session can be opened on a machine the caller uses that is enrolled,
connected and not out of date. A client has two: `account`, the name of the account it acts
as, and `terminals`, each terminal running it now, `{"connected", "serving"}`: when its display
connection began, and `{"root", "targets", "mcp"}`, the directory it serves and the targets
and MCP servers of the configuration file it was started with, each by its name with its
settings, a secret only as where it comes from; in an admin's listing of another account's
client, each by its name with `{}`. A client
with no terminal is offline.

### What crosses the link

A daemon or tethered command line proves it holds its key on every connection. When
`SKYHOOK_PUBLIC_URL` is set, the proof also covers the URL the peer used. If the server
expects `http://127.0.0.1:8080` and a peer uses `http://localhost:8080`, the server cannot
verify the signature. Choose a URL every peer can reach, including peers in containers.
When it is unset, peers can use different addresses.

A peer's key pair proves who it is; it encrypts nothing. Only an
`https` URL protects what they send: the connection is then TLS, with the server's certificate
checked. Over an `http` URL all of it crosses the network in the clear, and the server warns
of that as it starts, unless the URL is to its own machine.

In setting up connections, Skyhook never sends over the link:

- a peer's private key;
- SSH private keys: a target's `key` is a path on the machine that starts its connections, and
  an SSH agent stays on its own machine;
- provider logins, the credentials of the system layer's providers and the headers of
  [central MCP servers](#central-mcp-servers), which stay on the server;
- the value of a credential written as `env`, `file` or `command`: only the variable, file or
  command crosses, and the machine that starts the connection reads the value there.

Sent as the values themselves:

- a password or key passphrase written as its value, to the machine that starts the
  connection, each time it connects: from the server's layers to a session's machine, or to the
  machine a target names as its origin (an account's layer takes credentials only as values,
  but in an entry [bound](#credentials-in-an-accounts-layer) to a machine of its own);
- a value written in a machine's own configuration file or in its workspace's, which the
  machine hands to its session on the server and is sent back each time it connects;
- a credential given to `target_add`, which the session's journal also keeps;
- the header written as its value of an MCP server the session's machine calls, to that
  machine;
- the enrolment token, to the server as the peer enrols; it enrols peers until it is
  replaced.

Use `env`, `file` or `command` to keep a value on the machine making the connection. See
[where credentials are read](../development/trust-model.md#credentials-a-configuration-holds).
This does not protect secrets in session data. Commands, file contents, tool results and
everything a tethered command line shows of its sessions can cross the link.

### Scripts on a machine or terminal

**Trust the session's root to act for the agent.** The daemon or tethered terminal runs the
JavaScript, including scripts written by the model. It sees the source, input and full tool
results, even data from another target or from the session itself. While a script runs the
root can request calls as that agent. The server checks permissions and asks for approvals
as usual, but cannot check that the script really requested a call. A machine used only as a
target does not get this access.

This applies to system machines too. Everyone granted the machine runs as the same user,
can read the [machine's key](daemon.md#the-machines-key) and can access other sessions'
[saved script output](../reference/job-output.md#script-calls-on-a-connected-root) there.
That output can stay on the root without crossing the link until someone inspects it. The
server still receives call records, console output and the script's result.

### Enrolment tokens

There is one enrolment token for the system, and one for each account, and each exists from
the start: the system's from the server's first start, and an account's from the account's
creation, by an admin, as the first admin or by its holder's first OIDC sign-in. An admin reads
the system's token, and an account its own:

```sh
curl https://skyhook.example/api/v1/machines/enrolment-token \
  -H "Authorization: Bearer $TOKEN"
```

```json
{"token": "0d6d1f8a3c0f4f0e9a5b7c2d4e6f8091a2b3c4d5e6f708192a3b4c5d6e7f8091"}
```

A token reads the same until it is replaced. A `POST` to the same path replaces it with a new
one and answers that, and a change of an account's password replaces the account's. The token
before it enrols nothing from then on; the peers it enrolled stay enrolled. An admin replaces
the system's token and any account's (`POST /accounts/{name}/enrolment-token`), which shows it
the new one; it reads no account's token but its own.

- The **system's token** enrols system machines, presented by a daemon. It enrols no client.
  Whoever holds it can add a system machine, which no account can use until an admin grants
  it.
- An **account's token** enrols peers of that account: presented by a command line it enrols
  a client that acts as the account, and presented by a daemon a machine of the account's own.
  Keep it as you keep the account's password.

### Machines

To add a system machine, an admin reads the system's token and starts the daemon on the
machine with it, as the [daemon's guide](daemon.md#enrolment) describes. To add a machine of
your own, read your account's token and start the daemon with that instead. The machine then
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

An admin is listed every machine, and a user the system machines granted to it and its own,
revoked ones among them with their `status`; both in the order of their ids. Being an admin lets an account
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
2. Stop the daemon. If its user could write to the executable or its directory, reinstall
   the daemon from a trusted source before starting it again. A session could have replaced
   the executable even with automatic updates disabled. See the
   [trust model](../development/trust-model.md#the-daemon-installation).
3. Remove `daemon.key` from the state directory and start the daemon with a current enrolment
   token: the system's for a system machine. It enrols as a new machine under a new key.
4. If the new machine was not enrolled under the old one's name, give it that name, as
   [machine names](#machine-names) shows, so the targets that name it follow it at each
   session's next opening. A revoked
   machine's name is free, so a daemon that asks for the old name is enrolled under it.
5. Grant the new machine to the accounts that are to use it. Configure its
   [machine-specific servers](#mcp-servers-per-machine) and defaults anew. A replacement
   does not inherit the old machine's configuration.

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
has is refused as `name_taken`. An account's own machine also cannot take a name under
which the account has configured a granted system machine. For example, if Alice has set
`machines.build.mcp.db` on a granted machine, she cannot enrol or rename her own machine to
`build` while that grant and setting stand. A rename of the system machine or a renewed
grant that would cause the same conflict is refused too. Choose a different name or remove
the conflicting settings first.

The same `PATCH` can set `workspace` (never empty) and `target`. Omitted fields stay unchanged:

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
revoked and drops every connection the client has. A revoked client is deleted by its account
or by an admin, `DELETE /clients/{id}`. Deleting an account removes its clients and drops their
connections.

### Downloading the daemon

If a Linux daemon exited with status 2, [automatic updates](daemon.md#automatic-updates)
already installed a replacement. Restart it. For a manual update, **Settings → Machines**
offers **Download daemon** for an out-of-date machine if the server carries its platform.
Otherwise get the matching daemon from the server's release. If no public URL
is configured and the server listens on `0.0.0.0` or `::`, the web client's install commands
use the address you opened in your browser.

```sh
curl -fLo skyhook-daemon https://skyhook.example/download/daemon/linux-x86_64 \
  -H "Authorization: Bearer $SKYHOOK_ENROLMENT_TOKEN"
chmod +x skyhook-daemon
```

**Stable download API (from 0.8.2).** `GET /download/daemon/<os>-<arch>` is relative to the
server's base URL, not under `/api/v1`. For example, at `https://skyhook.example/hosted`,
request `https://skyhook.example/hosted/download/daemon/linux-x86_64`. Use `linux-x86_64`,
`linux-aarch64` or `windows-x86_64`. The path and authentication do not depend on the link
protocol: an enrolled machine can fetch a compatible daemon even when it cannot connect.

Every request, including a conditional request, needs one of:

- a current sign-in, by bearer token or cookie as for the API (no origin check for this `GET`);
- a current [enrolment token](#enrolment-tokens), the system's or an account's, as a bearer
  token, as in the example;
- a signature from the key of an enrolled, unrevoked machine, not a command line's key:

  ```text
  Authorization: Skyhook-Download <public-key>.<seconds>.<signature>
  ```

  `<public-key>` and `<signature>` are the raw Ed25519 public key and signature in lowercase
  hexadecimal (64 and 128 digits respectively). `<seconds>` is the decimal Unix time in whole
  seconds, within 300 seconds of the server's clock in either direction. Sign exactly these
  UTF-8 bytes, with each `\n` standing for one LF byte and no final newline:

  ```text
  skyhook-download\n<seconds>\n/download/daemon/<os>-<arch>
  ```

  Use the same timestamp in both places. Include the leading slash but not the server's base
  URL, including any deployment prefix such as `/hosted`. The proof authorizes only this
  download path. It neither enrols the machine nor sends its private key. Use HTTPS: the
  signature authenticates the request, not the server or the executable.

To check and download in one request, send `If-None-Match: "sha256-<digest>"`, where
`<digest>` is the SHA-256 of the installed executable as 64 lowercase hexadecimal digits.
The server answers:

- `200` with the executable as an `application/octet-stream` attachment, `skyhook-daemon`
  (`skyhook-daemon.exe` on Windows), if the tag differs or no condition was given.
- `304` without a body if the tag matches. The comparison ignores a `W/` prefix.
- `401` `signed_out` without valid authentication, `400` `request` for a malformed platform
  or `404` `no_daemon` for a platform the server does not carry. See [refusals](#refusals).

Both `200` and `304` carry `Cache-Control: private, no-cache`, `Vary: Accept-Encoding` and an
`ETag` for the **uncompressed executable**. For identity transfers the tag is
`"sha256-<digest>"`. If `Accept-Encoding` includes `gzip` with a positive weight and the
server carries a gzip file, the tag is `W/"sha256-<digest>"` and a `200` carries
`Content-Encoding: gzip`. Decode before checking the digest or installing the file.

**Staging downloads.** Put the daemons of the server's version in `SKYHOOK_DAEMONS_DIR`,
each named for its platform, for example `linux-x86_64` or `linux-x86_64.gz` for a gzip file.
If both are present the plain file wins. The [image](#the-image) carries all three platforms.
The server reads the directory and the executables once at startup. Restart to publish
changes. It skips hidden entries silently and other unrecognized entries with a warning.
It cannot start if it cannot list the directory or read or decompress a selected file.
With the variable unset, every platform answers `404` to an authenticated caller.

### The machine and client API

These paths are under `/api/v1` like the account API's, and take and answer JSON the same way.

| Request | Who | Body | Answer |
| --- | --- | --- | --- |
| `GET /machines/enrolment-token` | admin | | `200`, `{"token"}`: the system's token |
| `POST /machines/enrolment-token` | admin | | `200`, `{"token"}`: the system's new token |
| `GET /account/enrolment-token` | signed in | | `200`, `{"token"}`: the caller's account's token |
| `POST /account/enrolment-token` | signed in | | `200`, `{"token"}`: the caller's account's new token |
| `POST /accounts/{name}/enrolment-token` | admin | | `200`, `{"token"}`: that account's new token |
| `GET /machines` | signed in | | `200`, the machines the caller may see |
| `PATCH /machines/{id}` | signed in | any of `{"name", "workspace", "target"}` | `204`; a machine of the caller's own, or for an admin any, has those settings |
| `POST /machines/{id}/revoke` | signed in | | `204`; a machine of the caller's own, or for an admin any |
| `DELETE /machines/{id}` | signed in | | `204`; a revoked machine of the caller's own, or for an admin any revoked machine, is gone |
| `PUT /machines/{id}/grants/{account}` | admin | | `204`; the system machine is granted to the account |
| `DELETE /machines/{id}/grants/{account}` | admin | | `204`; the system machine is granted to the account no more |
| `GET /clients` | signed in | | `200`, the caller's clients, or for an admin everyone's |
| `POST /clients/{id}/revoke` | signed in | | `204`; a client of the caller's, or for an admin anyone's |
| `DELETE /clients/{id}` | signed in | | `204`; a revoked client of the caller's, or for an admin anyone's, is gone |

## Configuration

The server keeps Skyhook's configuration itself, in two layers: the **system** layer, which an
admin sets, and each account's own **user** layer over it. Where both set the same entry, the
account's wins for that account, exactly as a workspace's `config.yaml` is laid over the user's
on the command line. Of its own machine's files, the server reads no configuration file but
the [seed](#the-seed); a workspace's `.skyhook/config.yaml` it reads through the root its
sessions there have ([a workspace file on a
server](../configuration/overview.md#a-workspace-file-on-a-server)).

Each layer holds documents: `config`, the [configuration](../configuration/overview.md) every
product shares, and one for each product the server hosts, with that product's own settings
(the `skyhook-security` product's are what its `security.yaml` holds on the command line; the
`skyhook-chat` product's [settings](#chat-sessions) are the system layer's alone). A document
is kept as rows:

- An **entry**: one named entry of a section of them, such as the provider `local` of
  `providers`, or a mode, a [delegation](../configuration/delegations.md), a target or an MCP
  server. An account's entry replaces the system's of the same name whole, in its place; the
  system's other entries stay.
- A **value**: any other top-level key, such as `default_model`, `default_approvals` or
  `max_child_depth`, which an account's value replaces.
- A **machine's row**: an `mcp` entry, or the `mcp_defaults` value, of one machine in
  `config`'s [`machines`](#mcp-servers-per-machine) section, which an account's row of the same
  machine and name replaces.

A row is read and written as the value it writes, without its key, in JSON: what a form shows of
it and what a save sends. The server keeps it as YAML, without comments, and keeps whatever it
writes, a key with no setting among it, as it is written. A secret it writes as its value is
read as `{"set": true}` and never as its value, and a save that writes `{"set": true}` in its
place keeps the value the row holds there, or, written `{"set": true, "from": ["headers",
"X-Old"]}`, the value the row holds at that path within it, as a renamed pair keeps its secret;
a save that keeps a secret where the row holds none is refused there. A secret written as where
it is read from is read as that. A section, an entry's name and a key are 1 to 200 printable characters with no space
at either end, in a request's path and in the [seed](#the-seed) alike.

When you rename an entry in **Settings**, **Delete** still asks about its saved name until
you save the rename. If another edit makes your save stale, **Overwrite** applies only to
the name you submitted. For a rename, this can replace an entry created under that name
since you started editing. To use a different name, change it and choose **Save**.

Some products build a delegation from child assignments in their own settings. They use the
shared assignments by default. In **Settings → Configuration → Delegations**, choose **All**
to see shared entries or **Mine** for just your own. To make your own, choose **Add a
delegation**, select the product under **Kind**, then choose **Add a child** and **Save**.
To set the first shared assignment, an admin starts under **All**, chooses **Add a
delegation**, then selects **Shared** under **Owner** before choosing the product.

**Kind** offers a product only if the selected owner has no assignments for it yet.
**Kind** and **Owner** each appear only when there is a choice.

Each assignment replaces only the shared one for the same model. **Delete** on your
delegation removes your assignments and restores the shared ones. If the server refuses
the deletion, you can retry or cancel without losing unsaved edits. If an assignment
changed, **Overwrite** deletes the assignments you confirmed, not any added since.

### What each layer may hold

Every change is checked before it is kept: a change to the system layer must leave that layer
decoding on its own; a change to an account's layer must leave that layer, and the system layer
under it, decoding as that account's configuration. Either way `default_mode` and
`default_model` must still name a configured mode and model, as a launch requires, whether the
change sets them or takes away what they name. A change that does not is refused, with what is
refused and where, and changes nothing. A delegation, or `default_delegation`, that names what
is not configured is not refused: a system change that removes a provider an account's
delegation names is kept, and the account's sessions leave that model out and say so as they
open. A mode or an MCP server may name a host capability any hosted product declares; it is
not offered to the sessions of a product that does not declare it, as the
[permissions guide](permissions.md#capabilities) describes, and is offered to every other
product's. A change is judged by the row it writes: deleting or
changing a target that another is routed through is not refused, in either layer, and the
target it leaves unusable is marked with a [`fault`](#the-configuration-api) and left out of
sessions. A change of several rows is judged once, by what all of them make together, and is
made whole or not at all.

A target's `origin` may name a target of the layers or a [machine](#machines-as-targets) the
writer may name as it is written: in the system layer a system machine, and in an account's
layer a machine the account may use; its `via` names an SSH target of the layers. A target
written naming anything else is refused, such as
``targets.lab-db.origin: no target or machine named `buld-1` `` or, for a `via` naming a
machine, ``targets.db.via: target `db`: `via` must name a target of type `ssh`; `build-1` is `daemon` ``. A machine renamed, revoked or
withdrawn later leaves the layer as it is: no launch and no change is refused for it, the target
is no part of the account's sessions, and reading the layer marks the entry with a `fault`.

A machine's rows require a machine [enrolled with a token](daemon.md#enrolment) that the
writer may root a session on, hidden ones included. A name the writer cannot use is refused
as ``machines.buld-1: no machine named `buld-1` ``. The name in the API selects the machine
when you save. Its `machines` entries and defaults follow its id through a rename, in both
the system and account layers. Withdrawing a grant sets aside the account's rows until the
same machine is granted again. Revocation takes its rows out of every layer; deleting the
machine deletes them. Reusing a name never transfers them.

An admin reads and changes the system layer and its own user layer, and is shown every other
account's layer as that account writes it, a secret written as its value only as set, changing
none of it; no other account reads another's, and only an admin reads the system's rows. An account's sessions run with the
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
their layers. The trust model says what an [admin](../development/trust-model.md#an-admins-sign-in)
and an [account](../development/trust-model.md#an-accounts-sign-in) can do through their layers.

#### Credentials in an account's layer

A credential is read where its connection starts: for a provider, and for anything of a session
in the scratch place, the server process, which holds the server's own environment and every
account's data; for a target, the machine its `origin` names, or the session's root; for a
machine's MCP server, the session's root; and for a central one, the server process, where an
account's takes a value only. So a credential in an account's layer is written as its value,
except in an entry **bound** to a machine the account owns, which that machine alone reads:

- a row of that machine in `machines`;
- a target whose `origin` names that machine, where no target of either layer has the name.

There a credential may also name an environment variable (`env`), a file (`file`) or a command
(`command`), which the machine reads, or runs, as its own user, wherever the session is rooted.
Anywhere else such a credential is refused, as
``providers.mine.api_key.env: only a literal value is admitted here, not `env` ``: a provider's
key or header, an account's own server of the top level, a target started from a system machine,
from another target or from the session's root, and a system machine's rows. The system layer
may use any of them, the header of a central MCP server's among them, which the server process
reads.

A machine's rows stay with that machine. For a target, the server checks who owns the
machine named by `origin` at each save and launch, including hidden or out-of-date machines.
A target whose credential names a source while it is bound to none, as after its machine is
revoked or renamed, or once a target of either layer takes the name, is left out of the
account's sessions and marked with a [`fault`](#the-configuration-api). The system's target
of that name does not take its place. A target whose own machine is hidden or out of
date while a system machine of its name is granted to the account is marked the same way, and
left out as below. Nothing else is refused for such an entry; saved again with its source, it
is refused. Saved with its credential as its value, it is kept where its `origin` still names a
target or machine the layer may route through, and refused as any target is where it names
none.

A bound target's credential is handed only to a connection its machine starts. A session leaves
the target out where its `origin` cannot reach that machine, as while the account's own is
hidden and a system machine takes its name.

### MCP servers per session

For a new session the front end names the [MCP servers](../configuration/mcp.md) to use.
Two settings in the server's layers control which names are preselected:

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

A server's entry in `mcp_defaults` takes precedence over its own `default`. If neither is set,
the server is on. Use `mcp_defaults` to change the selection for a system or product server:
redefining the server replaces the whole entry. Names with no matching server are ignored.

Reopening a closed session uses **all** servers now available to its account, product and
place, including new servers and those left out at creation. Joining an open session does
not change its servers.

A [tethered command line](tethering.md) also supplies the MCP servers from its own file.
Both tethered and machine sessions get the servers in the workspace's `.skyhook/config.yaml`.
These run on the root and replace same-named entries in full. See
[which files accept the defaults](../configuration/mcp.md#servers-a-session-gets).

### Central MCP servers

The servers of the top level of `mcp`, in either layer, are central: the server's own process
calls them, for every session that has them wherever it is rooted, so each is reached over HTTP
and starts nothing. Its headers are read there too: a system server's from any source, which
for `env`, `file` and `command` means the server's environment, files and user, and an
account's written as values. The model sees a central server, its tools and their descriptions
as it sees a server of the same entry run anywhere else, by its name alone.

So the system layer gives no session a server that runs a command at the top level: such a
server is set under each machine it runs on, and the sessions a tethered terminal roots take
theirs from that terminal's own file and its directory's.

An account's own central servers are offered to its sessions alone. A system central server
is offered to the accounts it is granted to: to every account from the moment it is made,
whether by a change or by the [seed](#the-seed), until an admin narrows it to accounts by name.
An admin's sessions are offered every one.

| Request | Who | Body | Answer |
| --- | --- | --- | --- |
| `GET /config/system/mcp/{name}/grants` | admin | | `200`, `{"every", "accounts"}`: whether every account may use the server, and the names of those granted it by name |
| `PUT /config/system/mcp/{name}/grants/every` | admin | | `204`; every account may use the server |
| `DELETE /config/system/mcp/{name}/grants/every` | admin | | `204`; only admins and the accounts granted it by name may |
| `PUT /config/system/mcp/{name}/grants/accounts/{account}` | admin | | `204`; the account may use the server |
| `DELETE /config/system/mcp/{name}/grants/accounts/{account}` | admin | | `204`; the account may no more, unless every account may or it is an admin |

A grant is a change of the system layer, as a row's is: a [save of several
rows](#the-configuration-api) takes one as the change `{"grant": "every"}` or
`{"grant": {"account": "alice"}}`, and takes one back as `{"withdraw": …}`, beside the server's
entry: a server made narrowed is the `put` that makes it, `{"withdraw": "every"}` and a grant of
each account, in one save. A grant stays with its server through a change of it and a rename,
and goes with it when it is deleted: a server deleted and made again is offered to every
account. An account's sessions are offered the servers it is granted as each
opens or is resumed: a session open as a grant is taken back keeps the server until it is next
opened. From then on its agents are neither offered nor able to call the withdrawn tools.

### MCP servers per machine

The `machines` section, valid in the server's layers alone, holds the servers of the sessions
rooted on one machine and an account's choice of them. For example, after enrolling
`build-1`, the following rows can be set through the [configuration API](#the-configuration-api),
not in the seed:

```yaml
machines:
  build-1:
    mcp:
      postgres:
        transport: stdio
        start_command: [postgres-mcp]
    mcp_defaults:
      postgres: false
```

A machine's servers replace same-named top-level entries. Its `mcp_defaults` applies to the
machine's servers; top-level defaults apply to the rest. The system layer can name only
system machines. An account's layer resolves a name to its own machine first, even when
hidden, then to a granted system machine. A session gets only rows saved for its root's id:
both layers on a granted machine, the account's alone on its own.

A server that runs a command, `stdio` or with a command to start while its address does not
answer, is set under the machine it runs on, in either layer, and is refused at the top level,
where every server is [central](#central-mcp-servers), as ``mcp.files: only a server reached over
HTTP without a command to start is admitted here; one that runs a command is set under the
machine it runs on, as `machines.<machine>.mcp.files` ``. An HTTP server that must be reached
from a machine's network is set under that machine too.

To move one, put its entry under the machine and delete the top-level one in a single save:

```sh
curl -X POST https://skyhook.example/api/v1/config/user/changes \
  -H "Authorization: Bearer $TOKEN" -H 'Content-Type: application/json' \
  -d '[{"row": {"machine": "build-1", "section": "mcp", "name": "files"},
        "change": {"put": {"transport": "stdio", "start_command": ["files-mcp"]}}},
       {"row": {"section": "mcp", "name": "files"}, "change": "delete"}]'
```

The command line's configuration files refuse `machines` at load; a tethered terminal's file
and a daemon's file do not read it.

An opening that names an unavailable server is refused. In the
[scratch place](#the-scratch-place) only central servers are available.

### The seed

With `SKYHOOK_SEED_CONFIG` naming a `config.yaml`, the server imports it into the system layer
at its first start on a new data directory; each product's settings come from the file beside
it named after the product, such as `skyhook-security.yaml`, if there is one. Each entry and
value of the files becomes a row, written out again as YAML without the files' comments.
No machine is enrolled at first start. The seed cannot declare machines in `machines`, and
its targets' routes must resolve within the seed. [Enrol the daemon](daemon.md#enrolment)
with a token, then use the API to set the machine's rows or route a target through it.

The seed and first admin are imported together. A refused seed stops startup without creating
an admin, so the next start is still the first. After a successful import the server ignores
seed files and logs that fact if you still name one. Make later changes through the API.

A seed may be an empty mapping (`{}`), but not an empty file. A provider can be added without
its key; a key supplied through `env` is read only when a session uses that provider.
[Central MCP servers](#central-mcp-servers) are offered to every account until an admin
narrows access. A startup command is invalid at the top level: configure it per machine
after enrolment.

### The configuration API

These paths are under `/api/v1` like the others. `{layer}` is `system` or `user`, the caller's
own; `{product}` is a hosted product's name. A product's settings are at
`/products/{product}/{layer}` where the shared configuration is at `/config/{layer}`.
The 64 KiB JSON body limit applies to the whole request, including a batch of changes.

| Request | Who | Body | Answer |
| --- | --- | --- | --- |
| `GET /schema/config/{layer}` | admin for `system` | | `200`, `{"writer", "shape"}`: what the layer may write of the configuration |
| `GET /config/{layer}` | admin for `system` | | `200`, `{"entries": [{"machine"?, "section", "name", "value", "revision", "fault"?}], "values": [{"machine"?, "key", "value", "revision"}]}` |
| `PUT /config/{layer}/{section}/{name}` | admin for `system` | `{"value"}` | `204`; the entry has the value |
| `DELETE /config/{layer}/{section}/{name}` | admin for `system` | | `204`; the layer has the entry no more |
| `PUT /config/{layer}/{key}` | admin for `system` | `{"value"}` | `204`; the value is set |
| `DELETE /config/{layer}/{key}` | admin for `system` | | `204` |
| `PUT`, `DELETE /config/{layer}/machines/{machine}/{section}/{name}` and `…/machines/{machine}/{key}` | admin for `system` | as above | as above, for the machine's rows |
| `POST /config/{layer}/changes` | admin for `system` | `[{"row", "change", "expected"?}]` | `200`, `[{"row", "revision"}]`: every change is made, in order, or none, and each row it left written is named with the revision it is at, which a change of it next names |
| `GET /config/system/mcp/{name}/grants`, `PUT` and `DELETE` of its `…/every` and `…/accounts/{account}` | admin | | whom a [central MCP server](#central-mcp-servers) is granted to |
| `GET /schema/products/{product}/{layer}`; `GET`, `PUT`, `DELETE`, `POST /products/{product}/{layer}/…` | admin for `system` | as above | as above, for the product's settings, which hold no machine's rows |
| `POST /config/{layer}/providers/{name}/login` | admin for `system` | | `200`, `{"url", "code", "attempt"}`: a [sign-in](#provider-logins) of the entry has begun |
| `GET /config/{layer}/providers/{name}/login` | admin for `system` | | `200`, the entry's [login](#provider-logins) and its sign-in |
| `DELETE /config/{layer}/providers/{name}/login` | admin for `system` | | `204`; the entry is [signed out](#provider-logins) |
| `DELETE /config/{layer}/providers/{name}/login/attempt` | admin for `system` | | `204`; the entry's sign-in under way ends, and its kept login stays |
| `POST /config/{layer}/providers/{name}/login/check` | admin for `system` | | `200`, what the service made of the entry's [login](#provider-logins) |

```sh
curl -X PUT https://skyhook.example/api/v1/config/user/providers/local \
  -H "Authorization: Bearer $TOKEN" -H 'Content-Type: application/json' \
  -d '{"value": {"dialect": "compatible", "codec": "chat_completions",
                  "base_url": "http://gpu:8000/v1",
                  "models": {"qwen": {"model": "qwen", "max_context": 131072, "max_output": 8192}}}}'
```

A save of several rows takes each as `"row"`, `{"section", "name"}` for an entry or `{"key"}`
for a value, with `"machine"` for a machine's, and its `"change"`: `{"put": value}`, `"delete"`,
or `{"rename": "name"}` for an entry, and for a system central MCP server's entry `{"grant": …}`
and `{"withdraw": …}` ([central MCP servers](#central-mcp-servers)); either of any other row is
refused, as ``only an entry of the system layer's `mcp` is granted to accounts``. The changes
are made in order, each to what those before it made. A rename gives the entry the new name in its place, and what the server keeps of the
entry, a provider's [login](#provider-logins), stays with it; a sign-in under way ends, as with
any change of the entry. A rename to a name the layer has is refused, and so is a value's.
Nothing that names the entry is renamed with it:

- `default_model` and `default_mode` are refused unless the same save names the new name;
- a delegation naming a renamed provider's model leaves that model out, and a
  `default_delegation` naming a renamed delegation falls back to `default_model`, each
  said as a session opens;
- a target routed through a renamed target is marked with a `fault` and left out of sessions,
  as after a delete;
- a product's settings naming a renamed provider's model, such as `skyhook-security`'s
  `models`, are refused as that product's sessions open;
- a choice of the old name in `mcp_defaults` applies to no server.

Each row is listed with its `revision`, which a put or a rename of the row moves and which
is never one the row, or another row of its name, had before; granting or withdrawing a
central server does not move it. A save may name what it read: a `PUT` or `DELETE` of a row
with `If-Match` naming the row's revision as an `ETag` quotes it (`If-Match: "17"`),
`If-Match: *` for whatever row is there, or `If-None-Match: *` for a row that is not there
yet; and a change of a save of several rows with `"expected"` beside it: `{"revision": "17"}`,
`"any"` or `"absent"`. Where a row named is otherwise when the save is made, as after another
client's save, the whole save is refused `412` `stale`, as ``mcp.db changed since it was
read``, and changes nothing: read the row again and save over what it is now. A save that
states a condition the server cannot read, or one that does not hold, is refused so too and
changes nothing; it is never made unconditionally. A save that names nothing is made over
whatever is there.

A layer's schema is what a form of the document is drawn from: each setting with its label,
group, what leaving it out does, whether null is a choice of its own, where it applies, and the
shape of its value, a secret by the sources the layer may name: `none`, `any` of them, or the
ones it may name only in an entry [`bound`](#credentials-in-an-accounts-layer) to a machine the
account owns,
and a capability among those the hosted products declare. `writer` is the least trusted layer that writes the document; asking
the schema of a layer that does not is refused.

An entry that a session would leave out carries a `fault`, absent otherwise: a target naming
the link of its route that is at fault, and an account's entry whose credential names a
source naming what no machine of the account's own is:

| Fault | When |
| --- | --- |
| `{"unowned_origin": "build-1"}` | Its credential names an environment variable, a file or a command, and its `origin` names no machine the account owns, names one a target of the layers has the name of, or names one whose name the account's sessions reach another machine by, as while it is hidden or out of date. |
| `{"unowned_machine": "build-1"}` | A machine's row whose credential names an environment variable, a file or a command, where the account owns no machine of that name. |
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
`{"layer", "section", "name", "path", "message"}`, or `"key"` in place of `"section"` and
`"name"` for a value, with `"machine"` for a machine's row, and none of them for what is refused
of a document, a section or a machine as a whole. `path` is the refused setting's path from the
document's root, each step a key or a list's index, and the layer is the one whose row is
refused, which for a change to an account's layer can be the system's when the two do not fit
together. A row the document has no place for answers `400` `request` with its one diagnostic
at that row.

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
directory that is not a skill is skipped. Whoever may change its layer, an admin for the
system's and an account for its own, is shown it, with why and with its files, among the
layer's skills, and may put it right by its name there: give it a `SKILL.md`, rename it, or
delete it; nobody else reads it. The server's log records each in full. Why a directory is
skipped:

| `reason` | Why |
| --- | --- |
| `"not_a_directory"` | It is a file, not a directory. |
| `"name"` | Its name is not a skill's. |
| `"no_instructions"` | It holds no `SKILL.md`. |
| `"escapes"` | Its `SKILL.md` is a link leading outside it. |
| `"instructions_not_a_file"` | Its `SKILL.md` is a directory, or anything else that is not a regular file. |
| `"too_large"` | Its `SKILL.md` is larger than 1 MiB. |
| `"not_text"` | Its `SKILL.md` is not UTF-8. |
| `"unterminated"` | Its `SKILL.md`'s front matter is not closed. |
| `{"frontmatter": "…"}` | Its `SKILL.md`'s front matter is not a mapping, as the YAML reader says. |
| `"no_description"` | Its `SKILL.md` has no `description` and no prose to describe it by. |
| `{"unreadable": "…"}` | It is no skill for another reason, and it or a directory within it could not be read, for this reason. |

A skill a directory within which could not be read is a skill still: sessions are offered it,
and every reader of its layer is shown it with no files, its `state`
`{"unlisted": {"description", "reason"}}`.

A directory whose name is not UTF-8 is skipped for its name, and listed, and named in the API,
with `%` and each byte of its name that is not UTF-8 written as `%` and two hex digits, as any
name holding a `%` is: `bad%FF`, sent in a path as `bad%25FF`. Each listing reads the
directories as they are then, so a change made by any means shows at once; a
[subscription](#the-display-endpoint) is pushed each change made through the API, and shows a
change made by hand once it begins after it.

An admin can put skills under `<data>/skills` by hand. A layer's `skills/` can be on a
separate volume, even a read-only one. The server can start and read those skills without
write access. To upload files, the server needs to write to the layer's `skills/` as well
as to the destination directory. It reserves `.skyhook+staging/` there for uploads, outside
all skills, so the final rename stays on one filesystem. At startup it tries to remove
uploads left by a crash.

Every account reads the system's skills and instruction text, which only an admin changes, and
its own, which no other account reads but an admin. An admin is shown every other account's
skills, of its directories those that are skills, and its instruction text, changing none of
them. They are kept as they were put and never run by the server.

### The skills API

These paths are under `/api/v1` like the others. `{layer}` is `system` or `user`, the caller's
own. `{skill}` is a directory of the layer's skills by its name there, a skill's or one that was
skipped; a new directory is made only by a skill's name. `{path}` is a file's path within its
skill: relative, without `..`, and leading nowhere
outside the skill's directory, through a link either. A skill's files are its regular files;
a link is not one of them, wherever it leads, so it is not listed, as a skill's copy on a
machine holds no link. A `SKILL.md` that is a link is the file it leads to: a `PUT` to either is
checked as a `SKILL.md`, and neither the link, nor that file, nor a directory holding it is
deleted alone. A file's bytes are the whole body of its
`PUT`, of any length, and of the answer to its `GET`; an instruction text travels as
`{"body"}`.

| Request | Who | Body | Answer |
| --- | --- | --- | --- |
| `GET /skills` | signed in | | `200`, the caller's skills from both layers: `{"skills": [{"name", "description", "layer", "replaces"}]}`, `replaces` where an account's takes the place of the system's of its name |
| `GET /skills/{layer}` | signed in | | `200`, `{"skills": [directory]}`: the layer's skills, each as `GET /skills/{layer}/{skill}` gives it, and to a caller who may change the layer what was skipped there |
| `GET /skills/{layer}/{skill}` | signed in; admin for a skipped `system` one | | `200`, `{"layer", "name", "state", "files": [{"path", "bytes", "revision"}]}`: `state` `{"usable": {"description"}}`, `{"unlisted": {"description", "reason"}}` or `{"skipped": reason}`, and each of its files by the `{path}` its routes take, `SKILL.md` first and the rest in path order |
| `PATCH /skills/{layer}/{skill}` | admin for `system` | `{"name"}` | `204`; the directory has that name, a skill's, and all it held |
| `DELETE /skills/{layer}/{skill}` | admin for `system` | | `204`; the directory and all it holds are gone |
| `GET /skills/{layer}/{skill}/{path}` | signed in; admin for a skipped `system` one | | `200`, the file's bytes, with its revision as `ETag` |
| `PUT /skills/{layer}/{skill}/{path}` | admin for `system` | the file's bytes | `204`, with the revision the file is now at as `ETag`; the file has them, in the directories the path names, made if missing |
| `PATCH /skills/{layer}/{skill}/{path}` | admin for `system` | `{"path"}` | `204`, and for a file the revision it is at as `ETag`; the file or directory is at that path in its skill, and nothing is at its old one |
| `DELETE /skills/{layer}/{skill}/{path}` | admin for `system` | | `204`; the file or directory is gone, unless it is or holds the skill's `SKILL.md` |
| `GET /accounts/{account}/skills/{skill}/{path}` | admin | | `200`, the file's bytes of the skill `{skill}` of the account named `{account}`, a skill and not one that was skipped, with its revision as `ETag` |
| `GET /instructions` | signed in | | `200`, the caller's instruction texts in order: `[{"layer", "body"}]` |
| `GET /instructions/{layer}` | signed in | | `200`, `{"body"}` |
| `PUT /instructions/{layer}` | admin for `system` | `{"body"}` | `204` |
| `DELETE /instructions/{layer}` | admin for `system` | | `204`; the layer has none |

A file `PUT`, `PATCH` or `DELETE` can name one condition:

- `If-Match: "<revision>"` requires the revision from the file's `ETag` or listing.
- `If-Match: *` requires an existing file.
- `If-None-Match: *` requires an unused path, for a create-only `PUT`.

A failed condition returns `412` `stale` and changes nothing. Without these headers there is
no precondition. A `PATCH` cannot overwrite an existing name (`409` `taken`), move a directory
into itself (`400` `request`), move a skill's `SKILL.md` or put a different file in its place.

An invalid `SKILL.md` leaves the skill unchanged. Readers, listings and session copies never
see partial uploads. Only the server's user can read or write an uploaded file. An edit
preserves the file's execute bits; new files are not executable.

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

### Personal preferences

The web client and [tethered or attached terminals](tethering.md) share your account's
preferences. Other accounts have their own, even on a shared machine. For each product in
each workspace, the server remembers the last model or delegation and mode it accepted.
The same path on two machines or registered command lines counts as two workspaces.
**Chats** has its own defaults per product, independent of any workspace.

A new draft uses those choices unless you pick others. If the model or delegation is no
longer listed, the draft tries the configured choice, the default model, then the first
entry in catalog order, skipping unlisted choices. It keeps your mode if available. If the mode is missing, the draft uses the default mode without resetting
your model or delegation. Resuming keeps the session's recorded choices instead. Batch jobs
neither read nor change preferences.

Recent models and delegations are shared across all workspaces and products, including
Chats. The picker shows only listed choices, most recent first, then the rest in catalog
order, without duplicates. For example, a model you use in Chat can move to the top of
the picker in a workspace without becoming its default.

Connected clients follow these changes as messages are accepted and root turns continued.
The last choice the server accepts wins, even if replies arrive out of order or a client
disconnects before receiving its reply. A refusal or a retry that doesn't continue the
root changes nothing. A new draft holds its model and mode while you compose or have a
picker open. If you haven't chosen any settings, the draft catches up as soon as the
message and attachments are clear and the picker is closed.

The terminal sidebar setting also applies across your account. Browser layout settings
stay in the browser. Preferences don't change your configuration or save approvals.

### Saved workspaces

You can save a directory on a [machine](#sessions-on-machines) you may use before opening
any session there. The machine resolves the path just as it does for a new session. This
requires an existing directory and an online machine. Saving a workspace creates neither a
directory nor a session. Give it a title, or use the directory name. The saved path and
title are yours alone, even on a shared machine. An admin sees only their own.
Changes appear in all your connected tabs, including changes made through the API.

You can name a directory already saved or used by one of your sessions without reaching the
host, even after a grant is withdrawn. For a [client](#clients), you can name only a root
from your own tethered sessions, not choose a new directory. Saving gives no right to open a
session there. Forgetting a workspace leaves the directory and all sessions intact. Deleting
a session leaves the saved workspace; deleting the machine or client forgets its workspaces.

#### The workspace API

Under `/api/v1`, signed in as for the [account API](#the-account-api):

| Request | Body | Answer |
| --- | --- | --- |
| `GET /workspaces` | | `200`, an array of the caller's saved workspaces, not every directory with a session |
| `PUT /workspaces` | `{"host", "path"}` and optionally `"title"` | `200`, the saved workspace with its resolved path and current title |
| `DELETE /workspaces` | `{"host", "path"}` as returned | `204`, whether or not it was saved |

For example, `PUT` with `{"host":{"machine":7},"path":"~/src","title":"Tools"}` might return
`{"host":{"machine":7},"path":"/home/alice/src","title":"Tools"}`. Use that host and exact path
for later changes. A client host looks like `{"client":8}`. Omitting `title` keeps any existing
title at the resolved path. Sending `null` or a blank title resets it to `null`, meaning the
directory name. An unavailable machine or unresolvable directory for a new path answers
`422 request`; a machine you may not use or an unknown client root answers `404 no_machine`
or `404 no_client`.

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
- is handed no MCP server but the [central](#central-mcp-servers) ones, which start nothing;
  any other is left out of the session, not shown to it as failed. A central server is reached
  from the server's process: at an address an account's own layer names, that is whatever the
  server's network reaches, as with the session's own fetches.

The [trust model](../development/trust-model.md#without-a-credential) says what bounds a
session's model.

Its skills are the system's and its account's, as the [skills](#skills-and-instruction-text)
section says, offered at their directories on the server, so a session copies a skill's files
into its scratch directory with `copy`. Its agents are given the instruction
text of both layers.

A session in the scratch place has no owner. A viewer leaving, or its connection ending, stops
nothing. After the last viewer leaves, the session closes once nothing is running and no
queued input remains. This includes messages waiting for an interrupted child, even one that
hasn't started yet. A question it asks while nobody views it waits, with no time limit, for a
viewer to connect and answer it. Resuming a closed session opens it again.

### Chat sessions

Skyhook Chat (`skyhook-chat`) is a separate product. A signed-in front end opens it only in
the server's [scratch place](#the-scratch-place), never on a machine or from a command line.
Its only mode is `chat`. Neither the system's nor the account's ordinary modes, default mode
or `max_child_depth` set these choices for Chat.

Only the system layer can set the `skyhook-chat` product document
(`/products/skyhook-chat/system/…` in the [configuration API](#the-configuration-api)).
Each omitted setting takes the Chat default:

| Setting | Default | Effect |
| --- | --- | --- |
| `capabilities` | `[read, write, network, agents, mcp]` | A list replaces the default. Only these five are accepted. Scratch restrictions still apply, including central MCP servers only. |
| `instructions` | None | Extra instructions for every Chat agent, in addition to the system and account instruction text. |
| `max_child_depth` | `1` | The session's agent may start children, but they cannot start their own. Delegation also requires `agents`. |

For example, with this product document, Chat can read and fetch, but cannot write, delegate
or use MCP servers, even if ordinary modes allow those actions:

```yaml
capabilities: [read, network]
instructions: Answer in the language the user writes in.
```

### Sessions on machines

A session on a machine is rooted on a [machine](#machines) the account may use, in a workspace
directory the account names there: an absolute path as the machine writes it, `~` for the
home directory of the user its daemon runs as (`%USERPROFILE%` on Windows), or a path under
`~/` or a relative one, which the machine resolves under that home directory, `..` included,
as it would resolve any path. The session is kept
at the absolute path the machine resolved, so it goes on naming that directory whatever later
changes on the machine. As a workspace is typed, a front end may have the machine list the
directories in the one typed so far, up to its last `/`, whose names begin with what follows
it: by name, at most 50 of them, a link to a directory among them and a hidden one only for a
name begun with `.`. The machine lists them as a new session in that directory would, as the
daemon's user, without a session, and only for whom such a session may be opened; it lists
none while it is offline or where the directory cannot be read. Its tools run on
the machine, as the daemon's user, as they would on a computer of the account's own: it runs
[scripts](#scripts-on-a-machine-or-terminal) and commands, reaches the targets its configuration
names, which connect from the machine or from their [origin](#machines-as-targets), and starts
its MCP servers there but the
[central](#central-mcp-servers) ones, which the server calls, each as its mode allows and as its [approval mode](#approval-modes) says. It is offered the configuration's own
modes, `general` included, as a terminal is, with those of its workspace's
`.skyhook/config.yaml` laid over them ([a workspace file on a
server](../configuration/overview.md#a-workspace-file-on-a-server)). Its provider logins, skills and instruction text
come from the server's layers, as for a session in the scratch place. A skill the session loads is copied onto
the machine first, into the session's own directory in the daemon's user's cache directory, so
its location is on the machine
([where skills live](instructions-and-skills.md#host-owned-skills)). The sessions of every
account that uses the machine run as that same user, so a skill an account loads on a system
machine can be read by other accounts' sessions there.

The machines an account may use are the system machines granted to it and its own; being an
admin adds none. On the display connection, a front end subscribes to the machines and clients
its account is listed ([machines and clients](#machines-and-clients)).
In the [web client](#chats-and-workspaces), a workspace names a directory on one particular
machine. If the machine goes offline, wait for it to return or choose another workspace.
A model, delegation or mode you chose stays selected if it becomes unavailable, including when
its provider signs out. Wait for it to return or choose a replacement before starting.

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
  only that the machine is no longer available to the session.
  [Update the daemon](#downloading-the-daemon) or restart it if it exited with status 2.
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
- **A session's stream is lost**: ordinary calls running on it fail. A script running on
  the daemon reconnects on a new stream and can receive those failures, even for commands
  it started itself. This keeps the same JavaScript state and repeats no call. Neither a
  daemon restart nor a server restart can restore a running script. If you cancel while
  offline, [the daemon](daemon.md) may keep working until it reconnects, even if the
  session has closed.

Like a session in the scratch place, a session on a machine has no owner. After the last viewer
leaves, it closes once nothing is running and no queued input remains. A question or approval it
asks while nobody views it waits, with no time limit, for a viewer to connect and answer it.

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
target is sent. The built-in `general` mode and the [security modes](security.md#configuration)
grant [`targets`](permissions.md#capabilities), so a session in them is given the machines as
targets. A deployment that withholds them declares a `general` of its own without `targets`, or
makes such a mode the `default_mode`, and for `skyhook-security` declares an `orchestrate`
without it.

One name is one machine in a session. A target that any layer, the file of the machine the
session is rooted on, or the session itself defines takes a machine's name in its place, and an
account's own machine comes before a system machine of the same name. A target names a machine
as its `origin`, and the machine is handed the target's settings and passwords, as an origin
is. Another account's own machine is never a target and never named.

The machines are read as a session opens and as it is resumed. A session reaches a machine by
its id, so a renamed machine is reached under its old name until the session next opens. On
reopening, an existing [machine origin](execution-targets.md#machines) follows that id under
the machine's new name, never a replacement under the old one. Every call reaches the machine afresh:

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
machine among them. Where the account's own layer, or a configuration file of the machine the
session is rooted on, its own or the workspace's, redefines one of them, or the account's own machine has the name of a
system machine among them, the system's target is left out of the session, with every target
routed through it. The session warns which targets are unavailable and why.

The account's own `bastion` is part of the session, for the account's own use. It may be
anything a target of the account's own may be, a WinRM target or one with a password of its own
among them, though the system's route through it would then not hold: the account's layer is
refused only for what is wrong with its own entries, never for a system target it leaves out,
whichever was written first. A session that
redefines such a target itself, with `target_add`, leaves the system's target out from then on,
with every target routed through it: the session updates its route warnings and no longer
lists or connects to those targets.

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
with the shims it carries. The server lists the directory once, as it starts. Every file there
named `<os>-<arch>` is a shim; hidden entries are passed over, and anything else is skipped with
a warning in the server's log. With the variable unset the server offers no shims, and a target
that needs one fails saying none is available.

### Own sessions

A [tethered command line](tethering.md) opens its product's sessions in the own place: the
session's root is the directory its terminal serves, on the user's machine, reached over that
terminal's control connection. The account's configuration is handed to it whole: its
[scripts](#scripts-on-a-machine-or-terminal), commands, targets and MCP servers, process-backed
ones included, run on that machine, but for
its [central](#central-mcp-servers) MCP servers, which
the server calls, and its calls are approved as its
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
stands fails the calls running on it, and the session's next call opens a new one.

A signed-in front end of the same account lists these sessions and can join and drive a
session running on its terminal. If the session has closed, the browser opens its saved
history read-only, even if the client is still enrolled and online. All viewers of that
opening share the read-only view. To run the session again, close those views, then resume
from a terminal of the same client and product serving the same directory. Another client,
product or directory does not list or resume it. Deleting the client leaves its sessions
available to the account to read, but they can no longer run.

### Approval modes

An attended session on a machine or in a terminal's directory starts in the
[approval mode](permissions.md#approval-policy) chosen for the draft. The default comes from
`default_approvals` in the account layer, then the system layer, then `ask`. The terminal's
own file has no say. Any viewer can switch the mode for everyone in that live session.
Switching to `allow` also approves pending calls. Reopening after unload restores the default.

A batch job opening a session runs unattended: permitted calls run without asking, regardless
of `default_approvals`. Joining an open session keeps its existing policy. Scratch sessions
have no switchable mode and reject an opening that names one.

### Where sessions are kept

A session is kept in its account's directory, `users/<id>/sessions/<session>/`: its journal,
`session.db`, and for a session in the scratch place its scratch directory, `scratch/`. A session on a machine
keeps its files in its workspace there. A backup of the server does not include
[spill files](../reference/job-output.md#spill-files) on other machines, including the
snapshots a daemon or tethered terminal keeps for script calls. Deleting an account
stops its open sessions and removes its sessions with its directory.

The server lists sessions from its own records, without opening every journal. At startup it
checks the journals of sessions left open or still awaiting their first summary. If it cannot
read one, it keeps the session, shows it closed with the last summary it has and tries again
at the next start. A listed session need not be readable by this build.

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

For a session rooted on a machine, the server also asks its daemon, if reachable and still
available to that account, to remove the session's [script snapshots](../reference/job-output.md#script-calls-on-a-connected-root).
Deletion neither waits for this nor retries it. A `204` does not mean the snapshots are gone.
Other cached output, copies of skills, a tethered terminal's cache and all workspace files,
including a product's reports, stay in place.

### Provider logins

A provider whose dialect signs in, such as `codex`, keeps its login in the layer whose entry
defines it: the system's entry's login in the system store, an account's entry's in the
account's. An account's entry of the same name as a system entry is its own entry with its own
login, so the system's login is never sent to an address the account chose. A session's
provider reads its login there and refreshes it there, and never reads the server user's own
Skyhook directory or environment. A session on a provider with no login fails, saying who signs
it in: ``"`work` is not logged in; sign it in on the server: `auth login work` from a tethered
or attached command line"`` for an account's own entry, and that an admin signs it in for the
system's.

The server signs an entry in itself and keeps the login in the entry's layer, with either of
the provider's flows. In the device flow, whoever begins the sign-in is told where to go and
the code to enter there, and the server waits for the service to accept the code. In the
browser flow, begun from a [tethered or attached command line](tethering.md#provider-logins),
the server makes the authorization and the command line opens it in a browser and catches the
browser's return on its own machine. The server checks the return against the authorization it
made and exchanges it with the service itself. A front end signed in at the [display
endpoint](#the-display-endpoint) is refused the browser flow, as the browser's return could
never reach it, and signs in with the device flow, naming the layer whose entry it signs in: its
account's own, or on an admin's sign-in the system's, even where its own layer has an entry of
the name.

`auth login` signs in the entry the account uses: its own if present, otherwise the system's.
The account is the registered client's owner when tethered or the machine's owner when
attached. Only an admin can manage a system provider's login, which serves every account's
sessions on that provider, all on one quota. Tokens never leave the server. To begin a
sign-in through the API, with the device flow:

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
no quota, as `auth status --check` does, and answers what the service made of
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

Cancelling an entry's sign-in, `DELETE …/login/attempt`, ends the sign-in under way, whose
waiter is told `"cancelled"`, and keeps the login the entry keeps. Signing an entry out forgets the login the server keeps for it and
ends its sign-in under way; the entry stays. Its sessions find no login at their next request and fail as any session on a
provider with no login does. Whoever may sign an entry in may cancel its sign-in, sign it out, and check it. A path of a layer
that defines no entry of the provider is refused `404` `no_entry`, whichever other layer defines
one: an admin signs the system's in at its own path.

One sign-in of an entry is under way at a time: beginning another replaces it. One whose code
is never entered, or whose browser never returns, ends at the sign-in's time limit, fifteen
minutes for `codex`, and the server then holds nothing of it but that it failed. A sign-in lasts only while its entry stands as it
was when the sign-in began: changing or deleting the entry ends the sign-in under way, which
keeps nothing, and forgets a failed one's reason. One begun in the instant its entry changed
ends without a login once its code is accepted. A sign-in under way when the server stops ends
with it and keeps nothing; a command line waiting for it loses its connection. A command line
waiting for its sign-in is told the outcome of that sign-in, never another's: when it was
replaced, or ended so, whatever another sign-in did since. A sign-in, its code and address
among it, and its outcome are seen only by the account whose entry it is, and for a system
entry by every admin. The login is kept only if whoever began the sign-in may still
sign the entry in when the service accepts the code: a sign-in that has ended, an admin no
longer one, or a revoked client or machine keeps nothing. The layer must define the entry
and its dialect must support sign-in. The server talks to the entry's `auth_url`
from its own network, as its sessions talk to its `base_url`. The server logs each sign-in
begun and how it ended, with the account's number, the layer and the provider, and never a
token or a code.

### The display endpoint

`GET /display` is switched to a WebSocket, which carries the display protocol a terminal's
sessions speak, in binary messages. It is served only to a sign-in, presented as a browser's
[cookie](#signing-in) or an `Authorization: Bearer` header: never in the URL. A connection
signed in by cookie follows the same origin rule as a change by cookie: the server checks
`Origin` only when `SKYHOOK_PUBLIC_URL` is set. A failed origin check, a missing sign-in or a
request for no WebSocket is refused as the [API](#refusals) refuses it, and nothing it sends
is read.

A tethered command line's display connection is `/link/display`, which its key admits by the
link's handshake, as its control connection is, with no sign-in. It carries the same protocol,
and says first which of the client's terminals it is and which directory that terminal serves.
Each of its calls is admitted only while the client is enrolled, and revoking the client or
deleting its account drops it. A command line's own sessions are those its client
rooted in that directory.

A command line attached through the key of one of an account's own machines opens its own
display connection at `/link/display`, which the machine's key admits, and says first only the
product whose sessions it opens. It is the command line's one connection: it roots nothing. It
is offered its product on that machine, lists, resumes and drafts the product's sessions rooted
there, its directory's among them by the list's filter, and opens new ones there; any other
session is answered as one that is not the account's, any other machine as one the account may
not use. Like a tethered command line it reads the configuration and skills its sessions
launch with and manages [provider logins](#provider-logins). It cannot subscribe to accounts,
configuration or hosts. Each of its calls is admitted only while the machine is enrolled.
Revoking the machine ends it once the sessions rooted there have ended, told the machine was
revoked; the daemon stopping in order ends it alike, told the machine's daemon stopped; deleting
the account drops it. Signing out everywhere or changing the account's password ends nothing of
it: only revoking the machine does.

The same display connection reads and updates [personal preferences](#personal-preferences).
A command line can read the account's recent choices and change its terminal sidebar
setting. The server saves choices when a session accepts a message or root continuation,
using that session's product and workspace.

The display connection lists products by where the front end can open them: scratch or
machines for a signed-in front end, its own product and directory for a tethered terminal,
and its own product and machine for an attached command line. A draft specifies the product,
place, workspace if known, attendance and blocked capabilities. A product can be listed even
if it cannot launch. An invalid configuration, including a workspace file error, refuses the
draft with the same diagnostics as opening the session.

A valid draft lists modes and grants, MCP servers and defaults, and models with their
provider, name, wire model, context size and image support. Only providers defined by the
account disclose their API address and codec. No credentials or system configuration bodies
are sent. Pickers omit models and delegations that run on signed-out providers. A terminal
can still name one explicitly, but its first request fails without a login. Without a listed
[remembered choice](#personal-preferences), the form preselects the configured choice if
listed, then the default model if listed, then the first listed choice, or nothing if none is listed.

Viewers see the session's catalog as it was at opening, its attendance and its session and
product warnings. The connection
subscribes to the configuration its account runs its sessions with: it is sent each entry the
account reads (to an admin, beside each entry of its own the system's that it takes the place
of, and with each [central MCP server](#central-mcp-servers) of the system's whom it is granted
to), and of the shared configuration each provider login, instruction text and skill
directory it reads (to an admin, each other account's instruction text too, and its skills
where the connection asks for them), then each of those that changes, a skill only as the API changes it, and a
draft's catalog again whenever a change, a sign-in or a sign-out among them, makes it another. Its session list, and the machines and clients it
lists as `GET /machines` and `GET /clients` list them, it subscribes to: it is sent them, and
then each row as it changes. The front end lists the
account's sessions, each with its product and where it is rooted: the scratch place; a
machine, by id and by name while the account may use it, and the workspace there; a command
line, by id and name, and the directory its terminal served; or a machine or command line
that was deleted. It opens a new one, and resumes
or joins one of its own: two connections of one account viewing one session are two viewers
of it, each shown what the session asks, and the first answer to arrive is the session's.

Of the sessions it lists, and of no other, a front end also reads, without opening them: live
changes of turn state and outstanding approvals and questions; each one's accounting, as
`stats` reports it; a product's page of its sessions among them, such as the security
product's runs; and one session's page, such as a run's Research page. A tethered
command line's listing is its own sessions in its directory, so it reads nothing of a session
another client, or the same client in another directory, rooted; an attached one's is its
product's sessions on its machine, in every directory. A front end also reads the
configuration its account's sessions of a product it opens run with, as one YAML document in
which each
entry the system's layer defines is shown as its sessions run with it, and each value it
defines is named with no value, which is all a user may read of the system's layer.

The server sends messages in frames of at most 64 KiB, within the message limits of common
reverse proxies, whatever size a message is: a prompt carries several files and images, each of
the size a session admits. One message is at most 256 MiB: the command line refuses a prompt
whose attachments come to more before sending it, saying so, and its connection and other
sessions carry on; send fewer or smaller attachments. The server reads frames of at most 1 MiB,
and pings the client every 15 seconds; a connection on which it hears nothing for 40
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

## The web client

Open the [configured public URL](#running-it) in a browser to sign in, or any address that
reaches the server if none is set. Every `GET` of a path that is not one of the server's own
(`/api/`, `/link/`,
`/display`, `/download/`, `/sign-in/oidc`, `/healthz`, `/assets/` and `/favicon.ico`) answers
the client's page,
and the files it loads are under `/assets/`, named by the build they belong to. The client is
part of a release server's program: it needs no files beside it, and it loads nothing from
anywhere but the server. The page tells the browser so: it is served with a content security
policy that
lets it load scripts, styles and fonts, and connect, only to the server's own origin, and show
images only from there or from data the page holds.

An image in a session's conversation shows the file its address names on the session's
machine, by a path, absolute or in the workspace, or a `file:` address of no host or
`localhost`; a `data:` image shows itself; any other address, such as an `https` one, stays a
link to it.

The page's files are kept by the browser for good, since another build's are under other
names; the page itself is asked for again each time it loads. A page left open across an
upgrade normally reloads the server's build on its next connection. It does so at most
once a minute until it connects. If you have unfinished drafts or edits, the tab already
tried to reload within the minute, or the browser cannot store the reload time, the tab
stays disconnected. Copy any work you want to keep before choosing **Reload**.

Navigating away from the web client closes the connection and releases any message you
were editing in the queue. Switching tabs does not. When you load or refresh the page,
return with Back or Forward, or lose the connection, the page checks straight away
whether you are signed in. As soon as the server confirms it, the page refreshes your
role and nickname and tries to connect. After a failed attempt, the page waits half a
second before trying again. The wait doubles with each failure up to 30 seconds, even
in the foreground.

A browser that is not signed in is shown the sign-in screen, with the ways the server offers:
single sign-on through the [OIDC provider](#signing-in-with-oidc), a password, or both. A
single sign-on that does not sign the browser in returns to the screen saying why. Under
`/docs` it is shown this documentation instead, with a link to sign in.

### Chats and workspaces

Select **Chats** or a workspace in the sidebar. If it has sessions, you return to the last
one you visited there in this tab, or the most recent one on your first visit. On a narrow
screen, **Show sidebar** opens the sidebar over the page. **Workspaces**, **Settings** and
**Docs** leave neither Chats nor a workspace selected.

Use the browser's Back and Forward buttons to retrace visits made by clicking or using
shortcuts. In a new session draft, you can also go back to the previous workspace or
product without losing the message or attachments. Selecting the current session or
draft again focuses its message box without adding another visit.

**Workspaces** lists your saved directories alongside every directory your sessions use,
including those on [tethered clients](#own-sessions). Each row shows the host and full path.
Sessions without a host, including those whose machine or client was deleted, appear in the
sidebar under **Other sessions**.

To save a directory before starting a session there, choose **Workspaces → New workspace**.
Pick an online machine, enter the directory and choose **Save workspace**. The server keeps
saved directories and optional titles for your account. By default, `/srv/site` appears as
**site**. If two machines have that path, you could name one workspace “Staging” and the
other “Production”. Use **Edit** to set or clear a title. For a workspace with no sessions,
**Forget workspace** removes the entry from your account without touching the files.

In **Chats**, choose **New chat** to start a [chat](#chat-sessions). In a workspace,
**New session** opens a draft for the current product. The arrow beside it lists only
the other available products. Choose one to open its draft immediately in the same
workspace.

To switch workspaces in the draft, choose a saved workspace or one your sessions
already use. To work in another directory, choose **New workspace**
and save it from the draft. Selecting or saving a workspace keeps your message,
attachments and explicit choices. [Defaults](#personal-preferences) follow the workspace.
If a link names an unknown workspace, choose a workspace before starting. Start
sessions on a tethered client from its command line.

In the draft, the product beside **New session** lists the other products you can use.
Choosing one switches the draft immediately, keeping the workspace, message and
attachments but resetting product-specific choices. Choose the model or delegation and
mode in the message box, just as in an open session. Where available, use **Approvals**
in the header to set the starting policy. Review the mode's capabilities and the
delegation's child models, choose MCP servers and fill in any product-specific scope
before sending.

Chats and each workspace have separate lists in the sidebar:

- **Needs you** shows only the chats or sessions here with unanswered questions or
  approvals. Badges on Chats and other workspaces show how many need you elsewhere.
- **Pin** moves a row from **Recent** to **Pinned**. The browser remembers pins for your
  account.
- **History** searches titles and first prompts within the current workspace or Chats.
  You can filter by state, sort and select rows to delete on any screen. Copy the address
  to return to that workspace, including on a tethered client, or to **Other sessions**.
  Opening `/sessions` without a workspace takes you to the last one you visited in this tab
  if it is still listed, otherwise the first one. A link to a workspace that is no longer
  listed shows it as unavailable instead.

Under **Settings → Account → Defaults**, set your model, delegation, approvals and
delegation depth. Choose **Shared** or clear the depth to inherit the server setting.
Admins set the server-wide values under **Settings → Configuration → Defaults**, where
only shared models and delegations are offered.

Under **Settings → Account → Notifications**, choose which desktop notifications to receive
in this browser. While the page is connected, notifications cover all your active sessions,
including those in other workspaces. **Needs you** reports new approvals or
questions. If the turn fails or finishes at the same time, you get **Needs you** if enabled,
otherwise **Turn failed** or **Turn finished** if enabled. Reconnecting does not replay missed
notifications. Select a notification to open its session.

### Keyboard shortcuts

Press `Ctrl+X`, release it, then press the second key. For example, `Ctrl+X` then `G`
opens the workspace switcher. With text selected, `Ctrl+X` still cuts it.

| After `Ctrl+X` | Action where available |
| --- | --- |
| `G` | Switch workspace or go to Chats. |
| `S` | Switch chat or session in the current list. |
| `N` | Start a new chat or session here. |
| `R` | Expand **Needs you** and focus the first item. |
| `B` | Show or hide the sidebar. |
| `A` | Choose an agent and open its conversation. |
| `↑`, `↓` | Cycle through agents. |
| `←`, `→` | Cycle through workbench tabs, across both panes from the last tab used. |
| `M` | Choose a model or delegation. |
| `P` | Choose a mode. |
| `V` | Choose the session's [approval mode](#approval-modes). |

Keyboard shortcuts open switchers in the centre of the main view. Clicking a button opens
its switcher beside it. Type to search, for example by machine or path in the workspace
switcher, or by name or target in the agent switcher. Move with `↑` and `↓`, then press
`Enter` to choose or `Esc` to cancel. `Home` and `End` go to the first and last matches;
`Page Up` and `Page Down` move a page at a time. The highlight follows your choice if
activity reorders the list. A new search highlights the first match. Clearing the search
returns to the current item if it is listed.

### The workbench

Chats open at full width. Other sessions open side by side where there is room: Conversation,
Requests and Jobs on the left, Agents, Files, Changes and the product's own views on the right.
In a single pane, all these tabs share one strip, with Agents beside Conversation. The view
toggle remembers the width of chats and the layout of other sessions separately in this browser.
A narrow screen shows a single pane without changing that choice.

In **Files**, use **New file** or **New folder** above the tree to add to the workspace
root, or use the same actions on a folder. Choose **Rename** on a file or folder to give it
a new name. Press `Enter` to accept a name or `Escape` to cancel. Open tabs and unsaved
edits follow a rename, including those inside a renamed folder. Confirming **Delete**
removes the file or the entire folder, including unsaved edits. Use **Find a file** to
search by name and **Hidden files** to include names beginning with a dot.

In **Files** and **Settings → Skills**, use **Save** (`Ctrl+S` or `Cmd+S` in the editor)
for the current file. **Revert** discards your edits. If the file changed elsewhere,
**Reload** takes that version and **Overwrite** replaces it with your edits.

The tree marks Git changes with **A** (added), **U** (untracked), **M** (modified) or
**D** (deleted). A dot marks unsaved edits separately. Folders show changes inside them
even when collapsed, with **M** for a mix of Git changes.

**Changes** compares the current files in your workspace with the last Git commit (`HEAD`),
including changes made outside the session. Select a file to jump to its diff, switch between
**Unified** and **Side by side**, or choose **Open** to view the file in **Files**. Outside
a Git repository, the tab says “Not in a repository.”

The file count, tree marks and open editors stay up to date while **Changes** is hidden.
The full diff refreshes when you bring the tab into view. If the root disconnects, you
can still see the last diff the tab displayed. It may be older than the count, and if
you haven't opened the tab yet, the diff waits for reconnection.

**Files** directory listings and **Changes** diffs use the repository's Git index. Split
indexes (`core.splitIndex`) are **unsupported**. If you see “a split index, whose shared index
is not read”, Skyhook cannot show those views for that repository. This does not mean the
index is corrupt.

**Agents** shows the whole session as a tree, including finished agents. Select a row to see
that agent's live todos, running jobs, brief and details. Its conversation, requests and jobs
follow the selection, keeping your place in each agent's history. Select a running agent job
to inspect its child without leaving the current tab. The totals, scope and grants of the
session stay with the tree, whichever agent you select. A failed agent's row, there and in the
agent switcher, gives the kind of failure and the provider's message; hover over a long one to
read it all. The agent call that started it shows the message too when opened. The calling
agent is told only the kind of failure.

The circles in the tree and agent switcher show how much of each agent's context window
is in use, not its total input over the session. In the bottom bar, the circle follows the
agent you're viewing, while usage totals stay with the root. Hover over the circle for
token counts or see **Usage and context** in **Agents**. A dash means there's no percentage
available.

In **Environment**, root previews which MCP servers sending in the selected mode would add
or remove. A child shows the servers its current mode grants.

**Requests** and **Jobs** load more rows as you scroll down, in the selected sort order.
If loading fails, select **Retry loading** at the end of the table.

**Requests** numbers the selected agent's **Agent** and **Compaction** requests together.
A request is **Pending** before its first attempt and **Receiving** during an attempt.
**Retrying** names the next attempt. Open a request to see retries and failures, including a
failure before any attempt started.

**Jobs** keeps a script's calls visible below it in the order the session records them. Indented
tool names show which script made each call. In Jobs and the conversation, scroll to
see more of a script's calls. If loading fails, you can retry there. Sorting, paging and
the counts on **All** and **Running** go by top-level jobs, keeping each family together.
**Running** shows running or waiting jobs and the scripts above them, even if a script has
already finished. A job waiting for approval counts as running if its timer has started,
as it can on restart. **Time** compares elapsed and finished durations. Jobs that haven't
started come first in ascending order and last in descending order.
Timers keep ticking, but the order stays put between updates.

Opening warnings stay above the root conversation as you scroll. **Dismiss warnings**
hides those messages for this visit, but new warnings still appear.

In Conversation and Chat, your messages appear on the right under **You**. When you
inspect a child, its brief and later messages from its parent appear there under **Parent**.
The agent's replies appear on the left.

An agent's reasoning starts open in **Conversation** and folded in **Chat**. Chat shows
steps as they happen, then groups finished steps under a summary. Open it to review the
steps. A single line of reasoning stays in the conversation. A script stays visible while
its calls are running. When Chat shows a question or approval on a card, only that call
moves out of the conversation, not the other calls made alongside it.

Each tool call in Conversation and Chat shows its status, with a green tick for success.
Open a call there or in Jobs to see the same details, including its arguments and output.
Both views follow the same live output. **Show all of it** expands a long field only
where you open it. A command's exit code or signal appears in its output, separate from
the job's state. To stop a job, choose **Cancel job** and confirm.

A script's calls stay visible, indented beneath its row. Open the script to inspect its
source and output without closing any of its calls. Select a call to see its output. For
[snapshots kept on the root](../reference/job-output.md#script-calls-on-a-connected-root),
the preview can show only what the server kept if the root is unreachable. If the return
value is the only field in a script's result, you see the value directly. JSON copies keep
the original result.

Structured data appears as an outline, including objects and arrays read from `.json`
files. Hover over a row to trace its path. Open a branch to see more than its preview,
or choose **Show … more** for the rest of a long array. Array indices start at zero.
With a row focused, `↑` and `↓` move between visible rows, `Home` and `End` to the first
and last. `←` folds a branch or moves to its parent; `→` opens it or moves to its first child.

The copy icon beside **Arguments** or **Output** copies the data the browser received
as JSON, including preview and truncation information but not additional pages you open.
A code block's icon copies just its contents. The icon below a reply copies the whole
response as Markdown.

Consecutive job events share a collapsed row in the receiving agent's conversation.
Expand it to read the messages, questions, results and errors in delivery order. Each event
shows what the agent received at the time, even if the job has run again since.
**Input requested** marks a question even after it has been answered. The copy icon
beside an event copies its original data as JSON, including any preview information.

A compaction shows as a collapsed row naming what triggered it. Expand it to read what its
checkpoint holds: each section of the summary that has entries, titled with how many and
rendered as Markdown, then the reconciled todos with their statuses, the jobs handed over,
the host work under way and the messages retained.

Before its next request, the root agent receives a list of paths changed in **Files**,
including deleted files and folders. Each path counts once. For example, renaming a
folder shows **Changed 2 paths** for its old and new names. These changes alone don't
start a turn.

Fold a branch with its chevron without changing the selection. In the tree, `↑` and `↓` move
between visible agents, `Home` and `End` to the first and last. `←` folds a branch or moves to
the parent; `→` opens a branch or moves to its first child. `Enter` shows the conversation.

Switching sessions in the same signed-in tab keeps each session's selected agent, unsent
message and attachments, model and mode picks, and unsaved file edits. Saving an edit still
checks the file against the version you read. Reloading the page, signing out or
reconnecting as another account discards this local work.

In **Files**, edits preserve existing LF and CRLF line endings, even within a mixed file.
New breaks follow the first ending in the file, or use LF if it has none. The file tree and
**Changes** show changes to line endings alone. A hunk with different endings labels them
`[LF]` and `[CRLF]`; `[no newline]` marks an unterminated last line.

### Messages and approvals

Choose the model or delegation and mode in the message box. If a recorded or picked
choice is unavailable on reopening, restore or replace it before sending or continuing.
A missing mode stays visible by name and is marked **unavailable**. If the mode
now grants more capabilities, select it again to accept them or choose another.
**Choose mode** also appears in Chat when you need to accept a change to its only mode.

For sessions with an [approval mode](#approval-modes), use **Approvals** in the session
header. This choice applies to all viewers, not just the message you're writing. **Allow**
approves all pending requests and skips future approval prompts until the session unloads
or you switch back to **Ask**.

The message box sends to the root. Inspecting a child hides the box. Choose **Back to root**
to return to your draft and attachments.

Wait for files you chose or pasted to finish loading before sending or saving. A file error
appears with the message you were writing. Choosing another file clears that error without
hiding why a send or queue change failed.

While the root is busy, messages queue for its next model request. If the agent replies
while a message waits, the conversation shows above the message the note the model is given
with it, as the [terminal](terminal-interface.md#conversation-and-inspector) does. Sending a message or
switching models or delegations during a retry countdown interrupts the wait. **Continue** resumes
a stopped turn with the available messages, using your draft’s model and mode, not an
unfinished edit’s. Look above the message box or in the session menu.

Expand a preview to read the full message. In chat or the workbench you can remove a waiting
message or choose **Edit**. This sets aside your draft, attachments and choices. The message's
batch and all later messages wait across all viewers. **Interrupt** stays available. Choosing
a model or mode while editing changes only that message. **Save** replaces it in place.
**Cancel edit** keeps the original. **Remove** takes it out of the queue without first
releasing it for delivery. All three bring your draft back.

Leaving the session or disconnecting during an unfinished edit releases the original and
keeps your changes under **Not sent** once any attachment reads finish. If you already
pressed **Save**, **Cancel edit** or **Remove**, switching sessions lets it finish. Only a
failed save brings the replacement back under **Not sent**.
**Restore** brings an unsent message back into the box without merging it with your draft.

Questions and approvals belong to the whole session. They appear above the message box in the
agent pane. **Needs you** brings them back, including questions you dismissed, and opens
**Conversation** if the agent pane is hidden. On a phone they open in a sheet over the current
tab instead. Sending a message leaves all questions and approvals open.

No answer starts selected, even when marked **Recommended**. Pick a suggestion (or several
when offered), or type your own answer. Text beside a selection is a comment. Press a
suggestion again to clear it. Choose **Review all** at any time, even on a phone.
**Send answers** sends every complete batch and leaves the others open.

### Managing machines and skills

Open **Settings → Machines** to find a machine or tethered client. Choose
**Connect a machine** for the enrolment token and daemon installation commands. An admin
can enrol a system machine instead of a personal one. Once the machine appears, check its
key against the one the daemon printed.

Select a machine to see its connection, load and your sessions by directory. Use
**New session** to choose a workspace or save a new one with this machine preselected.
For machines you manage, change **Name**, **Starts in** or **Target** (visibility as a
target), then choose **Save**. You can also configure targets and
[MCP servers](#mcp-servers-per-machine) here.

On a system machine, an admin can add an account name under **Granted to**, including
their own. Grants take effect without **Save**. Removing an account and confirming
**Withdraw** stops that account's sessions on the machine. See [Machines](#machines) for
what access a grant gives. To retire a machine or client, choose **Revoke**, then **Delete**
to remove it from the list.

Under **Settings → Skills**, select a [skill](#skills-and-instruction-text) or choose
**Add a skill**. Search the file explorer, resize it by dragging the divider or open it
with **Files** on a narrow screen. Open `SKILL.md` and supporting files in separate tabs,
even across skills. Use the explorer to add, rename or delete files and folders.

A mark on a tab indicates unsaved changes. [Saving and reverting](#the-workbench) work
as in Files. Closing a tab doesn't discard edits: reopen the file in the explorer while
still in Skills to pick up where you left off.

## Refusals

A request that is not served answers `{"error", "message"}`, where `error` is one of the
following; a refused configuration change also carries
[`diagnostics`](#the-configuration-api).

| Status | `error` | When |
| --- | --- | --- |
| `401` | `signed_out` | No sign-in was presented, or it has ended. |
| `401` | `credentials` | `sign-in` with a wrong name or password. |
| `403` | `cross_origin` | A change or display connection signed in by cookie lacks the origin required by `SKYHOOK_PUBLIC_URL`. |
| `403` | `not_admin` | Only an admin does this. |
| `403` | `current_password` | `current` is not the account's password. |
| `403` | `no_passwords` | The server signs in through [OIDC alone](#oidc-alone): no password signs in or is set. |
| `403` | `no_local_accounts` | The server signs in through [OIDC alone](#oidc-alone): an account is made by its holder's first sign-in. |
| `404` | `no_route` | The server serves nothing at the path. |
| `404` | `no_account`, `no_sign_in`, `no_machine`, `no_client`, `no_session` | The path names none, or none that the caller may act on. |
| `404` | `no_daemon` | The server has no daemon binary for the platform. |
| `404` | `unhosted` | The server hosts no product of that name; the message names those it does. |
| `404` | `no_entry` | The layer has no such entry or value to delete, or no such provider to sign in. |
| `404` | `no_skill`, `no_skill_file`, `no_instructions` | The layer has no such skill, the skill no such file, or the layer no instruction text. |
| `405` | `no_method` | The server serves the path, but not by the request's method; `Allow` names those it does. |
| `409` | `name_taken`, `oneself`, `last_admin` | The account exists already, or the [machine name](#machine-names) is taken; it is the caller's own; it is the last admin. |
| `409` | `enrolled` | The machine or client to delete is enrolled; revoke it first. |
| `409` | `oidc_account` | A password for an OIDC account, which is signed in to through OIDC alone. |
| `409` | `keyed_provider` | The provider's dialect takes an `api_key` and signs nothing in. |
| `409` | `login_replaced` | Another sign-in of the entry began, or the entry changed, before this one showed its code. |
| `409` | `taken` | A [skill's file](#the-skills-api) is moved or renamed to a path or a name that is there. |
| `412` | `stale` | A [configuration row](#the-configuration-api) or a [skill's file](#the-skills-api) a save names is not as the save read it. |
| `400`, `413`, `415`, `422` | `request` | The path or the body cannot be read as what the request takes, is larger than the route takes, names a value as an entry or a section of entries as a value, renames a value, writes a machine's row no machine holds or a product's settings by machine, or sets in an account's layer settings only the system layer sets; a skill's path leads outside it, or names a directory or nothing a file can be put at; a WebSocket endpoint is asked for no WebSocket; or a new [workspace](#saved-workspaces) cannot be resolved. |
| `413` | `too_large` | The instruction text would be larger than 1 MiB. |
| `422` | `invalid_config` | The configuration the change would make is refused, or the provider entry to sign in is not one a session could use. |
| `422` | `invalid_skill` | The `SKILL.md` would not be read as one, or is the skill's own to delete; the message says why. |
| `500` | `internal` | The server failed; its log says how. |
| `502` | `login_failed` | The provider's service refused to begin a sign-in, or could not be asked; the message says why. |

A browser that `/sign-in/oidc` or its callback does not sign in is sent to the root of the
public URL with one of these as `sign_in` in the query, and no status or message:

| `sign_in` | When |
| --- | --- |
| `no_oidc` | The server has no OIDC provider. |
| `oidc_flow` | The provider's answer is to no sign-in in progress in this browser: it was answered already, began over ten minutes ago, or began in another browser. |
| `oidc_denied` | The provider did not sign anybody in. |
| `oidc_unverified` | The provider's ID token did not verify: another issuer's or client's, expired, of another sign-in, or not signed by the provider. |
| `oidc_unnamed` | The provider's claims give no name an account can have. |
| `name_taken` | The name the provider's claims give is another account's. |
| `oidc_provider` | The OIDC provider could not be asked, or answered with something unusable. |
| `internal` | The server failed; its log says how. |
