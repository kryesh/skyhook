//! What a session asks whoever attends it: approvals and questions, each a prompt that
//! takes one answer.
pub mod policy;

use crate::agent::{QuestionError, QuestionFuture, QuestionHandler};
use skyhook_display::agent::{Question, QuestionReply};
use skyhook_display::identity::AgentId;
use skyhook_display::interaction::{ApprovalReply, Asked, Dismissed, PromptAnswer, PromptId};
use std::sync::{Arc, Mutex, PoisonError};
use std::task::{Context, Poll};
use tokio::sync::{mpsc, oneshot};

type Reply<T> = oneshot::Sender<Result<T, Dismissed>>;

/// One thing a session asks, until it is answered or dropped. Dropping it tells
/// whoever asked that it was [dropped](Dismissed::Dropped).
#[derive(Debug)]
pub struct Prompt {
    pub id: PromptId,
    pub asked: Arc<Asked>,
    reply: PromptReply,
}

#[derive(Debug)]
enum PromptReply {
    Approval(Reply<ApprovalReply>),
    Questions(Reply<QuestionReply>),
}

#[derive(Debug)]
pub enum Unanswered {
    /// The prompt asks for another kind of answer: it is handed back, still asked.
    Misfit(Prompt),
    Withdrawn,
}

impl Prompt {
    /// Give whoever asked `answer`, which consumes the prompt: it takes one answer.
    pub fn answer(self, answer: PromptAnswer) -> Result<(), Unanswered> {
        let sent = match (self.reply, answer) {
            (PromptReply::Approval(reply), PromptAnswer::Approval(answer)) => {
                reply.send(Ok(answer)).is_ok()
            }
            (PromptReply::Questions(reply), PromptAnswer::Questions(answer)) => {
                reply.send(Ok(answer)).is_ok()
            }
            (PromptReply::Approval(reply), PromptAnswer::Dismiss(why)) => {
                reply.send(Err(why)).is_ok()
            }
            (PromptReply::Questions(reply), PromptAnswer::Dismiss(why)) => {
                reply.send(Err(why)).is_ok()
            }
            (reply, PromptAnswer::Approval(_) | PromptAnswer::Questions(_)) => {
                return Err(Unanswered::Misfit(Self { reply, ..self }));
            }
        };
        sent.then_some(()).ok_or(Unanswered::Withdrawn)
    }

    /// Ready once whoever asked no longer waits for an answer.
    pub fn poll_withdrawn(&mut self, context: &mut Context<'_>) -> Poll<()> {
        match &mut self.reply {
            PromptReply::Approval(reply) => reply.poll_closed(context),
            PromptReply::Questions(reply) => reply.poll_closed(context),
        }
    }
}

#[derive(Clone)]
pub struct UiInteraction {
    tx: mpsc::UnboundedSender<Prompt>,
    /// The id the next prompt takes, held while that prompt is sent, so prompts
    /// arrive in the order of their ids.
    next: Arc<Mutex<u64>>,
}
impl UiInteraction {
    pub fn new() -> (Self, mpsc::UnboundedReceiver<Prompt>) {
        let (tx, rx) = mpsc::unbounded_channel();
        (
            Self {
                tx,
                next: Arc::new(Mutex::new(1)),
            },
            rx,
        )
    }

    async fn request<T>(
        &self,
        asked: Asked,
        reply: fn(Reply<T>) -> PromptReply,
    ) -> Result<T, Dismissed> {
        let (answer, answered) = oneshot::channel();
        let sent = {
            let mut next = self.next.lock().unwrap_or_else(PoisonError::into_inner);
            let prompt = Prompt {
                id: PromptId(*next),
                asked: Arc::new(asked),
                reply: reply(answer),
            };
            *next += 1;
            self.tx.send(prompt)
        };
        sent.map_err(|_| Dismissed::Closed)?;
        answered.await.map_err(|_| Dismissed::Dropped)?
    }
}

impl QuestionHandler for UiInteraction {
    fn ask(&self, agent: AgentId, questions: Vec<Question>, background: bool) -> QuestionFuture {
        let this = self.clone();
        Box::pin(async move {
            let asked = Asked::Questions {
                questions,
                agent,
                background,
            };
            this.request(asked, PromptReply::Questions)
                .await
                .map_err(|why| QuestionError::Failed(why.to_string()))
        })
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn interactions_report_every_cancellation() {
        let (handler, mut rx) = UiInteraction::new();
        let session = skyhook_display::identity::SessionId::from_bytes([1; 16]);
        let agent = skyhook_display::identity::AgentId::root(session);
        let ask = || handler.ask(agent.clone(), vec![crate::tests::question("header")], false);
        let task = tokio::spawn(ask());
        let dismiss = PromptAnswer::Dismiss(Dismissed::Questions);
        assert!(rx.recv().await.unwrap().answer(dismiss).is_ok());
        let error = task.await.unwrap().unwrap_err().to_string();
        assert!(error.contains("questions cancelled"));
        let task = tokio::spawn(ask());
        drop(rx.recv().await.unwrap());
        let error = task.await.unwrap().unwrap_err().to_string();
        assert!(error.contains("interaction cancelled"));
        // An abandoned caller withdraws its prompt.
        let task = tokio::spawn(ask());
        let mut prompt = rx.recv().await.unwrap();
        task.abort();
        let _ = task.await;
        crate::tests::bounded(std::future::poll_fn(|context| {
            prompt.poll_withdrawn(context)
        }))
        .await;
        drop(rx);
        let error = ask().await.unwrap_err().to_string();
        assert!(error.contains("interface closed"));
    }
}
