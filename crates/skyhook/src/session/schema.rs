//! Every product shares the journal's format sequence. A fresh session starts at the
//! tip, from the serialized journal and the product's current DDL.

use std::path::Path;

use super::{Foreign, SessionError, db};
use crate::db::{Db, DbError, DbResult, OpenMode, Seeding};
use skyhook_display::identity::{HostName, SessionId};
use skyhook_display::product::Presentation;

// The in-memory database serializes in rollback mode. Set SQLite's write and read
// versions to WAL in the image, so enabling WAL need not journal and sync a change
// to page one of every new database. Db::create still checks the mode on disk.
const IMAGE: &[u8] = &{
    let mut image = *::schema::image!();
    image[18] = 2;
    image[19] = 2;
    image
};

/// SQLite stores both header fields as big-endian words.
const fn field(i: usize) -> i64 {
    i32::from_be_bytes([IMAGE[i], IMAGE[i + 1], IMAGE[i + 2], IMAGE[i + 3]]) as i64
}

const APPLICATION: i64 = field(68);
pub(super) const BASELINE: i64 = 2;
const VERSION: i64 = field(60);

type Migration = fn(&Db) -> DbResult<()>;

/// One slot for every step after the baseline. `None` for a product-only change.
/// Each owner converts its rows, dictionaries, projections, triggers and persistent
/// views as part of the step that changes them.
const JOURNAL: [Option<Migration>; (VERSION - BASELINE) as usize] = [];

/// One product's tables and how its sessions are presented in lists.
#[derive(Clone, Copy, Debug)]
pub struct Schema {
    journal: &'static [Option<Migration>],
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
    migrations: &'static [(i64, Migration)],
}

impl ProductImage {
    /// `family` identifies these tables for this host across all formats. Keep it
    /// stable and distinct from other extensions, even when `ddl` changes.
    /// `ddl` creates the current tables. For each supported upgrade that changes them, supply
    /// its destination version and the conversion to run after that step's journal
    /// changes, inside the same transaction. Omit unaffected versions.
    ///
    /// Panics if a destination is repeated or is not a step in the shared history.
    pub const fn layered(
        family: &'static str,
        ddl: &'static str,
        migrations: &'static [(i64, Migration)],
    ) -> Self {
        Self {
            family,
            ddl,
            migrations,
        }
        .checked(Schema::JOURNAL.latest())
    }

    const fn checked(self, latest: i64) -> Self {
        let mut pending = self.migrations;
        while let [(to, _), rest @ ..] = pending {
            assert!(
                BASELINE < *to && *to <= latest,
                "invalid product migration destination"
            );
            let mut others = rest;
            while let [(other, _), tail @ ..] = others {
                assert!(*other != *to, "duplicate product migration destination");
                others = tail;
            }
            pending = rest;
        }
        self
    }
}

/// A snapshot of a supported session. Before upgrade only list/search may read it.
#[derive(Clone, Copy)]
pub(super) enum Format {
    Current,
    Earlier(i64),
}

impl Format {
    pub(super) fn current(self) -> DbResult<()> {
        match self {
            Self::Current => Ok(()),
            Self::Earlier(version) => Err(DbError::Unsupported(version)),
        }
    }
}

impl Schema {
    /// The journal's tables alone, of sessions presented as work.
    pub const JOURNAL: Self = Self {
        journal: &JOURNAL,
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
        self.latest() as u32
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

    fn check(&self, db: &Db) -> DbResult<()> {
        db::initialize(db, Seeding::Check)?;
        if let Tables::Product { seed, .. } = self.tables {
            seed(db, Seeding::Check)?;
        }
        Ok(())
    }

    pub(super) const fn latest(&self) -> i64 {
        BASELINE + self.journal.len() as i64
    }

    /// The singleton and header are stable across upgrades. Never consult a product's
    /// tables before verifying that the session belongs to it and to this directory.
    fn admit(&self, db: &Db, id: SessionId, host: &HostName) -> Result<i64, SessionError> {
        let (application, version) = db.identity()?;
        if application != APPLICATION {
            return Err(SessionError::Unsupported(Foreign::Application(application)));
        }
        if !(BASELINE..=self.latest()).contains(&version) {
            return Err(DbError::Unsupported(version).into());
        }
        let (made, family) = db::origin(db, id)?;
        if made != *host {
            return Err(SessionError::Unsupported(Foreign::Product(made)));
        }
        if family.as_deref() != self.extension().map(str::as_bytes) {
            return Err(SessionError::Unsupported(Foreign::Extension));
        }
        Ok(version)
    }

    pub(super) fn inspect(
        &self,
        db: &Db,
        id: SessionId,
        host: &HostName,
    ) -> Result<Format, SessionError> {
        let version = self.admit(db, id, host)?;
        if version == self.latest() {
            self.check(db)?;
            Ok(Format::Current)
        } else {
            Ok(Format::Earlier(version))
        }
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
        let format = self.inspect(&db, id, host)?;
        db.commit()?;
        db.wal()?;
        if let Format::Earlier(_) = format {
            db.migrate(|| self.upgrade(&db, id, host))?;
        }
        db::configure_writer(&db)?;
        Ok(db)
    }

    /// Choose the remaining steps again under SQLite's write lock. All steps and
    /// the one header update commit together, after destination validation.
    fn upgrade(&self, db: &Db, id: SessionId, host: &HostName) -> Result<(), SessionError> {
        let Format::Earlier(from) = self.inspect(db, id, host)? else {
            return Ok(());
        };
        let latest = self.latest();
        let pending = &self.journal[(from - BASELINE) as usize..];
        for (to, common) in (from + 1..=latest).zip(pending) {
            if let Some(change) = common {
                change(db)?;
            }
            if let Tables::Product { image, .. } = self.tables
                && let Some((_, change)) = image.migrations.iter().find(|(v, _)| *v == to)
            {
                change(db)?;
            }
        }
        self.admit(db, id, host)?;
        self.check(db)?;
        db.batch(&format!("PRAGMA user_version = {latest}"))?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::Dictionaries;
    use crate::session::tests::{TABLES, committed, host, started, text_message};
    use crate::session::{Command, ExtensionDb, SessionStore, store::DATABASE_FILE};
    use crate::tests::new_id;
    use std::assert_matches;

    // In this synthetic history the first product conversion needs the intermediate
    // journal column, and the second step is product-only.
    const STEPS: &[Option<Migration>] = &[
        Some(|db| {
            db.batch(
                "ALTER TABLE agent_state RENAME COLUMN old_mode TO grant_entry;
                 DELETE FROM todo_status WHERE name = 'obsolete'",
            )
        }),
        None,
        Some(|db| db.batch("ALTER TABLE agent_state RENAME COLUMN grant_entry TO granted")),
    ];

    const DESTINATION: i64 = BASELINE + STEPS.len() as i64;

    const PRODUCT: Schema = Schema::extended(
        ProductImage {
            family: "fixture\0notes",
            ddl: "CREATE TABLE priority(name TEXT PRIMARY KEY, rank INTEGER) STRICT;
             CREATE TABLE note(entry INTEGER REFERENCES entry(seq), text TEXT) STRICT;
             CREATE VIEW annotated AS SELECT entry, text FROM note;",
            migrations: &[
                (BASELINE + 1, |db| {
                    db.batch(
                        "DROP VIEW annotated;
                         CREATE TABLE note(entry INTEGER REFERENCES entry(seq), text TEXT) STRICT;
                         INSERT INTO note SELECT grant_entry, text
                           FROM agent_state JOIN old_note USING(agent);
                         DROP TABLE old_note;",
                    )
                }),
                (BASELINE + 2, |db| {
                    db.batch("CREATE VIEW annotated AS SELECT entry, text FROM note")
                }),
            ],
        }
        .checked(DESTINATION),
        |db, mode| Dictionaries(db, mode).ranked("priority", &skyhook_display::job::JobState::ALL),
    );

    #[test]
    #[should_panic(expected = "duplicate product migration destination")]
    fn duplicate_product_destinations_are_invalid() {
        ProductImage {
            family: "notes",
            ddl: "",
            migrations: &[
                (DESTINATION, |_| Ok(())),
                (BASELINE + 2, |_| Ok(())),
                (DESTINATION, |_| Ok(())),
            ],
        }
        .checked(DESTINATION);
    }

    #[test]
    #[should_panic(expected = "invalid product migration destination")]
    fn the_baseline_is_not_a_product_destination() {
        ProductImage::layered("notes", "", &[(BASELINE, |_| Ok(()))]);
    }

    #[test]
    #[should_panic(expected = "invalid product migration destination")]
    fn a_future_format_is_not_a_product_destination() {
        ProductImage::layered("notes", "", &[(VERSION + 1, |_| Ok(()))]);
    }

    #[tokio::test]
    async fn upgrades_that_change_the_session_identity_roll_back() {
        let root = tempfile::tempdir().unwrap();
        let sessions = root.path();
        let (id, host) = (new_id(), host());
        let store = SessionStore::create(sessions, id, host.clone(), TABLES)
            .await
            .unwrap();
        started(&store, sessions).await;
        store.close().await.unwrap();
        drop(store);
        let path = sessions.join(id.to_string()).join(DATABASE_FILE);
        let raw = || Db::connect(&path, OpenMode::Open).unwrap();
        raw()
            .batch(&format!("PRAGMA user_version = {BASELINE}"))
            .unwrap();

        // Each change preserves the foreign keys and every dictionary.
        let reject = async |journal: &'static [Option<Migration>]| {
            let schema = Schema { journal, ..TABLES };
            let failed = SessionStore::open(sessions, id, &host, schema)
                .await
                .err()
                .unwrap();
            assert_eq!(schema.admit(&raw(), id, &host).unwrap(), BASELINE);
            failed
        };
        assert_matches!(
            reject(&[Some(|db| db.batch("PRAGMA application_id = 1"))]).await,
            SessionError::Unsupported(Foreign::Application(1))
        );
        assert_matches!(
            reject(&[Some(
                |db| db.batch("UPDATE session SET public_id = zeroblob(16)")
            )])
            .await,
            SessionError::Database(DbError::Corrupt(_))
        );
        assert_matches!(
            reject(&[Some(
                |db| db.batch("UPDATE session SET host = host || char(0) || 'other'")
            )])
            .await,
            SessionError::Unsupported(Foreign::Product(_))
        );
        assert_matches!(
            reject(&[Some(|db| db.batch(
                "UPDATE session SET extension = extension || char(0) || 'other'"
            ))])
            .await,
            SessionError::Unsupported(Foreign::Extension)
        );
    }

    #[tokio::test]
    async fn discovery_preflight_and_open_upgrade_each_journal_once() {
        let root = tempfile::tempdir().unwrap();
        let sessions = root.path();
        let host = host();
        for current in [
            Schema::JOURNAL,
            Schema::JOURNAL.presented(Presentation::Chat),
            PRODUCT,
        ] {
            let id = new_id();
            let store = SessionStore::create(sessions, id, host.clone(), current)
                .await
                .unwrap();
            let agent = started(&store, sessions).await;
            store
                .append(agent.clone(), committed(text_message("first")))
                .await
                .unwrap();
            store.close().await.unwrap();
            let records = store.records();
            drop(store);

            let schema = Schema {
                journal: STEPS,
                ..current
            };
            let path = sessions.join(id.to_string()).join(DATABASE_FILE);
            let raw = || Db::connect(&path, OpenMode::Open).unwrap();
            // TABLES is wrong for every case: even the notes family's name
            // differs from its name only after a NUL.
            let reject_wrong_plans = async |version| {
                let wrong: &[Schema] = if schema.extension().is_some() {
                    &[Schema::JOURNAL, TABLES]
                } else {
                    &[TABLES]
                };
                for &plan in wrong {
                    let plan = Schema {
                        journal: STEPS,
                        ..plan
                    };
                    assert!(matches!(
                        SessionStore::open(sessions, id, &host, plan).await,
                        Err(SessionError::Unsupported(Foreign::Extension))
                    ));
                    assert_eq!(raw().identity().unwrap(), (APPLICATION, version));
                }
            };
            let db = raw();
            // Chat starts partway through: replaying the first step would fail.
            let source = if schema.presentation() == Presentation::Chat {
                db.batch("ALTER TABLE agent_state RENAME COLUMN granted TO grant_entry")
                    .unwrap();
                BASELINE + 1
            } else {
                db.batch(
                    "ALTER TABLE agent_state RENAME COLUMN granted TO old_mode;
                     INSERT INTO todo_status VALUES ('obsolete');",
                )
                .unwrap();
                BASELINE
            };
            db.batch(&format!("PRAGMA user_version = {source}"))
                .unwrap();
            if schema.extension().is_some() {
                db.batch(
                    "DROP VIEW annotated;
                     DROP TABLE note;
                     CREATE TABLE old_note(agent INTEGER REFERENCES agent(id), text TEXT) STRICT;
                     INSERT INTO old_note SELECT id, 'kept' FROM agent;
                     CREATE VIEW annotated AS SELECT text FROM old_note;
                     UPDATE priority SET rank = rank + 1;",
                )
                .unwrap();
            }
            drop(db);

            // In particular, applying only the common steps would leave the
            // product at the old layout but stamp the file current.
            reject_wrong_plans(source).await;

            let (row, prompt) = SessionStore::discover(sessions, id, &host, schema, true)
                .await
                .unwrap();
            assert_eq!(row.entries, records.len() as u64);
            assert_eq!(prompt.unwrap().as_str(), "first");
            for result in [
                SessionStore::summary(sessions, id, &host, schema)
                    .await
                    .map(drop),
                SessionStore::found(sessions, id, &host, schema)
                    .await
                    .map(drop),
                SessionStore::stats(sessions, id, &host, schema)
                    .await
                    .map(drop),
                SessionStore::read_records(sessions, id, &host, schema)
                    .await
                    .map(drop),
                ExtensionDb::inspect(sessions, id, &host, schema)
                    .await
                    .map(drop),
            ] {
                assert!(
                    matches!(result, Err(SessionError::Unsupported(Foreign::Version(v))) if v == source)
                );
            }
            assert_eq!(raw().identity().unwrap(), (APPLICATION, source));

            if schema.extension().is_some() {
                // The destination rank check fails after changing rows and DDL. Both
                // changes roll back, and another opener can retry from the same source.
                let failed = SessionStore::open(sessions, id, &host, schema).await;
                assert!(matches!(
                    failed,
                    Err(SessionError::Database(DbError::Dictionary("priority")))
                ));
                let db = raw();
                assert_eq!(db.identity().unwrap(), (APPLICATION, source));
                let old = db
                    .query_row(
                        "SELECT text FROM annotated JOIN agent_state ON old_mode IS NOT NULL",
                        vec![],
                        |row| Ok(row.get::<String>(0)?),
                    )
                    .unwrap();
                assert_eq!(old.as_deref(), Some("kept"));
                db.batch("UPDATE priority SET rank = rank - 1").unwrap();
            }
            // Plain sessions may also be opened directly, without launch preflight.
            if schema.extension().is_some() || schema.presentation() == Presentation::Chat {
                SessionStore::reopening(sessions, id, &host, schema, true)
                    .await
                    .unwrap();
                assert_eq!(raw().identity().unwrap(), (APPLICATION, DESTINATION));
            }
            let opened = SessionStore::open(sessions, id, &host, schema)
                .await
                .unwrap();
            assert_eq!(raw().identity().unwrap(), (APPLICATION, DESTINATION));
            assert_eq!(opened.records(), records);
            if let Some(product) = opened.extension() {
                let note = product
                    .read(|db| {
                        db.query_row("SELECT entry, text FROM annotated", vec![], |row| {
                            Ok((row.get::<i64>(0)?, row.get::<String>(1)?))
                        })
                    })
                    .unwrap();
                assert_eq!(note, Some((2, "kept".to_owned())));
            }
            opened.enter(Command::Activate).await.unwrap();
            opened
                .append(agent, committed(text_message("next")))
                .await
                .unwrap();
            opened.close().await.unwrap();
            drop(opened);
            reject_wrong_plans(DESTINATION).await;
            let stats = SessionStore::stats(sessions, id, &host, schema)
                .await
                .unwrap();
            assert_eq!(stats.initial_prompt.as_deref(), Some("first"));
            let archive = SessionStore::read_records(sessions, id, &host, schema)
                .await
                .unwrap();
            assert_eq!(archive.len(), records.len() + 1);
        }
    }
}
