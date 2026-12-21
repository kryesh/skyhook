# Skyhook

Skyhook is a Rust workspace for running LLM coding agents.

Follow the [architecture](docs/src/development/architecture.md) and
[trust model](docs/src/development/trust-model.md). Keep both accurate in the same patch as
changes to what they describe.

## Approach

- Solve the problem requested. Do not invent requirements, anticipate hypothetical callers or
  expand the scope.
- Understand the problem before accepting the proposed solution. Consider whether removing
  or simplifying existing behaviour solves it.
- Before editing, trace the current behaviour, find the code that owns it and look for
  similar solutions.
- Establish why something fails. Check that the explanation accounts for what you observed.
  Fix the cause rather than hiding the symptoms.
- A possible misuse or edge case is not itself a problem to solve. Do not introduce or
  recommend unrequested restrictions, limits, confirmations or refusals.
- Challenge designs, including your own. Give honest recommendations based on practical
  consequences rather than reinforcing a suggestion. When a request conflicts with project
  style, point out the conflict, explain why it matters and suggest a better fit instead of
  refusing. Respect the owner's informed choice.
- Ask about decisions that genuinely need the owner's input, with concrete examples. Do not
  turn implementation choices into design interviews.
- Ask before changing, unrequested, anything a model reads, a config key or a CLI flag.

## Design

- Prefer less code through simpler structure, not denser expression. Question whether a
  mechanism is necessary before improving it.
- Write the straightforward solution first. Extract abstractions from concrete uses rather
  than designing them in anticipation.
- Before adding a check, consider whether anything actually requires it. If so, prefer a
  structure that makes the condition impossible.
- Give each rule one owner. Keep behaviour with the data it concerns. Distinguish duplicated
  knowledge from coincidentally similar code.
- Represent valid states directly with types. Parse external data at boundaries; keep strings,
  dynamic JSON and error-message interpretation out of domain logic.
- Keep one source of truth for each fact. Derive other representations from it. Prefer plain
  data and functions over layers of abstraction.
- Reuse existing mechanisms rather than building parallel ones. Delete superseded code paths
  and everything that served only them, including styles, operations and documentation.
  Leave no compatibility paths or notes that only record removals.
- Offer only what can be used rather than offering it and refusing it later.

## Mechanical sympathy

- Programs exist to make computers do things. Design for how computers actually work.
- Start with the data: its size, lifetime, layout and access patterns. Design algorithms and
  data structures together.
- Think through what the machine actually does. Account for every allocation, copy,
  indirection and computation, including those hidden behind abstractions.
- Choose representations that eliminate work. Favour cache-friendly layouts,
  predictable branches and SIMD-friendly operations.
- Consider costs at the frequency and scale at which they occur. Small costs compound.
- Do only the work the caller needs. Remove redundant work rather than caching it. Batch work
  where it reduces overhead without compromising responsiveness. Read, decode and hash the
  same data once.
- Count network round trips. Prefer async tasks on existing connections over new processes
  and connections.
- Avoid waste by design. Measure uncertain trade-offs.

## Project conventions

- Keep host concerns out of the library, product behaviour out of shared primitives and
  vendor behaviour in its dialect.
- A credential's failure never carries its value or where it is read from.
- Use normalized SQL with foreign keys, not JSON payloads for typed data. Preserve tool
  output as the model saw it.
- Protocol and format numbers move at most once per unmerged branch.
- Model-facing text addresses the model, stays general and reflects its actual capabilities.
  Tool definitions and argument constraints belong in schemas.
- Comments explain invariants, rationale and hazards. Do not narrate the code. Documentation
  describes behaviour, not implementation mechanics.

## Front ends

- Put shared rules on the display contract or in the server. Clients own presentation and
  interaction.
- Subscribe to changing data the client needs. Reuse state it already holds rather than
  requesting it again.
- Keep decisions in plain code you can test natively. Components draw state and expose actions.
- Share components and interaction behaviour. Screens own layout. Do not drive another
  component through its classes or rendered text.
- Adapt the same components to the available space rather than building separate versions
  for each device.
- Keep names, presentation and behaviour consistent across clients. Derive accessible names
  from what the controls visibly convey.
- Show labels, values, states, errors and meaningful consequences. Cut filler.

## Tests

- Test each behaviour at its owner. Test interactions at their boundary. Prefer extending an
  existing test over duplicating coverage.
- Test observable behaviour and contractual guarantees, not implementation details, compiler
  guarantees or the fact that code changed. Assert formatting only when contractual.
- Keep tests in the owning module. No production hooks for tests, dedicated test files,
  binary-spawn tests or `git` calls.
- Wait for observable state with bounded timeouts, never guessed delays. Investigate failures
  under load.
- Stress new or changed coordinating tests and read the summary; the command can succeed
  despite failures:

  ```sh
  cargo nextest run --workspace -E 'test(<name>)' --stress-count 200 --no-fail-fast
  ```

## Workflow

- For each independent effort, the parent agent owns an integration branch and worktree.
  Keep integrated work committed so children can build on it. Never commit to `main`. Stage
  there only when asked.
- Divide work by independently verifiable behaviour and ownership, not by file or
  implementation step. Give children the context they need and let them choose how to
  implement their units.
- The parent coordinates shared decisions. Agree on shared contracts before parallelising.
- For each unit, the parent creates a separate branch and worktree from the integration
  branch so agents never share a working tree or index. A child agent implements, verifies
  and commits the unit there.
- The parent reviews the diff itself, not just the child's summary. Check it against the
  request and the surrounding design. Look for unnecessary machinery.
- Integrate one reviewed unit at a time. The parent rebases the unit branch onto the latest
  integration tip, squash-merges it into the integration branch and verifies the integrated
  tree. Commit the verified squash there, then remove the unit worktree and branch.
- Each worktree uses its own `target/`. Build nothing under `/tmp`.
- Commit unsigned, without attribution or session lines. No generated output or scratch
  files. Push only when asked.

## Verify

Match verification to the change. For prose-only edits, check the diff and links. For
published documentation, follow the
[documentation checks](docs/src/development/documentation.md#build-and-preview).

Children format the code they change and run focused checks, including affected tests.
Stress new or changed coordinating tests as described above. Avoid duplicating checks
across agents. Rerun affected checks when edits or integration may invalidate earlier results.

For code changes, the parent runs full verification on the integrated tree:

```sh
just fmt
just lint
just test
```

Also run `just build-shims` and `just build-daemons` when their dependencies change. Use
`--workspace --all-targets` for direct Cargo equivalents of full verification.

When failures can be isolated, one full run can cover several reviewed units. Use focused
checks for earlier squashes and verify the combined changes in full before committing the
last squash.

Review the final diff against the request. Remove unrelated changes and temporary
instrumentation. Briefly report what changed, which checks ran and what they showed, any
assumptions and unresolved issues.
