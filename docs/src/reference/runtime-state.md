# Todos and runtime state

## Todo lists

Every agent has an ordered advisory todo list. `todo()` reads the caller's list;
`todo({items:[...]})` replaces the whole list and completes without a result; an empty array
clears it. `todo({status:[...]})` sets every item's status, one per item in list order, keeping
the text; it must give exactly as many statuses as the list has items.
Each item has `text` and a `status` of `pending`, `in_progress`, or `completed`. Multiple items may
be in progress. Unfinished items do not prevent an agent from finishing.

Any agent allowed to delegate can seed a child with `agent.todos`. The task `prompt` remains
required; seed items use the same `{text, status}` format as `todo.items` and appear in the
child's runtime state before its first model request:

```js
return tool.agent({
  prompt: "Implement the requested change and report the validation results.",
  name: "implement-change",
  todos: [
    {text: "Inspect the implementation", status: "in_progress"},
    {text: "Make the change", status: "pending"},
    {text: "Run relevant checks", status: "pending"}
  ],
  bg: true
});
```

The child owns subsequent edits; `items` and `status` are exclusive. Reads return `{items}`.
An agent without todos has an empty list. Inside the child, progress can be updated with the
same tool:

```js
return tool.todo({items: [
  {text: "Inspect the implementation", status: "completed"},
  {text: "Make the change", status: "in_progress"},
  {text: "Run relevant checks", status: "pending"}
]});
```

or, keeping the text, with only the statuses:

```js
return tool.todo({status: ["completed", "in_progress", "pending"]});
```

Lists persist with the session, including completed and interrupted child lists. Resume preserves
recorded statuses. For Rust host observation, see
[embedding](../development/embedding.md#host-observation-api).

## Prompt context

Each agent's system prompt ends with a `<context>` block of `key:value` lines: its `workspace`;
its `target`, with that machine's `host` and any `via` and `origin`, when it may choose targets;
`os`, the operating system of the machine its target names, with, for an agent that may run
commands, the `shell` they run in, `os:linux shell=sh` or `os:windows shell=powershell-5.1`; and `tz`, that machine's time
zone, with the zone's offset from UTC when the prompt was built, such as `tz:Europe/Berlin +01:00`. The zone is the one that machine's clock
follows: the zone its `TZ` names, else its system zone; a `TZ` that gives a rule rather than a
zone name shows only the offset, such as `tz:+09:00`.

Launching a child on a remote target connects to it first, approved like any tool call on that
target: a denied or unreachable target fails the `agent` call without starting a child. Every
timestamp an agent sees, such as the state's `time` and a child reply's time, is in UTC, and scripts
compute in UTC.

## Per-request state snapshot

The active model's [`state_mode`](../configuration/providers-and-models.md#context-and-output-budgets)
controls how Skyhook sends `<state>` snapshots. With `dynamic` or `persist`, the system prompt
explains that Skyhook writes these blocks, since some servers show them as user text after
a tool result. Switch to a model with `state_mode: none` and the next ordinary request omits
both the snapshot and the explanation. Switch back and both return. A compaction summary
always receives the current snapshot so it can reconcile the todo list.

The snapshot shows the time it was taken in UTC, to the second, the agent's todo list and its own
unfinished jobs. With `persist`, elapsed time alone does not add a snapshot. The latest `time` and
job ages stay as they were until something else changes, such as a child's progress or a todo.
An empty todo section is omitted; an agent with no unfinished job reads
`jobs:none`. This is a compact model-facing view, not the JSON returned by job or todo tools;
scripts should use those tools to inspect state.

Skyhook records dynamic snapshots with model requests. Choosing `dynamic` rather than
`persist` affects prompt caching, not data retention. See `state_mode` for when `persist`
keeps more of the history cached.

### Reading job progress

Job rows identify the job, tool, optional name, state and age, and a child agent's progress. Each
row is a job of the agent's own, including the agents its scripts launched. An agent's children
work under it: `agents` counts the unfinished ones at any depth, which have no row here.

`age_s` is elapsed whole seconds since creation, including time queued or waiting for input. A
job on another target than the agent's own shows it as `target="name"`, unless the agent may not
see targets. `jobs({job})` gives a job's workspace.

Child-agent `turns` and `tool_calls` counters describe that agent alone, not its subtree:

- A turn is a complete, recorded assistant response, including responses containing tool calls. Failed or
  incomplete attempts, retries, and compaction requests do not add turns.
- Tool calls count jobs launched by that child, including calls inside its scripts, but not work
  owned by its descendants.
- Counters remain cumulative across retained-child follow-ups and session resume.

The snapshot shows all todos, including completed items, in the same order as `todo()`. A
`status` update takes one status for each of those items. For example:

```text
<state>
time:2026-09-05T09:41:22Z
completed:
  Inspect the implementation
in_progress:
  Make the change
pending:
  Run relevant checks
job tool name state age_s turns tool_calls agents
7 exec run-tests running 12 - - - target="build-1"
8 agent review running 9 2 3 1
</state>
```

A todo's text is shown as written unless it would break a line or read as a heading, the job
table's column line or `jobs:none`, when it is quoted as a JSON string.
