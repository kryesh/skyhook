//! How a job is presented: the envelope a front end reads, and the view a model and a
//! script read of it.
use super::*;
use crate::agent::QuestionOutput;
use skyhook_tools::{diagnostic::DiagnosticViewer, output::complete};

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct JobEnvelope {
    pub id: JobId,
    /// The agent whose job it is.
    pub agent: AgentId,
    pub spec: Arc<JobSpec>,
    pub invocation: Invocation,
    pub timing: RunTiming,
    pub state: JobState,
    /// The images its finished run returned.
    pub images: Vec<ImageRef>,
    /// What its finished run's result says of how it went.
    pub outcome: Option<Outcome>,
    /// Failure facts; every viewer renders them under its own capabilities.
    pub diagnostic: Option<Diagnostic>,
    /// Input or, failed or interrupted, a continue would restart it after it ends,
    /// as its journal says: once a cancellation of it is recorded, input alone
    /// does, which this leaves out. What this process alone holds of it, a live
    /// cancellation included, is no part of it.
    pub resumable: bool,
    /// What moved its call to the background, when its turn did.
    pub moved: Option<MoveTrigger>,
}

/// A live row's state and, separately, what the job is waiting for. Recorded
/// notifications always say their own state, never what is being asked now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct JobStatus {
    pub state: JobState,
    pub waiting: Option<Waiting>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Waiting {
    Approval,
    Answers(usize),
    Input,
}

impl JobStatus {
    /// A call with no admitted job, before or after its result arrives.
    pub fn call(result: Option<&crate::provider::protocol::ToolResult>) -> Self {
        let state = match result {
            None => JobState::Queued,
            Some(result) if result.is_error => JobState::Failed,
            Some(_) => JobState::Completed,
        };
        Self {
            state,
            waiting: None,
        }
    }

    pub fn label(self) -> &'static str {
        match self.waiting {
            Some(Waiting::Approval) => "Waiting for approval",
            Some(Waiting::Answers(1)) => "Waiting for an answer",
            Some(Waiting::Answers(_)) => "Waiting for answers",
            Some(Waiting::Input) | None => self.state.word(),
        }
    }
}

impl JobEnvelope {
    /// Whether this invocation has started and not yet ended, even through a
    /// return to Pending for approval on restart.
    pub fn running(&self) -> bool {
        matches!(self.timing, RunTiming::Since(_))
    }

    /// Read work left open when the session stopped as interrupted at `at`.
    pub fn stop(&mut self, at: i64) -> bool {
        if self.state.is_terminal() {
            return false;
        }
        self.state = JobState::Interrupted;
        self.timing = self.timing.after(self.state, at);
        true
    }

    pub fn status(&self, approving: bool) -> JobStatus {
        let waiting = match self.state {
            state if state.is_terminal() => None,
            _ if approving => Some(Waiting::Approval),
            JobState::Running | JobState::WaitingInput if self.spec.role == JobRole::Question => {
                let questions = self
                    .spec
                    .arguments
                    .get("questions")
                    .and_then(Value::as_array);
                Some(Waiting::Answers(questions.map_or(1, Vec::len)))
            }
            JobState::WaitingInput => Some(Waiting::Input),
            _ => None,
        };
        JobStatus {
            state: self.state,
            waiting,
        }
    }
}

/// The single public wire contract for both model and JavaScript job responses.
/// Payload JSON is opaque; only these owned presentation groups are constructed.
///
/// Every absent optional is omitted rather than null, across every group. A
/// completed response with nothing more to read or resume omits `id` and `state`
#[serde_with::skip_serializing_none]
#[derive(Clone, Debug, Default, Deserialize, Serialize, JsonSchema, PartialEq)]
#[schemars(transform = documented)]
pub struct JobView {
    /// None when the call settled before a job was published, or completed with
    /// nothing more to read or resume
    pub id: Option<JobId>,
    #[schemars(transform = settled)]
    pub state: Option<JobState>,
    /// Precedes the result, so a reader learns what was left out before reading it
    #[schemars(transform = complete)]
    pub presentation: Option<Presentation>,
    /// A present `null` is a real result, distinct from no result
    #[serde(default, deserialize_with = "present")]
    pub result: Option<Value>,
    #[schemars(transform = complete)]
    pub error: Option<String>,
    pub meta: Option<JobMetadata>,
}

fn present<'de, D: serde::Deserializer<'de>>(value: D) -> Result<Option<Value>, D::Error> {
    Value::deserialize(value).map(Some)
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum JobOwner {
    Root,
    #[serde(untagged)]
    Agent(JobId),
}

/// Launch facts the viewer does not already know: `parent`, `target` and
/// `workspace` only when they differ from the viewing agent's own
#[serde_with::skip_serializing_none]
#[derive(Clone, Debug, Default, Deserialize, Serialize, JsonSchema, PartialEq)]
pub struct JobMetadata {
    /// In listings, the owning agent when it isn't the caller.
    pub owner: Option<JobOwner>,
    pub parent: Option<JobId>,
    pub tool: Option<String>,
    #[schemars(with = "String")]
    pub name: Option<JobName>,
    pub target: Option<String>,
    /// Display metadata; execution keeps its native PathBuf in JobEnvelope
    pub workspace: Option<String>,
    pub code: Option<crate::tool::DenialCode>,
}

#[serde_with::skip_serializing_none]
#[derive(Clone, Debug, Default, Deserialize, Serialize, JsonSchema, PartialEq)]
pub struct Presentation {
    pub preview: Option<output::OutputPreview>,
    /// The whole result's type, with counts, when samples leave parts out
    pub shape: Option<Value>,
    #[schemars(transform = skyhook_tools::schema::Absence::List)]
    pub truncated: Option<Vec<output::OutputTruncation>>,
    /// Captures a presented result does not already show in full
    #[schemars(transform = skyhook_tools::schema::Absence::List)]
    pub captures: Option<Vec<output::CaptureDescriptor>>,
    /// A waiting child agent returns a question batch rather than a result
    #[schemars(transform = complete)]
    pub question: Option<QuestionOutput>,
    // The schema keeps the plain string the system prompt's JobView type shows.
    #[schemars(with = "String")]
    pub notice: Option<Notice>,
}

#[derive(Clone, Copy, Debug, Serialize, PartialEq, Eq, NamedEnum)]
pub enum Notice {
    #[serde(rename = "Output incomplete; captured fields remain readable with jobs({job, field}).")]
    OutputIncomplete,
    #[serde(
        rename = "The session restarted while this child agent ran; it is retained under this job ID and resumes when the session continues or when you send it input, and its result then arrives as a job event."
    )]
    ChildReleased,
    #[serde(
        rename = "This child agent asked a question, so it continues in the background under this job ID: its replies and question arrive as job events, and so does its result once you answer."
    )]
    ChildAsked,
    #[serde(
        rename = "A child agent this script started asked a question, so the script continues in the background under this job ID: the child's replies and question arrive as job events, and so does the script's result."
    )]
    ScriptChildAsked,
    #[serde(
        rename = "This call ran past 30 seconds while events arrived for you, so it continues in the background under this job ID: jobs({job}) reads its output so far, and its result arrives as a job event."
    )]
    MovedOnEvent,
    #[serde(
        rename = "This call ran for 3 minutes, so it continues in the background under this job ID: jobs({job}) reads its output so far, and its result arrives as a job event."
    )]
    MovedAtLimit,
}

impl Presentation {
    pub fn truncated(&self) -> &[output::OutputTruncation] {
        self.truncated.as_deref().unwrap_or_default()
    }

    pub fn captures(&self) -> &[output::CaptureDescriptor] {
        self.captures.as_deref().unwrap_or_default()
    }

    pub fn questions(&self) -> &[crate::agent::Question] {
        self.question.as_ref().map_or(&[], |batch| &batch.questions)
    }

    pub(crate) fn into_option(self) -> Option<Self> {
        (self != Self::default()).then_some(self)
    }
}

impl JobMetadata {
    fn into_option(self) -> Option<Self> {
        (self != Self::default()).then_some(self)
    }
}

/// A policy denial is marked so callers can branch without parsing the message.
fn denial_code(denied: bool) -> Option<crate::tool::DenialCode> {
    denied.then_some(crate::tool::DenialCode::PermissionDenied)
}

/// Whether a view answers the viewer's own foreground call, which already names
/// the tool and job, or shows a job from elsewhere: a background handle, a
/// listing, an inspection or an event.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ViewKind {
    Response,
    Inspection,
}

/// What moved a model's blocked foreground call to the background before its job ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum MoveTrigger {
    /// Something arrived for its agent once the call had run long enough to give way.
    Event,
    /// It ran as long as a foreground call may.
    Limit,
}

/// Why the model's own foreground call let go of its unfinished job.
#[derive(Clone, Copy)]
pub enum Release {
    /// Its child asked, or a script's child did; the job runs on.
    Asked,
    /// It ran long enough that its agent's turn moved it on; the job runs on.
    Moved(MoveTrigger),
    /// A restart interrupted it while its child ran: the restart journals the
    /// interrupt in the same commit as the release, so the job ends interrupted.
    Restarted,
}

impl JobView {
    /// What an absent `state` stands for.
    const SETTLED: JobState = JobState::Completed;

    pub fn state(&self) -> JobState {
        self.state.unwrap_or(Self::SETTLED)
    }

    pub fn tool(&self) -> Option<&str> {
        self.meta.as_ref().and_then(|meta| meta.tool.as_deref())
    }

    pub fn failure(message: String, output: Option<Value>, denied: bool) -> Self {
        Self {
            id: None,
            state: Some(JobState::Failed),
            result: output,
            error: Some(message),
            meta: JobMetadata {
                code: denial_code(denied),
                ..JobMetadata::default()
            }
            .into_option(),
            presentation: None,
        }
    }

    pub fn into_value(mut self) -> Value {
        // Leave a null in the result's place so serde still determines field order
        // and omission without rebuilding the payload.
        let result = self.result.as_mut().map(Value::take);
        let mut view = serde_json::to_value(self).expect("job view serializes");
        if let Some(result) = result {
            *view.get_mut("result").expect("present result serializes") = result;
        }
        view
    }
}

impl JobEnvelope {
    /// Why it failed, as its agent sees it: holding `capabilities`, when known, which
    /// name targets only to an agent that may use them.
    pub fn error_text(
        &self,
        capabilities: Option<&crate::tool::policy::CapabilitySet>,
    ) -> Option<String> {
        let targets = capabilities.map_or(
            skyhook_tools::diagnostic::TargetView::Hidden,
            crate::tool::policy::CapabilitySet::target_view,
        );
        Some(self.diagnostic.as_ref()?.render(targets))
    }

    /// Failed or interrupted, and something can restart it.
    pub fn retryable(&self) -> bool {
        matches!(self.state, JobState::Failed | JobState::Interrupted) && self.resumable
    }

    pub fn rendered_error<'a>(&self, viewer: impl Into<DiagnosticViewer<'a>>) -> Option<String> {
        let viewer = viewer.into();
        self.diagnostic
            .as_ref()
            .map(|diagnostic| diagnostic.render_for(viewer))
    }

    /// The viewer's own foreground call with its saved `result`: launch
    /// metadata only on failure.
    pub fn response_view<'a>(
        &self,
        viewer: impl Into<DiagnosticViewer<'a>>,
        result: Option<Value>,
    ) -> JobView {
        self.view(
            viewer.into(),
            ViewKind::Response,
            result,
            Presentation::default(),
        )
    }

    /// The model's own foreground call that let go of its unfinished job, which
    /// reports through delivery from then on, as `release` leaves it: a child that
    /// asked, or a script whose child did, says so. A release is not the job's
    /// outcome, so it presents no failure.
    pub fn released_view(&self, release: Release) -> JobView {
        let (state, notice) = match release {
            Release::Asked => {
                let notice = match self.spec.role {
                    JobRole::Script => Some(Notice::ScriptChildAsked),
                    _ => (self.state == JobState::WaitingInput).then_some(Notice::ChildAsked),
                };
                (self.state.presented(), notice)
            }
            Release::Restarted => (JobState::Interrupted, Some(Notice::ChildReleased)),
            Release::Moved(trigger) => {
                let notice = match trigger {
                    MoveTrigger::Event => Notice::MovedOnEvent,
                    MoveTrigger::Limit => Notice::MovedAtLimit,
                };
                (self.state.presented(), Some(notice))
            }
        };
        JobView {
            id: Some(self.id),
            state: Some(state),
            presentation: Presentation {
                notice,
                ..Presentation::default()
            }
            .into_option(),
            ..JobView::default()
        }
    }

    /// Background handles, listings and inspection always retain launch metadata.
    pub fn metadata_view<'a>(&self, viewer: impl Into<DiagnosticViewer<'a>>) -> JobView {
        let viewer = viewer.into();
        self.view(viewer, ViewKind::Inspection, None, Presentation::default())
    }

    pub fn view(
        &self,
        viewer: DiagnosticViewer<'_>,
        kind: ViewKind,
        result: Option<Value>,
        presentation: Presentation,
    ) -> JobView {
        let error = self.rendered_error(viewer);
        let failed =
            error.is_some() || (self.state.is_terminal() && self.state != JobState::Completed);
        let presentation = presentation.into_option();
        let settled = kind == ViewKind::Response
            && !failed
            && self.state == JobState::Completed
            && !self.resumable
            && presentation.is_none();
        let inspection = kind == ViewKind::Inspection;
        let own = viewer.location();
        let named = viewer.targets() == skyhook_tools::diagnostic::TargetView::Named;
        let target = (named.then_some(&self.spec.location.target))
            .filter(|_| own.is_none_or(|own| own.target != self.spec.location.target));
        let workspace = (own.is_none_or(|own| own.workspace != self.spec.location.workspace))
            .then(|| self.spec.location.workspace.to_string());
        let meta = (inspection || failed).then(|| JobMetadata {
            owner: None,
            parent: self
                .spec
                .parent
                .filter(|_| inspection && self.spec.origin.is_none()),
            tool: inspection.then(|| self.spec.tool.clone()),
            name: self.spec.name.clone().filter(|_| inspection),
            target: target.map(ToString::to_string),
            workspace,
            code: denial_code(self.diagnostic.as_ref().is_some_and(Diagnostic::is_denial)),
        });
        JobView {
            id: (!settled).then_some(self.id),
            state: (!settled).then_some(self.state.presented()),
            result,
            error,
            meta: meta.and_then(JobMetadata::into_option),
            presentation,
        }
    }
}

/// The prompt spells the envelope out: result types name it.
fn documented(schema: &mut schemars::Schema) {
    let name = <JobView as JsonSchema>::schema_name();
    schema.insert(crate::tool::DOCUMENTED.into(), name.into());
}

fn settled(schema: &mut schemars::Schema) {
    let state = JobView::SETTLED.as_str();
    schema.insert(skyhook_tools::schema::ABSENT.into(), state.into());
}

/// Jobs as a listing shows them: the newest, and how many older ones it leaves out
#[serde_with::skip_serializing_none]
#[derive(Debug, Serialize, JsonSchema)]
pub struct JobListing {
    pub jobs: Vec<JobView>,
    #[schemars(transform = skyhook_tools::schema::Absence::Zero)]
    pub older: Option<std::num::NonZeroUsize>,
}

/// The schemas of one job view and of a listing of them, as results declare them.
pub struct JobViewSchemas {
    pub view: Arc<Value>,
    pub listing: Arc<Value>,
}

pub static JOB_VIEW_SCHEMAS: std::sync::LazyLock<JobViewSchemas> = std::sync::LazyLock::new(|| {
    use skyhook_tools::schema::shared_result_schema;
    JobViewSchemas {
        view: shared_result_schema::<JobView>(),
        listing: shared_result_schema::<JobListing>(),
    }
});

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tool::policy::CapabilitySet;
    use skyhook_tools::output::FieldPointer;

    #[test]
    fn waiting_explains_the_job_without_changing_its_state() {
        let mut job = envelope();
        job.state = JobState::Pending;
        let status = job.status(true);
        assert_eq!(status.state, JobState::Pending);
        assert_eq!(status.label(), "Waiting for approval");
        assert_eq!(job.status(false).label(), "Pending");
        job.state = JobState::Running;
        let spec = Arc::make_mut(&mut job.spec);
        spec.role = JobRole::Question;
        spec.arguments = serde_json::json!({"questions": [{}, {}]});
        assert_eq!(job.status(false).state, JobState::Running);
        assert_eq!(job.status(false).label(), "Waiting for answers");
        job.state = JobState::Completed;
        assert_eq!(job.status(true).label(), "Completed");
    }

    fn envelope() -> JobEnvelope {
        JobEnvelope {
            id: JobId::new(1).unwrap(),
            agent: AgentId::root(crate::identity::SessionId::from_bytes([1; 16])),
            spec: Arc::new(JobSpec {
                arguments: Value::Null,
                location: ExecutionLocation::root("/work".into()),
                ..crate::job::tests::spec("fixture")
            }),
            invocation: Invocation::default(),
            timing: RunTiming::Unstarted,
            state: JobState::Completed,
            images: Vec::new(),
            diagnostic: None,
            resumable: false,
            moved: None,
            outcome: None,
        }
    }

    /// A view with every part a replayed job event can carry, including each
    /// untagged preview, line and truncation shape.
    fn presented() -> JobView {
        let field = |field: &str| field.parse::<FieldPointer>().unwrap();
        let page = JobView {
            id: JobId::new(2).ok(),
            state: Some(JobState::Completed),
            result: Some(serde_json::json!("line")),
            error: None,
            meta: None,
            presentation: None,
        };
        JobView {
            id: JobId::new(2).ok(),
            state: Some(JobState::Failed),
            result: None,
            error: Some("denied".into()),
            meta: Some(JobMetadata {
                owner: Some(JobOwner::Root),
                parent: JobId::new(1).ok(),
                tool: Some("read".into()),
                name: Some("reader".parse().unwrap()),
                target: Some("build".into()),
                workspace: Some("/srv".into()),
                code: Some(crate::tool::DenialCode::PermissionDenied),
            }),
            presentation: Some(Presentation {
                preview: Some(output::OutputPreview::Lines(output::LinePage {
                    field: Some(FieldPointer::result()),
                    start: None,
                    offset: None,
                    lines: output::PageLines::Numbered(vec![output::NumberedLine {
                        line: 3,
                        text: "line".into(),
                    }]),
                    total_lines: Some(1),
                    next_start: None,
                    next_offset: None,
                })),
                shape: Some(serde_json::json!({"items": [3, "integer"]})),
                truncated: Some(vec![
                    output::OutputTruncation::Elements {
                        field: field("/result/items"),
                        shown: 1,
                        total_elements: 3,
                        kept: None,
                    },
                    output::OutputTruncation::Text {
                        field: field("/result/content"),
                        total_lines: 9,
                        next_start: 4,
                        next_offset: None,
                    },
                    output::OutputTruncation::TextGap {
                        field: field("/result/stdout"),
                        total_lines: 9,
                        next_start: 4,
                        tail_start: 8,
                    },
                ]),
                captures: Some(vec![output::CaptureDescriptor {
                    field: field("/result/stdout"),
                    complete: true,
                    output: Some(Box::new(page)),
                }]),
                question: None,
                notice: Some(Notice::OutputIncomplete),
            }),
        }
    }

    #[test]
    fn views_omit_absent_fields_and_empty_lists_but_keep_a_null_result() {
        let capabilities = CapabilitySet::default();
        let validator = jsonschema::validator_for(&JOB_VIEW_SCHEMAS.view).unwrap();
        let payload = serde_json::json!({
            "nested": null, "array": [null], "presentation": {"preview": null},
            "a/b~\"": " \t🦀\n\\\"\u{0} ",
        });
        let job = envelope();
        let view = job
            .response_view(&capabilities, Some(payload.clone()))
            .into_value();
        assert_eq!(view, serde_json::json!({"result":payload}));
        let full = job.metadata_view(&capabilities).into_value();
        assert_eq!(
            full["meta"],
            serde_json::json!({"tool":"fixture", "workspace":"/work"})
        );
        let null = envelope().response_view(&capabilities, Some(Value::Null));
        let missing = envelope().metadata_view(&capabilities);
        let noticed = JobView {
            presentation: Some(Presentation {
                notice: Some(Notice::OutputIncomplete),
                ..Presentation::default()
            }),
            ..missing.clone()
        };
        assert_eq!(
            noticed.clone().into_value()["presentation"],
            serde_json::json!({"notice":Notice::OutputIncomplete.as_str()})
        );
        assert_eq!(null.clone().into_value().get("result"), Some(&Value::Null));
        assert_eq!(missing.clone().into_value().get("result"), None);
        // A failure before admission has no job to name.
        let failure = JobView::failure("denied".into(), Some(Value::Null), true);
        assert_eq!(failure.clone().into_value().get("id"), None);
        assert_eq!(
            failure.clone().into_value().get("result"),
            Some(&Value::Null)
        );
        let with_result = JobView {
            result: Some(payload),
            ..presented()
        };
        for view in [null, missing, noticed, presented(), failure, with_result] {
            let value = view.clone().into_value();
            assert_eq!(
                serde_json::to_vec(&value).unwrap(),
                serde_json::to_vec(&view).unwrap()
            );
            assert!(validator.is_valid(&value), "{value}");
            assert_eq!(serde_json::from_value::<JobView>(value).unwrap(), view);
        }
    }

    /// An agent's views omit what it already knows: its own call's tool and name,
    /// its own parent, target and workspace, and a completed response's handle.
    #[test]
    fn agent_views_show_only_launch_facts_that_differ_from_the_viewer() {
        let capabilities = CapabilitySet::default();
        let own = ExecutionLocation::root("/work".into());
        let viewer = DiagnosticViewer::new(capabilities.target_view(), &own);
        let mut job = envelope();
        let spec = Arc::make_mut(&mut job.spec);
        spec.parent = JobId::new(9).ok();
        spec.name = Some("reader".parse().unwrap());
        spec.origin = Some(crate::session::ModelCallOrigin {
            message: 1.into(),
            call_id: "call".into(),
        });
        assert_eq!(
            job.metadata_view(viewer).meta,
            Some(JobMetadata {
                tool: Some("fixture".into()),
                name: Some("reader".parse().unwrap()),
                ..JobMetadata::default()
            })
        );
        let spec = Arc::make_mut(&mut job.spec);
        spec.origin = None;
        spec.location.workspace = "/elsewhere".into();
        let meta = job.metadata_view(viewer).meta.unwrap();
        assert_eq!(
            (meta.parent, meta.workspace.as_deref()),
            (JobId::new(9).ok(), Some("/elsewhere"))
        );
        job.state = JobState::Failed;
        job.diagnostic =
            Some(skyhook_tools::error::OperationError::<()>::denied("no").diagnostic());
        assert_eq!(
            job.response_view(viewer, Some(Value::Null)).meta,
            Some(JobMetadata {
                workspace: Some("/elsewhere".into()),
                code: Some(crate::tool::DenialCode::PermissionDenied),
                ..JobMetadata::default()
            })
        );
        // A completed job that input resumes keeps the handle a follow-up needs.
        let mut resumable = envelope();
        resumable.resumable = true;
        let view = resumable.response_view(viewer, None);
        assert_eq!(
            (view.id, view.state),
            (Some(resumable.id), Some(JobState::Completed))
        );
    }

    #[test]
    fn a_waiting_job_presents_its_question_batch_in_place_of_a_result() {
        for (schema, listed) in [
            (&JOB_VIEW_SCHEMAS.view, false),
            (&JOB_VIEW_SCHEMAS.listing, true),
        ] {
            assert!(
                schema["$defs"]["QuestionOutput"]["properties"]
                    .get("questions")
                    .is_some()
            );
            let mut job = envelope();
            job.state = JobState::WaitingInput;
            let presentation = Presentation {
                question: Some(QuestionOutput {
                    questions: vec![crate::agent::tests::question("choice")],
                }),
                ..Presentation::default()
            };
            let capabilities = CapabilitySet::default();
            let job = job.view(
                (&capabilities).into(),
                ViewKind::Inspection,
                None,
                presentation,
            );
            let job = job.into_value();
            assert_eq!(
                job["presentation"]["question"]["questions"][0]["header"],
                "choice"
            );
            let value = if listed {
                serde_json::json!({ "jobs": [job], "older": 1 })
            } else {
                job
            };
            assert!(jsonschema::is_valid(schema, &value));
        }
    }
}
