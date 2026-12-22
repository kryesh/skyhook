# Command-line reference

```text
skyhook [OPTIONS]
skyhook batch [OPTIONS] <--prompt TEXT|--script PATH>
skyhook auth <login|status> <PROVIDER> [OPTIONS]
skyhook dump [config|skills] [OPTIONS]
skyhook stats <SESSION_ID|--list> [OPTIONS]
skyhook register [--config PATH]
```

Run `skyhook --help`, `skyhook --version`, or `skyhook <subcommand> --help` for the installed
binary's command help. `skyhook` itself requires an interactive terminal; `batch`, `dump` and
`stats` do not.

The session itself and every subcommand but `register` take one option more:

| Option | Meaning |
| --- | --- |
| `--attach FILE` | Attach to the server of the daemon whose file this is, through that daemon's key, whatever the configuration says; see [how the command line runs](../configuration/overview.md#how-the-command-line-runs). It follows a subcommand's name, as `--config` does. A path where there is no file, one that is not a regular file, a file no running daemon holds, and one whose key is not its owner's alone each stop the command, saying why. |

## Session options

| Option | Meaning |
| --- | --- |
| `-c, --config PATH` | Use only this file (YAML regardless of suffix); disable user/workspace config searching and merging. |
| `-w, --workspace PATH` | Set the workspace base directory (default `.`). A directory whose path, once resolved, is not valid UTF-8 is refused before anything starts. |
| `--resume SESSION_ID` | Reopen a saved session. |
| `-m, --model PROVIDER/MODEL` | Choose a configured model for a new session, named by its provider and model keys; one that is not configured stops the command before anything runs. With `--resume`, the session switches to it before anything runs, including a `--prompt` or `--script`. Otherwise a resumed session keeps its recorded model. A session resumed with `--model` while its root is in the middle of a turn, as a tethered terminal can join one, opens at once and switches with the next work its root takes, not when that turn ends: a `--prompt` runs on the named model, and a `--script` is refused while the turn runs. |
| `--delegation NAME` | Choose a configured [delegation](../configuration/delegations.md) for a new session: its model for the root, and its models for agents' children. Mutually exclusive with `--model`, and otherwise like it: one that is not offered stops the command before anything runs, and with `--resume` the session switches to it before anything runs. |
| `-p, --prompt TEXT` | Submit an initial user message. |
| `-s, --script PATH` | Run a JavaScript workflow. Mutually exclusive with `--prompt`. |
| `--image PATH` | Attach an image to the initial prompt; repeat for multiple images. The CLI reads a regular file on your machine, inside or outside the workspace. Relative paths start at the workspace. The file must decode as PNG, JPEG, GIF or WebP within the [image limits](../configuration/providers-and-models.md#image-limits). Requires `--prompt`, conflicts with `--script`. |
| `--block-capabilities LIST` | Create the new session blocking these comma-separated capabilities: they are removed from every mode, for its root and every child agent, and no agent of it is granted one. They are the session's: resuming it, from any front end, keeps them, so the option is not accepted with `--resume`. It takes the names a mode's `capabilities` may list, the product's own declared ones among them, and never `interactive` or what the product's root cannot run without (for `skyhook-security`, see its [guide](../guide/security.md)). `--block-capabilities=` blocks none. |
| `--mode NAME` | Start a new session in this configured [mode](../guide/permissions.md#modes). With `--resume`, the next prompt switches the session to it, so `--resume --script` cannot take `--mode`. A mode the session does not offer stops the command before any `--prompt` or `--script` runs. |
| `-h, --help` | Print command help. |
| `-V, --version` | Print the version. |

An initial prompt or script runs in the terminal interface, which remains open afterward. If
the session cannot start, or you interrupt before it has, the prompt stays queued for `/resume`,
but the script is not run; run the command again to retry it.
Startup without initial input opens an empty draft; no session is created until a message or
script is submitted. These options belong to session execution only: a subcommand accepts
just its own options, after its name.

For a new interactive session the model, delegation and mode options override your
[last accepted choices](../guide/terminal-interface.md#model-selection-and-ui-state) for
this product in this workspace. The terminal uses your local preferences when standalone
and your server account's when tethered or attached. `--resume` uses the session's recorded
choices instead of preferences.

## Batch

`skyhook batch` runs exactly one prompt or script without a terminal, then exits. It takes the
session options above except that `--prompt` or `--script` is required. A new batch session
uses configured defaults for omitted choices. Batch never reads or changes local or server
preferences. On resume, use `--model` or `--delegation` to replace an unavailable selection.
If the mode needs [reselection](../guide/permissions.md#modes), resume with a prompt and
`--mode` before running a script.

Stdout contains only the session ID and newline, flushed before execution; results remain in
session logs. See the [headless guide](../guide/headless.md) for completion, errors, shutdown,
signals, and interaction restrictions.

Policy capability names are `read`, `write`, `exec`, `network`, `targets`,
`agents`, and `mcp`. The terminal supplies `interactive`; a session a batch job opens never
has it. See
[permissions](../guide/permissions.md) for resolution and limitations.

## Dump

`skyhook dump` defaults to `skyhook dump config`. The only selectors are **`config`** and
**`skills`**; unknown selectors are errors.

| Option | Meaning |
| --- | --- |
| `-w, --workspace PATH` | Workspace whose configuration or skills to inspect (default `.`). |
| `-c, --config PATH` | `config` only: use only this file (YAML regardless of suffix), with no user/workspace merging. |

```sh
skyhook dump                          # Resolved effective YAML
skyhook dump config > effective.yaml
skyhook dump config --workspace /path/to/project
skyhook dump config --config ./standalone.yaml
skyhook dump skills --workspace /path/to/project
```

Both modes are inspection-only: they do not start a session, run provider credential commands,
connect to MCP servers, access the network, or execute skill assets. API credentials are not
required. `dump skills` rejects `--config` as irrelevant.

### Configuration dump

The config dump writes the resolved effective configuration as YAML to **stdout**. It follows
normal [file selection and layering](../configuration/overview.md#file-selection-and-layering),
including explicit-file-only behavior for `--config`, and includes defaults (such as the
built-in `general` mode). Source paths and diagnostics go to **stderr**,
so redirected stdout remains YAML. It exits with status **0** when a valid config can be produced,
and **nonzero** otherwise; it does not require provider credentials to validate configuration.

The dump includes literal values stored in configuration, such as a literal `api_key` or header
value and MCP environment entries; treat its output as potentially sensitive. Environment-backed
values are not expanded and credential commands are not executed. Diagnostic control characters
are escaped for safe terminal display.

On a [tethered command line](../guide/tethering.md#reports-and-inspection), the dump shows
the server configuration for your account, including defaults and workspace modes and
targets, but not the workspace's MCP servers. System entries have limited detail; literal
credentials and MCP environment values are masked. The command takes no product option
there. The skills dump lists system and account skills by layer beneath the workspace's own.

### Skills dump

The skills dump uses the same skill discovery as a session, independently of model configuration.
It works without a model config or API credentials. The output is a tree of
winning skills (after name precedence), including each source path, effective summary, complete
YAML frontmatter, and nested assets in sorted order. Symlinks are marked and not followed;
asset contents are not executed.

Skill parse and asset traversal errors go to **stderr**, while valid skills are still listed on
**stdout**. Exit status is **0** when discovery and asset inspection succeed, or **nonzero** if
errors were reported, even if stdout contains some valid skills. This does not change skill
search locations: `~/.agents/skills` plus `.agents/skills` along workspace ancestry. See
[instructions and skills](../guide/instructions-and-skills.md).

## Stats

`skyhook stats SESSION_ID` reads a saved session and reports where its tokens went,
how its model requests ended, what each agent delegated, and which tools it called. Like
`--resume`, it finds the session in the selected workspace's history
(`<workspace>/.skyhook/sessions` when standalone). Local statistics need no provider, credentials
or terminal. [Configuration discovery](../configuration/overview.md#how-the-command-line-runs)
still runs. The command can read a session another process still has open. Skyhook products
share this history, but each binary reports only its own product's sessions. All report
formats identify the creating host.

| Option | Meaning |
| --- | --- |
| `-l, --list` | List the workspace's sessions, newest first, instead of reporting one; takes no `--format`. |
| `-w, --workspace PATH` | Workspace whose session history holds the session (default `.`). |
| `-f, --format markdown\|tree\|json` | Machine-readable output; omitted, the tables are rendered for reading. |

```sh
skyhook stats 94e934f0ee9c1e314c27d91977919462
skyhook stats 94e934f0ee9c1e314c27d91977919462 --format tree
skyhook stats 94e934f0ee9c1e314c27d91977919462 --format json | jq '.agents[].tools'
skyhook stats --list
```

Without `--format`, the report is a session header (initial prompt, start time, duration, request and
token totals) followed by aligned tables: one row per agent (path, model, completed/requested
model calls, tool calls, input, cached, cache-written, and output tokens, duration) with a total
row, then totals per model and per tool.

- **`markdown`** prints that document as Markdown headings and tables.
- **`tree`** lists the agents as `tree` would, each line carrying that agent's figures, followed
  by a one-line total.
- **`json`** writes one JSON document with every figure: per agent, its outcome (a failure
  as `{"kind", "provider", "message"}`, with `provider` only for a provider failure), start and
  final finish times (a resumed child counts only its last completion),
  usage, request counts (requested, completed, failed, interrupted, attempts), compactions, jobs
  created by role, and calls, errors, and unanswered calls per tool; plus per-model and
  per-tool totals and the session totals.

`--list` prints one row per session: id, host, start time, the initial prompt's first 60 characters,
and the same totals as a report's total row. It includes sessions in supported older formats
but leaves out other products' sessions and unsupported formats. Statistics never upgrade a
session. A report by id requires the current format:
[reopen an older session](../guide/sessions-and-context.md#session-lifecycle) before asking
for its full report.

Agent paths are built from names like directories: the root agent is `/`, and an agent named
`bar` spawned by `/foo` is `/foo/bar`; a later sibling with the same name is `/foo/bar#2`.
Names come from the job that spawned the agent. Model call counts
cover agent turns only, while token figures include compaction requests.

On a [tethered command line](../guide/tethering.md#reports-and-inspection) the server reports,
on the sessions this command line rooted in the selected workspace, in the same formats; a
session it did not root there is refused, and `--list` lists those it can read. On one
[attached to a daemon's server](../guide/tethering.md#attached-to-a-daemons-server) it reports
on the product's sessions rooted on the daemon's machine.

## Security runs

`skyhook-security runs` lists [security runs](../guide/security.md#runs-and-sessions) in the
selected workspace, oldest first. Each row shows the session ID, creation time and finding count.
`skyhook-security runs SESSION` prints the [report](../guide/security.md#the-report) for that
session. Neither command needs a configured model. Both can read sessions that another process
has open.

| Option | Meaning |
| --- | --- |
| `-w, --workspace PATH` | Select the workspace (default `.`). |
| `-f, --format markdown\|json` | Print the report as Markdown (default) or JSON. |
| `-o, --output DIR` | [Export the report](../guide/security.md#sharing-it) as HTML, Markdown and JSON in a new or empty directory. Prints the path to `index.html`. Cannot be combined with `--format`. |

```sh
skyhook-security runs
skyhook-security runs 94e934f0ee9c1e314c27d91977919462 > report.md
skyhook-security runs 94e934f0ee9c1e314c27d91977919462 -f json | jq '.findings[].title'
skyhook-security runs 94e934f0ee9c1e314c27d91977919462 -o report && tar czf report.tar.gz report
```

`runs` omits sessions awaiting upgrade as well as those in unsupported formats. The local
`/sessions` list still shows sessions awaiting upgrade.
[Reopen the session](../guide/sessions-and-context.md#session-lifecycle) to upgrade it.
`runs SESSION` requires the current format and never upgrades a session.

If Skyhook can't read a run in a current-format session, it lists the session at the end as
**Run unavailable**, with the reason. Requesting the report returns an error explaining why.

## Authentication commands

```sh
skyhook auth login codex
skyhook auth login codex --headless
skyhook auth status codex
skyhook auth status codex --check
```

The argument names a configured provider whose dialect Skyhook signs in to; currently that is any
`codex` provider. When running locally, `--workspace PATH` selects the
workspace whose `.skyhook/config.yaml` overlays the user file, and `--config path.yaml` loads only
that file. It must load and define the provider. `auth login --headless` selects device
authorization rather than a browser; it is separate from `skyhook batch`. Login signs in to the
provider's `auth_url`. `auth status` checks that provider's stored credentials against it without
contacting the service; `--check` also presents them to the service in a request that spends no
quota, and fails unless the provider is logged in and the service accepts them. To sign out, delete the provider's credentials file.
See [authentication](../configuration/authentication.md) for credential ownership and storage.

When [tethered or attached](../guide/tethering.md#provider-logins), both commands use the
server's login for your account's provider. When attached, the account is the machine's
owner. If the account has no entry of that name, both commands select the system entry,
which requires an admin. `auth login` catches the browser's return on this machine and hands
it to the server, or uses the device flow with `--headless`. `auth status` reports the
server's login and its sign-in; `--check` presents it to the service from the server. To
sign a server's entry out, use its [API](../guide/server.md#provider-logins).

## Register

`skyhook register` registers the command line with the server the configuration file's
`server` key names, as a client of your account: it asks for a name and for your account's
enrolment token, and keeps a new key beside the configuration file. With a key kept there
already, it first asks the server about that key: it refuses while the server accepts it, and
registers anew, replacing the key once the server has enrolled the new one, when the server
revoked it or no longer knows it. `--config PATH` reads the key from that file. See [tethered
command line](../guide/tethering.md), which also lists the options not available
while tethered.

## Daemon

```text
skyhook-daemon [-h|--help|-V|--version]
```

The [daemon](../guide/daemon.md) is configured by its environment alone. `--help` prints its
usage and `--version` its version, `skyhook-daemon <version>`; each then exits.

## Server

```text
skyhook-server [--json]
skyhook-server --hash-password
```

The [server](../guide/server.md#running-it) is configured by its environment alone.
`--hash-password` prints the hash of a password for its
[first admin](../guide/server.md#the-first-admin).

## Related settings

The [configuration overview](../configuration/overview.md) describes configuration paths
and the full example. [Authentication](../configuration/authentication.md#environment-files)
documents invocation-directory `.env` loading. [Terminal interface](../guide/terminal-interface.md)
documents slash commands, keybindings, model selection, and saved UI state.
