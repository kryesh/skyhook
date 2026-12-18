# Configuration overview

Skyhook uses YAML configuration.

## File selection and layering

With **`--config path.yaml`**, standalone Skyhook loads **only that file** as YAML, regardless
of its suffix. It does not search for user or workspace configuration, even on failure.

Without `--config`, Skyhook:

1. Tries `$XDG_CONFIG_HOME/skyhook/config.yaml`, when that environment variable is set.
2. Only if that path is unset or the file is missing, tries `$HOME/.config/skyhook/config.yaml`.
   The first file present is the user file. A read, parse or validation error stops loading;
   Skyhook never merges the two user files or tries another after an error.
3. Overlays `<resolved workspace>/.skyhook/config.yaml` if it exists. `--workspace PATH`
   selects the workspace; otherwise it is the invocation directory. No ancestor workspace
   configurations are loaded. An unreadable or invalid workspace file is an error.

Automatic discovery uses only `config.yaml`, not `config.yml`.

A user file (or the `--config` file) with a `server` key tethers the command line to that
server instead, as [how the command line runs](#how-the-command-line-runs) says.

```yaml
server: https://skyhook.example.com
```

Missing optional user files are fine: a complete workspace-only configuration can be used.
A named file must exist. A malformed setting is an error even if you never use that entry.
The effective configuration must be valid; defaults are applied **after merging**.

The workspace file overlays the user file key by key, and each key's value is replaced whole. The
exception is the named maps `providers`, `modes`, `delegations`, `targets`, and `mcp`. These merge by name, and each
entry comes whole from the last file that defines it. A workspace entry replaces the user entry of
the same name without inheriting its omitted fields, and entries with other names stay available.
For example, a workspace `providers.openai` must repeat the dialect, endpoint, credentials, and
every model it keeps. A replaced entry keeps its position in the user file's order. Entries only
the workspace defines come after the user's.

An explicit `null` is a value, not a deletion: `providers: null` or `providers.openai: null` makes
the configuration invalid rather than removing entries.

### Example: user models, workspace targets

Keep providers, with their models, in the selected user `config.yaml`:

```yaml
providers:
  openai:
    codec: "responses"
    dialect: "openai"
    base_url: "https://api.openai.com/v1"
    api_key:
      env: "OPENAI_API_KEY"
    models:
      default:
        model: "gpt-5.6"
        max_context: 1050000
        max_output: 128000

targets:
  bastion:
    host: "bastion.example.com"
    transport: {ssh: {}}

  build:
    host: "old-build.internal"
    via: "bastion"
    transport:
      ssh:
        key: "~/.ssh/old-build"
```

Then use this `<workspace>/.skyhook/config.yaml`:

```yaml
modes:
  general:
    capabilities: ["read", "write", "exec", "targets"]

targets:
  build:
    host: "new-build.example.com"
    transport: {ssh: {}}
    workspace: "/srv/project"
```

The effective configuration retains `providers.openai`, with its `default` model, and `targets.bastion`.
A named mode or target is replaced whole, not merged: `modes.general` grants exactly the listed
capabilities, and `targets.build` uses the new host and workspace,
with default authentication/routing behavior: neither the old key nor `via: "bastion"` survives.
If a route or key is needed, repeat it explicitly in the workspace entry.

**Trust boundary:** workspace configuration is full configuration, not a restricted project hint.
It can change approvals, modes, provider credential commands, and MCP server startup.
Review it before starting Skyhook in an untrusted checkout.

### A workspace file on a server

On a machine or a tethered terminal, the server reads four settings from the workspace's
`.skyhook/config.yaml`:

- `modes` and `default_mode` overlay your account's configuration. A mode of the same name
  replaces an existing mode whole, in its place. New modes follow, and `default_mode`
  chooses among the resulting [modes](../guide/permissions.md#modes). A workspace mode
  grants what it lists, whatever your account's own modes grant.
- `targets` and `mcp` replace entries of the same name whole. A
  [tethered terminal](../guide/tethering.md) supplies both from its own file underneath;
  a [daemon](../guide/daemon.md#configuration) supplies only targets. Workspace MCP servers
  run on the session's root, never in the hosting server's process.

The server ignores other settings in this file, including providers, models and delegations.
It reads the file through the root for each draft, opening and reopening. A missing or empty
file adds nothing. An unreadable file, invalid YAML or an invalid setting among the four above
stops the operation with diagnostics. A [route](../guide/execution-targets.md#targets-of-the-machine-a-session-is-rooted-on)
that depends on another layer is checked when the session combines them.

A running session keeps the settings it opened with. Reopening while the machine is offline
keeps the recorded mode and warns that the file could not be read. Anyone who can write the
file, including a session in that directory, can change what later sessions get. A tethered
or attached `dump config` shows workspace modes and targets, but not workspace MCP servers.

## YAML syntax and strings

Each file must be a regular file of at most 4 MiB, or a link to one, holding a single YAML
document with a **mapping (object) at its root**. An empty mapping (`{}`) is a valid no-op
workspace overlay. A standalone session needs a provider and rejects empty or comment-only
files and null roots. A daemon or a server reading a workspace file treats such documents
as no settings.

Values must be JSON-compatible: mappings with string keys, sequences, strings, booleans, finite
numbers, and null. Duplicate keys, non-string keys, custom tags, non-finite numbers, multiple
documents, and YAML `<<` merge keys are rejected. Anchors and aliases are supported with bounded
expansion. YAML merge keys are unrelated to Skyhook's file layering.

Quote values that must stay strings, especially numeric-looking SSH options and environment
values: `ServerAliveInterval: "15"` and `WORKERS: "4"`, not unquoted numbers. Actual numeric
settings such as `max_context` remain numbers.

For multiline instructions or shell-command strings, a literal block scalar preserves line breaks:

```yaml
modes:
  readonly:
    capabilities: ["read", "network"]
    instructions: |-
      Investigate and report.
      Do not change anything.
```

`|-` omits the final newline; use `|` if the string should end with a newline. Folded blocks
(`>` or `>-`) turn ordinary line breaks into spaces, so use them only when that is intended.
MCP `start_command` remains a sequence of argument strings, not a shell-command block.

## Paths and environment

Relative MCP `cwd` values resolve against the directory of the **source file defining that
value**. A user-defined `cwd` keeps its user-file base when other MCP fields are overlaid;
a workspace-defined `cwd` uses the workspace config's directory (`<workspace>/.skyhook`),
not the workspace root. An MCP server without `cwd`, from either file, starts in the session
workspace rather than the directory `skyhook` was launched from.

The standalone CLI stores and discovers sessions in `<workspace>/.skyhook/sessions`,
including batch and resume. Tethered and attached sessions are stored on the server.
Remote paths resolve on the selected [execution target](../guide/execution-targets.md).
The workspace is a base directory, not filesystem isolation.

The CLI loads **`.env` from the invocation directory**, with existing process environment
variables taking precedence, unless it is tethered or attached to a server. Neither `--workspace` nor `--config` changes that location.
See [authentication](authentication.md#environment-files).

## How the command line runs

The command line decides where to run in this order:

- **Explicit attachment**: `--attach <file>` [attaches](../guide/tethering.md#attached-to-a-daemons-server)
  to a running daemon's server regardless of configuration. The file must be a regular file
  held by a running daemon and name a key private to its owner. This can be another user's
  daemon.
- **Tethered**: the configuration file it reads, `--config <file>` or else the first user
  file that exists, names a `server`: a [tethered command line](../guide/tethering.md).
  Nothing else of that file decides it.
- **By itself**: no daemon is found in your runtime directory, or the configuration defines
  at least one provider.
- **Attached**: the configuration defines no provider (including when there is no file) and
  exactly one daemon is found in `$XDG_RUNTIME_DIR/skyhook/daemons` (see
  [attaching a command line](../guide/daemon.md#attaching-a-command-line)). With more than
  one daemon and no provider, it stops and lists each daemon's file and server.

An error loading configuration to decide where to run stops the command. A workspace's
`.skyhook/config.yaml` cannot select a server to tether to.

## Inspect without starting a session

```sh
skyhook dump --workspace /path/to/project         # Same as dump config
skyhook dump config --config ./standalone.yaml    # Explicit file only
```

These commands write resolved effective YAML to stdout and source paths/diagnostics to stderr.
They apply defaults and applicable CLI policy overrides without requiring API credentials,
starting MCP servers, or making network requests. Exit status is zero for a valid dump and
nonzero if valid configuration cannot be produced. See [dump](../reference/cli.md#dump)
for selectors and incompatible options.

## Configuration errors

A refused configuration is reported in full: a line saying which stage of loading failed, then
one line for each refused value, in the order the files write them. Each line starts with
`file:line:column`, at the file that wrote the value, which for a merged configuration may be
the user file or the workspace one, and names the value by its full path from the document
root, such as `providers.openai.models.default.max_context` or
`modes.readonly.capabilities[1]`.

- An unknown key is refused with every key valid in its place, and an unknown value with every
  value it could be.
- A mapping missing required keys is refused with every one it is missing.
- A name that selects nothing configured, such as a target's `via` or `origin`, or a host
  capability the running application does not declare, is refused where it is written, with
  the names it could be instead. A user file may name what the workspace file defines; the
  merged configuration must define it.
- A `default_mode` or `default_model` that names nothing is refused once the application has
  finished configuring itself, with the names it could be instead and no file position: an
  application may add modes of its own, which `default_mode` may name. A delegation or a
  `default_delegation` that names what is not configured is not refused: it is
  [left out](delegations.md#what-is-left-out), and sessions say so.

Diagnostics never quote the file, so they cannot reveal credentials written beside the
refused value.

## Configuration areas

- [Providers and models](providers-and-models.md): named API connections, full model IDs,
  context/output limits, reasoning replay, and connection recovery.
- [Delegations](delegations.md): what a session runs on and the models its agents may choose for
  their children.
- [Authentication](authentication.md): environment variables, secret-manager commands,
  `.env`, and Skyhook-owned Codex login.
- [Permissions and capabilities](../guide/permissions.md): `default_approvals`, modes, and their exact
  capability allowlists.
- [Execution targets](../guide/execution-targets.md): SSH and WinRM destinations, origins, routing,
  and authentication.
- [MCP servers](mcp.md): trusted local server startup and imported tools.

## Complete example

This is included from the repository's single maintained
[`config.example.yaml`](https://github.com/kryesh/skyhook/blob/main/config.example.yaml).
It demonstrates multiple providers. Every entry must be valid, but you need only supply
credentials for the providers you use. For a minimal configuration, follow
[your first session](../getting-started/first-session.md).

```yaml
{{#include ../../../config.example.yaml}}
```
