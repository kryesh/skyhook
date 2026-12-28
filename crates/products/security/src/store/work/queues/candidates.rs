//! Candidate work: candidates owing a review or a test.

use std::cmp::Reverse;

use super::*;
use crate::store::graph::loaded::Candidate;

/// Candidate `c` owes a review: it starts within the scope, no failing deployment premise
/// excludes it, and no assessment stands, or it is assessed at or above the threshold with no
/// verdict standing; or a result recorded since outside its review proposes another. One
/// assessed below the threshold needs no verdict.
/// In a WHERE clause SQLite can skip the expensive verdict check in that case.
pub(super) fn review_owed(c: &str) -> String {
    format!(
        "(NOT {} AND EXISTS (SELECT 1 FROM candidate_state vk WHERE vk.candidate={c} AND \
         vk.state!='excluded' AND (NOT vk.assessed_current OR vk.assessment_proposed IS NOT NULL \
         OR (vk.shortlisted AND (NOT vk.reviewed_current OR vk.verdict_proposed IS NOT NULL)))))",
        scope::candidate_outside(c)
    )
}

/// Candidate `c`'s settling test settles its testing: a confirmed one while its chain is
/// uncontradicted, which `demonstrated` reads, and an unavailable or failed one until an
/// environment its tests rest on is recorded after it. A verdict of another value or a change
/// of its chain or actions leaves it unsettled.
pub(in crate::store) fn settled(c: &str, demonstrated: &str) -> String {
    format!(
        "ifnull((SELECT CASE st.result WHEN 'confirmed' THEN {demonstrated} ELSE NOT EXISTS \
         (SELECT 1 FROM ({}) sb JOIN event se ON se.id=sb.event WHERE sb.event>st.event AND \
         se.kind='environment') END FROM test st WHERE st.id={}),0)",
        bearing::stream(Phase::Test, "st.candidate"),
        facts::settling_test(c)
    )
}

/// Row `k` of `candidate_held` has a standing unproven verdict.
pub(in crate::store) fn unproven(k: &str) -> String {
    format!("{k}.state IN ('unproven','conditional')")
}

/// A test may be owed for any in-scope, reportable candidate with no test settling it.
/// [`Queues::select_tests`] decides which it goes to as the queue is read.
pub(super) fn test_open(c: &str) -> String {
    format!(
        "EXISTS (SELECT 1 FROM candidate_held tk WHERE tk.candidate={c} AND {} AND NOT {} AND \
         NOT {})",
        views::scenario("tk.state"),
        scope::candidate_outside("tk.candidate"),
        settled("tk.candidate", "tk.demonstrated")
    )
}

/// A candidate's place in line for a test: the most severe goes first, then the oldest, so the
/// first in line has the greatest.
type Place = (i64, Reverse<CandidateId>);

/// How a root group's testing stands.
#[derive(Clone, Copy)]
struct Group {
    /// The highest rank a member demonstrates: a demonstration covers members of its rank or
    /// lower, even conditional ones that it does not mark noted.
    demonstrated: Option<i64>,
    /// The first in line of those contending for the group's test: the upheld members a test may
    /// be owed for that no demonstration covers and no two tasks exhausted.
    first: Option<(Option<i64>, Reverse<CandidateId>)>,
}

impl Group {
    /// No demonstration covers `member`, whose validation or conditional verdict stands.
    fn uncovered(&self, member: &Candidate) -> bool {
        let above = |covered| member.rank.is_some_and(|rank| covered < rank);
        member.upheld && self.demonstrated.is_none_or(above)
    }
}

/// Which of the candidates a test may be owed for it goes to, as one call learns it.
#[derive(Default)]
pub(super) struct Tests {
    /// Whether a test goes to each candidate asked about.
    pub(super) selected: HashMap<NodeId, bool>,
    groups: HashMap<FlawId, Group>,
    /// For each premise asked about that reading left undecided, its settle exhausted, the first
    /// in line for the one test that tries it, of the unproven candidates resting on it that
    /// start within the scope and whose test is not exhausted; none for another premise.
    blocking: HashMap<PremiseId, Option<Option<Place>>>,
}

impl Queues<'_> {
    /// Hold how the testing of the group of each of `roots` stands.
    fn load_groups(&mut self, roots: impl IntoIterator<Item = FlawId>) -> Result<()> {
        let groups = &self.tests.groups;
        let roots = each(roots.into_iter().filter(|root| !groups.contains_key(root)));
        self.open(Phase::Test)?;
        let graph = &mut self.graph;
        graph.rooted.load(roots.iter().copied())?;
        let members = roots.iter().flat_map(|&root| graph.rooted.of(root));
        graph.candidate.load(Vec::from_iter(members.copied()))?;
        let graph = &self.graph;
        let members = |graph: &'_ Graph<'_>, root: FlawId| {
            let members = graph.rooted.of(root).iter();
            let members = members.filter_map(|&id| Some((id, *graph.candidate.one(id)?)));
            members.collect::<Vec<(CandidateId, Candidate)>>()
        };
        let mut groups = Vec::new();
        for &root in &roots {
            let mut members = members(graph, root);
            let demonstrating = members
                .iter()
                .filter(|(_, of)| of.upheld && of.demonstrated);
            let group = Group {
                demonstrated: demonstrating.filter_map(|(_, of)| of.rank).max(),
                first: None,
            };
            members.retain(|(id, of)| group.uncovered(of) && self.owes(Phase::Test, *id));
            groups.push((root, group, members));
        }
        let unsettled = groups.iter().flat_map(|(_, _, members)| members);
        self.resolve(
            Phase::Test,
            Vec::from_iter(unsettled.map(|&(id, _)| id.into())),
        )?;
        for (root, mut group, members) in groups {
            let contending = members
                .iter()
                .filter(|(id, _)| self.unexhausted(Phase::Test, *id));
            group.first = contending.map(|(id, of)| (of.rank, Reverse(*id))).max();
            self.tests.groups.insert(root, group);
        }
        Ok(())
    }

    /// Hold which of `premises` block their candidates, and the first in line to test each.
    fn load_blocking(&mut self, premises: impl IntoIterator<Item = PremiseId>) -> Result<()> {
        let blocking = &self.tests.blocking;
        let premises = each(premises.into_iter().filter(|id| !blocking.contains_key(id)));
        self.open(Phase::Settle)?;
        self.graph.premise.load(premises.iter().copied())?;
        let undecided = |id: &PremiseId| self.graph.premise.one(*id).is_some_and(|of| of.undecided);
        let mut blocking = premises.clone();
        blocking.retain(|id| undecided(id) && self.owes(Phase::Settle, *id));
        self.resolve(Phase::Settle, blocking.iter().map(|&id| id.into()))?;
        blocking.retain(|&id| !self.unexhausted(Phase::Settle, id));
        let graph = &mut self.graph;
        graph.grounded.load(blocking.iter().copied())?;
        let resting = blocking.iter().flat_map(|&id| graph.grounded.of(id));
        let mut contending = each(resting.copied());
        graph.candidate.load(contending.iter().copied())?;
        let place = |graph: &Graph, id: CandidateId| {
            let unproven = graph.candidate.one(id).filter(|of| of.unproven);
            Some((unproven?.rank?, Reverse(id)))
        };
        contending.retain(|&id| place(graph, id).is_some());
        graph.outside.load(contending.iter().copied())?;
        contending.retain(|&id| !graph.outside.holds(id));
        self.resolve(Phase::Test, contending.iter().map(|&id| id.into()))?;
        contending.retain(|&id| self.unexhausted(Phase::Test, id));
        let graph = &self.graph;
        let first = |premise| {
            let resting = graph.grounded.of(premise).iter();
            let contending = resting.filter(|id| contending.binary_search(id).is_ok());
            contending.filter_map(|&id| place(graph, id)).max()
        };
        self.tests
            .blocking
            .extend(premises.into_iter().map(|premise| {
                let blocks = blocking.binary_search(&premise).is_ok();
                (premise, blocks.then(|| first(premise)))
            }));
        Ok(())
    }

    /// Of `candidates`, which a test may be owed for, take those it goes to: an unsettled
    /// validated or conditional one unless a contender of its group precedes it, exhausted ones
    /// too, which can precede the first; and an unproven one that leads the test of a premise
    /// blocking it, which no other comes before it for, more severe, or as severe and older.
    /// What reading could not settle is tried by one test, and the rest wait for what it decides.
    pub(super) fn select_tests(&mut self, candidates: &[NodeId]) -> Result<()> {
        let selected = &self.tests.selected;
        let unasked =
            typed(candidates).filter(|&id: &CandidateId| !selected.contains_key(&id.into()));
        let candidates: Vec<CandidateId> = unasked.collect();
        if candidates.is_empty() {
            return Ok(());
        }
        self.graph.candidate.load(candidates.iter().copied())?;
        let standing = |graph: &Graph, id: CandidateId| graph.candidate.one(id).copied();
        let of = candidates
            .iter()
            .filter_map(|&id| standing(&self.graph, id));
        self.load_groups(Vec::from_iter(of.filter_map(|of| of.root)))?;
        let mut blocked = candidates.clone();
        blocked
            .retain(|&id| standing(&self.graph, id).is_some_and(|of| of.state == Status::Unproven));
        self.graph.grounds.load(blocked.iter().copied())?;
        let resting = blocked.iter().flat_map(|&id| self.graph.grounds.of(id));
        self.load_blocking(Vec::from_iter(resting.copied()))?;
        let (graph, tests) = (&self.graph, &mut self.tests);
        for id in candidates {
            let goes = standing(graph, id).is_some_and(|of| {
                let group = of.root.and_then(|root| tests.groups.get(&root));
                let leads = group.is_some_and(|group| {
                    let precedes = |first: (Option<i64>, _)| match (of.rank, first.0) {
                        (Some(_), Some(_)) => first > (of.rank, Reverse(id)),
                        _ => true,
                    };
                    group.uncovered(&of) && !group.first.is_some_and(precedes)
                });
                let tries = |premise: &PremiseId| {
                    let precedes = |first| of.rank.is_some_and(|rank| first > (rank, Reverse(id)));
                    tests.blocking[premise].is_some_and(|first| !first.is_some_and(precedes))
                };
                leads || blocked.contains(&id) && graph.grounds.of(id).iter().any(tries)
            });
            tests.selected.insert(id.into(), goes);
        }
        Ok(())
    }

    /// Those of `candidates` whose review waits: a path one performs owes a pending sweep, or a
    /// premise of its chain is undecided while the user is asked it, unless they left it open, or
    /// a settling look at it is pending.
    pub(super) fn waiting_reviews(&mut self, candidates: &[NodeId]) -> Result<HashSet<NodeId>> {
        let ids: Vec<CandidateId> = typed(candidates).collect();
        let graph = &mut self.graph;
        graph.actions.load(ids.iter().copied())?;
        graph.grounds.load(ids.iter().copied())?;
        let resting = each(ids.iter().flat_map(|&id| graph.grounds.of(id)).copied());
        graph.premise.load(resting.iter().copied())?;
        let performed = ids.iter().flat_map(|&id| graph.actions.of(id));
        let performed = each(performed.copied());
        self.ask(Phase::Sweep, performed)?;
        self.ask(Phase::Settle, resting)?;
        let graph = &self.graph;
        let blocks = |premise: &PremiseId| {
            graph.premise.one(*premise).is_some_and(|of| {
                of.undecided && (!of.code && !of.left_open || self.pending(Phase::Settle, *premise))
            })
        };
        let waits = |id: &CandidateId| {
            let mut performed = graph.actions.of(*id).iter();
            performed.any(|&path| self.pending(Phase::Sweep, path))
                || graph.grounds.of(*id).iter().any(blocks)
        };
        Ok(ids.into_iter().filter(waits).map(NodeId::from).collect())
    }

    /// Those of `candidates` whose test waits: a settling look at a premise its chain rests on is
    /// pending.
    pub(super) fn waiting_tests(&mut self, candidates: &[NodeId]) -> Result<HashSet<NodeId>> {
        let settling = self.settling(typed(candidates).collect())?;
        Ok(settling.into_iter().map(NodeId::from).collect())
    }

    /// Those of `candidates` whose chain rests on a premise with a settling look pending.
    pub(super) fn settling(
        &mut self,
        mut candidates: Vec<CandidateId>,
    ) -> Result<Vec<CandidateId>> {
        self.graph.grounds.load(candidates.iter().copied())?;
        let resting = candidates.iter().flat_map(|&id| self.graph.grounds.of(id));
        self.ask(Phase::Settle, each(resting.copied()))?;
        candidates.retain(|&id| {
            let resting = self.graph.grounds.of(id);
            resting
                .iter()
                .any(|&premise| self.pending(Phase::Settle, premise))
        });
        Ok(candidates)
    }

    /// The candidates bundled with each of `heads`, by root group: every one sharing its root
    /// flaw.
    pub(super) fn reviews_with(
        &mut self,
        heads: &[NodeId],
    ) -> Result<HashMap<NodeId, Vec<NodeId>>> {
        let graph = &mut self.graph;
        graph.candidate.load(typed(heads))?;
        let root = |graph: &Graph, head: NodeId| graph.candidate.one(CandidateId::of(head))?.root;
        graph.rooted.load(Vec::from_iter(
            heads.iter().filter_map(|&head| root(graph, head)),
        ))?;
        let group = |head: NodeId| {
            let group = root(graph, head).map_or(&[][..], |root| graph.rooted.of(root));
            group.iter().map(|&member| NodeId::from(member)).collect()
        };
        Ok(heads.iter().map(|&head| (head, group(head))).collect())
    }
}

/// Which other candidate each of `candidates` waits behind, and why; none for the rest: the
/// demonstrated member of its root group that notes it, the member its group's test goes to
/// first while it contends for one, or the more severe candidate tested for one of its blocking
/// premises, with that premise, while no test of its own settles it.
pub(in crate::store) fn behind(db: &Db, candidates: &[NodeId]) -> Result<Vec<(NodeId, Behind)>> {
    let spent = Spent::default();
    let queues = &mut Queues::new(db, &spent)?;
    let ids: Vec<CandidateId> = typed(candidates).collect();
    queues.graph.candidate.load(ids.iter().copied())?;
    let standing = |graph: &Graph, id: CandidateId| graph.candidate.one(id).copied();
    let of = ids.iter().filter_map(|&id| standing(&queues.graph, id));
    queues.load_groups(Vec::from_iter(of.filter_map(|of| of.root)))?;
    queues.graph.grounds.load(ids.iter().copied())?;
    let resting = ids.iter().flat_map(|&id| queues.graph.grounds.of(id));
    queues.load_blocking(Vec::from_iter(resting.copied()))?;
    // The candidate tested first for a premise blocking `id`, more severe or as severe and
    // older, with the lowest such premise.
    let tested = |queues: &Queues, id: CandidateId, of: &Candidate| {
        let place = (of.rank?, Reverse(id));
        let mut lead: Option<(Place, PremiseId)> = None;
        for &premise in queues.graph.grounds.of(id) {
            let first = queues.tests.blocking[&premise].flatten();
            if let Some(first) = first.filter(|first| *first > place)
                && lead.is_none_or(|(lead, _)| first > lead)
            {
                lead = Some((first, premise));
            }
        }
        lead
    };
    let untested = ids.iter().filter(|&&id| {
        standing(&queues.graph, id).is_some_and(|of| tested(queues, id, &of).is_some())
    });
    queues
        .graph
        .settled
        .load(Vec::from_iter(untested.copied()))?;
    let (graph, tests) = (&queues.graph, &queues.tests);
    let behind = |id: CandidateId| {
        let of = standing(graph, id)?;
        let group = of
            .root
            .and_then(|root| Some((root, tests.groups.get(&root)?)));
        if let Some((root, group)) = group
            && of.upheld
        {
            let members = graph.rooted.of(root).iter();
            let noting = members.filter_map(|&lead| {
                let member = standing(graph, lead).filter(|by| by.upheld && by.demonstrated)?;
                (member.rank? >= of.rank?).then_some((member.rank, Reverse(lead)))
            });
            if of.state == Status::Noted
                && let Some((_, Reverse(lead))) = noting.max()
            {
                return Some(Behind::Noted { lead });
            }
            let contends = group.uncovered(&of)
                && queues.owes(Phase::Test, id)
                && queues.unexhausted(Phase::Test, id);
            if contends
                && let Some((_, Reverse(lead))) = group.first.filter(|first| first.1.0 != id)
            {
                return Some(Behind::Test { lead });
            }
        }
        let ((_, Reverse(lead)), premise) = tested(queues, id, &of)?;
        (!graph.settled.holds(id)).then_some(Behind::PremiseTest { lead, premise })
    };
    Ok(candidates
        .iter()
        .filter_map(|&node| Some((node, behind(CandidateId::of(node))?)))
        .collect())
}

/// Why a candidate waits on another member of its root group or of its blocking premise.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Behind {
    /// A demonstrated scenario at its severity or above reports its root.
    Noted { lead: CandidateId },
    /// Its group's test goes to `lead` first.
    Test { lead: CandidateId },
    /// `lead` is tested for `premise`, which blocks it too.
    PremiseTest {
        lead: CandidateId,
        premise: PremiseId,
    },
}

#[cfg(test)]
mod tests {
    use skyhook_display::job::JobState;
    use skyhook_display::tool::policy::CapabilitySet;

    use super::*;
    use crate::store::tests::{
        HIGH, NONE, access, assess, begun, candidate, child_of, decide, end_job, fixture, location,
        path, premise, revalidate, review_at, reword, scenario, state, sweep, test, text,
        validated, verdict, within, workable_blocking,
    };
    use crate::store::work::queues::tests::{exhaust, queued, status};

    const LOCAL: &str = "CVSS:4.0/AV:L/AC:L/AT:N/PR:N/UI:N/VC:H/VI:H/VA:H/SC:N/SI:N/SA:N";

    /// A review stands until what it judges changes: an edit of its flaw, its path or a state
    /// that path accesses, or a state or premise linked to its flaw or a premise decided owes it,
    /// but no access of a state does. Only the candidate's own edit owes its assessment; the rest
    /// owe its verdict alone. It waits on a pending settling look at its chain's premises,
    /// released once that look is exhausted, and on an undecided deployment premise, which the
    /// user is asked.
    #[test]
    fn reviews_follow_what_they_judge() {
        let (_session, store, actor) = fixture();
        let scenario = scenario(&store, &actor, "decoder");
        let id = scenario.candidate;
        let window = state(&store, &actor, NewState::Instance);
        let at = location("decoder/lib.c", 3);
        let write = access(scenario.path, window, Access::Write, at.clone());
        store.relink(&actor, &[write], &[]).unwrap();
        let owed = || queued(&store, Phase::Review) == [NodeId::from(id)];
        assert!(!owed(), "its path's sweep comes first");
        sweep(&store, scenario.path);
        assert!(owed());
        assess(&store, id, HIGH);
        assert!(owed(), "shortlisted, it owes a verdict");
        verdict(&store, id, Verdict::Validated);
        assert!(!owed());
        let other = path(&store, &actor, "consumer", &[scenario.component]);
        let read = access(other, window, Access::Read, at.clone());
        store.relink(&actor, &[read], &[]).unwrap();
        assert_eq!(
            store.run_facts().unwrap().summary.owed(Phase::Review),
            0,
            "another path's access of a state it shares"
        );
        let wrong = Edge::FlawState {
            flaw: scenario.flaw,
            state: window,
        };
        store.relink(&actor, &[wrong], &[]).unwrap();
        assert!(owed(), "its flaw's standing");
        verdict(&store, id, Verdict::Validated);
        let write = access(other, window, Access::Write, at);
        store.relink(&actor, &[write], &[]).unwrap();
        assert_eq!(
            store.run_facts().unwrap().summary.owed(Phase::Review),
            0,
            "an access of a state its flaw leaves wrong"
        );

        let code = premise(&store, &actor, PremiseScope::Code);
        let rests = |premise| Edge::FlawPremise {
            flaw: scenario.flaw,
            premise,
        };
        store.relink(&actor, &[rests(code)], &[]).unwrap();
        assert!(!owed(), "the settling look comes first");
        assert_eq!(store.run_facts().unwrap().summary.owed(Phase::Review), 1);
        exhaust(&store, &Begin::Settle(Listed::of([code])));
        assert!(owed(), "an exhausted look holds nothing");
        verdict(&store, id, Verdict::Validated);
        decide(&store, code, PremiseStatus::Holds);
        assert_eq!(
            (owed(), status(&store, id)),
            (true, Status::Shortlisted),
            "a decision"
        );

        let body = Some(text("the copy runs on every retry"));
        let edits = [
            Upsert::Edit(NodeEdit::Flaw(FlawEdit {
                id: scenario.flaw,
                title: None,
                body: body.clone(),
                component: None,
                location: None,
                cwe: None,
            })),
            Upsert::Edit(NodeEdit::Path(PathEdit {
                id: scenario.path,
                title: None,
                body: body.clone(),
                ahead: None,
                steps: None,
            })),
            Upsert::Edit(NodeEdit::State(StateEdit {
                id: window,
                title: None,
                body,
                location: None,
                trust: None,
            })),
        ];
        for edited in edits {
            verdict(&store, id, Verdict::Validated);
            store.upsert(&actor, &edited).unwrap();
            assert_eq!(
                (owed(), status(&store, id)),
                (true, Status::Shortlisted),
                "an edit of what it rests on owes its verdict alone: {edited:?}"
            );
        }
        verdict(&store, id, Verdict::Validated);
        reword(&store, &actor, id, "reachable on every retry");
        assert_eq!(
            (owed(), status(&store, id)),
            (true, Status::Identified),
            "its own edit owes its assessment"
        );
        verdict(&store, id, Verdict::Validated);

        let deployment = premise(&store, &actor, PremiseScope::Deployment);
        store.relink(&actor, &[rests(deployment)], &[]).unwrap();
        assert!(!owed(), "the user is asked first");
        let asked = store.synthesis(&[]).unwrap().asked;
        assert_eq!(
            asked.iter().map(|asked| asked.premise).collect::<Vec<_>>(),
            [deployment]
        );
        let answered = StatusChange::Premise {
            id: deployment,
            status: PremiseStatus::Holds,
        };
        store
            .set_status(&actor, answered, &text("the user runs it"))
            .unwrap();
        assert!(owed());
    }

    /// A review that scores its candidate below the threshold needs no verdict: the assessment
    /// is its review, and nothing reports it.
    #[test]
    fn a_candidate_scored_below_the_threshold_owes_no_verdict() {
        let (_session, store, actor) = fixture();
        let scenario = scenario(&store, &actor, "decoder");
        let id = scenario.candidate;
        sweep(&store, scenario.path);
        assess(&store, id, NONE);
        let NodeView::Candidate(view) = store.node(id.into()).unwrap() else {
            panic!("a candidate")
        };
        assert_eq!(
            (
                view.status,
                view.assessment.unwrap().current,
                view.verdict.is_none()
            ),
            (Status::BelowThreshold, true, true)
        );
        let summary = store.run_facts().unwrap().summary;
        assert_eq!(
            (summary.owed(Phase::Review), summary.owed(Phase::Report)),
            (0, 0)
        );
    }

    /// An edit of a candidate owes its review again, scored or judged, but not one its own
    /// review makes and scores again within it.
    #[test]
    fn an_edit_owes_the_review_again() {
        let (_session, store, actor) = fixture();
        let scenario = scenario(&store, &actor, "decoder");
        let id = scenario.candidate;
        sweep(&store, scenario.path);
        let owed = || queued(&store, Phase::Review) == [NodeId::from(id)];
        assess(&store, id, NONE);
        reword(&store, &actor, id, "narrower than stated");
        assert!(owed(), "a scored candidate's edit");
        within(&store, &Begin::Review(Listed::of([id])), |reviewer| {
            reword(&store, reviewer, id, "reachable on every retry");
            let vector = HIGH.parse().unwrap();
            store
                .assess(reviewer, id, vector, &text("rescored"))
                .unwrap();
            store
                .verdict(reviewer, id, Verdict::Validated, &text("reviewed"))
                .unwrap();
        });
        assert!(!owed(), "its own review's edit");
        reword(&store, &actor, id, "bounded by its caller");
        assert!(owed(), "a judged candidate's edit");
    }

    /// An assessment or a verdict recorded within a task stands on the basis the task began at:
    /// another agent's change after it began owes the work again.
    #[test]
    fn a_result_stands_on_the_basis_its_task_began_at() {
        let (_session, store, actor) = fixture();
        let scenario = scenario(&store, &actor, "decoder");
        let id = scenario.candidate;
        sweep(&store, scenario.path);
        let (assessor, job, _) = begun(&store, &Begin::Review(Listed::of([id])));
        reword(&store, &actor, id, "narrower than stated");
        let vector = NONE.parse().unwrap();
        store
            .assess(&assessor, id, vector, &text("scored"))
            .unwrap();
        end_job(&store, job);
        assert_eq!(queued(&store, Phase::Review), [NodeId::from(id)]);

        assess(&store, id, HIGH);
        let (reviewer, job, _) = begun(&store, &Begin::Review(Listed::of([id])));
        let code = premise(&store, &actor, PremiseScope::Code);
        decide(&store, code, PremiseStatus::Holds);
        let rests = Edge::FlawPremise {
            flaw: scenario.flaw,
            premise: code,
        };
        store.relink(&actor, &[rests], &[]).unwrap();
        store
            .verdict(&reviewer, id, Verdict::Validated, &text("reviewed"))
            .unwrap();
        end_job(&store, job);
        assert_eq!(queued(&store, Phase::Review), [NodeId::from(id)]);
    }

    /// An unproven verdict stands only while a premise of its chain is undecided: its own
    /// review deciding the premise after it owes that review again, and no settle.
    #[test]
    fn an_unproven_verdict_stands_while_a_premise_is_undecided() {
        let (_session, store, actor) = fixture();
        let scenario = scenario(&store, &actor, "decoder");
        let id = scenario.candidate;
        sweep(&store, scenario.path);
        let code = premise(&store, &actor, PremiseScope::Code);
        let rests = Edge::FlawPremise {
            flaw: scenario.flaw,
            premise: code,
        };
        store.relink(&actor, &[rests], &[]).unwrap();
        exhaust(&store, &Begin::Settle(Listed::of([code])));
        let (reviewer, job, _) = begun(&store, &Begin::Review(Listed::of([id])));
        let vector = HIGH.parse().unwrap();
        store
            .assess(&reviewer, id, vector, &text("scored"))
            .unwrap();
        store
            .verdict(&reviewer, id, Verdict::Unproven, &text("reviewed"))
            .unwrap();
        assert_eq!(status(&store, id), Status::Unproven);
        let decided = StatusChange::Premise {
            id: code,
            status: PremiseStatus::Holds,
        };
        store
            .set_status(&reviewer, decided, &text("measured"))
            .unwrap();
        end_job(&store, job);
        assert_eq!(status(&store, id), Status::Shortlisted);
        assert!(queued(&store, Phase::Settle).is_empty());
        assert_eq!(queued(&store, Phase::Review), [NodeId::from(id)]);
    }

    /// A root group is tested from its most severe scenario; once its test is exhausted the
    /// next one leads, and a demonstration notes the scenarios no more severe than it while
    /// it is its candidate's settling test and the positive verdict it tested stands.
    #[test]
    fn a_root_group_is_tested_from_its_most_severe_scenario() {
        let (_session, store, actor) = fixture();
        let scenario = scenario(&store, &actor, "decoder");
        let (severe, lesser) = (
            scenario.candidate,
            candidate(&store, &actor, scenario.path, &[scenario.flaw]),
        );
        sweep(&store, scenario.path);
        for (id, vector) in [(severe, HIGH), (lesser, LOCAL)] {
            review_at(&store, id, vector, Verdict::Validated);
        }
        assert_eq!(queued(&store, Phase::Test), [NodeId::from(severe)]);
        exhaust(&store, &Begin::Test(Listed::of([severe])));
        assert_eq!(queued(&store, Phase::Test), [NodeId::from(lesser)]);
        test(&store, &actor, severe, TestResult::Confirmed);
        assert!(queued(&store, Phase::Test).is_empty());
        assert_eq!(status(&store, lesser), Status::Noted);
        assert_eq!(store.coverage().unwrap().candidates[&Status::Noted], 1);
        test(&store, &actor, severe, TestResult::Failed);
        assert_eq!(
            status(&store, lesser),
            Status::Validated,
            "a later settling test replaces the demonstration"
        );
        test(&store, &actor, severe, TestResult::Confirmed);
        verdict(&store, severe, Verdict::Disproved);
        assert_eq!(
            status(&store, lesser),
            Status::Validated,
            "a demonstration whose verdict no longer stands notes nothing"
        );
    }

    /// An unproven candidate is tested once its chain rests on an undecided code premise whose
    /// settle is exhausted, not on one still being settled or one only the user can answer;
    /// through the most severe unproven candidate resting on it, the next once that one's test
    /// is exhausted. A test observing nothing settles it, holding the others back, until what it
    /// rests on changes; one observing the premise proposes it to its settle, whose decision owes
    /// their reviews, and a validation then owes its group's demonstration.
    #[test]
    fn an_unproven_candidate_is_tested_for_a_premise_reading_left_undecided() {
        let (_session, store, actor) = fixture();
        let scenario = scenario(&store, &actor, "decoder");
        let (lesser, severe) = (
            scenario.candidate,
            candidate(&store, &actor, scenario.path, &[scenario.flaw]),
        );
        sweep(&store, scenario.path);
        assess(&store, lesser, LOCAL);
        assess(&store, severe, HIGH);
        let rests = |premise| Edge::FlawPremise {
            flaw: scenario.flaw,
            premise,
        };
        let unproven = || {
            for id in [lesser, severe] {
                verdict(&store, id, Verdict::Unproven);
            }
        };
        let tested = || queued(&store, Phase::Test);
        let owed = || store.run_facts().unwrap().summary.owed(Phase::Test);
        let deployment = premise(&store, &actor, PremiseScope::Deployment);
        store.relink(&actor, &[rests(deployment)], &[]).unwrap();
        unproven();
        assert_eq!(owed(), 0, "the user is asked");
        let answered = StatusChange::Premise {
            id: deployment,
            status: PremiseStatus::Holds,
        };
        store
            .set_status(&actor, answered, &text("the user runs it"))
            .unwrap();
        let code = premise(&store, &actor, PremiseScope::Code);
        store.relink(&actor, &[rests(code)], &[]).unwrap();
        unproven();
        assert_eq!(owed(), 0, "its settle comes first");
        let settle = Begin::Settle(Listed::of([code]));
        let (_, first, _) = begun(&store, &settle);
        end_job(&store, first);
        let (_, second, _) = begun(&store, &settle);
        let prior = store.run_facts().unwrap();
        assert_eq!(prior.summary.owed(Phase::Test), 0);
        end_job(&store, second);
        let next = store.refresh_facts(&prior).unwrap();
        assert_eq!(next.summary.exhausted(Phase::Settle), 1);
        assert_eq!(next.summary.owed(Phase::Test), 1);
        assert_eq!(tested(), [NodeId::from(severe)]);
        let behind = Behind::PremiseTest {
            lead: severe,
            premise: code,
        };
        assert_eq!(
            store.behind(&[lesser.into()]).unwrap()[&lesser.into()],
            behind
        );
        exhaust(&store, &Begin::Test(Listed::of([severe])));
        assert_eq!(tested(), [NodeId::from(lesser)]);

        let (prover, job, _) = begun(&store, &Begin::Test(Listed::of([lesser])));
        let tried = NewEvidence {
            location: None,
            environment: None,
            stance: Stance::Context,
            note: text("the bounded plan showed nothing"),
        };
        store.evidence(&prover, code.into(), &[tried]).unwrap();
        test(&store, &prover, lesser, TestResult::Unavailable);
        end_job(&store, job);
        assert!(tested().is_empty() && queued(&store, Phase::Review).is_empty());
        let environment = NewEnvironment {
            instructions: text("start the container"),
            candidate: None,
            serves: Serves::default(),
        };
        store.environment(&actor, &environment).unwrap();
        assert_eq!(tested(), [NodeId::from(severe)]);

        let (prover, job, _) = begun(&store, &Begin::Test(Listed::of([severe])));
        let observed = StatusChange::Premise {
            id: code,
            status: PremiseStatus::Holds,
        };
        store
            .set_status(&prover, observed, &text("the sanitizer run"))
            .unwrap();
        test(&store, &prover, severe, TestResult::Confirmed);
        end_job(&store, job);
        assert_eq!(queued(&store, Phase::Settle), [NodeId::from(code)]);
        decide(&store, code, PremiseStatus::Holds);
        assert_eq!(
            queued(&store, Phase::Review),
            [NodeId::from(lesser), severe.into()]
        );
        for id in [lesser, severe] {
            verdict(&store, id, Verdict::Validated);
        }
        assert_eq!(
            (tested(), status(&store, lesser)),
            (vec![NodeId::from(severe)], Status::Validated),
            "a test at an unproven verdict demonstrates nothing"
        );
    }

    /// A candidate held only by a deployment premise the user left open is reviewed, and left
    /// unproven on it stands conditional and confirmed before any test, leading its group's
    /// test as a validated one would; once demonstrated it notes the group's less severe
    /// validated scenarios, and is reported. The user's later answer that the premise fails
    /// excludes it, owing no review; one that it holds sends it back to review, and validated it
    /// owes a test of its own.
    #[test]
    fn a_candidate_held_only_by_a_premise_left_open_is_tested_and_reported_conditional() {
        let (_session, store, actor) = fixture();
        let scenario = scenario(&store, &actor, "decoder");
        let severe = scenario.candidate;
        let other = path(&store, &actor, "other", &[scenario.component]);
        let lesser = candidate(&store, &actor, other, &[scenario.flaw]);
        for path in [scenario.path, other] {
            sweep(&store, path);
        }
        assess(&store, severe, HIGH);
        review_at(&store, lesser, LOCAL, Verdict::Validated);
        let deployment = premise(&store, &actor, PremiseScope::Deployment);
        let rests = Edge::PathPremise {
            path: scenario.path,
            premise: deployment,
        };
        store.relink(&actor, &[rests], &[]).unwrap();
        let answer = |status, note| {
            let change = StatusChange::Premise {
                id: deployment,
                status,
            };
            store.set_status(&actor, change, &text(note)).unwrap();
        };
        let asked = || store.synthesis(&[]).unwrap().asked.len();
        assert_eq!((queued(&store, Phase::Review), asked()), (vec![], 1));
        answer(PremiseStatus::Undecided, "left open");
        assert_eq!(
            (queued(&store, Phase::Review), asked()),
            (vec![NodeId::from(severe)], 0),
            "released"
        );
        verdict(&store, severe, Verdict::Unproven);
        let NodeView::Candidate(view) = store.node(severe.into()).unwrap() else {
            panic!("a candidate")
        };
        assert_eq!(
            (view.status, view.confidence),
            (Status::Conditional, Some(ConfidenceTier::Confirmed))
        );
        assert_eq!(queued(&store, Phase::Test), [NodeId::from(severe)]);
        test(&store, &actor, severe, TestResult::Confirmed);
        assert_eq!(
            [severe, lesser].map(|id| status(&store, id)),
            [Status::Conditional, Status::Noted]
        );
        let conditional = candidate(&store, &actor, scenario.path, &[scenario.flaw]);
        review_at(&store, conditional, LOCAL, Verdict::Unproven);
        assert_eq!(status(&store, conditional), Status::Conditional);
        assert!(
            queued(&store, Phase::Test).is_empty(),
            "the demonstration covers a lesser conditional member without marking it noted"
        );
        assert_eq!(queued(&store, Phase::Report), [NodeId::from(scenario.flaw)]);

        answer(PremiseStatus::Fails, "not deployed");
        assert_eq!(
            [severe, lesser].map(|id| status(&store, id)),
            [Status::Excluded, Status::Validated]
        );
        assert!(queued(&store, Phase::Review).is_empty());
        answer(PremiseStatus::Holds, "deployed after all");
        assert_eq!(
            queued(&store, Phase::Review),
            [severe, conditional].map(NodeId::from)
        );
        verdict(&store, severe, Verdict::Validated);
        assert_eq!(queued(&store, Phase::Test), [NodeId::from(severe)]);
    }

    /// A validated candidate owes its test only where the session's modes can test it; where
    /// they cannot, its root's report is ready at once.
    #[test]
    fn a_test_is_owed_where_the_session_can_test() {
        let (_session, store, actor) = fixture();
        let scenario = validated(&store, &actor, "decoder");
        sweep(&store, scenario.path);
        let ready = || {
            Phase::ALL
                .into_iter()
                .filter(|&phase| !queued(&store, phase).is_empty())
                .collect::<Vec<_>>()
        };
        assert_eq!(ready(), [Phase::Test]);
        let live = crate::capabilities::SecurityCapability::Live.capability();
        let blocked = workable_blocking(CapabilitySet::from_iter([live]));
        store.open_run(None, &blocked).unwrap();
        assert_eq!(ready(), [Phase::Report]);
    }

    /// A settled test is owed again only once what it rests on changed after it: an unavailable
    /// or failed one after an environment, and any other once a verdict of another value is
    /// recorded or its chain changes, not when a verdict is restated after evidence alone. An environment a test's own work records
    /// resets nothing, and a test whose verdict was replaced while it ran settles nothing.
    #[test]
    fn a_settled_test_is_owed_again_only_after_what_it_rests_on_changed() {
        let (_session, store, actor) = fixture();
        let scenario = validated(&store, &actor, "decoder");
        let id = scenario.candidate;
        let owed = || queued(&store, Phase::Test) == [NodeId::from(id)];
        let environment = |actor: &AgentId| {
            let input = NewEnvironment {
                instructions: text("start the container"),
                candidate: None,
                serves: Serves::default(),
            };
            store.environment(actor, &input).unwrap();
        };
        assert!(owed());
        test(&store, &actor, id, TestResult::Unavailable);
        assert!(!owed());
        environment(&actor);
        assert!(owed());
        test(&store, &actor, id, TestResult::Failed);
        verdict(&store, id, Verdict::Validated);
        assert!(!owed(), "a restated verdict leaves it standing");
        revalidate(&store, id);
        assert!(owed(), "a new verdict needs a test of its own");

        let (prover, job, _) = begun(&store, &Begin::Test(Listed::of([id])));
        test(&store, &prover, id, TestResult::Unavailable);
        let (preparer, _) = child_of(&store, &prover, JobState::Running);
        environment(&preparer);
        end_job(&store, job);
        assert!(!owed(), "its own environment");
        environment(&actor);
        assert!(owed());

        test(&store, &actor, id, TestResult::Confirmed);
        let contradicts = NewEvidence {
            location: None,
            environment: None,
            stance: Stance::Contradicts,
            note: text("the copy is bounded"),
        };
        store.evidence(&actor, id.into(), &[contradicts]).unwrap();
        review_at(&store, id, HIGH, Verdict::Validated);
        assert!(!owed(), "a restatement after evidence alone keeps it");
        let code = premise(&store, &actor, PremiseScope::Code);
        let rests = Edge::FlawPremise {
            flaw: scenario.flaw,
            premise: code,
        };
        store.relink(&actor, &[rests], &[]).unwrap();
        decide(&store, code, PremiseStatus::Holds);
        verdict(&store, id, Verdict::Validated);
        assert!(
            owed(),
            "a re-validation after its chain changed owes a test"
        );

        test(&store, &actor, id, TestResult::Confirmed);
        let (prover, job, _) = begun(&store, &Begin::Test(Listed::of([id])));
        revalidate(&store, id);
        test(&store, &prover, id, TestResult::Confirmed);
        end_job(&store, job);
        assert!(owed(), "it tested the verdict its task began at");
    }
}
