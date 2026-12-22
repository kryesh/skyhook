# Permissions and capabilities

## Approval policy

The standard interactive policy has two approval modes. Neither bypasses capabilities.

- **Ask** prompts for execution, network access, remote connections, target changes, host
  permissions and writes not scoped to a workspace. It does not prompt for reads, agent
  operations, or writes scoped to the root or a remote target's workspace. The route to a
  remote target is approved first. The `interactive` and `mcp` capabilities gate availability,
  not approval prompts. A pending approval waits even when no viewer is present.
- **Allow** runs calls without asking. **Switching to Allow also approves all outstanding
  approval prompts immediately.** It does not answer agents' questions or grant reusable scopes.

The connection to the session's own root needs no target approval. A daemon or tethered
terminal serving that root [runs the session's scripts](server.md#scripts-on-a-machine-or-terminal).
It can request calls as the agent running the script. The same approvals apply, but the root
sees the results even of calls on other targets.

A new session starts in the mode chosen for that draft, or `default_approvals` (`ask` if
absent). Any viewer can switch the mode for **this live session, for all viewers**. In the
terminal use `Ctrl+X V` (`/approvals`). A switch changes no default, draft or other session.
Switching views or joining an open session keeps its mode. Unloading it forgets the choice;
loading it again starts in `default_approvals`.

**Standard unattended runs use Allow**, even with `default_approvals: ask`. Grant a batch job
only capabilities you would approve unseen. A terminal that joins a batch job's session has no
approval mode to switch. A batch job joining a live interactive session follows that session's
policy. An explicit [host policy](../development/embedding.md) applies instead of the standard
policy, even unattended, and viewers cannot switch it.

Root questions require `interactive` in either mode. Children can still ask their parent.
A command's password prompt (from `ssh` or `sudo`)
fails unless the environment Skyhook was started with names an askpass helper (`SSH_ASKPASS`,
`SUDO_ASKPASS`), which commands inherit unchanged. Skyhook's own SSH connections type the
[target passwords](execution-targets.md#passwords) their targets configure.

Filesystem tools and command `cwd` accept absolute paths or relative paths including `..`.
The workspace is a base directory, not a security boundary. Filesystem path authorization and
human approval are distinct: the default CLI read policy auto-allows reads even when their
canonical paths are outside the workspace. Do not rely on a confirmation prompt to protect
outside-workspace reads. In Ask, outside-workspace writes and remote
access require approval. Permissions name paths as text, so an operation naming a path that
resolves to one that is not valid Unicode is refused rather than approved under an approximate
name, and a session does not start in a workspace whose path is not valid Unicode.

A path counts as outside the workspace when resolving it leaves the workspace: it ends outside, or
passes through an outside directory or symbolic link on the way, even if it ends back inside.
If an outside path fails to resolve and the policy would ask, no prompt is shown. The call
receives the same neutral denial as a refusal without a reason, so it cannot tell whether the
path exists. A policy that allows the operation unasked lets the call see the path error.
A missing path inside the workspace fails before approval. On the root, a child agent's
`workspace` is checked like a path when the child starts: outside the workspace, it follows the
rules above; inside, a missing one is created before the child starts, which needs the
launching agent's `write` capability and is authorized as a write to it. On another target the workspace must already exist, and resolves there when the child starts. The child works in the directory its
`workspace` resolves to, and its relative paths resolve from there. On the root, its job
shows the `workspace` joined to the agent's workspace, with any `..` and a trailing separator
kept. On the [selected target](execution-targets.md#using-targets), `remove` refuses that
target's authorization root, the workspace the call runs in, and any directory containing
either.

An approval prompt names each permission it asks for on a line of its own, such as
`Run commands: in /work on build-1`. A call on a target is asked first for the route to it,
`Use remote targets: connect to build-1`, and once connected for what it does there that needs
approval. Choose **Allow once** for this operation only. When offered,
**Allow proposed scope until the session unloads** saves the displayed scope. Changing the
target or its route ends the grant early. Switching back to Ask
does not clear grants. Calls with overlapping proposals wait and recheck what is covered;
neither **Allow once** nor a denial answers another call.
Inspect **Details**, which says what the proposed scope covers, before granting it. Path grants apply only to the
approved target and access mode. Directory grants cover descendants; read and write grants remain
separate. A session reads back the output it kept in
[spill files](../reference/job-output.md#spill-files) as it reads its own database, even after
reopening. This includes saved `read` snapshots and `fetch` bodies. Paging a snapshot does
not access the original path or renew a grant to it.
In Ask, each `exec` and each `fetch` needs its own approval. Granting a file scope for a
`fetch` does not approve later requests to the same origin.

Approval controls and pending/granted approval details remain user-facing. Agents see an ordinary
queued job while authorization is pending. A prompt is withdrawn once nothing waits for it, as
when its operation is cancelled or its session stops. A denial preserves its reason and marks the rejected
operation with `code: "permission_denied"`; it does not undo work that a
containing script already performed.
Agents must not circumvent a denial through another tool or route. For programmatic failure
handling, see the [JavaScript response contract](../reference/javascript.md#responseunwrap-and-native-results).

## Capabilities

Capabilities are granted only by the active [mode](#modes).

| Capability | Controls | `general` mode |
| --- | --- | --- |
| `read` | File reads, searches, and skill reads | Enabled |
| `write` | File creation, modification, removal, and related write access | Enabled |
| `exec` | `exec` | Enabled |
| `network` | HTTP(S) `fetch` | Enabled |
| `targets` | Target-management tools and target-selection inputs | Enabled |
| `agents` | Child-agent creation, also limited by available delegation depth | Enabled |
| `interactive` (runtime only) | Human-facing root questions and approval prompts | Enabled by the terminal host; never in a session a batch job opens |
| `mcp` | MCP server startup and MCP tool availability | Enabled |

Applications embedding Skyhook may declare additional namespaced capabilities, such as
`security.verdict`. They follow the same mode, ceiling, and child-delegation restrictions as the
built-ins. Only names declared by the application may be granted; ordinary Skyhook declares
none. A host capability name is `<namespace>.<name>` (lowercase ASCII letters, digits and
underscores, each component starting with a letter).

A capability list is exact; `[]` grants no policy capabilities. Undeclared names are errors in
a mode or an MCP server's `capabilities`, and so is `interactive` in a mode. When a
configuration names an undeclared capability, the application rejects the configuration
and lists the capabilities it accepts. A [server](server.md#what-each-layer-may-hold)
accepts a host capability declared by any product it hosts. This check includes MCP servers
under `machines` and in the workspace's `.skyhook/config.yaml`.

A product omits modes and MCP servers that require capabilities it does not declare. If
that removes a custom `general`, the built-in `general` takes its place. If it removes the
configured default mode, new sessions default to `general`.

The host supplies `interactive` independently of the list. An empty list does not disable
root questions in an attended terminal session. A session opened by `skyhook batch` never
has `interactive`. The delegation limit `max_child_depth` further narrows capabilities: at
`0` it removes `agents` from every agent.

## Modes

A mode is a named permission preset. The root agent runs in one mode at a time:

```yaml
# The mode a new session starts in; "general" when omitted.
default_mode: "readonly"

modes:
  readonly:
    capabilities: ["read", "network"]
    instructions: "Investigate and report. Do not change anything."
    hint: "Look things up without changing anything"
    description: "Reads and searches; changes nothing"

  # Built in, and listed first. Declare it only to change what it grants: this one withholds
  # `targets`.
  general:
    capabilities: ["read", "write", "exec", "network", "agents", "mcp"]
```

`capabilities` is required, and `default_mode` must name `general` or a declared mode. Optional `instructions` are added to the system prompt of an agent
running in the mode; they guide the model, whereas capabilities are enforced. An optional `hint`
offers the mode to agents starting a child: the `agent` tool lists each hinted mode whose
capabilities the caller holds itself, with those capabilities and the hint. A mode without a hint
can be inherited but not explicitly selected for a child. An optional `description` is shown to
people choosing the mode and never to a model; a mode without one shows its hint. Editing only a
description changes nothing a session runs in the mode. A workspace config that declares a mode
replaces the whole definition of a user-config mode with that name;
modes it does not name are kept, in declaration order. A session a server hosts gets its
workspace's modes by the same rule, over your account's ([a workspace file on a
server](../configuration/overview.md#a-workspace-file-on-a-server)).

For a new session `--mode NAME` takes priority. Otherwise a draft uses the mode you last
submitted for this product in this workspace if available, then `default_mode`. Batch uses
`default_mode` directly.
With `--resume`, `--mode` applies to the next prompt, so it cannot be used with a resumed
script.

A session may also block capabilities, which
`--block-capabilities` chooses as the terminal or a batch job creates it: they are removed from
every mode, as though the configuration defined its modes without them, and no agent of the
session is granted one. They are chosen when the session is created and are the session's, so a
resume keeps them, from any front end; the modes are what a session switches between. A block
names what a mode may list, and an undeclared name or `interactive` is refused as it is in a
mode. In the terminal, `Tab`/`Shift+Tab` in the
composer (or `/mode`) choose the mode the next message is sent in; the footer shows it. Cycling
modes only makes that choice: it never changes the session. A change takes effect with that message
and forfeits the provider's prompt cache for the next request. Child agents keep what they start
with: the capabilities and instructions of the mode their parent chose for them, or their parent's
own mode, including its instructions, if no mode was named. Neither choice can give a child more
permissions than its parent holds. A child with no delegation depth cannot start agents.
Background jobs and scripts already running keep their capabilities too. A session can only hold
capabilities that a mode its root agent can run in grants: in the terminal and a resumed batch
job, the modes it can switch between, and in a new batch job, the one mode it runs in.
MCP servers start under that union, so switching modes never starts or stops a server.
Approvals granted earlier stay granted but cannot be used while the mode lacks their capability.

Reopening a session keeps its last mode selected, even when that mode is missing. You can read
its history without choosing a replacement. A warning tells you if the mode changed. If it now
grants additional capabilities, select it again to accept those grants or choose a different
mode. Only capabilities the root can actually gain count: raising `max_child_depth` cannot
let a root that started with a limit of zero delegate. If the mode is gone, choose another
mode or restore the original and reopen. Neither a script nor a delivery can make that
choice for you. A narrower mode or changed instructions take
effect the next time the root agent runs. Attendance still determines `interactive`: a batch
session reopened in the terminal gains it. Child agents already started keep what they started
with, within what the configuration still allows. The session's history keeps every
definition of a mode it used, so earlier entries still show what they ran under. Because `general`
is always present, redeclare it with a narrower list if the terminal should never be able to switch
to its default capabilities.
Continuing a failed or interrupted root turn also applies a newly chosen mode.

Capabilities gate both tool discovery and invocation, including JavaScript. Approval policies and
cached grants cannot restore a missing capability. Ungated orchestration tools remain available even
with an empty set. These gates are **not an OS sandbox**: allowing `exec` lets a command access files
or the network independently of the corresponding built-in tool gates. Disabling `network` removes
`fetch`, not model-provider traffic or trusted MCP transport setup; disable `mcp` to prevent MCP
connections. Per-server MCP requirements are additional gates, not grants.

See [headless execution](headless.md) for noninteractive commands and authentication,
[execution targets](execution-targets.md) for route approvals, and
[MCP](../configuration/mcp.md) for trusted server startup and per-server gates.

Sessions retain the application that created them, separately from their title and mode: that
application lists, reports on and opens them, as the
[session lifecycle](sessions-and-context.md#session-lifecycle) describes.
