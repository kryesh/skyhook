//! Host interaction contracts and streamed runtime events.

use std::{future::Future, pin::Pin};

use thiserror::Error;

use skyhook_display::agent::{Question, QuestionReply};
use skyhook_display::identity::AgentId;

pub type QuestionFuture =
    Pin<Box<dyn Future<Output = Result<QuestionReply, QuestionError>> + Send + 'static>>;

pub trait QuestionHandler: Send + Sync {
    /// Present a runtime-merged question batch and answer each question by its id.
    ///
    /// `background` is true if any ask, or any enclosing tool job up to the owning
    /// agent, runs in the background; a mixed batch is a background batch. Hosts may
    /// dismiss and reopen a foreground batch by retaining its pending future, but
    /// cancelling a background batch must resolve the future with an error: the
    /// running agent receives the failure and it cannot be undone.
    fn ask(&self, agent: AgentId, questions: Vec<Question>, background: bool) -> QuestionFuture;
}

pub type HostStateFuture<'a> =
    Pin<Box<dyn Future<Output = Option<skyhook_base::newtype::Prose>> + Send + 'a>>;

/// A session of the host's own as its hooks reach it: the tables the host keeps in
/// it, and the files of its root.
#[derive(Clone, Copy)]
pub struct HostSession<'a> {
    pub tables: &'a crate::session::ExtensionDb,
    pub root: &'a crate::tool::RootFiles,
}

#[derive(Clone, Debug, Error)]
pub enum QuestionError {
    #[error("question failed: {0}")]
    Failed(String),
}
