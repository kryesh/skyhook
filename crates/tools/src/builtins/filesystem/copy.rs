//! Copying a file or a directory tree between any two places.
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use skyhook_base::failure::{Failure, Fault, IoKind};
use skyhook_base::path::TargetPath;
use skyhook_worker::op::{self, PathKind};
use tokio::io::AsyncWriteExt as _;

use crate::{
    error::{AdmissionError, CallError},
    output::ProducedOutput,
    path::{PathAccess, PathArgument},
    schema::{Absence, ResultSchema},
    source::{Offered, Source},
    spec::{Call, TargetTool, ended},
    target::TargetedPath,
};

/// Copy a file or a directory tree.
pub struct CopyTree;

impl TargetTool for CopyTree {
    const NAME: &'static str = "copy";
    const DESCRIPTION: &'static str = "Copy a file or directory tree, replacing changed files and keeping destination-only entries. Check `skipped` for entries not copied";
    type Input = CopyArgs;
    type Admitted = Copy;
    type Op = op::Copy;
    const RESULT: Option<fn() -> ResultSchema> = Some(ResultSchema::of::<CopyOutput>);

    fn admit(CopyArgs { from, to }: CopyArgs) -> Result<Copy, AdmissionError> {
        // Ends that name the same target are on the machine the call runs on.
        let from = match from.target == to.target {
            true => Origin::Here(from.path),
            false => Origin::Elsewhere(from),
        };
        let (to, offer) = (to.path, None);
        Ok(Copy { from, to, offer })
    }

    fn paths(copy: &mut Copy) -> Vec<PathArgument<'_>> {
        let to = PathArgument::new(&mut copy.to, PathAccess::Write, PathKind::Destination);
        match &mut copy.from {
            Origin::Here(from) => vec![
                PathArgument::new(from, PathAccess::Read, PathKind::Existing),
                to,
            ],
            Origin::Elsewhere(_) => vec![to],
        }
    }

    fn op(copy: &mut Copy, call: &Call) -> Result<op::Copy, CallError> {
        let from = match &copy.from {
            Origin::Here(from) => op::CopyFrom::Here(from.clone()),
            Origin::Elsewhere(_) => match call.source()? {
                Source::Here(from) => op::CopyFrom::Here(from.clone()),
                Source::Offered(offered) => {
                    let Offered {
                        sent,
                        answers,
                        failed,
                        owner,
                    } = Source::taken(offered)?;
                    copy.offer = Some(Offer {
                        answers,
                        failed,
                        _owner: owner,
                    });
                    op::CopyFrom::Offered(sent)
                }
            },
        };
        let to = copy.to.clone();
        Ok(op::Copy { from, to })
    }

    async fn render<U: Into<CallError> + Send + 'static>(
        copy: Copy,
        mut running: op::Running<op::Copy, U>,
        _: &Call,
    ) -> Result<ProducedOutput, CallError> {
        let mut offer = copy.offer;
        if let Some(offer) = &mut offer {
            while let Some(op::StreamOutput(answers)) = running.event().await {
                if offer.answers.write_all(&answers).await.is_err() {
                    break;
                }
            }
        }
        let copied = ended(running).await?.map_err(|failure| {
            let source = offer.as_ref().and_then(|offer| offer.failed.get());
            copy_failure(failure, source)
        })?;
        let op::Copied {
            copied,
            unchanged,
            bytes,
            skipped,
        } = copied;
        Ok(ProducedOutput::serialized(CopyOutput {
            copied,
            unchanged,
            bytes,
            skipped,
        })?)
    }
}

/// Only a stream cut short by the offer takes its error from the source. What
/// changed, even then, is the destination's to report.
fn copy_failure(destination: Failure, source: Option<&CallError>) -> CallError {
    if let Some(source) = source
        && let Fault::Os(error) = &destination.fault
        && error.kind == IoKind::UnexpectedEof
    {
        return match destination.effects {
            Some(effects) => source.clone().effects(effects),
            None => source.clone(),
        };
    }
    destination.into()
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CopyArgs {
    /// File or directory to copy
    from: TargetedPath,
    /// Destination file path or directory that receives the tree's contents
    to: TargetedPath,
}

/// An admitted copy.
pub struct Copy {
    from: Origin,
    to: TargetPath,
    /// The offer its source's machine makes, once the call's operation took it.
    offer: Option<Offer>,
}

enum Origin {
    /// On the machine the call runs on: one of the call's paths.
    Here(TargetPath),
    /// On a target named apart from the destination's, which the executor opens.
    Elsewhere(TargetedPath),
}

/// What a copy keeps of the offer it takes while its operation runs.
struct Offer {
    answers: Box<dyn tokio::io::AsyncWrite + Send + Unpin>,
    failed: std::sync::Arc<std::sync::OnceLock<CallError>>,
    _owner: Box<dyn Send>,
}

impl Copy {
    /// The source the executor opens for the call, when it names one.
    pub fn source(&self) -> Option<&TargetedPath> {
        match &self.from {
            Origin::Elsewhere(from) => Some(from),
            Origin::Here(_) => None,
        }
    }
}

#[derive(Serialize, JsonSchema)]
struct CopyOutput {
    /// Files written and links made
    copied: u64,
    /// Files and links the destination already held as they are
    unchanged: u64,
    /// Bytes of the files written
    bytes: u64,
    /// Entries left out, by path below `from`
    #[serde(skip_serializing_if = "Vec::is_empty")]
    #[schemars(transform = Absence::List)]
    skipped: Vec<op::Uncopied>,
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;
    use crate::spec::tests::Workspace;

    /// A failed offer can cut a file short while the copy is staging it. A write
    /// failure of the destination's own must still be reported as such.
    #[test]
    fn a_failed_offer_explains_a_short_read_but_not_a_failed_write() {
        use skyhook_base::failure::{Effects, Operation, Subject};
        use std::io::{Error, ErrorKind};

        let source =
            CallError::failed("source failed").operation(Operation::Read, Subject::path("in"));
        let write = |kind: ErrorKind| {
            Failure::at(
                Operation::Write,
                Subject::StagingFile("out".into()),
                Error::from(kind),
            )
            .effects(Effects::Unchanged)
        };
        let short = copy_failure(write(ErrorKind::UnexpectedEof), Some(&source));
        assert_eq!(
            short.facts(),
            source.clone().effects(Effects::Unchanged).facts()
        );
        let full = write(ErrorKind::StorageFull);
        let reported = copy_failure(full.clone(), Some(&source));
        assert_eq!(reported.facts(), CallError::from(full).facts());
    }

    /// Ends naming one target are the call's own paths, and a source named apart is the
    /// executor's to open. A copy's result counts what it wrote and what it left, and
    /// lists what it skipped only when it skipped something.
    #[tokio::test]
    async fn a_copy_names_a_source_elsewhere_and_renders_what_it_did() {
        let admit = |from: Value, to: Value| {
            let input = serde_json::from_value(json!({"from": from, "to": to})).unwrap();
            CopyTree::admit(input).unwrap()
        };
        let mut here = admit(json!({"path": "a"}), json!({"path": "b"}));
        assert!(here.source().is_none());
        assert_eq!(CopyTree::paths(&mut here).len(), 2);
        let mut apart = admit(
            json!({"path": "a", "target": "build"}),
            json!({"path": "b"}),
        );
        let source = apart.source().map(|source| source.path.as_str());
        assert_eq!(source, Some("a"));
        assert_eq!(CopyTree::paths(&mut apart).len(), 1);

        let workspace = Workspace::new();
        let tree = workspace.path().join("tree");
        std::fs::create_dir(&tree).unwrap();
        std::fs::write(tree.join("file"), "file").unwrap();
        let socket = std::os::unix::net::UnixListener::bind(tree.join("socket")).unwrap();
        let copy = json!({"from": {"path": "tree"}, "to": {"path": "copy/"}});
        let copied = workspace.run::<CopyTree>(copy.clone()).await.unwrap();
        let skipped = json!([{"path": "socket", "reason": "special_file"}]);
        assert_eq!(
            copied,
            json!({"copied": 1, "unchanged": 0, "bytes": 4, "skipped": skipped})
        );
        drop(socket);
        std::fs::remove_file(tree.join("socket")).unwrap();
        let again = workspace.run::<CopyTree>(copy).await.unwrap();
        assert_eq!(again, json!({"copied": 0, "unchanged": 1, "bytes": 0}));
    }
}
