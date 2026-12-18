//! Signing in by OIDC, for browsers: one path sends a browser to the provider, and the
//! provider sends it back to the other, which signs it in and sends it on to the root
//! of the public URL. Either sends a browser it does not sign in to that root as well,
//! with why. Neither goes anywhere a request names.

use axum::{
    Router,
    extract::{RawQuery, State},
    http::{
        HeaderMap, StatusCode,
        header::{LOCATION, SET_COOKIE},
    },
    middleware,
    response::{AppendHeaders, IntoResponse, Response},
    routing::get,
};

use super::{App, api::uncached, auth::Cookie};
use crate::{
    Error,
    oidc::{self, Answer, Flow},
};

pub(super) fn routes() -> Router<App> {
    Router::new()
        .route(oidc::START, get(start))
        .route(oidc::CALLBACK, get(callback))
        .layer(middleware::from_fn(uncached))
}

/// The refusals a sign-in by OIDC logs, as an admin may need to act on them.
fn refused(reason: &dyn std::fmt::Display) {
    tracing::warn!(%reason, "refused an OIDC sign-in");
}

async fn start(State(app): State<App>) -> Response {
    let started = async {
        let provider = app.oidc.as_ref().ok_or(Error::NoOidc)?;
        let started = provider.start().await;
        started.inspect_err(|error| tracing::warn!(reason = %error, "began no OIDC sign-in"))
    };
    let url = &app.public_url;
    let started = match started.await {
        Ok(started) => started,
        Err(error) => return error.to_page(url),
    };
    let flow = &started.flow;
    let headers = [
        (LOCATION, started.location.to_string()),
        (
            SET_COOKIE,
            Cookie::Flow(&flow.state()).set(url, Some(flow.secret())),
        ),
    ];
    (StatusCode::SEE_OTHER, headers).into_response()
}

async fn callback(
    State(app): State<App>,
    headers: HeaderMap,
    RawQuery(query): RawQuery,
) -> Response {
    let url = &app.public_url;
    let answered = async {
        let provider = app.oidc.as_ref().ok_or(Error::NoOidc)?;
        let answer = Answer::of(query.as_deref().unwrap_or_default());
        let state = answer.state();
        let flow = Flow::answered(state, Cookie::Flow(state).of(&headers, url));
        let flow = flow.inspect_err(|error| refused(error))?;
        Ok::<_, Error>((provider, answer, flow))
    };
    let (provider, answer, flow) = match answered.await {
        Ok(answered) => answered,
        Err(error) => return error.to_page(url),
    };
    // Whatever the answer, the flow is over, and its browser keeps nothing of it.
    let ended = (SET_COOKIE, Cookie::Flow(&flow.state()).set(url, None));
    let signed_in = async {
        let finished = provider.finish(&flow, answer).await;
        let (identity, claimed) = finished.inspect_err(|error| refused(error))?;
        let signed_in = app.accounts.sign_in_as(identity, claimed).await;
        signed_in.inspect_err(|error| match error {
            Error::NameOwned(_) | Error::Unnamed => refused(error),
            _ => {}
        })
    };
    let (token, account) = match signed_in.await {
        Ok(signed_in) => signed_in,
        Err(error) => return (AppendHeaders([ended]), error.to_page(url)).into_response(),
    };
    tracing::Span::current().record("account", account.name.as_str());
    let headers = AppendHeaders([
        (LOCATION, url.at("/")),
        (SET_COOKIE, Cookie::SignIn.set(url, Some(&token))),
        ended,
    ]);
    (StatusCode::SEE_OTHER, headers).into_response()
}

#[cfg(test)]
mod tests {
    use axum::http::{
        Method, StatusCode,
        header::{COOKIE, LOCATION, ORIGIN, SET_COOKIE},
    };
    use serde_json::{Value, json};
    use url::Url;

    use super::super::tests::{Answer, Header, Served};
    use crate::{
        account::{
            Role,
            tests::{account, password},
        },
        oidc::tests::{CLIENT_ID, CLIENT_SECRET, TestProvider},
    };

    const PUBLIC_URL: &str = "https://skyhook.example";

    /// A server that signs in by OIDC alone, asking for the `groups` scope, and has no
    /// account to begin with, beside the provider it signs in with, where `groups` holding
    /// `admins` makes an admin.
    struct Signing {
        served: Served,
        provider: TestProvider,
    }

    /// A sign-in a browser began: where the browser was sent, and the cookie it keeps
    /// until it comes back.
    struct Begun {
        location: String,
        cookie: Header,
    }

    /// The kind of refusal that `answer` sent a browser it did not sign in back to the
    /// page with, which is told nothing else: no refusal's status, and no body.
    fn sent_back(answer: &Answer) -> &str {
        assert_eq!(answer.status, StatusCode::SEE_OTHER, "{}", answer.body);
        assert_eq!(answer.body, "");
        let location = answer.headers[LOCATION].to_str().unwrap();
        let kind = location.strip_prefix("https://skyhook.example/?sign_in=");
        kind.unwrap_or_else(|| panic!("{location}"))
    }

    /// `claims` with `more` in place of any of theirs.
    fn with(claims: &Value, more: Value) -> Value {
        let mut claims = claims.clone();
        claims
            .as_object_mut()
            .unwrap()
            .extend(more.as_object().unwrap().clone());
        claims
    }

    impl Signing {
        async fn new() -> Self {
            let provider = TestProvider::start().await;
            let served = Served::started(&[
                ("SKYHOOK_PUBLIC_URL", PUBLIC_URL),
                ("SKYHOOK_OIDC_ISSUER", provider.issuer()),
                ("SKYHOOK_OIDC_CLIENT_ID", CLIENT_ID),
                ("SKYHOOK_OIDC_CLIENT_SECRET", CLIENT_SECRET),
                ("SKYHOOK_OIDC_ADMIN_ROLE", "admins"),
                ("SKYHOOK_OIDC_ROLE_SCOPE", "groups"),
            ])
            .await;
            Self { served, provider }
        }

        async fn begin(&self) -> Begun {
            let begun = self.served.send(Method::GET, "/sign-in/oidc", &[], None);
            let begun = begun.await;
            assert_eq!(begun.status, StatusCode::SEE_OTHER, "{}", begun.body);
            let cookie = begun.headers[SET_COOKIE].to_str().unwrap();
            let (cookie, attributes) = cookie.split_once("; ").unwrap();
            assert!(cookie.starts_with("__Host-skyhook_oidc_flow_"), "{cookie}");
            let attributes: Vec<_> = attributes.split("; ").collect();
            for attribute in ["Path=/", "HttpOnly", "SameSite=Lax", "Secure"] {
                assert!(attributes.contains(&attribute), "{attributes:?}");
            }
            let location = begun.headers[LOCATION].to_str().unwrap().to_owned();
            let redirect = Url::parse(&location).unwrap();
            let mut redirect = redirect
                .query_pairs()
                .filter(|(name, _)| name == "redirect_uri");
            let redirect = redirect.next().unwrap().1;
            assert_eq!(redirect, "https://skyhook.example/sign-in/oidc/callback");
            Begun {
                location,
                cookie: (COOKIE, cookie.to_owned()),
            }
        }

        /// What the server answers the browser that began `begun` with when it comes
        /// back from the provider with `query`.
        async fn answer(&self, query: &str, begun: &Begun) -> Answer {
            let path = format!("/sign-in/oidc/callback?{query}");
            let cookie = std::slice::from_ref(&begun.cookie);
            self.served.send(Method::GET, &path, cookie, None).await
        }

        /// Sign in, in a browser of its own, as whoever `claims` say.
        async fn sign_in(&self, claims: &Value) -> Answer {
            let begun = self.begin().await;
            let query = self.provider.authorize(&begun.location, claims.clone());
            self.answer(&query, &begun).await
        }

        /// The cookie that `answer` signed a browser in with, and the account it signs
        /// in to as its holder reads it.
        async fn signed_in(&self, answer: Answer) -> (Header, Value) {
            assert_eq!(answer.status, StatusCode::SEE_OTHER, "{}", answer.body);
            assert_eq!(answer.headers[LOCATION], "https://skyhook.example/");
            let cookies = answer.headers.get_all(SET_COOKIE).iter();
            let mut cookies = cookies.map(|cookie| cookie.to_str().unwrap());
            let cookie = cookies.find(|cookie| cookie.starts_with("__Host-skyhook_sign_in="));
            let (cookie, _) = cookie.unwrap().split_once(';').unwrap();
            let cookie = (COOKIE, cookie.to_owned());
            let account = self
                .served
                .read("/api/v1/account", std::slice::from_ref(&cookie))
                .await;
            (cookie, account)
        }
    }

    /// An identity's first sign-in creates its account under the name its claims give,
    /// in lowercase, with the nickname they give, and signs in to it. Later sign-ins, even
    /// two first ones at once, sign in to that one account, whatever name the claims
    /// give by then.
    #[tokio::test]
    async fn an_identitys_first_sign_in_creates_its_account_and_later_ones_return_to_it() {
        let signing = Signing::new().await;
        let alice = json!({
            "sub": "1",
            "preferred_username": "Alice.Smith+work@Corp.example",
            "nickname": "Al\u{1b}[31m",
            "name": "Alice Smith",
            "groups": ["staff"],
        });
        let (_, account) = signing.signed_in(signing.sign_in(&alice).await).await;
        assert_eq!(account["name"], "alice.smith+work@corp.example");
        assert_eq!(account["nickname"], "Al[31m");
        assert_eq!(account["role"], "user");
        assert_eq!(account["kind"], "oidc");

        let bob = json!({"sub": "2", "preferred_username": "bob@corp.example"});
        let (first, second) = (signing.sign_in(&bob), signing.sign_in(&bob));
        let (first, second) = futures_util::future::join(first, second).await;
        let (_, first) = signing.signed_in(first).await;
        assert_eq!(signing.signed_in(second).await.1, first);
        assert_eq!(first["nickname"], Value::Null);

        let renamed =
            json!({"sub": "1", "preferred_username": "alice@corp.example", "name": "A. Smith"});
        let (_, again) = signing.signed_in(signing.sign_in(&renamed).await).await;
        assert_eq!(again["name"], account["name"]);
        assert_eq!(again["nickname"], "A. Smith");
        let accounts = signing.served.accounts().list().await.unwrap();
        let names: Vec<_> = accounts
            .iter()
            .map(|account| account.name.as_str())
            .collect();
        assert_eq!(names, ["alice.smith+work@corp.example", "bob@corp.example"]);
    }

    /// Sign-ins begun in two tabs of one browser each finish, the earlier after the
    /// later began.
    #[tokio::test]
    async fn sign_ins_begun_in_two_tabs_both_finish() {
        let signing = Signing::new().await;
        let (first, second) = (signing.begin().await, signing.begin().await);
        // The browser's jar: of two cookies of one name, it keeps the later.
        let mut jar = std::collections::BTreeMap::new();
        for begun in [&first, &second] {
            let (name, value) = begun.cookie.1.split_once('=').unwrap();
            jar.insert(name, value);
        }
        let jar = jar.iter().map(|(name, value)| format!("{name}={value}"));
        let jar = [(COOKIE, jar.collect::<Vec<_>>().join("; "))];
        for (begun, name) in [
            (&first, "alice@corp.example"),
            (&second, "bob@corp.example"),
        ] {
            let claims = json!({"sub": name, "preferred_username": name});
            let query = signing.provider.authorize(&begun.location, claims);
            let path = format!("/sign-in/oidc/callback?{query}");
            let answer = signing.served.send(Method::GET, &path, &jar, None).await;
            assert_eq!(signing.signed_in(answer).await.1["name"], name);
        }
    }

    /// A key the provider signs with from some time on, under the id of the key it
    /// replaced, signs in as the key before it did.
    #[tokio::test]
    async fn a_key_rotated_in_under_the_same_id_signs_in() {
        let signing = Signing::new().await;
        let alice = json!({"sub": "1", "preferred_username": "alice@corp.example"});
        let (_, before) = signing.signed_in(signing.sign_in(&alice).await).await;
        signing.provider.rotate();
        let (_, after) = signing.signed_in(signing.sign_in(&alice).await).await;
        assert_eq!(after, before);
    }

    /// Whoever the role claim gives the admin role, alone or in a list, is an admin from
    /// their first sign-in, and a user from the first sign-in at which it gives it them no
    /// more, unless they are the last admin then.
    #[tokio::test]
    async fn the_admin_role_decides_an_accounts_role_at_each_sign_in() {
        let signing = Signing::new().await;
        let as_whom = async |subject: &str, groups: Value| {
            let name = format!("{subject}@corp.example");
            let claims = json!({"sub": subject, "preferred_username": name, "groups": groups});
            signing.signed_in(signing.sign_in(&claims).await).await
        };
        let (_, root) = as_whom("root", json!(["staff", "admins"])).await;
        assert_eq!(root["role"], "admin");
        let (_, bob) = as_whom("bob", json!("admins")).await;
        assert_eq!(bob["role"], "admin");
        let (_, root) = as_whom("root", json!(["staff"])).await;
        assert_eq!(root["role"], "user");
        let (_, last) = as_whom("bob", json!([])).await;
        assert_eq!(last["role"], "admin");
    }

    /// An OIDC account is signed in to through OIDC alone: no admin gives it a password,
    /// nor does its own holder.
    #[tokio::test]
    async fn an_oidc_account_is_given_no_password() {
        let signing = Signing::new().await;
        let as_whom = async |subject: &str, groups: Value| {
            let name = format!("{subject}@corp.example");
            let claims = json!({"sub": subject, "preferred_username": name, "groups": groups});
            signing.signed_in(signing.sign_in(&claims).await).await
        };
        let (root, _) = as_whom("root", json!(["admins"])).await;
        let (bob, _) = as_whom("bob", json!([])).await;
        let origin = (ORIGIN, PUBLIC_URL.to_owned());
        for (path, body, headers) in [
            (
                "/api/v1/accounts/bob@corp.example/password",
                json!({"password": "local"}),
                [root.clone(), origin.clone()],
            ),
            (
                "/api/v1/account/password",
                json!({"current": "guess", "password": "local"}),
                [bob, origin.clone()],
            ),
        ] {
            let set = signing
                .served
                .send(Method::PUT, path, &headers, Some(&body));
            let set = set.await;
            assert_eq!(
                set.refusal(),
                (StatusCode::CONFLICT, "oidc_account"),
                "{path}"
            );
        }
    }

    /// An account is named by its holder's verified email whatever their
    /// `preferred_username` says, so nobody takes another's name with it, and by the
    /// `preferred_username` when no verified email makes a name. An email is verified
    /// by `true` or exactly `"true"`; a claim of another value or the wrong type is one
    /// the token does not make, and a time may be fractional.
    #[tokio::test]
    async fn a_verified_email_names_an_account_before_its_preferred_username() {
        let signing = Signing::new().await;
        let verified = async |subject: &str, claims: Value| {
            let claims = with(&json!({"sub": subject, "email_verified": true}), claims);
            signing.signed_in(signing.sign_in(&claims).await).await.1
        };
        let eve = json!({"preferred_username": "bob@corp.example", "email": "Eve@corp.example"});
        assert_eq!(verified("eve", eve).await["name"], "eve@corp.example");
        let bob = json!({"preferred_username": "robert", "email": "bob@corp.example"});
        assert_eq!(verified("bob", bob).await["name"], "bob@corp.example");
        let kate = json!({"preferred_username": "kate", "email": "\u{212a}ate@corp.example"});
        assert_eq!(verified("kate", kate).await["name"], "kate");
        let heidi = json!({"preferred_username": "heidi", "email": "heidi@corp.example"});
        let heidi = with(&heidi, json!({"email_verified": "true"}));
        assert_eq!(verified("heidi", heidi).await["name"], "heidi@corp.example");

        let now = jsonwebtoken::get_current_timestamp() as f64;
        let grace = json!({
            "sub": "grace", "iat": now - 0.5, "preferred_username": "grace@corp.example",
            "email": "mallory@corp.example", "email_verified": "True", "nickname": ["Mal"],
            "name": "Grace",
        });
        let (_, grace) = signing.signed_in(signing.sign_in(&grace).await).await;
        assert_eq!(grace["name"], "grace@corp.example");
        assert_eq!(grace["nickname"], "Grace");
    }

    /// A sign-in whose claims give a name another account has, local or another
    /// identity's, or give no name an account can have, is refused, and changes
    /// nothing. Only ASCII letters are lowercased.
    #[tokio::test]
    async fn a_sign_in_without_a_name_of_its_own_is_refused_and_changes_nothing() {
        let signing = Signing::new().await;
        let accounts = signing.served.accounts();
        account(accounts, "carol@corp.example", Role::User).await;
        let dave = json!({
            "sub": "1", "preferred_username": "Dave Smith", "email": "Dave@Corp.example",
            "email_verified": true,
        });
        let (_, dave) = signing.signed_in(signing.sign_in(&dave).await).await;
        assert_eq!(dave["name"], "dave@corp.example");

        let before = accounts.list().await.unwrap();
        for (claims, refusal) in [
            (
                json!({"preferred_username": "Carol@corp.example"}),
                "name_taken",
            ),
            (
                json!({"preferred_username": "dave@corp.example"}),
                "name_taken",
            ),
            (
                json!({"email": "erin@corp.example", "email_verified": false}),
                "oidc_unnamed",
            ),
            (json!({"preferred_username": "erin smith"}), "oidc_unnamed"),
            (
                json!({"preferred_username": "\u{212a}arol@corp.example"}),
                "oidc_unnamed",
            ),
        ] {
            let refused = signing.sign_in(&with(&json!({"sub": "2"}), claims)).await;
            assert_eq!(sent_back(&refused), refusal);
            let mut cookies = refused.headers.get_all(SET_COOKIE).iter();
            assert!(
                cookies.all(|cookie| cookie.as_bytes().starts_with(b"__Host-skyhook_oidc_flow_"))
            );
        }
        assert_eq!(accounts.list().await.unwrap(), before);
        let carol = accounts.sign_in("carol@corp.example", password("carol@corp.example"));
        carol.await.unwrap();
    }

    /// An answer counts once, in the browser that began its sign-in, and only with an
    /// unexpired ID token from the provider, for this client and this sign-in: any
    /// other signs nobody in, and leaves the sign-in to its own browser. Whatever it
    /// says, the browser it reaches is told to drop that sign-in's cookie.
    #[tokio::test]
    async fn an_answer_to_another_sign_in_or_an_unverified_token_signs_nobody_in() {
        let signing = Signing::new().await;
        let alice = json!({"sub": "1", "preferred_username": "alice@corp.example"});
        let (began, other) = (signing.begin().await, signing.begin().await);
        let query = signing.provider.authorize(&began.location, alice);
        let flow = "oidc_flow";
        assert_eq!(sent_back(&signing.answer(&query, &other).await), flow);
        let path = format!("/sign-in/oidc/callback?{query}");
        let cookieless = signing.served.send(Method::GET, &path, &[], None).await;
        assert_eq!(sent_back(&cookieless), flow);
        let (_, alice) = signing
            .signed_in(signing.answer(&query, &began).await)
            .await;
        assert_eq!(alice["name"], "alice@corp.example");
        let replayed = signing.answer(&query, &began).await;
        assert_eq!(sent_back(&replayed), "oidc_provider");
        let unknown = format!("code=code-0&state={}", "0".repeat(64));
        assert_eq!(sent_back(&signing.answer(&unknown, &other).await), flow);

        let began = signing.begin().await;
        let location = Url::parse(&began.location).unwrap();
        let (_, state) = location
            .query_pairs()
            .find(|(name, _)| name == "state")
            .unwrap();
        let declined = format!("error=access_denied&state={state}");
        let declined = signing.answer(&declined, &began).await;
        assert_eq!(sent_back(&declined), "oidc_denied");
        let (cookie, _) = began.cookie.1.split_once('=').unwrap();
        let ended = declined.headers[SET_COOKIE].to_str().unwrap();
        assert!(
            ended.starts_with(&format!("{cookie}=; Path=/; Max-Age=0")),
            "{ended}"
        );

        let bob = json!({"sub": "2", "preferred_username": "bob@corp.example"});
        let now = jsonwebtoken::get_current_timestamp();
        for claims in [
            json!({"nonce": "another sign-in's"}),
            json!({"aud": "another client"}),
            json!({"aud": [CLIENT_ID, "another client"]}),
            json!({"iss": "https://elsewhere.example"}),
            json!({"exp": now - 3600, "iat": now - 7200}),
        ] {
            let refused = signing.sign_in(&with(&bob, claims.clone())).await;
            assert_eq!(sent_back(&refused), "oidc_unverified", "{claims}");
        }
        let accounts = signing.served.accounts().list().await.unwrap();
        assert_eq!(accounts.len(), 1);
    }
}
