# Configuration overview

Skyhook uses YAML configuration.

## File selection and layering

With **`--config path.yaml`**, Skyhook loads **only that file**. It does not search for or merge
user or workspace configuration, even if the explicit file fails to load. The contents are always
parsed as YAML, regardless of the filename suffix.

Without `--config`, Skyhook:

1. Tries `$XDG_CONFIG_HOME/skyhook/config.yaml`, when that environment variable is set.
2. On **any read, YAML parse, or structural error**, tries `$HOME/.config/skyhook/config.yaml`.
   At most one user file is selected; the two user files are never merged.
3. Overlays `<resolved workspace>/.skyhook/config.yaml` if it exists. `--workspace PATH`
   selects the workspace; otherwise it is the invocation directory. No ancestor workspace
   configurations are loaded. An unreadable or invalid workspace file is an error.

Automatic discovery uses only `config.yaml`, not `config.yml`.

A user file (or the `--config` file) with a `server` key tethers the command line to that
server instead, and nothing else of the local configuration is read: see
[tethered command line](../guide/tethering.md).

```yaml
server: https://skyhook.example.com
```

Missing optional user files are fine: a complete workspace-only configuration can be used.
A broken user file is not silently treated as missing if no fallback succeeds. The effective
configuration must be valid; defaults are applied **after merging**.

The workspace file overlays the user file key by key, and each key's value is replaced whole. The
exception is the named maps `providers`, `modes`, `targets`, and `mcp`. These merge by name, and each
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

## YAML syntax and strings

Each file must contain a single YAML document with a **mapping (object) at its root**. Empty or
comment-only documents, null roots, and sequence or scalar roots are rejected. An empty mapping
(`{}`) is a valid no-op workspace overlay, but an empty effective configuration is invalid.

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

The CLI always stores and discovers sessions in `<workspace>/.skyhook/sessions`, including
headless execution and resume.
Remote paths resolve on the selected [execution target](../guide/execution-targets.md).
The workspace is a base directory, not filesystem isolation.

The CLI loads **`.env` from the invocation directory**, with existing process environment
variables taking precedence. Neither `--workspace` nor `--config` changes that location.
See [authentication](authentication.md#environment-files).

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
  application may add modes of its own, which `default_mode` may name.

Diagnostics never quote the file, so they cannot reveal credentials written beside the
refused value.

## Configuration areas

- [Providers and models](providers-and-models.md): named API connections, full model IDs,
  context/output limits, reasoning replay, and connection recovery.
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
It demonstrates multiple providers; remove unused providers and models or supply their credentials
before running a session. For a minimal configuration, follow
[your first session](../getting-started/first-session.md).

```yaml
{{#include ../../../config.example.yaml}}
```
