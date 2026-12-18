use std::num::NonZeroU64;

use super::duration;
use crate::diagnostic::PartialContext;
use crate::output::ProducedOutput;
use crate::schema::Absence;
use crate::spec::TargetTool;
use crate::{
    error::{AdmissionError, CallError},
    spec::{Call, ended},
};
use skyhook_base::failure::{Effects, Operation, Subject};
use skyhook_base::failure::{Failure, Fault};
use skyhook_base::path::TargetPath;
use skyhook_base::process::ExitStatus;
use skyhook_base::process::Pipe;
use skyhook_worker::op::{self, PathKind};
use skyhook_worker::process::CommandLine;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::output::StreamEnd;
use crate::output::{FinishedOutput, TextCaptureField, ends};
use crate::path::{PathAccess, PathArgument};

mod capture;
use capture::Capture;

/// Run a command where the call runs.
pub struct RunCommand;

impl TargetTool for RunCommand {
    const NAME: &'static str = "exec";
    const DESCRIPTION: &'static str =
        "Run a command. Stdin is closed. A nonzero exit code is a normal result";
    type Input = ExecArgs;
    type Admitted = Exec;
    type Op = op::Exec;

    fn result_schema() -> Option<serde_json::Value> {
        Some(crate::schema::result_schema::<ProcessOutput>())
    }

    fn admit(args: ExecArgs) -> Result<Exec, AdmissionError> {
        Ok(Exec {
            program: program(&args.command)?,
            cwd: args.cwd,
            timeout: args.timeout,
        })
    }

    fn paths(exec: &mut Exec) -> Vec<PathArgument<'_>> {
        let kind = PathKind::WorkingDirectory;
        vec![PathArgument::new(&mut exec.cwd, PathAccess::Read, kind)]
    }

    fn op(exec: &mut Exec, call: &Call) -> Result<op::Exec, CallError> {
        if call.is_cancelled() {
            return Err(
                CallError::cancelled_before_start().operation(Operation::Spawn, Subject::Process)
            );
        }
        let spills = call.spills();
        Ok(op::Exec {
            program: exec.program.clone(),
            cwd: exec.cwd.clone(),
            env: call.process_environment.clone(),
            timeout: exec.timeout.map(duration),
            spill: op::StreamSpill {
                inline: spills.inline,
                tail: spills.tail,
                live: spills.live,
                stdout: spills.name("stdout"),
                stderr: spills.name("stderr"),
            },
        })
    }

    /// Wait until the process exits, the call is cancelled, or the deadline elapses.
    async fn render<U: Into<CallError> + Send + 'static>(
        _: Exec,
        mut running: op::Running<op::Exec, U>,
        context: &Call,
    ) -> Result<ProducedOutput, CallError> {
        // Created once the process started, as its output arrives.
        let mut captures = None::<(Capture, Capture)>;
        let unavailable = |pipe| {
            let unavailable = Fault::Pipe { pipe, error: None };
            CallError::from(Failure::from(unavailable).effects(Effects::Unknown))
        };
        let cancelled = loop {
            let event = tokio::select! {
                event = running.event() => event,
                () = context.cancelled() => break true,
            };
            match event {
                None => break false,
                Some(op::ExecEvent::Started) => {
                    let stdout = Capture::create(context, TextCaptureField::Stdout).await?;
                    let stderr = Capture::create(context, TextCaptureField::Stderr).await?;
                    captures = Some((stdout, stderr));
                }
                Some(op::ExecEvent::Output { pipe, text }) => {
                    let (stdout, stderr) = captures.as_mut().ok_or_else(|| unavailable(pipe))?;
                    match pipe {
                        Pipe::Stdout => stdout.write(&text).await?,
                        Pipe::Stderr => stderr.write(&text).await?,
                    }
                }
                Some(op::ExecEvent::Latest { pipe, extent, text }) => {
                    let (stdout, stderr) = captures.as_mut().ok_or_else(|| unavailable(pipe))?;
                    match pipe {
                        Pipe::Stdout => stdout.latest(extent, text).await?,
                        Pipe::Stderr => stderr.latest(extent, text).await?,
                    }
                }
            }
        };
        // The captures that hold output, each as its target ended its stream, and
        // why the first that lost its file did.
        let finish = async move |captures: Option<(Capture, Capture)>,
                                 rests: [op::StreamRest; 2]| {
            let Some((stdout, stderr)) = captures else {
                return Ok::<_, CallError>((Vec::new(), None));
            };
            let [out, err] = rests;
            let (stdout, lost_out) = stdout.finish(out).await?;
            let (stderr, lost_err) = stderr.finish(err).await?;
            let captures = [stdout, stderr].into_iter().flatten().collect();
            Ok((captures, lost_out.or(lost_err)))
        };
        if cancelled {
            // Dropping the run stops the process tree, and a file it was keeping a
            // stream in goes with it.
            drop(running);
            finish(captures, [op::StreamRest::None, op::StreamRest::None]).await?;
            return Err(CallError::cancelled().context(started(Operation::Wait, Subject::Process)));
        }
        let end = ended(running).await??;
        let (captures, lost) = finish(captures, [end.stdout, end.stderr]).await?;
        let (status, timed_out) = match end.status {
            op::ExecStatus::Exited(status) => (status, None),
            op::ExecStatus::TimedOut { status, after } => (status, Some(after)),
        };
        let mut output = produced(status, captures);
        let cut = match (timed_out, lost) {
            (None, None) => return Ok(output),
            (Some(after), _) => {
                let message = format!("timed out after {} seconds", after.as_secs());
                CallError::failed(message).context(started(Operation::Wait, Subject::Process))
            }
            // The command ran to its end; only its output is short.
            (None, Some(lost)) => CallError::from(lost.effects(Effects::Unknown)),
        };
        output.streams = StreamEnd::Cut;
        Err(cut.with_result(output))
    }
}

/// A command admitted to run: its program, working directory and deadline.
pub struct Exec {
    program: op::Program,
    cwd: TargetPath,
    timeout: Option<NonZeroU64>,
}

/// After spawn the command may already have had effects.
fn started(operation: Operation, subject: Subject) -> PartialContext {
    PartialContext::new(operation, subject).effects(Effects::Unknown)
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ExecArgs {
    /// Text runs with the target's shell; an array such as ["git","status"] runs directly
    command: CommandLine,
    /// Working directory
    #[serde(default = "super::default_dot")]
    cwd: TargetPath,
    /// Seconds before the command is terminated; omitted/null means no deadline
    timeout: Option<NonZeroU64>,
}

/// The program `command` runs, or why it names none.
fn program(command: &CommandLine) -> Result<op::Program, AdmissionError> {
    command.program().map_err(|invalid| {
        AdmissionError::invalid_arguments(invalid.to_string())
            .operation(Operation::Validate, Subject::argument(["command"]))
            .effects(Effects::NotStarted)
    })
}

fn produced(exit: ExitStatus, captures: Vec<FinishedOutput>) -> ProducedOutput {
    let output = ProcessOutput {
        exit,
        // Completed captures install these fields when bytes were observed. An
        // absent stream was therefore observed to be empty, not unknown.
        stdout: None,
        stderr: None,
    };
    ProducedOutput::serialized(output)
        .expect("process output serializes")
        .with_captures(captures)
}

#[serde_with::skip_serializing_none]
#[derive(JsonSchema, Serialize)]
struct ProcessOutput {
    exit: ExitStatus,
    #[schemars(with = "crate::output::JsonText", transform = ends, transform = Absence::Text)]
    stdout: Option<String>,
    #[schemars(transform = ends, transform = Absence::Text)]
    stderr: Option<String>,
}

#[cfg(test)]
mod tests {
    use std::{assert_matches, sync::Arc, time::Duration};

    use serde_json::json;
    use tokio_util::sync::CancellationToken;

    use super::*;
    use crate::diagnostic::{Cause, Diagnostic};
    use crate::spec::tests::{CapturedOutput, Workspace};
    use crate::tests::bounded;
    use skyhook_base::failure::{IoKind, OsError};

    const TIMEOUT: u64 = 7200;

    /// Only advance time once the command's output has arrived. Real I/O and
    /// its test bounds must run with time flowing normally.
    async fn expire<T>(run: impl Future<Output = T>, ready: impl Future) -> T {
        let mut run = std::pin::pin!(run);
        tokio::select! {
            _ = &mut run => panic!("command ended before its deadline"),
            _ = ready => {}
        }
        tokio::time::pause();
        tokio::time::advance(Duration::from_secs(TIMEOUT)).await;
        tokio::time::resume();
        bounded(run).await
    }

    #[tokio::test]
    async fn exit_codes_streams_and_timeout_partial_output() {
        let workspace = Workspace::new();
        let shell = async |command: &str| {
            workspace
                .run::<RunCommand>(json!({"command":command}))
                .await
        };
        // A signal death reports the signal instead of an exit code; observed
        // empty streams are absent.
        let signal = shell("kill -TERM $$").await.unwrap();
        const SIGTERM: i32 = 15;
        assert_eq!(signal, json!({"exit": {"signal": SIGTERM}}));
        for (command, expected) in [
            ("exit 0", json!({"exit": {"code": 0}})),
            (
                "printf '[1]'; printf warning >&2",
                json!({"exit": {"code": 0}, "stdout": "[1]", "stderr": "warning"}),
            ),
        ] {
            assert_eq!(shell(command).await.unwrap(), expected);
        }
        let output = shell("printf '\\377'; exit 3").await.unwrap();
        assert_eq!(output, json!({"exit": {"code": 3}, "stdout": "\u{fffd}"}));

        let sink = Arc::<CapturedOutput>::default();
        let command = json!({"command":"printf partial; exec sleep 3600", "timeout":TIMEOUT});
        let run = workspace.run_with::<RunCommand>(command, &sink, CancellationToken::new());
        let result = expire(run, sink.written(|bytes| bytes == b"partial")).await;
        let (diagnostic, output) = result.unwrap_err().into_parts();
        assert_eq!(diagnostic.context.operation, Operation::Wait);
        assert_eq!(diagnostic.context.subject, Subject::Process);
        assert_eq!(diagnostic.context.effects, Effects::Unknown);
        assert_matches!(&diagnostic.cause, Cause::Message(text) if text.contains(&TIMEOUT.to_string()));
        const SIGKILL: i32 = 9;
        let partial = json!({"exit": {"signal": SIGKILL}, "stdout": "partial"});
        assert_eq!(output, Some(partial));
    }

    #[tokio::test]
    async fn failures_before_spawn_report_their_stage_and_that_nothing_started() {
        let workspace = Workspace::new();
        std::fs::write(workspace.path().join("file-cwd"), "not a directory").unwrap();
        // The schema refuses out-of-bounds commands and timeouts before the call.
        let schema = crate::schema::input_schema_for::<ExecArgs>();
        let validator = crate::arguments::argument_validator(&schema).unwrap();
        for (arguments, field) in [
            (json!({"command":""}), "command"),
            (json!({"command":[]}), "command"),
            (json!({"command":"true", "timeout":0}), "timeout"),
        ] {
            let error = crate::arguments::admit_arguments(
                &schema,
                &validator,
                crate::arguments::Author::Program,
                arguments,
            )
            .unwrap_err();
            let Diagnostic { cause, context } = error.diagnostic();
            assert_matches!(cause, Cause::InvalidArguments(_));
            assert_eq!(context.subject, Subject::argument([field]));
            assert_eq!(context.effects, Effects::Unknown);
        }
        // A missing cwd fails path preflight; a file passes it and fails the handler.
        for (cwd, operation) in [
            ("missing-cwd", Operation::Resolve),
            ("file-cwd", Operation::Validate),
        ] {
            let arguments = json!({"command":"touch started", "cwd":cwd});
            let error = workspace.run::<RunCommand>(arguments).await.unwrap_err();
            let context = error.diagnostic().context;
            assert_eq!(context.operation, operation);
            assert_eq!(context.effects, Effects::NotStarted);
            assert_matches!(&context.subject, Subject::WorkingDirectory(path) if path.as_str().ends_with(cwd), "{context:?}");
        }
        let encoded = json!({"command":r#" ["touch", "started"] "#});
        let error = workspace.run::<RunCommand>(encoded).await.unwrap_err();
        let Diagnostic { cause, context } = error.diagnostic();
        assert_matches!(cause, Cause::InvalidArguments(message) if message.contains("as an array"));
        assert_eq!(context.operation, Operation::Validate);
        assert_eq!(context.effects, Effects::NotStarted);
        assert_eq!(context.subject, Subject::argument(["command"]));
        // Spawn ENOENT can also mean a missing interpreter, so no path is the subject.
        let arguments = json!({"command":["/skyhook-test-missing-executable"]});
        let diagnostic = workspace
            .run::<RunCommand>(arguments)
            .await
            .unwrap_err()
            .diagnostic();
        assert_eq!(diagnostic.context.operation, Operation::Spawn);
        assert_eq!(diagnostic.context.subject, Subject::Process);
        assert_eq!(diagnostic.context.effects, Effects::NotStarted);
        assert_matches!(
            diagnostic.cause,
            Cause::Io(skyhook_base::failure::OsError {
                kind: IoKind::NotFound,
                ..
            })
        );
        assert!(!workspace.path().join("started").exists());
    }

    /// A running command reports the latest of a stream it is keeping. Cancelling
    /// the call stops the command and removes what it staged.
    #[tokio::test]
    async fn cancellation_fails_the_call_as_cancelled_and_discards_its_spill() {
        let workspace = Workspace::new().spilling_past(8);
        let arguments = json!({"command":"printf 123456789; exec sleep 3600"});
        let (sink, cancellation) = (Arc::<CapturedOutput>::default(), CancellationToken::new());
        let run = workspace.run_with::<RunCommand>(arguments, &sink, cancellation.clone());
        let (finished, ()) = tokio::join!(bounded(run), async {
            let (extent, latest) = sink.latest(|(extent, _)| extent.bytes == 9).await;
            assert_eq!((extent.lines(), latest.as_str()), (1, "123456789"));
            cancellation.cancel();
        });
        assert_eq!(finished.unwrap_err().diagnostic().cause, Cause::Cancelled);
        assert_eq!(sink.bytes(), b"12345678");
        bounded(async {
            while !workspace.spilled().is_empty() {
                tokio::task::yield_now().await;
            }
        })
        .await;
    }

    /// Run `command` in `spilling`, with the sink its captures went to.
    async fn produce(
        spilling: &Workspace,
        command: &str,
    ) -> (Result<ProducedOutput, CallError>, Arc<CapturedOutput>) {
        let sink = Arc::<CapturedOutput>::default();
        let arguments = json!({"command":command});
        let produced = spilling.produce::<RunCommand>(arguments, &sink, CancellationToken::new());
        (bounded(produced).await, sink)
    }

    /// A stream within the limit is sent whole. Past it the target keeps the whole
    /// stream in a file of its own: the bytes up to the limit, cut at a character,
    /// are all that was sent, and the file's counts and last bytes come with its end.
    #[tokio::test]
    async fn a_stream_over_the_limit_is_kept_in_a_file_on_its_target() {
        let spilling = Workspace::new().spilling_past(8);
        let (within, sink) = produce(&spilling, "printf 12345678").await;
        assert!(within.unwrap().captures[0].file().is_none());
        assert_eq!(sink.bytes(), b"12345678");
        assert!(spilling.spilled().is_empty());

        // The head's last character would pass the limit, so it is not sent.
        // The spill holds decoded text too: the invalid byte becomes U+FFFD.
        let command = "printf 'one\\ntwo\\303\\251\\nthree\\377\\n'; printf e >&2";
        let (over, sink) = produce(&spilling, command).await;
        let over = over.unwrap();
        let [file] = &spilling.spilled()[..] else {
            panic!("one spill file")
        };
        let text = "one\ntwo\u{e9}\nthree\u{fffd}\n";
        assert_eq!(std::fs::read_to_string(file).unwrap(), text);
        assert_eq!(sink.bytes(), b"one\ntwoe");
        let Some(stream) = over.captures[0].file() else {
            panic!("stdout is in a file")
        };
        assert_eq!(stream.path, crate::tests::text(file));
        let op::Extent {
            bytes,
            newlines,
            ends_line,
        } = stream.extent;
        let counted = (bytes, newlines, ends_line);
        assert_eq!(counted, (text.len() as u64, 3, true));
        assert_eq!(stream.tail, text.as_bytes());
        assert!(over.captures[1].file().is_none());

        // A file that cannot be kept fails the call for the stream it held,
        // with the output that was sent.
        let unwritable = Workspace::new().spilling_past(8);
        std::fs::write(unwritable.path().join("spills"), b"").unwrap();
        let (lost, sink) = produce(&unwritable, "printf 123456789").await;
        let (diagnostic, output) = lost.unwrap_err().into_parts();
        assert_eq!(
            diagnostic.context.subject,
            Subject::Label("/result/stdout".into())
        );
        assert_eq!(sink.bytes(), b"12345678");
        assert_eq!(output.unwrap().streams, StreamEnd::Cut);
    }

    /// A deadline keeps the file with the command's output so far.
    #[tokio::test]
    async fn a_stream_spill_survives_a_deadline() {
        let timed = Workspace::new().spilling_past(8);
        let sink = Arc::<CapturedOutput>::default();
        let arguments = json!({"command":"printf 123456789; exec sleep 3600", "timeout":TIMEOUT});
        let run = timed.produce::<RunCommand>(arguments, &sink, CancellationToken::new());
        let result = expire(run, sink.latest(|(extent, _)| extent.bytes == 9)).await;
        let (_, output) = result.unwrap_err().into_parts();
        let [file] = &timed.spilled()[..] else {
            panic!("one spill file")
        };
        assert_eq!(std::fs::read(file).unwrap(), b"123456789");
        assert!(output.unwrap().captures[0].file().is_some());
    }

    #[tokio::test]
    async fn capture_and_pipe_io_failures_keep_distinct_phases() {
        use crate::{
            output::{
                OutputContext,
                capture::tests::{CaptureStage, FailingCapture},
            },
            spec::tests::{CapturedOutput, call},
        };
        use std::io;

        fn broken() -> io::Error {
            io::Error::new(io::ErrorKind::BrokenPipe, "private details")
        }
        let opaque = Cause::Io(skyhook_base::failure::OsError {
            kind: IoKind::BrokenPipe,
            code: None,
            detail: None,
        });
        let root = tempfile::tempdir().unwrap();
        for (stage, operation) in [
            (CaptureStage::Open, Operation::CreateCapture),
            (CaptureStage::Write, Operation::WriteCapture),
            (CaptureStage::Finish, Operation::FinishCapture),
        ] {
            let producer = OutputContext::new(Arc::new(FailingCapture::new(
                Arc::new(CapturedOutput::default()),
                stage,
                0,
                broken,
            )));
            let context = call(root.path(), producer.clone(), Default::default());
            let captured = async {
                let mut capture = Capture::create(&context, TextCaptureField::Stdout).await?;
                capture.write("output").await?;
                capture.finish(op::StreamRest::None).await
            };
            let error = bounded(captured).await.err().unwrap();
            let diagnostic = error.diagnostic();
            assert_eq!(diagnostic.context.operation, operation);
            assert_eq!(
                diagnostic.context.subject,
                Subject::Label(TextCaptureField::Stdout.pointer().into())
            );
            assert_eq!(diagnostic.context.effects, Effects::Unknown);
            assert_eq!(diagnostic.cause, opaque);
            bounded(producer.settle()).await.unwrap();
        }

        let error = Some(OsError::from(broken()));
        let read = Fault::Pipe {
            pipe: Pipe::Stderr,
            error,
        };
        let diagnostic = CallError::from(Failure::from(read)).diagnostic();
        assert_eq!(diagnostic.context.operation, Operation::Read);
        assert_eq!(
            diagnostic.context.subject,
            Subject::Label("stderr pipe".into())
        );
        assert_eq!(diagnostic.cause, opaque);
    }
}
