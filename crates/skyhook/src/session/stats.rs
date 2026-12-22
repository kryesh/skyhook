//! Read a session's accounting from one snapshot, without taking its writer lock.

use super::{SessionError, db};
use skyhook_display::identity::{HostName, SessionId};
use skyhook_display::session::stats::{SessionStats, StatsRow};

impl super::SessionStore {
    /// Summarise a session `host` made, of `schema`, without taking its lock; a live
    /// owner may keep writing.
    pub async fn stats(
        root: &std::path::Path,
        id: SessionId,
        host: &HostName,
        schema: super::Schema,
    ) -> Result<SessionStats, SessionError> {
        Self::read_only(root, id, host, schema, move |db| db::stats::read(db, id)).await
    }

    /// The totals and prompt preview without the breakdowns in [`Self::stats`].
    /// All supported formats share these fields, so a listing needs no upgrade.
    pub async fn stats_row(
        root: &std::path::Path,
        id: SessionId,
        host: &HostName,
        schema: super::Schema,
    ) -> Result<StatsRow, SessionError> {
        let product = host.clone();
        Self::probe(root, id, host, schema, move |db, _| {
            db::stats::listing(db, id, product)
        })
        .await
    }
}
