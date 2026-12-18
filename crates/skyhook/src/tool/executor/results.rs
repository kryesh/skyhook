//! Collect job outcomes and present execution failures.

use super::*;

impl ToolExecutor {
    /// Collect `started`'s outcome; the result it reports is held for job
    /// `reader` as the wait for it decides, when a job reads it.
    pub(super) async fn collect_result(
        &self,
        started: StartedExecution,
        kind: InvocationKind,
        reader: Option<JobId>,
    ) -> Reported {
        let jobs = &self.shared.jobs;
        let (job, policy, produced) = match started {
            StartedExecution::Foreground(job, policy, produced) => (job, policy, produced),
            StartedExecution::Failed(job, error) => {
                let acknowledges = match jobs.wait_foreground(job, reader).await {
                    Ok((_, presented)) => presented,
                    Err(error) => return Err(job_error(error)).into(),
                };
                return Reported {
                    outcome: Err(error),
                    acknowledges,
                    schema: None,
                };
            }
            StartedExecution::Background(launched) => {
                let view = launched.metadata_view(self.diagnostic_viewer());
                return Ok(released(launched.id, view)).into();
            }
        };
        let (envelope, delivery) = match jobs.wait_foreground(job, reader).await {
            Ok(waited) => waited,
            Err(error) => return Err(job_error(error)).into(),
        };
        if matches!(kind, InvocationKind::Model) {
            if !envelope.state.is_terminal() {
                return Ok(released_call(job, &envelope)).into();
            }
            let view = match jobs.response(&envelope, self.diagnostic_viewer()).await {
                Ok(view) => view,
                Err(error) => return Err(error).into(),
            };
            return Reported {
                outcome: Ok(ExecutionResult {
                    job,
                    background: false,
                    is_error: envelope.state != JobState::Completed,
                    output: ToolOutput::new(view).with_images(envelope.images),
                }),
                acknowledges: delivery,
                schema: None,
            };
        }
        if !envelope.state.is_terminal() {
            let view = match kind {
                InvocationKind::Host => envelope.metadata_view(self.diagnostic_viewer()),
                _ => envelope.response_view(self.diagnostic_viewer(), None),
            };
            return Ok(released(job, view)).into();
        }
        let produced = produced.as_ref().map(|produced| produced as _);
        let result = match jobs.saved_result(&envelope, produced).await {
            Ok(result) => result,
            Err(error) => return Err(job_error(error)).into(),
        };
        let inspection = match policy {
            ToolResultPolicy::JobView(target) if envelope.state == JobState::Completed => {
                Some(target)
            }
            _ => None,
        };
        let schema = match (kind, inspection) {
            // Scripts read results whole. Pages and pending views have no result.
            (InvocationKind::Script, Some(target))
                if result
                    .as_ref()
                    .is_some_and(|output| output.value.get("result").is_some()) =>
            {
                jobs.output_schema(target).await.ok().flatten()
            }
            (InvocationKind::Script, None) => envelope.spec.output_schema.clone(),
            _ => None,
        };
        Reported {
            outcome: self.finished_result(envelope, result, kind, inspection.is_some()),
            acknowledges: delivery,
            schema,
        }
    }

    /// The invocation's state, not an inspected job's, determines is_error.
    fn finished_result(
        &self,
        envelope: skyhook_display::job::JobEnvelope,
        result: Option<ToolOutput>,
        kind: InvocationKind,
        inspection: bool,
    ) -> Result<ExecutionResult, ToolError> {
        let job = envelope.id;
        let is_error = envelope.state != JobState::Completed;
        if !matches!(kind, InvocationKind::Host) {
            let output = if inspection {
                let mut output = result.ok_or_else(|| {
                    ToolError::failed("job-output query completed without a response")
                })?;
                output.presented = output
                    .presented
                    .within(&skyhook_tools::output::FieldPointer::result());
                output
            } else {
                let (result, presented) = result
                    .map(|output| (output.value, output.presented))
                    .unzip();
                let view = envelope.response_view(self.diagnostic_viewer(), result);
                ToolOutput::new(view.into_value()).with_presented(presented.unwrap_or_default())
            };
            return Ok(ExecutionResult {
                job,
                background: false,
                is_error,
                output: output.with_images(envelope.images),
            });
        }
        let images = envelope.images;
        if !is_error {
            let output = result.unwrap_or_else(|| ToolOutput::new(Value::Null));
            Ok(ExecutionResult {
                job,
                background: false,
                is_error: false,
                output: output.with_images(images),
            })
        } else {
            let mut failure = envelope.diagnostic.map_or_else(
                || ToolError::failed(format!("job ended as {:?}", envelope.state)),
                |diagnostic| ToolError::from_diagnostic(diagnostic, None),
            );
            if let Some(output) = result {
                failure = failure.with_result(output.with_images(images));
            }
            Err(failure)
        }
    }
}

/// The model's call that let go of its unfinished job: moved by its turn, or released
/// because a child asked.
pub(super) fn released_call(
    job: JobId,
    envelope: &skyhook_display::job::JobEnvelope,
) -> ExecutionResult {
    let release = (envelope.moved).map_or(
        skyhook_display::job::Release::Asked,
        skyhook_display::job::Release::Moved,
    );
    released(job, envelope.released_view(release))
}

/// The handle returned for an unfinished job, whether launched or released.
fn released(job: JobId, view: skyhook_display::job::JobView) -> ExecutionResult {
    ExecutionResult {
        job,
        background: true,
        is_error: false,
        output: ToolOutput::new(view.into_value()),
    }
}

/// A call's outcome with the delivery it reports to the job's owner. Whoever
/// records the outcome acknowledges the delivery with that record, so a crash
/// before it commits leaves the delivery pending.
pub(crate) struct Reported {
    pub(crate) outcome: Result<ExecutionResult, ToolError>,
    pub(crate) acknowledges: Option<crate::job::Delivery>,
    /// The schema of the whole result a script receives, including inspections.
    pub(crate) schema: Option<Arc<Value>>,
}

impl From<Result<ExecutionResult, ToolError>> for Reported {
    fn from(outcome: Result<ExecutionResult, ToolError>) -> Self {
        Self {
            outcome,
            acknowledges: None,
            schema: None,
        }
    }
}

/// A started invocation. A background launch is answered with the job as it was
/// at launch, never its later state: its outcome reaches the owner as a
/// notification, which reading it here would consume.
pub(crate) enum StartedExecution {
    /// A job run in the foreground, by an invocation with this result policy, which
    /// reads the files its output is kept in on the target it ran on, when it ran
    /// on one.
    Foreground(
        JobId,
        ToolResultPolicy,
        Option<crate::job::output::TargetFiles>,
    ),
    Background(Box<skyhook_display::job::JobEnvelope>),
    /// A start that ended its job with this failure, which its call reports as
    /// that job's end.
    Failed(JobId, ToolError),
}

#[derive(Debug)]
pub struct ExecutionResult {
    pub job: JobId,
    pub background: bool,
    pub output: ToolOutput,
    pub(crate) is_error: bool,
}

/// Errors before a job can provide its own view still use the public response
/// contract. A missing ID means there is no inspectable job handle.
pub(crate) fn failure_response(
    error: ToolError,
    viewer: skyhook_tools::diagnostic::DiagnosticViewer<'_>,
) -> ToolOutput {
    let (diagnostic, output) = error.into_parts();
    let message = diagnostic.render_for(viewer);
    let (value, images) = output.map_or((None, Vec::new()), |output| {
        (Some(output.value), output.images)
    });
    let view = skyhook_display::job::JobView::failure(message, value, diagnostic.is_denial());
    ToolOutput::new(view.into_value()).with_images(images)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tool::ToolRegistryBuilder;
    use serde_json::json;
    use skyhook_display::job::JobSpec;

    async fn complete(runtime: &crate::tests::TestRuntime, job: JobId, value: serde_json::Value) {
        let outcome = crate::job::JobOutcome::Completed(ToolOutput::new(value).into());
        runtime.jobs.finish(job, outcome).await.unwrap();
    }

    #[tokio::test]
    async fn public_responses_preserve_payloads_and_distinguish_invocation_from_target_failures() {
        const PAYLOAD_BYTES: usize = crate::job::output::CONTENT_BYTES + 1;
        #[derive(serde::Deserialize, schemars::JsonSchema)]
        struct Args {
            #[serde(default)]
            fail: bool,
        }
        #[derive(serde::Serialize, schemars::JsonSchema)]
        struct Payload {
            text: String,
            nullable: Option<String>,
        }
        let runtime = crate::tests::TestRuntime::new().await;
        let partial = json!({"partial": null});
        let mut builder = ToolRegistryBuilder::default();
        builder
            .register::<Args>(
                "payload",
                "test payload",
                crate::tool::catalog::ToolOptions::default().result::<Payload>(),
                crate::tests::serving(|_, args: Args| async move {
                    if args.fail {
                        Err(ToolError::with_output(
                            "expected failure",
                            ToolOutput::new(json!({"partial": null})),
                        ))
                    } else {
                        Ok(Payload {
                            text: "x".repeat(PAYLOAD_BYTES),
                            nullable: None,
                        })
                    }
                }),
            )
            .unwrap();
        crate::tool::builtins::jobs::register(&mut builder, runtime.jobs.clone()).unwrap();
        let executor = runtime.executor(builder);
        for location in [
            ExecutionLocation::root(crate::tests::text(runtime.root.path())),
            ExecutionLocation::named("worker".parse().unwrap(), "/remote".into()),
        ] {
            let executor = executor.clone().with_location(location.clone());
            let call = |kind, tool: &'static str, args| {
                executor.execute_as(kind, runtime.agent.clone(), tool, args, None)
            };
            for kind in [InvocationKind::Script, InvocationKind::Model] {
                let response = call(kind, "payload", json!({})).await.unwrap();
                assert!(!response.is_error);
                let view = response.output.value;
                assert_eq!(view["result"].get("nullable"), Some(&Value::Null));
                let length = view["result"]["text"].as_str().unwrap().len();
                if matches!(kind, InvocationKind::Script) {
                    // Nothing more to read: the completed response needs no handle.
                    assert_eq!(length, PAYLOAD_BYTES);
                    assert_eq!(view.as_object().unwrap().len(), 1);
                } else {
                    assert!(view["id"].as_u64().unwrap() > 0);
                    assert_eq!(view["state"], "completed");
                    assert!(length < PAYLOAD_BYTES);
                }

                let failure = call(kind, "payload", json!({"fail":true})).await.unwrap();
                assert!(failure.is_error);
                let target = failure.job;
                let inspection = call(kind, "jobs", json!({"job":target})).await.unwrap();
                assert!(!inspection.is_error, "the inspection itself succeeded");
                let expected_error = runtime
                    .jobs
                    .snapshot(target)
                    .await
                    .unwrap()
                    .rendered_error(executor.diagnostic_viewer())
                    .unwrap();
                assert_eq!(
                    expected_error.contains("on session host"),
                    !location.is_root()
                );
                for response in [failure, inspection] {
                    let view = response.output.value;
                    assert_eq!(view["id"], target.get());
                    assert_eq!(view["state"], "failed");
                    assert_eq!(view["error"], expected_error);
                    assert_eq!(view["result"], partial);
                }
                let invalid = call(kind, "jobs", json!({"job":999999})).await.unwrap();
                assert!(
                    invalid.is_error,
                    "an invalid inspection is an invocation failure"
                );
            }
        }
        let missing = executor.execute_as(
            InvocationKind::Script,
            runtime.agent.clone(),
            "missing",
            json!({}),
            JobId::new(7).ok(),
        );
        let error = missing.await.unwrap_err();
        assert_eq!(
            error.diagnostic().cause,
            Cause::UnknownTool {
                tool: "missing".into()
            }
        );
        let response = failure_response(error, executor.diagnostic_viewer()).value;
        assert_eq!(
            response,
            json!({"state": "failed",
                   "error": "validate tool `missing` failed: unknown tool"})
        );
    }

    /// A background handle shows the job as launched, even when the job completed
    /// before the handle was collected: never a completed state without its result.
    #[tokio::test]
    async fn background_launches_report_the_job_as_launched() {
        let runtime = crate::tests::TestRuntime::new().await;
        let executor = runtime.executor(ToolRegistryBuilder::default());
        let spec = JobSpec {
            background: true,
            name: Some("fast-job".parse().unwrap()),
            ..crate::tests::job_spec("fast")
        };
        let job = runtime
            .jobs
            .test_running(&runtime.agent, spec)
            .await
            .into_test_id();
        let launched = Box::new(runtime.jobs.snapshot(job).await.unwrap());
        let payload = json!({"data": null});
        complete(&runtime, job, payload.clone()).await;
        let started = || StartedExecution::Background(launched.clone());
        let model = executor
            .collect_result(started(), InvocationKind::Model, None)
            .await;
        let script = (executor.collect_result(started(), InvocationKind::Script, None)).await;
        let (model, script) = (model.outcome.unwrap(), script.outcome.unwrap());
        assert_eq!(model.output.value, script.output.value);
        assert!(model.background && script.background);
        assert!(model.output.images.is_empty() && script.output.images.is_empty());
        let view = model.output.value;
        assert_eq!(view["state"], "running");
        assert_eq!(view["id"], job.get());
        assert_eq!(view["meta"]["tool"], "fast");
        assert_eq!(view["meta"]["name"], "fast-job");
        assert_eq!(view.get("result"), None);
        assert!(runtime.jobs.has_pending(&runtime.agent));
        assert_eq!(
            runtime.jobs.test_snapshot(job).await.unwrap().output,
            Some(payload)
        );
    }
}
