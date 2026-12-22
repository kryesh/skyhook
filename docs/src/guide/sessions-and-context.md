# Sessions and context

## Session lifecycle

Startup and `/new` open an empty draft without creating a session or its files. The session is
created when you send the first message or explicitly run a script. A first message opens the
session with it, on the model, mode and approval mode chosen when you sent it, and its turn starts
as the session opens; one the session would refuse, such as an image the model cannot take,
creates no session, and the message waits in the queue, with the reason shown, for `/retry`.
Interrupting while the session is created stops that first turn once the session exists, where
`/retry` continues it, unless the turn has already answered by then, when it stops nothing; an
approval mode chosen meanwhile applies from then on. Resuming an existing
session still opens it immediately.

Use `--resume SESSION_ID` to reopen a session. Untethered, the CLI stores session logs and looks
for saved sessions only in `<workspace>/.skyhook/sessions`, where `--workspace` selects the
workspace (default: the current directory). It does not search parent or sibling workspaces. A
[tethered or attached](tethering.md) command line's sessions are kept by its server.

Each product lists and opens only its own sessions. A session from before the
[first supported format](../development/architecture.md#database-formats-and-upgrades) can't be
resumed or upgraded. For any unsupported format, use the build that wrote the session. The local
session list omits unsupported sessions, but a [server](server.md#where-sessions-are-kept) can
still list them from its own records.

When a build supports an older format, `/sessions` can list those sessions without changing
them. Reopening upgrades the session in place, even if a later check stops it from starting.
To keep a copy for the older build, back up the session before reopening it.
[Statistics](../reference/cli.md#stats) and other inspections never upgrade a session.

Skyhook's file tools never open a database this process holds open: searches skip an open
session's `session.db` and its `-wal`, `-shm` and `-journal` files, and reading, replacing or
removing them, or removing a directory that contains them, is refused. To inspect a live session
from outside, open it read-only without its shared memory index changing, for example
`sqlite3 'file:.skyhook/sessions/<id>/session.db?mode=ro&readonly_shm=1'`.

The terminal keeps several sessions open at once. `/new` opens a draft beside the current session,
and `/sessions` lists the open and saved sessions: the current session first, then the other
activated sessions, those still working first, then every other session by most recent activity.
An open session is activated once it has run here: a new session from its first message, a reopened
one from the first action that changes it. Activated sessions are shown in bold. Opening a session
and closing it again with nothing running does not count as activity. The current session is marked `>`. Open sessions show their live status,
and saved ones how they would resume: idle, interrupted, or failed. A local session awaiting
upgrade shows as idle until reopened. Opening adds nothing to the history until you act on the
session, by sending a message, continuing it, or anything else saved with it; notices about it
meanwhile are shown, not saved. A session closed idle with results
still waiting for its main agent is listed and opens as idle, as described below. A lock marks a session
that was held open when the list was shown, by another Skyhook instance or because it was still
closing here. Choosing one that was closing here opens it once it has closed; one another instance
holds cannot be opened until that instance closes it, and choosing it says so. A saved session whose
status cannot be read shows no status symbol. Each row's id, event count, mode and last activity
time sit at the right. When a row is too narrow, they give way from the left, id first and last
activity last, so titles keep at least 30 columns; longer titles are cut short with `…`.
Choosing an open session switches to it, choosing a saved one opens it alongside. Sessions you
switch away from keep working, and the notice line reports when one of them has a pending question
or permission request or has failed. A session you switch away from with nothing running, nothing
waiting on you, and nothing typed or queued is closed, so other Skyhook instances can open it; it
stays in the list as a saved session. `/close` shuts down the current session only; quitting shuts
down all of them, but for one a [tethered](tethering.md) terminal joined, which runs on where
it is rooted, and every session of a terminal
[attached to a daemon's server](tethering.md#attached-to-a-daemons-server), which runs on.

A session is named after the first message you send it. Rename it with `/rename` (`Ctrl+X L`) or
by clicking its title in the sidebar. A title you set stays until you change it, whatever the
session does later, and renaming starts from it; renaming a session with an automatic title starts
empty, and saving an empty title returns the session to its automatic title. A session
without a title is listed by its first message. Model selection and
UI state are described in the [terminal guide](terminal-interface.md#model-selection-and-ui-state).

Interrupting a session stops active model requests and cancels foreground tools, scripts, and
questions. Nothing asks a model again until you continue with `/retry` or send new input: results
that arrive meanwhile wait, and reach their agent with its next request. A response already
recorded when the interrupt lands stands. Delegated child agents, including ones that had yet to
start, retain their conversations and continue with `/retry`, but for a foreground child of a
script that has ended, which continues when it is sent input
([jobs and agents](../scripting/jobs-and-agents.md#delegation-and-child-input)); parents waiting
on their work keep those waits. If a child has answered but still has work open, `/retry`
lets it receive the results and finish, even when no child needs restarting.

A new prompt follows the root's held messages in one request. The session breaks interrupted
waits at every depth only after accepting that batch. If it can't, edit or remove a blocking
message in `/queue`. After a redirect, retained children stay interrupted in the background
until you continue them with `/retry`.

Cancelling a job ends the wait for that job, not the waiting agent's interruption. The agent
can use the result when you continue or redirect it. A child receives queued instructions
after its original task when it resumes. Closing the session discards any instructions not
yet committed to the conversation.

Background jobs survive interruption unless owned by a cancelled script. Explicit job
cancellation is final. Children must finish or cancel their own work before completing;
the root can leave background jobs running while the session stays open.

Closing the session interrupts agents and cancels other jobs. After shutdown, a crash or a
journal failure, unfinished requests and jobs count as interrupted at the session's last
activity. Reopening doesn't extend their durations or reuse job IDs. You can resume retained
children, but not ordinary processes or tool jobs. A delegation interrupted before the child
started goes through approval again.

If a tool call still needs an answer and its job's outcome was saved, Skyhook uses it once,
without rerunning the tool or sending a separate notification. Even a job without a saved
outcome may already have made changes. Pending child replies and job notifications reach
their agent with its next request. Reopening alone sends no request. Use `/retry` to deliver
pending results to the root without sending a new message. See
[jobs and agents](../scripting/jobs-and-agents.md) for cancellation and delivery in scripts.

After reopening, the next request uses the current workspace instructions and tool definitions,
including the [MCP tools](../configuration/mcp.md#servers-a-session-gets) available under the
agent's permissions. Previous requests keep their original instructions and tool definitions.
After a session upgrade, Skyhook renders their saved state in the new format.
Switching back to a session that is still open does not reload the workspace.

## Conversation compaction

Skyhook uses the current model to summarize older conversation when context grows large. The
continuation is intended to preserve the task, instructions, plans, findings, unfinished work,
and where to resume. Recent conversation and the original calls for active work remain in
context; historical tool calls are not executed again. Compaction also reconciles the agent's
todo list against the conversation without changing child-agent lists.

A successful model response triggers automatic compaction when:

```text
U = input tokens + cached input tokens + output tokens
U >= 0.9 × (max_context - max_output)
```

This is the completed response's reported usage, not cumulative session usage. Skyhook does not
estimate token counts, so without reported usage there is no automatic trigger.

Compaction normally runs before the response's tool calls. The summarizer sees the latest
response with those calls marked as pending. If compaction fails, the turn ends and those calls
are recorded as not executed.

If the response includes a `todo` edit or a `script` call, the whole batch runs first because
scripts can also edit todos. Compaction waits for the next request, so an interrupted agent
stays stopped until you continue or redirect it. The summarizer sees the results, the updated
list and any messages taken for that request. The summary's reconciled list becomes current
when compaction succeeds. If compaction fails, the edits and other results stand. Background
jobs need not finish first; a change to the list during summarization requires a fresh summary.
In either order the first normal post-compaction request includes the original calls and their
results.

A text-only response returns at once; the compaction it triggers runs before the agent's next
model request, also after the session is closed and reopened. A compaction that is interrupted,
or whose summaries could not be used, stays due and runs again before the agent's next request,
for example when you continue. One that fails for another reason, such as a provider error, is
not tried again, and the next request is sent without it. Switching model or mode clears a due
compaction: from then on, the new model's reported usage decides.

The provider still decides whether a request fits. A recognized context-overflow error can
trigger compaction and retry, including for an oversized initial request or new tool output.
Normal requests keep the configured `max_output`. Compaction requests can use a smaller output
limit when less context space remains, and a summary the provider rejects as too large is retried
with half the output reserve, then with a shorter history. After the opening exchange, roughly
the older half is reduced to the conversation: user and parent input and the assistant's visible
replies, in order. The summarizer is told about the gap. Tool calls and results, reasoning,
attachments, job notifications and state snapshots from that section stay in the journal.
After an overflow, compaction keeps only the latest exchange beside the summary. The context meter
in the terminal shows the last reported occupancy. Configure
[model limits](../configuration/providers-and-models.md) to match the endpoint you use.

Compaction does not execute tools. It can retain selected job results as well as recent
conversation; full saved results remain accessible through
[`jobs`](../reference/job-output.md). Older details depend on the summary: original
messages remain in the session log, but there is no agent-callable history tool. A validated
summary can still be incomplete or inaccurate.

Invalid, truncated, cancelled, or unsaved summaries leave the preceding context and todos
active. Every valid, successfully persisted summary installs a checkpoint and its reconciled
todos, even if the replacement context is not smaller. The terminal reports compaction start,
the reported occupancy that triggered it, and failures without printing the summary. Eligible
compaction failures, such as a truncated or invalid summary, have a bounded retry policy,
separate from transient model failures, which retry until success, replacement or cancellation. A refused
summary is not retried. See
[model failure recovery](../configuration/providers-and-models.md#model-failure-recovery).

For persistence and request reconstruction internals, see
[library architecture](../development/architecture.md) and
[embedding](../development/embedding.md#reconstructing-model-calls).
