//! In a chat, show the current work as it happens. Finished runs of reasoning and calls
//! fold under a summary. Reasoning that ended as one line stays between the runs on
//! either side of it. The card that asks a person shows calls still waiting on them.
use std::collections::HashSet;

use indexmap::IndexMap;
use skyhook_display::agent::QuestionHeader;
use skyhook_display::identity::AgentId;
use skyhook_display::job::{RunTiming, Waiting};
use skyhook_display::tool::hints::Subject;
use skyhook_display::words;

use crate::workbench::jobs::Running;

use super::asking::Questions;
use super::tools::ToolRow;
use super::{Item, Key, Kind, ReasoningShown};

/// Approvals name their job directly, so only a prompted job says it waits for
/// approval. Questions name their agent and header instead. A child asking its
/// parent has no such card, even though its job also waits for an answer.
#[derive(Default, PartialEq)]
pub struct Cards(HashSet<QuestionHeader>);

impl Cards {
    pub fn of(card: &Questions, watched: &AgentId) -> Self {
        if card.agent != *watched {
            return Self::default();
        }
        Self(card.each().map(|(_, q)| q.header.clone()).collect())
    }

    pub fn shows(&self, row: &ToolRow) -> bool {
        match (row.line.status.waiting, &row.line.summary.subject) {
            (Some(Waiting::Approval), _) => true,
            (Some(Waiting::Answers(_)), Subject::Question(header)) => self.0.contains(header),
            _ => false,
        }
    }
}

/// A line still streaming may yet gain a body and fold, so it is a step until it ends.
pub(super) fn step(item: &Item) -> bool {
    match &item.kind {
        Kind::Reasoning(reasoning) => {
            reasoning.live || matches!(reasoning.shown, ReasoningShown::Folded { .. })
        }
        Kind::Tools(_) => true,
        _ => false,
    }
}

/// A single step already has its own disclosure. Leave the last run out while the agent
/// works, and any run with a live step, even if a message has followed it.
pub fn fold(items: Vec<Item>, working: bool, families: &Running, cards: &Cards) -> Vec<Item> {
    let mut shown = Vec::new();
    let mut items = items.into_iter().peekable();
    while let Some(first) = items.peek() {
        if !step(first) {
            shown.extend(items.next());
            continue;
        }
        let mut steps = Vec::new();
        let mut count = 0;
        let mut running = false;
        while let Some(mut item) = items.next_if(step) {
            if let Kind::Tools(rows) = &mut item.kind {
                rows.retain(|row| !cards.shows(row));
                if rows.is_empty() {
                    continue;
                }
                count += rows.len();
                running |= rows.iter().any(|row| {
                    !row.line.status.state.is_terminal()
                        || row
                            .job_id()
                            .is_some_and(|job| families.has_active_calls(job))
                });
            } else if let Kind::Reasoning(reasoning) = &item.kind {
                count += 1;
                running |= reasoning.live;
            }
            steps.push(item);
        }
        if count < 2 || running || (working && items.peek().is_none()) {
            shown.extend(steps);
        } else {
            shown.push(Item {
                key: Key::Steps(Box::new(steps[0].key.clone())),
                kind: Kind::Steps { count, steps },
            });
        }
    }
    shown
}

/// Use a heading the agent actually supplied and name the tools in order of first use.
/// Time the span of the recorded work, not a sum that double-counts parallel calls.
pub fn summary(steps: &[Item], count: usize) -> (String, Option<i64>) {
    let mut heading = None;
    let mut calls = IndexMap::new();
    let mut span = None;
    let mut include = |start: i64, end: i64| {
        let (first, last) = span.unwrap_or((start, end));
        span = Some((first.min(start), last.max(end)));
    };
    for step in steps {
        match &step.kind {
            Kind::Reasoning(reasoning) => {
                if let ReasoningShown::Folded { title, .. } = &reasoning.shown
                    && title != words::REASONING
                {
                    heading.get_or_insert(title);
                }
                if let (Some(start), Some(end)) = (reasoning.began, reasoning.ended) {
                    include(start, end);
                }
            }
            Kind::Tools(rows) => {
                for row in rows {
                    *calls.entry(row.tool()).or_insert(0) += 1;
                    if let RunTiming::Took { since, until } = row.line.timing {
                        include(since, until);
                    }
                }
            }
            _ => {}
        }
    }
    let mut parts = vec![format!("{count} steps")];
    if let Some(heading) = heading {
        parts.push(heading.clone());
    } else if calls.is_empty() {
        parts.push(words::REASONING.to_owned());
    }
    parts.extend(calls.into_iter().map(|(name, times)| match times {
        1 => name.to_owned(),
        n => format!("{name} ×{n}"),
    }));
    (parts.join(" · "), span.map(|(first, last)| last - first))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::conversation::Reasoning;
    use crate::conversation::asking::Batch;
    use crate::conversation::tests::{job, root, transition};
    use serde_json::json;
    use skyhook_display::interaction::PromptId;
    use skyhook_display::job::{JobRole, JobState};
    use skyhook_display::session::{ObservationSnapshot, RecordSeq};
    use std::sync::Arc;

    #[test]
    fn chat_leaves_only_the_prompted_calls_to_the_cards() {
        let mut ask = job(1, 1, "ask");
        transition(&mut ask, JobState::Running, 3_000);
        let spec = Arc::make_mut(&mut ask.spec);
        spec.role = JobRole::Question;
        spec.arguments = json!({"header": "Plan", "prompt": "Which?"});
        let card = Questions {
            agent: root(),
            batches: vec![Batch {
                prompt: PromptId(1),
                questions: vec![serde_json::from_value(spec.arguments.clone()).unwrap()],
            }],
        };
        let question = ToolRow::job(&ask, 0, false);
        let done = ToolRow::job(&job(2, 1, "read"), 0, false);
        let mut waiting = job(3, 1, "agent");
        transition(&mut waiting, JobState::WaitingInput, 3_000);
        let child = ToolRow::job(&waiting, 0, false);
        let run = |rows: Vec<ToolRow>| Item {
            key: Key::Tools(rows[0].key.clone()),
            kind: Kind::Tools(rows.into_iter().map(Arc::new).collect()),
        };
        let mut pending = job(4, 1, "exec");
        pending.state = JobState::Pending;
        pending.timing = RunTiming::Unstarted;
        let approval = ToolRow::job(&pending, 0, true);
        let item = run(vec![
            question.clone(),
            done.clone(),
            approval,
            child.clone(),
        ]);
        let families = Running::default();
        let cards = Cards::of(&card, &root());
        let shown = fold(vec![item], false, &families, &cards);
        assert_eq!(
            shown[0].kind,
            Kind::Tools(vec![Arc::new(done.clone()), Arc::new(child)])
        );
        // The same question of a child goes to its parent, not the person.
        let child_cards = Cards::of(&card, &root().child(1));
        let item = run(vec![question, done]);
        assert_eq!(
            fold(vec![item.clone()], false, &families, &child_cards),
            [item]
        );
    }

    #[test]
    fn a_finished_script_stays_unfolded_until_its_calls_end() {
        let mut live = ObservationSnapshot::default();
        let mut script = job(1, 1, "script");
        Arc::make_mut(&mut script.spec).role = JobRole::Script;
        let mut call = job(2, 1, "call");
        let spec = Arc::make_mut(&mut call.spec);
        spec.parent = Some(script.id);
        spec.origin = None;
        transition(&mut call, JobState::Running, 3_100);
        let script_row = ToolRow::job(&script, 0, false);
        let run = Item {
            key: Key::Tools(script_row.key.clone()),
            kind: Kind::Tools(vec![
                Arc::new(script_row),
                Arc::new(ToolRow::job(&job(3, 1, "read"), 0, false)),
            ]),
        };
        live.jobs.insert(script.id, script);
        live.jobs.insert(call.id, call.clone());
        let shown = |live: &ObservationSnapshot| {
            fold(
                vec![run.clone()],
                false,
                &Running::new(live, &root()),
                &Cards::default(),
            )
        };
        assert_eq!(shown(&live), std::slice::from_ref(&run));
        transition(&mut call, JobState::Completed, 3_400);
        live.jobs.insert(call.id, call);
        assert!(matches!(shown(&live)[0].kind, Kind::Steps { count: 2, .. }));
    }

    #[test]
    fn a_chat_folds_finished_steps_but_leaves_live_work_and_single_lines_in_place() {
        let reasoning = |at, shown, live| Item {
            key: Key::Part(RecordSeq::new(at), 0),
            kind: Kind::Reasoning(Arc::new(Reasoning {
                shown,
                live,
                began: Some(10),
                ended: (!live).then_some(30),
            })),
        };
        let folded = ReasoningShown::Folded {
            title: "Inspecting the files".into(),
            suffix: None,
            body: "x".into(),
        };
        let call = serde_json::json!({"id": "c", "name": "read", "arguments": {}});
        let call = serde_json::from_value(call).unwrap();
        let rows = |at, state| {
            let mut row = ToolRow::call(RecordSeq::new(at).message(), &call, None, None);
            row.line.status.state = state;
            row.line.status.waiting = (state == JobState::Pending).then_some(Waiting::Approval);
            row.line.timing = match state {
                JobState::Completed => RunTiming::Took {
                    since: 30,
                    until: 35,
                },
                _ => RunTiming::Since(30),
            };
            Item {
                key: Key::Tools(row.key.clone()),
                kind: Kind::Tools(vec![Arc::new(row.clone()), Arc::new(row)]),
            }
        };
        let items = vec![
            reasoning(1, folded.clone(), false),
            rows(2, JobState::Completed),
            reasoning(3, ReasoningShown::Inline("x".into()), false),
            rows(4, JobState::Pending),
            reasoning(5, folded, true),
            rows(6, JobState::Completed),
        ];
        let fold = |items, working| fold(items, working, &Running::default(), &Cards::default());
        let shown = fold(items.clone(), false);
        let Kind::Steps { count, steps } = &shown[0].kind else {
            unreachable!()
        };
        assert_ne!(shown[0].key, steps[0].key);
        assert_eq!(
            summary(steps, *count),
            ("3 steps · Inspecting the files · read ×2".into(), Some(25))
        );
        assert_eq!(
            shown[1..],
            [items[2].clone(), items[4].clone(), items[5].clone()]
        );
        assert_eq!(fold(items[..2].to_vec(), true), items[..2]);
        assert_eq!(fold(items[..1].to_vec(), false), items[..1]);
        let live = vec![rows(7, JobState::Running)];
        assert_eq!(fold(live.clone(), false), live);
    }
}
