//! What a front end asks of the sessions a launch keeps.
use crate::display::local::{Kept, Sessions};
use crate::session::SessionStore;
use skyhook_display::{Draft, List, Machines, Stats, StatsList};
use skyhook_display::{Perform, Refusal};

/// Every session the host keeps, as the product that created it sees it: one whose
/// summary cannot be read, or that its product could not open as its own, is left out.
impl Perform<Sessions> for List {
    async fn perform(self, on: &Sessions) -> Result<Self::Reply, Refusal> {
        let kept = on.host().kept(None).await?;
        let rows = SessionStore::read_each(kept, |kept| on.row(kept)).await;
        Ok(rows.into_iter().flatten().collect())
    }
}

impl Perform<Sessions> for Stats {
    async fn perform(self, on: &Sessions) -> Result<Self::Reply, Refusal> {
        let Kept {
            product, schema, ..
        } = on.kept(self.session).await?;
        let sessions = on.host().sessions();
        Ok(SessionStore::stats(sessions, self.session, &product, schema).await?)
    }
}

/// The accounting of every session the host keeps whose journal can be read.
impl Perform<Sessions> for StatsList {
    async fn perform(self, on: &Sessions) -> Result<Self::Reply, Refusal> {
        let kept = on.host().kept(None).await?;
        let read = async |kept: Kept| {
            let (sessions, product) = (on.host().sessions(), &kept.product);
            let read = SessionStore::stats(sessions, kept.session, product, kept.schema);
            read.await.ok()
        };
        let stats = SessionStore::read_each(kept, read).await;
        Ok(stats.into_iter().flatten().collect())
    }
}

impl Perform<Sessions> for Machines {
    async fn perform(self, on: &Sessions) -> Result<Self::Reply, Refusal> {
        on.host().machines().await
    }
}

/// The catalog of the launch the draft's opening would be prepared, from what its host
/// would launch it from now.
impl Perform<Sessions> for Draft {
    async fn perform(self, on: &Sessions) -> Result<Self::Reply, Refusal> {
        let Self {
            product,
            place,
            attendance,
            blocked,
        } = self;
        on.offers(&product, place)?;
        let startup = on.host().startup(&product, place).await?;
        let launch = startup.new_session(attendance, &blocked)?;
        Ok(crate::display::draft(&launch, place))
    }
}
