//! The rows a change of them is pushed with: read as the turn that changes them begins and
//! as it leaves them, for the accounts whose rows a subscription follows alone.

use std::collections::HashMap;
use std::sync::{Arc, LazyLock};

use libsql::Row;
use skyhook::db::{Db, DbResult, corrupt, params};
use skyhook_display::{RowChange, Told, identity::SessionId, session::FirstPrompt};

use super::row::{PROMPT, STOPPED, SUMMARY, row_at};
use super::{Bound, deleted};
use crate::{
    account::AccountId,
    link::{PeerId, Role},
    notices::{Listing, Notices},
};

/// Which sessions' rows a turn changes.
pub(crate) enum Which {
    Session(AccountId, SessionId),
    /// Those rooted on a peer of `kind`: of `account` alone, where it names one.
    Rooted {
        kind: Role,
        peer: PeerId,
        account: Option<AccountId>,
    },
}

/// The rows a turn is about to change, of the accounts whose rows a subscription follows:
/// what it pushes once it has committed is read from them and from the rows it leaves.
/// Read in the turn, whose subscriptions stand for all of it.
pub(crate) struct Watching {
    which: Which,
    /// Those accounts: none where no subscription follows any whose row it changes.
    accounts: Vec<(AccountId, Listing)>,
    was: Vec<(AccountId, Told)>,
}

impl Watching {
    /// The rows `which` names as they are, of the accounts `notices` pushes rows to.
    pub(crate) fn before(db: &Db, notices: &Notices, which: Which) -> DbResult<Self> {
        let accounts = match &which {
            Which::Session(account, _)
            | Which::Rooted {
                account: Some(account),
                ..
            } => Vec::from_iter(notices.listing(*account).map(|listing| (*account, listing))),
            Which::Rooted { account: None, .. } => notices.listened(),
        };
        let was = told(db, &which, &accounts)?;
        Ok(Self {
            which,
            accounts,
            was,
        })
    }

    /// What the turn changed of the rows, as it leaves them.
    pub(crate) fn after(self, db: &Db) -> DbResult<Vec<(AccountId, RowChange)>> {
        let now = told(db, &self.which, &self.accounts)?;
        Ok(changes(self.was, now))
    }

    /// What deleting the peer they are rooted on changed of the rows: each is read as one
    /// whose root was deleted.
    pub(crate) fn uprooted(self) -> Vec<(AccountId, RowChange)> {
        let Which::Rooted { kind, .. } = self.which else {
            unreachable!("only the rows rooted on a peer are uprooted")
        };
        let now = self.was.iter().map(|(account, told)| {
            let mut now = told.clone();
            now.row.site = deleted(kind);
            (*account, now)
        });
        let now = now.collect();
        changes(self.was, now)
    }
}

impl Which {
    /// The tables its sessions are read from, beginning with the columns `site_at` reads,
    /// and what keeps them alone after `WHERE`, whatever is being done to them.
    pub(super) fn sited(&self, bound: &mut Bound) -> (&'static str, String) {
        let (from, found) = match self {
            Self::Session(_, session) => (
                sited!("session s"),
                format!("s.id = {}", bound.bind(session.to_string())),
            ),
            // `CROSS JOIN` keeps the order: the peer's few, each looked up.
            Self::Rooted {
                kind: Role::Machine,
                peer,
                ..
            } => (
                sited!("session_machine r CROSS JOIN session s ON s.id = r.session"),
                format!("r.machine = {}", bound.bind(peer.0)),
            ),
            Self::Rooted {
                kind: Role::Client,
                peer,
                ..
            } => (
                sited!("session_client r CROSS JOIN session s ON s.id = r.session"),
                format!("r.client = {}", bound.bind(peer.0)),
            ),
        };
        let of = match self {
            Self::Session(account, _)
            | Self::Rooted {
                account: Some(account),
                ..
            } => format!(" AND s.account = {}", bound.bind(account.0)),
            Self::Rooted { account: None, .. } => String::new(),
        };
        (from, found + &of)
    }
}

/// The change of each row from `was` to `now`, in the order `now` holds them, then each
/// row of `was` that `now` holds no more.
fn changes(
    was: Vec<(AccountId, Told)>,
    now: Vec<(AccountId, Told)>,
) -> Vec<(AccountId, RowChange)> {
    let mut was: HashMap<_, _> = (was.into_iter())
        .map(|(account, told)| (told.row.id, (account, told)))
        .collect();
    let mut changes = Vec::new();
    for (account, now) in now {
        let was = was.remove(&now.row.id).map(|(_, was)| was);
        changes.extend(RowChange::between(was, Some(now)).map(|change| (account, change)));
    }
    let left = was.into_values();
    changes.extend(left.filter_map(|(account, was)| {
        RowChange::between(Some(was), None).map(|change| (account, change))
    }));
    changes
}

/// A single session, visible to its owner while kept and not marked for deletion.
pub(in crate::sessions) fn watched(
    db: &Db,
    (account, session): (AccountId, SessionId),
    listing: Option<Listing>,
) -> DbResult<Option<Told>> {
    let Some(listing) = listing else {
        return Ok(None);
    };
    const FOUND: &str = "s.id = ?1 AND s.account = ?2";
    static ROW: LazyLock<String> = LazyLock::new(|| select(sited!("session s"), FOUND, "NULL"));
    static SEARCH: LazyLock<String> = LazyLock::new(|| select(sited!("session s"), FOUND, PROMPT));
    let sql = match listing {
        Listing::Rows => &ROW,
        Listing::Search => &SEARCH,
    };
    db.query_row(
        sql.as_str(),
        params![session.to_string(), account.0],
        told_at,
    )
}

/// The rows of a peer, for subscribed accounts alone.
fn told(
    db: &Db,
    which: &Which,
    accounts: &[(AccountId, Listing)],
) -> DbResult<Vec<(AccountId, Told)>> {
    if accounts.is_empty() {
        return Ok(Vec::new());
    }
    let mut bound = Bound::default();
    let (from, mut found) = which.sited(&mut bound);
    let mut watched = Vec::new();
    let mut searched = Vec::new();
    if let Which::Rooted { account: None, .. } = which {
        for (account, listing) in accounts {
            let key = bound.bind(account.0);
            if *listing == Listing::Search {
                searched.push(key.clone());
            }
            watched.push(key);
        }
        found += &format!(" AND s.account IN ({})", watched.join(", "));
    }
    let prompt = if accounts
        .iter()
        .all(|(_, listing)| *listing == Listing::Search)
    {
        PROMPT
    } else if searched.is_empty() {
        "NULL"
    } else {
        &format!(
            "CASE WHEN s.account IN ({}) THEN {PROMPT} END",
            searched.join(", ")
        )
    };
    db.query(select(from, &found, prompt), bound.0, |row| {
        Ok((AccountId(row.get(0)?), told_at(row)?))
    })
}

fn select(from: &str, found: &str, prompt: &str) -> String {
    format!(
        "SELECT s.account, {prompt}, {SUMMARY}, s.open, {from} {STOPPED} WHERE {found} \
         AND NOT EXISTS (SELECT 1 FROM session_deleting x WHERE x.session = s.id)"
    )
}

fn told_at(row: &Row) -> DbResult<Told> {
    let prompt = row.get::<Option<String>>(1)?;
    let prompt = prompt
        .map(FirstPrompt::try_from)
        .transpose()
        .map_err(|_| corrupt("a first prompt"))?;
    Ok(Told {
        row: row_at(row, 2)?,
        prompt: prompt.map(Arc::new),
    })
}

#[cfg(test)]
mod tests {
    use skyhook::db::Db;
    use skyhook::display::{Sessions, Viewer};
    use skyhook_display::identity::SessionId;
    use skyhook_display::{
        Direction, Held, List, ListQuery, Order, PageRows, SessionRow, Shutdown, Site, SortKey,
        Start, Uprooted,
    };

    use crate::account::tests::{caller, name};
    use crate::link::{MachineSettings, Role};
    use crate::notices::tests::Followed;
    use crate::sessions::index::{Rooted, insert};
    use crate::sessions::machine::tests::{on, system, workspace};
    use crate::sessions::tests::{Hosted, SPEAKS, directory, open, registered, tether};
    use crate::tests::bounded;

    /// `viewer`'s session, shut down and closed, once `followed` holds its row closed:
    /// it tells nothing more, so whatever changes its row after is a peer's.
    async fn settled(followed: &mut Followed, viewer: Viewer) -> SessionId {
        let session = viewer.facts().id;
        bounded(viewer.call(Shutdown)).await.unwrap();
        drop(viewer);
        let free = |row: Option<&SessionRow>| (row?.held == Held::Free).then_some(());
        followed.until(session, free).await;
        session
    }

    /// Read one row per page, sorted by place in both directions.
    async fn ordered(alice: &Sessions, first: SessionId, then: SessionId) {
        for (direction, order) in [
            (Direction::Ascending, [first, then]),
            (Direction::Descending, [then, first]),
        ] {
            let order_by = Order {
                key: SortKey::Place,
                direction,
            };
            let mut query = ListQuery::first(order_by, PageRows::try_from(1).unwrap());
            let mut paged = Vec::new();
            loop {
                let page = bounded(alice.call(List {
                    query: query.clone(),
                }));
                let page = page.await.unwrap();
                paged.extend(page.rows.iter().map(|row| row.id));
                match page.next {
                    Some(next) => query.start = Start::After(next),
                    None => break,
                }
            }
            assert_eq!(paged, order, "{direction:?}");
        }
    }

    /// What changes of a peer reaches the rows of the sessions rooted on it, as their
    /// accounts' subscriptions hold them, of sessions that tell nothing more: a machine's
    /// new name; its name gone as the account may no longer use it, and back as it may
    /// again; and the deletion of a machine and of a command line, after which each is a
    /// session whose root was deleted. Each change moves the machine's session past one
    /// on the server in a list sorted by place.
    #[tokio::test]
    async fn a_peers_changes_reach_the_rows_of_its_sessions() {
        let hosted = Hosted::start().await;
        let mut daemon = system(&hosted, "box", &["alice"]).await;
        let alice = hosted.connect("alice").await;
        let account = hosted.app.accounts.named("alice").await.id;
        let server = SessionId::from_bytes([1; 16]);
        let keep = move |db: &Db| {
            let (product, rooted) = ("skyhook".parse().unwrap(), Rooted::Scratch);
            insert(db, (account, server), &product, &rooted)
        };
        hosted.app.layers.system.write(keep).await.unwrap();
        let mut followed = Followed::new(&alice).await;
        let workspaces = tempfile::tempdir().unwrap();
        let path = workspace(workspaces.path());
        let place = on(daemon.id, &path);
        let viewer = open(&alice, place, None).await.unwrap();
        let session = settled(&mut followed, viewer).await;
        let sited = |site: Site| move |row: Option<&SessionRow>| (row?.site == site).then_some(());
        let named = |name: Option<&str>| {
            sited(Site::Machine {
                machine: daemon.id,
                name: name.map(str::to_owned),
                workspace: path.clone(),
            })
        };
        followed.until(session, named(Some("box"))).await;
        ordered(&alice, session, server).await;
        let admin = caller(&hosted.app.accounts, "root").await.admin().unwrap();
        let links = &hosted.app.links;
        let settings = MachineSettings {
            name: Some("zeta".parse().unwrap()),
            ..MachineSettings::default()
        };
        bounded(links.set(admin, daemon.id.into(), settings))
            .await
            .unwrap();
        followed.until(session, named(Some("zeta"))).await;
        ordered(&alice, server, session).await;
        let withdrawn = bounded(links.withdraw(admin, daemon.id.into(), name("alice"))).await;
        bounded(withdrawn.unwrap()).await;
        followed.until(session, named(None)).await;
        ordered(&alice, session, server).await;
        bounded(links.grant(admin, daemon.id.into(), name("alice")))
            .await
            .unwrap();
        followed.until(session, named(Some("zeta"))).await;
        ordered(&alice, server, session).await;
        daemon.stop(&alice).await;
        let revoked = bounded(links.revoke(admin, Role::Machine, daemon.id.into())).await;
        bounded(revoked.unwrap()).await;
        let deleted = bounded(links.delete(admin, Role::Machine, daemon.id.into())).await;
        bounded(deleted.unwrap()).await;
        followed
            .until(session, sited(Site::Deleted(Uprooted::Machine)))
            .await;
        ordered(&alice, session, server).await;

        let identity = registered(&hosted, "alice").await;
        let (_root, root) = directory();
        let terminal = tether(&hosted, &identity, &root, SPEAKS).await.unwrap();
        let rooted = settled(&mut followed, terminal.open("skyhook").await).await;
        let own = caller(&hosted.app.accounts, "alice").await;
        let clients = bounded(links.clients(&own.account)).await.unwrap();
        let client = crate::link::PeerId(clients[0].id.0);
        let revoked = bounded(links.revoke(own.leave(), Role::Client, client)).await;
        bounded(revoked.unwrap()).await;
        let deleted = bounded(links.delete(own.leave(), Role::Client, client)).await;
        bounded(deleted.unwrap()).await;
        followed
            .until(rooted, sited(Site::Deleted(Uprooted::Client)))
            .await;
    }
}
