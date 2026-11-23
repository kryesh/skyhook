//! A sign-in in progress, of which the server keeps nothing: the browser that began it
//! holds its secret, in a cookie named by its state, and its state, nonce and PKCE
//! verifier are each a hash of that secret under a label of its own. Whoever learns the
//! state or the nonce, from an address or the provider's logs, can neither find the
//! secret nor make another with that state or nonce, so an answer finishes a sign-in
//! only in the browser that began it.

use std::{fmt, time::Duration};

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use skyhook_base::hex::Sha256;

use crate::Error;
use crate::token::Token;

/// How long a browser has to come back from the provider: how long it keeps the cookie.
pub(crate) const LIFETIME: Duration = Duration::from_secs(10 * 60);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Mismatch {
    /// Its state is no sign-in's in progress in this browser: none began with it here,
    /// it began too long ago, or its answer came.
    Unknown,
    /// It carries neither a code nor an error.
    NoCode,
}

impl fmt::Display for Mismatch {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Unknown => "its state names none begun here, or one already answered",
            Self::NoCode => "it carries no code",
        })
    }
}

/// A sign-in in progress, by the secret the browser that began it keeps.
pub(crate) struct Flow(Token);

impl Flow {
    pub(super) fn begin() -> Self {
        Self(Token::generate())
    }

    /// The sign-in of the secret `secret` a browser holds for `state`, if `state` is its.
    pub(crate) fn answered(state: &str, secret: Option<&str>) -> Result<Self, Error> {
        let flow = secret.and_then(Token::parse).map(Self);
        flow.filter(|flow| flow.state() == state)
            .ok_or(Error::OidcFlow(Mismatch::Unknown))
    }

    pub(crate) fn secret(&self) -> &Token {
        &self.0
    }

    pub(crate) fn state(&self) -> String {
        self.derived("state")
    }

    pub(super) fn nonce(&self) -> String {
        self.derived("nonce")
    }

    pub(super) fn verifier(&self) -> String {
        self.derived("verifier")
    }

    pub(super) fn challenge(&self) -> String {
        URL_SAFE_NO_PAD.encode(Sha256::of(self.verifier()).as_bytes())
    }

    fn derived(&self, label: &str) -> String {
        Sha256::of(format!("{label}:{}", self.0.reveal())).to_string()
    }
}
