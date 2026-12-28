//! Report work: root flaws owing a report.

use super::*;

/// Root `f`'s finding reports its scenarios as they stand: its last write covered the
/// scenarios its group reports now, and none changed after what that write stands on, its task's
/// basis or, written outside one, its own event, but for tasks offered other scenarios. Only a
/// report write publishes it; evidence on the finding leaves its prose as old.
fn reported(f: &str) -> String {
    format!(
        "ifnull((SELECT coalesce({},fd.reported)>={} AND {} FROM finding fd WHERE \
         fd.root={f}),0)",
        standing::stamp(Phase::Report, "fd.reported", f),
        bearing::rested(Phase::Report, f),
        bearing::reported_as("fd.reported", "fd.root")
    )
}

/// Finding `f` is current, and published: unmerged, reporting its root's scenarios as they
/// stand, and with some to report.
pub(in crate::store) fn current_finding(f: &str) -> String {
    format!(
        "EXISTS (SELECT 1 FROM finding cu JOIN node cun ON cun.id=cu.node WHERE cu.node={f} AND \
         cun.merged_into IS NULL AND {} AND EXISTS (SELECT 1 FROM finding_scenario cus WHERE \
         cus.root=cu.root))",
        reported("cu.root")
    )
}

/// Root `f` owes a report: some scenario of its group starting within the scope is reportable
/// and its finding does not report them as they stand.
pub(super) fn owed(f: &str) -> String {
    format!(
        "(EXISTS (SELECT 1 FROM finding_scenario fx WHERE fx.root={f} AND NOT {}) AND NOT {})",
        scope::candidate_outside("fx.candidate"),
        reported(f)
    )
}

/// The candidates a live test task has recorded no test of since it began. Materialized, the
/// live tasks are read from the journal's live jobs.
pub(super) static UNRECORDED: LazyLock<String> = LazyLock::new(|| {
    format!(
        "WITH lt AS MATERIALIZED ({}) SELECT lt.node FROM lt WHERE lt.phase='test' AND {}",
        tasks::LIVE,
        facts::untested_since("lt.node", "lt.began")
    )
});

impl Queues<'_> {
    /// The candidates a live test task has recorded no test of since it began.
    fn testing(&mut self) -> Result<&HashSet<CandidateId>> {
        if self.testing.is_none() {
            let mut testing = HashSet::new();
            if self.live().iter().any(|live| live.phase == Phase::Test) {
                let found = self.graph.db.select(UNRECORDED.as_str(), Vec::new())?;
                testing.extend::<Vec<CandidateId>>(found);
            }
            self.testing = Some(testing);
        }
        Ok(self.testing.as_ref().expect("just read"))
    }

    /// Those of `roots` whose report waits: a live member of one's group owes a pending review
    /// or test, or a live test task has recorded no test of it since it began, or it stands
    /// unproven within the scope while a settling look at a premise of its chain is pending,
    /// whose decision sends it back to review.
    pub(super) fn waiting_reports(&mut self, roots: &[NodeId]) -> Result<HashSet<NodeId>> {
        self.testing()?;
        let graph = &mut self.graph;
        graph.rooted.load(typed(roots))?;
        let members = typed(roots).flat_map(|root| graph.rooted.of(root));
        let mut members = each(members.copied());
        graph.candidate.load(members.iter().copied())?;
        let standing = |graph: &Graph, id: CandidateId| graph.candidate.one(id).copied();
        members.retain(|&id| standing(graph, id).is_some_and(|of| of.state != Status::Merged));
        self.ask(Phase::Review, members.iter().copied())?;
        self.ask(Phase::Test, members.iter().copied())?;
        let mut unproven = members.clone();
        unproven.retain(|&id| standing(&self.graph, id).is_some_and(|of| of.unproven));
        let mut returning = self.settling(unproven)?;
        self.graph.outside.load(returning.iter().copied())?;
        returning.retain(|&id| !self.graph.outside.holds(id));
        let testing = self.testing.as_ref().expect("just read");
        members.retain(|&id| {
            self.pending(Phase::Review, id)
                || self.pending(Phase::Test, id)
                || testing.contains(&id)
                || returning.binary_search(&id).is_ok()
        });
        let waits = |root: &&NodeId| {
            let mut group = self.graph.rooted.of(FlawId::of(**root)).iter();
            group.any(|member| members.binary_search(member).is_ok())
        };
        Ok(roots.iter().filter(waits).copied().collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::tests::{
        HIGH, begun, candidate, end_job, fixture, flaw, premise, revalidate, review_at, reword,
        scenario, sweep, test, text, validated, verdict, write_up,
    };
    use crate::store::work::queues::tests::{exhaust, queued};

    fn current(store: &Store, finding: FindingId) -> bool {
        let NodeView::Finding(view) = store.node(finding.into()).unwrap() else {
            panic!("a finding")
        };
        view.current
    }

    /// A root's report waits while a scenario of its group owes a test, and is owed again once
    /// what it reports changes: a new verdict, or a member joining the group. Only a report
    /// write makes it current again. Beginning work on
    /// a member changes nothing, so an exhausted report stays exhausted.
    #[test]
    fn a_report_follows_its_groups_scenarios() {
        let (_session, store, actor) = fixture();
        let scenario = validated(&store, &actor, "decoder");
        let (id, root) = (scenario.candidate, scenario.flaw);
        let owed = || queued(&store, Phase::Report) == [NodeId::from(root)];
        assert!(!owed(), "the test comes first");
        assert_eq!(store.run_facts().unwrap().summary.owed(Phase::Report), 1);
        test(&store, &actor, id, TestResult::Confirmed);
        assert!(owed());
        let restated = StatusChange::Flaw {
            id: root,
            status: FlawStatus::Suspected,
        };
        let marked = store.set_status(&actor, restated, &text("as it was"));
        let owes = marked.unwrap().owed;
        assert_eq!(owes, [], "a report decides no status of the flaw");
        let finding = write_up(&store, &actor, root, "overflow");
        let findings = || store.coverage().unwrap().findings;
        assert!(!owed() && current(&store, finding) && findings() == 1);
        revalidate(&store, id);
        assert!(
            !owed() && !current(&store, finding) && findings() == 0,
            "a new verdict makes it stale and waits on a test of its own"
        );
        let lone = flaw(&store, &actor, scenario.component);
        let unreported = write_up(&store, &actor, lone, "nothing");
        assert!(
            !current(&store, unreported),
            "a finding with no scenario is not current"
        );
        test(&store, &actor, id, TestResult::Confirmed);
        let disputed = NewEvidence {
            location: None,
            environment: None,
            stance: Stance::Contradicts,
            note: text("the report misreads the bound"),
        };
        store.evidence(&actor, finding.into(), &[disputed]).unwrap();
        assert!(
            owed() && !current(&store, finding),
            "evidence on the finding publishes nothing"
        );
        write_up(&store, &actor, root, "overflow");

        let joined = candidate(&store, &actor, scenario.path, &[root]);
        for member in [id, joined] {
            review_at(&store, member, HIGH, Verdict::Validated);
        }
        test(&store, &actor, joined, TestResult::Confirmed);
        assert!(owed(), "a member joined");
        exhaust(&store, &Begin::Report(Listed::of([root])));
        begun(&store, &Begin::Review(Listed::of([id])));
        assert!(!owed(), "a begin on a member changes nothing");

        let (reporter, _, _) = begun(&store, &Begin::Report(Listed::of([root])));
        revalidate(&store, id);
        let finding = write_up(&store, &reporter, root, "overflow");
        assert!(
            !current(&store, finding),
            "a report stands on the basis its task began at"
        );
    }

    /// A report covers the scenarios its group reported as it was written: a member whose
    /// review restates its verdict, reportable again, owes the report a rewrite, with fresh
    /// tries though nothing its report rests on moved.
    #[test]
    fn a_report_is_owed_when_its_reportable_members_change() {
        let (_session, store, actor) = fixture();
        let reported = validated(&store, &actor, "decoder");
        let root = reported.flaw;
        test(&store, &actor, reported.candidate, TestResult::Confirmed);
        let member = candidate(&store, &actor, reported.path, &[root]);
        review_at(&store, member, HIGH, Verdict::Validated);
        reword(&store, &actor, member, "narrower than stated");
        for _ in 0..2 {
            let (_, job, _) = begun(&store, &Begin::Review(Listed::of([member])));
            end_job(&store, job);
        }
        let offered = || queued(&store, Phase::Report) == [NodeId::from(root)];
        assert!(offered(), "the report waits on no exhausted review");
        let (_, job, _) = begun(&store, &Begin::Report(Listed::of([root])));
        end_job(&store, job);
        let (reporter, job, _) = begun(&store, &Begin::Report(Listed::of([root])));
        let finding = write_up(&store, &reporter, root, "overflow");
        end_job(&store, job);
        assert!(current(&store, finding), "it covers the one reportable");
        let proposed = text("proposed");
        (store.verdict(&actor, member, Verdict::Disproved, &proposed)).unwrap();
        verdict(&store, member, Verdict::Validated);
        assert!(!current(&store, finding));
        assert!(offered(), "a member reportable again gives it fresh tries");
    }

    /// A root whose one scenario stands unproven is reported once no settle of a premise it
    /// waits on is pending, and its report is no finding.
    #[test]
    fn an_unproven_scenario_is_reported_once_no_settle_it_waits_on_is_pending() {
        let (_session, store, actor) = fixture();
        let scenario = scenario(&store, &actor, "decoder");
        let (id, root) = (scenario.candidate, scenario.flaw);
        sweep(&store, scenario.path);
        let code = premise(&store, &actor, PremiseScope::Code);
        let rests = Edge::FlawPremise {
            flaw: root,
            premise: code,
        };
        store.relink(&actor, &[rests], &[]).unwrap();
        review_at(&store, id, HIGH, Verdict::Unproven);
        let owed = || queued(&store, Phase::Report) == [NodeId::from(root)];
        assert!(!owed(), "its premise's settle comes first");
        exhaust(&store, &Begin::Settle(Listed::of([code])));
        test(&store, &actor, id, TestResult::Unavailable);
        assert!(owed());
        write_up(&store, &actor, root, "overflow");
        let coverage = store.coverage().unwrap();
        assert_eq!((coverage.findings, coverage.unproven), (0, 1));
    }

    /// A root's report goes stale when a chain takes the root role from it, by a flaw put
    /// ahead of it, a reorder of the same flaws or a merge into another group, and stays
    /// current when its flaw joins another group at a later place.
    #[test]
    fn a_report_goes_stale_when_its_root_loses_the_role() {
        let (_session, store, actor) = fixture();
        let scenario = validated(&store, &actor, "decoder");
        let (first, second) = (scenario.flaw, flaw(&store, &actor, scenario.component));
        let report = |root| write_up(&store, &actor, root, "overflow");
        let chain = |flaws: Vec<FlawId>| {
            let edit = CandidateEdit {
                id: scenario.candidate,
                title: None,
                body: None,
                actions: None,
                chain: Some(flaws.try_into().unwrap()),
            };
            let change = Upsert::Edit(NodeEdit::Candidate(edit));
            store.upsert(&actor, &change).unwrap();
        };
        let finding = report(first);
        candidate(&store, &actor, scenario.path, &[second, first]);
        assert!(
            current(&store, finding),
            "its flaw joining another group behind its root"
        );
        chain(vec![second, first]);
        assert!(!current(&store, finding), "a flaw put ahead takes the role");

        let finding = report(second);
        chain(vec![first, second]);
        assert!(!current(&store, finding), "a reorder moves the role");

        let (here, there) = (
            validated(&store, &actor, "lexer"),
            validated(&store, &actor, "parser"),
        );
        let sibling = candidate(&store, &actor, here.path, &[here.flaw]);
        review_at(&store, sibling, HIGH, Verdict::Validated);
        let finding = report(here.flaw);
        assert!(current(&store, finding));
        let merge = Merge {
            node: here.candidate.into(),
            into: there.candidate.into(),
            note: text("same"),
        };
        store.merge(&actor, &merge).unwrap();
        assert!(
            !current(&store, finding),
            "a member merged into another group leaves it"
        );
    }
}
