//! Skyhook-owned ChatGPT OAuth as a public client: a PKCE callback, or OpenAI's
//! /api/accounts/deviceauth flow.
//! https://github.com/openai/codex/blob/main/codex-rs/login/src/server.rs
//! https://github.com/openai/codex/blob/main/codex-rs/login/src/device_code_auth.rs

mod oauth;
mod store;

pub use oauth::{Authorization, Loopback};
pub use store::{AccountId, InvalidAccount, InvalidToken, Token};

use crate::provider::dialect::{LoginCommand, LoginStore};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use skyhook_display::provider::model::ProviderName;
use skyhook_display::provider::{ProviderError, ProviderErrorKind::Authentication};
use std::{
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use zeroize::Zeroizing;

/// OpenAI's OAuth issuer, unless a codex entry names another.
const DEFAULT_ISSUER: &str = "https://auth.openai.com/";
/// Credentials this close to expiry are refreshed before use.
const REFRESH_SKEW: u64 = 60;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(45);

fn now() -> Result<u64, ProviderError> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .map_err(|_| Authentication.error("System clock is invalid"))
}

/// An OAuth issuer: HTTPS, or HTTP on a loopback host, without credentials,
/// query or fragment. Its path ends in `/`, so OAuth paths join beneath any
/// prefix it has.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct Issuer(reqwest::Url);

/// An `auth_url` that is not a valid issuer.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error(
    "auth_url must be an HTTPS URL (HTTP only on a loopback host), without credentials, query, or fragment"
)]
pub struct InvalidIssuer;

skyhook_base::decode_via!(Issuer => String);

impl Issuer {
    pub fn parse(text: &str) -> Result<Self, InvalidIssuer> {
        let mut url = super::super::config::service_url(text).map_err(|_| InvalidIssuer)?;
        let loopback = url.host_str().is_some_and(|host| {
            host.eq_ignore_ascii_case("localhost")
                || host
                    .trim_matches(['[', ']'])
                    .parse::<std::net::IpAddr>()
                    .is_ok_and(|ip| ip.is_loopback())
        });
        if url.scheme() != "https" && !loopback {
            return Err(InvalidIssuer);
        }
        if !url.path().ends_with('/') {
            url.set_path(&format!("{}/", url.path()));
        }
        Ok(Self(url))
    }

    pub fn as_str(&self) -> &str {
        self.0.as_str()
    }

    /// An OAuth path beneath the issuer.
    pub(super) fn join(&self, path: &'static str) -> reqwest::Url {
        self.0
            .join(path)
            .expect("a relative path joins any base URL")
    }
}

impl Default for Issuer {
    fn default() -> Self {
        Self::parse(DEFAULT_ISSUER).expect("the default issuer is valid")
    }
}

impl TryFrom<String> for Issuer {
    type Error = InvalidIssuer;
    fn try_from(text: String) -> Result<Self, Self::Error> {
        Self::parse(&text)
    }
}

impl From<Issuer> for String {
    fn from(issuer: Issuer) -> Self {
        issuer.0.into()
    }
}

impl std::fmt::Display for Issuer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The token is deliberately absent from Debug.
#[derive(Clone)]
pub struct Credentials {
    pub access_token: Token,
    pub account_id: AccountId,
}
impl std::fmt::Debug for Credentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Credentials([redacted])")
    }
}

#[derive(Clone)]
pub struct AuthManager {
    inner: Arc<Inner>,
}
struct Inner {
    logins: Arc<dyn LoginStore>,
    /// The login this manager keeps: its entry, where that is defined (its login is
    /// kept as that says), and the host command that signs it in.
    command: LoginCommand,
    /// Built at the first request to the issuer: most holders only read the login.
    client: tokio::sync::OnceCell<reqwest::Client>,
    issuer: Issuer,
}

impl AuthManager {
    pub(in crate::provider::dialect) fn new(
        command: LoginCommand,
        issuer: Issuer,
    ) -> Result<Self, ProviderError> {
        let logins = command.home.logins()?;
        Ok(Self {
            inner: Arc::new(Inner {
                logins,
                command,
                client: tokio::sync::OnceCell::new(),
                issuer,
            }),
        })
    }

    pub(in crate::provider::dialect) fn provider(&self) -> &ProviderName {
        &self.inner.command.provider
    }

    async fn client(&self) -> Result<&reqwest::Client, ProviderError> {
        let build = || async {
            skyhook_worker::tls::client_builder()
                .redirect(reqwest::redirect::Policy::none())
                .connect_timeout(CONNECT_TIMEOUT)
                .timeout(REQUEST_TIMEOUT)
                .build()
                .map_err(|_| Authentication.error("Cannot initialize Codex OAuth HTTP client"))
        };
        self.inner.client.get_or_try_init(build).await
    }

    /// Reloads under the login's turn on every call, so refresh-token rotation is
    /// coordinated between clones and every other holder of the store, separate
    /// Skyhook processes among them. The turn remains held across the network await
    /// and is released on cancellation. Credentials another issuer granted are never
    /// used or sent.
    pub async fn credentials(&self) -> Result<Credentials, ProviderError> {
        let (turn, stored) = self.usable(self.read().await?)?;
        if stored.expires_at > now()?.saturating_add(REFRESH_SKEW) {
            return Ok(Credentials {
                access_token: stored.access_token,
                account_id: stored.account_id,
            });
        }
        let refresh = [
            ("grant_type", "refresh_token"),
            ("refresh_token", stored.refresh_token.as_str()),
        ];
        let token = self.token(&refresh).await?;
        let stored = token.into_stored(&self.inner.issuer, Some(&stored))?;
        let credentials = Credentials {
            access_token: stored.access_token.clone(),
            account_id: stored.account_id.clone(),
        };
        self.save(turn, stored).await?;
        Ok(credentials)
    }
}

fn random_string() -> Result<String, ProviderError> {
    let mut bytes = Zeroizing::new([0u8; 32]);
    getrandom::fill(&mut *bytes)
        .map_err(|_| Authentication.error("Cannot obtain secure randomness for Codex login"))?;
    Ok(URL_SAFE_NO_PAD.encode(*bytes))
}

#[cfg(test)]
pub(super) mod tests {
    use super::oauth::tests::{mock, token_body};
    use super::store::tests::stored;
    use super::*;
    use crate::provider::dialect::{ConfigHome, LoginRequired};
    use skyhook_display::provider::login::LoginReason;

    /// The login the test provider `name` defined in `root` asks for; its
    /// credentials are kept in `root`'s `credentials` directory.
    pub(in crate::provider::dialect::codex) fn login_required(
        root: &std::path::Path,
        name: &str,
        reason: LoginReason,
    ) -> LoginRequired {
        LoginRequired {
            command: login_command(root, name),
            reason,
        }
    }

    /// The test host's login for the provider `name` defined in `root`.
    fn login_command(root: &std::path::Path, name: &str) -> LoginCommand {
        LoginCommand {
            program: "skyhook".parse().unwrap(),
            provider: name.parse().unwrap(),
            home: ConfigHome::File(root.join("config.yaml")),
        }
    }

    /// A manager for the provider `name` defined in `root`, at `issuer`.
    pub(in crate::provider::dialect::codex) fn manager_for(
        root: &std::path::Path,
        name: &str,
        issuer: &Issuer,
    ) -> AuthManager {
        AuthManager::new(login_command(root, name), issuer.clone()).unwrap()
    }

    /// A manager for the provider `test` defined in `root`, at `issuer`.
    pub(in crate::provider::dialect::codex) fn manager_at(
        root: &std::path::Path,
        issuer: &Issuer,
    ) -> AuthManager {
        manager_for(root, "test", issuer)
    }

    pub(in crate::provider::dialect::codex) use super::oauth::tests::mock as oauth_mock;

    /// A manager holding unexpired credentials from a loopback issuer, for the
    /// codex provider's tests.
    pub(in crate::provider::dialect::codex) async fn test_manager(
        directory: std::path::PathBuf,
    ) -> AuthManager {
        let issuer = Issuer::parse("http://127.0.0.1:1").unwrap();
        let manager = manager_at(&directory, &issuer);
        let (turn, _) = manager.load().await.unwrap();
        let stored = super::store::Stored {
            issuer,
            access_token: Token::try_from("test-access-token".to_owned()).unwrap(),
            refresh_token: Token::try_from("test-refresh-token".to_owned()).unwrap(),
            account_id: "test-account-id".parse().unwrap(),
            expires_at: now().unwrap() + 3600,
        };
        manager.save(turn, stored).await.unwrap();
        manager
    }

    /// Refresh joins its path beneath the issuer's prefix.
    #[tokio::test]
    async fn independent_managers_coordinate_rotating_refresh() {
        let temp = tempfile::tempdir().unwrap();
        let server = mock(vec![(200, token_body())]).await;
        let issuer = Issuer::parse(&format!("{}/tenant", server.root())).unwrap();
        let one = manager_at(temp.path(), &issuer);
        let two = manager_at(temp.path(), &issuer);
        let (lock, _) = one.load().await.unwrap();
        one.save(lock, stored(&issuer, 1)).await.unwrap();
        let (a, b) = tokio::join!(one.credentials(), two.credentials());
        assert!(a.unwrap().access_token == b.unwrap().access_token);
        let requests = server.finish().await;
        assert_eq!(requests.len(), 1);
        assert!(requests[0].starts_with("POST /tenant/oauth/token "));
        assert!(requests[0].contains("grant_type=refresh_token"));
        assert!(requests[0].contains("refresh_token=old-refresh"));
        let (_, saved) = one.load().await.unwrap();
        assert_eq!(saved.unwrap().refresh_token.as_str(), "rotated-refresh");
    }

    /// Credentials another issuer granted, fresh or due for refresh, ask for a
    /// login, in use and in status, and send nothing.
    #[tokio::test]
    async fn credentials_of_another_issuer_require_login_and_send_nothing() {
        let temp = tempfile::tempdir().unwrap();
        let server = mock(vec![(200, token_body())]).await;
        let manager = manager_at(temp.path(), &Issuer::parse(&server.root()).unwrap());
        let other = Issuer::parse("https://auth.example/").unwrap();
        let required = login_required(temp.path(), "test", LoginReason::OtherIssuer);
        for expiry in [1, now().unwrap() + 3600] {
            let (lock, _) = manager.load().await.unwrap();
            manager.save(lock, stored(&other, expiry)).await.unwrap();
            let error = manager.credentials().await.unwrap_err();
            assert_eq!(error, required.clone().into());
            assert_eq!(
                manager.status().await.unwrap(),
                skyhook_display::Kept::Required(LoginReason::OtherIssuer)
            );
        }
        assert!(server.finish().await.is_empty());
    }

    /// A failed refresh keeps the stored credentials and never echoes the
    /// response. Its kind tells the runtime whether a retry can succeed.
    #[tokio::test]
    async fn refresh_failures_keep_credentials_and_carry_their_kind() {
        use skyhook_display::provider::ProviderErrorKind::*;
        let temp = tempfile::tempdir().unwrap();
        let secret = serde_json::json!({"error":"old-refresh TOP-SECRET"});
        let replies = [400, 429, 503].map(|status| (status, secret.clone()));
        let server = mock(replies.to_vec()).await;
        let issuer = Issuer::parse(&server.root()).unwrap();
        let manager = manager_at(temp.path(), &issuer);
        let (lock, _) = manager.load().await.unwrap();
        manager.save(lock, stored(&issuer, 1)).await.unwrap();
        let mut kinds = Vec::new();
        for _ in replies {
            let err = manager.credentials().await.unwrap_err();
            assert!(!format!("{err:?}").contains("TOP-SECRET"));
            assert!(!format!("{err:?}").contains("old-refresh"));
            kinds.push(err.kind());
        }
        assert_eq!(server.finish().await.len(), kinds.len());
        let (_, saved) = manager.load().await.unwrap();
        assert_eq!(saved.unwrap().refresh_token.as_str(), "old-refresh");
        let refused = crate::tests::RefusedPort::new();
        let issuer = Issuer::parse(&format!("http://{}", refused.address())).unwrap();
        let manager = manager_at(temp.path(), &issuer);
        let (lock, _) = manager.load().await.unwrap();
        manager.save(lock, stored(&issuer, 1)).await.unwrap();
        kinds.push(manager.credentials().await.unwrap_err().kind());
        let unavailable = Unavailable;
        let limited = RateLimited;
        assert_eq!(kinds, [Authentication, limited, unavailable, Transport]);
    }
}
