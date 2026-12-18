//! File snapshots, directory listings and images.
use crate::diagnostic::PartialContext;
use crate::output::ProducedOutput;
use crate::schema::Absence;
use crate::spec::TargetTool;
use crate::{
    error::CallError,
    spec::{Call, ended},
};
use skyhook_base::failure::{Effects, Operation, Subject};
use skyhook_base::failure::{Failure, Fault};
use skyhook_base::files::{Entry, EntryKind, ReadFrom};
use skyhook_base::path::TargetPath;

use super::super::ImageSummary;
use crate::output::{AsyncOutput, FinishedOutput, TextCaptureField};
use crate::path::{PathAccess, PathArgument};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use skyhook_media::{Classifier, DecodeError, Finished, MAX_IMAGE_BYTES, Step};
use skyhook_worker::{op, op::PathKind};

/// Capture a text file or list a directory, or attach an image.
pub struct Read;

impl TargetTool for Read {
    const NAME: &'static str = "read";
    const DESCRIPTION: &'static str =
        "Capture a complete UTF-8 file or directory listing, or attach a supported image";
    type Input = ReadArgs;
    type Admitted = ReadArgs;
    type Op = op::Read;

    fn result_schema() -> Option<serde_json::Value> {
        Some(crate::schema::result_schema::<ReadOutput>())
    }

    fn admit(input: ReadArgs) -> Result<ReadArgs, crate::error::AdmissionError> {
        Ok(input)
    }

    fn paths(args: &mut ReadArgs) -> Vec<PathArgument<'_>> {
        vec![PathArgument::new(
            &mut args.path,
            PathAccess::Read,
            PathKind::Existing,
        )]
    }

    fn op(args: &mut ReadArgs, call: &Call) -> Result<op::Read, CallError> {
        Ok(op::Read {
            path: args.path.clone(),
            workspace: call.execution_location().workspace.clone(),
            mode: op::ReadMode::Capture {
                inline: call.spills().inline,
                spill: call.spills().name("content"),
            },
            from: ReadFrom::Start,
        })
    }

    async fn render<U: Into<CallError> + Send + 'static>(
        args: ReadArgs,
        mut running: op::Running<op::Read, U>,
        call: &Call,
    ) -> Result<ProducedOutput, CallError> {
        let path = args.path.clone();
        let mut file = Classifier::default();
        let mut text = TextCapture::default();
        let mut entries = DirectoryGroups::default();
        loop {
            let event = tokio::select! {
                event = running.event() => event,
                () = call.cancelled() => {
                    return Err(CallError::cancelled()
                        .operation(Operation::Read, Subject::path(&path))
                        .effects(Effects::OutputIncomplete));
                }
            };
            match event {
                None => break,
                Some(op::ReadEvent::Opened { .. }) => {}
                Some(op::ReadEvent::Bytes(chunk)) => {
                    match file
                        .push(&chunk)
                        .map_err(|error| unreadable(error, &path))?
                    {
                        Step::Pending => {}
                        Step::Text(chunk) => text.write(call, &path, &chunk).await?,
                        Step::Binary => return Err(unreadable(DecodeError::Unsupported, &path)),
                    }
                }
                Some(op::ReadEvent::Entries(listed)) => {
                    for entry in listed {
                        entries.push(entry);
                    }
                }
            }
        }
        let end = ended(running).await??;
        let (shown, spilled) = match end {
            op::ReadEnd::Directory => {
                entries.sort();
                return Ok(ProducedOutput::serialized(ReadOutput::Directory {
                    entries,
                })?);
            }
            op::ReadEnd::File { shown } => (Some(shown), None),
            op::ReadEnd::Binary => return Err(unreadable(DecodeError::Unsupported, &path)),
            op::ReadEnd::Spilled(file) => (None, Some(file)),
        };
        let image = match file.finish().await {
            Ok(Finished::Text(rest)) => {
                text.write(call, &path, &rest).await?;
                let capture = text.finish(call, &path).await?;
                let capture = match spilled {
                    Some(file) => capture.in_file(file),
                    None => capture,
                };
                return Ok(ProducedOutput::serialized(ReadOutput::File {
                    content: String::new(),
                })?
                .with_captures(vec![capture]));
            }
            Ok(Finished::Image(image)) => image,
            Ok(Finished::Binary) => return Err(unreadable(DecodeError::Unsupported, &path)),
            Err(error) => return Err(unreadable(error, &path)),
        };
        let reference = call
            .store_image(shown, &image)
            .await
            .map_err(|error| error.operation(Operation::StoreImage, Subject::path(&path)))?;
        Ok(ProducedOutput::serialized(ReadOutput::Image {
            image: ImageSummary::from(&reference),
        })?
        .with_images(vec![reference]))
    }
}

/// How a file that is not text fails to be shown: an image too large to keep, or bytes
/// that are no image it can show.
fn unreadable(error: DecodeError, path: &TargetPath) -> CallError {
    match error {
        DecodeError::TooLarge => {
            let limit = MAX_IMAGE_BYTES;
            Failure::at(
                Operation::Read,
                Subject::path(path),
                Fault::TooLarge { limit },
            )
            .into()
        }
        DecodeError::Unsupported => {
            CallError::failed("file is neither UTF-8 text nor a supported image")
                .operation(Operation::Read, Subject::path(path))
        }
        error => CallError::failed(error).operation(Operation::Read, Subject::path(path)),
    }
}

/// A text file's capture, opened with its first text.
#[derive(Default)]
struct TextCapture {
    capture: Option<AsyncOutput>,
}

impl TextCapture {
    async fn open(
        capture: Option<AsyncOutput>,
        call: &Call,
        path: &TargetPath,
    ) -> Result<AsyncOutput, CallError> {
        match capture {
            Some(capture) => Ok(capture),
            None => Ok(call
                .text_capture(TextCaptureField::Content)
                .await
                .map_err(|error| error.operation(Operation::CreateCapture, Subject::path(path)))?
                .open_async()),
        }
    }

    async fn write(&mut self, call: &Call, path: &TargetPath, text: &str) -> Result<(), CallError> {
        if text.is_empty() {
            return Ok(());
        }
        let capture = Self::open(self.capture.take(), call, path).await?;
        let capture = self.capture.insert(capture);
        let written = capture.write_text(text).await;
        written.map_err(|error| CallError::io(error).or(Self::at(Operation::WriteCapture, path)))
    }

    async fn finish(self, call: &Call, path: &TargetPath) -> Result<FinishedOutput, CallError> {
        let capture = Self::open(self.capture, call, path).await?;
        let finished = capture.finish().await;
        finished.map_err(|error| CallError::io(error).or(Self::at(Operation::FinishCapture, path)))
    }

    /// The file whose capture failed at `operation`.
    fn at(operation: Operation, path: &TargetPath) -> PartialContext {
        PartialContext::new(operation, Subject::path(path))
    }
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ReadArgs {
    /// File or directory path
    path: TargetPath,
}

#[derive(Serialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum ReadOutput {
    File { content: String },
    Directory { entries: DirectoryGroups },
    Image { image: ImageSummary },
}

#[serde_with::skip_serializing_none]
#[derive(Default, Serialize, JsonSchema)]
struct DirectoryGroups {
    files: Vec<DirectoryFile>,
    directories: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    #[schemars(transform = Absence::List)]
    symlinks: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    #[schemars(transform = Absence::List)]
    other: Vec<String>,
}

#[derive(Serialize, JsonSchema)]
struct DirectoryFile {
    name: String,
    bytes: u64,
}

impl DirectoryGroups {
    /// Classifies by the entry's own metadata, so a symlink is never followed.
    fn push(&mut self, entry: Entry) {
        let Entry { name, kind } = entry;
        match kind {
            EntryKind::File { bytes } => self.files.push(DirectoryFile { name, bytes }),
            EntryKind::Directory => self.directories.push(name),
            EntryKind::Symlink => self.symlinks.push(name),
            EntryKind::Other => self.other.push(name),
        }
    }

    fn sort(&mut self) {
        self.files.sort_by(|left, right| left.name.cmp(&right.name));
        for names in [&mut self.directories, &mut self.symlinks, &mut self.other] {
            names.sort();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::assert_matches;
    use std::sync::Arc;

    use serde_json::json;

    use super::*;
    use crate::diagnostic::Cause;
    use skyhook_base::failure::IoKind;
    use tokio_util::sync::CancellationToken;

    /// Invalid UTF-8 and NUL bytes are not text, whichever chunk they arrive in,
    /// and a file that is neither text nor an image fails as one: one past the
    /// saved-field limit too, whose NUL byte lies beyond all that would be shown.
    #[tokio::test]
    async fn text_is_utf8_without_nul_bytes() {
        let workspace = crate::spec::tests::Workspace::new().spilling_past(128 * 1024);
        let long = "é".repeat(64 * 1024);
        let late = ["a".repeat(256 * 1024).as_bytes(), b"\0"].concat();
        for (name, bytes, text) in [
            ("text", long.as_bytes().to_vec(), Some(long.as_str())),
            ("invalid", b"valid\xff".to_vec(), None),
            ("nul-byte", b"valid\0".to_vec(), None),
            ("split", b"valid\xc3".to_vec(), None),
            ("late-nul-byte", late, None),
            ("late-invalid", [long.as_bytes(), b"\xff"].concat(), None),
            ("late-split", [long.as_bytes(), b"\xf0\x9f"].concat(), None),
        ] {
            std::fs::write(workspace.path().join(name), bytes).unwrap();
            let read = workspace.run::<Read>(json!({"path": name})).await;
            match text {
                Some(text) => assert_eq!(read.unwrap()["content"], text, "{name}"),
                None => assert_matches!(
                    read.unwrap_err().diagnostic().cause,
                    Cause::Message(message) if message.contains("neither UTF-8 text"),
                    "{name}"
                ),
            }
        }
        assert!(workspace.spilled().is_empty());
    }

    /// Only the preview crosses from the worker, ending before a split character.
    /// Images past the same threshold still go to the decoder, not a text spill.
    #[tokio::test]
    async fn a_large_text_snapshot_sends_just_its_head_but_an_image_is_decoded() {
        let workspace = crate::spec::tests::Workspace::new().spilling_past(128 * 1024);
        let path = workspace.path().join("source");
        let args = json!({"path": "source"});
        let image = crate::tests::png_bytes(&vec![0; 256 * 1024]);
        std::fs::write(&path, image).unwrap();
        let read = workspace.run::<Read>(args.clone()).await.unwrap();
        assert_eq!(read["kind"], "image");
        let text = "€".repeat(100_000) + "\nend";
        std::fs::write(&path, &text).unwrap();
        let sink = Arc::<crate::spec::tests::CapturedOutput>::default();
        let read = workspace
            .produce::<Read>(args, &sink, CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(
            sink.bytes(),
            &text.as_bytes()[..text.floor_char_boundary(64 * 1024)]
        );
        let stream = read.captures[0].file().unwrap();
        assert_eq!(stream.extent, op::Extent::default().after(text.as_bytes()));
        let [file] = &workspace.spilled()[..] else {
            panic!("one snapshot")
        };
        assert_eq!(std::fs::read_to_string(file).unwrap(), text);
    }

    #[tokio::test]
    async fn capture_failures_name_their_stage() {
        use crate::output::OutputContext;
        use crate::output::capture::tests::{CaptureStage, FailingCapture};
        use crate::spec::tests::{CapturedOutput, call, run_spec};

        let root = tempfile::tempdir().unwrap();
        tokio::fs::write(root.path().join("source.txt"), "captured text")
            .await
            .unwrap();
        let local = skyhook_worker::local::Local::new(root.path().to_owned());
        for (stage, operation) in [
            (CaptureStage::Open, Operation::CreateCapture),
            (CaptureStage::Write, Operation::WriteCapture),
            (CaptureStage::Finish, Operation::FinishCapture),
        ] {
            let output = OutputContext::new(Arc::new(FailingCapture::new(
                Arc::new(CapturedOutput::default()),
                stage,
                0,
                || std::io::Error::from(std::io::ErrorKind::PermissionDenied),
            )));
            let call = call(root.path(), output.clone(), CancellationToken::new());
            let arguments = json!({"path":"source.txt"});
            let error = run_spec::<Read>(&local, serde_json::from_value(arguments).unwrap(), call)
                .await
                .unwrap_err();
            assert_eq!(error.diagnostic().context.operation, operation);
            assert_matches!(
                error.diagnostic().cause,
                Cause::Io(skyhook_base::failure::OsError {
                    kind: IoKind::PermissionDenied,
                    ..
                })
            );
            output.settle().await.unwrap();
        }
    }

    #[tokio::test]
    async fn directories_group_entries_by_their_own_metadata() {
        let workspace = crate::spec::tests::Workspace::new();
        let listing = workspace.path().join("listing");
        std::fs::create_dir_all(listing.join("directory")).unwrap();
        std::fs::write(listing.join("file"), b"abc").unwrap();
        std::os::unix::fs::symlink(listing.join("file"), listing.join("link")).unwrap();
        let _socket = std::os::unix::net::UnixListener::bind(listing.join("socket")).unwrap();
        let read = async |path| workspace.run::<Read>(json!({"path": path})).await.unwrap();
        assert_eq!(
            read("listing").await,
            json!({"kind":"directory", "entries":{
                "files":[{"name":"file", "bytes":3}], "directories":["directory"],
                "symlinks":["link"], "other":["socket"]
            }})
        );
        assert_eq!(
            read("listing/directory").await,
            json!({"kind":"directory", "entries":{"files":[], "directories":[]}})
        );
    }
}
