//! What a request that is not served is told: one JSON shape, and the one place a
//! refusal becomes a status.

use axum::{
    Json,
    http::{StatusCode, header::WWW_AUTHENTICATE},
    response::{IntoResponse, Response},
};
use serde::Serialize;
use skyhook::provider::dialect::LoginError;

use crate::{Error, account::Denied, config::Diagnostic, link::Role as Peer};

/// The kind of a refusal, which a client tells refusals apart by.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Kind {
    SignedOut,
    Credentials,
    CrossOrigin,
    NotAdmin,
    CurrentPassword,
    Request,
    NoRoute,
    NoMethod,
    NoAccount,
    NoSignIn,
    NoMachine,
    NoClient,
    NoSession,
    NoDaemon,
    NameTaken,
    Enrolled,
    Oneself,
    LastAdmin,
    OidcAccount,
    NoOidc,
    OidcFlow,
    OidcDenied,
    OidcProvider,
    OidcUnverified,
    OidcUnnamed,
    Unhosted,
    NoEntry,
    InvalidConfig,
    NoSkill,
    NoSkillFile,
    NoInstructions,
    InvalidSkill,
    TooLarge,
    KeyedProvider,
    LoginFailed,
    LoginReplaced,
    Internal,
}

#[derive(Serialize)]
struct Refusal {
    error: Kind,
    message: String,
    /// What is refused of a configuration change, each where it is written.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    diagnostics: Vec<Diagnostic>,
}

impl Error {
    /// Whether this failed inside the server, which tells whoever asked nothing of why.
    pub(crate) fn internal(&self) -> bool {
        self.answer().1 == Kind::Internal
    }

    fn answer(&self) -> (StatusCode, Kind) {
        match self {
            Self::Denied(Denied::SignedOut | Denied::Revoked) => {
                (StatusCode::UNAUTHORIZED, Kind::SignedOut)
            }
            Self::Denied(Denied::NotAdmin) | Self::System(_) => {
                (StatusCode::FORBIDDEN, Kind::NotAdmin)
            }
            Self::Credentials => (StatusCode::UNAUTHORIZED, Kind::Credentials),
            Self::CrossOrigin(_) => (StatusCode::FORBIDDEN, Kind::CrossOrigin),
            Self::CurrentPassword => (StatusCode::FORBIDDEN, Kind::CurrentPassword),
            Self::Body(rejection) => (rejection.status(), Kind::Request),
            Self::Path(rejection) => (rejection.status(), Kind::Request),
            Self::NotWebSocket
            | Self::Misplaced(_)
            | Self::Outside(_)
            | Self::Directory(_)
            | Self::Unplaced(..)
            | Self::Unread(..)
            | Self::Upload(_) => (StatusCode::BAD_REQUEST, Kind::Request),
            Self::NoRoute => (StatusCode::NOT_FOUND, Kind::NoRoute),
            Self::NoMethod => (StatusCode::METHOD_NOT_ALLOWED, Kind::NoMethod),
            Self::NoAccount(_) => (StatusCode::NOT_FOUND, Kind::NoAccount),
            Self::NoSignIn => (StatusCode::NOT_FOUND, Kind::NoSignIn),
            Self::NoPeer(Peer::Machine, _) => (StatusCode::NOT_FOUND, Kind::NoMachine),
            Self::NoPeer(Peer::Client, _) => (StatusCode::NOT_FOUND, Kind::NoClient),
            Self::NoSession(_) => (StatusCode::NOT_FOUND, Kind::NoSession),
            Self::NoDaemons | Self::NoDaemon(_) => (StatusCode::NOT_FOUND, Kind::NoDaemon),
            Self::AccountTaken(_) | Self::MachineTaken(_) => {
                (StatusCode::CONFLICT, Kind::NameTaken)
            }
            Self::NameOwned(_) => (StatusCode::FORBIDDEN, Kind::NameTaken),
            Self::Unnamed => (StatusCode::FORBIDDEN, Kind::OidcUnnamed),
            Self::Oneself => (StatusCode::CONFLICT, Kind::Oneself),
            Self::LastAdmin(_) => (StatusCode::CONFLICT, Kind::LastAdmin),
            Self::OidcAccount(_) => (StatusCode::CONFLICT, Kind::OidcAccount),
            Self::Enrolled(..) => (StatusCode::CONFLICT, Kind::Enrolled),
            Self::NoOidc => (StatusCode::NOT_FOUND, Kind::NoOidc),
            Self::OidcFlow(_) => (StatusCode::FORBIDDEN, Kind::OidcFlow),
            Self::OidcDenied(_) => (StatusCode::FORBIDDEN, Kind::OidcDenied),
            Self::OidcProvider(_) => (StatusCode::BAD_GATEWAY, Kind::OidcProvider),
            Self::OidcUnverified(_) => (StatusCode::UNAUTHORIZED, Kind::OidcUnverified),
            Self::Unhosted(_) => (StatusCode::NOT_FOUND, Kind::Unhosted),
            Self::NoEntry | Self::NoProvider(_) | Self::Login(LoginError::Unknown(_)) => {
                (StatusCode::NOT_FOUND, Kind::NoEntry)
            }
            Self::Refused(_) | Self::Login(LoginError::Admission(_)) => {
                (StatusCode::UNPROCESSABLE_ENTITY, Kind::InvalidConfig)
            }
            Self::Login(LoginError::Unmanaged { .. }) => {
                (StatusCode::CONFLICT, Kind::KeyedProvider)
            }
            Self::Login(LoginError::Provider(_)) | Self::Failed(_) => {
                (StatusCode::BAD_GATEWAY, Kind::LoginFailed)
            }
            Self::Replaced | Self::Unawaited(_) => (StatusCode::CONFLICT, Kind::LoginReplaced),
            Self::NoSkill(_) => (StatusCode::NOT_FOUND, Kind::NoSkill),
            Self::NoFile(_) => (StatusCode::NOT_FOUND, Kind::NoSkillFile),
            Self::NoInstructions => (StatusCode::NOT_FOUND, Kind::NoInstructions),
            Self::Invalid(_) | Self::Instructions => {
                (StatusCode::UNPROCESSABLE_ENTITY, Kind::InvalidSkill)
            }
            Self::LongInstructions => (StatusCode::PAYLOAD_TOO_LARGE, Kind::TooLarge),
            Self::Stopping
            | Self::Db(_)
            | Self::Hash(_)
            | Self::Io(_)
            | Self::Unmade { .. }
            | Self::Unlisted(_)
            | Self::Daemon(..) => (StatusCode::INTERNAL_SERVER_ERROR, Kind::Internal),
        }
    }
}

impl IntoResponse for Error {
    fn into_response(self) -> Response {
        let (status, error) = self.answer();
        // What failed inside the server is for its log, not for the caller.
        let message = match error {
            Kind::Internal => {
                tracing::error!(error = %self, "a request failed");
                "the server could not do this".to_owned()
            }
            _ => self.to_string(),
        };
        let challenge =
            (status == StatusCode::UNAUTHORIZED).then_some([(WWW_AUTHENTICATE, "Bearer")]);
        let diagnostics = match self {
            Self::Refused(diagnostics) => diagnostics,
            _ => Vec::new(),
        };
        let refusal = Refusal {
            error,
            message,
            diagnostics,
        };
        (status, challenge, Json(refusal)).into_response()
    }
}
