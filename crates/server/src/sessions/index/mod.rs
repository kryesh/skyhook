//! The sessions the system store keeps: whose each is, its product, where its root
//! works, and its list row.

use std::collections::{HashMap, HashSet};

use chrono::Utc;
use libsql::Row;
use skyhook::db::{Db, DbResult, SqlText, corrupt, enum_column, params, utf8};
use skyhook::display::local::{RowChanges, RowStream};
use skyhook_base::path::TargetPath;
use skyhook_display::{
    Chats, ClientId, HostId, MachineId, OnHost, Place, PlaceKind, SessionRow, Site, StateGroup,
    Uprooted, WorkspacesAfter, WorkspacesPage,
    identity::{HostName, SessionId},
    product::Presentation,
};

use crate::{
    account::AccountId,
    link::{PeerId, Role},
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Kept {
    Rooted(Rooted),
    /// A machine, or a client's terminal, of this kind that was deleted: the session is
    /// read as it was, and never runs again.
    Deleted(Role),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Rooted {
    Scratch,
    Machine {
        machine: MachineId,
        workspace: TargetPath,
    },
    Own {
        client: PeerId,
        workspace: String,
    },
}

impl Rooted {
    pub(super) fn place(&self) -> Place {
        match self {
            Self::Scratch => Place::Scratch,
            Self::Machine { machine, workspace } => Place::Machine {
                machine: *machine,
                workspace: workspace.clone(),
            },
            Self::Own { .. } => Place::Own,
        }
    }
}

/// Keep `session` of `account`'s, of `product`, rooted as `rooted`.
pub(super) fn insert(
    db: &Db,
    (account, session): (AccountId, SessionId),
    product: &HostName,
    rooted: &Rooted,
) -> DbResult<()> {
    let id = session.to_string();
    let created = Utc::now().timestamp_millis();
    let mut values = params![
        id.clone(),
        account.0,
        product.as_str(),
        rooted.place().kind(),
        created
    ];
    // The journal already exists, but nothing has published its first summary yet.
    values.extend(row::cells(&row::fresh(created), None));
    db.execute(row::INSERT, values)?;
    match rooted {
        Rooted::Machine { machine, workspace } => {
            let sql = "INSERT INTO session_machine (session, account, machine, workspace) \
                       VALUES (?1, ?2, ?3, ?4)";
            db.execute(sql, params![id, account.0, machine.0, workspace.as_str()])?;
        }
        Rooted::Own { client, workspace } => {
            let sql = "INSERT INTO session_client (session, client, workspace) VALUES (?1, ?2, ?3)";
            db.execute(sql, params![id, client.0, workspace.as_str()])?;
        }
        Rooted::Scratch => {}
    }
    placed(db, &Which::Session(account, session))
}

fn product(bytes: Vec<u8>) -> DbResult<HostName> {
    let text = utf8(bytes, "a product name")?;
    text.parse()
        .map_err(|_| corrupt(format!("`{text}` names no product")))
}

fn session(text: String) -> DbResult<SessionId> {
    text.parse()
        .map_err(|_| corrupt(format!("`{text}` names no session")))
}

/// The columns a session's product and root are read from by `kept`, and the tables
/// they are joined from, `session s` read from `from`: a lookup and a listing read them
/// alike.
macro_rules! rooted {
    ($from:literal) => {
        concat!(
            "CAST(s.product AS BLOB), s.place, m.machine, m.workspace, c.client, c.workspace, \
             d.session IS NOT NULL FROM ",
            $from,
            " LEFT JOIN session_machine m ON m.session = s.id \
             LEFT JOIN session_client c ON c.session = s.id \
             LEFT JOIN session_root_deleted d ON d.session = s.id"
        )
    };
}

/// Each session's id, its machine's or client's name, then what `rooted!` selects
/// where the session's account may see it: its own peer, or a system machine granted it.
macro_rules! sited {
    ($from:literal) => {
        concat!(
            "s.id, p.name, ",
            rooted!($from),
            " LEFT JOIN peer p ON p.id = coalesce(m.machine, c.client) AND (p.account = s.account \
             OR EXISTS (SELECT 1 FROM machine_grant g WHERE g.machine = p.id \
             AND g.account = s.account))"
        )
    };
}

mod row;
pub(crate) use row::placed;
pub(super) use row::{page, prompted, unsettled, write};

mod told;
pub(crate) use told::{Watching, Which};

fn kept(row: &Row, at: i32, session: SessionId) -> DbResult<(HostName, Kept)> {
    let root = |first: i32| {
        let peer = row.get::<Option<i64>>(at + first)?;
        let root = peer.zip(row.get::<Option<String>>(at + first + 1)?);
        root.ok_or_else(|| corrupt(format!("session {session} has no root")))
    };
    let deleted = row.get::<i64>(at + 6)? != 0;
    let kept = match enum_column(row, at + 1)? {
        PlaceKind::Scratch => Kept::Rooted(Rooted::Scratch),
        PlaceKind::Machine if deleted => Kept::Deleted(Role::Machine),
        PlaceKind::Own if deleted => Kept::Deleted(Role::Client),
        PlaceKind::Machine => {
            let (machine, workspace) = root(2)?;
            Kept::Rooted(Rooted::Machine {
                machine: MachineId(machine),
                workspace: TargetPath::new(workspace),
            })
        }
        PlaceKind::Own => {
            let (client, workspace) = root(4)?;
            let client = PeerId(client);
            Kept::Rooted(Rooted::Own { client, workspace })
        }
    };
    Ok((product(row.get(at)?)?, kept))
}

/// The product of `session` and what it is rooted on now, if a lookup of `scope` finds it,
/// by the rule every listing of the sessions reads by, of any product (`Scope::looked_up`,
/// `Bound::reached`).
pub(super) fn find(
    db: &Db,
    scope: &Scope,
    session: SessionId,
) -> DbResult<Option<(HostName, Kept)>> {
    let scope = scope.looked_up();
    let mut bound = Bound::default();
    // Of any product, so a session of one the server does not host is told so.
    let found = bound.reached(&scope);
    let id = bound.bind(session.to_string());
    let (sited, _) = scope.sited();
    let sql = format!("SELECT {sited} WHERE {found} AND s.id = {id}");
    // After the session's id and its peer's name.
    db.query_row(SqlText::Built(sql), bound.0, |row| kept(row, 2, session))
}
/// How many of its workspaces on a machine an account is offered at a time to start a new
/// session in.
const RECENT_WORKSPACES: usize = 8;

/// A page of the workspaces `account`'s sessions not being deleted are rooted in on
/// `machine`, each once, the one its newest such session was created in first: of two
/// created in one millisecond, the one recorded later. The first page, or the one after
/// `after`, with how many there are in all.
/// Of the sessions `scope` lists: a terminal's are in its own place, so it is answered
/// none.
pub(super) fn workspaces(
    db: &Db,
    scope: &Scope,
    machine: MachineId,
    after: Option<WorkspacesAfter>,
) -> DbResult<WorkspacesPage> {
    if let Some(Narrowed::Terminal { .. }) = scope.narrowed {
        return Ok(WorkspacesPage::default());
    }
    let mut bound = Bound::default();
    let found = bound.found(scope, Chats::Shown);
    let (account, machine) = (bound.bind(scope.account.0), bound.bind(machine.0));
    let after = after.map_or_else(String::new, |WorkspacesAfter { created, recorded }| {
        let (created, recorded) = (bound.bind(created), bound.bind(recorded));
        format!(" WHERE (created, recorded) < ({created}, {recorded})")
    });
    // One more than a page, which says whether another follows.
    let rows = bound.bind(RECENT_WORKSPACES + 1);
    // The account's sessions on the machine by their index, each looked up (`CROSS JOIN`
    // keeps that order), and of each workspace the one newest session whose creation and
    // record the next page goes on after, found once for the page and the count alike.
    // The count's one row holds the page's rows, none where the page is empty.
    let sql = format!(
        "WITH w AS MATERIALIZED (\
           SELECT workspace, created, recorded FROM (\
             SELECT h.workspace, s.created, s.recorded, \
               row_number() OVER (PARTITION BY h.workspace \
                 ORDER BY s.created DESC, s.recorded DESC) AS newest \
             FROM session_machine h CROSS JOIN session s ON s.id = h.session \
             WHERE h.account = {account} AND h.machine = {machine} AND {found}) \
           WHERE newest = 1) \
         SELECT (SELECT count(*) FROM w), p.workspace, p.created, p.recorded FROM (SELECT 1) \
         LEFT JOIN (SELECT * FROM w{after} ORDER BY created DESC, recorded DESC LIMIT {rows}) p \
         ORDER BY p.created DESC, p.recorded DESC"
    );
    let read = |row: &Row| {
        let total = row.get::<i64>(0)?;
        let workspace = row.get::<Option<String>>(1)?;
        let key = (row.get::<Option<i64>>(2)?).zip(row.get::<Option<i64>>(3)?);
        let shown = workspace.zip(key).map(|(workspace, (created, recorded))| {
            (
                TargetPath::new(workspace),
                WorkspacesAfter { created, recorded },
            )
        });
        Ok((total, shown))
    };
    let read = db.query(SqlText::Built(sql), bound.0, read)?;
    let total = read.first().map_or(0, |(total, _)| *total);
    let mut shown: Vec<_> = read.into_iter().filter_map(|(_, shown)| shown).collect();
    let next = (shown.len() > RECENT_WORKSPACES).then(|| shown[RECENT_WORKSPACES - 1].1);
    shown.truncate(RECENT_WORKSPACES);
    Ok(WorkspacesPage {
        workspaces: shown.into_iter().map(|(workspace, _)| workspace).collect(),
        total: u32::try_from(total).unwrap_or(u32::MAX),
        next,
    })
}

/// Mark `session`, if it is `account`'s, as being deleted, unless it is already:
/// whether it is `account`'s.
pub(super) fn mark(db: &Db, account: AccountId, session: SessionId) -> DbResult<bool> {
    let id = session.to_string();
    let sql = "SELECT 1 FROM session WHERE id = ?1 AND account = ?2";
    if (db.query_row(sql, params![id.clone(), account.0], |_| Ok(()))?).is_none() {
        return Ok(false);
    }
    let sql = "INSERT INTO session_deleting (session) VALUES (?1) ON CONFLICT DO NOTHING";
    db.execute(sql, params![id])?;
    Ok(true)
}

pub(super) fn deleting(db: &Db) -> DbResult<Vec<(AccountId, SessionId)>> {
    // `CROSS JOIN` keeps the order: the few marked, each looked up, not every session.
    let sql = "SELECT s.account, s.id FROM session_deleting x CROSS JOIN session s \
               ON s.id = x.session";
    db.query(sql, params![], |row| {
        Ok((AccountId(row.get(0)?), session(row.get(1)?)?))
    })
}

pub(super) fn recorded(db: &Db) -> DbResult<HashMap<AccountId, HashSet<SessionId>>> {
    let sql = "SELECT a.id, s.id FROM account a LEFT JOIN session s ON s.account = a.id";
    let rows = db.query(sql, params![], |row| {
        let id = row.get::<Option<String>>(1)?.map(session).transpose()?;
        Ok((AccountId(row.get(0)?), id))
    })?;
    let mut recorded = HashMap::<_, HashSet<_>>::new();
    for (account, session) in rows {
        recorded.entry(account).or_default().extend(session);
    }
    Ok(recorded)
}

pub(super) fn delete(db: &Db, session: SessionId) -> DbResult<()> {
    db.execute(
        "DELETE FROM session WHERE id = ?1",
        params![session.to_string()],
    )?;
    Ok(())
}

/// Keep the sessions rooted on `peer`, a machine or a client of `kind`, as sessions
/// whose root was deleted, for the turn that deletes the peer: it is deleted only once
/// no session is rooted on it.
pub(crate) fn uproot(db: &Db, kind: Role, peer: PeerId) -> DbResult<()> {
    let (keep, unroot) = match kind {
        Role::Machine => (
            "INSERT INTO session_root_deleted (session, place) \
             SELECT session, place FROM session_machine WHERE machine = ?1",
            "DELETE FROM session_machine WHERE machine = ?1",
        ),
        Role::Client => (
            "INSERT INTO session_root_deleted (session, place) \
             SELECT session, place FROM session_client WHERE client = ?1",
            "DELETE FROM session_client WHERE client = ?1",
        ),
    };
    db.execute(keep, params![peer.0])?;
    // Read as deleted while the peer still names them.
    let which = Which::Rooted {
        kind,
        peer,
        account: None,
    };
    placed(db, &which)?;
    db.execute(unroot, params![peer.0])?;
    Ok(())
}

/// Which sessions a connection lists, by the one rule every listing and lookup of them
/// reads by: its account's, not being deleted, of a product the server hosts, and of a
/// connection that is narrowed, only those it reaches. A machine or a client is named
/// only where it is the account's own, or a system machine granted to it.
#[derive(Clone)]
pub(super) struct Scope {
    pub(super) account: AccountId,
    pub(super) narrowed: Option<Narrowed>,
    pub(super) hosted: Vec<HostName>,
    /// Those of `hosted` whose profiles present their sessions as chats, which a list's
    /// chats are held by.
    pub(super) chats: Vec<HostName>,
}

/// The sessions of its account a connection that no sign-in admitted reaches: those of
/// its own product alone, rooted where it roots them.
#[derive(Clone)]
pub(super) enum Narrowed {
    /// A client's terminal: those the client rooted in the directory it serves.
    Terminal {
        client: PeerId,
        root: String,
        product: HostName,
    },
    /// A command line attached through a machine's key: those rooted on that machine.
    Machine { machine: PeerId, product: HostName },
}

impl Scope {
    pub(super) fn follow(self, changes: tokio::sync::broadcast::Receiver<RowChanges>) -> RowStream {
        RowStream {
            changes,
            presents: Box::new(move |row| self.presents(row)),
        }
    }

    /// How a list it reads presents `row`, of a session of its account's that is not
    /// being deleted, where it lists it at all: by the rule [`Bound::found`] reads by.
    fn presents(&self, row: &SessionRow) -> Option<Presentation> {
        let reached = match &self.narrowed {
            None => true,
            Some(Narrowed::Terminal {
                client,
                root,
                product,
            }) => {
                let rooted = match &row.site {
                    Site::Client {
                        client: rooted,
                        workspace,
                        ..
                    } => rooted.0 == client.0 && workspace == root,
                    _ => false,
                };
                rooted && row.product == *product
            }
            Some(Narrowed::Machine { machine, product }) => {
                let rooted = match &row.site {
                    Site::Machine { machine: on, .. } => on.0 == machine.0,
                    _ => false,
                };
                rooted && row.product == *product
            }
        };
        let listed = reached && self.hosted.contains(&row.product);
        listed.then(|| match self.chats.contains(&row.product) {
            true => Presentation::Chat,
            false => Presentation::Workbench,
        })
    }

    /// The scope a lookup of one session reads by: this one, but a terminal's, which looks
    /// across its account so that it can say where a session it does not list is rooted.
    fn looked_up(&self) -> Self {
        let narrowed = match &self.narrowed {
            Some(Narrowed::Terminal { .. }) => None,
            narrowed => narrowed.clone(),
        };
        Self {
            narrowed,
            ..self.clone()
        }
    }

    /// The tables the sessions are read from, and the columns `site_at` reads with them.
    /// `CROSS JOIN` keeps the order: a terminal's few, each looked up, not every one of
    /// the account's; and the sessions of one machine, or of one host, read by its own
    /// index, not every one of the account's.
    fn sited(&self) -> (&'static str, &'static str) {
        self.sited_on(None)
    }

    /// [`sited`](Self::sited), the sessions on `host` alone where it names one: the host
    /// is kept by what [`Bound::on`] adds.
    fn sited_on(&self, host: Option<HostId>) -> (&'static str, &'static str) {
        match (&self.narrowed, host) {
            (Some(Narrowed::Terminal { .. }), _) => (
                sited!("session_client t CROSS JOIN session s ON s.id = t.session"),
                "session_client t CROSS JOIN session s ON s.id = t.session",
            ),
            (None, None) => (sited!("session s"), "session s"),
            (Some(Narrowed::Machine { .. }), _) | (None, Some(HostId::Machine(_))) => (
                sited!("session_machine h CROSS JOIN session s ON s.id = h.session"),
                "session_machine h CROSS JOIN session s ON s.id = h.session",
            ),
            (None, Some(HostId::Client(_))) => (
                sited!("session_client h CROSS JOIN session s ON s.id = h.session"),
                "session_client h CROSS JOIN session s ON s.id = h.session",
            ),
        }
    }
}

/// The values a statement binds, each in the place its text names.
#[derive(Clone, Default)]
struct Bound(Vec<libsql::Value>);

impl Bound {
    /// Bind `value`, naming its place.
    fn bind<How>(&mut self, value: impl skyhook::db::Sql<How>) -> String {
        self.0.push(value.sql());
        format!("?{}", self.0.len())
    }

    /// What keeps the sessions of the tables [`Scope::sited_on`] names for the host of
    /// `on` to those rooted where it says, after the rest of `WHERE`.
    fn on(&mut self, scope: &Scope, on: Option<&OnHost>) -> String {
        let Some(on) = on else {
            return String::new();
        };
        // Where the tables do not read the host's own, its columns are the joins
        // `rooted!` makes, empty for a session rooted elsewhere.
        let (host, workspace) = match (&scope.narrowed, on.host()) {
            (Some(Narrowed::Terminal { .. }), HostId::Machine(machine)) => {
                (format!(" AND m.machine = {}", self.bind(machine.0)), "m")
            }
            (Some(Narrowed::Terminal { .. }), HostId::Client(client)) => {
                (format!(" AND t.client = {}", self.bind(client.0)), "m")
            }
            (Some(Narrowed::Machine { .. }), HostId::Machine(machine)) => {
                (format!(" AND h.machine = {}", self.bind(machine.0)), "h")
            }
            (Some(Narrowed::Machine { .. }), HostId::Client(client)) => {
                (format!(" AND c.client = {}", self.bind(client.0)), "h")
            }
            (None, HostId::Machine(machine)) => {
                let account = self.bind(scope.account.0);
                let machine = self.bind(machine.0);
                (
                    format!(" AND h.account = {account} AND h.machine = {machine}"),
                    "h",
                )
            }
            (None, HostId::Client(client)) => {
                (format!(" AND h.client = {}", self.bind(client.0)), "h")
            }
        };
        match on {
            OnHost::Host(_) => host,
            OnHost::Workspace {
                workspace: path, ..
            } => {
                let path = self.bind(path.as_str());
                format!("{host} AND {workspace}.workspace = {path}")
            }
        }
    }

    /// Check the hosted products and the list's presentation together, before matching
    /// any search text. Only `OnlyAsking` also depends on the individual row's state.
    fn found(&mut self, scope: &Scope, chats: Chats) -> String {
        let mut found = self.reached(scope);
        let products = scope.hosted.iter().filter(|product| match chats {
            Chats::Shown | Chats::OnlyAsking => true,
            Chats::Hidden => !scope.chats.contains(product),
            Chats::Only => scope.chats.contains(product),
        });
        let mut bind = |product: &HostName| self.bind(product.as_str());
        let hosted = products.map(&mut bind).collect::<Vec<_>>().join(", ");
        // `+` keeps the products to a check of each row the order's index reads. Only a
        // list of chats alone uses a lookup by product in place of that order's range.
        let check = if chats == Chats::Only { "" } else { "+" };
        found += &format!(" AND {check}s.product IN ({hosted})");
        if chats == Chats::OnlyAsking {
            let products = scope.chats.iter().map(bind).collect::<Vec<_>>().join(", ");
            let asking = self.bind(row::rank(StateGroup::NeedsYou));
            found += &format!(" AND (+s.product NOT IN ({products}) OR s.state = {asking})");
        }
        found
    }

    /// What keeps the sessions `scope` reaches, after `WHERE`, of any product: its
    /// account's, not being deleted, narrowed as its connection is.
    fn reached(&mut self, scope: &Scope) -> String {
        let mut found = format!("s.account = {}", self.bind(scope.account.0));
        match &scope.narrowed {
            None => {}
            Some(Narrowed::Terminal {
                client,
                root,
                product,
            }) => {
                let (client, root) = (self.bind(client.0), self.bind(root.as_str()));
                let product = self.bind(product.as_str());
                found += &format!(
                    " AND t.client = {client} AND t.workspace = {root} AND s.product = {product}"
                );
            }
            // By the account's own index of its sessions on machines.
            Some(Narrowed::Machine { machine, product }) => {
                let (account, machine) = (self.bind(scope.account.0), self.bind(machine.0));
                let product = self.bind(product.as_str());
                found += &format!(
                    " AND h.account = {account} AND h.machine = {machine} \
                     AND s.product = {product}"
                );
            }
        }
        found += " AND NOT EXISTS (SELECT 1 FROM session_deleting x WHERE x.session = s.id)";
        found
    }
}

/// Each session `scope` lists, oldest first, with the product that created it and where
/// it is rooted, or only `one` where it names one.
pub(super) fn list(
    db: &Db,
    scope: &Scope,
    one: Option<SessionId>,
) -> DbResult<Vec<(SessionId, HostName, Site)>> {
    let mut bound = Bound::default();
    let mut found = bound.found(scope, Chats::Shown);
    let order = match one {
        Some(one) => {
            found += &format!(" AND s.id = {}", bound.bind(one.to_string()));
            ""
        }
        None => " ORDER BY s.created",
    };
    let (sited, _) = scope.sited();
    let sql = format!("SELECT {sited} WHERE {found}{order}");
    db.query(SqlText::Built(sql), bound.0, |row| site_at(row, 0))
}

/// Where a session is rooted whose root, a peer of `kind`, was deleted.
fn deleted(kind: Role) -> Site {
    Site::Deleted(match kind {
        Role::Machine => Uprooted::Machine,
        Role::Client => Uprooted::Client,
    })
}

/// The session whose `sited!` columns start at `at`, its product, and where it is rooted
/// as its account may see it.
fn site_at(row: &Row, at: i32) -> DbResult<(SessionId, HostName, Site)> {
    let id = session(row.get(at)?)?;
    let name = row.get::<Option<String>>(at + 1)?;
    let (product, kept) = kept(row, at + 2, id)?;
    let site = match kept {
        Kept::Rooted(Rooted::Scratch) => Site::Scratch,
        Kept::Deleted(kind) => deleted(kind),
        Kept::Rooted(Rooted::Machine { machine, workspace }) => Site::Machine {
            machine,
            name,
            workspace,
        },
        Kept::Rooted(Rooted::Own { client, workspace }) => Site::Client {
            client: ClientId(client.0),
            name: name.ok_or_else(|| corrupt(format!("client {client} is not {id}'s")))?,
            workspace,
        },
    };
    Ok((id, product, site))
}

#[cfg(test)]
mod tests {

    use crate::account::{Role, tests::account, tests::caller, tests::name};
    use crate::link::MachineSettings;
    use crate::sessions::machine::tests::{on, system, workspace};
    use crate::sessions::own::tests::{SPEAKS, directory, registered, tether};
    use crate::sessions::tests::{Hosted, open};
    use crate::tests::bounded;
    use skyhook::db::Db;
    use skyhook_display::identity::SessionId;
    use skyhook_display::{
        Direction, List, ListQuery, Order, PageRows, Shutdown, SortKey, Start, Workspaces,
    };

    /// A list sorted by place follows what the row of a session on a machine says of it
    /// as that changes, read a row a page both ways: the machine's new name, its name gone
    /// as the account may no longer use it and back as it may again, and the machine
    /// deleted, each moving the session past one on the server.
    #[tokio::test]
    async fn a_list_by_place_follows_what_its_rows_say_of_their_machine() {
        let hosted = Hosted::start().await;
        let mut daemon = system(&hosted, "box", &["alice"]).await;
        let alice = hosted.connect("alice").await;
        let workspaces = tempfile::tempdir().unwrap();
        let place = on(daemon.id, &workspace(workspaces.path()));
        let viewer = open(&alice, place, None).await.unwrap();
        let machine = viewer.facts().id;
        bounded(viewer.call(Shutdown)).await.unwrap();
        drop(viewer);
        let account = caller(&hosted.app.accounts, "alice").await.account.id;
        let server = SessionId::from_bytes([1; 16]);
        let keep = move |db: &Db| {
            let (product, rooted) = ("skyhook".parse().unwrap(), super::Rooted::Scratch);
            super::insert(db, (account, server), &product, &rooted)
        };
        hosted.app.layers.system.write(keep).await.unwrap();
        let ordered = async |first: SessionId, then: SessionId| {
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
        };
        ordered(machine, server).await;
        let admin = caller(&hosted.app.accounts, "root").await.admin().unwrap();
        let links = &hosted.app.links;
        let settings = MachineSettings {
            name: Some("zeta".parse().unwrap()),
            ..MachineSettings::default()
        };
        bounded(links.set(admin, daemon.id.into(), settings))
            .await
            .unwrap();
        ordered(server, machine).await;
        let withdrawn = bounded(links.withdraw(admin, daemon.id.into(), name("alice"))).await;
        bounded(withdrawn.unwrap()).await;
        ordered(machine, server).await;
        bounded(links.grant(admin, daemon.id.into(), name("alice")))
            .await
            .unwrap();
        ordered(server, machine).await;
        daemon.stop(&alice).await;
        let machine_role = crate::link::Role::Machine;
        let revoked = bounded(links.revoke(admin, machine_role, daemon.id.into())).await;
        bounded(revoked.unwrap()).await;
        let deleted = bounded(links.delete(admin, machine_role, daemon.id.into())).await;
        bounded(deleted.unwrap()).await;
        ordered(machine, server).await;
    }

    /// An account is offered the workspaces its own sessions on a machine were rooted
    /// in, each once, by its newest session, the later recorded of two created together,
    /// the newest first, and never another account's or one only a session being deleted
    /// is rooted in, a page at a time, each with how many there are; a terminal, which
    /// roots nothing on a machine, none.
    #[tokio::test]
    async fn a_machines_recent_workspaces_are_the_accounts_own_newest_first() {
        let hosted = Hosted::start().await;
        account(&hosted.app.accounts, "bob", Role::User).await;
        let daemon = system(&hosted, "peer", &["alice", "bob"]).await;
        let (alice, bob) = (hosted.connect("alice").await, hosted.connect("bob").await);
        let workspaces = tempfile::tempdir().unwrap();
        let at = |name: String| {
            let path = workspaces.path().join(name);
            std::fs::create_dir(&path).unwrap();
            workspace(&path)
        };
        let [older, newer, other, deleting] = ["b", "a", "c", "d"].map(|name| at(name.into()));
        // A page's worth more of alice's after the first two, each newer.
        let later: Vec<_> = (0..super::RECENT_WORKSPACES)
            .map(|n| at(format!("e{n}")))
            .collect();
        let alices = [&older, &newer].into_iter().map(|path| (&alice, path));
        let opening = (alices.chain([(&bob, &other), (&alice, &deleting)]))
            .chain(later.iter().map(|path| (&alice, path)))
            .chain([(&alice, &older)]);
        let mut opened = Vec::new();
        for (sessions, workspace) in opening {
            let viewer = open(sessions, on(daemon.id, workspace), None).await;
            opened.push(viewer.unwrap().facts().id);
        }
        let alice_id = caller(&hosted.app.accounts, "alice").await.account.id;
        let (deleted, earlier) = (opened[3], opened[opened.len() - 1].to_string());
        let mark = move |db: &Db| {
            // Created together, they are ordered as they were recorded; the one recorded
            // last but created before them leaves its workspace where its newest session is.
            db.execute("UPDATE session SET created = 0", Vec::new())?;
            let sql = "UPDATE session SET created = -1 WHERE id = ?1";
            db.execute(sql, skyhook::db::params![earlier])?;
            super::mark(db, alice_id, deleted)
        };
        assert!(hosted.app.layers.system.write(mark).await.unwrap());
        let recent = async |sessions: &skyhook::display::Sessions, after| {
            let workspaces = Workspaces {
                machine: daemon.id,
                after,
            };
            bounded(sessions.call(workspaces)).await.unwrap()
        };
        let first = recent(&alice, None).await;
        let newest = Vec::from_iter(later.iter().rev().cloned());
        assert_eq!((first.workspaces, first.total), (newest, 10));
        let rest = recent(&alice, first.next).await;
        assert_eq!((rest.workspaces, rest.total), (vec![newer, older], 10));
        assert_eq!(rest.next, None);
        assert_eq!(recent(&bob, None).await.workspaces, [other]);
        let identity = registered(&hosted, "alice").await;
        let (_root, root) = directory();
        let terminal = tether(&hosted, &identity, &root, SPEAKS).await.unwrap();
        let none = recent(&terminal.sessions, None).await;
        assert_eq!(none, Default::default());
    }
}
