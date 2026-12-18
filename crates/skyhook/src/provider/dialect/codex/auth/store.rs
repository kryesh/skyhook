//! The Codex login as it is saved, read and written in the store its entry's home names,
//! under the turn that coordinates refresh and login between every holder of it.
use super::{AuthManager, Issuer};
use crate::provider::dialect::{LoginRequired, LoginTurn, SavedLogin};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use skyhook_base::string_newtype;
use skyhook_display::Kept;
use skyhook_display::provider::{
    ProviderError, ProviderErrorKind::Authentication, login::LoginReason,
};
use zeroize::Zeroizing;

const FORMAT: u32 = 1;
const MAX_TOKEN_BYTES: usize = 128 * 1024;
const MAX_ACCOUNT_BYTES: usize = 256;

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("invalid Codex token")]
pub struct InvalidToken;

/// An OAuth token: 1 byte to 128 KiB, without whitespace or control
/// characters. Absent from Debug and wiped on drop.
#[derive(Clone, PartialEq, Eq, Deserialize)]
#[serde(try_from = "String")]
pub struct Token(Zeroizing<String>);

impl Token {
    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for Token {
    type Error = InvalidToken;

    fn try_from(token: String) -> Result<Self, InvalidToken> {
        let token = Zeroizing::new(token);
        let valid = !token.is_empty()
            && token.len() <= MAX_TOKEN_BYTES
            && !token.chars().any(|c| c.is_whitespace() || c.is_control());
        valid.then(|| Self(token)).ok_or(InvalidToken)
    }
}

impl Serialize for Token {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("invalid ChatGPT account ID")]
pub struct InvalidAccount;

string_newtype! {
    /// A ChatGPT account ID: 1 to 256 ASCII letters, digits, hyphens or underscores.
    pub struct AccountId(InvalidAccount) = |account| {
        let valid = !account.is_empty()
            && account.len() <= MAX_ACCOUNT_BYTES
            && account.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
        valid.then_some(()).ok_or(InvalidAccount)
    };
}

/// The record of the current format; `encode` adds the version.
#[derive(Serialize, Deserialize)]
pub(super) struct Stored {
    /// The issuer that granted these tokens; they are used with no other.
    pub(super) issuer: Issuer,
    pub(super) access_token: Token,
    pub(super) refresh_token: Token,
    pub(super) account_id: AccountId,
    pub(super) expires_at: u64,
}

/// The saved login's turn, which the holder keeps while it refreshes or replaces it.
pub(super) type Turn = Box<dyn LoginTurn>;

impl AuthManager {
    /// The saved login as it is now, read with no turn taken: a read that changes nothing
    /// waits for no refresh.
    pub(in crate::provider::dialect) async fn status(&self) -> Result<Kept, ProviderError> {
        let provider = &self.inner.command.provider;
        let saved = self.inner.logins.peek(provider).await?;
        let stored = saved.map(|login| decode(&login)).transpose()?;
        Ok(match stored {
            Some(stored) => match self.unusable(&stored) {
                None => Kept::LoggedIn {
                    expires_at: stored.expires_at,
                },
                Some(reason) => Kept::Required(reason),
            },
            None => Kept::Required(LoginReason::LoggedOut),
        })
    }

    /// Why `stored` cannot be used, where it cannot: another issuer granted it.
    fn unusable(&self, stored: &Stored) -> Option<LoginReason> {
        (stored.issuer != self.inner.issuer).then_some(LoginReason::OtherIssuer)
    }

    /// The saved credentials under their turn, unless absent or another issuer granted
    /// them.
    pub(super) fn usable(
        &self,
        saved: Option<(Turn, Stored)>,
    ) -> Result<(Turn, Stored), LoginRequired> {
        match saved {
            Some((turn, stored)) => match self.unusable(&stored) {
                None => Ok((turn, stored)),
                Some(reason) => Err(self.required(reason)),
            },
            None => Err(self.required(LoginReason::LoggedOut)),
        }
    }

    pub(in crate::provider::dialect) fn required(&self, reason: LoginReason) -> LoginRequired {
        LoginRequired {
            command: self.inner.command.clone(),
            reason,
        }
    }

    /// The saved credentials under their turn; reading creates nothing.
    pub(super) async fn read(&self) -> Result<Option<(Turn, Stored)>, ProviderError> {
        let saved = self
            .inner
            .logins
            .saved(&self.inner.command.provider)
            .await?;
        saved
            .map(|(turn, login)| Ok((turn, decode(&login)?)))
            .transpose()
    }

    pub(super) async fn load(&self) -> Result<(Turn, Option<Stored>), ProviderError> {
        let (turn, login) = self.inner.logins.open(&self.inner.command.provider).await?;
        Ok((turn, login.map(|login| decode(&login)).transpose()?))
    }

    pub(super) async fn save(&self, turn: Turn, stored: Stored) -> Result<(), ProviderError> {
        turn.save(encode(&stored)?).await
    }
}

fn decode(login: &[u8]) -> Result<Stored, ProviderError> {
    let malformed =
        || Authentication.error("Skyhook Codex credentials are malformed; log in again");
    #[derive(Deserialize)]
    struct Version {
        version: u32,
    }
    let Version { version } = serde_json::from_slice(login).map_err(|_| malformed())?;
    if version != FORMAT {
        return Err(malformed());
    }
    serde_json::from_slice(login).map_err(|_| malformed())
}

fn encode(stored: &Stored) -> Result<SavedLogin, ProviderError> {
    #[derive(Serialize)]
    struct Versioned<'a> {
        version: u32,
        #[serde(flatten)]
        stored: &'a Stored,
    }
    let versioned = Versioned {
        version: FORMAT,
        stored,
    };
    let encoded = serde_json::to_vec(&versioned)
        .map_err(|_| Authentication.error("Cannot serialize Skyhook Codex credentials"))?;
    Ok(Zeroizing::new(encoded))
}

pub(super) fn store_fingerprint(stored: &Stored) -> Vec<u8> {
    let mut hash = Sha256::new();
    hash.update(stored.access_token.as_str());
    hash.update([0]);
    hash.update(stored.refresh_token.as_str());
    hash.finalize().to_vec()
}

#[cfg(test)]
pub(super) mod tests {
    use super::super::{
        now,
        tests::{manager_at, manager_for},
    };
    use super::*;
    use std::assert_matches;

    pub(in super::super) fn stored(issuer: &Issuer, expiry: u64) -> Stored {
        Stored {
            issuer: issuer.clone(),
            access_token: Token::try_from("old-access".to_owned()).unwrap(),
            refresh_token: Token::try_from("old-refresh".to_owned()).unwrap(),
            account_id: "account-123".parse().unwrap(),
            expires_at: expiry,
        }
    }

    /// Each provider keeps its own credentials beside its entry; reading creates
    /// nothing, the token stays out of Debug, and deleting a provider's file signs it
    /// out.
    #[tokio::test]
    async fn credentials_are_kept_per_provider_beside_the_entry() {
        let temp = tempfile::tempdir().unwrap();
        let directory = temp.path().join("credentials");
        let issuer = Issuer::parse("http://127.0.0.1:1").unwrap();
        let manager = manager_at(temp.path(), &issuer);
        let other = manager_for(temp.path(), "other", &issuer);
        let logged_out = Kept::Required(LoginReason::LoggedOut);
        assert_eq!(manager.status().await.unwrap(), logged_out);
        let error = manager.credentials().await.unwrap_err();
        assert_eq!(error, manager.required(LoginReason::LoggedOut).into());
        assert!(!directory.exists());
        let (turn, _) = manager.load().await.unwrap();
        manager
            .save(turn, stored(&issuer, now().unwrap() + 3600))
            .await
            .unwrap();
        assert_eq!(
            manager.credentials().await.unwrap().access_token.as_str(),
            "old-access"
        );
        assert_matches!(manager.status().await.unwrap(), Kept::LoggedIn { .. });
        assert!(!format!("{:?}", manager.credentials().await.unwrap()).contains("old-access"));
        assert_eq!(other.status().await.unwrap(), logged_out);
        std::fs::remove_file(directory.join("test.json")).unwrap();
        assert_eq!(manager.status().await.unwrap(), logged_out);
    }

    /// A saved login that is not this format's says so, and quotes nothing of it.
    #[test]
    fn a_malformed_login_is_refused_without_its_contents() {
        let error = decode(b"TOP-SECRET invalid JSON").err().unwrap();
        assert!(!format!("{error:?}").contains("TOP-SECRET"));
    }
}
