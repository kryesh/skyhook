//! What the orchestrator's scheduler starts next: the offered queue entries in pipeline
//! order, leaving out what is running, what running work holds back and later-stage work a
//! ready earlier-stage bundled entry holds back. A bundled entry comes with the ready entries of
//! its bundle, which go to one agent.

use std::collections::{HashMap, HashSet, hash_map::Entry};

use schemars::JsonSchema;
use serde::Serialize;
use skyhook::db::params;
use skyhook_base::bounded::Bounded;
use skyhook_display::config::mode::ModeName;

use crate::store::queues::{Queues, Spent};
use crate::store::*;

/// An entry to start now, with the ready entries its agent takes too.
#[derive(Clone, Debug, Serialize, JsonSchema)]
pub(crate) struct Startable {
    pub(crate) phase: Phase,
    /// The mode that works it
    pub(crate) mode: ModeName,
    #[serde(flatten)]
    pub(crate) entry: QueueEntry,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    #[schemars(transform = skyhook_tools::schema::Absence::List)]
    pub(crate) bundle: Vec<QueueEntry>,
}

/// How many agents the scheduler can start, up to the most `workers` a run takes.
pub(crate) type Slots = Bounded<1, { u16::MAX as u64 }>;

#[derive(Clone, Debug, Serialize, JsonSchema)]
pub(crate) struct Startables {
    pub(crate) items: Vec<Startable>,
    /// A review could start but for your open question to the user
    pub(crate) awaiting_answer: bool,
}

/// What holds other work back: the nodes running or about to start work, and the nodes that
/// work is about. Bundled work and the work sharing a node with it hold each other.
#[derive(Default)]
struct Busy {
    nodes: HashSet<NodeId>,
    /// Each node work is about, and whether bundled work is.
    about: HashMap<NodeId, bool>,
}

impl Busy {
    /// Live tasks' subjects, and nodes the scheduler launched work on, each merged one as the
    /// node it was merged into, which count as bundled work when a bundled phase works their
    /// kind.
    fn running(queues: &mut Queues, launched: &[NodeId]) -> Result<Self> {
        let launched: Vec<(NodeId, NodeKind)> = queues.graph.db.select(
            "SELECT coalesce(n.merged_into,n.id),n.kind FROM json_each(?1) j JOIN node n ON \
             n.id=j.value",
            params![json_list(launched)?],
        )?;
        let launched = launched.into_iter().map(|(node, kind)| {
            let bundled = |phase: &Phase| phase.bundled() && phase.subject() == kind;
            (node, kind, Phase::ALL.iter().any(bundled))
        });
        let live = queues.live().iter();
        let live = live.map(|live| (live.node, live.phase.subject(), live.phase.bundled()));
        let work: Vec<(NodeId, NodeKind, bool)> = live.chain(launched).collect();
        let about = queues.about(work.iter().map(|&(node, kind, _)| (node, kind)))?;
        let mut busy = Self::default();
        for (node, _, bundled) in work {
            busy.hold(node, bundled, &about[&node]);
        }
        Ok(busy)
    }

    fn start(&mut self, phase: Phase, entry: &QueueEntry) {
        self.hold(entry.node, phase.bundled(), &entry.about);
    }

    fn hold(&mut self, node: NodeId, bundled: bool, about: &[NodeId]) {
        self.nodes.insert(node);
        for &about in about {
            *self.about.entry(about).or_default() |= bundled;
        }
    }

    fn holds(&self, phase: Phase, entry: &QueueEntry) -> bool {
        self.nodes.contains(&entry.node)
            || (entry.about.iter()).any(|about| {
                (self.about.get(about)).is_some_and(|&bundled| bundled || phase.bundled())
            })
    }
}

/// Whether a ready entry of each bundled phase is about a node, learnt once for each node
/// something asks of. An entry found for one node answers for every other node it is about, too.
#[derive(Default)]
struct Claims(HashMap<(Phase, NodeId), bool>);

impl Claims {
    /// Learn which of the nodes `entries` of `phase` are about a ready entry of an earlier-stage
    /// bundled phase is about too.
    fn touch<'a>(
        &mut self,
        queues: &mut Queues,
        phase: Phase,
        entries: impl Iterator<Item = &'a QueueEntry> + Clone,
    ) -> Result<()> {
        let earlier = |earlier: &Phase| {
            earlier.bundled()
                && earlier.stage() < phase.stage()
                && queues::is_about(earlier.subject())
        };
        for earlier in Phase::ALL.into_iter().filter(earlier) {
            let mut asked = Vec::new();
            for &node in entries.clone().flat_map(|entry| &entry.about) {
                if let Entry::Vacant(unasked) = self.0.entry((earlier, node)) {
                    unasked.insert(false);
                    asked.push(node);
                }
            }
            for node in queues.touched(earlier, &asked)? {
                self.0.insert((earlier, node), true);
            }
        }
        Ok(())
    }

    /// Whether `entry` of `phase` waits: running work holds it, or a ready earlier-stage bundled
    /// entry is about a node it is about, as [`Self::touch`] learnt.
    fn waits(&self, phase: Phase, entry: &QueueEntry, busy: &Busy) -> bool {
        busy.holds(phase, entry)
            || (entry.about.iter()).any(|node| {
                Phase::ALL.iter().any(|&earlier| {
                    earlier.stage() < phase.stage() && self.0.get(&(earlier, *node)) == Some(&true)
                })
            })
    }
}

impl Store {
    /// The first `limit` of the work that can start now, earliest pipeline stage first: what the
    /// queues offer (no live task, not exhausted, counting `spent` work exhausted while owed at
    /// its basis), none of `running` (launched, perhaps not yet begun) or held back by it or by
    /// live tasks, and nothing a ready earlier-stage bundled entry touches. A bundled entry
    /// carries every other such entry of its bundle, and what is listed holds back the rest as
    /// running work would. No review is listed while the root's question to the user is open: the
    /// answer can change what it rests on.
    pub(crate) fn startable(
        &self,
        running: &[NodeId],
        spent: &[SpentWork],
        limit: Slots,
    ) -> Result<Startables> {
        let wanted = u64::from(limit) as usize;
        let spent = &Spent::of(spent);
        self.read(|db| {
            let queues = &mut Queues::new(db, spent)?;
            let mut claims = Claims::default();
            let mut busy = None;
            let mut items = Vec::new();
            let mut awaiting_answer = false;
            'phases: for phase in Phase::ALL {
                let mut scan = queues.scan(phase, wanted)?;
                // Only a review waits for the answer, and only one that could start asks.
                let mut asking = (phase != Phase::Review).then_some(false);
                loop {
                    let mut heads = queues.next(&mut scan)?;
                    if heads.is_empty() {
                        break;
                    }
                    let busy = match &mut busy {
                        Some(busy) => busy,
                        None => busy.insert(Busy::running(queues, running)?),
                    };
                    claims.touch(queues, phase, heads.iter())?;
                    // What starts holds back what follows it, so the bundles of as many heads
                    // as may still start are read together, and each head is asked again in its
                    // turn.
                    loop {
                        heads.retain(|head| !claims.waits(phase, head, busy));
                        if heads.is_empty() {
                            break;
                        }
                        let asking = match asking {
                            Some(asking) => asking,
                            None => *asking.insert(queues::asking(db)?),
                        };
                        if phase == Phase::Review && asking {
                            awaiting_answer = true;
                            continue 'phases;
                        }
                        let next = heads.len().min(wanted - items.len());
                        let next: Vec<QueueEntry> = heads.drain(..next).collect();
                        let nodes: Vec<NodeId> = next.iter().map(|head| head.node).collect();
                        let bundles = match phase.bundled() {
                            true => Some(queues.bundles(phase, &nodes)?),
                            false => None,
                        };
                        if let Some(bundles) = &bundles {
                            claims.touch(queues, phase, bundles.entries())?;
                        }
                        for head in next {
                            if claims.waits(phase, &head, busy) {
                                continue;
                            }
                            let bundle = bundles.iter().flat_map(|bundles| bundles.of(head.node));
                            let bundle = bundle.filter(|entry| !claims.waits(phase, entry, busy));
                            let bundle: Vec<QueueEntry> = bundle.cloned().collect();
                            let entries = std::iter::once(&head).chain(&bundle);
                            let nodes: Vec<NodeId> =
                                entries.clone().map(|entry| entry.node).collect();
                            entries.for_each(|entry| busy.start(phase, entry));
                            items.push(Startable {
                                phase,
                                mode: queues.mode(phase, &nodes)?,
                                entry: head,
                                bundle,
                            });
                            if items.len() == wanted {
                                break 'phases;
                            }
                        }
                    }
                }
            }
            Ok(Startables {
                items,
                awaiting_answer,
            })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::tests::{
        HIGH, Scenario, access, assess, begun, candidate, check, component, decide, end_job,
        fixture, flaw, input_state, location, operation, path, premise, review_at, route, scenario,
        serve, state, sweep, text, validated,
    };
    use crate::store::work::queues::tests::{exhaust, queued};

    /// Ready work starts in pipeline order: settling looks at premises sharing a flaw go to one
    /// agent and hold back the review of the candidate resting on them, running work holds
    /// what shares a node with it, and decided premises release the review.
    #[test]
    fn startable_work_follows_the_pipeline_and_its_holds() {
        let (_session, store, actor) = fixture();
        let scenario = scenario(&store, &actor, "decoder");
        sweep(&store, scenario.path);
        assess(&store, scenario.candidate, HIGH);
        let premises = [(); 2].map(|_| premise(&store, &actor, PremiseScope::Code));
        let links = premises.map(|premise| Edge::FlawPremise {
            flaw: scenario.flaw,
            premise,
        });
        store.relink(&actor, &links, &[]).unwrap();
        let [first, second] = premises.map(NodeId::from);
        let started = |running: &[NodeId]| {
            let page = store.startable(running, &[], Bounded::new::<10>()).unwrap();
            (page.items.into_iter())
                .map(|item| {
                    let bundle = item.bundle.iter().map(|entry| entry.node).collect();
                    (item.entry.node, bundle)
                })
                .collect::<Vec<(NodeId, Vec<NodeId>)>>()
        };
        assert_eq!(started(&[]), [(first, vec![second])]);
        assert!(started(&[first]).is_empty());
        for premise in premises {
            decide(&store, premise, PremiseStatus::Holds);
        }
        assert_eq!(started(&[]), [(scenario.candidate.into(), Vec::new())]);
    }

    /// The heads `startable` offers in `phase`, each with its bundle.
    fn bundles(store: &Store, phase: Phase) -> Vec<(NodeId, Vec<NodeId>)> {
        let page = store.startable(&[], &[], Bounded::new::<10>()).unwrap();
        (page.items.into_iter())
            .filter(|item| item.phase == phase)
            .map(|item| {
                let bundle = item.bundle.iter().map(|entry| entry.node).collect();
                (item.entry.node, bundle)
            })
            .collect()
    }

    /// Paths go to sweeping with every other keyed on the state each keys on, the handed state
    /// it accesses that the most paths access, else such an instance state: a path accessing a
    /// lower instance state, or a lower handed state only it accesses, goes with the other
    /// readers of the shared handed state it reads, never joined through the instance state. A
    /// path accessing none goes alone. Once the sweeps are done, checks go with every other keyed
    /// on the handed state each keys on: an instance state written on a path accessing a handed
    /// state goes with it, one only read there, or written where none is accessed, alone.
    #[test]
    fn sweeps_and_checks_bundle_by_their_key_state() {
        let (_session, store, actor) = fixture();
        let decoder = component(&store, &actor, "decoder");
        let [first, shared, second, apart] = ["first", "shared", "second", "apart"]
            .map(|name| path(&store, &actor, name, &[decoder]));
        let [window, token, carry, ring] = [
            NewState::Instance,
            NewState::Handed,
            NewState::Handed,
            NewState::Instance,
        ]
        .map(|scope| state(&store, &actor, scope));
        let at = location("decoder/lib.c", 9);
        let accesses = [
            access(first, window, Access::Write, at.clone()),
            access(shared, window, Access::Read, at.clone()),
            access(shared, token, Access::Read, at.clone()),
            access(shared, carry, Access::Read, at.clone()),
            access(second, carry, Access::Read, at.clone()),
            access(second, ring, Access::Write, at.clone()),
            access(shared, ring, Access::Read, at),
        ];
        store.relink(&actor, &accesses, &[]).unwrap();
        let started = || {
            let page = store.startable(&[], &[], Bounded::new::<10>()).unwrap();
            (page.items.into_iter())
                .map(|item| {
                    let bundle = item.bundle.iter().map(|entry| entry.node).collect();
                    (item.phase, item.entry.node, bundle)
                })
                .collect::<Vec<(Phase, NodeId, Vec<NodeId>)>>()
        };
        let [first, shared, second, apart] = [first, shared, second, apart].map(NodeId::from);
        let [window, token, carry, ring] = [window, token, carry, ring].map(NodeId::from);
        assert_eq!(
            started(),
            [
                (Phase::Sweep, first, vec![]),
                (Phase::Sweep, shared, vec![second]),
                (Phase::Sweep, apart, vec![]),
            ]
        );
        for path in [first, shared, second, apart] {
            sweep(&store, PathId(path.0));
        }
        assert_eq!(
            started(),
            [
                (Phase::Check, window, vec![]),
                (Phase::Check, token, vec![]),
                (Phase::Check, carry, vec![ring]),
            ]
        );
    }

    /// A handle one path is handed in code and another takes back at an interface bundles their
    /// sweeps once an environment serves it, for one agent that can observe the target.
    #[test]
    fn a_bundle_with_an_interface_to_observe_goes_to_one_probe() {
        let (_session, store, actor) = fixture();
        component(&store, &actor, "gateway");
        let handler = component(&store, &actor, "handler");
        let [issue, redeem] =
            ["issue", "redeem"].map(|name| path(&store, &actor, name, &[handler]));
        let api = operation("gateway-api");
        let input = input_state(&store, &actor, "ticket", api.clone(), Trust::Untrusted);
        let token = state(&store, &actor, NewState::Handed);
        let opaque = route(&store, &actor, "opaque", &[handler], None);
        let accesses = [
            access(issue, token, Access::Write, location("handler/lib.c", 3)),
            access(redeem, token, Access::Read, location("handler/lib.c", 9)),
            access(opaque, token, Access::Read, api.clone()),
            access(opaque, input, Access::Read, api),
        ];
        store.relink(&actor, &accesses, &[]).unwrap();
        let started = || {
            let page = (store.startable(&[], &[], Bounded::new::<10>())).unwrap();
            (page.items.into_iter())
                .filter(|item| item.phase == Phase::Sweep)
                .map(|item| {
                    let bundle = item.bundle.iter().map(|entry| entry.node).collect();
                    (item.mode.to_string(), item.entry.node, bundle)
                })
                .collect::<Vec<(String, NodeId, Vec<NodeId>)>>()
        };
        let [issue, redeem, opaque] = [issue, redeem, opaque].map(NodeId::from);
        assert_eq!(started(), [("sweep".to_owned(), issue, vec![redeem])]);
        serve(&store, &actor, &["gateway-api"]).unwrap();
        assert_eq!(
            started(),
            [("probe".to_owned(), issue, vec![redeem, opaque])]
        );
    }

    /// Candidates go to review with the rest of their root group, not with another root's
    /// candidate that only shares a flaw, which waits for the group it shares it with. A
    /// candidate whose flaw owes a ready chain waits for it as its group's partner too: its
    /// group's review starts without it.
    #[test]
    fn reviews_bundle_by_root_group() {
        let (_session, store, actor) = fixture();
        let (first, other) = (
            scenario(&store, &actor, "decoder"),
            scenario(&store, &actor, "parser"),
        );
        let next = flaw(&store, &actor, first.component);
        let variant = candidate(&store, &actor, first.path, &[first.flaw, next]);
        let crossing = candidate(&store, &actor, other.path, &[other.flaw, first.flaw]);
        let window = state(&store, &actor, NewState::Instance);
        let write = access(
            first.path,
            window,
            Access::Write,
            location("decoder/lib.c", 3),
        );
        store.relink(&actor, &[write], &[]).unwrap();
        for path in [first.path, other.path] {
            sweep(&store, path);
        }
        let basis = premise(&store, &actor, PremiseScope::Code);
        decide(&store, basis, PremiseStatus::Holds);
        check(&store, window, &[basis]);
        for candidate in [first.candidate, other.candidate, variant, crossing] {
            assess(&store, candidate, HIGH);
        }
        assert_eq!(
            bundles(&store, Phase::Review),
            [
                (first.candidate.into(), vec![variant.into()]),
                (other.candidate.into(), Vec::new())
            ]
        );
        let wrong = Edge::FlawState {
            flaw: next,
            state: window,
        };
        store.relink(&actor, &[wrong], &[]).unwrap();
        assert_eq!(bundles(&store, Phase::Chain), [(next.into(), Vec::new())]);
        assert_eq!(
            bundles(&store, Phase::Review),
            [first.candidate, other.candidate].map(|candidate| (candidate.into(), Vec::new()))
        );
    }

    /// A candidate's work is about the premises of its chain still open to decision: the reviews
    /// of two root groups sharing a decided code premise and an answered deployment premise start
    /// together, and sharing an undecided code premise either may decide, its settle exhausted,
    /// one at a time. Once other work disputes the decided premise, both wait for its settle.
    #[test]
    fn reviews_hold_each_other_only_on_premises_open_to_decision() {
        let (_session, store, actor) = fixture();
        let [first, other] = ["decoder", "parser"].map(|name| scenario(&store, &actor, name));
        let [decided, open] = [(); 2].map(|_| premise(&store, &actor, PremiseScope::Code));
        let answered = premise(&store, &actor, PremiseScope::Deployment);
        let links: Vec<Edge> = ([first, other].iter())
            .flat_map(|scenario| {
                [
                    Edge::PathPremise {
                        path: scenario.path,
                        premise: decided,
                    },
                    Edge::FlawPremise {
                        flaw: scenario.flaw,
                        premise: answered,
                    },
                ]
            })
            .collect();
        store.relink(&actor, &links, &[]).unwrap();
        decide(&store, decided, PremiseStatus::Holds);
        let answer = StatusChange::Premise {
            id: answered,
            status: PremiseStatus::Holds,
        };
        store
            .set_status(&actor, answer, &text("the user runs it"))
            .unwrap();
        for scenario in [first, other] {
            sweep(&store, scenario.path);
            assess(&store, scenario.candidate, HIGH);
        }
        let review = |scenario: Scenario| (NodeId::from(scenario.candidate), Vec::new());
        assert_eq!(
            bundles(&store, Phase::Review),
            [review(first), review(other)]
        );
        let shared = [first, other].map(|scenario| Edge::PathPremise {
            path: scenario.path,
            premise: open,
        });
        store.relink(&actor, &shared, &[]).unwrap();
        exhaust(&store, &Begin::Settle(Listed::of([open])));
        assert_eq!(bundles(&store, Phase::Review), [review(first)]);
        let seen = NewEvidence {
            location: None,
            environment: None,
            stance: Stance::Contradicts,
            note: text("seen otherwise"),
        };
        store.evidence(&actor, decided.into(), &[seen]).unwrap();
        let page = (store.startable(&[], &[], Bounded::new::<10>())).unwrap();
        let started: Vec<_> = (page.items.iter())
            .map(|item| (item.phase, item.entry.node))
            .collect();
        assert_eq!(started, [(Phase::Settle, decided.into())]);
    }

    /// Work on a subject merged away is worked as the node it was merged into: a live task's
    /// leaves that node unoffered and holds back what shares a node with it, and so does work
    /// the scheduler launched before its child began.
    #[test]
    fn running_work_holds_the_node_its_subject_was_merged_into() {
        let (_session, store, actor) = fixture();
        let (merged, kept) = (scenario(&store, &actor, "a"), scenario(&store, &actor, "b"));
        for path in [merged.path, kept.path] {
            sweep(&store, path);
        }
        let code = premise(&store, &actor, PremiseScope::Code);
        let link = Edge::FlawPremise {
            flaw: kept.flaw,
            premise: code,
        };
        store.relink(&actor, &[link], &[]).unwrap();
        let (_, job, _) = begun(&store, &Begin::Review(Listed::of([merged.candidate])));
        let merge = Merge {
            node: merged.candidate.into(),
            into: kept.candidate.into(),
            note: text("same"),
        };
        store.merge(&actor, &merge).unwrap();
        assert!(queued(&store, Phase::Review).is_empty());
        let started = |running: &[NodeId]| {
            let page = (store.startable(running, &[], Bounded::new::<10>())).unwrap();
            (page.items.iter())
                .map(|item| (item.phase, item.entry.node))
                .collect::<Vec<_>>()
        };
        let unchained = [(Phase::Chain, merged.flaw.into())];
        assert_eq!(
            started(&[]),
            unchained,
            "only the flaw the merge left unchained starts"
        );
        end_job(&store, job);
        assert_eq!(started(&[merged.candidate.into()]), unchained, "launched");
    }

    /// A test spent on children that never began is exhausted for the run though no task of it
    /// exists, and holds back nothing: its root group's next test starts, beside another root's,
    /// and each root's report once its group's tests are spent.
    #[test]
    fn a_spent_test_releases_its_root_group() {
        let (_session, store, actor) = fixture();
        let first = validated(&store, &actor, "decoder");
        let sibling = candidate(&store, &actor, first.path, &[first.flaw]);
        review_at(&store, sibling, HIGH, Verdict::Validated);
        let other = validated(&store, &actor, "parser");
        for path in [first.path, other.path] {
            sweep(&store, path);
        }
        let started = |spent: &[SpentWork]| {
            let page = (store.startable(&[], spent, Bounded::new::<10>())).unwrap();
            (page.items.into_iter())
                .map(|item| SpentWork {
                    phase: item.phase,
                    node: item.entry.node,
                    basis: item.entry.basis,
                })
                .collect::<Vec<_>>()
        };
        let nodes = |work: &[SpentWork]| -> Vec<(Phase, NodeId)> {
            work.iter().map(|work| (work.phase, work.node)).collect()
        };
        let [lead, beside] = started(&[])[..] else {
            panic!("each root group's lead test starts")
        };
        assert_eq!(
            nodes(&[lead, beside]),
            [first.candidate, other.candidate].map(|test| (Phase::Test, test.into()))
        );
        let [next, _] = started(&[lead])[..] else {
            panic!("the spent lead releases its group's next test")
        };
        assert_eq!(nodes(&[next]), [(Phase::Test, sibling.into())]);
        let spent = [lead, next, beside];
        assert_eq!(
            nodes(&started(&spent)),
            [first.flaw, other.flaw].map(|flaw| (Phase::Report, flaw.into()))
        );
        let exhausted = store.synthesis(&spent).unwrap().exhausted;
        let mut exhausted: Vec<_> = (exhausted.iter())
            .map(|entry| (entry.phase, entry.node, entry.tasks.len()))
            .collect();
        exhausted.sort();
        let mut expected: Vec<_> = (spent.iter())
            .map(|work| (work.phase, work.node, 0))
            .collect();
        expected.sort();
        assert_eq!(exhausted, expected);
    }
}
