# Built-in tools

`read`, `search`, `glob`, `exec`, `fetch`, `write`, `replace`, `remove`, `script`, `targets`,
`target_add`, `skill`, `jobs`, `control`, `wait`, `ask`, `todo`, and `agent`. Calls use the
[common JobView envelope](javascript.md#jobview-response-contract); native payloads are in `.result`.
`skill` is offered only when skills were discovered.

`exec({command})` runs a string with the target's shell (`/bin/sh -lc`, or Windows PowerShell 5.1
on a Windows target), or an array as a program and arguments without shell parsing:
`exec({command: "cargo test 2>&1 | tail"})` or `exec({command: ["cargo", "test"]})`. A stream
over 4 MiB is kept in a file on the target that ran the command
([spill files](job-output.md#spill-files)).

`jobs()` lists the calling agent's active jobs. Set `all: true` to include finished jobs.
Pass an agent job ID as `owner` to list that agent’s jobs, `"root"` for just the root agent,
or `"session"` for all agents. Calls through a script belong to the agent running the script.
`tool` matches the exact tool name. The listing excludes its own call and its containing script.

`.result.jobs` holds the newest `limit` matching jobs (default 100), oldest first, without their
output. A job owned by another agent carries `meta.owner`: the owning agent’s job ID or
`"root"`. Pass that value back as `owner` to list its work. When `.result.older` gives a count
of earlier matches, pass the first listed ID as `before` to get the preceding page.

```js
// Find agents across the session, then inspect commands owned by agent job 42.
jobs({owner: "session", tool: "agent", all: true})
jobs({owner: 42, tool: "exec", all: true})
```

`jobs({job})` reads that job's saved output and status immediately; it never waits for new output or
completion. It returns the existing queried view, not another wrapper, and accepts the
[output selections](job-output.md#paging-searching-and-querying) `field` and `limit`, with
`start` and `pattern` for text or JSON, `offset` and `context` for text, and `unit` and `query`
for JSON.
`owner`, `tool`, `before` and `all: true` are for listings only. Apart from `limit`, output selections
require `job` unless they restate their defaults.

`control({job, send})` delivers JSON input to a job and `control({job, cancel: true})` requests
cancellation of it and its descendants. Both complete without a result. A `null` send counts as
absent. For `control`, `job` is a numeric job ID or the [name of one of the calling agent's
installed children](../scripting/jobs-and-agents.md#job-names), even after it finishes.
`jobs({job})` takes only the numeric ID.

When no independent work remains, use `wait({timeout?: seconds})` (or `await tool.wait(...)` in
scripts) instead of polling. The model receives background completions as events. The returned
view's `.result` is `{reason, waited_s}`: `reason` is `"event"`, `"timeout"` or `"cancelled"`, and
`waited_s` counts the whole seconds waited. A cancelled wait is a failed view that still carries this result. A supplied
timeout takes positive whole seconds within the host clock's range. Omitting it or passing
`null` gives a 30-minute wait (1,800 seconds), not a limit on explicit timeouts.
An event can concern a different job. See
[waiting for background work](../scripting/jobs-and-agents.md#waiting-for-background-work) for when
a wait resolves.

See the [JavaScript response contract](javascript.md#responseunwrap-and-native-results) for
`response.unwrap()`, serialization, and operational-failure behavior. In this reference,
`tool.jobs({job})` and other inspection calls return views for reading their
`presentation` fields; use the task-specific contracts below for their payloads.

## Reading and replacing text

`read({path, target?})` reads a regular file or lists a directory. A file is text when it is
valid UTF-8 without NUL bytes. Other files are attached if they decode as a supported image
(PNG, JPEG, GIF or WebP) and rejected otherwise. Text is captured as it is read. Past 4 MiB,
the target keeps the snapshot in a [spill file](job-output.md#spill-files). Later pages
show the captured text even if the source changes or is deleted.

`replace({path, old, new, count?, target?})` edits files of at most 64 MiB, both before and after the
replacement; `old` and `new` together are at most 4 MiB, as is `write` content. Both operands
are literal, including line endings. For instance, `old: "a\nb"` does not match `"a\r\nb"`.
To convert a file with exactly two CRLF endings to LF, use
`replace({path, old: "\r\n", new: "\n", count: 2})`. `write` also stores its content exactly.

`replace` requires exactly `count` matches (default `1`), even when `old` and `new` are
identical. If no bytes change, as with `count: 0` when `old` is absent, the file and its
hard links stay intact. An edit that changes bytes atomically replaces the named file;
other hard links still point to the original.

## Creating files with `write`

`write({path, content, target?})` atomically creates or replaces a UTF-8 file, creating missing parent
directories first, for example `write({path: "reports/run/summary.md", content: "..."})`. As in the
operating system, `..` cannot follow a directory that does not exist yet, so `missing/../file` fails.

With `read`, `write({path, source: {path, target?}, target?})` copies another file's bytes
exactly, including binary files of any size. Supply exactly one of `content` or `source`.
With `targets`, `target` selects the destination and `source.target` selects the source. Each
defaults to the caller's own [target and workspace](../guide/execution-targets.md#using-targets).
For example, `write({path: "tool.bin", source: {path: "out/tool.bin"}, target: "build"})`
copies from the caller's workspace to the workspace on `build`.

Skyhook requests approval for any required routes before connecting, then for reading the
source and writing the destination together. A copy between machines passes through the
session host, and the destination is replaced only once the whole copy has arrived.

## Further contracts

- [JavaScript runtime](javascript.md): builders and native/script result shapes.
- [Jobs and agents](../scripting/jobs-and-agents.md): delegation, input, cancellation, and naming.
- [HTTP requests](http.md): requests, downloads, failures, and security boundaries.
- [Saved job output](job-output.md): file/search shapes, capture, previews, and pagination.
- [Runtime state](runtime-state.md): todos and per-request job snapshots.
- [Execution targets](../guide/execution-targets.md): target selection and workspace inheritance.
- [Instructions and skills](../guide/instructions-and-skills.md): discovery, assets, and copying.
- [MCP](../configuration/mcp.md): making external tools available to agents and scripts.

All tools remain subject to [permissions and capabilities](../guide/permissions.md), including
calls made inside scripts. A workspace does not sandbox commands or file paths.
