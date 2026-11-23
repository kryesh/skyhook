# Permissions and capabilities

## Approval policy

A session is in one of two approval modes. In `ask`, subject to the granted capabilities, reads
and agent operations run unasked, as do writes inside the root workspace and inside the workspace
of a remote target, whose connection is approved before anything reaches it; execution, HTTP
requests, remote connections, target changes, and writes outside those workspaces wait for a
viewer's approval, however long nobody views the session. In `allow` every operation the
capabilities grant runs unasked: approval modes never bypass capabilities. A new session starts
in the mode its front end chose, which in the terminal starts at the configuration's
`default_approvals` (`ask` when it is absent) and lasts for the terminal's run; a session starts
in `default_approvals` each time it is resumed or loaded again. Any viewer of a session switches
its mode while it runs, with `Ctrl+X V` (`/approvals`) in the terminal; the mode lasts only while
the session is loaded and is never saved. Switching to
`allow` also allows every approval already pending. A session a batch job opens always runs in
`allow`, since nobody could answer: every tool call its capabilities grant runs unasked, so grant
a batch job only the capabilities you would approve unseen. A session joined where it is open
runs as it was opened: a terminal that joins a batch job's session runs its prompts unasked, with
no approval mode to switch, and a batch job that joins a terminal's session is asked through that
terminal. When the `interactive` capability is granted,
questions appear in the interface; otherwise questions fail immediately, in either mode. A command's password prompt (from `ssh` or `sudo`)
fails unless the environment Skyhook was started with names an askpass helper (`SSH_ASKPASS`,
`SUDO_ASKPASS`), which commands inherit unchanged. Skyhook's own SSH connections type the
[target passwords](execution-targets.md#passwords) their targets configure.

Filesystem tools and command `cwd` accept absolute paths or relative paths including `..`.
The workspace is a base directory, not a security boundary. Filesystem path authorization and
human approval are distinct: the default CLI read policy auto-allows reads even when their
canonical paths are outside the workspace. Do not rely on a confirmation prompt to protect
outside-workspace reads. Outside-workspace writes require confirmation, and remote access has
its own approval requirements. Permissions name paths as text, so an operation naming a path that
resolves to one that is not valid Unicode is refused rather than approved under an approximate
name, and a session does not start in a workspace whose path is not valid Unicode.

A path counts as outside the workspace when resolving it leaves the workspace: it ends outside, or
passes through an outside directory or symbolic link on the way, even if it ends back inside. Whether such a path exists is revealed only once its operation is approved. When it
does not exist, the operation is refused without a prompt, exactly as if the user had denied it,
unless the approval policy would allow the operation without asking; then it fails as not found.
A missing path inside the workspace fails before approval. On the root, a child agent's
`workspace` is checked like a path when the child starts: outside the workspace, it follows the
rules above; inside, a missing one is created before the child starts, which needs the
launching agent's `write` capability and is authorized as a write to it. On another target the workspace must already exist, and resolves there when the child starts. The child works in the directory its
`workspace` resolves to, and its relative paths resolve from there. On the root, its job
shows the `workspace` joined to the agent's workspace, with any `..` and a trailing separator
kept. `remove` refuses the root workspace, the agent's workspace, and any directory
containing either.

An approval prompt names each permission it asks for on a line of its own, such as
`Run commands: in /work on build-1`. A call on a target is asked first for the route to it,
`Use remote targets: connect to build-1`, and once connected for what it does there that needs
approval. Choose **Allow once** to
approve only the current operation. When offered, **Allow proposed scope** saves the displayed
grant for later operations while the session stays open; reopening the session asks again.
Inspect **Details**, which says what the proposed scope covers, before granting it. Path grants apply only to the
approved target and access mode. Directory grants cover descendants; read and write grants remain
separate. A session reads back the output it kept in
[spill files](../reference/job-output.md#spill-files) as it reads its own database, the file a
`fetch` body was returned in among them, whether or not it was reopened since.
Process execution remains subject to confirmation on each invocation. These defaults apply to
the CLI; [library hosts](../development/embedding.md) can supply a different approval policy.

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
| `targets` | Target-management tools and target-selection inputs | Disabled |
| `agents` | Child-agent creation, also limited by available delegation depth | Enabled |
| `interactive` (runtime only) | Human-facing root questions and approval prompts | Enabled by the terminal host; never in a session a batch job opens |
| `mcp` | MCP server startup and MCP tool availability | Enabled |

Applications embedding Skyhook may declare additional namespaced capabilities, such as
`security.verdict`. They follow the same mode, ceiling, and child-delegation restrictions as the
built-ins. Only names declared by the application may be granted; ordinary Skyhook declares
none. A host capability name is `<namespace>.<name>` (lowercase ASCII letters, digits and
underscores, each component starting with a letter).

A capability list is exact; `[]` grants no policy capabilities. Undeclared names are errors in
a mode or an MCP server's `capabilities`, and so is `interactive` in a mode. A
configuration naming a host capability the running application does not declare is refused
when it loads, with every capability that application accepts. The host supplies `interactive`
independently of the list: the terminal always has it and a session `skyhook batch` opens
never does, so an
empty list does not disable the terminal interface or root questions. Per-agent depth
restrictions narrow the result: `max_child_depth` bounds how deep agents delegate, and at `0`
withdraws `agents` from every agent. Enable target support by including `"targets"` in a mode.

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

  # Built in, and listed first. Declare it only to change what it grants.
  general:
    capabilities: ["read", "write", "exec", "network", "agents", "mcp"]
```

`capabilities` is required, and `default_mode` must name `general` or a declared mode. Optional `instructions` are added to the system prompt of an agent
running in the mode; they guide the model, whereas capabilities are enforced. An optional `hint`
offers the mode to agents starting a child: the `agent` tool lists each hinted mode whose
capabilities the caller holds itself, with those capabilities and the hint. A mode without a hint
cannot be given to a child. A workspace
config that declares a mode replaces the whole definition of a user-config mode with that name;
modes it does not name are kept, in declaration order.

`--mode NAME` selects the starting mode; without it the terminal starts in the mode last used in
that workspace, and a batch job in `default_mode`. A session may also block capabilities, which
`--block-capabilities` chooses as the terminal or a batch job creates it: they are removed from
every mode, as though the configuration defined its modes without them, and no agent of the
session is granted one. They are chosen when the session is created and are the session's, so a
resume keeps them, from any front end; the modes are what a session switches between. A block
names what a mode may list, and an undeclared name or `interactive` is refused as it is in a
mode. In the terminal, `Tab`/`Shift+Tab` in the
composer (or `/mode`) choose the mode the next message is sent in; the footer shows it. Cycling
modes only makes that choice: it never changes the session. A change takes effect with that message
and forfeits the provider's prompt cache for the next request. Child agents keep what they start
with: the capabilities and instructions of the mode their parent chose for them, or otherwise the
capabilities their parent holds and no mode instructions. Background jobs and scripts already
running keep their capabilities too. A session can only hold capabilities that a mode its root
agent can run in grants: in the terminal and a resumed batch job, the modes it can switch
between, and in a new batch job, the one mode it runs in. MCP servers start under that union, so
switching modes never starts or stops a server.
Approvals granted earlier stay granted but cannot be used while the mode lacks their capability.

A resumed session continues in the mode it was last in, as the current configuration defines it:
the configuration decides what a reopened session's modes grant, more or less than before, and a
batch session reopened in the terminal gains `interactive`. Opening a session whose modes the
configuration has since changed or removed shows a warning and changes nothing. The change
applies with the next work that runs the root agent: a
prompt, retry, continue, script or job delivery. A root agent whose mode was removed moves to the
default mode. Child agents it already started keep what they started with, within what the
configuration still allows. The session's history keeps every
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

Sessions retain the application that created them, separately from their title and mode. Other
applications can inspect them and read their statistics from the shared session directory, but
cannot activate, rename, or otherwise change them. Reopening a session in its creating application
is required to resume work.
