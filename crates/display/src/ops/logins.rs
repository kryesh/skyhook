//! Signing a provider in where the sessions are hosted, for the front end's account: the
//! host keeps the login, and its tokens never cross. In the browser flow the front end
//! opens the browser and catches its return, and the host exchanges it.
use crate::provider::login::{AccountUsage, LoginReason};
use serde::{Deserialize, Serialize};

/// Which sign-in a host began: a front end names it to learn how that one ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct AttemptId(pub u64);

/// Where to enter a device sign-in's code, and the code: what the person signing in
/// types, and nothing that grants anything by itself; and which sign-in it is.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceCode {
    pub url: String,
    pub code: String,
    pub attempt: AttemptId,
}

/// Where a browser grants a browser sign-in, the state the return the front end awaits
/// names, and which sign-in it is.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Authorizing {
    pub url: String,
    pub state: String,
    pub attempt: AttemptId,
}

/// When a login is read, and which sign-in it tells of.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Settle {
    /// At once, with the sign-in under way or the last one's failure.
    Now,
    /// Once this sign-in has ended, with how it ended.
    Settled(AttemptId),
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Checked {
    /// The service accepted the credentials, and reported this of the account.
    Accepted(AccountUsage),
    /// There are none it could accept: none kept, of another issuer, or rejected.
    Required(LoginReason),
    /// The service could not be asked, or failed to answer, for this reason.
    Failed(String),
}

/// A provider's login as its host keeps it, and the sign-in of it under way or the last
/// one's failure.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderLogin {
    pub kept: Kept,
    pub attempt: Option<Attempt>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kept {
    /// Credentials whose access token expires at this Unix time, refreshed when needed.
    LoggedIn {
        expires_at: u64,
    },
    Required(LoginReason),
}

/// A sign-in of a provider that has not left a login behind.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Attempt {
    /// Under way: waiting for the code to be entered.
    Pending(DeviceCode),
    /// Under way in a browser: waiting for the front end that began it to bring the
    /// browser's return.
    Browser,
    /// Ended without a login, for this reason; kept until another begins or the entry
    /// changes.
    Failed(String),
    /// Ended as another sign-in of the same entry began.
    Replaced,
    /// Ended as it was cancelled.
    Cancelled,
}
