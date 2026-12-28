//! The Research page's rows: the first live nodes of one kind, each with what it owes now and
//! its latest task, on it or on a node merged into it.

use std::{
    collections::{BTreeMap, BTreeSet},
    ops::ControlFlow,
    sync::LazyLock,
};

use skyhook::db::{Cells, Db, DbResult, Selected, params};
use skyhook_display::Direction;
use skyhook_display::job::JobState;

use super::{super::*, list};
use crate::store::graph::loaded::Graph;

/// A phase a node owes now with no task of it live, exhausted or not.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Owing {
    pub(crate) phase: Phase,
    pub(crate) exhausted: bool,
}

/// A node's latest task, by its job's state.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Selected)]
pub(crate) struct LastTask {
    pub(crate) id: TaskId,
    pub(crate) phase: Phase,
    pub(crate) state: JobState,
}

#[derive(Clone, Debug)]
pub(crate) struct ShelfRow {
    pub(crate) node: NodeSummary,
    /// What its kind ranks it by beside its status: a candidate demonstrated, a premise of the
    /// deployment, a state subject to checking.
    marked: bool,
    pub(crate) owing: Vec<Owing>,
    pub(crate) last: Option<LastTask>,
}

/// What a section's nodes are ordered by in place of their relevance.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum NodeOrder {
    Id,
    Title,
    Status,
    Owes,
    LastTask,
    /// The score of a candidate's standing assessment; an unassessed one is the lowest.
    Score,
}

impl NodeStatus {
    fn as_str(self) -> &'static str {
        match self {
            Self::Record(status) => status.as_str(),
            Self::Path(status) => status.as_str(),
            Self::Premise(status) => status.as_str(),
            Self::Flaw(status) => status.as_str(),
            Self::Candidate(status) => status.as_str(),
        }
    }
}

/// The first rows of a kind, and how many live nodes it has, with the assessments of the
/// candidates among those rows that were assessed.
#[derive(Clone, Debug)]
pub(crate) struct Shelf {
    pub(crate) total: u64,
    pub(crate) rows: Vec<ShelfRow>,
    pub(crate) assessed: BTreeMap<NodeId, Assessed>,
}

/// A member of a root group, as the Research page lists it.
#[derive(Clone, Copy, Debug, Selected)]
pub(crate) struct GroupMember {
    pub(crate) candidate: CandidateId,
    pub(crate) state: Status,
    pub(crate) severity: Option<crate::cvss::Severity>,
    pub(crate) confidence: Option<ConfidenceTier>,
}

/// A candidate's assessment, and whether the results its standing comes from still stand.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Assessed {
    pub(crate) vector: crate::cvss::Cvss40,
    pub(crate) currency: Currency,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Currency {
    Current,
    /// Something it rests on changed since: it is owed again.
    Stale,
}

static LAST_TASKS: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT j.key,t.id,t.phase,s.state FROM json_each(?1) j JOIN task t ON t.id={} JOIN \
         job_status s ON s.job=t.job",
        tasks::newest_task("j.value")
    )
});

/// The latest task on the node of each row that is `wanted`, or on one merged into it.
fn last_tasks(db: &Db, rows: &mut [ShelfRow], wanted: impl Fn(NodeId) -> bool) -> Result<()> {
    let (at, ids): (Vec<usize>, Vec<NodeId>) = (rows.iter().enumerate())
        .filter(|(_, row)| wanted(row.node.id))
        .map(|(at, row)| (at, row.node.id))
        .unzip();
    db.scan(LAST_TASKS.as_str(), params![json_list(&ids)?], |row| {
        let (key, last): (usize, _) = Cells::of(row).read()?;
        rows[at[key]].last = Some(last);
        Ok(ControlFlow::Continue(()))
    })
}

/// The first `limit` rows by `key` in `direction`. Every key includes the node id, so none tie.
/// Select on the keys, not the larger rows, and compute even expensive keys (folded titles,
/// scores and relevance) just once.
fn prefix<K: Ord>(
    rows: Vec<ShelfRow>,
    limit: usize,
    direction: Direction,
    key: impl Fn(&ShelfRow) -> K,
) -> Vec<ShelfRow> {
    let mut keys: Vec<_> = (rows.iter().enumerate())
        .map(|(i, row)| (key(row), i))
        .collect();
    let compare = |a: &(K, usize), b: &(K, usize)| direction.applied(a.cmp(b));
    if limit < keys.len() {
        keys.select_nth_unstable_by(limit, compare);
        keys.truncate(limit);
    }
    keys.sort_unstable_by(compare);
    let mut rows: Vec<_> = rows.into_iter().map(Some).collect();
    keys.into_iter()
        .map(|(_, i)| rows[i].take().expect("one key per row"))
        .collect()
}

/// The live nodes of kind `?1` by id, each with its status and its mark: per kind, with titles
/// oldest first, with titles newest first, and oldest first with blank titles, read from the
/// live nodes' index and their standings without a node's row, for a ranking that keeps few of
/// them. The shelf shows a candidate's standing as its results last left it, even if stale.
static RANKED: LazyLock<[[String; 3]; NodeKind::ALL.len()]> = LazyLock::new(|| {
    NodeKind::ALL.map(|kind| {
        let (status, marked, joins) = match kind {
            NodeKind::Component => ("c.status", "0", "CROSS JOIN component c ON c.node=n.id"),
            NodeKind::Path => ("p.status", "0", "CROSS JOIN path p ON p.node=n.id"),
            NodeKind::State => (
                "s.status",
                "s.scope IN ('instance','handed')",
                "CROSS JOIN state s ON s.node=n.id",
            ),
            NodeKind::Premise => (
                "h.status",
                "p.scope='deployment'",
                "CROSS JOIN premise_held h ON h.premise=n.id CROSS JOIN premise p ON p.node=n.id",
            ),
            NodeKind::Flaw => ("h.status", "0", "CROSS JOIN flaw_held h ON h.flaw=n.id"),
            NodeKind::Candidate => (
                "h.standing",
                "h.demonstrated",
                "CROSS JOIN candidate_held h ON h.candidate=n.id",
            ),
            NodeKind::Finding => ("NULL", "0", ""),
        };
        [("n.title", ""), ("n.title", " DESC"), ("''", "")].map(|(title, order)| {
            format!(
                "SELECT n.id,{title},{status},{marked} FROM node n {joins} WHERE n.merged_into \
                 IS NULL AND n.kind=?1 ORDER BY n.id{order}"
            )
        })
    })
});

fn ranked(kind: NodeKind, direction: Direction, titled: bool) -> &'static str {
    let read = match (titled, direction) {
        (true, Direction::Ascending) => 0,
        (true, Direction::Descending) => 1,
        (false, _) => 2,
    };
    &RANKED[kind as usize][read]
}

/// The titles of the rows' nodes, which a ranking reads without.
fn titles(db: &Db, rows: &mut [ShelfRow]) -> Result<()> {
    let mut graph = Graph::new(db);
    graph.title.load(rows.iter().map(|row| row.node.id))?;
    for row in rows {
        row.node.title = graph.title.one(row.node.id).cloned().unwrap_or_default();
    }
    Ok(())
}

/// The first `limit` rows of `kind`, most relevant first or in `order`.
fn shelf(
    db: &Db,
    summary: &Summary,
    (kind, order): (NodeKind, Option<(NodeOrder, Direction)>),
    limit: usize,
) -> Result<Shelf> {
    // The live-node index streams either end by id. Other orders need the whole kind, read
    // without its titles unless every row is kept or they are the order.
    let (direction, take) = match order {
        Some((NodeOrder::Id, direction)) => (direction, limit),
        _ => (Direction::Ascending, usize::MAX),
    };
    let titled = take == limit || matches!(order, Some((NodeOrder::Title, _)));
    let sql = ranked(kind, direction, titled);
    let mut rows = db.query_up_to(sql, params![kind], take, |row| -> DbResult<_> {
        Ok(ShelfRow {
            node: list::summary(row, kind)?,
            marked: row.get(3)?,
            owing: Vec::new(),
            last: None,
        })
    })?;
    let total = if rows.len() < take {
        rows.len() as u64
    } else {
        shelf_total(db, kind)?
    };
    // Defer work that doesn't affect the order until the visible rows are known.
    let rank_work = order.is_none() && !matches!(kind, NodeKind::Component | NodeKind::Finding);
    let by_task = matches!(order, Some((NodeOrder::LastTask, _)));
    let rank_owing = rank_work || matches!(order, Some((NodeOrder::Owes, _)));
    if rank_owing {
        summary.fill_owing(kind, &mut rows);
    }
    if by_task {
        last_tasks(db, &mut rows, |_| true)?;
    } else if rank_work {
        // A latest task ranks its row only while live, and the summary names those subjects.
        let live: BTreeSet<_> = summary.running.values().flatten().collect();
        last_tasks(db, &mut rows, |node| live.contains(&node))?;
    }
    let mut assessed = None;
    rows = if let Some((order, direction)) = order {
        match order {
            NodeOrder::Id => rows,
            NodeOrder::Status => prefix(rows, limit, direction, |row| {
                (row.node.status.map(NodeStatus::as_str), row.node.id)
            }),
            NodeOrder::LastTask => prefix(rows, limit, direction, |row| {
                (row.last.map(|task| task.id), row.node.id)
            }),
            NodeOrder::Owes => prefix(rows, limit, direction, |row| {
                (row.owing_rank(), row.node.id)
            }),
            NodeOrder::Title => prefix(rows, limit, direction, |row| {
                (row.node.title.to_lowercase(), row.node.id)
            }),
            NodeOrder::Score => {
                let all = assessments(db, &rows)?;
                let ranked = prefix(rows, limit, direction, |row| {
                    (all.get(&row.node.id).map(Assessed::tenths), row.node.id)
                });
                assessed = Some(all);
                ranked
            }
        }
    } else {
        if limit < rows.len() {
            // Only the groups the first rows span need what orders the rows within one.
            let mut groups: Vec<_> = rows.iter().map(|row| group(kind, row)).collect();
            let last = *groups.select_nth_unstable(limit.saturating_sub(1)).1;
            rows.retain(|row| group(kind, row) <= last);
        }
        let ties;
        (ties, assessed) = Ties::read(db, kind, &rows)?;
        prefix(rows, limit, Direction::Ascending, |row| {
            ties.rank(kind, row)
        })
    };
    if !titled {
        titles(db, &mut rows)?;
    }
    if !rank_owing {
        summary.fill_owing(kind, &mut rows);
    }
    if !by_task {
        last_tasks(db, &mut rows, |_| true)?;
    }
    let assessed = match (assessed, kind) {
        (Some(assessed), _) => assessed,
        (None, NodeKind::Candidate) => assessments(db, &rows)?,
        (None, _) => BTreeMap::new(),
    };
    Ok(Shelf {
        total,
        rows,
        assessed,
    })
}

impl Assessed {
    /// Its score in tenths: a score has one decimal.
    fn tenths(&self) -> i64 {
        (self.vector.score() * 10.0).round() as i64
    }
}

fn assessments(db: &Db, candidates: &[ShelfRow]) -> Result<BTreeMap<NodeId, Assessed>> {
    let ids: Vec<_> = candidates.iter().map(|row| row.node.id).collect();
    let sql = "SELECT c.candidate,c.vector,h.stale FROM candidate_result c JOIN candidate_held h \
               ON h.candidate=c.candidate WHERE c.candidate IN (SELECT value FROM json_each(?1)) \
               AND c.vector IS NOT NULL";
    let found = db.query(sql, params![json_list(&ids)?], |row| {
        let (candidate, vector, stale) = Cells::of(row).read()?;
        let currency = match stale {
            true => Currency::Stale,
            false => Currency::Current,
        };
        Ok((candidate, Assessed { vector, currency }))
    })?;
    Ok(found.into_iter().collect())
}

/// The group a row's rank places it in, most relevant first: its status group, then its work
/// (running, owed, exhausted, none) where its kind has work.
fn group(kind: NodeKind, row: &ShelfRow) -> [i64; 2] {
    let work = if row.last.is_some_and(|task| !task.state.is_terminal()) {
        RowWork::Running
    } else {
        row.owing_rank()
    } as i64;
    let standing = match (kind, row.node.status) {
        (NodeKind::Candidate, Some(NodeStatus::Candidate(status))) => match status {
            Status::Validated if row.marked => 0,
            Status::Validated => 1,
            Status::Conditional => 2,
            Status::Shortlisted => 3,
            Status::Unproven => 4,
            Status::Identified => 5,
            Status::Noted => 6,
            Status::BelowThreshold => 7,
            Status::Excluded => 8,
            Status::Disproved => 9,
            Status::Merged => 10,
        },
        (NodeKind::Path, Some(NodeStatus::Path(status))) => match status {
            PathStatus::Unswept => 0,
            PathStatus::Swept => 1,
            PathStatus::Retracted => 2,
        },
        (NodeKind::Flaw, Some(NodeStatus::Flaw(status))) => match status {
            FlawStatus::Confirmed => 0,
            FlawStatus::Suspected => 1,
            FlawStatus::Refuted => 2,
        },
        (NodeKind::Premise, Some(NodeStatus::Premise(status))) => match (status, row.marked) {
            (PremiseStatus::Undecided, true) => 0,
            (PremiseStatus::Undecided, _) => 1,
            // A decided premise owing its settle again is disputed.
            (_, _) if work != RowWork::None as i64 => 2,
            (PremiseStatus::Holds, _) => 3,
            (PremiseStatus::Fails, _) => 4,
        },
        (NodeKind::State, status) => match status {
            Some(NodeStatus::Record(RecordStatus::Retracted)) => 2,
            _ if row.marked => 0,
            _ => 1,
        },
        (NodeKind::Component, status) => {
            let retracted = status == Some(NodeStatus::Record(RecordStatus::Retracted));
            return [i64::from(retracted), 0];
        }
        (NodeKind::Finding, _) => return [0, 0],
        _ => return [i64::MAX, 0],
    };
    [standing, work]
}

/// Where a row sorts within its section: its group, then what orders it within that group,
/// then its id, a candidate's newest first.
type Rank = [i64; 4];

/// What orders a section's rows within a group.
#[derive(Default)]
struct Ties {
    /// Each scored candidate's score in tenths, and the best score of each flaw's or finding's
    /// candidates.
    scores: BTreeMap<NodeId, i64>,
    /// Paths reaching each component, or accessing each state.
    paths: BTreeMap<NodeId, i64>,
}

impl Ties {
    /// Those of `rows`. A candidate's score is its assessment's, which is returned with them.
    fn read(
        db: &Db,
        kind: NodeKind,
        rows: &[ShelfRow],
    ) -> Result<(Self, Option<BTreeMap<NodeId, Assessed>>)> {
        let ids = || json_list(&rows.iter().map(|row| row.node.id).collect::<Vec<_>>());
        let counts = |sql: &'static str| -> Result<BTreeMap<NodeId, i64>> {
            let found = db.select::<(NodeId, i64)>(sql, params![ids()?])?;
            Ok(found.into_iter().collect())
        };
        // The best score of the live candidates `sql` reads of each node bound as `?1`.
        let best = |sql: &'static str| -> Result<BTreeMap<NodeId, i64>> {
            let mut best = BTreeMap::new();
            db.scan(sql, params![ids()?], |row| -> Result<_> {
                let (node, vector) = Cells::of(row).read()?;
                let scored = Assessed {
                    vector,
                    currency: Currency::Current,
                };
                let held = best.entry(node).or_insert(i64::MIN);
                *held = (*held).max(scored.tenths());
                Ok(ControlFlow::Continue(()))
            })?;
            Ok(best)
        };
        let mut ties = Self::default();
        match kind {
            NodeKind::Candidate => {
                let assessed = assessments(db, rows)?;
                let scores = assessed.iter().map(|(id, scored)| (*id, scored.tenths()));
                ties.scores = scores.collect();
                return Ok((ties, Some(assessed)));
            }
            NodeKind::Flaw => {
                ties.scores = best(
                    "SELECT j.value,c.vector FROM json_each(?1) j CROSS JOIN candidate_flaw cf ON \
                     cf.flaw=j.value CROSS JOIN candidate_result c ON c.candidate=cf.candidate \
                     CROSS JOIN node n ON n.id=c.candidate WHERE n.merged_into IS NULL AND \
                     c.vector IS NOT NULL",
                )?;
            }
            NodeKind::Finding => {
                ties.scores = best(
                    "SELECT j.value,c.vector FROM json_each(?1) j CROSS JOIN finding f ON \
                     f.node=j.value CROSS JOIN candidate_root r ON r.root=f.root CROSS JOIN \
                     candidate_result c ON c.candidate=r.candidate CROSS JOIN node n ON \
                     n.id=c.candidate WHERE n.merged_into IS NULL AND c.vector IS NOT NULL",
                )?;
            }
            NodeKind::Component => {
                ties.paths = counts(
                    "SELECT j.value,(SELECT count(DISTINCT path) FROM path_step WHERE \
                     component=j.value) FROM json_each(?1) j",
                )?;
            }
            NodeKind::State => {
                ties.paths = counts(
                    "SELECT j.value,(SELECT count(DISTINCT path) FROM path_state WHERE \
                     state=j.value) FROM json_each(?1) j",
                )?;
            }
            NodeKind::Path | NodeKind::Premise => {}
        }
        Ok((ties, None))
    }

    fn rank(&self, kind: NodeKind, row: &ShelfRow) -> Rank {
        let id = row.node.id;
        let [standing, work] = group(kind, row);
        let tie = match kind {
            // Higher scores first; none after every score.
            NodeKind::Candidate | NodeKind::Flaw | NodeKind::Finding => {
                self.scores.get(&id).map_or(i64::MAX, |tenths| -tenths)
            }
            NodeKind::Component | NodeKind::State => {
                -self.paths.get(&id).copied().unwrap_or_default()
            }
            NodeKind::Premise => i64::from(row.marked),
            NodeKind::Path => 0,
        };
        match kind {
            NodeKind::Candidate => [standing, work, tie, -id.0],
            _ => [standing, work, tie, id.0],
        }
    }
}

/// What work a row's node has: a live task, work owed, work owed but exhausted, or none.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum RowWork {
    Running = 0,
    Owed = 1,
    Exhausted = 2,
    None = 3,
}

impl ShelfRow {
    fn owing_rank(&self) -> RowWork {
        if self.owing.iter().any(|owing| !owing.exhausted) {
            RowWork::Owed
        } else if self.owing.is_empty() {
            RowWork::None
        } else {
            RowWork::Exhausted
        }
    }
}

fn shelf_total(db: &Db, kind: NodeKind) -> Result<u64> {
    stored(
        db,
        "SELECT count(*) FROM node WHERE kind=?1 AND merged_into IS NULL",
        params![kind],
    )
}

impl Store {
    /// The first `limit` live nodes of `kind`, most relevant first or in `order`, each with
    /// what `summary` finds it owes and its latest task.
    pub(crate) fn shelf(
        &self,
        summary: &Summary,
        kind: (NodeKind, Option<(NodeOrder, Direction)>),
        limit: usize,
    ) -> Result<Shelf> {
        self.read(|db| shelf(db, summary, kind, limit))
    }

    /// How many live nodes of `kind` its section lists: all a closed section shows.
    pub(crate) fn shelf_total(&self, kind: NodeKind) -> Result<u64> {
        self.read(|db| shelf_total(db, kind))
    }

    /// Which other candidate each of `candidates` waits behind, and why.
    pub(crate) fn behind(&self, candidates: &[NodeId]) -> Result<BTreeMap<NodeId, Behind>> {
        self.read(|db| Ok(queues::behind(db, candidates)?.into_iter().collect()))
    }

    /// The live members of `candidate`'s root group, most severe first, each by its state.
    pub(crate) fn root_group(&self, candidate: NodeId) -> Result<Vec<GroupMember>> {
        self.read(|db| {
            let sql = "SELECT s.candidate,s.state,s.severity,s.confidence FROM candidate_root r \
                       JOIN candidate_root o ON o.root=r.root JOIN candidate_state s ON \
                       s.candidate=o.candidate WHERE r.candidate=?1 AND s.merged_into IS NULL ORDER \
                       BY s.rank IS NULL,s.rank DESC,s.candidate";
            Ok(db.select(sql, params![candidate])?)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::tests::{
        HIGH, assess, begun, candidate, decide, fixture, flaw, judge, premise, review_at, reword,
        scenario, test, text,
    };

    /// The first rows of `kind`, with what the run's summary finds they owe.
    fn first(store: &Store, kind: NodeKind) -> Shelf {
        store
            .shelf(&store.run_facts().unwrap().summary, (kind, None), 10)
            .unwrap()
    }

    /// Each section lists its most relevant rows first: candidates by standing then score, a
    /// confirmed flaw before suspected ones, and an undecided deployment premise, the user's to
    /// answer, before an owed code premise and a decided one.
    #[test]
    fn sections_list_their_most_relevant_rows_first() {
        let (_session, store, actor) = fixture();
        let [unassessed, minor, severe] =
            ["a", "b", "c"].map(|name| scenario(&store, &actor, name));
        let medium = "CVSS:4.0/AV:N/AC:L/AT:N/PR:L/UI:N/VC:L/VI:L/VA:N/SC:N/SI:N/SA:N";
        assess(&store, minor.candidate, medium);
        assess(&store, severe.candidate, HIGH);
        let order = |kind| -> Vec<NodeId> {
            (first(&store, kind).rows.iter())
                .map(|row| row.node.id)
                .collect()
        };
        assert_eq!(
            order(NodeKind::Candidate),
            [severe.candidate, unassessed.candidate, minor.candidate].map(NodeId::from)
        );

        let summary = store.run_facts().unwrap().summary;
        for (order, second) in [
            (None, unassessed.candidate),
            (
                Some((NodeOrder::Score, Direction::Descending)),
                minor.candidate,
            ),
        ] {
            let shelf = store
                .shelf(&summary, (NodeKind::Candidate, order), 2)
                .unwrap();
            let ids: Vec<_> = shelf.rows.iter().map(|row| row.node.id).collect();
            assert_eq!(ids, [severe.candidate, second].map(NodeId::from));
        }

        judge(&store, minor.flaw, FlawStatus::Confirmed);
        assert_eq!(order(NodeKind::Flaw)[0], NodeId::from(minor.flaw));

        let [decided, code, deployment] = [
            PremiseScope::Code,
            PremiseScope::Code,
            PremiseScope::Deployment,
        ]
        .map(|scope| premise(&store, &actor, scope));
        let links = [decided, code, deployment].map(|premise| Edge::FlawPremise {
            flaw: severe.flaw,
            premise,
        });
        store.relink(&actor, &links, &[]).unwrap();
        decide(&store, decided, PremiseStatus::Holds);
        assert_eq!(
            order(NodeKind::Premise),
            [deployment, code, decided].map(NodeId::from)
        );
    }

    /// A stale assessment still sets the candidate's standing on the shelf, but not the
    /// current state a listing shows.
    #[test]
    fn the_shelf_keeps_the_last_standing_when_an_assessment_goes_stale() {
        let (_session, store, actor) = fixture();
        let id = scenario(&store, &actor, "decoder").candidate;
        assess(&store, id, HIGH);
        reword(&store, &actor, id, "changed");

        let shelf = first(&store, NodeKind::Candidate);
        assert_eq!(shelf.assessed[&NodeId::from(id)].currency, Currency::Stale);
        assert_eq!(
            shelf.rows[0].node.status,
            Some(NodeStatus::Candidate(Status::Shortlisted))
        );
        let query = ListQuery::Candidate {
            root: None,
            state: None,
        };
        let listed = store.list(&query, Page::default()).unwrap();
        let ListItem::Node(row) = &listed[0] else {
            panic!("a candidate")
        };
        assert_eq!(
            row.node.status,
            Some(NodeStatus::Candidate(Status::Identified))
        );
    }

    /// Within a status group, rows owing work come first, then those whose work is exhausted,
    /// then those owing none.
    #[test]
    fn rows_owing_work_lead_their_group_exhausted_before_none() {
        let (_session, store, actor) = fixture();
        let decoder = scenario(&store, &actor, "decoder");
        let [exhausted, idle, owed] = [(); 3].map(|_| premise(&store, &actor, PremiseScope::Code));
        let links = [exhausted, owed].map(|premise| Edge::FlawPremise {
            flaw: decoder.flaw,
            premise,
        });
        store.relink(&actor, &links, &[]).unwrap();
        crate::store::work::queues::tests::exhaust(&store, &Begin::Settle(Listed::of([exhausted])));
        let summary = store.run_facts().unwrap().summary;
        let ids = |order, limit| {
            let shelf = store
                .shelf(&summary, (NodeKind::Premise, order), limit)
                .unwrap();
            shelf.rows.iter().map(|row| row.node.id).collect::<Vec<_>>()
        };
        assert_eq!(ids(None, 3), [owed, exhausted, idle].map(NodeId::from));
        for (direction, first) in [(Direction::Ascending, owed), (Direction::Descending, idle)] {
            let order = Some((NodeOrder::Owes, direction));
            assert_eq!(ids(order, 2), [first, exhausted].map(NodeId::from));
        }
    }

    /// Each order selects from all live nodes before limiting the page.
    #[test]
    fn shelf_pages_start_at_either_end_of_the_order() {
        let (_session, store, actor) = fixture();
        let [old, merged, middle, new] =
            [(); 4].map(|_| premise(&store, &actor, PremiseScope::Code));
        let merge = Merge {
            node: merged.into(),
            into: middle.into(),
            note: text("same"),
        };
        store.merge(&actor, &merge).unwrap();
        decide(&store, new, PremiseStatus::Fails);
        decide(&store, old, PremiseStatus::Holds);
        let summary = store.run_facts().unwrap().summary;
        for (column, [a, b, c]) in [
            (NodeOrder::Id, [old, middle, new]),
            (NodeOrder::Title, [old, middle, new]),
            (NodeOrder::Status, [new, old, middle]),
            (NodeOrder::LastTask, [middle, new, old]),
        ] {
            for (direction, first) in [(Direction::Ascending, a), (Direction::Descending, c)] {
                let order = Some((column, direction));
                let shelf = store
                    .shelf(&summary, (NodeKind::Premise, order), 2)
                    .unwrap();
                assert_eq!(shelf.total, 3);
                let ids: Vec<_> = shelf.rows.iter().map(|row| row.node.id).collect();
                assert_eq!(ids, [first, b].map(NodeId::from), "{column:?}");
            }
        }
    }

    /// A validated candidate waits behind its root group's first contender for a test while it
    /// contends for one, and once that one is demonstrated at its severity it is noted behind it.
    #[test]
    fn a_candidate_waits_behind_its_groups_lead() {
        let (_session, store, actor) = fixture();
        let lead = scenario(&store, &actor, "decoder");
        let other = flaw(&store, &actor, lead.component);
        let variant = candidate(&store, &actor, lead.path, &[lead.flaw, other]);
        for id in [lead.candidate, variant] {
            review_at(&store, id, HIGH, Verdict::Validated);
        }
        let behind = |id: CandidateId| store.behind(&[id.into()]).unwrap().remove(&id.into());
        let first = lead.candidate;
        assert_eq!(behind(variant), Some(Behind::Test { lead: first }));
        assert_eq!(behind(first), None);
        test(&store, &actor, first, TestResult::Confirmed);
        assert_eq!(behind(variant), Some(Behind::Noted { lead: first }));
    }

    /// A root group shows a member demonstrated only while it stands so: a confirmed test of an
    /// unproven candidate observed a premise and demonstrates nothing.
    #[test]
    fn a_group_member_is_demonstrated_only_while_it_stands_so() {
        let (_session, store, actor) = fixture();
        let scenario = scenario(&store, &actor, "decoder");
        let id = scenario.candidate;
        let code = premise(&store, &actor, PremiseScope::Code);
        let rests = Edge::FlawPremise {
            flaw: scenario.flaw,
            premise: code,
        };
        store.relink(&actor, &[rests], &[]).unwrap();
        review_at(&store, id, HIGH, Verdict::Unproven);
        test(&store, &actor, id, TestResult::Confirmed);
        let [member] = store.root_group(id.into()).unwrap()[..] else {
            panic!("one member")
        };
        assert_eq!(
            (member.state, member.confidence),
            (Status::Unproven, Some(ConfidenceTier::Conjectured))
        );
    }

    /// A node's latest task includes those begun on a node merged into it.
    #[test]
    fn a_rows_latest_task_follows_merges() {
        let (_session, store, actor) = fixture();
        let (merged, kept) = (
            scenario(&store, &actor, "a").candidate,
            scenario(&store, &actor, "b").candidate,
        );
        let (_, _, task) = begun(&store, &Begin::Review(Listed::of([merged])));
        let merge = Merge {
            node: merged.into(),
            into: kept.into(),
            note: text("same"),
        };
        store.merge(&actor, &merge).unwrap();
        let shelf = first(&store, NodeKind::Candidate);
        let rows: Vec<_> = (shelf.rows.iter())
            .map(|row| (row.node.id, row.last.map(|last| last.id)))
            .collect();
        assert_eq!(rows, [(NodeId::from(kept), Some(task))]);
    }
}
