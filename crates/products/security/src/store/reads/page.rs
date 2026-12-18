//! The run as the orchestrator's host state and the Research page read it: its facts, what it
//! holds and its open tests.

use std::{collections::BTreeMap, sync::Arc};

use skyhook::db::Db;

use crate::store::work::synthesis::{counts, summary, unreached};
use crate::store::*;

/// The run's work, read without the details the synthesis gives: what the orchestrator steers
/// by and the Research page draws.
#[derive(Clone, Debug)]
pub(crate) struct Summary {
    /// Per phase, every subject owing it with no task of it live: one read serves the counts and
    /// what each of the Research page's rows owes.
    pub(in crate::store) owed: BTreeMap<Phase, Vec<(NodeId, bool)>>,
    /// Per phase, the subjects of live tasks.
    pub(in crate::store) running: BTreeMap<Phase, Vec<NodeId>>,
    /// Deployment premises for the user to answer.
    pub(crate) asked: Vec<Asked>,
    /// Interfaces unswept paths wait on.
    pub(crate) uncovered: u64,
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

    /// Each subject of `kind` owing work, with what it owes.
    pub(crate) fn owing(&self, kind: NodeKind) -> BTreeMap<NodeId, Vec<Owing>> {
        let mut owing = BTreeMap::<NodeId, Vec<Owing>>::new();
        for (phase, owed) in self
            .owed
            .iter()
            .filter(|(phase, _)| phase.subject() == kind)
        {
            for &(node, exhausted) in owed {
                owing.entry(node).or_default().push(Owing {
                    phase: *phase,
                    exhausted,
                });
            }
        }
        owing
    }

    /// Whether the run's work is done: nothing owed, running, exhausted, asked or uncovered.
    pub(crate) fn complete(&self) -> bool {
        self.owed.values().all(Vec::is_empty)
            && self.running.is_empty()
            && self.asked.is_empty()
            && self.uncovered == 0
    }

    /// The summary in one line, e.g. `owed: 3 sweep, 2 settle; 4 running; exhausted: 1 chain;
    /// asked: 2; uncovered: 1`.
    pub(crate) fn line(&self) -> String {
        self.line_with_empty_queue("nothing owed")
    }

    pub(crate) fn line_with_empty_queue(&self, empty: &str) -> String {
        let counts = |count: fn(&Self, Phase) -> u64| -> Vec<String> {
            (self.owed.keys())
                .map(|phase| (phase, count(self, *phase)))
                .filter(|(_, count)| *count > 0)
                .map(|(phase, count)| format!("{count} {phase}"))
                .collect()
        };
        let owed = counts(Self::owed);
        let running: usize = self.running.values().map(Vec::len).sum();
        let exhausted = counts(Self::exhausted);
        let mut parts = vec![match owed.is_empty() {
            true => empty.to_owned(),
            false => format!("owed: {}", owed.join(", ")),
        }];
        if running > 0 {
            parts.push(format!("{running} running"));
        }
        if !exhausted.is_empty() {
            parts.push(format!("exhausted: {}", exhausted.join(", ")));
        }
        if !self.asked.is_empty() {
            parts.push(format!("asked: {}", self.asked.len()));
        }
        if self.uncovered > 0 {
            parts.push(format!("uncovered: {}", self.uncovered));
        }
        parts.join("; ")
    }
}

/// What the run holds, by kind and standing, merged and retracted nodes aside.
#[derive(Clone, Debug)]
pub(crate) struct Coverage {
    pub(crate) states: u64,
    pub(crate) paths: u64,
    pub(crate) swept: u64,
    pub(crate) components: u64,
    /// Components no path steps through.
    pub(crate) unreached: u64,
    /// Live premises by status.
    pub(crate) premises: BTreeMap<PremiseStatus, u64>,
    /// Live premises disputed: a proposal disagrees with their standing, or contradicting
    /// evidence came after it.
    pub(crate) disputed: u64,
    pub(crate) flaws: BTreeMap<FlawStatus, u64>,
    /// Live candidates by status.
    pub(crate) candidates: BTreeMap<Status, u64>,
    /// Current findings stating a scenario that does not stand unproven: the reports `generate`
    /// publishes as findings.
    pub(crate) findings: u64,
    /// Current findings whose scenarios all stand unproven.
    pub(crate) unproven: u64,
    /// Tasks begun, by phase.
    pub(crate) tasks: BTreeMap<Phase, u64>,
    pub(crate) outside: Outside,
}

fn coverage(db: &Db) -> Result<Coverage> {
    let (states, paths, swept, components) = stored(
        db,
        "SELECT (SELECT count(*) FROM state s JOIN node n ON n.id=s.node WHERE n.merged_into IS \
         NULL AND s.status='recorded'),(SELECT count(*) FROM path p JOIN node n ON n.id=p.node \
         WHERE n.merged_into IS NULL AND p.status!='retracted'),\
         (SELECT count(*) FROM path p JOIN node n ON n.id=p.node WHERE n.merged_into IS NULL AND \
         p.status='swept'),(SELECT count(*) FROM component c JOIN node n ON n.id=c.node WHERE \
         n.merged_into IS NULL AND c.status='recorded')",
        Vec::new(),
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
    )?;
    // Both totals need the state of the same candidates. Shadow the two views so that
    // the grouping and every current-finding check share one evaluation of each state.
    let mut candidates = BTreeMap::new();
    let (mut findings, mut unproven) = (0, 0);
    rows(
        db,
        concat!(
            "WITH candidate_state AS MATERIALIZED (SELECT candidate,state FROM \
             main.candidate_state WHERE merged_into IS NULL), \
             finding_scenario AS MATERIALIZED (SELECT r.root,s.candidate,s.state ",
            crate::store::ledger::views::scenarios!(),
            ") SELECT state,count(*),0 FROM candidate_state GROUP BY state UNION ALL \
             SELECT NULL,coalesce(sum(e),0),coalesce(sum(NOT e),0) FROM (SELECT EXISTS (SELECT 1 FROM \
             finding_scenario s WHERE s.root=f.root AND s.state!='unproven') AS e FROM finding f \
             WHERE ",
            queues::current_finding!("f.node"),
            ")"
        ),
        Vec::new(),
        |row| {
            match skyhook::db::optional_enum_column(row, 0)? {
                Some(status) => {
                    candidates.insert(status, row.get(1)?);
                }
                None => (findings, unproven) = (row.get(1)?, row.get(2)?),
            }
            Ok(())
        },
    )?;
    Ok(Coverage {
        states,
        paths,
        swept,
        components,
        unreached: count(
            db,
            concat!("SELECT count(*) FROM (", unreached!(), ")"),
            Vec::new(),
        )?,
        premises: counts(
            db,
            "SELECT p.status,count(*) FROM premise_standing p JOIN node n ON n.id=p.node WHERE \
             n.merged_into IS NULL GROUP BY p.status",
        )?,
        disputed: count(
            db,
            concat!(
                "SELECT count(*) FROM premise_standing p JOIN node n ON n.id=p.node WHERE \
                 n.merged_into IS NULL AND ",
                crate::store::ledger::standing::disputed!("p", "decided")
            ),
            Vec::new(),
        )?,
        flaws: counts(
            db,
            "SELECT f.status,count(*) FROM flaw_standing f JOIN node n ON n.id=f.node WHERE \
             n.merged_into IS NULL GROUP BY f.status",
        )?,
        candidates,
        findings,
        unproven,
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

/// The run as the Research page shows it: its facts, what it holds and its open tests.
#[derive(Clone)]
pub(crate) struct RunState {
    pub(crate) facts: Arc<RunFacts>,
    pub(crate) coverage: Arc<Coverage>,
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

    pub(crate) fn coverage(&self) -> Result<Coverage> {
        self.read(coverage)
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

    /// The run as the Research page shows it, read at once.
    pub(crate) fn run_state(&self) -> Result<RunState> {
        self.read(|db| RunState::read(db, Arc::new(RunFacts::read(db)?), None))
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
