//! Question work: premises owing a settling look and flaws owing a chain.

use std::cmp::Reverse;

use super::*;
use crate::store::graph::loaded::Read;

/// Candidate `c` is live: unmerged, not disproved at its current review, and resting on no
/// failing deployment premise. A flaw only such candidates hold is chained again, for a route
/// resting on other premises.
fn live_candidate(c: &str) -> String {
    format!("EXISTS (SELECT 1 FROM candidate_held lc WHERE lc.candidate={c} AND lc.live)")
}

/// Flaw `f` is live: unmerged and suspected, on no unmerged candidate or on a live one.
pub(in crate::store) fn live_flaw(f: &str) -> String {
    format!(
        "(EXISTS (SELECT 1 FROM flaw_standing lf JOIN node lfn ON lfn.id=lf.node WHERE \
         lf.node={f} AND lfn.merged_into IS NULL AND lf.status='suspected') AND (NOT EXISTS \
         (SELECT 1 FROM candidate_flaw lfa JOIN node lfm ON lfm.id=lfa.candidate WHERE \
         lfa.flaw={f} AND lfm.merged_into IS NULL) OR EXISTS (SELECT 1 FROM candidate_flaw lfb \
         WHERE lfb.flaw={f} AND {})))",
        live_candidate("lfb.candidate")
    )
}

/// Premise `p` owes a settling look: it is about the code, undecided, disputed since its
/// decision, or decided while a premise it rests on was decided or disputed since its settle
/// began, or since the decision itself when a review recorded it, and work relying on it is
/// live. A deployment premise is the user's to answer.
pub(super) fn settle_owed(p: &str) -> String {
    // A live flaw depends on the premise, or an unretracted path relies on it, or a recorded
    // state's check relies on it while it is disputed, or on a premise resting on it at any
    // remove, and that flaw, path or state is not outside the scope. A path entering outside
    // the scope counts while a live candidate starting within it performs the path. What only
    // a check rests on stands as the check recorded it until other work disputes it.
    let relied = format!(
        "EXISTS (WITH RECURSIVE above(node) AS (SELECT {p} UNION SELECT sb.premise FROM \
         premise_basis sb JOIN above ON sb.rests_on=above.node) SELECT 1 FROM above WHERE EXISTS \
         (SELECT 1 FROM flaw_premise sf WHERE sf.premise=above.node AND {live_flaw} AND NOT \
         {flaw_outside}) OR EXISTS (SELECT 1 FROM path_premise sp JOIN path sq ON \
         sq.node=sp.path AND sq.status!='retracted' WHERE sp.premise=above.node AND (NOT \
         {unscoped} OR EXISTS (SELECT 1 FROM candidate_action sa WHERE sa.path=sp.path AND \
         {live} AND NOT {outside}))) OR EXISTS (SELECT 1 FROM state_premise ss JOIN state st ON \
         st.node=ss.state AND st.status='recorded' JOIN premise_standing sd ON \
         sd.node=ss.premise WHERE ss.premise=above.node AND NOT {state_outside} AND \
         sd.disputed))",
        live_flaw = live_flaw("sf.flaw"),
        flaw_outside = scope::flaw_outside("sf.flaw"),
        unscoped = scope::unscoped("sp.path"),
        live = live_candidate("sa.candidate"),
        outside = scope::candidate_outside("sa.candidate"),
        state_outside = scope::state_outside("ss.state"),
    );
    format!(
        "(EXISTS (SELECT 1 FROM premise_standing so WHERE so.node={p} AND so.scope='code' AND \
         (so.status='undecided' OR so.disputed OR \
         ifnull(({undermined})>coalesce({stamp},so.decided),0))) AND {relied})",
        undermined = bearing::undermined("so.node"),
        stamp = standing::stamp(Phase::Settle, "so.decided", "so.node"),
    )
}

/// Flaw `f` owes a chain, unless only paths outside the scope reach it: it is suspected,
/// refuted but disputed since, or confirmed with something it rests on changed since, while it
/// is on no live candidate or carries a proposal its chain decides; or it is not refuted, leaves
/// a recorded state wrong, and no chain of it began, or an unretracted path's read of that state
/// was recorded outside its chains since the last one began: a new reader owes it once more.
pub(super) fn chain_owed(f: &str) -> String {
    format!(
        "EXISTS (SELECT 1 FROM flaw_standing co WHERE co.node={f} AND NOT {outside} AND ((CASE \
         co.status WHEN 'suspected' THEN 1 WHEN 'refuted' THEN {disputed} ELSE \
         ifnull({basis}>{stamp},0) END AND (co.proposed IS NOT NULL OR NOT EXISTS (SELECT 1 FROM \
         candidate_flaw cc WHERE cc.flaw=co.node AND {live}))) OR (co.status!='refuted' AND \
         EXISTS (SELECT 1 FROM flaw_state cs JOIN state ct ON ct.node=cs.state AND \
         ct.status='recorded' WHERE cs.flaw=co.node) AND (NOT EXISTS (SELECT 1 FROM task_node cl \
         WHERE cl.phase='chain' AND cl.node=co.node) OR EXISTS (SELECT 1 FROM flaw_state cs JOIN \
         state ct ON ct.node=cs.state AND ct.status='recorded' JOIN path_state cr ON \
         cr.state=cs.state AND cr.access='read' AND cr.event>(SELECT max(cl.basis) FROM \
         task_node cl WHERE cl.phase='chain' AND cl.node=co.node) JOIN path cp ON \
         cp.node=cr.path AND cp.status!='retracted' WHERE cs.flaw=co.node AND NOT {own})))))",
        outside = scope::flaw_outside("co.node"),
        disputed = standing::disputed("co", "judged"),
        basis = bearing::basis(Phase::Chain, "co.node"),
        stamp = standing::stamp(Phase::Chain, "co.judged", "co.node"),
        live = live_candidate("cc.candidate"),
        own = standing::owns(Phase::Chain, "cr.event", "co.node"),
    )
}

/// Hold what links each of `premises` to the others at any remove by `link`.
fn load_closure(
    link: &mut Read<'_, PremiseId, PremiseId>,
    premises: impl IntoIterator<Item = PremiseId>,
) -> Result<()> {
    let mut seen: HashSet<PremiseId> = premises.into_iter().collect();
    let mut last: Vec<PremiseId> = seen.iter().copied().collect();
    while !last.is_empty() {
        link.load(last.iter().copied())?;
        let next = last.iter().flat_map(|&premise| link.of(premise));
        last = next
            .copied()
            .filter(|&premise| seen.insert(premise))
            .collect();
    }
    Ok(())
}

/// `premises` and every premise `link` leads to from one of them at any remove, held.
fn closure(
    link: &Read<'_, PremiseId, PremiseId>,
    premises: impl IntoIterator<Item = PremiseId>,
) -> Vec<PremiseId> {
    let mut open: Vec<PremiseId> = premises.into_iter().collect();
    let mut seen: HashSet<PremiseId> = open.iter().copied().collect();
    while let Some(premise) = open.pop() {
        let linked = link.of(premise).iter().copied();
        open.extend(linked.filter(|&premise| seen.insert(premise)));
    }
    each(seen)
}

/// How much work waits on a premise's settle, the most last.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Awaited {
    Nothing,
    /// A live flaw within the scope depends on it.
    Flaw,
    /// A candidate whose chain rests on it owes a review.
    Review,
}

impl Queues<'_> {
    /// Order settling looks by how much work waits on each, through its premise or one resting
    /// on it at any remove, the most first, then in key order.
    pub(super) fn rank_settles(&mut self, premises: &mut [NodeId]) -> Result<()> {
        self.open(Phase::Review)?;
        let graph = &mut self.graph;
        load_closure(&mut graph.resting, typed(premises))?;
        let above = |graph: &Graph, premise| closure(&graph.resting, [PremiseId::of(premise)]);
        let above: Vec<Vec<PremiseId>> = premises.iter().map(|&id| above(graph, id)).collect();
        let every = each(above.iter().flatten().copied());
        graph.grounded.load(every.iter().copied())?;
        graph.depending.load(every.iter().copied())?;
        let depending = every
            .iter()
            .flat_map(|&premise| graph.depending.of(premise));
        graph.depended.load(depending.copied())?;
        let graph = &self.graph;
        let awaited = |premise: &PremiseId| {
            let reviewed = |id: CandidateId| self.owes(Phase::Review, id);
            let depended = |flaw: &FlawId| graph.depended.holds(*flaw);
            if graph.grounded.of(*premise).iter().any(|&id| reviewed(id)) {
                Awaited::Review
            } else if graph.depending.of(*premise).iter().any(depended) {
                Awaited::Flaw
            } else {
                Awaited::Nothing
            }
        };
        let awaited: HashMap<PremiseId, Awaited> = every
            .iter()
            .map(|premise| (*premise, awaited(premise)))
            .collect();
        let rank = |above: &[PremiseId]| above.iter().map(|premise| awaited[premise]).max();
        let mut ranked: Vec<_> = (premises.iter().zip(&above))
            .map(|(&premise, above)| (Reverse(rank(above)), premise))
            .collect();
        ranked.sort_unstable();
        for (premise, (_, ranked)) in premises.iter_mut().zip(ranked) {
            *premise = ranked;
        }
        Ok(())
    }

    /// The premises bundled with each of `heads`, by what links premises: those resting on it
    /// at any remove, sharing a dependent flaw with it, of the chain of a live candidate resting
    /// on it, or of a flaw in a named unit with one of its flaws, and what each of them rests on
    /// at any remove, so a premise and its sub-claims go together whichever heads.
    pub(super) fn settles_with(
        &mut self,
        heads: &[NodeId],
    ) -> Result<HashMap<NodeId, Vec<NodeId>>> {
        let heads: Vec<PremiseId> = typed(heads).collect();
        let graph = &mut self.graph;
        load_closure(&mut graph.resting, heads.iter().copied())?;
        graph.grounded.load(heads.iter().copied())?;
        graph.depending.load(heads.iter().copied())?;
        let depending = heads.iter().flat_map(|&head| graph.depending.of(head));
        let depending = each(depending.copied());
        graph.beside.load(depending.iter().copied())?;
        let beside = depending.iter().flat_map(|&flaw| graph.beside.of(flaw));
        graph
            .depends
            .load(Vec::from_iter(beside.chain(&depending).copied()))?;
        let resting = heads.iter().flat_map(|&head| graph.grounded.of(head));
        let resting = each(resting.copied());
        graph.candidate.load(resting.iter().copied())?;
        let live =
            |graph: &Graph, id: &CandidateId| graph.candidate.one(*id).is_some_and(|c| c.live);
        let chained = resting.into_iter().filter(|id| live(graph, id));
        graph.grounds.load(Vec::from_iter(chained))?;
        let linked = |graph: &Graph, head: PremiseId| {
            let mut linked = closure(&graph.resting, [head]);
            let depending = graph.depending.of(head).iter();
            let flaws = depending.flat_map(|flaw| [flaw].into_iter().chain(graph.beside.of(*flaw)));
            linked.extend(flaws.flat_map(|flaw| graph.depends.of(*flaw)));
            let chained = graph.grounded.of(head).iter().filter(|id| live(graph, id));
            linked.extend(chained.flat_map(|&id| graph.grounds.of(id)));
            linked
        };
        let linked: Vec<Vec<PremiseId>> = heads.iter().map(|&head| linked(graph, head)).collect();
        load_closure(&mut graph.rests, linked.iter().flatten().copied())?;
        let below = |linked: Vec<PremiseId>| {
            let below = closure(&graph.rests, linked).into_iter();
            below.map(NodeId::from).collect()
        };
        let linked = linked.into_iter().map(below);
        Ok(heads.iter().map(|&head| head.into()).zip(linked).collect())
    }

    /// The components a path owing a pending sweep steps through.
    fn swept(&mut self) -> Result<&HashSet<ComponentId>> {
        if self.swept.is_none() {
            let mut swept = HashSet::new();
            if self.workable(Phase::Sweep) {
                self.open(Phase::Sweep)?;
                let mut pending = self.kept(Phase::Sweep).to_vec();
                self.ask(Phase::Sweep, pending.iter().copied())?;
                pending.retain(|&path| self.pending(Phase::Sweep, path));
                let found: Vec<ComponentId> = self.graph.db.select(
                    "SELECT DISTINCT s.component FROM json_each(?1) j CROSS JOIN path_step s ON \
                     s.path=j.value",
                    params![json_list(&pending)?],
                )?;
                swept.extend(found);
            }
            self.swept = Some(swept);
        }
        Ok(self.swept.as_ref().expect("just read"))
    }

    /// Those of `flaws` whose chain waits: a path stepping through one's component or reading a
    /// state it leaves wrong owes a pending sweep, or such a state a check. A reader recorded
    /// later owes it once more.
    pub(super) fn waiting_chains(&mut self, flaws: &[NodeId]) -> Result<HashSet<NodeId>> {
        self.swept()?;
        let graph = &mut self.graph;
        graph.flaw.load(typed(flaws))?;
        graph.wrongs.load(typed(flaws))?;
        let wrongs = typed(flaws).flat_map(|flaw| graph.wrongs.of(flaw));
        let wrongs: Vec<StateId> = wrongs.copied().collect();
        graph.accessing.load(wrongs.iter().copied())?;
        let reads = |graph: &'_ Graph<'_>, state: StateId| {
            let reads = graph.accessing.of(state).iter().filter(|(_, write)| !write);
            reads.map(|&(path, _)| path).collect::<Vec<PathId>>()
        };
        let readers: Vec<PathId> = wrongs
            .iter()
            .flat_map(|&state| reads(graph, state))
            .collect();
        self.ask(Phase::Check, wrongs)?;
        self.ask(Phase::Sweep, readers)?;
        let (graph, swept) = (&self.graph, self.swept.as_ref().expect("just read"));
        let unsettled = |state: &StateId| {
            let mut reads = reads(graph, *state).into_iter();
            self.pending(Phase::Check, *state) || reads.any(|path| self.pending(Phase::Sweep, path))
        };
        let waits = |flaw: &&NodeId| {
            let flaw = FlawId::of(**flaw);
            let stepped = graph.flaw.one(flaw).is_some_and(|at| swept.contains(at));
            stepped || graph.wrongs.of(flaw).iter().any(unsettled)
        };
        Ok(flaws.iter().filter(waits).copied().collect())
    }

    /// The flaws bundled with each of `heads`, by what links flaws: those a live candidate holds
    /// with it, sharing a code premise with it, or in a named unit with it.
    pub(super) fn chains_with(&mut self, heads: &[NodeId]) -> Result<HashMap<NodeId, Vec<NodeId>>> {
        let graph = &mut self.graph;
        let heads: Vec<FlawId> = typed(heads).collect();
        graph.holding.load(heads.iter().copied())?;
        let holding = heads.iter().flat_map(|&head| graph.holding.of(head));
        let holding = each(holding.copied());
        graph.candidate.load(holding.iter().copied())?;
        let live =
            |graph: &Graph, id: &CandidateId| graph.candidate.one(*id).is_some_and(|c| c.live);
        graph.chain.load(Vec::from_iter(
            holding.into_iter().filter(|id| live(graph, id)),
        ))?;
        graph.depends.load(heads.iter().copied())?;
        let premises = heads.iter().flat_map(|&head| graph.depends.of(head));
        let premises = each(premises.copied());
        graph.premise.load(premises.iter().copied())?;
        let code = |graph: &Graph, id: &PremiseId| graph.premise.one(*id).is_some_and(|p| p.code);
        graph.depending.load(Vec::from_iter(
            premises.into_iter().filter(|id| code(graph, id)),
        ))?;
        graph.beside.load(heads.iter().copied())?;
        let linked = |head: FlawId| {
            let holding = graph.holding.of(head).iter().filter(|id| live(graph, id));
            let held = holding.flat_map(|&id| graph.chain.of(id));
            let shared = graph.depends.of(head).iter().filter(|id| code(graph, id));
            let sharing = shared.flat_map(|&premise| graph.depending.of(premise));
            let linked = held.chain(sharing).chain(graph.beside.of(head));
            linked.map(|&flaw| NodeId::from(flaw)).collect()
        };
        Ok(heads
            .iter()
            .map(|&head| (head.into(), linked(head)))
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use skyhook_base::bounded::Bounded;
    use skyhook_display::job::JobState;

    use super::*;
    use crate::store::tests::{
        HIGH, access, assess, begun, candidate, check, child_agent, component, decide, edit,
        end_job, fixture, flaw, flaw_at, in_function, judge, last_event, location, marks,
        operation, path, premise, review_at, scenario, serve, state, sweep, text, within,
    };
    use crate::store::work::queues::tests::{exhaust, queued};

    /// The other ready entries in `head`'s bundle.
    fn bundled(store: &Store, phase: Phase, head: impl Into<NodeId>) -> Vec<NodeId> {
        let (spent, head) = (Spent::default(), head.into());
        let bundled = store.read(|db| {
            let bundles = Queues::new(db, &spent)?.bundles(phase, &[head])?;
            Ok(bundles.of(head).map(|entry| entry.node).collect())
        });
        bundled.unwrap()
    }

    /// A premise's settle goes with the premises sharing a dependent flaw with it, those of the
    /// chain of a live candidate resting on it, not of a disproved one's, and those of a flaw in
    /// a named unit with one of its flaws, each with what it rests on at any remove; a sub-claim's
    /// goes with the premises resting on it at any remove.
    #[test]
    fn settles_bundle_premises_linked_by_a_flaw_a_candidate_or_a_unit() {
        let (_session, store, actor) = fixture();
        let decoder = component(&store, &actor, "decoder");
        let [held, dropped] =
            ["held", "dropped"].map(|name| path(&store, &actor, name, &[decoder]));
        let [head, shared, sub, deeper, chained, unit, disproved, failing] =
            [(); 8].map(|_| premise(&store, &actor, PremiseScope::Code));
        let [own, on_chain, on_disproved] = [(); 3].map(|_| flaw(&store, &actor, decoder));
        let [inside, beside] = [3, 9]
            .map(|line| flaw_at(&store, &actor, decoder, in_function("lib.c", line, "parse")));
        let depends = |flaw, premise| Edge::FlawPremise { flaw, premise };
        let links = [
            depends(own, head),
            depends(inside, head),
            depends(own, shared),
            depends(on_chain, chained),
            depends(beside, unit),
            depends(on_disproved, disproved),
            depends(on_disproved, failing),
            Edge::PathPremise {
                path: held,
                premise: head,
            },
            Edge::PathPremise {
                path: dropped,
                premise: disproved,
            },
            Edge::PremiseBasis {
                premise: head,
                rests_on: sub,
            },
            Edge::PremiseBasis {
                premise: sub,
                rests_on: deeper,
            },
        ];
        store.relink(&actor, &links, &[]).unwrap();
        candidate(&store, &actor, held, &[on_chain]);
        let gone = candidate(&store, &actor, held, &[on_disproved]);
        decide(&store, failing, PremiseStatus::Fails);
        review_at(&store, gone, HIGH, Verdict::Disproved);
        assert_eq!(
            bundled(&store, Phase::Settle, head),
            [shared, sub, deeper, chained, unit].map(NodeId::from)
        );
        assert_eq!(
            bundled(&store, Phase::Settle, deeper),
            [head, sub].map(NodeId::from),
            "a sub-claim takes what rests on it"
        );
    }

    /// A code premise is owed a settling look while a live flaw or path relies on it, and again
    /// once disputed or edited after its decision, but not by its own settling look's edit; a
    /// merge into it is an edit whoever makes it. A deployment premise is never offered: it is
    /// asked of the user while a review waits on it.
    #[test]
    fn premises_are_settled_while_live_work_relies_on_them() {
        let (_session, store, actor) = fixture();
        let scenario = scenario(&store, &actor, "decoder");
        let (code, deployment, loose) = (
            premise(&store, &actor, PremiseScope::Code),
            premise(&store, &actor, PremiseScope::Deployment),
            premise(&store, &actor, PremiseScope::Code),
        );
        let lone = flaw(&store, &actor, scenario.component);
        let links = [
            Edge::FlawPremise {
                flaw: scenario.flaw,
                premise: code,
            },
            Edge::FlawPremise {
                flaw: scenario.flaw,
                premise: deployment,
            },
            Edge::FlawPremise {
                flaw: lone,
                premise: loose,
            },
        ];
        store.relink(&actor, &links, &[]).unwrap();
        let settle = || queued(&store, Phase::Settle);
        assert_eq!(settle(), [NodeId::from(code), loose.into()]);
        judge(&store, lone, FlawStatus::Refuted);
        assert_eq!(
            settle(),
            [NodeId::from(code)],
            "a refuted flaw relies on nothing"
        );
        let path_premise = Edge::PathPremise {
            path: scenario.path,
            premise: loose,
        };
        store.relink(&actor, &[path_premise], &[]).unwrap();
        assert_eq!(
            settle(),
            [NodeId::from(code), loose.into()],
            "a path relies on it"
        );

        decide(&store, code, PremiseStatus::Holds);
        assert_eq!(settle(), [NodeId::from(loose)]);
        let edit = PremiseEdit {
            id: code,
            title: None,
            body: Some(text("checked before every copy")),
            scope: None,
            location: None,
        };
        store
            .upsert(&actor, &Upsert::Edit(NodeEdit::Premise(edit)))
            .unwrap();
        assert_eq!(
            settle(),
            [NodeId::from(code), loose.into()],
            "an edit since its decision reopens it"
        );
        let (settler, job, _) = begun(&store, &Begin::Settle(Listed::of([code])));
        let decided = StatusChange::Premise {
            id: code,
            status: PremiseStatus::Holds,
        };
        store
            .set_status(&settler, decided, &text("checked"))
            .unwrap();
        let edit = PremiseEdit {
            id: code,
            title: None,
            body: Some(text("checked before each copy")),
            scope: None,
            location: None,
        };
        store
            .upsert(&settler, &Upsert::Edit(NodeEdit::Premise(edit)))
            .unwrap();
        end_job(&store, job);
        assert_eq!(settle(), [NodeId::from(loose)], "its own edit");
        let merge = Merge {
            node: premise(&store, &actor, PremiseScope::Code).into(),
            into: code.into(),
            note: text("the same check"),
        };
        store.merge(&settler, &merge).unwrap();
        assert_eq!(settle(), [NodeId::from(code), loose.into()], "a merge");
        decide(&store, code, PremiseStatus::Holds);
        assert!(
            marks(&store, last_event(&store)).contains(&(code.into(), EventEffect::Changed)),
            "deciding it again changes it"
        );
        let dispute = NewEvidence {
            location: None,
            environment: None,
            stance: Stance::Contradicts,
            note: text("one caller skips the check"),
        };
        store.evidence(&actor, code.into(), &[dispute]).unwrap();
        assert_eq!(
            settle(),
            [NodeId::from(code), loose.into()],
            "a dispute reopens it"
        );

        assess(&store, scenario.candidate, HIGH);
        let asked = store.synthesis(&[]).unwrap().asked;
        assert_eq!(
            asked.iter().map(|asked| asked.premise).collect::<Vec<_>>(),
            [deployment]
        );
    }

    /// A premise only a state's check rests on stands as the check recorded it: neither the
    /// contradicting evidence nor the status its checker records with it owes a settle. Another
    /// agent's contradicting evidence does, and so does a flaw coming to depend on it.
    #[test]
    fn a_premise_only_a_check_rests_on_is_settled_once_disputed() {
        let (_session, store, actor) = fixture();
        let scenario = scenario(&store, &actor, "decoder");
        let stream = path(&store, &actor, "stream", &[scenario.component]);
        let window = state(&store, &actor, NewState::Instance);
        let write = access(stream, window, Access::Write, location("decoder/lib.c", 3));
        store.relink(&actor, &[write], &[]).unwrap();
        sweep(&store, stream);
        let contradicts = |agent: &AgentId, premise: PremiseId| {
            let against = NewEvidence {
                location: None,
                environment: None,
                stance: Stance::Contradicts,
                note: text("every writer holds the lock"),
            };
            store.evidence(agent, premise.into(), &[against]).unwrap();
        };
        let [cleared, needed] = within(&store, &Begin::Check(Listed::of([window])), |checker| {
            let premises = [(); 2].map(|_| premise(&store, checker, PremiseScope::Code));
            for premise in premises {
                contradicts(checker, premise);
                let proposed = StatusChange::Premise {
                    id: premise,
                    status: PremiseStatus::Fails,
                };
                store
                    .set_status(checker, proposed, &text("cleared"))
                    .unwrap();
            }
            let checked = StatusChange::State(StateMark::Checked {
                id: window,
                rests_on: Some(premises.to_vec()).try_into().unwrap(),
            });
            store
                .set_status(checker, checked, &text("checked"))
                .unwrap();
            premises
        });
        let settle = || queued(&store, Phase::Settle);
        assert!(settle().is_empty(), "its checker's own dispute");
        contradicts(&actor, cleared);
        assert_eq!(settle(), [NodeId::from(cleared)], "another agent's dispute");
        let depends = Edge::FlawPremise {
            flaw: scenario.flaw,
            premise: needed,
        };
        store.relink(&actor, &[depends], &[]).unwrap();
        assert!(
            settle().contains(&NodeId::from(needed)),
            "a flaw depends on it"
        );
    }

    /// Settles go first to the premises an owed review waits on, then to those a live flaw
    /// depends on, then to the rest, each through the premises resting on it at any remove,
    /// ties in key order. A review no longer owed waits on nothing.
    #[test]
    fn settles_go_to_the_most_waited_on_premise_first() {
        let (_session, store, actor) = fixture();
        let scenario = scenario(&store, &actor, "decoder");
        let [beneath, pathed, flawed, waited] =
            [(); 4].map(|_| premise(&store, &actor, PremiseScope::Code));
        let loose = flaw(&store, &actor, scenario.component);
        let apart = path(&store, &actor, "apart", &[scenario.component]);
        let links = [
            Edge::PathPremise {
                path: apart,
                premise: pathed,
            },
            Edge::FlawPremise {
                flaw: loose,
                premise: flawed,
            },
            Edge::FlawPremise {
                flaw: scenario.flaw,
                premise: waited,
            },
            Edge::PremiseBasis {
                premise: waited,
                rests_on: beneath,
            },
        ];
        store.relink(&actor, &links, &[]).unwrap();
        let paged = || queued(&store, Phase::Settle);
        let [beneath, pathed, flawed, waited] = [beneath, pathed, flawed, waited].map(NodeId::from);
        assert_eq!(paged(), [beneath, waited, flawed, pathed]);
        let started = |running: &[NodeId]| {
            let started = store.startable(running, &[], Bounded::new::<10>()).unwrap();
            (started.items.into_iter())
                .filter(|item| item.phase == Phase::Settle)
                .collect::<Vec<_>>()
        };
        let first = &started(&[])[0];
        assert_eq!(first.entry.node, beneath);
        assert_eq!(first.bundle[0].node, waited);
        let running = [beneath, waited, scenario.flaw.into(), loose.into()];
        let next: Vec<_> = (started(&running).iter())
            .map(|item| item.entry.node)
            .collect();
        assert_eq!(next, [pathed], "the premise of a running flaw waits on it");
        assess(&store, scenario.candidate, crate::store::tests::NONE);
        assert_eq!(paged(), [beneath, flawed, waited, pathed]);
    }

    /// A status recorded outside the work owning a premise that agrees with its standing
    /// restates it, concerning it alone and owing nothing; one that disagrees disputes it, moving
    /// its settle alone, whose next task is told of it and resolves it by deciding. Once a
    /// settle decided after it, repeating it only concerns the premise while that decision
    /// stands on the settle's current basis, though an environment was recorded between them:
    /// after an edit, a repeat answered before disputes it again, as does a status not yet
    /// proposed.
    #[test]
    fn a_proposal_disputes_a_standing_only_when_it_disagrees() {
        let (_session, store, actor) = fixture();
        let scenario = scenario(&store, &actor, "decoder");
        let code = premise(&store, &actor, PremiseScope::Code);
        let rests = Edge::FlawPremise {
            flaw: scenario.flaw,
            premise: code,
        };
        store.relink(&actor, &[rests], &[]).unwrap();
        let served = json!({"location": operation("decoder-api")});
        edit(&store, &actor, code, served).unwrap();
        decide(&store, code, PremiseStatus::Holds);
        let settle = || queued(&store, Phase::Settle);
        let view = || {
            let NodeView::Premise(view) = store.node(code.into()).unwrap() else {
                panic!("a premise")
            };
            view
        };
        let (proposer, job, _) = begun(&store, &Begin::Chain(Listed::of([scenario.flaw])));
        let propose = |status| {
            let change = StatusChange::Premise { id: code, status };
            let marked = store
                .set_status(&proposer, change, &text("reviewed"))
                .unwrap();
            (json!(marked), marks(&store, last_event(&store)))
        };
        let concerns = vec![(code.into(), EventEffect::Concerns)];
        let decided = json!({"status": "holds", "owed": []});
        assert_eq!(
            propose(PremiseStatus::Holds),
            (decided.clone(), concerns.clone())
        );
        assert!(
            settle().is_empty() && view().proposed.is_none(),
            "a restatement"
        );
        assert_eq!(
            propose(PremiseStatus::Fails),
            (
                json!({"status": "holds", "proposed": "fails", "owed": ["settle"]}),
                vec![(code.into(), EventEffect::Disputes)]
            )
        );
        end_job(&store, job);
        assert_eq!(settle(), [NodeId::from(code)]);
        let disputed = view();
        let proposed = disputed.proposed.unwrap();
        assert_eq!(
            (
                disputed.status,
                disputed.disputed,
                proposed.value,
                &proposed.agent
            ),
            (PremiseStatus::Holds, true, PremiseStatus::Fails, &proposer)
        );

        serve(&store, &actor, &["decoder-api"]).unwrap();
        let (settler, job) = child_agent(&store, JobState::Running);
        let begun = store
            .begin(&settler, &Begin::Settle(Listed::of([code])))
            .unwrap();
        assert_eq!(
            (begun.proposals.iter())
                .map(|subject| (subject.node, &subject.proposal.value))
                .collect::<Vec<_>>(),
            [(NodeId::from(code), &Proposed::Premise(PremiseStatus::Fails))]
        );
        let holds = StatusChange::Premise {
            id: code,
            status: PremiseStatus::Holds,
        };
        let marked = store.set_status(&settler, holds, &text("traced")).unwrap();
        assert_eq!(json!(marked), decided, "its settle decided it");
        end_job(&store, job);
        assert!(settle().is_empty());

        assert_eq!(propose(PremiseStatus::Fails), (decided, concerns));
        assert!(
            settle().is_empty() && view().proposed.is_none(),
            "an answered repeat"
        );
        let edit = PremiseEdit {
            id: code,
            title: None,
            body: Some(text("checked before every copy")),
            scope: None,
            location: None,
        };
        store
            .upsert(&actor, &Upsert::Edit(NodeEdit::Premise(edit)))
            .unwrap();
        decide(&store, code, PremiseStatus::Fails);
        let dispute = NewEvidence {
            location: None,
            environment: None,
            stance: Stance::Contradicts,
            note: text("one caller skips the check"),
        };
        store.evidence(&actor, code.into(), &[dispute]).unwrap();
        decide(&store, code, PremiseStatus::Holds);
        assert_eq!(
            propose(PremiseStatus::Fails).1,
            [(code.into(), EventEffect::Disputes)],
            "answered before the premise moved"
        );
        assert_eq!(
            propose(PremiseStatus::Undecided).1,
            [(code.into(), EventEffect::Disputes)]
        );
        assert_eq!(settle(), [NodeId::from(code)]);
    }

    /// A premise a relied-on premise rests on is owed a settling look as that one is. A decided
    /// premise is owed one again once a premise it rests on is decided, either way, or disputed
    /// after its decision, but not for a decision it was decided after, nor for one its own
    /// settle recorded.
    #[test]
    fn a_decided_premise_reopens_when_what_it_rests_on_changes() {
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
        let settle = || queued(&store, Phase::Settle);
        let decide = |premise, status| decide(&store, premise, status);
        assert_eq!(settle(), [NodeId::from(parent), sub.into()]);
        decide(sub, PremiseStatus::Holds);
        decide(parent, PremiseStatus::Holds);
        assert!(settle().is_empty(), "decided after what it rests on");
        decide(sub, PremiseStatus::Fails);
        assert_eq!(settle(), [NodeId::from(parent)], "what it rests on fails");
        decide(parent, PremiseStatus::Fails);
        assert!(settle().is_empty(), "decided after the failure");
        decide(sub, PremiseStatus::Holds);
        assert_eq!(settle(), [NodeId::from(parent)], "what it rests on holds");
        decide(parent, PremiseStatus::Holds);
        let dispute = NewEvidence {
            location: None,
            environment: None,
            stance: Stance::Contradicts,
            note: text("one exit skips the check"),
        };
        store.evidence(&actor, sub.into(), &[dispute]).unwrap();
        assert_eq!(
            settle(),
            [NodeId::from(parent), sub.into()],
            "what it rests on is disputed"
        );
        let (settler, job, _) = begun(&store, &Begin::Settle(Listed::of([parent, sub])));
        for premise in [parent, sub] {
            let change = StatusChange::Premise {
                id: premise,
                status: PremiseStatus::Holds,
            };
            store.set_status(&settler, change, &text("traced")).unwrap();
        }
        end_job(&store, job);
        assert!(settle().is_empty(), "its own settle's decisions");
    }

    /// A flaw is owed a chain while no live candidate holds it, once the paths through its
    /// component and the readers and checks of the states it leaves wrong are settled, whatever
    /// a path elsewhere owes; a flaw only an excluded or disproved candidate holds, or one leaving
    /// a chain, is owed again with fresh tries, and a
    /// confirmed one only once something it rests on changes, during its chain included. An
    /// edit within its chain leaves its judgement standing.
    #[test]
    fn flaws_are_chained_until_a_live_candidate_holds_them() {
        let (_session, store, actor) = fixture();
        let scenario = scenario(&store, &actor, "decoder");
        let loose = flaw(&store, &actor, scenario.component);
        let chain = || queued(&store, Phase::Chain);
        assert!(
            chain().is_empty(),
            "the path through its component is unswept"
        );
        assert_eq!(store.run_facts().unwrap().summary.owed(Phase::Chain), 1);
        let elsewhere = component(&store, &actor, "renderer");
        let consumer = path(&store, &actor, "renderer", &[elsewhere]);
        sweep(&store, scenario.path);
        assert_eq!(
            chain(),
            [NodeId::from(loose)],
            "a path elsewhere holds nothing"
        );
        let window = state(&store, &actor, NewState::Instance);
        let read = access(
            consumer,
            window,
            Access::Read,
            location("renderer/lib.c", 3),
        );
        let wrong = Edge::FlawState {
            flaw: loose,
            state: window,
        };
        store.relink(&actor, &[read, wrong], &[]).unwrap();
        assert!(
            chain().is_empty(),
            "a reader of the state it leaves wrong is unswept"
        );
        sweep(&store, consumer);
        assert!(chain().is_empty(), "the state it leaves wrong is unchecked");
        let basis = premise(&store, &actor, PremiseScope::Code);
        check(&store, window, &[basis]);
        assert_eq!(chain(), [NodeId::from(loose)]);
        let unwrong = Edge::FlawState {
            flaw: loose,
            state: window,
        };
        store.relink(&actor, &[], &[unwrong]).unwrap();
        let route = path(&store, &actor, "route", &[scenario.component]);
        sweep(&store, route);
        let held = candidate(&store, &actor, route, &[loose]);
        assert!(chain().is_empty());
        let deployed = premise(&store, &actor, PremiseScope::Deployment);
        let needs = Edge::PathPremise {
            path: route,
            premise: deployed,
        };
        store.relink(&actor, &[needs], &[]).unwrap();
        judge(&store, loose, FlawStatus::Confirmed);
        assert!(chain().is_empty());
        let answered = StatusChange::Premise {
            id: deployed,
            status: PremiseStatus::Fails,
        };
        store
            .set_status(&actor, answered, &text("not deployed"))
            .unwrap();
        assert_eq!(
            chain(),
            [NodeId::from(loose)],
            "an excluded candidate holds nothing"
        );
        let gone = premise(&store, &actor, PremiseScope::Code);
        let needs = Edge::FlawPremise {
            flaw: loose,
            premise: gone,
        };
        store.relink(&actor, &[needs], &[]).unwrap();
        decide(&store, gone, PremiseStatus::Fails);
        review_at(&store, held, HIGH, Verdict::Disproved);
        assert_eq!(
            chain(),
            [NodeId::from(loose)],
            "a disproved candidate holds nothing"
        );

        let apart = flaw(&store, &actor, scenario.component);
        let confirmed = StatusChange::Flaw {
            id: apart,
            status: FlawStatus::Confirmed,
        };
        let (questioner, job, _) = begun(&store, &Begin::Chain(Listed::of([apart])));
        store
            .set_status(&questioner, confirmed.clone(), &text("no consequence"))
            .unwrap();
        let edit = FlawEdit {
            id: apart,
            title: None,
            body: Some(text("the copy is bounded by its caller")),
            component: None,
            location: None,
            cwe: None,
        };
        store
            .upsert(&questioner, &Upsert::Edit(NodeEdit::Flaw(edit)))
            .unwrap();
        end_job(&store, job);
        assert_eq!(chain(), [NodeId::from(loose)], "its chain's own edit");
        let (questioner, job, _) = begun(&store, &Begin::Chain(Listed::of([apart])));
        let rests = Edge::FlawPremise {
            flaw: apart,
            premise: premise(&store, &actor, PremiseScope::Code),
        };
        store.relink(&actor, &[rests], &[]).unwrap();
        store
            .set_status(&questioner, confirmed, &text("no consequence"))
            .unwrap();
        end_job(&store, job);
        assert_eq!(
            chain(),
            [NodeId::from(loose), apart.into()],
            "what it rests on changed while it was chained"
        );

        let judge = |flaw, status| judge(&store, flaw, status);
        let decide = |premise| decide(&store, premise, PremiseStatus::Holds);
        let (confirmed, refuted) = (
            flaw(&store, &actor, scenario.component),
            flaw(&store, &actor, scenario.component),
        );
        let code = premise(&store, &actor, PremiseScope::Code);
        let links = [confirmed, refuted].map(|flaw| Edge::FlawPremise {
            flaw,
            premise: code,
        });
        store.relink(&actor, &links, &[]).unwrap();
        judge(confirmed, FlawStatus::Confirmed);
        judge(refuted, FlawStatus::Refuted);
        judge(apart, FlawStatus::Confirmed);
        assert_eq!(chain(), [NodeId::from(loose)]);
        decide(code);
        assert_eq!(
            chain(),
            [NodeId::from(loose), confirmed.into()],
            "a decided premise re-owes the confirmed flaw resting on it"
        );
        let dispute = NewEvidence {
            location: None,
            environment: None,
            stance: Stance::Contradicts,
            note: text("the bound is skipped on retry"),
        };
        store.evidence(&actor, refuted.into(), &[dispute]).unwrap();
        decide(code);
        assert_eq!(
            chain(),
            [NodeId::from(loose), confirmed.into(), refuted.into()],
            "a premise decision leaves the dispute standing"
        );

        let edited = flaw(&store, &actor, scenario.component);
        judge(edited, FlawStatus::Refuted);
        let edit = FlawEdit {
            id: edited,
            title: None,
            body: Some(text("the bound is skipped on every retry")),
            component: None,
            location: None,
            cwe: None,
        };
        store
            .upsert(&actor, &Upsert::Edit(NodeEdit::Flaw(edit)))
            .unwrap();
        assert_eq!(
            chain(),
            [
                NodeId::from(loose),
                confirmed.into(),
                refuted.into(),
                edited.into()
            ],
            "an edit since its judgement reads it suspected"
        );
        exhaust(&store, &Begin::Chain(Listed::of([loose])));
        let behind = candidate(&store, &actor, scenario.path, &[confirmed, loose]);
        review_at(&store, behind, HIGH, Verdict::Disproved);
        assert_eq!(
            chain()[..2],
            [NodeId::from(loose), confirmed.into()],
            "a disproval releases a flaw held behind the root with fresh tries"
        );
        exhaust(&store, &Begin::Chain(Listed::of([loose])));
        let holder = candidate(&store, &actor, scenario.path, &[scenario.flaw, loose]);
        assert!(!chain().contains(&loose.into()));
        let edit = CandidateEdit {
            id: holder,
            title: None,
            body: None,
            actions: None,
            chain: Some(vec![scenario.flaw].try_into().unwrap()),
        };
        store
            .upsert(&actor, &Upsert::Edit(NodeEdit::Candidate(edit)))
            .unwrap();
        assert_eq!(
            chain()[0],
            NodeId::from(loose),
            "leaving a chain behind its root releases it with fresh tries"
        );
    }

    /// A flaw leaving a state wrong is owed a chain, even while a live candidate holds it, until
    /// one begins, however many paths read the state; a read of the state recorded since owes it
    /// once more, a merged state's included, and a write does not. A refuted flaw is owed none. A chain that replaces its
    /// flaw with a new one merged into it owes the new one a chain, resting on the merge.
    #[test]
    fn a_chain_is_owed_once_per_move_of_its_states_readers() {
        let (_session, store, actor) = fixture();
        let [decoder, consumer] =
            ["decoder", "consumer"].map(|name| component(&store, &actor, name));
        let writer = path(&store, &actor, "writer", &[decoder]);
        let [first, second, later] =
            ["first", "second", "later"].map(|name| path(&store, &actor, name, &[consumer]));
        let window = state(&store, &actor, NewState::Instance);
        let at = location("decoder/lib.c", 3);
        let mut links = vec![access(writer, window, Access::Write, at.clone())];
        links
            .extend([first, second].map(|reader| access(reader, window, Access::Read, at.clone())));
        store.relink(&actor, &links, &[]).unwrap();
        for path in [writer, first, second, later] {
            sweep(&store, path);
        }
        let basis = premise(&store, &actor, PremiseScope::Code);
        check(&store, window, &[basis]);
        let stale = flaw(&store, &actor, decoder);
        candidate(&store, &actor, writer, &[stale]);
        let chain = || queued(&store, Phase::Chain);
        assert!(chain().is_empty(), "a held flaw leaving nothing wrong");
        let wrong = Edge::FlawState {
            flaw: stale,
            state: window,
        };
        store.relink(&actor, &[wrong], &[]).unwrap();
        assert_eq!(chain(), [NodeId::from(stale)]);
        let (_, job, _) = begun(&store, &Begin::Chain(Listed::of([stale])));
        end_job(&store, job);
        assert!(chain().is_empty(), "its chain began");
        let write = access(later, window, Access::Write, at.clone());
        store.relink(&actor, &[write], &[]).unwrap();
        check(&store, window, &[basis]);
        assert!(chain().is_empty(), "a writer recorded since");
        let read = access(later, window, Access::Read, at);
        store.relink(&actor, &[read], &[]).unwrap();
        check(&store, window, &[basis]);
        assert_eq!(chain(), [NodeId::from(stale)], "a reader recorded since");
        let copy = state(&store, &actor, NewState::Instance);
        let reader = path(&store, &actor, "reader", &[consumer]);
        sweep(&store, reader);
        let read = access(reader, copy, Access::Read, location("consumer/lib.c", 9));
        store.relink(&actor, &[read], &[]).unwrap();
        let edit = FlawEdit {
            id: stale,
            title: None,
            body: Some(text("the window is read after the retry")),
            component: None,
            location: None,
            cwe: None,
        };
        store
            .upsert(&actor, &Upsert::Edit(NodeEdit::Flaw(edit)))
            .unwrap();
        let (_, job, _) = begun(&store, &Begin::Chain(Listed::of([stale])));
        end_job(&store, job);
        let merge = Merge {
            node: copy.into(),
            into: window.into(),
            note: text("the same window"),
        };
        store.merge(&actor, &merge).unwrap();
        check(&store, window, &[basis]);
        assert_eq!(chain(), [NodeId::from(stale)], "a merged state's reader");
        judge(&store, stale, FlawStatus::Refuted);
        assert!(chain().is_empty(), "a refuted flaw");
        let replaced = flaw(&store, &actor, consumer);
        let (questioner, job, _) = begun(&store, &Begin::Chain(Listed::of([replaced])));
        let replacement = flaw(&store, &questioner, consumer);
        let merge = Merge {
            node: replaced.into(),
            into: replacement.into(),
            note: text("restated"),
        };
        store.merge(&questioner, &merge).unwrap();
        end_job(&store, job);
        assert_eq!(chain(), [NodeId::from(replacement)]);
        assert_eq!(store.run_facts().unwrap().summary.owed(Phase::Chain), 1);
    }

    /// A flaw's chain goes with the flaws a live candidate holds with it, not those only a
    /// disproved one does, those sharing a code premise with it, and those in a named unit with
    /// it.
    #[test]
    fn chains_bundle_flaws_linked_by_a_candidate_a_premise_or_a_unit() {
        let (_session, store, actor) = fixture();
        let decoder = component(&store, &actor, "decoder");
        let writer = path(&store, &actor, "writer", &[decoder]);
        let window = state(&store, &actor, NewState::Instance);
        let write = access(writer, window, Access::Write, location("decoder/lib.c", 3));
        store.relink(&actor, &[write], &[]).unwrap();
        sweep(&store, writer);
        check(
            &store,
            window,
            &[premise(&store, &actor, PremiseScope::Code)],
        );
        let [head, beside] = [3, 9]
            .map(|line| flaw_at(&store, &actor, decoder, in_function("lib.c", line, "parse")));
        let [held, sharing, disproved] = [(); 3].map(|_| flaw(&store, &actor, decoder));
        let [common, failing] = [(); 2].map(|_| premise(&store, &actor, PremiseScope::Code));
        let depends = |flaw, premise| Edge::FlawPremise { flaw, premise };
        let wrong = |flaw| Edge::FlawState {
            flaw,
            state: window,
        };
        let links = [
            depends(head, common),
            depends(sharing, common),
            depends(disproved, failing),
            wrong(head),
            wrong(held),
        ];
        store.relink(&actor, &links, &[]).unwrap();
        candidate(&store, &actor, writer, &[head, held]);
        let gone = candidate(&store, &actor, writer, &[head, disproved]);
        decide(&store, failing, PremiseStatus::Fails);
        review_at(&store, gone, HIGH, Verdict::Disproved);
        assert_eq!(
            bundled(&store, Phase::Chain, head),
            [beside, held, sharing].map(NodeId::from)
        );
        let apart = ["lib.c", "main.c"]
            .map(|file| flaw_at(&store, &actor, decoder, in_function(file, 20, "emit")));
        let policy = premise(&store, &actor, PremiseScope::Deployment);
        let links = apart.map(|flaw| depends(flaw, policy));
        store.relink(&actor, &links, &[]).unwrap();
        assert_eq!(
            apart.map(|flaw| bundled(&store, Phase::Chain, flaw)),
            [Vec::new(), Vec::new()],
            "a shared deployment premise"
        );
    }
}
