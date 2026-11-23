//! The management API's part for configuration: the system's layer and the caller's own,
//! of the shared configuration and of each hosted product's settings, read as they were
//! written and changed one row at a time; and the login of a provider entry that signs
//! in, beside it: begun, read, checked and signed out.

use axum::{
    Json, Router,
    extract::{FromRequestParts, State},
    http::{StatusCode, request::Parts},
    routing::{get, post, put},
};
use serde::Deserialize;
use skyhook_display::{
    Checked, DeviceCode, ProviderLogin, Settle, identity::HostName, provider::model::ProviderName,
};

use super::{App, Body, Done, Named as Path, SignedIn, Text};
use crate::{
    Error,
    account::{Asker, Caller, Leave},
    config::{Change, Listed, Name, Named, Row},
    layer::Layer,
    logins::Defined,
};

pub(super) fn routes() -> Router<App> {
    let rows = || {
        let put_row = |State(app), SignedIn(caller), at, Body(Text { body })| {
            change(app, caller, at, Change::Put(body))
        };
        let delete_row = |State(app), SignedIn(caller), at| change(app, caller, at, Change::Delete);
        put(put_row).delete(delete_row)
    };
    Router::new()
        .route("/config/{layer}", get(read))
        .route("/config/{layer}/{key}", rows())
        .route("/config/{layer}/{section}/{name}", rows())
        .route(
            "/config/{layer}/providers/{provider}/login",
            get(login).post(log_in).delete(log_out),
        )
        .route(
            "/config/{layer}/providers/{provider}/login/check",
            post(check),
        )
        .route("/products/{product}/{layer}", get(read))
        .route("/products/{product}/{layer}/{key}", rows())
        .route("/products/{product}/{layer}/{section}/{name}", rows())
}

#[derive(Deserialize)]
struct Address {
    product: Option<HostName>,
    layer: Layer,
    key: Option<Name>,
    section: Option<Name>,
    name: Option<Name>,
}

impl Address {
    fn document(&self) -> Named {
        match &self.product {
            Some(product) => Named::Product(product.clone()),
            None => Named::Config,
        }
    }
}

struct Of(Layer, Named);

struct At(Layer, Named, Row);

impl FromRequestParts<App> for Of {
    type Rejection = Error;

    async fn from_request_parts(parts: &mut Parts, app: &App) -> Result<Self, Error> {
        let Path(address) = Path::<Address>::from_request_parts(parts, app).await?;
        Ok(Self(address.layer, address.document()))
    }
}

impl FromRequestParts<App> for At {
    type Rejection = Error;

    async fn from_request_parts(parts: &mut Parts, app: &App) -> Result<Self, Error> {
        let Path(address) = Path::<Address>::from_request_parts(parts, app).await?;
        let document = address.document();
        let row = match address {
            Address {
                key: Some(key),
                section: None,
                name: None,
                ..
            } => Row::Value { key },
            Address {
                key: None,
                section: Some(section),
                name: Some(name),
                ..
            } => Row::Entry { section, name },
            _ => return Err(Error::NoEntry),
        };
        Ok(Self(address.layer, document, row))
    }
}

async fn read(
    State(app): State<App>,
    SignedIn(caller): SignedIn,
    Of(layer, document): Of,
) -> Result<Json<Listed>, Error> {
    Ok(Json(app.configs.read(&caller, layer, document).await?))
}

async fn change(app: App, caller: Caller, At(layer, document, row): At, change: Change) -> Done {
    let leave = caller.leave_in(layer)?;
    app.configs
        .change(leave, layer, document, row, change)
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
struct Provider {
    layer: Layer,
    provider: ProviderName,
}

async fn defined(
    app: &App,
    caller: &Caller,
    Provider { layer, provider }: Provider,
) -> Result<(Leave, Defined), Error> {
    let leave = caller.leave_in(layer)?;
    let defined = app.configs.provider(caller.account.id, layer, &provider);
    let defined = defined.await?.filter(|defined| defined.layer == layer);
    Ok((leave, defined.ok_or(Error::NoProvider(provider))?))
}

/// Begin signing the entry in with the device flow: where to enter the code, the code,
/// and which sign-in it is. The server keeps the login once the code is entered, if the
/// caller still may change the layer then.
async fn log_in(
    State(app): State<App>,
    SignedIn(caller): SignedIn,
    Path(entry): Path<Provider>,
) -> Result<Json<DeviceCode>, Error> {
    let (leave, defined) = defined(&app, &caller, entry).await?;
    Ok(Json(
        app.logins.log_in(defined, Asker::Signed(leave)).await?,
    ))
}

/// The entry's login as the server keeps it, and its sign-in under way or the last one's
/// failure; only an admin reads the system's.
async fn login(
    State(app): State<App>,
    SignedIn(caller): SignedIn,
    Path(entry): Path<Provider>,
) -> Result<Json<ProviderLogin>, Error> {
    let (_, defined) = defined(&app, &caller, entry).await?;
    Ok(Json(app.logins.state(defined, Settle::Now).await?))
}

/// Sign the entry out: its kept login is forgotten, and its sign-in under way ends.
async fn log_out(
    State(app): State<App>,
    SignedIn(caller): SignedIn,
    Path(entry): Path<Provider>,
) -> Done {
    let (leave, defined) = defined(&app, &caller, entry).await?;
    app.logins.log_out(leave, defined).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// Present the entry's kept login to its service, in a request that spends no quota:
/// what the service made of it.
async fn check(
    State(app): State<App>,
    SignedIn(caller): SignedIn,
    Path(entry): Path<Provider>,
) -> Result<Json<Checked>, Error> {
    let (_, defined) = defined(&app, &caller, entry).await?;
    Ok(Json(app.logins.check(defined).await?))
}
