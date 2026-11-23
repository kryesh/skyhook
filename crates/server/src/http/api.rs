//! The management API under `/api/v1`: JSON in, JSON out.

use axum::{
    Json, Router,
    extract::{FromRequest, FromRequestParts, Path, Request, State},
    http::{
        HeaderName, HeaderValue, StatusCode,
        header::{CACHE_CONTROL, SET_COOKIE},
        request::Parts,
    },
    middleware::{self, Next},
    response::Response,
    routing::{delete, get, post, put},
};
use chrono::Utc;
use serde::{Deserialize, Serialize, de::DeserializeOwned};

use super::{
    App,
    auth::{Admin, Cookie, SignedIn},
};
use crate::{
    Error,
    account::{Account, AccountName, Password, Role, SignIn, SignInId},
};

mod config;
mod peers;
mod sessions;
mod skills;

pub(super) fn routes() -> Router<App> {
    Router::new()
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

/// A configuration row's new text, YAML, or an instruction text.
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
    account: Account,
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
    let token = token.reveal();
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

async fn own_account(SignedIn(caller): SignedIn) -> Json<Account> {
    Json(caller.account)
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

async fn accounts(State(app): State<App>, Admin(_): Admin) -> Result<Json<Vec<Account>>, Error> {
    Ok(Json(app.accounts.list().await?))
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
) -> Result<(StatusCode, Json<Account>), Error> {
    let created = app.accounts.create(leave, new.name, new.role, new.password);
    Ok((StatusCode::CREATED, Json(created.await?)))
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
) -> Result<Json<Account>, Error> {
    Ok(Json(app.accounts.set_role(leave, name, new.role).await?))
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
