//! Atomic writes, exact replacements, and removals.
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use skyhook_base::{
    failure::{Effects, Operation, Subject},
    limits::MODEL_CONTENT_BYTES,
    path::TargetPath,
};
use skyhook_worker::op::{self, PathKind, RemoveKind};

use crate::{
    diagnostic::PartialContext,
    error::{AdmissionError, CallError},
    output::ProducedOutput,
    path::{PathAccess, PathArgument},
    schema::ResultSchema,
    spec::{Call, TargetTool, ended},
};

/// Atomically create or replace a file.
pub struct WriteFile;

impl TargetTool for WriteFile {
    const NAME: &'static str = "write";
    const DESCRIPTION: &'static str =
        "Atomically create or replace a workspace file with UTF-8 `content`";
    type Input = WriteArgs;
    type Admitted = WriteArgs;
    type Op = op::Write;
    const RESULT: Option<fn() -> ResultSchema> = Some(ResultSchema::of::<WriteOutput>);

    fn admit(write: WriteArgs) -> Result<WriteArgs, AdmissionError> {
        if write.content.len() <= MODEL_CONTENT_BYTES {
            return Ok(write);
        }
        let message = crate::diagnostic::write_too_large(write.content.len(), MODEL_CONTENT_BYTES);
        Err(AdmissionError::failed(message).context(unchanged(Operation::Validate, &write.path)))
    }

    fn paths(write: &mut WriteArgs) -> Vec<PathArgument<'_>> {
        vec![PathArgument::new(
            &mut write.path,
            PathAccess::Write,
            PathKind::Writable,
        )]
    }

    fn op(write: &mut WriteArgs, _: &Call) -> Result<op::Write, CallError> {
        Ok(op::Write {
            path: write.path.clone(),
            content: op::Content::Inline(std::mem::take(&mut write.content).into()),
            mode: None,
            expected: None,
        })
    }

    async fn render<U: Into<CallError> + Send + 'static>(
        _: WriteArgs,
        running: op::Running<op::Write, U>,
        _: &Call,
    ) -> Result<ProducedOutput, CallError> {
        let op::Written { bytes } = ended(running).await??;
        Ok(ProducedOutput::serialized(WriteOutput { bytes })?)
    }
}

/// Replace exact text in a file.
pub struct ReplaceText;

impl TargetTool for ReplaceText {
    const NAME: &'static str = "replace";
    const DESCRIPTION: &'static str = "Replace exact text in a UTF-8 workspace file";
    type Input = op::Replace;
    type Admitted = op::Replace;
    type Op = op::Replace;
    const RESULT: Option<fn() -> ResultSchema> = None;

    /// Reject input over the content limit.
    fn admit(replace: op::Replace) -> Result<op::Replace, AdmissionError> {
        let input = replace.old.len().saturating_add(replace.new.len());
        if input <= MODEL_CONTENT_BYTES {
            return Ok(replace);
        }
        Err(AdmissionError::invalid_arguments(format!(
            "replace input is {input} bytes, exceeding the {MODEL_CONTENT_BYTES}-byte limit"
        ))
        .context(unchanged(Operation::Validate, &replace.path)))
    }

    fn paths(args: &mut op::Replace) -> Vec<PathArgument<'_>> {
        vec![PathArgument::new(
            &mut args.path,
            PathAccess::Write,
            PathKind::Existing,
        )]
    }

    fn op(replace: &mut op::Replace, _: &Call) -> Result<op::Replace, CallError> {
        Ok(op::Replace {
            path: replace.path.clone(),
            old: std::mem::take(&mut replace.old),
            new: std::mem::take(&mut replace.new),
            count: replace.count,
        })
    }

    async fn render<U: Into<CallError> + Send + 'static>(
        _: op::Replace,
        running: op::Running<op::Replace, U>,
        _: &Call,
    ) -> Result<ProducedOutput, CallError> {
        ended(running).await??;
        Ok(ProducedOutput::new(serde_json::Value::Null))
    }
}

/// Remove a file, symlink or directory.
pub struct RemoveEntry;

impl TargetTool for RemoveEntry {
    const NAME: &'static str = "remove";
    const DESCRIPTION: &'static str = "Remove a workspace file, symlink, or directory";
    type Input = op::Remove;
    type Admitted = op::Remove;
    type Op = op::Remove;
    const RESULT: Option<fn() -> ResultSchema> = Some(ResultSchema::of::<RemoveOutput>);

    fn admit(remove: op::Remove) -> Result<op::Remove, AdmissionError> {
        Ok(remove)
    }

    fn paths(args: &mut op::Remove) -> Vec<PathArgument<'_>> {
        vec![PathArgument::new(
            &mut args.path,
            PathAccess::Write,
            PathKind::Removable,
        )]
    }

    fn op(remove: &mut op::Remove, _: &Call) -> Result<op::Remove, CallError> {
        let (path, recursive) = (remove.path.clone(), remove.recursive);
        Ok(op::Remove { path, recursive })
    }

    async fn render<U: Into<CallError> + Send + 'static>(
        _: op::Remove,
        running: op::Running<op::Remove, U>,
        _: &Call,
    ) -> Result<ProducedOutput, CallError> {
        let kind = ended(running).await??;
        Ok(ProducedOutput::serialized(RemoveOutput { kind })?)
    }
}

fn unchanged(operation: Operation, path: &TargetPath) -> PartialContext {
    PartialContext::new(operation, Subject::path(path)).effects(Effects::Unchanged)
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WriteArgs {
    path: TargetPath,
    /// Complete replacement file contents
    content: String,
}

#[derive(Serialize, JsonSchema)]
struct WriteOutput {
    bytes: u64,
}

#[derive(Serialize, JsonSchema)]
struct RemoveOutput {
    kind: RemoveKind,
}

#[cfg(test)]
mod tests {
    use std::assert_matches;

    use serde_json::json;
    use tokio::fs;

    use super::*;
    use crate::diagnostic::Cause;
    use crate::spec::tests::Workspace;
    use skyhook_base::failure::{IoKind, OsError};

    #[tokio::test]
    async fn replacement_mismatch_reports_counts_and_lines_not_source_text() {
        let workspace = Workspace::new();
        let original = "private-search private-search\nother\nprivate-search\n";
        let path = workspace.path().join("mismatch.txt");
        fs::write(&path, original).await.unwrap();
        let arguments = json!({"path":"mismatch.txt", "old":"private-search",
            "new":"private-replacement", "count":2});
        let error = workspace.run::<ReplaceText>(arguments).await.unwrap_err();
        let diagnostic = error.diagnostic();
        assert_eq!(diagnostic.context.effects, Effects::Unchanged);
        assert_eq!(
            diagnostic.cause,
            Cause::Message("expected 2 matches, found 3 at lines 1, 1, 3".into())
        );
        assert_eq!(fs::read_to_string(path).await.unwrap(), original);
    }

    #[tokio::test]
    async fn mutation_preflight_validates_limits_before_resolving_paths() {
        let workspace = Workspace::new();
        let oversized = "z".repeat(MODEL_CONTENT_BYTES + 1);
        let write = json!({"path":"missing/file", "content":oversized});
        let replace = json!({"path":"missing/file", "old":"x", "new":oversized});
        for result in [
            workspace.run::<WriteFile>(write).await,
            workspace.run::<ReplaceText>(replace).await,
        ] {
            let diagnostic = result.unwrap_err().diagnostic();
            assert_eq!(diagnostic.context.subject, Subject::path("missing/file"));
            assert_matches!(&diagnostic.cause,
                Cause::InvalidArguments(text) | Cause::Message(text) if text.contains("limit"),
                "{diagnostic:?}"
            );
        }
        assert!(!workspace.path().join("missing").exists());
    }

    /// A write creates the resolved path's missing parents, never below a file, and
    /// replaces an existing file without leftovers.
    #[tokio::test]
    async fn write_creates_missing_parents() {
        let workspace = Workspace::new();
        let root = workspace.path();
        let write = async |path: &str, content: &str| {
            let arguments = json!({"path": path, "content": content});
            workspace.run::<WriteFile>(arguments).await
        };
        fs::write(root.join("file"), "unchanged").await.unwrap();
        let absolute = root.join("absolute/nested/file.txt");
        for (path, written) in [
            ("relative/nested/file.txt", Some("relative/nested/file.txt")),
            (absolute.to_str().unwrap(), Some("absolute/nested/file.txt")),
            ("missing/../new/nested/file.txt", None),
            ("file/child.txt", None),
            ("file/nested/child.txt", None),
            ("file/../child.txt", None),
        ] {
            let result = write(path, "text").await;
            assert_eq!(result.is_ok(), written.is_some(), "{path}");
            if let Some(written) = written {
                let text = fs::read_to_string(root.join(written)).await.unwrap();
                assert_eq!(text, "text");
            }
        }
        for untouched in ["missing", "new"] {
            assert!(!root.join(untouched).exists(), "{untouched}");
        }
        let file = fs::read_to_string(root.join("file")).await.unwrap();
        assert_eq!(file, "unchanged");
        let path = "relative/nested/file.txt";
        write(path, "replacement").await.unwrap();
        let replaced = fs::read_to_string(root.join(path)).await.unwrap();
        assert_eq!(replaced, "replacement");
        let entries = std::fs::read_dir(root.join("relative/nested")).unwrap();
        let temporary = |name: std::ffi::OsString| name.to_string_lossy().starts_with(".skyhook-");
        assert!(
            !entries
                .into_iter()
                .any(|entry| temporary(entry.unwrap().file_name()))
        );
    }

    /// A removal of one entry that fails leaves it as it was.
    #[tokio::test]
    async fn remove_requires_recursion_and_refuses_the_workspace_root() {
        let workspace = Workspace::new();
        let remove = async |arguments| workspace.run::<RemoveEntry>(arguments).await;
        let root = workspace.path();
        fs::create_dir(root.join("directory")).await.unwrap();
        fs::write(root.join("directory/file"), "data")
            .await
            .unwrap();
        let error = remove(json!({"path":"directory"})).await.unwrap_err();
        assert_eq!(error.diagnostic().context.effects, Effects::Unchanged);
        let Cause::Io(OsError {
            kind: IoKind::DirectoryNotEmpty,
            detail: Some(detail),
            ..
        }) = error.diagnostic().cause
        else {
            panic!("{error:?}")
        };
        assert!(detail.contains("recursive"), "{detail}");
        remove(json!({"path":"directory", "recursive":true}))
            .await
            .unwrap();
        assert!(!fs::try_exists(root.join("directory")).await.unwrap());
        // A directory's mode keeps its file from all but root, whose removal succeeds and
        // pins nothing here.
        let kept = root.join("kept");
        std::fs::create_dir(&kept).unwrap();
        std::fs::write(kept.join("file"), "kept").unwrap();
        let mode = std::os::unix::fs::PermissionsExt::from_mode;
        std::fs::set_permissions(&kept, mode(0o500)).unwrap();
        let removed = remove(json!({"path":"kept/file"})).await;
        std::fs::set_permissions(&kept, mode(0o700)).unwrap();
        if let Err(error) = removed {
            assert_eq!(error.diagnostic().context.effects, Effects::Unchanged);
            assert!(kept.join("file").exists());
        }
        std::fs::write(root.join("target"), "safe").unwrap();
        std::os::unix::fs::symlink("target", root.join("link")).unwrap();
        let result = remove(json!({"path":"link"})).await.unwrap();
        assert_eq!(result["kind"], "symlink");
        assert!(fs::try_exists(root.join("target")).await.unwrap());
        assert!(!fs::try_exists(root.join("link")).await.unwrap());
        let error = remove(json!({"path":"."})).await.unwrap_err();
        assert!(error.to_string().contains("authorization root"));
        // A tree holding a live database is refused unchanged, with nothing deleted.
        std::fs::create_dir(root.join("store")).unwrap();
        let live = root.join("store/live.db");
        std::fs::write(&live, b"").unwrap();
        let held = skyhook_worker::fs::live::Held::new(&live, std::time::Duration::ZERO).unwrap();
        let error = remove(json!({"path":"store", "recursive":true}))
            .await
            .unwrap_err();
        let effects = error.diagnostic().context.effects;
        assert_eq!(effects, Effects::Unchanged, "{error:?}");
        assert!(fs::try_exists(&live).await.unwrap());
        drop(held);
    }
}
