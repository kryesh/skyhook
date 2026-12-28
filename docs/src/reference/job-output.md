# Saved job output

Inspecting a saved result does not repeat the operation. A text file read captures a snapshot:
editing or deleting the source does not change later pages. Search and glob capture their
complete result sets. No output is cut or evicted to fit a size. Captures over 4 MiB and
[intermediate snapshots on a connected root](#script-calls-on-a-connected-root) are kept in
[spill files](#spill-files). If a result cannot be saved, the call fails and any retained
partial output is marked incomplete.

Saved results are not byte-for-byte copies of every input:

- `exec` decodes stdout and stderr as UTF-8, replacing invalid sequences with U+FFFD (�)
  before saving or spilling. Paging retrieves that text, not the original bytes.
- An image attachment keeps only the first frame of an animation (the default image for APNG).
  Even a still GIF is re-encoded. This happens when the image is stored, before any
  [fitting for a model](../configuration/providers-and-models.md#image-limits).

## Tool result shapes

See the [JavaScript JobView response contract](javascript.md#jobview-response-contract) for the
envelope, metadata, presentation group, and `unwrap()` behavior. This page
focuses on saved output and the task-specific payloads below. A failed or pending view remains an
ordinary response.

Search and glob patterns filter eligible files without overriding hidden-file or ignore settings.
Nulls in tool payloads are preserved; fields a tool has no value for are absent.
Process results contain `exit: {code}`, or `exit: {signal}` when a signal killed the process, and the
`stdout` and `stderr` streams that produced output; scripts read an absent stream as `null`.
A `stdout` holding JSON is read as that JSON; see [JSON output](#json-output).
Completed agent calls return their complete answer string without automatic truncation. Child questions return `{questions:[{header,prompt,options?,multiple?}]}`, their answers keyed by `header`.

Directory reads return grouped entries with file sizes, for example:
`{kind:"directory",entries:{files:[{name:"main.rs",bytes:4096}],directories:["lib"]}}`.
Groups are `files`, `directories`, `symlinks`, and `other`, with sorted names; empty `symlinks` and
`other` groups are absent, and scripts read them as `null`.
Search returns `{matches:{"src/main.rs":["12: matching text"]}}`, preserving source whitespace.
Files are searched in parallel and come back in no particular order; each file's lines stay in
order. An empty search result has `matches: {}`. A matched line longer than 1 KiB comes back as the text
around its match, ending `(line truncated, N bytes)`.

Search lists files and directories it could not cover in `skipped: [{path, reason}]`. The reason
is `unlisted`, `unopened` or `unread` for a read failure, or `binary` when search encounters a NUL.
A binary file is skipped in full, even if named directly or if a match preceded the NUL. Other
files' matches stay, but `matches` is then incomplete.

`targets({})` lists targets by operating system and name. `targets({target:"database"})` returns
only that target's details. Unset fields are absent. See
[Using targets](../guide/execution-targets.md#using-targets) for an example.
`target_add` completes without a result.
All defaulted input fields are optional in tool schemas.

By default, hidden entries (including `.git`) and ignored files are excluded. `hidden: true`
includes hidden entries, while `no_ignore: true` independently disables ignore files. Searches
rooted in subdirectories inherit ancestor ignore rules; explicitly requested paths remain accessible.

## Diagnostics

Diagnostic messages identify the failed operation and its subject, such as a path, argument,
job, or output field. Workspace-operation failures include the applicable execution target;
host/session failures are not attributed to the caller's remote target. “On session host” is
shown when the viewing agent is on a different target and omitted for an agent on the host.
Inspecting a job's saved output connects to no machine, with one exception: a read that needs
bytes the job's target keeps in a file ([Spill files](#spill-files)) reads them on that target. A
retrieval failure concerns saved output, while a retrieved execution error retains the original
operation's context.

Structured job diagnostics are rendered for the viewing agent, exposing target aliases only when
that viewer's capabilities permit them. This is not a general redaction guarantee for saved output. A `jobs` output read made with broader
capabilities saves its already-rendered view as ordinary JSON. Later reads of that saved snapshot
with narrower capabilities retain the earlier JSON unchanged, as do reads of script results that
copy it. Arbitrary returned JSON is not inspected for diagnostics or target aliases, and
already-committed model messages are not rewritten.

An error does not by itself establish that an operation had no effects. A command may have
started before output capture failed, a file replacement may have committed before a durability
check failed, and a recursive removal may have deleted some entries. Messages distinguish known
pre-execution failures from known or uncertain later effects. Do not automatically retry a
mutation merely because its result is a failed job.

Outcome distinctions still matter: a nonzero process exit is a completed command result, an
HTTP error status is a normal HTTP result, and a `wait` timeout ends only that wait. A `read` of a
missing or inaccessible path is a failed job like any other tool failure, except that a missing
path outside the workspace is refused like a denial unless the approval policy allows the
operation without asking ([permissions](../guide/permissions.md#approval-policy)). Policy denials,
operating-system access failures, cancellation, and interrupted execution remain distinct.

## JSON output

Process `stdout` and MCP `text` content blocks are checked once when the job finishes, and a
textual HTTP body when it arrives. When the whole text is one JSON object or array, or two or more
objects or arrays in a row (JSON Lines, or concatenated output such as `jq` prints by default),
the value replaces the text; a sequence becomes an array. `stdout` and MCP `text` then hold the
value, and `stdout`'s result type reads `string | object | JSON[]`; an HTTP body becomes
`{kind: "json", value}` (`response_format: "text"` keeps it as text). Scripts and the model both
receive the value, and page or query it as JSON.

The text stays text when it is anything else (a lone number or string, or JSON with other text
around it), is unfinished (cut off or cancelled output), nests deeper than 64 levels, repeats an
object key, or holds a number that double-precision floating point cannot represent as written.
A number qualifies when the shortest decimal that reads back as its nearest double has the same
value as written: `0.1`, `1.0` and `1e30` do; integers above 2^53 such as `9007199254740993`,
over-precise decimals, and out-of-range numbers such as `1e400` do not.

## Automatic previews

For a running job, `jobs({job})` shows recent output under `presentation.captures`. Each
nonempty stream can show up to 20 trailing lines in `output.presentation.preview`. The streams
share 32 KiB of line content. If the last line alone does not fit, the preview shows its end,
with `start` naming the line and `offset` counting the UTF-8 bytes skipped within it. There
is no final `result` yet.

JavaScript receives complete result data. The model's automatic view of a finished result is a
preview:

- **Text fields**, strings reached only through objects of at most 100 members, such as `stdout`,
  file `content`, or `body.text`, each keep at most 200 lines or 16 KiB (16384 bytes), whichever
  comes first, counting UTF-8 content bytes before JSON escaping. Together they keep at most
  64 KiB; later strings are shortened like everything else.
- **Command streams**, the `stdout` and `stderr` text fields of `exec`, keep both ends within
  those limits: their first whole lines, up to 60 lines and 30% of the bytes, then a marker line
  such as `… lines 61–4860 omitted …`, then their last whole lines, up to 140 and the bytes the
  first lines left. The marker line is not part of the output and is not counted. A stream whose
  last line alone is over those bytes keeps only its start, like other text fields. An `exec`
  response a script returns keeps both ends of its streams in the script's result too.
- **Everything else** shares one 16 KiB preview budget, which also counts the shape and truncation
  records below. When it is exceeded, strings keep their first 256 bytes, unless cutting one would
  save less than the record of its cut takes; if every element then fits, all are kept. Otherwise arrays keep their first elements, with one count shared by every
  array at any depth: the largest that fits, and at most 10. Objects with more than 100 members
  keep their first members in source order the same way; smaller objects keep all of theirs, or
  when that does not fit, none. When even a single sample does not fit, strings get shorter, then
  deeper levels are left empty. Values holding complete fields keep the path to them.

Fields a tool declares complete are never shortened and are not counted: skill instructions and
child agent answers. Errors and child questions sit outside `result` and are also complete,
including those of tool responses a script returns. A response can therefore exceed the budget;
it does not limit response size.

A presentation is never shortened again: a `jobs` listing, or a `jobs` read's preview or page,
reads the same however it is presented later. A script's `jobs` read holds the whole result
instead, so wherever that view is presented again, returned from the script or read as the
`jobs` call's own saved output, its result is previewed as a direct read of it would be, while
the view's own fields stay whole.

`presentation` precedes `result`. When arrays or objects were cut, `presentation.shape` describes
the whole result: objects list each member's shape under its own name, and a member only some
objects have includes `absent`, as in `"boolean|absent"`; arrays are `[count, element]`, with `"min..max"` when lengths vary and `[0]` when always empty;
types that vary are joined as `"string|null"`, or `{"|": [...]}` when one is a container; objects
with more than 100 members read `{"*": value, "#": count}`. A shape over half the budget collapses
its deepest levels to `"{…}"` and `[count, "…"]`.

`presentation.truncated` lists each cut in its own unit:

- `{field, total_lines, next_start, next_offset?}` for a string, with the exact position to
  continue from; `next_offset` is present only when that position is inside a line.
- `{field, total_lines, next_start, tail_start}` for a command stream shown around a marker line:
  lines `next_start` up to, but not including, `tail_start` were left out.
- `{field, shown, total_elements, kept?}` for an array.
- `{field, shown, total_members, kept?}` for an object.
- `{field, cuts}` for further cuts within `field`, beyond the first 32 listed.

`kept` lists the index ranges shown, as `[[first, last], ...]`, when a complete field inside an
array or object keeps an element beyond the leading ones; such records are always listed. Reading
a cut array or object continues at its first value not shown: `start` is one-based, so without
`kept` that is `shown + 1`, with `unit` `elements` or `members`. Finished jobs with incomplete captures
include an `Output incomplete; captured fields remain readable with jobs({job, field}).` notice. These rules also apply after session resume and to
completed remote jobs.

## Script result presentation

The enclosing script's `.result` is `{value, console?, stderr?, failure?}`. `console.log` and
`console.error` are captured separately; each unused field is omitted. Existing JobViews such as
`tool.jobs({job})` reads are not wrapped again.

Presentation never changes the full saved return value. Default script output retrieval returns
the composed script payload; explicit field selections read saved script data. Logging and
returning the same data explicitly produces both outputs.

## Paging, searching, and querying

Explicit `jobs({job})` selections return a view whose `presentation.preview` is one page of the
selected field, in that field's own unit:

| Field | Selectors | Page |
| --- | --- | --- |
| Text: a string, a number, boolean or null, or a capture that is live or unfinished | `start`, `offset`, `limit`, `pattern`, `context` | `lines`, `total_lines`, `next_start`, `next_offset` |
| A JSON object or array | `start`, `unit`, `limit` | `elements` or `members`, `total_elements` or `total_members`, `next_start` |
| A JSON object or array, filtered by `pattern` or `query` | `start`, `unit`, `limit`, and `pattern` or `query` | `matches`, `total_matches`, `next_start` |

`start` and `limit` page lines of text or values of JSON, and `pattern` filters either. `unit`
names what `start` counts, as the page it continues names its values: `lines`, `elements`,
`members` or `matches`. A `start` past 1 on JSON requires it, and any `unit` must match the field's
pages: a capture read as lines while its job ran can be JSON once it finished, and a line position
does not apply to it, so such a read is rejected and the field is read again from `start: 1`.
`offset` and `context` apply only to text, and `query` only to JSON; using them with the other kind
of field is rejected with an error naming the field's kind. Selectors that only restate their defaults
(`start: 1`, `offset: 0`, `context: 0`) select nothing, so they are accepted with either kind of
field. Job metadata is never truncated.

```js
// Read part of a text field, search it, and continue a long line.
jobs({job:42, field:"/result/stdout", start:300, limit:80})
jobs({job:42, field:"/result/stderr", pattern:"(?i)error|warning", context:2})
jobs({job:42, field:"/result/stdout", start:22, offset:54, limit:100})
// Page a JSON array, then continue at the returned position.
jobs({job:42, field:"/result/stdout/items", start:201, unit:"elements", limit:50})
// Keep the elements whose JSON mentions a name.
jobs({job:42, field:"/result/stdout/items", pattern:"\"api-[0-9]+\""})
// Select within JSON.
jobs({job:42, field:"/result/stdout", query:"$.items[?@.status.phase == 'Failed'].metadata.name"})
```

Pass the `field` from a capture or truncation record straight back to `jobs`. It is a JSON Pointer:
`/result/content` selects a file's content, `/result/stdout` and
`/result/stderr` select process streams. For scripts, `/result/console` selects `console.log`
text, `/result/stderr` selects `console.error` text and `/result/value` selects the JavaScript
return. Append pointer segments for nested data, for example `/result/value/items/0` for the
first array element. Escape `~` as `~0` and `/` as `~1` within a key. For example, the search
matches for `src/main.rs` are at `/result/matches/src~1main.rs`. The empty
pointer `""` selects the whole saved output, the members of `{"result": ...}`. `limit` is 1–1000
lines, values, or matches (default 100). Output inspection returns immediately; it does not wait
for new output.

### Text pages

`start` is one-based (default 1); `offset` is a zero-based UTF-8 byte offset within that starting
line (default 0). `context` is 0–20 surrounding lines (default 0), and positive context requires
`pattern`. Pages hold up to 32 KiB of JSON-encoded line content; `field` is omitted when it is the
field the model asked for. `next_start` is absent when no continuation remains, and `next_offset` is
present only when the next position is inside a line. `lines` has one entry per returned line (or
fragment of an oversized line): a string for a plain read, and `{line, text}` with the one-based
source line number for a search. Empty fields have zero lines; a final unterminated line counts,
and a trailing newline does not add an empty line.

Pages prefer whole lines; oversized lines are split at UTF-8 boundaries. The page budget may return
fewer lines than `limit`: use the returned position rather than computing `start + limit`. Offsets
beyond a line or inside a UTF-8 character are rejected. A start past the available lines returns an
empty page with the total. Regex matching is case-sensitive unless inline flags override it.
Matching supports lines up to 64 MiB and reports an explicit resource error for larger lines;
ordinary paging can still read those lines.

For closed fields, a missing `next_start` means no selected content remains. For running fields,
`total_lines` describes currently captured output, and the numeric next position can be retried
after yielding with `wait`, even when no content is currently available. Unavailable output omits
`total_lines`; known empty output retains zero. Repeat the field, regex, and context when continuing
a search; overlapping match context is reconstructed from saved text. Live searches defer incomplete
lines and context windows until more output arrives or capture closes. A wait timeout never stops
the original job.

### JSON pages

`start` is the one-based first element or member (default 1), so element `/items/0` is `start: 1`;
past 1, `unit` is `elements` or `members`, or `matches` on a page filtered by `pattern`.
A page holds whole consecutive values in source order within 32 KiB, member names and text
included, so it may return fewer than `limit`: continue at `next_start`, which is absent at the
end. A first value that is not whole within the page is sampled as a preview is, within the page
budget, with the page's `shape` and `truncated` records at that value's own pointers, for scripts
and the model alike; select those pointers to read further into it. A member name longer than the page budget is still shown whole.

`pattern` keeps the elements or members whose compact JSON text matches, with text's regex rules:
a member's text is its name, a colon and its value, and strings appear JSON-escaped. The kept
values are `{at, value}` matches like a query's, with `total_matches` counting all of them in the
field; `start` and `next_start` are positions among the field's elements or members, so a search
continues as a text search does. Like a query, a pattern reads the field into memory, up to 64 MiB
of JSON text.

### Queries

`query` is a JSONPath (RFC 9535) query over the selected JSON field: `$` is that field. Filters can
use `length()`, `count()`, `value()`, and regular expressions with `match()` (the whole string) and
`search()` (any part), as in `$[?search(@.title, '[Ee]ncoder')]`. A query that does not parse is rejected with this filter form. Matches
are `{at, value}` in document order, duplicates included, where `at` is the match's pointer in the
saved output, ready to use as `field`. They page by `start` with `unit: "matches"`, counting matches from 1,
with `total_matches` counting all of them. Numeric comparisons use double precision. When nothing
matches, the page carries the filtered field's `shape`, which shows the member names a query or
pattern can use.

A query reads the selected field's JSON into memory, up to 64 MiB of JSON text; a larger field is
rejected, so query a field within it. This limits a query's input, not its evaluation: once it
starts, a query runs to completion, and queries that repeat selectors can produce many duplicate
matches.

## Script calls on a connected root

When an agent works on the session's root, the
[daemon or tethered terminal running its script](../scripting/introduction.md#where-scripts-run)
can perform built-in `read`, `glob` and `search` calls there without a round trip per call.
This applies when all calls issued in a JavaScript turn are eligible reads without a
`target`. A turn that also issues a command, a `wait`, a `receive()` or another server request
goes to the server as a group. For example, both calls in
`Promise.all([tool.exec({command: 'pwd'}), tool.read({path: '.'})])` go through the server.
A later turn can still run reads locally while a server request is pending.

For local reads, JavaScript receives the complete results. The server records successes in
batches as jobs under the script, with their arguments, status and output locations. You can
select a recorded call in the terminal or web client even while the script is running.
On interruption the root tries to send pending records before the script stops. A daemon
resumes delivery when the server reattaches. Undelivered records can be lost if the server
or daemon exits, the tether drops or the server forces cancellation after 250 ms.

The server saves directory listings, skipped files and fields up to **512 bytes** in the
result itself. You can read them in full even when the root is offline. The limit applies to
file text, the JSON `paths` array or the JSON `matches` object. For larger fields the root
saves a snapshot in a [spill file](#spill-files). The server keeps up to 512 bytes of text,
ending at a UTF-8 character boundary, but no prefix of a JSON snapshot.

Calls specifying `target` (even `root`), paths outside the authorization root, images and
failures go through the server. The server saves the script's own console and return value
as usual.

The stored prefix is **not** the preview limit. Selecting the call loads its normal preview
from the root as needed. For example, an 800-byte, ten-line text file fits in the preview:
you see the whole file while connected, without opening another page. For large glob or
search results the root can send just the preview or requested page, including any shape,
counts and continuation, rather than transfer every path or match. This includes pages
selected by `pattern` or `query`.

If the root is unreachable, the viewer still shows the saved text prefix and any skipped files.
It marks paths or matches kept only on the root as unavailable, not empty. If the root answers
but cannot read the snapshot, the viewer reports it as missing or unreadable. The call record
and the script's own saved output remain available. Inspection never reruns the call.

## Spill files

The database holds at most 4 MiB per captured field. Larger fields spill to files but still
support previews, paging, searches, queries and whole reads in scripts. A large `fetch` body
is the exception: the result gives you its path instead.

| Field | Where its bytes are |
| --- | --- |
| `fetch` body over 4 MiB not saved to `save_to` | A new file on the target that fetched it; the result names it as `body: {kind: "file", path, bytes}` ([HTTP](http.md)) |
| `exec` `stdout` or `stderr` over 4 MiB | A new file on the target that ran the command, holding the whole stream as text |
| [Local script calls on a connected root](#script-calls-on-a-connected-root): `read` text, `glob` paths or `search` matches over 512 bytes | A snapshot on the root |
| Other `search` matches and `glob` paths, script `console`, `stderr` and returned values, MCP text, over 4 MiB | A new file on the session host |
| `read` of more than 4 MiB of text, even if the file was smaller when opened | A new file on the target that read it, holding the original text |

On a standalone host or execution target, spills go under `~/.cache/skyhook/spill/<session id>/`
(`$XDG_CACHE_HOME` replaces `~/.cache` when set). On Unix, Skyhook refuses a session directory
that is a link, belongs to someone else or grants any group or other access. On Windows,
`%LOCALAPPDATA%\skyhook\spill\<session id>\` inherits access from its parent. The path must
be Unicode on either platform.

Closing a session leaves its spills in place. You can remove cached spills when you no
longer need them; the session still opens, resumes and replays. A Skyhook server keeps its
own spills in `users/<id>/spill/<session id>/` and removes them when you
[delete the session](../guide/server.md#deleting-a-session). It also tries to remove that
session's script snapshots on a reachable root daemon. Those files can remain. Other
spills on the root, a tethered terminal's cache and other targets' caches stay in place.
Deleting an account leaves all those caches in place.

The TUI's job card shows each field kept in a file, as `<field> · file on <machine> · <bytes>
bytes` with the file's path under it, to open there. The machine is `the session host`, or the
name of the target holding the file.

If the connected root cannot save a local script snapshot, the server handles the read
instead. For ordinary spills, if the directory cannot be created or written, the call fails
and the session goes on: a `fetch` or `read` fails; a command's call fails with the
output it had sent; a stream to the session host fails its call with the 4 MiB it had, marked
incomplete; and a job whose result holds a part that cannot be kept fails with no result saved.
The failure says why, such as `storage full`, and on which machine: the file it could not keep
belongs in that machine's spill directory. A result references a snapshot, fetch body or
command stream only when the file is complete. A command stopped by its `timeout` leaves
the file of what it had written, which reads like any other.

What a read of such a field does depends on who holds the file:

- **Session-host files** are read as the database is. A detected JSON value stays JSON.
- **A command's stream** is plain text, never read as JSON. The session keeps the first 4 MiB as
  they arrived and the last 16 KiB and line count the target reported, so previews show both ends
  and `total_lines` as for any stream, with no connection. Anything more, a page of its middle,
  a `pattern` search, a `query` or `pattern` over the result that contains it, or a script's
  whole view, is read from the file across the connection to the target, as far as the target
  counted when it wrote it.
- **Glob paths and search matches on the root** are read as JSON. A preview scans the
  whole saved array or object. A page within it can stop after reading the selected field.
- **A text file snapshot** is checked for UTF-8 and NUL bytes and counted as the target
  writes it. The target sends the counts and up to the first 64 KiB for the preview
  (up to 512 bytes for [local script calls](#script-calls-on-a-connected-root)). Later
  pages, searches and whole reads use the snapshot, never the source. If the source changes
  during the read, the snapshot holds the bytes the target actually read.

While a command whose stream passed 4 MiB still runs, its target reports the stream's latest
16 KiB and its line count so far, at most four times a second and once more when the stream
ends before the command does: a page of the running field
reads its first lines and its latest ones, with the running `total_lines`, and an empty page for
the lines between, which are readable when the command ends. The automatic preview shows
the end of the last line even if its beginning falls outside the reported 16 KiB. To continue
from that preview, use its `next_start` and `next_offset` while the position is still held.

A read across the connection can be cancelled like any call, and a target that is slow to answer
delays no other read of saved output. The session's root can search a text snapshot or command
stream it holds and send only the selected page. A named target never receives the `pattern`:
the session searches its bytes, which can transfer the whole field. A `query`, or a `pattern`
over a result, reads the field into memory within the 64 MiB limit. The script's memory
bounds its whole view.

The session can read its own spills without a new file approval, even after reopening. This
includes using a returned `fetch` path with `read` or as the source of a `copy`. A remote connection
still needs the usual route approval. Other paths in the spill directory follow the normal
rules for reads outside the workspace.

A file on a target is on the machine the call reached: the target, and every target its
connection passed through, as the session defined them then. Once `target_add`, or the
configuration a session resumes under, redefines one of them the same name may reach another
machine, so a field kept in a file there
reads as `saved output for <field> is no longer available`, and a `fetch` body's path there is
a path like any other.

Saved bytes that cannot be read, because a file is gone, cannot be opened or read, is no longer
a regular file, holds less than was saved, or its target cannot be reached, fail the read with
`saved output for <field> is no longer available`. The rest of the job stays readable: a preview
shows a command's stream or text snapshot from what the session holds. The model sees
unavailable JSON snapshots and session-host fields as empty, marked incomplete in
`presentation.captures`. For a JSON snapshot the viewer instead shows the field name
and a read error. The job card shows why a
session-host file cannot be read (`not found`, `permission denied`, `not a regular file`,
`shorter than was saved`). A session-host file that fails while a read is under way fails that
read, preview included, the same way; the next read shows the field as empty.

## Persistence and live output

Reads are repeatable and survive session resume while the [spill files](#spill-files) they
need are reachable and unchanged. Finished jobs with retained partial output have
an `Output incomplete; captured fields remain readable with jobs({job, field}).` notice, including when viewing the final captured page.

The view's `presentation.captures` lists captures that are not a finished part of the result,
live, unfinished, or abandoned output, even without a structured result:

```json
[{"field":"/result/console","complete":false}]
```

`complete: false` means the capture is still live or incomplete; in particular, a partial JSON capture must not be treated as a valid JSON value.
A finished job lists no capture that took nothing.
Select a descriptor's `field` to page or search its retained bytes as text. Capture descriptors survive
failures, cancellation, and session resume even when there is no structured result containing
those fields. Empty or absent result fields are not fabricated to represent partial captures.

Local captures, including script console output, can be read while running. Remote captures
become available as they are transferred; inspecting already-transferred output does not require
reconnecting to the remote machine.

The TUI's job card shows the structured result and previews any available captures not
represented there. This exposes both process streams while live and preserves stderr and exit
status on completion. While a job runs, each capture shows its latest lines, up to 20 within a
page's bytes, and follows them as output arrives. Under the preview the card shows each
[file](#spill-files) a field is kept in, with its target and size; the rest of a truncated field
is the model's to read with `jobs`.

Recorded model requests keep the previews, pages, and notifications the model actually saw;
they are not regenerated from saved output.
