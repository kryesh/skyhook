//! What a session's records and a front end read of models and their providers: the
//! provider-neutral request, response and conversation, models' names and profiles, and
//! provider failures.
mod error;
pub mod login;
pub mod model;
pub mod protocol;

pub use error::{ProviderError, ProviderErrorKind};

use serde::Serialize;
use skyhook_base::enums::NamedEnum;

#[derive(Clone, Copy, Debug, Serialize, PartialEq, Eq, NamedEnum)]
#[serde(rename_all = "snake_case")]
pub enum CodecName {
    ChatCompletions,
    Responses,
    Messages,
}

impl CodecName {
    /// The path the family serves under an API root.
    pub fn path_suffix(self) -> &'static str {
        match self {
            Self::ChatCompletions => "chat/completions",
            Self::Responses => "responses",
            Self::Messages => "messages",
        }
    }
}
