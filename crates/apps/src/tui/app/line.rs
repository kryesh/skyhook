//! The one sender of what the terminal tells a session and asks of its work: its
//! notices, its queue, its scripts, its interrupts, its continuations, its activation
//! and its approval mode.
//!
//! The display interface performs one viewer's calls side by side, wherever they are
//! served, so the order they were sent in is not the order they take effect in. The
//! line performs each once the one before it is answered: a call answers once it has
//! taken effect, so the session takes them in the order the person asked for them, and
//! nothing asked before an interrupt reaches the session after it. A script is started,
//! which answers once the session has it, not run to its end: until the line reaches
//! it the app may take it back, and an interrupt asked after it stops it.
use super::events::{Operation, Work};
use super::{App, Phase};
use crate::OperationError;
use skyhook::display::Viewer;
use skyhook_display::agent::RowId;
use skyhook_display::config::delegation::ModelChoice;
use skyhook_display::identity::AgentId;
use skyhook_display::interaction::ApprovalMode;
use skyhook_display::{
    Activate, Continue, Continued, EditRow, Enqueue, FinishEdit, Interrupt, Note, Noted, Queued,
    Refusal, SetApprovals, StartScript, Withdraw,
};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use tokio::sync::{mpsc, oneshot};

/// A script on its way to the session, behind what was asked before it: whoever takes
/// it first has it, the line to read and start it or the app to take it back.
#[derive(Clone)]
pub(super) struct Offer(Arc<Mutex<Option<PathBuf>>>);

impl Offer {
    pub(super) fn new(path: PathBuf) -> Self {
        Self(Arc::new(Mutex::new(Some(path))))
    }

    pub(super) fn take(&self) -> Option<PathBuf> {
        self.0.lock().unwrap().take()
    }
}

/// Whether an interrupt took back a start of the app's own, which the session never had.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum TakenBack {
    Start,
    Nothing,
}

/// What the app tells and asks of its session, in the order the person asked for it.
pub(super) enum Ask {
    /// A notice for `agent`: journaled where the session takes it, else shown unsaved.
    Note {
        agent: AgentId,
        message: String,
    },
    /// Answered once everything asked before it is.
    Flush(oneshot::Sender<()>),
    Send(Enqueue),
    Withdraw(RowId),
    Edit(RowId),
    FinishEdit {
        row: RowId,
        replacement: Option<Queued>,
    },
    /// Stop the session's work, the app having taken back a start of its own or not:
    /// a press that took one back stopped something whatever the session counts.
    Interrupt(TakenBack),
    /// Start the script offered, unless the app took it back first.
    Script(Offer),
    /// Continue failed or interrupted work as `request` asks, for `operation`; what it
    /// came to is noted for the root where nothing else tells it.
    Continue {
        request: Continue,
        operation: Operation,
    },
    /// Run the session's root on `choice`. `activating` keeps the session open until the
    /// session answers.
    Activate {
        choice: ModelChoice,
        activating: Arc<()>,
        /// Only replacing a missing model releases the stopped local queue.
        resume_queue: bool,
    },
    Approvals(ApprovalMode),
}

impl App {
    /// Ask the session for `ask`, behind what it was asked before.
    pub(super) fn ask(&self, ask: Ask) {
        // The line ends only once the app lets go of it.
        if let Phase::Open { line, .. } = &self.phase {
            let _ = line.send(ask);
        }
    }

    /// Once the session and preference writer have answered everything asked so far.
    pub fn flushed(&self) -> impl Future<Output = ()> + use<> {
        let (flushed, done) = oneshot::channel();
        self.ask(Ask::Flush(flushed));
        let saved = self.prefs.flushed();
        async {
            let _ = done.await;
            saved.await;
        }
    }
}

/// Where `viewer`'s session is asked, in order, every answer reported on `tx` as it
/// lands.
pub(super) fn open(viewer: Viewer, tx: mpsc::UnboundedSender<Work>) -> mpsc::UnboundedSender<Ask> {
    let (line, asked) = mpsc::unbounded_channel();
    tokio::spawn(run(viewer, asked, tx));
    line
}

async fn run(
    viewer: Viewer,
    mut asked: mpsc::UnboundedReceiver<Ask>,
    tx: mpsc::UnboundedSender<Work>,
) {
    while let Some(ask) = asked.recv().await {
        perform(&viewer, &tx, ask).await;
    }
}

async fn perform(viewer: &Viewer, tx: &mpsc::UnboundedSender<Work>, ask: Ask) {
    let work = match ask {
        Ask::Note { agent, message } => return note(viewer, tx, agent, message).await,
        Ask::Flush(flushed) => {
            let _ = flushed.send(());
            return;
        }
        Ask::Send(enqueue) => match viewer.call(enqueue).await {
            Ok(enqueued) => Work::QueueSent(enqueued),
            Err(refusal) => Work::QueueRefused { refusal },
        },
        Ask::Withdraw(row) => match viewer.call(Withdraw { row }).await {
            Ok(Some(_)) => return,
            Ok(None) => Work::Toast("This message is no longer available".into()),
            Err(refusal) => Work::Toast(refusal.to_string()),
        },
        Ask::Edit(row) => Work::QueueEdit {
            row,
            result: viewer.call(EditRow { row }).await,
        },
        Ask::FinishEdit { row, replacement } => {
            let result = viewer
                .call(FinishEdit {
                    row,
                    replacement: replacement.clone(),
                })
                .await;
            Work::EditFinished {
                row,
                failed: result.err().map(|error| (error, replacement)),
            }
        }
        // Recorded from the resolved count, so a press that stopped nothing leaves
        // no journal entry claiming otherwise.
        Ask::Interrupt(taken) => match viewer.call(Interrupt).await {
            Ok(0) if taken == TakenBack::Start => return,
            Ok(count) => Work::Interrupted { count },
            Err(error) => Work::Toast(error.to_string()),
        },
        Ask::Script(offer) => {
            let Some(path) = offer.take() else {
                return;
            };
            let started = match tokio::fs::read_to_string(path).await {
                Ok(source) => viewer
                    .call(StartScript { source })
                    .await
                    .map_err(Into::into),
                Err(error) => Err(error.into()),
            };
            match started {
                Ok(scripted) => Work::Scripted(scripted),
                // The interrupt that withdrew it reports it.
                Err(OperationError::Refused(Refusal::Interrupted)) => Work::Done { result: Ok(()) },
                Err(error) => Work::Done { result: Err(error) },
            }
        }
        Ask::Continue { request, operation } => Work::Continued {
            operation,
            result: continued(viewer, tx, request).await,
        },
        Ask::Activate {
            choice,
            activating,
            resume_queue,
        } => {
            let activated = viewer.call(Activate { choice }).await;
            drop(activating);
            if activated.is_ok() && !resume_queue {
                return;
            }
            Work::Activated(activated)
        }
        Ask::Approvals(mode) => match viewer.call(SetApprovals { mode }).await {
            Ok(()) => return,
            Err(error) => Work::Toast(error.to_string()),
        },
    };
    let _ = tx.send(work);
}

/// Leave `message` in `agent`'s conversation of `viewer`'s session; what the session
/// does not journal is shown unsaved.
async fn note(viewer: &Viewer, tx: &mpsc::UnboundedSender<Work>, agent: AgentId, message: String) {
    let asked = Note {
        agent: agent.clone(),
        message: message.clone(),
    };
    let message = match viewer.call(asked).await {
        Ok(Noted::Journaled) => return,
        Ok(Noted::Shown) => message,
        // The session shows its failed journal already.
        Err(Refusal::JournalFailed(_)) => message,
        Err(error) => format!("{message}\nCould not save this status: {error}"),
    };
    let session = viewer.facts().id;
    let _ = tx.send(Work::Unsaved {
        session,
        agent,
        message,
    });
}

/// Continue what `request` asks of `viewer`'s session, noting for its root what nothing
/// else tells: a continuation that found nothing to continue, or continued only
/// children, which keep their model and mode. What it restarted runs from the revision
/// returned, if it restarted anything.
async fn continued(
    viewer: &Viewer,
    tx: &mpsc::UnboundedSender<Work>,
    request: Continue,
) -> Result<Option<u64>, crate::OperationError> {
    let root = viewer.facts().root.clone();
    match viewer.call(request).await {
        Ok(Continued::Nothing) => {
            let nothing = "Nothing to continue: no retained turn is failed or interrupted";
            note(viewer, tx, root, nothing.into()).await;
            Ok(None)
        }
        Ok(Continued::Children {
            resumed,
            unapplied,
            revision,
        }) => {
            if unapplied {
                let unchanged = format!(
                    "Continued {resumed} child agent(s) unchanged; a root still running or waiting on children keeps its model and mode"
                );
                note(viewer, tx, root, unchanged).await;
            }
            Ok(Some(revision))
        }
        Ok(Continued::Root { revision }) => Ok(Some(revision)),
        // The interrupt that withdrew it reports it.
        Err(Refusal::Interrupted) => Ok(None),
        Err(error) => Err(error.into()),
    }
}
