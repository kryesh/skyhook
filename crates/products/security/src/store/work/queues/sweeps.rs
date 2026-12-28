//! Sweep work: paths owing a sweep, and states owing a check across calls.

use std::cmp::Reverse;

use super::*;

/// Path `p` is unswept and enters within the scope: a correction of a swept path owes nothing.
pub(in crate::store) fn unswept(p: &str) -> String {
    format!(
        "(SELECT status='unswept' FROM path WHERE node={p}) AND NOT {}",
        scope::unscoped(p)
    )
}

/// A sweep can examine location row `xl` now: the session's sweeps can examine its kind, and an
/// environment for no particular candidate serves an interface.
pub(in crate::store) const EXAMINABLE: &str = "(EXISTS (SELECT 1 FROM run_location xr WHERE \
     xr.kind=xl.kind) AND (xl.kind!='interface' OR EXISTS (SELECT 1 FROM interface_location xi \
     CROSS JOIN environment_interface xe ON xe.interface=xi.interface CROSS JOIN environment xv \
     ON xv.id=xe.environment AND xv.candidate IS NULL WHERE xi.location=xl.id)))";

/// Path `p`'s sweep waits for something to examine: it can examine none of the locations the
/// path runs through. One running through none is read to place it.
pub(in crate::store) fn unexaminable(p: &str) -> String {
    format!(
        "(SELECT max({EXAMINABLE}) FROM ({}) xs CROSS JOIN location xl ON xl.id=xs.location) IS 0",
        facts::sites(p)
    )
}

/// A path owes its sweep unless it waits for something to examine: what a sweep cannot examine
/// of the rest it records as undecided premises.
pub(super) fn sweep_owed(p: &str) -> String {
    format!("{} AND NOT {}", unswept(p), unexaminable(p))
}

/// State `s`'s check recorded at event `event` is stale: the state was accessed, edited or
/// merged into since. A check recorded outside one of its own stands on nothing, and reads
/// null.
pub(in crate::store) fn check_stale(s: &str, event: &str) -> String {
    format!(
        "{}>{}",
        bearing::basis(Phase::Check, s),
        standing::stamp(Phase::Check, event, s)
    )
}

/// State `s` owes a check across calls: a recorded instance or handed state never checked, or
/// whose check is stale, that an unretracted path accesses, not only paths outside the scope. A
/// state no path accesses yet has nothing to hold its invariant against.
pub(super) fn check_owed(s: &str) -> String {
    format!(
        "EXISTS (SELECT 1 FROM state co LEFT JOIN state_check cc ON cc.state=co.node WHERE \
         co.node={s} AND co.scope IN ('instance','handed') AND co.status='recorded' AND \
         ifnull({},1) AND EXISTS (SELECT 1 FROM path_state ca JOIN path cp ON cp.node=ca.path AND \
         cp.status!='retracted' WHERE ca.state=co.node) AND NOT {})",
        check_stale("co.node", "cc.event"),
        scope::state_outside("co.node")
    )
}

/// For each of `choices`, the one of its states that keys a bundle: that the most unretracted
/// paths access, ties to the lowest; none of no states.
fn widest<I>(graph: &mut Graph, choices: Vec<(I, Vec<StateId>)>) -> Result<Vec<(I, StateId)>> {
    // A lone state keys its bundle however many paths access it.
    let contested = choices.iter().filter(|(_, states)| states.len() > 1);
    graph
        .reach
        .load(contested.flat_map(|(_, states)| states.iter().copied()))?;
    let widest = |states: Vec<StateId>| match states[..] {
        [lone] => Some(lone),
        _ => (states.into_iter())
            .max_by_key(|&state| (graph.reach.one(state).copied(), Reverse(state))),
    };
    let keyed = choices.into_iter();
    Ok(keyed
        .filter_map(|(of, states)| Some((of, widest(states)?)))
        .collect())
}

/// The state keying each of `paths`' sweep bundle: of the recorded handed states it reads or
/// writes, the one the most unretracted paths access, the instance handle every call on that
/// instance shares, so those calls bundle together whatever order their states were recorded in;
/// else the recorded instance state the most such paths access; none when it accesses neither.
fn sweep_keys(graph: &mut Graph, paths: &[PathId]) -> Result<Vec<(PathId, StateId)>> {
    graph.accessed.load(paths.iter().copied())?;
    let choices = paths.iter().map(|&path| {
        let accessed = graph.accessed.of(path).iter();
        let of = |handed| accessed.clone().filter(move |(_, is)| *is == handed);
        let states = match of(true).next() {
            Some(_) => each(of(true).map(|&(state, _)| state)),
            None => each(of(false).map(|&(state, _)| state)),
        };
        (path, states)
    });
    let choices = choices.collect();
    widest(graph, choices)
}

/// The state keying each of `states`' check bundle: a handed state itself; an instance state,
/// the handed state its unretracted writer paths access that the most such paths access, as a
/// path's sweep is keyed, so the value a call hands back is checked with what its producers
/// leave in the instance the next call resumes from; else the state itself.
fn check_keys(graph: &mut Graph, states: &[StateId]) -> Result<Vec<(StateId, StateId)>> {
    graph.handed.load(states.iter().copied())?;
    let handed = |graph: &Graph, state: StateId| graph.handed.one(state) == Some(&true);
    let produced = states
        .iter()
        .copied()
        .filter(|&state| !handed(graph, state));
    let produced: Vec<StateId> = produced.collect();
    graph.writers.load(produced.iter().copied())?;
    let writers = produced.iter().flat_map(|&state| graph.writers.of(state));
    graph.accessed.load(writers.copied())?;
    let choices = produced.iter().map(|&state| {
        let accessed = (graph.writers.of(state).iter()).flat_map(|&path| graph.accessed.of(path));
        let handed = accessed.filter(|(_, handed)| *handed);
        (state, each(handed.map(|&(state, _)| state)))
    });
    let choices = choices.collect();
    let keyed: HashMap<StateId, StateId> = widest(graph, choices)?.into_iter().collect();
    let key = |state: &StateId| (*state, *keyed.get(state).unwrap_or(state));
    Ok(states.iter().map(key).collect())
}

/// For each of `heads`, those of `members` keyed on the state it is.
fn bundled_by<I: Copy + Into<NodeId>>(
    heads: Vec<(I, StateId)>,
    members: Vec<(I, StateId)>,
) -> HashMap<NodeId, Vec<NodeId>> {
    let mut by = HashMap::<StateId, Vec<NodeId>>::new();
    for (member, key) in members {
        by.entry(key).or_default().push(member.into());
    }
    let bundle = |key| by.get(&key).cloned().unwrap_or_default();
    (heads.into_iter())
        .map(|(head, key)| (head.into(), bundle(key)))
        .collect()
}

impl Queues<'_> {
    /// The mode that works `phase`'s entries on `nodes`: sweeps go to the one that can run and
    /// observe the target only while there is something on their paths for it to, a location
    /// that is no code and that a sweep can examine now.
    pub(in crate::store) fn mode(&mut self, phase: Phase, nodes: &[NodeId]) -> Result<ModeName> {
        if phase != Phase::Sweep {
            return Ok(phase.mode());
        }
        let sited = &mut self.graph.sited;
        sited.load(typed(nodes))?;
        let observable = |path| sited.of(path).iter().any(|&(_, examinable)| examinable);
        Ok(match typed(nodes).any(observable) {
            true => crate::modes::probe(),
            false => phase.mode(),
        })
    }

    /// Those of `paths` whose sweep waits: a component one steps through owes a pending look.
    pub(super) fn waiting_sweeps(&mut self, paths: &[NodeId]) -> Result<HashSet<NodeId>> {
        if self.held()?.is_empty() {
            return Ok(HashSet::new());
        }
        self.graph.steps.load(typed(paths))?;
        let held = self.held.as_deref().unwrap_or_default();
        let holds = |at: &ComponentId| held.binary_search(&NodeId::from(*at)).is_ok();
        let waits = |path: &&NodeId| self.graph.steps.of(PathId::of(**path)).iter().any(holds);
        Ok(paths.iter().filter(waits).copied().collect())
    }

    /// Those of `states` whose check waits: a path accessing one owes a pending sweep. An access
    /// a path's sweep records later owes the check again.
    pub(super) fn waiting_checks(&mut self, states: &[NodeId]) -> Result<HashSet<NodeId>> {
        self.graph.accessing.load(typed(states))?;
        let accessing = |state: &NodeId| self.graph.accessing.of(StateId::of(*state)).iter();
        let paths = states.iter().flat_map(accessing).map(|&(path, _)| path);
        self.ask(Phase::Sweep, Vec::from_iter(paths))?;
        let waits = |state: &&NodeId| {
            let mut accessing = self.graph.accessing.of(StateId::of(**state)).iter();
            accessing.any(|&(path, _)| self.pending(Phase::Sweep, path))
        };
        Ok(states.iter().filter(waits).copied().collect())
    }

    /// The offered paths bundled with each of `heads`, by state: a path goes with every one
    /// sharing the state its sweep's bundle is keyed on, and alone when it accesses none.
    pub(super) fn sweeps_with(&mut self, heads: &[NodeId]) -> Result<HashMap<NodeId, Vec<NodeId>>> {
        let heads: Vec<PathId> = typed(heads).collect();
        let keys = sweep_keys(&mut self.graph, &heads)?;
        let accessing = &mut self.graph.accessing;
        accessing.load(keys.iter().map(|&(_, key)| key))?;
        let sharing = keys.iter().flat_map(|&(_, key)| accessing.of(key));
        let mut sharing = each(sharing.map(|&(path, _)| path));
        self.ask(Phase::Sweep, sharing.iter().copied())?;
        sharing.retain(|&path| self.offers(Phase::Sweep, path));
        let members = sweep_keys(&mut self.graph, &sharing)?;
        Ok(bundled_by(keys, members))
    }

    /// The offered states bundled with each of `heads`, by state: a state goes with every one
    /// sharing the state its check's bundle is keyed on, the instance states written on the
    /// paths accessing a handed state with it. Only a state a key's paths write can share it.
    pub(super) fn checks_with(&mut self, heads: &[NodeId]) -> Result<HashMap<NodeId, Vec<NodeId>>> {
        let heads: Vec<StateId> = typed(heads).collect();
        let graph = &mut self.graph;
        let keys = check_keys(graph, &heads)?;
        graph.accessing.load(keys.iter().map(|&(_, key)| key))?;
        let accessing = keys.iter().flat_map(|&(_, key)| graph.accessing.of(key));
        let accessing = each(accessing.map(|&(path, _)| path));
        graph.written.load(accessing.iter().copied())?;
        let written = accessing.iter().flat_map(|&path| graph.written.of(path));
        let mut sharing = each(written.copied().chain(keys.iter().map(|&(_, key)| key)));
        self.ask(Phase::Check, sharing.iter().copied())?;
        sharing.retain(|&state| self.offers(Phase::Check, state));
        let members = check_keys(&mut self.graph, &sharing)?;
        Ok(bundled_by(keys, members))
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use skyhook_base::bounded::Bounded;

    use super::*;
    use crate::store::tests::{
        HIGH, access, assess, begun, check, component, daemon, decide, edit, end_job, fixture,
        flaw, location, look, operation, path, path_from, premise, restep, route, scenario, serve,
        state, sweep, text, unlooked, validated, verdict, workable_blocking, write_up,
    };
    use crate::store::work::queues::tests::{exhaust, queued, status};
    use skyhook_display::tool::policy::Capability;

    /// A path is owed one sweep: two tasks leaving it unswept exhaust it, with their child's
    /// reply, until it is marked unswept or its path changes; once swept, a later correction
    /// owes nothing. An unswept mark leaves its candidates' settled work settled. One reading
    /// nothing, or with no step yet, is owed a sweep as any other.
    #[test]
    fn a_path_is_swept_once() {
        let (_session, store, actor) = fixture();
        let scenario = validated(&store, &actor, "decoder");
        let owed = NodeId::from(scenario.path);
        let sweep_work = Begin::Sweep(Listed::of([scenario.path]));
        exhaust(&store, &sweep_work);
        let unswept = StatusChange::Path {
            id: scenario.path,
            status: PathStatus::Unswept,
        };
        store
            .set_status(&actor, unswept, &text("cut short"))
            .unwrap();
        assert_eq!(
            queued(&store, Phase::Sweep),
            [owed],
            "an unswept mark offers the sweep again"
        );
        assert_eq!(
            status(&store, scenario.candidate),
            Status::Validated,
            "its candidate's review stays settled"
        );
        let tasks = exhaust(&store, &sweep_work);
        let exhausted = store.synthesis(&[]).unwrap().exhausted;
        assert_eq!(exhausted[0].tasks, tasks);
        assert_eq!(
            exhausted
                .iter()
                .map(|entry| (entry.node, entry.reply.as_deref()))
                .collect::<Vec<_>>(),
            [(owed, None)]
        );
        let correct = |note: &str| {
            let steps = [(scenario.component, "calls"), (scenario.component, note)];
            restep(&store, &actor, scenario.path, &steps);
        };
        correct("returns");
        assert_eq!(
            queued(&store, Phase::Sweep),
            [owed],
            "a corrected path is offered again"
        );
        sweep(&store, scenario.path);
        correct("loops");
        assert!(
            queued(&store, Phase::Sweep).is_empty(),
            "a swept path stays swept"
        );

        let entry = Some(location("decoder/timer.c", 1));
        let timer = route(&store, &actor, "timer", &[scenario.component], entry);
        let stepless = route(&store, &actor, "stepless", &[], None);
        assert_eq!(
            queued(&store, Phase::Sweep),
            [NodeId::from(timer), stepless.into()]
        );
    }

    /// A retracted path owes no sweep, exhausted or not, and counts nowhere, the component only
    /// it reaches unreached; the premises it relies on owe no settling look, ask nothing of the
    /// user and hold back no review of the candidate performing it. Marked unswept again, it is
    /// offered its sweep afresh, and the premises it relies on are back in its candidates'
    /// chains, so a verdict and report made while it was retracted no longer stand.
    #[test]
    fn a_retracted_path_owes_nothing_until_restored() {
        let (_session, store, actor) = fixture();
        let scenario = scenario(&store, &actor, "decoder");
        let (code, deployment) = (
            premise(&store, &actor, PremiseScope::Code),
            premise(&store, &actor, PremiseScope::Deployment),
        );
        let relies = [code, deployment].map(|premise| Edge::PathPremise {
            path: scenario.path,
            premise,
        });
        store.relink(&actor, &relies, &[]).unwrap();
        exhaust(&store, &Begin::Sweep(Listed::of([scenario.path])));
        assess(&store, scenario.candidate, HIGH);
        let relied = || {
            let asked = store.synthesis(&[]).unwrap().asked;
            let review = queued(&store, Phase::Review);
            (queued(&store, Phase::Settle), asked.len(), review)
        };
        assert_eq!(relied(), (vec![NodeId::from(code)], 1, vec![]));
        let mark = |status| {
            let change = StatusChange::Path {
                id: scenario.path,
                status,
            };
            store.set_status(&actor, change, &text("in error")).unwrap();
        };
        mark(PathStatus::Retracted);
        assert!(queued(&store, Phase::Sweep).is_empty());
        assert_eq!(
            relied(),
            (vec![], 0, vec![NodeId::from(scenario.candidate)])
        );
        let summary = store.run_facts().unwrap().summary;
        assert_eq!(
            (summary.owed(Phase::Sweep), summary.exhausted(Phase::Sweep)),
            (0, 0)
        );
        let coverage = store.coverage().unwrap();
        assert_eq!((coverage.paths, coverage.unreached), (0, 1));
        verdict(&store, scenario.candidate, Verdict::Validated);
        let finding = write_up(&store, &actor, scenario.flaw, "overflow");
        let current = || {
            let NodeView::Candidate(candidate) = store.node(scenario.candidate.into()).unwrap()
            else {
                panic!("a candidate")
            };
            let NodeView::Finding(report) = store.node(finding.into()).unwrap() else {
                panic!("a finding")
            };
            (candidate.verdict.unwrap().current, report.current)
        };
        assert_eq!(current(), (true, true));
        mark(PathStatus::Unswept);
        assert_eq!(queued(&store, Phase::Sweep), [NodeId::from(scenario.path)]);
        assert_eq!(current(), (false, false));
    }

    /// An instance or handed state owes a check from its first access until one is recorded,
    /// ready once no path accessing it owes a sweep still to be tried, one held for a look
    /// included, an exhausted one not, whatever a path not accessing it owes; it is owed again
    /// once an access is recorded outside its check, which the new accessor's sweep holds back in
    /// turn, but not by its record status restated. An input or stored state owes none.
    #[test]
    fn a_state_is_checked_again_after_a_later_access() {
        let (_session, store, actor) = fixture();
        let decoder = component(&store, &actor, "decoder");
        let gateway = unlooked(&store, &actor, "gateway");
        let held = path(&store, &actor, "held", &[gateway, decoder]);
        let [apart, stream, later] =
            ["apart", "stream", "later"].map(|name| path(&store, &actor, name, &[decoder]));
        let [window, session] =
            [NewState::Instance, NewState::Stored].map(|scope| state(&store, &actor, scope));
        let owed = || store.run_facts().unwrap().summary.owed(Phase::Check);
        let coverage = || {
            let counts = store.coverage().unwrap();
            (counts.checked, counts.unchecked)
        };
        assert_eq!(owed(), 0, "no access yet");
        assert_eq!(coverage(), (0, 0));
        let at = |line| location("decoder/lib.c", line);
        let write =
            |line| [window, session].map(|state| access(stream, state, Access::Write, at(line)));
        store.relink(&actor, &write(3), &[]).unwrap();
        let read = access(held, window, Access::Read, at(3));
        store.relink(&actor, &[read], &[]).unwrap();
        let check = || queued(&store, Phase::Check);
        assert_eq!(owed(), 1);
        assert!(check().is_empty(), "an accessor owes its sweep");
        sweep(&store, stream);
        assert!(check().is_empty(), "an accessor held for a look");
        look(&store, gateway);
        exhaust(&store, &Begin::Sweep(Listed::of([held])));
        assert_eq!(
            check(),
            [NodeId::from(window)],
            "an exhausted accessor, and a path not accessing it unswept"
        );
        let (checker, job, _) = begun(&store, &Begin::Check(Listed::of([window])));
        assert_eq!(coverage(), (0, 1), "a running check is not a result");
        store.relink(&checker, &write(4), &[]).unwrap();
        let basis = premise(&store, &checker, PremiseScope::Code);
        let checked = StateMark::Checked {
            id: window,
            rests_on: Some(vec![basis]).try_into().unwrap(),
        };
        let checked = StatusChange::State(checked);
        let note = text("every writer meets every reader");
        let marked = store.set_status(&checker, checked.clone(), &note).unwrap();
        assert_eq!(json!(marked), json!({"status": "checked", "owed": []}));
        end_job(&store, job);
        assert!(check().is_empty(), "its own check's accesses");
        assert_eq!(coverage(), (1, 0));
        let restated = StatusChange::State(StateMark::Recorded { id: window });
        store
            .set_status(&actor, restated, &text("as it was"))
            .unwrap();
        assert_eq!(owed(), 0, "a restated status");
        let read = access(later, window, Access::Read, at(5));
        store.relink(&actor, &[read], &[]).unwrap();
        assert_eq!(owed(), 1, "a later access");
        let marked = store.set_status(&actor, checked, &note).unwrap();
        let unheld = json!({"status": "recorded", "owed": ["check"]});
        assert_eq!(json!(marked), unheld, "a check outside its task");
        assert_eq!(coverage(), (0, 1), "the previous check is stale");
        assert!(check().is_empty(), "its accessor's sweep comes first");
        sweep(&store, later);
        assert_eq!(check(), [NodeId::from(window)]);
        assert!(queued(&store, Phase::Sweep).contains(&NodeId::from(apart)));
        exhaust(&store, &Begin::Check(Listed::of([window])));
        assert_eq!(coverage(), (0, 1), "exhaustion does not settle the check");
    }

    /// A check rests on the premises its mark names: the check is owed again once one is decided
    /// failing or contradicted, but not when one holds.
    #[test]
    fn a_check_rests_on_the_premises_its_mark_names() {
        let (_session, store, actor) = fixture();
        let decoder = component(&store, &actor, "decoder");
        let stream = path(&store, &actor, "stream", &[decoder]);
        let window = state(&store, &actor, NewState::Instance);
        let write = access(stream, window, Access::Write, location("decoder/lib.c", 3));
        store.relink(&actor, &[write], &[]).unwrap();
        sweep(&store, stream);
        let [holding, failing] = [(); 2].map(|_| premise(&store, &actor, PremiseScope::Code));
        check(&store, window, &[holding, failing]);
        let rechecked = || queued(&store, Phase::Check);
        decide(&store, holding, PremiseStatus::Holds);
        assert!(rechecked().is_empty(), "a premise holding");
        decide(&store, failing, PremiseStatus::Fails);
        assert_eq!(rechecked(), [NodeId::from(window)], "a premise failing");
        check(&store, window, &[holding]);
        let dispute = NewEvidence {
            location: None,
            environment: None,
            stance: Stance::Contradicts,
            note: text("one caller skips the check"),
        };
        store.evidence(&actor, holding.into(), &[dispute]).unwrap();
        assert_eq!(
            rechecked(),
            [NodeId::from(window)],
            "a premise contradicted"
        );
    }

    /// A check rests on the history of each premise merged into one it names: a holding
    /// premise merged in owes it nothing, and a contradicted one owes it still once merged away.
    #[test]
    fn a_check_rests_on_its_premises_across_merges() {
        let (_session, store, actor) = fixture();
        let decoder = component(&store, &actor, "decoder");
        let stream = path(&store, &actor, "stream", &[decoder]);
        let window = state(&store, &actor, NewState::Instance);
        let write = access(stream, window, Access::Write, location("decoder/lib.c", 3));
        store.relink(&actor, &[write], &[]).unwrap();
        sweep(&store, stream);
        let [rested, restated, kept] = [(); 3].map(|_| {
            let premise = premise(&store, &actor, PremiseScope::Code);
            decide(&store, premise, PremiseStatus::Holds);
            premise
        });
        check(&store, window, &[rested]);
        let merge = |node: PremiseId, into: PremiseId| {
            let merge = Merge {
                node: node.into(),
                into: into.into(),
                note: text("the same claim"),
            };
            store.merge(&actor, &merge).unwrap();
        };
        let rechecked = || queued(&store, Phase::Check);
        merge(restated, rested);
        assert!(rechecked().is_empty(), "a holding premise merged in");
        let dispute = NewEvidence {
            location: None,
            environment: None,
            stance: Stance::Contradicts,
            note: text("one caller skips the check"),
        };
        store.evidence(&actor, rested.into(), &[dispute]).unwrap();
        assert_eq!(rechecked(), [NodeId::from(window)]);
        merge(rested, kept);
        assert_eq!(
            rechecked(),
            [NodeId::from(window)],
            "a contradicted premise merged away"
        );
    }

    /// The sweeps `store` starts, each with its mode.
    fn started(store: &Store) -> Vec<(NodeId, String)> {
        let page = store.startable(&[], &[], Bounded::new::<10>());
        (page.unwrap().items.into_iter())
            .filter(|item| item.phase == Phase::Sweep)
            .map(|item| (item.entry.node, item.mode.to_string()))
            .collect()
    }

    /// A path owes its sweep while the session can examine any location it runs through, whatever
    /// it reads there: code always, a binary with `exec`, an interface working live once an
    /// environment for any candidate serves it. One with none waits, its interfaces listed
    /// uncovered, and holds back no chain. The sweep goes to the mode that can run and observe
    /// the target only while there is something on the path for it to.
    #[test]
    fn a_path_is_swept_while_any_of_it_can_be_examined() {
        let (_session, store, actor) = fixture();
        // Serving an interface owes its component a look, which holds back no path here: none
        // steps through it.
        component(&store, &actor, "gateway");
        let handler = component(&store, &actor, "handler");
        let api = operation("gateway-api");
        let entered = |name, at| path_from(&store, &actor, name, &[handler], at);
        let code = path(&store, &actor, "code", &[handler]);
        let binary = entered("daemon", daemon(0x4012a0));
        let interface = entered("api", api.clone());
        let handled = entered("handled", api.clone());
        let calling = path(&store, &actor, "calling", &[handler]);
        let unread = route(&store, &actor, "unread", &[handler], Some(api.clone()));
        for (path, at) in [(handled, location("handler/lib.c", 9)), (calling, api)] {
            let step = json!([{"component": handler, "location": at, "note": "handles it"}]);
            edit(&store, &actor, path, json!({"steps": step})).unwrap();
        }
        let [code, binary, interface, handled, calling, unread] =
            [code, binary, interface, handled, calling, unread].map(NodeId::from);
        let (sweep_mode, probe) = ("sweep".to_owned(), "probe".to_owned());
        let uncovered = || {
            (store.synthesis(&[]).unwrap().uncovered.into_iter())
                .map(|uncovered| (uncovered.interface.to_string(), uncovered.paths))
                .collect::<Vec<_>>()
        };
        let waiting = [("gateway-api".to_owned(), 2)];
        let unserved = [
            (code, sweep_mode.clone()),
            (binary, probe.clone()),
            (handled, sweep_mode.clone()),
            (calling, sweep_mode.clone()),
        ];
        assert_eq!(started(&store), unserved);
        assert_eq!(uncovered(), waiting);

        serve(&store, &actor, &["gateway-api"]).unwrap();
        let live = crate::capabilities::SecurityCapability::Live.capability();
        let block = |blocked: &[Capability]| {
            let limited = workable_blocking(blocked.iter().cloned().collect());
            store.open_run(None, &limited).unwrap();
        };
        let reading = [code, handled, calling].map(|path| (path, sweep_mode.clone()));
        let served = [interface, handled, calling, unread].map(|path| (path, probe.clone()));
        block(std::slice::from_ref(&live));
        assert_eq!(started(&store), unserved);
        assert_eq!(uncovered(), waiting);
        block(&[live, Capability::Exec]);
        assert_eq!(started(&store), reading, "no mode runs or observes");
        block(&[Capability::Exec]);
        let observing = [&reading[..1], &served[..]].concat();
        assert_eq!(started(&store), observing);
        assert!(uncovered().is_empty(), "a binary is no interface");
        block(&[]);
        let all = [&unserved[..2], &served[..]].concat();
        assert_eq!(started(&store), all);

        let loose = flaw(&store, &actor, handler);
        for path in [code, binary, handled, calling] {
            sweep(&store, PathId(path.0));
        }
        let chained = || queued(&store, Phase::Chain) == [NodeId::from(loose)];
        assert!(!chained(), "a sweep it can start comes first");
        block(&[Capability::Network]);
        assert!(chained(), "a waiting path holds back nothing");
    }

    /// A new environment that may show what a location does, an interface it serves or any binary,
    /// gives an unfinished sweep of a path through it and an undecided premise there fresh tries,
    /// but owes nothing swept or decided, and nothing of code alone; one recorded within
    /// scheduled work is that work's own.
    #[test]
    fn an_environment_gives_what_it_may_show_fresh_tries() {
        let (_session, store, actor) = fixture();
        let handler = component(&store, &actor, "handler");
        for served in ["gateway", "admin"] {
            component(&store, &actor, served);
        }
        let entered = |name, at| path_from(&store, &actor, name, &[handler], at);
        serve(&store, &actor, &["gateway-api", "admin-api"]).unwrap();
        let code = path(&store, &actor, "code", &[handler]);
        let binary = entered("daemon", daemon(0x4012a0));
        let [api, swept] = ["api", "swept"].map(|name| entered(name, operation("gateway-api")));
        sweep(&store, swept);
        let premise_at = |at: Location| {
            let premise = premise(&store, &actor, PremiseScope::Code);
            edit(&store, &actor, premise, json!({"location": at})).unwrap();
            let relies = Edge::PathPremise {
                path: swept,
                premise,
            };
            store.relink(&actor, &[relies], &[]).unwrap();
            premise
        };
        let [reasoned, observed, decided] = [
            location("gateway/lib.c", 4),
            operation("gateway-api"),
            operation("gateway-api"),
        ]
        .map(premise_at);
        decide(&store, decided, PremiseStatus::Holds);
        for path in [code, binary, api] {
            exhaust(&store, &Begin::Sweep(Listed::of([path])));
        }
        for premise in [reasoned, observed] {
            exhaust(&store, &Begin::Settle(Listed::of([premise])));
        }
        let offered = || [Phase::Sweep, Phase::Settle].map(|phase| queued(&store, phase));
        let (sweeper, job, _) = begun(&store, &Begin::Sweep(Listed::of([api])));
        serve(&store, &sweeper, &["gateway-api"]).unwrap();
        end_job(&store, job);
        assert_eq!(offered(), [vec![], vec![]], "an agent's own copy");
        serve(&store, &actor, &["admin-api"]).unwrap();
        assert_eq!(offered(), [vec![binary.into()], vec![]]);
        serve(&store, &actor, &["gateway-api"]).unwrap();
        assert_eq!(
            offered(),
            [vec![binary.into(), api.into()], vec![observed.into()]]
        );
    }

    /// A path's sweep waits while a component it steps through, at any place, owes a look:
    /// while the look is owed or live, and not once it is marked or exhausted.
    #[test]
    fn a_sweep_waits_for_the_looks_of_its_components() {
        let (_session, store, actor) = fixture();
        let internal = component(&store, &actor, "internal");
        let gateway = unlooked(&store, &actor, "gateway");
        let request = path(&store, &actor, "request", &[internal, gateway]);
        let swept = || queued(&store, Phase::Sweep);
        assert!(swept().is_empty(), "an owed look");
        let (agent, job, _) = begun(&store, &Begin::Inventory(Listed::of([gateway])));
        assert!(swept().is_empty(), "a live look");
        let marked = StatusChange::Component {
            id: gateway,
            status: ComponentMark::Inventoried,
        };
        store.set_status(&agent, marked, &text("looked")).unwrap();
        end_job(&store, job);
        assert_eq!(swept(), [NodeId::from(request)], "a marked look");

        let parser = unlooked(&store, &actor, "parser");
        let parse = path(&store, &actor, "parse", &[parser]);
        assert_eq!(swept(), [NodeId::from(request)]);
        exhaust(&store, &Begin::Inventory(Listed::of([parser])));
        assert_eq!(
            swept(),
            [NodeId::from(request), parse.into()],
            "an exhausted look"
        );
    }
}
