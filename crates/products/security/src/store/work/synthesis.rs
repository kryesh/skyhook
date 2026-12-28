//! The synthesis of the run's work: what every phase owes, what runs, what two tasks tried
//! without settling, what the user is asked, what stands unproven, what no path reaches,
//! which interfaces wait on an environment and what lies outside the scope.

use std::collections::BTreeMap;
use std::sync::LazyLock;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use skyhook::db::{Cell, Db, Selected};
use skyhook_base::enums::NamedEnum;
use skyhook_base::job::JobId;

use crate::store::ledger::facts;
use crate::store::ledger::fold::unkept;
use crate::store::*;

/// A subject two tasks tried at its current basis, or the scheduler spent there, none live,
/// that still owes the phase.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, JsonSchema)]
pub(crate) struct Exhausted {
    pub(crate) phase: Phase,
    pub(crate) node: NodeId,
    pub(crate) title: String,
    /// The tasks that tried it at its current basis, oldest first.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    #[schemars(transform = skyhook_tools::schema::Absence::List)]
    pub(crate) tasks: Vec<TaskId>,
    /// The last task's child's reply, when a task of it began.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) reply: Option<String>,
}

/// A deployment premise for the user to answer: undecided and not left open while a review
/// waits on it or an unproven verdict stands on it, or carrying a status proposed within
/// scheduled work.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, Selected)]
pub(crate) struct Asked {
    pub(crate) premise: PremiseId,
    pub(crate) title: String,
}

/// A candidate whose unproven verdict stands, with the undecided premises of its chain.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, JsonSchema, Selected)]
pub(crate) struct Unproven {
    pub(crate) candidate: CandidateId,
    pub(crate) title: String,
    #[select(default)]
    pub(crate) premises: Vec<PremiseRef>,
}

/// An interface that unswept paths wait on, with nothing on them a sweep can examine: no
/// environment for any candidate serves it, or the session's sweeps cannot observe interfaces.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, Selected)]
pub(crate) struct Uncovered {
    pub(crate) interface: InterfaceName,
    /// How many paths wait on it.
    pub(crate) paths: u64,
}

#[derive(Clone, Debug, Serialize, JsonSchema)]
pub(crate) struct Synthesis {
    /// Per phase, the subjects owing it that may still start: no task live, not exhausted.
    pub(crate) owed: BTreeMap<Phase, u64>,
    /// Per phase, the subjects of live tasks.
    pub(crate) running: BTreeMap<Phase, u64>,
    pub(crate) exhausted: Vec<Exhausted>,
    pub(crate) asked: Vec<Asked>,
    pub(crate) unproven: Vec<Unproven>,
    /// Components in scope no path steps through.
    pub(crate) unreached: Vec<ComponentId>,
    pub(crate) uncovered: Vec<Uncovered>,
    pub(crate) outside: Outside,
}

/// What a synthesis reports of single nodes beside the work owed, kept as the research
/// records leave it and derived again for the nodes a write can move.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, NamedEnum)]
#[serde(rename_all = "snake_case")]
pub(in crate::store) enum Fact {
    /// A live unretracted path enters outside the scope, or a live candidate starts there.
    Outside,
    /// A live unswept path within the scope waits for something a sweep can examine.
    Waiting,
    /// A deployment premise is for the user to answer, while a live candidate rests on it:
    /// carrying a proposal, or undecided and not left open while the candidate's review waits
    /// on it or its unproven verdict stands on it.
    Asked,
}

/// Per fact, the nodes bound as `?1` it is kept of against the records, or the reverse
/// ([`unkept`]).
static UNKEPT: LazyLock<[String; Fact::ALL.len()]> = LazyLock::new(|| {
    Fact::ALL.map(|fact| {
        let holds = match fact {
            Fact::Outside => format!(
                "CASE n.kind WHEN 'path' THEN (SELECT status!='retracted' FROM path WHERE \
                 node=n.id) AND {} WHEN 'candidate' THEN {} END",
                scope::unscoped("n.id"),
                scope::candidate_outside("n.id")
            ),
            Fact::Waiting => format!(
                "n.kind='path' AND {} AND {}",
                queues::unswept("n.id"),
                queues::unexaminable("n.id")
            ),
            Fact::Asked => format!(
                "EXISTS (SELECT 1 FROM premise_standing p WHERE p.node=n.id AND \
                 p.scope='deployment' AND EXISTS (SELECT 1 FROM ({}) ap JOIN node an ON \
                 an.id=ap.candidate WHERE an.merged_into IS NULL AND (p.proposed IS NOT NULL OR \
                 (p.status='undecided' AND NOT p.left_open AND ({} OR EXISTS (SELECT 1 FROM \
                 candidate_held ak WHERE ak.candidate=ap.candidate AND {} AND NOT {}))))))",
                facts::resting_on("p.node"),
                queues::owing(Phase::Review, "ap.candidate"),
                queues::unproven("ak"),
                scope::candidate_outside("ak.candidate")
            ),
        };
        unkept(&format!("node_fact k ON k.fact='{fact}'"), &holds)
    })
});

/// Derive again whether `fact` holds of each of `nodes`, and keep it.
pub(in crate::store) fn keep(db: &Db, fact: Fact, nodes: &[NodeId]) -> Result<()> {
    const KEPT: [&str; 2] = [
        "DELETE FROM node_fact WHERE fact=?1 AND node IN (SELECT value FROM json_each(?2))",
        "INSERT INTO node_fact(fact,node,kind) SELECT ?1,n.id,n.kind FROM json_each(?2) j CROSS \
         JOIN node n ON n.id=j.value",
    ];
    let unkept = UNKEPT[fact as usize].as_str();
    crate::store::ledger::fold::keep_set(db, unkept, KEPT, fact.as_str(), nodes)
}

/// The deployment premises for the user to answer, oldest first.
fn asked(db: &Db) -> Result<Vec<Asked>> {
    Ok(db.select(
        "SELECT f.node,n.title FROM node_fact f CROSS JOIN node n ON n.id=f.node WHERE \
         f.fact='asked' ORDER BY f.node",
        Vec::new(),
    )?)
}

/// The live recorded components in scope no live path steps through but a retracted one, as
/// `c.node`.
pub(in crate::store) fn unreached() -> String {
    format!(
        "SELECT c.node{} AND NOT EXISTS (SELECT 1 FROM path_step s JOIN node sn ON sn.id=s.path \
         JOIN path sp ON sp.node=s.path WHERE s.component=c.node AND sn.merged_into IS NULL AND \
         sp.status!='retracted')",
        scope::SCOPED
    )
}

/// What a synthesis reads beside the queues: how many interfaces waiting paths run through and
/// how many paths wait on one, the components no path reaches, and each such interface with
/// its waiting paths.
static UNCOVERED: LazyLock<[String; 3]> = LazyLock::new(|| {
    // Each waiting path, as `w.node`, with each interface it runs through, as `xi.interface`.
    let waiting = format!(
        " FROM node_fact w CROSS JOIN interface_location xi ON xi.location IN ({}) WHERE \
         w.fact='waiting'",
        facts::sites("w.node")
    );
    [
        format!("SELECT count(DISTINCT xi.interface),count(DISTINCT w.node){waiting}"),
        format!("{} ORDER BY c.node", unreached()),
        format!(
            "SELECT xi.interface,count(DISTINCT w.node){waiting} GROUP BY xi.interface ORDER BY \
             xi.interface"
        ),
    ]
});

pub(in crate::store) fn summary(db: &Db) -> Result<Summary> {
    let (uncovered, waiting) = stored(db, UNCOVERED[0].as_str(), Vec::new())?;
    let spent = queues::Spent::default();
    let queues = &mut queues::Queues::new(db, &spent)?;
    let owed = Phase::ALL
        .into_iter()
        .map(|phase| Ok((phase, queues.summary(phase)?)));
    Ok(Summary {
        owed: owed.collect::<Result<_>>()?,
        running: Summary::running_subjects(queues.live()),
        asked: asked(db)?,
        uncovered,
        waiting,
    })
}

/// A synthesis as one snapshot finds it, without the replies of its exhausted subjects, with
/// the job of each one's last task: [`Store::synthesis`] reads the replies outside the snapshot.
pub(in crate::store) fn synthesis(
    db: &Db,
    spent: &queues::Spent,
) -> Result<(Synthesis, Vec<Option<JobId>>)> {
    let queues = &mut queues::Queues::new(db, spent)?;
    let work = Phase::ALL
        .into_iter()
        .map(|phase| Ok((phase, queues.work(phase)?)));
    let work: BTreeMap<Phase, queues::Owed> = work.collect::<Result<_>>()?;
    let owed = work
        .iter()
        .map(|(&phase, work)| (phase, work.offered))
        .collect();
    let (exhausted, jobs) = work.into_values().flat_map(|work| work.exhausted).unzip();
    let mut running = BTreeMap::new();
    for live in queues.live() {
        *running.entry(live.phase).or_default() += 1;
    }
    let mut unproven: Vec<Unproven> = db.select(
        "SELECT h.candidate,n.title FROM candidate_held h CROSS JOIN node n ON n.id=h.candidate \
         WHERE h.state='unproven' ORDER BY h.candidate",
        Vec::new(),
    )?;
    let mut premises = reads::undecided_premises(db, unproven.iter().map(|entry| entry.candidate))?;
    for entry in &mut unproven {
        entry.premises = premises.remove(&entry.candidate).unwrap_or_default();
    }
    let synthesis = Synthesis {
        owed,
        unproven,
        running,
        exhausted,
        asked: asked(db)?,
        unreached: db.select(UNCOVERED[1].as_str(), Vec::new())?,
        uncovered: db.select(UNCOVERED[2].as_str(), Vec::new())?,
        outside: scope::outside(db)?,
    };
    Ok((synthesis, jobs))
}

/// Counts per value of the enum in the first column.
pub(in crate::store) fn counts<T: Cell + Ord>(
    db: &Db,
    sql: &'static str,
) -> Result<BTreeMap<T, u64>> {
    let pairs = db.select::<(T, u64)>(sql, Vec::new())?;
    Ok(pairs.into_iter().collect())
}

impl Store {
    /// What every phase owes, what runs, what is exhausted with its last child's reply, the
    /// scheduler's `spent` work included, what the user is asked, what stands unproven, what no
    /// path reaches and what lies outside the scope.
    pub(crate) fn synthesis(&self, spent: &[SpentWork]) -> Result<Synthesis> {
        let spent = &queues::Spent::of(spent);
        let (mut synthesis, jobs) = self.read(|db| synthesis(db, spent))?;
        for (exhausted, job) in synthesis.exhausted.iter_mut().zip(jobs) {
            let texts = job.map(|job| self.0.agent_job_texts(job)).transpose()?;
            exhausted.reply = texts.flatten().and_then(|texts| texts.reply);
        }
        Ok(synthesis)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::tests::{
        HIGH, access, begun, component, end_job, fixture, location, operation, path_from, premise,
        review_at, scenario, state, sweep, text,
    };
    use crate::store::work::queues::tests::queued;

    /// A deployment premise's status counts when recorded outside every task, as the user's
    /// answer relayed; recorded within scheduled work it only proposes one, which the user is
    /// asked until they answer. One answered undecided is left open and asked no more, while an
    /// unanswered one an unproven verdict stands on is asked.
    #[test]
    fn a_deployment_premise_is_answered_outside_scheduled_work() {
        let (_session, store, actor) = fixture();
        let scenario = scenario(&store, &actor, "decoder");
        let deployment = premise(&store, &actor, PremiseScope::Deployment);
        let rests = Edge::FlawPremise {
            flaw: scenario.flaw,
            premise: deployment,
        };
        store.relink(&actor, &[rests], &[]).unwrap();
        let answer = |agent: &AgentId, status| {
            let change = StatusChange::Premise {
                id: deployment,
                status,
            };
            store.set_status(agent, change, &text("answered")).unwrap();
        };
        let read = || {
            let NodeView::Premise(view) = store.node(deployment.into()).unwrap() else {
                panic!("a premise")
            };
            let asked = store.synthesis(&[]).unwrap().asked;
            let asked: Vec<PremiseId> = asked.iter().map(|asked| asked.premise).collect();
            (view.status, view.proposed.map(|p| p.value), asked)
        };
        answer(&actor, PremiseStatus::Holds);
        assert_eq!(read(), (PremiseStatus::Holds, None, vec![]));
        let (reviewer, job, _) = begun(&store, &Begin::Review(Listed::of([scenario.candidate])));
        answer(&reviewer, PremiseStatus::Fails);
        end_job(&store, job);
        assert_eq!(
            read(),
            (
                PremiseStatus::Holds,
                Some(PremiseStatus::Fails),
                vec![deployment]
            )
        );
        answer(&actor, PremiseStatus::Fails);
        assert_eq!(read(), (PremiseStatus::Fails, None, vec![]));

        let parser = crate::store::tests::scenario(&store, &actor, "parser");
        let [open, unanswered] = [(); 2].map(|_| premise(&store, &actor, PremiseScope::Deployment));
        let rests = [open, unanswered].map(|premise| Edge::FlawPremise {
            flaw: parser.flaw,
            premise,
        });
        store.relink(&actor, &rests, &[]).unwrap();
        let asked = || {
            let asked = store.synthesis(&[]).unwrap().asked;
            asked.iter().map(|asked| asked.premise).collect::<Vec<_>>()
        };
        assert_eq!(asked(), [open, unanswered]);
        let left = StatusChange::Premise {
            id: open,
            status: PremiseStatus::Undecided,
        };
        store.set_status(&actor, left, &text("left open")).unwrap();
        assert_eq!(asked(), [unanswered], "left open");
        review_at(&store, parser.candidate, HIGH, Verdict::Unproven);
        assert_eq!(asked(), [unanswered], "an unproven verdict stands on it");
    }

    /// Unproven candidates keep only their own undecided premises, each once even when
    /// both a path and a flaw rely on it.
    #[test]
    fn unproven_candidates_are_listed_with_their_undecided_premises() {
        let (_session, store, actor) = fixture();
        let [first, second] = ["decoder", "parser"].map(|name| scenario(&store, &actor, name));
        let open = premise(&store, &actor, PremiseScope::Code);
        let decided = premise(&store, &actor, PremiseScope::Deployment);
        let other = premise(&store, &actor, PremiseScope::Code);
        let rests = [
            Edge::FlawPremise {
                flaw: first.flaw,
                premise: open,
            },
            Edge::FlawPremise {
                flaw: first.flaw,
                premise: decided,
            },
            Edge::FlawPremise {
                flaw: second.flaw,
                premise: other,
            },
            Edge::PathPremise {
                path: second.path,
                premise: other,
            },
            Edge::PathPremise {
                path: second.path,
                premise: open,
            },
        ];
        store.relink(&actor, &rests, &[]).unwrap();
        let holds = StatusChange::Premise {
            id: decided,
            status: PremiseStatus::Holds,
        };
        store
            .set_status(&actor, holds, &text("the user runs it"))
            .unwrap();
        for candidate in [first, second] {
            sweep(&store, candidate.path);
            review_at(&store, candidate.candidate, HIGH, Verdict::Unproven);
        }
        let unproven = store.synthesis(&[]).unwrap().unproven;
        assert_eq!(
            (unproven.iter())
                .map(|entry| (
                    entry.candidate,
                    entry.premises.iter().map(|p| p.id).collect()
                ))
                .collect::<Vec<(CandidateId, Vec<PremiseId>)>>(),
            [
                (first.candidate, vec![open]),
                (second.candidate, vec![open, other])
            ]
        );
    }

    /// A retracted input state is read in no path's work and counts nowhere: an interface only
    /// it is read on waits on nothing, and the path reading it there is swept by its steps. A
    /// retracted instance state leaves check coverage, and a retracted component is neither
    /// counted nor unreached. Restoring them brings their work back.
    #[test]
    fn retracted_states_and_components_count_nowhere() {
        let (_session, store, actor) = fixture();
        let decoder = scenario(&store, &actor, "decoder");
        let idle = component(&store, &actor, "idle");
        let gateway = component(&store, &actor, "gateway");
        let api = path_from(&store, &actor, "api", &[gateway], operation("gateway-api"));
        let [code, interface] = [decoder.path, api].map(|path| {
            let NodeView::Path(view) = store.node(path.into()).unwrap() else {
                panic!("a path")
            };
            view.states[0].id
        });
        let window = state(&store, &actor, NewState::Instance);
        let write = access(
            decoder.path,
            window,
            Access::Write,
            location("decoder/lib.c", 3),
        );
        store.relink(&actor, &[write], &[]).unwrap();
        let read = || {
            let (coverage, synthesis) = (store.coverage().unwrap(), store.synthesis(&[]).unwrap());
            let counts = (coverage.unchecked, coverage.components, coverage.unreached);
            let uncovered = synthesis.uncovered.len();
            let swept = queued(&store, Phase::Sweep);
            (counts, synthesis.unreached, uncovered, swept)
        };
        let swept = vec![NodeId::from(decoder.path)];
        assert_eq!(read(), ((1, 3, 1), vec![idle], 1, swept.clone()));
        let mark = |change| store.set_status(&actor, change, &text("in error")).unwrap();
        mark(StatusChange::State(StateMark::Retracted { id: window }));
        mark(StatusChange::State(StateMark::Retracted { id: code }));
        mark(StatusChange::State(StateMark::Retracted { id: interface }));
        mark(StatusChange::Component {
            id: idle,
            status: ComponentMark::Retracted,
        });
        let both = vec![decoder.path.into(), api.into()];
        assert_eq!(read(), ((0, 2, 0), vec![], 0, both));
        mark(StatusChange::State(StateMark::Recorded { id: window }));
        mark(StatusChange::State(StateMark::Recorded { id: interface }));
        assert_eq!(read(), ((1, 2, 0), vec![], 1, swept));
    }
}
