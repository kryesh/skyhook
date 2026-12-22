//! The sessions the system store keeps: whose each is, its product, where its root
//! works, and its list row.

use std::collections::{HashMap, HashSet};

use chrono::Utc;
use libsql::Row;
use skyhook::db::{Db, DbResult, SqlText, corrupt, enum_column, params, utf8};
use skyhook::display::local::{RowChanges, RowStream};
use skyhook_base::path::TargetPath;
use skyhook_display::{
    Chats, ClientId, HostId, MachineId, Place, PlaceKind, SessionRow, Site, StateGroup, Uprooted,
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
    pub(super) fn key(&self) -> (Option<i64>, &str) {
        match self {
            Self::Scratch => (None, ""),
            Self::Own { client, workspace } => (Some(client.0), workspace),
            Self::Machine { machine, workspace } => (Some(machine.0), workspace.as_str()),
        }
    }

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
pub(super) use row::{page, prompted, reads_back, unsettled, write};

mod told;
pub(super) use told::watched;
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

/// Take the machine, if any, with the record it belongs to. Only the deletion
/// that actually removes the record can then ask that machine to drop snapshots.
pub(super) fn delete(db: &Db, session: SessionId) -> DbResult<Option<PeerId>> {
    let id = session.to_string();
    let machine = db.query_row(
        "SELECT machine FROM session_machine WHERE session = ?1",
        params![id.clone()],
        |row| Ok(PeerId(row.get(0)?)),
    )?;
    db.execute("DELETE FROM session WHERE id = ?1", params![id])?;
    Ok(machine)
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

    /// Keep just the sessions of `host` in the tables [`Scope::sited_on`] names,
    /// and of `path` there if given.
    fn on(&mut self, scope: &Scope, host: HostId, path: Option<&str>) -> String {
        let (mut found, root) = match (&scope.narrowed, host) {
            (Some(Narrowed::Terminal { .. }), HostId::Machine(_))
            | (Some(Narrowed::Machine { .. }), HostId::Client(_)) => return " AND 0".into(),
            (Some(Narrowed::Terminal { .. }), HostId::Client(client)) => {
                (format!(" AND t.client = {}", self.bind(client.0)), "t")
            }
            (Some(Narrowed::Machine { .. }), HostId::Machine(machine)) => {
                (format!(" AND h.machine = {}", self.bind(machine.0)), "h")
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
        if let Some(path) = path {
            found += &format!(" AND {root}.workspace = {}", self.bind(path));
        }
        found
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
