//! What a front end reads and sends of a provider's sign-in.
use std::time::Duration;

use zeroize::Zeroize;

/// What the service reports for a signed-in account; what it omits is absent.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct AccountUsage {
    /// The service's name for the account's plan, shown as given.
    pub plan: Option<String>,
    pub windows: Vec<UsageWindow>,
}

/// One rate-limit window's use.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct UsageWindow {
    pub used_percent: f64,
    pub length: Option<Duration>,
}

#[derive(
    Clone, Copy, Debug, PartialEq, Eq, thiserror::Error, serde::Serialize, serde::Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum LoginReason {
    #[error("is not logged in")]
    LoggedOut,
    #[error("holds credentials another auth_url issued")]
    OtherIssuer,
    #[error("holds credentials the service rejected")]
    Rejected,
}

/// What a browser brought back to the loopback address: an authorization's code and
/// the state it names, unchecked until the authorization's holder accepts it.
#[derive(serde::Serialize, serde::Deserialize)]
pub struct Returned {
    pub code: String,
    pub state: String,
}

impl Drop for Returned {
    fn drop(&mut self) {
        self.code.zeroize();
    }
}
