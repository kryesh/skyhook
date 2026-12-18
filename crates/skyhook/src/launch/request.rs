//! What a front end asks a launch for, once its own syntax admitted it. Paths and inputs
//! remain unread until their session starts.
use skyhook_display::identity::SessionId;
use std::path::PathBuf;

#[derive(Clone)]
pub struct ExecutionRequest {
    pub resume: Option<SessionId>,
}

/// Unread input for a session's first operation. A prompt's images are read before the
/// session it opens; a script only after the session has opened (and a batch session's
/// ID has been announced).
pub enum InitialInput {
    Prompt { text: String, images: Vec<PathBuf> },
    Script(PathBuf),
}
