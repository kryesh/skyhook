//! Work each phase owes, derived from the graph: components owing an inventory look, paths a
//! sweep, states a check across calls, premises a settling look, flaws a chain, candidates a
//! review or a test, and root flaws a report.
//! A subject is offered while it owes the phase, no task of it is live, and fewer than two of
//! its tasks began at its current basis, the latest event of the phase's `bearing` on it; once
//! two did and none is live it is exhausted until the basis moves, as is work the scheduler
//! spent at that basis this run. A queue lists what is offered and ready now. For synthesis it
//! counts all offered work, ready or not, and lists the exhausted subjects and their tasks.

use std::{collections::BTreeMap, ops::ControlFlow};

use libsql::Row;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use skyhook::db::{Db, enum_column, params};
use skyhook_base::job::JobId;
use skyhook_display::config::mode::ModeName;

use crate::store::*;

use crate::store::ledger::{
    bearing::{basis, bearing},
    facts::{action_premises, chain_premises},
};

/// A task of `$phase` on node `$id`, or on a node merged into it since the task began, is live:
/// `$id` is in the list of the phase's live subjects, which a statement reads once.
macro_rules! task_live {
    ($phase:tt, $id:expr) => {
        concat!(
            "(",
            $id,
            " IN (SELECT lt.node FROM live lt WHERE lt.phase='",
            $phase,
            "'))"
        )
    };
}

/// `$phase`'s work on node `$id` is not exhausted at its current basis: fewer than two of its
/// tasks began there, and the scheduler has not [`Spent`] it there this run. The phase's spent
/// work is read once, as a list each subject's basis is looked up in. Both keys are non-null;
/// `IS NOT TRUE` spares SQLite a scan for partial NULL matches on each miss of a tuple `NOT IN`.
macro_rules! retryable {
    ($phase:tt, $id:expr) => {
        retryable!($phase, $id, basis!($phase, $id))
    };
    ($phase:tt, $id:expr, $basis:expr) => {
        concat!(
            "((",
            $id,
            ",",
            $basis,
            ") IN (SELECT sw.node,sw.basis FROM spent sw WHERE sw.phase='",
            $phase,
            "') IS NOT TRUE AND (SELECT count(*) FROM task_node rt WHERE rt.phase='",
            $phase,
            "' AND rt.node=",
            $id,
            " AND rt.basis=",
            $basis,
            ")<2)"
        )
    };
}

/// `$phase`'s work on node `$id` is not exhausted: a task of it is live, or it may be tried
/// again.
macro_rules! unexhausted {
    ($phase:tt, $id:expr) => {
        concat!(
            "(",
            task_live!($phase, $id),
            " OR ",
            retryable!($phase, $id),
            ")"
        )
    };
}

/// A kept subject holds other work back while it is owed and not exhausted.
macro_rules! pending {
    ($phase:tt, $id:expr) => {
        concat!(
            "(",
            workable!($phase),
            " AND ",
            owing!($phase, $id),
            phase_sql!(@selected $phase, $id),
            " AND ",
            unexhausted!($phase, $id),
            ")"
        )
    };
}

/// A live subject kept for `$phase`: owed as the research records leave it, or for tests,
/// a candidate one may be owed for. Each reader applies the session's modes, the journal's
/// live tasks and a caller's spent work.
macro_rules! owing {
    ($phase:tt, $id:expr) => {
        concat!(
            "EXISTS (SELECT 1 FROM work_owed wo WHERE wo.phase='",
            $phase,
            "' AND wo.node=",
            $id,
            ")"
        )
    };
}
pub(in crate::store) use owing;

/// The live nodes of `$kind` among those bound as `?1` that `$owed` holds for: a phase's owed
/// predicate as the records derive it.
macro_rules! raw {
    ($kind:literal, $owed:expr) => {
        concat!(
            "SELECT n.id FROM json_each(?1) j CROSS JOIN node n ON n.id=j.value WHERE n.kind='",
            $kind,
            "' AND n.merged_into IS NULL AND ",
            $owed
        )
    };
}

pub(in crate::store) use raw;

/// The session's modes can work `$phase`: work they cannot do is not owed. What they can do is
/// what the run recorded as the session last opened, so a session opened read-only owes what
/// the run does.
macro_rules! workable {
    ($phase:tt) => {
        concat!(
            "EXISTS (SELECT 1 FROM run_phase WHERE phase='",
            $phase,
            "')"
        )
    };
}

/// A phase derives its kept subjects with `$owed`, and reads them with the journal and
/// scheduler's inputs: every subject without a live task, flagged when exhausted; or just
/// those offered and `$ready`, in key order or ranked highest first, then by key.
/// For bundled phases `$naming` selects at least the subjects about a node bound in `?1`,
/// `$bundle` the bundle of the head bound in `?1`. An `inventoried` phase's paths are ready
/// once no component they step through owes a pending look.
macro_rules! phase_sql {
    (inventoried; $phase:tt, $kind:literal, $owed:expr, $naming:expr, $bundle:expr) => {
        Sql {
            held: true,
            ..phase_sql!($phase, $kind, $owed, inventoried!("n.id"), $naming, $bundle)
        }
    };
    (ranked $rank:expr; $phase:tt, $kind:literal, $owed:expr, $ready:expr,
        $naming:expr, $bundle:expr) => {
        Sql {
            // The result and both retry checks use the same basis.
            page: concat!(
                relations!(), ",subjects AS MATERIALIZED (SELECT w.node AS id,",
                basis!($phase, "w.node"), " AS basis FROM work_owed w WHERE ", phase_sql!(@owed $phase),
                "),ranked AS MATERIALIZED (SELECT n.id,n.basis,", $rank, " AS rank FROM subjects n \
                 WHERE ", retryable!($phase, "n.id", "n.basis"), " AND ", $ready,
                ") SELECT r.id,n.title,r.basis FROM ranked r CROSS JOIN node n ON n.id=r.id \
                 ORDER BY r.rank DESC,r.id"),
            ..phase_sql!($phase, $kind, $owed, $ready, $naming, $bundle)
        }
    };
    ($phase:tt, $kind:literal, $owed:expr, $ready:expr, $naming:expr, $bundle:expr) => {
        Sql {
            predicate: raw!($kind, $owed),
            page: phase_sql!(@entries $phase, $ready, relations!($phase, offered), "true"),
            // Count every subject but only derive the basis of work tried or spent. Keep an
            // exhausted subject even when the scheduler spent it before any task began.
            owed: concat!(relations!($phase, all),
                ",owed AS MATERIALIZED (SELECT w.node FROM work_owed w WHERE ", phase_sql!(@owed $phase),
                "),tried AS MATERIALIZED (SELECT w.node,", basis!($phase, "w.node"),
                " AS basis FROM owed w WHERE w.node IN (SELECT node FROM spent WHERE phase='", $phase,
                "') OR EXISTS (SELECT 1 FROM task_node rt WHERE rt.phase='", $phase,
                "' AND rt.node=w.node)) SELECT c.total,x.node,n.title,t.id,t.job FROM \
                 (SELECT count(*) AS total FROM owed) c LEFT JOIN tried x ON NOT ",
                retryable!($phase, "x.node", "x.basis"),
                " LEFT JOIN node n ON n.id=x.node LEFT JOIN task_node tn ON tn.phase='", $phase,
                "' AND tn.node=x.node AND tn.basis=x.basis LEFT JOIN task t ON t.id=tn.task \
                 ORDER BY x.node,tn.task"),
            // The summary has no scheduler-spent work. Only a basis tried twice can exhaust a
            // subject; compare those with the current basis.
            summary: concat!(relations!($phase, all),
                " SELECT w.node,EXISTS (SELECT 1 FROM task_node rt WHERE rt.phase='", $phase,
                "' AND rt.node=w.node GROUP BY rt.basis HAVING count(*)>=2 AND rt.basis=",
                basis!($phase, "w.node"), ") FROM work_owed w WHERE ", phase_sql!(@owed $phase),
                " ORDER BY w.node"),
            naming: phase_sql!(@entries $phase, $ready, relations!(),
                concat!("w.node IN (", $naming, ")")),
            bundle: phase_sql!(@entries $phase, $ready, relations!(),
                concat!("w.node!=?1 AND w.node IN (", $bundle, ")")),
            held: false,
        }
    };
    (@owed $phase:tt) => {
        concat!("w.phase='", $phase, "' AND ", workable!($phase), " AND NOT ",
            task_live!($phase, "w.node"), phase_sql!(@selected $phase, "w.node"))
    };
    // Of the candidates a test may be owed for, take those it goes to.
    (@selected "test", $id:expr) => { concat!(" AND ", test_owed!($id)) };
    (@selected $phase:tt, $id:expr) => { "" };
    (@entries $phase:tt, $ready:expr, $relations:expr, $filter:expr) => {
        concat!($relations, "SELECT n.id,n.title,", basis!($phase, "n.id"),
            " FROM work_owed w CROSS JOIN node n ON n.id=w.node WHERE ", phase_sql!(@owed $phase),
            " AND ", $filter, " AND ", retryable!($phase, "n.id"), " AND ", $ready, " ORDER BY w.node")
    };
}

/// The relations a phase statement reads once, each when it first reads it: the [`Spent`] work
/// bound as `?2`, which [`retryable`] lists by phase, the components whose pending looks hold
/// back the work on the paths stepping through them and the looks owed only for leftovers, bound
/// as `?3` by [`Ready`], the subjects of live tasks, which [`task_live`] lists by phase. Only
/// tests and reports read group facts.
macro_rules! relations {
    () => {
        concat!(
            "WITH spent(phase,node,basis) AS MATERIALIZED (SELECT value->>0,value->>1,value->>2 \
             FROM json_each(?2)),held(node) AS MATERIALIZED (SELECT value FROM \
             json_each(?3)),live AS MATERIALIZED (",
            $crate::store::work::tasks::live!(),
            ") "
        )
    };
    // A test's statements read the groups of the candidates one may be owed for.
    ("test", $listing:ident) => {
        relations!("test", "SELECT node FROM work_owed WHERE phase='test'")
    };
    ("test", $candidates:expr) => {
        concat!(
            relations!(),
            ",",
            tested!(concat!(
                "SELECT DISTINCT root FROM candidate_root WHERE candidate IN (",
                $candidates,
                ")"
            )),
            " "
        )
    };
    ("report", offered) => {
        concat!(
            relations!(),
            ",",
            tested!("SELECT node AS root FROM work_owed WHERE phase='report'"),
            " "
        )
    };
    ($phase:tt, $listing:ident) => {
        relations!()
    };
}

/// A phase's statements.
struct Sql {
    page: &'static str,
    owed: &'static str,
    summary: &'static str,
    predicate: &'static str,
    naming: &'static str,
    bundle: &'static str,
    /// Its readiness reads the components owing a pending look, which [`Ready`] binds.
    held: bool,
}

mod candidates;
mod inventory;
mod questions;
mod reports;
mod sweeps;

pub(crate) use self::candidates::Behind;
pub(crate) use self::inventory::{SubjectLeftover, SubjectOwned};
use self::{candidates::*, inventory::*, questions::*, reports::*, sweeps::*};
pub(in crate::store) use self::{
    candidates::{behind, unproven},
    inventory::{leftover, owned, unlooked},
    reports::{current_finding, reported},
    sweeps::{check_stale, examinable, mode, unexaminable, unswept},
};

/// Derive again whether `phase` owes each of `nodes`, and keep it.
pub(in crate::store) fn keep(db: &Db, phase: Phase, nodes: &[NodeId]) -> Result<()> {
    const KEPT: [&str; 2] = [
        "DELETE FROM work_owed WHERE phase=?1 AND node IN (SELECT value FROM json_each(?2)) AND \
         node NOT IN (SELECT value FROM json_each(?3))",
        "INSERT INTO work_owed(phase,node,kind) SELECT ?1,n.id,n.kind FROM json_each(?2) j CROSS \
         JOIN node n ON n.id=j.value WHERE true ON CONFLICT DO NOTHING",
    ];
    crate::store::ledger::fold::keep_set(db, sql(phase).predicate, KEPT, phase.as_str(), nodes)
}

const fn sql(phase: Phase) -> Sql {
    match phase {
        Phase::Inventory => INVENTORY,
        Phase::Sweep => SWEEP,
        Phase::Check => CHECK,
        Phase::Settle => SETTLE,
        Phase::Chain => CHAIN,
        Phase::Review => REVIEW,
        Phase::Test => TEST,
        Phase::Report => REPORT,
    }
}

/// An entry of a phase's queue: its subject, what its work rests on and the nodes it is about.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, JsonSchema)]
pub(crate) struct QueueEntry {
    pub(crate) node: NodeId,
    pub(crate) title: String,
    pub(crate) basis: EventId,
    /// What the work is about: a premise and the flaws depending on it, a flaw, or a
    /// candidate, its chain's flaws and the premises of its chain still open to decision.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    #[schemars(transform = skyhook_tools::schema::Absence::List)]
    pub(crate) about: Vec<NodeId>,
}

/// Work the scheduler launched twice at one basis this run, though perhaps no task of it began:
/// exhausted while its phase owes it at that basis, as two tasks begun there would leave it
#[derive(Clone, Copy, Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct SpentWork {
    pub(crate) phase: Phase,
    pub(crate) node: NodeId,
    pub(crate) basis: EventId,
}

/// The scheduler's spent work bound as `[phase, node, basis]` rows at `?2`. The first
/// parameter is the statement's own subjects, if any. Statements that never
/// read scheduler input leave these parameters unbound (NULL).
#[derive(Default)]
pub(in crate::store) struct Spent(Option<String>);

impl Spent {
    pub(in crate::store) fn of(spent: &[SpentWork]) -> Result<Self> {
        if spent.is_empty() {
            return Ok(Self::default());
        }
        let rows: Vec<(Phase, i64, i64)> = (spent.iter())
            .map(|work| (work.phase, work.node.0, work.basis.0))
            .collect();
        Ok(Self(Some(json_list(&rows)?)))
    }

    fn bound(&self) -> Vec<libsql::Value> {
        params![libsql::Value::Null, self.0.as_deref()]
    }
}

/// Read the components holding back paths once, when a statement first needs them.
pub(in crate::store) struct Ready<'a> {
    spent: &'a Spent,
    held: std::cell::OnceCell<String>,
}

impl<'a> Ready<'a> {
    pub(in crate::store) fn new(spent: &'a Spent) -> Self {
        Self {
            spent,
            held: std::cell::OnceCell::new(),
        }
    }

    fn held(&self, db: &Db) -> Result<&str> {
        if let Some(held) = self.held.get() {
            return Ok(held);
        }
        let held = stored(db, HELD, self.spent.bound(), |row| Ok(row.get(0)?))?;
        Ok(self.held.get_or_init(|| held))
    }

    fn bound(&self, db: &Db, sql: &Sql, key: impl skyhook::db::Sql) -> Result<Vec<libsql::Value>> {
        let held = if sql.held { Some(self.held(db)?) } else { None };
        Ok(params![key, self.spent.0.as_deref(), held])
    }
}

fn entry_row(row: &Row) -> Result<QueueEntry> {
    Ok(QueueEntry {
        node: NodeId(row.get(0)?),
        title: row.get(1)?,
        basis: EventId(row.get(2)?),
        about: Vec::new(),
    })
}

/// Read what the entries are about in one batch.
fn with_records(db: &Db, kind: NodeKind, mut entries: Vec<QueueEntry>) -> Result<Vec<QueueEntry>> {
    if !is_about(kind) {
        return Ok(entries);
    }
    let nodes: Vec<NodeId> = entries.iter().map(|entry| entry.node).collect();
    let mut about = records(db, &nodes, nodes.iter().map(|node| (*node, kind)))?;
    for entry in &mut entries {
        entry.about = about
            .remove(&entry.node)
            .map(|(_, about)| about)
            .unwrap_or_default();
    }
    Ok(entries)
}

/// Only prepare queues the run can work and which have at least one kept subject.
pub(in crate::store) fn possible(db: &Db) -> Result<Vec<Phase>> {
    rows(
        db,
        "SELECT r.phase FROM run_phase r WHERE EXISTS (SELECT 1 FROM work_owed w WHERE \
         w.phase=r.phase)",
        Vec::new(),
        |row| Ok(enum_column(row, 0)?),
    )
}

/// The phases the run works whose results decide the status of `node`, and which it owes,
/// tried or not. A flaw can owe a report too, which decides none.
pub(in crate::store) fn undecided(db: &Db, node: NodeId) -> Result<Vec<Phase>> {
    rows(
        db,
        "SELECT r.phase FROM run_phase r CROSS JOIN work_owed w ON w.phase=r.phase AND w.node=?1 \
         WHERE r.phase!='report'",
        params![node],
        |row| Ok(enum_column(row, 0)?),
    )
}

/// The count still offered by a phase and its exhausted subjects with their last jobs.
#[derive(Default)]
pub(in crate::store) struct Owed {
    pub(in crate::store) offered: u64,
    pub(in crate::store) exhausted: Vec<(synthesis::Exhausted, Option<JobId>)>,
}

pub(in crate::store) fn owed(db: &Db, phase: Phase, spent: &Spent) -> Result<Owed> {
    let mut work = Owed::default();
    let mut total = 0;
    db.scan(sql(phase).owed, spent.bound(), |row| -> Result<_> {
        total = row.get::<u64>(0)?;
        let Some(node) = row.get::<Option<i64>>(1)?.map(NodeId) else {
            return Ok(ControlFlow::Continue(()));
        };
        let (entry, job) = match work.exhausted.last_mut() {
            Some(pair) if pair.0.node == node => pair,
            _ => work.exhausted.push_mut((
                synthesis::Exhausted {
                    phase,
                    node,
                    title: row.get(2)?,
                    tasks: Vec::new(),
                    reply: None,
                },
                None,
            )),
        };
        if let Some(task) = row.get::<Option<i64>>(3)? {
            entry.tasks.push(TaskId(task));
            *job = Some(tasks::journal_job(row.get(4)?)?);
        }
        Ok(ControlFlow::Continue(()))
    })?;
    work.offered = total - work.exhausted.len() as u64;
    Ok(work)
}

/// The subjects `phase` owes and whether each is exhausted, without the synthesis details.
pub(in crate::store) fn summary(db: &Db, phase: Phase) -> Result<Vec<(NodeId, bool)>> {
    rows(db, sql(phase).summary, Vec::new(), |row| {
        Ok((NodeId(row.get(0)?), row.get(1)?))
    })
}

/// Whether the root's question to the user is open.
pub(in crate::store) fn asking(db: &Db) -> Result<bool> {
    stored(
        db,
        "SELECT EXISTS (SELECT 1 FROM job_status s CROSS JOIN job j ON j.id=s.job JOIN agent a ON \
         a.id=j.agent WHERE NOT s.terminal AND a.parent IS NULL AND j.tool='ask')",
        Vec::new(),
        |row| Ok(row.get(0)?),
    )
}

/// Read the offered and ready entries in one scan, so even a long run of waiting entries never
/// repeats the ranking. Start with a batch of `width` and double it while work waits to avoid a
/// relationship query per waiting entry.
pub(in crate::store) fn scan(
    db: &Db,
    phase: Phase,
    mut width: usize,
    ready: &Ready,
    mut visit: impl FnMut(Vec<QueueEntry>) -> Result<ControlFlow<()>>,
) -> Result<()> {
    let sql = &sql(phase);
    let params = ready.bound(db, sql, libsql::Value::Null)?;
    let mut submit = |entries| visit(with_records(db, phase.subject(), entries)?);
    let mut batch = Vec::new();
    db.scan(sql.page, params, |row| -> Result<_> {
        batch.push(entry_row(row)?);
        if batch.len() < width {
            return Ok(ControlFlow::Continue(()));
        }
        width = (width * 2).min(1000);
        submit(std::mem::take(&mut batch))
    })?;
    if !batch.is_empty() {
        let _ = submit(batch)?;
    }
    Ok(())
}

/// The other ready entries of `head`'s bundle, in key order.
pub(in crate::store) fn partners(
    db: &Db,
    phase: Phase,
    head: NodeId,
    ready: &Ready,
) -> Result<Vec<QueueEntry>> {
    let sql = &sql(phase);
    let params = ready.bound(db, sql, head)?;
    let entries = rows(db, sql.bundle, params, entry_row)?;
    with_records(db, phase.subject(), entries)
}

/// The offered and ready entries of bundled `phase` about one of `nodes`, perhaps more, in key
/// order.
pub(in crate::store) fn naming(
    db: &Db,
    phase: Phase,
    nodes: &[NodeId],
    ready: &Ready,
) -> Result<Vec<QueueEntry>> {
    let sql = &sql(phase);
    let params = ready.bound(db, sql, json_list(nodes)?)?;
    let entries = rows(db, sql.naming, params, entry_row)?;
    with_records(db, phase.subject(), entries)
}

/// Whether work on a node of `kind` is about anything: a premise, a flaw or a candidate is about
/// itself and perhaps more; work on another node holds and is held only by that node.
pub(in crate::store) const fn is_about(kind: NodeKind) -> bool {
    matches!(
        kind,
        NodeKind::Premise | NodeKind::Flaw | NodeKind::Candidate
    )
}

/// The kind of each of `nodes` and what work on it is about: a premise and the flaws depending
/// on it, a flaw, or a candidate, its chain's flaws and the premises its chain rests on that are
/// still open to decision, code premises undecided or owing a settle. The rest it only reads: a
/// decided premise no settle owes, or a deployment premise, the user's to answer. One changing
/// under the work moves its basis, so it is owed again.
pub(in crate::store) fn about(
    db: &Db,
    nodes: &[NodeId],
) -> Result<BTreeMap<NodeId, (NodeKind, Vec<NodeId>)>> {
    if nodes.is_empty() {
        return Ok(BTreeMap::new());
    }
    let kinds: BTreeMap<NodeId, NodeKind> = rows(
        db,
        "SELECT n.id,n.kind FROM json_each(?1) j JOIN node n ON n.id=j.value",
        params![json_list(nodes)?],
        |row| Ok((NodeId(row.get(0)?), enum_column(row, 1)?)),
    )?
    .into_iter()
    .collect();
    records(db, nodes, kinds)
}

/// What work on each of `nodes` is about, each of the kind `kinds` gives, as [`about`] reads it.
fn records(
    db: &Db,
    nodes: &[NodeId],
    kinds: impl IntoIterator<Item = (NodeId, NodeKind)>,
) -> Result<BTreeMap<NodeId, (NodeKind, Vec<NodeId>)>> {
    let mut about: BTreeMap<NodeId, (NodeKind, Vec<NodeId>)> = (kinds.into_iter())
        .map(|(node, kind)| {
            (
                node,
                (kind, is_about(kind).then_some(node).into_iter().collect()),
            )
        })
        .collect();
    if !about
        .values()
        .any(|(kind, _)| matches!(kind, NodeKind::Premise | NodeKind::Candidate))
    {
        return Ok(about);
    }
    for (node, record) in rows(
        db,
        concat!(
            "SELECT fp.premise,fp.flaw FROM json_each(?1) j JOIN flaw_premise fp ON \
             fp.premise=j.value UNION ALL SELECT cf.candidate,cf.flaw FROM json_each(?1) j JOIN \
             candidate_flaw cf ON cf.candidate=j.value UNION ALL SELECT j.value,op.node FROM \
             json_each(?1) j JOIN premise_standing op ON op.node IN (",
            chain_premises!("j.value"),
            ") WHERE op.scope='code' AND (op.status='undecided' OR ",
            owing!("settle", "op.node"),
            ")"
        ),
        params![json_list(nodes)?],
        |row| Ok((NodeId(row.get(0)?), NodeId(row.get(1)?))),
    )? {
        if let Some((_, about)) = about.get_mut(&node) {
            about.push(record);
        }
    }
    Ok(about)
}

/// The phase and subject of each live task, a merged one as the node it was merged into.
pub(in crate::store) fn live_subjects(db: &Db) -> Result<Vec<(Phase, NodeId)>> {
    rows(
        db,
        concat!(
            "SELECT phase,node FROM (",
            tasks::live!(),
            ") ORDER BY task,node"
        ),
        Vec::new(),
        |row| Ok((enum_column(row, 0)?, NodeId(row.get(1)?))),
    )
}

#[cfg(test)]
pub(in crate::store) mod tests {
    use skyhook_base::bounded::Bounded;
    use skyhook_display::job::JobState;

    use super::*;
    use crate::cvss::Severity;
    use crate::store::tests::{
        HIGH, NONE, assess, begun, child_of, decide, end_job, fixture, last_event, marks, premise,
        review_at, reword, scenario, sweep, text,
    };

    /// Everything `phase` owes that can start now, in the order it is offered.
    pub(in crate::store) fn queued(store: &Store, phase: Phase) -> Vec<NodeId> {
        let spent = &Spent::default();
        store
            .read(|db| {
                let mut nodes = Vec::new();
                scan(db, phase, 100, &Ready::new(spent), |entries| {
                    nodes.extend(entries.into_iter().map(|entry| entry.node));
                    Ok(ControlFlow::Continue(()))
                })?;
                Ok(nodes)
            })
            .unwrap()
    }

    pub(in crate::store) fn status(store: &Store, id: CandidateId) -> Status {
        let NodeView::Candidate(view) = store.node(id.into()).unwrap() else {
            panic!("a candidate")
        };
        view.status
    }

    /// Two tasks of `work` whose jobs end without the work exhaust its first subject in its
    /// phase: it is listed exhausted.
    pub(in crate::store) fn exhaust(store: &Store, work: &Begin) -> [TaskId; 2] {
        let phase = work.kind();
        let [subject, ..] = queued(store, phase)[..] else {
            panic!("{phase} offers nothing to exhaust")
        };
        let tasks = [(); 2].map(|_| {
            let (_, job, task) = begun(store, work);
            end_job(store, job);
            task
        });
        let owed = store.read(|db| super::summary(db, phase)).unwrap();
        assert!(
            owed.contains(&(subject, true)),
            "{phase} lists {subject} exhausted"
        );
        tasks
    }

    /// Spent work is exhausted only in its phase and at the basis it was spent on, and holds
    /// back nothing: a spent sweep releases the review waiting on it, a spent review is offered
    /// again once its candidate changes, and once settled releases the test.
    #[test]
    fn spent_work_is_exhausted_only_at_its_basis() {
        let (_session, store, actor) = fixture();
        let scenario = scenario(&store, &actor, "decoder");
        let started = |spent: &[SpentWork]| {
            let page = store.startable(&[], spent, Bounded::new::<10>()).unwrap();
            (page.items.into_iter())
                .map(|item| SpentWork {
                    phase: item.phase,
                    node: item.entry.node,
                    basis: item.entry.basis,
                })
                .collect::<Vec<_>>()
        };
        let [sweep] = started(&[])[..] else {
            panic!("the sweep alone is offered")
        };
        assert_eq!(
            (sweep.phase, sweep.node),
            (Phase::Sweep, scenario.path.into())
        );
        let [review] = started(&[sweep])[..] else {
            panic!("the spent sweep releases the review")
        };
        assert_eq!(
            (review.phase, review.node),
            (Phase::Review, scenario.candidate.into())
        );
        assert!(started(&[sweep, review]).is_empty());
        let (_, job, task) = begun(&store, &Begin::Sweep(Listed::of([scenario.path])));
        end_job(&store, job);
        let synthesis = store.synthesis(&[sweep, review]).unwrap();
        assert_eq!(synthesis.owed[&Phase::Sweep], 0);
        assert_eq!(
            synthesis
                .exhausted
                .into_iter()
                .map(|entry| (entry.phase, entry.node, entry.tasks))
                .collect::<Vec<_>>(),
            [
                (Phase::Sweep, sweep.node, vec![task]),
                (Phase::Review, review.node, vec![])
            ]
        );
        reword(&store, &actor, scenario.candidate, "narrower than stated");
        let [moved] = started(&[sweep, review])[..] else {
            panic!("the changed candidate's review is offered")
        };
        assert_eq!((moved.phase, moved.node), (Phase::Review, review.node));
        assert!(moved.basis > review.basis);
        review_at(&store, scenario.candidate, HIGH, Verdict::Validated);
        let [test] = started(&[sweep, moved])[..] else {
            panic!("work settled at the basis it was spent on releases its next phase")
        };
        assert_eq!((test.phase, test.node), (Phase::Test, review.node));
        let exhausted = store.synthesis(&[sweep, moved]).unwrap().exhausted;
        assert_eq!(
            (exhausted.iter())
                .map(|entry| (entry.phase, entry.node))
                .collect::<Vec<_>>(),
            [(Phase::Sweep, sweep.node)]
        );
    }

    /// What a review, and a child it launches that begins the review again within it, records of
    /// the results other phases own only proposes them, but for the code premises of its
    /// candidates' chains, which it decides: a premise of its flaw it fails and one of its path
    /// it holds stand and owe no settle, while one on no chain it reviews reads undecided with
    /// the proposal; a flaw it refutes stays suspected on a live candidate, and its disproval
    /// stands on the failing premise. Its own assessment stands: scored below the threshold, the
    /// candidate keeps the verdict and owes no review, and scored above it its disproval stands.
    /// An assessment recorded outside a review is a proposal, which owes the review again.
    #[test]
    fn a_reviews_decisions_outside_their_phases_are_proposals() {
        let (_session, store, actor) = fixture();
        let decoder = scenario(&store, &actor, "decoder");
        let (candidate, flaw) = (decoder.candidate, decoder.flaw);
        sweep(&store, decoder.path);
        let [premise, on_path, loose] =
            [(); 3].map(|_| premise(&store, &actor, PremiseScope::Code));
        let links = [
            Edge::FlawPremise { flaw, premise },
            Edge::PathPremise {
                path: decoder.path,
                premise: on_path,
            },
        ];
        store.relink(&actor, &links, &[]).unwrap();
        assess(&store, candidate, HIGH);

        let (reviewer, review, _) = begun(&store, &Begin::Review(Listed::of([candidate])));
        let (child, nested) = child_of(&store, &reviewer, JobState::Running);
        store
            .begin(&child, &Begin::Review(Listed::of([candidate])))
            .unwrap();
        let decide = |agent: &AgentId, premise, status| {
            let change = StatusChange::Premise {
                id: premise,
                status,
            };
            store.set_status(agent, change, &text("read")).unwrap();
        };
        decide(&child, premise, PremiseStatus::Fails);
        decide(&reviewer, on_path, PremiseStatus::Holds);
        decide(&reviewer, loose, PremiseStatus::Holds);
        let refuted = StatusChange::Flaw {
            id: flaw,
            status: FlawStatus::Refuted,
        };
        store
            .set_status(&reviewer, refuted, &text("the premise fails"))
            .unwrap();
        store
            .verdict(&reviewer, candidate, Verdict::Disproved, &text("refuted"))
            .unwrap();
        let none = NONE.parse().unwrap();
        store
            .assess(&reviewer, candidate, none, &text("no impact"))
            .unwrap();
        for job in [nested, review] {
            end_job(&store, job);
        }

        let decided = |premise: PremiseId| {
            let NodeView::Premise(view) = store.node(premise.into()).unwrap() else {
                panic!("a premise")
            };
            (view.status, view.proposed.map(|proposed| proposed.agent))
        };
        assert_eq!(
            [premise, on_path, loose].map(decided),
            [
                (PremiseStatus::Fails, None),
                (PremiseStatus::Holds, None),
                (PremiseStatus::Undecided, Some(reviewer)),
            ]
        );
        assert!(queued(&store, Phase::Settle).is_empty());
        let NodeView::Flaw(view) = store.node(flaw.into()).unwrap() else {
            panic!("a flaw")
        };
        assert_eq!(view.status, FlawStatus::Suspected);
        assert_eq!(queued(&store, Phase::Chain), [NodeId::from(flaw)]);
        let NodeView::Candidate(view) = store.node(candidate.into()).unwrap() else {
            panic!("a candidate")
        };
        let assessment = view.assessment.unwrap();
        assert_eq!(
            (view.status, assessment.severity, assessment.current),
            (Status::BelowThreshold, Severity::None, true)
        );
        assert!(view.verdict.is_some() && view.proposed_assessment.is_none());
        assert_eq!(store.run_facts().unwrap().summary.owed(Phase::Review), 0);
        assess(&store, candidate, HIGH);
        assert!(queued(&store, Phase::Review).is_empty());
        assert_eq!(status(&store, candidate), Status::Disproved);

        let lower = "CVSS:4.0/AV:N/AC:L/AT:N/PR:L/UI:N/VC:L/VI:L/VA:N/SC:N/SI:N/SA:N";
        store
            .assess(&actor, candidate, lower.parse().unwrap(), &text("lower"))
            .unwrap();
        assert_eq!(
            marks(&store, last_event(&store)),
            [(candidate.into(), EventEffect::Disputes)]
        );
        let NodeView::Candidate(view) = store.node(candidate.into()).unwrap() else {
            panic!("a candidate")
        };
        assert_eq!(view.status, Status::Disproved);
        assert!(view.proposed_assessment.is_some());
        assert_eq!(queued(&store, Phase::Review), [NodeId::from(candidate)]);
    }

    /// What a phase's tasks on a subject record, by their agents or those beneath them, never
    /// moves its basis: two tasks that end owed exhaust it whatever they recorded, until another
    /// agent changes what it rests on.
    #[test]
    fn a_tasks_own_records_never_move_its_basis() {
        let (_session, store, actor) = fixture();
        let scenario = scenario(&store, &actor, "decoder");
        let id = scenario.candidate;
        sweep(&store, scenario.path);
        assess(&store, id, HIGH);
        let rely = |agent: &AgentId| {
            let premise = premise(&store, &actor, PremiseScope::Code);
            decide(&store, premise, PremiseStatus::Holds);
            let link = Edge::FlawPremise {
                flaw: scenario.flaw,
                premise,
            };
            store.relink(agent, &[link], &[]).unwrap();
        };
        for _ in 0..2 {
            let (reviewer, job, _) = begun(&store, &Begin::Review(Listed::of([id])));
            let (helper, _) = child_of(&store, &reviewer, JobState::Running);
            rely(&reviewer);
            rely(&helper);
            end_job(&store, job);
        }
        assert!(queued(&store, Phase::Review).is_empty());
        assert_eq!(
            store.run_facts().unwrap().summary.exhausted(Phase::Review),
            1
        );
        rely(&actor);
        assert_eq!(queued(&store, Phase::Review), [NodeId::from(id)]);
    }
}
