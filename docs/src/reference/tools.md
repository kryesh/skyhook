# Built-in tools

`read`, `search`, `glob`, `exec`, `fetch`, `write`, `replace`, `remove`, `copy`, `script`,
`targets`, `target_add`, `skill`, `jobs`, `control`, `wait`, `ask`, `todo`, and `agent`. Calls use the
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

## Copying files and directories with `copy`

`copy({from: {path, target?}, to: {path, target?}})` copies a regular file or a directory tree,
byte for byte and of any size. It needs both `read` and `write`. `to` names the destination
itself, never a directory to copy into: for a file it is the file's path, and for a directory
it is the directory that receives the tree's contents. Missing directories are created,
including those above the destination. Links in the named paths, including at `from` or `to`
itself, are resolved before copying.

```js
copy({from: {path: "out/tool.bin"}, to: {path: "bin/tool.bin"}})
// releases/1.2/ then holds what dist/ holds.
copy({from: {path: "dist"}, to: {path: "releases/1.2"}})
```

- A file the destination already holds with the same bytes and permission bits is left as it
  is, so running a copy again writes only what changed. Every other file is replaced
  atomically, one file at a time; the tree as a whole is not atomic.
- Nothing at the destination is removed. Files and directories that exist only there stay;
  delete with `remove`.
- Each copied file takes its source's nine Unix permission bits, so an executable stays
  executable. They have no effect on Windows.
- Inside the tree a symbolic link is recreated with the same target, never followed. Entry
  names and link targets need not be UTF-8 when copying on Linux or between Linux targets.
- On a case-insensitive Windows destination, if names in one source directory differ only
  by case, the first encountered is copied and the others are skipped.
- A directory below the destination is entered only when it is a directory itself. Where the
  destination holds a link or a file in a directory's place, or a directory in a file's, the
  copy fails rather than write through it or replace it.
- A destination inside the tree being copied is not copied into itself.

`.result` is `{copied, unchanged, bytes, skipped?}`: the files written and links made, the
files and links the destination already held as they are, and the bytes written. `skipped`
lists each entry left out by its path below `from`, with a `reason`. A skipped directory
stands for its whole subtree. Names outside Unicode are shown with escapes.

| Reason | Entry |
| --- | --- |
| `special_file` | A socket, device, pipe or other entry that is no file, directory or link. |
| `link_not_created` | A link the destination could not create, for example because it cannot represent the target or lacks the privilege. |
| `unusable_name` | A name the destination cannot keep as a distinct entry, such as `a?b` on Windows. |

Any other failure fails the call, such as a file that cannot be read. What was already copied
stays, and running the copy again leaves it as it is. If a source read fails after the
destination has changed, the error reports the read failure and warns that partial changes
may remain.

With `targets`, each end takes its own `target`, and each defaults to the caller's own
[target and workspace](../guide/execution-targets.md#using-targets). For example,
`copy({from: {path: "dist"}, to: {path: "/srv/app", target: "web"}})` copies from the caller's
workspace to `/srv/app` on `web`. A copy within one target never leaves it. A copy between
targets passes through the session host once: the two ends first compare what the destination
holds, by length and then by SHA-256 computed at each end, so the bytes of an unchanged file
are not sent.

Skyhook requests approval for any required routes before connecting, then for reading the
source and writing the destination together. Each end is approved by its path as its target
resolved it, a tree by its root rather than file by file.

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
