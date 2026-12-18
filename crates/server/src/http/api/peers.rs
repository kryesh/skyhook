//! The management API's part for links: enrolment tokens, machines and who is granted
//! the system's, and clients, each listed as the display connection's records show them.

use axum::{
    Json, Router,
    extract::State,
    http::StatusCode,
    routing::{delete, get, patch, post, put},
};
use serde::Serialize;

use super::{Admin, App, Body, Done, Named, SignedIn};
use skyhook_display::{Client, Machine};

use crate::{
    Error,
    account::{AccountName, Caller, Leave},
    link::{Enrols, MachineSettings, Owner, PeerId, Role, Whose},
};

pub(super) fn routes() -> Router<App> {
    let own =
        |State(app), SignedIn(caller)| rotate(app, caller.leave(), Enrols::Account(Whose::Own));
    let named = |State(app), Admin(leave), Named(name)| {
        rotate(app, leave, Enrols::Account(Whose::Named(name)))
    };
    let machines_token = |State(app), Admin(leave)| rotate(app, leave, Enrols::System);
    let read_own = |State(app), SignedIn(caller)| read(app, Owner::Account(caller.account.id));
    let read_machines = |State(app), Admin(_)| read(app, Owner::System);
    let revoking =
        |kind| move |State(app), SignedIn(caller), Named(peer)| revoke(app, caller, kind, peer);
    let deleting = |kind| {
        move |State(app), SignedIn(caller), Named(peer)| delete_peer(app, caller, kind, peer)
    };
    Router::new()
        .route("/account/enrolment-token", get(read_own).post(own))
        .route("/accounts/{name}/enrolment-token", post(named))
        .route(
            "/machines/enrolment-token",
            get(read_machines).post(machines_token),
        )
        .route("/machines", get(machines))
        .route("/machines/{id}/revoke", post(revoking(Role::Machine)))
        .route(
            "/machines/{id}",
            patch(set_machine).delete(deleting(Role::Machine)),
        )
        .route(
            "/machines/{id}/grants/{account}",
            put(grant).delete(withdraw),
        )
        .route("/clients", get(clients))
        .route("/clients/{id}/revoke", post(revoking(Role::Client)))
        .route("/clients/{id}", delete(deleting(Role::Client)))
}

#[derive(Serialize)]
struct EnrolmentToken {
    token: String,
}

async fn rotate(app: App, leave: Leave, enrols: Enrols) -> Result<Json<EnrolmentToken>, Error> {
    let token = app.links.rotate(leave, enrols).await?.reveal();
    Ok(Json(EnrolmentToken { token }))
}

async fn read(app: App, owner: Owner) -> Result<Json<EnrolmentToken>, Error> {
    let token = app.links.token(owner).await?.reveal();
    Ok(Json(EnrolmentToken { token }))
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
