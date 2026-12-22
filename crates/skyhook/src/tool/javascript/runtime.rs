//! Script execution and the host side of its tool calls.

mod connected;

use std::{io::Write as _, sync::Arc};

use futures_util::FutureExt;
use serde_json::Value;
use tokio::{sync::Mutex, task::JoinSet};

use super::{bridge::Config, errors::javascript_error, result::script_output};

use crate::tool::catalog::InvocationKind;
use crate::{
    job::{
        Issuing,
        output::{CompletedCapture, HostOutput},
    },
    tool::{
        ToolContext, ToolError, ToolOutput,
        executor::{ToolExecutor, failure_response},
    },
};
use skyhook_base::failure::{Effects, Operation, Subject};
use skyhook_display::job::JOB_VIEW_SCHEMAS;
use skyhook_media::ImageRef;
use skyhook_script::{
    Absent, Console, FILENAME, Finished, Host, HostRequest, HostResponse, JsError,
    MAX_SOURCE_BYTES, MemoryLimits, Presented, Returned, SubmittedSource,
};
use skyhook_tools::diagnostic::PartialContext;
use skyhook_tools::{
    diagnostic::FailureSite,
    output::{CaptureKind, OutputContext, OutputWriter, TextCaptureField},
};

struct ConsoleWriters {
    context: OutputContext,
    log: OutputWriter,
    stderr: Option<OutputWriter>,
}

/// Lines are kept as the script logs them and written out each time it waits or
/// the console closes, so a loop that logs costs no write per line.
#[derive(Clone)]
struct ScriptConsole(Arc<std::sync::Mutex<ConsoleWriters>>);

impl Console for ScriptConsole {
    fn log(&mut self, line: &str, stderr: bool) -> Result<(), String> {
        self.write(stderr, |writer| writeln!(writer, "{line}"))
            .map_err(|error| error.to_string())
    }

    /// Each writer reports its own failure at its next line or its close.
    fn flush(&mut self) {
        let mut console = self.0.lock().expect("console lock poisoned");
        let _ = console.log.flush();
        if let Some(stderr) = &mut console.stderr {
            let _ = stderr.flush();
        }
    }
}

impl ScriptConsole {
    /// Both the local isolate and the receiver of remote console chunks write
    /// off the async worker threads: opening and flushing captures may block.
    fn write(
        &self,
        stderr: bool,
        write: impl FnOnce(&mut OutputWriter) -> std::io::Result<()>,
    ) -> Result<(), ToolError> {
        let mut console = self.0.lock().expect("console lock poisoned");
        let failure = |error: std::io::Error, operation| {
            console_failure(error.into(), operation, Effects::OutputIncomplete)
        };
        let writer = if !stderr {
            &mut console.log
        } else if let Some(writer) = &mut console.stderr {
            writer
        } else {
            let capture = console
                .context
                .pending_stream_capture_blocking(
                    TextCaptureField::Stderr.pointer(),
                    CaptureKind::Text,
                )
                .map_err(|error| failure(error, Operation::CreateCapture))?;
            console.stderr.insert(capture.open())
        };
        write(writer).map_err(|error| failure(error, Operation::WriteCapture))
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
    // Both streams must survive a forced cancellation that drops the writers
    // before the script can close its console.
    let log = captures
        .pending_stream_capture(TextCaptureField::Console.pointer(), CaptureKind::Text)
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
    let returned = match executor.root_machine() {
        crate::target::RootMachine::Here(_) => {
            let host = Host::new(request, console, limits, context.cancellation_token());
            let (result, calls) = skyhook_script::run(SubmittedSource(source), config, host).await;
            finish_script(&context, calls, Ok(result)).await
        }
        crate::target::RootMachine::Connected(root) => {
            let tools = executor.script_reads(&surface);
            connected::run(tools, &context, root, source, config, request, console).await
        }
    }?;
    let Returned { value, presented } = returned;
    let mut images = std::mem::take(&mut *images.lock().await);
    images.sort();
    images.dedup();
    Ok(script_output(value, None)
        .with_images(images)
        .with_presented(presented.into_iter().collect()))
}

async fn finish_script<T: 'static>(
    context: &ToolContext,
    mut calls: JoinSet<T>,
    result: Result<Result<Finished, JsError>, ToolError>,
) -> Result<Returned, ToolError> {
    if context.is_cancelled() {
        // Explicit cancellation already signalled the whole tree and receive().
        while calls.join_next().await.is_some() {}
        return Err(javascript_error(JsError::Cancelled));
    }
    // Dropping the callbacks abandons startups, not jobs the supervisor has
    // already launched, whether the script returned, threw or lost its root.
    drop(calls);
    let Finished { returned, failure } = result
        .map_err(|error| error.with_result(script_output(Value::Null, None)))?
        .map_err(javascript_error)?;
    if let Some(failure) = failure {
        let returned = Box::new(returned);
        return Err(javascript_error(JsError::Failure { failure, returned }));
    }
    Ok(returned)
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
    let absent = skyhook_tools::output::project_view(&mut value, &mut presented, view, result);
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
    use crate::tool::javascript::tests::{Echo, LIMITS, TestScope};
    use skyhook_base::failure::IoKind;
    use skyhook_display::job::JobState;
    use skyhook_script::Failure;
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
    async fn syntax_errors_report_body_positions() {
        let scope = TestScope::plain().await;
        // Input that closes the wrapper runs before the body, not at compilation.
        let diagnostic = scope
            .evaluate("}); throw new Error('escaped'); (0, async () => {")
            .await
            .unwrap_err()
            .diagnostic();
        assert_eq!(diagnostic.context.operation, Operation::Execute);
        assert_eq!(diagnostic.context.effects, Effects::Unknown);
        for (source, location) in [
            ("\n\nconst value = ;", "line 3:15"),
            ("let a = 1; let b = ;", "line 1:20"),
            ("if (true) {", "end of source"),
            ("return 1; }", "end of source"),
        ] {
            let diagnostic = scope.evaluate(source).await.unwrap_err().diagnostic();
            assert_eq!(diagnostic.context.operation, Operation::Validate);
            assert_eq!(diagnostic.context.effects, Effects::NotStarted);
            assert_matches!(&diagnostic.cause, Cause::Message(message)
                    if message.starts_with("SyntaxError: ") && message.ends_with(&format!("at {location}")),
                "{diagnostic:?}"
            );
        }
        // Input that ends early reads as such, wherever the parser stopped, and
        // so does a body that closes the wrapper with a brace of its own.
        for (source, message) in [
            ("const items = [1, 2", "Unexpected end of input"),
            ("return 1 +", "Unexpected end of input"),
            (
                "return 1; }\n",
                "Unmatched '}': the body closes before its end",
            ),
        ] {
            let diagnostic = scope.evaluate(source).await.unwrap_err().diagnostic();
            let expected = format!("SyntaxError: {message} at end of source");
            assert_eq!(diagnostic.cause, Cause::Message(expected), "{source}");
        }
    }

    #[tokio::test]
    async fn memory_limits_reject_buffers_and_end_scripts_that_exhaust_the_heap() {
        let scope = TestScope::plain().await;
        // ArrayBuffer storage counts together against its limit, before
        // allocating; storage that is freed restores capacity.
        let source = &format!(
            "const half = {}; const kept = [new ArrayBuffer(half), new ArrayBuffer(half)]; \
             new ArrayBuffer(1);",
            LIMITS.buffers / 2
        );
        let (diagnostic, output) = bounded(scope.evaluate(source))
            .await
            .unwrap_err()
            .into_parts();
        assert_matches!(&diagnostic.cause, Cause::Message(message)
                if message.starts_with("RangeError: Array buffer allocation failed"),
            "{diagnostic:?}"
        );
        assert_eq!(output.unwrap().value["value"], Value::Null);

        let output = bounded(scope.evaluate(&format!(
            "const exceed = () => {{ {source} }}; let caught = false; \
             try {{ exceed(); }} catch (_) {{ caught = true; }} \
             return {{caught, bytes: new Uint8Array(1024).length}};"
        )))
        .await
        .unwrap();
        assert_eq!(
            output.value["value"],
            json!({"caught": true, "bytes": 1024})
        );
        // A refused buffer stays a catchable RangeError with the heap well past half full.
        let output = bounded(scope.evaluate(&format!(
            "const kept = new Array({}).fill(1.5); \
             try {{ new ArrayBuffer({}); }} catch (error) {{ return [error.name, kept.length]; }}",
            LIMITS.heap * 3 / 4 / 8,
            LIMITS.buffers + 1
        )))
        .await
        .unwrap();
        assert_eq!(
            output.value["value"],
            json!(["RangeError", LIMITS.heap * 3 / 4 / 8])
        );

        // Exhausting the heap ends the script, which cannot catch it, and fails it
        // even when a builtin that ignores termination lets it return.
        for source in [
            "const kept = []; \
             try { for (;;) kept.push(new Array(1e5).fill(1)); } catch { return 'caught'; }"
                .to_owned(),
            // Two arrays of doubles, each as large as the whole heap.
            format!(
                "const a = new Array({0}).fill(1.5), b = new Array({0}).fill(1.5); \
                 return a.length + b.length;",
                LIMITS.heap / 8
            ),
        ] {
            let diagnostic = bounded(scope.evaluate(&source))
                .await
                .unwrap_err()
                .diagnostic();
            assert_eq!(diagnostic.context.effects, Effects::Unknown);
            assert_eq!(
                diagnostic.cause,
                Cause::Message("JavaScript heap limit (32 MiB) exceeded".into()),
                "{source}"
            );
        }
    }

    #[tokio::test]
    async fn cancellation_stops_sleep_and_pending_promises_without_keeping_unawaited_work_alive() {
        // Cancellation ends the script only once a call in flight has ended, both
        // when the script settles first and when it awaits what never settles.
        for source in [
            "await Promise.all([sleep(7200000), tool.entered({})]); return 'finished';",
            "await new Promise(() => { tool.entered({}).then(() => {}); });",
        ] {
            let entered = Arc::new(tokio::sync::Notify::new());
            let ended = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let mut builder = ToolRegistryBuilder::default();
            let (notify, end) = (entered.clone(), ended.clone());
            builder
                .register::<skyhook_tools::arguments::Arguments>(
                    "entered",
                    "",
                    ToolOptions::default().result::<Value>(),
                    crate::tests::producing(move |context, _| {
                        notify.notify_one();
                        let end = end.clone();
                        async move {
                            context.cancelled().await;
                            tokio::task::yield_now().await;
                            end.store(true, std::sync::atomic::Ordering::SeqCst);
                            Ok(ToolOutput::default())
                        }
                    }),
                )
                .unwrap();
            let scope = TestScope::new(builder).await;
            let cancellation = scope.context.cancellation_token();
            let (result, ()) = bounded(async {
                tokio::join!(scope.evaluate(source), async {
                    bounded(entered.notified()).await;
                    cancellation.cancel();
                })
            })
            .await;
            assert_eq!(result.unwrap_err().diagnostic().cause, Cause::Cancelled);
            assert!(ended.load(std::sync::atomic::Ordering::SeqCst), "{source}");
        }
        let scope = TestScope::plain().await;
        let unawaited = bounded(scope.evaluate(
            "sleep(7200000); setTimeout(() => {}, 7200000); \
             setInterval(() => {}, 7200000); return 'finished';",
        ));
        assert_eq!(unawaited.await.unwrap().value["value"], "finished");
    }

    /// Timers due together run in the order they were set, and a later deadline
    /// waits for its time whatever was set after it.
    #[tokio::test]
    async fn timers_run_by_deadline_then_the_order_they_were_set() {
        let source = "const order = [];
await new Promise(resolve => {
  clearTimeout(setTimeout(() => order.push('cleared'), 0));
  setTimeout(() => order.push('a'), 0);
  setTimeout(() => order.push('b'), 0);
  setTimeout(() => { order.push('later'); resolve(); }, 100);
  setTimeout(() => order.push('c'), 0);
  queueMicrotask(() => order.push('micro'));
});
return order;";
        let scope = TestScope::plain().await;
        let output = bounded(scope.evaluate(source)).await.unwrap();
        assert_eq!(
            output.value["value"],
            json!(["micro", "a", "b", "c", "later"])
        );
    }

    /// Timers that are always due do not starve a tool call's response.
    #[tokio::test]
    async fn due_timers_and_tool_responses_take_turns() {
        let scope = TestScope::echo().await;
        // Each tick outlasts the timer's resolution, so one interval is always
        // overdue when the other's tick ends.
        let source = "const tick = () => { const end = performance.now() + 2; while (performance.now() < end); };
const intervals = [setInterval(tick, 0), setInterval(tick, 0)];
const response = await tool.echo({value: 'answered'});
intervals.forEach(clearInterval);
return response.result;";
        let output = bounded(scope.evaluate(source)).await.unwrap();
        assert_eq!(output.value["value"], "answered");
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
