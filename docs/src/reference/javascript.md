# JavaScript runtime

## Supported globals and concurrency

Scripts run in V8 with the standard ECMAScript built-ins, including `Intl`, `Temporal` and
`Uint8Array.fromBase64`, `.fromHex`, `.toBase64()`, and `.toHex()`. `WebAssembly` and
`Atomics.waitAsync` are not available. Scripts compute in UTC whatever the host's time zone, so
local-time `Date` methods and `Intl` and `Temporal` defaults use UTC; an explicit `timeZone`
still applies. The runtime adds:

- `performance.now()` for measuring elapsed milliseconds;
- `queueMicrotask(callback)`, which ignores the callback's return value;
- `await sleep(ms)` for asynchronous waits, resolving to `undefined`. The delay must be a
  nonnegative number of milliseconds, including fractions. An invalid delay or one beyond the
  host clock's range throws a `TypeError` at the call.
  Sleeps stop when the script is cancelled, and unawaited sleeps do not keep it alive;
- `setTimeout`, `setInterval`, `clearTimeout` and `clearInterval`, passing extra arguments to the
  callback. A missing, negative or `NaN` delay is 0; a delay beyond the clock's range throws the same
  `TypeError` as `sleep` rather than firing early. Timers due at the same time run in the order
  they were set. Pending timers do not keep the script alive. An exception a timer or
  `queueMicrotask` callback throws, or a rejection of the promise an async one returns, is
  written to `/result/console` as `Uncaught …` without ending the script;
- `TextEncoder` and `TextDecoder`, for UTF-8 only: encoding writes an unpaired surrogate as U+FFFD,
  and a decoder for any other label throws a `RangeError`. `{fatal: true}` makes malformed input a
  `TypeError`, and `ignoreBOM` keeps a leading byte-order mark; `{stream: true}` is not supported;
- `atob` and `btoa`, which throw an error named `InvalidCharacterError` for input that is not
  base64, or for characters above U+00FF, and a `TypeError` without an argument;
- `structuredClone(value)` for values V8 can serialize, cycles included, such as `Map`, `Set`,
  `Date`, `RegExp`, errors, `ArrayBuffer` and typed arrays. Functions, symbols, the runtime's own
  objects (`URL`, `URLSearchParams`, `TextEncoder` and `TextDecoder`) and other values
  it cannot clone throw an error named `DataCloneError`, as does a non-empty `transfer` option, and
  a copy whose buffers exceed the ArrayBuffer storage limit throws a `RangeError`;
- `URL`, with `URL.canParse` and `URL.parse`, and `URLSearchParams`, following the WHATWG URL
  standard: an invalid URL throws a `TypeError`, as does a missing required argument, and a URL's
  `searchParams` and `search` stay in step;
- `pool(n, source, worker, {wake})` for bounded concurrency. The result is an async iterator
  in completion order. `n` must be a positive integer. A worker's thrown value is reported
  as `error` instead of `value` and other tasks continue. `wake` is optional;
- `await receive()` waits for the next JSON value sent to the script's own job ID with
  `control({job: scriptJobId, send: value})`; the script must be launched with `bg: true`. Values
  arrive in order. Calling `release()` on a receive you no longer await hands its value, taken or
  not, to the next `receive()`.
  This is script input, not child-agent input: agents receive owner updates automatically.

## Bounded concurrency

`pool(n, items, worker)` snapshots an array or other iterable and calls `worker(item, index)`.
`pool(n, [fn1, fn2, ...])` calls each function without arguments. An invalid worker or task
throws before any task starts. Both forms yield `{index, value}` or `{index, error}`.
Use `for await` to process results as they arrive. Breaking out of the loop stops scheduling
and waits for running work to finish. `Array.fromAsync` collects the records in completion order:

```js
return await Array.fromAsync(pool(2, [async () => 1, async () => 2, async () => 3]));
```

A `Map` is a live queue instead of a snapshot. `pool(n, queue, worker)` consumes entries
in insertion order as slots open. Add work with `queue.set(key, item)` in the loop. Entries
not yet taken stay in the queue if you break early.

```js
const queue = new Map([[1, 1]]), squares = {};
for await (const r of pool(2, queue, async n => n * n)) {
  if ("error" in r) throw r.error;
  squares[r.key] = r.value;
  if (r.item < 4) {
    for (const child of [2 * r.item, 2 * r.item + 1]) queue.set(child, child);
  }
}
return squares;
```

For work discovered on demand, `pool(n, next, worker)` calls `await next(running, free)`
with a `Map` of active keys to their items and the number of free slots. Return an iterable
of fresh `[key, item]` pairs, such as a `Map`. Surplus items start in order before `next` is
called again. Returning no new work while tasks are active waits for a completion or wake.

Both keyed forms use string or number keys, call `worker(item, key)` and yield
`{key, item, value}` or `{key, item, error}`. Entries for active keys are dropped. To retry,
enqueue the key after its result is yielded. Iteration ends when nothing is running and no
more work is offered.

Pass `{wake: receive}` as the fourth argument to also yield `{wake: message}` for background
input while work runs. A `wake` function is raced against completions. A pending receive is
released when the iterator closes, so its input goes to the next `receive()`.

## Memory limit

Each script call has a **512 MiB JavaScript heap limit** for its objects and strings, and
separately up to 512 MiB of ArrayBuffer and typed-array storage at once. Freed memory restores
capacity; neither is a cumulative allocation, execution-time, or token budget.

An ArrayBuffer or typed-array allocation beyond its limit throws a `RangeError`, which scripts can
catch. Exceeding the heap limit ends the script, which cannot catch it, with the error
"JavaScript heap limit (512 MiB) exceeded",
and the call fails even if the script went on to return. Keep headroom for temporary allocations
during result conversion and serialization.

This is not a total process-memory limit. Rust-side tool results, host bookkeeping, and
other native allocations are outside the budget, and concurrent script calls each have
their own allowance.

## Saved output and serialization

A result field that holds JSON, such as a command's JSON `stdout`, arrives as the decoded value.
`JSON.parse` given an already-decoded object or array returns a copy of it, so parsing such a
field works whether it arrived as text or as the value.

Read or search saved command output with `tool.jobs({job: commandJobId, field: "/result/stdout"})`.
A `jobs` read returns the existing JobView for that job; it does not add another wrapper.
Field-selected output is a job view, not a raw string: the page is in `presentation.preview`,
as `lines` of text, `elements` or `members` of JSON, or query `matches`, with pagination metadata
alongside it. Field, pagination, search, and query selections omit image attachments; whole-output
reads can attach saved images.

## JobView response contract

Direct model calls and JavaScript tool calls return the same `JobView` envelope:

```text
id?: number
state?: string
result?: JSON
error?: string
meta?: JobMetadata
presentation?: Presentation
```

Tool results omit absent fields and empty lists at every level. Scripts read a field the
response's schema declares but it lacks as `null`: `r.id` and `r.meta` are `null` on an ordinary
completed call. A field whose absence stands for a value reads as that value: an absent `state`
reads as `"completed"`, and empty text, an empty list, a zero count or a false flag left out of a
result reads as `""`, `[]`, `0` or `false`, so `r.result.stdout` is `""` for a command that
printed nothing. Such a field stays out of the view's own keys and JSON: `Object.keys(r)`,
`JSON.stringify(r)`, a copy such as `{...r}` and a returned `r` leave it out. The model's views
stay sparse. Fields inside a paged `jobs({job})` result are not filled, since a page may omit them.

A completed call with nothing more to read or resume (no truncation, page, capture, question,
notice, or retained child that input resumes) omits `id` and `state`. `result` is the native tool payload. It is present exactly when the job
has a result, and a loaded literal `null` result stays `result: null`. A tool with nothing to
return, such as `tool.control({job: id, send: value})`, completes without a result. `meta` is absent on an ordinary
successful foreground call. Background handles, listings, inspections, and failures carry `meta`
with what the caller does not already know: `tool` and `name` except in the response to the
caller's own foreground call, `target` and `workspace` only when they differ from the caller’s,
and `code` for a denial. For calls made through a script, `parent` identifies the script job.
In [job listings](tools.md), `owner` identifies another agent whose job this is.
A pre-admission failure lacks `id`, as does a call the runtime could not make
at all: a tool that is no longer available, or a call interrupted while the session was not
running, is answered with this same failure shape.

`presentation` is absent when a successful foreground response has no truncation, page, capture,
question, or notice. When present, it groups `preview`, `shape`, `truncated`, `captures`,
`question`, and `notice`, each present only when it has content, and precedes `result`. Read a
text page as `r.presentation.preview.lines` and a question as `r.presentation.question`,
`{questions}`. Presentation never shortens a question. A script never sees a question its
`tool.agent(...)` child asks: the call keeps waiting for the child's result while the question
reaches the script's agent as a job event, and a foreground script's own call moves to the
background so that agent can answer (see
[delegation](../scripting/jobs-and-agents.md#delegation-and-child-input)).
Truncation entries keep their source paths rooted at `/result/...`.

JavaScript receives complete data; model views may shorten fields as described in
[saved job output](job-output.md#automatic-previews). A field kept in a
[spill file](job-output.md#spill-files) is read whole into the script like any other, so a large
one counts against the heap limit. A returned tool response keeps its own
fields whole in the script's own preview, and its result is previewed as a direct read of that
result would be; a page a `jobs` read returns is a presentation already and stays whole.
A value taken out of a response, such as `response.result`, is shortened like any other returned
value.
A generated `.result: T` line in a tool description gives the type of the native payload,
not the whole `JobView`. A successful `jobs({job})` read of a failed job returns its failed
`JobView`. `response.unwrap()` checks the observed job state and therefore throws for that view.

## `response.unwrap()` and native results

Unwrap a builder to get the native payload directly:

```js
const data = await tool.read({path: "README.md"}).unwrap();
```

`await call.unwrap()` has the same effect as awaiting the builder and then calling
`response.unwrap()` synchronously on the resulting `JobView`. Both give you `response.result`
when the job completed, or `null` if it completed without a result. For failed or pending jobs,
the builder's `unwrap()` rejects and the response's `unwrap()` throws. The error carries
`error.response` (the envelope), `error.output` (its `.result`), and `error.job` and `error.code`
when the response has an `id` or denial `code`.

The method is non-enumerable and runtime-only: `Object.keys`, JSON serialization, logging,
returning, and saving the envelope retain plain JSON. Nested payloads, JSON copies, and
`receive()` values are not decorated.

`jobs({job})` reads already return views, so read their `result`, `presentation.preview`,
`presentation.captures`, or pagination rather than unwrapping them. A script's whole-output
`jobs({job})` read holds the target's complete result, never a preview: previews apply only to
what reaches the model, such as the script's own returned value. Operational tool failures are
failed views rather than JavaScript throws; programmer, serialization, `receive`, and sleep errors
still throw.

The runtime does not provide Node.js APIs or `fetch`. Scripts cannot import modules, including
the runtime's own.

## Script results and failures

A script's `/result` is `{value, console?, stderr?, failure?}`. `/result/value` holds the
JavaScript return, or `null` without a return. `failure` is absent unless a failure has details.

`console.log(...values)` writes to `/result/console` and `console.error(...values)` to
`/result/stderr`. Both write a line of space-separated text, formatting objects as JSON.
Each field is omitted if unused. Logging a diagnostic does not fail the script.

Inspect either field while the script runs or after it finishes, for example with
`tool.jobs({job: scriptJobId, field: "/result/stderr"})`. Inspections read the currently
available output; they do not subscribe to future writes or wait for script completion.

There is no fixed console-capture size cap. Disk capacity and I/O failures still apply.
Automatic previews can shorten displayed output without discarding captured output; use
[paging, search, or queries](job-output.md#paging-searching-and-querying) to inspect more. The **16 MiB limit applies to JavaScript
source**, not console capture.

On a script execution failure, both captures are kept. `value` is `null` unless only the
returned value's conversion failed. The enclosing JobView is `failed` and carries its `error`
(not copied to `stderr`): the thrown error's message and stack,
or the JSON of any other thrown value. The message leads with the error's name unless it is
plain `Error`. Stack frames are `line L:C` positions in the submitted body's own
lines and columns, or `end of source` for a syntax error where input ended early; frames outside
the body are left out, and the callers an `await` resumed are shown as `at async` frames. Console text belongs to the script result, not job metadata.

`failure` holds a thrown error's other properties: its `cause` and enumerable properties, such as
the `job` and `code` of an unwrapped failed response, whose full view `tool.jobs({job})` reads.
It is absent when there are none, so use the enclosing JobView's `state` and `error` to determine
whether execution failed. Automatic previews can shorten it.

Returned values convert to JSON:

- As in `JSON.stringify`, an `undefined` member is omitted, a top-level `undefined`, an
  `undefined` array element or a non-finite number becomes `null`, a `toJSON` method's result
  stands in for its object (a date becomes its ISO string, a `URL` its `href`), and other objects
  become their own enumerable string-keyed properties.
- Where `JSON.stringify` would throw or lose data, a value takes its natural form: a `BigInt`
  becomes its decimal string, a typed array an array of its elements, an `ArrayBuffer`,
  `SharedArrayBuffer` or `DataView` an array of its bytes, a `Set` an array in insertion order, a
  `RegExp` its text such as `"/x+/g"`, and a boxed primitive its value. A `Map` becomes an object
  when its keys are strings or finite numbers that stay distinct as names, and an array of
  `[key, value]` entries otherwise.
- Promises, builders and other thenables anywhere in the value are awaited.
- An `Error` becomes an object of its `name`, `message`, `cause` and other properties.
- An unpaired surrogate in a string becomes U+FFFD.
- Anything else is a problem at its path, such as `$.items[2]`: functions, symbols, `WeakMap`,
  `WeakSet`, `WeakRef` and `FinalizationRegistry` objects, cycles, unpaired surrogates in keys,
  nesting deeper than 100, and a member whose getter or `toJSON` throws or whose promise rejects,
  reported with its error's message.

Conversion runs after the body returns, so the body's own `try`/`catch` cannot catch its problems.
A value with problems still fails the script, with an error listing them by path, but its saved
`value` keeps everything else, with `null` in place of each problem; captured console text is
kept as on any failure.

Tool arguments convert the same way when the builder is made, so a problem throws at the call:
`undefined` properties are omitted, while `undefined` array elements, promises, builders and
unpaired surrogates are problems too. The converted argument must be an object.

## Builder execution and policy

A builder takes its tool's arguments as one object; omitted values receive the tool's normal
defaults.

Awaiting, returning or unwrapping the same builder reuses one execution. Returning builders
recursively executes independent branches concurrently. Only returned values expand: inside
the body, `await {a: builder}` awaits the object, not its members, so await each builder or
use `Promise.all`. Calls use the same capabilities, approvals, path access checks,
and result shapes as direct tool calls. Scripts cannot invoke the `script` tool recursively.
[Where the script runs](../scripting/introduction.md#where-scripts-run) determines who sees
those results and where [intermediate output](job-output.md#script-calls-on-a-connected-root)
is saved.

Failed tools retain any partial output (including captured process output on timeout) in the failed
JobView's `.result`; JavaScript operational failures do not reject the builder promise. Use
`await call.unwrap()` or `response.unwrap()` when failures should throw rather than be handled
as data. Programmer and serialization errors are not operational tool failures and still reject/throw.

See [scripting introduction](../scripting/introduction.md) for lazy-builder examples and
[jobs and agents](../scripting/jobs-and-agents.md) for background work and child input.
