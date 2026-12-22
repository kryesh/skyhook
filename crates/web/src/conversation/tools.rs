//! A tool call as a row of the conversation: a job's, or a call no job ran, with its state,
//! what it ran on, its summary, a note of how it went and how long it took; and what an
//! opened row shows of its output.
use std::{collections::HashMap, sync::Arc};

use serde_json::Value;
use skyhook_base::job::JobId;
use skyhook_config::target::TargetRef;
use skyhook_display::Inspected;
use skyhook_display::code::Language;
use skyhook_display::job::shown::{Part, Text, Whole, Written, parts};
use skyhook_display::job::{JobEnvelope, JobSpec, JobState, JobStatus, RunTiming};
use skyhook_display::job::{JobView, output::OutputTruncation};
use skyhook_display::provider::protocol::{ToolCall, ToolJson, ToolResult};
use skyhook_display::session::MessageSeq;
use skyhook_display::tool::hints::{Hints, Syntax, ToolSummary};
use skyhook_tools::output::FieldPointer;

use super::Time;

/// What a reader can unfold in a run of calls.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum RowKey {
    Job(JobId),
    Call(MessageSeq, String),
}

impl Time {
    pub fn of_run(timing: RunTiming) -> Option<Self> {
        match timing {
            RunTiming::Unstarted => None,
            RunTiming::Since(since) => Some(Self::Since(since)),
            RunTiming::Took { since, until } => Some(Self::Took(until - since)),
        }
    }
}

/// Common header facts. Lists need neither the output nor a copy of the arguments.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JobLine {
    pub status: JobStatus,
    pub summary: ToolSummary,
    pub timing: RunTiming,
}

impl JobLine {
    pub fn new(job: &JobEnvelope, approving: bool) -> Self {
        Self {
            status: job.status(approving),
            summary: job.spec.summary(),
            timing: job.timing,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ToolRow {
    pub key: RowKey,
    /// How many levels it shows under the row of the job whose script issued it.
    pub depth: usize,
    pub line: JobLine,
    input: Input,
    /// The images its finished run returned.
    pub images: Vec<skyhook_media::ImageRef>,
    /// What a call no job ran returned, once it has.
    pub returned: Option<ToolJson>,
}

/// The job already holds the immutable input, including potentially large
/// script bodies. Only a call without a job needs its own copy.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Input {
    Job(Arc<JobSpec>),
    Call { tool: String, arguments: Value },
}

impl ToolRow {
    pub fn job(job: &JobEnvelope, depth: usize, approving: bool) -> Self {
        Self {
            key: RowKey::Job(job.id),
            depth,
            input: Input::Job(job.spec.clone()),
            line: JobLine::new(job, approving),
            images: job.images.clone(),
            returned: None,
        }
    }

    /// The row of `call`, made by the assistant message `message`, which no job ran: done
    /// or failed by its `result`, waiting to be taken up until it has one.
    pub fn call(
        message: MessageSeq,
        call: &ToolCall,
        result: Option<&ToolResult>,
        caller: Option<&TargetRef>,
    ) -> Self {
        Self {
            key: RowKey::Call(message, call.id().to_owned()),
            depth: 0,
            input: Input::Call {
                tool: call.name().to_owned(),
                arguments: Value::Object(call.arguments().clone()),
            },
            line: JobLine {
                status: JobStatus::call(result),
                summary: call.summary(caller),
                timing: RunTiming::Unstarted,
            },
            images: result
                .map(|result| result.images.clone())
                .unwrap_or_default(),
            returned: result.map(|result| result.result.clone()),
        }
    }

    pub fn tool(&self) -> &str {
        match &self.input {
            Input::Job(spec) => &spec.tool,
            Input::Call { tool, .. } => tool,
        }
    }

    pub fn arguments(&self) -> &Value {
        match &self.input {
            Input::Job(spec) => &spec.arguments,
            Input::Call { arguments, .. } => arguments,
        }
    }

    pub fn spec(&self) -> Option<&Arc<JobSpec>> {
        match &self.input {
            Input::Job(spec) => Some(spec),
            Input::Call { .. } => None,
        }
    }

    /// A call awaiting admission may have no job to cancel.
    pub fn cancellable(&self) -> Option<JobId> {
        self.job_id()
            .filter(|_| !self.line.status.state.is_terminal())
    }

    /// What the compact transcript needs in addition to the state glyph.
    pub fn note(&self) -> Option<&'static str> {
        let status = self.line.status;
        match status.state {
            JobState::Running | JobState::Completed if status.waiting.is_none() => None,
            JobState::Queued if self.job_id().is_none() => None,
            _ => Some(status.label()),
        }
    }

    pub fn job_id(&self) -> Option<JobId> {
        match self.key {
            RowKey::Job(job) => Some(job),
            RowKey::Call(..) => None,
        }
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
    /// The script returned just this value, with no other result fields.
    ScriptValue(Value),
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
pub(super) fn shown(tool: &str, arguments: &Value, view: &JobView) -> Vec<OutputPart> {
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
            // A script's lone `value` is the return itself. Don't reinterpret returned
            // strings as JSON, or mistake a console record for the return envelope.
            Part::Result(Value::Object(fields))
                if hints.script()
                    && fields.len() == 1
                    && let Some(value) = fields.get("value") =>
            {
                shown.push(OutputPart::ScriptValue(value.clone()));
            }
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

/// A whole JSON file can use the same outline as JSON on an output stream. Other
/// files stay source even if their text happens to parse as JSON.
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
        let language = hints.language(syntax);
        let syntax = match &language {
            Some(Language::File(name)) if name.to_ascii_lowercase().ends_with(".json") => {
                Syntax::Json
            }
            _ => syntax,
        };
        shown.push(match Written::of(text, syntax) {
            Written::Json(value) => OutputPart::Data(value),
            Written::Text(text) if syntax == Syntax::Markdown => {
                OutputPart::Markdown(text.to_owned())
            }
            Written::Text(text) => OutputPart::Text {
                text: text.to_owned(),
                language,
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

/// Start long arrays with a few examples, keeping the rest behind one disclosure.
pub fn array_shown(len: usize) -> usize {
    if len > 6 { 3 } else { len }
}

/// Follow one branch into the first record, preferring a nested collection over
/// a flat summary beside it. Leave the rest for the reader to open.
pub fn initial_branch<'a>(values: impl Iterator<Item = &'a Value>, depth: usize) -> Option<usize> {
    if depth >= 4 {
        return None;
    }
    let mut first = None;
    let compound = |v: &Value| v.is_object() || v.is_array();
    for (index, value) in values.enumerate() {
        let nested = match value {
            Value::Object(fields) if !fields.is_empty() => fields.values().any(compound),
            Value::Array(items) if !items.is_empty() => {
                items[..array_shown(items.len())].iter().any(compound)
            }
            _ => continue,
        };
        if nested {
            return Some(index);
        }
        if depth < 3 {
            first.get_or_insert(index);
        }
    }
    first
}

/// What the saved output field `field` of a call `hints` reads is written in.
pub fn field_language(hints: Hints<'_>, field: &FieldPointer) -> Option<Language> {
    hints.language(hints.field_syntax(field))
}

/// Each job's whole output belongs to the visit, from the first reader opening it
/// until the last closes it. The subscription, including its reconnect, lives in `T`.
pub struct OpenOutputs<T>(HashMap<JobId, (usize, T)>);

impl<T> Default for OpenOutputs<T> {
    fn default() -> Self {
        Self(HashMap::new())
    }
}

impl<T> OpenOutputs<T> {
    pub fn open(&mut self, job: JobId, follow: impl FnOnce() -> T) -> &T {
        let (readers, output) = self.0.entry(job).or_insert_with(|| (0, follow()));
        *readers += 1;
        output
    }

    pub fn close(&mut self, job: JobId) {
        let (readers, _) = self.0.get_mut(&job).expect("an open output");
        *readers -= 1;
        if *readers == 0 {
            self.0.remove(&job);
        }
    }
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

    #[test]
    fn readers_share_a_follow_until_the_last_one_closes() {
        use std::rc::Rc;

        let job = JobId::new(1).unwrap();
        let other = JobId::new(2).unwrap();
        let mut outputs = OpenOutputs::default();
        let first = Rc::downgrade(outputs.open(job, || Rc::new(1)));
        let second = outputs.open(job, || panic!("already following"));
        assert!(Rc::ptr_eq(second, &first.upgrade().unwrap()));
        let separate = Rc::downgrade(outputs.open(other, || Rc::new(2)));
        outputs.close(job);
        assert!(first.upgrade().is_some());
        outputs.close(job);
        assert!(first.upgrade().is_none());
        assert!(separate.upgrade().is_some());
        assert_eq!(**outputs.open(job, || Rc::new(3)), 3);
        drop(outputs);
        assert!(separate.upgrade().is_none());
    }

    #[test]
    fn a_pending_job_can_be_cancelled_but_an_unadmitted_call_cannot() {
        let mut job = crate::conversation::tests::job(1, 1, "call");
        job.state = JobState::Pending;
        job.timing = RunTiming::Unstarted;
        let row = ToolRow::job(&job, 0, true);
        assert_eq!(row.tool(), job.spec.tool);
        assert_eq!(row.arguments(), &job.spec.arguments);
        assert_eq!(row.cancellable(), Some(job.id));
        assert_eq!(row.note(), Some("Waiting for approval"));
        job.state = JobState::Cancelled;
        let row = ToolRow::job(&job, 0, false);
        assert_eq!(row.cancellable(), None);
        assert_eq!(row.note(), Some("Cancelled"));
        let call = ToolCall::new("c", "exec", json!({"command": "make"})).unwrap();
        let message = skyhook_display::session::RecordSeq::new(1).message();
        let queued = ToolRow::call(message, &call, None, None);
        assert_eq!(queued.tool(), call.name());
        assert_eq!(queued.arguments().as_object(), Some(call.arguments()));
        assert_eq!(queued.cancellable(), None);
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
        for value in [json!("[1,2]"), json!(["a", "b"]), json!({"value": null})] {
            let script = read(json!({"value": value}), None);
            assert_eq!(
                output("script", &json!({}), &script).0,
                [ScriptValue(value)]
            );
        }
        let script = read(
            json!({"value": null, "console": "{\"value\":1}", "failure": {"cause": "bad"}}),
            Some("failed"),
        );
        assert_eq!(
            output("script", &json!({}), &script).0,
            [
                Error("failed".into()),
                Data(json!({"value": null, "failure": {"cause": "bad"}})),
                Label("Console".into()),
                Data(json!({"value": 1})),
            ]
        );
        let text = r#"{ "items": [1, null] }"#;
        let file = |path: &str, content: &str| {
            let file = read(json!({"kind": "file", "content": content}), None);
            output("read", &json!({"path": path}), &file).0
        };
        assert_eq!(
            file("file.json", text),
            [
                Data(json!({"kind":"file"})),
                Label("File content".into()),
                Data(json!({"items": [1, null]})),
            ]
        );
        for (name, text) in [
            ("file.txt", text),
            ("file.js", text),
            ("file.json", r#"{"x":1,"x":2}"#),
        ] {
            assert_eq!(
                file(name, text)[2],
                Text {
                    text: text.into(),
                    language: Some(Language::File(name.into()))
                }
            );
        }
        for value in [json!(null), json!({}), json!({"a":null,"b":[false,0,[]]})] {
            assert_eq!(
                output("lookup", &json!({}), &read(value.clone(), None)).0,
                [Data(value)]
            );
        }
    }

    #[test]
    fn the_outline_opens_one_path_into_the_first_record() {
        let report = json!({"summary": {"ok": true}, "suites": [{"tests": [{"name":"a"}]}]});
        let fields = |v: &Value, depth| initial_branch(v.as_object().unwrap().values(), depth);
        let items = |v: &Value, depth| initial_branch(v.as_array().unwrap().iter(), depth);
        assert_eq!(fields(&report, 0), Some(1));
        let suites = &report["suites"];
        assert_eq!(items(suites, 1), Some(0));
        assert_eq!(fields(&suites[0], 2), Some(0));
        assert_eq!(items(&suites[0]["tests"], 3), None);
        assert_eq!(items(&json!([{}, 1, {"name":"a"}]), 1), Some(2));
    }
}
