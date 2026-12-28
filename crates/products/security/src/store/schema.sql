-- Dictionaries are filled from the Rust enums when the database is created.
CREATE TABLE node_kind(name TEXT PRIMARY KEY) STRICT, WITHOUT ROWID;
-- The kind of node each phase works.
CREATE TABLE task_phase(
    name TEXT PRIMARY KEY,
    subject TEXT NOT NULL REFERENCES node_kind(name),
    UNIQUE(name,subject)
) STRICT, WITHOUT ROWID;
CREATE TABLE location_kind(name TEXT PRIMARY KEY) STRICT, WITHOUT ROWID;
CREATE TABLE trust_kind(name TEXT PRIMARY KEY) STRICT, WITHOUT ROWID;
CREATE TABLE state_scope(name TEXT PRIMARY KEY) STRICT, WITHOUT ROWID;
CREATE TABLE state_access(name TEXT PRIMARY KEY) STRICT, WITHOUT ROWID;
CREATE TABLE premise_scope(name TEXT PRIMARY KEY) STRICT, WITHOUT ROWID;
CREATE TABLE premise_status(name TEXT PRIMARY KEY) STRICT, WITHOUT ROWID;
CREATE TABLE flaw_status(name TEXT PRIMARY KEY) STRICT, WITHOUT ROWID;
CREATE TABLE path_status(name TEXT PRIMARY KEY) STRICT, WITHOUT ROWID;
CREATE TABLE record_status(name TEXT PRIMARY KEY) STRICT, WITHOUT ROWID;
CREATE TABLE severity_kind(name TEXT PRIMARY KEY, rank INTEGER NOT NULL UNIQUE) STRICT, WITHOUT ROWID;
CREATE TABLE verdict_kind(name TEXT PRIMARY KEY) STRICT, WITHOUT ROWID;
CREATE TABLE stance_kind(name TEXT PRIMARY KEY) STRICT, WITHOUT ROWID;
CREATE TABLE test_result(name TEXT PRIMARY KEY) STRICT, WITHOUT ROWID;
CREATE TABLE artifact_role(name TEXT PRIMARY KEY) STRICT, WITHOUT ROWID;
CREATE TABLE event_kind(name TEXT PRIMARY KEY) STRICT, WITHOUT ROWID;
CREATE TABLE event_effect(name TEXT PRIMARY KEY, rank INTEGER NOT NULL UNIQUE) STRICT, WITHOUT ROWID;
CREATE TABLE bearing_role(name TEXT PRIMARY KEY) STRICT, WITHOUT ROWID;

-- The session is the run: one row, written as the session opens.
CREATE TABLE run(
    id INTEGER PRIMARY KEY CHECK(id=1),
    created INTEGER NOT NULL,
    threshold TEXT NOT NULL REFERENCES severity_kind(name),
    workers INTEGER NOT NULL CHECK(workers BETWEEN 1 AND 65535)
) STRICT;
-- What the session's modes can work, recorded each time it opens: the phases whose mode its
-- root is offered,
CREATE TABLE run_phase(phase TEXT PRIMARY KEY REFERENCES task_phase(name)) STRICT, WITHOUT ROWID;
-- and the kinds of location its sweeps can examine.
CREATE TABLE run_location(kind TEXT PRIMARY KEY REFERENCES location_kind(name)) STRICT, WITHOUT ROWID;

-- A site in the target; per-kind detail tables share its id.
CREATE TABLE location(
    id INTEGER PRIMARY KEY,
    kind TEXT NOT NULL REFERENCES location_kind(name),
    UNIQUE(id,kind)
) STRICT;
-- A file region, in the function containing it when it lies in one.
CREATE TABLE code_location(
    location INTEGER PRIMARY KEY,
    kind TEXT NOT NULL DEFAULT 'code' CHECK(kind='code'),
    file TEXT NOT NULL,
    start_line INTEGER NOT NULL CHECK(start_line BETWEEN 1 AND 4294967295),
    end_line INTEGER NOT NULL CHECK(end_line BETWEEN start_line AND 4294967295),
    function TEXT,
    UNIQUE(file,function,start_line,end_line),
    FOREIGN KEY(location,kind) REFERENCES location(id,kind)
) STRICT;
CREATE UNIQUE INDEX code_location_unnamed ON code_location(file,start_line,end_line) WHERE function IS NULL;
-- An address range of a binary image at its link base, each address by its u64 bit pattern, so
-- the span is checked before it is stored; in the symbol containing it when one is known.
CREATE TABLE binary_location(
    location INTEGER PRIMARY KEY,
    kind TEXT NOT NULL DEFAULT 'binary' CHECK(kind='binary'),
    image TEXT NOT NULL,
    start_address INTEGER NOT NULL,
    end_address INTEGER NOT NULL,
    symbol TEXT,
    UNIQUE(image,symbol,start_address,end_address),
    FOREIGN KEY(location,kind) REFERENCES location(id,kind)
) STRICT;
CREATE UNIQUE INDEX binary_location_unnamed ON binary_location(image,start_address,end_address) WHERE symbol IS NULL;
-- An operation of an interface, at one of its fields when the site is narrower.
CREATE TABLE interface_location(
    location INTEGER PRIMARY KEY,
    kind TEXT NOT NULL DEFAULT 'interface' CHECK(kind='interface'),
    interface TEXT NOT NULL REFERENCES component_interface(interface),
    operation TEXT NOT NULL,
    field TEXT,
    UNIQUE(interface,operation,field),
    FOREIGN KEY(location,kind) REFERENCES location(id,kind)
) STRICT;
CREATE UNIQUE INDEX interface_location_whole ON interface_location(interface,operation) WHERE field IS NULL;

-- One audit log. `note` is the actor's own words. Ids are monotonic in commit order.
CREATE TABLE event(
    id INTEGER PRIMARY KEY,
    agent INTEGER NOT NULL REFERENCES agent(id),
    at INTEGER NOT NULL,
    kind TEXT NOT NULL REFERENCES event_kind(name),
    note TEXT,
    UNIQUE(id,kind)
) STRICT;
CREATE INDEX event_agent ON event(agent);
CREATE INDEX event_examined ON event(id) WHERE kind='examined';
CREATE INDEX event_answered ON event(id) WHERE kind='answered';
-- When the run's latest record was made: a clock can step back, so the last id's time is not it.
CREATE INDEX event_at ON event(at);

-- Every graph object; per-kind detail tables share its id. A merged node points at the live
-- one it was merged into, one hop.
CREATE TABLE node(
    id INTEGER PRIMARY KEY,
    kind TEXT NOT NULL REFERENCES node_kind(name),
    title TEXT NOT NULL,
    merged_into INTEGER,
    UNIQUE(id,kind),
    CHECK(merged_into!=id),
    FOREIGN KEY(merged_into,kind) REFERENCES node(id,kind)
) STRICT;
-- Each node's body, apart from its row: nearly every read passes over a node's kind, title or
-- merge, few read its body, and a body is several times as long as the rest.
CREATE TABLE node_body(
    node INTEGER PRIMARY KEY REFERENCES node(id),
    body TEXT NOT NULL
) STRICT;
-- A kind's live nodes by id. It holds `merged_into` so that a statement testing it reads no row.
CREATE INDEX node_live ON node(kind,merged_into) WHERE merged_into IS NULL;
CREATE INDEX node_merged ON node(merged_into) WHERE merged_into IS NOT NULL;

-- The nodes an event of `kind` names, each with the strongest way it bears on it, directly or by
-- propagation.
CREATE TABLE event_node(
    event INTEGER NOT NULL,
    node INTEGER NOT NULL REFERENCES node(id),
    kind TEXT NOT NULL,
    effect TEXT NOT NULL REFERENCES event_effect(name),
    PRIMARY KEY(node,event),
    FOREIGN KEY(event,kind) REFERENCES event(id,kind)
) STRICT, WITHOUT ROWID;
-- A bearing reads only these effects on related nodes, and reads tests through `test`.
-- Keep the kind for a covering lookup. SQLite matches the single-effect predicates to
-- the terms of an OR, but not to an IN list.
CREATE INDEX event_node_effect ON event_node(node,effect,event,kind)
    WHERE kind!='tested' AND (effect='standing' OR effect='changed');
CREATE INDEX event_node_event ON event_node(event,node);
-- Each node a merge retargets: the one it retires and each one merged into that before, which it
-- repoints, with the node each is merged into from then.
CREATE TABLE node_merge(
    node INTEGER NOT NULL,
    event INTEGER NOT NULL REFERENCES event(id),
    kind TEXT NOT NULL,
    survivor INTEGER NOT NULL,
    PRIMARY KEY(node,event),
    FOREIGN KEY(node,kind) REFERENCES node(id,kind),
    FOREIGN KEY(survivor,kind) REFERENCES node(id,kind)
) STRICT, WITHOUT ROWID;
-- The nodes merged into each, in order: the work on a survivor includes the tasks on each.
CREATE INDEX node_merge_survivor ON node_merge(survivor,event);

-- States, paths and components recorded in error are retracted, and stand in nothing derived.
-- The components in scope are the run's scope: each owes inventory looks, and work is owed on
-- the paths entering one of them.
CREATE TABLE component(
    node INTEGER PRIMARY KEY,
    kind TEXT NOT NULL DEFAULT 'component' CHECK(kind='component'),
    status TEXT NOT NULL DEFAULT 'recorded' REFERENCES record_status(name),
    in_scope INTEGER NOT NULL CHECK(in_scope IN (0,1)),
    FOREIGN KEY(node,kind) REFERENCES node(id,kind)
) STRICT;
-- The files a component owns, each with the event that gave it the file.
CREATE TABLE component_file(
    file TEXT PRIMARY KEY,
    component INTEGER NOT NULL REFERENCES component(node),
    event INTEGER NOT NULL REFERENCES event(id)
) STRICT, WITHOUT ROWID;
CREATE INDEX component_file_component ON component_file(component,event,file);
-- The interfaces a component exposes, by name, each with the event that gave it the interface; an
-- environment gives each one an address.
CREATE TABLE component_interface(
    interface TEXT PRIMARY KEY,
    component INTEGER NOT NULL REFERENCES component(node),
    event INTEGER NOT NULL REFERENCES event(id)
) STRICT, WITHOUT ROWID;
CREATE INDEX component_interface_component ON component_interface(component,event,interface);
-- Transfers remain in both components' histories as the current owner changes.
CREATE TABLE file_transfer(
    event INTEGER NOT NULL REFERENCES event(id),
    file TEXT NOT NULL REFERENCES component_file(file),
    previous INTEGER NOT NULL REFERENCES component(node),
    recipient INTEGER NOT NULL REFERENCES component(node),
    PRIMARY KEY(event,file)
) STRICT, WITHOUT ROWID;
CREATE TABLE interface_transfer(
    event INTEGER NOT NULL REFERENCES event(id),
    interface TEXT NOT NULL REFERENCES component_interface(interface),
    previous INTEGER NOT NULL REFERENCES component(node),
    recipient INTEGER NOT NULL REFERENCES component(node),
    PRIMARY KEY(event,interface)
) STRICT, WITHOUT ROWID;
-- The event that last recorded a component's inventory look done.
CREATE TABLE component_inventory(
    component INTEGER PRIMARY KEY REFERENCES component(node),
    event INTEGER NOT NULL REFERENCES event(id)
) STRICT;

-- The storage one invariant relates, by where it lives.
CREATE TABLE state(
    node INTEGER PRIMARY KEY,
    kind TEXT NOT NULL DEFAULT 'state' CHECK(kind='state'),
    scope TEXT NOT NULL REFERENCES state_scope(name),
    status TEXT NOT NULL DEFAULT 'recorded' REFERENCES record_status(name),
    UNIQUE(scope,node),
    FOREIGN KEY(node,kind) REFERENCES node(id,kind)
) STRICT;
-- An input state's trust and the read defining it, one input state per location. A merged one
-- keeps its node but not this row, so its location is free for a live one.
CREATE TABLE input_state(
    state INTEGER PRIMARY KEY,
    scope TEXT NOT NULL DEFAULT 'input' CHECK(scope='input'),
    location INTEGER NOT NULL UNIQUE REFERENCES location(id),
    trust TEXT NOT NULL REFERENCES trust_kind(name),
    FOREIGN KEY(state,scope) REFERENCES state(node,scope)
) STRICT;
-- The event that last recorded an instance or handed state's check across calls done.
CREATE TABLE state_check(
    state INTEGER PRIMARY KEY,
    scope TEXT NOT NULL CHECK(scope IN ('instance','handed')),
    event INTEGER NOT NULL REFERENCES event(id),
    FOREIGN KEY(state,scope) REFERENCES state(node,scope)
) STRICT;
-- The latest check's premises. Each earlier check still names its premises in event_node.
CREATE TABLE state_premise(
    state INTEGER NOT NULL REFERENCES state_check(state),
    premise INTEGER NOT NULL REFERENCES premise(node),
    PRIMARY KEY(state,premise)
) STRICT, WITHOUT ROWID;
CREATE INDEX state_premise_premise ON state_premise(premise,state);

-- The swept unit.
CREATE TABLE path(
    node INTEGER PRIMARY KEY,
    kind TEXT NOT NULL DEFAULT 'path' CHECK(kind='path'),
    status TEXT NOT NULL DEFAULT 'unswept' REFERENCES path_status(name),
    FOREIGN KEY(node,kind) REFERENCES node(id,kind)
) STRICT;
CREATE INDEX path_status_node ON path(status);
-- A path's entry is at position 0, the steps after it run on from 1 and the steps the target
-- takes ahead of it run back from -1; the writes that move steps keep them so.
CREATE TABLE path_step(
    path INTEGER NOT NULL REFERENCES path(node),
    position INTEGER NOT NULL,
    component INTEGER NOT NULL REFERENCES component(node),
    location INTEGER REFERENCES location(id),
    note TEXT NOT NULL,
    PRIMARY KEY(path,position)
) STRICT, WITHOUT ROWID;
CREATE INDEX path_step_component ON path_step(component,path);
CREATE INDEX path_step_location ON path_step(location,path) WHERE location IS NOT NULL;
-- Where a path's flow reads or writes a state, with the event that recorded the access.
CREATE TABLE path_state(
    path INTEGER NOT NULL REFERENCES path(node),
    state INTEGER NOT NULL REFERENCES state(node),
    access TEXT NOT NULL REFERENCES state_access(name),
    location INTEGER NOT NULL REFERENCES location(id),
    event INTEGER NOT NULL REFERENCES event(id),
    PRIMARY KEY(path,state,access,location)
) STRICT, WITHOUT ROWID;
CREATE INDEX path_state_state ON path_state(state,path);
-- A state's reads by the event that recorded each: those recorded since an event are read
-- without the older ones.
CREATE INDEX path_state_read ON path_state(state,event) WHERE access='read';
CREATE INDEX path_state_location ON path_state(location,path);
-- The logic a path's flow relies on.
CREATE TABLE path_premise(
    path INTEGER NOT NULL REFERENCES path(node),
    premise INTEGER NOT NULL REFERENCES premise(node),
    PRIMARY KEY(path,premise)
) STRICT, WITHOUT ROWID;
CREATE INDEX path_premise_premise ON path_premise(premise,path);

CREATE TABLE premise(
    node INTEGER PRIMARY KEY,
    kind TEXT NOT NULL DEFAULT 'premise' CHECK(kind='premise'),
    scope TEXT NOT NULL REFERENCES premise_scope(name),
    location INTEGER REFERENCES location(id),
    FOREIGN KEY(node,kind) REFERENCES node(id,kind)
) STRICT;
-- Every status set on a premise, by the event setting it, a restatement included, and whether
-- the work owning it set it: a code premise's settle, a deployment premise's answer outside
-- every task. Each result table below records its owner the same way, decided at the write.
CREATE TABLE premise_decision(
    event INTEGER PRIMARY KEY REFERENCES event(id),
    premise INTEGER NOT NULL REFERENCES premise(node),
    status TEXT NOT NULL REFERENCES premise_status(name),
    owned INTEGER NOT NULL CHECK(owned IN (0,1))
) STRICT;
CREATE INDEX premise_decision_premise ON premise_decision(premise);
-- A premise that holds only if `rests_on` does: a general claim its settling relied on.
CREATE TABLE premise_basis(
    premise INTEGER NOT NULL REFERENCES premise(node),
    rests_on INTEGER NOT NULL REFERENCES premise(node),
    PRIMARY KEY(premise,rests_on),
    CHECK(premise!=rests_on)
) STRICT, WITHOUT ROWID;
CREATE INDEX premise_basis_rests_on ON premise_basis(rests_on,premise);

CREATE TABLE flaw(
    node INTEGER PRIMARY KEY,
    kind TEXT NOT NULL DEFAULT 'flaw' CHECK(kind='flaw'),
    component INTEGER NOT NULL REFERENCES component(node),
    location INTEGER NOT NULL REFERENCES location(id),
    cwe INTEGER CHECK(cwe BETWEEN 1 AND 4294967295),
    FOREIGN KEY(node,kind) REFERENCES node(id,kind)
) STRICT;
CREATE INDEX flaw_component ON flaw(component);
CREATE INDEX flaw_location ON flaw(location);
-- Every status set on a flaw, by the event setting it, a restatement included.
CREATE TABLE flaw_judgement(
    event INTEGER PRIMARY KEY REFERENCES event(id),
    flaw INTEGER NOT NULL REFERENCES flaw(node),
    status TEXT NOT NULL REFERENCES flaw_status(name),
    owned INTEGER NOT NULL CHECK(owned IN (0,1))
) STRICT;
CREATE INDEX flaw_judgement_flaw ON flaw_judgement(flaw);
CREATE TABLE flaw_premise(
    flaw INTEGER NOT NULL REFERENCES flaw(node),
    premise INTEGER NOT NULL REFERENCES premise(node),
    PRIMARY KEY(flaw,premise)
) STRICT, WITHOUT ROWID;
CREATE INDEX flaw_premise_premise ON flaw_premise(premise,flaw);
-- The states a flaw leaves wrong.
CREATE TABLE flaw_state(
    flaw INTEGER NOT NULL REFERENCES flaw(node),
    state INTEGER NOT NULL REFERENCES state(node),
    PRIMARY KEY(flaw,state)
) STRICT, WITHOUT ROWID;
CREATE INDEX flaw_state_state ON flaw_state(state,flaw);

-- An ordered flaw chain through the actions of one scenario.
CREATE TABLE candidate(
    node INTEGER PRIMARY KEY,
    kind TEXT NOT NULL DEFAULT 'candidate' CHECK(kind='candidate'),
    FOREIGN KEY(node,kind) REFERENCES node(id,kind)
) STRICT;
-- Every assessment and verdict of a candidate, by the event recording it, whose note is its
-- rationale.
CREATE TABLE candidate_assessment(
    event INTEGER PRIMARY KEY REFERENCES event(id),
    candidate INTEGER NOT NULL REFERENCES candidate(node),
    vector TEXT NOT NULL,
    severity TEXT NOT NULL REFERENCES severity_kind(name),
    owned INTEGER NOT NULL CHECK(owned IN (0,1))
) STRICT;
CREATE INDEX candidate_assessment_candidate ON candidate_assessment(candidate);
CREATE TABLE candidate_verdict(
    event INTEGER PRIMARY KEY REFERENCES event(id),
    candidate INTEGER NOT NULL REFERENCES candidate(node),
    verdict TEXT NOT NULL REFERENCES verdict_kind(name),
    owned INTEGER NOT NULL CHECK(owned IN (0,1))
) STRICT;
CREATE INDEX candidate_verdict_candidate ON candidate_verdict(candidate);
-- The paths a candidate's scenario performs, in order, at least one: the first is where the
-- attacker starts. A path may repeat, as in a race with itself.
CREATE TABLE candidate_action(
    candidate INTEGER NOT NULL REFERENCES candidate(node),
    position INTEGER NOT NULL CHECK(position>=0),
    path INTEGER NOT NULL REFERENCES path(node),
    PRIMARY KEY(candidate,position)
) STRICT, WITHOUT ROWID;
CREATE INDEX candidate_action_path ON candidate_action(path,candidate);
-- The flaw at position 0 is the candidate's root.
CREATE TABLE candidate_flaw(
    candidate INTEGER NOT NULL REFERENCES candidate(node),
    position INTEGER NOT NULL CHECK(position>=0),
    flaw INTEGER NOT NULL REFERENCES flaw(node),
    PRIMARY KEY(candidate,position),
    UNIQUE(candidate,flaw)
) STRICT, WITHOUT ROWID;
CREATE INDEX candidate_flaw_flaw ON candidate_flaw(flaw,position,candidate);

-- One write-up per root flaw, last written by `reported`. The node's body is its summary.
CREATE TABLE finding(
    node INTEGER PRIMARY KEY,
    kind TEXT NOT NULL DEFAULT 'finding' CHECK(kind='finding'),
    root INTEGER NOT NULL UNIQUE REFERENCES flaw(node),
    affected TEXT NOT NULL,
    cause TEXT NOT NULL,
    reproduction TEXT NOT NULL,
    fix TEXT NOT NULL,
    not_shown TEXT NOT NULL,
    reported INTEGER NOT NULL REFERENCES event(id),
    FOREIGN KEY(node,kind) REFERENCES node(id,kind)
) STRICT;
-- A root group's reportable members as an event of its report work left them: the scenarios a
-- report write covered, or a report task was offered as it began.
CREATE TABLE report_scenario(
    event INTEGER NOT NULL REFERENCES event(id),
    root INTEGER NOT NULL REFERENCES flaw(node),
    candidate INTEGER NOT NULL REFERENCES candidate(node),
    PRIMARY KEY(event,root,candidate)
) STRICT, WITHOUT ROWID;

-- Evidence naming an environment is an observation made there.
CREATE TABLE evidence(
    id INTEGER PRIMARY KEY,
    node INTEGER NOT NULL REFERENCES node(id),
    location INTEGER REFERENCES location(id),
    environment INTEGER REFERENCES environment(id),
    stance TEXT NOT NULL REFERENCES stance_kind(name),
    note TEXT NOT NULL,
    event INTEGER NOT NULL REFERENCES event(id)
) STRICT;
CREATE INDEX evidence_node ON evidence(node);
CREATE INDEX evidence_disputes ON evidence(node,event) WHERE stance='contradicts';

-- Prepared for one candidate or for any.
CREATE TABLE environment(
    id INTEGER PRIMARY KEY,
    instructions TEXT NOT NULL,
    candidate INTEGER REFERENCES candidate(node),
    event INTEGER NOT NULL UNIQUE REFERENCES event(id)
) STRICT;
CREATE INDEX environment_candidate ON environment(candidate,event) WHERE candidate IS NOT NULL;
CREATE INDEX environment_unscoped ON environment(event) WHERE candidate IS NULL;
-- The interfaces an environment serves, each at its address there.
CREATE TABLE environment_interface(
    environment INTEGER NOT NULL REFERENCES environment(id),
    interface TEXT NOT NULL REFERENCES component_interface(interface),
    address TEXT NOT NULL,
    PRIMARY KEY(environment,interface)
) STRICT, WITHOUT ROWID;
CREATE INDEX environment_interface_interface ON environment_interface(interface,environment);

-- A test's account is its event's note.
CREATE TABLE test(
    id INTEGER PRIMARY KEY,
    candidate INTEGER NOT NULL REFERENCES candidate(node),
    environment INTEGER REFERENCES environment(id),
    result TEXT NOT NULL REFERENCES test_result(name),
    event INTEGER NOT NULL UNIQUE REFERENCES event(id)
) STRICT;
CREATE INDEX test_candidate ON test(candidate);
-- A file below the run's artifacts directory, its digest taken when the test was recorded.
CREATE TABLE test_artifact(
    test INTEGER NOT NULL REFERENCES test(id),
    path TEXT NOT NULL,
    role TEXT NOT NULL REFERENCES artifact_role(name),
    digest BLOB NOT NULL CHECK(length(digest)=32),
    PRIMARY KEY(test,path)
) STRICT, WITHOUT ROWID;

-- The scheduling log. A task is live while its job is.
CREATE TABLE task(
    id INTEGER PRIMARY KEY,
    job INTEGER NOT NULL REFERENCES job(id),
    phase TEXT NOT NULL REFERENCES task_phase(name),
    began INTEGER NOT NULL UNIQUE REFERENCES event(id),
    UNIQUE(id,phase)
) STRICT;
CREATE INDEX task_job ON task(job);
-- Each subject a task works, with the basis it began on: the latest event of its phase's
-- `bearing`. The keys pin the subject's kind to the phase's.
CREATE TABLE task_node(
    task INTEGER NOT NULL,
    phase TEXT NOT NULL,
    node INTEGER NOT NULL,
    kind TEXT NOT NULL,
    basis INTEGER NOT NULL REFERENCES event(id),
    PRIMARY KEY(task,node),
    FOREIGN KEY(task,phase) REFERENCES task(id,phase),
    FOREIGN KEY(node,kind) REFERENCES node(id,kind),
    FOREIGN KEY(phase,kind) REFERENCES task_phase(name,subject)
) STRICT, WITHOUT ROWID;
CREATE INDEX task_node_subject ON task_node(phase,node,basis);
CREATE INDEX task_node_node ON task_node(node,task);
-- The tasks of the outermost agent, the event's own or one above it, holding any when the event
-- was recorded: the work it is part of. A task begun beneath another belongs to the enclosing one.
CREATE TABLE event_task(
    event INTEGER NOT NULL REFERENCES event(id),
    task INTEGER NOT NULL REFERENCES task(id),
    PRIMARY KEY(event,task)
) STRICT, WITHOUT ROWID;
-- How an event of each kind bears on each phase's work on a node it names with each effect, by
-- the event's own effects alone: no row where it does not. See `bearing`.
CREATE TABLE bearing_rule(
    phase TEXT NOT NULL REFERENCES task_phase(name),
    kind TEXT NOT NULL REFERENCES event_kind(name),
    effect TEXT NOT NULL REFERENCES event_effect(name),
    role TEXT NOT NULL REFERENCES bearing_role(name),
    PRIMARY KEY(phase,kind,effect)
) STRICT, WITHOUT ROWID;

CREATE VIEW candidate_root AS
SELECT candidate,flaw AS root FROM candidate_flaw WHERE position=0;
