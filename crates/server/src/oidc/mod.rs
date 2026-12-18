//! Signing in by OpenID Connect: the authorization-code flow with PKCE, a state and a
//! nonce, against the one provider a deployment names, and the account an ID token
//! that flow ends with signs in to.

use std::{fmt, net::IpAddr, str::FromStr};

use serde_json::{Map, Value};
use skyhook_base::label;
use tokio::sync::OnceCell;
use url::{Host, Url};
use zeroize::Zeroizing;

use crate::{
    Error,
    account::{Claimed, Identity},
    settings::PublicUrl,
};

mod fetch;
mod flow;
mod id_token;

use fetch::Discovered;
pub(crate) use fetch::Fault;
pub(crate) use flow::{Flow, LIFETIME, Mismatch};
pub(crate) use id_token::Unverified;

pub(crate) const START: &str = "/sign-in/oidc";
/// The path the provider sends a browser back to: the redirect URI registered with it.
pub(crate) const CALLBACK: &str = "/sign-in/oidc/callback";

/// The scopes every sign-in asks for.
const SCOPES: [&str; 3] = ["openid", "email", "profile"];

/// A provider's issuer, as a deployment names it: an `https` URL, or an `http` one to a
/// loopback address, with no credentials, query or fragment. The ID tokens it issues
/// name it in exactly this spelling.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Issuer {
    text: String,
    discovery: Url,
    /// Whether it is reached over plain HTTP on this machine, where the provider's own
    /// endpoints may be too.
    local: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error(
    "an issuer is an https URL, or an http URL to a loopback address, with no credentials, \
     query or fragment"
)]
pub struct InvalidIssuer;

impl FromStr for Issuer {
    type Err = InvalidIssuer;

    fn from_str(text: &str) -> Result<Self, InvalidIssuer> {
        let url = Url::parse(text).map_err(|_| InvalidIssuer)?;
        let bare = url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none();
        let local = match url.scheme() {
            "https" => false,
            "http" if loopback(&url) => true,
            _ => return Err(InvalidIssuer),
        };
        let discovery = format!(
            "{}/.well-known/openid-configuration",
            text.trim_end_matches('/')
        );
        match (bare, Url::parse(&discovery)) {
            (true, Ok(discovery)) => Ok(Self {
                text: text.to_owned(),
                discovery,
                local,
            }),
            _ => Err(InvalidIssuer),
        }
    }
}

impl Issuer {
    pub fn as_str(&self) -> &str {
        &self.text
    }

    /// Whether the server may call or send a browser to `endpoint` of this issuer's: one
    /// over TLS, or one on this machine when the issuer is.
    fn admits(&self, endpoint: &Url) -> bool {
        match endpoint.scheme() {
            "https" => true,
            "http" => self.local && loopback(endpoint),
            _ => false,
        }
    }
}

pub(crate) fn loopback(url: &Url) -> bool {
    match url.host() {
        Some(Host::Ipv4(ip)) => IpAddr::V4(ip).is_loopback(),
        Some(Host::Ipv6(ip)) => IpAddr::V6(ip).is_loopback(),
        Some(Host::Domain(domain)) => domain == "localhost",
        None => false,
    }
}

/// One scope, as a provider takes it in a request: one or more printable ASCII characters
/// other than space, `"` and `\`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Scope(String);

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("a scope is one or more printable ASCII characters other than space, `\"` and `\\`")]
pub struct InvalidScope;

impl FromStr for Scope {
    type Err = InvalidScope;

    fn from_str(text: &str) -> Result<Self, InvalidScope> {
        let token = |byte: u8| byte.is_ascii_graphic() && byte != b'"' && byte != b'\\';
        let scope = !text.is_empty() && text.bytes().all(token);
        scope.then(|| Self(text.to_owned())).ok_or(InvalidScope)
    }
}

/// The secret the server proves itself to the provider with. It is never shown, and is
/// wiped when dropped.
#[derive(Clone)]
pub struct ClientSecret(Zeroizing<String>);

impl From<String> for ClientSecret {
    fn from(secret: String) -> Self {
        Self(Zeroizing::new(secret))
    }
}

impl fmt::Debug for ClientSecret {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("ClientSecret(..)")
    }
}

/// The role that makes whoever an ID token is of an admin, and the claim that carries
/// roles: one whose claim is a string equal to the role, or a list of strings that holds
/// it, is an admin, and any other a user.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AdminRole {
    pub claim: String,
    pub role: String,
}

impl AdminRole {
    fn holds(&self, claims: &Map<String, Value>) -> bool {
        match claims.get(&self.claim) {
            Some(Value::String(role)) => *role == self.role,
            Some(Value::Array(roles)) => roles.iter().any(|role| *role == *self.role),
            _ => false,
        }
    }
}

#[derive(Clone, Debug)]
pub struct OidcSettings {
    pub issuer: Issuer,
    pub client_id: String,
    pub client_secret: ClientSecret,
    /// What makes an account an admin, if roles follow the provider.
    pub admin_role: Option<AdminRole>,
    /// The scope that has the provider send the role claim, if it needs one.
    pub role_scope: Option<Scope>,
}

impl OidcSettings {
    /// The scopes a sign-in asks for: [`SCOPES`], and the role scope unless they hold it.
    pub(crate) fn scope(&self) -> String {
        let role = self.role_scope.as_ref().map(|scope| scope.0.as_str());
        let role = role.filter(|role| !SCOPES.contains(role));
        SCOPES.into_iter().chain(role).collect::<Vec<_>>().join(" ")
    }
}

pub(crate) struct Started {
    pub(crate) location: Url,
    pub(crate) flow: Flow,
}

/// What the provider sends a browser back with, as the query of the redirect URI.
#[derive(Debug, Default)]
pub(crate) struct Answer {
    state: Option<String>,
    code: Option<String>,
    error: Option<String>,
}

impl Answer {
    /// The answer `query` holds: the first of each parameter it has.
    pub(crate) fn of(query: &str) -> Self {
        let mut answer = Self::default();
        for (name, value) in url::form_urlencoded::parse(query.as_bytes()) {
            let slot = match &*name {
                "state" => &mut answer.state,
                "code" => &mut answer.code,
                "error" => &mut answer.error,
                _ => continue,
            };
            slot.get_or_insert_with(|| value.into_owned());
        }
        answer
    }

    /// The state it names, which is empty when it names none.
    pub(crate) fn state(&self) -> &str {
        self.state.as_deref().unwrap_or_default()
    }
}

pub(crate) struct Provider {
    settings: OidcSettings,
    /// The redirect URI, which is the public URL's and never a request's.
    redirect: String,
    scope: String,
    discovered: OnceCell<Discovered>,
}

impl Provider {
    pub(crate) fn new(settings: OidcSettings, public_url: &PublicUrl) -> Self {
        Self {
            scope: settings.scope(),
            settings,
            redirect: public_url.at(CALLBACK),
            discovered: OnceCell::new(),
        }
    }

    /// Whether an account's role follows the provider's claim at each sign-in.
    pub(crate) fn decides_roles(&self) -> bool {
        self.settings.admin_role.is_some()
    }

    /// What the provider's discovery document says, read the first time it is needed
    /// and kept from then on.
    async fn discovered(&self) -> Result<&Discovered, Fault> {
        let discover = || Discovered::fetch(&self.settings.issuer);
        self.discovered.get_or_try_init(discover).await
    }

    /// Begin a sign-in: the provider's authorization endpoint, asked to send the
    /// browser back with a code for this flow alone.
    pub(crate) async fn start(&self) -> Result<Started, Error> {
        let discovered = self.discovered().await?;
        let flow = Flow::begin();
        let mut location = discovered.authorization.clone();
        location
            .query_pairs_mut()
            .append_pair("response_type", "code")
            .append_pair("client_id", &self.settings.client_id)
            .append_pair("redirect_uri", &self.redirect)
            .append_pair("scope", &self.scope)
            .append_pair("state", &flow.state())
            .append_pair("nonce", &flow.nonce())
            .append_pair("code_challenge", &flow.challenge())
            .append_pair("code_challenge_method", "S256");
        Ok(Started { location, flow })
    }

    pub(crate) async fn finish(
        &self,
        flow: &Flow,
        answer: Answer,
    ) -> Result<(Identity, Claimed), Error> {
        let code = match (answer.code, answer.error) {
            (_, Some(error)) => return Err(Error::OidcDenied(label::nearest(&error))),
            (Some(code), None) => code,
            (None, None) => return Err(Error::OidcFlow(Mismatch::NoCode)),
        };
        let discovered = self.discovered().await?;
        let verifier = flow.verifier();
        let exchange = discovered.exchange(&self.settings, &self.redirect, &code, &verifier);
        let id_token = Zeroizing::new(exchange.await?);
        let nonce = flow.nonce();
        let verified = discovered.verify(&id_token, &self.settings, &nonce).await?;
        Ok(verified.account(self.settings.admin_role.as_ref()))
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::{
        collections::HashMap,
        net::Ipv4Addr,
        sync::{Arc, Mutex, PoisonError},
    };

    use aws_lc_rs::{
        rand::SystemRandom,
        signature::{Ed25519KeyPair, KeyPair},
    };
    use axum::{
        Json, Router,
        extract::State,
        http::{HeaderMap, StatusCode, header::AUTHORIZATION},
        routing::{get, post},
    };
    use base64::{
        Engine as _,
        engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD},
    };
    use jsonwebtoken::{Algorithm, EncodingKey, Header};
    use serde_json::{Value, json};
    use skyhook_base::hex::Sha256;
    use tokio::net::TcpListener;
    use tokio_util::task::AbortOnDropHandle;

    use super::*;

    pub(crate) const CLIENT_ID: &str = "skyhook";
    pub(crate) const CLIENT_SECRET: &str = "provider secret";

    /// A code the provider handed out, and what it is to be exchanged for.
    struct Grant {
        claims: Value,
        challenge: String,
        redirect: String,
    }

    struct Keeping {
        issuer: String,
        /// The key it signs with, and the key set entry that publishes it.
        key: Mutex<(EncodingKey, Value)>,
        grants: Mutex<HashMap<String, Grant>>,
    }

    /// A new Ed25519 key, under the id `key`.
    fn key() -> (EncodingKey, Value) {
        let pkcs8 = Ed25519KeyPair::generate_pkcs8(&SystemRandom::new()).unwrap();
        let public = Ed25519KeyPair::from_pkcs8(pkcs8.as_ref()).unwrap();
        let x = URL_SAFE_NO_PAD.encode(public.public_key().as_ref());
        let jwk = json!({
            "kty": "OKP", "crv": "Ed25519", "x": x, "kid": "key", "use": "sig", "alg": "EdDSA"
        });
        (EncodingKey::from_ed_der(pkcs8.as_ref()), jwk)
    }

    /// An OpenID provider on a loopback port, which signs in whoever a test says, for
    /// the client [`CLIENT_ID`], with an Ed25519 key of its own.
    pub(crate) struct TestProvider {
        keeping: Arc<Keeping>,
        _serving: AbortOnDropHandle<std::io::Result<()>>,
    }

    impl TestProvider {
        pub(crate) async fn start() -> Self {
            let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
            let issuer = format!("http://{}", listener.local_addr().unwrap());
            let keeping = Arc::new(Keeping {
                issuer,
                key: Mutex::new(key()),
                grants: Mutex::default(),
            });
            let routes = Router::new()
                .route("/.well-known/openid-configuration", get(discovery))
                .route("/keys", get(keys))
                .route("/token", post(token))
                .with_state(keeping.clone());
            let serving = tokio::spawn(async move { axum::serve(listener, routes).await });
            Self {
                keeping,
                _serving: AbortOnDropHandle::new(serving),
            }
        }

        pub(crate) fn issuer(&self) -> &str {
            &self.keeping.issuer
        }

        /// Sign with a new key from now on, published under the id of the one it replaces.
        pub(crate) fn rotate(&self) {
            *self.keeping.key.lock().unwrap() = key();
        }

        /// The query the provider sends a browser back with from `location`, where the
        /// server sent it to sign in, once it has signed in as whoever `claims` say:
        /// the ID token's claims, standard ones left out filled in from the request.
        pub(crate) fn authorize(&self, location: &str, claims: Value) -> String {
            let location = Url::parse(location).unwrap();
            let asked: HashMap<_, _> = location.query_pairs().into_owned().collect();
            assert_eq!(asked["response_type"], "code");
            assert_eq!(asked["client_id"], CLIENT_ID);
            assert_eq!(asked["scope"], "openid email profile groups");
            assert_eq!(asked["code_challenge_method"], "S256");
            let now = jsonwebtoken::get_current_timestamp();
            let mut issued = json!({
                "iss": self.keeping.issuer,
                "aud": CLIENT_ID,
                "iat": now,
                "exp": now + 300,
                "nonce": asked["nonce"],
            });
            let given = claims.as_object().unwrap().clone();
            issued.as_object_mut().unwrap().extend(given);
            let grant = Grant {
                claims: issued,
                challenge: asked["code_challenge"].clone(),
                redirect: asked["redirect_uri"].clone(),
            };
            let mut grants = self.keeping.grants.lock().unwrap();
            let code = format!("code-{}", grants.len());
            grants.insert(code.clone(), grant);
            format!("code={code}&state={}", asked["state"])
        }
    }

    async fn discovery(State(keeping): State<Arc<Keeping>>) -> Json<Value> {
        let issuer = &keeping.issuer;
        Json(json!({
            "issuer": issuer,
            "authorization_endpoint": format!("{issuer}/authorize"),
            "token_endpoint": format!("{issuer}/token"),
            "jwks_uri": format!("{issuer}/keys"),
            "response_types_supported": ["code"],
            "subject_types_supported": ["public"],
            "id_token_signing_alg_values_supported": ["EdDSA", "HS256"],
        }))
    }

    async fn keys(State(keeping): State<Arc<Keeping>>) -> Json<Value> {
        Json(json!({"keys": [keeping.key.lock().unwrap().1]}))
    }

    /// The ID token for a code, once the client proves itself with its secret and the
    /// flow with the verifier of the code's challenge, from the redirect URI the code
    /// was handed out for. A code counts once.
    async fn token(
        State(keeping): State<Arc<Keeping>>,
        headers: HeaderMap,
        form: String,
    ) -> (StatusCode, Json<Value>) {
        let form: HashMap<_, _> = url::form_urlencoded::parse(form.as_bytes())
            .into_owned()
            .collect();
        let client = format!("Basic {}", STANDARD.encode("skyhook:provider+secret"));
        let grant = form.get("code").and_then(|code| {
            let mut grants = keeping
                .grants
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            grants.remove(code)
        });
        let verifier = form.get("code_verifier").map(Sha256::of);
        let granted = grant.filter(|grant| {
            headers
                .get(AUTHORIZATION)
                .is_some_and(|presented| *presented == *client)
                && form
                    .get("grant_type")
                    .is_some_and(|grant| grant == "authorization_code")
                && form.get("redirect_uri") == Some(&grant.redirect)
                && verifier.is_some_and(|verifier| {
                    URL_SAFE_NO_PAD.encode(verifier.as_bytes()) == grant.challenge
                })
        });
        let Some(grant) = granted else {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"error": "invalid_grant"})),
            );
        };
        let mut header = Header::new(Algorithm::EdDSA);
        header.kid = Some("key".to_owned());
        let key = &keeping.key.lock().unwrap().0;
        let id_token = jsonwebtoken::encode(&header, &grant.claims, key).unwrap();
        let tokens =
            json!({"access_token": "unread", "token_type": "Bearer", "id_token": id_token});
        (StatusCode::OK, Json(tokens))
    }
}
