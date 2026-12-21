//! The management API's part for an account's sessions.

use axum::{
    Json, Router,
    extract::State,
    http::StatusCode,
    routing::{delete, get},
};
use skyhook_display::{ForgetWorkspace, SaveWorkspace, SavedWorkspace, identity::SessionId};

use super::{App, Body, Done, Named, SignedIn};
use crate::Error;

pub(super) fn routes() -> Router<App> {
    Router::new()
        .route("/sessions/{id}", delete(delete_session))
        .route(
            "/workspaces",
            get(workspaces).put(save_workspace).delete(forget_workspace),
        )
}

async fn delete_session(
    State(app): State<App>,
    SignedIn(caller): SignedIn,
    Named(session): Named<SessionId>,
) -> Done {
    app.delete_session(&caller, session).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn workspaces(
    State(app): State<App>,
    SignedIn(caller): SignedIn,
) -> Result<Json<Vec<SavedWorkspace>>, Error> {
    Ok(Json(app.saved_workspaces(caller.account.id).await?))
}

async fn save_workspace(
    State(app): State<App>,
    SignedIn(caller): SignedIn,
    Body(workspace): Body<SaveWorkspace>,
) -> Result<Json<SavedWorkspace>, Error> {
    Ok(Json(app.save_workspace(caller.leave(), workspace).await?))
}

async fn forget_workspace(
    State(app): State<App>,
    SignedIn(caller): SignedIn,
    Body(location): Body<ForgetWorkspace>,
) -> Done {
    app.forget_workspace(caller.leave(), location).await?;
    Ok(StatusCode::NO_CONTENT)
}
