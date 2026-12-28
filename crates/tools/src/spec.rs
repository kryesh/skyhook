//! Target tools as the host runs them: each builds one operation from its admitted
//! input, and renders that operation's events and end into its result, with what its
//! call has on the host.
use std::future::Future;

use crate::builtins::{Glob, Read, Search};
use crate::reads::Collected;
pub use crate::reads::ReadTool;
use schemars::JsonSchema;
use serde::de::DeserializeOwned;
use skyhook_worker::{local::Local, op::Running, protocol::Wire, target::Target as _};

use crate::{
    error::AdmissionError,
    error::CallError,
    output::{
        CaptureKind, FieldPointer, OutputContext, PendingOutput, ProducedOutput, TextCaptureField,
    },
    path::{PathArgument, PathNeed},
    target::ExecutionLocation,
};

/// The workspace itself, as a path relative to it: what an omitted path
/// argument names.
pub const DEFAULT_PATH: &str = ".";

/// The `{path, target?}` argument a tool that copies a source declares.
pub const SOURCE_ARGUMENT: &str = "from";

pub trait TargetTool: Send + Sync + 'static {
    const NAME: &'static str;
    const DESCRIPTION: &'static str;
    type Input: DeserializeOwned + JsonSchema + 'static;
    type Admitted: Send + 'static;
    type Op: Wire;

    /// The result's schema; a tool without one completes without a result.
    const RESULT: Option<fn() -> crate::schema::ResultSchema>;

    /// Validate `input` before approval.
    fn admit(input: Self::Input) -> Result<Self::Admitted, AdmissionError>;

    /// The paths to resolve where the call runs, rewritten in place to their resolved
    /// spellings.
    fn paths(admitted: &mut Self::Admitted) -> Vec<PathArgument<'_>>;

    /// The operation the call runs, taking from `admitted` what it needs but its paths,
    /// which stay there to take their resolutions.
    fn op(admitted: &mut Self::Admitted, call: &Call) -> Result<Self::Op, CallError>;

    /// The call's result, from its running operation's events and end, with its
    /// admitted input as its paths resolved. Dropping `running` stops the operation.
    fn render<U: Into<CallError> + Send + 'static>(
        admitted: Self::Admitted,
        running: Running<Self::Op, U>,
        call: &Call,
    ) -> impl Future<Output = Result<ProducedOutput, CallError>> + Send;
}

/// What a call's target keeps in files of its own instead of sending back: output
/// past `inline` bytes of one body or stream, in its spill directory for the session.
/// It reports the last `tail` bytes of a stream it kept, and while the stream runs,
/// at most every `live`.
#[derive(Clone, Debug)]
pub struct Spills {
    session: String,
    job: skyhook_base::job::JobId,
    pub inline: u64,
    pub tail: u64,
    pub live: std::time::Duration,
}

impl Spills {
    pub fn new(
        session: &impl std::fmt::Display,
        job: skyhook_base::job::JobId,
        (inline, tail, live): (u64, u64, std::time::Duration),
    ) -> Self {
        let session = session.to_string();
        Self {
            session,
            job,
            inline,
            tail,
            live,
        }
    }

    /// Which part of a job's output a generated spill file name identifies.
    pub fn part(file: &str) -> Option<&str> {
        let (job, rest) = file.strip_prefix("job")?.split_once('-')?;
        let (part, token) = rest.rsplit_once('-')?;
        if !matches!(job.as_bytes().first(), Some(b'1'..=b'9')) {
            return None;
        }
        job.parse::<u64>().ok()?;
        skyhook_base::hex::Digest::<16>::from_lowercase_hex(token)?;
        Some(part)
    }

    /// A file no other call names, for `part` of this call's output.
    pub fn name(&self, part: &str) -> skyhook_worker::fs::spill::SpillName {
        let stem = format!("job{}-{part}", self.job);
        skyhook_worker::fs::spill::SpillName::unique(&self.session, &stem)
    }
}

/// What a target tool's call has on the host: where it runs, its environment,
/// its cancellation, its opened source, its output and what its target spills.
#[derive(Clone)]
pub struct Call {
    location: ExecutionLocation,
    spills: Spills,
    pub(crate) process_environment: skyhook_worker::origin::ProcessEnvironment,
    cancellation: tokio_util::sync::CancellationToken,
    output: OutputContext,
    source: Option<crate::source::Source>,
}

impl Call {
    pub fn new(
        location: ExecutionLocation,
        process_environment: skyhook_worker::origin::ProcessEnvironment,
        cancellation: tokio_util::sync::CancellationToken,
        output: OutputContext,
        spills: Spills,
    ) -> Self {
        Self {
            location,
            spills,
            process_environment,
            cancellation,
            output,
            source: None,
        }
    }

    /// Attach the opened source argument.
    pub fn with_source(mut self, source: Option<crate::source::Source>) -> Self {
        self.source = source;
        self
    }

    /// The source argument; the executor opens it for every call naming one.
    pub(crate) fn source(&self) -> Result<&crate::source::Source, CallError> {
        self.source
            .as_ref()
            .ok_or_else(|| CallError::failed("source was not opened"))
    }

    pub(crate) fn execution_location(&self) -> &ExecutionLocation {
        &self.location
    }
    pub(crate) fn spills(&self) -> &Spills {
        &self.spills
    }
    pub(crate) fn cancellation_token(&self) -> tokio_util::sync::CancellationToken {
        self.cancellation.clone()
    }
    pub(crate) fn is_cancelled(&self) -> bool {
        self.cancellation.is_cancelled()
    }
    pub(crate) async fn cancelled(&self) {
        self.cancellation.cancelled().await;
    }
    pub(crate) async fn pending_stream_capture(
        &self,
        field: FieldPointer,
        kind: CaptureKind,
    ) -> Result<PendingOutput, CallError> {
        Ok(self.output.pending_stream_capture(field, kind).await?)
    }
    pub(crate) async fn text_capture(
        &self,
        field: TextCaptureField,
    ) -> Result<PendingOutput, CallError> {
        Ok(self.output.text_capture(field).await?)
    }
    pub(crate) async fn store_image(
        &self,
        path: Option<String>,
        image: skyhook_media::Image,
    ) -> Result<skyhook_media::ImageRef, CallError> {
        Ok(self.output.store_image(path, image).await?)
    }
}

impl ReadTool {
    pub fn name(self) -> &'static str {
        match self {
            Self::Read => Read::NAME,
            Self::Glob => Glob::NAME,
            Self::Search => Search::NAME,
        }
    }
}

/// A read the caller can render in full, without a separate worker capture.
pub trait LocalRead: TargetTool {
    const TOOL: ReadTool;

    fn collect(
        local: &Local,
        admitted: Self::Admitted,
        call: &Call,
        paths: &[PathNeed],
    ) -> impl Future<Output = Result<Collected, CallError>> + Send;
}

impl LocalRead for Glob {
    const TOOL: ReadTool = ReadTool::Glob;

    async fn collect(
        local: &Local,
        admitted: Self::Admitted,
        call: &Call,
        _: &[PathNeed],
    ) -> Result<Collected, CallError> {
        run_op::<Self>(local, admitted, call).await?;
        Ok(Collected::Glob)
    }
}

impl LocalRead for Search {
    const TOOL: ReadTool = ReadTool::Search;

    async fn collect(
        local: &Local,
        mut admitted: Self::Admitted,
        call: &Call,
        _: &[PathNeed],
    ) -> Result<Collected, CallError> {
        let op = Self::op(&mut admitted, call)?;
        let Ok(running) = local.run(op).await;
        let (skipped, _) = Self::capture(admitted, running, call).await?;
        Ok(Collected::Search(skipped))
    }
}

/// Run a delegated read after checking the resolved paths remain inside the root.
pub async fn run_local<S: LocalRead>(
    local: &Local,
    input: S::Input,
    call: Call,
) -> Result<Collected, CallError> {
    let (admitted, needs) = resolve_local::<S>(local, input, &call).await?;
    if needs.iter().any(|need| need.path.outside) {
        return Err(CallError::unavailable(S::NAME));
    }
    S::collect(local, admitted, &call, &needs).await
}

async fn run_op<S: TargetTool + ?Sized>(
    local: &Local,
    mut admitted: S::Admitted,
    call: &Call,
) -> Result<ProducedOutput, CallError> {
    let op = S::op(&mut admitted, call)?;
    let Ok(running) = local.run(op).await;
    S::render(admitted, running, call).await
}

async fn resolve_local<S: TargetTool>(
    local: &Local,
    input: S::Input,
    call: &Call,
) -> Result<(S::Admitted, Vec<PathNeed>), CallError> {
    let mut admitted = S::admit(input)?;
    let location = call.execution_location();
    let paths = S::paths(&mut admitted);
    let needs = if let Some(request) = crate::path::request(&paths, location) {
        let Ok(Ok(resolved)) = local.call(request).await;
        let paths = crate::path::admit(paths, resolved, location)?;
        if let Some(error) = paths.unresolved {
            return Err(error.into());
        }
        paths.needs
    } else {
        Vec::new()
    };
    Ok((admitted, needs))
}

/// How a running operation ended, its target's unreachable failures reported as a
/// call's.
pub(crate) async fn ended<O: skyhook_worker::op::Operation, U: Into<CallError>>(
    running: skyhook_worker::op::Running<O, U>,
) -> Result<Result<O::End, O::Error>, CallError> {
    running.end().await.map_err(Into::into)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::error::OperationError;
    use crate::output::{CaptureEvent, CaptureId, OutputEvent, OutputSink};
    use serde_json::{Value, json};
    use std::collections::BTreeMap;
    use std::sync::Arc;
    use tokio::sync::watch;

    /// Both the file and its matches exceed an operation's event window. A blocked
    /// producer must not occupy the only thread that can render or write a capture.
    #[test]
    fn local_captures_progress_with_one_blocking_thread() {
        async fn delegated<S: LocalRead>(workspace: &Workspace, args: Value) -> Value {
            let sink = Arc::<CapturedOutput>::default();
            let output = OutputContext::new(sink.clone());
            let call = call(workspace.path(), output, Default::default());
            let input = serde_json::from_value(args).unwrap();
            run_local::<S>(&workspace.local, input, call).await.unwrap();
            serde_json::from_slice(&sink.bytes()).unwrap()
        }

        let runtime = tokio::runtime::Builder::new_current_thread()
            .max_blocking_threads(1)
            .enable_time()
            .build()
            .unwrap();
        let check = async {
            let workspace = Workspace::new();
            let line = "needle".repeat(128);
            let text = format!("{line}\n").repeat(1024);
            std::fs::write(workspace.path().join("input"), &text).unwrap();
            let (search, glob, read) = tokio::join!(
                delegated::<Search>(&workspace, json!({"path":"input", "pattern":"needle"})),
                delegated::<Glob>(&workspace, json!({"pattern":"*"})),
                workspace.run::<Read>(json!({"path":"input"})),
            );
            assert_eq!(read.unwrap()["content"], text);
            assert_eq!(glob, json!(["input"]));
            let expected: Vec<_> = (1..=1024).map(|n| format!("{n}: {line}")).collect();
            assert_eq!(search["input"], json!(expected));
        };
        let result = runtime.block_on(async {
            tokio::time::timeout(std::time::Duration::from_secs(20), check).await
        });
        // A stuck blocking task would hang the runtime's destructor after timeout.
        runtime.shutdown_background();
        result.unwrap();
    }

    /// A capture as its sink received it.
    struct Captured {
        field: FieldPointer,
        kind: CaptureKind,
        bytes: Vec<u8>,
        latest: Option<(skyhook_worker::op::Extent, String)>,
    }

    #[derive(Default)]
    pub(crate) struct CapturedOutput(watch::Sender<BTreeMap<CaptureId, Captured>>);

    fn joined(captures: &BTreeMap<CaptureId, Captured>) -> Vec<u8> {
        (captures.values())
            .flat_map(|captured| captured.bytes.iter().copied())
            .collect()
    }

    impl CapturedOutput {
        pub(crate) fn bytes(&self) -> Vec<u8> {
            joined(&self.0.borrow())
        }

        /// Once this sink has received output that `ready` accepts, which it returns.
        pub(crate) async fn written(&self, ready: impl Fn(&[u8]) -> bool) -> Vec<u8> {
            let mut captures = self.0.subscribe();
            let wanted = captures.wait_for(|captures| ready(&joined(captures)));
            joined(&crate::tests::bounded(wanted).await.unwrap())
        }

        /// Once a capture's target told of the latest of its stream, as `ready`
        /// accepts it: that report.
        pub(crate) async fn latest(
            &self,
            ready: impl Fn(&(skyhook_worker::op::Extent, String)) -> bool,
        ) -> (skyhook_worker::op::Extent, String) {
            let mut captures = self.0.subscribe();
            let told = |captures: &BTreeMap<CaptureId, Captured>| {
                let mut latest = captures
                    .values()
                    .filter_map(|captured| captured.latest.as_ref());
                latest.find(|latest| ready(latest)).cloned()
            };
            let wanted = captures.wait_for(|captures| told(captures).is_some());
            told(&crate::tests::bounded(wanted).await.unwrap()).unwrap()
        }

        /// `output`'s value with each capture it finished placed at its field.
        pub(crate) fn fold(&self, output: ProducedOutput) -> Value {
            let captures = self.0.borrow();
            let mut value = output.value;
            for finished in &output.captures {
                let Captured {
                    field, kind, bytes, ..
                } = &captures[&finished.id()];
                let captured = match kind {
                    CaptureKind::Text => Value::String(String::from_utf8(bytes.clone()).unwrap()),
                    CaptureKind::Json => serde_json::from_slice(bytes).unwrap(),
                };
                let field = field.relative_to(&FieldPointer::result()).unwrap();
                let segments: Vec<_> = field.segments().collect();
                let Some((last, parents)) = segments.split_last() else {
                    value = captured;
                    continue;
                };
                let parent =
                    (parents.iter()).fold(&mut value, |value, key| &mut value[key.as_str()]);
                parent[last.as_str()] = captured;
            }
            value
        }
    }

    impl OutputSink for CapturedOutput {
        fn send(&self, event: OutputEvent) -> std::io::Result<()> {
            let OutputEvent::Capture(event) = event else {
                return Ok(());
            };
            self.0.send_modify(|captures| match event {
                CaptureEvent::Open { id, field, kind } => {
                    let (bytes, latest) = (Vec::new(), None);
                    let captured = Captured {
                        field,
                        kind,
                        bytes,
                        latest,
                    };
                    captures.insert(id, captured);
                }
                CaptureEvent::Latest { id, tail } => {
                    captures.get_mut(&id).unwrap().latest = Some((tail.extent, tail.text));
                }
                CaptureEvent::Write { id, data } => {
                    captures.get_mut(&id).unwrap().bytes.extend(data)
                }
                CaptureEvent::Discard { id } => {
                    captures.remove(&id);
                }
                CaptureEvent::Finish { .. } => {}
            });
            Ok(())
        }
    }

    /// Exercise a spec with a local worker. The fixture supplies its typed input;
    /// only the host catalog decides what arguments to offer and admit.
    pub(crate) async fn run_spec<S: TargetTool>(
        local: &Local,
        input: S::Input,
        call: Call,
    ) -> Result<ProducedOutput, CallError> {
        let (admitted, _) = resolve_local::<S>(local, input, &call).await?;
        run_op::<S>(local, admitted, &call).await
    }

    /// A call in `root`, whose target spills what passes the saved-field limit.
    pub(crate) fn call(
        root: &std::path::Path,
        output: OutputContext,
        cancellation: tokio_util::sync::CancellationToken,
    ) -> Call {
        let inline = skyhook_base::limits::SAVED_FIELD_BYTES;
        spilling_call(root, output, cancellation, inline)
    }

    /// A call in `root`, whose target spills what passes `inline` bytes.
    fn spilling_call(
        root: &std::path::Path,
        output: OutputContext,
        cancellation: tokio_util::sync::CancellationToken,
        inline: u64,
    ) -> Call {
        let job = skyhook_base::job::JobId::new(1).unwrap();
        Call::new(
            ExecutionLocation::root(crate::tests::text(root)),
            Default::default(),
            cancellation,
            output,
            Spills::new(&"session", job, (inline, 64, std::time::Duration::ZERO)),
        )
    }

    /// A local worker with its spills beside the workspace's files and each
    /// spec's captures folded into its result.
    pub(crate) struct Workspace {
        pub(crate) root: tempfile::TempDir,
        local: skyhook_worker::local::Local,
        inline: u64,
    }

    impl Workspace {
        pub(crate) fn new() -> Self {
            let root = tempfile::tempdir().unwrap();
            let local = skyhook_worker::local::Local::new(root.path().to_owned());
            let local = local.spilling_in(Some(root.path().join("spills")));
            let inline = skyhook_base::limits::SAVED_FIELD_BYTES;
            Self {
                root,
                local,
                inline,
            }
        }

        /// The workspace, its calls spilling what passes `inline` bytes.
        pub(crate) fn spilling_past(self, inline: u64) -> Self {
            Self { inline, ..self }
        }

        /// The session's spill files, by name.
        pub(crate) fn spilled(&self) -> Vec<std::path::PathBuf> {
            let files = std::fs::read_dir(self.path().join("spills/session"));
            let mut files: Vec<_> = (files.into_iter().flatten().flatten())
                .map(|entry| entry.path())
                .collect();
            files.sort();
            files
        }

        pub(crate) fn path(&self) -> &std::path::Path {
            self.root.path()
        }

        pub(crate) async fn run<S: TargetTool>(
            &self,
            arguments: Value,
        ) -> Result<Value, OperationError<Value>> {
            let cancellation = tokio_util::sync::CancellationToken::new();
            self.run_with::<S>(arguments, &Arc::default(), cancellation)
                .await
        }

        /// Run `S` with `sink` receiving its output as it runs, until `cancellation`.
        pub(crate) async fn run_with<S: TargetTool>(
            &self,
            arguments: Value,
            sink: &Arc<CapturedOutput>,
            cancellation: tokio_util::sync::CancellationToken,
        ) -> Result<Value, OperationError<Value>> {
            let result = self.produce::<S>(arguments, sink, cancellation).await;
            result.map(|output| sink.fold(output)).map_err(|error| {
                let (diagnostic, output) = error.into_facts();
                OperationError::from_facts(diagnostic, output.map(|output| sink.fold(output)))
            })
        }

        /// [`run_with`](Self::run_with), the output as produced: its captures in `sink`.
        pub(crate) async fn produce<S: TargetTool>(
            &self,
            arguments: Value,
            sink: &Arc<CapturedOutput>,
            cancellation: tokio_util::sync::CancellationToken,
        ) -> Result<ProducedOutput, CallError> {
            let output = OutputContext::new(sink.clone());
            let call = spilling_call(self.path(), output.clone(), cancellation, self.inline);
            let input = serde_json::from_value(arguments).unwrap();
            let result = run_spec::<S>(&self.local, input, call).await;
            crate::tests::bounded(output.settle()).await.unwrap();
            result
        }
    }
}
