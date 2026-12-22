//! The server's system store, `system.db`, under its data directory, on the library's
//! `db` primitives: one connection writes, its writers taking turns, and a few read
//! beside it, each read in a snapshot of what was committed before it began.

use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex, PoisonError},
};

use chrono::{DateTime, Utc};
use skyhook::db::{
    Db, DbError, DbResult, Dictionaries, OpenMode, ReadPool, Seeding, SqlText, Turn, corrupt,
};
use skyhook_base::host::{Arch, Os};
use skyhook_display::provider::ProviderErrorKind;
use skyhook_display::session::{FailureKind, TitleSource, TurnFailureKind, TurnKind};
use skyhook_display::{PlaceKind, StateGroup};

use crate::{
    account::{self, Role},
    layer, link,
};

/// The store's `application_id`, which tells its files from every other SQLite file.
const APPLICATION: i64 = 0x5348_5359;

/// The first supported layout. Each step takes one format to the next. A fresh
/// store gets the destination schema directly. Keep system.sql frozen at format 1.
const BASELINE: i64 = 1;
type Step = fn(&Db) -> DbResult<()>;
const STEPS: &[Step] = &[workspaces, prompts];

/// A session's changing list row need not rewrite its entire first prompt.
fn prompts(db: &Db) -> DbResult<()> {
    db.batch(
        "CREATE TABLE session_prompt (
             session TEXT PRIMARY KEY REFERENCES session (id) ON DELETE CASCADE,
             text TEXT NOT NULL
         ) STRICT, WITHOUT ROWID;
         INSERT INTO session_prompt SELECT id, first_prompt FROM session WHERE first_prompt IS NOT NULL;
         ALTER TABLE session DROP COLUMN first_prompt;",
    )
}

fn workspaces(db: &Db) -> DbResult<()> {
    db.batch(include_str!("workspaces.sql"))?;
    skyhook::db::preferences::install(
        db,
        "REFERENCES account (id) ON DELETE CASCADE",
        "REFERENCES peer (id) ON DELETE CASCADE",
    )
}

/// A database file this build does not open.
#[derive(Debug, thiserror::Error)]
#[error("{}: {fault}", path.display())]
pub struct StoreError {
    path: PathBuf,
    fault: Unfit,
}

#[derive(Debug, thiserror::Error)]
enum Unfit {
    #[error(transparent)]
    Db(#[from] DbError),
    #[error("it is not this Skyhook server database")]
    Foreign,
    #[error("it is in unsupported format {found}; this build keeps format {expected}")]
    Format { found: i64, expected: i64 },
    #[error(
        "cannot start a system store with no account history over existing files in users/; \
         restore the data directory from a consistent backup"
    )]
    Accounts,
}

/// Never bootstrap a new set of accounts over existing user data. Check before
/// SQLite even creates a missing file.
fn require_new(path: &Path) -> Result<(), Unfit> {
    match std::fs::read_dir(path.with_file_name(layer::USERS)) {
        Ok(mut users) => match users.next() {
            None => Ok(()),
            Some(Ok(_)) => Err(Unfit::Accounts),
            Some(Err(error)) => Err(DbError::from(error).into()),
        },
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(DbError::from(error).into()),
    }
}

fn empty(db: &Db) -> DbResult<bool> {
    let sql = SqlText::Once("SELECT 1 FROM sqlite_schema LIMIT 1");
    Ok(db.query_row(sql, Vec::new(), |_| Ok(()))?.is_none())
}

/// OIDC can complete first start without making an account. Only an allocation
/// surviving in sqlite_sequence distinguishes a last deletion from a store that
/// never held accounts. The usual populated store stops at the first account.
fn first_start(db: &Db, path: &Path) -> Result<Option<FirstStart>, Unfit> {
    let sql = SqlText::Once(
        "SELECT EXISTS (SELECT 1 FROM first_start),
                EXISTS (SELECT 1 FROM account UNION ALL
                        SELECT 1 FROM sqlite_sequence WHERE name = 'account' AND seq > 0)",
    );
    let read = |row: &libsql::Row| Ok((row.get::<bool>(0)?, row.get::<bool>(1)?));
    let (pending, allocated) = db
        .query_row(sql, Vec::new(), read)?
        .ok_or_else(|| corrupt("missing system store history"))?;
    if pending || !allocated {
        require_new(path)?;
    }
    Ok(pending.then_some(FirstStart(())))
}

/// The server holds the data directory throughout. Recognize the file before
/// changing its journal mode, and confirm the source again under SQLite's lock.
fn writer(path: &Path, steps: &[Step]) -> Result<(Db, Option<FirstStart>), Unfit> {
    let mode = if path.try_exists().map_err(DbError::from)? {
        OpenMode::Open
    } else {
        require_new(path)?;
        OpenMode::Create
    };
    let db = Db::connect(path, mode)?;
    let format = BASELINE + steps.len() as i64;
    let identity @ (_, found) = db.identity()?;
    let first = match identity {
        (0, 0) if empty(&db)? => {
            if mode == OpenMode::Open {
                require_new(path)?;
            }
            Some(FirstStart(()))
        }
        (APPLICATION, BASELINE..) if found <= format => first_start(&db, path)?,
        (APPLICATION, found) => {
            return Err(Unfit::Format {
                found,
                expected: format,
            });
        }
        _ => return Err(Unfit::Foreign),
    };
    if found == format {
        dictionaries(&db, Seeding::Check)?;
    }
    db.wal()?;
    db.configure_writer()?;
    // A sign-in that was ended or a password that was replaced must not come
    // back with the power.
    db.batch("PRAGMA synchronous = FULL")?;
    if found == 0 {
        db.atomic(|| {
            if db.identity()? != identity || !empty(&db)? {
                return Err(Unfit::Foreign);
            }
            db.batch(include_str!("system.sql"))?;
            workspaces(&db)?;
            prompts(&db)?;
            dictionaries(&db, Seeding::Fill)?;
            link::issue(&db, link::Owner::System)?;
            db.batch(&format!(
                "PRAGMA application_id = {APPLICATION}; PRAGMA user_version = {format};"
            ))?;
            Ok(())
        })?;
    } else if found < format {
        db.migrate(|| {
            if db.identity()? != identity {
                return Err(Unfit::Foreign);
            }
            let remaining = &steps[(found - BASELINE) as usize..];
            upgrade(&db, path, first.is_some(), remaining)?;
            db.batch(&format!("PRAGMA user_version = {format}"))?;
            Ok(())
        })?;
    }
    Ok((db, first))
}

/// Foreign keys cannot tell that a whole account or a scratch session vanished.
/// Keep the exact identity rows in key order, including roots and deletion marks
/// that recovery acts on. Compare the destination as it streams past, so only
/// one inventory is held. No list summaries, credentials or journals are needed.
fn upgrade(db: &Db, path: &Path, pending: bool, steps: &[Step]) -> Result<(), Unfit> {
    let cells = |row: &libsql::Row| {
        (0..row.column_count())
            .map(|column| Ok(row.get_value(column)?))
            .collect::<DbResult<Vec<_>>>()
    };
    let mut before = Vec::new();
    // Read text as bytes: libsql's text conversion stops at an embedded NUL.
    for sql in [
        "SELECT id, CAST(name AS BLOB), CAST(kind AS BLOB) FROM account ORDER BY id",
        "SELECT account FROM account_deleting ORDER BY account",
        "SELECT account, CAST(issuer AS BLOB), CAST(subject AS BLOB)
         FROM oidc_identity ORDER BY account",
        "SELECT id, public_key, CAST(kind AS BLOB), CAST(owner AS BLOB), account
         FROM peer ORDER BY id",
        "SELECT recorded, CAST(id AS BLOB), account, CAST(product AS BLOB), CAST(place AS BLOB), created
         FROM session ORDER BY recorded",
        "SELECT CAST(session AS BLOB), account, machine, CAST(workspace AS BLOB)
         FROM session_machine ORDER BY session",
        "SELECT CAST(session AS BLOB), client, CAST(workspace AS BLOB)
         FROM session_client ORDER BY session",
        "SELECT CAST(session AS BLOB), CAST(place AS BLOB) FROM session_root_deleted ORDER BY session",
        "SELECT CAST(session AS BLOB) FROM session_deleting ORDER BY session",
        // A rebuild can create a zero sequence for a never-used table.
        "SELECT name, seq FROM sqlite_sequence
         WHERE name IN ('account', 'peer', 'sign_in') AND seq > 0 ORDER BY name",
    ] {
        before.push((sql, db.query(SqlText::Once(sql), Vec::new(), cells)?));
    }
    for step in steps {
        step(db)?;
    }
    if db.identity()?.0 != APPLICATION {
        return Err(Unfit::Foreign);
    }
    if first_start(db, path)?.is_some() != pending {
        return Err(corrupt("upgrade changed first start").into());
    }
    dictionaries(db, Seeding::Check)?;
    for (sql, rows) in before {
        let changed = || corrupt(format!("upgrade changed the system inventory: {sql}"));
        let mut expected = rows.into_iter();
        db.scan(SqlText::Once(sql), Vec::new(), |row| {
            if expected.next() != Some(cells(row)?) {
                return Err(changed());
            }
            Ok(std::ops::ControlFlow::Continue(()))
        })?;
        if expected.next().is_some() {
            return Err(changed().into());
        }
    }
    Ok(())
}

fn dictionaries(db: &Db, seeding: Seeding) -> DbResult<()> {
    let dictionaries = Dictionaries(db, seeding);
    dictionaries.names("role", &Role::ALL)?;
    dictionaries.names("account_kind", &account::Kind::ALL)?;
    dictionaries.names("peer_kind", &link::Role::ALL)?;
    dictionaries.names("peer_owner", &link::OwnerKind::ALL)?;
    dictionaries.names("peer_status", &link::PeerStatus::ALL)?;
    dictionaries.names("machine_target", &link::Visibility::ALL)?;
    dictionaries.names("os", &Os::ALL)?;
    dictionaries.names("arch", &Arch::ALL)?;
    dictionaries.names("place", &PlaceKind::ALL)?;
    dictionaries.names("title_source", &TitleSource::ALL)?;
    dictionaries.names("root_turn", &TurnKind::ALL)?;
    dictionaries.names("turn_failure", &TurnFailureKind::ALL)?;
    dictionaries.names("failure_kind", &FailureKind::ALL)?;
    dictionaries.names("provider_error_kind", &ProviderErrorKind::ALL)?;
    dictionaries.ranked("state_group", &StateGroup::ALL)
}

pub(crate) struct Database {
    /// Closed first: the last connection to close folds the log into the database
    /// file, which only the one that writes can do.
    readers: Arc<ReadPool>,
    /// Held by the one pinned read that may wait on the writer keeping a reader, so the
    /// others wait holding none and a plain read always finds a reader that does not
    /// wait on the writer. Pins are taken one at a time under the writer anyway.
    pinning: Arc<tokio::sync::Mutex<()>>,
    turn: Turn,
    writer: Arc<Mutex<Db>>,
    /// Taken at startup, before sharing the store.
    pub(crate) first_start: Option<FirstStart>,
}

impl Database {
    /// Open the system store at `path`, creating it when there is none. It blocks.
    pub(crate) fn open(path: PathBuf) -> Result<Self, StoreError> {
        let (writer, first_start) = writer(&path, STEPS).map_err(|fault| StoreError {
            path: path.clone(),
            fault,
        })?;
        // The writer checked what the readers open.
        let reader = |path: &Path| {
            let db = Db::connect(path, OpenMode::ReadOnly)?;
            db.batch("PRAGMA query_only = 1")?;
            Ok(db)
        };
        Ok(Self {
            readers: Arc::new(ReadPool::new(path, Arc::new(reader))),
            pinning: Arc::default(),
            turn: Turn::default(),
            writer: Arc::new(Mutex::new(writer)),
            first_start,
        })
    }

    /// Run `read` in one snapshot of what has been committed.
    pub(crate) async fn read<T, E>(
        &self,
        read: impl FnOnce(&Db) -> Result<T, E> + Send + 'static,
    ) -> Result<T, E>
    where
        T: Send + 'static,
        E: From<DbError> + Send + 'static,
    {
        let readers = self.readers.clone();
        self.readers.hold(move || readers.read(read)).await
    }

    /// [`read`](Self::read) in a snapshot taken between two commits, with what `pinned`
    /// takes there: whatever [`write_told`](Self::write_told) tells, it has told of every
    /// commit the snapshot holds and of none it does not. Only the taking waits on the
    /// writer, one at a time holding a reader; the read runs beside it.
    pub(crate) async fn read_pinned<P, T, E>(
        &self,
        pinned: impl FnOnce() -> P + Send + 'static,
        read: impl FnOnce(&Db, P) -> Result<T, E> + Send + 'static,
    ) -> Result<T, E>
    where
        T: Send + 'static,
        E: From<DbError> + Send + 'static,
    {
        let waiting = self.pinning.clone().lock_owned().await;
        let (readers, writer) = (self.readers.clone(), self.writer.clone());
        let pinning = move |db: &Db| {
            let pinned = {
                // Each commit is told before the writer is let go.
                let _between = writer.lock().unwrap_or_else(PoisonError::into_inner);
                drop(waiting);
                // A transaction's snapshot is taken by its first read.
                let schema = "SELECT 1 FROM sqlite_schema LIMIT 1";
                db.query_row(schema, Vec::new(), |_| Ok(()))?;
                pinned()
            };
            read(db, pinned)
        };
        self.readers.hold(move || readers.read(pinning)).await
    }

    /// Run `write` in one transaction, once it is its turn, and commit it; if it fails,
    /// nothing of it is kept.
    pub(crate) async fn write<T, E>(
        &self,
        write: impl FnOnce(&Db) -> Result<T, E> + Send + 'static,
    ) -> Result<T, E>
    where
        T: Send + 'static,
        E: From<DbError> + Send + 'static,
    {
        self.write_told(write, |written| written).await
    }

    /// [`write`](Self::write), then `told` with what it committed before any other turn
    /// begins: what is told of each commit is told in the order of the commits, and
    /// nothing of one that failed.
    pub(crate) async fn write_told<T, U, E>(
        &self,
        write: impl FnOnce(&Db) -> Result<T, E> + Send + 'static,
        told: impl FnOnce(T) -> U + Send + 'static,
    ) -> Result<U, E>
    where
        U: Send + 'static,
        E: From<DbError> + Send + 'static,
    {
        self.write_told_at(write, move |_, written| told(written))
            .await
    }

    /// [`write_told`](Self::write_told) where `told` also reads the committed state
    /// before the writer is let go.
    pub(crate) async fn write_told_at<T, U, E>(
        &self,
        write: impl FnOnce(&Db) -> Result<T, E> + Send + 'static,
        told: impl FnOnce(&Db, T) -> U + Send + 'static,
    ) -> Result<U, E>
    where
        U: Send + 'static,
        E: From<DbError> + Send + 'static,
    {
        let writer = self.writer.clone();
        let work = move || {
            let db = writer.lock().unwrap_or_else(PoisonError::into_inner);
            let written = db.atomic(|| write(&db))?;
            Ok(told(&db, written))
        };
        self.turn.take(work).await
    }
}

impl Database {
    /// Run `work`, which writes nothing, between two commits: holding the writer, so that
    /// no commit and nothing told of one comes beside it, and no read pins its snapshot
    /// meanwhile ([`read_pinned`](Self::read_pinned)), but with no transaction and in no
    /// turn. What it reads is what was committed.
    pub(crate) async fn between<T: Send + 'static>(
        &self,
        work: impl FnOnce(&Db) -> T + Send + 'static,
    ) -> T {
        let writer = self.writer.clone();
        skyhook_base::blocking(move || {
            let db = writer.lock().unwrap_or_else(PoisonError::into_inner);
            work(&db)
        })
        .await
    }
}

/// The first start of a store, while it has not had it: the one write that ends it is
/// [`write`](Self::write).
pub(crate) struct FirstStart(());

impl FirstStart {
    /// Run `first` on `store` in the one transaction that ends its first start: if it
    /// fails, the next start is the first still.
    pub(crate) async fn write<T, E>(
        self,
        store: &Database,
        first: impl FnOnce(&Db) -> Result<T, E> + Send + 'static,
    ) -> Result<T, E>
    where
        T: Send + 'static,
        E: From<DbError> + Send + 'static,
    {
        let write = move |db: &Db| {
            db.execute("DELETE FROM first_start", Vec::new())?;
            first(db)
        };
        store.write(write).await
    }
}

pub(crate) fn time(millis: i64) -> DbResult<DateTime<Utc>> {
    DateTime::from_timestamp_millis(millis)
        .ok_or_else(|| corrupt(format!("timestamp {millis} is out of range")))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    #[test]
    fn an_upgrade_preserves_workspaces_and_preference_ownership() {
        use skyhook::db::preferences::{recent, selection, shown, submit};
        use skyhook_display::{Preferences, Selection, config::delegation::ModelChoice};
        let root = format_two();
        let path = root.path().join("system.db");
        let mut steps = STEPS.to_vec();
        steps.push(|db| db.batch("INSERT INTO role VALUES ('obsolete')"));
        assert!(matches!(
            writer(&path, &steps),
            Err(Unfit::Db(DbError::Dictionary("role")))
        ));
        let db = Db::connect(&path, OpenMode::Open).unwrap();
        assert_eq!(db.version().unwrap(), 2);
        drop(db);
        drop(writer(&path, STEPS).unwrap());
        let (db, _) = writer(&path, STEPS).unwrap();
        check_prompts(&db);
        let sql = "SELECT title FROM workspace WHERE account = 6 AND peer = 4 AND path = '/work'";
        let title = db.query_row(sql, Vec::new(), |row| Ok(row.get::<String>(0)?));
        assert_eq!(title.unwrap().as_deref(), Some("Home"));
        let product = "skyhook".parse().unwrap();
        let read = |user, peer| Preferences {
            last: selection(&db, user, Some(peer), "/work", &product).unwrap(),
            recent: recent(&db, user).unwrap(),
            sidebar: shown(&db, user).unwrap(),
        };
        let selection = Selection {
            choice: ModelChoice::Delegation("review".parse().unwrap()),
            mode: "plan".parse().unwrap(),
        };
        assert_eq!(read(6, 4).last.as_ref(), Some(&selection));
        assert_eq!(read(7, 4), Preferences::default());
        let shared = Preferences {
            last: None,
            recent: vec![selection.choice.clone()],
            sidebar: false,
        };
        assert_eq!(read(6, 3), shared);
        db.atomic(|| submit(&db, 7, Some(3), "/work", &product, &selection))
            .unwrap();
        db.batch("DELETE FROM peer WHERE id = 4").unwrap();
        assert_eq!(read(6, 4), shared);
        db.batch("DELETE FROM account WHERE id = 6").unwrap();
        assert_eq!(read(6, 4), Preferences::default());
        assert_eq!(read(7, 3).last, Some(selection));
    }

    /// A store opens again as the build that created it left it, and is refused, with
    /// the file named, once its format is another or it is some other database.
    #[test]
    fn a_store_of_another_format_or_another_kind_is_refused() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("system.db");
        let open = || Database::open(path.clone());
        drop(open().unwrap());
        drop(open().unwrap());

        let set = |pragma: &str| {
            let db = Db::connect(&path, OpenMode::Open).unwrap();
            db.batch(pragma).unwrap();
        };
        let current = Db::connect(&path, OpenMode::ReadOnly)
            .unwrap()
            .version()
            .unwrap();
        set("PRAGMA journal_mode = DELETE");
        for other in [0, current + 1] {
            set(&format!("PRAGMA user_version = {other}"));
            let refused = open().err().unwrap();
            assert!(
                matches!(refused.fault, Unfit::Format { found, expected } if found == other && expected == current)
            );
            assert!(refused.to_string().contains("system.db"), "{refused}");
        }
        // Development stores with the same version as the baseline are foreign.
        set("PRAGMA user_version = 1; PRAGMA application_id = 0x534B5953");
        assert!(matches!(open().err().unwrap().fault, Unfit::Foreign));
        set("PRAGMA application_id = 0; PRAGMA user_version = 0");
        assert!(matches!(open().err().unwrap().fault, Unfit::Foreign));
        let db = Db::connect(&path, OpenMode::ReadOnly).unwrap();
        let mode = db.query_row("PRAGMA journal_mode", Vec::new(), |row| {
            Ok(row.get::<String>(0)?)
        });
        assert_eq!(mode.unwrap().as_deref(), Some("delete"));
    }

    fn rebuild(db: &Db) -> DbResult<()> {
        db.batch(
            "CREATE TABLE replacement (
               id INTEGER PRIMARY KEY AUTOINCREMENT, name TEXT NOT NULL UNIQUE,
               role TEXT NOT NULL REFERENCES role(name),
               kind TEXT NOT NULL REFERENCES account_kind(name),
               created INTEGER NOT NULL, display_name TEXT,
               enrolment_token BLOB NOT NULL CHECK (length(enrolment_token) = 32),
               enrolment_token_hash BLOB NOT NULL UNIQUE CHECK (length(enrolment_token_hash) = 32),
               UNIQUE(id, kind)
             ) STRICT;
             INSERT INTO replacement SELECT * FROM account;
             UPDATE sqlite_sequence SET seq = coalesce(
               (SELECT seq FROM sqlite_sequence WHERE name = 'account'), 0)
             WHERE name = 'replacement';
             DROP TABLE account;
             ALTER TABLE replacement RENAME TO account;",
        )
    }

    /// A step cannot supply the missing history or discard the only evidence
    /// that an empty store has accounts whose deletion can be finished.
    #[test]
    fn an_upgrade_requires_account_history_over_existing_files() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("system.db");
        drop(writer(&path, STEPS).unwrap());

        // Copying an empty AUTOINCREMENT table records a zero, not an allocation.
        // An unrelated table can start allocating its own ids in the same upgrade.
        let mut steps = STEPS.to_vec();
        steps.push(rebuild);
        steps.push(|db| {
            db.batch(
                "CREATE TABLE extra (id INTEGER PRIMARY KEY AUTOINCREMENT);
                 INSERT INTO extra DEFAULT VALUES;",
            )
        });
        let (db, first) = writer(&path, &steps).unwrap();
        assert!(first.is_some());
        db.batch("DELETE FROM first_start").unwrap();
        drop(db);
        std::fs::create_dir_all(root.path().join("users/7")).unwrap();
        let upgrade = |step: Step| {
            let mut steps = steps.clone();
            steps.push(step);
            writer(&path, &steps)
        };
        let allocate =
            |db: &Db| db.batch("UPDATE sqlite_sequence SET seq = 7 WHERE name = 'account'");
        assert!(matches!(upgrade(allocate), Err(Unfit::Accounts)));

        let db = Db::connect(&path, OpenMode::Open).unwrap();
        allocate(&db).unwrap();
        drop(db);
        let lost = upgrade(|db| db.batch("DELETE FROM sqlite_sequence WHERE name = 'account'"));
        assert!(matches!(lost, Err(Unfit::Accounts)));
        upgrade(|_| Ok(())).unwrap();
    }

    fn format_one(path: &Path) -> Db {
        let db = Db::connect(path, OpenMode::Create).unwrap();
        db.batch("BEGIN").unwrap();
        db.batch(include_str!("system.sql")).unwrap();
        dictionaries(&db, Seeding::Fill).unwrap();
        link::issue(&db, link::Owner::System).unwrap();
        db.batch(
            "PRAGMA application_id = 0x53485359;
             PRAGMA user_version = 1;
             DELETE FROM first_start;
             INSERT INTO account (id, name, role, kind, created, enrolment_token, enrolment_token_hash)
             VALUES (6, 'carol', 'user', 'local', 0, randomblob(32), randomblob(32)),
                    (7, 'alice', 'user', 'local', 0, randomblob(32), randomblob(32)),
                    (8, 'bob', 'user', 'local', 0, randomblob(32), randomblob(32));
             INSERT INTO account_deleting VALUES (8);
             DELETE FROM account WHERE id = 8;
             INSERT INTO sign_in (account, token_hash, created, used) VALUES (7, randomblob(32), 0, 0);
             DELETE FROM sign_in;
             INSERT INTO peer (id, kind, owner, account, public_key, name, os, arch, status, enrolled)
             VALUES (3, 'client', 'account', 7, randomblob(32), 'laptop', (SELECT name FROM os LIMIT 1),
                     (SELECT name FROM arch LIMIT 1), 'enrolled', 0);
             WITH sessions(id, product, place, prompt) AS (
                 VALUES ('0123456789abcdef0123456789abcdef', 'unknown' || char(0) || 'first', 'own', NULL),
                        ('abcdef0123456789abcdef0123456789', 'skyhook', 'scratch', ''),
                        ('fedcba9876543210fedcba9876543210', 'unknown', 'scratch', 'First text')
             )
             INSERT INTO session (id, account, product, place, first_prompt, created, last_activity,
                                  entries, turn, approvals, questions, state, open)
             SELECT id, 7, product, place, prompt, 0, 0, 0, 'idle', 0, 0, rank, 0
             FROM sessions JOIN state_group ON name = 'idle';
             INSERT INTO session_client (session, client, workspace)
             SELECT id, 3, '/home/alice' FROM session WHERE place = 'own';
             INSERT INTO session_deleting SELECT session FROM session_client;",
        ).unwrap();
        db.commit().unwrap();
        db
    }

    pub(crate) fn format_two() -> tempfile::TempDir {
        let root = tempfile::tempdir().unwrap();
        let db = format_one(&root.path().join("system.db"));
        workspaces(&db).unwrap();
        db.batch(
            "PRAGMA user_version = 2;
             UPDATE session SET product = 'skyhook' WHERE place = 'scratch';
             INSERT INTO peer (id, kind, owner, account, public_key, name, os, arch, status, enrolled)
             SELECT 4, kind, owner, 6, randomblob(32), 'desk', os, arch, status, 0 FROM peer WHERE id = 3;
             INSERT INTO workspace VALUES (6, 4, '/work', 'Home');
             INSERT INTO preference_choice VALUES (1, 6, NULL, 'review', 1);
             INSERT INTO preference_selection VALUES (6, 4, '/work', 'skyhook', 1, 'plan');",
        ).unwrap();
        skyhook::db::preferences::sidebar(&db, 6, false).unwrap();
        root
    }

    fn check_prompts(db: &Db) {
        let sql = "SELECT p.text FROM session s LEFT JOIN session_prompt p ON p.session = s.id
                   ORDER BY s.id";
        let prompts = db.query(sql, Vec::new(), |row| Ok(row.get::<Option<String>>(0)?));
        assert_eq!(
            prompts.unwrap(),
            [None, Some("".into()), Some("First text".into())]
        );
    }

    /// Upgrade a populated format 1 store, then exercise a synthetic rebuild.
    /// Rebuilding account must not cascade to its sessions or reuse a deleted id.
    #[test]
    fn an_upgrade_preserves_inventory_or_rolls_back_for_retry() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("system.db");
        drop(format_one(&path));

        let upgrade = |finish: Step| {
            let mut steps = STEPS.to_vec();
            steps.extend([rebuild as Step, finish]);
            writer(&path, &steps)
        };
        let bad_rank = upgrade(|db| db.batch("UPDATE state_group SET rank = 10 WHERE rank = 0"));
        assert!(matches!(
            bad_rank,
            Err(Unfit::Db(DbError::Dictionary("state_group")))
        ));
        let foreign = upgrade(|db| db.batch("PRAGMA application_id = 0"));
        assert!(matches!(foreign, Err(Unfit::Foreign)));
        let broken = upgrade(|db| db.batch("INSERT INTO session_deleting VALUES ('none')"));
        assert!(matches!(broken, Err(Unfit::Db(DbError::Corrupt(_)))));

        // All these changes still satisfy every foreign key.
        let rejected = |step| {
            assert!(matches!(upgrade(step), Err(Unfit::Db(DbError::Corrupt(_)))));
        };
        rejected(|db| db.batch("DELETE FROM account WHERE id = 6"));
        rejected(|db| db.batch("DELETE FROM session WHERE place = 'scratch'"));
        rejected(|db| db.batch("UPDATE session SET account = 6 WHERE place = 'scratch'"));
        rejected(|db| {
            db.batch(
                "UPDATE session SET product = 'unknown' || char(0) || 'other' WHERE place = 'own'",
            )
        });
        rejected(|db| db.batch("UPDATE peer SET account = 6"));
        rejected(|db| db.batch("UPDATE peer SET id = 2; UPDATE session_client SET client = 2"));
        rejected(|db| db.batch("DELETE FROM session_client"));
        rejected(|db| db.batch("DELETE FROM account_deleting"));
        rejected(|db| db.batch("DELETE FROM session_deleting"));
        rejected(|db| db.batch("UPDATE sqlite_sequence SET seq = 7 WHERE name = 'account'"));
        rejected(|db| db.batch("DELETE FROM sqlite_sequence WHERE name = 'sign_in'"));
        rejected(|db| db.batch("UPDATE sqlite_sequence SET seq = 4 WHERE name = 'peer'"));
        rejected(|db| db.batch("INSERT INTO first_start VALUES (1)"));
        let (db, _) = writer(&path, STEPS).unwrap();
        let version = db.version().unwrap();
        assert_eq!(version, BASELINE + STEPS.len() as i64);
        check_prompts(&db);
        let product = "skyhook".parse().unwrap();
        let prefs = skyhook::db::preferences::selection(&db, 7, Some(3), "/home/alice", &product);
        assert_eq!(prefs.unwrap(), None);
        db.batch(
            "INSERT INTO workspace (account, peer, path)
                  SELECT 7, client, workspace FROM session_client",
        )
        .unwrap();
        let sql = "SELECT a.name FROM account a JOIN session s ON s.account = a.id
                   WHERE s.place = 'scratch' AND s.product = 'unknown'";
        let name = db.query_row(sql, Vec::new(), |row| Ok(row.get::<String>(0)?));
        assert_eq!(name.unwrap().as_deref(), Some("alice"));
        drop(db);

        let finish =
            |db: &Db| db.batch("CREATE INDEX account_role ON account (role, display_name)");
        let (db, _) = upgrade(finish).unwrap();
        assert!(db.batch("UPDATE session SET account = 8").is_err());
        drop(db);
        let (db, first) = upgrade(finish).unwrap();
        assert!(first.is_none());
        assert_eq!(db.version().unwrap(), version + 2);
        let path = db.query_row(
            "SELECT path FROM workspace WHERE account = 7 AND peer = 3",
            Vec::new(),
            |row| Ok(row.get::<String>(0)?),
        );
        assert_eq!(path.unwrap().as_deref(), Some("/home/alice"));
        let sql = "SELECT a.name FROM account a JOIN session s ON s.account = a.id
                   JOIN session_deleting d ON d.session = s.id
                   WHERE a.id = 7 AND s.id = '0123456789abcdef0123456789abcdef'";
        let login = db.query_row(sql, Vec::new(), |row| Ok(row.get::<String>(0)?));
        assert_eq!(login.unwrap().as_deref(), Some("alice"));
        let sql = "INSERT INTO account (name, role, kind, created,
                                        enrolment_token, enrolment_token_hash)
                   VALUES ('eve', 'user', 'local', 0, randomblob(32), randomblob(32))";
        assert_eq!(db.insert(sql, Vec::new()).unwrap(), 9);
    }

    /// A new system store, kept while the directory is.
    fn store() -> (tempfile::TempDir, Arc<Database>) {
        let root = tempfile::tempdir().unwrap();
        let store = Database::open(root.path().join("system.db")).unwrap();
        (root, Arc::new(store))
    }

    /// Nothing is told of a write whose commit fails, though all of it ran.
    #[tokio::test]
    async fn a_write_whose_commit_fails_is_not_told() {
        let (_root, store) = store();
        let told = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let telling = told.clone();
        // Checked at the commit alone: a deletion mark for a missing session.
        let write = |db: &Db| {
            db.batch("PRAGMA defer_foreign_keys = ON")?;
            let sql = "INSERT INTO session_deleting VALUES ('none')";
            db.execute(sql, Vec::new()).map(drop)
        };
        let tell = move |()| telling.store(true, std::sync::atomic::Ordering::SeqCst);
        let written = crate::tests::bounded(store.write_told(write, tell)).await;
        assert!(written.is_err());
        assert!(!told.load(std::sync::atomic::Ordering::SeqCst));
    }

    /// A read pinned between commits, however they race it, holds every commit told
    /// before what it pinned and none told after: each commit is in the read or told
    /// after it, and never both.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_pinned_read_holds_what_was_told_before_it_and_nothing_told_after() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        // Commits made at least, and reads that hold some of them but not the last.
        const COMMITS: i64 = 200;
        const BESIDE: usize = 20;
        const MOST: i64 = 20_000;
        let (_root, store) = store();
        let (told, _) = tokio::sync::broadcast::channel::<i64>(MOST as usize);
        let beside = Arc::new(AtomicUsize::new(0));
        let writing = tokio::spawn({
            let (store, told, beside) = (store.clone(), told.clone(), beside.clone());
            async move {
                // One commit more once enough were read beside, so none of those holds it.
                let mut last = false;
                for commit in 1..=MOST {
                    let write = move |db: &Db| {
                        let sql = "INSERT INTO account (name, role, kind, created, \
                                   enrolment_token, enrolment_token_hash) \
                                   VALUES (?1, 'user', 'local', 0, randomblob(32), randomblob(32))";
                        db.execute(sql, skyhook::db::params![format!("a{commit}")])
                            .map(drop)
                    };
                    let told = told.clone();
                    let tell = move |()| drop(told.send(commit));
                    store.write_told(write, tell).await.unwrap();
                    if last {
                        return commit;
                    }
                    last = commit >= COMMITS && beside.load(Ordering::SeqCst) >= BESIDE;
                }
                panic!("{MOST} commits ran with fewer than {BESIDE} reads pinned beside them");
            }
        });
        let mut pinned = Vec::new();
        while !writing.is_finished() {
            let follow = {
                let told = told.clone();
                move || told.subscribe()
            };
            let count = |db: &Db, followed| {
                let sql = "SELECT count(*) FROM account";
                let held = db.query_row(sql, Vec::new(), |row| Ok(row.get::<i64>(0)?))?;
                Ok::<_, DbError>((held.unwrap_or_default(), followed))
            };
            let read = crate::tests::bounded(store.read_pinned(follow, count)).await;
            let (held, followed) = read.unwrap();
            if held > 0 {
                beside.fetch_add(1, Ordering::SeqCst);
            }
            pinned.push((held, followed));
        }
        let commits = crate::tests::bounded(writing).await.unwrap();
        for (held, mut followed) in pinned {
            let after = std::iter::from_fn(|| followed.try_recv().ok());
            assert!(after.eq(held + 1..=commits), "pinned at {held}");
        }
    }

    /// What a read pins, it takes while no write can begin, so no commit falls between
    /// its snapshot and what it pins.
    #[tokio::test]
    async fn a_read_pins_while_no_write_can_begin() {
        let (_root, store) = store();
        let writer = store.writer.clone();
        let pinned = move || matches!(writer.try_lock(), Err(std::sync::TryLockError::WouldBlock));
        let read = |_: &Db, held| Ok::<_, DbError>(held);
        let held = crate::tests::bounded(store.read_pinned(pinned, read)).await;
        assert!(held.unwrap(), "a write could begin while the read pinned");
    }

    /// Pinned reads waiting on a write leave the readers a plain read needs, however
    /// many more of them wait than there are readers.
    #[tokio::test]
    async fn a_read_beside_pinned_reads_waiting_on_a_write_does_not_wait() {
        let (_root, store) = store();
        let (held, holding) = tokio::sync::oneshot::channel();
        let (release, gate) = std::sync::mpsc::channel::<()>();
        let writing = tokio::spawn({
            let store = store.clone();
            async move {
                let write = move |_: &Db| {
                    held.send(()).unwrap();
                    gate.recv().unwrap();
                    Ok::<_, DbError>(())
                };
                store.write(write).await
            }
        });
        crate::tests::bounded(holding).await.unwrap();
        let count = |db: &Db| {
            let sql = "SELECT count(*) FROM account";
            db.query_row(sql, Vec::new(), |row| Ok::<_, DbError>(row.get::<i64>(0)?))
        };
        let mut pinning: Vec<_> = (0..16)
            .map(|_| Box::pin(store.read_pinned(|| (), move |db: &Db, ()| count(db))))
            .collect();
        // Each asks for its pin before the plain read asks for a reader.
        std::future::poll_fn(|cx| {
            for pin in &mut pinning {
                assert!(pin.as_mut().poll(cx).is_pending());
            }
            std::task::Poll::Ready(())
        })
        .await;
        crate::tests::bounded(store.read(count)).await.unwrap();
        release.send(()).unwrap();
        crate::tests::bounded(writing).await.unwrap().unwrap();
        for read in crate::tests::bounded(futures_util::future::join_all(pinning)).await {
            read.unwrap();
        }
    }
}
