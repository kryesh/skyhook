//! The management API's part for an account's sessions.

use axum::{Router, extract::State, http::StatusCode, routing::delete};
use skyhook_display::identity::SessionId;

use super::{App, Done, Named, SignedIn};

pub(super) fn routes() -> Router<App> {
    Router::new().route("/sessions/{id}", delete(delete_session))
}

async fn delete_session(
    State(app): State<App>,
    SignedIn(caller): SignedIn,
    Named(session): Named<SessionId>,
) -> Done {
    app.delete_session(&caller, session).await?;
    Ok(StatusCode::NO_CONTENT)
}
