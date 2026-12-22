//! Sweep work: paths owing a sweep, and states owing a check across calls.

use super::*;

/// Path `$p` is unswept and enters within the scope: a correction of a swept path owes nothing.
macro_rules! unswept {
    ($p:expr) => {
        concat!(
            "(SELECT status='unswept' FROM path WHERE node=",
            $p,
            ") AND NOT ",
            $crate::store::work::scope::unscoped!($p)
        )
    };
}
pub(in crate::store) use unswept;

/// A sweep can examine location row `xl` now: the session's sweeps can examine its kind, and an
/// environment for no particular candidate serves an interface.
macro_rules! examinable {
    () => {
        "(EXISTS (SELECT 1 FROM run_location xr WHERE xr.kind=xl.kind) AND (xl.kind!='interface' \
         OR EXISTS (SELECT 1 FROM interface_location xi CROSS JOIN environment_interface xe ON \
         xe.interface=xi.interface CROSS JOIN environment xv ON xv.id=xe.environment AND \
         xv.candidate IS NULL WHERE xi.location=xl.id)))"
    };
}
pub(in crate::store) use examinable;

/// Path `$p`'s sweep waits for something to examine: it can examine none of the locations the
/// path runs through. One running through none is read to place it.
macro_rules! unexaminable {
    ($p:expr) => {
        concat!(
            "(SELECT max(",
            $crate::store::work::queues::examinable!(),
            ") FROM (",
            $crate::store::ledger::facts::sites!($p),
            ") xs CROSS JOIN location xl ON xl.id=xs.location) IS 0"
        )
    };
}
pub(in crate::store) use unexaminable;

/// How many unretracted paths access state `$s`: the more, the likelier a state keys a bundle.
macro_rules! reach {
    ($s:expr) => {
        concat!(
            "(SELECT count(DISTINCT kc.path) FROM path_state kc JOIN path kq ON kq.node=kc.path AND \
             kq.status!='retracted' WHERE kc.state=",
            $s,
            ")"
        )
    };
}

/// A bundle's `br`: the [`reach`] of each recorded `$scopes` state the paths `$paths` selects
/// access, counted once for every member ranking it; with no arguments, state `ks.state`'s.
macro_rules! reached {
    () => {
        "(SELECT br.reach FROM br WHERE br.state=ks.state)"
    };
    ($paths:expr, $scopes:literal) => {
        concat!(
            "br(state,reach) AS MATERIALIZED (SELECT rs.state,",
            reach!("rs.state"),
            " FROM (SELECT DISTINCT ks.state FROM (",
            $paths,
            ") rp CROSS JOIN path_state ks ON ks.path=rp.path CROSS JOIN state kt ON \
             kt.node=ks.state AND kt.scope IN (",
            $scopes,
            ") AND kt.status='recorded') rs)"
        )
    };
}

/// The state keying path `$p`'s sweep bundle: of the recorded handed states it reads or writes,
/// the one the most unretracted paths access, the instance handle every call on that instance
/// shares, so those calls bundle together whatever order their states were recorded in; else
/// the recorded instance state the most such paths access; none when it accesses neither. Ties
/// go to the lowest. `$reach` ranks state `ks.state`.
macro_rules! key_state {
    ($p:expr, $reach:expr) => {
        concat!(
            "coalesce(",
            key_state!(@ concat!("=", $p), "handed", $reach),
            ",",
            key_state!(@ concat!("=", $p), "instance", $reach),
            ")"
        )
    };
    // Of the recorded `$scope` states the paths `ks.path$paths` selects access, the one `$reach`
    // ranks highest, ties to the lowest. Read from the paths' accesses: the scope's states are
    // the run's, nearly all accessed by none of them.
    (@ $paths:expr, $scope:literal, $reach:expr) => {
        concat!(
            "(SELECT ks.state FROM path_state ks CROSS JOIN state kt ON kt.node=ks.state AND \
             kt.scope='",
            $scope,
            "' AND kt.status='recorded' WHERE ks.path",
            $paths,
            " GROUP BY ks.state ORDER BY ",
            $reach,
            " DESC,ks.state LIMIT 1)"
        )
    };
}

/// The unretracted paths writing the states `kw.state$states` selects.
macro_rules! writers {
    ($states:expr) => {
        concat!(
            "SELECT kw.path FROM path_state kw JOIN path kp ON kp.node=kw.path AND \
             kp.status!='retracted' WHERE kw.state",
            $states,
            " AND kw.access='write'"
        )
    };
}

/// The state keying state `$s`'s check bundle: a handed state itself; an instance state, the
/// handed state its unretracted writer paths access that the most such paths access, as a path's
/// sweep is keyed, so the value a call hands back is checked with what its producers leave in the
/// instance the next call resumes from; else the state itself. `$reach` ranks state `ks.state`.
macro_rules! check_key {
    ($s:expr, $reach:expr) => {
        concat!(
            "coalesce((SELECT kh.node FROM state kh WHERE kh.node=",
            $s,
            " AND kh.scope='handed'),",
            key_state!(@ concat!(" IN (", writers!(concat!("=", $s)), ")"), "handed", $reach),
            ",",
            $s,
            ")"
        )
    };
}

/// State `$s`'s check recorded at event `$event` is stale: the state was accessed, edited or
/// merged into since. A check recorded outside one of its own stands on nothing, and reads
/// null.
macro_rules! check_stale {
    ($s:expr, $event:expr) => {
        concat!(
            $crate::store::ledger::bearing::basis!("check", $s),
            ">",
            $crate::store::ledger::standing::stamp!("check", $event, $s)
        )
    };
}
pub(in crate::store) use check_stale;

/// State `$s` owes a check across calls: a recorded instance or handed state never checked, or
/// whose check is stale, that an unretracted path accesses, not only paths outside the scope. A
/// state no path accesses yet has nothing to hold its invariant against.
macro_rules! check_owed {
    ($s:expr) => {
        concat!(
            "EXISTS (SELECT 1 FROM state co LEFT JOIN state_check cc ON cc.state=co.node WHERE \
             co.node=",
            $s,
            " AND co.scope IN ('instance','handed') AND co.status='recorded' AND ifnull(",
            check_stale!("co.node", "cc.event"),
            ",1) AND EXISTS (SELECT 1 FROM path_state ca JOIN path cp ON cp.node=ca.path AND \
             cp.status!='retracted' WHERE ca.state=co.node) AND NOT ",
            $crate::store::work::scope::state_outside!("co.node"),
            ")"
        )
    };
}

/// Owed unless the path waits for something to examine: what a sweep cannot examine of the rest
/// it records as undecided premises. Ready once the components its path steps through owe no
/// pending look. Bundled by state: a path goes with every ready one sharing the state its
/// sweep's bundle is keyed on, and alone when it accesses none.
pub(super) const SWEEP: Sql = phase_sql!(
    inventoried;
    "sweep",
    "path",
    concat!(unswept!("n.id"), " AND NOT ", unexaminable!("n.id")),
    "NULL",
    concat!(
        "WITH bk(state) AS MATERIALIZED (SELECT ",
        key_state!("?1", reach!("ks.state")),
        "),bp(path) AS MATERIALIZED (SELECT DISTINCT bs.path FROM bk CROSS JOIN path_state bs ON \
         bs.state=bk.state),",
        reached!("SELECT path FROM bp", "'handed','instance'"),
        " SELECT bp.path FROM bp WHERE ",
        key_state!("bp.path", reached!()),
        "=(SELECT state FROM bk)"
    )
);

/// The mode that works `phase`'s entries on `nodes`: sweeps go to the one that can run and
/// observe the target only while there is something on their paths for it to.
pub(in crate::store) fn mode(db: &Db, phase: Phase, nodes: &[NodeId]) -> Result<ModeName> {
    let observes = phase == Phase::Sweep
        && stored(
            db,
            concat!(
                "SELECT EXISTS (SELECT 1 FROM json_each(?1) j WHERE EXISTS (SELECT 1 FROM (",
                crate::store::ledger::facts::sites!("j.value"),
                ") xs CROSS JOIN location xl ON xl.id=xs.location WHERE xl.kind!='code' AND ",
                examinable!(),
                "))"
            ),
            params![json_list(nodes)?],
            |row| Ok(row.get(0)?),
        )?;
    Ok(if observes {
        crate::modes::probe()
    } else {
        phase.mode()
    })
}

/// Ready once no path accessing it owes a pending sweep: an access a path's sweep records later
/// owes the check again. Bundled by state: a state goes with every ready one sharing the state
/// its check's bundle is keyed on, the instance states written on the paths accessing a handed
/// state with it.
pub(super) const CHECK: Sql = phase_sql!(
    "check",
    "state",
    check_owed!("n.id"),
    concat!(
        "NOT EXISTS (SELECT 1 FROM path_state rk WHERE rk.state=n.id AND ",
        pending!("sweep", "rk.path"),
        ")"
    ),
    "NULL",
    concat!(
        "WITH bk(state) AS MATERIALIZED (SELECT ",
        check_key!("?1", reach!("ks.state")),
        "),bw(state) AS MATERIALIZED (SELECT DISTINCT bw.state FROM bk CROSS JOIN path_state bh \
         ON bh.state=bk.state CROSS JOIN path_state bw ON bw.path=bh.path AND bw.access='write'),",
        reached!(writers!(" IN (SELECT state FROM bw)"), "'handed'"),
        " SELECT state FROM bk UNION SELECT bw.state FROM bw WHERE ",
        check_key!("bw.state", reached!()),
        "=(SELECT state FROM bk)"
    )
);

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
