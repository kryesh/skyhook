//! Current state, kept: what a read would otherwise derive again from the log for every node
//! it visits. Each kept row has one definition, a function of the recorded facts, read by key.
//! A write keeps none of them up to date itself: it declares what it changed, the nodes its
//! event names and the relations it altered, and [`apply`], called once as the event is
//! recorded, follows those changes through the rows that depend on them. Deriving every
//! row again from the recorded facts changes nothing.

use std::collections::{BTreeMap, BTreeSet};

use libsql::Row as Columns;
use skyhook::db::{Db, enum_column, params};

use crate::store::ledger::bearing;
use crate::store::ledger::standing::{edited, owned};
use crate::store::work::queues;
use crate::store::work::scope::unscoped;
use crate::store::work::synthesis::{self, Fact};
use crate::store::*;

type Nodes = BTreeSet<NodeId>;

/// What a write altered that its event names no node for: the relations a kept row reads
/// through, as they were before it.
#[derive(Default)]
pub(super) struct Altered {
    /// The components a path stepped through before its steps were replaced.
    pub(super) stepped: Nodes,
    /// The locations an input state was taken from.
    pub(super) vacated: BTreeSet<LocationId>,
    /// The premises a state's check rested on and no longer does.
    pub(super) released: Nodes,
    /// The paths created, given other steps, retracted, restored or merged: those that reach
    /// what they step through and access where they did not, or the reverse.
    pub(super) rerouted: Nodes,
    /// The components that entered the scope or left it.
    pub(super) rescoped: Nodes,
}

/// The states whose check rests on a premise of those bound.
const CHECKED_ON: &str = "SELECT sp.state FROM json_each(?1) j CROSS JOIN state_premise sp ON \
    sp.premise=j.value";
/// The candidates holding a flaw of those bound, merged ones included.
const HOLDING: &str = "SELECT cf.candidate FROM json_each(?1) j CROSS JOIN candidate_flaw cf ON \
    cf.flaw=j.value";
/// The candidates performing a path of those bound, merged ones included.
const PERFORMING: &str = "SELECT ca.candidate FROM json_each(?1) j CROSS JOIN candidate_action \
    ca ON ca.path=j.value";
/// The candidates whose chain rests on a premise of those bound.
const RESTING: &str = "SELECT cf.candidate FROM json_each(?1) j CROSS JOIN flaw_premise fp ON \
    fp.premise=j.value CROSS JOIN candidate_flaw cf ON cf.flaw=fp.flaw UNION SELECT \
    pa.candidate FROM json_each(?1) j CROSS JOIN path_premise pp ON pp.premise=j.value CROSS \
    JOIN candidate_action pa ON pa.path=pp.path";
/// The roots, among those of the candidates bound, that a report task ever began on: those
/// whose earlier begins are offers while their members differ from the ones each was offered.
const OFFERED: &str = "SELECT DISTINCT r.flaw FROM json_each(?1) j CROSS JOIN candidate_flaw r \
    ON r.candidate=j.value AND r.position=0 WHERE EXISTS (SELECT 1 FROM task_node ot WHERE \
    ot.phase='report' AND ot.node=r.flaw)";
/// The roots of the candidates bound.
const ROOTS: &str = "SELECT cf.flaw FROM json_each(?1) j CROSS JOIN candidate_flaw cf ON \
    cf.candidate=j.value AND cf.position=0";
/// The paths whose entry step lies in a file the event gave a component of those bound: one
/// taken from another included.
const GIVEN: &str = "SELECT s.path FROM json_each(?1) j CROSS JOIN component_file cf ON \
    cf.component=j.value AND cf.event=?2 CROSS JOIN code_location l ON l.file=cf.file CROSS \
    JOIN path_step s ON s.location=l.location AND s.position=0";
/// The paths whose entry step lies in a component of those bound, or in a file one of them
/// owns: those a merge into one of them, or its entering or leaving the scope, may bring
/// within the scope or put outside it.
const ENTERING: &str = "SELECT s.path FROM json_each(?1) j CROSS JOIN path_step s ON \
    s.component=j.value AND s.position=0 UNION SELECT s.path FROM json_each(?1) j CROSS JOIN \
    component_file cf ON cf.component=j.value CROSS JOIN code_location l ON l.file=cf.file \
    CROSS JOIN path_step s ON s.location=l.location AND s.position=0";
/// The states a path of those bound accesses that no other unretracted path entering within
/// the scope does: those whose reach from within it those paths can decide. The paths share
/// most of what they access, so each state is looked up once.
const REACHED: &str = concat!(
    "WITH moved(path) AS MATERIALIZED (SELECT value FROM json_each(?1)) SELECT ps.state FROM \
     (SELECT DISTINCT r.state FROM moved m CROSS JOIN path_state r ON r.path=m.path) ps WHERE \
     NOT EXISTS (SELECT 1 FROM path_state wa CROSS JOIN path wp ON wp.node=wa.path AND wp.status!='retracted' \
     WHERE wa.state=ps.state AND wa.path NOT IN (SELECT path FROM moved) AND NOT ",
    unscoped!("wa.path"),
    ")"
);
/// The components a path of those bound steps through that no other live unretracted path
/// entering within the scope does: as [`REACHED`], for the flaws in them.
const STEPPING: &str = concat!(
    "WITH moved(path) AS MATERIALIZED (SELECT value FROM json_each(?1)) SELECT s.component FROM \
     (SELECT DISTINCT r.component FROM moved m CROSS JOIN path_step r ON r.path=m.path) s WHERE \
     NOT EXISTS (SELECT 1 FROM path_step ws CROSS JOIN path wp ON wp.node=ws.path AND wp.status!='retracted' \
     CROSS JOIN node wn ON wn.id=ws.path AND wn.merged_into IS NULL WHERE \
     ws.component=s.component AND ws.path NOT IN (SELECT path FROM moved) AND NOT ",
    unscoped!("ws.path"),
    ")"
);
/// The candidates entering by a path of those bound.
const ENTRANTS: &str = "SELECT ca.candidate FROM json_each(?1) j CROSS JOIN candidate_action ca \
    ON ca.path=j.value AND ca.position=0";
/// The flaws a candidate of those bound holds.
const HELD: &str = "SELECT cf.flaw FROM json_each(?1) j CROSS JOIN candidate_flaw cf ON \
    cf.candidate=j.value";
/// The flaws in a component of those bound.
const SITED: &str = "SELECT f.node FROM json_each(?1) j CROSS JOIN flaw f ON f.component=j.value";
/// The flaws leaving a state of those bound wrong.
const WRONGING: &str = "SELECT fs.flaw FROM json_each(?1) j CROSS JOIN flaw_state fs ON \
    fs.state=j.value";
/// The premises a flaw of those bound depends on.
const DEPENDED: &str = "SELECT fp.premise FROM json_each(?1) j CROSS JOIN flaw_premise fp ON \
    fp.flaw=j.value";
/// The premises a path of those bound relies on.
const RELIED: &str = "SELECT pp.premise FROM json_each(?1) j CROSS JOIN path_premise pp ON \
    pp.path=j.value";
/// The paths a candidate of those bound performs.
const ACTED: &str = "SELECT ca.path FROM json_each(?1) j CROSS JOIN candidate_action ca ON \
    ca.candidate=j.value";
/// The premises the check of a state of those bound rests on.
const RESTED: &str = "SELECT sp.premise FROM json_each(?1) j CROSS JOIN state_premise sp ON \
    sp.state=j.value";
/// The premises bound and every premise one of them rests on at any remove: a settle is owed
/// while work relies on its premise or on one resting on it.
const BELOW: &str = "WITH RECURSIVE below(node) AS (SELECT value FROM json_each(?1) UNION \
    SELECT pb.rests_on FROM below b CROSS JOIN premise_basis pb ON pb.premise=b.node) SELECT \
    node FROM below";
/// The components owning a location of those bound: in the code of one of its files, in one
/// of its files as a binary image, or on one of its interfaces.
const OWNING: &str = "SELECT cf.component FROM json_each(?1) j CROSS JOIN code_location l ON \
    l.location=j.value CROSS JOIN component_file cf ON cf.file=l.file UNION SELECT \
    cf.component FROM json_each(?1) j CROSS JOIN binary_location l ON l.location=j.value CROSS \
    JOIN component_file cf ON cf.file=l.image UNION SELECT ci.component FROM json_each(?1) j \
    CROSS JOIN interface_location l ON l.location=j.value CROSS JOIN component_interface ci ON \
    ci.interface=l.interface";
/// The components owning the location of an input state of those bound.
const LOCATED: &str = "SELECT cf.component FROM json_each(?1) j CROSS JOIN input_state i ON \
    i.state=j.value CROSS JOIN code_location l ON l.location=i.location CROSS JOIN \
    component_file cf ON cf.file=l.file UNION SELECT cf.component FROM json_each(?1) j CROSS \
    JOIN input_state i ON i.state=j.value CROSS JOIN binary_location l ON \
    l.location=i.location CROSS JOIN component_file cf ON cf.file=l.image UNION SELECT \
    ci.component FROM json_each(?1) j CROSS JOIN input_state i ON i.state=j.value CROSS JOIN \
    interface_location l ON l.location=i.location CROSS JOIN component_interface ci ON \
    ci.interface=l.interface";
/// The components owning an interface the environment the event recorded serves.
const SERVING: &str = "SELECT ci.component FROM environment ev CROSS JOIN \
    environment_interface ei ON ei.environment=ev.id CROSS JOIN component_interface ci ON \
    ci.interface=ei.interface WHERE ev.event=?1";
/// The paths running through an interface the environment the event recorded serves.
const SERVED: &str = "WITH shown(location) AS (SELECT il.location FROM environment ev CROSS JOIN \
    environment_interface ei ON ei.environment=ev.id CROSS JOIN interface_location il ON \
    il.interface=ei.interface WHERE ev.event=?1) SELECT ps.path FROM shown CROSS JOIN path_state \
    ps ON ps.location=shown.location UNION SELECT s.path FROM shown CROSS JOIN path_step s ON \
    s.location=shown.location";
/// The premises the chain of a candidate of those bound rests on.
const CHAINED: &str = "SELECT fp.premise FROM json_each(?1) j CROSS JOIN candidate_flaw cf ON \
    cf.candidate=j.value CROSS JOIN flaw_premise fp ON fp.flaw=cf.flaw UNION SELECT pp.premise \
    FROM json_each(?1) j CROSS JOIN candidate_action pa ON pa.candidate=j.value CROSS JOIN \
    path_premise pp ON pp.path=pa.path";
/// The candidates a test of which the environment the event recorded bears on: its own, or
/// every tested one where it is for none.
const TESTED: &str = "SELECT DISTINCT t.candidate FROM environment ev CROSS JOIN test t ON \
    ev.candidate IS NULL OR t.candidate=ev.candidate WHERE ev.event=?1";

fn batch(nodes: &Nodes) -> Vec<NodeId> {
    nodes.iter().copied().collect()
}

fn select(db: &Db, sql: &'static str, params: Vec<libsql::Value>) -> Result<Nodes> {
    let mut nodes = Nodes::new();
    db.scan(sql, params, |row| -> Result<_> {
        nodes.insert(NodeId(row.get(0)?));
        Ok(std::ops::ControlFlow::Continue(()))
    })?;
    Ok(nodes)
}

/// Follow one relation from the whole set of changed keys at once.
fn related<T: serde::Serialize>(
    db: &Db,
    event: EventId,
    sql: &'static str,
    keys: &BTreeSet<T>,
) -> Result<Nodes> {
    if keys.is_empty() {
        return Ok(Nodes::new());
    }
    let bound = serde_json::to_string(keys).map_err(|error| corrupt(error.to_string()))?;
    select(db, sql, params![bound, event])
}

/// The session reopened with its sweeps able to examine other kinds of location, which no event
/// records.
pub(in crate::store) fn reopened(db: &Db) -> Result<()> {
    let paths = rows(db, "SELECT node FROM path", Vec::new(), |row| {
        Ok(NodeId(row.get(0)?))
    })?;
    sweeps(db, &paths)
}

/// Keep again whether a sweep of each of `paths` is owed, or waits for something to examine.
fn sweeps(db: &Db, paths: &[NodeId]) -> Result<()> {
    queues::keep(db, Phase::Sweep, paths)?;
    synthesis::keep(db, Fact::Waiting, paths)
}

/// The tables of kept rows.
const KEPT: [&str; 6] = [
    "subject_basis",
    "premise_held",
    "flaw_held",
    "candidate_held",
    "work_owed",
    "node_fact",
];

/// Derive every kept row from the records, whatever the tables held.
pub(in crate::store) fn rebuild(db: &Db) -> Result<()> {
    for table in KEPT {
        db.execute(format!("DELETE FROM {table}"), Vec::new())?;
    }
    let mut subjects = BTreeMap::<_, Vec<_>>::new();
    let all = rows(db, "SELECT id,kind FROM node", Vec::new(), |row| {
        let node = NodeId(row.get(0)?);
        subjects
            .entry(enum_column::<NodeKind>(row, 1)?)
            .or_default()
            .push(node);
        Ok(node)
    })?;
    let nodes = |kind| subjects.get(&kind).map_or(&[][..], Vec::as_slice);
    for phase in Phase::ALL {
        if phase != Phase::Report {
            bearing::derive(db, phase, nodes(phase.subject()))?;
        }
    }
    for phase in Phase::ALL {
        bearing::edited(db, phase, nodes(phase.subject()))?;
    }
    keep(db, PREMISE, nodes(NodeKind::Premise))?;
    keep(db, FLAW, nodes(NodeKind::Flaw))?;
    keep_candidates(db, nodes(NodeKind::Candidate), &[])?;
    bearing::derive(db, Phase::Report, nodes(NodeKind::Flaw))?;
    for phase in Phase::ALL {
        queues::keep(db, phase, nodes(phase.subject()))?;
    }
    for fact in Fact::ALL {
        synthesis::keep(db, fact, &all)?;
    }
    Ok(())
}

/// Derive each row after the rows it reads, once for all the subjects that may have changed.
pub(super) fn apply(db: &Db, event: EventId, kind: EventKind, altered: &Altered) -> Result<()> {
    use EventKind::{Created, Edited, Linked, Merged, Unlinked};
    use Phase::*;

    let mut named = BTreeMap::<_, Nodes>::new();
    let mut standing = BTreeMap::<_, Nodes>::new();
    let mut own_review = true;
    let mut given = false;
    let roles = bearing::take(db, event, |node, kind, effect| {
        named.entry(kind).or_default().insert(node);
        given |= kind == NodeKind::Component && effect == EventEffect::Changed;
        if effect >= EventEffect::Standing {
            standing.entry(kind).or_default().insert(node);
        }
        if matches!(kind, NodeKind::Flaw | NodeKind::Path) && effect == EventEffect::Changed {
            own_review = false;
        }
    })?;
    let empty = Nodes::new();
    let named = |kind| named.get(&kind).unwrap_or(&empty);
    let standing = |kind| standing.get(&kind).unwrap_or(&empty);
    let components = named(NodeKind::Component);
    let paths = named(NodeKind::Path);
    let states = named(NodeKind::State);
    let premises = named(NodeKind::Premise);
    let flaws = named(NodeKind::Flaw);
    let candidates = named(NodeKind::Candidate);
    let through = |sql, nodes: &Nodes| related(db, event, sql, nodes);

    // Only a change to what a bearing reads can require looking up older events.
    // An event it already rests on is necessarily the latest.
    let empty_roles = BTreeMap::new();
    let taken = |phase| roles.get(&phase).unwrap_or(&empty_roles);
    let derive = |phase, nodes: &Nodes| {
        let subjects = taken(phase);
        let mut pending = Vec::new();
        for &node in nodes {
            if matches!(subjects.get(&node), None | Some(BearingRole::Disputes)) {
                pending.push(node);
            }
        }
        bearing::derive(db, phase, &pending)
    };
    let basis = |phase, nodes: &Nodes| -> Result<Nodes> {
        let mut changed = Nodes::from_iter(derive(phase, nodes)?);
        changed.extend(taken(phase).keys());
        Ok(changed)
    };
    // Naming a component without changing it gives it no files or interfaces.
    if given && matches!(kind, Created | Edited) {
        derive(Inventory, components)?;
    }
    // A merge rests the checks on the survivor without naming their states.
    let check = match kind {
        EventKind::Status => states,
        Merged => &through(CHECKED_ON, premises)?,
        _ => &empty,
    };
    let checked = basis(Check, check)?;
    let edges = matches!(kind, Linked | Unlinked);
    let settled = basis(Settle, if edges { premises } else { &empty })?;
    let chain = if edges || kind == Edited {
        flaws
    } else {
        &empty
    };
    let chained = basis(Chain, chain)?;

    // A link moves the chains of merged candidates too, which its event does not name.
    let mut regroup = Nodes::new();
    if edges || kind == Merged {
        regroup.extend(through(HOLDING, standing(NodeKind::Flaw))?);
        regroup.extend(through(PERFORMING, standing(NodeKind::Path))?);
    }

    // A review counts its candidate's own edits alone: those changing no flaw or path.
    for (&phase, subjects) in &roles {
        if phase == Review && !own_review {
            continue;
        }
        let edits: Vec<_> = subjects
            .iter()
            .filter_map(|(&node, &role)| (role == BearingRole::Edits).then_some(node))
            .collect();
        bearing::edited(db, phase, &edits)?;
    }

    // A settle can rescope a failing premise without changing its standing. Merged candidates
    // still read that scope, though the event no longer names them.
    let mut changed_premises = Nodes::from_iter(keep(db, PREMISE, &batch(premises))?);
    if kind == Edited {
        changed_premises.extend(standing(NodeKind::Premise));
    }
    let groups = batch(flaws);
    let changed_flaws = Nodes::from_iter(keep(db, FLAW, &groups)?);
    regroup.extend(candidates);
    regroup.extend(through(RESTING, &changed_premises)?);
    regroup.extend(through(HOLDING, &changed_flaws)?);
    // A retracted path stands in no chain, a merged candidate's included.
    regroup.extend(through(PERFORMING, &altered.rerouted)?);
    let regrouped = keep_candidates(db, &batch(&regroup), &groups)?;
    let changed = Nodes::from_iter(regrouped.changed);
    let mut reports = through(OFFERED, &changed)?;
    if kind == Edited {
        reports.extend(flaws);
    }
    derive(Report, &reports)?;

    // Reach from within the scope changes with a path's entry or route. A replaced step
    // no longer leads to its component. A merge combines both components' steps and flaws.
    let mut entering = through(GIVEN, components)?;
    if kind == Merged {
        entering.extend(through(ENTERING, components)?);
    }
    entering.extend(through(ENTERING, &altered.rescoped)?);
    let mut reaching = entering.clone();
    reaching.extend(&altered.rerouted);
    let reached = through(REACHED, &reaching)?;
    let mut stepping = through(STEPPING, &reaching)?;
    stepping.extend(&altered.stepped);
    if kind == Merged {
        stepping.extend(components);
    }
    let entrants = through(ENTRANTS, &reaching)?;
    let mut holders = entrants.clone();
    holders.extend(regrouped.relived);
    if matches!(kind, Created | Edited | Merged) {
        holders.extend(candidates);
    }
    let mut relied = changed_flaws;
    if matches!(kind, Created | Edited) {
        relied.extend(flaws);
    }
    relied.extend(through(HELD, &holders)?);
    relied.extend(through(SITED, &stepping)?);

    // A look reads its component, the input states at its locations and the environments
    // serving its interfaces.
    let environment = |sql| {
        if kind == EventKind::Environment {
            select(db, sql, params![event])
        } else {
            Ok(Nodes::new())
        }
    };
    let owed = |phase, nodes: Nodes| queues::keep(db, phase, &Vec::from_iter(nodes));
    let mut inventory = environment(SERVING)?;
    inventory.extend(components);
    inventory.extend(related(db, event, OWNING, &altered.vacated)?);
    inventory.extend(through(LOCATED, states)?);
    owed(Inventory, inventory)?;

    let mut sweeping = paths | &environment(SERVED)?;
    sweeping.extend(&entering);
    sweeps(db, &batch(&sweeping))?;
    let checks = states | &reached;
    owed(Check, &checks | &checked)?;

    // A path counts for its premises while a live candidate within the scope performs it: one
    // whose actions, liveness or entry moved, and a path leaving its actions.
    let relied_on = through(RELIED, &reaching)?;
    let mut performed = through(ACTED, &holders)?;
    performed.extend(paths);
    let mut seeds = premises | &settled;
    seeds.extend(through(DEPENDED, &relied)?);
    seeds.extend(&relied_on);
    seeds.extend(through(RELIED, &performed)?);
    seeds.extend(&altered.released);
    seeds.extend(through(RESTED, &checks)?);
    owed(Settle, through(BELOW, &seeds)?)?;
    let mut chains = flaws | &relied;
    chains.extend(chained);
    chains.extend(through(WRONGING, states)?);
    owed(Chain, chains)?;

    // A changed standing affects tests and reports.
    let affected = candidates | &entrants;
    owed(Review, affected.clone())?;
    let members = &affected | &changed;
    owed(Test, &members | &environment(TESTED)?)?;
    owed(Report, flaws | &through(ROOTS, &members)?)?;

    let mut outside = paths | &reaching;
    outside.extend(affected);
    synthesis::keep(db, Fact::Outside, &batch(&outside))?;

    let mut asked = premises | &relied_on;
    asked.extend(through(DEPENDED, flaws)?);
    asked.extend(through(RELIED, paths)?);
    asked.extend(through(CHAINED, &members)?);
    synthesis::keep(db, Fact::Asked, &batch(&asked))
}

/// Keep a set of nodes as the records leave it: of `nodes`, those `holds` selects, bound as
/// `?1`, are in the set of `key`, and the others are not, by the statements that take a node
/// out of the set's table and put one in.
pub(in crate::store) fn keep_set(
    db: &Db,
    holds: &'static str,
    [leave, join]: [&'static str; 2],
    key: &'static str,
    nodes: &[NodeId],
) -> Result<()> {
    if nodes.is_empty() {
        return Ok(());
    }
    let bound = json_list(nodes)?;
    let holding: Vec<i64> = rows(db, holds, params![bound.clone()], |row| Ok(row.get(0)?))?;
    // The predicate selects each bound node at most once. A single subject, in
    // particular, always needs just one of the two statements.
    let joining = if holding.len() == nodes.len() {
        bound
    } else {
        let joining = json_list(&holding)?;
        db.execute(leave, params![key, bound, joining.clone()])?;
        joining
    };
    if !holding.is_empty() {
        db.execute(join, params![key, joining])?;
    }
    Ok(())
}

/// Keep the standings derived by `sql` from `bound`, returning only the nodes that changed.
fn keep<T: serde::Serialize>(db: &Db, sql: &'static str, bound: &[T]) -> Result<Vec<NodeId>> {
    if bound.is_empty() {
        return Ok(Vec::new());
    }
    rows(db, sql, params![json_list(bound)?], |row| {
        Ok(NodeId(row.get(0)?))
    })
}

// Only an explicit, still-current undecided answer leaves a deployment premise open.
const PREMISE: &str = concat!(
    "INSERT INTO premise_held(premise,decided,status,left_open) SELECT node,decided,\
     ifnull(standing,'undecided'),scope='deployment' AND standing IS 'undecided' FROM (\
     SELECT p.node,p.scope,d.event AS decided,CASE WHEN d.event>=ifnull(",
    edited!("settle", "p.node"),
    ",0) THEN d.status END AS standing FROM json_each(?1) j CROSS JOIN premise p ON \
     p.node=j.value LEFT JOIN premise_decision d ON d.event=",
    owned!("premise_decision", "premise", "p.node"),
    ") WHERE true ON CONFLICT(premise) DO UPDATE SET decided=excluded.decided,\
     status=excluded.status,left_open=excluded.left_open WHERE (decided,status,left_open) \
     IS NOT (excluded.decided,excluded.status,excluded.left_open) RETURNING premise"
);

const FLAW: &str = concat!(
    "INSERT INTO flaw_held(flaw,judged,status) SELECT f.node,d.event,CASE WHEN d.event>=ifnull(",
    edited!("chain", "f.node"),
    ",0) THEN d.status ELSE 'suspected' END FROM json_each(?1) j CROSS JOIN flaw f ON \
     f.node=j.value LEFT JOIN flaw_judgement d ON d.event=",
    owned!("flaw_judgement", "flaw", "f.node"),
    " WHERE true ON CONFLICT(flaw) DO UPDATE SET judged=excluded.judged,status=excluded.status \
     WHERE (judged,status) IS NOT (excluded.judged,excluded.status) RETURNING flaw"
);

/// A demonstration notes other validations in its root group at or below its severity,
/// even a stale one still displayed as validated.
struct Member {
    node: NodeId,
    root: NodeId,
    rank: Option<i64>,
    demonstrated: bool,
    confidence: Option<ConfidenceTier>,
    state: Status,
    standing: Status,
}

impl Member {
    /// Of the members not being derived again, only demonstrations and validations matter.
    const OTHERS: &'static str = "SELECT r.candidate,r.flaw,k.rank,h.demonstrated,h.confidence,\
        h.state,h.standing FROM json_each(?1) j CROSS JOIN candidate_flaw r ON r.flaw=j.value \
        AND r.position=0 CROSS JOIN candidate_held h ON h.candidate=r.candidate CROSS JOIN \
        candidate_result c ON c.candidate=r.candidate CROSS JOIN severity_kind k ON k.name=c.severity \
        WHERE (h.confidence='demonstrated' OR h.standing IN ('validated','noted')) AND \
        r.candidate NOT IN (SELECT value FROM json_each(?2))";

    fn read(row: &Columns) -> Result<Self> {
        Ok(Self {
            node: NodeId(row.get(0)?),
            root: NodeId(row.get(1)?),
            rank: row.get(2)?,
            demonstrated: row.get(3)?,
            confidence: skyhook::db::optional_enum_column(row, 4)?,
            state: enum_column(row, 5)?,
            standing: enum_column(row, 6)?,
        })
    }

    /// A demonstrated member cannot itself be noted, so one maximum serves the group.
    fn states(&self, highest: &BTreeMap<NodeId, i64>) -> (Status, Status) {
        let noted = !self.demonstrated
            && self
                .rank
                .zip(highest.get(&self.root))
                .is_some_and(|(rank, top)| *top >= rank);
        let mark = |status| match status {
            Status::Validated if noted => Status::Noted,
            Status::Noted if !noted => Status::Validated,
            other => other,
        };
        (mark(self.state), mark(self.standing))
    }
}

/// A candidate's results judged against what they rest on, before its group notes it.
struct Candidate {
    member: Member,
    relived: bool,
    assessed_current: bool,
    reviewed_current: bool,
    live: bool,
    stale: bool,
}

impl Candidate {
    /// An assessment rests on the candidate's own edits, a verdict on its review's bearing.
    /// Read the chains of the bound candidates together, once for all four premise flags.
    const READ: &'static str = concat!(
        "WITH resting AS (SELECT cp.candidate,\
         max(p.status='fails' AND q.scope='code') AS code_fails,\
         max(p.status='fails' AND q.scope='deployment') AS deployment_fails,\
         max(p.status='undecided') AS undecided,\
         max(p.status='undecided' AND NOT p.left_open) AS blocked FROM (",
        crate::store::ledger::facts::chain_premises!(each),
        ") cp CROSS JOIN premise_held p ON p.premise=cp.premise CROSS JOIN premise q ON \
         q.node=cp.premise WHERE p.status!='holds' GROUP BY cp.candidate) \
         SELECT c.candidate,n.merged_into IS NOT NULL,",
        crate::store::ledger::views::root!("c.candidate"),
        ",k.rank,",
        crate::store::ledger::views::shortlisted!(),
        ",h.live,c.verdict,ifnull(",
        crate::store::ledger::standing::stamp!("review", "c.assessed", "c.candidate"),
        ">=ifnull(",
        edited!("review", "c.candidate"),
        ",0),0),ifnull(",
        crate::store::ledger::standing::stamp!("review", "c.reviewed", "c.candidate"),
        ">=",
        crate::store::ledger::bearing::basis!(rested "review", "c.candidate"),
        ",0),ifnull((SELECT result='confirmed' FROM test WHERE id=",
        crate::store::ledger::facts::settling_test!("c.candidate"),
        "),0),EXISTS (SELECT 1 FROM candidate_flaw rf CROSS JOIN flaw_held fs ON fs.flaw=rf.flaw \
         WHERE rf.candidate=c.candidate AND fs.status='refuted'),ifnull(r.code_fails,0),\
         ifnull(r.deployment_fails,0),ifnull(r.undecided,0),ifnull(r.blocked,0) \
         FROM json_each(?1) j CROSS JOIN candidate_result c ON c.candidate=j.value \
         JOIN node n ON n.id=c.candidate LEFT JOIN severity_kind k ON k.name=c.severity \
         LEFT JOIN candidate_held h ON h.candidate=c.candidate LEFT JOIN resting r ON \
         r.candidate=c.candidate"
    );

    const WRITE: &'static str = "INSERT INTO candidate_held(candidate,assessed_current,\
        reviewed_current,demonstrated,live,state,standing,stale,confidence) SELECT value->>0,\
        value->>1,value->>2,value->>3,value->>4,value->>5,value->>6,value->>7,value->>8 FROM \
        json_each(?1) WHERE true ON CONFLICT(candidate) DO UPDATE SET \
        assessed_current=excluded.assessed_current,reviewed_current=excluded.reviewed_current,\
        demonstrated=excluded.demonstrated,live=excluded.live,state=excluded.state,\
        standing=excluded.standing,stale=excluded.stale,confidence=excluded.confidence WHERE \
        (assessed_current,reviewed_current,demonstrated,live,state,standing,stale,confidence) \
        IS NOT (excluded.assessed_current,excluded.reviewed_current,excluded.demonstrated,\
        excluded.live,excluded.state,excluded.standing,excluded.stale,excluded.confidence) \
        RETURNING candidate";

    fn read(row: &Columns) -> Result<Self> {
        let merged: bool = row.get(1)?;
        let rank = row.get::<Option<i64>>(3)?;
        let shortlisted = row.get::<Option<bool>>(4)?;
        let verdict = skyhook::db::optional_enum_column(row, 6)?;
        let assessed_current: bool = row.get(7)?;
        let reviewed_at_basis: bool = row.get(8)?;
        let confirmed: bool = row.get(9)?;
        let refuted: bool = row.get(10)?;
        let code_fails: bool = row.get(11)?;
        let deployment_fails: bool = row.get(12)?;
        let undecided: bool = row.get(13)?;
        let blocked: bool = row.get(14)?;

        // A current verdict requires both its basis and the standings it claims.
        let contradicted = refuted || code_fails || deployment_fails;
        let reviewed_current = reviewed_at_basis
            && match verdict {
                Some(Verdict::Validated) => !(undecided || contradicted),
                Some(Verdict::Disproved) => refuted || code_fails,
                Some(Verdict::Unproven) => undecided,
                None => false,
            };
        let disproved = verdict == Some(Verdict::Disproved) && reviewed_current;
        // The deployment rules it out whatever a review would find.
        let excluded = deployment_fails && !disproved;
        let live = !merged && !disproved && !excluded;
        let current = assessed_current && reviewed_current;
        let upheld = current && verdict == Some(Verdict::Validated);
        // An unproven verdict on left-open premises alone is reported and tested as validated.
        let left_open = verdict == Some(Verdict::Unproven)
            && shortlisted == Some(true)
            && undecided
            && !contradicted
            && !blocked;
        let conditional = current && left_open;
        let demonstrated = confirmed && !contradicted;
        let confidence = if merged || !assessed_current {
            None
        } else if upheld || conditional {
            Some(if demonstrated {
                ConfidenceTier::Demonstrated
            } else {
                ConfidenceTier::Confirmed
            })
        } else if undecided || contradicted {
            Some(ConfidenceTier::Conjectured)
        } else {
            Some(ConfidenceTier::Established)
        };

        // The standing the results last left outlives a change to what they rest on, until one
        // contradicts them.
        let standing = if merged {
            Status::Merged
        } else if excluded {
            Status::Excluded
        } else if rank.is_none() {
            Status::Identified
        } else if shortlisted == Some(false) {
            Status::BelowThreshold
        } else {
            match verdict {
                None => Status::Shortlisted,
                Some(Verdict::Disproved) => Status::Disproved,
                Some(_) if contradicted && !reviewed_current => Status::Shortlisted,
                Some(Verdict::Unproven) if left_open => Status::Conditional,
                Some(Verdict::Unproven) => Status::Unproven,
                Some(Verdict::Validated) => Status::Validated,
            }
        };
        let stale = !merged
            && !excluded
            && rank.is_some()
            && (!assessed_current || (verdict.is_some() && !reviewed_current));
        let state = if stale && !assessed_current {
            Status::Identified
        } else if stale && shortlisted == Some(true) {
            Status::Shortlisted
        } else {
            standing
        };
        Ok(Self {
            member: Member {
                node: NodeId(row.get(0)?),
                root: NodeId(row.get(2)?),
                rank,
                demonstrated,
                confidence,
                state,
                standing,
            },
            relived: row.get::<Option<bool>>(5)? != Some(live),
            assessed_current,
            reviewed_current,
            live,
            stale,
        })
    }

    fn row(&self, highest: &BTreeMap<NodeId, i64>) -> impl serde::Serialize {
        let (state, standing) = self.member.states(highest);
        (
            self.member.node,
            self.assessed_current,
            self.reviewed_current,
            self.member.demonstrated,
            self.live,
            state,
            standing,
            self.stale,
            self.member.confidence,
        )
    }
}

/// What deriving candidates' rows again changed.
#[derive(Default)]
struct Regrouped {
    /// The candidates whose row changed.
    changed: Vec<NodeId>,
    /// Those of the candidates derived again that are live now and were not, or the reverse.
    relived: Vec<NodeId>,
}

/// Derive the rows of `candidates` again, and with them the standing of every member of their
/// root groups and of the groups rooted at `roots`, which each other's demonstrations note.
fn keep_candidates(db: &Db, candidates: &[NodeId], roots: &[NodeId]) -> Result<Regrouped> {
    if candidates.is_empty() && roots.is_empty() {
        return Ok(Regrouped::default());
    }
    let listed = json_list(candidates)?;
    let derived = if candidates.is_empty() {
        Vec::new()
    } else {
        rows(
            db,
            Candidate::READ,
            params![listed.clone()],
            Candidate::read,
        )?
    };
    let relived = derived
        .iter()
        .filter(|c| c.relived)
        .map(|c| c.member.node)
        .collect();
    let groups: BTreeSet<NodeId> = derived
        .iter()
        .map(|c| c.member.root)
        .chain(roots.iter().copied())
        .collect();
    let others = rows(
        db,
        Member::OTHERS,
        params![json_list(&Vec::from_iter(groups))?, listed],
        Member::read,
    )?;
    let mut highest = BTreeMap::<NodeId, i64>::new();
    for member in derived.iter().map(|c| &c.member).chain(&others) {
        if member.confidence == Some(ConfidenceTier::Demonstrated)
            && let Some(rank) = member.rank
        {
            highest
                .entry(member.root)
                .and_modify(|top| *top = (*top).max(rank))
                .or_insert(rank);
        }
    }
    let kept: Vec<_> = derived.iter().map(|c| c.row(&highest)).collect();
    let mut changed = keep(db, Candidate::WRITE, &kept)?;

    // Other members keep all their results. Only write a note gained or lost.
    let noted: Vec<_> = others
        .iter()
        .filter_map(|member| {
            let states = member.states(&highest);
            (states != (member.state, member.standing)).then_some((member.node, states.0, states.1))
        })
        .collect();
    changed.extend(keep(
        db,
        "UPDATE candidate_held SET state=j.value->>1,standing=j.value->>2 FROM json_each(?1) j \
         WHERE candidate=j.value->>0 RETURNING candidate",
        &noted,
    )?);
    Ok(Regrouped { changed, relived })
}

#[cfg(test)]
mod tests {
    use serde_json::{from_value, json};
    use skyhook_display::{identity::AgentId, tool::policy::Capability};

    use super::*;
    use crate::store::tests::*;
    use crate::store::{
        PremiseScope::{Code, Deployment},
        PremiseStatus::{Fails, Holds},
    };

    /// Every kept row, by table.
    fn kept(db: &Db) -> Result<Vec<BTreeSet<String>>> {
        let row = |row: &Columns| {
            let cells = (0..row.column_count()).map(|at| row.get_value(at));
            Ok(format!(
                "{:?}",
                cells.collect::<std::result::Result<Vec<_>, _>>()?
            ))
        };
        let table = |table| rows(db, format!("SELECT * FROM {table}"), Vec::new(), row);
        KEPT.iter()
            .map(|name| Ok(BTreeSet::from_iter(table(name)?)))
            .collect()
    }

    /// Deriving every kept row again changes none.
    #[track_caller]
    fn rebuilt(store: &Store) {
        let (before, after) = store
            .write(|db| {
                let before = kept(db)?;
                rebuild(db)?;
                Ok((before, kept(db)?))
            })
            .unwrap();
        for ((table, before), after) in KEPT.iter().zip(&before).zip(&after) {
            if before != after {
                let stale = Vec::from_iter(before.difference(after));
                let rebuilt = Vec::from_iter(after.difference(before));
                panic!("{table} kept {stale:#?}, rebuilt {rebuilt:#?}");
            }
        }
    }

    /// Paths through a common component and flaws at the given lines of its file.
    fn site<const P: usize, const F: usize>(
        store: &Store,
        root: &AgentId,
        file: &str,
        lines: [u32; F],
    ) -> ([PathId; P], [FlawId; F]) {
        let c = component_at(store, root, file, file, "api");
        let paths = std::array::from_fn(|_| route(store, root, file, &[c], None));
        let flaws = lines.map(|line| flaw_at(store, root, c, location(file, line)));
        (paths, flaws)
    }

    fn instances<const N: usize>(store: &Store, root: &AgentId) -> [StateId; N] {
        std::array::from_fn(|_| state(store, root, NewState::Instance))
    }

    fn code_premises<const N: usize>(store: &Store, root: &AgentId) -> [PremiseId; N] {
        std::array::from_fn(|_| premise(store, root, Code))
    }

    fn relies(path: PathId, premise: PremiseId) -> Edge {
        Edge::PathPremise { path, premise }
    }

    fn basis(premise: PremiseId, rests_on: PremiseId) -> Edge {
        Edge::PremiseBasis { premise, rests_on }
    }

    fn depends(flaw: FlawId, premise: PremiseId) -> Edge {
        Edge::FlawPremise { flaw, premise }
    }

    fn wrong(flaw: FlawId, state: StateId) -> Edge {
        Edge::FlawState { flaw, state }
    }

    fn reads(path: PathId, state: StateId, at: Location) -> Edge {
        access(path, state, Access::Read, at)
    }

    fn link(store: &Store, actor: &AgentId, edges: &[Edge]) {
        store.relink(actor, edges, &[]).unwrap();
    }

    fn merge<I: Into<NodeId>>(store: &Store, actor: &AgentId, node: I, into: I) -> Result<()> {
        let change = Merge {
            node: node.into(),
            into: into.into(),
            note: text("duplicate"),
        };
        store.merge(actor, &change)
    }

    fn contradict(store: &Store, actor: &AgentId, node: impl Into<NodeId>) -> Result<()> {
        let evidence = NewEvidence {
            location: None,
            environment: None,
            stance: Stance::Contradicts,
            note: text("seen"),
        };
        store.evidence(actor, node.into(), &[evidence])?;
        Ok(())
    }

    fn mark(store: &Store, actor: &AgentId, change: StatusChange) {
        store.set_status(actor, change, &text("noted")).unwrap();
    }

    fn premise_status(store: &Store, actor: &AgentId, id: PremiseId, status: PremiseStatus) {
        mark(store, actor, StatusChange::Premise { id, status });
    }

    fn retract(store: &Store, actor: &AgentId, id: StateId) {
        let change = StatusChange::State(StateMark::Retracted { id });
        mark(store, actor, change);
    }

    fn rescope(store: &Store, id: PremiseId) {
        let (agent, _, _) = begun(store, &Begin::Settle(Listed::of([id])));
        premise_status(store, &agent, id, Fails);
        edit(store, &agent, id, json!({"scope": Deployment})).unwrap();
    }

    fn at(line: u32) -> Location {
        in_function("lib.c", line, "parse")
    }

    /// Replacing a check releases the disputed premise it used to rest on.
    fn released(store: &Store, root: &AgentId) {
        let [p, q, r] = code_premises(store, root);
        let s = state(store, root, NewState::Instance);
        premise_status(store, root, p, Fails);
        check(store, s, &[p]);
        check(store, s, &[q, r]);
        rebuilt(store);
        premise_status(store, root, q, Fails);
        retract(store, root, s);
        rebuilt(store);
    }

    /// A state whose check rests on a disputed premise merged into an input state, which
    /// takes no check: that premise's settle is owed no more.
    fn merged_checked(store: &Store, root: &AgentId) {
        let p = premise(store, root, Code);
        let s = state(store, root, NewState::Instance);
        let into = input_state(store, root, "input", at(3), Trust::Local);
        premise_status(store, root, p, Holds);
        check(store, s, &[p]);
        merge(store, root, s, into).unwrap();
        rebuilt(store);
    }

    /// Two candidates perform a path relying on a premise. After one merges into the other,
    /// its chain still follows the premise as it fails, changes scope and merges into an
    /// undecided one, and the path as it is retracted.
    fn retracted_performed(store: &Store, root: &AgentId) {
        let c = component_at(store, root, "lib.c", "lib.c", "api");
        let path = route(store, root, "entry", &[c], Some(at(3)));
        let p = premise(store, root, Code);
        link(store, root, &[relies(path, p)]);
        let [f, h] = [1, 2].map(|line| flaw_at(store, root, c, at(line)));
        let [a, b] = [f, h].map(|flaw| candidate(store, root, path, &[flaw]));
        merge(store, root, a, b).unwrap();
        rebuilt(store);
        rescope(store, p);
        rebuilt(store);
        merge(store, root, p, premise(store, root, Code)).unwrap();
        rebuilt(store);
        let status = PathStatus::Retracted;
        mark(store, root, StatusChange::Path { id: path, status });
        rebuilt(store);
    }

    /// A check resting on a premise that a merge joins with a contradicted or failing one,
    /// either way round.
    fn merged_premises(store: &Store, root: &AgentId) {
        for failing in [false, true] {
            let [p, q] = code_premises(store, root);
            let s = state(store, root, NewState::Instance);
            check(store, s, &[p]);
            if failing {
                decide(store, q, Fails);
                merge(store, root, p, q).unwrap();
            } else {
                contradict(store, root, q).unwrap();
                merge(store, root, q, p).unwrap();
            }
        }
        rebuilt(store);
    }

    /// A premise resting on a contradicted one until unlinked, then failed by its settle, which
    /// also rescopes it; a refuted flaw edited.
    fn rescoped(store: &Store, root: &AgentId) {
        let c = component_at(store, root, "lib.c", "lib.c", "api");
        let f = flaw_at(store, root, c, at(4));
        let [p, q] = code_premises(store, root);
        let dependency = [basis(p, q)];
        link(store, root, &dependency);
        contradict(store, root, q).unwrap();
        link(store, root, &[depends(f, p)]);
        store.relink(root, &[], &dependency).unwrap();
        rescope(store, p);
        judge(store, f, FlawStatus::Refuted);
        edit(store, root, f, json!({"body": "rewritten"})).unwrap();
        rebuilt(store);
    }

    /// The session opened again, its sweeps able to examine what they could not, or the reverse;
    /// an interface only a step of one path lies on served, with a premise there proposed twice,
    /// then a path swept and another placed nowhere.
    fn reopened(store: &Store, root: &AgentId) {
        let c = component_at(store, root, "daemon", "bin/daemon", "front");
        component_at(store, root, "backend", "backend.c", "back");
        let p = premise(store, root, Code);
        edit(store, root, p, json!({"location": operation("back")})).unwrap();
        for _ in 0..2 {
            premise_status(store, root, p, Fails);
            decide(store, p, Holds);
        }
        premise_status(store, root, p, Fails);
        let entries = [daemon(0), operation("front")];
        let paths =
            [daemon(0), operation("back")].map(|at| route(store, root, "entry", &[c], Some(at)));
        let unread = route(store, root, "entry", &[c], Some(operation("front")));
        for (path, at) in paths.into_iter().zip(entries) {
            let s = input_state(store, root, "input", at.clone(), Trust::Local);
            link(store, root, &[reads(path, s, at), relies(path, p)]);
        }
        let live = crate::capabilities::SecurityCapability::Live.capability();
        for blocked in [vec![Capability::Exec], vec![live], vec![]] {
            let setup = workable_blocking(blocked.into_iter().collect());
            store.open_run(None, &setup).unwrap();
            rebuilt(store);
        }
        serve(store, root, &["back"]).unwrap();
        rebuilt(store);
        sweep(store, paths[0]);
        rebuilt(store);
        restep(store, root, unread, &[(c, "calls")]);
        rebuilt(store);
    }

    /// Revisit an inventoried component by moving and merging unread inputs, then serving its
    /// interface.
    fn looks(store: &Store, root: &AgentId) {
        let id = component_at(store, root, "e.c", "e.c", "api");
        let (worker, _, _) = begun(store, &Begin::Inventory(Listed::of([id])));
        let status = ComponentMark::Inventoried;
        mark(store, &worker, StatusChange::Component { id, status });
        rebuilt(store);
        let input =
            |file, line| input_state(store, root, "input", location(file, line), Trust::Local);
        let id = input("e.c", 1);
        rebuilt(store);
        edit(store, root, id, json!({"location": location("away.c", 1)})).unwrap();
        rebuilt(store);
        let other = input("e.c", 2);
        rebuilt(store);
        merge(store, root, other, input("away.c", 2)).unwrap();
        rebuilt(store);
        serve(store, root, &["api"]).unwrap();
        rebuilt(store);
    }

    /// Put components outside the scope under paths entering them, then bring those paths
    /// into it by transferring their entry file, replacing steps, merging paths or merging
    /// components. Edits move candidates and a flaw across the same boundary, and a candidate
    /// starting within it performs a path entering outside it.
    fn scoped(store: &Store, root: &AgentId) {
        let component = |file| component_at(store, root, file, file, "api");
        let [m, u, w, d, e, h, i] =
            ["m.c", "u.c", "w.c", "d.c", "e.c", "h.c", "i.c"].map(component);
        let entry = location("u.c", 1);
        let [path, _] = [&[u][..], &[u, d]]
            .map(|steps| route(store, root, "entry", steps, Some(entry.clone())));
        let [outside, merged] =
            [[u, h], [w, i]].map(|steps| route(store, root, "outside", &steps, None));
        let input = input_state(store, root, "input", entry, Trust::Local);
        let [s, t, v] = instances(store, root);
        let read = |path, state, line| reads(path, state, location("u.c", line));
        let reading = [
            read(path, input, 1),
            read(path, s, 2),
            read(path, t, 3),
            read(outside, v, 4),
        ];
        link(store, root, &reading);
        let [checked, performed, premises @ ..] = code_premises::<9>(store, root);
        link(store, root, &[relies(outside, performed)]);
        check(store, s, &[checked]);
        premise_status(store, root, checked, Fails);
        let sites = [e, d, h, e, e, e, i];
        let flaws = std::array::from_fn(|n| {
            flaw_at(store, root, sites[n], location("scoped.c", n as u32 + 1))
        });
        let [f, _, k, l, o, x, _] = flaws;
        let links = flaws
            .into_iter()
            .zip(premises)
            .map(|(flaw, premise)| depends(flaw, premise));
        link(store, root, &Vec::from_iter(links));
        let [a, b, unreviewed, held] =
            [f, l, o, x].map(|flaw| candidate(store, root, path, &[flaw]));
        for id in [a, b] {
            review_at(store, id, HIGH, Verdict::Unproven);
        }
        rebuilt(store);
        for id in [u, w] {
            edit(store, root, id, json!({"in_scope": false})).unwrap();
        }
        rebuilt(store);
        edit(store, root, m, json!({"files": ["m.c", "u.c"]})).unwrap();
        rebuilt(store);
        let review = |id, path: PathId| {
            let (actor, _, _) = begun(store, &Begin::Review(Listed::of([id])));
            edit(store, &actor, id, json!({"paths": [path]})).unwrap();
        };
        review(b, outside);
        review(unreviewed, outside);
        edit(store, root, held, json!({"paths": [path, outside]})).unwrap();
        rebuilt(store);
        review(unreviewed, path);
        rebuilt(store);
        edit(store, root, held, json!({"paths": [path]})).unwrap();
        rebuilt(store);
        restep(store, root, outside, &[(m, "calls")]);
        rebuilt(store);
        // No path now reaches h. Merging it into i puts its flaw outside the scope again.
        merge(store, root, h, i).unwrap();
        rebuilt(store);
        edit(store, root, k, json!({"component": e})).unwrap();
        merge(store, root, merged, path).unwrap();
        rebuilt(store);
        let entering = route(store, root, "daemon", &[w], None);
        let at = daemon(0x400);
        let input = input_state(store, root, "input", at.clone(), Trust::Local);
        link(store, root, &[reads(entering, input, at)]);
        merge(store, root, component("n.c"), w).unwrap();
        rebuilt(store);
        sweep(store, path);
        rebuilt(store);
    }

    /// A flaw judged refuted, live no more, and a candidate disproved on a failing code
    /// premise of its chain: the flaws only they hold owe their chains again, and what those
    /// flaws depend on is relied on no more.
    fn relived(store: &Store, root: &AgentId) {
        let ([path], [f, h]) = site(store, root, "relived.c", [2, 3]);
        let [p, q, r] = code_premises(store, root);
        link(store, root, &[depends(f, p), depends(f, q), depends(h, r)]);
        judge(store, h, FlawStatus::Refuted);
        decide(store, p, Fails);
        let k = candidate(store, root, path, &[f]);
        review_at(store, k, HIGH, Verdict::Disproved);
        rebuilt(store);
    }

    /// A candidate disproved on a failing code premise of its path, and excluded by its flaw's
    /// deployment premise, its flaw confirmed again since; then merged, so another flaw only it
    /// held is live again.
    fn dismissed(store: &Store, root: &AgentId) {
        let ([path], [f, x]) = site(store, root, "dismissed.c", [2, 3]);
        let [p, d, z] = [Code, Deployment, Code].map(|scope| premise(store, root, scope));
        let links = [relies(path, p), depends(f, d), depends(x, z)];
        link(store, root, &links);
        let k = candidate(store, root, path, &[f, x]);
        decide(store, p, Fails);
        premise_status(store, root, d, Fails);
        judge(store, f, FlawStatus::Confirmed);
        review_at(store, k, HIGH, Verdict::Disproved);
        judge(store, f, FlawStatus::Confirmed);
        rebuilt(store);
        merge(store, root, k, candidate(store, root, path, &[f])).unwrap();
        rebuilt(store);
    }

    /// A candidate a failing deployment premise of its path excludes, reviewed or not: live again
    /// once the user decides otherwise, and the premise its flaw depends on is owed a settle once
    /// more.
    fn revived(store: &Store, root: &AgentId) {
        let ([path], [f]) = site(store, root, "revived.c", [2]);
        let [d, z] = [Deployment, Code].map(|scope| premise(store, root, scope));
        link(store, root, &[relies(path, d), depends(f, z)]);
        let k = candidate(store, root, path, &[f]);
        premise_status(store, root, d, Fails);
        rebuilt(store);
        review_at(store, k, HIGH, Verdict::Validated);
        rebuilt(store);
        premise_status(store, root, d, Holds);
        rebuilt(store);
    }

    /// A chain adds its flaw to a reviewed candidate and links and unlinks a state read
    /// elsewhere. Other flaws owe their chains until work begins or a state is retracted.
    fn chained(store: &Store, root: &AgentId) {
        let ([path, other], [f, h, x, y]) = site(store, root, "chained.c", [1, 2, 3, 4]);
        let [s, t, u] = instances(store, root);
        let k = candidate(store, root, path, &[h, x, y]);
        // With no assessment both verdicts leave it identified, but only one stands.
        let (reviewer, _, _) = begun(store, &Begin::Review(Listed::of([k])));
        for verdict in [Verdict::Unproven, Verdict::Validated] {
            store
                .verdict(&reviewer, k, verdict, &text("review"))
                .unwrap();
        }
        rebuilt(store);
        store
            .assess(&reviewer, k, HIGH.parse().unwrap(), &text("scored"))
            .unwrap();
        link(store, root, &[reads(other, s, location("chained.c", 9))]);
        let (chainer, _, _) = begun(store, &Begin::Chain(Listed::of([f])));
        edit(store, &chainer, k, json!({"flaws": [h, x, y, f]})).unwrap();
        rebuilt(store);
        let edge = [wrong(f, s)];
        link(store, &chainer, &edge);
        rebuilt(store);
        store.relink(&chainer, &[], &edge).unwrap();
        link(store, root, &[wrong(x, t), wrong(y, u)]);
        rebuilt(store);
        begun(store, &Begin::Chain(Listed::of([x])));
        retract(store, root, u);
        rebuilt(store);
    }

    /// A contradiction below an already decided premise reopens it. Another settle then
    /// links its own premise to the contradicted one.
    fn undermined(store: &Store, root: &AgentId) {
        let ([], [f]) = site(store, root, "undermined.c", [2]);
        let [p, q, r] = code_premises(store, root);
        link(store, root, &[basis(p, q), depends(f, p)]);
        decide(store, p, Holds);
        contradict(store, root, q).unwrap();
        rebuilt(store);
        let (agent, _, _) = begun(store, &Begin::Settle(Listed::of([r])));
        link(store, &agent, &[basis(r, q)]);
        rebuilt(store);
    }

    /// One check retracts its state. Contradict a premise before one of the other checks
    /// and after the other.
    fn checks(store: &Store, root: &AgentId) {
        let ([path], []) = site(store, root, "checks.c", []);
        let [s, t, u] = instances(store, root);
        let read = |state, line| reads(path, state, location("checks.c", line));
        link(store, root, &[read(s, 1), read(t, 2), read(u, 3)]);
        let [p, q] = code_premises(store, root);
        contradict(store, root, p).unwrap();
        let (agent, _, _) = begun(store, &Begin::Check(Listed::of([s])));
        retract(store, &agent, s);
        check(store, t, &[p]);
        check(store, u, &[q]);
        rebuilt(store);
        contradict(store, root, q).unwrap();
        rebuilt(store);
    }

    /// Root flaws with a validated member: one its own report reroots away while a member
    /// edited since its report began stays, and back once edited itself; one reported on.
    fn reported(store: &Store, root: &AgentId) {
        let ([path], [f, h, x]) = site(store, root, "reported.c", [2, 3, 4]);
        let [k, l, newer] = [f, h, h].map(|flaw| candidate(store, root, path, &[flaw]));
        for id in [k, l, newer] {
            review_at(store, id, HIGH, Verdict::Validated);
        }
        let (reporter, _, _) = begun(store, &Begin::Report(Listed::of([h])));
        reword(store, root, newer, "rewritten");
        // The demonstration notes the stale validation for display, until it moves away.
        test(store, root, l, TestResult::Confirmed);
        rebuilt(store);
        edit(store, &reporter, l, json!({"flaws": [x, h]})).unwrap();
        rebuilt(store);
        reword(store, root, l, "rewritten");
        edit(store, &reporter, l, json!({"flaws": [h, x]})).unwrap();
        rebuilt(store);
        write_up(store, root, f, "report");
        rebuilt(store);
    }

    /// A new read changes the review basis of two validated candidates, one offered to a
    /// report, through the state their flaws affect. A review then adds another flaw and
    /// links and unlinks a read at the first flaw.
    fn reread(store: &Store, root: &AgentId) {
        let ([path, other], [f, h, y]) = site(store, root, "reread.c", [2, 4, 5]);
        let at = |line| location("reread.c", line);
        let [s, t, u] = instances(store, root);
        link(store, root, &[wrong(f, s), wrong(h, t), wrong(y, s)]);
        let [k, unoffered] = [f, y].map(|flaw| candidate(store, root, path, &[flaw]));
        for id in [k, unoffered] {
            review_at(store, id, HIGH, Verdict::Validated);
        }
        begun(store, &Begin::Report(Listed::of([f])));
        link(store, root, &[reads(other, s, at(3))]);
        rebuilt(store);
        link(store, root, &[reads(other, t, at(3))]);
        let (reviewer, _, _) = begun(store, &Begin::Review(Listed::of([k])));
        edit(store, &reviewer, k, json!({"flaws": [f, h]})).unwrap();
        rebuilt(store);
        link(store, root, &[reads(other, u, at(3))]);
        let read = [reads(path, u, at(2))];
        link(store, &reviewer, &read);
        rebuilt(store);
        store.relink(&reviewer, &[], &read).unwrap();
        rebuilt(store);
    }

    /// A candidate merged into another, whose row no write names: it follows its chain's
    /// premises and flaws as they are decided, judged, linked, unlinked, edited and merged
    /// into, and its review's basis follows the states they touch.
    fn merged_candidate(store: &Store, root: &AgentId) {
        let c = component_at(store, root, "merged.c", "merged.c", "api");
        let [path, other, elsewhere] =
            std::array::from_fn(|_| route(store, root, "entry", &[c], None));
        let at = |line| location("merged.c", line);
        let [f, h, j] = [1, 2, 3].map(|line| flaw_at(store, root, c, at(line)));
        let [p, q, r] = [Code, Code, Deployment].map(|scope| premise(store, root, scope));
        link(store, root, &[depends(f, p)]);
        let [a, b] = [f, h].map(|flaw| candidate(store, root, path, &[flaw]));
        merge(store, root, a, b).unwrap();
        decide(store, p, Fails);
        rebuilt(store);
        judge(store, f, FlawStatus::Refuted);
        rebuilt(store);
        let [s, v, w, x] = instances(store, root);
        link(store, root, &[reads(elsewhere, s, at(9))]);
        for edge in [depends(f, q), relies(path, r), wrong(f, s)] {
            let edges = [edge];
            link(store, root, &edges);
            rebuilt(store);
            store.relink(root, &[], &edges).unwrap();
            rebuilt(store);
        }
        link(store, root, &[reads(path, v, at(7))]);
        edit(store, root, f, json!({"location": at(7)})).unwrap();
        rebuilt(store);
        decide(store, r, Fails);
        link(store, root, &[depends(j, q), relies(other, r)]);
        merge(store, root, j, f).unwrap();
        rebuilt(store);
        let misplaced = flaw_at(store, root, c, at(4));
        let links = [wrong(misplaced, x), reads(elsewhere, x, at(9))];
        link(store, root, &links);
        merge(store, root, misplaced, f).unwrap();
        rebuilt(store);
        link(store, root, &[reads(other, w, at(7))]);
        merge(store, root, other, path).unwrap();
        rebuilt(store);
    }

    /// Sample the live nodes once. Later writes can name a node a previous write merged,
    /// and may be refused. Every third write comes from a worker rather than the root.
    fn walk(store: &Store, root: &AgentId) {
        use NodeKind::{Candidate, Flaw, Path, Premise, State};

        let live = "SELECT kind,id FROM node WHERE merged_into IS NULL AND kind!='finding'";
        let mut nodes = BTreeMap::<NodeKind, Vec<i64>>::new();
        let read = |row: &Columns| Ok((enum_column(row, 0)?, row.get(1)?));
        for (kind, id) in store.read(|db| rows(db, live, Vec::new(), read)).unwrap() {
            nodes.entry(kind).or_default().push(id);
        }
        let mut rng = 0x5EED_u64;
        let mut pick = |kind| {
            let of = &nodes[&kind];
            rng = rng
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            of[(rng >> 33) as usize % of.len()]
        };
        let note = text("noted");
        let verdicts = [Verdict::Validated, Verdict::Disproved, Verdict::Unproven];
        let statuses = [
            (Phase::Inventory, "retracted"),
            (Phase::Sweep, "swept"),
            (Phase::Sweep, "retracted"),
            (Phase::Check, "retracted"),
            (Phase::Settle, "holds"),
            (Phase::Settle, "fails"),
            (Phase::Chain, "confirmed"),
            (Phase::Chain, "refuted"),
        ];
        for step in 0..12 {
            let (phase, status) = statuses[step % statuses.len()];
            let kind = phase.subject();
            let node = NodeId(pick(kind));
            let into = NodeId(pick(kind));
            let path = PathId(pick(Path));
            let state = StateId(pick(State));
            let premise = PremiseId(pick(Premise));
            let flaw = FlawId(pick(Flaw));
            let id = CandidateId(pick(Candidate));
            let edge = |index| match index % 4 {
                0 => reads(path, state, location("walk.c", 1)),
                1 => relies(path, premise),
                2 => depends(flaw, premise),
                _ => wrong(flaw, state),
            };
            let worker = (step % 3 == 0).then(|| {
                let work = json!({"phase": phase, "subjects": [node]});
                begun(store, &from_value(work).unwrap()).0
            });
            let actor = worker.as_ref().unwrap_or(root);
            let result = match step % 7 {
                0 => {
                    let change = json!({"kind": kind, "id": node, "status": status});
                    let marked = store.set_status(actor, from_value(change).unwrap(), &note);
                    marked.map(drop)
                }
                1 => store.relink(actor, &[edge(step)], &[]),
                2 => store.relink(actor, &[], &[edge(step + 1)]),
                3 => merge(store, actor, node, into),
                4 => contradict(store, actor, node),
                5 => store.verdict(actor, id, verdicts[step % verdicts.len()], &note),
                _ => edit(store, actor, id, json!({"flaws": [flaw]})),
            };
            if let Err(error @ (Error::Db(_) | Error::Unconfirmed(_))) = result {
                panic!("step {step} failed: {error}");
            }
            if step % 6 == 5 {
                rebuilt(store);
            }
        }
        // The last batch ended with a rebuild. Rebuilding again must also be a no-op.
        rebuilt(store);
    }

    /// A failed test settles an unproven candidate. Replacing it with a confirmation on a
    /// contradicted chain reopens testing even though the candidate's standing stays put.
    #[test]
    fn a_contradicted_confirmation_reopens_testing() {
        use queues::tests::{exhaust, queued};

        let (_session, store, root) = fixture();
        let ([path], [flaw]) = site(&store, &root, "test.c", [2]);
        let [p, q] = code_premises(&store, &root);
        link(&store, &root, &[depends(flaw, p), depends(flaw, q)]);
        let id = candidate(&store, &root, path, &[flaw]);
        decide(&store, p, Fails);
        exhaust(&store, &Begin::Settle(Listed::of([q])));
        review_at(&store, id, HIGH, Verdict::Unproven);
        test(&store, &root, id, TestResult::Failed);
        assert!(queued(&store, Phase::Test).is_empty());
        begun(&store, &Begin::Report(Listed::of([flaw])));
        rebuilt(&store);
        test(&store, &root, id, TestResult::Confirmed);
        assert_eq!(queued(&store, Phase::Test), [NodeId::from(id)]);
        rebuilt(&store);
    }

    #[test]
    fn scope_and_premise_updates_match_a_rebuild() {
        let (_session, store, root) = fixture();
        scoped(&store, &root);
        looks(&store, &root);
        reopened(&store, &root);
        released(&store, &root);
        retracted_performed(&store, &root);
        merged_premises(&store, &root);
        rescoped(&store, &root);
        merged_checked(&store, &root);
    }

    #[test]
    fn rebuilding_after_random_writes_changes_nothing() {
        let (_session, store, root) = fixture();
        merged_candidate(&store, &root);
        chained(&store, &root);
        reread(&store, &root);
        dismissed(&store, &root);
        revived(&store, &root);
        reported(&store, &root);
        checks(&store, &root);
        relived(&store, &root);
        undermined(&store, &root);
        walk(&store, &root);
    }

    /// Records in the tables of format 3, some of a probe's work and of a review that found an
    /// exclusion, upgraded to those that keep what they hold now.
    #[test]
    fn an_upgrade_keeps_what_the_records_hold() {
        let (_session, store, root) = fixture();
        let ([path], [f]) = site(&store, &root, "probed.c", [1]);
        let k = candidate(&store, &root, path, &[f]);
        route(
            &store,
            &root,
            "unswept",
            &[component(&store, &root, "read.c")],
            Some(location("read.c", 1)),
        );
        let (sweeper, _, task) = begun(&store, &Begin::Sweep(Listed::of([path])));
        let swept = json!({"kind": "path", "id": path, "status": "swept"});
        store
            .set_status(&sweeper, from_value(swept).unwrap(), &text("walked it"))
            .unwrap();
        review_at(&store, k, HIGH, Verdict::Unproven);
        review_at(&store, k, HIGH, Verdict::Validated);
        write_up(&store, &root, f, "report");
        let old = "PRAGMA defer_foreign_keys = 1;
            DELETE FROM run_location WHERE kind='code';
            ALTER TABLE run_location RENAME TO run_probe;
            DROP INDEX event_examined;
            ALTER TABLE component ADD COLUMN input INTEGER NOT NULL DEFAULT 1 CHECK(input IN (0,1));
            ALTER TABLE finding DROP COLUMN affected;
            ALTER TABLE finding DROP COLUMN cause;
            ALTER TABLE finding DROP COLUMN reproduction;
            ALTER TABLE finding DROP COLUMN fix;
            ALTER TABLE finding DROP COLUMN not_shown;
            INSERT INTO task_phase(name,subject) VALUES ('probe','path');
            INSERT INTO run_phase(phase) VALUES ('probe');
            INSERT INTO verdict_kind(name) VALUES ('excluded');
            DELETE FROM event_kind WHERE name IN ('examined','answered');
            UPDATE task SET phase='probe' WHERE phase='sweep';
            UPDATE task_node SET phase='probe' WHERE phase='sweep';
            UPDATE candidate_verdict SET verdict='excluded' WHERE verdict='unproven';
            UPDATE bearing_rule SET phase='probe' WHERE phase='sweep';
            DELETE FROM work_owed;";
        let (before, after) = store
            .write(|db| {
                let before = kept(db)?;
                db.batch(old)?;
                merge_probes(db)?;
                Ok((before, kept(db)?))
            })
            .unwrap();
        assert_eq!(before, after);
        assert_eq!(store.task(task, 1).unwrap().task.phase, Phase::Sweep);
    }
}
