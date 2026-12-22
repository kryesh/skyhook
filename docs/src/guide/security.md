# Security research

`skyhook-security` is a companion application built from the same library and terminal host as
`skyhook`. It researches a selected part of a target: a codebase, or without source a deployed
service or API, a network daemon or a binary, recording the flaws it finds,
how each entry point reaches them, the vulnerability candidates they support, reviews, and
empirical validation attempts. It is not a sound static analyzer: a flaw, route or candidate is
a research hypothesis, not proof that a path is executable or a vulnerability exists. Reports
identify assumptions and coverage gaps.

## Configuration

The companion reuses the ordinary user and workspace `config.yaml`: providers, model settings,
credentials, execution targets, and MCP servers are not copied into another file, and
`skyhook auth` manages the same credentials. Additional settings live in `security.yaml`, with
the same user-directory discovery and workspace overlay rules; the workspace file is
`.skyhook/security.yaml`. `--security-config PATH` selects one explicit security file and
disables discovery for that file alone; `--config PATH` independently selects the ordinary
configuration. `skyhook-security dump config` shows the effective shared configuration with
security modes, the run's delegation, and merged MCP entries applied, without opening a run or
session.
The embedded modes' instructions render for each agent, so the dump leaves them out.

Model assignments refer to the **configured** `provider/model` names, not the identifiers sent
to a provider; an assignment naming a model that is not configured stops the run before it
opens. A model can serve several roles, and several models can serve one role. The assignments
become the run's one [delegation](../configuration/delegations.md), `security`, in place of
those the shared configuration declares: agents are offered every model holding a role, in
configuration order, each described by its roles and its assignment's `hint`
(`Roles: explorer. Prefer for focused code exploration.`). These are model-selection hints rather
than mandatory bindings: orchestrators choose appropriate models when delegating, and models
holding no role are not offered as explicit delegation choices. The roles are `orchestrator`,
`explorer`, `validator`, `environment`, `poc`, and `reporter`; a role is not a mode name. With
no role hints configured, agents are offered no model.

```yaml
# Replace these names with entries in your ordinary config.yaml.
models:
  main/reasoner:
    roles: [orchestrator, validator]
    hint: Prefer for complex cross-component reasoning.
  local/coder:
    roles: [explorer]
    hint: Prefer for focused code exploration.

shortlist: high
```

For a new run, `--model` or `--delegation` takes priority. Next comes the last choice you
submitted for this product in this workspace, if still listed. Batch skips it. The default is
the first model holding `orchestrator`, otherwise the configuration's default model. Choosing
a model alone leaves agents no choice of model for their children. The root always runs in
`orchestrate`: there is no terminal mode switch or `--mode` flag. Children take their modes
from the agent tool.

`shortlist` is the CVSS 4.0 severity a candidate's review must score it at to go on to a
verdict; it defaults to `high`.
CVSS keeps an authenticated-user flaw with limited impact below that line, so set `shortlist: medium`
for web and other logic-heavy targets where such findings matter. The severity a candidate is
assessed at is the impact if its unresolved conditions hold, so uncertainty never lowers it.
`workers` is how many agents the orchestrator's scheduler runs at once (default 6). It
is the default for a new run; the run keeps what it started with. It guides the agents and is
not an enforced cap. See [`security.example.yaml`](https://github.com/kryesh/skyhook/blob/main/security.example.yaml)
for the complete shape.

Security settings can also add MCP servers (replacing same-named `config.yaml` entries) and
override embedded modes. A `modes` entry replaces that named embedded mode **whole**, including
its capabilities, instructions, and delegation hint. A parent must hold every capability its
child mode needs, which is why `orchestrate` holds `exec` and `network`. Every embedded mode holds
`read`, `mcp`, `agents` and `targets`, so its agents may work on the session's
[execution targets](execution-targets.md) too; the table below lists what each adds. All of them
stay subject to the usual approvals. The companion declares six
capabilities, which follow the same ceiling and delegation rules as built-ins:

- `security.research` permits recording research: components, states, paths, premises,
  flaws, candidates and their links, evidence, merges, statuses, assessments, and environments.
- `security.verdict` permits writing reports, with `write`; together with `security.research`, review
  verdicts.
- `security.test` permits recording tests. It is separate so a PoC agent can also record
  research without deciding verdicts.
- `security.scheduled` permits beginning the work the orchestrator's scheduler assigns; only
  the modes it launches, and `orchestrate`, which launches them, hold it.
- `security.coordinate` permits scheduling the run, recording the revision it examines and
  answering your request; only `orchestrate` holds it.
- `security.live` permits [live work](#live-work-and-reporting) against a running target.
  The modes whose work can need it hold it, with the parents that launch them; blocking it
  keeps a session from live work.

| Embedded mode | Security capabilities | Additional built-in capabilities |
| --- | --- | --- |
| `orchestrate` (root) | every security capability | `write`, `exec`, `network` |
| `target` | `security.research` | `exec`, `network` |
| `inventory`, `settle`, `chain` | `security.research`, `security.scheduled`, `security.live` | `exec`, `network` |
| `sweep-part` | `security.research` | none |
| `entries` | `security.research`, `security.live` | `exec`, `network` |
| `trace` | `security.research` | `exec`, `network` |
| `sweep`, `check` | `security.research`, `security.scheduled` | none |
| `probe` | `security.research`, `security.scheduled`, `security.live` | `write`, `exec`, `network` |
| `validate` | `security.research`, `security.scheduled`, `security.verdict`, `security.live` | `exec`, `network` |
| `environment` | `security.research`, `security.live` | `write`, `exec`, `network` |
| `poc` | `security.research`, `security.scheduled`, `security.test`, `security.live` | `write`, `exec`, `network` |
| `report` | `security.research`, `security.scheduled`, `security.verdict` | `write`, `exec`, `network` |

`orchestrate` cannot run without `read`, `agents`, `write`, `security.research`,
`security.scheduled`, `security.coordinate`, `security.verdict` and `security.test`: blocking any
of them is refused, and so is a `modes.orchestrate` entry without one, where its capabilities
are written. What a configured `orchestrate` lacks of the rest (`exec`, `network`, `mcp`,
`targets`, `security.live`) no mode of the session holds, as a block removes it; unlike a block,
which the session keeps, this follows the `security.yaml` read each time the session opens. Every
other mode needs `read` and `security.research`; those the scheduler launches need
`security.scheduled`, `validate` and `report` need `security.verdict`, and `report` needs
`write`. `probe`, the sweep of a path with something to run or observe, needs `exec`, or
`security.live` and `network`; `environment` needs
`security.live` and one of `exec` and `network`, and `poc` needs those and `security.test`. A
mode left short of what it needs, by a block or by its own entry, is not offered, and a warning
says so when the session starts.

`inventory` and `entries` hold `exec` and `network` for binary images and live enumeration,
which an agent reading code never uses; `inventory` holds them to launch `entries` too. A
`settle` agent deciding a premise the code alone
cannot decide may, in a session working live, run a bounded experiment or measurement in a recorded
environment, or have a child run it, and decide the premise from what it observed against its
control.

How far a child may delegate is set by its launch's depth. The embedded templates launch
coordinators (`inventory`, `sweep`, `check`, `probe`, `validate`, `poc`) with depth 2 and every other mode with depth
1, so any agent can delegate part of its work or a focused check when it is more than it can
cover well; agents may choose otherwise.

## Research pipeline

The root orchestrator drives the pipeline through delegated research modes; the research store
holds one graph of what the agents found and derives the work each part of it still owes.
`target` maps the code, binaries and interfaces into components, mapping
what it cannot read by what its material shows, and records the deployment premises,
settling those your request or the inspected deployment does, among them one per actor's
intended capabilities, per build or configuration option and per platform the code branches on, and each interface in scope under a short name;
when your scope includes dependencies, it records each locked version a published advisory
affects as a flaw at its manifest entry. If the session works live, the orchestrator arranges a
shared environment, serving the interfaces the map records, before the scheduler starts. A
shared environment is for the whole run, not a particular candidate.

`target` says of each component whether the run's scope includes it, and each component in scope
gets one `inventory` look, which the scheduler starts like any other work: it records the
entries an actor can drive in the component's files and interfaces, as paths from the entry with
what reaches the entry ahead of it, the input states taken in there, and the other states read
or written there, with each path's accesses. An entry is located where it is defined; one no
file defines is located at its interface's operation.

An entry is the first code particular to one route, command, job or event. What selects it (a
router, a dispatcher, `main`) and the checks and middleware ahead of it are not entries, and
what its handling calls is a stage of its path, whichever component holds it. A job, timer or
queued message it starts, or a later message on its connection, has an entry of its own. A
component reached only through entries elsewhere, such as a service layer behind an API, has no
entry: its look records the inputs taken in and the states kept there, links the inputs to the
recorded paths reaching them, and leaves its other accesses to those paths' sweeps.

A path is recorded by the look of the component owning its entry's location or, when that
component is outside the scope, by the look of the first component in the scope whose locations
or state its flow reaches. Other looks its flow enters that have entries of their own link their
states to it when it is already recorded; the path's sweep adds the other accesses. An input
state is read on every path whose flow reaches where it is taken in: the agent recording or
extending a path links it to the input states its steps take in, and the agent recording an input
state links it to the recorded paths reaching it. An input state no path reads is left over: its
component's next look links it once every other component's look owed for anything else is done
or exhausted.

A component too large for one agent is split by its look into groups of files it chooses, each
recorded by an `entries` child told what is already recorded there. The look then merges paths
recording one entry and states recording one storage, links the input states its children left
unlinked, and marks the component `inventoried` once its entries, states, accesses and files
are recorded.

A look records each path's steps as far as the code it read shows them, up to the hand-off to
the next component; the path's sweep follows them on until nothing the input influences is used
further, and what a look cannot resolve is recorded as context evidence without holding the
mark.

The components marked in scope are the run's **scope**. Code that only builds or tests the
target (build scripts, CI jobs, test suites, fixtures, benchmarks, fuzz harnesses) is outside it
unless your request names it. `target` records that exclusion and those in your request as
failing deployment premises, and maps the code outside the scope coarsely as components outside
it, build and test code first so that a broader pattern cannot take it in. Later work records no
component: a sweep gives a file no component owns to the component it belongs with, and a look
names such files in its reply, which the orchestrator has `target` map, marking each component
in or out of the scope. A merge keeps the surviving component in the scope if either was. A
path is in scope while its entry step lies in a component in scope, by the step's component or
the component owning its file. Every task begins with the scope: the components in it, their
interfaces, and the deployment premises, failing ones as excluded.

A path in scope is followed wherever its input and the states it reads and writes go, and the
target's handling before its entry, such as routing outside the scope, is recorded in its
steps ahead of the entry, leaving the entry where it is. No entry that a failing deployment
premise excludes is recorded, nor an input only such entries read. A consumer the deployment runs
that starts outside the scope is recorded as a path with its read of the state, and joins a
candidate only as a later action of one whose first action starts in scope. A path starting outside the scope stays recorded but
owes nothing, and neither does what only such paths reach: a state only they access, a flaw only
they step through that no candidate starting in scope holds, a premise only such work relies on,
and a candidate whose first action is one. A premise of such a path is settled while a live
candidate starting in scope performs it, and a state an in-scope path accesses too is checked as
before. The synthesis and the Research page count the paths and candidates outside the scope.

One scheduler runs every phase together within `workers`: each subject starts as
soon as its own prerequisites are met rather than when a whole phase ends. Ready work starts in
pipeline order — inventory looks, sweeps and checks, settles and chains, reviews, tests,
reports — and
later work waits only on earlier-stage work, ready or running, that touches it, and a look owed
only for a leftover on the other looks owed for anything else; unrelated later work fills the
remaining slots. Sweeps, checks, settles, chains and reviews go
out in bundles, one child each: the sweeps of the paths keyed on the same state, a path's key being the handed state it reads
or writes that the most paths access (the instance handle its caller supplies or receives), else
the instance state the most paths access, ties going to the lowest-numbered, so every call on one
instance goes together (a path accessing neither is swept alone, and paths sharing only another
state stay in their own bundles); the checks of a handed state and of the instance states
written on the paths accessing it, so a value handed back is checked with what its producers
leave in the instance the next call resumes from (an instance state goes with the handed state
its writer paths access that the most paths access, and alone when they access none); the settles
of a premise, the premises resting on it, those sharing a flaw with it, those of the chain of
each live candidate resting on it and those of the flaws in the same function, binary symbol or
interface operation as one of its flaws, each with what it rests on; the chains of a flaw, the
flaws a live candidate holds with it, those sharing a code premise with it and those in the same
function, binary symbol or interface operation (a site in no named function or symbol joins none
by place); and the reviews of one root flaw's candidates. Work on a node that running
work is about
waits for it, so one agent works a node at a time and the next starts with its findings in view.
Work on a candidate is about the candidate, its chain's flaws and the premises of its chain still
open to decision, code premises undecided or owed a settle; running work on the rest (decided
and owed no settle, or about the deployment) holds none of it back.

| Phase | Subject | Owed while | Mode |
| --- | --- | --- | --- |
| Inventory | component | it is in the scope and recorded, and no look of it marked it `inventoried`, or a file or interface was given to it since, outside its looks, or a shared environment serving one of its interfaces was recorded since, or it is merged into or its status changes; an edit of its title or body owes nothing; also while a leftover holds, an input state at one of its files' code or images or on one of its interfaces that no path reads and no sweep recorded, until two looks leave it, a look owed only for a leftover ready once no other component's look owed for the reasons above is still to be tried, live or not exhausted; looks go to the component the most unswept paths step through first, then in map order; a later look is told what re-owed it, and works only that | `inventory` (a large component in `entries` parts) |
| Sweep | path | it is unswept and enters in the scope, whatever it reads, and a sweep can examine some of it: a step or access in code, in a binary while the session's `probe` holds `exec`, or at an interface a shared environment serves while `probe` holds `security.live` and `network`; what a sweep cannot examine it records as undecided premises, which settles decide; a path is swept once, and a later correction of its steps or a later environment owes nothing; marking it unswept offers its sweep again, and a new shared environment recorded outside scheduled work gives an unswept one through an interface it serves, or through a binary, fresh tries; ready once no component it steps through owes a look still to be tried, live or not exhausted | `sweep`, or `probe` for a path or bundle with a binary or served interface to examine (long paths in `sweep-part` stretches) |
| Check | instance or handed state an unretracted path reads or writes | no check is recorded, its latest was recorded outside a check of it, or an access, edit or merge came after it outside that check, or a premise its latest check rests on was decided failing or contradicted since (one decided holding owes nothing); ready once no path that reads or writes the state owes a sweep still to be tried, one held for a look included; an access recorded later, by a sweep or anywhere else, owes the check again; an entry a check finds that no path records is recorded at its entry with the inputs it takes in and the access seen, and the sweep of one in scope follows it on | `check` |
| Settle | code premise | it is undecided, disputed since its decision (by a differing proposal or contradicting evidence), or decided while a premise it rests on has been decided, either way, or disputed since that decision; and a live flaw or unretracted path relies on it or on a premise resting on it, or a recorded state's check does once it is disputed; the review of a candidate whose chain rests on it decides it as its settle does; a new shared environment recorded outside scheduled work gives an undecided one located at an interface it serves, or in a binary, fresh tries; settles go to the premises the most work waits on first, through them or a premise resting on them: those an owed review waits on, then those a live flaw depends on, then the rest | `settle` |
| Chain | flaw | it is suspected, or refuted but disputed, or confirmed and something it rests on changed, and no live candidate (one not standing disproved or excluded) holds it or it carries a proposal; or it is not refuted, it leaves a recorded state wrong, and no chain of it began, or a path's read of that state was recorded since its last chain began, a state merged into it bringing its readers, so a new reader owes it one more look whatever its candidates; ready once no path stepping through its component or reading a state it leaves wrong owes a pending sweep, and no such state a pending check | `chain` |
| Review | candidate | no deployment premise of its chain fails, and no assessment stands, or one at or above the shortlist does and no verdict stands, or an assessment or verdict recorded outside its review proposes another; one assessed below the shortlist needs no verdict; ready once no path it performs owes a pending sweep and no premise of its chain is undecided while its settle is pending or the user is asked it and has not left it open | `validate` (each shortlisted candidate with steps in code or a binary traced by a `trace` child) |
| Test | candidate | it is validated, or conditional (unproven only on deployment premises you left open), not noted, untested or reopened, and leads its root group, or it is unproven, untested or reopened, and an undecided code premise of its chain whose settle is exhausted has no more severe unproven candidate resting on it, or as severe and older, whose test is not exhausted | `poc` |
| Report | root flaw | its group has a reportable scenario its finding does not report as it stands; ready once no member owes a review or test, and no unproven member's chain rests on a premise whose settle is pending | `report` |

A phase whose mode the session does not offer owes nothing, and holds nothing back: without
`poc`, a validated scenario owes no test and its report goes out as empirically untested.

**Attempts and completion.** The run records an attempt when a child begins a task. Beginning
it again, including by a helper on a subject the child holds, reuses that task. An interrupted
or failed task still counts. A task ending does not mean its work is complete.

A subject with a live task is not offered again. If two recorded attempts leave the same work
unresolved, it is **exhausted**, not complete. It stops holding up other work until something
it depends on changes. Changes by the task's own agent or helpers do not reset the count,
except for a merge. Resuming the session keeps the recorded attempts.

A launch that ends before the child begins a task counts toward the two tries **only within
that scheduler invocation**. The orchestrator can therefore report exhaustion while the
Research tab still shows work owed. There is no task to show in history for that launch.
The scheduler stops when nothing else can start, or earlier if you stop it or set a budget.
The orchestrator runs one scheduler at a time.

A child beginning a task is told what changed of each subject's work since the subject's
previous task in that phase, if any, and while it works, with its next request, of what other
agents changed of what its work rests on since it began: each change once, as a digest per
changed subject, so it can re-read them before deciding. A check marks its state with at least one premise its clearing relies on: a
recorded one, such as the deployment premise for a documented contract, or a general claim its
accesses do not show, settled by another agent once other work disputes it; a mark naming none is refused.
Each new check replaces the state's `rests_on` set. Its earlier checks still name their premises
in the state's history. A handed state's check also rests, for each value a caller acts on,
on a premise naming a condition that
yields it beyond the one its name suggests, since a write site does not show every condition
upstream that leads there. A check of a state checked before
examines only the accesses changed since and the pairs cleared on a premise that failed or was
contradicted, and the whole state again after an edit or a merge into it. Its own changes and its helpers' are left out,
and the root, which works no task, is told nothing. A task also names, for each subject, the
result of its phase proposed outside it (below), for it to decide, and a check the decided
premises of the flaws leaving its state wrong, each with the task deciding it and how much
evidence it carries, for what it finds to contradict.

The research graph holds nodes of a few kinds, each with a title and a body:

- A **component** is a part of the target, by the files and named interfaces it owns, marked as
  in the run's scope or not; its body notes its concurrency: what runs its code, the state it
  shares, and what serialises access to it.
  Naming a file or interface on a different component transfers it to that component. Both
  components' histories show the item's name and kind and the previous and new owners' IDs.
- A **state** is the storage one invariant relates, by its scope; per-call temporaries are not
  states. An **input** state is data an actor writes that the target takes in, with its trust
  (untrusted, authenticated, local or privileged) and the read defining it, where the target
  first takes it in: a location defines one input state, and a value the target's own code
  passes on stays that state. Trying to create another there leaves the existing state
  unchanged, even if retracted. Merging an input state frees its location. Configuration read at startup is
  trusted as the operator, and a CI job others can trigger as whoever can trigger it. A **handed** state is
  written by the target and carried by the caller into later calls, such as a status or a
  cursor; an **instance** state is one object's fields across its calls; a **stored** state
  outlives the caller's interaction and is read by other flows, such as a session or a record,
  each read of it trusted as its least-privileged writer path's input. A state's scope is fixed
  when it is recorded.
- A **path** is one scenario: an entry on the target's public interface (a route, handler, job,
  exported function) followed through every stage that handles it, as ordered steps through
  components, each at a location with a note, the target's handling before the entry in steps
  ahead of it, and its **accesses**: each read or write of a
  state, at its location. One state can be accessed by many paths.
- A **premise** is a prerequisite: internal state or logic a flaw needs to reach unintended
  state, or a path needs to carry input there, stated as that need and never as the code's
  safety guarantee (a guarantee the code does not enforce is a flaw). A failing premise
  contradicts the candidates resting on it. It is code-scoped, about the target's own logic and
  decided by reading or observing it, or deployment-scoped, decided by you, and holds, fails, or
  is undecided. A premise may **rest on** others: the general claims its decision, either way,
  relied on, each a premise of its own, settled apart.
- A **flaw** is a local defect at a location in a component, with an optional CWE, the
  premises it depends on, the states it leaves wrong (a status reported wrongly leaves its
  handed state wrong), and a status: suspected, confirmed (a verified defect with no chain to
  an observable consequence found so far) or refuted. An invariant enforced only where it may not run in deployment (a
  debug assertion, client-side validation) or only by convention (a bound, a progress guarantee,
  a status meaning, a lifetime) is a suspected flaw, its premise that something can violate it,
  worked like any other; an obligation documented for a trusted caller is a flaw only in a caller
  that skips it, while a check left to an untrusted client or peer is the target's flaw.
- A **candidate** is an ordered chain of flaws to an observable vulnerability, its first flaw
  its root, through its **actions**: the paths its scenario performs, in order, the first where
  the attacker starts. A path may repeat, as in a race with itself. Candidates sharing a root
  flaw are its **group**, tested and reported together; a candidate merged into another adds,
  after the other's own actions, each path it performed as often as it did beyond the other.
  The agent that records a flaw records its scenario with it, a candidate along the paths whose
  flow reaches it, which a chain extends or joins to the candidates the flaw continues.
- A **finding** is a root flaw's write-up. [The report](#the-report) lists a root flaw as a finding
  once a scenario of it is reviewed and stands, written up or not.

A **location** is a code region (file and lines, in its function), an address range of a binary
image at its link base (in its symbol), or an operation of a recorded interface in that
interface's own terms (a route template, a method, a message type), at one of its fields when
narrower. A location names an interface, never an address, so it stays the same across
deployments. The component owning the file or interface owns the location. The rest of the model
holds for each kind alike, and they differ only in how agents read them: code is read, an image
disassembled, an interface observed in an environment serving it. Work that cannot read a
location records what it needs of it as an undecided premise, which its settle can observe.
**Evidence** is a location with a stance on one node: it supports, contradicts or gives context; one made in an environment names it.
Each result is decided by the work owning it: a code premise's status by its settle or by the
review of a candidate whose chain rests on it, a deployment premise's by you, recorded outside every scheduled task, a flaw's by its chain, and a
candidate's assessment and verdict by its review. Work belongs to the outermost
task it was recorded within, so a helper's records count as its parent's. Recorded anywhere else,
a status, assessment or verdict is a **proposal**: the decided one keeps standing, a proposal that
differs from it disputes it and owes its owner's work again, and one that agrees changes nothing,
nor does one repeating a proposal its owner's work answered, until an edit, a merge, a dispute
or another change that work rests on asks it again.
Node views and the Research tab show a pending proposal beside the result, with the event, task
and agent that recorded it. Contradicting evidence after a premise's decision or a flaw's
judgement disputes it too, and owes its settle or chain again; a proposal or contradicting evidence disputes nothing when recorded by the work that set the result, or, while none is set, by the work that recorded the node; an edit of its substance since
reads it as undecided or suspected until it is decided or judged again. Any agent may raise a candidate, a flaw or a premise at any time, left unsettled for the work that
checks it (except a deployment premise your request or the inspected deployment settles), and merge
a duplicate of any kind but a finding into the node it repeats, which takes its edges; restating
what is recorded changes nothing. A state, path or component recorded in error is retracted with
`set_status` and a note: it shows as retracted but owes no work, holds none back and leaves every
count, and the premises a retracted path relies on stand in no candidate's chain, until marked
`recorded` (a path `unswept`) again. Retracting or restoring a path owes the reviews and reports
of the candidates performing it again.

Candidates are assessed with a CVSS 4.0 base vector (CVSS-B) scored for the impact if every premise
of its chain holds, counting only what the actor's starting access did not already allow: an actor
affecting only what it already controls scores none, and so does a failure a trusted party would
cause without an attacker; the native scorer applies the shortlist threshold. A candidate's review
scores it first: one scored below the threshold needs no verdict, and one a review moves below it
keeps its verdict, but no report covers either. The review has a `trace` child, which neither
begins work nor judges, trace each shortlisted candidate with steps in code or a binary, from the
attacker's entry along every action to the stated effect, recording each check, branch or bound
that stops the input as contradicting evidence, or as an undecided code premise when it rests on a
general claim; a returning review traces only the steps whose records changed. The review decides
each code premise its verdict needs. A build option, configuration or deployment other than the
default, behaviour of the caller, client or deployment beyond supplying attacker input, or a race
window the attacker must win, makes Attack Requirements present and is a premise. Attack Vector,
Privileges Required and the other exploitability metrics come from what the attacker must hold or
face before the first action: input a library or component takes from the code calling it counts as
coming from as far away as that code ordinarily takes its own, unless a premise that holds confines
it, plus anything a later action needs that no earlier action supplied; access or privilege gained
during the scenario is never a prerequisite. A score rests only on what the candidate's premises
establish: a condition that would raise a metric becomes its own candidate, the same chain with
that condition as a premise, so the root's report leads with whichever validates. A review records
**validated** (every premise holds), **disproved** (a chain flaw is refuted or a code premise
fails) or **unproven** (a premise stays undecided). A candidate is **excluded** while a deployment
premise of its chain fails, unless its review disproved it: it owes no review, is listed in the
report by that premise, and owes its review once the premise is decided otherwise. An assessment
stands until the candidate itself is edited outside its review or another candidate merges into it.
A conflicting proposal calls for another review without replacing the assessment. A verdict counts
while nothing its review rests on changed after it and the statuses it claims stand: none of its
chain's premises undecided or failing and no chain flaw refuted for validated, a code premise
failing or a chain flaw refuted for disproved, and a premise undecided for unproven. A premise
decision, contradicting evidence or a material change of the candidate, its chain, a path it
performs or a state that path accesses owes the verdict again, unless made within its review, as
does a premise or wrong state linked to or removed from its flaws, or a premise to or from its
paths; a decision re-scores no candidate, and an access recorded or removed of a state owes
nothing: a new reader of a state a flaw leaves wrong owes that flaw's chain. A candidate unproven
only on deployment premises you left open is **conditional** on them: it is tested as a validated
one is, and reported as conditional whether or not a test demonstrates it. A candidate's confidence
is **conjectured** while a premise of its chain is undecided or contradicts it, **established**
while none does, **confirmed** while its validated verdict stands or it stands conditional (though
the premises it is conditional on are undecided), and **demonstrated** once its settling test (its
latest test recorded at its standing verdict) is confirmed and its chain uncontradicted. A
validated candidate no more severe than a demonstrated one of its group is **noted** rather than
tested.

**Deployment premises** stand for what the target's source can't answer, but you or a
deployment the run can inspect can. `target` records the ones your request or that
inspection settles as holding or failing, among them the obligations the target's documentation
places on a trusted caller such as an embedding application: a broad request admits what that
documented contract permits, and anything an untrusted client or peer can send, so breaking a
trusted caller's documented obligation fails unless you include it, and what the documentation
leaves unsaid stays undecided unless you name it. In an interactive run the orchestrator then puts that profile to you as one
question before research starts and records your answers; while a question to you is open, the
scheduler starts no reviews, and the rest of the work goes on. Agents rest a deployment
condition on each recorded premise it combines, raising a new one only for a single condition
none covers. One raised later and left undecided is never settled by an agent: it holds back the
reviews resting on it and is listed in the synthesis as asked, as is one an unproven verdict
stands on. A status an agent sets on one within scheduled work
only proposes it, and is asked too. When the scheduler returns, the orchestrator puts the asked
premises to you as one question and records each answer: holding or failing sends their
candidates back to review, and one you leave undecided is left open, asked no more, its
candidates reviewed, tested and reported on it; then it runs the scheduler again. A batch run has no one
to ask: the orchestrator answers its agents' scope questions from your request, decides each
asked premise as holding or failing from what is realistic for the project, with its reason,
and leaves open one it cannot judge either way.

At the end of a scheduler run, the synthesis lists the work each phase owes and has running,
each exhausted subject with its last agent's reply, the deployment premises asked of you,
unproven candidates with their undecided premises, and components in scope no path reaches. It counts
paths and candidates outside the scope. For each uncovered interface it lists how many
unswept paths in scope wait on it with nothing else to examine. An interface is uncovered if no
shared environment serves it or the session cannot observe interfaces.

After each scheduler run a `settle` agent reviews the premises of exhausted settles and those
an unproven candidate rests on, deciding each it can and recording only what is new since its
last settle. Exhausted work alone does not keep the run open. The orchestrator closes the run
once a pass and that review change nothing, no work is owed and every answer you gave is
recorded. It then answers your request in a few sentences, which it records and gives you.
[The report](#the-report), made from the records whenever you ask for it, opens with that answer.

Every agent that records a conclusion (a premise decided, a flaw judged, a verdict, a test
result) checks the code around it for flaws or candidates it implies.
All of this is agent-discovered evidence and analytical conclusion, not a symbolic proof or a
substitute for empirical validation.

## Runs and sessions

Each security session is one **analysis run**: the session keeps the run's research beside
its journal, so a review today can be followed by environment preparation, empirical
validation, and reporting later, in the same session, without repeating discovery.

```sh
skyhook-security --prompt "Focus on request routing and access control"
skyhook-security runs            # list security sessions; -w DIR selects another workspace
skyhook-security runs SESSION    # the run's report as Markdown; -f json for programs
skyhook-security runs SESSION -o report    # the report as a directory to browse and share

# Continue a run: resume its session.
skyhook-security --resume SESSION --prompt "Extend the analysis to the admin interface"
```

`runs` lists security runs oldest first, with three columns: **Session ID**, **Created** (when
the run started) and **Findings** (the number of findings in its report). It skips sessions in
unsupported formats and sessions awaiting upgrade. For other read errors, the row appears at
the end with **Run unavailable** and the reason.

Pass a session ID to print that run's [report](#the-report). Listing runs and reading reports
both require the current session format. Neither upgrades a session. The local `/sessions`
list shows sessions awaiting upgrade so you can
[reopen them](sessions-and-context.md#session-lifecycle) first. Neither command needs a
configured model. Both work even if another process has the session open.
On a [tethered command line](tethering.md#reports-and-inspection), the server supplies the runs
rooted by that command line in the selected workspace.

The orchestrator runs the stages your instructions call for: a new session analyzes the
workspace from target selection onward, and a resumed one continues from its records, whether
the instructions extend the analysis, prepare an environment,
validate, test or rewrite reports. Fresh work is always owed; settled or exhausted work is owed
again only once something it rests on changed. A resumed run keeps its original shortlist threshold
and worker count, even if the defaults have changed. Both `--shortlist` and `--workers` are
new-run options; either is refused with `--resume`. The shortlist threshold is applied by
the store alone; no agent is told it.

In the terminal, a new session opens with a **scope panel** at the top of the
root agent's conversation: the shortlist threshold and the workers, prefilled from flags,
then `security.yaml`, then built-in defaults. Edit it while writing the
instructions in the composer: `Shift+Tab` moves between the fields and the composer, `←`/`→`
change a choice, digits edit the workers. The first message sends the panel's values with it; with
no instructions the session starts with "Analyze the workspace." Once the run has started the
panel stays in view, frozen; a session that fails to start leaves it editable for the next try.
A reopened session shows the original values in the frozen panel.

In the terminal, press `]` from Jobs or click **Research** to open the dashboard. It fills the
screen below the tab strip. Opening it returns you to the root agent, so the status beside the
tab is the session status. The header shows the run ID (**Run**), severity threshold
(**Shortlist**) and worker count (**Workers**). **Opened** measures time since you opened the
session in this window, not since the run began. Reopening the session resets the clock.

The pipeline shows completed items out of the total for each phase. The total includes items
still running and those out of retries. For sweep, it includes all paths in scope. Both counts
can change as the run discovers or reopens work. A phase is **active** while work is running and
**waiting** if work remains but none is running, even if the only items left are out of retries
or waiting on interfaces. A check mark means complete and a dot means not yet reached.

Three panels follow the pipeline:

- **Plan** counts items, not tasks. A task covering four paths counts as four items here but
  only one task in **Tasks**. **Pending**, **Running**, **Out of retries** and **Done** each
  show a breakdown by phase, omitting zero counts. **Done** counts each item once per phase,
  no matter how many tasks it took to finish. Reopening the work lowers the count.
  **Needs input** counts deployment premises awaiting your answer.
- **Coverage** shows the completed and remaining shares of each group. Components in scope are
  either reached by a path or mapped only. Paths in scope are swept or unswept. Unswept paths
  include those waiting on interfaces. Paths outside scope have a separate count. **States**
  counts recorded instance and handed states accessed by a path in scope. Only current checks
  count: a stale check or an attempt without a result leaves the state unchecked. Premises are
  decided (hold or fail) or undecided. Disputed premises and paths waiting on interfaces already
  count in those groups, so they have no bars of their own.
- **Results** shows the share of flaws and candidates in each status. The counts for
  **under test**, **unfinished tests** and **outside scope** overlap candidate statuses, so they
  have no bars. **Findings** counts all current findings. The **unproven** count includes only
  findings where every scenario is unproven.

A bar is empty when its group total is zero.

**Tasks** lists live tasks above ended tasks, newest first (highest ID) in each group. A task
is live while its agent's job is live. **Start/end (UTC)** shows the start time for a live task
and the end time for an ended task. On the web, click **ID**, **Status** or **Start/end (UTC)**
to sort within both groups. Each row also shows the **Phase**, **Item IDs** and the first line
of the **Brief**. Open a task to see all its items, the full brief, the agent's reply and the
records it wrote.

Each section header shows the record count. In sections that track work, **N pending** counts
records with at least one phase that can still start. On the web, click **Work left** to put
those records first, followed by records out of retries, then those with no work left. Click
**Status** to sort alphabetically by status, ignoring annotations, or **Last task** to sort by
task ID, with missing tasks first. Click a heading again to reverse the order.

Click a section header to open it or a row to see its details. In
the terminal you can also select either with `↑`/`↓` and press `Enter`. Sections load 50 records
at a time. The web app loads more as you scroll near the end of a section. In the terminal,
select the **more** row at the end of the section to load the next 50.

The other sections list the most relevant records first by default. Findings rank by their
best score and components by how many paths reach them, with retracted components last.
Candidates are grouped by standing (demonstrated, validated, conditional, shortlisted,
unproven, unassessed, then the rest). The remaining sections put unswept paths, confirmed
flaws, premises awaiting your answer and states checked across calls (instance and handed)
first. Within each group, records with work running come first, followed by those with work
pending, those out of retries and those with no work left. Candidates and flaws then sort by
score. Each path, state, premise, flaw and candidate shows its remaining work and last task.
Open the row to see recent tasks.

Open a candidate to see its whole scenario: actions, chain, premises, assessment, verdict,
tests and evidence. If an assessment or verdict is stale, the candidate stays in its last group
with a **(stale)** label, such as `shortlisted (stale)`, until the next assessment or review.
**(under test)** means a demonstration is in progress. **(unfinished test)** means the agent
finished without recording an outcome.

If another candidate takes precedence, `↑` points to its ID. For example, `noted ↑545` means
candidate 545 already demonstrates the same root flaw. In **Work left**, `test ↑545` means the
more severe candidate 545 goes first for the group's test or for a test of a blocking premise.
The details show the root group and what the candidate is waiting for.

Open a component to see its latest inventory entry or a state to see its latest check across
calls. Each is marked **current** until something it depends on changes, then **stale**.

The page updates while agents work and keeps what you opened. In the terminal, the page
scrolls as one. Running agents stay in view beside it on a wide terminal or below it on a
narrow one; click one to open its conversation.

The orchestrator receives the run's state with each request: run, workers, the
plan's line (such as "owed: 4 sweep, 2 settle; running: 3; exhausted: 1 chain; asked: 1;
uncovered: 1"), and the
artifacts directory. The agents it starts receive no run state; their briefs name the IDs of
their work, and each agent that runs or builds anything gets a working directory of its own
under `artifacts/`, so parallel work never collides. A new
session (`Ctrl+X N`) starts as the command line would, on the model selected
where it was opened when the command line's configuration offers it, and otherwise on its default.

For automation, `batch` takes the same choices as flags over the `security.yaml` defaults, and
removes capabilities from every security mode with
[`--block-capabilities`](../reference/cli.md#session-options), as the terminal does:

```sh
skyhook-security batch --prompt "Review the HTTP header parser" --shortlist medium
skyhook-security batch --prompt "Review the parser without running it" --block-capabilities exec
skyhook-security batch --resume SESSION --prompt "Review the upload paths"
```

A batch run does live work unless `security.live` is blocked; see
[live work](#live-work-and-reporting).

The run's files live with its session in the workspace, under `.skyhook/sessions/<session>/`:
test artifacts belong under `artifacts/`, which the run makes before the orchestrator's first
request.
Sessions share `.skyhook/sessions` with `skyhook`, but each application lists, opens and
reports on only its own: `skyhook-security stats` covers runs, `skyhook stats` does not (see
[sessions](sessions-and-context.md)).

## Live work and reporting

**Live work is on by default, in every kind of run.** Live work is any interaction with a running
target: building and running it in a container or a local harness (`exec`), sending requests to
it (`network`), sweeping its interfaces, settling or reviewing what only observation decides,
and demonstrating findings. In the terminal each command and each fetch asks your approval in
the session's approval mode. **A batch job asks nothing**: it runs in `allow`, so a batch run
whose request names a deployment sends it requests, fuzzes its fields within a budget and tries
its findings against it, unattended, and one whose request names none builds and runs the
target from the workspace. The scope it works in is what your request states, never broader, and
no deployment without an address.

Turn live work off for a session by blocking it: `--block-capabilities security.live` when you
start the session, in the terminal or as a batch job, on its own or tethered to a server; or
block the tools it uses, `exec` and `network`. A front end that opens sessions on a server
offers the same choice when it opens one. The block is the session's: resuming the session
keeps it. With live work blocked, no interface is observed and no scenario is tested:
validated and conditional scenarios are not demonstrated, and the code premises reading left
undecided are not observed. That work is not owed, findings go out as not tested, and the
report names what the session could not work. To have that work done, start a new session without the block. A binary is still analysed by reading its disassembly while `exec` is held.

Live work happens only in an **environment**, a
running instance an agent prepared (a container started from a binary or image) or a deployment
you authorised, which records the interfaces it serves and their addresses. A prepared
environment is a template: each agent copies it into its own working directory and runs its own
instance there. A deployment cannot be copied, so its instructions say how agents share it, and
are the rules of engagement: addresses, identities by reference, rate, what live work may change and
must leave alone, and the window. The store schedules around environments and enforces nothing: Skyhook's
approvals do, `fetch` per origin and `exec` per invocation. `exec` is not a sandbox, and a batch
run asks no approval for live work in a session it opens; against production, that is your
choice.

Only shared environments count towards interface coverage for inventory and sweeps. A sweep
that needs something its environment lacks, such as an identity, records what it could not observe
as undecided premises, which a later environment serving that interface gives fresh settles.

Working live, each validated scenario that is not noted owes a demonstration until a test
settles it, its root group's most severe first. A code premise two settling looks left
undecided is tested too, through the most severe unproven scenario resting on it, the others
waiting on what that test decides: the PoC agent runs the review's demonstration plan or a
bounded one of its own and proposes the premise's status from what it observes, which its settle
decides, sending its candidates back to review, or records what it tried as context and the test
as unavailable, leaving them unproven. Such a test settles premises only: once a review validates its
candidate, the scenario owes a demonstration of its own. A scenario conditional on deployment
premises you left open is demonstrated as a validated one is, in an environment meeting their
conditions. Your later answer sends it back to review, and a validation then owes a
demonstration of its own.

A PoC agent can adapt the environment within the scenario's premises, using an environment
agent for reusable changes. By default an environment recorded during a test belongs to the
candidate under test and does not reopen that test. A test the environment cannot run, or one
that needs what only you can give, such as credentials, is recorded as unavailable, saying
what it needs, and reported as untested with its reason. An inconclusive run is not a result:
the PoC agent refines its approach, delegating as needed, until it confirms or disproves the
scenario. A failed test requires evidence that the scenario does not work as formulated,
which goes on the chain flaw or premise it bears on: that evidence sends the candidate back to
review, and the scenario is reported, or withdrawn, by the verdict review then records. A test
stands only while what it demonstrated is unchanged since its work
began: a verdict of another value, even one recorded while the test ran, unsettles it, and a
re-validation after its chain or actions change owes a test of its own; a restated verdict with
nothing it rests on changed keeps its test. A new shared environment or one recorded for that
candidate reopens an unavailable or failed test. A confirmed test stands while its chain is
uncontradicted.

A race, a check apart from its use or a measured difference such as timing is demonstrated over a
fixed number of trials with a control run as often, both success rates in the test's note, a
measured difference confirmed only beyond a threshold stated before the runs; a win that needed
the window widened counts only when the window exists in the unmodified build, with the rate
without widening reported. A confirmed test is expected to record an attack artifact and a control
run on the same build, each a distinct regular file under the run's `artifacts/` directory.
Execution uses ordinary approvals and capabilities: prefer a disposable container or a
deliberately configured target, and keep live validation within the authorized environment.

A root flaw is reported once its group owes no review or test and no unproven scenario of it waits
on a premise whose settle is pending, which would send it back to review, by a `report` agent who
writes it up for the software's owner, who has only the report: a title, a summary that can stand
as a CVE's description, what is affected, the cause, the smallest code, input or sequence of
actions that reproduces it, the fix, and what was not shown. The rest of what the report says of
it comes from the records. Its scenarios are its group's candidates standing validated, noted,
conditional or unproven. An unproven scenario is not established, and the write-up says so
wherever it mentions one; one whose scenarios all stand unproven opens by saying it establishes no
vulnerability. The write-up is owed again whenever what its scenarios rest on changes after it was
written, or its group's reportable scenarios are no longer the ones it covered.

## The report

`skyhook-security runs SESSION` prints a Markdown report based on the run's current records.
It works while the run is active, after it stops and after you close the session. It doesn't
call a model or change the session.

You can read the report without access to the session. It refers to records by title rather
than by internal ID and gives paths relative to the workspace root. Test files stay with the
run and aren't part of the report.

The report contains these sections, in order:

- **Overview**: your messages to the orchestrator, the target revisions it recorded, the scope
  and the models used. **Run** shows when the run started and when it was last updated.
  **Review threshold** shows the severity selected under **Shortlist**. For a target without
  a release or version control, the report gives another identifier, such as a digest.
- **Remaining work**: counts by type, if any work remains. **Not available** means the session
  can't do that type of work.
- **Answer**: the orchestrator's closing answer. If the run continued afterwards, the report
  marks the answer as outdated.
- **Findings**, grouped by evidence and conditions:
  - **Demonstrated**: a test reproduced the attack.
  - **Reviewed**: an independent review confirmed the attack, but no test has reproduced it.
    The finding says whether anyone tested it and what the tests showed.
  - **Conditional**: the finding depends on an undecided deployment premise, regardless of
    severity or test results.

  Each row lists the evidence, the attacker described by the CVSS vector and the conditions
  the attack requires. **If** marks undecided conditions. The row also lists conditions assumed
  true. If the vector includes a condition with no recorded premise, the row flags it. Defects
  shared by several findings appear once below the table.
- **Each finding**: the score, location, attacker, CVSS vector, conditions and their meaning,
  and each scenario's evidence, score and entry point. The write-up summarizes the finding and
  explains what it affects, the cause, how to reproduce it, the fix and what remains unproven.
- **Other defects**: confirmed flaws that aren't part of any finding. Each entry gives the
  severity and status of the most severe associated scenario: below threshold, awaiting review,
  unconfirmed, disproved or out of scope.
- **Other scenarios**: **unconfirmed** scenarios become findings if the answer to an open
  question is yes. A false assumption puts a scenario **out of scope**. A review can also
  mark a scenario **disproved**.
- **Assumptions**: the [deployment premises](#research-pipeline), each true, false or unknown,
  and the findings that depend on each one. Check them against your own deployment.
- **Paths**: which paths in scope were read. The Markdown report gives counts by component.
- **Unresolved**: items still inconclusive after two attempts, questions awaiting your answer
  and interfaces with no running target.

Each finding covers one root flaw. When several scenarios describe it, the report leads with
the strongest evidence, not necessarily the highest score. Demonstrated scenarios come first,
then reviewed scenarios, then conditional ones. Among conditional scenarios, demonstrated ones
come before reviewed ones. Within each group, the highest score comes first. If another
established scenario scores higher, the finding's row shows that score too.

Findings appear as soon as review validates them, even before the write-up is ready. The
report marks a write-up as outdated if it no longer covers the current scenarios. A change to
the basis for a finding requires a new review. Until then, the report keeps the last review's
result and marks it **Needs another review**, unless the change contradicts the finding.

### Sharing it

`skyhook-security runs SESSION -o DIR` exports the report to a new or empty directory. The
export never overwrites or removes existing files. The report appears in `DIR` only when the
export is complete.

Open `index.html` in a browser. You don't need a server or a network connection. To move,
archive or share the report, keep the whole directory together:

- `index.html` shows the overview and links to each finding's page under `findings/`.
- `defects.html`, `scenarios.html`, `assumptions.html`, `paths.html` and `unresolved.html`
  appear only when their lists have entries. The menu links to each available list.
- `report.md` and `report.json`, listed under **Report files**, contain the same Markdown and
  JSON reports you can print with `runs SESSION`.
- `viewer/` contains the stylesheet, script and fonts.

You can search, filter and sort the tables. Select a finding to open its page, or expand a
row in the other lists to read the details. The report stays readable without JavaScript.
Pages follow your browser's light or dark preference and print in the light theme.

### For programs

`-f json` prints the report as a single JSON document.

- Each finding lists its `scenarios` with the lead scenario first. The `evidence` field is
  `demonstrated`, `reviewed` or `not_established`. The `tested` field gives the test result
  and is absent if no test ran.
- Undecided `premises` describe the conditions for a scenario. `unrecorded_condition` means
  the score assumes a condition that no premise describes. `reopened` indicates that the
  scenario needs another review.
- Entries in `other_defects` list their `scenarios` in descending order of severity.
  `chain_owed` indicates that the analysis of the defect is incomplete.
- `not_established`, `ruled_out` and `disproved` list the remaining outcomes. `unexamined`
  includes outstanding work, unresolved items and a count of `suspected` flaws.

Report text, including titles, comes from agents and the target. The HTML and Markdown
reports display recorded HTML, links and images as text and escape control characters.

## Native research tools

Research tools are bound to the session's run, one tool per action. `research_set_status` and
`research_list`, whose arguments depend on the kind of record, take them inside `record`, tagged
by its `kind`. `research_upsert` takes such records as a list, `records`; an edit names the
node's `id` too:

```js
await tool.research_upsert({records: [
  {kind: "premise", title: "32-bit builds",
    body: "the library is built for 32-bit platforms", scope: "deployment"},
  {kind: "premise", id: 7, title: "64-bit builds"},
]});
await tool.research_set_status({record: {kind: "premise", id: 7, status: "holds"}, note: "set in the build"});
await tool.research_begin({phase: "sweep", subjects: [3]});
await tool.research_list({record: {kind: "candidate", state: "validated"}, page: {after: 0, limit: 50}});
await tool.research_node({ids: [7, 12]});
await tool.research_search({file: "c/dec/*.c", line: 1189, kinds: ["state", "flaw"]});
await tool.research_synthesis();
```

`research_upsert` writes its records in order, all or none; an error names the record that
failed. It returns one result per record: the node's ID on creation or edit. A duplicate input
location instead returns `{id, status, differs}`: `reused` for a recorded state or `inactive` for a
retracted one, with `differs` true if the title, body or trust differs. On edit, omitting a
field leaves it unchanged. Use `null` to clear a premise's `location` or a flaw's `cwe`.

`research_set_status` returns what the mark leaves of the node, so an agent need not read it
back:

```json
{"status": "swept", "owed": []}
{"status": "undecided", "proposed": "holds", "owed": ["settle"]}
{"status": "inventoried", "owed": ["inventory"], "leftover": [41]}
```

`status` is where the node stands, `checked` or `inventoried` only while that check or look
stands. A premise or flaw marked outside the work that decides it keeps its status, and the mark
is `proposed`. `owed` names the phases that decide the status and have work left on the node; a
flaw's report is not among them. `leftover` lists the input states at a component's locations that
no path reads, while they owe it a look.

An agent is offered only the tools its capabilities allow. Lists are cursor pages: follow
`next_after` until it is absent. CVSS input is a complete 4.0 base vector; the native scorer
computes the CVSS-B score and severity.

| Tools | Do | Capabilities |
| --- | --- | --- |
| `research_begin` | Begin a task on its phase's subjects. | `security.scheduled` |
| `research_upsert`, `research_link`, `research_evidence`, `research_merge`, `research_set_status`, `research_assess`, `research_environment` | Create or edit a node of any kind but a finding (a path with its whole list of `steps`, and of those `ahead` of its entry), add and remove its edges, record evidence, merge a duplicate `node` into a node of its kind (one already merged into it is left as it is), set the status of a premise, flaw, path, state (`checked` too, resting on at least one premise) or component, assess a candidate, and describe an environment and the interfaces it `serves`. | `security.research` |
| `research_verdict` | Record a candidate's verdict. | `security.research`, `security.verdict` |
| `research_test` | Record a candidate's test. | `security.test` |
| `research_report` | Write up a root flaw's finding. | `security.verdict`, `write` |
| `research_node` | Read nodes by ID, even after a merge, each with its neighbours and latest tasks, in the order asked. A component's `inventoried` gives its latest look and whether it stands, apart from its `status`. A candidate includes only the environments recorded for that candidate. | `read` |
| `research_list` | List unmerged nodes of one kind, tasks or environments. With `{record: {kind: "environment"}}`, list all environments oldest first. Shared environments have no `candidate` field. | `read` |
| `research_search` | Find nodes by text or code location. Matches on merged nodes appear under the surviving node. | `read` |
| `research_task` | Read a task with its child's brief, reply and first events. | `read` |
| `research_history` | Read the event history of the run or a node. | `read` |
| `research_synthesis` | Read the synthesis of owed, running and exhausted work, the tasks that tried each exhausted subject, and the uncovered interfaces. | `read` |
| `research_startable`, `research_revision`, `research_answer` | For the orchestrator: what can start next, the revision of the target the run examines, and the answer to your request. | `security.coordinate` |

`research_list` can filter paths by component, by the file of a step or access, or by status;
states by scope or by a path that accesses them; and components by a path that steps through
them. For states, `unlinked` selects recorded inputs that no unretracted path reads. For paths
and components, `fields` selects which details to include from the node view.

`research_search` matches `pattern` as a regular expression on individual lines of a node's
text, including displayed locations but not event notes. Use `file` (a glob), `line` (with
`file`) and `function` (a regular expression) to match a single code location. A file glob
alone also matches component files. If you supply both a pattern and a location filter,
both must match the node, not necessarily at the same place. Each result shows up to five
hits with their sources and reports the number of additional hits in `more`.

## Building

The companion is the `skyhook-security` product library, built as the `skyhook-security`
binary by the workspace's `crates/apps` package:

```sh
cargo run -p skyhook-apps --bin skyhook-security -- --help
```

The release build includes both applications; stage shims first when remote targets are needed
(see [installation](../getting-started/installation.md)).
