//! A tool call as a row of the conversation: a job's, or a call no job ran, with its state,
//! what it ran on, its summary, a note of how it went and how long it took; and what an
//! opened row shows of its output.
use serde_json::Value;
use skyhook_base::job::JobId;
use skyhook_display::Inspected;
use skyhook_display::code::Language;
use skyhook_display::interaction::Asked;
use skyhook_display::job::shown::{Part, Text, Whole, Written, parts};
use skyhook_display::job::{JobEnvelope, JobRole, JobState, RunTiming};
use skyhook_display::job::{JobView, output::OutputTruncation};
use skyhook_display::provider::protocol::ToolCall;
use skyhook_display::provider::protocol::ToolResult;
use skyhook_display::session::MessageSeq;
use skyhook_display::tool::hints::{Hints, Syntax};
use skyhook_tools::output::FieldPointer;

use super::Time;

/// What a row is of: a job, or a call of an assistant message no job ran.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum RowKey {
    Job(JobId),
    Call(MessageSeq, String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RowState {
    /// Not yet running.
    Queued,
    Running,
    Waiting(Waiting),
    Done,
    Failed,
    /// Cancelled, or interrupted.
    Stopped,
}

/// What a waiting row waits for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Waiting {
    Approval,
    /// The answers to this many questions.
    Answers(usize),
    Input,
}

/// When a row's work ran.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ran {
    Unstarted,
    /// Running since this moment (epoch milliseconds).
    Since(i64),
    /// It took this long, starting at `since`.
    Took {
        since: i64,
        ms: i64,
    },
}

impl Ran {
    /// How long its work took, or since when it has been running.
    pub fn time(self) -> Option<Time> {
        match self {
            Self::Unstarted => None,
            Self::Since(since) => Some(Time::Since(since)),
            Self::Took { ms, .. } => Some(Time::Took(ms)),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ToolRow {
    pub key: RowKey,
    /// How many levels it shows under the row of the job whose script issued it.
    pub depth: usize,
    pub state: RowState,
    pub tool: String,
    /// The target it runs on other than the session's root, by name.
    pub target: Option<String>,
    pub text: String,
    /// How it went, where its state says more than its mark.
    pub note: Option<String>,
    pub ran: Ran,
    /// Where it runs: its workspace, and its target where it names one.
    pub place: Option<(String, Option<String>)>,
    /// What its result says of how it went.
    pub outcome: Option<String>,
    /// What it was called with, which its output is read by.
    pub arguments: Value,
    /// The images its finished run returned.
    pub images: Vec<skyhook_media::ImageRef>,
    /// What a call no job ran returned, once it has.
    pub returned: Option<Value>,
}

impl ToolRow {
    /// `job`'s row, `depth` levels under the row it shows under, waiting on what the session
    /// asks of `prompts`.
    pub fn job<'a>(
        job: &JobEnvelope,
        depth: usize,
        prompts: impl IntoIterator<Item = &'a Asked>,
    ) -> Self {
        let spec = &job.spec;
        let asks_approval = asks_approval(job.id, prompts);
        let state = match job.state {
            _ if asks_approval => RowState::Waiting(Waiting::Approval),
            JobState::Queued | JobState::Pending => RowState::Queued,
            // A question's job runs for as long as its questions wait, asked in the
            // foreground or the background.
            JobState::Running | JobState::WaitingInput if spec.role == JobRole::Question => {
                let questions = spec.arguments.get("questions").and_then(Value::as_array);
                RowState::Waiting(Waiting::Answers(questions.map_or(1, Vec::len)))
            }
            JobState::Running => RowState::Running,
            JobState::WaitingInput => RowState::Waiting(Waiting::Input),
            JobState::Completed => RowState::Done,
            JobState::Failed => RowState::Failed,
            JobState::Cancelled | JobState::Interrupted => RowState::Stopped,
        };
        let outcome = job.outcome.map(|outcome| outcome.to_string());
        let note = match (state, job.state) {
            (RowState::Waiting(waiting), _) => Some(waiting.words().to_owned()),
            (RowState::Failed, _) => outcome
                .clone()
                .or_else(|| Some(JobState::Failed.word().to_owned())),
            (RowState::Stopped | RowState::Queued, state) => Some(state.word().to_owned()),
            // A command that ended on its own but not well says how.
            (RowState::Done, _) => outcome.clone().filter(|outcome| outcome != "Exit 0"),
            (RowState::Running, _) => None,
        };
        let ran = match job.timing {
            RunTiming::Unstarted => Ran::Unstarted,
            RunTiming::Since(since) => Ran::Since(since),
            RunTiming::Took { since, until } => Ran::Took {
                since,
                ms: until - since,
            },
        };
        let target = spec.location.target.name().map(ToString::to_string);
        Self {
            key: RowKey::Job(job.id),
            depth,
            state,
            tool: spec.tool.clone(),
            target: target.clone(),
            text: summary(&spec.tool, spec.role, spec.name.as_ref(), &spec.arguments),
            note,
            ran,
            place: Some((spec.location.workspace.as_str().to_owned(), target)),
            outcome,
            arguments: spec.arguments.clone(),
            images: job.images.clone(),
            returned: None,
        }
    }

    /// The row of `call`, made by the assistant message `message`, which no job ran: done
    /// or failed by its `result`, waiting to be taken up until it has one.
    pub fn call(message: MessageSeq, call: &ToolCall, result: Option<&ToolResult>) -> Self {
        let state = match result {
            None => RowState::Queued,
            Some(result) if result.is_error => RowState::Failed,
            Some(_) => RowState::Done,
        };
        let arguments = Value::Object(call.arguments().clone());
        Self {
            key: RowKey::Call(message, call.id().to_owned()),
            depth: 0,
            state,
            tool: call.name().to_owned(),
            target: None,
            text: summary(call.name(), JobRole::Tool, None, &arguments),
            note: (state == RowState::Failed).then(|| JobState::Failed.word().to_owned()),
            ran: Ran::Unstarted,
            place: None,
            outcome: None,
            images: result
                .map(|result| result.images.clone())
                .unwrap_or_default(),
            returned: result.map(|result| result.result.clone()),
            arguments,
        }
    }

    pub fn job_id(&self) -> Option<JobId> {
        match self.key {
            RowKey::Job(job) => Some(job),
            RowKey::Call(..) => None,
        }
    }
}

/// Whether what the session asks of `prompts` is an approval of `job`.
pub fn asks_approval<'a>(job: JobId, prompts: impl IntoIterator<Item = &'a Asked>) -> bool {
    prompts.into_iter().any(|asked| match asked {
        Asked::Approval(request) => request.job == job,
        Asked::Questions { .. } => false,
    })
}

impl Waiting {
    pub fn words(self) -> &'static str {
        match self {
            Self::Approval => "Waiting for approval",
            Self::Answers(1) => "Waiting for an answer",
            Self::Answers(_) => "Waiting for answers",
            Self::Input => JobState::WaitingInput.word(),
        }
    }
}

/// What a row says it ran: a child agent by its name and the first line of what it was
/// asked, a question by its header, anything else as its tool's hints summarise its
/// arguments.
fn summary(
    tool: &str,
    role: JobRole,
    name: Option<&skyhook_display::job::JobName>,
    arguments: &Value,
) -> String {
    let first_line = |text: &str| text.lines().next().unwrap_or_default().trim().to_owned();
    match role {
        JobRole::Agent => {
            let asked = arguments
                .get("prompt")
                .and_then(Value::as_str)
                .map(first_line);
            let parts = [name.map(ToString::to_string), asked];
            let parts: Vec<_> = parts
                .into_iter()
                .flatten()
                .filter(|p| !p.is_empty())
                .collect();
            parts.join(" · ")
        }
        JobRole::Question => (arguments.get("header").and_then(Value::as_str))
            .map(first_line)
            .unwrap_or_default(),
        _ => first_line(&Hints::new(tool, arguments).summary()),
    }
}

/// A part of what an opened row shows of its output.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OutputPart {
    /// The name of the following text or structured value.
    Label(String),
    Error(String),
    Notice(String),
    Data(Value),
    Markdown(String),
    /// A text, in its language where it is code.
    Text {
        text: String,
        language: Option<Language>,
    },
}

/// What an opened row shows of `tool`'s output as `read`, by the display crate's parts of
/// it, and what was left out of the first text field it holds only part of, which can be
/// read whole.
pub fn output(
    tool: &str,
    arguments: &Value,
    read: &Inspected,
) -> (Vec<OutputPart>, Option<OutputTruncation>) {
    let parts = shown(tool, arguments, &read.view);
    let presentation = read.view.presentation.as_ref();
    let partial = presentation
        .and_then(|presentation| presentation.truncated.as_ref())
        .and_then(|truncated| {
            (truncated.iter())
                .find(|cut| {
                    matches!(
                        cut,
                        OutputTruncation::Text { .. } | OutputTruncation::TextGap { .. }
                    )
                })
                .cloned()
        });
    (parts, partial)
}

/// What a call no job ran returned: the view the model received, where it is one, else the
/// value as JSON.
pub fn returned(tool: &str, arguments: &Value, returned: &Value) -> Vec<OutputPart> {
    match JobView::received(returned) {
        Some(view) => shown(tool, arguments, &view),
        None => vec![OutputPart::Data(returned.clone())],
    }
}

/// The parts of `view`: a result as [`result_parts`] shows it; a page as its text; a failure
/// in its tone.
fn shown(tool: &str, arguments: &Value, view: &JobView) -> Vec<OutputPart> {
    let hints = Hints::new(tool, arguments);
    let mut shown = Vec::new();
    for part in parts(Some(view), &[]) {
        match part {
            Part::Error(error) => shown.push(OutputPart::Error(error.to_owned())),
            Part::Notice(notice) => shown.push(OutputPart::Notice(notice.as_str().to_owned())),
            Part::Questions(questions) => {
                shown.push(OutputPart::Label("Questions".into()));
                shown.push(OutputPart::Data(serde_json::json!(questions)));
            }
            Part::Preview(preview) => shown.extend(page_parts(hints, preview)),
            Part::Result(result) => shown.extend(result_parts(hints, result)),
            Part::Unread { field, error } => {
                shown.push(OutputPart::Label(field.as_str().to_owned()));
                shown.push(OutputPart::Error(error.to_owned()));
            }
            Part::Cuts { truncated, .. } if !truncated.is_empty() => {
                shown.push(OutputPart::Notice(
                    "Partial output. Copy as JSON includes the preview and details of what was omitted.".into(),
                ));
            }
            Part::Cuts { .. } => {}
            Part::Latest(total) => {
                shown.push(OutputPart::Notice(format!("Latest output · {total} lines")))
            }
        }
    }
    if shown.is_empty() {
        let state = view.state();
        let message = if state.is_terminal() {
            "No output"
        } else {
            "No output yet"
        };
        shown.push(OutputPart::Notice(message.into()));
    }
    shown
}

/// Keep data as data. Only strings the tool identifies as output streams may themselves
/// hold JSON; e.g. a JSON file read is still source, with its original whitespace.
fn result_parts(hints: Hints<'_>, result: &Value) -> Vec<OutputPart> {
    let Whole { rest, texts } = Whole::split(hints, result);
    let mut shown = Vec::from_iter(rest.map(OutputPart::Data));
    for Text {
        label,
        syntax,
        text,
    } in texts
    {
        if let Some(label) = label {
            shown.push(OutputPart::Label(label.to_owned()));
        }
        shown.push(match Written::of(text, syntax) {
            Written::Json(value) => OutputPart::Data(value),
            Written::Text(text) if syntax == Syntax::Markdown => {
                OutputPart::Markdown(text.to_owned())
            }
            Written::Text(text) => OutputPart::Text {
                text: text.to_owned(),
                language: hints.language(syntax),
            },
        });
    }
    shown
}

/// A text page is a slice, not a whole JSON document. Structured pages retain their
/// elements, members or match locations even where the values are themselves nested.
fn page_parts(hints: Hints<'_>, preview: &skyhook_display::job::OutputPreview) -> Vec<OutputPart> {
    use skyhook_display::job::OutputPreview;
    let mut shown = Vec::new();
    if let Some(field) = preview.field().filter(|field| !field.is_root()) {
        shown.push(OutputPart::Label(field.as_str().to_owned()));
    }
    shown.push(match preview {
        OutputPreview::Lines(page) => OutputPart::Text {
            text: page.lines().join("\n"),
            language: preview
                .field()
                .and_then(|field| field_language(hints, field)),
        },
        OutputPreview::Elements(page) => OutputPart::Data(Value::Array(page.elements.clone())),
        OutputPreview::Members(page) => OutputPart::Data(Value::Object(page.members.clone())),
        OutputPreview::Matches(page) => OutputPart::Data(serde_json::json!(page.matches)),
    });
    shown
}

/// Items that share a non-empty set of scalar columns can be compared side by side.
/// Keep the first record's column order; later records may give the keys in another order.
pub fn columns(items: &[Value]) -> Option<&serde_json::Map<String, Value>> {
    let [first, _, ..] = items else { return None };
    let columns = first.as_object()?;
    let aligned = !columns.is_empty()
        && items.iter().all(|item| {
            item.as_object().is_some_and(|row| {
                row.len() == columns.len()
                    && row.iter().all(|(key, value)| {
                        columns.contains_key(key)
                            && !value.is_object()
                            && !value.is_array()
                            && !value.as_str().is_some_and(|text| text.contains('\n'))
                    })
            })
        });
    aligned.then_some(columns)
}

/// What the saved output field `field` of a call `hints` reads is written in.
pub fn field_language(hints: Hints<'_>, field: &FieldPointer) -> Option<Language> {
    hints.language(hints.field_syntax(field))
}

/// The lines of a page of one field, as a paged read of it holds them.
pub fn page(read: &Inspected) -> Vec<String> {
    let preview = read.view.presentation.as_ref();
    let preview = preview.and_then(|presentation| presentation.preview.as_ref());
    match preview {
        Some(skyhook_display::job::OutputPreview::Lines(page)) => {
            (page.lines().into_iter()).map(str::to_owned).collect()
        }
        _ => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use skyhook_display::job::JobView;

    fn read(result: Value, error: Option<&str>) -> Inspected {
        Inspected {
            view: JobView {
                result: Some(result),
                error: error.map(str::to_owned),
                ..JobView::default()
            },
            files: Vec::new(),
            next_byte: None,
        }
    }

    /// A job's row stands as its state does and says how where its mark does not: waiting
    /// on an approval asked of it whatever its state, a question waiting on its answers
    /// for as long as it runs, a failure by what its result says, a stop by its kind.
    #[test]
    fn a_rows_state_and_note_follow_its_jobs_state() {
        use skyhook_display::identity::{AgentId, SessionId};
        use skyhook_display::job::JobSpec;
        let agent = AgentId::root(SessionId::from_bytes([7; 16]));
        let job = |role: &str, state| {
            let spec: JobSpec = serde_json::from_value(json!({
                "parent": null,
                "tool": "exec",
                "role": role,
                "arguments": {"questions": [{}, {}]},
                "output_schema": null,
                "accepts_input": false,
                "background": false,
                "location": {"target": "root", "workspace": "/w"},
            }))
            .unwrap();
            JobEnvelope {
                id: JobId::new(1).unwrap(),
                agent: agent.clone(),
                spec: std::sync::Arc::new(spec),
                invocation: Default::default(),
                timing: RunTiming::Unstarted,
                state,
                images: Vec::new(),
                outcome: None,
                diagnostic: None,
                resumable: false,
                moved: None,
            }
        };
        let asks = Asked::Approval(skyhook_display::tool::policy::AuthorizationRequest {
            agent: agent.clone(),
            job: JobId::new(1).unwrap(),
            parent: None,
            tool: "exec".into(),
            permissions: Vec::new(),
            arguments: json!({}),
        });
        let row = |job: JobEnvelope, asked: &[&Asked]| {
            let row = ToolRow::job(&job, 0, asked.iter().copied());
            (row.state, row.note)
        };
        let note = |words: &str| Some(words.to_owned());
        let rows = [
            row(job("tool", JobState::Pending), &[&asks]),
            row(job("question", JobState::Running), &[]),
            row(job("tool", JobState::Running), &[]),
            row(job("tool", JobState::Failed), &[]),
            row(job("tool", JobState::Cancelled), &[]),
            row(job("tool", JobState::Completed), &[]),
        ];
        let expected = [
            (
                RowState::Waiting(Waiting::Approval),
                note("Waiting for approval"),
            ),
            (
                RowState::Waiting(Waiting::Answers(2)),
                note("Waiting for answers"),
            ),
            (RowState::Running, None),
            (RowState::Failed, note("Failed")),
            (RowState::Stopped, note("Cancelled")),
            (RowState::Done, None),
        ];
        assert_eq!(rows, expected);
    }

    /// Keep the result and detected JSON intact, with text blocks and errors in context.
    #[test]
    fn output_keeps_typed_fields_beside_literal_streams() {
        use OutputPart::*;
        let command = json!({"command": "make"});
        let ran = read(json!({"stdout": "built\nok\n", "exit": {"code": 0}}), None);
        assert_eq!(
            output("exec", &command, &ran).0,
            [
                Data(json!({"exit": {"code": 0}})),
                Label("stdout".into()),
                Text {
                    text: "built\nok\n".into(),
                    language: None
                },
            ]
        );
        let both = read(
            json!({"stdout": "{\"x\":1}", "stderr": "err"}),
            Some("it failed"),
        );
        assert_eq!(
            output("exec", &command, &both).0,
            [
                Error("it failed".into()),
                Label("stdout".into()),
                Data(json!({"x": 1})),
                Label("stderr".into()),
                Text {
                    text: "err".into(),
                    language: None
                },
            ]
        );
        let file = read(json!({"kind": "file", "content": "{  }"}), None);
        assert_eq!(
            output("read", &json!({"path": "file.json"}), &file).0,
            [
                Data(json!({"kind":"file"})),
                Label("File content".into()),
                Text {
                    text: "{  }".into(),
                    language: Some(Language::File("file.json".into()))
                },
            ]
        );
        for value in [json!(null), json!({}), json!({"a":null,"b":[false,0,[]]})] {
            assert_eq!(
                output("lookup", &json!({}), &read(value.clone(), None)).0,
                [Data(value)]
            );
        }
    }

    #[test]
    fn matching_records_align_by_key_and_mixed_lists_stay_lists() {
        let rows = [
            json!({"name":"a","size":1}),
            json!({"size":null,"name":"b"}),
        ];
        assert_eq!(
            columns(&rows).unwrap().keys().collect::<Vec<_>>(),
            ["name", "size"]
        );
        for other in [
            json!({"size":3}),
            json!({"name":"c","other":3}),
            json!({"name":"c","size":[1]}),
        ] {
            assert!(columns(&[rows[0].clone(), other]).is_none());
        }
    }
}
