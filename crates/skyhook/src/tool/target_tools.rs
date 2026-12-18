//! The target tools, what each call of them may do, and the machine each runs on:
//! a call's operation runs there and its output is imported into the call's job.
use crate::remote::{Flown, Landed, PreparedConnection, RemoteError};
use crate::tool::catalog::{
    Admitted, Invocation, RegistryError, TARGET, TargetInput, ToolOptions, ToolPlacement, Work,
};
use crate::tool::{ToolContext, ToolError, ToolOutput, ToolRegistryBuilder};
use futures_util::future::BoxFuture;
use skyhook_display::tool::policy::{Capability, PermissionUse, ResourceId};
use skyhook_tools::{
    builtins::{Fetch, Glob, Read, RemoveEntry, ReplaceText, RunCommand, Search, WriteFile},
    error::AdmissionError,
    output::{OutputContext, OutputEvent, OutputSink},
    path::PathArgument,
    spec::{Call, TargetTool},
    target::{ExecutionLocation, TargetedPath},
};
use skyhook_worker::{
    local::Local,
    op::{self, Running},
    protocol::Wire,
    target::Target,
};

/// The machine a call runs on: this process's own, or one a connection reaches.
#[derive(Clone)]
pub(crate) enum ExecutionTarget {
    Local(Local),
    Remote(PreparedConnection),
}

impl ExecutionTarget {
    /// What the machine reports about itself.
    pub(crate) fn facts(&self) -> skyhook_worker::target::Facts {
        match self {
            Self::Local(local) => local.facts(),
            Self::Remote(remote) => remote.facts().clone(),
        }
    }

    /// Each target on the route the machine was reached along, at the revision its
    /// connection was admitted at: none for the root, wherever it is.
    pub(crate) fn route(&self) -> skyhook_config::target::Revisions {
        match self {
            Self::Local(_) => Vec::new(),
            Self::Remote(remote) => remote.admitted().clone(),
        }
    }
}

impl Target for ExecutionTarget {
    type Unreachable = RemoteError;

    async fn run<O: Wire>(&self, operation: O) -> Result<Running<O, RemoteError>, RemoteError> {
        match self {
            Self::Local(local) => {
                let Ok(running) = local.run(operation).await;
                Ok(running.widen())
            }
            Self::Remote(remote) => remote.run(operation),
        }
    }
}

/// The length of a file on `target`, at `location`, once it opened there, with where
/// in it `read` starts and the bytes it streams from there; the stream ends as the
/// read did.
pub(crate) async fn read_file(
    target: &ExecutionTarget,
    read: op::Read,
    location: &ExecutionLocation,
) -> Result<(u64, u64, impl tokio::io::AsyncRead + Send + Unpin + 'static), ToolError> {
    streamed(target.run(read).await?, location).await
}

/// What `running`, a read of a file at `location`, answers as [`read_file`] answers it.
pub(crate) async fn streamed<O>(
    mut running: Running<O, RemoteError>,
    location: &ExecutionLocation,
) -> Result<(u64, u64, impl tokio::io::AsyncRead + Send + Unpin + 'static), ToolError>
where
    O: op::Operation<Event = op::ReadEvent, Error = skyhook_base::failure::Failure>,
{
    use skyhook_base::failure::{Failure, Fault};
    use skyhook_tools::diagnostic::{FailureSite, PartialContext};
    let Some(op::ReadEvent::Opened { length, offset, .. }) = running.event().await else {
        let site = FailureSite::Execution(location.clone());
        return Err(match running.end().await? {
            Err(failure) => ToolError::from(failure).or(PartialContext::default().at(site)),
            Ok(_) => ToolError::failed("the file's read ended before it opened"),
        });
    };
    let chunks = futures_util::stream::unfold(Some(running), |running| async move {
        let mut running = running?;
        loop {
            match running.event().await {
                Some(op::ReadEvent::Bytes(bytes)) => {
                    return Some((Ok(bytes::Bytes::from(bytes)), Some(running)));
                }
                Some(_) => {}
                None => {
                    let failure = match running.end().await {
                        Ok(Ok(_)) => return None,
                        // Only reading can fail once the file is open.
                        Ok(Err(Failure {
                            fault: Fault::Os(error),
                            ..
                        })) => std::io::Error::from(&error),
                        Ok(Err(_)) => std::io::ErrorKind::InvalidData.into(),
                        Err(error) => std::io::Error::other(error),
                    };
                    return Some((Err(failure), None));
                }
            }
        }
    });
    let bytes = tokio_util::io::StreamReader::new(Box::pin(chunks));
    Ok((length, offset, bytes))
}

/// Register every target tool.
pub(crate) fn register(builder: &mut ToolRegistryBuilder) -> Result<(), RegistryError> {
    filesystem(builder)?;
    search(builder)?;
    exec(builder)?;
    fetch(builder)
}

/// A tool that reads where its `target` selects.
fn reads() -> ToolOptions {
    ToolOptions::new(vec![Capability::Read])
        .placement(ToolPlacement::Workspace(TargetInput::Execution))
}

/// A tool that writes where its `target` selects.
fn writes() -> ToolOptions {
    ToolOptions::new(vec![Capability::Write])
        .placement(ToolPlacement::Workspace(TargetInput::Destination))
}

pub(crate) fn filesystem(builder: &mut ToolRegistryBuilder) -> Result<(), RegistryError> {
    register_target::<Read>(builder, reads(), None, None)?;
    // The source's `target` follows the tool-level target rules.
    let source = writes()
        .conditional_nested_input(
            TargetedPath::SCHEMA,
            TARGET,
            Capability::Targets,
            TargetedPath::target_schema(&schemars::generate::Contract::Deserialize),
        )
        .without(Capability::Read, WriteFile::content_only);
    let named = <<WriteFile as TargetTool>::Admitted>::source;
    register_target::<WriteFile>(builder, source, None, Some(named))?;
    register_target::<ReplaceText>(builder, writes(), None, None)?;
    register_target::<RemoveEntry>(builder, writes(), None, None)
}

pub(crate) fn search(builder: &mut ToolRegistryBuilder) -> Result<(), RegistryError> {
    register_target::<Search>(builder, reads(), None, None)?;
    register_target::<Glob>(builder, reads(), None, None)
}

pub(crate) fn exec(builder: &mut ToolRegistryBuilder) -> Result<(), RegistryError> {
    let options = ToolOptions::new(vec![Capability::Exec])
        .placement(ToolPlacement::Workspace(TargetInput::Execution))
        .managed_agent()
        .named()
        .background();
    register_target::<RunCommand>(builder, options, None, None)
}

pub(crate) fn fetch(builder: &mut ToolRegistryBuilder) -> Result<(), RegistryError> {
    let options = ToolOptions::new(vec![Capability::Network])
        .conditional_input("save_to", Capability::Write, Fetch::save_to_schema())
        .without(Capability::Read, |schema, _| Fetch::omit_upload(schema))
        .placement(ToolPlacement::Workspace(TargetInput::Execution))
        .background()
        .named();
    let origin = |location: &ExecutionLocation, plan: &<Fetch as TargetTool>::Admitted| {
        let origin = ResourceId::network(&location.target, &plan.url.origin());
        vec![PermissionUse::new(Capability::Network, origin)]
    };
    register_target::<Fetch>(builder, options, Some(origin), None)
}

type Derived<A> = fn(&ExecutionLocation, &A) -> Vec<PermissionUse>;
type Named<A> = fn(&A) -> Option<&TargetedPath>;

/// Register target tool `S` under `options`, each call's admitted input deriving its
/// `permissions` where it runs and naming its `source`. A tool without a result schema
/// completes without a result.
fn register_target<S: TargetTool>(
    builder: &mut ToolRegistryBuilder,
    options: ToolOptions,
    permissions: Option<Derived<S::Admitted>>,
    source: Option<Named<S::Admitted>>,
) -> Result<(), RegistryError> {
    let (options, completes) = match S::result_schema() {
        Some(schema) => (options.output_schema(schema), true),
        None => (options, false),
    };
    let admit = move |input, location: &ExecutionLocation| {
        let admitted = S::admit(input)?;
        Ok(Admitted {
            permissions: permissions.map_or_else(Vec::new, |derive| derive(location, &admitted)),
            source: source.and_then(|named| named(&admitted).cloned()),
            job: None,
            result_schema: None,
            work: Work::Target(Box::new(Typed::<S> {
                admitted,
                flown: None,
                completes,
            })),
        })
    };
    builder.register_at(S::NAME, S::DESCRIPTION, options, admit)?;
    Ok(())
}

/// Where a flown call runs, what its process is given there beside the machine's own
/// environment, and what its target keeps in files instead of sending back.
pub(crate) type FlightSite = (
    ExecutionLocation,
    skyhook_worker::origin::ProcessEnvironment,
    skyhook_tools::spec::Spills,
);

/// A target tool's admitted call, as the executor holds it whatever its tool.
pub(crate) trait TargetCall: Send {
    fn paths(&mut self) -> Vec<PathArgument<'_>>;
    fn fly<'a>(
        &'a mut self,
        connection: &'a PreparedConnection,
        site: FlightSite,
    ) -> Option<BoxFuture<'a, Result<Landed, AdmissionError>>>;
    fn flew(&self) -> bool;
    fn invoke(self: Box<Self>) -> Invocation;
}

/// A call of `S`: its admitted input, with its operation once that is in flight.
struct Typed<S: TargetTool> {
    admitted: S::Admitted,
    flown: Option<Flown<S::Op>>,
    completes: bool,
}

impl<S: TargetTool> TargetCall for Typed<S> {
    fn paths(&mut self) -> Vec<PathArgument<'_>> {
        S::paths(&mut self.admitted)
    }

    /// Build the operation, once, and start it on `connection` in the flight that
    /// resolves its paths there; the call then renders from its input as its paths
    /// resolved.
    fn fly<'a>(
        &'a mut self,
        connection: &'a PreparedConnection,
        (location, environment, spills): FlightSite,
    ) -> Option<BoxFuture<'a, Result<Landed, AdmissionError>>> {
        let paths = skyhook_tools::path::request(&S::paths(&mut self.admitted), &location)?;
        Some(Box::pin(async move {
            // Building the operation records nothing.
            let output = OutputContext::new(std::sync::Arc::new(Unrecorded));
            let call = Call::new(location, environment, Default::default(), output, spills);
            let op = (S::op(&mut self.admitted, &call))
                .map_err(|error| AdmissionError::from_diagnostic(error.diagnostic(), None))?;
            let (landed, flown) = connection.contain(paths, op).await?;
            self.flown = Some(flown);
            Ok(landed)
        }))
    }

    fn flew(&self) -> bool {
        self.flown.is_some()
    }

    fn invoke(self: Box<Self>) -> Invocation {
        let Self {
            admitted,
            flown,
            completes,
        } = *self;
        let run = move |context| run::<S>(context, admitted, flown);
        match completes {
            true => Invocation::new(run),
            false => Invocation::unit(async move |context| run(context).await.map(drop)),
        }
    }
}

/// Where building an operation would record output, which it never does.
struct Unrecorded;

impl OutputSink for Unrecorded {
    fn send(&self, _: OutputEvent) -> std::io::Result<()> {
        Ok(())
    }
}

async fn run<S: TargetTool>(
    context: ToolContext,
    mut admitted: S::Admitted,
    flown: Option<Flown<S::Op>>,
) -> Result<ToolOutput, ToolError> {
    let target = context.target()?.clone();
    let output = crate::job::output::HostOutput::new(context.jobs(), context.job()).await;
    let call = Call::new(
        context.execution_location().clone(),
        context.process_environment.clone(),
        context.cancellation_token(),
        output.context(),
        context.jobs().spills(context.job()),
    )
    .with_source(context.source().cloned());
    let result = async {
        let running = match flown {
            None => target.run(S::op(&mut admitted, &call)?).await?,
            Some(flown) => flown.running(),
        };
        S::render(admitted, running, &call).await
    }
    .await;
    output.context().settle().await?;
    // What the call's target keeps of its output is on the machine the call ran on,
    // as its own connection reached it.
    let route = target.route();
    match result {
        Ok(value) => Ok(output.finish_on(&route, value).await?),
        Err(error) => {
            let (diagnostic, partial) = error.into_facts();
            let partial = match partial {
                Some(partial) => Some(output.finish_on(&route, partial).await?),
                None => None,
            };
            Err(ToolError::from_facts(diagnostic, partial))
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    /// A read's content is imported as the job's own capture: paging it later shows
    /// the file as it was read, not as it is.
    #[tokio::test]
    async fn read_captures_complete_snapshot() {
        let runtime = crate::tests::TestRuntime::new().await;
        let (executor, _slot) =
            crate::tests::tool_executor(runtime.jobs.clone(), runtime.root.path());
        let path = runtime.root.path().join("lines.txt");
        tokio::fs::write(&path, "one\ntwo\nthree\n").await.unwrap();
        let result = executor
            .run_host(&runtime.agent, "read", json!({"path":"lines.txt"}))
            .await
            .unwrap();
        assert_eq!(result.output.value["content"], "one\ntwo\nthree\n");
        tokio::fs::write(&path, "changed").await.unwrap();
        let mut args = crate::job::output::OutputArgs::new(result.job);
        (args.field, args.start, args.limit) = (
            Some("/result/content".parse().unwrap()),
            Some(2),
            Some(crate::job::output::PageLimit::new::<1>()),
        );
        let page = runtime
            .jobs
            .present_output(args, &Default::default())
            .await
            .unwrap();
        assert_eq!(page["presentation"]["preview"]["lines"][0], "two");
    }

    /// The target tools with `jobs`, for a runtime that keeps saved fields past 4 KiB
    /// in files.
    fn tools(runtime: &crate::tests::TestRuntime) -> crate::tool::ToolRegistryBuilder {
        let mut builder = crate::tool::ToolRegistryBuilder::default();
        super::register(&mut builder).unwrap();
        crate::tool::builtins::jobs::register(&mut builder, runtime.jobs.clone()).unwrap();
        builder
    }

    /// An executor of [`tools`], approving with `policy`.
    fn spilling(
        runtime: &crate::tests::TestRuntime,
        policy: std::sync::Arc<dyn crate::tool::policy::Policy>,
    ) -> crate::tool::executor::ToolExecutor {
        runtime.executor_with_policy(tools(runtime), policy)
    }

    /// The one file holding a field of `job`, as host inspection tells of it.
    async fn file(
        runtime: &crate::tests::TestRuntime,
        job: skyhook_base::job::JobId,
    ) -> skyhook_display::job::FieldFile {
        let args = crate::job::output::OutputArgs::new(job);
        let (cancellation, capabilities) = Default::default();
        let inspected =
            (runtime.jobs).inspect_output_with_captures(args, cancellation, &capabilities, None);
        let files = inspected.await.unwrap().files;
        let [file] = &files[..] else {
            panic!("one field is kept in a file: {files:?}")
        };
        file.clone()
    }

    /// What a model's `jobs` call with `arguments` shows: its preview, or its failure.
    async fn jobs(
        executor: &crate::tool::executor::ToolExecutor,
        agent: &skyhook_display::identity::AgentId,
        arguments: Value,
    ) -> Result<Value, String> {
        let read = executor.run_model(agent, "jobs", arguments).await;
        let view = read.map_err(|error| error.to_string())?.output.value;
        match view["error"].as_str() {
            Some(error) => Err(error.to_owned()),
            None => Ok(view["presentation"]["preview"].clone()),
        }
    }

    /// One page of `field` of `job`, from line `start`, as a model's `jobs` call reads it.
    async fn page(
        executor: &crate::tool::executor::ToolExecutor,
        agent: &skyhook_display::identity::AgentId,
        (job, field, start): (skyhook_base::job::JobId, &str, usize),
    ) -> Result<Value, String> {
        let arguments = json!({"job": job, "field": field, "start": start, "limit": 2});
        jobs(executor, agent, arguments).await
    }

    /// `job`'s whole view, as a script's `tool.jobs({job})` holds it.
    async fn held(
        runtime: &crate::tests::TestRuntime,
        executor: &crate::tool::executor::ToolExecutor,
        job: skyhook_base::job::JobId,
    ) -> Result<Value, String> {
        let agent = &runtime.agent;
        let spec = skyhook_display::job::JobSpec {
            background: true,
            role: skyhook_display::job::JobRole::Script,
            ..crate::tests::job_spec("script")
        };
        let script = runtime.jobs.create(agent, spec).await.unwrap();
        let kind = crate::tool::catalog::InvocationKind::Script;
        let arguments = json!({"job": job});
        let read = executor.execute_as(kind, agent.clone(), "jobs", arguments, Some(script.id()));
        let view = read.await.map_err(|error| error.to_string())?.output.value;
        match view["error"].as_str() {
            Some(error) => Err(error.to_owned()),
            None => Ok(view),
        }
    }

    const UNAVAILABLE: &str = "saved output for /result/stdout is no longer available";

    /// A command's output past the limit stays on the target that ran it, and reads
    /// as any field does. The session keeps the first bytes it was sent and the last
    /// the target reported, so the preview shows both ends and the line count as
    /// ever; pages, patterns, queries and a script's whole view read the rest from
    /// the target's file, which host inspection tells the session's user of. Once
    /// that file no longer holds the stream, reading it fails as unavailable.
    #[tokio::test]
    async fn exec_output_past_the_limit_reads_as_any_field_from_its_target() {
        let runtime = crate::tests::TestRuntime::new().await.spilling_past(4096);
        let executor = spilling(&runtime, std::sync::Arc::new(crate::tool::policy::AllowAll));
        let agent = &runtime.agent;
        let command = json!({"command": "seq 1 2000; echo warning >&2"});
        let ran = executor.run_model(agent, "exec", command).await.unwrap();
        let view = &ran.output.value;
        let stdout = view["result"]["stdout"].as_str().unwrap();
        assert!(
            stdout.starts_with("1\n2\n") && stdout.ends_with("1999\n2000\n"),
            "{view}"
        );
        assert_eq!(view["result"]["stderr"], "warning\n");
        let cut = &view["presentation"]["truncated"][0];
        assert_eq!(
            (&cut["field"], &cut["total_lines"]),
            (&json!("/result/stdout"), &json!(2000))
        );
        assert!(stdout.contains(&format!("lines {}–", cut["next_start"])));
        // The session's user is told the file that holds the stream, on the target
        // that wrote it.
        let whole: String = (1..=2000).map(|line| format!("{line}\n")).collect();
        let kept = file(&runtime, ran.job).await;
        let root = skyhook_config::target::TargetRef::Root;
        assert_eq!(kept.place, skyhook_display::job::FilePlace::Target(root));
        let spills = runtime.root.path().join("spills");
        assert!(kept.path.as_str().starts_with(spills.to_str().unwrap()));
        assert_eq!(std::fs::read_to_string(kept.path.as_str()).unwrap(), whole);
        assert_eq!(kept.bytes, whole.len() as u64);
        // The session holds the first bytes alone; the rest comes from the file.
        let output = runtime.jobs.output(ran.job).await;
        let head = output.test_bytes("/result/stdout").unwrap();
        assert_eq!(head, whole.as_bytes()[..4096]);
        let middle = page(&executor, agent, (ran.job, "/result/stdout", 1500))
            .await
            .unwrap();
        assert_eq!(middle["lines"], json!(["1500", "1501"]));
        assert_eq!(
            (&middle["total_lines"], &middle["next_start"]),
            (&json!(2000), &json!(1502))
        );
        let found = json!({"job": ran.job, "field": "/result/stdout", "pattern": "^1999$",
            "context": 1});
        let found = jobs(&executor, agent, found).await.unwrap();
        let numbered =
            |lines: [usize; 3]| lines.map(|line| json!({"line": line, "text": line.to_string()}));
        assert_eq!(found["lines"], json!(numbered([1998, 1999, 2000])));

        // Filters over the result read the field whole: a match past the first
        // bytes is found, and a selected value is all of it.
        let read = async |arguments: Value| jobs(&executor, agent, arguments).await.unwrap();
        let query = async |path: &str| read(json!({"job": ran.job, "query": path})).await;
        assert_eq!(query("$.exit.code").await["matches"][0]["value"], 0);
        let late = query("$[?search(@, '1999')]").await;
        assert_eq!(
            (&late["total_matches"], &late["matches"][0]["at"]),
            (&json!(1), &json!("/result/stdout"))
        );
        assert_eq!(query("$.stdout").await["matches"][0]["value"], whole);
        let matched = read(json!({"job": ran.job, "field": "/result", "pattern": "1999"})).await;
        assert_eq!(matched["matches"][0]["at"], "/result/stdout");
        // A page of the result's members samples the field from what the session holds.
        let members = json!({"job": ran.job, "field": "/result", "start": 2, "unit": "members"});
        let members = read(members).await;
        let sampled = members["members"]["stdout"].as_str().unwrap();
        assert!(sampled.starts_with("1\n2\n") && sampled.len() < whole.len());
        assert_eq!(members["truncated"][0]["total_lines"], 2000);
        let script = held(&runtime, &executor, ran.job).await.unwrap();
        assert_eq!(script["result"]["stdout"], whole);

        // The file is read as far as its target counted as it wrote it. Once it
        // holds less, or is gone, the preview still shows what the session holds and
        // every read of the rest fails alike.
        std::fs::write(kept.path.as_str(), format!("{whole}extra\n")).unwrap();
        let last = page(&executor, agent, (ran.job, "/result/stdout", 2000));
        let last = last.await.unwrap();
        assert_eq!(
            (&last["lines"], last.get("next_start")),
            (&json!(["2000"]), None)
        );
        for lose in [
            |file: &str| std::fs::write(file, "short\n").unwrap(),
            |file: &str| std::fs::remove_file(file).unwrap(),
        ] {
            lose(kept.path.as_str());
            let paged = page(&executor, agent, (ran.job, "/result/stdout", 1500)).await;
            let queried = jobs(
                &executor,
                agent,
                json!({"job": ran.job, "query": "$.stdout"}),
            );
            let scripted = held(&runtime, &executor, ran.job).await;
            for failed in [
                paged,
                queried.await,
                scripted.map(|view| view["result"].clone()),
            ] {
                let failed = failed.unwrap_err();
                assert!(failed.ends_with(UNAVAILABLE), "{failed}");
            }
            let shown = jobs(&executor, agent, json!({"job": ran.job})).await;
            assert_eq!(shown, Ok(Value::Null));
        }
    }

    /// A script that polls a background command until it ends holds its whole output,
    /// whichever of its reads finds the command ended and its stream in a file.
    #[tokio::test]
    async fn a_script_polling_a_background_command_holds_its_whole_output() {
        let runtime = crate::tests::TestRuntime::new().await.spilling_past(4096);
        let mut builder = tools(&runtime);
        let slot = std::sync::Arc::new(std::sync::OnceLock::new());
        let script = std::sync::Arc::downgrade(&slot);
        crate::tool::builtins::install_script_tool(&mut builder, script).unwrap();
        let executor = runtime.executor(builder);
        assert!(slot.set(executor.clone()).is_ok());
        let source = r#"
const command = "while [ ! -e release ]; do sleep 0.01; done; seq 1 2000";
const job = await tool.exec({command, bg: true});
let status = await tool.jobs({job: job.id});
const first = status.state;
(await tool.write({path: "release", content: ""})).unwrap();
while (["queued", "running", "waiting_input"].includes(status.state)) {
  status = await tool.jobs({job: job.id});
}
const lines = status.result.stdout.split("\n");
return {first, state: status.state, lines: lines.length - 1, last: lines[1999]};
"#;
        let polled = crate::tests::script(&executor, &runtime.agent, source.into(), false);
        let polled = crate::tests::bounded(polled).await.output.value;
        let expected = json!({"first": "running", "state": "completed", "lines": 2000,
            "last": "2000"});
        assert_eq!(polled["result"]["value"], expected, "{polled}");
    }

    /// A command's stdout its target keeps past what the session holds is read there by
    /// a reader that reaches it, a viewer reaching the session's root among them; one
    /// that does not pages what the session holds, told how many lines the field has,
    /// and is answered, past that, where the rest is kept and how large it is. A viewer
    /// reaches what the root wrote, a file snapshot too, but not what a further
    /// target keeps. Its pages, by the byte each says the next begins at or without it,
    /// join to the field whole, a line begun in what the session holds and running past
    /// it among them. What the session holds a viewer reads without the root, which it is
    /// answered, past that, as unreachable while it is.
    #[tokio::test]
    async fn a_field_kept_on_its_target_is_read_there_or_told_where_it_is() {
        use crate::job::output::{OutputArgs, PageLimit, PresentedOutput, Reach};
        use crate::target::TargetRouter;
        use skyhook_config::target::TargetRef;
        use skyhook_display::Refusal;
        use skyhook_display::job::output::{OutputPreview, PageUnit, Unheld};
        use std::sync::Arc;
        let runtime = crate::tests::TestRuntime::new().await.spilling_past(4096);
        let policy = Arc::new(crate::tool::policy::AllowAll);
        let scratch = tempfile::tempdir().unwrap();
        let workspace = std::fs::canonicalize(scratch.path()).unwrap();
        let build = crate::target::tests::definition("build", crate::tests::text(&workspace), None);
        let router = TargetRouter::test(&runtime, [build], policy.clone()).await;
        let spills = tempfile::tempdir().unwrap();
        let factory = Arc::new(crate::remote::tests::ServingFactory::spilling_in(
            spills.path(),
        ));
        let router = router.with_connection_factory(factory);
        let mut capabilities = skyhook_display::tool::policy::CapabilitySet::default();
        capabilities.insert(skyhook_display::tool::policy::Capability::Targets);
        let executor = runtime.routed_executor(tools(&runtime), router.clone());
        let executor = executor.with_capabilities(capabilities);
        let run = async |tool, arguments| {
            let ran = executor.run_model(&runtime.agent, tool, arguments).await;
            ran.unwrap().job
        };
        let ran = run("exec", json!({"command": "seq 1 2000"})).await;
        let path = runtime.root.path().join("numbers");
        let numbers: String = (1..=2000).map(|line| format!("{line}\n")).collect();
        std::fs::write(&path, &numbers).unwrap();
        let snapshot = run("read", json!({"path": "numbers"})).await;
        std::fs::remove_file(&path).unwrap();
        let further = run("exec", json!({"command": "seq 1 2000", "target": "build"})).await;
        // Forty lines fill less than the session holds, so the long line after them starts
        // in it; eighty fill more, so it starts past it.
        let mut long = Vec::new();
        for lines in [40, 80] {
            let short = |word| (0..lines).map(move |line| format!("{word} {line:>90}\n"));
            let text: String = (short("short").chain(["\u{20ac}".repeat(40_000) + "\n"]))
                .chain(short("after"))
                .collect();
            std::fs::write(runtime.root.path().join("long"), &text).unwrap();
            long.push((run("exec", json!({"command": "cat long"})).await, text));
        }
        let read = async |(job, field, start): (_, &str, _), reach: Option<&dyn Reach>| {
            let mut args = OutputArgs::new(job);
            (args.field, args.start, args.unit) = (
                Some(field.parse().unwrap()),
                Some(start),
                Some(PageUnit::Lines),
            );
            args.limit = Some(PageLimit::new::<2>());
            let capabilities = Default::default();
            let read = (runtime.jobs).inspect_output_with_captures(
                args,
                Default::default(),
                &capabilities,
                reach,
            );
            let read = PresentedOutput::into_inspection(read.await.map_err(drop)?);
            Ok(read.map(
                |read| match read.view.presentation.and_then(|shown| shown.preview) {
                    Some(OutputPreview::Lines(page)) => (page.lines().join(" "), page.total_lines),
                    preview => panic!("no line page: {preview:?}"),
                },
            ))
        };
        let lines = |text: &str| Ok(Ok((text.to_owned(), Some(2000))));
        let (stdout, content) = ("/result/stdout", "/result/content");
        let viewer = router.viewer_reach();
        assert_eq!(
            read((ran, stdout, 1999), Some(&viewer)).await,
            lines("1999 2000")
        );
        assert_eq!(read((ran, stdout, 1), None).await, lines("1 2"));
        let unheld = |field: &str, target| {
            let (field, bytes) = (field.parse().unwrap(), numbers.len() as u64);
            Ok(Err(Refusal::Unheld(Unheld {
                field,
                target,
                bytes,
            })))
        };
        assert_eq!(
            read((ran, stdout, 1999), None).await,
            unheld(stdout, TargetRef::Root)
        );
        assert_eq!(
            read((snapshot, content, 1), Some(&viewer)).await,
            lines("1 2")
        );
        let past = read((snapshot, content, 1999), Some(&viewer)).await;
        assert_eq!(past, lines("1999 2000"));
        let past = read((further, stdout, 1999), Some(&viewer)).await;
        assert_eq!(
            past,
            unheld(stdout, TargetRef::Named("build".parse().unwrap()))
        );

        let walk = async |job, by_byte: bool| {
            let (mut at, mut lines) = ((1, None, None), Vec::<String>::new());
            loop {
                let mut args = OutputArgs::new(job);
                (args.field, args.start, args.unit, args.offset) = (
                    Some(stdout.parse().unwrap()),
                    Some(at.0),
                    Some(PageUnit::Lines),
                    at.1,
                );
                (args.byte, args.limit) = (at.2.filter(|_| by_byte), Some(PageLimit::new::<7>()));
                let (viewer, capabilities) = (router.viewer_reach(), Default::default());
                let read = (runtime.jobs).inspect_output_with_captures(
                    args,
                    Default::default(),
                    &capabilities,
                    Some(&viewer),
                );
                let read = PresentedOutput::into_inspection(read.await.unwrap()).unwrap();
                let shown = read.view.presentation.and_then(|shown| shown.preview);
                let Some(OutputPreview::Lines(page)) = shown else {
                    panic!("no line page: {shown:?}");
                };
                let mut got = page.lines().into_iter().map(String::from);
                if at.1.is_some()
                    && let Some(rest) = got.next()
                {
                    lines.last_mut().unwrap().push_str(&rest);
                }
                lines.extend(got);
                match page.next_start {
                    Some(start) => at = (start, page.next_offset, read.next_byte),
                    None => break lines,
                }
            }
        };
        for ((job, text), by_byte) in long.iter().flat_map(|long| [(long, true), (long, false)]) {
            assert!(walk(*job, by_byte).await == text.lines().collect::<Vec<_>>());
        }

        let offline = crate::remote::tests::ServingConnector::serving(runtime.root.path());
        offline.fail(true);
        let offline_router =
            TargetRouter::connected(&runtime.jobs, offline.clone(), policy.clone());
        let unreached = offline_router.viewer_reach();
        assert_eq!(read((ran, stdout, 1), Some(&unreached)).await, lines("1 2"));
        assert_eq!(offline.connects(), 0);
        assert_eq!(read((ran, stdout, 1999), Some(&unreached)).await, Err(()));
        let unanswered = unreached.unanswered().map(Refusal::from);
        let said = "the root's machine is not connected";
        assert!(
            unanswered
                .as_ref()
                .is_some_and(|told| told.to_string().contains(said))
        );
        for router in [router, offline_router] {
            router.shutdown().await;
        }
    }

    /// A large read keeps the original text in its target's spill directory.
    /// Later pages and whole reads need that spill, never the source.
    #[tokio::test]
    async fn a_read_past_the_limit_keeps_the_original_through_edits_and_deletion() {
        let runtime = crate::tests::TestRuntime::new().await.spilling_past(4096);
        let executor = spilling(&runtime, std::sync::Arc::new(crate::tool::policy::AllowAll));
        let agent = &runtime.agent;
        let path = runtime.root.path().join("big.log");
        let lines = |word: &str, count| -> String {
            (1..=count).map(|line| format!("{word} {line}\n")).collect()
        };
        let original = lines("line", 12_000);
        std::fs::write(&path, &original).unwrap();
        let read = executor.run_model(agent, "read", json!({"path": "big.log"}));
        let read = read.await.unwrap();
        let view = &read.output.value;
        let shown = view["result"]["content"].as_str().unwrap();
        assert!(shown.starts_with("line 1\nline 2\n"), "{view}");
        let cut = &view["presentation"]["truncated"][0];
        assert_eq!(
            (&cut["next_start"], &cut["total_lines"]),
            (&json!(201), &json!(12_000))
        );
        let kept = file(&runtime, read.job).await;
        assert!(
            kept.path
                .native()
                .starts_with(runtime.root.path().join("spills"))
        );
        assert_eq!(kept.bytes, original.len() as u64);
        let output = runtime.jobs.output(read.job).await;
        let head = output.test_bytes("/result/content").unwrap();
        assert!(head.len() < original.len() / 2 && original.as_bytes().starts_with(&head));

        let field = (read.job, "/result/content", 11_000);
        let later = page(&executor, agent, field).await.unwrap();
        assert_eq!(later["lines"], json!(["line 11000", "line 11001"]));
        assert_eq!(later["total_lines"], 12_000);
        std::fs::write(&path, lines("changed", 12_000)).unwrap();
        assert_eq!(page(&executor, agent, field).await.unwrap(), later);
        std::fs::write(&path, lines("short", 10)).unwrap();
        assert_eq!(page(&executor, agent, field).await.unwrap(), later);
        std::fs::remove_file(&path).unwrap();
        assert_eq!(page(&executor, agent, field).await.unwrap(), later);
        let saved = held(&runtime, &executor, read.job).await.unwrap();
        assert_eq!(saved["result"]["content"], original);
        std::fs::remove_file(kept.path.native()).unwrap();
        let gone = page(&executor, agent, field).await.unwrap_err();
        assert!(
            gone.ends_with("saved output for /result/content is no longer available"),
            "{gone}"
        );
        let whole = json!({"job": read.job});
        let again = executor.run_model(agent, "jobs", whole).await.unwrap();
        assert_eq!(again.output.value["result"]["content"], shown);
    }

    /// A session resumed with no grants reads back its own snapshots and streams
    /// without asking, even for a source outside the workspace.
    /// A script that calls a tool holds that call's fields whole.
    #[tokio::test]
    async fn a_resumed_session_reads_saved_streams_and_snapshots_without_asking() {
        use crate::tests::RecordingPolicy;
        use crate::tool::policy::PolicyDecision;
        let runtime = crate::tests::TestRuntime::new().await.spilling_past(4096);
        let granting = || {
            RecordingPolicy::deciding(|request| PolicyDecision::Allow {
                grants: request.proposed_grants().collect(),
            })
        };
        let agent = &runtime.agent;
        let executor = spilling(&runtime, granting());
        let ran = executor.run_model(agent, "exec", json!({"command": "seq 1 2000"}));
        let ran = ran.await.unwrap();
        // A file outside the workspace is asked for by itself.
        let outside = tempfile::tempdir().unwrap();
        let path = outside.path().join("big.log");
        let text: String = (1..=12_000).map(|line| format!("line {line}\n")).collect();
        std::fs::write(&path, &text).unwrap();
        let arguments = json!({"path": path});
        let read = executor.run_model(agent, "read", arguments.clone());
        let read = read.await.unwrap();

        // Grants last as long as their coordinator: a resumed session has none.
        let policy = granting();
        let resumed = spilling(&runtime, policy.clone());
        let stream = page(&resumed, agent, (ran.job, "/result/stdout", 1500));
        assert_eq!(stream.await.unwrap()["lines"], json!(["1500", "1501"]));
        let field = (read.job, "/result/content", 11_000);
        let later = page(&resumed, agent, field).await.unwrap();
        assert_eq!(later["lines"], json!(["line 11000", "line 11001"]));
        let whole = held(&runtime, &resumed, read.job).await.unwrap();
        assert_eq!(whole["result"]["content"], text);
        assert!(policy.requests.lock().unwrap().is_empty());

        let spec = skyhook_display::job::JobSpec {
            background: true,
            role: skyhook_display::job::JobRole::Script,
            ..crate::tests::job_spec("script")
        };
        let script = runtime.jobs.create(agent, spec).await.unwrap();
        let kind = crate::tool::catalog::InvocationKind::Script;
        let scripted =
            resumed.execute_as(kind, agent.clone(), "read", arguments, Some(script.id()));
        let scripted = scripted.await.unwrap();
        assert_eq!(scripted.output.value["result"]["content"], text);
    }

    /// A response body kept in a file is named to its caller, and is the session's own
    /// to read from then on: with no grant held, as the session stays open and once
    /// it is resumed.
    #[tokio::test]
    async fn a_fetch_body_kept_in_a_file_is_the_sessions_own_to_read() {
        use crate::tool::policy::PolicyDecision;
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let mut runtime = crate::tests::TestRuntime::new().await;
        let outside = tempfile::tempdir().unwrap();
        let spill = crate::job::output::Spill {
            root: Some(outside.path().join("spills")),
            bytes: 4096,
        };
        runtime.jobs = crate::job::JobManager::spilling(runtime.store.clone(), spill.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let body = "body\n".repeat(2000);
        let reply = format!(
            "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
        let serving = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = [0; 1024];
            while !request.windows(4).any(|end| end == b"\r\n\r\n") {
                assert_ne!(socket.read(&mut request).await.unwrap(), 0);
            }
            socket.write_all(reply.as_bytes()).await.unwrap();
        });
        // A read of a path outside the workspace that the policy is asked about is
        // refused.
        let policy = || {
            crate::tests::RecordingPolicy::deciding(|request| match &*request.tool {
                "read" => PolicyDecision::Deny {
                    reason: "asked".into(),
                },
                _ => PolicyDecision::allow(),
            })
        };
        let executor = spilling(&runtime, policy());
        let agent = runtime.agent.clone();
        let fetched = executor.run_model(&agent, "fetch", json!({"url": url}));
        let fetched = crate::tests::bounded(fetched).await.unwrap().output.value;
        crate::tests::bounded(serving).await.unwrap();
        let kept = &fetched["result"]["body"];
        assert_eq!(
            (&kept["kind"], &kept["bytes"]),
            (&json!("file"), &json!(body.len()))
        );
        let unasked = async |executor: &crate::tool::executor::ToolExecutor| {
            let read = executor.run_model(&agent, "read", json!({"path": kept["path"]}));
            let view = read.await.unwrap().output.value;
            let content = view["result"]["content"].as_str().unwrap();
            assert!(content.starts_with("body\n"), "{view}");
        };
        unasked(&executor).await;
        runtime.store.close().await.unwrap();
        let sessions = runtime.root.path().join("sessions");
        runtime.store = crate::session::tests::reopen(&sessions, runtime.store.id()).await;
        runtime.jobs = crate::job::JobManager::spilling(runtime.store.clone(), spill);
        unasked(&spilling(&runtime, policy())).await;
    }

    /// File inputs need read, saving a response needs write, and only callers
    /// with target selection may name a destination or a source target.
    #[test]
    fn file_alternatives_follow_capabilities() {
        use crate::tool::catalog::{InvocationKind, split_envelope};
        use skyhook_display::identity::{AgentId, SessionId};
        use skyhook_display::tool::policy::{Capability, CapabilitySet};
        let mut builder = crate::tool::ToolRegistryBuilder::default();
        super::filesystem(&mut builder).unwrap();
        super::fetch(&mut builder).unwrap();
        let registry = builder.build();
        let root = AgentId::root(SessionId::from_bytes([1; 16]));
        let location = super::ExecutionLocation::root(".".into());
        for read in [false, true] {
            for write in [false, true] {
                for targets in [false, true] {
                    let capabilities: CapabilitySet = [
                        Some(Capability::Network),
                        read.then_some(Capability::Read),
                        write.then_some(Capability::Write),
                        targets.then_some(Capability::Targets),
                    ]
                    .into_iter()
                    .flatten()
                    .collect();
                    let surface = registry.surface_for_agent(&capabilities, None, &root);
                    let admit = |name: &str, arguments: &Value, offered| {
                        let spec = surface.offered(name).unwrap();
                        let validator =
                            skyhook_tools::arguments::argument_validator(&spec.input_schema)
                                .unwrap();
                        let structural = spec.admit(InvocationKind::Model, arguments.clone());
                        assert_eq!(
                            (validator.is_valid(arguments), structural.is_ok()),
                            (offered, offered),
                            "{arguments} {capabilities:?}"
                        );
                        let tool = registry.get(name).unwrap();
                        let mut arguments = structural?;
                        split_envelope(spec, &tool, &mut arguments)?;
                        tool.admit(&arguments, &location).map(drop)
                    };
                    let check = |name: &str, arguments: Value, allowed| {
                        let result = admit(name, &arguments, allowed);
                        assert_eq!(
                            result.is_ok(),
                            allowed,
                            "{arguments} {capabilities:?}: {result:?}"
                        );
                    };
                    if write {
                        let description = &surface.offered("write").unwrap().description;
                        assert_eq!(description.contains("copy"), read);
                        assert_eq!(description.contains("source"), read);
                        check("write", json!({"path":"out","content":"text"}), true);
                        check(
                            "write",
                            json!({"path":"out","content":"text","target":"db"}),
                            targets,
                        );
                        check(
                            "replace",
                            json!({"path":"out","old":"a","new":"b","target":"db"}),
                            targets,
                        );
                        check("remove", json!({"path":"out","target":"db"}), targets);
                        check("remove", json!({"path":"out","target":null}), false);
                        check("write", json!({"path":"out","source":{"path":"in"}}), read);
                        check(
                            "write",
                            json!({"path":"out","source":{"path":"in","target":"db"}}),
                            read && targets,
                        );
                        // With read, the type decides exclusivity. Otherwise the
                        // schema itself must require string content.
                        for invalid in [json!({"path":"out"}), json!({"path":"out","content":null})]
                        {
                            let error = admit("write", &invalid, read).unwrap_err().to_string();
                            assert!(error.contains("content"), "{error}");
                            assert_eq!(error.contains("source"), read, "{error}");
                        }
                        let both = json!({"path":"out","content":"text","source":{"path":"in"}});
                        assert!(admit("write", &both, read).is_err());
                    }
                    let url = "https://example.org";
                    check("fetch", json!({"url":url}), true);
                    check(
                        "fetch",
                        json!({"url":url,"body":{"kind":"text","value":"text"}}),
                        true,
                    );
                    let body = json!({"kind":"file","path":"in"});
                    check("fetch", json!({"url":url,"body":body}), read);
                    check("fetch", json!({"url":url,"save_to":{"path":"out"}}), write);
                    let save = json!({"path":"out","overwrite":true});
                    check("fetch", json!({"url":url,"save_to":save}), write);
                    check(
                        "fetch",
                        json!({"url":url,"save_to":save,"body":body}),
                        write && read,
                    );
                }
            }
        }
    }

    /// Whether another description could take a write lock on SQLite's first-opener
    /// byte of the `-shm` behind `probe`, which every live connection holds shared. The
    /// probe stays open across checks: closing it would release those locks itself.
    fn shm_locked(probe: &std::fs::File) -> bool {
        use std::os::fd::AsRawFd as _;
        // SAFETY: an all-zero flock is a valid value of the C struct.
        let mut lock: libc::flock = unsafe { std::mem::zeroed() };
        lock.l_type = libc::F_WRLCK as _;
        lock.l_whence = libc::SEEK_SET as _;
        lock.l_start = 128;
        lock.l_len = 1;
        // SAFETY: the descriptor is open and `lock` outlives the call.
        assert_eq!(
            unsafe { libc::fcntl(probe.as_raw_fd(), libc::F_OFD_GETLK, &mut lock) },
            0
        );
        i32::from(lock.l_type) != libc::F_UNLCK
    }

    /// Opening and closing a live database's file would release SQLite's locks, which
    /// another process could then take as the database being unused: the tools' walks
    /// skip its files and a search of one is refused, both without opening them.
    #[tokio::test]
    async fn searches_skip_live_databases_and_leave_their_locks() {
        let runtime = crate::tests::TestRuntime::new().await;
        let root = runtime.root.path();
        std::fs::create_dir(root.join(".skyhook")).unwrap();
        std::fs::write(root.join(".skyhook/notes"), "needle\n").unwrap();
        let db =
            crate::db::Db::connect(&root.join(".skyhook/live.db"), crate::db::OpenMode::Create);
        let db = db.unwrap();
        db.query_row("PRAGMA journal_mode = WAL", Vec::new(), |_| Ok(()))
            .unwrap();
        db.batch("CREATE TABLE t(x TEXT); INSERT INTO t VALUES ('needle');")
            .unwrap();
        let shm = root.join(".skyhook/live.db-shm");
        let probe = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&shm)
            .unwrap();
        assert!(shm_locked(&probe));
        let mut builder = crate::tool::ToolRegistryBuilder::default();
        super::search(&mut builder).unwrap();
        let executor = runtime.executor(builder);
        let search =
            async |arguments: Value| executor.run_host(&runtime.agent, "search", arguments).await;
        // A temporary directory inside a checkout inherits its ignores, which may cover `.skyhook/`.
        let arguments = json!({"pattern":"needle","hidden":true,"no_ignore":true});
        let found = search(arguments).await.unwrap().output.value;
        let found: Vec<_> = found["matches"].as_object().unwrap().keys().collect();
        assert_eq!(found, [".skyhook/notes"]);
        let refused = search(json!({"path": ".skyhook/live.db-shm", "pattern":"needle"})).await;
        assert!(refused.unwrap_err().to_string().contains("holds open"));
        assert!(shm_locked(&probe));
    }
}
