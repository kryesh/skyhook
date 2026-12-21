# Skyhook

Skyhook is a Rust workspace for running LLM coding agents.

Follow the [architecture](docs/src/development/architecture.md) and
[trust model](docs/src/development/trust-model.md). Keep both accurate in the same patch as
changes to what they describe.

## Approach

- Solve the problem requested. Do not invent requirements, anticipate hypothetical callers or
  expand the scope.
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
- Before adding a check, consider whether anything actually requires it. If so, prefer a
  structure that makes the condition impossible.
- Put behaviour on the type that owns the data. A rule repeated at a second call site is in
  the wrong place.
- Represent valid states directly with types. Parse external data at boundaries; keep strings,
  dynamic JSON and error-message interpretation out of domain logic.
- Keep one representation of each fact. Prefer plain data and functions over layers of
  abstraction.
- Reuse existing mechanisms rather than building parallel ones. Delete superseded code paths
  and everything that served only them, including styles, operations and documentation.
  Leave no compatibility paths or notes that only record removals.
- Offer only what can be used rather than offering it and refusing it later.

## Cost

- Do only the work the caller needs. Remove redundant work rather than caching it.
- Prefer keyed lookups, incremental updates and batch processing. Read, decode and hash the
  same data once.
- Count network round trips. Prefer async tasks on existing connections over new processes
  and connections.

## Project conventions

- Keep host concerns out of the library, product behaviour out of shared primitives and
  vendor behaviour in its dialect.
- A credential's failure never carries its value or where it is read from.
- Use normalized SQL with foreign keys, not JSON payloads for typed data. Preserve tool
  output as the model saw it.
- Protocol and format numbers move at most once per unmerged branch.
- Model-facing text addresses the model, stays general and reflects its actual capabilities.
  Tool definitions and argument constraints belong in schemas.
- Comments explain invariants, rationale and hazards. Do not restate names. Documentation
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

- Test distinct behaviour at its owner, once. Prefer extending an existing test.
- Do not test compiler guarantees, implementation details, absence or code movement. Assert
  formatting only when contractual.
- Keep tests in the owning module. No production hooks for tests, dedicated test files,
  binary-spawn tests or `git` calls.
- Wait for observable state with bounded timeouts, never guessed delays. Investigate failures
  under load.
- Stress new or changed coordinating tests and read the summary; the command can succeed
  despite failures:

  ```sh
  cargo nextest run --workspace -E 'test(<name>)' --stress-count 200 --no-fail-fast
  ```

## Git

- Prefer maintaining an up-to-date integration branch for ongoing work. Staging a squash
  on `main` is also acceptable, but never commit to `main`.
- For each unit of work, the parent agent creates a separate branch and worktree from the
  chosen base (the integration branch or `main`). A child agent implements and commits the
  unit there.
- When the unit is ready, the parent rebases the working branch onto the latest base tip,
  squash-merges it into the base and verifies the merged tree. Commit the verified squash
  on the integration branch or leave it staged on `main`. Then remove the working branch
  and worktree.
- Each worktree uses its own `target/`. Build nothing under `/tmp`.
- Commit unsigned, without attribution or session lines. No generated output or scratch
  files. Push only when asked.

## Verify

```sh
just fmt
just lint
just test
```

Also run `just build-shims` and `just build-daemons` when their dependencies change. Use
`--workspace --all-targets` for direct Cargo verification.
