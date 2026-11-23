//! The sessions the system store keeps: whose each is, its product, and where its root
//! works.

use std::collections::{BTreeSet, HashMap, HashSet};

use chrono::Utc;
use libsql::Row;
use skyhook::db::{Db, DbResult, corrupt, enum_column, params};
use skyhook_display::{
    ClientId, MachineId, Place, PlaceKind, Site, Uprooted,
    identity::{HostName, SessionId},
};
use skyhook_worker::op::TargetPath;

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

pub(super) fn insert(
    db: &Db,
    account: AccountId,
    session: SessionId,
    product: &HostName,
    rooted: &Rooted,
    mcp: &BTreeSet<String>,
) -> DbResult<()> {
    let id = session.to_string();
    db.execute(
        "INSERT INTO session (id, account, product, place, created) VALUES (?1, ?2, ?3, ?4, ?5)",
        params![
            id.clone(),
            account.0,
            product.as_str(),
            rooted.place().kind(),
            Utc::now().timestamp_millis()
        ],
    )?;
    for server in mcp {
        let sql = "INSERT INTO session_mcp (session, server) VALUES (?1, ?2)";
        db.execute(sql, params![id.clone(), server.as_str()])?;
    }
    match rooted {
        Rooted::Machine { machine, workspace } => {
            let sql =
                "INSERT INTO session_machine (session, machine, workspace) VALUES (?1, ?2, ?3)";
            db.execute(sql, params![id, machine.0, workspace.as_str()])?;
        }
        Rooted::Own { client, workspace } => {
            let sql = "INSERT INTO session_client (session, client, workspace) VALUES (?1, ?2, ?3)";
            db.execute(sql, params![id, client.0, workspace.as_str()])?;
        }
        Rooted::Scratch => {}
    }
    Ok(())
}

pub(super) fn mcp(db: &Db, account: AccountId, session: SessionId) -> DbResult<BTreeSet<String>> {
    let sql = "SELECT m.server FROM session_mcp m JOIN session s ON s.id = m.session \
               WHERE s.id = ?1 AND s.account = ?2";
    let named = params![session.to_string(), account.0];
    let servers = db.query(sql, named, |row| Ok(row.get(0)?))?;
    Ok(servers.into_iter().collect())
}

fn product(text: String) -> DbResult<HostName> {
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
            "s.product, s.place, m.machine, m.workspace, c.client, c.workspace, \
             d.session IS NOT NULL FROM ",
            $from,
            " LEFT JOIN session_machine m ON m.session = s.id \
             LEFT JOIN session_client c ON c.session = s.id \
             LEFT JOIN session_root_deleted d ON d.session = s.id"
        )
    };
}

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

/// The product of `session` and what it is rooted on now, if it is `account`'s and not
/// being deleted.
pub(super) fn find(
    db: &Db,
    account: AccountId,
    session: SessionId,
) -> DbResult<Option<(HostName, Kept)>> {
    let sql = concat!(
        "SELECT ",
        rooted!("session s"),
        " WHERE s.id = ?1 AND s.account = ?2 AND NOT EXISTS \
         (SELECT 1 FROM session_deleting x WHERE x.session = s.id)"
    );
    let named = params![session.to_string(), account.0];
    db.query_row(sql, named, |row| kept(row, 0, session))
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
/// no session is rooted on it. Answers the accounts whose sessions these are.
pub(crate) fn uproot(db: &Db, kind: Role, peer: PeerId) -> DbResult<Vec<AccountId>> {
    let (owners, keep, unroot) = match kind {
        Role::Machine => (
            "SELECT DISTINCT s.account FROM session_machine r \
             JOIN session s ON s.id = r.session WHERE r.machine = ?1",
            "INSERT INTO session_root_deleted (session, place) \
             SELECT session, place FROM session_machine WHERE machine = ?1",
            "DELETE FROM session_machine WHERE machine = ?1",
        ),
        Role::Client => (
            "SELECT DISTINCT s.account FROM session_client r \
             JOIN session s ON s.id = r.session WHERE r.client = ?1",
            "INSERT INTO session_root_deleted (session, place) \
             SELECT session, place FROM session_client WHERE client = ?1",
            "DELETE FROM session_client WHERE client = ?1",
        ),
    };
    let owners = db.query(owners, params![peer.0], |row| Ok(AccountId(row.get(0)?)))?;
    db.execute(keep, params![peer.0])?;
    db.execute(unroot, params![peer.0])?;
    Ok(owners)
}

/// Each of `account`'s sessions not being deleted, with the product that created it and
/// where it is rooted, or only `one` where it names one; where `terminal` names a client's
/// terminal, the directory it serves and its product, only those of that product the
/// client rooted in that directory. A machine or a client is named only where it is the
/// account's own, or a system machine granted to it.
pub(super) fn list(
    db: &Db,
    account: AccountId,
    terminal: Option<(PeerId, &str, &HostName)>,
    one: Option<SessionId>,
) -> DbResult<Vec<(SessionId, HostName, Site)>> {
    macro_rules! viewable {
        ($from:literal $($filter:literal)*) => {
            concat!(
                "SELECT s.id, p.name, ",
                rooted!($from),
                " LEFT JOIN peer p ON p.id = coalesce(m.machine, c.client) AND (p.account = s.account \
             OR EXISTS (SELECT 1 FROM machine_grant g WHERE g.machine = p.id \
             AND g.account = s.account)) \
             WHERE s.account = ?1 \
             AND NOT EXISTS (SELECT 1 FROM session_deleting x WHERE x.session = s.id)",
                $($filter,)*
            )
        };
    }
    // A text for each, as a statement is planned before it is bound: `?2 IS NULL OR`
    // would read every one of the account's sessions to find a terminal's, or one.
    // `CROSS JOIN` keeps the order: the terminal's few, each looked up.
    let (sql, values) = match (terminal, one) {
        (None, None) => (
            viewable!("session s" " ORDER BY s.created"),
            params![account.0],
        ),
        (None, Some(one)) => (
            viewable!("session s" " AND s.id = ?2"),
            params![account.0, one.to_string()],
        ),
        (Some((client, workspace, own)), None) => (
            viewable!(
                "session_client t CROSS JOIN session s ON s.id = t.session"
                " AND t.client = ?2 AND t.workspace = ?3 AND s.product = ?4 ORDER BY s.created"
            ),
            params![account.0, client.0, workspace, own.as_str()],
        ),
        (Some((client, workspace, own)), Some(one)) => (
            viewable!(
                "session s"
                " AND c.client = ?2 AND c.workspace = ?3 AND s.product = ?4 AND s.id = ?5"
            ),
            params![
                account.0,
                client.0,
                workspace,
                own.as_str(),
                one.to_string()
            ],
        ),
    };
    db.query(sql, values, |row| {
        let id = session(row.get(0)?)?;
        let name = row.get::<Option<String>>(1)?;
        let (product, kept) = kept(row, 2, id)?;
        let site = match kept {
            Kept::Rooted(Rooted::Scratch) => Site::Scratch,
            Kept::Deleted(Role::Machine) => Site::Deleted(Uprooted::Machine),
            Kept::Deleted(Role::Client) => Site::Deleted(Uprooted::Client),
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
    })
}
