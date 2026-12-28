//! The run as the orchestrator's host state and the Research page read it: its facts, what it
//! holds and its open tests.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    sync::{Arc, LazyLock},
};

use skyhook::db::{Cells, Db, Selected};

use super::unmerged;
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
    pub(in crate::store) fn running_subjects(
        live: &[queues::Live],
    ) -> BTreeMap<Phase, Vec<NodeId>> {
        let mut running = BTreeMap::<Phase, Vec<NodeId>>::new();
        for live in live {
            running.entry(live.phase).or_default().push(live.node);
        }
        running
    }

    /// Only the live subjects can change between research writes. A phase excludes its own;
    /// test also checks whether a blocking premise's settle is exhausted. Readiness of other
    /// work matters to starting tasks, not to what the summary says is owed.
    fn refresh(&self, db: &Db) -> Result<Self> {
        let spent = queues::Spent::default();
        let queues = &mut queues::Queues::new(db, &spent)?;
        let running = Self::running_subjects(queues.live());
        let changed = |phase| self.running.get(&phase) != running.get(&phase);
        let mut next = self.clone();
        for phase in Phase::ALL {
            if changed(phase) || (phase == Phase::Test && changed(Phase::Settle)) {
                next.owed.insert(phase, queues.summary(phase)?);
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

/// Per phase, the nodes one row of `sql` lists of it as JSON, in the row's order: a row each
/// costs more to fetch than a list does to read.
fn listed(db: &Db, sql: &'static str) -> Result<BTreeMap<Phase, Vec<NodeId>>> {
    let lists = db.query(sql, Vec::new(), |row| {
        let mut cells = Cells::of(row);
        let phase = cells.read()?;
        let nodes = serde_json::from_str(cells.text()?);
        Ok((phase, nodes.map_err(|error| corrupt(error.to_string()))?))
    })?;
    Ok(lists.into_iter().collect())
}

/// Per phase, the subjects its tasks worked, a merged one as the node it was merged into, that
/// neither owe it now nor are among `running`, the subjects of its live tasks.
fn done(db: &Db, running: &BTreeMap<Phase, Vec<NodeId>>) -> Result<BTreeMap<Phase, u64>> {
    let merged = db.select::<(NodeId, NodeId)>(
        "SELECT id,merged_into FROM node WHERE merged_into IS NOT NULL",
        Vec::new(),
    )?;
    let merged: HashMap<NodeId, NodeId> = merged.into_iter().collect();
    let owed = listed(
        db,
        "SELECT phase,json_group_array(node) FROM work_owed GROUP BY phase",
    )?;
    let worked = listed(
        db,
        "SELECT phase,json_group_array(DISTINCT node) FROM task_node GROUP BY phase",
    )?;
    let done = worked.into_iter().map(|(phase, mut subjects)| {
        for subject in &mut subjects {
            *subject = merged.get(subject).copied().unwrap_or(*subject);
        }
        subjects.sort_unstable();
        subjects.dedup();
        // What a phase owes is listed in key order.
        let owed = owed.get(&phase).map_or(&[][..], Vec::as_slice);
        let running = running.get(&phase).map_or(&[][..], Vec::as_slice);
        subjects.retain(|node| owed.binary_search(node).is_err() && !running.contains(node));
        (phase, subjects.len() as u64)
    });
    Ok(done.filter(|(_, subjects)| *subjects > 0).collect())
}

/// What [`coverage`] counts, in the order it reads them: checks, paths and components, premises,
/// findings, unreached components, then flaws and candidates by status.
static COVERAGE: LazyLock<[String; 6]> = LazyLock::new(|| {
    [
        // The recorded check debt includes stale checks, live tasks and exhausted work.
        // A check can also outlive its state's last access in scope.
        format!(
            "WITH scoped AS NOT MATERIALIZED (SELECT p.node,p.status FROM path p WHERE \
             p.status!='retracted' AND {} AND NOT EXISTS (SELECT 1 FROM node_fact f WHERE \
             f.fact='outside' AND f.node=p.node)) SELECT (SELECT count(*) FROM state_check c \
             CROSS JOIN state s ON s.node=c.state WHERE s.status='recorded' AND NOT {} AND EXISTS \
             (SELECT 1 FROM path_state a CROSS JOIN scoped p ON p.node=a.path WHERE \
             a.state=c.state)),(SELECT count(*) FROM work_owed WHERE phase='check'),\
             count(*),count(*) FILTER (WHERE status='swept'),(SELECT count(*){}) FROM scoped",
            unmerged("p.node"),
            queues::owing(Phase::Check, "c.state"),
            scope::SCOPED
        ),
        format!(
            "SELECT count(*),count(*) FILTER (WHERE h.status='undecided'),count(*) FILTER (WHERE \
             h.disputed) FROM premise_held h WHERE {}",
            unmerged("h.premise")
        ),
        format!(
            "SELECT count(*),count(*) FILTER (WHERE EXISTS (SELECT 1 FROM finding_scenario s \
             WHERE s.root=f.root AND s.state!='unproven')) FROM finding f WHERE {}",
            queues::current_finding("f.node")
        ),
        format!("SELECT count(*) FROM ({})", unreached()),
        format!(
            "SELECT f.status,count(*) FROM flaw_held f WHERE {} GROUP BY f.status",
            unmerged("f.flaw")
        ),
        format!(
            "SELECT h.state,count(*) FROM candidate_held h WHERE {} GROUP BY h.state",
            unmerged("h.candidate")
        ),
    ]
});

fn coverage(db: &Db) -> Result<Coverage> {
    let [checks, premises, findings, unreached, flaws, candidates] = &*COVERAGE;
    let (checked, unchecked, paths, swept, components) = stored(db, checks.as_str(), Vec::new())?;
    let (premises, undecided, disputed) = stored(db, premises.as_str(), Vec::new())?;
    let (current, findings): (u64, _) = stored(db, findings.as_str(), Vec::new())?;
    Ok(Coverage {
        checked,
        unchecked,
        paths,
        swept,
        components,
        unreached: stored(db, unreached.as_str(), Vec::new())?,
        premises,
        undecided,
        disputed,
        flaws: counts(db, flaws.as_str())?,
        candidates: counts(db, candidates.as_str())?,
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
#[derive(Clone, Copy, Debug, PartialEq, Eq, Selected)]
pub(crate) struct OpenTest {
    pub(crate) candidate: CandidateId,
    pub(crate) task: TaskId,
    pub(crate) live: bool,
}

/// Each live candidate's latest test task, on it or on a candidate merged into it, found from
/// the test tasks, while it recorded no test since; its job's state says whether it is live.
static OPEN_TESTS: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT o.candidate,o.task,NOT j.terminal FROM (SELECT coalesce(n.merged_into,n.id) AS \
         candidate,max(tn.task) AS task FROM task_node tn CROSS JOIN node n ON n.id=tn.node WHERE \
         tn.phase='test' GROUP BY 1) o CROSS JOIN task t ON t.id=o.task CROSS JOIN job_status j ON \
         j.job=t.job WHERE {} ORDER BY o.candidate",
        crate::store::ledger::facts::untested_since("o.candidate", "t.began")
    )
});

fn open_tests(db: &Db) -> Result<Vec<OpenTest>> {
    Ok(db.select(OPEN_TESTS.as_str(), Vec::new())?)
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
            coverage: match cached {
                Some(coverage) => coverage,
                None => Arc::new(coverage(db)?),
            },
            done: done(db, &facts.summary.running)?,
            open_tests: open_tests(db)?,
            facts,
        })
    }
}

impl Store {
    /// The last research event visible in this snapshot, even if the writer has
    /// not yet announced the commit.
    pub(crate) fn through(&self) -> Result<Option<EventId>> {
        self.read(|db| stored(db, "SELECT max(id) FROM event", Vec::new()))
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
