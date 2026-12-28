//! Each kind's neighbourhood, read in one snapshot.

use std::{
    collections::{BTreeMap, HashMap},
    convert::identity,
    ops::ControlFlow,
    sync::LazyLock,
};

use skyhook::db::{Cells, Db, DbResult, Selected, params};
use skyhook_display::identity::SessionId;

use super::{super::*, views::*};
use crate::cvss::{Cvss40, Severity};
use crate::store::graph::loaded::Graph;

/// The premises `x.premise` of `from` where `filter`, each a [`PremiseRef`] read as `p`
/// joined to its node `n`.
fn premise_refs(from: &str, filter: &str) -> String {
    format!(
        "SELECT p.node,n.title,p.scope,p.status FROM {from} JOIN premise_standing p ON \
         p.node=x.premise JOIN node n ON n.id=p.node WHERE {filter} ORDER BY p.node"
    )
}

static PATH_PREMISES: LazyLock<String> =
    LazyLock::new(|| premise_refs("path_premise x", "x.path=?1"));
static STATE_PREMISES: LazyLock<String> =
    LazyLock::new(|| premise_refs("state_premise x", "x.state=?1"));
static FLAW_PREMISES: LazyLock<String> =
    LazyLock::new(|| premise_refs("flaw_premise x", "x.flaw=?1"));
static RESTS_ON: LazyLock<String> = LazyLock::new(|| {
    premise_refs(
        "(SELECT rests_on AS premise FROM premise_basis WHERE premise=?1) x",
        "1",
    )
});
static RESTED_ON_BY: LazyLock<String> =
    LazyLock::new(|| premise_refs("premise_basis x", "x.rests_on=?1"));

static EVIDENCE: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT v.id,{LOCATION_COLUMNS},v.environment,v.stance,v.note,v.event FROM evidence v{} \
         WHERE v.node=?1 ORDER BY v.id",
        location_joins("v.location")
    )
});

pub(super) fn evidence(db: &Db, node: NodeId) -> Result<Vec<EvidenceView>> {
    Ok(db.select(EVIDENCE.as_str(), params![node])?)
}

/// The members statement `sql` selects of node `id`, each after its node: a field shared by a
/// node's view and listings. `json_each` reads a single id as one value, or a page of ids as
/// an array.
fn members<T: Selected>(db: &Db, sql: &'static str, id: NodeId) -> Result<Vec<T>> {
    let member = |row: &_| Cells::from(row, 1).read();
    Ok(db.query(sql, params![id], member)?)
}

/// The members statement `sql` selects of each of a page's `nodes`, whose ids are bound as
/// `ids`, put in its `field`. The statement orders by node first: the page is in id order,
/// and its members are handed out in one pass.
pub(super) fn fill<T: Selected>(
    db: &Db,
    sql: &'static str,
    ids: &str,
    nodes: &mut [ListedNode],
    field: fn(&mut ListedNode) -> &mut Option<Vec<T>>,
) -> Result<()> {
    let mut lists: Vec<_> = nodes
        .iter_mut()
        .map(|node| (node.node.id, field(node).insert(Vec::new())))
        .collect();
    // Skip nodes with no members.
    let mut at = 0;
    db.scan(sql, params![ids], |row| {
        let mut cells = Cells::of(row);
        let id = cells.read()?;
        while lists[at].0 != id {
            at += 1;
        }
        lists[at].1.push(cells.read()?);
        Ok(ControlFlow::Continue(()))
    })
}

/// A path's steps, each a [`Step`] after its path.
static STEPS: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT s.path,s.position,s.component,n.title,{LOCATION_COLUMNS},s.note FROM path_step \
         s JOIN node n ON n.id=s.component{} WHERE s.path IN (SELECT value FROM json_each(?1)) \
         ORDER BY s.path,s.position",
        location_joins("s.location")
    )
});

impl Step {
    /// Split the steps read in position order at the entry, leaving it and its successors.
    pub(super) fn take_ahead(steps: &mut Vec<Self>) -> Vec<Self> {
        let entry = steps.partition_point(|step| step.position < 0);
        steps.drain(..entry).collect()
    }
}

/// The states a path accesses, each an [`AccessRef`] after its path.
static STATES: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT x.path,s.node,n.title,s.scope,i.trust,s.status,x.access,{LOCATION_COLUMNS} FROM \
         path_state x JOIN state s ON s.node=x.state JOIN node n ON n.id=s.node LEFT JOIN \
         input_state i ON i.state=s.node{} WHERE x.path IN (SELECT value FROM json_each(?1)) \
         ORDER BY x.path,x.state,x.access,x.location",
        location_joins("x.location")
    )
});

/// A state's scope, then its trust, which an input state alone has.
impl Selected for StateScoped<Trusted> {
    fn select(cells: &mut Cells<'_>) -> DbResult<Self> {
        let scope = cells.read()?;
        if scope != StateScope::Input {
            cells.skip(1);
        }
        Self::of(scope, || {
            Ok(Trusted {
                trust: cells.read()?,
            })
        })
    }
}

/// The steps of the paths bound as `?1`, a path's together in position order, without what
/// steps share: a component's title and a location.
const STEP_ROWS: &str = "SELECT s.path,s.position,s.component,s.location,s.note FROM path_step s \
    WHERE s.path IN (SELECT value FROM json_each(?1)) ORDER BY s.path,s.position";
/// The accesses of the paths bound as `?1`, a path's together in the order its view lists them.
const ACCESS_ROWS: &str = "SELECT x.path,x.state,x.access,x.location FROM path_state x WHERE \
    x.path IN (SELECT value FROM json_each(?1)) ORDER BY x.path,x.state,x.access,x.location";
/// The states bound as `?1`, as an access shows the one it names.
const ACCESSED: &str = "SELECT j.value,n.title,s.scope,i.trust,s.status FROM json_each(?1) j CROSS \
    JOIN state s ON s.node=j.value CROSS JOIN node n ON n.id=s.node LEFT JOIN input_state i ON \
    i.state=s.node";

/// What a listing shows of its paths' routes, as each path's own view does: its steps in
/// position order and the states it accesses. Across a page many steps and accesses share a
/// component, a state or a location, so the rows are read narrow and each of those once. A
/// single path shares little: its view reads [`STEPS`] and [`STATES`], which join them.
#[derive(Default)]
pub(super) struct Routes {
    pub(super) steps: HashMap<NodeId, Vec<Step>>,
    pub(super) states: HashMap<NodeId, Vec<AccessRef>>,
}

impl Routes {
    /// The routes of `paths`: their steps where `steps`, their accesses where `states`.
    pub(super) fn read(db: &Db, paths: &[NodeId], steps: bool, states: bool) -> Result<Self> {
        fn distinct<T: Ord>(mut ids: Vec<T>) -> Vec<T> {
            ids.sort_unstable();
            ids.dedup();
            ids
        }
        let ids = json_list(paths)?;
        let stepped: Vec<(NodeId, i64, NodeId, Option<i64>, String)> = match steps {
            true => db.select(STEP_ROWS, params![ids.as_str()])?,
            false => Vec::new(),
        };
        let accessed: Vec<(NodeId, StateId, Access, i64)> = match states {
            true => db.select(ACCESS_ROWS, params![ids.as_str()])?,
            false => Vec::new(),
        };

        let stepped_at = stepped.iter().filter_map(|&(_, _, _, at, _)| at);
        let accessed_at = accessed.iter().map(|&(_, _, _, at)| at);
        let sites = locations(db, &distinct(stepped_at.chain(accessed_at).collect()))?;
        let mut graph = Graph::new(db);
        let components = stepped.iter().map(|&(_, _, component, _, _)| component);
        graph.title.load(components)?;
        let named = distinct(accessed.iter().map(|&(_, state, _, _)| state).collect());
        type Shown = (String, StateScoped<Trusted>, RecordStatus);
        let shown: HashMap<StateId, Shown> = match named.is_empty() {
            true => HashMap::new(),
            false => {
                let shown = db.select(ACCESSED, params![json_list(&named)?])?;
                shown.into_iter().collect()
            }
        };

        let mut routes = Self::default();
        for (path, position, id, at, note) in stepped {
            let title = graph.title.one(id).cloned();
            let title = title.ok_or_else(|| corrupt("a step's component is no node"))?;
            let steps = routes.steps.entry(path).or_default();
            steps.push(Step {
                position,
                component: Ref { id, title },
                location: at.and_then(|at| sites.get(&at).cloned()),
                note,
            });
        }
        for (path, id, access, at) in accessed {
            let (title, scope, status) = (shown.get(&id).cloned())
                .ok_or_else(|| corrupt("an accessed state is no state"))?;
            let location = (sites.get(&at).cloned())
                .ok_or_else(|| corrupt("a required location is missing"))?;
            let states = routes.states.entry(path).or_default();
            states.push(AccessRef {
                id,
                title,
                scope,
                status,
                access,
                location,
            });
        }
        Ok(routes)
    }
}

pub(super) fn path_premises(db: &Db, path: NodeId) -> Result<Vec<PremiseRef>> {
    Ok(db.select(PATH_PREMISES.as_str(), params![path])?)
}

pub(super) fn environments(
    db: &Db,
    sql: &'static str,
    params: Vec<libsql::Value>,
    limit: usize,
) -> Result<Vec<EnvironmentView>> {
    let mut environments: Vec<EnvironmentView> = db.select_up_to(sql, params, limit)?;
    let ids: Vec<i64> = environments
        .iter()
        .map(|environment| environment.id.0)
        .collect();
    let served: Vec<(usize, Served)> = db.select(
        "SELECT j.key,ei.interface,ei.address FROM json_each(?1) j JOIN environment_interface ei \
         ON ei.environment=j.value ORDER BY j.key,ei.interface",
        params![json_list(&ids)?],
    )?;
    for (index, served) in served {
        environments[index].serves.push(served);
    }
    Ok(environments)
}

/// A component's files, each after its component.
pub(super) const FILES: &str = "SELECT component,file FROM component_file WHERE component IN \
    (SELECT value FROM json_each(?1)) ORDER BY component,file";
/// A component's interfaces, each after its component.
pub(super) const INTERFACES: &str = "SELECT component,interface FROM component_interface WHERE \
    component IN (SELECT value FROM json_each(?1)) ORDER BY component,interface";

/// A component's inventory look, and whether it is current.
static LOOK: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT li.event,NOT {} FROM component_inventory li WHERE li.component=?1",
        queues::unlooked("?1")
    )
});

pub(super) fn component(db: &Db, head: Head) -> Result<ComponentView> {
    let id = head.id;
    let (status, in_scope) = stored(
        db,
        "SELECT status,in_scope FROM component WHERE node=?1",
        params![id],
    )?;
    Ok(ComponentView {
        status,
        inventoried: db.select_one(LOOK.as_str(), params![id])?,
        in_scope,
        files: members(db, FILES, id)?,
        interfaces: members(db, INTERFACES, id)?,
        paths: db.select(
            "SELECT DISTINCT n.id,n.title FROM path_step s JOIN node n ON n.id=s.path WHERE \
             s.component=?1 AND n.merged_into IS NULL ORDER BY n.id",
            params![id],
        )?,
        flaws: db.select(
            "SELECT f.node,n.title,f.status FROM flaw_standing f JOIN node n ON n.id=f.node WHERE \
             f.component=?1 AND n.merged_into IS NULL ORDER BY f.node",
            params![id],
        )?,
        head,
    })
}

pub(super) fn path(db: &Db, head: Head) -> Result<PathView> {
    let id = head.id;
    let mut steps = members(db, &STEPS, id)?;
    Ok(PathView {
        ahead: Step::take_ahead(&mut steps),
        steps,
        states: members(db, &STATES, id)?,
        premises: path_premises(db, id)?,
        candidates: db.select(
            "SELECT n.id,n.title,s.state FROM node n CROSS JOIN candidate_held s ON \
             s.candidate=n.id WHERE n.id IN (SELECT candidate FROM candidate_action WHERE \
             path=?1) AND n.merged_into IS NULL ORDER BY n.id",
            params![id],
        )?,
        status: stored(db, "SELECT status FROM path WHERE node=?1", params![id])?,
        head,
    })
}

static INPUT: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT {LOCATION_COLUMNS},i.trust FROM input_state i{} WHERE i.state=?1",
        location_joins("i.location")
    )
});
static ACCESSES: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT n.id,n.title,x.access,{LOCATION_COLUMNS} FROM path_state x JOIN node n ON \
         n.id=x.path{} WHERE x.state=?1 ORDER BY x.path,x.access,x.location",
        location_joins("x.location")
    )
});
/// A state's check, and whether it is current.
static CHECK: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT c.event,e.note,NOT ifnull({},1) FROM state_check c JOIN event e ON e.id=c.event \
         WHERE c.state=?1",
        queues::check_stale("c.state", "c.event")
    )
});

pub(super) fn state(db: &Db, head: Head) -> Result<StateView> {
    let id = head.id;
    let (scope, status) = stored(
        db,
        "SELECT scope,status FROM state WHERE node=?1",
        params![id],
    )?;
    let scope = StateScoped::of(scope, || {
        let read = db.select_one(INPUT.as_str(), params![id])?;
        Ok::<_, Error>(LiveInput { read })
    })?;
    let accesses = db.select(ACCESSES.as_str(), params![id])?;
    let rests_on = db.select(STATE_PREMISES.as_str(), params![id])?;
    let check: Option<CheckView> = db.select_one(CHECK.as_str(), params![id])?;
    Ok(StateView {
        scope,
        status,
        accesses,
        flaws: db.select(
            "SELECT f.node,n.title,f.status FROM flaw_state x JOIN flaw_standing f ON \
             f.node=x.flaw JOIN node n ON n.id=f.node WHERE x.state=?1 ORDER BY f.node",
            params![id],
        )?,
        premises: decided_premises(db, id)?,
        check: check.map(|check| CheckView { rests_on, ..check }),
        head,
    })
}

/// The decided premises of the flaws leaving state `state` wrong.
pub(in crate::store) fn decided_premises(db: &Db, state: NodeId) -> Result<Vec<DecidedPremise>> {
    Ok(db.select(
        "SELECT p.node,n.title,p.scope,p.status,p.decided,(SELECT max(task) FROM event_task WHERE \
         event=p.decided),(SELECT count(*) FROM evidence WHERE node=p.node) FROM (SELECT DISTINCT \
         fp.premise FROM flaw_state fs JOIN flaw_premise fp ON fp.flaw=fs.flaw WHERE fs.state=?1) \
         x JOIN premise_standing p ON p.node=x.premise JOIN node n ON n.id=p.node WHERE \
         p.status!='undecided' ORDER BY p.node",
        params![state],
    )?)
}

/// The proposal of each result on node `?1`: its event, agent and outermost task, then its value.
const PREMISE_PROPOSAL: &str = "SELECT e.id,e.agent,(SELECT max(task) FROM event_task WHERE event=e.id),r.status FROM \
     premise_standing s JOIN premise_decision r ON r.event=s.proposed JOIN event e ON \
     e.id=r.event WHERE s.node=?1";
const FLAW_PROPOSAL: &str = "SELECT e.id,e.agent,(SELECT max(task) FROM event_task WHERE event=e.id),r.status FROM \
     flaw_standing s JOIN flaw_judgement r ON r.event=s.proposed JOIN event e ON e.id=r.event \
     WHERE s.node=?1";
const ASSESSMENT_PROPOSAL: &str = "SELECT e.id,e.agent,(SELECT max(task) FROM event_task WHERE event=e.id),r.vector,\
     r.severity FROM candidate_result s JOIN candidate_assessment r ON \
     r.event=s.assessment_proposed JOIN event e ON e.id=r.event WHERE s.candidate=?1";
const VERDICT_PROPOSAL: &str = "SELECT e.id,e.agent,(SELECT max(task) FROM event_task WHERE event=e.id),r.verdict FROM \
     candidate_result s JOIN candidate_verdict r ON r.event=s.verdict_proposed JOIN event e ON \
     e.id=r.event WHERE s.candidate=?1";

/// Node `node`'s proposal `sql` reads, its result as `value` gives it.
fn proposal<S: Selected, T>(
    db: &Db,
    session: SessionId,
    sql: &'static str,
    node: NodeId,
    value: impl FnOnce(S) -> T,
) -> Result<Option<Proposal<T>>> {
    let found: Option<(EventId, i64, Option<TaskId>, S)> = db.select_one(sql, params![node])?;
    found
        .map(|(event, agent, task, result)| {
            Ok(Proposal {
                value: value(result),
                event,
                task,
                agent: crate::store::ledger::events::agent_id(db, session, agent)?,
            })
        })
        .transpose()
}

impl Selected for Scored {
    fn select(cells: &mut Cells<'_>) -> DbResult<Self> {
        let (vector, severity): (Cvss40, _) = cells.read()?;
        Ok(Self {
            score: vector.score(),
            vector: vector.to_string(),
            severity,
        })
    }
}

/// Node `node`'s proposals of the results `phase` records on it.
pub(in crate::store) fn proposed(
    db: &Db,
    session: SessionId,
    phase: Phase,
    node: NodeId,
) -> Result<Vec<Proposal<Proposed>>> {
    use Proposed::{Assessment, Flaw, Premise, Verdict};
    let found = match phase {
        Phase::Settle => vec![proposal(db, session, PREMISE_PROPOSAL, node, Premise)?],
        Phase::Chain => vec![proposal(db, session, FLAW_PROPOSAL, node, Flaw)?],
        Phase::Review => vec![
            proposal(db, session, ASSESSMENT_PROPOSAL, node, Assessment)?,
            proposal(db, session, VERDICT_PROPOSAL, node, Verdict)?,
        ],
        Phase::Inventory | Phase::Sweep | Phase::Check | Phase::Test | Phase::Report => Vec::new(),
    };
    Ok(found.into_iter().flatten().collect())
}

static PREMISE: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT p.scope,p.status,p.disputed,{LOCATION_COLUMNS} FROM premise_standing p{} WHERE \
         p.node=?1",
        location_joins("p.location")
    )
});

pub(super) fn premise(db: &Db, session: SessionId, head: Head) -> Result<PremiseView> {
    #[derive(Selected)]
    struct Held {
        scope: PremiseScope,
        status: PremiseStatus,
        disputed: bool,
        #[select(with = any_location)]
        location: Option<Location>,
    }
    let id = head.id;
    let held: Held = stored(db, PREMISE.as_str(), params![id])?;
    Ok(PremiseView {
        scope: held.scope,
        status: held.status,
        proposed: proposal(db, session, PREMISE_PROPOSAL, id, identity)?,
        disputed: held.disputed,
        location: held.location,
        flaws: db.select(
            "SELECT n.id,n.title FROM flaw_premise x JOIN node n ON n.id=x.flaw WHERE x.premise=?1 \
             ORDER BY n.id",
            params![id],
        )?,
        paths: db.select(
            "SELECT n.id,n.title FROM path_premise x JOIN node n ON n.id=x.path WHERE \
             x.premise=?1 ORDER BY n.id",
            params![id],
        )?,
        states: db.select(
            "SELECT n.id,n.title FROM state_premise x JOIN node n ON n.id=x.state WHERE \
             x.premise=?1 ORDER BY n.id",
            params![id],
        )?,
        rests_on: db.select(RESTS_ON.as_str(), params![id])?,
        rested_on_by: db.select(RESTED_ON_BY.as_str(), params![id])?,
        head,
    })
}

pub(super) fn flaw_premises(db: &Db, flaw: NodeId) -> Result<Vec<PremiseRef>> {
    Ok(db.select(FLAW_PREMISES.as_str(), params![flaw])?)
}

/// The premises of the chains of the candidates bound as `?1`: all, and the undecided.
static CHAINED: LazyLock<[String; 2]> = LazyLock::new(|| {
    ["true", "p.status='undecided'"].map(|filter| {
        format!(
            "SELECT p.node,n.title,p.scope,p.status,x.candidate FROM ({}) x CROSS JOIN \
             premise_standing p ON p.node=x.premise CROSS JOIN node n ON n.id=p.node WHERE \
             {filter} ORDER BY x.candidate,p.node",
            crate::store::ledger::facts::chain_premises()
        )
    })
});

/// Each candidate's chain premises, oldest first.
pub(super) fn chain_premises(
    db: &Db,
    candidates: impl Iterator<Item = CandidateId>,
) -> Result<BTreeMap<CandidateId, Vec<PremiseRef>>> {
    chained(db, &CHAINED[0], candidates)
}

/// Each candidate's undecided chain premises, oldest first.
pub(in crate::store) fn undecided_premises(
    db: &Db,
    candidates: impl Iterator<Item = CandidateId>,
) -> Result<BTreeMap<CandidateId, Vec<PremiseRef>>> {
    chained(db, &CHAINED[1], candidates)
}

fn chained(
    db: &Db,
    sql: &'static str,
    candidates: impl Iterator<Item = CandidateId>,
) -> Result<BTreeMap<CandidateId, Vec<PremiseRef>>> {
    let ids: Vec<_> = candidates.collect();
    let mut premises = BTreeMap::<CandidateId, Vec<PremiseRef>>::new();
    if ids.is_empty() {
        return Ok(premises);
    }
    db.scan(sql, params![json_list(&ids)?], |row| -> Result<_> {
        let (premise, candidate) = Cells::of(row).read()?;
        premises.entry(candidate).or_default().push(premise);
        Ok(ControlFlow::Continue(()))
    })?;
    Ok(premises)
}

static FLAW: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT f.component,c.title,f.cwe,f.status,{LOCATION_COLUMNS} FROM flaw_standing f JOIN \
         node c ON c.id=f.component{} WHERE f.node=?1",
        location_joins("f.location")
    )
});

pub(super) fn flaw(db: &Db, session: SessionId, head: Head) -> Result<FlawView> {
    let id = head.id;
    let (component, cwe, status, location) = stored(db, FLAW.as_str(), params![id])?;
    Ok(FlawView {
        component,
        cwe,
        status,
        proposed: proposal(db, session, FLAW_PROPOSAL, id, identity)?,
        location,
        premises: flaw_premises(db, id)?,
        states: db.select(
            "SELECT n.id,n.title FROM flaw_state x JOIN node n ON n.id=x.state WHERE x.flaw=?1 \
             ORDER BY n.id",
            params![id],
        )?,
        candidates: db.select(
            "SELECT n.id,n.title,cf.position FROM candidate_flaw cf JOIN node n ON \
             n.id=cf.candidate WHERE cf.flaw=?1 AND n.merged_into IS NULL ORDER BY n.id",
            params![id],
        )?,
        finding: db.select_one("SELECT node FROM finding WHERE root=?1", params![id])?,
        head,
    })
}

static SETTLING_TEST: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT {}",
        crate::store::ledger::facts::settling_test("?1")
    )
});

pub(super) fn candidate(db: &Db, session: SessionId, head: Head) -> Result<CandidateView> {
    /// Its standing, then its assessment and its verdict, each with its event's note.
    #[derive(Selected)]
    struct Judged {
        status: Status,
        confidence: Option<ConfidenceTier>,
        scored: Option<Cvss40>,
        severity: Option<Severity>,
        rationale: Option<String>,
        assessed_current: bool,
        verdict: Option<Verdict>,
        reasons: Option<String>,
        reviewed_current: bool,
    }
    let id = head.id;
    let judged: Judged = stored(
        db,
        "SELECT s.state,s.confidence,s.vector,s.severity,a.note,s.assessed_current,s.verdict,\
         r.note,s.reviewed_current FROM candidate_state s LEFT JOIN event a ON \
         a.id=s.assessed LEFT JOIN event r ON r.id=s.reviewed WHERE s.candidate=?1",
        params![id],
    )?;
    let actions: Vec<Ref> = db.select(
        "SELECT a.path,n.title FROM candidate_action a JOIN node n ON n.id=a.path WHERE \
         a.candidate=?1 ORDER BY a.position",
        params![id],
    )?;
    let actions = (actions.into_iter())
        .map(|path| {
            let mut steps = members(db, &STEPS, path.id)?;
            Ok(ActionView {
                ahead: Step::take_ahead(&mut steps),
                steps,
                states: members(db, &STATES, path.id)?,
                premises: path_premises(db, path.id)?,
                path,
            })
        })
        .collect::<Result<_>>()?;
    let chain: Vec<FlawRef> = db.select(
        "SELECT f.node,n.title,f.status FROM candidate_flaw cf JOIN flaw_standing f ON \
         f.node=cf.flaw JOIN node n ON n.id=f.node WHERE cf.candidate=?1 ORDER BY cf.position",
        params![id],
    )?;
    let chain = (chain.into_iter())
        .map(|flaw| {
            Ok(ChainLink {
                premises: flaw_premises(db, flaw.id.into())?,
                flaw,
            })
        })
        .collect::<Result<_>>()?;
    let mut tests: Vec<TestView> = db.select(
        "SELECT t.id,t.result,e.note,t.environment FROM test t JOIN event e ON e.id=t.event WHERE \
         t.candidate=?1 ORDER BY t.id",
        params![id],
    )?;
    for test in &mut tests {
        test.artifacts = db.select(
            "SELECT path,role FROM test_artifact WHERE test=?1 ORDER BY path",
            params![test.id],
        )?;
    }
    Ok(CandidateView {
        actions,
        chain,
        status: judged.status,
        confidence: judged.confidence,
        assessment: (judged.scored.zip(judged.severity)).map(|(vector, severity)| AssessmentView {
            vector: vector.to_string(),
            severity,
            score: vector.score(),
            note: judged.rationale,
            current: judged.assessed_current,
        }),
        verdict: judged.verdict.map(|verdict| VerdictView {
            verdict,
            note: judged.reasons,
            current: judged.reviewed_current,
        }),
        proposed_assessment: proposal(db, session, ASSESSMENT_PROPOSAL, id, identity)?,
        proposed_verdict: proposal(db, session, VERDICT_PROPOSAL, id, identity)?,
        tests,
        settling_test: stored(db, SETTLING_TEST.as_str(), params![id])?,
        environments: environments(
            db,
            "SELECT id,instructions,candidate,event FROM environment WHERE candidate=?1 ORDER BY \
             event",
            params![id],
            usize::MAX,
        )?,
        head,
    })
}

static CURRENT: LazyLock<String> =
    LazyLock::new(|| format!("SELECT {}", queues::current_finding("?1")));

pub(super) fn finding(db: &Db, head: Head) -> Result<FindingView> {
    let id = head.id;
    let (root, affected, cause, reproduction, fix, not_shown): (Ref, _, _, _, _, _) = stored(
        db,
        "SELECT n.id,n.title,f.affected,f.cause,f.reproduction,f.fix,f.not_shown FROM finding f \
         JOIN node n ON n.id=f.root WHERE f.node=?1",
        params![id],
    )?;
    let scenarios = db.select(
        "SELECT s.candidate,n.title,s.state,s.confidence,s.severity FROM finding_scenario s JOIN \
         node n ON n.id=s.candidate WHERE s.root=?1 ORDER BY s.state='unproven',s.rank DESC,\
         s.candidate",
        params![root.id],
    )?;
    let current = stored(db, CURRENT.as_str(), params![id])?;
    Ok(FindingView {
        root,
        affected,
        cause,
        reproduction,
        fix,
        not_shown,
        scenarios,
        current,
        head,
    })
}
