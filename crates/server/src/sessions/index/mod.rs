//! The sessions the system store keeps: whose each is, its product, where its root
//! works, and its list row.

use std::collections::{HashMap, HashSet};

use chrono::Utc;
use skyhook::db::{Cell, Cells, Db, DbResult, Selected, SqlText, corrupt, params, spelling};
use skyhook::display::local::{RowChanges, RowStream};
use skyhook_base::path::TargetPath;
use skyhook_display::{
    Chats, ClientId, HostId, MachineId, Place, PlaceKind, PlaceOrder, SessionRow, Site, StateGroup,
    Uprooted,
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
    let (peer, workspace) = rooted.key();
    let mut values = params![
        id,
        account.0,
        product.as_str(),
        rooted.place().kind(),
        peer,
        peer.map(|_| workspace),
        created
    ];
    // The journal already exists, but nothing has published its first summary yet.
    values.extend(row::cells(&row::fresh(created), None));
    db.execute(row::INSERT, values)?;
    placed(db, &Which::Session(account, session))
}

fn product(cells: &mut Cells<'_>) -> DbResult<HostName> {
    let text =
        std::str::from_utf8(cells.bytes()?).map_err(|_| corrupt("a product name is not text"))?;
    text.parse()
        .map_err(|_| corrupt(format!("`{text}` names no product")))
}

struct SessionKey(SessionId);

impl Cell for SessionKey {
    fn take(cells: &mut Cells<'_>) -> DbResult<Self> {
        let text = cells.text()?;
        text.parse()
            .map(Self)
            .map_err(|_| corrupt(format!("`{text}` names no session")))
    }
}

/// Each session's id, its peer's name where the session's account may see it (its own, or a
/// system machine granted it), its product and what [`Sited::kept`] reads its root from.
const SITED: &str = "s.id, p.name, CAST(s.product AS BLOB), s.place, s.peer, s.workspace";

/// What [`SITED`] joins to `session s`.
const PEER: &str = "LEFT JOIN peer p ON p.id = s.peer AND (p.account = s.account \
     OR EXISTS (SELECT 1 FROM machine_grant g WHERE g.machine = p.id AND g.account = s.account))";

mod row;
pub(crate) use row::placed;
pub(super) use row::{page, prompted, reads_back, unsettled, write};

mod told;
pub(super) use told::watched;
pub(crate) use told::{Watching, Which};

/// The product and root following the id and name in [`SITED`].
#[derive(Selected)]
struct Sited {
    #[select(with = product)]
    product: HostName,
    #[select(with = spelling)]
    place: PlaceKind,
    peer: Option<PeerId>,
    workspace: Option<String>,
}

impl Sited {
    fn kept(self) -> (HostName, Kept) {
        let root = self.peer.zip(self.workspace);
        let kept = match (self.place, root) {
            (PlaceKind::Scratch, _) => Kept::Rooted(Rooted::Scratch),
            (PlaceKind::Machine, None) => Kept::Deleted(Role::Machine),
            (PlaceKind::Own, None) => Kept::Deleted(Role::Client),
            (PlaceKind::Machine, Some((machine, workspace))) => Kept::Rooted(Rooted::Machine {
                machine: machine.into(),
                workspace: TargetPath::new(workspace),
            }),
            (PlaceKind::Own, Some((client, workspace))) => {
                Kept::Rooted(Rooted::Own { client, workspace })
            }
        };
        (self.product, kept)
    }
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
    let sql = format!("SELECT {SITED} FROM session s {PEER} WHERE {found} AND s.id = {id}");
    // After the session's id and its peer's name.
    db.query_row(SqlText::Built(sql), bound.0, |row| {
        Ok(Cells::from(row, 2).read::<Sited>()?.kept())
    })
}

/// Mark `session`, if it is `account`'s, as being deleted, unless it is already:
/// whether it is `account`'s.
pub(super) fn mark(db: &Db, account: AccountId, session: SessionId) -> DbResult<bool> {
    let sql = "SELECT recorded FROM session WHERE id = ?1 AND account = ?2";
    let values = params![session.to_string(), account.0];
    let Some(recorded) = db.select_one::<i64>(sql, values)? else {
        return Ok(false);
    };
    let sql = "INSERT INTO session_deleting (session) VALUES (?1) ON CONFLICT DO NOTHING";
    db.execute(sql, params![recorded])?;
    Ok(true)
}

pub(super) fn deleting(db: &Db) -> DbResult<Vec<(AccountId, SessionId)>> {
    // `CROSS JOIN` keeps the order: the few marked, each looked up, not every session.
    let sql = "SELECT s.account, s.id FROM session_deleting x CROSS JOIN session s \
               ON s.recorded = x.session";
    db.query(sql, params![], |row| {
        let (account, SessionKey(id)) = Cells::of(row).read()?;
        Ok((account, id))
    })
}

pub(super) fn recorded(db: &Db) -> DbResult<HashMap<AccountId, HashSet<SessionId>>> {
    let sql = "SELECT a.id, s.id FROM account a LEFT JOIN session s ON s.account = a.id";
    let rows = db.select::<(AccountId, Option<SessionKey>)>(sql, params![])?;
    let mut recorded = HashMap::<_, HashSet<_>>::new();
    for (account, session) in rows {
        recorded
            .entry(account)
            .or_default()
            .extend(session.map(|id| id.0));
    }
    Ok(recorded)
}

/// Take the machine, if any, with the record it belongs to. Only the deletion
/// that actually removes the record can then ask that machine to drop snapshots.
pub(super) fn delete(db: &Db, session: SessionId) -> DbResult<Option<PeerId>> {
    let sql = "DELETE FROM session WHERE id = ?1 RETURNING iif(place = 'machine', peer, NULL)";
    let machine = db.select_one(sql, params![session.to_string()])?;
    Ok(machine.flatten())
}

/// Keep the sessions rooted on `peer`, a machine or a client of `kind`, as sessions
/// whose root was deleted, for the turn that deletes the peer: it is deleted only once
/// no session is rooted on it.
pub(crate) fn uproot(db: &Db, kind: Role, peer: PeerId) -> DbResult<()> {
    let PlaceOrder { name, path } = PlaceOrder::of(&deleted(kind));
    let sql = "UPDATE session SET peer = NULL, workspace = NULL, root_name = ?2, root_path = ?3 \
               WHERE peer = ?1";
    db.execute(sql, params![peer.0, name, path]).map(drop)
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
}

/// What keeps a session that is not being deleted: by its number, which every index holds.
const NOT_DELETING: &str = " AND s.recorded NOT IN (SELECT session FROM session_deleting)";

/// The values a statement binds, each in the place its text names.
#[derive(Clone, Default)]
struct Bound(Vec<libsql::Value>);

impl Bound {
    /// Bind `value`, naming its place.
    fn bind<How>(&mut self, value: impl skyhook::db::Sql<How>) -> String {
        self.0.push(value.sql());
        format!("?{}", self.0.len())
    }

    /// Keep just the sessions of `host`, and of `path` there if given.
    fn on(&mut self, host: HostId, path: Option<&str>) -> String {
        let (place, peer) = match host {
            HostId::Machine(machine) => (PlaceKind::Machine, machine.0),
            HostId::Client(client) => (PlaceKind::Own, client.0),
        };
        let (place, peer) = (self.bind(place), self.bind(peer));
        let mut found = format!(" AND s.place = {place} AND s.peer = {peer}");
        if let Some(path) = path {
            found += &format!(" AND s.workspace = {}", self.bind(path));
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
                found += &self.on(HostId::Client(ClientId(client.0)), Some(root));
                found += &format!(" AND s.product = {}", self.bind(product.as_str()));
            }
            Some(Narrowed::Machine { machine, product }) => {
                found += &self.on(HostId::Machine((*machine).into()), None);
                found += &format!(" AND s.product = {}", self.bind(product.as_str()));
            }
        }
        found + NOT_DELETING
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
    let sql = format!("SELECT {SITED} FROM session s {PEER} WHERE {found}{order}");
    db.query(SqlText::Built(sql), bound.0, |row| {
        site(&mut Cells::of(row))
    })
}

/// Where a session is rooted whose root, a peer of `kind`, was deleted.
fn deleted(kind: Role) -> Site {
    Site::Deleted(match kind {
        Role::Machine => Uprooted::Machine,
        Role::Client => Uprooted::Client,
    })
}

/// The session [`SITED`] names, its product and where it is rooted as its account may see it.
fn site(cells: &mut Cells<'_>) -> DbResult<(SessionId, HostName, Site)> {
    let (SessionKey(id), name) = cells.read::<(_, Option<String>)>()?;
    let (product, kept) = cells.read::<Sited>()?.kept();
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
