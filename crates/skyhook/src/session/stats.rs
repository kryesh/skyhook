//! Read a session's accounting from one snapshot, without taking its writer lock.

use super::{SessionError, db};
use skyhook_display::identity::SessionId;
use skyhook_display::session::stats::SessionStats;

impl super::SessionStore {
    /// Summarise a session `host` made, of `schema`, without taking its lock; a live
    /// owner may keep writing.
    pub async fn stats(
        root: &std::path::Path,
        id: SessionId,
        host: &skyhook_display::identity::HostName,
        schema: super::Schema,
    ) -> Result<SessionStats, SessionError> {
        Self::read_only(root, id, host, schema, move |db| db::stats::read(db, id)).await
    }
}
