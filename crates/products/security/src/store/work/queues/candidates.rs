//! Candidate work: candidates owing a review or a test.

use super::*;

/// Candidate `$c` owes a review: it starts within the scope, and no assessment stands, or it is
/// assessed at or above the threshold with no verdict standing; or a result recorded since
/// outside its review proposes another. One assessed below the threshold needs no verdict.
/// In a WHERE clause SQLite can skip the expensive verdict check in that case.
macro_rules! review_owed {
    ($c:expr) => {
        concat!(
            "(NOT ",
            $crate::store::work::scope::candidate_outside!($c),
            " AND EXISTS (SELECT 1 FROM candidate_state vk WHERE vk.candidate=",
            $c,
            " AND (NOT vk.assessed_current OR vk.assessment_proposed IS NOT NULL OR \
             (vk.shortlisted AND (NOT vk.reviewed_current OR vk.verdict_proposed IS NOT NULL)))))"
        )
    };
}

/// Candidate `$c`'s settling test settles its testing: a confirmed one while its chain is
/// uncontradicted, and an unavailable or failed one until an environment its tests rest on is
/// recorded after it. A verdict of another value or a change of its chain or actions leaves it
/// unsettled.
macro_rules! settled {
    ($c:expr, $demonstrated:expr) => {
        concat!(
            "ifnull((SELECT CASE st.result WHEN 'confirmed' THEN ",
            $demonstrated,
            " ELSE NOT EXISTS (SELECT 1 FROM (",
            bearing!("test", "st.candidate"),
            ") sb JOIN event se ON se.id=sb.event WHERE sb.event>st.event AND \
             se.kind='environment') END FROM test st WHERE st.id=",
            $crate::store::ledger::facts::settling_test!($c),
            "),0)"
        )
    };
}

/// Each selected group's upheld or conditional members, the highest rank they demonstrate,
/// and those still up for a test: a demonstration covers members of its rank or lower, even
/// conditional ones that a demonstration does not mark noted. Rank the unexhausted contenders
/// by severity, then age.
macro_rules! tested {
    ($roots:expr) => {
        concat!(
            "upheld AS MATERIALIZED (SELECT u.candidate,r.root,u.rank,u.state,u.demonstrated FROM (",
            $roots,
            ") r CROSS JOIN candidate_root cr ON cr.root=r.root CROSS JOIN candidate_state u ON \
             u.candidate=cr.candidate WHERE ",
            $crate::store::ledger::views::validated_or_conditional!("u"),
            "),demonstration(root,rank) AS MATERIALIZED (SELECT root,max(rank) FROM upheld WHERE \
             demonstrated GROUP BY root),unsettled AS MATERIALIZED (SELECT u.candidate,u.root,\
             u.rank FROM upheld u LEFT JOIN demonstration d ON d.root=u.root WHERE \
             (d.rank IS NULL OR d.rank<u.rank) AND ",
            owing!("test", "u.candidate"),
            "),contender AS MATERIALIZED (SELECT unsettled.*,row_number() OVER (PARTITION BY root \
             ORDER BY rank DESC,candidate) AS place FROM unsettled WHERE ",
            unexhausted!("test", "unsettled.candidate"),
            ")"
        )
    };
}
pub(super) use tested;

/// Row `$k` has a standing unproven verdict and starts within the scope.
macro_rules! unproven {
    ($k:literal) => {
        concat!(
            $k,
            ".state IN ('unproven','conditional') AND NOT ",
            $crate::store::work::scope::candidate_outside!(concat!($k, ".candidate"))
        )
    };
}
pub(in crate::store) use unproven;

/// An unproven `candidate_state` row `tu` leads the test of a premise blocking it: an undecided
/// code premise of its chain whose settle is exhausted, which no other unproven candidate resting
/// on it comes before it for, more severe, or as severe and older, with a test not exhausted.
/// What reading could not settle is tried by one test, and the rest wait for what it decides.
macro_rules! premise_leads {
    () => {
        concat!(
            "EXISTS (SELECT 1 FROM (",
            chain_premises!("tu.candidate"),
            ") cp JOIN premise_standing bq ON bq.node=cp.premise WHERE bq.status='undecided' AND ",
            owing!("settle", "bq.node"),
            " AND NOT ",
            unexhausted!("settle", "bq.node"),
            " AND NOT EXISTS (SELECT 1 FROM candidate_state bo WHERE bo.candidate IN (",
            $crate::store::ledger::facts::premise_candidates!("bq.node"),
            ") AND (bo.rank,-bo.candidate)>(tu.rank,-tu.candidate) AND ",
            unproven!("bo"),
            " AND ",
            unexhausted!("test", "bo.candidate"),
            "))"
        )
    };
}
pub(super) use premise_leads;

/// An unsettled validated or conditional candidate owes a test unless a contender of its group
/// precedes it. Keep exhausted candidates owed too: one can precede the first contender. Join
/// each member to its group's leader once, not every leader to each candidate in turn.
macro_rules! leads {
    ($c:expr) => {
        concat!(
            $c,
            " IN (SELECT lv.candidate FROM unsettled lv LEFT JOIN contender ll ON ll.root=lv.root \
             AND ll.place=1 WHERE ll.candidate IS NULL OR \
             (lv.rank,-lv.candidate)>=(ll.rank,-ll.candidate))"
        )
    };
}
pub(super) use leads;

/// Of the candidates kept by [`test_open`], those leading their group or, for an unproven
/// candidate, a blocking premise.
macro_rules! test_owed {
    ($c:expr) => {
        concat!(
            "(",
            leads!($c),
            " OR EXISTS (SELECT 1 FROM candidate_state tu WHERE tu.candidate=",
            $c,
            " AND tu.state='unproven' AND ",
            premise_leads!(),
            "))"
        )
    };
}
pub(super) use test_owed;

/// A test may be owed for any in-scope, reportable candidate with no test settling it.
/// [`test_owed`] decides which it goes to as the queue is read.
macro_rules! test_open {
    ($c:expr) => {
        concat!(
            "EXISTS (SELECT 1 FROM candidate_held tk WHERE tk.candidate=",
            $c,
            " AND ",
            $crate::store::ledger::views::scenarios!("tk.state"),
            " AND NOT ",
            $crate::store::work::scope::candidate_outside!("tk.candidate"),
            " AND NOT ",
            settled!("tk.candidate", "tk.demonstrated"),
            ")"
        )
    };
}

/// The sweep or probe of no path candidate `$c` performs is pending.
macro_rules! structure_settled {
    ($c:expr) => {
        concat!(
            "NOT EXISTS (SELECT 1 FROM candidate_action ra WHERE ra.candidate=",
            $c,
            " AND ",
            structure_pending!("ra.path"),
            ")"
        )
    };
}

/// Ready once the sweep or probe of no path it performs is pending, and no premise of its chain
/// is undecided while the user is asked it, unless they left it open, or a settling look at it
/// is pending. Bundled by root group: a candidate goes with every ready one sharing its root
/// flaw.
pub(super) const REVIEW: Sql = phase_sql!(
    "review",
    "candidate",
    review_owed!("n.id"),
    concat!(
        structure_settled!("n.id"),
        " AND NOT EXISTS (SELECT 1 FROM (",
        chain_premises!("n.id"),
        ") vp JOIN premise_standing vq ON vq.node=vp.premise WHERE vq.status='undecided' AND \
         ((vq.scope='deployment' AND NOT vq.left_open) OR ",
        pending!("settle", "vq.node"),
        "))"
    ),
    concat!(
        "SELECT value FROM json_each(?1) UNION SELECT candidate FROM candidate_flaw WHERE flaw IN \
         (SELECT value FROM json_each(?1)) UNION SELECT cf.candidate FROM flaw_premise fp JOIN \
         candidate_flaw cf ON cf.flaw=fp.flaw WHERE fp.premise IN (SELECT value FROM \
         json_each(?1)) UNION SELECT pa.candidate FROM ",
        action_premises!("pp.premise IN (SELECT value FROM json_each(?1))")
    ),
    "SELECT r.candidate FROM candidate_root h JOIN candidate_root r ON r.root=h.root WHERE \
     h.candidate=?1"
);

/// A settling look at a premise candidate `$c`'s chain rests on is pending.
macro_rules! settling {
    ($c:expr) => {
        concat!(
            "EXISTS (SELECT 1 FROM (",
            chain_premises!($c),
            ") tp WHERE ",
            pending!("settle", "tp.premise"),
            ")"
        )
    };
}
pub(super) use settling;

/// Ready once no settling look at a premise its chain rests on is pending.
pub(super) const TEST: Sql = phase_sql!(
    "test",
    "candidate",
    test_open!("n.id"),
    concat!("NOT ", settling!("n.id")),
    "NULL",
    "NULL"
);

/// For each of the candidates bound as `?1`: the demonstrated member of its root group that
/// notes it, the member its group's test goes to first while it contends for one ([`leads`]),
/// and the more severe candidate tested for one of its blocking premises with that premise
/// while no test of its own settles it ([`premise_leads`]).
const BEHIND: &str = concat!(
    relations!("test", "SELECT value FROM json_each(?1)"),
    // Read each shared premise once, then join back to the displayed candidates.
    ",premise_tests AS MATERIALIZED (SELECT bq.node,bo.candidate,bo.rank FROM premise_standing \
     bq JOIN candidate_state bo ON bo.candidate IN (",
    crate::store::ledger::facts::premise_candidates!("bq.node"),
    ") WHERE bq.node IN (",
    chain_premises!(in "SELECT value FROM json_each(?1)"),
    ") AND bq.status='undecided' AND ",
    owing!("settle", "bq.node"),
    " AND NOT ",
    unexhausted!("settle", "bq.node"),
    " AND ",
    unproven!("bo"),
    " AND ",
    unexhausted!("test", "bo.candidate"),
    // Keep the lead and premise together. When the same lead covers several premises,
    // preserve the ascending id order of chain_premises' UNION.
    "),waiting AS (SELECT bc.candidate,p.candidate AS lead,p.node,row_number() OVER \
     (PARTITION BY bc.candidate ORDER BY p.rank DESC,p.candidate,p.node) AS place FROM \
     premise_tests p CROSS JOIN candidate_result bc ON bc.candidate IN (",
    crate::store::ledger::facts::premise_candidates!("p.node"),
    ") JOIN severity_kind bk ON bk.name=bc.severity WHERE bc.candidate IN (SELECT value FROM \
     json_each(?1)) AND NOT ",
    settled!(
        "bc.candidate",
        "(SELECT sk.demonstrated FROM candidate_held sk WHERE sk.candidate=st.candidate)"
    ),
    " AND p.candidate!=bc.candidate AND (p.rank,-p.candidate)>(bk.rank,-bc.candidate)) ",
    "SELECT j.value,(SELECT d.candidate FROM upheld r JOIN upheld d ON d.root=r.root \
     WHERE r.candidate=j.value AND r.state='noted' AND d.demonstrated AND d.rank>=r.rank \
     ORDER BY d.rank DESC,d.candidate LIMIT 1),(SELECT ll.candidate FROM contender \
     lv JOIN contender ll ON ll.root=lv.root AND ll.place=1 WHERE lv.candidate=j.value AND \
     lv.place>1),w.lead,w.node FROM json_each(?1) j LEFT JOIN waiting w ON w.candidate=j.value \
     AND w.place=1"
);

/// Which other candidate each of `candidates` waits behind, and why; none for the rest.
pub(in crate::store) fn behind(db: &Db, candidates: &[NodeId]) -> Result<Vec<(NodeId, Behind)>> {
    let found = rows(db, BEHIND, params![json_list(candidates)?], |row| {
        let lead = |index| -> Result<Option<CandidateId>> {
            Ok(row.get::<Option<i64>>(index)?.map(CandidateId))
        };
        let behind = match (lead(1)?, lead(2)?, lead(3)?) {
            (Some(lead), _, _) => Some(Behind::Noted { lead }),
            (None, Some(lead), _) => Some(Behind::Test { lead }),
            (None, None, Some(lead)) => Some(Behind::PremiseTest {
                lead,
                premise: PremiseId(row.get(4)?),
            }),
            (None, None, None) => None,
        };
        Ok((NodeId(row.get(0)?), behind))
    })?;
    Ok(found
        .into_iter()
        .filter_map(|(node, behind)| behind.map(|behind| (node, behind)))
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
    /// that path accesses, or a premise linked to its flaw or decided owes it, as does an access
    /// of a state its flaw leaves wrong or its path reads where the flaw sits, but not another
    /// access on its path or of a state it shares. Only the candidate's own edit owes its
    /// assessment; the rest owe its verdict alone. It
    /// waits on a pending settling look at its chain's premises, released once that look is
    /// exhausted, and on an undecided deployment premise, which the user is asked.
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
        let untouched = state(&store, &actor, NewState::Instance);
        let read = access(scenario.path, untouched, Access::Read, at.clone());
        store.relink(&actor, &[read], &[]).unwrap();
        assert!(
            !owed(),
            "its path's access of a state its flaw does not touch"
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
            (owed(), status(&store, id)),
            (true, Status::Shortlisted),
            "an access of a state its flaw leaves wrong owes its verdict alone"
        );
        verdict(&store, id, Verdict::Validated);
        let sits = state(&store, &actor, NewState::Instance);
        let read = access(scenario.path, sits, Access::Read, location("lib.c", 7));
        store.relink(&actor, &[read], &[]).unwrap();
        assert!(owed(), "its path's read where its flaw sits");
        verdict(&store, id, Verdict::Validated);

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
    /// validated scenarios, and is reported. The user's later answer sends it back to review:
    /// failing, it leaves the report, and validated it owes a test of its own.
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
            [Status::Shortlisted, Status::Validated]
        );
        assert_eq!(
            queued(&store, Phase::Review),
            [severe, conditional].map(NodeId::from)
        );
        answer(PremiseStatus::Holds, "deployed after all");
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
