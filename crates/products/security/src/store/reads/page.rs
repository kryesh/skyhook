//! The run as the orchestrator's host state and the Research page read it: its facts, what it
//! holds and its open tests.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

use skyhook::db::Db;

use crate::store::work::synthesis::{counts, summary, unreached};
use crate::store::*;

/// The run's work, read without the details the synthesis gives: what the orchestrator steers
/// by and the Research page draws.
#[derive(Clone, Debug)]
pub(crate) struct Summary {
    /// Per phase, the subjects owing it with no task of it live, in node id order. One read
    /// serves the counts and what each of the Research page's rows owes.
    pub(in crate::store) owed: BTreeMap<Phase, Vec<(NodeId, bool)>>,
    /// Per phase, the subjects of live tasks.
    pub(in crate::store) running: BTreeMap<Phase, Vec<NodeId>>,
    /// Deployment premises for the user to answer.
    pub(crate) asked: Vec<Asked>,
    /// Interfaces unswept paths wait on.
    pub(crate) uncovered: u64,
    /// Unswept paths waiting on one of those interfaces.
    pub(crate) waiting: u64,
}

impl Summary {
    pub(in crate::store) fn running_subjects(db: &Db) -> Result<BTreeMap<Phase, Vec<NodeId>>> {
        let mut running = BTreeMap::<Phase, Vec<NodeId>>::new();
        for (phase, node) in queues::live_subjects(db)? {
            running.entry(phase).or_default().push(node);
        }
        Ok(running)
    }

    /// Only the live subjects can change between research writes. A phase excludes its own;
    /// test also checks whether a blocking premise's settle is exhausted. Readiness of other
    /// work matters to starting tasks, not to what the summary says is owed.
    fn refresh(&self, db: &Db) -> Result<Self> {
        let running = Self::running_subjects(db)?;
        let changed = |phase| self.running.get(&phase) != running.get(&phase);
        let mut next = self.clone();
        for phase in Phase::ALL {
            if changed(phase) || (phase == Phase::Test && changed(Phase::Settle)) {
                next.owed.insert(phase, queues::summary(db, phase)?);
            }
        }
        next.running = running;
        Ok(next)
    }

    /// The subjects owing `phase` that may still start.
    pub(crate) fn owed(&self, phase: Phase) -> u64 {
        self.owed.get(&phase).map_or(0, |owed| {
            owed.iter().filter(|(_, exhausted)| !exhausted).count() as u64
        })
    }

    pub(crate) fn running(&self, phase: Phase) -> u64 {
        self.running
            .get(&phase)
            .map_or(0, |nodes| nodes.len() as u64)
    }

    /// The subjects exhausted while they owe `phase`.
    pub(crate) fn exhausted(&self, phase: Phase) -> u64 {
        self.owed
            .get(&phase)
            .map_or(0, |owed| owed.len() as u64 - self.owed(phase))
    }

    /// Look up just the rows on the shelf, in phase order.
    pub(super) fn fill_owing(&self, kind: NodeKind, rows: &mut [ShelfRow]) {
        for (&phase, owed) in &self.owed {
            if phase.subject() != kind || owed.is_empty() {
                continue;
            }
            for row in rows.iter_mut() {
                if let Ok(index) = owed.binary_search_by_key(&row.node.id, |&(node, _)| node) {
                    row.owing.push(Owing {
                        phase,
                        exhausted: owed[index].1,
                    });
                }
            }
        }
    }

    /// Distinct `kind` nodes owing some phase that may still start, or `None` for a kind
    /// no phase owes work on.
    pub(crate) fn owing(&self, kind: NodeKind) -> Option<u64> {
        let mut phases = (Phase::ALL.into_iter())
            .filter(|phase| phase.subject() == kind)
            .peekable();
        phases.peek()?;
        let owed = phases.filter_map(|phase| self.owed.get(&phase)).flatten();
        let nodes = owed
            .filter(|(_, exhausted)| !exhausted)
            .map(|(node, _)| node);
        Some(nodes.collect::<BTreeSet<_>>().len() as u64)
    }

    /// Where the work stands, part by part, each left out while it is empty, e.g.
    /// `[("owed", "3 sweep, 2 settle"), ("running", "4"), ("exhausted", "1 chain")]`.
    pub(crate) fn parts(&self) -> Vec<(&'static str, String)> {
        let phases = |count: fn(&Self, Phase) -> u64| {
            let counts = (self.owed.keys())
                .map(|phase| (phase, count(self, *phase)))
                .filter(|(_, count)| *count > 0)
                .map(|(phase, count)| format!("{count} {phase}"));
            counts.collect::<Vec<_>>().join(", ")
        };
        let running = self.running.values().map(Vec::len).sum::<usize>() as u64;
        let number = |count: u64| match count {
            0 => String::new(),
            count => count.to_string(),
        };
        let parts = [
            ("owed", phases(Self::owed)),
            ("running", number(running)),
            ("exhausted", phases(Self::exhausted)),
            ("asked", number(self.asked.len() as u64)),
            ("uncovered", number(self.uncovered)),
        ];
        Vec::from_iter(parts.into_iter().filter(|(_, value)| !value.is_empty()))
    }

    /// The parts in one line, e.g. `owed: 3 sweep, 2 settle; running: 4; exhausted: 1 chain`.
    pub(crate) fn line(&self) -> String {
        let parts = self.parts();
        if parts.is_empty() {
            return "nothing owed".to_owned();
        }
        let parts = parts
            .iter()
            .map(|(label, value)| format!("{label}: {value}"));
        parts.collect::<Vec<_>>().join("; ")
    }
}

/// What the run holds, by kind and standing, merged and retracted nodes aside.
#[derive(Clone, Debug)]
pub(crate) struct Coverage {
    /// States subject to checking, with or without a current check.
    pub(crate) checked: u64,
    pub(crate) unchecked: u64,
    /// Paths in scope and the swept subset.
    pub(crate) paths: u64,
    pub(crate) swept: u64,
    /// Components in scope.
    pub(crate) components: u64,
    /// Components in scope no path steps through.
    pub(crate) unreached: u64,
    /// Live premises and the undecided subset.
    pub(crate) premises: u64,
    pub(crate) undecided: u64,
    /// Live premises disputed: a proposal disagrees with their standing, or contradicting
    /// evidence came after it.
    pub(crate) disputed: u64,
    pub(crate) flaws: BTreeMap<FlawStatus, u64>,
    /// Live candidates by status.
    pub(crate) candidates: BTreeMap<Status, u64>,
    /// Findings with a current write-up and a scenario that does not stand unproven.
    pub(crate) findings: u64,
    /// Those with a current write-up whose scenarios all stand unproven.
    pub(crate) unproven: u64,
    /// Tasks begun, by phase.
    pub(crate) tasks: BTreeMap<Phase, u64>,
    pub(crate) outside: Outside,
}

impl Coverage {
    pub(crate) fn current_findings(&self) -> u64 {
        self.findings + self.unproven
    }
}

/// Per phase, the subjects its tasks worked that neither owe it now nor are in a live task of it.
fn done(db: &Db) -> Result<BTreeMap<Phase, u64>> {
    counts(
        db,
        concat!(
            "SELECT phase,count(*) FROM (SELECT DISTINCT tn.phase,coalesce(n.merged_into,n.id) AS \
             node FROM task_node tn JOIN node n ON n.id=tn.node) w WHERE NOT EXISTS (SELECT 1 FROM \
             work_owed o WHERE o.phase=w.phase AND o.node=w.node) AND (phase,node) NOT IN (SELECT \
             phase,node FROM (",
            tasks::live!(),
            ")) GROUP BY phase"
        ),
    )
}

fn coverage(db: &Db) -> Result<Coverage> {
    // The recorded check debt includes stale checks, live tasks and exhausted work.
    // A check can also outlive its state's last access in scope.
    let (checked, unchecked, paths, swept, components) = stored(
        db,
        concat!(
            "WITH scoped AS NOT MATERIALIZED (SELECT p.node,p.status FROM path p JOIN node n ON \
             n.id=p.node WHERE n.merged_into IS NULL AND p.status!='retracted' AND NOT EXISTS \
             (SELECT 1 FROM node_fact f WHERE f.fact='outside' AND f.node=p.node)) \
             SELECT (SELECT count(*) FROM state_check c JOIN state s ON s.node=c.state WHERE \
             s.status='recorded' AND NOT ",
            queues::owing!("check", "c.state"),
            " AND EXISTS (SELECT 1 FROM path_state a JOIN scoped p ON p.node=a.path WHERE \
             a.state=c.state)),(SELECT count(*) FROM work_owed WHERE phase='check'),\
             count(*),count(*) FILTER (WHERE status='swept'),(SELECT count(*)",
            scope::scoped_components!(),
            ") FROM scoped"
        ),
        Vec::new(),
        |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
            ))
        },
    )?;
    let (premises, undecided, disputed) = stored(
        db,
        concat!(
            "SELECT count(*),count(*) FILTER (WHERE p.status='undecided'),count(*) FILTER (WHERE ",
            crate::store::ledger::standing::disputed!("p", "decided"),
            ") FROM premise_standing p JOIN node n ON n.id=p.node WHERE n.merged_into IS NULL"
        ),
        Vec::new(),
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )?;
    let (current, findings) = stored(
        db,
        concat!(
            "SELECT count(*),count(*) FILTER (WHERE EXISTS (SELECT 1 FROM finding_scenario s \
             WHERE s.root=f.root AND s.state!='unproven')) FROM finding f WHERE ",
            queues::current_finding!("f.node")
        ),
        Vec::new(),
        |row| Ok((row.get::<u64>(0)?, row.get(1)?)),
    )?;
    Ok(Coverage {
        checked,
        unchecked,
        paths,
        swept,
        components,
        unreached: count(
            db,
            concat!("SELECT count(*) FROM (", unreached!(), ")"),
            Vec::new(),
        )?,
        premises,
        undecided,
        disputed,
        flaws: counts(
            db,
            "SELECT f.status,count(*) FROM flaw_held f JOIN node n ON n.id=f.flaw WHERE \
             n.merged_into IS NULL GROUP BY f.status",
        )?,
        candidates: counts(
            db,
            "SELECT h.state,count(*) FROM candidate_held h JOIN node n ON n.id=h.candidate WHERE \
             n.merged_into IS NULL GROUP BY h.state",
        )?,
        findings,
        unproven: current - findings,
        tasks: counts(db, "SELECT phase,count(*) FROM task GROUP BY phase")?,
        outside: scope::outside(db)?,
    })
}

/// What the orchestrator steers the run by, read at once: the run and the summary of its
/// work.
#[derive(Clone)]
pub(crate) struct RunFacts {
    pub(crate) run: Run,
    pub(crate) summary: Summary,
}

impl RunFacts {
    fn read(db: &Db) -> Result<Self> {
        Ok(Self {
            run: runs::run(db)?,
            summary: summary(db)?,
        })
    }

    /// The orchestrator's section of its runtime state, for a run whose root keeps its
    /// test artifacts in `artifacts`.
    pub(crate) fn state(&self, artifacts: &skyhook_base::path::TargetPath) -> String {
        format!(
            "run: {}\nworkers: {}\nplan: {}\nartifacts: {artifacts}\n",
            self.run.id,
            self.run.options.workers,
            self.summary.line(),
        )
    }
}

/// A candidate's latest test task, on it or on a candidate merged into it, which has recorded
/// no test since it began: live while it is proving it, abandoned once its job ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct OpenTest {
    pub(crate) candidate: CandidateId,
    pub(crate) task: TaskId,
    pub(crate) live: bool,
}

/// Each live candidate's latest test task, read down its own and each merged candidate's tasks
/// newest first, while it recorded no test since; its job's state says whether it is live.
const OPEN_TESTS: &str = concat!(
    "SELECT o.candidate,o.task,NOT j.terminal FROM (SELECT n.id AS candidate,(SELECT \
     max((SELECT tn.task FROM task_node tn WHERE tn.node=m.id AND +tn.phase='test' ORDER BY \
     tn.task DESC LIMIT 1)) FROM node m WHERE m.id=n.id OR m.merged_into=n.id) AS task FROM node \
     n WHERE n.kind='candidate' AND n.merged_into IS NULL) o JOIN task t ON t.id=o.task JOIN \
     job_status j ON j.job=t.job WHERE ",
    crate::store::ledger::facts::untested_since!("o.candidate", "t.began"),
    " ORDER BY o.candidate"
);

fn open_tests(db: &Db) -> Result<Vec<OpenTest>> {
    rows(db, OPEN_TESTS, Vec::new(), |row| {
        Ok(OpenTest {
            candidate: CandidateId(row.get(0)?),
            task: TaskId(row.get(1)?),
            live: row.get(2)?,
        })
    })
}

/// The run as the Research page shows it: its facts, what it holds, the work done and its open
/// tests.
#[derive(Clone)]
pub(crate) struct RunState {
    pub(crate) facts: Arc<RunFacts>,
    pub(crate) coverage: Arc<Coverage>,
    pub(crate) done: BTreeMap<Phase, u64>,
    pub(crate) open_tests: Vec<OpenTest>,
}

impl RunState {
    fn read(db: &Db, facts: Arc<RunFacts>, cached: Option<Arc<Coverage>>) -> Result<Self> {
        Ok(Self {
            facts,
            coverage: match cached {
                Some(coverage) => coverage,
                None => Arc::new(coverage(db)?),
            },
            done: done(db)?,
            open_tests: open_tests(db)?,
        })
    }
}

impl Store {
    /// The last research event visible in this snapshot, even if the writer has
    /// not yet announced the commit.
    pub(crate) fn through(&self) -> Result<Option<EventId>> {
        self.read(|db| {
            stored(db, "SELECT max(id) FROM event", Vec::new(), |row| {
                Ok(row.get::<Option<i64>>(0)?.map(EventId))
            })
        })
    }

    pub(crate) fn run_facts(&self) -> Result<RunFacts> {
        self.read(RunFacts::read)
    }

    /// The run's facts after only its tasks' jobs moved on.
    pub(crate) fn refresh_facts(&self, previous: &RunFacts) -> Result<RunFacts> {
        self.read(|db| {
            Ok(RunFacts {
                run: previous.run.clone(),
                summary: previous.summary.refresh(db)?,
            })
        })
    }

    /// Only coverage survives a change to a task's job; open tests follow its state.
    pub(crate) fn page_state(
        &self,
        facts: Arc<RunFacts>,
        cached: Option<Arc<Coverage>>,
    ) -> Result<RunState> {
        self.read(|db| RunState::read(db, facts, cached))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::tests::{begun, fixture, text, validated};

    /// A test task on a candidate merged away is its survivor's open test.
    #[test]
    fn a_merged_candidates_open_test_is_its_survivors() {
        let (_session, store, actor) = fixture();
        let (merged, kept) = (
            validated(&store, &actor, "a").candidate,
            validated(&store, &actor, "b").candidate,
        );
        let (_, _, task) = begun(&store, &Begin::Test(Listed::of([merged])));
        let merge = Merge {
            node: merged.into(),
            into: kept.into(),
            note: text("same"),
        };
        store.merge(&actor, &merge).unwrap();
        assert_eq!(
            store.run_state().unwrap().open_tests,
            [OpenTest {
                candidate: kept,
                task,
                live: true
            }]
        );
    }
}
