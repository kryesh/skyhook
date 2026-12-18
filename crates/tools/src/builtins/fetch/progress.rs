//! Per-operation context retained whenever the fetch stops.
use crate::builtins::atomic::left_by;
use crate::diagnostic::{PartialContext, RequestEffects};
use skyhook_base::failure::{Effects, Operation, Subject};
use skyhook_base::files::Directories;
use skyhook_worker::op::{DownloadStep, FetchStep};

use super::{CallError, SaveTo};

pub struct FetchProgress {
    context: PartialContext,
    /// Once a request is sent, a failure no longer proves the server did nothing.
    request: RequestEffects,
    /// The directories a download created to hold its destination remain after a failure.
    pub parents: Directories,
    /// A save not yet at its commit, before which nothing touches its destination.
    uncommitted: bool,
}

impl FetchProgress {
    pub fn new(save_to: Option<&SaveTo>) -> Self {
        Self {
            context: PartialContext::default(),
            request: RequestEffects::Unknown,
            parents: Directories::Existed,
            uncommitted: save_to.is_some(),
        }
    }

    pub fn step(&mut self, operation: Operation, subject: Subject) {
        self.context = PartialContext::new(operation, subject);
    }

    /// The fetch reached `step` where it runs.
    pub fn reach(&mut self, step: FetchStep) {
        let label = |text: &str| Subject::Label(text.into());
        let (operation, subject) = match step {
            FetchStep::Client => (Operation::Prepare, label("HTTP client")),
            FetchStep::Body => (Operation::Prepare, label("HTTP request body")),
            FetchStep::ReadUpload(path) => (Operation::Read, Subject::Path(path)),
            FetchStep::Send { method, origin } => {
                self.request = RequestEffects::MayHaveExecuted;
                (
                    Operation::Send,
                    Subject::Label(format!("HTTP {method} {origin}")),
                )
            }
            FetchStep::Redirect => (Operation::Validate, label("HTTP redirect")),
            FetchStep::Receive => (Operation::Receive, label("HTTP response body")),
            FetchStep::Download { step, path } => {
                let operation = match step {
                    DownloadStep::Inspect => Operation::Inspect,
                    DownloadStep::Stage => Operation::CreateCapture,
                    DownloadStep::Receive => Operation::Receive,
                    DownloadStep::Sync => Operation::SyncFile,
                };
                (operation, Subject::Path(path))
            }
            FetchStep::Commit(destination) => {
                self.uncommitted = false;
                (Operation::Rename, Subject::Path(destination))
            }
        };
        self.step(operation, subject);
    }

    /// The fetch's own failure, which follows every step it reached: one of a save that
    /// had not reached its commit left the destination as it was. A cancellation is not
    /// one, since its target may have gone on past the last step told.
    pub fn ended(&self, error: CallError) -> CallError {
        let unchanged = PartialContext::default().effects(Effects::Unchanged);
        self.failure(match self.uncommitted {
            true => error.or(unchanged),
            false => error,
        })
    }

    /// Fill the facts the failure site left unset from the current operation.
    pub fn failure(&self, error: CallError) -> CallError {
        left_by(
            self.parents,
            error.or(self.context.clone().request(self.request)),
        )
    }
}

#[cfg(test)]
mod tests {

    use super::*;
    use crate::diagnostic::FailureSite;

    /// A save's own failure before its commit left the destination as it was; one at
    /// the commit is the site's to say, and a cancellation's is not known.
    #[test]
    fn failures_keep_the_context_their_site_chose() {
        let save = SaveTo {
            path: "download".into(),
            overwrite: false,
        };
        let mut progress = FetchProgress::new(Some(&save));
        progress.reach(FetchStep::Send {
            method: "GET".into(),
            origin: "https://example.org".into(),
        });
        let authorization = PartialContext::new(
            Operation::Authorize,
            Subject::Label("network permission".into()),
        )
        .at(FailureSite::Host)
        .effects(Effects::NotStarted);
        let denied = progress
            .failure(CallError::denied("policy").context(authorization.clone()))
            .diagnostic();
        // A denied redirect hop does not undo the request already sent.
        assert_eq!(
            denied.context,
            authorization
                .request(RequestEffects::MayHaveExecuted)
                .resolve()
        );
        let cancelled = progress.failure(CallError::cancelled()).diagnostic();
        assert_eq!(
            cancelled.context,
            PartialContext::new(
                Operation::Send,
                Subject::Label("HTTP GET https://example.org".into())
            )
            .request(RequestEffects::MayHaveExecuted)
            .resolve()
        );
        let failed = |progress: &FetchProgress| {
            let ended = progress.ended(CallError::failed("probe"));
            ended.diagnostic().context.effects
        };
        assert_eq!(failed(&progress), Effects::Unchanged);
        // A cancellation while the body is staged claims nothing of the destination: the
        // target may have gone on to commit it.
        progress.reach(FetchStep::Download {
            step: DownloadStep::Receive,
            path: "download".into(),
        });
        let cancelled = progress.failure(CallError::cancelled()).diagnostic();
        assert_eq!(cancelled.context.effects, Effects::Unknown);
        assert_eq!(failed(&progress), Effects::Unchanged);
        progress.reach(FetchStep::Commit("download".into()));
        assert_eq!(failed(&progress), Effects::Unknown);
    }
}
