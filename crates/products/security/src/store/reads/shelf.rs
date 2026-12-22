//! The Research page's rows: the first live nodes of one kind, each with what it owes now and
//! its latest task, on it or on a node merged into it.

use std::{
    collections::{BTreeMap, BTreeSet},
    ops::ControlFlow,
};

use skyhook::db::{Db, enum_column, optional_enum_column, params};
use skyhook_display::Direction;
use skyhook_display::job::JobState;

use super::{super::*, list, vector_column};

/// A phase a node owes now with no task of it live, exhausted or not.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Owing {
    pub(crate) phase: Phase,
    pub(crate) exhausted: bool,
}

/// A node's latest task, by its job's state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct LastTask {
    pub(crate) id: TaskId,
    pub(crate) phase: Phase,
    pub(crate) state: JobState,
}

#[derive(Clone, Debug)]
pub(crate) struct ShelfRow {
    pub(crate) node: NodeSummary,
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
#[derive(Clone, Copy, Debug)]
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

/// The latest task on the node of each row that is `wanted`, or on one merged into it.
fn last_tasks(db: &Db, rows: &mut [ShelfRow], wanted: impl Fn(NodeId) -> bool) -> Result<()> {
    let (at, ids): (Vec<usize>, Vec<NodeId>) = (rows.iter().enumerate())
        .filter(|(_, row)| wanted(row.node.id))
        .map(|(at, row)| (at, row.node.id))
        .unzip();
    db.scan(
        concat!(
            "SELECT j.key,t.id,t.phase,s.state FROM json_each(?1) j JOIN task t ON t.id=(",
            tasks::newest_tasks!("j.value", "1"),
            ") JOIN job_status s ON s.job=t.job"
        ),
        params![json_list(&ids)?],
        |row| {
            rows[at[row.get::<i64>(0)? as usize]].last = Some(LastTask {
                id: TaskId(row.get(1)?),
                phase: enum_column(row, 2)?,
                state: enum_column(row, 3)?,
            });
            Ok(ControlFlow::Continue(()))
        },
    )
}

/// Every rank includes the node id. Select on the keys, not the larger rows, and
/// compute even expensive keys (folded titles, scores and relevance) just once.
fn prefix<K: Ord>(
    mut rows: Vec<ShelfRow>,
    limit: usize,
    direction: Direction,
    key: impl Fn(&ShelfRow) -> K,
) -> Vec<ShelfRow> {
    if limit >= rows.len() {
        rows.sort_by_cached_key(key);
        if direction == Direction::Descending {
            rows.reverse();
        }
        return rows;
    }
    let mut keys: Vec<_> = rows
        .iter()
        .enumerate()
        .map(|(i, row)| (key(row), i))
        .collect();
    // Rows arrive by id, so a shelf of ties is already ordered.
    if keys.is_sorted() {
        if direction == Direction::Descending {
            rows.reverse();
        }
        rows.truncate(limit);
        return rows;
    }
    let compare = |a: &(K, usize), b: &(K, usize)| direction.applied(a.cmp(b));
    keys.select_nth_unstable_by(limit, compare);
    keys.truncate(limit);
    keys.sort_unstable_by(compare);
    let mut rows: Vec<_> = rows.into_iter().map(Some).collect();
    keys.into_iter()
        .map(|(_, i)| rows[i].take().expect("one key per row"))
        .collect()
}

/// The first `limit` rows of `kind`, most relevant first or in `order`.
fn shelf(
    db: &Db,
    summary: &Summary,
    (kind, order): (NodeKind, Option<(NodeOrder, Direction)>),
    limit: usize,
) -> Result<Shelf> {
    // The live-node index streams either end by id. Other orders need the whole kind.
    let (direction, take) = match order {
        Some((NodeOrder::Id, direction)) => (direction, limit),
        _ => (Direction::Ascending, usize::MAX),
    };
    let sql = list::shelved(kind, direction);
    let mut rows = first_rows(db, sql, params![0_i64, kind], take, |row| {
        Ok(ShelfRow {
            node: list::summary(row, kind)?,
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
                    let tenths = all
                        .get(&row.node.id)
                        .map(|a| (a.vector.score() * 10.0).round() as i64);
                    (tenths, row.node.id)
                });
                assessed = Some(all);
                ranked
            }
        }
    } else {
        let facts = Facts::read(db, kind)?;
        prefix(rows, limit, Direction::Ascending, |row| {
            facts.rank(kind, row)
        })
    };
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

fn assessments(db: &Db, candidates: &[ShelfRow]) -> Result<BTreeMap<NodeId, Assessed>> {
    let ids: Vec<_> = candidates.iter().map(|row| row.node.id).collect();
    let sql = "SELECT c.candidate,c.vector,h.stale FROM candidate_result c JOIN candidate_held h \
               ON h.candidate=c.candidate WHERE c.candidate IN (SELECT value FROM json_each(?1)) \
               AND c.vector IS NOT NULL";
    let found = rows(db, sql, params![json_list(&ids)?], |row| {
        let vector = vector_column(row, 1)?;
        let currency = match row.get::<bool>(2)? {
            true => Currency::Stale,
            false => Currency::Current,
        };
        Ok((NodeId(row.get(0)?), Assessed { vector, currency }))
    })?;
    Ok(found.into_iter().collect())
}

/// Where a row sorts within its section, most relevant first: its standing, then the facts that
/// break ties within it, then its id.
type Rank = [i64; 4];

/// The facts a section sorts its rows by beyond their own status and work.
#[derive(Default)]
struct Facts {
    /// Each scored candidate's score in tenths, and the best score of each flaw's or finding's
    /// candidates.
    scores: BTreeMap<NodeId, i64>,
    demonstrated: BTreeSet<NodeId>,
    /// Paths reaching each component, or accessing each state.
    paths: BTreeMap<NodeId, i64>,
    deployment: BTreeSet<NodeId>,
    checkable: BTreeSet<NodeId>,
}

impl Facts {
    /// Relevance always ranks the entire live kind, never a page or a filtered subset.
    fn read(db: &Db, kind: NodeKind) -> Result<Self> {
        let mut facts = Self::default();
        let members = |sql: &'static str| -> Result<BTreeSet<NodeId>> {
            let ids = rows(db, sql, Vec::new(), |row| Ok(NodeId(row.get(0)?)))?;
            Ok(ids.into_iter().collect())
        };
        let counts = |sql: &'static str| -> Result<BTreeMap<NodeId, i64>> {
            let found = rows(db, sql, Vec::new(), |row| {
                Ok((NodeId(row.get(0)?), row.get(1)?))
            })?;
            Ok(found.into_iter().collect())
        };
        let vectors = |sql: &'static str| -> Result<BTreeMap<NodeId, i64>> {
            let mut best = BTreeMap::new();
            db.scan(sql, Vec::new(), |row| -> Result<_> {
                let node = NodeId(row.get(0)?);
                let tenths = (vector_column(row, 1)?.score() * 10.0).round() as i64;
                let held = best.entry(node).or_insert(tenths);
                *held = (*held).max(tenths);
                Ok(ControlFlow::Continue(()))
            })?;
            Ok(best)
        };
        match kind {
            NodeKind::Candidate => {
                facts.scores = vectors(
                    "SELECT c.candidate,c.vector FROM candidate_result c JOIN node n ON \
                     n.id=c.candidate WHERE n.kind='candidate' AND n.merged_into IS NULL AND \
                     c.vector IS NOT NULL",
                )?;
                facts.demonstrated =
                    members("SELECT candidate FROM candidate_held WHERE demonstrated")?;
            }
            NodeKind::Flaw => {
                facts.scores = vectors(
                    "SELECT cf.flaw,c.vector FROM candidate_flaw cf JOIN candidate_result c ON \
                     c.candidate=cf.candidate JOIN node n ON n.id=c.candidate \
                     WHERE n.merged_into IS NULL AND c.vector IS NOT NULL",
                )?;
            }
            NodeKind::Finding => {
                facts.scores = vectors(
                    "SELECT f.node,c.vector FROM finding f CROSS JOIN candidate_root r ON \
                     r.root=f.root JOIN candidate_result c ON c.candidate=r.candidate JOIN node n \
                     ON n.id=c.candidate WHERE n.merged_into IS NULL AND c.vector IS NOT NULL",
                )?;
            }
            NodeKind::Premise => {
                facts.deployment = members("SELECT node FROM premise WHERE scope='deployment'")?;
            }
            NodeKind::Component => {
                facts.paths = counts(
                    "SELECT component,count(DISTINCT path) FROM path_step GROUP BY component",
                )?;
            }
            NodeKind::State => {
                facts.checkable =
                    members("SELECT node FROM state WHERE scope IN ('instance','handed')")?;
                facts.paths =
                    counts("SELECT state,count(DISTINCT path) FROM path_state GROUP BY state")?;
            }
            NodeKind::Path => {}
        }
        Ok(facts)
    }

    /// A row's rank: its status group, then its work (running, owed, exhausted, none), then
    /// what orders it within those.
    fn rank(&self, kind: NodeKind, row: &ShelfRow) -> Rank {
        let id = row.node.id;
        // Higher scores first; none after every score.
        let score = self.scores.get(&id).map_or(i64::MAX, |tenths| -tenths);
        let paths = -self.paths.get(&id).copied().unwrap_or_default();
        let work = if row.last.is_some_and(|task| !task.state.is_terminal()) {
            RowWork::Running
        } else {
            row.owing_rank()
        } as i64;
        match (kind, row.node.status) {
            (NodeKind::Candidate, Some(NodeStatus::Candidate(status))) => {
                let standing = match status {
                    Status::Validated if self.demonstrated.contains(&id) => 0,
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
                };
                [standing, work, score, -id.0]
            }
            (NodeKind::Finding, _) => [score, id.0, 0, 0],
            (NodeKind::Path, Some(NodeStatus::Path(status))) => {
                let standing = match status {
                    PathStatus::Unswept => 0,
                    PathStatus::Swept => 1,
                    PathStatus::Retracted => 2,
                };
                [standing, work, id.0, 0]
            }
            (NodeKind::Flaw, Some(NodeStatus::Flaw(status))) => {
                let standing = match status {
                    FlawStatus::Confirmed => 0,
                    FlawStatus::Suspected => 1,
                    FlawStatus::Refuted => 2,
                };
                [standing, work, score, id.0]
            }
            (NodeKind::Premise, Some(NodeStatus::Premise(status))) => {
                let deployment = self.deployment.contains(&id);
                let standing = match (status, deployment) {
                    (PremiseStatus::Undecided, true) => 0,
                    (PremiseStatus::Undecided, _) => 1,
                    // A decided premise owing its settle again is disputed.
                    (_, _) if work != RowWork::None as i64 => 2,
                    (PremiseStatus::Holds, _) => 3,
                    (PremiseStatus::Fails, _) => 4,
                };
                [standing, work, i64::from(deployment), id.0]
            }
            (NodeKind::Component, status) => {
                let retracted = status == Some(NodeStatus::Record(RecordStatus::Retracted));
                [i64::from(retracted), paths, id.0, 0]
            }
            (NodeKind::State, status) => {
                let standing = match status {
                    Some(NodeStatus::Record(RecordStatus::Retracted)) => 2,
                    _ if self.checkable.contains(&id) => 0,
                    _ => 1,
                };
                [standing, work, paths, id.0]
            }
            _ => [i64::MAX, id.0, 0, 0],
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
    count(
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
            rows(db, sql, params![candidate], |row| {
                Ok(GroupMember {
                    candidate: CandidateId(row.get(0)?),
                    state: enum_column(row, 1)?,
                    severity: optional_enum_column(row, 2)?,
                    confidence: optional_enum_column(row, 3)?,
                })
            })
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
