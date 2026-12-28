//! Work each phase owes, derived from the graph: components owing an inventory look, paths a
//! sweep, states a check across calls, premises a settling look, flaws a chain, candidates a
//! review or a test, and root flaws a report.
//! A subject is offered while it owes the phase, no task of it is live, and fewer than two of
//! its tasks began at its current basis, the latest event of the phase's `bearing` on it; once
//! two did and none is live it is exhausted until the basis moves, as is work the scheduler
//! spent at that basis this run. A queue lists what is offered and ready now. For synthesis it
//! counts all offered work, ready or not, and lists the exhausted subjects and their tasks.
//!
//! Whether a subject owes its phase as the research records leave it is kept (`work_owed`),
//! each phase's predicate below deriving it. What one call applies to that is [`Queues`]: the
//! session's modes, the journal's live tasks, the scheduler's spent work and, among the
//! candidates a test may be owed for, which it goes to.

use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use skyhook::db::{Db, Selected, params};
use skyhook_base::job::JobId;
use skyhook_display::config::mode::ModeName;

use crate::store::graph::loaded::Graph;
use crate::store::ledger::fold::unkept;
use crate::store::ledger::{bearing, facts, standing, views};
use crate::store::work::scope;
use crate::store::*;

/// A live subject `id` is kept for `phase`: owed as the research records leave it, or for
/// tests, a candidate one may be owed for. Each reader applies the session's modes, the
/// journal's live tasks and a caller's spent work.
pub(in crate::store) fn owing(phase: Phase, id: &str) -> String {
    format!("EXISTS (SELECT 1 FROM work_owed wo WHERE wo.phase='{phase}' AND wo.node={id})")
}

mod candidates;
mod inventory;
pub(in crate::store) mod questions;
mod reports;
mod sweeps;

pub(crate) use self::candidates::Behind;
pub(crate) use self::inventory::{SubjectLeftover, SubjectOwned};
pub(in crate::store) use self::{
    candidates::{behind, settled, unproven},
    inventory::{leftover, owned, unlooked},
    reports::current_finding,
    sweeps::{EXAMINABLE, check_stale, unexaminable, unswept},
};

/// Per phase, the nodes bound as `?1` that it is kept owing against the records, or the reverse
/// ([`unkept`]): it owes the live nodes `n` of its subject's kind that its owed predicate holds
/// for.
static OWED: LazyLock<ByPhase<String>> = LazyLock::new(|| {
    ByPhase::of(|phase| {
        let owed = match phase {
            Phase::Inventory => inventory::owed("n.id"),
            Phase::Sweep => sweeps::sweep_owed("n.id"),
            Phase::Check => sweeps::check_owed("n.id"),
            Phase::Settle => questions::settle_owed("n.id"),
            Phase::Chain => questions::chain_owed("n.id"),
            Phase::Review => candidates::review_owed("n.id"),
            Phase::Test => candidates::test_open("n.id"),
            Phase::Report => reports::owed("n.id"),
        };
        unkept(
            &format!("work_owed k ON k.phase='{phase}'"),
            &format!("n.kind='{}' AND {owed}", phase.subject()),
        )
    })
});

/// The subjects of the live tasks, in task order.
static LIVE: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT phase,node FROM ({}) ORDER BY task,node",
        tasks::LIVE
    )
});

/// Derive again whether `phase` owes each of `nodes`, and keep it.
pub(in crate::store) fn keep(db: &Db, phase: Phase, nodes: &[NodeId]) -> Result<()> {
    const KEPT: [&str; 2] = [
        "DELETE FROM work_owed WHERE phase=?1 AND node IN (SELECT value FROM json_each(?2))",
        "INSERT INTO work_owed(phase,node,kind) SELECT ?1,n.id,n.kind FROM json_each(?2) j CROSS \
         JOIN node n ON n.id=j.value",
    ];
    crate::store::ledger::fold::keep_set(db, OWED[phase].as_str(), KEPT, phase.as_str(), nodes)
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

/// The scheduler's spent work: the bases it spent each subject's work at.
#[derive(Default)]
pub(in crate::store) struct Spent(HashMap<(Phase, NodeId), Vec<EventId>>);

impl Spent {
    pub(in crate::store) fn of(spent: &[SpentWork]) -> Self {
        let mut bases = HashMap::<_, Vec<_>>::new();
        for work in spent {
            let at = bases.entry((work.phase, work.node)).or_default();
            at.push(work.basis);
        }
        Self(bases)
    }

    fn at(&self, phase: Phase, node: NodeId) -> &[EventId] {
        self.0.get(&(phase, node)).map_or(&[], Vec::as_slice)
    }
}

/// A subject of a live task, a merged one as the node it was merged into.
#[derive(Selected)]
pub(in crate::store) struct Live {
    pub(in crate::store) phase: Phase,
    pub(in crate::store) node: NodeId,
}

/// The subjects of the live tasks, in task order.
pub(in crate::store) fn live_subjects(db: &Db) -> Result<Vec<Live>> {
    Ok(db.select(LIVE.as_str(), Vec::new())?)
}

/// The phases the run works whose results decide the status of `node`, and which it owes,
/// tried or not. A flaw can owe a report too, which decides none.
pub(in crate::store) fn undecided(db: &Db, node: NodeId) -> Result<Vec<Phase>> {
    Ok(db.select(
        "SELECT r.phase FROM run_phase r CROSS JOIN work_owed w ON w.phase=r.phase AND w.node=?1 \
         WHERE r.phase!='report'",
        params![node],
    )?)
}

/// The count still offered by a phase and its exhausted subjects with their last jobs.
#[derive(Default)]
pub(in crate::store) struct Owed {
    pub(in crate::store) offered: u64,
    pub(in crate::store) exhausted: Vec<(synthesis::Exhausted, Option<JobId>)>,
}

/// Whether the root's question to the user is open.
pub(in crate::store) fn asking(db: &Db) -> Result<bool> {
    stored(
        db,
        "SELECT EXISTS (SELECT 1 FROM job_status s CROSS JOIN job j ON j.id=s.job JOIN agent a ON \
         a.id=j.agent WHERE NOT s.terminal AND a.parent IS NULL AND j.tool='ask')",
        Vec::new(),
    )
}

/// Whether work on a node of `kind` is about anything: a premise, a flaw or a candidate is about
/// itself and perhaps more; work on another node holds and is held only by that node.
pub(in crate::store) const fn is_about(kind: NodeKind) -> bool {
    matches!(
        kind,
        NodeKind::Premise | NodeKind::Flaw | NodeKind::Candidate
    )
}

/// `nodes` as the ids of their kind.
fn typed<I: KindId>(nodes: &[NodeId]) -> impl Iterator<Item = I> + Clone {
    nodes.iter().map(|&node| I::of(node))
}

/// `nodes` in key order, each once.
fn each<I: Ord>(nodes: impl IntoIterator<Item = I>) -> Vec<I> {
    let mut nodes: Vec<I> = nodes.into_iter().collect();
    nodes.sort_unstable();
    nodes.dedup();
    nodes
}

/// A phase's offered work, gone through in the order it goes out.
pub(in crate::store) struct Scan {
    phase: Phase,
    order: std::vec::IntoIter<NodeId>,
    /// The order holds only what is ready: a phase ranking its work reads it whole.
    ready: bool,
    /// How many to read next, doubled each time: a long run of waiting work takes few reads.
    width: usize,
}

/// The work that goes out with each of some heads of one phase.
pub(in crate::store) struct Bundles {
    linked: HashMap<NodeId, Vec<NodeId>>,
    entries: HashMap<NodeId, QueueEntry>,
}

impl Bundles {
    /// The other ready entries of `head`'s bundle, in key order.
    pub(in crate::store) fn of(&self, head: NodeId) -> impl Iterator<Item = &QueueEntry> {
        let linked = self.linked.get(&head).into_iter().flatten();
        linked.filter_map(|node| self.entries.get(node))
    }

    /// The ready entries of every bundle, each once.
    pub(in crate::store) fn entries(&self) -> impl Iterator<Item = &QueueEntry> + Clone {
        self.entries.values()
    }
}

/// The queues as one call reads them: the graph, and what the call applies to the work each
/// phase is kept owing. A rule asks about the subjects it reads ([`Self::ask`]), then decides
/// each from [`Self::pending`] and [`Self::offers`], which read nothing.
pub(in crate::store) struct Queues<'a> {
    pub(in crate::store) graph: Graph<'a>,
    spent: &'a Spent,
    /// The phases the session's modes can work: work they cannot do is not owed. What they can
    /// do is what the run recorded as the session last opened, so a session opened read-only
    /// owes what the run does.
    workable: Vec<Phase>,
    live: Vec<Live>,
    running: HashSet<(Phase, NodeId)>,
    /// The subjects each phase is kept owing, in key order, once read.
    kept: ByPhase<Option<Vec<NodeId>>>,
    /// Whether each phase's work on a subject asked about is exhausted at its current basis.
    exhausted: ByPhase<HashMap<NodeId, bool>>,
    tests: candidates::Tests,
    /// The components owing a pending look, once read.
    held: Option<Vec<NodeId>>,
    /// The components a path owing a pending sweep steps through, once read.
    swept: Option<HashSet<ComponentId>>,
    /// The candidates a live test task has recorded no test of since it began, once read.
    testing: Option<HashSet<CandidateId>>,
}

impl<'a> Queues<'a> {
    pub(in crate::store) fn new(db: &'a Db, spent: &'a Spent) -> Result<Self> {
        let live = live_subjects(db)?;
        Ok(Self {
            graph: Graph::new(db),
            spent,
            workable: db.select("SELECT phase FROM run_phase", Vec::new())?,
            running: live.iter().map(|live| (live.phase, live.node)).collect(),
            live,
            kept: ByPhase::default(),
            exhausted: ByPhase::default(),
            tests: candidates::Tests::default(),
            held: None,
            swept: None,
            testing: None,
        })
    }

    fn workable(&self, phase: Phase) -> bool {
        self.workable.contains(&phase)
    }

    /// Hold the subjects `phase` is kept owing.
    fn open(&mut self, phase: Phase) -> Result<()> {
        if self.kept[phase].is_none() {
            // One row for them all: a row each costs more to fetch than a list does to read.
            let kept: String = stored(
                self.graph.db,
                "SELECT json_group_array(node) FROM work_owed WHERE phase=?1",
                params![phase],
            )?;
            let kept = serde_json::from_str::<Vec<NodeId>>(&kept);
            self.kept[phase] = Some(each(kept.map_err(|error| corrupt(error.to_string()))?));
        }
        Ok(())
    }

    /// The subjects `phase` is kept owing, in key order: read before.
    fn kept(&self, phase: Phase) -> &[NodeId] {
        let kept = self.kept[phase].as_deref();
        kept.unwrap_or_else(|| panic!("what {phase} is kept owing is read before it is loaded"))
    }

    /// `phase` is kept owing `node`, whatever this call applies: its kept work read before.
    fn owes(&self, phase: Phase, node: impl Into<NodeId>) -> bool {
        self.kept(phase).binary_search(&node.into()).is_ok()
    }

    /// Hold whether `phase`'s work on each of `nodes`, owed or not, is exhausted at its current
    /// basis: two of its tasks began there, or the scheduler spent it there. Only work tried
    /// twice at one basis or spent can be, so the basis of the rest is not read.
    fn resolve(&mut self, phase: Phase, nodes: impl IntoIterator<Item = NodeId>) -> Result<()> {
        let resolved = &self.exhausted[phase];
        let unresolved = nodes
            .into_iter()
            .filter(|node| !resolved.contains_key(node));
        let mut nodes = each(unresolved);
        let (graph, spent) = (&mut self.graph, self.spent);
        graph.tried[phase].load(nodes.iter().copied())?;
        let tried = |graph: &Graph, node: NodeId, basis: EventId| {
            let tried = graph.tried[phase].of(node).iter();
            tried.filter(|(_, at)| *at == basis).count() >= 2
        };
        let resolved = &mut self.exhausted[phase];
        resolved.extend(nodes.iter().map(|&node| (node, false)));
        nodes.retain(|&node| {
            let mut bases = graph.tried[phase].of(node).iter();
            !spent.at(phase, node).is_empty() || bases.any(|&(_, basis)| tried(graph, node, basis))
        });
        graph.load_bases(phase, &nodes)?;
        for node in nodes {
            let basis = graph.basis_of(phase, node);
            let spent = spent.at(phase, node).contains(&basis);
            resolved.insert(node, spent || tried(graph, node, basis));
        }
        Ok(())
    }

    /// The tasks of `phase` that tried `node` at its current basis, oldest first: asked about
    /// before, and exhausted.
    fn tries(&self, phase: Phase, node: NodeId) -> Vec<TaskId> {
        let basis = self.graph.basis_of(phase, node);
        let tried = self.graph.tried[phase].of(node).iter();
        each(tried.filter(|(_, at)| *at == basis).map(|&(task, _)| task))
    }

    /// The title of `node`, read before.
    fn title(&self, node: NodeId) -> Result<String> {
        let title = self.graph.title.one(node).cloned();
        title.ok_or_else(|| corrupt("a subject kept owed is no node").into())
    }

    /// `phase`'s work on `node` is not exhausted: a task of it is live, or it may be tried
    /// again. Resolved before.
    fn unexhausted(&self, phase: Phase, node: impl Into<NodeId>) -> bool {
        let node = node.into();
        self.running.contains(&(phase, node)) || !self.exhausted[phase][&node]
    }

    /// Hold what [`Self::pending`] and [`Self::offers`] read of `phase`'s work on `nodes`.
    fn ask(
        &mut self,
        phase: Phase,
        nodes: impl IntoIterator<Item = impl Into<NodeId>>,
    ) -> Result<()> {
        if !self.workable(phase) {
            return Ok(());
        }
        self.open(phase)?;
        let nodes = nodes.into_iter().map(Into::into);
        let owed: Vec<NodeId> = nodes.filter(|&node| self.owes(phase, node)).collect();
        self.resolve(phase, owed.iter().copied())?;
        match phase {
            Phase::Test => self.select_tests(&owed),
            _ => Ok(()),
        }
    }

    /// `phase`'s work goes to `node`, which it is kept owing: of the candidates a test may be
    /// owed for, those it goes to.
    fn selected(&self, phase: Phase, node: NodeId) -> bool {
        phase != Phase::Test || self.tests.selected[&node]
    }

    /// `node` holds back the work waiting on what `phase` owes of it: while that is owed and
    /// not exhausted, or a task of it is live. Asked about before.
    fn pending(&self, phase: Phase, node: impl Into<NodeId>) -> bool {
        let node = node.into();
        self.workable(phase)
            && self.owes(phase, node)
            && self.selected(phase, node)
            && self.unexhausted(phase, node)
    }

    /// `phase` owes `node` with no task of it live. Asked about before.
    fn owed(&self, phase: Phase, node: NodeId) -> bool {
        self.workable(phase)
            && self.owes(phase, node)
            && !self.running.contains(&(phase, node))
            && self.selected(phase, node)
    }

    /// `phase` offers `node`: it may start once nothing it waits on holds it back. Asked about
    /// before.
    fn offers(&self, phase: Phase, node: impl Into<NodeId>) -> bool {
        let node = node.into();
        self.owed(phase, node) && !self.exhausted[phase][&node]
    }

    /// The subjects `phase` owes with no task of it live, in key order, and whether each is
    /// exhausted.
    pub(in crate::store) fn summary(&mut self, phase: Phase) -> Result<Vec<(NodeId, bool)>> {
        if !self.workable(phase) {
            return Ok(Vec::new());
        }
        self.open(phase)?;
        let mut owed = self.kept(phase).to_vec();
        self.ask(phase, owed.iter().copied())?;
        owed.retain(|&node| self.owed(phase, node));
        let exhausted = &self.exhausted[phase];
        Ok(owed
            .into_iter()
            .map(|node| (node, exhausted[&node]))
            .collect())
    }

    /// How many subjects `phase` still offers, and those exhausted, each with the tasks that
    /// tried it at its current basis and the job of the last.
    pub(in crate::store) fn work(&mut self, phase: Phase) -> Result<Owed> {
        let owed = self.summary(phase)?;
        let exhausted = owed.iter().filter(|(_, exhausted)| *exhausted);
        let exhausted: Vec<(NodeId, Vec<TaskId>)> = exhausted
            .map(|&(node, _)| (node, self.tries(phase, node)))
            .collect();
        let last = exhausted
            .iter()
            .filter_map(|(_, tasks)| tasks.last().copied());
        self.graph.job.load(last)?;
        self.graph
            .title
            .load(exhausted.iter().map(|(node, _)| *node))?;
        let offered = (owed.len() - exhausted.len()) as u64;
        let exhausted = exhausted.into_iter().map(|(node, tasks)| {
            let job = tasks.last().and_then(|task| self.graph.job.one(*task));
            let job = job.copied();
            let entry = synthesis::Exhausted {
                phase,
                node,
                title: self.title(node)?,
                tasks,
                reply: None,
            };
            Ok((entry, job))
        });
        Ok(Owed {
            offered,
            exhausted: exhausted.collect::<Result<_>>()?,
        })
    }

    /// Go through what `phase` offers: ranked, where it ranks its work, then in key order.
    pub(in crate::store) fn scan(&mut self, phase: Phase, width: usize) -> Result<Scan> {
        let mut order = Vec::new();
        if self.workable(phase) {
            self.open(phase)?;
            order = self.kept(phase).to_vec();
        }
        let ranked = matches!(phase, Phase::Inventory | Phase::Settle) && !order.is_empty();
        if ranked {
            order = self.ready(phase, order)?;
            match phase {
                Phase::Inventory => self.rank_looks(&mut order)?,
                _ => self.rank_settles(&mut order)?,
            }
        }
        Ok(Scan {
            phase,
            order: order.into_iter(),
            ready: ranked,
            width,
        })
    }

    /// The next ready entries of `scan`: none at its end.
    pub(in crate::store) fn next(&mut self, scan: &mut Scan) -> Result<Vec<QueueEntry>> {
        loop {
            let mut batch: Vec<NodeId> = scan.order.by_ref().take(scan.width).collect();
            if batch.is_empty() {
                return Ok(Vec::new());
            }
            scan.width = (scan.width * 2).min(1000);
            if !scan.ready {
                batch = self.ready(scan.phase, batch)?;
            }
            if !batch.is_empty() {
                return self.entries(scan.phase, batch);
            }
        }
    }

    /// Those of `nodes` that `phase` offers and nothing their work waits on holds back, in the
    /// order given.
    fn ready(&mut self, phase: Phase, mut nodes: Vec<NodeId>) -> Result<Vec<NodeId>> {
        self.ask(phase, nodes.iter().copied())?;
        nodes.retain(|&node| self.offers(phase, node));
        if nodes.is_empty() {
            return Ok(nodes);
        }
        let waiting = match phase {
            Phase::Inventory => self.waiting_looks(&nodes)?,
            Phase::Sweep => self.waiting_sweeps(&nodes)?,
            Phase::Check => self.waiting_checks(&nodes)?,
            Phase::Settle => HashSet::new(),
            Phase::Chain => self.waiting_chains(&nodes)?,
            Phase::Review => self.waiting_reviews(&nodes)?,
            Phase::Test => self.waiting_tests(&nodes)?,
            Phase::Report => self.waiting_reports(&nodes)?,
        };
        nodes.retain(|node| !waiting.contains(node));
        Ok(nodes)
    }

    /// The entries of `nodes`, which `phase` offers and are ready, in the order given.
    fn entries(&mut self, phase: Phase, nodes: Vec<NodeId>) -> Result<Vec<QueueEntry>> {
        self.graph.load_bases(phase, &nodes)?;
        self.graph.title.load(nodes.iter().copied())?;
        let kind = phase.subject();
        let mut about = self.about(nodes.iter().map(|&node| (node, kind)))?;
        let entries = nodes.into_iter().map(|node| {
            Ok(QueueEntry {
                node,
                title: self.title(node)?,
                basis: self.graph.basis_of(phase, node),
                about: about.remove(&node).unwrap_or_default(),
            })
        });
        entries.collect()
    }

    /// The bundle of each of `heads`, which `phase` offers.
    pub(in crate::store) fn bundles(&mut self, phase: Phase, heads: &[NodeId]) -> Result<Bundles> {
        let mut linked = match phase {
            Phase::Sweep => self.sweeps_with(heads)?,
            Phase::Check => self.checks_with(heads)?,
            Phase::Settle => self.settles_with(heads)?,
            Phase::Chain => self.chains_with(heads)?,
            Phase::Review => self.reviews_with(heads)?,
            Phase::Inventory | Phase::Test | Phase::Report => HashMap::new(),
        };
        for (head, linked) in &mut linked {
            linked.sort_unstable();
            linked.dedup();
            linked.retain(|node| node != head);
        }
        let ready = self.ready(phase, each(linked.values().flatten().copied()))?;
        let entries = self.entries(phase, ready)?;
        Ok(Bundles {
            linked,
            entries: (entries.into_iter())
                .map(|entry| (entry.node, entry))
                .collect(),
        })
    }

    /// The nodes that the ready entries of bundled `phase` about one of `nodes` are about: at
    /// least those of `nodes` such an entry is about.
    pub(in crate::store) fn touched(
        &mut self,
        phase: Phase,
        nodes: &[NodeId],
    ) -> Result<Vec<NodeId>> {
        if nodes.is_empty() || !self.workable(phase) {
            return Ok(Vec::new());
        }
        let graph = &mut self.graph;
        let mut subjects = nodes.to_vec();
        match phase {
            Phase::Settle => {
                graph.depends.load(typed(nodes))?;
                let depended = typed(nodes).flat_map(|flaw| graph.depends.of(flaw));
                subjects.extend(depended.map(|&premise| NodeId::from(premise)));
            }
            Phase::Review => {
                graph.holding.load(typed(nodes))?;
                let premises: Vec<PremiseId> = typed(nodes).collect();
                graph.grounded.load(premises.iter().copied())?;
                let holding = typed(nodes).flat_map(|flaw| graph.holding.of(flaw));
                let resting = (premises.iter()).flat_map(|&premise| graph.grounded.of(premise));
                subjects.extend(holding.chain(resting).map(|&id| NodeId::from(id)));
            }
            _ => {}
        }
        let ready = self.ready(phase, each(subjects))?;
        let kind = phase.subject();
        let about = self.about(ready.into_iter().map(|node| (node, kind)))?;
        Ok(about.into_values().flatten().collect())
    }

    /// What work on each of `nodes`, each of the kind given with it, is about: a premise and
    /// the flaws depending on it, a flaw, or a candidate, its chain's flaws and the premises its
    /// chain rests on that are still open to decision, code premises undecided or owing a
    /// settle. The rest it only reads: a decided premise no settle owes, or a deployment premise,
    /// the user's to answer. One changing under the work moves its basis, so it is owed again.
    /// Work on another node is about none: it holds and is held only by that node.
    pub(in crate::store) fn about(
        &mut self,
        nodes: impl IntoIterator<Item = (NodeId, NodeKind)>,
    ) -> Result<HashMap<NodeId, Vec<NodeId>>> {
        let nodes: Vec<(NodeId, NodeKind)> = nodes.into_iter().collect();
        let of = |kind| {
            let of = nodes.iter().filter(move |(_, found)| *found == kind);
            of.map(|&(node, _)| node)
        };
        let graph = &mut self.graph;
        graph
            .depending
            .load(of(NodeKind::Premise).map(PremiseId::of))?;
        let candidates: Vec<CandidateId> = of(NodeKind::Candidate).map(CandidateId::of).collect();
        if !candidates.is_empty() {
            graph.chain.load(candidates.iter().copied())?;
            graph.grounds.load(candidates.iter().copied())?;
            let premises = candidates.iter().flat_map(|&id| graph.grounds.of(id));
            graph.premise.load(each(premises.copied()))?;
            self.open(Phase::Settle)?;
        }
        let graph = &self.graph;
        let open = |premise: &PremiseId| {
            let standing = graph.premise.one(*premise);
            standing.is_some_and(|standing| {
                standing.code && (standing.undecided || self.owes(Phase::Settle, *premise))
            })
        };
        let about = nodes.iter().map(|&(node, kind)| {
            let mut about = Vec::new();
            match kind {
                NodeKind::Premise => {
                    let flaws = graph.depending.of(PremiseId::of(node)).iter();
                    about.push(node);
                    about.extend(each(flaws.copied()).into_iter().map(NodeId::from));
                }
                NodeKind::Flaw => about.push(node),
                NodeKind::Candidate => {
                    let candidate = CandidateId::of(node);
                    let flaws = graph.chain.of(candidate).iter().copied();
                    let premises = graph.grounds.of(candidate).iter().copied().filter(open);
                    about.push(node);
                    about.extend(each(flaws).into_iter().map(NodeId::from));
                    about.extend(premises.map(NodeId::from));
                }
                _ => {}
            }
            (node, about)
        });
        Ok(about.collect())
    }

    /// The subjects of live tasks.
    pub(in crate::store) fn live(&self) -> &[Live] {
        &self.live
    }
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
        let spent = Spent::default();
        let queued = store.read(|db| {
            let queues = &mut Queues::new(db, &spent)?;
            let mut scan = queues.scan(phase, 100)?;
            let mut nodes = Vec::new();
            loop {
                let entries = queues.next(&mut scan)?;
                if entries.is_empty() {
                    return Ok(nodes);
                }
                nodes.extend(entries.into_iter().map(|entry| entry.node));
            }
        });
        queued.unwrap()
    }

    /// The subjects `phase` owes with no task of it live, and whether each is exhausted.
    pub(in crate::store) fn summary(store: &Store, phase: Phase) -> Vec<(NodeId, bool)> {
        let spent = Spent::default();
        let summary = store.read(|db| Queues::new(db, &spent)?.summary(phase));
        summary.unwrap()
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
        let owed = summary(store, phase);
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
