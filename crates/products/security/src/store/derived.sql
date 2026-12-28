-- Current state, kept: each row is what a read would otherwise derive again from the log for
-- every node it visits. The write that changes what a row derives from brings it up to date in
-- its own transaction (`ledger::fold`), so the log alone can always rebuild them all.

-- Filled, as the dictionaries are, from the Rust enums when the database is created.
CREATE TABLE candidate_status(name TEXT PRIMARY KEY) STRICT, WITHOUT ROWID;
CREATE TABLE confidence_tier(name TEXT PRIMARY KEY) STRICT, WITHOUT ROWID;

-- What each phase's work on a subject rests on, but the environments a sweep, a settle or a
-- test reads, which a reader takes beside it: the latest event of the rest of its `bearing`, and
-- of those but its disputes and the offers of its reports. A subject with no row has a bearing
-- holding none. Beside them, where a standing reads it, the latest edit of the subject that
-- counts against one.
CREATE TABLE subject_basis(
    node INTEGER NOT NULL,
    phase TEXT NOT NULL,
    kind TEXT NOT NULL,
    latest INTEGER NOT NULL REFERENCES event(id),
    rested INTEGER REFERENCES event(id),
    edited INTEGER REFERENCES event(id),
    PRIMARY KEY(node,phase),
    FOREIGN KEY(node,kind) REFERENCES node(id,kind),
    FOREIGN KEY(phase,kind) REFERENCES task_phase(name,subject)
) STRICT, WITHOUT ROWID;

-- A premise's standing: the latest status the work owning it set, while no material edit of
-- the premise came after it. One row per premise, a merged one's as its merge left it.
CREATE TABLE premise_held(
    premise INTEGER PRIMARY KEY REFERENCES premise(node),
    decided INTEGER REFERENCES premise_decision(event),
    status TEXT NOT NULL REFERENCES premise_status(name),
    -- A deployment premise its user answered undecided, with no edit since.
    left_open INTEGER NOT NULL CHECK(left_open IN (0,1)),
    -- Other work than the work that set its standing proposed another status its settle has
    -- not answered, or recorded evidence contradicting it since.
    disputed INTEGER NOT NULL CHECK(disputed IN (0,1))
) STRICT;
CREATE INDEX premise_held_status ON premise_held(status);
-- A flaw's standing, as a premise's: the latest status its chain set, while it stands.
CREATE TABLE flaw_held(
    flaw INTEGER PRIMARY KEY REFERENCES flaw(node),
    judged INTEGER REFERENCES flaw_judgement(event),
    status TEXT NOT NULL REFERENCES flaw_status(name)
) STRICT;
CREATE INDEX flaw_held_status ON flaw_held(status);

-- A candidate's results judged against what they rest on, and its standing among its root
-- group, as `ledger::fold` derives them: one row per candidate, a merged one's as its merge
-- left it. Each flag is 0 or 1.
CREATE TABLE candidate_held(
    candidate INTEGER PRIMARY KEY REFERENCES candidate(node),
    assessed_current INTEGER NOT NULL,
    reviewed_current INTEGER NOT NULL,
    -- Unmerged, its settling test confirmed it and its chain is uncontradicted, even if its
    -- review is stale.
    demonstrated INTEGER NOT NULL,
    -- Unmerged, and not judged disproved or excluded at its current review.
    live INTEGER NOT NULL,
    state TEXT NOT NULL REFERENCES candidate_status(name),
    -- Its standing as its results last left it, current or not, until what they rest on
    -- contradicts them, and whether one no longer stands.
    standing TEXT NOT NULL REFERENCES candidate_status(name),
    stale INTEGER NOT NULL,
    confidence TEXT REFERENCES confidence_tier(name)
) STRICT;
CREATE INDEX candidate_held_state ON candidate_held(state);

-- What a synthesis reports of single nodes beside the work owed, as the research records
-- leave it: a path or a candidate outside the scope, a path waiting for something a sweep can
-- examine, a deployment premise for the user to answer. A row exists exactly while
-- the fact holds of the live node.
CREATE TABLE fact_kind(name TEXT PRIMARY KEY) STRICT, WITHOUT ROWID;
CREATE TABLE node_fact(
    fact TEXT NOT NULL REFERENCES fact_kind(name),
    node INTEGER NOT NULL,
    kind TEXT NOT NULL,
    PRIMARY KEY(fact,node),
    FOREIGN KEY(node,kind) REFERENCES node(id,kind)
) STRICT, WITHOUT ROWID;

-- A subject its phase owes as the research records leave it: its owed predicate holds,
-- whatever the session's modes can work, the journal's live tasks or a caller's spent work,
-- which each reader applies. A row exists exactly while the live node is owed. A test is owed
-- by what those decide too, among a group's candidates and those sharing a blocking premise:
-- its rows are the candidates one may be owed for, and a reader takes those it goes to.
CREATE TABLE work_owed(
    phase TEXT NOT NULL,
    node INTEGER NOT NULL,
    kind TEXT NOT NULL,
    PRIMARY KEY(phase,node),
    FOREIGN KEY(node,kind) REFERENCES node(id,kind),
    FOREIGN KEY(phase,kind) REFERENCES task_phase(name,subject)
) STRICT, WITHOUT ROWID;
