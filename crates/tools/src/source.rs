//! A source: a path on any target whose contents a tool copies. One on the machine its
//! call runs on is resolved and read there. Any other is opened by the executor before
//! the call runs, as an offer its machine makes to the call's operation.
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use crate::error::CallError;
use skyhook_base::path::TargetPath;
use skyhook_worker::op::Input;

/// An opened source.
#[derive(Clone)]
pub enum Source {
    /// A resolved path on the machine the consuming call runs on.
    Here(TargetPath),
    /// An offer the machine holding it makes, taken once.
    Offered(Arc<Mutex<Option<Offered>>>),
}

/// An offer running where a source is.
pub struct Offered {
    /// What it sends the operation that takes it.
    pub sent: Input,
    /// Where that operation's answers go.
    pub answers: Box<dyn tokio::io::AsyncWrite + Send + Unpin>,
    /// How it failed, set before `sent` reaches EOF. A failed offer ends the stream
    /// short rather than failing its reader, so the copy can report its effects.
    pub failed: Arc<OnceLock<CallError>>,
    /// What stops it once dropped.
    pub owner: Box<dyn Send>,
}

impl Source {
    pub fn offered(offered: Offered) -> Self {
        Self::Offered(Arc::new(Mutex::new(Some(offered))))
    }

    /// The offer, for the one operation that takes it.
    pub(crate) fn taken(offered: &Mutex<Option<Offered>>) -> Result<Offered, CallError> {
        let offered = offered
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        offered.ok_or_else(|| CallError::failed("source was already read"))
    }
}
