//! The run as the Research tab sees it.
use std::collections::BTreeMap;
use std::fmt::Display;

use skyhook_base::enums::NamedEnum;

use skyhook_display::product::page::{
    Block, Cell, Disclosed, Fact, FactValue, Meter, Moment, Page, Panel, PanelRow, Stage,
    StageState, Tone,
};

use crate::store::{FlawStatus, Phase, RunState, Status, Store};

mod sections;
use sections::sections;

/// When this process opened the session; a reopen starts it again. The page carries it as
/// a moment, whose host shows how long ago it was as its own clock moves.
#[derive(Clone, Copy)]
pub(crate) struct Opened(Moment);

impl Opened {
    pub(crate) fn now() -> Self {
        Self(Moment(chrono::Utc::now().timestamp_millis()))
    }
}

pub(crate) const VIEWS: &[&str] = &["Research"];

impl RunState {
    /// The Research tab: the run, when it was opened, where its plan stands, where each phase
    /// stands and counts that use the width, then the record sections with what `disclosed`
    /// shows. A previous page may supply sections only at the same research and task watermark.
    pub(crate) fn page(
        &self,
        store: &Store,
        disclosed: &Disclosed,
        opened: Opened,
        previous: Option<(&Disclosed, &Page)>,
    ) -> Result<Page, crate::store::Error> {
        let facts = &self.facts;
        let summary = &facts.summary;
        let coverage = &self.coverage;
        let header = vec![
            fact("Run", facts.run.id.to_string()),
            fact("Shortlist", facts.run.options.threshold.to_string()),
            fact("Workers", facts.run.options.workers.to_string()),
            Fact {
                label: "Opened".to_owned(),
                value: FactValue::Since(opened.0),
            },
        ];
        let phase = |phase: Phase| {
            let done = self.done(phase);
            let running = summary.running(phase);
            let total = done + running + summary.owed(phase) + summary.exhausted(phase);
            stage(&words(phase), done, total, running)
        };
        let pipeline = vec![
            phase(Phase::Inventory),
            // Its total also holds the paths waiting for something a sweep can examine.
            stage(
                "sweep",
                coverage.swept,
                coverage.paths,
                summary.running(Phase::Sweep),
            ),
            phase(Phase::Check),
            phase(Phase::Settle),
            phase(Phase::Chain),
            phase(Phase::Review),
            phase(Phase::Test),
            phase(Phase::Report),
        ];
        let mut blocks = vec![
            Block::Facts(header),
            Block::Pipeline(pipeline),
            Block::Panels(vec![
                self.plan_panel(),
                self.coverage_panel(),
                self.results_panel(),
            ]),
        ];
        blocks.extend(sections(store, self, disclosed, previous)?);
        Ok(Page { blocks })
    }

    /// The subjects `phase` worked that owe it nothing now.
    fn done(&self, phase: Phase) -> u64 {
        self.done.get(&phase).copied().unwrap_or_default()
    }

    fn coverage_panel(&self) -> Panel {
        let coverage = &self.coverage;
        let mut rows = Vec::new();
        rows.extend(progress(
            "Components in scope",
            coverage.components,
            coverage.components - coverage.unreached,
            ["reached", "mapped only"],
        ));
        rows.extend(progress(
            "Paths in scope",
            coverage.paths,
            coverage.swept,
            ["swept", "unswept"],
        ));
        rows.push(item(
            "waiting on interfaces",
            self.facts.summary.waiting,
            Tone::Warning,
        ));
        rows.push(row(
            "Paths outside scope",
            0,
            count(coverage.outside.paths, Tone::Normal),
        ));
        rows.extend(progress(
            "States",
            coverage.checked + coverage.unchecked,
            coverage.checked,
            ["checked", "unchecked"],
        ));
        rows.extend(progress(
            "Premises",
            coverage.premises,
            coverage.premises - coverage.undecided,
            ["decided", "undecided"],
        ));
        rows.push(item("disputed", coverage.disputed, Tone::Warning));
        panel("Coverage", rows)
    }

    fn results_panel(&self) -> Panel {
        let coverage = &self.coverage;
        let mut rows = Vec::new();
        distribution(&mut rows, "Flaws", &coverage.flaws, FlawStatus::ALL);
        distribution(
            &mut rows,
            "Candidates",
            &coverage.candidates,
            Status::ALL
                .into_iter()
                .filter(|status| *status != Status::Merged),
        );
        // Open tests and scope cut across statuses, so they don't add to the total.
        let abandoned = self.open_tests.iter().filter(|open| !open.live).count() as u64;
        let proving = self.open_tests.len() as u64 - abandoned;
        rows.push(item("under test", proving, Tone::Normal));
        if abandoned > 0 {
            rows.push(item("unfinished tests", abandoned, Tone::Warning));
        }
        let outside = coverage.outside.candidates;
        if outside > 0 {
            rows.push(item("outside scope", outside, Tone::Normal));
        }
        rows.push(group("Findings", coverage.current_findings(), Tone::Normal));
        rows.push(item("unproven", coverage.unproven, Tone::Normal));
        panel("Results", rows)
    }
}

fn words(value: impl Display) -> String {
    value.to_string().replace('_', " ")
}

fn fact(label: &str, value: String) -> Fact {
    Fact {
        label: label.to_owned(),
        value: Cell::from(value).into(),
    }
}

fn count(value: u64, tone: Tone) -> Cell {
    Cell::new(
        value.to_string(),
        if value == 0 { Tone::Normal } else { tone },
    )
}

fn panel(title: &str, rows: Vec<PanelRow>) -> Panel {
    Panel {
        title: title.to_owned(),
        total: None,
        columns: Vec::new(),
        rows,
    }
}

fn row(label: impl Into<String>, depth: u8, value: Cell) -> PanelRow {
    PanelRow {
        label: label.into(),
        depth,
        values: vec![value],
        meter: None,
    }
}

fn group(label: &str, total: u64, tone: Tone) -> PanelRow {
    row(label, 0, count(total, tone).strong())
}

fn item(label: impl Into<String>, value: u64, tone: Tone) -> PanelRow {
    row(label, 1, count(value, tone))
}

fn share(label: impl Into<String>, value: u64, total: u64) -> PanelRow {
    PanelRow {
        meter: Some(Meter { value, total }),
        ..item(label, value, Tone::Normal)
    }
}

fn progress(label: &str, total: u64, value: u64, [done, remaining]: [&str; 2]) -> [PanelRow; 3] {
    [
        group(label, total, Tone::Normal),
        share(done, value, total),
        share(remaining, total - value, total),
    ]
}

fn distribution<S: NamedEnum + Ord>(
    rows: &mut Vec<PanelRow>,
    label: &str,
    counts: &BTreeMap<S, u64>,
    statuses: impl IntoIterator<Item = S>,
) {
    let total = counts.values().sum();
    rows.push(group(label, total, Tone::Normal));
    rows.extend(statuses.into_iter().map(|status| {
        let value = counts.get(&status).copied().unwrap_or_default();
        share(words(status.as_str()), value, total)
    }));
}

impl RunState {
    fn plan_panel(&self) -> Panel {
        let summary = &self.facts.summary;
        let subjects = |label, tone, count: &dyn Fn(Phase) -> u64| {
            let phases = Phase::ALL.map(|phase| (phase, count(phase)));
            let total = phases.iter().map(|(_, value)| value).sum();
            let mut rows = vec![group(label, total, tone)];
            let held = phases.into_iter().filter(|(_, value)| *value > 0);
            rows.extend(held.map(|(phase, value)| item(words(phase), value, tone)));
            rows
        };
        let asked = count(summary.asked.len() as u64, Tone::Warning);
        let rows = [
            subjects("Pending", Tone::Normal, &|phase| summary.owed(phase)),
            subjects("Running", Tone::Accent, &|phase| summary.running(phase)),
            subjects("Out of retries", Tone::Warning, &|phase| {
                summary.exhausted(phase)
            }),
            vec![row("Needs input", 0, asked)],
            subjects("Done", Tone::Success, &|phase| self.done(phase)),
        ];
        panel("Plan", rows.concat())
    }
}

fn stage(label: &str, done: u64, total: u64, running: u64) -> Stage {
    let state = match (running, total) {
        (1.., _) => StageState::Active,
        (0, 0) => StageState::Pending,
        _ if done < total => StageState::Waiting,
        _ => StageState::Done,
    };
    Stage {
        label: label.to_owned(),
        value: format!("{done}/{total}"),
        state,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{
        Begin, Edge, Listed, PremiseScope, PremiseStatus, Verdict,
        tests::{
            HIGH, begun, component, decide, edit, end_job, fixture, operation, path, path_from,
            premise, review_at, scenario, sweep, unlooked, validated, write_up,
        },
    };

    fn entry<'a>(panel: &'a Panel, label: &str) -> &'a PanelRow {
        panel.rows.iter().find(|row| row.label == label).unwrap()
    }

    /// Two paths wait on one interface. Only the parts of a group have bars; overlapping counts
    /// like waiting and proving don't add to their totals.
    #[test]
    fn meters_are_shares_of_their_group() {
        let (_session, store, actor) = fixture();
        let first = scenario(&store, &actor, "decoder");
        sweep(&store, first.path);
        for name in ["upload", "download"] {
            path_from(
                &store,
                &actor,
                name,
                &[first.component],
                operation("decoder-api"),
            );
        }
        let code = premise(&store, &actor, PremiseScope::Code);
        decide(&store, code, PremiseStatus::Holds);
        let rests = Edge::FlawPremise {
            flaw: first.flaw,
            premise: premise(&store, &actor, PremiseScope::Deployment),
        };
        store.relink(&actor, &[rests], &[]).unwrap();
        review_at(&store, first.candidate, HIGH, Verdict::Unproven);
        let second = validated(&store, &actor, "parser");
        for root in [first.flaw, second.flaw] {
            write_up(&store, &actor, root, "overflow");
        }
        let outside = scenario(&store, &actor, "harness");
        sweep(&store, outside.path);
        edit(
            &store,
            &actor,
            outside.component,
            serde_json::json!({"in_scope": false}),
        )
        .unwrap();
        begun(&store, &Begin::Test(Listed::of([second.candidate])));
        unlooked(&store, &actor, "renderer");
        let page = (store.run_state().unwrap())
            .page(&store, &Disclosed::default(), Opened::now(), None)
            .unwrap();
        let [
            Block::Facts(_),
            Block::Pipeline(stages),
            Block::Panels(panels),
            ..,
        ] = page.blocks.as_slice()
        else {
            panic!("run header, pipeline and dashboard");
        };
        let [plan, coverage, results] = panels.as_slice() else {
            panic!("three panels")
        };
        assert_eq!(
            [plan, coverage, results].map(|p| p.title.as_str()),
            ["Plan", "Coverage", "Results"]
        );
        let stage = |label: &str| stages.iter().find(|stage| stage.label == label).unwrap();
        assert_eq!(
            stage("inventory").value,
            "3/4",
            "work done stays counted once its component is out of scope"
        );
        assert_eq!(stage("sweep").value, "1/4");
        assert_eq!(stage("test").value, "0/1", "a running test is in the total");

        let raw = |panel: &Panel, label: &str, cell: Cell| {
            let row = entry(panel, label);
            assert_eq!(row.values, [cell], "{label}");
            assert_eq!(row.meter, None, "{label}");
        };
        let metered = |panel: &Panel, label: &str, value: u64, total| {
            let row = entry(panel, label);
            assert_eq!(row.values, [Cell::from(value.to_string())], "{label}");
            assert_eq!(row.meter, Some(Meter { value, total }), "{label}");
            assert_eq!(row.depth, 1, "{label}");
        };
        raw(plan, "Running", Cell::new("1", Tone::Accent).strong());
        raw(plan, "test", Cell::new("1", Tone::Accent));
        raw(plan, "Needs input", Cell::new("1", Tone::Warning));
        raw(plan, "Done", Cell::new("6", Tone::Success).strong());

        metered(coverage, "reached", 2, 3);
        raw(coverage, "Paths in scope", Cell::from("4").strong());
        metered(coverage, "swept", 1, 4);
        metered(coverage, "unswept", 3, 4);
        raw(
            coverage,
            "waiting on interfaces",
            Cell::new("2", Tone::Warning),
        );
        raw(coverage, "Paths outside scope", Cell::from("1"));
        metered(coverage, "checked", 0, 0);
        metered(coverage, "decided", 1, 2);
        metered(coverage, "undecided", 1, 2);

        metered(results, "suspected", 3, 3);
        raw(results, "Candidates", Cell::from("3").strong());
        metered(results, "validated", 1, 3);
        metered(results, "unproven", 1, 3);
        raw(results, "under test", Cell::from("1"));
        raw(results, "outside scope", Cell::from("1"));
        raw(results, "Findings", Cell::from("2").strong());
        let subset = results.rows.last().unwrap();
        assert_eq!(subset.label, "unproven");
        assert_eq!(subset.values, [Cell::from("1")]);
        assert_eq!(subset.meter, None);
    }

    /// A finished path doesn't make the whole stage complete if another path is exhausted
    /// or waiting on an uncovered interface.
    #[test]
    fn a_stage_is_not_done_when_its_last_subject_is_exhausted() {
        let (_session, store, actor) = fixture();
        let decoder = component(&store, &actor, "decoder");
        let status = || {
            let run = store.run_state().unwrap();
            let page = run
                .page(&store, &Disclosed::default(), Opened::now(), None)
                .unwrap();
            let [_, Block::Pipeline(stages), Block::Panels(panels), ..] = page.blocks.as_slice()
            else {
                panic!("pipeline and dashboard");
            };
            let stage = stages.iter().find(|stage| stage.label == "sweep").unwrap();
            (stage.state, panels[0].clone(), run.facts.summary.parts())
        };
        assert_eq!(status().0, StageState::Pending);
        let [first, second] = ["stream", "file"].map(|name| path(&store, &actor, name, &[decoder]));
        let (_, plan, _) = status();
        assert_eq!(entry(&plan, "Pending").values, [Cell::from("2").strong()]);
        assert_eq!(entry(&plan, "sweep").values, [Cell::from("2")]);
        sweep(&store, first);
        let work = Begin::Sweep(Listed::of([second]));
        for _ in 0..2 {
            assert_eq!(status().0, StageState::Waiting);
            let (_, job, _) = begun(&store, &work);
            assert_eq!(status().0, StageState::Active);
            end_job(&store, job);
        }
        let (stage, plan, parts) = status();
        assert_eq!(stage, StageState::Waiting);
        assert_eq!(
            entry(&plan, "Out of retries").values,
            [Cell::new("1", Tone::Warning).strong()]
        );
        assert_eq!(
            entry(&plan, "sweep").values,
            [Cell::new("1", Tone::Warning)]
        );
        assert_eq!(parts, [("exhausted", "1 sweep".to_owned())]);
        sweep(&store, second);
        let (stage, plan, parts) = status();
        assert_eq!(stage, StageState::Done);
        for label in ["Pending", "Running", "Out of retries"] {
            assert_eq!(entry(&plan, label).values, [Cell::from("0").strong()]);
        }
        assert_eq!(entry(&plan, "Needs input").values, [Cell::from("0")]);
        let done = (plan.rows.iter())
            .skip_while(|row| row.label != "Done")
            .map(|row| (row.label.as_str(), row.values[0].text.as_str()));
        assert_eq!(
            Vec::from_iter(done),
            [("Done", "2"), ("inventory", "1"), ("sweep", "1")],
            "a path two tasks worked counts once"
        );
        assert!(parts.is_empty());

        path_from(&store, &actor, "api", &[decoder], operation("decoder-api"));
        let (stage, _, parts) = status();
        assert_eq!(stage, StageState::Waiting);
        assert_eq!(parts, [("uncovered", "1".to_owned())]);
    }
}
