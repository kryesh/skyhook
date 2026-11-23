//! The management API's part for links: enrolment tokens, machines and who is granted
//! the system's, and clients.

use axum::{
    Json, Router,
    extract::State,
    http::StatusCode,
    routing::{delete, get, patch, post, put},
};
use serde::Serialize;

use super::{Admin, App, Body, Done, Named, SignedIn};
use crate::{
    Error,
    account::{AccountName, Caller, Leave},
    link::{Client, Enrols, Machine, MachineSettings, PeerId, Role, Whose},
};

pub(super) fn routes() -> Router<App> {
    let own =
        |State(app), SignedIn(caller)| rotate(app, caller.leave(), Enrols::Account(Whose::Own));
    let named = |State(app), Admin(leave), Named(name)| {
        rotate(app, leave, Enrols::Account(Whose::Named(name)))
    };
    let machines_token = |State(app), Admin(leave)| rotate(app, leave, Enrols::System);
    let revoking =
        |kind| move |State(app), SignedIn(caller), Named(peer)| revoke(app, caller, kind, peer);
    let deleting = |kind| {
        move |State(app), SignedIn(caller), Named(peer)| delete_peer(app, caller, kind, peer)
    };
    Router::new()
        .route("/account/enrolment-token", post(own))
        .route("/accounts/{name}/enrolment-token", post(named))
        .route("/machines/enrolment-token", post(machines_token))
        .route("/machines", get(machines))
        .route("/machines/{id}/revoke", post(revoking(Role::Machine)))
        .route(
            "/machines/{id}",
            patch(set_machine).delete(deleting(Role::Machine)),
        )
        .route("/machines/{id}/grants", get(grants))
        .route(
            "/machines/{id}/grants/{account}",
            put(grant).delete(withdraw),
        )
        .route("/clients", get(clients))
        .route("/clients/{id}/revoke", post(revoking(Role::Client)))
        .route("/clients/{id}", delete(deleting(Role::Client)))
}

/// An enrolment token, shown the one time it can be.
#[derive(Serialize)]
struct Rotated {
    token: String,
}

async fn rotate(app: App, leave: Leave, enrols: Enrols) -> Result<Json<Rotated>, Error> {
    let token = app.links.rotate(leave, enrols).await?.reveal();
    Ok(Json(Rotated { token }))
}

async fn machines(
    State(app): State<App>,
    SignedIn(caller): SignedIn,
) -> Result<Json<Vec<Machine>>, Error> {
    Ok(Json(app.links.machines(&caller.account).await?))
}

async fn set_machine(
    State(app): State<App>,
    SignedIn(caller): SignedIn,
    Named(machine): Named<PeerId>,
    Body(settings): Body<MachineSettings>,
) -> Done {
    app.links.set(caller.leave(), machine, settings).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn revoke(app: App, caller: Caller, kind: Role, peer: PeerId) -> Done {
    let (links, leave) = (app.links.clone(), caller.leave());
    app.closing(async move { links.revoke(leave, kind, peer).await })
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn delete_peer(app: App, caller: Caller, kind: Role, peer: PeerId) -> Done {
    let (links, leave) = (app.links.clone(), caller.leave());
    app.closing(async move { links.delete(leave, kind, peer).await })
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn grants(
    State(app): State<App>,
    Admin(_): Admin,
    Named(machine): Named<PeerId>,
) -> Result<Json<Vec<AccountName>>, Error> {
    Ok(Json(app.links.grants(machine).await?))
}

async fn grant(
    State(app): State<App>,
    Admin(leave): Admin,
    Named((machine, account)): Named<(PeerId, AccountName)>,
) -> Done {
    app.links.grant(leave, machine, account).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn withdraw(
    State(app): State<App>,
    Admin(leave): Admin,
    Named((machine, account)): Named<(PeerId, AccountName)>,
) -> Done {
    let links = app.links.clone();
    app.closing(async move { links.withdraw(leave, machine, account).await })
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn clients(
    State(app): State<App>,
    SignedIn(caller): SignedIn,
) -> Result<Json<Vec<Client>>, Error> {
    Ok(Json(app.links.clients(&caller.account).await?))
}
