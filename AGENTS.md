# Skyhook

Skyhook is a harness for LLM coding agents: a library that runs them, a terminal and command
line that host it, a central server, and the daemons and shims their tools run through.

## Crates

Cargo workspace under `crates/`:

- `base` — `skyhook-base`: primitives every crate shares.
- `macros` — `skyhook-macros`: the derives `base` exports.
- `media` — `skyhook-media`: images, attachments and blob references.
- `display` — `skyhook-display`: the display interface as data both ends share.
- `skyhook` — the library: configuration, products, sessions, the agent harness, and the
  display interface as a host performs and serves it.
- `config` — `skyhook-config`: what a configuration file says of its targets, and where a
  user's configuration is kept.
- `worker` — `skyhook-worker`: the operations that run wherever tools execute, and the
  protocol a host drives them over.
- `root` — `skyhook-root`: the operations only a session's root serves.
- `link` — `skyhook-link`: both ends of the link between a server and the peers that connect
  out to it.
- `tools` — `skyhook-tools`: the target tools as specs.
- `schema` — `skyhook-schema`: the proc macro that builds the session journal's schema.
- `products/*` — one crate per product: `skyhook-security`, `skyhook-chat`.
- `apps` — `skyhook-apps`: the terminal UI, the command line, and the `skyhook` and
  `skyhook-security` binaries.
- `server` — `skyhook-server`: the central server and its binary.
- `shim` — the remote shim binary.
- `daemon` — the `skyhook-daemon` binary, which connects a machine out to a server.

What links what:

- The shim links `worker` and `base` only.
- The daemon links `link`, `root`, `config`, `worker` and `base` only.
- `display` and every crate it depends on build for the browser; `display` performs nothing.
- The server links the library and the products, never `apps`.
- A product is a library that composes the common primitives.

Design: `docs/src/development/architecture.md`. The server's security rules:
`docs/src/development/trust-model.md`. A change that touches a rule stated in either keeps
the rule, or changes the page in the same patch.

## Branches and worktrees

- `main` is its owner's. Never commit on it, merge into it, rebase it or push it.
- A feature branch is a long-lived branch made from `main` for one line of work. It collects
  that work until the owner merges it into `main`, and it is the branch the checkout is on.
  Make a new one, named for the work, only when the checkout is on `main` or the owner asks
  for a new line of work.
- A working branch is a short-lived branch made from the feature branch's tip for one piece
  of that work, in a git worktree of its own. Work handed to another agent, or done while
  other work is in progress, is done on a working branch.
- A change made alone in the checkout is committed on the feature branch directly. Nothing is
  committed on the feature branch from a worktree.
- Rebase a working branch onto the feature branch before its final verification if the
  feature branch has moved.
- A working branch lands on the feature branch as one squashed commit (`git merge --squash`),
  verified on the merged tree, with a message that says what changed and why. Its own commits
  are never merged or fast-forwarded in.
- Remove a working branch and its worktree as soon as it has landed.
- Each worktree builds into its own `target/`. Build nothing under `/tmp`.
- Agents' commits are unsigned (`git -c commit.gpgsign=false commit`,
  `git rebase --no-gpg-sign`) and carry no attribution or session lines. A signed commit is
  the owner's.
- Push only when the owner asks.

## Changes

- Stay within the requested scope and layer. Add nothing for a caller that does not exist yet.
- Ask before changing, unrequested: a tool's schema or description, a system prompt, any
  other text a model reads, a config key, or a CLI flag.
- Delete superseded code: no wrappers, shims or compatibility paths. Format changes are clean
  breaks.
- A removal takes every reference with it: tests, guards, fixtures, comments and docs that
  exist only for what was removed, or only to show it is gone.
- The best patch removes more than it adds, by simpler structure and never by denser code.
- If hardening a minor feature needs layers of mechanism, propose removing the feature.
- Split a file that grows large into modules.
- Commit no generated output, snapshots or scratch files.

## Structure

- Put a rule on the type that owns the data it governs, so every user of the type gets it. A
  condition repeated at a second call site is in the wrong place.
- When a fault belongs to a class, change the structure so the class cannot occur. Do not
  guard each instance, and add no special cases.
- Extend the shared mechanism rather than adding a parallel one. Ask before broadening scope
  to replace one.
- Offer only what can be used: leave what a session cannot use out of what it is offered
  rather than listing and refusing it. Ask before adding a refusal.
- Keep host concerns out of the library: logging, argument parsing and configuration files
  belong to the crates that host it.
- Vendor-specific behaviour lives in that vendor's dialect. Shared codecs, and their
  comments, tests and docs, name no vendor, backend or model family.
- A credential's failure never carries its value or where it is read from.
- Protocol and format numbers move at most once on an unmerged branch.

## Types

- Enforce invariants with types. What the compiler guarantees needs no guard and no test;
  retain boundary validation.
- Parse external data into enums and newtypes at boundaries. Keep string tags, dynamic JSON
  inspection and error-message interpretation out of domain logic.
- Represent valid states directly with enums or typestate, not sentinels, interdependent
  booleans or options, or initialization-only `None`.
- Keep one representation of each piece of data; convert at boundaries, not between layers.
- No parameter that only ever takes one value.
- Use normalized SQL tables, foreign keys and seeded dictionaries for repeated enumerations.
  No JSON payload columns for Skyhook-typed data, except a document the model received as
  tool output, stored as the JSON it saw.

## Cost

- Do only the work the caller needs. Remove redundant work rather than caching it.
- Answer a keyed question with a keyed lookup, not a listing filtered afterwards.
- Compute nothing that is then discarded.
- Read, decode and hash the same data once per request.
- Send what changed rather than the whole again.
- Match queries to their indexes.
- Count round trips where a call may cross a network.
- Size pools and runtimes for the role, not the machine.

## Text a model reads

- It addresses the model: what happened and what it can act on. No maintainer commentary, no
  justification, no remedy only a person can carry out.
- A tool argument's constraints live in its schema. Descriptions and prompts do not restate
  the schema, and tool definitions appear only in schemas.
- A prompt mentions only the tools, capabilities and agents its mode grants, and states
  general rules, none written for one case.

## Comments and docs

- Comments state invariants, rationale and hazards. None restates a name or signature,
  narrates the next lines or the wiring, or records how the code came to be.
- Docs describe behaviour and usage, each fact in one place. Keep implementation details out
  of user docs, keep the development docs accurate in the same change, and state no protocol
  or format numbers.

## Tests

- Test distinct behaviours, transitions and boundary parsing. Each behaviour has one owning
  test, in the module that owns the logic; callers do not restate it.
- No tests of compiler guarantees, of absence, of mechanism, or of moved code. Assert
  strings, formatting and serialization shape only when contractual.
- Reuse fixtures; merge redundant tests, not unrelated behaviours. A test that is cut names
  the test that still pins its behaviour.
- Wait for the relevant observable condition with a bounded timeout (`bounded` where a crate
  has it), never a guessed delay or an unrelated side effect. No `start_paused` with real
  child processes.
- A failure that appears only under load is a bug: investigate it. Stress new tests that
  coordinate tasks or gated provider steps; the command exits 0 even on failure, so read its
  summary:

  ```sh
  cargo nextest run --workspace -E 'test(<name>)' --stress-count 200 --no-fail-fast
  ```
- No test-only switch, feature, parameter or hook in production code. When a test is slow,
  fix the real cost it exposes. Suite time is a budget.
- Tests belong in a `tests` module at the bottom of the file containing the logic they test;
  tests of a module's functionality go in that module's top-level file. No dedicated test
  files.
- The unit suite spawns no built binary and runs no `git`.

## Verify

```sh
just fmt
just lint
just test
```

- When a crate the shim or daemon links changes, also run `just build-shims` and
  `just build-daemons`.
- `just test` is the only test recipe. For direct Cargo verification, use
  `--workspace --all-targets` so every crate's tests are included.
