//! What a session asks whoever attends it, the answer one of them gives, and whether it
//! asks approval at all.
use crate::display::local::Viewer;
use crate::interaction::{Prompt, Unanswered};
use crate::session::Posts;
use skyhook_display::interaction::{ApprovalMode, ApprovalReply, Asked, PromptAnswer, PromptId};
use skyhook_display::session::RuntimeEvent;
use skyhook_display::{Answer, SetApprovals};
use skyhook_display::{Perform, Refusal};
use std::collections::BTreeMap;
use std::convert::Infallible;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use tokio::sync::{mpsc, watch};
use tokio_util::task::AbortOnDropHandle;

/// Give whoever asked the prompt the answer names its answer, unless it has one or is
/// no longer asked.
impl Perform<Viewer> for Answer {
    async fn perform(self, on: &Viewer) -> Result<(), Refusal> {
        let asked = on.open().asked.as_ref().ok_or(Refusal::Answered)?;
        asked.pending.answer(self)
    }
}

impl Perform<Viewer> for SetApprovals {
    async fn perform(self, on: &Viewer) -> Result<(), Refusal> {
        let mode = self.mode;
        let asked = on.open().asked.as_ref().ok_or(Refusal::Unswitched)?;
        let pending = &*asked.pending;
        let approvals = pending.approvals.as_ref().ok_or(Refusal::Unswitched)?;
        let mut prompts = pending.prompts.lock().unwrap();
        if !approvals.send_if_modified(|held| std::mem::replace(held, mode) != mode) {
            return Ok(());
        }
        pending.observers.post(RuntimeEvent::Approvals(mode));
        // Settle published prompts before another viewer can answer or switch
        // back to Ask. A watch receiver alone can miss an intervening Allow.
        if mode == ApprovalMode::Allow {
            for (id, prompt) in
                prompts.extract_if(.., |_, p| matches!(*p.asked, Asked::Approval(_)))
            {
                let _ = prompt.answer(PromptAnswer::Approval(ApprovalReply::Allow));
                pending.observers.post(RuntimeEvent::Unasked(id));
            }
        }
        Ok(())
    }
}

/// What one open session asks whoever attends it, held until its answer. It tells
/// the session's observers of each prompt as it is asked and as it ends, so every
/// viewer is shown the same prompts, and gives whoever asked the first answer to
/// arrive. Dropping it drops the prompts it holds, which no answer then reaches.
pub(in crate::display) struct Broker {
    pending: Arc<Pending>,
    /// Takes in what the session asks, and notices what its askers gave up on.
    _attending: AbortOnDropHandle<()>,
}

struct Pending {
    observers: Posts,
    /// Changed only while the observers are told, so they are told in the order the
    /// prompts and the mode change.
    prompts: Mutex<BTreeMap<PromptId, Prompt>>,
    approvals: Option<watch::Sender<ApprovalMode>>,
}

impl Broker {
    pub(in crate::display) fn attend(
        observers: Posts,
        mut prompts: mpsc::UnboundedReceiver<Prompt>,
        approvals: Option<watch::Sender<ApprovalMode>>,
    ) -> Self {
        if let Some(mode) = &approvals {
            observers.post(RuntimeEvent::Approvals(*mode.borrow()));
        }
        let pending = Arc::new(Pending {
            observers,
            prompts: Mutex::default(),
            approvals,
        });
        let attending = {
            let pending = pending.clone();
            async move {
                loop {
                    let withdrawn = std::future::poll_fn(|context| pending.withdrawn(context));
                    tokio::select! {
                        prompt = prompts.recv() => match prompt {
                            Some(prompt) => pending.ask(prompt),
                            // Nothing of the session is left to ask.
                            None => break,
                        },
                        never = withdrawn => match never {},
                    }
                }
            }
        };
        Self {
            pending,
            _attending: AbortOnDropHandle::new(tokio::spawn(attending)),
        }
    }
}

impl Pending {
    fn ask(&self, prompt: Prompt) {
        let mut prompts = self.prompts.lock().unwrap();
        self.observers.post(RuntimeEvent::Asked {
            prompt: prompt.id,
            asked: prompt.asked.clone(),
        });
        prompts.insert(prompt.id, prompt);
    }

    fn answer(&self, Answer { prompt: id, answer }: Answer) -> Result<(), Refusal> {
        let mut prompts = self.prompts.lock().unwrap();
        let prompt = prompts.remove(&id).ok_or(Refusal::Answered)?;
        let reached = match prompt.answer(answer) {
            Ok(()) => Ok(()),
            Err(Unanswered::Withdrawn) => Err(Refusal::Answered),
            Err(Unanswered::Misfit(prompt)) => {
                prompts.insert(id, prompt);
                return Err(Refusal::Misfit);
            }
        };
        self.observers.post(RuntimeEvent::Unasked(id));
        reached
    }

    /// Let go of the prompts whose askers no longer wait, telling the observers of
    /// each, and wake the task when another's does.
    fn withdrawn(&self, context: &mut Context<'_>) -> Poll<Infallible> {
        let mut prompts = self.prompts.lock().unwrap();
        prompts.retain(|id, prompt| {
            let withdrawn = prompt.poll_withdrawn(context).is_ready();
            if withdrawn {
                self.observers.post(RuntimeEvent::Unasked(*id));
            }
            !withdrawn
        });
        Poll::Pending
    }
}

#[cfg(test)]
pub(in crate::display) mod tests {
    use super::*;
    use crate::display::local::Sessions;
    use crate::display::local::tests::{new, sessions};
    use crate::display::{Observation, Updates};
    use crate::tests::bounded;
    use skyhook_display::Attendance::Attended;
    use skyhook_display::interaction::Dismissed;
    use skyhook_display::{CancelJob, Opening, Update};
    use std::assert_matches;

    /// A command's job as the script that called it returns it.
    pub(in crate::display) type Command = tokio::task::JoinHandle<serde_json::Value>;

    /// Have `viewer`'s session ask to run a command, as a script of its host's does.
    pub(in crate::display) fn command(viewer: &Viewer) -> Command {
        let session = viewer.session().clone();
        let script = "return await tool.exec({command: ['true']});";
        tokio::spawn(async move { session.run_script(script).await.unwrap().value })
    }

    /// Whether the command `ran` was refused permission.
    pub(in crate::display) async fn refused(ran: Command) -> bool {
        let ran = bounded(ran).await.unwrap();
        ran["value"]["meta"]["code"] == "permission_denied"
    }

    /// The next of `updates` that `finds` something.
    pub(in crate::display) async fn next<T>(
        updates: &mut Updates,
        finds: impl Fn(RuntimeEvent) -> Option<T>,
    ) -> T {
        bounded(async {
            loop {
                if let Update::Event(update) = updates.recv().await.unwrap()
                    && let Some(found) = finds(update.event)
                {
                    return found;
                }
            }
        })
        .await
    }

    /// The next prompt `updates` says the session asks.
    pub(in crate::display) async fn asked(updates: &mut Updates) -> (PromptId, Arc<Asked>) {
        let asked = |event| match event {
            RuntimeEvent::Asked { prompt, asked } => Some((prompt, asked)),
            _ => None,
        };
        next(updates, asked).await
    }

    /// Wait until `updates` says `prompt` is no longer asked.
    pub(in crate::display) async fn unasked(updates: &mut Updates, prompt: PromptId) {
        let unasked = |event| match event {
            RuntimeEvent::Unasked(unasked) if unasked == prompt => Some(()),
            _ => None,
        };
        next(updates, unasked).await;
    }

    pub(in crate::display) fn approval(prompt: PromptId, reply: ApprovalReply) -> Answer {
        let answer = PromptAnswer::Approval(reply);
        Answer { prompt, answer }
    }

    /// Another viewer of `viewer`'s session.
    async fn joined(sessions: &Sessions, viewer: &Viewer) -> Viewer {
        let session = viewer.facts().id;
        let joined = sessions.open(Opening::resume(session, Attended));
        bounded(joined).await.unwrap()
    }

    /// What `viewer` observes its session to ask.
    async fn held(viewer: &Viewer) -> Vec<PromptId> {
        let Observation { snapshot, .. } = viewer.observe().await.unwrap();
        snapshot.views.prompts.into_keys().collect()
    }

    /// Every viewer of a session is shown what it asks. The first answer to arrive
    /// is the prompt's, here a denial, and closes the prompt for all of them; an
    /// approval that arrives after it is refused to the viewer that sent it, and
    /// approves nothing.
    #[tokio::test]
    async fn the_first_answer_closes_a_prompt_for_every_viewer() {
        let root = tempfile::tempdir().unwrap();
        let sessions = sessions(root.path());
        let first = new(&sessions).await;
        let second = joined(&sessions, &first).await;
        let mut shown = first.observe().await.unwrap().updates;
        let mut also = second.observe().await.unwrap().updates;
        let ran = command(&first);
        let (prompt, asks) = asked(&mut shown).await;
        assert_matches!(&*asks, Asked::Approval(request) if request.tool == "exec");
        assert_eq!(asked(&mut also).await.0, prompt);
        let denied = second.call(approval(prompt, ApprovalReply::Deny { reason: None }));
        bounded(denied).await.unwrap();
        let late = first.call(approval(prompt, ApprovalReply::Allow));
        let late = bounded(late).await.unwrap_err();
        assert_eq!(late, Refusal::Answered);
        unasked(&mut shown, prompt).await;
        unasked(&mut also, prompt).await;
        assert!(refused(ran).await);
        first.session().shutdown().await.unwrap();
    }

    /// A viewer that joins a session after it asked finds the prompt in what it
    /// observes, and its answer is the prompt's.
    #[tokio::test]
    async fn a_viewer_that_joins_later_is_shown_what_is_asked_and_answers_it() {
        let root = tempfile::tempdir().unwrap();
        let sessions = sessions(root.path());
        let first = new(&sessions).await;
        let mut shown = first.observe().await.unwrap().updates;
        let ran = command(&first);
        let (prompt, _) = asked(&mut shown).await;
        let late = joined(&sessions, &first).await;
        assert_eq!(held(&late).await, [prompt]);
        let allowed = late.call(approval(prompt, ApprovalReply::Allow));
        bounded(allowed).await.unwrap();
        unasked(&mut shown, prompt).await;
        assert!(!refused(ran).await);
        assert!(held(&first).await.is_empty());
        first.session().shutdown().await.unwrap();
    }

    /// A prompt whoever asked gave up on, as a cancelled call does, is withdrawn for
    /// every viewer, and an answer to it is refused.
    #[tokio::test]
    async fn a_prompt_its_asker_gave_up_on_is_withdrawn() {
        let root = tempfile::tempdir().unwrap();
        let sessions = sessions(root.path());
        let first = new(&sessions).await;
        let second = joined(&sessions, &first).await;
        let mut shown = first.observe().await.unwrap().updates;
        let mut also = second.observe().await.unwrap().updates;
        let _ran = command(&first);
        let (prompt, asks) = asked(&mut shown).await;
        let Asked::Approval(request) = &*asks else {
            panic!("a command asks for approval");
        };
        let cancelled = first.call(CancelJob { job: request.job });
        bounded(cancelled).await.unwrap();
        unasked(&mut shown, prompt).await;
        unasked(&mut also, prompt).await;
        let late = second.call(approval(prompt, ApprovalReply::Allow));
        let late = bounded(late).await.unwrap_err();
        assert_eq!(late, Refusal::Answered);
        first.session().shutdown().await.unwrap();
    }

    /// What `viewer` observes its session's approval mode to be.
    pub(in crate::display) async fn approvals(viewer: &Viewer) -> Option<ApprovalMode> {
        viewer.observe().await.unwrap().snapshot.views.approvals
    }

    /// A viewer that switches its session to allow does so for every viewer: the
    /// pending approvals are withdrawn and both commands run, and a later
    /// command runs unasked; switching back asks again.
    #[tokio::test]
    async fn allowing_answers_what_is_asked_and_asks_nothing_more() {
        let root = tempfile::tempdir().unwrap();
        let sessions = sessions(root.path());
        let first = new(&sessions).await;
        let second = joined(&sessions, &first).await;
        assert_eq!(approvals(&second).await, Some(ApprovalMode::Ask));
        let mut also = second.observe().await.unwrap().updates;
        let ran = command(&first);
        let (prompt, _) = asked(&mut also).await;
        let other = command(&second);
        let (another, _) = asked(&mut also).await;
        let allow = SetApprovals {
            mode: ApprovalMode::Allow,
        };
        bounded(first.call(allow)).await.unwrap();
        let switched = |event| match event {
            RuntimeEvent::Approvals(mode) => Some(mode),
            _ => None,
        };
        assert_eq!(next(&mut also, switched).await, ApprovalMode::Allow);
        unasked(&mut also, prompt).await;
        unasked(&mut also, another).await;
        assert!(!refused(other).await);
        assert!(!refused(ran).await);
        assert!(!refused(command(&second)).await);
        let ask = SetApprovals {
            mode: ApprovalMode::Ask,
        };
        bounded(second.call(ask)).await.unwrap();
        let ran = command(&first);
        let (prompt, _) = asked(&mut also).await;
        // Even a switch straight back cannot reopen an outstanding approval.
        bounded(first.call(SetApprovals {
            mode: ApprovalMode::Allow,
        }))
        .await
        .unwrap();
        bounded(second.call(SetApprovals {
            mode: ApprovalMode::Ask,
        }))
        .await
        .unwrap();
        let late = second.call(approval(prompt, ApprovalReply::Deny { reason: None }));
        assert_eq!(bounded(late).await.unwrap_err(), Refusal::Answered);
        assert!(!refused(ran).await);
        assert_eq!(approvals(&first).await, Some(ApprovalMode::Ask));
        first.session().shutdown().await.unwrap();
    }

    /// An answer of another kind than a prompt asks for is refused, and the prompt
    /// stays asked until an answer it takes, as a dismissal is.
    #[tokio::test]
    async fn an_answer_of_another_kind_leaves_the_prompt_asked() {
        let root = tempfile::tempdir().unwrap();
        let viewer = new(&sessions(root.path())).await;
        let mut shown = viewer.observe().await.unwrap().updates;
        let ran = command(&viewer);
        let (prompt, _) = asked(&mut shown).await;
        let answer = PromptAnswer::Questions(Default::default());
        let misfit = viewer.call(Answer { prompt, answer });
        let misfit = bounded(misfit).await.unwrap_err();
        assert_eq!(misfit, Refusal::Misfit);
        assert_eq!(held(&viewer).await, [prompt]);
        let answer = PromptAnswer::Dismiss(Dismissed::Dropped);
        let dismissed = viewer.call(Answer { prompt, answer });
        bounded(dismissed).await.unwrap();
        assert!(refused(ran).await);
        viewer.session().shutdown().await.unwrap();
    }
}
