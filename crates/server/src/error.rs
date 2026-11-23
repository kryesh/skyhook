//! Why the server did not do what it was asked: each refusal a person reads, with its
//! text, and the failures inside the server, which are logged and never shown.

use std::{io, path::PathBuf};

use axum::extract::rejection::{JsonRejection, PathRejection};
use skyhook::{
    db::DbError,
    product::Unhosted,
    provider::dialect::LoginError,
    tool::builtins::{InvalidSkillInstructions, SkillName},
};
use skyhook_base::limits::MAX_TEXT_BYTES;
use skyhook_display::{
    identity::SessionId,
    provider::{ProviderError, model::ProviderName},
};
use skyhook_worker::{
    diagnostic::Failure,
    op::{FsError, OsError},
    target::Platform,
};

use crate::{
    account::{AccountName, Denied, HashError},
    config::{Diagnostic, Misplaced},
    http::OwnOrigin,
    link::{MachineName, PeerId, Role},
    oidc::{Fault, Mismatch, Unverified},
};

#[derive(Debug, thiserror::Error)]
pub(crate) enum Error {
    #[error(transparent)]
    Denied(#[from] Denied),
    #[error("{0} must come from the server's own origin")]
    CrossOrigin(OwnOrigin),
    #[error("{}", refused_body(.0))]
    Body(#[from] JsonRejection),
    #[error("{}", .0.body_text())]
    Path(#[from] PathRejection),
    #[error("this endpoint takes a WebSocket connection")]
    NotWebSocket,
    #[error("not found")]
    NoRoute,
    #[error("method not allowed")]
    NoMethod,

    #[error("wrong name or password")]
    Credentials,
    #[error("that is not the account's current password")]
    CurrentPassword,
    #[error("there is no account named {0}")]
    NoAccount(AccountName),
    #[error("there is already an account named {0}")]
    AccountTaken(AccountName),
    #[error(
        "{0} is the name of an account that this sign-in is not to: an admin may delete that \
         account"
    )]
    NameOwned(AccountName),
    #[error("the provider gave no name an account can have")]
    Unnamed,
    #[error("an account is not deleted by its own holder")]
    Oneself,
    #[error("{0} is the last admin")]
    LastAdmin(AccountName),
    #[error("the account has no such sign-in")]
    NoSignIn,
    #[error("{0} is an OIDC account: it is signed in to through OIDC and has no password")]
    OidcAccount(AccountName),

    #[error("there is no {0} {1}")]
    NoPeer(Role, PeerId),
    #[error("another of the machine's owner's machines is named {0}")]
    MachineTaken(MachineName),
    #[error("the {0} {1} is enrolled: revoke it first")]
    Enrolled(Role, PeerId),
    #[error("this server carries no daemon binaries")]
    NoDaemons,
    #[error("this server carries no daemon for {0}")]
    NoDaemon(Platform),

    #[error("this server signs nobody in by OIDC")]
    NoOidc,
    #[error("this answer is to no sign-in in progress in this browser: {0}")]
    OidcFlow(Mismatch),
    #[error("the provider did not sign you in: {}", .0.as_deref().unwrap_or("it gave no reason"))]
    OidcDenied(Option<String>),
    #[error("the provider could not be asked: {0}")]
    OidcProvider(#[from] Fault),
    #[error("the provider's answer did not verify: {0}")]
    OidcUnverified(#[from] Unverified),

    #[error(transparent)]
    Unhosted(#[from] Unhosted),
    #[error(transparent)]
    Misplaced(#[from] Misplaced),
    #[error("the layer has no such entry")]
    NoEntry,
    #[error("the configuration this change makes is refused")]
    Refused(Vec<Diagnostic>),

    #[error("the layer has no skill named {0}")]
    NoSkill(SkillName),
    #[error("the skill has no file {0}")]
    NoFile(String),
    #[error("{0} is not a path inside its skill")]
    Outside(String),
    #[error("{0} is a directory")]
    Directory(String),
    #[error("{0}: {1}")]
    Unplaced(String, OsError),
    #[error("{0}: {1}")]
    Unread(String, FsError),
    #[error("the layer has no instruction text")]
    NoInstructions,
    #[error(transparent)]
    Invalid(#[from] InvalidSkillInstructions),
    #[error("a skill keeps its SKILL.md: delete the skill instead")]
    Instructions,
    #[error("an instruction text has at most {MAX_TEXT_BYTES} bytes")]
    LongInstructions,
    #[error("the file's bytes did not arrive: {0}")]
    Upload(io::Error),

    #[error("the layer defines no provider `{0}`")]
    NoProvider(ProviderName),
    #[error(transparent)]
    Login(LoginError),
    #[error(
        "`{0}` is the system's provider, which an admin signs in; or define your own entry \
         of it"
    )]
    System(ProviderName),
    /// The sign-in ended before it showed a code, for this reason.
    #[error("{0}")]
    Failed(String),
    #[error("another sign-in of the provider began, or its entry changed, and ended this one")]
    Replaced,
    #[error("no browser sign-in of `{0}` that you began waits for a browser's return")]
    Unawaited(ProviderName),

    /// No session of the caller's has the id, whether another account's has it or none.
    #[error("you have no session {0}")]
    NoSession(SessionId),
    #[error("the server is stopping")]
    Stopping,

    #[error(transparent)]
    Db(#[from] DbError),
    #[error(transparent)]
    Hash(#[from] HashError),
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error("{}: {source}", path.display())]
    Unmade { path: PathBuf, source: io::Error },
    #[error("the skill's files could not be listed: {0:?}")]
    Unlisted(Failure),
    #[error("the daemon for {0} could not be read: {1}")]
    Daemon(Platform, #[source] io::Error),
}

/// Why a request's body was not taken, with the decoder's own reason where it has one.
fn refused_body(rejection: &JsonRejection) -> String {
    let reason = |error: &dyn std::error::Error| match error.source() {
        Some(reason) => format!(": {reason}"),
        None => String::new(),
    };
    match rejection {
        JsonRejection::JsonDataError(error) => {
            format!("the body is not what the request takes{}", reason(error))
        }
        JsonRejection::JsonSyntaxError(error) => format!("the body is not JSON{}", reason(error)),
        JsonRejection::MissingJsonContentType(_) => {
            "the body must be sent as `Content-Type: application/json`".to_owned()
        }
        JsonRejection::BytesRejection(_)
            if rejection.status() == axum::http::StatusCode::PAYLOAD_TOO_LARGE =>
        {
            "the body is larger than the request takes".to_owned()
        }
        JsonRejection::BytesRejection(_) => "the body could not be read".to_owned(),
        rejection => rejection.body_text(),
    }
}

impl From<LoginError> for Error {
    fn from(error: LoginError) -> Self {
        match error {
            LoginError::Unknown(provider) => Self::NoProvider(provider),
            error => Self::Login(error),
        }
    }
}

impl From<ProviderError> for Error {
    fn from(error: ProviderError) -> Self {
        Self::Login(LoginError::Provider(error))
    }
}
