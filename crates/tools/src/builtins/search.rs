use crate::reads::{GlobOutput, SearchOutput};
use crate::{
    diagnostic::PartialContext,
    error::{AdmissionError, CallError},
    output::{FinishedOutput, OutputWriter, ProducedOutput},
    path::{PathAccess, PathArgument},
    schema::ResultSchema,
    spec::{Call, LocalRead, TargetTool, ended},
};
use futures_util::StreamExt;
use schemars::JsonSchema;
use serde::Deserialize;
use skyhook_base::failure::{Effects, Operation, Subject};
use skyhook_base::path::TargetPath;
use skyhook_worker::{
    op,
    op::{Case, PathKind},
};
use std::{
    collections::HashMap,
    io::{self, Write as _},
};

/// How many batches of a stream's events render at once.
const RENDERERS: usize = 8;

/// Render batches concurrently and write them in arrival order. Only the actual
/// rendering and writing use blocking threads, never the wait for either.
async fn stream<O: op::Operation, U: Into<CallError>, R: Send + 'static, F>(
    mut running: op::Running<O, U>,
    call: &Call,
    (tool, field, &[open, close]): (&str, &str, &[u8; 2]),
    (operation, root): (Operation, TargetPath),
    render: impl FnMut(Vec<O::Event>) -> F,
    mut push: impl FnMut(&mut CapturedOutput, R) -> io::Result<()> + Send + 'static,
) -> Result<(O::End, FinishedOutput), CallError>
where
    O::Error: Into<CallError>,
    F: Future<Output = Vec<R>>,
{
    let capture = (call.pending_stream_capture(
        crate::output::FieldPointer::result().property(field),
        crate::output::CaptureKind::Json,
    ))
    .await
    .map_err(|error| {
        let subject = Subject::Label(format!("{tool} {field}"));
        error.operation(Operation::CreateCapture, subject)
    })?;
    let mut batches = running.batches().map(render).buffered(RENDERERS);
    let write = async move {
        let mut output = CapturedOutput {
            file: capture.open(),
            open: Some(open),
            close,
        };
        while let Some(batch) = batches.next().await {
            (output, push) = skyhook_base::blocking(move || {
                for item in batch {
                    push(&mut output, item)?;
                }
                io::Result::Ok((output, push))
            })
            .await?;
        }
        io::Result::Ok(output)
    };
    let output = tokio::select! {
        () = call.cancelled() => return Err(CallError::cancelled()
            .operation(operation, Subject::path(&root))
            .effects(Effects::OutputIncomplete)),
        written = write => written.map_err(|error| capture_error(error, Operation::WriteCapture))?,
    };
    let end = ended(running).await?.map_err(Into::into)?;
    let capture = skyhook_base::blocking(move || output.finish())
        .await
        .map_err(|error| capture_error(error, Operation::FinishCapture))?;
    Ok((end, capture))
}

/// Search file contents.
pub struct Search;

impl Search {
    pub const FIELD: &'static str = "matches";
}

impl TargetTool for Search {
    const NAME: &'static str = "search";
    const DESCRIPTION: &'static str = "Search files with ripgrep regex, glob, and ignore semantics. Matches map file paths to arrays of \"line: text\" strings; a long line is cut to a window around its match. Files that could not be searched are listed in `skipped`, and then `matches` is incomplete";
    type Input = SearchArgs;
    type Admitted = SearchArgs;
    type Op = op::Search;
    const RESULT: Option<fn() -> ResultSchema> = Some(|| Self::TOOL.declaration().clone());

    fn admit(input: SearchArgs) -> Result<SearchArgs, AdmissionError> {
        Ok(input)
    }

    fn paths(args: &mut SearchArgs) -> Vec<PathArgument<'_>> {
        vec![PathArgument::new(
            &mut args.path,
            PathAccess::Read,
            PathKind::Existing,
        )]
    }

    fn op(args: &mut SearchArgs, call: &Call) -> Result<op::Search, CallError> {
        Ok(op::Search {
            root: args.path.clone(),
            workspace: call.execution_location().workspace.clone(),
            pattern: std::mem::take(&mut args.pattern),
            fixed: args.fixed,
            word: args.word,
            case: args.case,
            globs: args.glob.as_slice().to_vec(),
            hidden: args.hidden,
            no_ignore: args.no_ignore,
        })
    }

    async fn render<U: Into<CallError> + Send + 'static>(
        args: SearchArgs,
        running: op::Running<op::Search, U>,
        call: &Call,
    ) -> Result<ProducedOutput, CallError> {
        let (skipped, matches) = Self::capture(args, running, call).await?;
        Ok(
            ProducedOutput::serialized(SearchOutput::captured(&skipped))?
                .with_captures(vec![matches]),
        )
    }
}

impl Search {
    pub(crate) async fn capture<U: Into<CallError> + Send + 'static>(
        SearchArgs { path: root, .. }: SearchArgs,
        running: op::Running<op::Search, U>,
        call: &Call,
    ) -> Result<(Vec<op::Skipped>, FinishedOutput), CallError> {
        // A part's lines, joined as they stand in their file's group.
        let lines = |event| {
            let (path, lines, last) = match event {
                op::SearchEvent::Part { path, lines } => (path, lines, false),
                op::SearchEvent::File { path, lines } => (path, lines, true),
            };
            // A non-final part holds about a chunk; a whole file may be one short line.
            let mut rendered = Vec::with_capacity(if last { 0 } else { op::CHUNK_BYTES });
            for line in lines {
                if !rendered.is_empty() {
                    rendered.extend_from_slice(b",\n");
                }
                render_line(&mut rendered, line);
            }
            (path, rendered, last)
        };
        // Each file's group as rendered so far, until its last part: files searched in
        // parallel interleave their parts.
        let mut pending = HashMap::<String, Vec<Vec<u8>>>::new();
        let group = move |matches: &mut CapturedOutput,
                          (path, lines, last): (String, Vec<u8>, bool)| {
            if !last {
                pending.entry(path).or_default().push(lines);
                return Ok(());
            }
            let parts = pending.remove(&path).unwrap_or_default();
            matches.group(&path, parts.into_iter().chain([lines]))
        };
        let render = move |batch: Vec<_>| {
            skyhook_base::blocking(move || batch.into_iter().map(lines).collect())
        };
        let capture = (Self::NAME, Self::FIELD, b"{}");
        let reading = (Operation::Read, root);
        stream(running, call, capture, reading, render, group).await
    }
}

/// Find files by glob.
pub struct Glob;

impl Glob {
    pub const FIELD: &'static str = "paths";
}

impl TargetTool for Glob {
    const NAME: &'static str = "glob";
    const DESCRIPTION: &'static str = "Find files with ripgrep glob and ignore semantics";
    type Input = GlobArgs;
    type Admitted = GlobArgs;
    type Op = op::Glob;
    const RESULT: Option<fn() -> ResultSchema> = Some(|| Self::TOOL.declaration().clone());

    fn admit(input: GlobArgs) -> Result<GlobArgs, AdmissionError> {
        Ok(input)
    }

    fn paths(args: &mut GlobArgs) -> Vec<PathArgument<'_>> {
        vec![PathArgument::new(
            &mut args.path,
            PathAccess::Read,
            PathKind::Existing,
        )]
    }

    fn op(args: &mut GlobArgs, call: &Call) -> Result<op::Glob, CallError> {
        Ok(op::Glob {
            root: args.path.clone(),
            workspace: call.execution_location().workspace.clone(),
            pattern: std::mem::take(&mut args.pattern),
            hidden: args.hidden,
            no_ignore: args.no_ignore,
        })
    }

    async fn render<U: Into<CallError> + Send + 'static>(
        GlobArgs { path: root, .. }: GlobArgs,
        running: op::Running<op::Glob, U>,
        call: &Call,
    ) -> Result<ProducedOutput, CallError> {
        let capture = (Self::NAME, Self::FIELD, b"[]");
        let listing = (Operation::ReadDirectory, root);
        let push = |paths: &mut CapturedOutput, found: Vec<String>| {
            found.iter().try_for_each(|path| paths.push(path))
        };
        let ((), paths) = stream(running, call, capture, listing, std::future::ready, push).await?;
        Ok(ProducedOutput::serialized(GlobOutput::default())?.with_captures(vec![paths]))
    }
}

fn capture_error(error: io::Error, operation: Operation) -> CallError {
    let capture = PartialContext::new(operation, Subject::Label("result capture".into()));
    CallError::io(error).or(capture.effects(Effects::OutputIncomplete))
}

struct CapturedOutput {
    file: OutputWriter,
    // Defer the opening bracket so failure before the first entry leaves no bytes.
    open: Option<u8>,
    close: u8,
}

impl CapturedOutput {
    /// Append an array item or object key.
    fn push(&mut self, path: &str) -> io::Result<()> {
        self.file
            .write_all(&[self.open.take().unwrap_or(b','), b'\n'])?;
        Ok(serde_json::to_writer(&mut self.file, path)?)
    }

    /// Write a file's parts in order without copying them into a file-sized buffer.
    fn group(&mut self, path: &str, parts: impl Iterator<Item = Vec<u8>>) -> io::Result<()> {
        self.push(path)?;
        self.file.write_all(b": [")?;
        let mut separator: &[u8] = b"\n";
        for part in parts.filter(|part| !part.is_empty()) {
            self.file.write_all(separator)?;
            self.file.write_all(&part)?;
            separator = b",\n";
        }
        self.file.write_all(b"\n]")
    }

    fn finish(mut self) -> io::Result<FinishedOutput> {
        if let Some(open) = self.open {
            self.file.write_all(&[open, b'\n'])?;
        }
        self.file.write_all(&[b'\n', self.close])?;
        self.file.finish()
    }
}

/// Append a numbered line as one JSON string. Copy plain text directly; leave
/// escaping of control characters, quotes and backslashes to the serializer.
fn render_line(out: &mut Vec<u8>, line: op::MatchLine) {
    let number = line.number;
    let text = shown(line.excerpt);
    if text
        .bytes()
        .any(|byte| matches!(byte, 0..=31 | b'"' | b'\\'))
    {
        serde_json::to_writer(out, &format_args!("{number}: {text}"))
            .expect("text serializes into memory");
        return;
    }
    out.push(b'"');
    serde_json::to_writer(&mut *out, &number).expect("number serializes into memory");
    out.extend_from_slice(b": ");
    out.extend_from_slice(text.as_bytes());
    out.push(b'"');
}

/// A matched line as shown: whole, or its window marked with how long the line was.
fn shown(excerpt: op::Excerpt) -> String {
    match excerpt.length {
        None => excerpt.text,
        Some(length) => format!(
            "{}{}{} (line truncated, {length} bytes)",
            if excerpt.cut_before { "…" } else { "" },
            excerpt.text,
            if excerpt.cut_after { "…" } else { "" },
        ),
    }
}

/// `line` whole when it is short; otherwise the window around `found`, its match,
/// marked with how long the line was.
pub fn excerpt(line: &[u8], found: Option<std::ops::Range<usize>>) -> String {
    shown(skyhook_worker::op::excerpt(line, found))
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SearchArgs {
    /// Regex
    pattern: String,
    /// File or directory to search
    #[serde(default = "super::default_dot")]
    path: TargetPath,
    /// Include/exclude globs. Prefix exclusions with `!`; later globs override earlier ones
    #[serde(default)]
    glob: super::OneOrMany<String>,
    /// Treat `pattern` as literal text
    #[serde(default)]
    fixed: bool,
    #[serde(default)]
    case: Case,
    /// Require whole-word matches
    #[serde(default)]
    word: bool,
    /// Include hidden files and directories
    #[serde(default)]
    hidden: bool,
    /// Ignore .gitignore and related ignore files
    #[serde(default)]
    no_ignore: bool,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct GlobArgs {
    /// File glob, such as `src/**/*.md`
    pattern: String,
    /// Directory to enumerate
    #[serde(default = "super::default_dot")]
    path: TargetPath,
    /// Include hidden files and directories
    #[serde(default)]
    hidden: bool,
    /// Ignore .gitignore and related ignore files
    #[serde(default)]
    no_ignore: bool,
}

#[cfg(test)]
mod tests {
    use std::assert_matches;

    use super::*;
    use crate::diagnostic::Cause;
    use crate::output::capture::tests::{CaptureStage, FailingCapture};
    use serde_json::json;
    use skyhook_base::failure::IoKind;
    use std::sync::Arc;

    /// A search's admitted input rooted at `path`.
    fn under(path: &std::path::Path) -> SearchArgs {
        serde_json::from_value(json!({"pattern": "needle", "path": path})).unwrap()
    }

    #[tokio::test]
    async fn invalid_patterns_identify_their_arguments() {
        let workspace = crate::spec::tests::Workspace::new();
        let invalid = "[z-a]";
        let pattern = json!({"pattern": invalid});
        let glob = json!({"pattern":"needle", "glob":["*.rs", invalid]});
        for (result, argument) in [
            (workspace.run::<Search>(pattern.clone()).await, "/pattern"),
            (workspace.run::<Search>(glob).await, "/glob/1"),
            (workspace.run::<Glob>(pattern).await, "/pattern"),
        ] {
            let error = result.unwrap_err();
            let diagnostic = error.diagnostic();
            assert_matches!(diagnostic.cause, Cause::InvalidArguments(_));
            assert_eq!(diagnostic.context.operation, Operation::Validate);
            assert_eq!(
                diagnostic.context.subject,
                Subject::Argument(argument.into())
            );
        }
    }

    #[test]
    fn long_lines_show_their_window_and_length() {
        let line = format!("{}end", "x".repeat(2000));
        let shown = excerpt(line.as_bytes(), Some(2000..2004));
        assert!(
            shown.starts_with('…') && shown.ends_with("end (line truncated, 2003 bytes)"),
            "{shown}"
        );
        assert_eq!(excerpt(b"short", None), "short");
    }

    #[test]
    fn numbered_lines_escape_like_json_strings() {
        let number = u64::MAX;
        for ch in ('\0'..='\x7f').chain(['é', '🌱']) {
            let text = format!("a{ch}b");
            let excerpt = op::excerpt(text.as_bytes(), None);
            let mut rendered = Vec::new();
            render_line(&mut rendered, op::MatchLine { number, excerpt });
            let expected = serde_json::to_vec(&format!("{number}: {text}")).unwrap();
            assert_eq!(rendered, expected, "{ch:?}");
        }
    }

    #[tokio::test]
    async fn capture_failures_preserve_their_phase() {
        let root = tempfile::tempdir().unwrap();
        let input = root.path().join("input");
        std::fs::write(&input, "needle\n".repeat(20_000)).unwrap();
        let local = skyhook_worker::local::Local::new(root.path().to_owned());
        for (stage, failure, skip) in [
            (CaptureStage::Write, Operation::WriteCapture, 1),
            (CaptureStage::Finish, Operation::FinishCapture, 0),
        ] {
            let sink = Arc::new(crate::spec::tests::CapturedOutput::default());
            let output = crate::output::OutputContext::new(Arc::new(FailingCapture::new(
                sink,
                stage,
                skip,
                || std::io::Error::from(std::io::ErrorKind::PermissionDenied),
            )));
            let call = crate::spec::tests::call(root.path(), output.clone(), Default::default());
            let rendered =
                crate::spec::tests::run_spec::<Search>(&local, under(&input), call).await;
            let diagnostic = rendered.unwrap_err().diagnostic();
            assert_eq!(diagnostic.context.operation, failure);
            assert_eq!(
                diagnostic.context.subject,
                Subject::Label("result capture".into())
            );
            assert_eq!(diagnostic.context.effects, Effects::OutputIncomplete);
            assert_matches!(
                diagnostic.cause,
                Cause::Io(skyhook_base::failure::OsError {
                    kind: IoKind::PermissionDenied,
                    ..
                })
            );
            crate::tests::bounded(output.settle()).await.unwrap();
        }
    }

    /// Files searched in parallel interleave their parts; each match stays its own file's.
    #[tokio::test]
    async fn interleaved_parts_stay_with_their_files() {
        let lines = |path: &str, numbers: std::ops::RangeInclusive<u64>| {
            let line = |number| {
                let text = path.to_owned();
                let (cut_before, cut_after, length) = (false, false, None);
                let excerpt = op::Excerpt {
                    text,
                    cut_before,
                    cut_after,
                    length,
                };
                op::MatchLine { number, excerpt }
            };
            (path.to_owned(), numbers.map(line).collect::<Vec<_>>())
        };
        let part = |(path, lines)| op::SearchEvent::Part { path, lines };
        let file = |(path, lines)| op::SearchEvent::File { path, lines };
        let events = [
            part(lines("a", 1..=2)),
            part(lines("b", 1..=2)),
            part(lines("a", 3..=4)),
            file(lines("b", 3..=5)),
            file(lines("a", 5..=5)),
        ];
        let (sender, receiver) = tokio::sync::mpsc::channel(events.len());
        for event in events {
            sender.try_send(event).unwrap();
        }
        drop(sender);
        let running: op::Running<op::Search, CallError> =
            op::Running::new(receiver, async { Ok(Ok(Vec::new())) }, ());
        let sink = Arc::new(crate::spec::tests::CapturedOutput::default());
        let output = crate::output::OutputContext::new(sink.clone());
        let root = tempfile::tempdir().unwrap();
        let call = crate::spec::tests::call(root.path(), output.clone(), Default::default());
        Search::render(under(root.path()), running, &call)
            .await
            .unwrap();
        crate::tests::bounded(output.settle()).await.unwrap();
        let matches: std::collections::BTreeMap<String, Vec<String>> =
            serde_json::from_slice(&sink.bytes()).unwrap();
        for name in ["a", "b"] {
            let expected: Vec<_> = (1..=5).map(|line| format!("{line}: {name}")).collect();
            assert_eq!(matches[name], expected, "{name}");
        }
    }

    #[tokio::test]
    async fn grouped_search_preserves_whitespace_and_reports_binary_files() {
        let workspace = crate::spec::tests::Workspace::new();
        let directory = workspace.path().join("files");
        std::fs::create_dir(&directory).unwrap();
        std::fs::write(directory.join("a.txt"), "  needle  \nneedle again\n").unwrap();
        // Discover the NUL after the matching line has already been read.
        let binary = format!("needle\n{}\0hidden", "x".repeat(128 * 1024));
        std::fs::write(directory.join("b.bin"), binary).unwrap();
        std::fs::write(directory.join("z.txt"), "needle last\n").unwrap();
        let search = async |args| workspace.run::<Search>(args).await.unwrap();
        // Paths are spelled natively.
        let native = |name| {
            std::path::Path::new("files")
                .join(name)
                .into_os_string()
                .into_string()
                .unwrap()
        };
        let skipped = json!([{"path":native("b.bin"),"reason":"binary"}]);
        assert_eq!(
            search(json!({"path":"files","pattern":"needle"})).await,
            json!({"matches":{
                (native("a.txt")):["1:   needle  ", "2: needle again"],
                (native("z.txt")):["1: needle last"]
            }, "skipped":skipped})
        );
        let only_skipped = json!({"matches":{}, "skipped":skipped});
        assert_eq!(
            search(json!({"path":"files","pattern":"absent"})).await,
            only_skipped
        );
        assert_eq!(
            search(json!({"path":native("b.bin"),"pattern":"needle"})).await,
            only_skipped
        );
    }

    /// A file or directory the search cannot read is listed and skipped; the other
    /// files' matches stay.
    #[tokio::test]
    async fn unreadable_entries_are_skipped() {
        use std::os::unix::fs::PermissionsExt as _;
        let workspace = crate::spec::tests::Workspace::new();
        let directory = workspace.path().join("files");
        for file in ["closed/inner.txt", "locked.txt", "open.txt"] {
            let path = directory.join(file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, "needle\n").unwrap();
        }
        let mode = |path: &str, mode| {
            std::fs::set_permissions(directory.join(path), std::fs::Permissions::from_mode(mode))
                .unwrap();
        };
        mode("closed", 0o000);
        mode("locked.txt", 0o000);
        let searched = workspace.run::<Search>(json!({"path":"files","pattern":"needle"}));
        let searched = searched.await;
        mode("closed", 0o700);
        let value = searched.unwrap();
        assert_eq!(value["matches"]["files/open.txt"], json!(["1: needle"]));
        assert_eq!(
            value["skipped"],
            json!([
                {"path":"files/closed","reason":"unlisted"},
                {"path":"files/locked.txt","reason":"unopened"},
            ])
        );
    }
}
