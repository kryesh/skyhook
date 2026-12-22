//! What a front end asks of the sessions a launch keeps.
use crate::display::local::{Aside, Kept, Sessions};
use crate::remote::Sessionless;
use crate::session::SessionStore;
use skyhook_base::files::{Beginning, DirectoryNames};
use skyhook_display::{
    Directories, Draft, ForgetWorkspace, List, Place, SaveWorkspace, SetSidebar, Sidebar, Stats,
    StatsList,
};
use skyhook_display::{Perform, Refusal};
use skyhook_worker::op::Subdirectories;

/// A page of the sessions the host keeps, from its index where it keeps one; else of
/// every one as the product that created it sees it, one whose summary cannot be read, or
/// that its product could not open as its own, left out.
impl Perform<Sessions> for List {
    async fn perform(self, on: &Sessions) -> Result<Self::Reply, Refusal> {
        if let Some(page) = on.host().page(&self.query) {
            return page.await;
        }
        // A session filter narrows rows, not the totals on a counted page.
        let one = if self.query.counts() {
            None
        } else {
            self.query.filter.session
        };
        let kept = on.host().kept(one).await?;
        let prompts = self.query.search.is_some();
        let rows = SessionStore::read_each(kept, |kept| on.row(kept, prompts)).await;
        Ok(self.query.page(rows.into_iter().flatten()))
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

/// The totals of every session the host keeps whose journal can be read.
impl Perform<Sessions> for StatsList {
    async fn perform(self, on: &Sessions) -> Result<Self::Reply, Refusal> {
        let kept = on.host().kept(None).await?;
        let read = async |kept: Kept| {
            let (sessions, product) = (on.host().sessions(), &kept.product);
            let read = SessionStore::stats_row(sessions, kept.session, product, kept.schema);
            read.await.ok()
        };
        let stats = SessionStore::read_each(kept, read).await;
        Ok(stats.into_iter().flatten().collect())
    }
}

impl Perform<Sessions> for Sidebar {
    async fn perform(self, on: &Sessions) -> Result<Self::Reply, Refusal> {
        on.host().sidebar().await
    }
}

impl Perform<Sessions> for SetSidebar {
    async fn perform(self, on: &Sessions) -> Result<Self::Reply, Refusal> {
        on.host().set_sidebar(self.0).await
    }
}

impl Perform<Sessions> for SaveWorkspace {
    async fn perform(self, on: &Sessions) -> Result<Self::Reply, Refusal> {
        on.host().save_workspace(self).await
    }
}

impl Perform<Sessions> for ForgetWorkspace {
    async fn perform(self, on: &Sessions) -> Result<Self::Reply, Refusal> {
        on.host().forget_workspace(self).await
    }
}

/// Read on a [sessionless](Sessions::sessionless) connection to the directory, given up
/// past [`SESSIONLESS`](crate::display::local::SESSIONLESS), answering none of the names
/// and that more may match: what was not read is not told as nothing.
impl Perform<Sessions> for Directories {
    async fn perform(self, on: &Sessions) -> Result<Self::Reply, Refusal> {
        let Self {
            product,
            machine,
            dir,
            beginning,
        } = self;
        let listed = tokio::time::timeout(crate::display::local::SESSIONLESS, async {
            let place = Place::Machine {
                machine,
                workspace: dir,
            };
            let connection = on.sessionless(&product, &place).await?;
            let listed = match connection {
                Ok(connection) => directories(&connection, beginning).await,
                Err(_) => None,
            };
            Ok(listed.unwrap_or_default())
        });
        listed.await.unwrap_or_else(|_| {
            Ok(DirectoryNames {
                names: Vec::new(),
                more: true,
            })
        })
    }
}

/// The directories of the one `connection` serves that `beginning` matches, as the
/// machine answers them: none where the directory cannot be listed.
async fn directories(connection: &Sessionless, beginning: Beginning) -> Option<DirectoryNames> {
    let dir = connection.facts().authorization_root.clone();
    let running = connection.run(Subdirectories { dir, beginning }).ok()?;
    running.end().await.ok()?.ok()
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
        on.offers(&product, place.kind())?;
        let startup = on.host().startup(&product, &place, Aside(on)).await?;
        let launch = startup.new_session(attendance, &blocked)?;
        Ok(crate::display::draft(&launch, place.kind()).await)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::remote::tests::ServingConnector;
    use crate::tests::bounded;

    /// A completion is one call on the machine, which answers it.
    #[tokio::test]
    async fn a_completion_is_answered_by_the_machine_in_one_call() {
        let dir = tempfile::tempdir().unwrap();
        for name in ["alpha", "beta"] {
            std::fs::create_dir(dir.path().join(name)).unwrap();
        }
        let connector = ServingConnector::serving(dir.path());
        let connection = bounded(Sessionless::open(&*connector)).await.unwrap();
        let beginning = Beginning("a".to_owned());
        let names = bounded(directories(&connection, beginning)).await;
        let alpha = DirectoryNames {
            names: vec!["alpha".to_owned()],
            more: false,
        };
        assert_eq!(names, Some(alpha));
        assert_eq!(connector.served(), ["Subdirectories"]);
    }
}
