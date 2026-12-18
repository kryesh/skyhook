//! Work each phase owes, derived from the graph: components owing an inventory look, paths a
//! sweep or a probe, states a check across calls, premises a settling look, flaws a chain,
//! candidates a review or a test, and root flaws a report.
//! A subject is offered while it owes the phase, no task of it is live, and fewer than two of
//! its tasks began at its current basis, the latest event of the phase's `bearing` on it; once
//! two did and none is live it is exhausted until the basis moves, as is work the scheduler
//! spent at that basis this run. A queue lists what is offered and ready now; its owed listing
//! is everything offered, ready or not, with what is exhausted.

use std::collections::BTreeMap;

use libsql::Row;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use skyhook::db::{Db, enum_column, params};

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
/// work is read once, as a list each subject's basis is looked up in.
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
            ") NOT IN (SELECT sw.node,sw.basis FROM spent sw WHERE sw.phase='",
            $phase,
            "') AND (SELECT count(*) FROM task_node rt WHERE rt.phase='",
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

/// `$phase` owes work on live node `$id` (`$owed`) that is not exhausted. Only such work holds
/// other work back.
macro_rules! pending {
    ($phase:tt, $id:expr, $owed:expr) => {
        concat!(
            "(",
            workable!($phase),
            " AND EXISTS (SELECT 1 FROM node pn WHERE pn.id=",
            $id,
            " AND pn.merged_into IS NULL) AND ",
            $owed,
            " AND ",
            unexhausted!($phase, $id),
            ")"
        )
    };
}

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

/// The session's probes can read the locations of kind `$kind`.
macro_rules! probes {
    ($kind:literal) => {
        concat!("EXISTS (SELECT 1 FROM run_probe WHERE kind='", $kind, "')")
    };
}
pub(in crate::store) use probes;

/// A phase's statements over its live subjects `n`, each row the key, title and basis: the
/// page of offered entries that are `$ready`, past `?1` up to `?2` in key order, or, `ranked`,
/// every one past entry `?1` in the order of `$rank` of each, highest first, then key, each rank
/// computed once and `?1`'s read from them, or as `$after` once it is offered no more; every
/// `$owed` subject without a live task, flagged when exhausted, or just whether any exists;
/// and, for a bundled phase, the offered and ready entries `$naming` selects from the nodes
/// bound as `?1`, at least every one about one of them, and those `$bundle` selects as the
/// bundle of the entry bound as `?1`, `NULL` for a phase not bundled. Only the whole listing
/// shares the optional `$listing` relation across all subjects.
macro_rules! phase_sql {
    ($phase:tt, $kind:literal, $owed:expr, $ready:expr, $naming:expr, $bundle:expr
        $(, $listing:expr)?) => {
        Sql {
            page: Paged::Windowed(concat!(
                relations!(concat!("SELECT id FROM node WHERE kind='", $kind,
                    "' AND merged_into IS NULL AND id>?1 AND id<=?2")),
                phase_sql!(@select $phase, $kind), "n.id>?1 AND n.id<=?2 AND ",
                phase_sql!(@offered $phase, $owed, $ready), " ORDER BY n.id")),
            owed: phase_sql!(@owed $phase, $kind, $owed $(, $listing)?),
            summary: phase_sql!(@summary $phase, $kind, $owed $(, $listing)?),
            any_owed: phase_sql!(@any_owed $phase, $kind, $owed),
            naming: phase_sql!(@among $phase, $kind, $owed, $ready, $naming),
            bundle: phase_sql!(@among $phase, $kind, $owed, $ready, $bundle),
        }
    };
    (ranked $rank:expr, $after:expr; $phase:tt, $kind:literal, $owed:expr, $ready:expr,
        $naming:expr, $bundle:expr) => {
        Sql {
            page: Paged::Ranked(concat!(
                relations!(), ",ranked AS MATERIALIZED (SELECT n.id,n.title,",
                basis!($phase, "n.id"), " AS basis,", $rank, " AS rank FROM node n WHERE n.kind='",
                $kind, "' AND n.merged_into IS NULL AND ", phase_sql!(@offered $phase, $owed, $ready),
                ") SELECT id,title,basis FROM ranked WHERE ?1=0 OR (-rank,id)>(-coalesce((SELECT \
                 rank FROM ranked WHERE id=?1),", $after, "),?1) ORDER BY rank DESC,id")),
            owed: phase_sql!(@owed $phase, $kind, $owed),
            summary: phase_sql!(@summary $phase, $kind, $owed),
            any_owed: phase_sql!(@any_owed $phase, $kind, $owed),
            naming: phase_sql!(@among $phase, $kind, $owed, $ready, $naming),
            bundle: phase_sql!(@among $phase, $kind, $owed, $ready, $bundle),
        }
    };
    // The whole listing uses each basis three times: in the row and in both retry checks.
    // Keep the first-match query free of both the bases and the listing's shared relations.
    (@owed $phase:tt, $kind:literal, $owed:expr $(, $listing:expr)?) => {
        concat!(relations!(), $(",", $listing,)? ",owed AS MATERIALIZED (SELECT n.id,n.title,",
            basis!($phase, "n.id"), " AS basis", phase_sql!(@subjects $phase, $kind, $owed),
            ") SELECT n.id,n.title,n.basis,NOT ", retryable!($phase, "n.id", "n.basis"),
            " FROM owed n ORDER BY n.id")
    };
    // The summary has no scheduler-spent work and needs neither titles nor bases. Only a
    // basis tried twice can exhaust a subject; compare those with the current basis.
    (@summary $phase:tt, $kind:literal, $owed:expr $(, $listing:expr)?) => {
        concat!(relations!(), $(",", $listing,)?
            " SELECT n.id,EXISTS (SELECT 1 FROM task_node rt WHERE rt.phase='", $phase,
            "' AND rt.node=n.id GROUP BY rt.basis HAVING count(*)>=2 AND rt.basis=",
            basis!($phase, "n.id"), ")", phase_sql!(@subjects $phase, $kind, $owed),
            " ORDER BY n.id")
    };
    (@any_owed $phase:tt, $kind:literal, $owed:expr) => {
        concat!(relations!(), "SELECT 1", phase_sql!(@subjects $phase, $kind, $owed), " LIMIT 1")
    };
    (@subjects $phase:tt, $kind:literal, $owed:expr) => {
        concat!(" FROM node n WHERE n.kind='", $kind, "' AND n.merged_into IS NULL AND ",
            phase_sql!(@unstarted $phase, $owed))
    };
    (@among $phase:tt, $kind:literal, $owed:expr, $ready:expr, $nodes:expr) => {
        concat!(relations!($nodes), phase_sql!(@select $phase, $kind), "n.id IN (", $nodes, ") AND ",
            phase_sql!(@offered $phase, $owed, $ready), " ORDER BY n.id")
    };
    (@select $phase:tt, $kind:literal) => {
        concat!("SELECT n.id,n.title,", basis!($phase, "n.id"), " FROM node n WHERE n.kind='",
            $kind, "' AND n.merged_into IS NULL AND ")
    };
    (@unstarted $phase:tt, $owed:expr) => {
        concat!(workable!($phase), " AND ", $owed, " AND NOT ", task_live!($phase, "n.id"))
    };
    (@offered $phase:tt, $owed:expr, $ready:expr) => {
        concat!(phase_sql!(@unstarted $phase, $owed), " AND ", retryable!($phase, "n.id"), " AND ",
            $ready)
    };
}

/// The relations a phase statement reads once, each when it first reads it: the [`Spent`] work
/// bound as `?99`, which [`retryable`] lists by phase, the components whose pending looks hold
/// back the work on the paths stepping through them, bound as `?98` by [`Ready`], the subjects
/// of live tasks, which [`task_live`] lists by phase, and the facts selecting tests, of the
/// root groups of the candidates and the root flaws among `$subjects`, or of every group.
macro_rules! relations {
    ($($subjects:expr)?) => {
        concat!(
            "WITH spent(phase,node,basis) AS MATERIALIZED (SELECT value->>0,value->>1,value->>2 \
             FROM json_each(?99)),held(node) AS MATERIALIZED (SELECT value FROM \
             json_each(?98)),live AS MATERIALIZED (",
            $crate::store::work::tasks::live!(),
            "),",
            tested!($(concat!(
                "SELECT root FROM candidate_root WHERE candidate IN (", $subjects,
                ") UNION SELECT node FROM flaw WHERE node IN (", $subjects, ")"
            ))?),
            " "
        )
    };
}

/// A phase's statements.
struct Sql {
    page: Paged,
    owed: &'static str,
    summary: &'static str,
    any_owed: &'static str,
    naming: &'static str,
    bundle: &'static str,
}

/// How a phase's page of offered entries is read.
enum Paged {
    /// In key order, a window of subjects past the cursor at a time.
    Windowed(&'static str),
    /// Ranked: every entry past the cursor's from one statement, which ranks every offered
    /// subject before it can return any.
    Ranked(&'static str),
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
    candidates::{behind, review_owed, unproven},
    inventory::{leftover, owned},
    reports::{current_finding, reported},
    sweeps::{check_stale, probed, served},
};

const fn sql(phase: Phase) -> Sql {
    match phase {
        Phase::Inventory => INVENTORY,
        Phase::Sweep => SWEEP,
        Phase::Probe => PROBE,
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

impl Keyed for QueueEntry {
    fn key(&self) -> i64 {
        self.node.0
    }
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

/// The work the scheduler spent this run, as `[phase, node, basis]` rows bound to the parameter
/// numbered past every statement's own, `?99`, which [`relations`] decodes; a statement leaving it
/// unbound, or the default, reads none spent.
pub(in crate::store) struct Spent(libsql::Value);

impl Default for Spent {
    fn default() -> Self {
        Self(libsql::Value::Null)
    }
}

impl Spent {
    const PARAMETER: usize = 99;

    pub(in crate::store) fn of(spent: &[SpentWork]) -> Result<Self> {
        let rows: Vec<(Phase, i64, i64)> = (spent.iter())
            .map(|work| (work.phase, work.node.0, work.basis.0))
            .collect();
        Ok(Self(json_list(&rows)?.into()))
    }

    /// `params` with the spent work bound to its parameter.
    fn bound(&self, mut params: Vec<libsql::Value>) -> Vec<libsql::Value> {
        params.resize(Self::PARAMETER - 1, libsql::Value::Null);
        params.push(self.0.clone());
        params
    }
}

/// What the ready entries of every phase read once per read of the queues: the [`Spent`] work,
/// and the components owing a pending look, whose paths' sweeps and probes wait, bound to the
/// parameter before the spent work's, `?98`, which [`relations`] decodes as `held`.
pub(in crate::store) struct Ready<'a> {
    spent: &'a Spent,
    held: libsql::Value,
}

impl<'a> Ready<'a> {
    const PARAMETER: usize = 98;

    pub(in crate::store) fn read(db: &Db, spent: &'a Spent) -> Result<Self> {
        let held: Vec<i64> = rows(db, HELD, spent.bound(Vec::new()), |row| Ok(row.get(0)?))?;
        Ok(Self {
            spent,
            held: json_list(&held)?.into(),
        })
    }

    /// `params` with the held components and the spent work bound to their parameters.
    fn bound(&self, mut params: Vec<libsql::Value>) -> Vec<libsql::Value> {
        params.resize(Self::PARAMETER - 1, libsql::Value::Null);
        params.push(self.held.clone());
        self.spent.bound(params)
    }
}

/// The first `limit` entries `sql` lists, each with what it is about.
fn listed(
    db: &Db,
    sql: &'static str,
    params: Vec<libsql::Value>,
    limit: usize,
) -> Result<Vec<QueueEntry>> {
    let mut entries = first_rows(db, sql, params, limit, |row| {
        Ok(QueueEntry {
            node: NodeId(row.get(0)?),
            title: row.get(1)?,
            basis: EventId(row.get(2)?),
            about: Vec::new(),
        })
    })?;
    let nodes: Vec<NodeId> = entries.iter().map(|entry| entry.node).collect();
    let mut about = about(db, &nodes)?;
    for entry in &mut entries {
        entry.about = about
            .remove(&entry.node)
            .map(|(_, about)| about)
            .unwrap_or_default();
    }
    Ok(entries)
}

/// A subject `phase` owes with no task of it live.
#[derive(Clone, Debug)]
pub(in crate::store) struct Owed {
    pub(in crate::store) node: NodeId,
    pub(in crate::store) title: String,
    pub(in crate::store) basis: EventId,
    /// Two tasks began at its current basis, or the scheduler spent it there: it is not offered
    /// until the basis moves.
    pub(in crate::store) exhausted: bool,
}

fn owed_row(row: &Row) -> Result<Owed> {
    Ok(Owed {
        node: NodeId(row.get(0)?),
        title: row.get(1)?,
        basis: EventId(row.get(2)?),
        exhausted: row.get(3)?,
    })
}

/// Every subject `phase` owes with no task of it live, offered or exhausted, ready or not.
pub(in crate::store) fn owed(db: &Db, phase: Phase, spent: &Spent) -> Result<Vec<Owed>> {
    rows(db, sql(phase).owed, spent.bound(Vec::new()), owed_row)
}

/// The subjects `phase` owes and whether each is exhausted, without the synthesis details.
pub(in crate::store) fn summary(db: &Db, phase: Phase) -> Result<Vec<(NodeId, bool)>> {
    rows(
        db,
        sql(phase).summary,
        Spent::default().bound(Vec::new()),
        |row| Ok((NodeId(row.get(0)?), row.get(1)?)),
    )
}

/// Whether `phase` owes any subject with no task of it live.
pub(in crate::store) fn owes(db: &Db, phase: Phase, spent: &Spent) -> Result<bool> {
    exists(db, sql(phase).any_owed, spent.bound(Vec::new()))
}

/// The next page of `phase` work that can start now: a subject whose prerequisites are still
/// open waits off the page while it stays owed. The subjects past the cursor are read in
/// windows, the first as wide as the page and each next twice the last, so a page reads the
/// facts of the groups it reaches alone; a ranked phase's page is all of them, the last.
pub(in crate::store) fn page(
    db: &Db,
    phase: Phase,
    page: Page,
    ready: &Ready,
) -> Result<Listing<QueueEntry>> {
    let windowed = match sql(phase).page {
        Paged::Ranked(sql) => {
            let items = listed(db, sql, ready.bound(params![page.after]), usize::MAX)?;
            return Ok(Listing {
                items,
                next_after: None,
            });
        }
        Paged::Windowed(sql) => sql,
    };
    let (mut after, mut width, mut items) = (page.after, page.limit(), Vec::new());
    loop {
        let subjects: Vec<i64> = first_rows(
            db,
            "SELECT id FROM node WHERE kind=?1 AND merged_into IS NULL AND id>?2 ORDER BY id",
            params![phase.subject(), after],
            width,
            |row| Ok(row.get(0)?),
        )?;
        let end = (subjects.len() == width).then(|| subjects[width - 1]);
        let wanted = page.limit() - items.len();
        let window = params![after, end.unwrap_or(i64::MAX)];
        items.extend(listed(db, windowed, ready.bound(window), wanted)?);
        match end {
            Some(end) if items.len() < page.limit() => (after, width) = (end, width * 2),
            _ => return Ok(Listing::keyset(items, page)),
        }
    }
}

/// The offered and ready entries of bundled `phase` in `head`'s bundle, `head` among them, in
/// key order.
pub(in crate::store) fn bundle(
    db: &Db,
    phase: Phase,
    head: NodeId,
    ready: &Ready,
) -> Result<Vec<QueueEntry>> {
    listed(
        db,
        sql(phase).bundle,
        ready.bound(params![json_list(&[head])?]),
        usize::MAX,
    )
}

/// The offered and ready entries of bundled `phase` about one of `nodes`, perhaps more, in key
/// order.
pub(in crate::store) fn naming(
    db: &Db,
    phase: Phase,
    nodes: &[NodeId],
    ready: &Ready,
) -> Result<Vec<QueueEntry>> {
    listed(
        db,
        sql(phase).naming,
        ready.bound(params![json_list(nodes)?]),
        usize::MAX,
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
    let mut about: BTreeMap<NodeId, (NodeKind, Vec<NodeId>)> = rows(
        db,
        "SELECT n.id,n.kind FROM json_each(?1) j JOIN node n ON n.id=j.value",
        params![json_list(nodes)?],
        |row| {
            let (node, kind) = (NodeId(row.get(0)?), enum_column::<NodeKind>(row, 1)?);
            let own = matches!(
                kind,
                NodeKind::Premise | NodeKind::Flaw | NodeKind::Candidate
            );
            Ok((node, (kind, own.then_some(node).into_iter().collect())))
        },
    )?
    .into_iter()
    .collect();
    for (node, record) in rows(
        db,
        concat!(
            "SELECT fp.premise,fp.flaw FROM json_each(?1) j JOIN flaw_premise fp ON \
             fp.premise=j.value UNION ALL SELECT cf.candidate,cf.flaw FROM json_each(?1) j JOIN \
             candidate_flaw cf ON cf.candidate=j.value UNION ALL SELECT j.value,op.node FROM \
             json_each(?1) j JOIN premise_standing op ON op.node IN (",
            chain_premises!("j.value"),
            ") WHERE op.scope='code' AND (op.status='undecided' OR ",
            settle_owed!("op.node"),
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
        reword, scenario, sweep, text, verdict,
    };

    /// Everything `phase` owes that can start now, in the order its pages list them.
    pub(in crate::store) fn queued(store: &Store, phase: Phase) -> Vec<NodeId> {
        let spent = &Spent::default();
        let page = |page| store.read(|db| super::page(db, phase, page, &Ready::read(db, spent)?));
        crate::store::tests::drain(page)
            .unwrap()
            .into_iter()
            .map(|entry| entry.node)
            .collect()
    }

    pub(in crate::store) fn status(store: &Store, id: CandidateId) -> Status {
        let NodeView::Candidate(view) = store.node(id.into()).unwrap() else {
            panic!("a candidate")
        };
        view.status
    }

    /// Two tasks of `work` whose jobs end without the work exhaust its first subject in its
    /// phase: it is listed exhausted.
    pub(in crate::store) fn exhaust(store: &Store, work: &Begin) {
        let phase = work.kind();
        let subject = match queued(store, phase).first() {
            Some(first) => *first,
            None => panic!("{phase} offers nothing to exhaust"),
        };
        let tasks: Vec<TaskId> = (0..2)
            .map(|_| {
                let (_, job, task) = begun(store, work);
                end_job(store, job);
                task
            })
            .collect();
        assert!(
            (store.synthesis(&[]).unwrap().exhausted.iter())
                .any(|entry| entry.phase == phase && entry.node == subject && entry.tasks == tasks),
            "{phase} lists {subject} exhausted with the tasks that tried it"
        );
    }

    /// Spent work is exhausted only in its phase and at the basis it was spent on, and holds
    /// back nothing: a spent sweep releases the review waiting on it, a spent review is offered
    /// again once its candidate changes, and once settled releases the test.
    #[test]
    fn spent_work_is_exhausted_only_at_its_basis() {
        let (_session, store, actor) = fixture();
        let scenario = scenario(&store, &actor, "decoder");
        let started = |spent: &[SpentWork]| {
            let page = store
                .startable(&[], spent, None, Bounded::new::<10>())
                .unwrap();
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
        let exhausted = store.synthesis(&[sweep, review]).unwrap().exhausted;
        assert_eq!(
            exhausted
                .iter()
                .map(|entry| (entry.phase, entry.node))
                .collect::<Vec<_>>(),
            [(Phase::Sweep, sweep.node), (Phase::Review, review.node)]
        );
        reword(&store, &actor, scenario.candidate, "narrower than stated");
        let [moved] = started(&[sweep, review])[..] else {
            panic!("the changed candidate's review is offered")
        };
        assert_eq!((moved.phase, moved.node), (Phase::Review, review.node));
        assert!(moved.basis > review.basis);
        assess(&store, scenario.candidate, HIGH);
        verdict(&store, scenario.candidate, Verdict::Validated);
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
