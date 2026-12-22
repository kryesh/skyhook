//! Tasks: the log of work an agent's job began in one phase, over one or more subjects, each
//! at the basis its phase's work rested on then: the latest event of the phase's `bearing` on
//! it. A task is live while its job is; its work is done once its subject no longer owes the
//! phase.

use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use indexmap::IndexMap;
use libsql::Row;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use skyhook::db::{Db, enum_column, params};
use skyhook_base::enums::Kinds;
use skyhook_base::job::JobId;
use skyhook_display::Direction;
use skyhook_display::config::mode::ModeName;
use skyhook_display::job::JobState;

use crate::store::*;

/// Work to begin: one phase and the subjects it takes, typed by phase.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, JsonSchema, Kinds)]
#[serde(
    tag = "phase",
    content = "subjects",
    rename_all = "snake_case",
    deny_unknown_fields
)]
#[kinds(
    name = Phase,
    doc = " Work the scheduler derives: components owing an inventory look, paths a sweep or a probe,",
    doc = " states a check across calls, premises a settling look, flaws a chain, candidates a review",
    doc = " or a test, and root flaws a report",
    derive(PartialOrd, Ord, Hash, JsonSchema)
)]
// In stage order, which the scheduler walks `Phase::ALL` in.
pub(crate) enum Begin {
    Inventory(Listed<ComponentId, 1>),
    Sweep(Listed<PathId, 1>),
    Probe(Listed<PathId, 1>),
    Check(Listed<StateId, 1>),
    Settle(Listed<PremiseId, 1>),
    Chain(Listed<FlawId, 1>),
    Review(Listed<CandidateId, 1>),
    Test(Listed<CandidateId, 1>),
    /// Root flaws.
    Report(Listed<FlawId, 1>),
}

impl Phase {
    /// The kind of node its work is about.
    pub(crate) const fn subject(self) -> NodeKind {
        match self {
            Self::Inventory => NodeKind::Component,
            Self::Sweep | Self::Probe => NodeKind::Path,
            Self::Check => NodeKind::State,
            Self::Settle => NodeKind::Premise,
            Self::Chain | Self::Report => NodeKind::Flaw,
            Self::Review | Self::Test => NodeKind::Candidate,
        }
    }

    /// Its place in the pipeline: each stage's work feeds the next, so work at an earlier
    /// stage goes first and holds back the later work it touches.
    pub(crate) const fn stage(self) -> u8 {
        match self {
            Self::Inventory | Self::Sweep | Self::Probe | Self::Check => 0,
            Self::Settle | Self::Chain => 1,
            Self::Review => 2,
            Self::Test => 3,
            Self::Report => 4,
        }
    }

    /// The mode that works it.
    pub(crate) fn mode(self) -> ModeName {
        crate::modes::name(match self {
            Self::Inventory => "inventory",
            Self::Sweep => "sweep",
            Self::Probe => "probe",
            Self::Check => "check",
            Self::Settle => "settle",
            Self::Chain => "chain",
            Self::Review => "validate",
            Self::Test => "poc",
            Self::Report => "report",
        })
    }

    /// Whether its entries go out in bundles: one agent takes every ready one of an entry's
    /// bundle, paths and states by state, premises and flaws by the flaws, candidates and named
    /// units linking them, candidates by root group.
    pub(crate) const fn bundled(self) -> bool {
        matches!(
            self,
            Self::Sweep | Self::Check | Self::Settle | Self::Chain | Self::Review
        )
    }
}

/// What `$sql!` writes for `$phase`, given the phase's name.
macro_rules! per_phase {
    ($phase:expr, $sql:ident) => {
        match $phase {
            crate::store::Phase::Inventory => $sql!("inventory"),
            crate::store::Phase::Sweep => $sql!("sweep"),
            crate::store::Phase::Probe => $sql!("probe"),
            crate::store::Phase::Check => $sql!("check"),
            crate::store::Phase::Settle => $sql!("settle"),
            crate::store::Phase::Chain => $sql!("chain"),
            crate::store::Phase::Review => $sql!("review"),
            crate::store::Phase::Test => $sql!("test"),
            crate::store::Phase::Report => $sql!("report"),
        }
    };
}
pub(in crate::store) use per_phase;

impl Begin {
    fn subjects(&self) -> Vec<NodeId> {
        fn nodes<I: Into<NodeId> + Copy>(ids: &[I]) -> Vec<NodeId> {
            ids.iter().map(|id| (*id).into()).collect()
        }
        match self {
            Self::Inventory(ids) => nodes(ids),
            Self::Sweep(ids) | Self::Probe(ids) => nodes(ids),
            Self::Check(ids) => nodes(ids),
            Self::Settle(ids) => nodes(ids),
            Self::Chain(ids) | Self::Report(ids) => nodes(ids),
            Self::Review(ids) | Self::Test(ids) => nodes(ids),
        }
    }
}

/// The live node `id` names, of `phase`'s subject kind, with what `phase`'s work on it rests
/// on now.
fn basis(db: &Db, phase: Phase, id: NodeId) -> Result<(NodeId, EventId)> {
    let (node, kind, basis) = optional(
        db,
        crate::store::ledger::bearing::lookup(phase),
        params![id],
        |row| {
            Ok((
                NodeId(row.get(0)?),
                enum_column::<NodeKind>(row, 1)?,
                EventId(row.get(2)?),
            ))
        },
    )?
    .ok_or(Error::NotFound {
        record: Record::Node(Some(phase.subject())),
        id: Some(id.0),
    })?;
    if kind != phase.subject() {
        return Err(Error::WrongKind {
            id,
            expected: phase.subject(),
            found: kind,
        });
    }
    Ok((node, basis))
}

/// One begun task as the log shows it: its phase and subjects, and its job's state and times.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, JsonSchema)]
pub(crate) struct Task {
    pub(crate) id: TaskId,
    pub(crate) phase: Phase,
    pub(crate) subjects: Vec<NodeId>,
    pub(crate) state: JobState,
    pub(crate) began: DateTime<Utc>,
    pub(crate) ended: Option<DateTime<Utc>>,
}

impl Keyed for Task {
    fn key(&self) -> i64 {
        self.id.0
    }
}

/// A listed task with the first non-blank line of its job's brief.
#[derive(Clone, Debug)]
pub(crate) struct ListedTask {
    pub(crate) task: Task,
    pub(crate) brief: Option<String>,
}

/// A task with its brief, its child's reply, and what its child recorded.
#[derive(Clone, Debug, Serialize, JsonSchema)]
pub(crate) struct TaskDetail {
    #[serde(flatten)]
    pub(crate) task: Task,
    pub(crate) job: JobId,
    /// The prompt the task's job was launched with.
    pub(crate) brief: Option<String>,
    /// Its child's latest reply; none until it replies.
    pub(crate) reply: Option<String>,
    /// The first events its child's agent recorded, oldest first, as many as asked for.
    pub(crate) events: Vec<Event>,
    /// Its child recorded more events than these.
    pub(crate) more: bool,
}

/// Tasks decoded by [`task_row`] without their subjects, followed by their job ids.
macro_rules! task_select {
    (order $by:literal) => {
        task_select!(concat!("ORDER BY j.terminal,", $by))
    };
    ($clause:expr) => {
        concat!(
            "SELECT t.id,j.state,e.at,j.ended_millis,t.phase,t.job FROM task t JOIN job_status j \
             ON j.job=t.job JOIN event e ON e.id=t.began ",
            $clause
        )
    };
}

fn task_row(row: &Row) -> Result<Task> {
    Ok(Task {
        id: TaskId(row.get(0)?),
        phase: enum_column(row, 4)?,
        subjects: Vec::new(),
        state: enum_column(row, 1)?,
        began: time(row.get(2)?)?,
        ended: row.get::<Option<i64>>(3)?.map(time).transpose()?,
    })
}

fn task_with_job(row: &Row) -> Result<(Task, i64)> {
    Ok((task_row(row)?, row.get(5)?))
}

/// Each subject of a live task, a merged one as the node it was merged into, as `task`, `phase`,
/// `node` and `began` rows: driven by the journal's live jobs, read down their index, never by the
/// task log's history, whatever statistics the planner lacks. The node keeps an integer's
/// affinity, so that a relation of these rows is sought by phase and node.
macro_rules! live {
    () => {
        "SELECT t.id AS task,tn.phase,CAST(coalesce(n.merged_into,n.id) AS INTEGER) AS node,\
         t.began FROM job_status j CROSS JOIN task t ON t.job=j.job JOIN task_node tn ON \
         tn.task=t.id JOIN node n ON n.id=tn.node WHERE NOT j.terminal"
    };
}
pub(in crate::store) use live;

/// The latest `$limit` tasks of node `$n`, or of a node merged into it, newest first, as `task`
/// rows: the newest of its own and of those merged into it, each read down its index, a task
/// on several merged nodes counted once.
macro_rules! newest_tasks {
    ($n:expr, $limit:expr) => {
        concat!(
            "SELECT task FROM (SELECT task FROM task_node WHERE node=",
            $n,
            " ORDER BY task DESC LIMIT ",
            $limit,
            ") UNION SELECT task FROM (SELECT DISTINCT tn.task FROM node m JOIN task_node tn ON \
             tn.node=m.id WHERE m.merged_into=",
            $n,
            " ORDER BY tn.task DESC LIMIT ",
            $limit,
            ") ORDER BY task DESC LIMIT ",
            $limit
        )
    };
}
pub(in crate::store) use newest_tasks;

/// The latest five tasks of node `?1`, or of a node merged into it, newest first: as many as a
/// node view names.
const OF_NODE: &str = newest_tasks!("?1", "5");

/// The latest tasks of node `node`, or of a node merged into it, newest first.
pub(in crate::store) fn of_node(db: &Db, node: NodeId) -> Result<Vec<TaskId>> {
    rows(db, OF_NODE, params![node], |row| Ok(TaskId(row.get(0)?)))
}

/// `tasks` with their subjects.
fn with_subjects(db: &Db, mut tasks: Vec<Task>) -> Result<Vec<Task>> {
    let ids: Vec<i64> = tasks.iter().map(|task| task.id.0).collect();
    let mut subjects = BTreeMap::<i64, Vec<NodeId>>::new();
    for (task, node) in rows(
        db,
        "SELECT tn.task,tn.node FROM json_each(?1) j JOIN task_node tn ON tn.task=j.value ORDER \
         BY tn.task,tn.node",
        params![json_list(&ids)?],
        |row| Ok((row.get::<i64>(0)?, NodeId(row.get(1)?))),
    )? {
        subjects.entry(task).or_default().push(node);
    }
    for task in &mut tasks {
        task.subjects = subjects.remove(&task.id.0).unwrap_or_default();
    }
    Ok(tasks)
}

/// A journal job id as the store holds it.
pub(in crate::store) fn journal_job(id: i64) -> Result<JobId> {
    JobId::new(id as u64).map_err(|_| corrupt("invalid job id").into())
}

/// A begun task, with the run's scope, what changed of its subjects' work since each was last
/// worked in its phase, and the results proposed for it to decide.
#[derive(Clone, Debug, PartialEq, Serialize, JsonSchema)]
pub(crate) struct Begun {
    pub(crate) task: TaskId,
    pub(crate) scope: Scope,
    /// For each subject a task of this phase worked before, the events bearing on its work
    /// since that task's basis; nothing on a first visit.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    #[schemars(transform = skyhook_tools::schema::Absence::List)]
    pub(crate) changes: Vec<SubjectChanges>,
    /// Each subject's result recorded outside this phase's work that differs from its standing
    /// one, which this work decides.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    #[schemars(transform = skyhook_tools::schema::Absence::List)]
    pub(crate) proposals: Vec<SubjectProposal>,
    /// For each state a check begins on, the decided premises of the flaws leaving it wrong,
    /// which what the check finds may contradict.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    #[schemars(transform = skyhook_tools::schema::Absence::List)]
    pub(crate) premises: Vec<SubjectPremises>,
    /// For each component whose look stands, the files and interfaces given to it since, which
    /// with `changes` and `leftover` are what owes the look again.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    #[schemars(transform = skyhook_tools::schema::Absence::List)]
    pub(crate) owned: Vec<SubjectOwned>,
    /// For each component a look begins on, the input states at its locations no path reads and
    /// the one-step paths recorded or changed since its look.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    #[schemars(transform = skyhook_tools::schema::Absence::List)]
    pub(crate) leftover: Vec<SubjectLeftover>,
}

#[derive(Clone, Debug, PartialEq, Serialize, JsonSchema)]
pub(crate) struct SubjectPremises {
    pub(crate) node: NodeId,
    pub(crate) premises: Vec<DecidedPremise>,
}

/// A subject's proposed result.
#[derive(Clone, Debug, PartialEq, Serialize, JsonSchema)]
pub(crate) struct SubjectProposal {
    pub(crate) node: NodeId,
    pub(crate) proposal: Proposal<Proposed>,
}

/// The live task of phase `?2` holding live node `?3` that the agent of journal row `?1`, or the
/// nearest agent above it, began: one try of it, which work beneath it continues. A task is live
/// while its job is; one that ended holds nothing, so work beneath it is a try of its own.
const HELD: &str = concat!(
    crate::store::ledger::events::line!("?1"),
    " SELECT t.id FROM line l JOIN agent a ON a.id=l.agent JOIN task t ON t.job=a.owner_job AND \
     t.phase=?2 JOIN job_status j ON j.job=t.job AND NOT j.terminal JOIN task_node tn ON \
     tn.task=t.id JOIN node n ON n.id=tn.node WHERE coalesce(n.merged_into,n.id)=?3 ORDER BY \
     l.depth LIMIT 1"
);

impl Store {
    /// Begin `work` as the task of `actor`'s job, each subject at the basis its phase's work
    /// rests on now, with what changed for each since the basis of
    /// its previous task in the phase, on it or on a node merged into it, and for a look what
    /// its component was given since its standing look and what is left over at it. A merged
    /// subject is begun as the node it was merged into. A subject a task of the phase already
    /// holds, `actor`'s own or one above it, is that task's: it is not begun again, and only the
    /// others are begun, as a new task, which the result names; with none to begin, the begin
    /// records nothing and names the nearest task holding its first subject.
    pub(crate) fn begin(&self, actor: &AgentId, work: &Begin) -> Result<Begun> {
        let subjects = work.subjects();
        let phase = work.kind();
        let session = self.id();
        self.write(|db| {
            let agent = agent_row(db, actor)?;
            let (mut bases, mut held) = (Vec::<(NodeId, EventId)>::new(), None);
            let mut seen = IndexMap::with_capacity(subjects.len());
            for id in subjects {
                let (node, basis) = basis(db, phase, id)?;
                if seen.insert(node, basis).is_some() {
                    continue;
                }
                let holder = optional(db, HELD, params![agent, phase, node], |row| {
                    Ok(TaskId(row.get(0)?))
                })?;
                match holder {
                    Some(task) => held = held.or(Some(task)),
                    None => bases.push((node, basis)),
                }
            }
            let job = optional(
                db,
                "SELECT owner_job FROM agent WHERE id=?1 AND owner_job IS NOT NULL",
                params![agent],
                |row| Ok(row.get::<i64>(0)?),
            )?
            .ok_or(Error::TaskNeedsJob)?;
            let (mut changed, mut proposals) = (Vec::new(), Vec::new());
            let mut read = crate::store::work::changes::Read::default();
            let (mut premises, mut owned, mut leftover) = (Vec::new(), Vec::new(), Vec::new());
            for (node, basis) in &seen {
                if phase == Phase::Inventory {
                    owned.extend(queues::owned(db, *node)?);
                    leftover.extend(queues::leftover(db, *node)?);
                }
                if phase == Phase::Check {
                    let decided = reads::decided_premises(db, *node)?;
                    if !decided.is_empty() {
                        premises.push(SubjectPremises {
                            node: *node,
                            premises: decided,
                        });
                    }
                }
                for proposal in reads::proposed(db, session, phase, *node)? {
                    proposals.push(SubjectProposal {
                        node: *node,
                        proposal,
                    });
                }
                let previous = stored(
                    db,
                    "SELECT max((SELECT max(tn.basis) FROM task_node tn WHERE tn.phase=?1 AND \
                     tn.node=m.id)) FROM node m WHERE m.id=?2 OR m.merged_into=?2",
                    params![phase, *node],
                    |row| Ok(row.get::<Option<i64>>(0)?.map(EventId)),
                )?;
                // No event of its bearing is newer than the basis its work rests on now.
                if let Some(previous) = previous.filter(|previous| basis > previous) {
                    let events = crate::store::work::changes::noticed(db, phase, *node, previous)?;
                    changed.extend(read.digest(db, phase, *node, &events)?);
                }
            }
            let begun = |task| {
                Ok(Begun {
                    task,
                    scope: scope::scope(db)?,
                    changes: changed,
                    proposals,
                    premises,
                    owned,
                    leftover,
                })
            };
            if let (true, Some(task)) = (bases.is_empty(), held) {
                return begun(task);
            }
            audit(db, actor, EventKind::Began, None, |event| {
                let task = TaskId(db.insert(
                    "INSERT INTO task(job,phase,began) VALUES (?1,?2,?3)",
                    params![job, phase, event],
                )?);
                let mut marks = Marks::default();
                for (node, basis) in bases {
                    db.execute(
                        "INSERT INTO task_node(task,phase,node,kind,basis) VALUES (?1,?2,?3,?4,?5)",
                        params![task, phase, node, phase.subject(), basis],
                    )?;
                    if phase == Phase::Report {
                        crate::store::ledger::bearing::record_scenarios(db, event, node)?;
                    }
                    marks.mark(node, EventEffect::Concerns);
                }
                Ok((begun(task)?, marks))
            })
        })
    }

    /// The first `limit` tasks, those whose job is live before those whose job ended, each
    /// part in `order`, the newest first where it names none, with a line of each brief.
    pub(crate) fn tasks(
        &self,
        order: Option<(TaskOrder, Direction)>,
        limit: usize,
    ) -> Result<Vec<ListedTask>> {
        self.read(|db| {
            let sql = match order.unwrap_or((TaskOrder::Id, Direction::Descending)) {
                (TaskOrder::Id, Direction::Ascending) => task_select!(order "t.id"),
                (TaskOrder::Id, Direction::Descending) => task_select!(order "t.id DESC"),
                (TaskOrder::Status, Direction::Ascending) => task_select!(order "j.state,t.id"),
                (TaskOrder::Status, Direction::Descending) => {
                    task_select!(order "j.state DESC,t.id DESC")
                }
                (TaskOrder::When, Direction::Ascending) => {
                    task_select!(order "coalesce(j.ended_millis,e.at),t.id")
                }
                (TaskOrder::When, Direction::Descending) => {
                    task_select!(order "coalesce(j.ended_millis,e.at) DESC,t.id DESC")
                }
            };
            let (tasks, jobs): (Vec<_>, Vec<_>) = first_rows(db, sql, Vec::new(), limit, |row| {
                let (task, job) = task_with_job(row)?;
                Ok((task, journal_job(job)?))
            })?
            .into_iter()
            .unzip();
            let tasks = with_subjects(db, tasks)?;
            let briefs = skyhook::session::agent_job_briefs(db, &jobs, |brief| {
                brief
                    .lines()
                    .find(|line| !line.trim().is_empty())
                    .map(str::to_owned)
            })?;
            Ok(tasks
                .into_iter()
                .zip(briefs)
                .map(|(task, brief)| ListedTask {
                    task,
                    brief: brief.flatten(),
                })
                .collect())
        })
    }

    /// A page of tasks, oldest first.
    pub(crate) fn task_page(&self, page: Page) -> Result<Listing<Task>> {
        self.read(|db| {
            let tasks = first_rows(
                db,
                task_select!("WHERE t.id>?1 ORDER BY t.id"),
                params![page.after],
                page.limit(),
                task_row,
            )?;
            Ok(Listing::keyset(with_subjects(db, tasks)?, page))
        })
    }

    /// The task with its brief, its child's reply, and the first `limit` events its child
    /// recorded.
    pub(crate) fn task(&self, id: TaskId, limit: usize) -> Result<TaskDetail> {
        let session = self.id();
        let (task, job, mut events) = self.read(|db| {
            let (task, job) = optional(
                db,
                task_select!("WHERE t.id=?1"),
                params![id],
                task_with_job,
            )?
            .ok_or(Error::NotFound {
                record: Record::Task,
                id: Some(id.0),
            })?;
            let task = with_subjects(db, vec![task])?.remove(0);
            let events =
                crate::store::ledger::events::of_job(db, session, job, limit.saturating_add(1))?;
            Ok((task, job, events))
        })?;
        let more = events.len() > limit;
        events.truncate(limit);
        let job = journal_job(job)?;
        let texts = self.0.agent_job_texts(job)?;
        Ok(TaskDetail {
            task,
            job,
            brief: texts.as_ref().map(|texts| texts.prompt.clone()),
            reply: texts.and_then(|texts| texts.reply),
            events,
            more,
        })
    }

    /// Where the tasks' jobs stand, which the research generation does not follow.
    pub(crate) fn task_jobs(&self) -> Result<TaskJobs> {
        self.read(|db| {
            Ok(TaskJobs {
                // Seek backwards from the newest finish, probing task_job only for that
                // suffix. Cap the search at one journal entry per task (ids are append-only)
                // before falling back to per-task seeks: unrelated jobs can run arbitrarily
                // long, even before the first task ends.
                finished: stored(
                    db,
                    "SELECT coalesce(\
                       (SELECT max(f.entry) FROM job_finish f WHERE f.entry > \
                          (SELECT max(entry) FROM job_finish) - (SELECT max(id) FROM task) \
                        AND EXISTS (SELECT 1 FROM task WHERE job=f.job)),\
                       (SELECT max((SELECT max(entry) FROM job_finish WHERE job=t.job)) FROM task t))",
                    Vec::new(),
                    |row| Ok(row.get(0)?),
                )?,
                live: rows(
                    db,
                    "SELECT t.id,j.state FROM job_status j CROSS JOIN task t ON t.job=j.job WHERE \
                     NOT j.terminal ORDER BY t.id",
                    Vec::new(),
                    |row| Ok((TaskId(row.get(0)?), enum_column(row, 1)?)),
                )?,
            })
        })
    }
}

/// What a section's tasks are ordered by.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TaskOrder {
    Id,
    Status,
    /// When a live task began, or an ended one ended.
    When,
}

/// Where the tasks' jobs stand, which moves only as a task's job ends or its live state changes,
/// whatever other jobs do. A terminal job holds the state its latest finish recorded, so the
/// newest finish of any task's job moves at every end, a restarted job's included; a live job's
/// state is read whole.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct TaskJobs {
    /// The journal entry of the latest finish of a task's job.
    finished: Option<i64>,
    /// Each task whose job is live, by its job's state.
    live: Vec<(TaskId, JobState)>,
}

#[cfg(test)]
mod tests {
    use std::assert_matches;

    use skyhook_display::job::JobState;

    use super::*;
    use crate::store::tests::{
        HIGH, NONE, assess, begun, child_agent, child_of, end_job, fixture, last_event, premise,
        review_at, scenario, state, text, within,
    };

    /// `begin` logs each subject at the latest event its phase reads, a merged one as the node
    /// it was merged into, and the log lists the task with its job's state, brief and what its
    /// child recorded. A subject of another kind, or an actor without a job, begins nothing.
    #[test]
    fn begin_logs_subjects_at_their_phases_bases() {
        let (_session, store, actor) = fixture();
        let (first, second) = (scenario(&store, &actor, "a"), scenario(&store, &actor, "b"));
        let created = last_event(&store);
        assess(&store, second.candidate, HIGH);
        let merge = Merge {
            node: first.candidate.into(),
            into: second.candidate.into(),
            note: text("same"),
        };
        store.merge(&actor, &merge).unwrap();
        let merged = last_event(&store);
        assert_matches!(
            store.begin(&actor, &Begin::Review(Listed::of([second.candidate]))),
            Err(Error::TaskNeedsJob)
        );
        let wrong = Begin::Review(Listed::of([CandidateId(second.flaw.0)]));
        let (child, _) = child_agent(&store, JobState::Running);
        assert_matches!(
            store.begin(&child, &wrong),
            Err(Error::WrongKind {
                expected: NodeKind::Candidate,
                found: NodeKind::Flaw,
                ..
            })
        );
        let work = Begin::Review(Listed::of([first.candidate, second.candidate]));
        let (_, job, task) = begun(&store, &work);
        let brief = "\u{2002}\r\n  brief  \r\nmore";
        store
            .write(|db| {
                db.execute(
                    "UPDATE job SET arguments=json_object('prompt',?2) WHERE id=?1",
                    params![job, brief],
                )?;
                Ok(())
            })
            .unwrap();
        let bases = store
            .read(|db| {
                rows(
                    db,
                    "SELECT node,basis FROM task_node WHERE task=?1",
                    params![task],
                    |row| Ok((NodeId(row.get(0)?), EventId(row.get(1)?))),
                )
            })
            .unwrap();
        assert_eq!(bases, [(second.candidate.into(), merged)]);
        assert!(created < merged);

        let tasks = store.tasks(None, 10).unwrap();
        assert_eq!(tasks[0].brief.as_deref(), Some("  brief  "));
        let task0 = &tasks[0].task;
        assert_eq!(
            (task0.id, task0.phase, &task0.subjects[..], task0.state),
            (
                task,
                Phase::Review,
                &[NodeId::from(second.candidate)][..],
                JobState::Running
            )
        );
        let detail = store.task(task, 10).unwrap();
        assert_eq!(detail.brief.as_deref(), Some(brief));
        assert_eq!(
            detail
                .events
                .iter()
                .map(|event| event.kind)
                .collect::<Vec<_>>(),
            [EventKind::Began]
        );
        assert!(!detail.more && store.task(task, 0).unwrap().more);
    }

    /// `begin` names, per subject, what bore on its work since its previous task's basis in the
    /// phase, with each event's note, but nothing for a subject on its first visit: a reopened
    /// settle learns what it rests on failed.
    #[test]
    fn begin_reports_what_changed_since_the_last_visit() {
        let (_session, store, actor) = fixture();
        let scenario = scenario(&store, &actor, "decoder");
        let [parent, sub] = [(); 2].map(|_| premise(&store, &actor, PremiseScope::Code));
        let links = [
            Edge::FlawPremise {
                flaw: scenario.flaw,
                premise: parent,
            },
            Edge::PremiseBasis {
                premise: parent,
                rests_on: sub,
            },
        ];
        store.relink(&actor, &links, &[]).unwrap();
        let (settler, job) = child_agent(&store, JobState::Running);
        let first = store
            .begin(&settler, &Begin::Settle(Listed::of([parent])))
            .unwrap();
        assert!(first.changes.is_empty(), "a first visit");
        let holds = StatusChange::Premise {
            id: parent,
            status: PremiseStatus::Holds,
        };
        store.set_status(&settler, holds, &text("drained")).unwrap();
        end_job(&store, job);
        within(&store, &Begin::Settle(Listed::of([sub])), |settler| {
            let fails = StatusChange::Premise {
                id: sub,
                status: PremiseStatus::Fails,
            };
            store
                .set_status(settler, fails, &text("one exit keeps input"))
                .unwrap();
        });
        let failed = last_event(&store);

        let (settler, _) = child_agent(&store, JobState::Running);
        let again = store
            .begin(&settler, &Begin::Settle(Listed::of([parent, sub])))
            .unwrap();
        assert_eq!(
            (again.changes.iter())
                .map(|subject| {
                    let notes = (subject.recent.iter())
                        .map(|notice| (notice.id, notice.note.as_deref()))
                        .collect();
                    (subject.node, notes)
                })
                .collect::<Vec<(NodeId, Vec<_>)>>(),
            [(parent.into(), vec![(failed, Some("one exit keeps input"))])]
        );
    }

    /// A subject a live task of its phase holds, begun by the same agent or one beneath it, is
    /// that task's: the begin returns it, recording nothing, with what changed since it began, and
    /// the work stays one try. A subject none holds, or only an ended task, is begun as a task of
    /// its own.
    #[test]
    fn a_begin_within_a_held_task_returns_it() {
        let (_session, store, actor) = fixture();
        let scenario = scenario(&store, &actor, "decoder");
        let [held, apart] = [(); 2].map(|_| premise(&store, &actor, PremiseScope::Code));
        let relied = Edge::FlawPremise {
            flaw: scenario.flaw,
            premise: held,
        };
        store.relink(&actor, &[relied], &[]).unwrap();
        let work = Begin::Settle(Listed::of([held]));
        let (settler, job) = child_agent(&store, JobState::Running);
        let task = store.begin(&settler, &work).unwrap().task;
        let began = last_event(&store);
        assert_eq!(store.begin(&settler, &work).unwrap().task, task);
        let (helper, nested) = child_of(&store, &settler, JobState::Running);
        assert_eq!(store.begin(&helper, &work).unwrap().task, task);
        assert_eq!(
            last_event(&store),
            began,
            "begun again, nothing is recorded"
        );
        let both = Begin::Settle(Listed::of([held, apart]));
        let own = store.begin(&helper, &both).unwrap().task;
        assert_eq!(store.task(own, 0).unwrap().task.subjects, [apart.into()]);
        for job in [nested, job] {
            end_job(&store, job);
        }
        assert_eq!(
            crate::store::work::queues::tests::queued(&store, Phase::Settle),
            [NodeId::from(held)],
            "one try"
        );
        let (outlived, _) = child_of(&store, &settler, JobState::Running);
        let own = store.begin(&outlived, &work).unwrap().task;
        assert!(own != task, "beneath an ended task");

        let (settler, _) = child_agent(&store, JobState::Running);
        let task = store.begin(&settler, &work).unwrap().task;
        let edit = PremiseEdit {
            id: held,
            title: None,
            body: Some(text("checked before every copy")),
            scope: None,
            location: None,
        };
        (store.upsert(&actor, &Upsert::Edit(NodeEdit::Premise(edit)))).unwrap();
        let edited = last_event(&store);
        let again = store.begin(&settler, &work).unwrap();
        let changes: Vec<(NodeId, Vec<EventId>)> = (again.changes.iter())
            .map(|subject| (subject.node, subject.recent.iter().map(|n| n.id).collect()))
            .collect();
        assert_eq!(
            (again.task, changes),
            (task, vec![(held.into(), vec![edited])])
        );
    }

    /// A check begins with the decided premises of the flaws leaving its state wrong, each with
    /// the settle task deciding it and its evidence, as the state's view lists them; an
    /// undecided one is not listed.
    #[test]
    fn a_check_begins_with_the_decided_premises_it_may_contradict() {
        let (_session, store, actor) = fixture();
        let scenario = scenario(&store, &actor, "decoder");
        let window = state(&store, &actor, NewState::Instance);
        let [decided, open] = [(); 2].map(|_| premise(&store, &actor, PremiseScope::Code));
        let mut links = vec![Edge::FlawState {
            flaw: scenario.flaw,
            state: window,
        }];
        links.extend([decided, open].map(|premise| Edge::FlawPremise {
            flaw: scenario.flaw,
            premise,
        }));
        store.relink(&actor, &links, &[]).unwrap();
        let settle = within(&store, &Begin::Settle(Listed::of([decided])), |settler| {
            let holds = StatusChange::Premise {
                id: decided,
                status: PremiseStatus::Holds,
            };
            store.set_status(settler, holds, &text("traced")).unwrap();
            store.tasks(None, 1).unwrap()[0].task.id
        });
        let support = NewEvidence {
            location: None,
            environment: None,
            stance: Stance::Supports,
            note: text("every caller checks it"),
        };
        store.evidence(&actor, decided.into(), &[support]).unwrap();
        let (checker, _) = child_agent(&store, JobState::Running);
        let begun = store
            .begin(&checker, &Begin::Check(Listed::of([window])))
            .unwrap();
        let [listed] = &begun.premises[..] else {
            panic!("one state's premises")
        };
        let [premise] = &listed.premises[..] else {
            panic!("the decided premise alone")
        };
        assert_eq!(
            (premise.premise.id, premise.premise.status, premise.task),
            (decided, PremiseStatus::Holds, Some(settle))
        );
        assert_eq!(premise.evidence, 1);
        let NodeView::State(view) = store.node(window.into()).unwrap() else {
            panic!("a state")
        };
        assert_eq!(view.premises, listed.premises);
    }

    /// A subject's previous visit counts a task on a node merged into it: the survivor's first
    /// task learns what changed since, its own creation and the merge.
    #[test]
    fn begin_reports_what_changed_since_a_merged_nodes_visit() {
        let (_session, store, actor) = fixture();
        let merged = premise(&store, &actor, PremiseScope::Code);
        begun(&store, &Begin::Settle(Listed::of([merged])));
        let kept = premise(&store, &actor, PremiseScope::Code);
        let created = last_event(&store);
        let merge = Merge {
            node: merged.into(),
            into: kept.into(),
            note: text("same"),
        };
        store.merge(&actor, &merge).unwrap();
        let folded = last_event(&store);
        let (settler, _) = child_agent(&store, JobState::Running);
        let again = store
            .begin(&settler, &Begin::Settle(Listed::of([kept])))
            .unwrap();
        assert_eq!(
            (again.changes.iter())
                .map(|subject| {
                    let events = subject.recent.iter().map(|notice| notice.id).collect();
                    (subject.node, events)
                })
                .collect::<Vec<(NodeId, Vec<EventId>)>>(),
            [(kept.into(), vec![created, folded])]
        );
    }

    /// A node's latest tasks count a task once however many of the nodes merged into it it
    /// began on. Its view lists them newest first, and a node merged into it lists only its own.
    #[test]
    fn a_nodes_latest_tasks_count_each_task_once() {
        let (_session, store, actor) = fixture();
        let [a, b, c] = [(); 3].map(|_| premise(&store, &actor, PremiseScope::Code));
        let mut tasks: Vec<TaskId> = (0..4)
            .map(|_| begun(&store, &Begin::Settle(Listed::of([a]))).2)
            .collect();
        tasks.push(begun(&store, &Begin::Settle(Listed::of([a, b]))).2);
        for premise in [a, b] {
            let merge = Merge {
                node: premise.into(),
                into: c.into(),
                note: text("same"),
            };
            store.merge(&actor, &merge).unwrap();
        }
        tasks.reverse();
        assert_eq!(store.read(|db| of_node(db, c.into())).unwrap(), tasks);
        let listed = |id: PremiseId| store.node(id.into()).unwrap().head().tasks.clone();
        assert_eq!(listed(c), tasks);
        assert_eq!(listed(b), [tasks[0]]);
    }

    /// A review begins with every result recorded outside reviews that it decides: an
    /// assessment and a verdict proposed together are both listed.
    #[test]
    fn a_review_begins_with_its_assessment_and_verdict_proposals() {
        let (_session, store, actor) = fixture();
        let id = scenario(&store, &actor, "decoder").candidate;
        review_at(&store, id, HIGH, Verdict::Validated);
        (store.assess(&actor, id, NONE.parse().unwrap(), &text("no impact"))).unwrap();
        (store.verdict(&actor, id, Verdict::Disproved, &text("refuted"))).unwrap();
        let (reviewer, _) = child_agent(&store, JobState::Running);
        let begun = store
            .begin(&reviewer, &Begin::Review(Listed::of([id])))
            .unwrap();
        assert_matches!(
            (begun.proposals.iter())
                .map(|subject| (subject.node, &subject.proposal.value))
                .collect::<Vec<_>>()[..],
            [
                (a, Proposed::Assessment(Scored { vector, .. })),
                (b, Proposed::Verdict(Verdict::Disproved)),
            ] if a == id.into() && b == id.into() && vector == NONE
        );
    }

    /// Where the tasks' jobs stand moves as a live task's job changes state, and as an ended
    /// one's job runs again.
    #[test]
    fn task_jobs_follow_a_live_tasks_state() {
        let (_session, store, actor) = fixture();
        let path = scenario(&store, &actor, "decoder").path;
        let (_, job, _) = begun(&store, &Begin::Sweep(Listed::of([path])));
        let running = store.task_jobs().unwrap();
        crate::store::tests::job_state(&store, job, JobState::WaitingInput);
        let waiting = store.task_jobs().unwrap();
        assert!(waiting != running);
        let finish = |job| {
            end_job(&store, job);
            store.write(|db| {
                let seq = db.insert(
                    "INSERT INTO entry(agent,agent_ordinal,created_millis,kind) \
                     SELECT j.agent,(SELECT max(agent_ordinal)+1 FROM entry WHERE agent=j.agent),0,?2 \
                     FROM job j WHERE j.id=?1",
                    params![job, skyhook_display::session::EntryKind::JobFinished],
                )?;
                db.execute(
                    "INSERT INTO job_finish(entry,job,state) VALUES (?1,?2,?3)",
                    params![seq, job, JobState::Completed.as_str()],
                )?;
                Ok(seq)
            }).unwrap()
        };
        let first = finish(job);
        let ended = store.task_jobs().unwrap();
        assert_eq!(ended.finished, Some(first));
        let (_, unrelated) = child_agent(&store, JobState::Running);
        finish(unrelated);
        assert!(store.task_jobs().unwrap() == ended);
        crate::store::tests::job_state(&store, job, JobState::Running);
        assert!(store.task_jobs().unwrap() != ended);
        let second = finish(job);
        assert_eq!(store.task_jobs().unwrap().finished, Some(second));
    }
}
