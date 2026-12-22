use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::Value;

use crate::tool::catalog::{Admitted, Invocation, RegistryError, ToolOptions};
use crate::{
    job::{
        JobError, JobFilter, JobManager,
        output::{DEFAULT_LIMIT, MAX_CONTEXT, OutputArgs, OutputOptions, PageLimit, Selectors},
    },
    tool::{ToolContext, ToolError, ToolOutput, ToolRegistryBuilder},
};
use skyhook_base::failure::{Effects, Operation, Subject};
use skyhook_base::job::JobId;
use skyhook_display::identity::AgentId;
use skyhook_display::job::{JobListing, JobName, JobOwner, output::PageUnit};
use skyhook_tools::{diagnostic::PartialContext, error::AdmissionError, output::FieldPointer};

pub(crate) fn register(
    builder: &mut ToolRegistryBuilder,
    jobs: JobManager,
) -> Result<(), RegistryError> {
    let admitted = jobs.clone();
    builder.register(
        "jobs",
        "List jobs (default: yours, active), excluding this call and its containing script. `older` counts earlier matches. With `job`, return its JobView immediately, not another wrapper. Whole reads attach saved images; field reads return a page in preview. Use `wait` for background completion",
        ToolOptions::default().result::<JobListing>(),
        move |args: JobsArgs| {
            let (jobs, schemas) = (admitted.clone(), &skyhook_display::job::JOB_VIEW_SCHEMAS);
            let (schema, invocation) = match JobsRequest::try_from(args)? {
                JobsRequest::List(args) => {
                    (&schemas.listing, Invocation::new(move |context| list(jobs, context, args)))
                }
                JobsRequest::Output(args) => (&schemas.view, Invocation::job_view(args.job, move |context| async move {
                    let job = args.job;
                    let read = PartialContext::new(Operation::Read, Subject::Job(job));
                    let presented = jobs.present_output_with(
                        args,
                        context.cancellation_token(),
                        context.diagnostic_viewer(),
                        OutputOptions::Model {
                            reader: Some(context.job()),
                            fit: context.fit(),
                            reach: context.reach(),
                        },
                    );
                    let presented = presented.await.map_err(|error| error.or(read))?;
                    context.read(presented.acknowledges).await;
                    Ok(presented)
                })),
            };
            Ok(Admitted::host(invocation).with_result_schema(schema.clone()))
        },
    )?;
    builder.register(
        "control",
        "Send input to a job or cancel it. Pass its numeric job ID or the name of one of your installed child agents, including a finished child",
        ToolOptions::default(),
        move |args: ControlArgs| {
            let (job, action) = args.split()?;
            let jobs = jobs.clone();
            Ok(Admitted::host(Invocation::unit(move |context| async move {
                let job = match job {
                    ControlJob::Id(id) => id,
                    ControlJob::Name(name) => jobs.named_child(context.agent(), name).map_err(|error| {
                        ToolError::from(error)
                            .operation(Operation::Lookup, Subject::argument(["job"]))
                            .effects(Effects::NotStarted)
                    })?,
                };
                match action {
                    Control::Send(value) => jobs.send(job, value).await
                        .map_err(|error| job_failure(error, Operation::Send, job)),
                    Control::Cancel => jobs.cancel(job).await
                        .map(drop)
                        .map_err(|error| job_failure(error, Operation::Terminate, job)),
                }
            })))
        },
    )?;
    Ok(())
}

/// Convert at the host job boundary, before opaque persistence failures can
/// expose stored input or be mistaken for a rejected, unstarted mutation.
fn job_failure(error: JobError, operation: Operation, job: JobId) -> ToolError {
    let not_started = matches!(
        &error,
        JobError::Unknown(_)
            | JobError::InputUnavailable { .. }
            | JobError::InputUnsupported(_)
            | JobError::InputClosed(_)
    );
    let error = ToolError::from(error).operation(operation, Subject::Job(job));
    if not_started {
        error.effects(Effects::NotStarted)
    } else {
        error
    }
}

async fn list(
    jobs: JobManager,
    context: ToolContext,
    args: ListArgs,
) -> Result<ToolOutput, ToolError> {
    let owner = match args.owner {
        None => Some(context.agent().clone()),
        Some(Scope::Session) => None,
        Some(Scope::Owner(JobOwner::Root)) => Some(AgentId::root(context.agent().session())),
        Some(Scope::Owner(JobOwner::Agent(id))) => {
            Some(jobs.child_agent(id).await.ok_or_else(|| {
                ToolError::invalid_arguments(format!("job {id} has no installed agent"))
                    .operation(Operation::Lookup, Subject::argument(["owner"]))
            })?)
        }
    };
    let current = jobs
        .snapshot(context.job())
        .await
        .map_err(|error| job_failure(error, Operation::Inspect, context.job()))?;
    let containing_script = if let Some(parent) = current.spec.parent {
        let parent = jobs
            .snapshot(parent)
            .await
            .map_err(|error| job_failure(error, Operation::Inspect, parent))?;
        (parent.spec.role == skyhook_display::job::JobRole::Script).then_some(parent.id)
    } else {
        None
    };
    let filter = JobFilter {
        owner,
        tool: args.tool,
        before: args.before,
        except: std::iter::once(context.job())
            .chain(containing_script)
            .collect(),
    };
    let limit = crate::job::output::count(args.limit);
    let (listed, older) = if args.all {
        jobs.newest(filter, limit)
            .await
            .map_err(|error| job_failure(error, Operation::Inspect, context.job()))?
    } else {
        jobs.newest_active(&filter, limit)
    };
    let listing = JobListing {
        jobs: jobs.listing_views(&listed, context.agent(), context.diagnostic_viewer()),
        older: std::num::NonZeroUsize::new(older),
    };
    let listing = serde_json::to_value(listing).expect("a job listing serializes");
    // Bounded by its limit, a listing is a presentation already.
    let presented = skyhook_tools::output::Presented::presentation(FieldPointer::result());
    Ok(ToolOutput::new(listing).with_presented(presented))
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct JobsArgs {
    job: Option<JobId>,
    /// Listing only: include finished jobs
    #[serde(default)]
    all: bool,
    /// Listing only: agent job ID, `root` or `session` (all agents); default: this agent. Includes script calls
    owner: Option<Scope>,
    /// Listing only: exact tool name
    tool: Option<String>,
    /// Listing only: IDs below this one; use the first listed ID for older jobs
    before: Option<JobId>,
    /// JSON Pointer in saved output, e.g. /result/stdout. Reuse `field` from a capture or truncation
    field: Option<FieldPointer>,
    /// One-based first line of text, or element, member or query match of JSON; use returned next_start to continue
    #[schemars(range(min = 1), extend("default" = 1))]
    start: Option<usize>,
    /// Required with start > 1 on a JSON field
    unit: Option<PageUnit>,
    /// Maximum returned lines (including match context), values or query matches; without job, the newest jobs listed
    #[schemars(extend("default" = DEFAULT_LIMIT))]
    limit: Option<PageLimit>,
    /// Case-sensitive regex keeping the lines of text, or the elements and members of JSON whose compact JSON matches; use (?i) for case-insensitive matching
    pattern: Option<String>,
    /// Text fields: surrounding lines per pattern match
    #[schemars(range(min = 0, max = MAX_CONTEXT), extend("default" = 0))]
    context: Option<usize>,
    /// Text fields: zero-based UTF-8 byte offset within the starting line; use returned next_offset to continue
    #[schemars(range(min = 0), extend("default" = 0))]
    offset: Option<usize>,
    /// JSONPath (RFC 9535) query over a JSON field, with `$` as the field, e.g. $[?search(@.name, '^api') && @.phase == 'Failed']; returns matches with their pointers. Numeric comparisons use double precision
    query: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum Scope {
    Session,
    #[serde(untagged)]
    Owner(JobOwner),
}

struct ListArgs {
    all: bool,
    owner: Option<Scope>,
    tool: Option<String>,
    before: Option<JobId>,
    limit: PageLimit,
}

enum JobsRequest {
    List(ListArgs),
    Output(OutputArgs),
}

impl TryFrom<JobsArgs> for JobsRequest {
    type Error = AdmissionError;

    fn try_from(args: JobsArgs) -> Result<Self, Self::Error> {
        let JobsArgs {
            job,
            all,
            owner,
            tool,
            before,
            field,
            start,
            unit,
            limit,
            pattern,
            context,
            offset,
            query,
        } = args;
        match job {
            Some(_) if all || owner.is_some() || tool.is_some() || before.is_some() => {
                Err(AdmissionError::invalid_arguments(
                    "all, owner, tool and before list jobs; omit them with job",
                ))
            }
            Some(job) => Ok(Self::Output(OutputArgs {
                job,
                field,
                start,
                unit,
                limit,
                pattern,
                context,
                offset,
                query,
                byte: None,
            })),
            None if field.is_some()
                || unit.is_some()
                || pattern.is_some()
                || query.is_some()
                || (Selectors {
                    start,
                    offset,
                    context,
                })
                .is_set() =>
            {
                Err(AdmissionError::invalid_arguments(
                    "field, start, unit, offset, pattern, context and query read a job's output; pass job",
                ))
            }
            None => Ok(Self::List(ListArgs {
                all,
                owner,
                tool,
                before,
                limit: limit.unwrap_or(DEFAULT_LIMIT),
            })),
        }
    }
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct ControlArgs {
    job: ControlJob,
    /// JSON input
    send: Option<Value>,
    /// Cancel the job and its descendants
    #[serde(default)]
    cancel: bool,
}

#[derive(Deserialize, JsonSchema)]
#[serde(untagged)]
enum ControlJob {
    Id(JobId),
    Name(JobName),
}

enum Control {
    Send(Value),
    Cancel,
}

impl ControlArgs {
    fn split(self) -> Result<(ControlJob, Control), AdmissionError> {
        match (self.send, self.cancel) {
            (Some(value), false) => Ok((self.job, Control::Send(value))),
            (None, true) => Ok((self.job, Control::Cancel)),
            (Some(_), true) => Err(AdmissionError::invalid_arguments(
                "send and cancel are alternatives; pass one",
            )),
            (None, false) => Err(AdmissionError::invalid_arguments("pass send or cancel")),
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::{
        job::JobOutcome,
        tests::{TestRuntime, tool_executor},
        tool::{ToolOutput, ToolRegistryBuilder},
    };
    use skyhook_display::job::JobRole;
    use skyhook_display::job::JobSpec;
    use skyhook_tools::diagnostic::Cause;

    fn ids(listing: &Value) -> Vec<Value> {
        let jobs = listing["jobs"].as_array().unwrap();
        jobs.iter().map(|job| job["id"].clone()).collect()
    }

    #[test]
    fn job_arguments_select_listing_or_output_but_never_mix_them() {
        let request = |value: Value| {
            serde_json::from_value::<JobsArgs>(value)
                .map_err(AdmissionError::invalid_arguments)
                .and_then(JobsRequest::try_from)
        };
        assert!(matches!(
            request(json!({})),
            Ok(JobsRequest::List(ListArgs {
                all: false,
                limit: DEFAULT_LIMIT,
                ..
            }))
        ));
        // Selectors restating their defaults are a listing's, as schema-filling models send them.
        let listing = json!({"all":true, "limit":5, "start":1, "offset":0, "context":0});
        assert!(matches!(
            request(listing),
            Ok(JobsRequest::List(ListArgs { all: true, limit, .. })) if u64::from(limit) == 5
        ));
        assert!(matches!(
            request(json!({"job":3, "pattern":"x"})),
            Ok(JobsRequest::Output(args)) if args.job.get() == 3 && args.pattern.as_deref() == Some("x")
        ));
        let schema = skyhook_tools::schema::shared_input_schema::<JobsArgs>();
        let validator = jsonschema::validator_for(&schema).unwrap();
        for owner in [json!(3), json!("root"), json!("session")] {
            let value = json!({"owner":owner, "tool":"exec", "before":7});
            assert!(validator.is_valid(&value), "{value}");
            assert!(request(value).is_ok());
        }
        for owner in [json!(0), json!("child"), json!("3")] {
            let value = json!({"owner":owner});
            assert!(!validator.is_valid(&value), "{value}");
            assert!(request(value).is_err());
        }
        for value in [
            json!({"job":3, "all":true}),
            json!({"job":3, "owner":"session"}),
            json!({"job":3, "tool":"exec"}),
            json!({"job":3, "before":2}),
            json!({"before":0}),
            json!({"field":"/result"}),
            json!({"start":2}),
            json!({"limit":0}),
        ] {
            assert!(
                matches!(request(value.clone()), Err(error)
                    if matches!(error.diagnostic().cause, Cause::InvalidArguments(_))),
                "{value}"
            );
        }
    }

    #[test]
    fn control_takes_exactly_one_of_send_or_cancel() {
        let action = |value: Value| {
            serde_json::from_value::<ControlArgs>(value)
                .map_err(AdmissionError::invalid_arguments)
                .and_then(ControlArgs::split)
        };
        assert!(matches!(
            action(json!({"job":3, "send":{"a":[1]}})),
            Ok((ControlJob::Id(job), Control::Send(value))) if job.get() == 3 && value == json!({"a":[1]})
        ));
        assert!(matches!(
            action(json!({"job":"worker-2", "cancel":true, "send":null})),
            Ok((ControlJob::Name(name), Control::Cancel)) if name.as_str() == "worker-2"
        ));
        for value in [json!({"job":3}), json!({"job":3, "send":1, "cancel":true})] {
            assert!(action(value.clone()).is_err(), "{value}");
        }
        let schema = skyhook_tools::schema::shared_input_schema::<ControlArgs>();
        let validator = jsonschema::validator_for(&schema).unwrap();
        for value in [
            json!({"send":1}),
            json!({"job":"3", "send":1}),
            json!({"job":0, "cancel":true}),
        ] {
            assert!(!validator.is_valid(&value), "{value}");
        }
    }

    #[tokio::test]
    async fn job_output_reads_name_the_requested_job_on_the_host() {
        let runtime = TestRuntime::new().await;
        let (executor, _slot) = tool_executor(runtime.jobs.clone(), runtime.root.path());
        let unknown = JobId::new(999_999).unwrap();
        for (query, operation, subject) in [
            (
                json!({"job": unknown}),
                Operation::Read,
                Subject::Job(unknown),
            ),
            (
                json!({"job": unknown, "pattern":"private-pattern-[z-a]"}),
                Operation::Validate,
                Subject::argument(["pattern"]),
            ),
        ] {
            let error = executor
                .run_host(&runtime.agent, "jobs", query)
                .await
                .unwrap_err();
            // Upstream compile errors echo the pattern; ours must not.
            assert!(!error.to_string().contains("private-pattern"));
            let context = error.diagnostic().context;
            assert_eq!(context.operation, operation);
            assert_eq!(context.subject, subject);
            assert_eq!(context.site, skyhook_tools::diagnostic::FailureSite::Host);
        }
        // An unknown job was never touched.
        let cancel = executor.run_host(
            &runtime.agent,
            "control",
            json!({"job": unknown, "cancel": true}),
        );
        let context = cancel.await.unwrap_err().diagnostic().context;
        assert_eq!(context.effects, Effects::NotStarted);
    }

    #[tokio::test]
    async fn control_resolves_only_the_callers_installed_children() {
        let runtime = TestRuntime::new().await;
        let (root, jobs) = (&runtime.agent, &runtime.jobs);
        let (executor, _slot) = tool_executor(jobs.clone(), runtime.root.path());
        let name = Some("worker".parse().unwrap());
        let spec = JobSpec {
            name: name.clone(),
            ..crate::tests::job_spec("exec")
        };
        let label = jobs.test_running(root, spec).await;
        let agent = JobSpec {
            name,
            role: JobRole::Agent,
            accepts_input: true,
            ..crate::tests::job_spec("agent")
        };
        let first = jobs.test_running(root, agent.clone()).await;
        let cancel = json!({"job":"worker", "cancel":true});
        let send = json!({"job":"worker", "send":"task"});
        let refused = async |owner: &skyhook_display::identity::AgentId, args| {
            let error = executor.run_host(owner, "control", args).await.unwrap_err();
            let message = error.to_string();
            assert!(
                message.contains("no installed child named `worker`"),
                "{message}"
            );
            let context = error.diagnostic().context;
            assert_eq!(context.effects, Effects::NotStarted);
            assert_eq!(context.subject, Subject::argument(["job"]));
        };
        refused(root, cancel.clone()).await;
        let child = jobs.test_install(first.id()).await;
        refused(&child, send.clone()).await;
        let second = jobs.test_running(&child, agent).await;
        jobs.test_install(second.id()).await;

        for (owner, args) in [(root, send), (&child, cancel)] {
            let ack = executor.run_model(owner, "control", args).await.unwrap();
            assert!(!ack.is_error && ack.output.value.get("result").is_none());
        }
        let mut mailbox = jobs.test_mailbox(first.id()).try_lock_owned().unwrap();
        assert_eq!(mailbox.try_recv().unwrap(), "task");
        assert!(second.cancellation_token().is_cancelled());
        assert!(!first.cancellation_token().is_cancelled());
        assert!(!label.cancellation_token().is_cancelled());
    }

    #[tokio::test]
    async fn job_listing_projects_approval_and_defaults_to_other_active_jobs() {
        let runtime = TestRuntime::new().await;
        let (agent, jobs) = (&runtime.agent, &runtime.jobs);
        // Leases stay alive: dropping startup ownership cancels a job.
        let spec = |tool: &str| JobSpec {
            background: true,
            ..crate::tests::job_spec(tool)
        };
        let pending_lease = jobs
            .create(agent, crate::tests::job_spec("pending"))
            .await
            .unwrap();
        let pending = pending_lease.id();
        let completed_lease = jobs.create(agent, spec("completed")).await.unwrap();
        let completed = completed_lease.id();
        let finished = JobOutcome::Completed(ToolOutput::new(Value::Null).into());
        jobs.finish(completed, finished).await.unwrap();
        let mut builder = ToolRegistryBuilder::default();
        register(&mut builder, jobs.clone()).unwrap();
        let executor = runtime.executor(builder);
        // Every job API projects pending authorization as queued.
        let current = executor
            .run_host(agent, "jobs", json!({}))
            .await
            .unwrap()
            .output
            .value;
        let output = executor
            .run_host(agent, "jobs", json!({"job":pending}))
            .await;
        let output = output.unwrap().output.value;
        for state in [&current["jobs"][0]["state"], &output["state"]] {
            assert_eq!(state, "queued");
        }
        assert_eq!(ids(&current), [json!(pending)]);
        assert_eq!(current.get("older"), None);

        let spec = JobSpec {
            accepts_input: true,
            background: true,
            role: JobRole::Script,
            ..crate::tests::job_spec("container")
        };
        let script_lease = jobs.create(agent, spec).await.unwrap();
        let script = script_lease.id();
        let nested = executor
            .execute(agent.clone(), "jobs", json!({}), Some(script))
            .await;
        let nested = ids(&nested.unwrap().output.value);
        assert!(nested.contains(&json!(pending)) && !nested.contains(&json!(script)));

        let all = executor
            .run_host(agent, "jobs", json!({"all": true}))
            .await
            .unwrap();
        let listed = ids(&all.output.value);
        assert!(listed.contains(&json!(pending)) && listed.contains(&json!(completed)));
        assert!(!listed.contains(&json!(all.job)));
        // The newest jobs, and how many older ones the limit leaves out.
        let newest = executor
            .run_host(agent, "jobs", json!({"all": true, "limit": 2}))
            .await
            .unwrap();
        let older = listed.len() + 1 - 2;
        assert_eq!(newest.output.value["older"], older);
        let expected = [listed.last().unwrap().clone(), json!(all.job)];
        assert_eq!(ids(&newest.output.value), expected);
        let active = executor.run_host(agent, "jobs", json!({"limit": 1})).await;
        let active = active.unwrap().output.value;
        assert_eq!(
            (ids(&active), &active["older"]),
            (vec![json!(script)], &json!(1))
        );
    }

    #[tokio::test]
    async fn job_listing_pages_matching_jobs_across_agents_and_scripts() {
        use crate::tests::job_spec;

        let runtime = TestRuntime::new().await;
        let (root, jobs) = (&runtime.agent, &runtime.jobs);
        let (executor, _slot) = tool_executor(jobs.clone(), runtime.root.path());
        let agent = JobSpec {
            role: JobRole::Agent,
            accepts_input: true,
            ..job_spec("agent")
        };
        let launch = jobs.test_running(root, agent).await;
        let child = jobs.test_install(launch.id()).await;
        let script = JobSpec {
            role: JobRole::Script,
            parent: Some(launch.id()),
            ..job_spec("script")
        };
        let script = jobs.test_running(&child, script).await;
        let nested = JobSpec {
            parent: Some(script.id()),
            ..job_spec("exec")
        };
        let finished = jobs.test_create(&child, nested.clone()).await;
        let outcome = JobOutcome::Completed(ToolOutput::new(Value::Null).into());
        jobs.finish(finished, outcome).await.unwrap();
        jobs.test_claim(finished).await.unwrap();
        let first = jobs.test_create(&child, nested.clone()).await;
        let other = jobs.test_create(root, job_spec("exec")).await;
        jobs.test_create(&child, job_spec("Exec")).await;
        let last = jobs.test_create(&child, nested.clone()).await;
        let cursor = jobs.test_create(&child, nested).await;

        let page = async |args| {
            executor
                .run_host(root, "jobs", args)
                .await
                .unwrap()
                .output
                .value
        };
        for all in [false, true] {
            let owned = page(
                json!({"owner":launch.id(), "tool":"exec", "before":cursor, "limit":1, "all":all}),
            )
            .await;
            assert_eq!(ids(&owned), [json!(last)]);
            assert_eq!(owned["jobs"][0]["meta"]["owner"], json!(launch.id()));
            assert_eq!(owned["older"], if all { 2 } else { 1 });
            let session = page(
                json!({"owner":"session", "tool":"exec", "before":cursor, "limit":2, "all":all}),
            )
            .await;
            assert_eq!(ids(&session), [json!(other), json!(last)]);
            assert_eq!(session["jobs"][0]["meta"].get("owner"), None);
            assert_eq!(session["jobs"][1]["meta"]["owner"], json!(launch.id()));
            assert_eq!(session["older"], if all { 2 } else { 1 });
            let older =
                page(json!({"owner":"session", "tool":"exec", "before":other, "all":all})).await;
            let expected = if all {
                vec![json!(finished), json!(first)]
            } else {
                vec![json!(first)]
            };
            assert_eq!(ids(&older), expected);
            assert_eq!(older.get("older"), None);
        }
        let args = json!({"owner":"session", "all":true});
        let listing = executor
            .execute(child.clone(), "jobs", args, Some(script.id()))
            .await
            .unwrap();
        let listed = ids(&listing.output.value);
        assert!(!listed.contains(&json!(script.id())) && !listed.contains(&json!(listing.job)));
        let rows = &listing.output.value["jobs"];
        assert_eq!(rows[1]["id"], json!(finished));
        assert_eq!(rows[1]["meta"].get("owner"), None);
        let owner = &rows[0]["meta"]["owner"];
        assert_eq!(owner, "root");
        let args = json!({"owner":owner, "tool":"exec"});
        let roots = executor.run_host(&child, "jobs", args).await.unwrap();
        assert_eq!(ids(&roots.output.value), [json!(other)]);
        let error = executor
            .run_host(root, "jobs", json!({"owner":script.id()}))
            .await
            .unwrap_err();
        assert_eq!(
            error.diagnostic().context.subject,
            Subject::argument(["owner"])
        );
    }

    #[tokio::test]
    async fn job_listing_keeps_a_finished_agents_jobs_on_reopen() {
        use crate::job::tests::{reopen, resumes};
        use crate::tests::job_spec;

        let TestRuntime {
            root, jobs, agent, ..
        } = TestRuntime::new().await;
        let (launch, child) = jobs.test_agent(&agent, job_spec("agent"), resumes()).await;
        let launch = launch.into_test_id();
        let job = jobs.test_create(&child, job_spec("exec")).await;
        jobs.finish(job, JobOutcome::Completed(ToolOutput::default().into()))
            .await
            .unwrap();
        jobs.test_claim(job).await.unwrap();
        jobs.test_reply(launch, "done").await;
        jobs.test_claim(launch).await.unwrap();

        let jobs = reopen(jobs, root.path()).await;
        let (executor, _slot) = tool_executor(jobs, root.path());
        let args = json!({"owner":launch, "all":true});
        let listing = executor.run_host(&agent, "jobs", args).await.unwrap();
        assert_eq!(ids(&listing.output.value), [json!(job)]);
        assert_eq!(
            listing.output.value["jobs"][0]["meta"]["owner"],
            json!(launch)
        );
    }

    /// A script's whole read of a saved result holds all of it, while a model's read of the
    /// same result is a preview. Reading those reads again, the model's preview stays as it
    /// was, and the script's whole result is previewed as its saved fields are.
    #[tokio::test]
    async fn a_script_reads_a_saved_result_whole() {
        let runtime = TestRuntime::new().await;
        let (agent, jobs) = (&runtime.agent, &runtime.jobs);
        let mut spec = JobSpec {
            background: true,
            ..crate::tests::job_spec("exec")
        };
        let ends = json!({"type": "string", skyhook_tools::output::PREVIEW: "ends"});
        let schema = json!({"type": "object", "properties": {"stdout": ends}});
        spec.output_schema = Some(std::sync::Arc::new(schema));
        let target = jobs.test_create(agent, spec).await;
        let stdout: String = (1..=5000).map(|line| format!("line {line}\n")).collect();
        let finished = JobOutcome::Completed(ToolOutput::new(json!({"stdout": stdout})).into());
        jobs.finish(target, finished).await.unwrap();
        let mut builder = ToolRegistryBuilder::default();
        register(&mut builder, jobs.clone()).unwrap();
        let executor = runtime.executor(builder);
        let spec = JobSpec {
            background: true,
            role: JobRole::Script,
            ..crate::tests::job_spec("script")
        };
        let script = jobs.create(agent, spec).await.unwrap();
        let read = |job: JobId| json!({"job": job});
        let model = executor
            .run_model(agent, "jobs", read(target))
            .await
            .unwrap();
        let shown = &model.output.value;
        assert!(shown["presentation"]["truncated"].is_array(), "{shown}");
        let kind = crate::tool::catalog::InvocationKind::Script;
        let scripted = executor
            .execute_as(kind, agent.clone(), "jobs", read(target), Some(script.id()))
            .await
            .unwrap();
        assert_eq!(scripted.output.value["result"]["stdout"], stdout);
        assert_eq!(scripted.output.value.get("presentation"), None);
        let again = executor.run_model(agent, "jobs", read(model.job)).await;
        assert_eq!(&again.unwrap().output.value["result"], shown);
        let child = executor.run_model(agent, "jobs", read(scripted.job)).await;
        let child = child.unwrap().output.value;
        let cut = &child["presentation"]["truncated"][0];
        assert_eq!(cut["field"], "/result/result/stdout", "{child}");
        let start = cut["next_start"].as_u64().unwrap();
        let args = json!({"job": scripted.job, "field": cut["field"], "start": start, "limit": 1});
        let next = executor.run_model(agent, "jobs", args).await.unwrap();
        assert_eq!(
            next.output.value["presentation"]["preview"]["lines"],
            json!([format!("line {start}")])
        );
    }

    /// An output read acknowledges the outcome it presents with its own finish:
    /// one the journal refuses leaves that outcome pending for its owner.
    #[tokio::test]
    async fn an_output_read_acknowledges_what_it_presents_with_its_finish() {
        let runtime = TestRuntime::new().await;
        let (agent, jobs) = (&runtime.agent, &runtime.jobs);
        let spec = JobSpec {
            background: true,
            ..crate::tests::job_spec("done")
        };
        let done = jobs.test_create(agent, spec).await;
        let finished = JobOutcome::Completed(ToolOutput::new(json!("result")).into());
        jobs.finish(done, finished).await.unwrap();
        let mut builder = ToolRegistryBuilder::default();
        register(&mut builder, jobs.clone()).unwrap();
        let executor = runtime.executor(builder);
        let read = done.get() + 1;
        let rule = format!("BEFORE INSERT ON job_finish WHEN NEW.job = {read}");
        let refused = crate::session::tests::refuse(&runtime.store, &rule);
        let failed = executor
            .run_model(agent, "jobs", json!({"job": done}))
            .await;
        drop(refused);
        assert!(failed.is_err());
        assert!(jobs.has_pending(agent));
    }

    /// A script receives what is sent to it in order, across calls, and one cancelled
    /// while it waits on `receive()` ends cancelled.
    #[tokio::test]
    async fn script_messages_preserve_order_across_calls_and_cancel_waiting_receivers() {
        let runtime = TestRuntime::new().await;
        let (executor, _slot) = tool_executor(runtime.jobs.clone(), runtime.root.path());
        let run = async |source: String, bg: bool| {
            crate::tests::script(&executor, &runtime.agent, source, bg).await
        };
        let value =
            async |source: String| run(source, false).await.output.value["result"]["value"].clone();
        let source = "const messages=[]; for(let i=0;i<4;i++) messages.push(await receive()); return messages;";
        let running = run(source.into(), true).await.job;
        let id = running.get();
        let queued = value(format!(
            r#"
    const accepted = [];
    for (const value of [{{text:"hello", nested:[1,true]}}, 0, false]) {{
      accepted.push((await tool.control({{job:{id}, send:value}})).unwrap());
    }}
    const pending = await tool.jobs({{job:{id}}});
    return {{accepted, state:pending.state}};
    "#
        ))
        .await;
        assert_eq!(queued["accepted"], json!([null, null, null]));
        assert_eq!(queued["state"], "running");
        value(format!("return tool.control({{job:{id}, send:\"last\"}});")).await;
        runtime.jobs.wait(running, true).await.unwrap();
        let completed = value(format!("return tool.jobs({{job:{id}}});")).await;
        assert_eq!(completed["state"], "completed");
        assert_eq!(
            completed["result"]["value"],
            json!([{"text":"hello", "nested":[1,true]}, 0, false, "last"])
        );

        let waiting = run("return await receive();".into(), true).await.job;
        let id = waiting.get();
        let cancel = format!(
            "await tool.jobs({{job:{id}}}); return (await tool.control({{job:{id}, cancel:true}})).unwrap();"
        );
        assert_eq!(value(cancel).await, Value::Null);
        runtime.jobs.wait(waiting, true).await.unwrap();
        let cancelled = value(format!("return tool.jobs({{job:{id}}});")).await;
        assert_eq!(cancelled["state"], "cancelled");
    }
}
