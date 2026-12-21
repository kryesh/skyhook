//! The run as the Research tab sees it.
use std::fmt::Display;

use skyhook_display::product::page::{
    Block, Cell, Disclosed, Fact, FactValue, Meter, Moment, Page, Panel, PanelRow, Stage,
    StageState, Tone,
};

use crate::store::{FlawStatus, Phase, PremiseStatus, RunState, Status, Store, Summary};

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
    /// The Research tab: the run, when it was opened while it is open, where its plan
    /// stands, where each phase stands and counts that use the width, then the record
    /// sections with what `disclosed` shows.
    pub(crate) fn page(
        &self,
        store: &Store,
        disclosed: &Disclosed,
        opened: Option<Opened>,
    ) -> Result<Page, crate::store::Error> {
        self.page_from(store, disclosed, opened, None)
    }

    /// A previous page may supply sections only at the same research and task watermark.
    pub(crate) fn page_from(
        &self,
        store: &Store,
        disclosed: &Disclosed,
        opened: Option<Opened>,
        previous: Option<(&Disclosed, &Page)>,
    ) -> Result<Page, crate::store::Error> {
        let facts = &self.facts;
        let summary = &facts.summary;
        let coverage = &self.coverage;
        let mut header = vec![
            fact("run", facts.run.id.to_string()),
            fact("threshold", facts.run.options.threshold.to_string()),
            fact("workers", facts.run.options.workers.to_string()),
        ];
        header.extend(opened.map(|Opened(at)| Fact {
            label: "opened".to_owned(),
            value: FactValue::Since(at),
        }));
        let plan = Fact {
            label: "plan".to_owned(),
            value: summary.plan().into(),
        };
        let began = |phase| coverage.tasks.get(&phase).is_some_and(|count| *count > 0);
        let structure = [Phase::Sweep, Phase::Probe, Phase::Check];
        let owing = |phase: Phase| {
            stage(
                &words(phase),
                summary.owed(phase),
                summary.stage_state(&[phase], began(phase)),
            )
        };
        let pipeline = vec![
            stage(
                "target",
                coverage.components,
                summary.stage_state(&[], coverage.components > 0),
            ),
            stage(
                "inventory",
                coverage.paths,
                summary.stage_state(&[Phase::Inventory], began(Phase::Inventory)),
            ),
            // A probe sweeps a path that has no code to read, so both stand under the paths' stage.
            stage(
                "sweep",
                format!("{}/{}", coverage.swept, coverage.paths),
                summary.stage_state(&[Phase::Sweep, Phase::Probe], coverage.swept > 0),
            ),
            owing(Phase::Check),
            owing(Phase::Settle),
            owing(Phase::Chain),
            owing(Phase::Review),
            owing(Phase::Test),
            stage(
                "report",
                match coverage.unproven {
                    0 => coverage.findings.to_string(),
                    unproven => format!("{} + {unproven} unproven", coverage.findings),
                },
                summary.stage_state(&[Phase::Report], coverage.findings + coverage.unproven > 0),
            ),
        ];
        let count = |value: u64| Cell::from(value.to_string());
        let flagged = |value: u64| {
            Cell::new(
                value.to_string(),
                if value > 0 {
                    Tone::Warning
                } else {
                    Tone::Muted
                },
            )
        };
        let premises =
            |status: PremiseStatus| coverage.premises.get(&status).copied().unwrap_or_default();
        let flaws = |status: FlawStatus| coverage.flaws.get(&status).copied().unwrap_or_default();
        // A row under another is metered only where it counts a part of what that row
        // counts: exhausted work and uncovered interfaces are not paths, and the premises
        // asked or disputed and the flaws of another status are not of the status above.
        let (paths, components) = (coverage.paths, coverage.components);
        let part = |value: u64, of: u64| Some(Meter { value, total: of });
        let unswept = paths - coverage.swept;
        let coverage_panel = Panel {
            title: "Coverage".to_owned(),
            total: None,
            columns: Vec::new(),
            rows: vec![
                row(0, "states", count(coverage.states), None),
                row(0, "paths", count(paths), None),
                row(
                    1,
                    "swept",
                    count(coverage.swept),
                    part(coverage.swept, paths),
                ),
                row(1, "unswept", flagged(unswept), part(unswept, paths)),
                row(
                    1,
                    "exhausted",
                    flagged(
                        structure
                            .iter()
                            .map(|phase| summary.exhausted(*phase))
                            .sum(),
                    ),
                    None,
                ),
                row(1, "uncovered interfaces", flagged(summary.uncovered), None),
                row(
                    1,
                    "outside scope",
                    count(coverage.outside.paths),
                    part(coverage.outside.paths, paths),
                ),
                row(0, "components in scope", count(components), None),
                row(
                    1,
                    "reached",
                    count(components - coverage.unreached),
                    part(components - coverage.unreached, components),
                ),
                row(
                    1,
                    "mapped only",
                    flagged(coverage.unreached),
                    part(coverage.unreached, components),
                ),
                row(
                    0,
                    "premises undecided",
                    count(premises(PremiseStatus::Undecided)),
                    None,
                ),
                row(1, "asked", flagged(summary.asked.len() as u64), None),
                row(1, "disputed", flagged(coverage.disputed), None),
                row(
                    0,
                    "flaws suspected",
                    count(flaws(FlawStatus::Suspected)),
                    None,
                ),
                row(1, "confirmed", count(flaws(FlawStatus::Confirmed)), None),
                row(1, "refuted", count(flaws(FlawStatus::Refuted)), None),
            ],
        };
        let candidates = |status: Status| {
            coverage
                .candidates
                .get(&status)
                .copied()
                .unwrap_or_default()
        };
        let shown = || (Status::ALL.into_iter()).filter(|status| *status != Status::Merged);
        let total: u64 = shown().map(candidates).sum();
        let mut rows: Vec<PanelRow> = shown()
            .map(|status| {
                let value = candidates(status);
                row(0, &words(status), count(value), part(value, total))
            })
            .collect();
        let abandoned = self.open_tests.iter().filter(|open| !open.live).count() as u64;
        rows.push(row(
            0,
            "proving",
            count(self.open_tests.len() as u64 - abandoned),
            None,
        ));
        if abandoned > 0 {
            rows.push(row(0, "test abandoned", flagged(abandoned), None));
        }
        if coverage.outside.candidates > 0 {
            rows.push(row(
                0,
                "outside scope",
                count(coverage.outside.candidates),
                None,
            ));
        }
        let funnel = Panel {
            title: "Candidates".to_owned(),
            total: Some(total),
            columns: Vec::new(),
            rows,
        };
        let mut blocks = vec![
            Block::Facts(header),
            Block::Facts(vec![plan]),
            Block::Pipeline(pipeline),
            Block::Panels(vec![coverage_panel, funnel, tasks_panel(summary)]),
        ];
        blocks.extend(sections(store, self, disclosed, previous)?);
        Ok(Page { blocks })
    }
}

/// Each task phase's running tasks and exhausted subjects.
fn tasks_panel(summary: &Summary) -> Panel {
    Panel {
        title: "Tasks".to_owned(),
        total: None,
        columns: vec!["running".to_owned(), "exhausted".to_owned()],
        rows: (Phase::ALL.into_iter())
            .map(|phase| {
                let cell = |count: u64, tone| match count {
                    0 => Cell::new("0", Tone::Muted),
                    count => Cell::new(count.to_string(), tone),
                };
                PanelRow {
                    label: words(phase),
                    depth: 0,
                    values: vec![
                        cell(summary.running(phase), Tone::Accent),
                        cell(summary.exhausted(phase), Tone::Warning),
                    ],
                    meter: None,
                }
            })
            .collect(),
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

fn row(depth: u8, label: &str, value: Cell, meter: Option<Meter>) -> PanelRow {
    PanelRow {
        label: label.to_owned(),
        depth,
        values: vec![value],
        meter,
    }
}

impl Summary {
    fn plan(&self) -> Cell {
        if self.complete() {
            return Cell::new("complete", Tone::Success);
        }
        let pending = Phase::ALL
            .into_iter()
            .any(|phase| self.running(phase) > 0 || self.owed(phase) > 0);
        Cell::new(
            format!("incomplete · {}", self.line_with_empty_queue("none queued")),
            if pending { Tone::Accent } else { Tone::Warning },
        )
    }

    /// Starting a task doesn't establish completion: it may end without settling its subject.
    fn stage_state(&self, phases: &[Phase], started: bool) -> StageState {
        let any =
            |count: fn(&Self, Phase) -> u64| phases.iter().any(|phase| count(self, *phase) > 0);
        if any(Self::running) {
            StageState::Active
        } else if any(Self::owed) {
            StageState::Waiting
        } else if any(Self::exhausted) || (phases.contains(&Phase::Probe) && self.uncovered > 0) {
            StageState::Incomplete
        } else if started {
            StageState::Done
        } else {
            StageState::Pending
        }
    }
}

fn stage(label: &str, value: impl Display, state: StageState) -> Stage {
    Stage {
        label: label.to_owned(),
        value: value.to_string(),
        state,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::tests::{HIGH, assess, fixture, path, scenario, sweep};

    /// A metered row is a share of the row it sits under, whose count is its total, and
    /// the candidates' statuses are shares of them all, which their panel totals.
    #[test]
    fn meters_are_shares_of_their_group() {
        let (_session, store, actor) = fixture();
        let [first, _] = ["decoder", "parser"].map(|name| scenario(&store, &actor, name));
        sweep(&store, first.path);
        // Three paths over two components, so no row can meter against the wrong group.
        path(&store, &actor, "stream", &[first.component]);
        assess(&store, first.candidate, HIGH);
        let page = (store.run_state().unwrap())
            .page(&store, &Disclosed::default(), None)
            .unwrap();
        let panels: Vec<&Panel> = (page.blocks.iter())
            .filter_map(|block| match block {
                Block::Panels(panels) => Some(panels),
                _ => None,
            })
            .flatten()
            .collect();
        let count = |row: &PanelRow| row.values[0].text.parse::<u64>().unwrap();
        let mut metered = 0;
        for panel in &panels {
            for (index, row) in panel.rows.iter().enumerate() {
                let Some(meter) = row.meter else { continue };
                assert_eq!(meter.value, count(row), "{}", row.label);
                let whole = match row.depth {
                    0 => panel.total.unwrap(),
                    depth => count(
                        (panel.rows[..index].iter().rev())
                            .find(|above| above.depth < depth)
                            .unwrap(),
                    ),
                };
                assert_eq!(meter.total, whole, "{}", row.label);
                metered += 1;
            }
        }
        assert!(metered > 0);
        let funnel = panels
            .iter()
            .find(|panel| panel.title == "Candidates")
            .unwrap();
        let statuses: u64 = (funnel.rows.iter())
            .filter(|row| row.meter.is_some())
            .map(count)
            .sum();
        assert_eq!(funnel.total, Some(statuses));
        assert_eq!(statuses, 2);
    }

    /// A finished path doesn't make the whole stage complete if another path is exhausted
    /// or waiting on an uncovered interface.
    #[test]
    fn a_stage_is_not_done_when_its_last_subject_is_exhausted() {
        use crate::store::{
            Begin, Listed,
            tests::{begun, component, end_job, operation, path_from},
        };

        let (_session, store, actor) = fixture();
        let decoder = component(&store, &actor, "decoder");
        let status = || {
            let run = store.run_state().unwrap();
            let page = run.page(&store, &Disclosed::default(), None).unwrap();
            let stage = page.blocks.iter().find_map(|block| match block {
                Block::Pipeline(stages) => stages.iter().find(|stage| stage.label == "sweep"),
                _ => None,
            });
            (stage.unwrap().state, run.facts.summary.plan())
        };
        assert_eq!(status().0, StageState::Pending);
        let [first, second] = ["stream", "file"].map(|name| path(&store, &actor, name, &[decoder]));
        sweep(&store, first);
        let work = Begin::Sweep(Listed::of([second]));
        for _ in 0..2 {
            assert_eq!(status().0, StageState::Waiting);
            let (_, job, _) = begun(&store, &work);
            assert_eq!(status().0, StageState::Active);
            end_job(&store, job);
        }
        let (stage, plan) = status();
        assert_eq!(stage, StageState::Incomplete);
        assert_eq!(plan.tone, Tone::Warning);
        assert!(plan.text.contains("incomplete") && plan.text.contains("exhausted"));
        sweep(&store, second);
        let (stage, plan) = status();
        assert_eq!(stage, StageState::Done);
        assert_eq!(plan.tone, Tone::Success);

        path_from(&store, &actor, "api", &[decoder], operation("decoder-api"));
        let (stage, plan) = status();
        assert_eq!(stage, StageState::Incomplete);
        assert!(plan.text.contains("uncovered"));
    }
}
