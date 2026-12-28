//! Every product's sessions share the journal's format. A new session is the serialized
//! journal with the product's tables.

use std::path::Path;

use super::{Foreign, SessionError, db};
use crate::db::{Db, DbError, DbResult, OpenMode, Seeding};
use skyhook_display::identity::{HostName, SessionId};
use skyhook_display::product::Presentation;

::schema::journal!();

/// SQLite stores both header fields as big-endian words.
const fn field(i: usize) -> i64 {
    i32::from_be_bytes([IMAGE[i], IMAGE[i + 1], IMAGE[i + 2], IMAGE[i + 3]]) as i64
}

const APPLICATION: i64 = field(68);
const VERSION: i64 = field(60);

/// One product's tables and how its sessions are presented in lists.
#[derive(Clone, Copy, Debug)]
pub struct Schema {
    tables: Tables,
    presentation: Presentation,
}

#[derive(Clone, Copy, Debug)]
enum Tables {
    Journal,
    Product {
        image: ProductImage,
        /// Fills the tables' dictionaries in a new session, and checks them on an open.
        seed: fn(&Db, Seeding) -> DbResult<()>,
    },
}

/// A product's tables over the shared journal.
#[derive(Clone, Copy, Debug)]
pub struct ProductImage {
    family: &'static str,
    ddl: &'static str,
}

impl ProductImage {
    /// `family` identifies these tables for this host. Keep it stable and distinct from
    /// other extensions, even when `ddl`, which creates the tables, changes.
    pub const fn layered(family: &'static str, ddl: &'static str) -> Self {
        Self { family, ddl }
    }
}

impl Schema {
    /// The journal's tables alone, of sessions presented as work.
    pub const JOURNAL: Self = Self {
        tables: Tables::Journal,
        presentation: Presentation::Workbench,
    };

    /// A product's tables from `image`, with the dictionaries `seed` fills and checks,
    /// of sessions presented as work.
    pub const fn extended(image: ProductImage, seed: fn(&Db, Seeding) -> DbResult<()>) -> Self {
        Self {
            tables: Tables::Product { image, seed },
            ..Self::JOURNAL
        }
    }

    /// These tables, of sessions presented as `presentation`.
    pub const fn presented(self, presentation: Presentation) -> Self {
        Self {
            presentation,
            ..self
        }
    }

    pub(crate) fn presentation(&self) -> Presentation {
        self.presentation
    }

    /// The format every product's sessions carry.
    pub fn version(&self) -> u32 {
        VERSION as u32
    }

    pub(super) fn extension(&self) -> Option<&'static str> {
        match self.tables {
            Tables::Journal => None,
            Tables::Product { image, .. } => Some(image.family),
        }
    }

    pub(super) fn create(&self, path: &Path) -> DbResult<Db> {
        let db = Db::create(path, IMAGE, |db| {
            db::initialize(db, Seeding::Fill)?;
            if let Tables::Product { image, seed } = self.tables {
                db.batch(image.ddl)?;
                seed(db, Seeding::Fill)?;
            }
            Ok(())
        })?;
        db::configure_writer(&db)?;
        Ok(db)
    }

    /// Never consult a product's tables before verifying that the session belongs to it and
    /// to this directory.
    pub(super) fn inspect(
        &self,
        db: &Db,
        id: SessionId,
        host: &HostName,
    ) -> Result<(), SessionError> {
        let (application, version) = db.identity()?;
        if application != APPLICATION {
            return Err(SessionError::Unsupported(Foreign::Application(application)));
        }
        if version != VERSION {
            return Err(DbError::Unsupported(version).into());
        }
        let (made, family) = db::origin(db, id)?;
        if made != *host {
            return Err(SessionError::Unsupported(Foreign::Product(made)));
        }
        if family.as_deref() != self.extension().map(str::as_bytes) {
            return Err(SessionError::Unsupported(Foreign::Extension));
        }
        db::initialize(db, Seeding::Check)?;
        if let Tables::Product { seed, .. } = self.tables {
            seed(db, Seeding::Check)?;
        }
        Ok(())
    }

    /// With the session lock held, before starting the writer or any of its readers.
    pub(super) fn open(
        &self,
        path: &Path,
        id: SessionId,
        host: &HostName,
    ) -> Result<Db, SessionError> {
        let db = Db::connect(path, OpenMode::Open)?;
        // Take one snapshot for admission and all dictionaries, not one per table.
        db.execute("BEGIN", Vec::new())?;
        self.inspect(&db, id, host)?;
        db.commit()?;
        db.wal()?;
        db::configure_writer(&db)?;
        Ok(db)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::tests::{TABLES, host, started};
    use crate::session::{ExtensionDb, SessionStore};
    use crate::tests::new_id;

    /// A session opens only with the table family it was made with, whose name is compared
    /// whole, past a NUL.
    #[tokio::test]
    async fn a_session_opens_only_with_its_own_table_family() {
        const NOTES: Schema = Schema::extended(
            ProductImage::layered("fixture\0notes", "CREATE TABLE note(text TEXT) STRICT;"),
            |_, _| Ok(()),
        );
        let root = tempfile::tempdir().unwrap();
        let sessions = root.path();
        let host = host();
        for schema in [Schema::JOURNAL, TABLES, NOTES] {
            let id = new_id();
            let store = SessionStore::create(sessions, id, host.clone(), schema)
                .await
                .unwrap();
            started(&store, sessions).await;
            store.close().await.unwrap();
            drop(store);
            for tried in [Schema::JOURNAL, TABLES, NOTES] {
                let open = SessionStore::open(sessions, id, &host, tried).await;
                let inspect = ExtensionDb::inspect(sessions, id, &host, tried).await;
                for result in [open.map(drop), inspect.map(drop)] {
                    if tried.extension() == schema.extension() {
                        result.unwrap();
                    } else {
                        assert!(matches!(
                            result,
                            Err(SessionError::Unsupported(Foreign::Extension))
                        ));
                    }
                }
            }
        }
    }
}
