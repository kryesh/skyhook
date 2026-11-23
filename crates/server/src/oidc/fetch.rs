//! What the server asks of the provider itself: its discovery document, its keys, and
//! an ID token for a code. Every answer is bounded in time and size, and no redirect is
//! followed.

use std::{
    fmt,
    str::FromStr,
    sync::{Arc, Mutex, PoisonError},
    time::Duration,
};

use jsonwebtoken::{Algorithm, jwk::JwkSet};
use reqwest::{
    Client, RequestBuilder, Response, StatusCode,
    header::{ACCEPT, CONTENT_TYPE},
    redirect::Policy,
};
use serde::{Deserialize, de::DeserializeOwned};
use url::{Url, form_urlencoded};

use super::{Issuer, OidcSettings};
use skyhook_base::label;

const TIMEOUT: Duration = Duration::from_secs(10);

const BODY: usize = 256 * 1024;

/// The algorithms an ID token may be signed with: the provider's choice among these.
/// None is a shared secret's.
const CHECKED: [Algorithm; 9] = [
    Algorithm::RS256,
    Algorithm::RS384,
    Algorithm::RS512,
    Algorithm::PS256,
    Algorithm::PS384,
    Algorithm::PS512,
    Algorithm::ES256,
    Algorithm::ES384,
    Algorithm::EdDSA,
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Document {
    Discovery,
    Keys,
    Token,
}

impl fmt::Display for Document {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Discovery => "its discovery document",
            Self::Keys => "its key set",
            Self::Token => "its token endpoint",
        })
    }
}

/// What went wrong asking the provider. Nothing the provider sent shows here but an
/// error code cut to a label.
#[derive(Debug, thiserror::Error)]
pub(crate) enum Fault {
    #[error("no HTTP client: {0}")]
    Client(reqwest::Error),
    #[error("{0}: {1}")]
    Request(Document, reqwest::Error),
    #[error(
        "{document} answered {status}{}",
        code.as_ref().map(|code| format!(" ({code})")).unwrap_or_default()
    )]
    Status {
        document: Document,
        status: StatusCode,
        /// The OAuth error code it answered with, if it gave one.
        code: Option<String>,
    },
    #[error("{0} is larger than {BODY} bytes")]
    TooLarge(Document),
    #[error("{0} is not what it should be")]
    Malformed(Document),
    #[error("its discovery document names another issuer than the one configured")]
    Issuer,
    #[error("its {0} is neither https nor, for an issuer on this machine, on this machine")]
    Insecure(&'static str),
    #[error("it signs ID tokens with no algorithm this server checks")]
    NoAlgorithm,
    #[error("it takes a client's secret in no way this server sends one")]
    NoAuthentication,
}

#[derive(Clone, Copy, Debug)]
enum Authentication {
    /// HTTP Basic, the default every provider takes unless it says otherwise.
    Basic,
    Post,
}

/// A provider's discovery document, as far as the server reads it.
#[derive(Deserialize)]
struct Metadata {
    issuer: String,
    authorization_endpoint: Url,
    token_endpoint: Url,
    jwks_uri: Url,
    id_token_signing_alg_values_supported: Vec<String>,
    token_endpoint_auth_methods_supported: Option<Vec<String>>,
}

/// What the provider's discovery found, with the keys it signs with as last fetched.
pub(super) struct Discovered {
    http: Client,
    pub(super) authorization: Url,
    token: Url,
    jwks: Url,
    pub(super) algorithms: Vec<Algorithm>,
    authentication: Authentication,
    keys: Mutex<Arc<JwkSet>>,
}

impl Discovered {
    pub(super) async fn fetch(issuer: &Issuer) -> Result<Self, Fault> {
        let build = || {
            skyhook_worker::tls::client_builder()
                .connect_timeout(TIMEOUT)
                .timeout(TIMEOUT)
                .redirect(Policy::none())
                .build()
        };
        let http = skyhook_base::blocking(build).await.map_err(Fault::Client)?;
        let request = http.get(issuer.discovery.clone());
        let metadata: Metadata = json(request, Document::Discovery).await?;
        if metadata.issuer != issuer.text {
            return Err(Fault::Issuer);
        }
        for (endpoint, url) in [
            ("authorization endpoint", &metadata.authorization_endpoint),
            ("token endpoint", &metadata.token_endpoint),
            ("key set", &metadata.jwks_uri),
        ] {
            if !issuer.admits(url) {
                return Err(Fault::Insecure(endpoint));
            }
        }
        let advertised = metadata.id_token_signing_alg_values_supported.iter();
        let advertised = advertised.filter_map(|algorithm| Algorithm::from_str(algorithm).ok());
        let algorithms: Vec<_> = advertised.filter(|alg| CHECKED.contains(alg)).collect();
        if algorithms.is_empty() {
            return Err(Fault::NoAlgorithm);
        }
        let authentication = match metadata.token_endpoint_auth_methods_supported {
            None => Authentication::Basic,
            Some(methods) if methods.iter().any(|method| method == "client_secret_basic") => {
                Authentication::Basic
            }
            Some(methods) if methods.iter().any(|method| method == "client_secret_post") => {
                Authentication::Post
            }
            Some(_) => return Err(Fault::NoAuthentication),
        };
        let keys = json(http.get(metadata.jwks_uri.clone()), Document::Keys).await?;
        Ok(Self {
            http,
            authorization: metadata.authorization_endpoint,
            token: metadata.token_endpoint,
            jwks: metadata.jwks_uri,
            algorithms,
            authentication,
            keys: Mutex::new(Arc::new(keys)),
        })
    }

    pub(super) fn keys(&self) -> Arc<JwkSet> {
        self.keys
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Fetch the provider's keys again, as it may have signed with one it has added.
    pub(super) async fn refresh(&self) -> Result<Arc<JwkSet>, Fault> {
        let keys: Arc<JwkSet> =
            Arc::new(json(self.http.get(self.jwks.clone()), Document::Keys).await?);
        *self.keys.lock().unwrap_or_else(PoisonError::into_inner) = keys.clone();
        Ok(keys)
    }

    /// The ID token the provider gives for `code`, the server proving itself with its
    /// client's secret and the flow with its PKCE `verifier`. What else the provider
    /// answers with is dropped unread.
    pub(super) async fn exchange(
        &self,
        settings: &OidcSettings,
        redirect: &str,
        code: &str,
        verifier: &str,
    ) -> Result<String, Fault> {
        #[derive(Deserialize)]
        struct Tokens {
            id_token: String,
        }
        let (id, secret) = (&settings.client_id, settings.client_secret.0.as_str());
        let request = self.http.post(self.token.clone());
        // Built whole before anything is awaited: a form serializer is not `Send`.
        let request = {
            let mut form = form_urlencoded::Serializer::new(String::new());
            form.append_pair("grant_type", "authorization_code")
                .append_pair("code", code)
                .append_pair("redirect_uri", redirect)
                .append_pair("code_verifier", verifier);
            let request = match self.authentication {
                // Each part form-encoded first, as OAuth 2.0 has it.
                Authentication::Basic => {
                    let encoded = |text: &str| {
                        form_urlencoded::byte_serialize(text.as_bytes()).collect::<String>()
                    };
                    request.basic_auth(encoded(id), Some(encoded(secret)))
                }
                Authentication::Post => {
                    form.append_pair("client_id", id)
                        .append_pair("client_secret", secret);
                    request
                }
            };
            request
                .header(CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(form.finish())
        };
        let tokens: Tokens = json(request, Document::Token).await?;
        Ok(tokens.id_token)
    }
}

async fn json<T: DeserializeOwned>(
    request: RequestBuilder,
    document: Document,
) -> Result<T, Fault> {
    let request = request.header(ACCEPT, "application/json");
    let response = request.send().await;
    let response = response.map_err(|error| Fault::Request(document, error.without_url()))?;
    let status = response.status();
    let body = bounded(response, document).await?;
    if !status.is_success() {
        #[derive(Deserialize)]
        struct Refusal {
            error: String,
        }
        let code = serde_json::from_slice::<Refusal>(&body).ok();
        let code = code.and_then(|refusal| label::nearest(&refusal.error));
        return Err(Fault::Status {
            document,
            status,
            code,
        });
    }
    serde_json::from_slice(&body).map_err(|_| Fault::Malformed(document))
}

async fn bounded(mut response: Response, document: Document) -> Result<Vec<u8>, Fault> {
    if response
        .content_length()
        .is_some_and(|length| length > BODY as u64)
    {
        return Err(Fault::TooLarge(document));
    }
    let mut body = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|error| Fault::Request(document, error.without_url()))?
    {
        if body.len() + chunk.len() > BODY {
            return Err(Fault::TooLarge(document));
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}
