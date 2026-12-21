//! Standalone terminals share one private preferences database per operating system user.
use std::path::{Path, PathBuf};

use skyhook::db::{Db, DbError, DbResult, OpenMode, SqlText, preferences, rejected};
use skyhook_display::identity::HostName;
use skyhook_display::{Preferences, Selection};

const APPLICATION: i64 = 0x5348_5354; // SHST
const FORMAT: i64 = 1;
const USER: i64 = 1;

pub struct Local {
    db: Db,
    workspace: String,
    product: HostName,
}

impl Local {
    /// `workspace` is the canonical directory admitted by `workspace::resolve`.
    pub fn open(workspace: &Path, product: &HostName) -> DbResult<Self> {
        let set = |name: &str| {
            std::env::var_os(name)
                .filter(|value| !value.is_empty())
                .map(PathBuf::from)
        };
        let home = if cfg!(windows) {
            set("LOCALAPPDATA")
        } else {
            set("XDG_STATE_HOME").or_else(|| Some(std::env::home_dir()?.join(".local/state")))
        };
        let directory = home
            .ok_or_else(|| rejected("this user has no state directory"))?
            .join("skyhook");
        skyhook_worker::fs::private_directory(&directory).map_err(std::io::Error::from)?;
        Self::at(&directory.join("state.db"), workspace, product)
    }

    pub fn at(path: &Path, workspace: &Path, product: &HostName) -> DbResult<Self> {
        let workspace = workspace
            .to_str()
            .ok_or_else(|| rejected("workspace name must be valid UTF-8"))?;
        let db = Db::connect(path, OpenMode::Create)?;
        db.batch("PRAGMA foreign_keys = ON; PRAGMA synchronous = FULL;")?;
        // Two terminals can be the first to open the file. Decide which creates the
        // schema only after taking the write lock.
        db.atomic(|| match db.identity()? {
            (APPLICATION, FORMAT) => Ok(()),
            (0, 0) => {
                let schema = SqlText::Once("SELECT 1 FROM sqlite_schema LIMIT 1");
                if db.query_row(schema, Vec::new(), |_| Ok(()))?.is_some() {
                    return Err(DbError::Unsupported(0));
                }
                #[cfg(unix)]
                std::fs::set_permissions(
                    path,
                    std::os::unix::fs::PermissionsExt::from_mode(0o600),
                )?;
                preferences::install(&db, "", "")?;
                db.batch(&format!(
                    "PRAGMA application_id = {APPLICATION}; PRAGMA user_version = {FORMAT};"
                ))
            }
            (_, version) => Err(DbError::Unsupported(version)),
        })?;
        Ok(Self {
            db,
            workspace: workspace.to_owned(),
            product: product.clone(),
        })
    }

    pub fn load(&self) -> DbResult<Preferences> {
        self.db.atomic(|| {
            Ok(Preferences {
                last: preferences::selection(&self.db, USER, None, &self.workspace, &self.product)?,
                recent: preferences::recent(&self.db, USER)?,
                sidebar: preferences::shown(&self.db, USER)?,
            })
        })
    }

    pub fn submit(&self, selection: &Selection) -> DbResult<()> {
        self.db.atomic(|| {
            preferences::submit(
                &self.db,
                USER,
                None,
                &self.workspace,
                &self.product,
                selection,
            )
        })
    }

    pub fn sidebar(&self, shown: bool) -> DbResult<()> {
        self.db
            .atomic(|| preferences::sidebar(&self.db, USER, shown))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use skyhook_display::config::delegation::ModelChoice;

    #[test]
    fn terminals_share_recents_and_sidebar_but_remember_submissions_per_workspace_and_product() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("state.db");
        let open = |workspace: &str, product: &str| {
            Local::at(
                &path,
                &root.path().join(workspace),
                &product.parse().unwrap(),
            )
            .unwrap()
        };
        let model = Selection {
            choice: ModelChoice::Model("alpha/large".parse().unwrap()),
            mode: "plan".parse().unwrap(),
        };
        let delegation = Selection {
            choice: ModelChoice::Delegation("review".parse().unwrap()),
            mode: "work".parse().unwrap(),
        };
        {
            let first = open("one", "skyhook");
            let other = open("two", "skyhook-security");
            assert_eq!(first.load().unwrap(), Preferences::default());
            first.submit(&model).unwrap();
            other.sidebar(false).unwrap();
            other.submit(&delegation).unwrap();
            let updated = first.load().unwrap();
            assert_eq!(updated.last, Some(model.clone()));
            assert!(!updated.sidebar);
        }
        let shared = Preferences {
            last: None,
            recent: vec![delegation.choice.clone(), model.choice],
            sidebar: false,
        };
        assert_eq!(open("two", "skyhook").load().unwrap(), shared);
        assert_eq!(open("one", "skyhook-security").load().unwrap(), shared);
        assert_eq!(
            open("two", "skyhook-security").load().unwrap().last,
            Some(delegation)
        );
    }

    #[test]
    fn a_foreign_or_newer_database_is_left_alone() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("state.db");
        let db = Db::connect(&path, OpenMode::Create).unwrap();
        db.batch("CREATE TABLE unrelated(id INTEGER PRIMARY KEY)")
            .unwrap();
        for (application, version) in [(0, 0), (1, FORMAT), (APPLICATION, FORMAT + 1)] {
            db.batch(&format!(
                "PRAGMA application_id = {application}; PRAGMA user_version = {version};"
            ))
            .unwrap();
            let opened = Local::at(&path, root.path(), &"skyhook".parse().unwrap());
            assert!(matches!(opened, Err(DbError::Unsupported(found)) if found == version));
            assert_eq!(db.identity().unwrap(), (application, version));
        }
    }
}
