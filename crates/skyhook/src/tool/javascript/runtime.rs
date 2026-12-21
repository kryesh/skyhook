//! Script execution and the host side of its tool calls.

use std::{io::Write as _, sync::Arc};

use futures_util::FutureExt;
use serde_json::Value;
use tokio::sync::Mutex;

use super::{
    bridge::{Absent, Config, Finished, HostRequest, HostResponse, Presented, Returned},
    engine::MemoryLimits,
    errors::{JsError, javascript_error},
    isolate::{self, Host},
    result::script_output,
    source::{FILENAME, MAX_SOURCE_BYTES, SubmittedSource},
};

use crate::tool::catalog::InvocationKind;
use crate::{
    job::{
        Issuing,
        output::{CompletedCapture, HostOutput, annotate, fill_absent},
    },
    tool::{
        ToolContext, ToolError, ToolOutput,
        executor::{ToolExecutor, failure_response},
    },
};
use skyhook_base::failure::{Effects, Operation, Subject};
use skyhook_display::job::JOB_VIEW_SCHEMAS;
use skyhook_media::ImageRef;
use skyhook_tools::diagnostic::PartialContext;
use skyhook_tools::{
    diagnostic::FailureSite,
    output::{FieldPointer, OutputContext, OutputWriter, TextCaptureField},
};

struct ConsoleWriters {
    context: OutputContext,
    log: OutputWriter,
    stderr: Option<OutputWriter>,
}

/// Lines are kept as the script logs them and written out each time it waits or
/// the console closes, so a loop that logs costs no write per line.
#[derive(Clone)]
pub(super) struct ScriptConsole(Arc<std::sync::Mutex<ConsoleWriters>>);

impl ScriptConsole {
    pub(super) fn log(&mut self, line: &str, stderr: bool) -> Result<(), String> {
        let mut console = self.0.lock().expect("console lock poisoned");
        let failure = |error: std::io::Error, operation| {
            console_failure(error.into(), operation, Effects::OutputIncomplete).to_string()
        };
        let writer = if !stderr {
            &mut console.log
        } else if let Some(writer) = &mut console.stderr {
            writer
        } else {
            // The isolate has its own thread. Reserve a second capture only on first use.
            let capture = console.context.text_capture(TextCaptureField::Stderr);
            let capture = tokio::runtime::Handle::current()
                .block_on(capture)
                .map_err(|error| failure(error, Operation::CreateCapture))?;
            console.stderr.insert(capture.open())
        };
        writeln!(writer, "{line}").map_err(|error| failure(error, Operation::WriteCapture))
    }

    /// Each writer reports its own failure at its next line or its close.
    pub(super) fn flush(&mut self) {
        let mut console = self.0.lock().expect("console lock poisoned");
        let _ = console.log.flush();
        if let Some(stderr) = &mut console.stderr {
            let _ = stderr.flush();
        }
    }

    /// Close both writers before settlement, keeping each capture even if the other failed.
    async fn close(self, output: &HostOutput) -> (Vec<CompletedCapture>, Option<std::io::Error>) {
        let console = Arc::into_inner(self.0)
            .expect("the script released its console")
            .into_inner()
            .expect("console lock poisoned");
        let mut failure = None;
        let finished =
            [Some(console.log), console.stderr].map(|writer| match writer?.close_nonempty() {
                Ok(finished) => finished,
                Err(error) => {
                    failure.get_or_insert(error);
                    None
                }
            });
        let captures = console
            .context
            .settle()
            .await
            .and_then(|()| output.selected(finished.into_iter().flatten()));
        match captures {
            Ok(captures) => (captures, failure),
            Err(error) => (Vec::new(), Some(error)),
        }
    }
}

/// Execute into the owning job's capture; native callers hydrate only when collecting the job.
pub(crate) async fn evaluate_captured(
    source: String,
    executor: ToolExecutor,
    context: ToolContext,
    limits: MemoryLimits,
) -> Result<ToolOutput, ToolError> {
    let output = HostOutput::new(context.jobs(), context.job()).await;
    let captures = output.context();
    let log = captures
        .text_capture(TextCaptureField::Console)
        .await
        .map_err(|error| {
            console_failure(error.into(), Operation::CreateCapture, Effects::NotStarted)
                .with_result(script_output(Value::Null, None))
        })?;
    let console = ScriptConsole(Arc::new(std::sync::Mutex::new(ConsoleWriters {
        context: captures,
        log: log.open(),
        stderr: None,
    })));
    let result = evaluate_inner(source, executor, context, console.clone(), limits).await;
    let (captures, failure) = console.close(&output).await;
    finish_evaluation(result, captures, failure)
}

fn finish_evaluation(
    result: Result<ToolOutput, ToolError>,
    captures: Vec<CompletedCapture>,
    failure: Option<std::io::Error>,
) -> Result<ToolOutput, ToolError> {
    match result {
        Ok(output) => {
            let output = output.with_captures(captures);
            match failure {
                None => Ok(output),
                Some(error) => Err(console_failure(
                    error.into(),
                    Operation::FinishCapture,
                    Effects::OutputIncomplete,
                )
                .with_result(output)),
            }
        }
        Err(error) => {
            let (mut diagnostic, output) = error.into_facts();
            if failure.is_some() {
                // Keep the primary outcome and summary, recording the incomplete output.
                diagnostic.context = diagnostic.context.effects(Effects::OutputIncomplete);
            }
            let output = output.map(|output| output.with_captures(captures));
            Err(ToolError::from_facts(diagnostic, output))
        }
    }
}

/// Rendered into script-visible text as well as returned, so the site is explicit.
fn console_failure(error: ToolError, operation: Operation, effects: Effects) -> ToolError {
    let console = PartialContext::new(operation, Subject::Label("script console".into()));
    error.or(console.effects(effects)).at(FailureSite::Host)
}

async fn evaluate_inner(
    source: String,
    executor: ToolExecutor,
    context: ToolContext,
    console: ScriptConsole,
    limits: MemoryLimits,
) -> Result<ToolOutput, ToolError> {
    if source.len() > MAX_SOURCE_BYTES {
        return Err(javascript_error(JsError::SourceTooLarge));
    }
    let surface = executor.surface_for_agent(context.agent());
    let source = SubmittedSource::new(&source);
    let config = Config {
        builders: super::bridge::script_calls(&surface),
        terminal: (skyhook_display::job::JobState::ALL.into_iter())
            .filter(|state| state.is_terminal())
            .collect(),
        filename: FILENAME,
    };
    let config = serde_json::to_string(&config)
        .map_err(|error| javascript_error(JsError::Initialization(error.to_string())))?;
    let images = Arc::new(Mutex::new(Vec::<ImageRef>::new()));
    let request = {
        let (executor, context, images) = (executor.clone(), context.clone(), images.clone());
        move |request| {
            // Counted at the JS call, so calls issued together are all published
            // before any of them can see its siblings.
            let issuing = Issuing::new(executor.jobs(), context.job());
            let (executor, context, images) = (executor.clone(), context.clone(), images.clone());
            self::request(request, issuing, executor, context, images).boxed()
        }
    };
    let stop = context.cancellation_token().child_token();
    let host = Host::new(request, console, limits, stop);
    let (result, mut calls) = isolate::run(source, config, host).await;
    if context.is_cancelled() {
        // Cancellation terminates JavaScript and ends the calls in flight. The
        // script may settle first, or await what can no longer settle; either way
        // its calls are driven to their end, so none outlives it.
        while calls.join_next().await.is_some() {}
        return Err(javascript_error(JsError::Cancelled));
    }
    // Calls the script left unawaited end with it.
    drop(calls);
    let Finished { returned, failure } = result.map_err(javascript_error)?;
    if let Some(failure) = failure {
        let returned = Box::new(returned);
        return Err(javascript_error(JsError::Failure { failure, returned }));
    }
    let Returned { value, presented } = returned;
    let mut images = std::mem::take(&mut *images.lock().await);
    images.sort();
    images.dedup();
    Ok(script_output(value, None)
        .with_images(images)
        .with_presented(presented.into_iter().collect()))
}

/// A tool call or receive the script requested, answered as the JSON it reads.
async fn request(
    request: String,
    issuing: Issuing,
    executor: ToolExecutor,
    context: ToolContext,
    images: Arc<Mutex<Vec<ImageRef>>>,
) -> String {
    let response = match serde_json::from_str(&request) {
        Err(error) => HostResponse::Failed {
            error: error.to_string(),
        },
        Ok(HostRequest::Call { name, arguments }) => {
            let parent = Some(context.job());
            // Failures before and after the job exists are ordinary
            // tool responses rather than JS exceptions.
            let failed = |error| failure_response(error, context.diagnostic_viewer());
            let created = executor
                .create(
                    InvocationKind::Script,
                    context.agent().clone(),
                    &name,
                    Value::Object(arguments),
                    parent,
                )
                .await;
            drop(issuing);
            let (mut output, schema) = match created {
                Ok(created) => {
                    let reported = executor.run_reported(created, parent).await;
                    context.read(reported.acknowledges).await;
                    let output = match reported.outcome {
                        Ok(result) => result.output,
                        Err(error) => failed(error),
                    };
                    (output, reported.schema)
                }
                Err(error) => (failed(error), None),
            };
            if !output.images.is_empty() {
                images.lock().await.append(&mut output.images);
            }
            script_view(output, schema.as_deref())
        }
        Ok(HostRequest::Receive) => {
            drop(issuing);
            let result = match executor.jobs().is_background(context.job()).await {
                Ok(true) => context.receive().await.map_err(|error| error.to_string()),
                Ok(false) => {
                    Err("receive() requires the script tool to be invoked with bg: true".to_owned())
                }
                Err(error) => Err(error.to_string()),
            };
            match result {
                Ok(value) => HostResponse::Ok {
                    value,
                    presented: Presented::new(),
                    absent: Absent::new(),
                },
                Err(error) => HostResponse::Failed { error },
            }
        }
    };
    serde_json::to_string(&response).expect("a host response has only string keys")
}

/// A response as scripts see it: its own fields presented as its schema declares,
/// the rest as its output presents them, and each member its schemas declare but
/// it lacks as `null`, or as the value they declare its absence stands for.
/// `result` is the schema its result follows, when known.
fn script_view(output: ToolOutput, result: Option<&Value>) -> HostResponse {
    let view = &JOB_VIEW_SCHEMAS.view;
    let (mut value, mut presented) = (output.value, output.presented);
    annotate(&value, &FieldPointer::root(), view, &mut presented, None);
    let mut absent = match (result, value.get_mut("result")) {
        (Some(schema), Some(result)) => fill_absent(result, &FieldPointer::result(), schema),
        _ => Absent::new(),
    };
    absent.extend(fill_absent(&mut value, &FieldPointer::root(), view));
    let presented = presented
        .fields()
        .map(|(field, shown)| (field.clone(), shown));
    HostResponse::Ok {
        value,
        presented: presented.collect(),
        absent,
    }
}

#[cfg(test)]
mod tests {
    use std::assert_matches;

    use crate::tests::TestRuntime;
    use schemars::JsonSchema;
    use serde::Deserialize;
    use serde_json::{Value, json};

    use super::*;
    use crate::tests::{assert_loaded, bounded, image_runtime, script};
    use crate::tool::ToolRegistryBuilder;
    use crate::tool::catalog::ToolOptions;
    use crate::tool::javascript::bridge::Failure;
    use crate::tool::javascript::tests::{
        Echo, TestScope, evaluate_wrapper, evaluate_wrapper_envelope,
    };
    use skyhook_base::failure::IoKind;
    use skyhook_display::job::JobState;
    use skyhook_tools::diagnostic::Cause;

    #[tokio::test]
    async fn local_source_and_sleep_limits_fail_before_user_effects() {
        let scope = TestScope::plain().await;
        let oversized = " ".repeat(MAX_SOURCE_BYTES + 1);
        let diagnostic = scope.evaluate(&oversized).await.unwrap_err().diagnostic();
        assert_eq!(diagnostic.context.operation, Operation::Validate);
        assert_eq!(diagnostic.context.effects, Effects::NotStarted);
        let output = scope
            .evaluate(
                r#"
            function rejects(call) {
                try { call(); } catch (error) { return error instanceof TypeError; }
                return false;
            }
            await sleep(0);
            return [-1, NaN, Infinity, Number.MAX_VALUE, "10"].every(ms => rejects(() => sleep(ms)))
                && [setTimeout, setInterval].every(set => rejects(() => set(() => {}, 1e22)));
        "#,
            )
            .await
            .unwrap();
        assert_eq!(output.value["value"], true);
    }

    #[tokio::test]
    async fn lazy_builders_execute_once_and_independent_calls_overlap() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let calls = Arc::new(AtomicUsize::new(0));
        let gate = Arc::new(tokio::sync::Barrier::new(2));
        let mut builder = ToolRegistryBuilder::default();
        builder
            .register::<Echo>(
                "echo",
                "echo",
                ToolOptions::default().result::<String>(),
                crate::tests::serving({
                    let calls = calls.clone();
                    move |_context, input: Echo| {
                        let gate = gate.clone();
                        calls.fetch_add(1, Ordering::SeqCst);
                        async move {
                            gate.wait().await;
                            Ok(input.value)
                        }
                    }
                }),
            )
            .unwrap();
        let scope = TestScope::new(builder).await;
        // Two equivalent builders must execute independently; reusing one must not execute again.
        let source = "const x=tool.echo({value:'a'}); return [x,x,tool.echo({value:'a'})];";
        // Each call waits for the other, so only overlapping calls finish.
        let output = bounded(scope.evaluate(source)).await.unwrap();
        let responses = output.value["value"].as_array().unwrap();
        assert_eq!(responses.len(), 3);
        for response in responses {
            assert_eq!(response["result"], "a");
        }
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    /// A returned response, or the result taken from one, keeps the presentations
    /// its tool's result schema declares.
    #[tokio::test]
    async fn returned_tool_results_keep_their_declared_presentations() {
        #[derive(serde::Serialize, JsonSchema)]
        struct Streams {
            #[schemars(transform = skyhook_tools::output::ends)]
            stdout: String,
            #[schemars(transform = skyhook_tools::output::complete)]
            note: String,
        }
        let mut builder = ToolRegistryBuilder::default();
        builder
            .register::<Echo>(
                "streams",
                "streams",
                ToolOptions::default().result::<Streams>(),
                crate::tests::serving(|_, input: Echo| async move {
                    Ok(Streams {
                        stdout: input.value,
                        note: String::new(),
                    })
                }),
            )
            .unwrap();
        let scope = TestScope::new(builder).await;
        let source = "const full = await tool.streams({value:'x'});
const extracted = (await tool.streams({value:'y'})).result;
return {full, extracted};";
        let presented = scope.evaluate(source).await.unwrap().presented;
        let fields = [
            "/result/value/extracted/stdout",
            "/result/value/full/result/stdout",
        ];
        assert!(
            presented
                .ends()
                .iter()
                .map(|field| field.as_str())
                .eq(fields)
        );
        for field in [
            "/result/value/extracted/note",
            "/result/value/full/result/note",
        ] {
            let field: skyhook_tools::output::FieldPointer = field.parse().unwrap();
            assert!(presented.complete().contains(&field), "{field:?}");
        }
    }

    /// The script tool is hidden and rejected inside scripts, and denied
    /// operations keep their metadata in exceptions and uncaught details.
    #[tokio::test]
    async fn hidden_script_tool_and_denials_surface_structured_failures() {
        #[derive(Deserialize, JsonSchema)]
        struct NestedScript {
            source: String,
        }
        let mut builder = ToolRegistryBuilder::default();
        builder
            .register::<NestedScript>(
                "script",
                "script",
                ToolOptions::default()
                    .script_unavailable()
                    .result::<Value>(),
                crate::tests::serving(|_context, input: NestedScript| async move {
                    Ok(json!({"source": input.source}))
                }),
            )
            .unwrap()
            .register::<Echo>(
                "deny",
                "test denial",
                ToolOptions::default().result::<String>(),
                crate::tests::serving::<Echo, String, _>(|_, _| async {
                    Err(crate::tool::ToolError::denied("user reason"))
                }),
            )
            .unwrap();
        let scope = TestScope::new(builder).await;
        let context = &scope.context;
        let unavailable = scope
            .executor
            .create(
                InvocationKind::Script,
                context.agent().clone(),
                "script",
                json!({"source": "return null;"}),
                Some(context.job()),
            )
            .await
            .err()
            .expect("script is unavailable even to direct bridge calls");
        let unavailable = failure_response(unavailable, context.diagnostic_viewer()).value;
        assert_eq!(unavailable["state"], "failed");
        assert!(
            unavailable["error"]
                .as_str()
                .unwrap()
                .contains("not available in scripts")
        );
        let source = r#"
const deniedResponse = await tool.deny({value:"x"});
const imported = await import("skyhook:tools").then(() => true, () => false);
return {visible: typeof tool.script, imported, deniedResponse};
"#;
        let output = scope.evaluate(source).await.unwrap();
        let value = &output.value["value"];
        assert_eq!(value["visible"], "undefined");
        assert_eq!(value["imported"], false);
        assert_eq!(value["deniedResponse"]["state"], "failed");
        // A returned response keeps its error whole in the script's presentation.
        let error: skyhook_tools::output::FieldPointer =
            "/result/value/deniedResponse/error".parse().unwrap();
        assert!(output.presented.complete().contains(&error));
        assert!(
            value["deniedResponse"]["error"]
                .as_str()
                .unwrap()
                .contains("user reason")
        );
        let error = scope
            .evaluate("(await tool.deny({value:'x'})).unwrap();")
            .await
            .unwrap_err();
        let (diagnostic, Some(output)) = error.into_parts() else {
            panic!("expected nested failure details")
        };
        assert_matches!(diagnostic.cause, Cause::Message(_));
        // The failed response is referenced by its job, not embedded again.
        let failure = &output.value["failure"];
        assert_eq!(failure["code"], "permission_denied");
        assert_eq!(
            failure.as_object().unwrap().keys().collect::<Vec<_>>(),
            ["job", "code"]
        );
    }

    #[tokio::test]
    async fn script_failures_report_submitted_source_positions_only() {
        let scope = TestScope::echo().await;
        for (source, expected) in [
            (
                "throw new TypeError('boom');",
                "TypeError: boom at line 1:7",
            ),
            (
                "\n\nfunction fail() {\n  throw new Error('boom');\n}\nfail();",
                "boom at fail (line 4:9) at line 6:1",
            ),
            // A failing getter does not replace the error that was thrown.
            (
                "const error = new Error('primary'); Object.defineProperty(error, 'hostile', \
                 {enumerable:true, get() {throw new Error('secondary');}}); throw error;",
                "primary at line 1:15",
            ),
            // Continuations after an await keep their callers' frames.
            (
                "async function inner() {\n  await sleep(0);\n  throw new Error('deep');\n}\n\
                 async function outer() {\n  await inner();\n}\nawait outer();",
                "deep at inner (line 3:9) at async outer (line 6:3) \
                 at async line 8:1",
            ),
            // Runtime frames converting a nested argument do not crowd out the call's.
            (
                "const deep = {a: {b: {c: {d: {e: {f: Symbol()}}}}}};\ntool.echo({value: deep});",
                "TypeError: tool.echo argument has a symbol at $.value.a.b.c.d.e.f at line 2:6",
            ),
        ] {
            let failed = scope.evaluate(source).await;
            let (diagnostic, _) = failed.unwrap_err().into_parts();
            assert_eq!(diagnostic.context.effects, Effects::Unknown, "{source}");
            assert_eq!(
                diagnostic.cause,
                Cause::Message(expected.into()),
                "{source}"
            );
        }
        // Only the thrown error's other properties remain as failure details, and
        // only an exception's own stack is filtered.
        let source = "const error = new Error('outer', {cause:new Error('inner')}); \
                      error.output = {stack:'data'}; throw error;";
        let (_, Some(output)) = scope.evaluate(source).await.unwrap_err().into_parts() else {
            panic!("expected JavaScript failure output");
        };
        assert_eq!(
            output.value["failure"],
            json!({"output": {"stack":"data"}, "cause": {"name":"Error", "message":"inner",
                   "stack":"    at line 1:41"}})
        );
        // A returned value that does not convert keeps what did.
        let (_, Some(output)) = scope
            .evaluate("return {kept: 1, nested: {stdout: () => 0}};")
            .await
            .unwrap_err()
            .into_parts()
        else {
            panic!("expected JavaScript failure output");
        };
        assert_eq!(
            output.value["value"],
            json!({"kept":1, "nested":{"stdout":null}})
        );
        // A host script's failure is its execution's, at the host.
        let runtime = TestRuntime::new().await;
        let (executor, _slot) =
            crate::tests::tool_executor(runtime.jobs.clone(), runtime.root.path());
        let source = json!({"source": "return {nested: () => 0};"});
        let failed = executor.run_host(&runtime.agent, "script", source).await;
        let diagnostic = failed.unwrap_err().diagnostic();
        assert_eq!(diagnostic.context.operation, Operation::Execute);
        assert_eq!(diagnostic.context.site, FailureSite::Host);
        assert_matches!(&diagnostic.cause, Cause::Message(message) if message.contains("a function at $.nested")
        );
    }

    #[tokio::test]
    async fn console_replaces_unpaired_surrogates() {
        let scope = TestScope::plain().await;
        let saved = scope.executor.jobs().output(scope.context.job()).await;
        let _output = scope
            .evaluate(r"console.log('\uD800', new Error('\uDC00')); return 1;")
            .await
            .unwrap();
        let console = saved.test_bytes("/result/console").unwrap();
        assert_eq!(console, "\u{fffd} \u{fffd}\n    at line 1:23\n".as_bytes());
    }

    /// The script reads its own diagnostics while running. Later writes show up
    /// on the saved page, not in the snapshot it returned, even past the spill limit.
    #[tokio::test]
    async fn script_stderr_pages_while_running_and_after_completion() {
        let runtime = TestRuntime::new().await.spilling_past(4096);
        let (executor, _slot) =
            crate::tests::tool_executor(runtime.jobs.clone(), runtime.root.path());
        let agent = &runtime.agent;
        let source = r#"
            const job = await receive();
            console.error("x".repeat(4096));
            console.log("progress");
            console.error("warning", {n:1});
            const live = await tool.jobs({job, field:"/result/stderr", start:2});
            console.error("done");
            return live.presentation.preview.lines;
        "#;
        let job = script(&executor, agent, source.into(), true).await.job;
        runtime.jobs.send(job, json!(job)).await.unwrap();
        bounded(runtime.jobs.wait(job, true)).await.unwrap();
        let whole = executor
            .run_model(agent, "jobs", json!({"job":job}))
            .await
            .unwrap();
        let view = whole.output.value;
        assert_eq!(view["state"], "completed", "{view}");
        let warning = r#"warning {"n":1}"#;
        assert_eq!(view["result"]["value"], json!([warning]));
        assert_eq!(view["result"]["console"], "progress\n");
        let args = json!({"job":job, "field":"/result/stderr", "start":2});
        let page = executor
            .run_model(agent, "jobs", args)
            .await
            .unwrap()
            .output
            .value;
        assert_eq!(
            page["presentation"]["preview"]["lines"],
            json!([warning, "done"])
        );
    }

    #[tokio::test]
    async fn script_capture_initialization_failure_is_host_io_before_javascript() {
        let scope = TestScope::plain().await;
        let reserved = HostOutput::new(scope.context.jobs(), scope.context.job()).await;
        let _held = (reserved.context().text_capture(TextCaptureField::Console))
            .await
            .unwrap();
        let error = scope
            .evaluate("throw new Error('must not execute');")
            .await
            .unwrap_err();
        let diagnostic = error.diagnostic();
        assert_eq!(diagnostic.context.operation, Operation::CreateCapture);
        assert_eq!(diagnostic.context.effects, Effects::NotStarted);
        assert_matches!(diagnostic.cause, Cause::Io(_));
    }

    #[test]
    fn script_console_finalization_preserves_primary_failure_and_known_output() {
        // One primary with failure details and one without any output.
        for error in [
            javascript_error(JsError::Failure {
                failure: Failure {
                    message: "primary failure".into(),
                    details: Some(serde_json::Map::from_iter([("job".into(), json!(3))])),
                },
                returned: Box::default(),
            }),
            javascript_error(JsError::Cancelled),
        ] {
            let (expected, expected_output) = error.into_parts();
            let mut incomplete = expected.clone();
            incomplete.context.effects = Effects::OutputIncomplete;
            // Check both failed and successful console finalization against the same primary.
            for (console, diagnostic) in [
                (Some(std::io::ErrorKind::BrokenPipe.into()), &incomplete),
                (None, &expected),
            ] {
                let primary = ToolError::from_diagnostic(expected.clone(), expected_output.clone());
                let (actual, output) = finish_evaluation(Err(primary), Vec::new(), console)
                    .unwrap_err()
                    .into_parts();
                assert_eq!(&actual, diagnostic);
                assert_eq!(
                    output.map(|output| output.value),
                    expected_output.as_ref().map(|output| output.value.clone())
                );
            }
        }
        let (diagnostic, output) = finish_evaluation(
            Ok(script_output(json!({"computed": 42}), None)),
            Vec::new(),
            Some(std::io::Error::from(std::io::ErrorKind::BrokenPipe)),
        )
        .unwrap_err()
        .into_parts();
        assert_eq!(diagnostic.context.operation, Operation::FinishCapture);
        assert_eq!(diagnostic.context.effects, Effects::OutputIncomplete);
        assert_matches!(
            diagnostic.cause,
            Cause::Io(skyhook_base::failure::OsError {
                kind: IoKind::BrokenPipe,
                ..
            })
        );
        assert_eq!(output.unwrap().value, json!({"value":{"computed":42}}));
    }

    #[test]
    fn work_pool_accepts_native_arrays_completion_order_and_early_close() {
        // A failure whatever is thrown still settles its task.
        let value = evaluate_wrapper(
            r#"
const values = [2, 3];
const pooled = [], settled = [];
for await (const result of new WorkPool(2).map(values, async value => value * 2)) pooled.push(result);
const tasks = values.map(value => async () => {
  if (value === 3) throw new Error("three");
  return value * 3;
});
for await (const result of new WorkPool(2).run(tasks)) settled.push(result);
const thrown = [{tag: "structured"}, Object.create(null), {get message() { throw 0; }}];
for await (const {index, error} of new WorkPool(1).run(thrown.map(value => () => { throw value; }))) {
  settled.push({index, same: error === thrown[index]});
}
let rejected = false;
try { new WorkPool(1).map(values, null); } catch (error) { rejected = error instanceof TypeError; }
return {values, pooled, settled, rejected};
"#,
        );
        assert_eq!(
            value,
            json!({
                "values": [2, 3],
                "pooled": [{ "index":0, "value":4 }, { "index":1, "value":6 }],
                "settled": [
                    {"index":0,"value":6}, {"index":1,"error":{"name":"Error","message":"three"}},
                    {"index":0,"same":true}, {"index":1,"same":true}, {"index":2,"same":true},
                ],
                "rejected": true,
            })
        );
        let value = evaluate_wrapper(
            r#"
const gates = Array.from({length:4}, () => {
  let resolve; const promise = new Promise(done => { resolve = done; });
  return {promise, resolve};
}), started = [];
const iterator = new WorkPool(2).map(gates, async (gate, index) => {
  started.push(index);
  const value = await gate.promise;
  if (value === "fail") throw new Error("late failure");
  return value;
});
const pending = iterator.next(); gates[1].resolve("second");
const first = await pending;
const next = iterator.next(); gates[2].resolve("third");
const second = await next;
const closing = iterator.return(); gates[0].resolve("fail");
await closing;
return {first, second, started};
"#,
        );
        assert_eq!(value["first"]["value"]["index"], 1);
        assert_eq!(value["second"]["value"]["index"], 2);
        assert_eq!(value["started"], json!([0, 1, 2]));
    }

    /// A feed refills from `next` as items complete, keeps the items beyond its free slots
    /// for later, never runs one key twice at once, returns failures and wake-ups as
    /// values, and releases a wake still pending when it ends.
    #[test]
    fn work_pool_feeds_ready_items_by_key() {
        let value = evaluate_wrapper(
            r#"
const queue = [{key: "a", n: 1}, {key: "b", n: 2}, {key: "a", n: 3}, {key: "c", n: 4}];
const asked = [], order = [], live = new Set();
let overlap = false, released = 0, wakes = 0;
const gates = new Map();
const feed = new WorkPool(2).feed(async (running, free) => {
  asked.push(free);
  return queue.splice(0, queue.length);
}, async item => {
  if (live.has(item.key)) overlap = true;
  live.add(item.key);
  await new Promise(resolve => gates.set(item.n, resolve));
  live.delete(item.key);
  if (item.n === 4) throw new Error("four");
  return item.n;
}, {wake: () => {
  wakes++;
  if (wakes === 1) return "ping";
  return Object.defineProperty(new Promise(() => {}), "release", {value: () => released++});
}});
const open = () => { for (const [n, resolve] of gates) { gates.delete(n); resolve(); return; } };
for await (const r of feed) {
  order.push("wake" in r ? {wake: r.wake} : r.error ? {key: r.key, error: r.error} : {key: r.key, value: r.value});
  await sleep(0);
  open();
}
return {order, asked, overlap, released, wakes};
"#,
        );
        assert_eq!(
            value,
            json!({
                "order": [
                    {"wake":"ping"}, {"key":"a","value":1}, {"key":"b","value":2},
                    {"key":"a","value":3}, {"key":"c","error":{"name":"Error","message":"four"}},
                ],
                "asked": [2, 1, 2],
                "overlap": false,
                "released": 1,
                "wakes": 2,
            })
        );
    }

    /// `JSON.parse` given a value a tool already decoded returns a copy of it, reviver applied.
    #[test]
    fn json_parse_takes_a_decoded_value_as_itself() {
        let source = "const decoded = {a: [1, {b: 2}]}; const copy = JSON.parse(decoded);
copy.a.push(3);
const revived = JSON.parse({n: 1}, (_, x) => typeof x === 'number' ? x + 1 : x);
return {copy, decoded, revived, text: JSON.parse('[1]')};";
        assert_eq!(
            evaluate_wrapper(source),
            json!({"copy": {"a": [1, {"b": 2}, 3]}, "decoded": {"a": [1, {"b": 2}]},
                   "revived": {"n": 2}, "text": [1]})
        );
    }

    #[test]
    fn response_methods_are_runtime_only_and_do_not_decorate_user_json() {
        let result = evaluate_wrapper(
            r#"
const payload = {id:7, state:"completed", result:null};
const response = await tool.echo({value:payload});
const encoded = JSON.stringify(response);
const received = await receive();
let logged;
__skyhookConsoleLog = message => { logged = message; };
console.log(response);
return {
  response, encoded, logged,
  nonEnumerable:!Object.getOwnPropertyDescriptor(response, "unwrap").enumerable,
  samePayload:response.unwrap() === response.result,
  plainPayload:typeof response.result.unwrap === "undefined"
    && typeof response.result.value.unwrap === "undefined",
  plainReceive:typeof received.unwrap === "undefined", received,
};
"#,
        );
        for key in [
            "nonEnumerable",
            "samePayload",
            "plainPayload",
            "plainReceive",
        ] {
            assert_eq!(result[key], true, "{key}: {result}");
        }
        let response = &result["response"];
        for key in ["encoded", "logged"] {
            assert_eq!(
                serde_json::from_str::<Value>(result[key].as_str().unwrap()).unwrap(),
                *response
            );
        }
        assert_eq!(result["received"], json!({"id":99,"state":"completed"}));
    }

    /// `unwrap()` returns a completed view's result, its state absent or not, and
    /// throws with the view for any other state.
    #[test]
    fn unwrap_returns_completed_results_and_throws_otherwise() {
        let result = evaluate_wrapper(
            r#"
const results = [];
const settled = {"/state": "completed"};
for (const [value, absent] of [
  [{result:{value:42}}, settled], [{}, settled], [{id:8, state:"completed", result:null}],
  [{id:9, state:"failed", error:"boom", result:{partial:true}, meta:{code:"permission_denied"}}],
  [{state:"failed", error:"unadmitted"}],
  [{id:10, state:"running"}],
]) {
  __skyhookHostCall = () => JSON.stringify({outcome:"ok", value, presented:{}, absent});
  const response = await tool.echo({value:null});
  try { results.push({value:response.unwrap()}); }
  catch (error) {
    results.push({message:error.message, sameResponse:error.response === response,
                  output:error.output ?? "absent", own:{...error}});
  }
}
return results;
"#,
        );
        assert_eq!(
            result,
            json!([
                {"value":{"value":42}},
                {"value":null},
                {"value":null},
                {"message":"boom", "sameResponse":true, "output":{"partial":true},
                 "own":{"job":9, "code":"permission_denied"}},
                {"message":"unadmitted", "sameResponse":true, "output":"absent", "own":{}},
                {"message":"job 10 is not completed (state: running)", "sameResponse":true,
                 "output":"absent", "own":{"job":10}}
            ])
        );
    }

    #[test]
    fn returns_await_thenables_convert_errors_and_report_each_unconvertible_member() {
        let value = evaluate_wrapper(
            r#"
const error = new TypeError("bad", {cause: "why"});
error.code = 7;
class Point { y = 2; [Symbol("hidden")] = 3; get inherited() { return 4; } }
class Again { kept = 1; toJSON() { return "again"; } }
class Itself { kept = 1; toJSON() { return this; } }
// A serializer naming the parent it meets again, which JSON.stringify accepts.
class TreeNode {
  constructor(id, parent) { this.id = id; this.parent = parent; this.children = []; parent?.children.push(this); }
  toJSON(key) { return key === "parent" ? this.id : {id: this.id, parent: this.parent ?? null, children: this.children}; }
}
const tree = new TreeNode(1);
new TreeNode(2, tree);
// A serializer that ends by remembering what it has given.
const seen = new WeakSet();
const node = {toJSON() { if (seen.has(this)) return "[seen]"; seen.add(this); return {node: this}; }};
return {
  awaited: [Promise.resolve(1), (async () => ({inner: tool.echo({value: "nested"})}))(),
            Object.assign(() => 0, {then: resolve => resolve(2)})],
  error, text: "\uD800", "a.b": [null], url: new URL("https://example.com/"),
  dates: [new Date(0), new Date(NaN)], big: 12345678901234567890n, numbers: [NaN, -Infinity],
  typed: [new Uint8Array([1, 2]), new Float64Array([0.5, NaN]), new BigInt64Array([-1n])],
  buffers: [new Uint16Array([0x0201]).buffer, new DataView(new Uint8Array([1, 2, 3]).buffer, 1)],
  set: new Set([1, "a", 1]), regexp: /x+/g, boxed: [Object(1), Object("s"), Object(false), Object(5n)],
  maps: [new Map([["a", 1], [2, new Set([3])]]), new Map([[{k: 1}, "object"]]), new Map([[1, "n"], ["1", "s"]])],
  point: Object.defineProperty(new Point(), "x", {enumerable: true, get: () => 1}),
  custom: {toJSON: key => ({key, at: new Date(0)})},
  absent: {toJSON: () => undefined}, absences: [{toJSON: () => undefined}, Promise.resolve()],
  replaced: [{toJSON: () => new Again()}, {toJSON: async () => new Again()}],
  shared: new SharedArrayBuffer(2),
  itself: new Itself(), proto: JSON.parse('{"__proto__": {"kept": 1}}'), tree, stateful: {node},
};
"#,
        );
        assert_eq!(
            value,
            json!({
                "awaited": [1, {"inner": {"id":1, "state":"completed", "result":{"value":"nested"}}}, 2],
                "error": {"code":7, "name":"TypeError", "message":"bad", "cause":"why"},
                "text": "\u{fffd}",
                "a.b": [null],
                "url": "https://example.com/",
                "dates": ["1970-01-01T00:00:00.000Z", null],
                "big": "12345678901234567890",
                "numbers": [null, null],
                "typed": [[1, 2], [0.5, null], ["-1"]],
                "buffers": [[1, 2], [2, 3]],
                "set": [1, "a"],
                "regexp": "/x+/g",
                "boxed": [1, "s", false, "5"],
                "maps": [{"a": 1, "2": [3]}, [[{"k": 1}, "object"]], [[1, "n"], ["1", "s"]]],
                "point": {"y": 2, "x": 1},
                "custom": {"key": "custom", "at": "1970-01-01T00:00:00.000Z"},
                "absences": [null, null],
                "replaced": [{"kept": 1}, {"kept": 1}],
                "shared": [0, 0],
                "itself": {"kept": 1},
                "proto": {"__proto__": {"kept": 1}},
                "tree": {"id": 1, "parent": null, "children": [{"id": 2, "parent": 1, "children": []}]},
                "stateful": {"node": {"node": "[seen]"}},
            })
        );
        // Each member that does not convert is reported and kept as null.
        let failed = evaluate_wrapper_envelope(
            r#"
const keys = new Error("keys");
keys["\uD800"] = 1;
let deep = [];
for (let i = 0; i < 100; i++) deep = [deep];
const loop = {toJSON: () => ({loop})};
return {kept: 1, list: [1, , undefined], a: {b: undefined}, "b.c": () => 0, keys, deep,
        get thrower() { throw new TypeError("boom"); },
        symbol: Symbol("s"), weak: new WeakMap(),
        odd: Object.defineProperty(new WeakSet(), "constructor", {value: {name: "\uD800"}}),
        json: {toJSON() { throw new Error("late"); }}, loop,
        rejected: Promise.reject(new Error("no"))};
"#,
        );
        let message = failed.failure.unwrap().message;
        assert!(
            message.starts_with(
                r#"the returned value has a function at $["b.c"]; an unpaired surrogate in a key at $.keys; nesting deeper than 100 at $.deep[0][0][0][0][0][0][0][0][0][0][0][0][0][0]…; a throwing property"#
            ),
            "{message}"
        );
        for problem in [
            "; a throwing property at $.thrower: TypeError: boom; a symbol at $.symbol; \
             a WeakMap at $.weak; a \u{fffd} at $.odd; a throwing toJSON at $.json: late; \
             nesting deeper than 100 at $.loop.loop.loop.loop",
            "; a rejected promise at $.rejected: no",
        ] {
            assert!(message.contains(problem), "{problem}: {message}");
        }
        let value = &failed.returned.value;
        for member in [
            "b.c", "thrower", "symbol", "weak", "odd", "json", "rejected",
        ] {
            assert_eq!(value.get(member), Some(&Value::Null), "{member}");
        }
        // Undefined converts as in JSON.stringify, as no problem.
        assert_eq!(value["list"], json!([1, null, null]));
        assert_eq!(value["a"], json!({}));
        assert_eq!(value["keys"], json!({"name":"Error", "message":"keys"}));
        assert_eq!(value["kept"], 1);
    }

    /// A feed offered only keys already running waits for a completion or a wake rather
    /// than asking again.
    #[test]
    fn a_feed_offered_only_running_keys_waits_for_completion() {
        let result = evaluate_wrapper(
            r#"
let open, done = false, wakes = 0;
const gate = new Promise(resolve => { open = resolve; });
const results = [];
const feed = new WorkPool(2).feed(async () => done ? [] : [{key: "a"}], async () => {
  await gate;
  done = true;
  return 1;
}, {wake: () => wakes++ ? new Promise(() => {}) : "ping"});
for await (const r of feed) {
  results.push("wake" in r ? r.wake : r.value);
  open();
}
return results;
"#,
        );
        assert_eq!(result, json!(["ping", 1]));
    }

    /// A released receive returns its value to the oldest receive still waiting, and
    /// values released by feeds that end with their wakes taken but unread reach later
    /// receives in the order they arrived. A wake still waiting when its feed ends keeps
    /// nothing: the value its receive was pulling reaches the next `receive()`.
    #[test]
    fn released_receives_keep_their_arrival_order() {
        let result = evaluate_wrapper(
            r#"
const answers = [];
__skyhookHostCall = () => new Promise(resolve => answers.push(value => {
  resolve(JSON.stringify({outcome: "ok", value: {value}, presented: {}}));
}));
const first = receive();
answers.shift()("one");
await first;
const second = receive();
first.release();
const third = receive();
answers.shift()("two");
return [await second, await third].map(received => received.value);
"#,
        );
        assert_eq!(result, json!(["one", "two"]));
        let result = evaluate_wrapper(
            r#"
const answers = [], wakes = [];
__skyhookHostCall = () => new Promise(resolve => answers.push(value => {
  resolve(JSON.stringify({outcome: "ok", value: {value}, presented: {}}));
}));
const fed = () => {
  let offered = false;
  const next = async () => offered ? [] : (offered = true, [{key: 1}]);
  const wake = () => { const received = receive(); wakes.push(received); return received; };
  return new WorkPool(1).feed(next, async () => "done", {wake});
};
const feeds = [fed(), fed()];
for (const feed of feeds) await feed.next();
for (const [index, value] of ["one", "two"].entries()) {
  answers.shift()(value);
  await wakes[index];
}
for (const feed of feeds) await feed.return();
return [await receive(), await receive()].map(received => received.value);
"#,
        );
        assert_eq!(result, json!(["one", "two"]));
        let result = evaluate_wrapper(
            r#"
const answers = [];
__skyhookHostCall = () => new Promise(resolve => answers.push(value => {
  resolve(JSON.stringify({outcome: "ok", value: {value}, presented: {}}));
}));
for await (const _ of new WorkPool(1).feed(async () => [], async () => 0, {wake: receive})) {}
const once = [{key: 1}];
for await (const _ of new WorkPool(1).feed(async () => once.splice(0), async () => sleep(0), {wake: receive})) {}
const first = receive(), second = receive();
answers.shift()("one");
await first;
answers.shift()("two");
return [await first, await second].map(received => received.value);
"#,
        );
        assert_eq!(result, json!(["one", "two"]));
    }

    #[test]
    fn arguments_convert_when_a_builder_is_made() {
        let result = evaluate_wrapper(
            r#"
const rejected = [];
for (const make of [
  () => tool.echo({value: [undefined]}),
  () => tool.echo({value: tool.echo({value: 1})}),
  () => tool.echo({value: "\uD800"}),
  () => tool.echo([]),
  () => tool.echo(Promise.resolve({value: 1})),
  () => tool.echo({value: [() => 0]}),
  () => tool.echo({value: {symbol: Symbol()}}),
  () => tool.echo({value: new WeakMap()}),
  () => tool.echo({value: {toJSON() { throw new Error("no"); }}}),
  () => tool.echo({value: [{toJSON() {}}]}),
  () => {
    // Its length is read once, so the elements a getter removes are still slots.
    const shrinking = [0, 1, 2];
    Object.defineProperty(shrinking, 0, {get() { shrinking.length = 1; return 0; }});
    return tool.echo({value: shrinking});
  },
]) {
  try { make(); rejected.push(null); } catch (error) { rejected.push(error.message); }
}
await tool.echo({value: {kept: 1, omitted: undefined}});
await tool.echo({value: [new URL("https://example.com/a b"), new Date(0), 1n, new Map([[1, new Set([2])]])]});
await tool.echo(new Map([["value", NaN]]));
await tool.echo({value: {absent: {toJSON() {}}}});
return {rejected, calls: __testCalls};
"#,
        );
        assert_eq!(
            result,
            json!({
                "rejected": [
                    "tool.echo argument has undefined at $.value[0]",
                    "tool.echo argument has an unawaited promise or tool call at $.value",
                    "tool.echo argument has an unpaired surrogate at $.value",
                    "tool.echo argument must be a plain object",
                    "tool.echo argument has an unawaited promise or tool call at $",
                    "tool.echo argument has a function at $.value[0]",
                    "tool.echo argument has a symbol at $.value.symbol",
                    "tool.echo argument has a WeakMap at $.value",
                    "tool.echo argument has a throwing toJSON at $.value: no",
                    "tool.echo argument has undefined at $.value[0]",
                    "tool.echo argument has undefined at $.value[1]",
                ],
                "calls": [
                    {"type":"call", "name":"echo", "arguments":{"value":{"kept":1}}},
                    {"type":"call", "name":"echo", "arguments":{"value":
                        ["https://example.com/a%20b", "1970-01-01T00:00:00.000Z", "1", {"1": [2]}]}},
                    {"type":"call", "name":"echo", "arguments":{"value":null}},
                    {"type":"call", "name":"echo", "arguments":{"value":{}}},
                ],
            })
        );
    }

    /// Each returned thenable continues as soon as it settles, so a branch may wait
    /// on a call nested in another's resolved value; members keep their order.
    #[test]
    fn returned_branches_continue_independently_in_source_order() {
        let envelope = evaluate_wrapper_envelope(
            r#"
const reply = __skyhookHostCall;
let release;
const gate = new Promise(resolve => { release = resolve; });
__skyhookHostCall = async encoded => {
  const {value} = JSON.parse(encoded).arguments;
  if (value === "waits") await gate;
  if (value === "releases") release();
  return reply(encoded);
};
return {waits: tool.echo({value: "waits"}), nested: (async () => ({releases: tool.echo({value: "releases"})}))()};
"#,
        );
        let value = &envelope.returned.value;
        assert_eq!(
            value.as_object().unwrap().keys().collect::<Vec<_>>(),
            ["waits", "nested"]
        );
        assert_eq!(value["waits"]["result"]["value"], "waits");
        assert_eq!(value["nested"]["releases"]["result"]["value"], "releases");
    }

    /// Scripts read a field a response's schemas declare but it lacks as `null`,
    /// alike in a direct and an inspected result, while the model's view stays sparse.
    /// An absent `state` reads as `completed` however a script reaches the view, and
    /// absent text, lists, counts and flags as empty, zero and false, yet each stays out
    /// of the view's keys, copies and JSON; a present one reads as itself.
    #[tokio::test]
    async fn scripts_read_declared_absent_fields_as_null() {
        let runtime = TestRuntime::new().await;
        tokio::fs::create_dir(runtime.root.path().join("listed"))
            .await
            .unwrap();
        let (executor, _slot) =
            crate::tests::tool_executor(runtime.jobs.clone(), runtime.root.path());
        let listed = executor
            .run_model(&runtime.agent, "read", json!({"path":"listed"}))
            .await
            .unwrap();
        let entries = &listed.output.value["result"]["entries"];
        assert_eq!(entries.get("symlinks"), None, "{entries}");
        assert_eq!(listed.output.value.get("state"), None);
        let quiet = script(&executor, &runtime.agent, "return 1;".into(), false).await;
        assert_eq!(quiet.output.value["result"], json!({"value":1}));
        let listing = executor
            .run_model(&runtime.agent, "jobs", json!({"all":true}))
            .await
            .unwrap();
        assert_eq!(listing.output.value["result"].get("older"), None);
        let source = format!(
            r#"
const direct = await tool.read({{path:"listed"}});
const inspected = await tool.jobs({{job:{}}});
const failed = await tool.read({{path:"missing"}});
const {{state}} = direct;
let pooled;
for await (const {{value}} of new WorkPool(1).run([() => tool.read({{path:"listed"}})])) pooled = value.state;
const {{console, stderr}} = (await tool.jobs({{job:{}}})).result;
const listing = (await tool.jobs({{all:true}})).result;
return {{
  direct, inspected,
  read:[direct.result.entries.symlinks, console, stderr, listing.older],
  states:[direct.state, direct["state"], state, pooled, inspected.state, failed.state],
  members:[Object.hasOwn(direct, "state"), Object.keys(direct).includes("state"), "state" in {{...direct}}],
  encoded:JSON.parse(JSON.stringify(direct)),
}};
"#,
            listed.job, quiet.job
        );
        let output = script(&executor, &runtime.agent, source, false)
            .await
            .output;
        let value = &output.value["result"]["value"];
        assert_eq!(value["read"], json!([[], "", "", 0]));
        let states = [
            "completed",
            "completed",
            "completed",
            "completed",
            "completed",
            "failed",
        ];
        assert_eq!(value["states"], json!(states));
        assert_eq!(value["members"], json!([true, false, false]));
        assert_eq!(value["direct"].get("state"), None);
        assert_eq!(value["encoded"], value["direct"]);
        let groups = json!({"files":[], "directories":[]});
        assert_eq!(value["direct"]["result"]["entries"], groups);
        assert_eq!(value["direct"].get("id"), Some(&Value::Null));
        assert_eq!(value["inspected"]["result"]["entries"], groups);
        assert_eq!(value["inspected"].get("error"), Some(&Value::Null));
        let mut builder = ToolRegistryBuilder::default();
        let question = json!({"header":"choice", "prompt":"Which?",
            "options":[{"label":"a", "description":"the first"}]});
        let asked = crate::tests::serving(move |_, _: Echo| {
            let question = serde_json::from_value(question.clone());
            async move { Ok::<skyhook_display::agent::Question, _>(question.unwrap()) }
        });
        // A handwritten description still gives scripts the schema's absence rules.
        let options = ToolOptions::default()
            .result::<skyhook_display::agent::Question>()
            .result_docs(crate::tool::catalog::ResultDocs::Described);
        builder
            .register("question", "question", options, asked)
            .unwrap();
        let flagged = TestScope::new(builder).await;
        let direct = flagged
            .executor
            .run_model(flagged.context.agent(), "question", json!({"value":""}))
            .await
            .unwrap();
        assert_eq!(direct.output.value["result"].get("multiple"), None);
        let source =
            "const {multiple, options:[{recommended}]} = (await tool.question({value:''})).result;
return [multiple, recommended];";
        let flags = flagged.evaluate(source).await.unwrap();
        assert_eq!(flags.value["value"], json!([false, false]));
        // An inspected result fills from its own invocation's schema, here a JobView
        // rather than the listing the `jobs` tool declares, and only when shown whole.
        let inspection = executor
            .run_model(&runtime.agent, "jobs", json!({"job":listed.job}))
            .await
            .unwrap();
        let source = format!(
            "return (await tool.jobs({{job:{}}})).result;",
            inspection.job
        );
        let output = script(&executor, &runtime.agent, source, false)
            .await
            .output;
        let view = &output.value["result"]["value"];
        assert_eq!(view.get("error"), Some(&Value::Null), "{view}");
        assert_eq!(view.get("jobs"), None, "{view}");
    }

    /// A member that stands for an absence is returned once it holds another value,
    /// assigned or changed in place, and left out while it holds that value, untouched
    /// or set back to it.
    #[tokio::test]
    async fn a_returned_absence_is_kept_once_it_holds_another_value() {
        let runtime = TestRuntime::new().await;
        tokio::fs::create_dir(runtime.root.path().join("listed"))
            .await
            .unwrap();
        let (executor, _slot) =
            crate::tests::tool_executor(runtime.jobs.clone(), runtime.root.path());
        let source = r#"
const read = () => tool.read({path:"listed"});
const [assigned, pushed, untouched, reset] = await Promise.all([read(), read(), read(), read()]);
assigned.state = "assigned";
pushed.result.entries.symlinks.push("pushed");
reset.state = "failed";
reset.state = "completed";
reset.result.entries.symlinks = [];
return {assigned, pushed, untouched, reset};
"#;
        let output = script(&executor, &runtime.agent, source.into(), false).await;
        let value = &output.output.value["result"]["value"];
        let symlinks = |view: &str| value[view]["result"]["entries"].get("symlinks").cloned();
        let state = |view: &str| value[view].get("state").cloned();
        assert_eq!(state("assigned"), Some(json!("assigned")), "{value}");
        assert_eq!(symlinks("pushed"), Some(json!(["pushed"])), "{value}");
        for view in ["untouched", "reset"] {
            assert_eq!((state(view), symlinks(view)), (None, None), "{value}");
        }
    }

    /// A script holds a saved job's whole result, but returning its view presents
    /// that result to the model as a direct read would.
    #[tokio::test]
    async fn returned_job_views_present_their_results() {
        let runtime = TestRuntime::new().await;
        let (executor, _slot) =
            crate::tests::tool_executor(runtime.jobs.clone(), runtime.root.path());
        let agent = &runtime.agent;
        let source = "return Array.from({length: 5000}, (_, index) => index);";
        let saved = script(&executor, agent, source.into(), false).await;
        let source = format!(
            "const view = await tool.jobs({{job:{}}});
if (view.result.value.length !== 5000) throw new Error('partial');
return view;",
            saved.job
        );
        let output = script(&executor, agent, source, false).await.output;
        let shown = &output.value["result"]["value"]["result"]["value"];
        assert!(shown.as_array().unwrap().len() < 5000, "{:#}", output.value);
        assert!(output.value["presentation"]["truncated"].is_array());
    }

    /// What a script's calls report is acknowledged with the script's own
    /// finish, however it ends: one the journal refuses leaves it unread, and
    /// a cancelled one, which has no output, acknowledges it.
    #[tokio::test]
    async fn a_script_acknowledges_what_its_calls_report_with_its_finish() {
        use skyhook_display::session::SessionEvent::{JobClaimed, JobCreated};
        let (runtime, executor, _slot) = image_runtime().await;
        let created = |records: &[Arc<skyhook_display::session::EventRecord>], name| -> Vec<_> {
            let jobs = records.iter().filter_map(|record| match &record.event {
                JobCreated { job, spec, .. } if spec.tool == name => Some(*job),
                _ => None,
            });
            jobs.collect()
        };
        let claimed = |records: &[Arc<skyhook_display::session::EventRecord>], read| {
            (records.iter()).any(|record| matches!(record.event, JobClaimed { job } if job == read))
        };
        let source = "return (await tool.read({path: 'image.png'})).state;";
        let arguments = json!({"source": source});
        let refused = "BEFORE INSERT ON job_finish WHEN NEW.job = 1";
        let refused = crate::session::tests::refuse(&runtime.store, refused);
        let failed = executor.run_host(&runtime.agent, "script", arguments).await;
        drop(refused);
        assert!(failed.is_err());
        let records = runtime.store.records();
        assert!(!claimed(&records, created(&records, "read")[0]));

        // A refused finish stops the session: the cancelled script runs in another.
        let (runtime, executor, _slot) = image_runtime().await;
        // The second read starts once the script took the first one's report.
        let read = "await tool.read({path: 'image.png'});";
        let source = format!("{read} {read} await sleep(1800000);");
        let arguments = json!({"source": source});
        let script = tokio::spawn({
            let (executor, agent) = (executor.clone(), runtime.agent.clone());
            async move { executor.run_host(&agent, "script", arguments).await }
        });
        let started = move |records: &[Arc<skyhook_display::session::EventRecord>]| {
            let reads = created(records, "read");
            (reads.len() == 2).then(|| (created(records, "script")[0], reads[0]))
        };
        let started = crate::session::tests::on_records(&runtime.store, &runtime.agent, started);
        let (script_job, read) = bounded(runtime.store.until(started)).await.unwrap();
        runtime.jobs.cancel(script_job).await.unwrap();
        let cancelled = bounded(script).await.unwrap().unwrap_err();
        assert_eq!(cancelled.diagnostic().cause, Cause::Cancelled);
        assert!(claimed(&runtime.store.records(), read));
    }

    #[tokio::test]
    async fn failed_script_discards_collected_images_but_retains_console_and_source() {
        let (runtime, executor, _slot) = image_runtime().await;
        let source = r#"
            await tool.read({path:"image.png"});
            console.log("console survives the deliberate image-discard policy");
            console.error("diagnostic");
            throw new Error("failed after receiving an image");
        "#;
        let failed = script(&executor, &runtime.agent, source.into(), false).await;
        assert!(failed.is_error);
        let value = &failed.output.value;
        assert_eq!(
            (&value["state"], &value["result"]["value"]),
            (&json!("failed"), &Value::Null)
        );
        assert_eq!(
            value["result"]["console"],
            "console survives the deliberate image-discard policy\n"
        );
        assert_eq!(value["result"]["stderr"], "diagnostic\n");
        assert!(failed.output.images.is_empty());
        assert!(
            runtime
                .jobs
                .snapshot(failed.job)
                .await
                .unwrap()
                .images
                .is_empty()
        );
        let jobs = runtime.jobs.list(&runtime.agent).await.unwrap();
        let source = jobs.into_iter().find(|job| job.spec.tool == "read");
        let source = source.expect("owning read result survives script failure");
        assert_eq!(source.state, JobState::Completed);
        assert_loaded(
            &runtime.store,
            runtime.jobs.snapshot(source.id).await.unwrap().images,
        )
        .await;
    }

    #[tokio::test]
    async fn background_image_output_attaches_directly_and_through_javascript() {
        let (runtime, executor, _slot) = image_runtime().await;
        let agent = &runtime.agent;
        // read itself is foreground-only; a background script is the supported way
        // to read an image asynchronously and retrieve its saved output later.
        let source = "return await tool.read({path:'image.png'});";
        let launched = script(&executor, agent, source.into(), true).await;
        assert!(launched.background);
        runtime.jobs.wait(launched.job, true).await.unwrap();
        let output = executor
            .run_model(agent, "jobs", json!({"job":launched.job}))
            .await;
        let output = output.unwrap().output;
        assert_eq!(output.value["state"], "completed");
        // Returning a tool response preserves its canonical read JobView.
        assert_eq!(output.value["result"]["value"]["result"]["kind"], "image");
        assert_eq!(output.value["result"].get("console"), None);
        assert_loaded(&runtime.store, output.images).await;
        let source = format!(
            "console.log('kept'); return await tool.jobs({{job:{}}});",
            launched.job
        );
        let output = script(&executor, agent, source.clone(), false).await.output;
        assert_eq!(output.value["result"]["value"]["id"], launched.job.get());
        assert_eq!(output.value["result"]["console"], "kept\n");
        assert_loaded(&runtime.store, output.images).await;
        // A background script that retrieves an existing image must itself retain
        // the attachment, not merely the nested job's JSON metadata.
        let background = script(&executor, agent, source, true).await;
        runtime.jobs.wait(background.job, true).await.unwrap();
        let output = executor
            .run_model(agent, "jobs", json!({"job":background.job}))
            .await;
        let output = output.unwrap().output;
        assert_eq!(output.value["state"], "completed");
        assert_loaded(&runtime.store, output.images).await;
    }
}
