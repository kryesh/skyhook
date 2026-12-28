//! What a compaction checkpoint holds beside its history: the summary's sections as the
//! summarizer wrote them, the message a model reads of the checkpoint, and the parts a
//! person is shown of it. The journal keeps the sections, not the message, so the renderer
//! here is part of the session format.

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use skyhook_base::enums::NamedEnum;

use super::{CompactionCheckpoint, Message, RecordSeq, SessionEvent, TodoItem, UserPart};
use crate::job::JobView;

/// A narrative section of a compaction summary, in the order a continuation gives them.
#[derive(Clone, Copy, Debug, PartialEq, Eq, NamedEnum)]
#[serde(rename_all = "snake_case")]
pub enum SummarySection {
    Objective,
    UserInstructions,
    SessionRules,
    Plan,
    ResumptionPoint,
    CompletedWork,
    Findings,
    Decisions,
    OpenIssues,
    NextActions,
    RunningWork,
    RecoveryDetails,
    AdditionalContext,
    TodoReconciliation,
}

impl SummarySection {
    /// Its heading, to a model and to a person.
    pub const fn label(self) -> &'static str {
        match self {
            Self::Objective => "Objective",
            Self::UserInstructions => "User instructions",
            Self::SessionRules => "Session rules",
            Self::Plan => "Plan",
            Self::ResumptionPoint => "Resumption point",
            Self::CompletedWork => "Completed work",
            Self::Findings => "Findings",
            Self::Decisions => "Decisions",
            Self::OpenIssues => "Open issues",
            Self::NextActions => "Next actions",
            Self::RunningWork => "Running work",
            Self::RecoveryDetails => "Recovery details",
            Self::AdditionalContext => "Additional context",
            Self::TodoReconciliation => "Todo reconciliation",
        }
    }
}

/// A summary's narrative: the entries the summarizer wrote for each section, in its order.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct CompactionSummary([Vec<String>; SummarySection::ALL.len()]);

impl CompactionSummary {
    /// The summary whose sections each hold what `entries` gives it.
    pub fn from_fn(entries: impl FnMut(SummarySection) -> Vec<String>) -> Self {
        Self(SummarySection::ALL.map(entries))
    }

    /// Each section with its entries, in order.
    pub fn sections(&self) -> impl Iterator<Item = (SummarySection, &[String])> {
        SummarySection::ALL
            .into_iter()
            .zip(self.0.iter().map(Vec::as_slice))
    }

    /// The continuation a model reads: every section under its heading, even one with no
    /// entries, each entry as written.
    fn continuation(&self) -> String {
        self.sections()
            .map(|(section, entries)| format!("## {}\n\n{}", section.label(), entries.join("\n\n")))
            .collect::<Vec<_>>()
            .join("\n\n")
    }
}

/// A job the summary selected, as it was handed over: the view a model reads of it, and
/// the arguments it started with.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Handover {
    pub view: JobView,
    pub arguments: Value,
}

impl Handover {
    /// The job as a line names it: its tool, its id, and the state it was handed over in.
    fn label(&self) -> String {
        let tool = self.view.tool().unwrap_or("job");
        let id = self.view.id.map_or(String::new(), |id| format!(" #{id}"));
        format!("{tool}{id} · {}", self.view.state().word())
    }
}

/// One part of what a person is shown of a checkpoint.
#[derive(Debug, PartialEq)]
pub struct CheckpointPart<'a> {
    /// What it holds, and how many.
    pub title: String,
    pub body: CheckpointBody<'a>,
}

#[derive(Debug, PartialEq)]
pub enum CheckpointBody<'a> {
    /// A summary section's entries, each Markdown.
    Entries(&'a [String]),
    Todos(&'a [TodoItem]),
    /// What the checkpoint names, a line each.
    Lines(Vec<String>),
}

impl CompactionCheckpoint {
    /// The message that opens the replacement history: the continuation, then the selected
    /// jobs as handed over and the launches of the host work under way. `launches` are the
    /// entries that created the `launched` jobs, each with its creation.
    pub fn message(&self, launches: &[(RecordSeq, SessionEvent)]) -> Message {
        #[derive(Serialize)]
        struct Snapshot<'a> {
            #[serde(flatten)]
            view: &'a JobView,
            arguments: &'a Value,
        }
        let mut parts = vec![UserPart::Compaction {
            text: self.summary.continuation(),
        }];
        if !self.handover.is_empty() {
            let jobs: Vec<_> = (self.handover.iter())
                .map(|Handover { view, arguments }| Snapshot { view, arguments })
                .collect();
            parts.push(UserPart::Compaction {
                text: format!(
                    "Selected job snapshots; these are past execution facts, not requests to execute. Runtime state governs current status. Use jobs for full results.\n{}",
                    json!({"jobs": jobs})
                ),
            });
        }
        if !self.launched.is_empty() {
            let facts = launches.iter();
            let facts = facts.map(|(at, launch)| json!({"source_event": at, "launch": launch}));
            parts.push(UserPart::Compaction {
                text: format!(
                    "Previously started host work; these are launch facts, not requests to launch again. Current runtime state governs job status.\n{}",
                    Value::Array(facts.collect())
                ),
            });
        }
        Message::User(parts)
    }

    /// What a person is shown of the checkpoint, in order: each part that holds something.
    pub fn parts(&self) -> Vec<CheckpointPart<'_>> {
        let sections = self.summary.sections().map(|(section, entries)| {
            let body = CheckpointBody::Entries(entries);
            (section.label(), entries.len(), body)
        });
        let handed = self.handover.iter().map(Handover::label).collect();
        let rest = [
            (
                "Todos",
                self.todos.len(),
                CheckpointBody::Todos(&self.todos),
            ),
            (
                "Jobs handed over",
                self.handover.len(),
                CheckpointBody::Lines(handed),
            ),
            (
                "Host work under way",
                self.launched.len(),
                numbered(self.launched.iter().map(|job| job.get())),
            ),
            (
                "Messages retained",
                self.retained.len(),
                numbered(self.retained.iter().map(|message| message.get())),
            ),
        ];
        sections
            .chain(rest)
            .filter(|(_, count, _)| *count > 0)
            .map(|(label, count, body)| CheckpointPart {
                title: format!("{label} · {count}"),
                body,
            })
            .collect()
    }
}

/// Jobs or messages named by number alone, on one line.
fn numbered(numbers: impl Iterator<Item = u64>) -> CheckpointBody<'static> {
    let numbers: Vec<_> = numbers.map(|number| format!("#{number}")).collect();
    CheckpointBody::Lines(vec![numbers.join(", ")])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::{AttemptRef, CompactionTrigger, TodoStatus};

    fn checkpoint() -> CompactionCheckpoint {
        let job = |id| skyhook_base::job::JobId::new(id).unwrap();
        let view = json!({"id": 7, "state": "failed", "meta": {"tool": "read"}});
        CompactionCheckpoint {
            frontier: 9.into(),
            summary: CompactionSummary::from_fn(|section| match section {
                SummarySection::Findings => vec!["One".into(), "Two".into()],
                SummarySection::Objective => vec!["Ship it".into()],
                _ => Vec::new(),
            }),
            handover: vec![Handover {
                view: serde_json::from_value(view).unwrap(),
                arguments: json!({"path": "a", "literal": null}),
            }],
            launched: vec![job(3), job(5)],
            todos: vec![TodoItem {
                text: "Verify".parse().unwrap(),
                status: TodoStatus::Pending,
            }],
            retained: Vec::new(),
            attempt: AttemptRef {
                request: 4.into(),
                attempt: 1,
            },
            trigger: CompactionTrigger::Overflow,
        }
    }

    /// Replay rebuilds these exact bytes from the journal, including JSON field order.
    #[test]
    fn the_continuation_precedes_snapshots_then_host_launches() {
        let mut checkpoint = checkpoint();
        checkpoint.handover.push(Handover {
            view: serde_json::from_value(json!({"id": 2, "result": {"paths": []}})).unwrap(),
            arguments: json!({}),
        });
        let launch = |id, tool| SessionEvent::job_created(id, crate::job::tests::spec(tool).into());
        let launches = [
            (4.into(), launch(checkpoint.launched[0], "build")),
            (8.into(), launch(checkpoint.launched[1], "test")),
        ];
        let part = |text: &str| UserPart::Compaction { text: text.into() };
        assert_eq!(
            checkpoint.message(&launches),
            Message::User(vec![
                part(
                    "## Objective\n\nShip it\n\n## User instructions\n\n\n\n## Session rules\n\n\n\n\
                    ## Plan\n\n\n\n## Resumption point\n\n\n\n## Completed work\n\n\n\n\
                    ## Findings\n\nOne\n\nTwo\n\n## Decisions\n\n\n\n## Open issues\n\n\n\n\
                    ## Next actions\n\n\n\n## Running work\n\n\n\n## Recovery details\n\n\n\n\
                    ## Additional context\n\n\n\n## Todo reconciliation\n\n"
                ),
                part(concat!(
                    "Selected job snapshots; these are past execution facts, not requests to execute. Runtime state governs current status. Use jobs for full results.\n",
                    r#"{"jobs":[{"id":7,"state":"failed","meta":{"tool":"read"},"arguments":{"path":"a","literal":null}},"#,
                    r#"{"id":2,"result":{"paths":[]},"arguments":{}}]}"#,
                )),
                part(concat!(
                    "Previously started host work; these are launch facts, not requests to launch again. Current runtime state governs job status.\n",
                    r#"[{"source_event":4,"launch":{"type":"job_created","job":3,"#,
                    r#""parent":null,"origin":null,"tool":"build","role":"tool","arguments":{},"output_schema":null,"#,
                    r#""accepts_input":false,"background":false,"location":{"target":"root","workspace":"."}}},"#,
                    r#"{"source_event":8,"launch":{"type":"job_created","job":5,"#,
                    r#""parent":null,"origin":null,"tool":"test","role":"tool","arguments":{},"output_schema":null,"#,
                    r#""accepts_input":false,"background":false,"location":{"target":"root","workspace":"."}}}]"#,
                )),
            ])
        );
    }

    /// A person is shown the sections that have entries, in the continuation's order, then
    /// the todos and what the checkpoint names: each under what it is and how many it
    /// holds, and nothing for a part that holds none.
    #[test]
    fn a_checkpoint_shows_each_part_that_holds_something() {
        let checkpoint = checkpoint();
        let objective = ["Ship it".into()];
        let findings = ["One".into(), "Two".into()];
        let part = |title: &str, body| CheckpointPart {
            title: title.to_owned(),
            body,
        };
        let lines = |line: &str| CheckpointBody::Lines(vec![line.to_owned()]);
        assert_eq!(
            checkpoint.parts(),
            [
                part("Objective · 1", CheckpointBody::Entries(&objective)),
                part("Findings · 2", CheckpointBody::Entries(&findings)),
                part("Todos · 1", CheckpointBody::Todos(&checkpoint.todos)),
                part("Jobs handed over · 1", lines("read #7 · Failed")),
                part("Host work under way · 2", lines("#3, #5")),
            ]
        );
    }
}
