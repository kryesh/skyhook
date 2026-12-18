//! The management API under `/api/v1`: JSON in, JSON out.

use axum::{
    Json, Router,
    extract::{FromRequest, FromRequestParts, Path, Request, State},
    http::{
        HeaderMap, HeaderName, HeaderValue, StatusCode,
        header::{CACHE_CONTROL, IF_MATCH, IF_NONE_MATCH, SET_COOKIE},
        request::Parts,
    },
    middleware::{self, Next},
    response::Response,
    routing::{delete, get, post, put},
};
use chrono::Utc;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use skyhook_base::host::Platform;
use skyhook_display::accounts::AccountRecord;
use skyhook_display::config::Revision;
use skyhook_display::wire::Build;

use super::{
    App,
    auth::{Admin, Cookie, SignedIn},
};
use crate::{
    Error,
    account::{Account, AccountName, Password, Role, SignIn, SignInId},
    layer::Expected,
};

mod config;
mod peers;
mod sessions;
mod skills;

pub(super) fn routes() -> Router<App> {
    Router::new()
        .route("/server", get(server))
        .route("/sign-in", post(sign_in))
        .route("/sign-out", post(sign_out))
        .route("/account", get(own_account))
        .route("/account/password", put(change_password))
        .route("/sign-ins", get(sign_ins))
        .route("/sign-ins/{id}", delete(end_sign_in))
        .route("/accounts", get(accounts).post(create_account))
        .route("/accounts/{name}", delete(delete_account))
        .route("/accounts/{name}/role", put(set_role))
        .route("/accounts/{name}/password", put(set_password))
        .merge(peers::routes())
        .merge(sessions::routes())
        .merge(config::routes())
        .merge(skills::routes())
        .layer(middleware::from_fn(uncached))
}

/// Answers here are the caller's alone, a token among them, and none is for a cache.
pub(super) async fn uncached(request: Request, next: Next) -> Response {
    let mut response = next.run(request).await;
    let no_store = HeaderValue::from_static("no-store");
    response.headers_mut().insert(CACHE_CONTROL, no_store);
    response
}

pub(super) struct Body<T>(pub(super) T);

impl<T: DeserializeOwned> FromRequest<App> for Body<T> {
    type Rejection = Error;

    async fn from_request(request: Request, app: &App) -> Result<Self, Error> {
        let Json(body) = Json::from_request(request, app).await?;
        Ok(Self(body))
    }
}

pub(super) struct Named<T>(pub(super) T);

/// A row or skill file change can require a revision, any existing file or row, or
/// absence. A condition we cannot honour is stale, never an unconditional change.
fn expected(headers: &HeaderMap, name: impl ToString) -> Result<Option<Expected>, Error> {
    let stale = || Error::Stale(name.to_string());
    let field = |header| {
        let mut values = headers.get_all(header).into_iter();
        let value = values.next().map(|value| value.to_str().map(str::trim));
        if values.next().is_some() {
            return Err(stale());
        }
        value.transpose().map_err(|_| stale())
    };
    match (field(IF_MATCH)?, field(IF_NONE_MATCH)?) {
        (None, None) => Ok(None),
        (None, Some("*")) => Ok(Some(Expected::Absent)),
        (Some("*"), None) => Ok(Some(Expected::Any)),
        (Some(tag), None) if !tag.starts_with("W/") && !tag.contains(',') => {
            let unquoted = tag
                .strip_prefix('"')
                .and_then(|value| value.strip_suffix('"'));
            let revision = Revision::new(unquoted.unwrap_or(tag).to_owned());
            Ok(Some(Expected::Revision(revision)))
        }
        _ => Err(stale()),
    }
}

/// An instruction text.
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Text {
    pub(super) body: String,
}

impl<T: DeserializeOwned + Send> FromRequestParts<App> for Named<T> {
    type Rejection = Error;

    async fn from_request_parts(parts: &mut Parts, app: &App) -> Result<Self, Error> {
        let Path(named) = Path::from_request_parts(parts, app).await?;
        Ok(Self(named))
    }
}

type Done = Result<StatusCode, Error>;
type SetCookie = [(HeaderName, String); 1];

/// What the server tells of itself: to anyone, how to sign in and the build of the page it
/// serves; to a holder of a sign-in, what connecting a machine to it takes; to an admin,
/// also what decides roles.
#[derive(Serialize)]
struct About {
    sign_in: Methods,
    build: Build,
    #[serde(flatten)]
    held: Option<Held>,
}

#[derive(Serialize)]
struct Methods {
    oidc: bool,
    password: bool,
}

#[derive(Serialize)]
struct Held {
    version: &'static str,
    /// The configured URL or a concrete listener, if either is known.
    public_url: Option<String>,
    /// The platforms it has a daemon for.
    daemons: Vec<Platform>,
    #[serde(flatten)]
    administered: Option<Administered>,
}

#[derive(Serialize)]
struct Administered {
    /// Whether each OIDC sign-in gives its account the role the provider claims, over any
    /// an admin gave it.
    roles_follow_oidc: bool,
}

async fn server(State(app): State<App>, signed_in: Option<SignedIn>) -> Json<About> {
    let oidc = app.oidc.as_ref();
    let held = signed_in.map(|SignedIn(caller)| Held {
        version: env!("CARGO_PKG_VERSION"),
        public_url: app.public_url.advertised().map(ToString::to_string),
        daemons: app.daemons.platforms().collect(),
        administered: caller.admin().ok().map(|_| Administered {
            roles_follow_oidc: oidc.is_some_and(|oidc| oidc.decides_roles()),
        }),
    });
    Json(About {
        sign_in: Methods {
            oidc: oidc.is_some(),
            password: app.accounts.offers_passwords(),
        },
        build: app.web.build(),
        held,
    })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Credentials {
    /// Any text: one that names no account is refused as a wrong password is.
    name: String,
    password: Password,
}

#[derive(Serialize)]
struct SignedInAs {
    /// What a client that keeps no cookies sends as `Authorization: Bearer`.
    token: String,
    account: AccountRecord,
}

async fn sign_in(
    State(app): State<App>,
    Body(credentials): Body<Credentials>,
) -> Result<(SetCookie, Json<SignedInAs>), Error> {
    let Credentials { name, password } = credentials;
    let (token, account) = app.accounts.sign_in(&name, password).await?;
    tracing::Span::current().record("account", account.name.as_str());
    let cookie = [(
        SET_COOKIE,
        Cookie::SignIn.set(&app.public_url, Some(&token)),
    )];
    let (token, account) = (token.reveal(), account.record());
    Ok((cookie, Json(SignedInAs { token, account })))
}

async fn sign_out(
    State(app): State<App>,
    SignedIn(caller): SignedIn,
) -> Result<(StatusCode, SetCookie), Error> {
    let ended = app.accounts.sign_out(caller.leave(), caller.sign_in);
    ended.await?;
    let cookie = [(SET_COOKIE, Cookie::SignIn.set(&app.public_url, None))];
    Ok((StatusCode::NO_CONTENT, cookie))
}

async fn own_account(SignedIn(caller): SignedIn) -> Json<AccountRecord> {
    Json(caller.account.record())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PasswordChange {
    current: Password,
    password: Password,
}

async fn change_password(
    State(app): State<App>,
    SignedIn(caller): SignedIn,
    Body(change): Body<PasswordChange>,
) -> Done {
    let PasswordChange { current, password } = change;
    let changed = app.accounts.change_password(&caller, current, password);
    changed.await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn sign_ins(
    State(app): State<App>,
    SignedIn(caller): SignedIn,
) -> Result<Json<Vec<SignIn>>, Error> {
    Ok(Json(app.accounts.sign_ins(&caller, Utc::now()).await?))
}

async fn end_sign_in(
    State(app): State<App>,
    SignedIn(caller): SignedIn,
    Named(sign_in): Named<SignInId>,
) -> Done {
    app.accounts.sign_out(caller.leave(), sign_in).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn accounts(
    State(app): State<App>,
    Admin(_): Admin,
) -> Result<Json<Vec<AccountRecord>>, Error> {
    let accounts = app.accounts.list().await?;
    Ok(Json(accounts.iter().map(Account::record).collect()))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NewAccount {
    name: AccountName,
    role: Role,
    /// Left out, the account has no local password until an admin sets one.
    password: Option<Password>,
}

async fn create_account(
    State(app): State<App>,
    Admin(leave): Admin,
    Body(new): Body<NewAccount>,
) -> Result<(StatusCode, Json<AccountRecord>), Error> {
    let created = app.accounts.create(leave, new.name, new.role, new.password);
    Ok((StatusCode::CREATED, Json(created.await?.record())))
}

async fn delete_account(
    State(app): State<App>,
    Admin(leave): Admin,
    Named(name): Named<AccountName>,
) -> Done {
    app.delete_account(leave, name).await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NewRole {
    role: Role,
}

async fn set_role(
    State(app): State<App>,
    Admin(leave): Admin,
    Named(name): Named<AccountName>,
    Body(new): Body<NewRole>,
) -> Result<Json<AccountRecord>, Error> {
    let account = app.accounts.set_role(leave, name, new.role).await?;
    Ok(Json(account.record()))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NewPassword {
    password: Password,
}

async fn set_password(
    State(app): State<App>,
    Admin(leave): Admin,
    Named(name): Named<AccountName>,
    Body(new): Body<NewPassword>,
) -> Done {
    app.accounts.set_password(leave, name, new.password).await?;
    Ok(StatusCode::NO_CONTENT)
}
