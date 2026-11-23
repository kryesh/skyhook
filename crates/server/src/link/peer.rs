//! The peers enrolled with the server, as its store keeps them and its API shows them,
//! and what an admin and a peer's own account may change about them.

use std::{
    collections::{BTreeMap, HashSet},
    fmt,
};

use skyhook_base::decode::Layer;
use skyhook_config::target::{Endpoint, Source, TargetDefinition};
use skyhook_display::wire::Changed;

use chrono::{DateTime, Utc};
use libsql::Row;
use serde::{Deserialize, Serialize};
use skyhook::db::{Db, DbResult, bytes, corrupt, enum_column, params};
use skyhook_base::{
    enums::{Kinds, NamedEnum},
    hex::Digest,
};
use skyhook_display::{Closure, MachineId};
use skyhook_link::{PublicKey, Purpose, Version};
use skyhook_worker::{op::TargetPath, target::Platform};

use super::{Error, Links, VERSION, online::Scope};
use crate::{
    account::{self, Account, AccountId, AccountName, Leave},
    store::time,
};

/// The name a peer is listed by, a machine's or a client's alike: clients may share one.
pub(crate) use skyhook_config::target::MachineName;

/// What a peer is to the server: a machine's daemon, the system's or an account's own,
/// or a command line registered to an account, which it acts as.
pub(crate) use skyhook_link::Role;

/// Whose a peer is, with the account named as `A`: by its id, or as a listing shows it,
/// by its name.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Kinds)]
#[kinds(name = OwnerKind)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Owner<A = AccountId> {
    /// The system's: a machine, which admins grant accounts the use of.
    System,
    Account(A),
}

impl Owner {
    fn stored(account: Option<i64>) -> Self {
        account.map_or(Self::System, |account| Self::Account(AccountId(account)))
    }

    pub(super) fn account(self) -> Option<i64> {
        match self {
            Self::System => None,
            Self::Account(account) => Some(account.0),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Class {
    Machine(Owner),
    /// A client of this account, which it acts as.
    Client(AccountId),
}

impl Class {
    pub(super) fn kind(self) -> Role {
        match self {
            Self::Machine(_) => Role::Machine,
            Self::Client(_) => Role::Client,
        }
    }

    pub(super) fn owner(self) -> Owner {
        match self {
            Self::Machine(owner) => owner,
            Self::Client(account) => Owner::Account(account),
        }
    }

    fn stored(kind: Role, account: Option<i64>) -> DbResult<Self> {
        match (kind, Owner::stored(account)) {
            (Role::Machine, owner) => Ok(Self::Machine(owner)),
            (Role::Client, Owner::Account(account)) => Ok(Self::Client(account)),
            (Role::Client, Owner::System) => Err(corrupt("a client has no account")),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, NamedEnum)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Status {
    Enrolled,
    /// Refused from now on, whatever enrolment token its key comes with.
    Revoked,
}

/// Whether a machine is a target of the sessions of the accounts that may use it. A hidden
/// one still roots sessions.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, NamedEnum)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Visibility {
    Visible,
    Hidden,
}

/// Names one peer, of either kind. An id is never given twice.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Deserialize, Serialize)]
#[serde(transparent)]
pub(crate) struct PeerId(pub(crate) i64);

impl fmt::Display for PeerId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(formatter)
    }
}

impl From<MachineId> for PeerId {
    fn from(machine: MachineId) -> Self {
        Self(machine.0)
    }
}

impl From<PeerId> for MachineId {
    fn from(machine: PeerId) -> Self {
        Self(machine.0)
    }
}

#[derive(Clone, Debug)]
pub(crate) struct Admitted {
    pub(crate) id: PeerId,
    pub(crate) class: Class,
    pub(crate) name: MachineName,
}

pub(super) enum Kept {
    Unknown,
    /// The key is a peer's of a kind that makes no connection of that purpose.
    Elsewhere(Role),
    Revoked,
    Enrolled(Admitted),
}

impl Kept {
    pub(super) fn of(db: &Db, key: &PublicKey, purpose: Purpose) -> DbResult<Self> {
        let sql = "SELECT id, account, name, status, kind FROM peer WHERE public_key = ?1";
        let kept = db.query_row(sql, params![&key.as_bytes()[..]], |row| {
            let kind: Role = enum_column(row, 4)?;
            let connects = match purpose {
                Purpose::Control(role) => kind == role,
                Purpose::Display => kind == Role::Client,
                Purpose::Stream => true,
            };
            if !connects {
                return Ok(Self::Elsewhere(kind));
            }
            Ok(match enum_column(row, 3)? {
                Status::Revoked => Self::Revoked,
                Status::Enrolled => Self::Enrolled(Admitted {
                    id: PeerId(row.get(0)?),
                    class: Class::stored(kind, row.get(1)?)?,
                    name: name(row.get(2)?)?,
                }),
            })
        })?;
        Ok(kept.unwrap_or(Self::Unknown))
    }
}

/// Whether `peer`'s key admits it, or none once the peer is deleted: no other peer ever
/// takes its id.
pub(super) fn status(db: &Db, peer: PeerId) -> DbResult<Option<Status>> {
    let sql = "SELECT status FROM peer WHERE id = ?1";
    db.query_row(sql, params![peer.0], |row| enum_column(row, 0))
}

/// The accounts that may use the machine `machine`: its owner, or those the system's is
/// granted to. None for a client.
pub(super) fn users(db: &Db, machine: PeerId) -> DbResult<Vec<AccountId>> {
    let sql = "SELECT account FROM peer WHERE id = ?1 AND kind = ?2 AND account IS NOT NULL \
               UNION SELECT account FROM machine_grant WHERE machine = ?1";
    db.query(sql, params![machine.0, Role::Machine], |row| {
        Ok(AccountId(row.get(0)?))
    })
}

fn name(stored: String) -> DbResult<MachineName> {
    (stored.parse()).map_err(|_| corrupt(format!("{stored:?} is no peer's name")))
}

pub(super) fn taken(
    db: &Db,
    owner: Owner,
    name: &MachineName,
    except: Option<PeerId>,
) -> DbResult<bool> {
    let sql = "SELECT 1 FROM peer WHERE kind = ?1 AND status = ?2 AND account IS ?3 \
               AND name = ?4 AND id IS NOT ?5";
    let values = params![
        Role::Machine,
        Status::Enrolled,
        owner.account(),
        name.as_str(),
        except.map(|peer| peer.0)
    ];
    Ok(db.query_row(sql, values, |_| Ok(()))?.is_some())
}

fn number(stored: i64) -> DbResult<u32> {
    u32::try_from(stored).map_err(|_| corrupt(format!("{stored} is no version number")))
}

/// The versions a peer stated when the server last refused it for them, beside the
/// server's own.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct OutOfDate {
    pub(crate) speaks: Version,
    pub(crate) server: Version,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct Peer {
    pub(crate) id: PeerId,
    pub(crate) name: MachineName,
    /// Its public key, as the peer itself writes it.
    pub(crate) key: String,
    pub(crate) platform: Platform,
    pub(crate) status: Status,
    pub(crate) enrolled: DateTime<Utc>,
    /// Whether the server holds a control connection of its now.
    pub(crate) online: bool,
    /// Set while the peer has no connection because the server last refused it for the
    /// versions it stated.
    pub(crate) out_of_date: Option<OutOfDate>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct Machine {
    pub(crate) owner: Owner<AccountName>,
    /// Where its calls as a target run; none is its daemon user's home directory.
    pub(crate) workspace: Option<TargetPath>,
    pub(crate) target: Visibility,
    #[serde(flatten)]
    pub(crate) peer: Peer,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct MachineSettings {
    pub(crate) name: Option<MachineName>,
    /// A workspace, or null for its daemon user's home directory.
    #[serde(default, deserialize_with = "workspace")]
    pub(crate) workspace: Option<Option<TargetPath>>,
    pub(crate) target: Option<Visibility>,
}

/// The machine judges a path as a call connects, but no text is a path.
fn workspace<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<Option<TargetPath>>, D::Error> {
    match Option::<TargetPath>::deserialize(deserializer)? {
        Some(path) if path.as_str().is_empty() => Err(serde::de::Error::custom(
            "a workspace is a path, or null for the daemon user's home directory",
        )),
        given => Ok(Some(given)),
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct Client {
    /// The account it acts as.
    pub(crate) account: AccountName,
    #[serde(flatten)]
    pub(crate) peer: Peer,
}

/// What follows `SELECT` to read peers: the columns [`Peer::read`] reads, of each
/// `peer p` and the `outdated o` it may have.
macro_rules! peer_select {
    () => {
        "p.id, p.name, p.public_key, p.os, p.arch, p.status, p.enrolled, o.link, o.protocol \
         FROM peer p LEFT JOIN outdated o ON o.peer = p.id"
    };
}

impl Peer {
    fn read(row: &Row, first: i32, online: impl FnOnce(PeerId) -> bool) -> DbResult<Self> {
        let id = PeerId(row.get(first)?);
        let online = online(id);
        let stated = (row.get::<Option<i64>>(first + 7)?).zip(row.get(first + 8)?);
        let speaks = match stated {
            Some((link, protocol)) => Some(Version {
                link: number(link)?,
                protocol: number(protocol)?,
            }),
            None => None,
        };
        // What a peer stated to be refused says nothing once it is connected, or once
        // the server speaks that version itself.
        let out_of_date = speaks.filter(|speaks| !online && *speaks != VERSION);
        Ok(Self {
            id,
            name: name(row.get(first + 1)?)?,
            key: Digest::from_bytes(bytes::<32>(row.get(first + 2)?)?).to_string(),
            platform: Platform {
                os: enum_column(row, first + 3)?,
                arch: enum_column(row, first + 4)?,
            },
            status: enum_column(row, first + 5)?,
            enrolled: time(row.get(first + 6)?)?,
            online,
            out_of_date: out_of_date.map(|speaks| OutOfDate {
                speaks,
                server: VERSION,
            }),
        })
    }
}

pub(super) enum Among {
    All,
    System,
    /// Those the account may use: its own, and the system's granted to it.
    Usable(AccountId),
    /// The one of this id, if the account may use it.
    Id(AccountId, PeerId),
}

/// The machines `among` names, each online as `online` says of it.
pub(super) fn listed(
    db: &Db,
    among: Among,
    online: impl Fn(PeerId) -> bool,
) -> DbResult<Vec<Machine>> {
    macro_rules! machines {
        ($($filter:literal)*) => {
            concat!(
                "SELECT a.name, p.workspace, p.target, ",
                peer_select!(),
                " LEFT JOIN account a ON a.id = p.account WHERE p.kind = ?1",
                $($filter,)*
                " ORDER BY a.name IS NOT NULL, a.name, p.name, p.id"
            )
        };
    }
    // A text for each, as a statement is planned before it is bound: `?2 IS NULL OR`
    // would read every machine for one account, and the account's for one machine; one
    // machine's grant is read by its key, not among the account's.
    let (sql, values) = match among {
        Among::All => (machines!(), params![Role::Machine]),
        Among::System => (machines!(" AND p.account IS NULL"), params![Role::Machine]),
        Among::Usable(account) => (
            machines!(
                " AND (p.account = ?2 OR p.id IN \
                 (SELECT g.machine FROM machine_grant g WHERE g.account = ?2))"
            ),
            params![Role::Machine, account.0],
        ),
        Among::Id(account, id) => (
            machines!(
                " AND p.id = ?3 AND (p.account = ?2 OR EXISTS \
                 (SELECT 1 FROM machine_grant g WHERE g.machine = p.id AND g.account = ?2))"
            ),
            params![Role::Machine, account.0, id.0],
        ),
    };
    db.query(sql, values, |row| {
        let owner = match row.get::<Option<String>>(0)? {
            Some(name) => Owner::Account(AccountName::stored(name)?),
            None => Owner::System,
        };
        Ok(Machine {
            owner,
            workspace: row.get::<Option<String>>(1)?.map(TargetPath::from),
            target: enum_column(row, 2)?,
            peer: Peer::read(row, 3, &online)?,
        })
    })
}

/// The enrolled machines of `machines` that `kept` keeps, one for each name: an account's
/// own before the system's.
pub(crate) fn named(
    machines: Vec<Machine>,
    kept: impl Fn(&Machine) -> bool,
) -> BTreeMap<MachineName, Machine> {
    let mut named = BTreeMap::new();
    let kept = |machine: &Machine| machine.peer.status == Status::Enrolled && kept(machine);
    for machine in machines.into_iter().filter(kept) {
        if machine.owner != Owner::System || !named.contains_key(&machine.peer.name) {
            named.insert(machine.peer.name.clone(), machine);
        }
    }
    named
}

impl Machine {
    pub(crate) fn is_target(&self) -> bool {
        self.target == Visibility::Visible && self.peer.out_of_date.is_none()
    }

    pub(crate) fn target(self) -> TargetDefinition {
        let layer = match self.owner {
            Owner::System => Layer::System,
            Owner::Account(_) => Layer::User,
        };
        TargetDefinition {
            name: self.peer.name.into(),
            os: self.peer.platform.os,
            workspace: self.workspace.unwrap_or_else(|| ".".into()),
            endpoint: Endpoint::Daemon(self.peer.id.into()),
            source: Source::Host(layer),
            revision: 1,
        }
    }
}

pub(crate) fn machine_targets(
    db: &Db,
    owner: Option<AccountId>,
    online: &HashSet<PeerId>,
) -> DbResult<Vec<TargetDefinition>> {
    let among = owner.map_or(Among::System, Among::Usable);
    let machines = listed(db, among, |peer| online.contains(&peer))?;
    let targets = named(machines, Machine::is_target);
    Ok(targets.into_values().map(Machine::target).collect())
}

/// Whose peers `viewer` sees and acts on: every account's for an admin, with no account
/// to narrow them to, and its own for a user.
fn scope(viewer: &Account) -> Option<i64> {
    match viewer.role {
        account::Role::Admin => None,
        account::Role::User => Some(viewer.id.0),
    }
}

/// Fail unless `machine` is one of the system's machines, the only ones granted.
fn machine(db: &Db, machine: PeerId) -> Result<(), Error> {
    let sql = "SELECT 1 FROM peer WHERE id = ?1 AND kind = ?2 AND owner = ?3";
    let values = params![machine.0, Role::Machine, OwnerKind::System];
    let found = db.query_row(sql, values, |_| Ok(()))?;
    found.ok_or(Error::NoPeer(Role::Machine, machine))
}

fn grantee(db: &Db, machine: PeerId, name: AccountName) -> Result<AccountId, Error> {
    self::machine(db, machine)?;
    let account = Account::find(db, &name)?;
    Ok(account.ok_or(Error::NoAccount(name))?.id)
}

impl Links {
    /// The machines `viewer` may see: every machine for an admin, and for a user those
    /// it may use.
    pub(crate) async fn machines(&self, viewer: &Account) -> Result<Vec<Machine>, Error> {
        let among = match viewer.role {
            account::Role::Admin => Among::All,
            account::Role::User => Among::Usable(viewer.id),
        };
        Ok(self.listed(among).await?)
    }

    /// The machines `account` may use: the system's machines granted to it, and its own.
    /// Being an admin lets it use no others.
    pub(crate) async fn usable(&self, account: AccountId) -> DbResult<Vec<Machine>> {
        self.listed(Among::Usable(account)).await
    }

    /// The machine `machine`, if `account` may use it.
    pub(crate) async fn usable_machine(
        &self,
        account: AccountId,
        machine: PeerId,
    ) -> DbResult<Option<Machine>> {
        let among = Among::Id(account, machine);
        let online = self.online.present(machine);
        let read = move |db: &Db| listed(db, among, |_| online);
        Ok(self.db.read(read).await?.pop())
    }

    async fn listed(&self, among: Among) -> DbResult<Vec<Machine>> {
        let online = self.online.peers();
        let online = move |peer| online.contains(&peer);
        self.db.read(move |db| listed(db, among, online)).await
    }

    /// The clients `viewer` may see, by account and name: every client for an admin,
    /// and for a user its own.
    pub(crate) async fn clients(&self, viewer: &Account) -> Result<Vec<Client>, Error> {
        macro_rules! clients {
            ($($filter:literal)?) => {
                concat!(
                    "SELECT a.name, ",
                    peer_select!(),
                    " JOIN account a ON a.id = p.account WHERE p.kind = ?1",
                    $($filter,)?
                    " ORDER BY a.name, p.name, p.id"
                )
            };
        }
        let (sql, values) = match scope(viewer) {
            None => (clients!(), params![Role::Client]),
            Some(account) => (
                clients!(" AND p.account = ?2"),
                params![Role::Client, account],
            ),
        };
        let online = self.online.peers();
        let read = move |db: &Db| {
            db.query(sql, values, |row| {
                Ok(Client {
                    account: AccountName::stored(row.get(0)?)?,
                    peer: Peer::read(row, 1, |peer| online.contains(&peer))?,
                })
            })
        };
        Ok(self.db.read(read).await?)
    }

    /// Change the machine `machine` as `settings` say, if the account whose `leave` it is
    /// administers it: an admin any machine, a user its own. No other enrolled machine of
    /// its owner may have the name it is given. A machine hidden from now on is no
    /// target from this change on: a call on a stream a session holds to it as one is
    /// refused, and what runs there finishes.
    pub(crate) async fn set(
        &self,
        leave: Leave,
        machine: PeerId,
        settings: MachineSettings,
    ) -> Result<(), Error> {
        let online = self.online.clone();
        let write = move |db: &Db| -> Result<_, Error> {
            let scope = scope(&leave.stands(db)??);
            let sql = "SELECT account, name FROM peer WHERE id = ?1 AND kind = ?2 \
                       AND (?3 IS NULL OR account = ?3)";
            let values = params![machine.0, Role::Machine, scope];
            let found = db.query_row(sql, values, |row| {
                Ok((Owner::stored(row.get(0)?), self::name(row.get(1)?)?))
            })?;
            let (owner, was) = found.ok_or(Error::NoPeer(Role::Machine, machine))?;
            let MachineSettings {
                name,
                workspace,
                target,
            } = settings;
            if let Some(name) = &name {
                if taken(db, owner, name, Some(machine))? {
                    return Err(Error::MachineTaken(name.clone()));
                }
                let sql = "UPDATE peer SET name = ?2 WHERE id = ?1";
                db.execute(sql, params![machine.0, name.as_str()])?;
            }
            if let Some(workspace) = &workspace {
                let workspace = workspace.as_ref().map(TargetPath::as_str);
                let sql = "UPDATE peer SET workspace = ?2 WHERE id = ?1";
                db.execute(sql, params![machine.0, workspace])?;
            }
            if let Some(target) = target {
                let sql = "UPDATE peer SET target = ?2 WHERE id = ?1";
                db.execute(sql, params![machine.0, target])?;
            }
            if target == Some(Visibility::Hidden) {
                online.bar(machine);
            }
            let users = users(db, machine)?;
            Ok(((owner, was, name, workspace, target), users))
        };
        let ((owner, was, name, workspace, target), users) = self.db.write(write).await?;
        self.notices.tell(users, Changed::Machines);
        let (peer, owner) = (machine.0, owner.kind().as_str());
        let new_name = name.as_ref().map(tracing::field::display);
        let path = workspace.as_ref().and_then(|workspace| workspace.as_ref());
        let home_workspace = matches!(workspace, Some(None)).then_some(true);
        let visibility = target.map(Visibility::as_str);
        tracing::info!(
            peer,
            owner,
            name = %was,
            new_name,
            workspace = path.map(TargetPath::as_str),
            home_workspace,
            visibility,
            "changed a machine"
        );
        Ok(())
    }

    /// Revoke `peer`, a peer of `kind` that the account whose `leave` it is may revoke:
    /// any for an admin, and for a user one of its own. Its key admits it no more from the
    /// commit of the turn that revokes it, in which it is closed: the sessions rooted on
    /// it are ended and its streams told, and stay so should that commit fail, the peer
    /// still enrolled. Its streams and connections end once what returns has been
    /// awaited.
    pub(crate) async fn revoke(
        &self,
        leave: Leave,
        kind: Role,
        peer: PeerId,
    ) -> Result<impl Future<Output = ()> + Send + use<>, Error> {
        let online = self.online.clone();
        // Closed in the turn that revokes it, so nothing is admitted past its commit.
        let write = move |db: &Db| -> Result<_, Error> {
            let scope = scope(&leave.stands(db)??);
            let sql = "UPDATE peer SET status = ?3 \
                       WHERE id = ?1 AND kind = ?2 AND (?4 IS NULL OR account = ?4) \
                       RETURNING name";
            let values = params![peer.0, kind, Status::Revoked, scope];
            let name = db.query_row(sql, values, |row| name(row.get(0)?))?;
            let name = name.ok_or(Error::NoPeer(kind, peer))?;
            let closure = match kind {
                Role::Machine => Closure::MachineRevoked,
                Role::Client => Closure::Revoked,
            };
            let refused = super::root::refusing(db, &online);
            let closing = online.close(Scope::Peer(peer), closure, &refused);
            Ok((name, users(db, peer)?, closing))
        };
        let (name, users, closing) = self.db.write(write).await?;
        self.notices.tell(users, Changed::Machines);
        tracing::info!(peer = peer.0, kind = kind.as_str(), %name, "revoked a peer");
        Ok(closing)
    }

    /// Delete `peer`, a revoked peer of `kind` that the account whose `leave` it is may
    /// revoke, refusing one still enrolled. Its key is forgotten, so a token may enrol
    /// that key again as a new peer, and the sessions rooted on it are kept as sessions
    /// whose root was deleted, which their accounts are told; those still open end, once
    /// what returns is awaited.
    pub(crate) async fn delete(
        &self,
        leave: Leave,
        kind: Role,
        peer: PeerId,
    ) -> Result<impl Future<Output = ()> + Send + use<>, Error> {
        let online = self.online.clone();
        let write = move |db: &Db| -> Result<_, Error> {
            let scope = scope(&leave.stands(db)??);
            let sql = "SELECT name, status FROM peer \
                       WHERE id = ?1 AND kind = ?2 AND (?3 IS NULL OR account = ?3)";
            let values = params![peer.0, kind, scope];
            let found = db.query_row(sql, values, |row| {
                Ok((name(row.get(0)?)?, enum_column(row, 1)?))
            })?;
            match found.ok_or(Error::NoPeer(kind, peer))? {
                (_, Status::Enrolled) => Err(Error::Enrolled(kind, peer)),
                (name, Status::Revoked) => {
                    let uprooted = crate::sessions::uproot(db, kind, peer)?;
                    db.execute("DELETE FROM peer WHERE id = ?1", params![peer.0])?;
                    let closure = match kind {
                        Role::Machine => Closure::MachineDeleted,
                        Role::Client => Closure::ClientDeleted,
                    };
                    let refused = super::root::refusing(db, &online);
                    let closing = online.close(Scope::Peer(peer), closure, &refused);
                    Ok((name, (uprooted, closing)))
                }
            }
        };
        let (name, (uprooted, closing)) = self.db.write(write).await?;
        self.notices.tell(uprooted, Changed::Sessions);
        tracing::info!(peer = peer.0, kind = kind.as_str(), %name, "deleted a peer");
        Ok(closing)
    }

    pub(crate) async fn grants(&self, machine: PeerId) -> Result<Vec<AccountName>, Error> {
        let read = move |db: &Db| {
            self::machine(db, machine)?;
            let sql = "SELECT a.name FROM machine_grant g JOIN account a ON a.id = g.account \
                       WHERE g.machine = ?1 ORDER BY a.name";
            let granted = |row: &Row| AccountName::stored(row.get(0)?);
            Ok(db.query(sql, params![machine.0], granted)?)
        };
        self.db.read(read).await
    }

    /// Grant the system's machine `machine`, all of it, to the account named `account`.
    pub(crate) async fn grant(
        &self,
        leave: Leave,
        machine: PeerId,
        account: AccountName,
    ) -> Result<(), Error> {
        let write = move |db: &Db| -> Result<AccountId, Error> {
            leave.stands(db)??;
            let account = grantee(db, machine, account)?;
            let sql = "INSERT INTO machine_grant (machine, account) VALUES (?1, ?2) \
                       ON CONFLICT (machine, account) DO NOTHING";
            db.execute(sql, params![machine.0, account.0])?;
            Ok(account)
        };
        let account = self.db.write(write).await?;
        self.notices.tell([account], Changed::Machines);
        Ok(())
    }

    /// Take the machine `machine` back from the account named `account`, closing the
    /// account's use of it in the turn that withdraws it: its sessions rooted there are
    /// ended and its streams to it told, and stay so should that turn's commit fail, the
    /// grant still standing. The streams end once what returns has been awaited.
    pub(crate) async fn withdraw(
        &self,
        leave: Leave,
        machine: PeerId,
        account: AccountName,
    ) -> Result<impl Future<Output = ()> + Send + use<>, Error> {
        let online = self.online.clone();
        // Closed in the turn that withdraws it, so nothing is admitted past its commit.
        let write = move |db: &Db| {
            leave.stands(db)??;
            let account = grantee(db, machine, account)?;
            let sql = "DELETE FROM machine_grant WHERE machine = ?1 AND account = ?2";
            db.execute(sql, params![machine.0, account.0])?;
            let closure = Closure::MachineWithdrawn;
            let refused = super::root::refusing(db, &online);
            let closing = online.close(Scope::Use(machine, account), closure, &refused);
            Ok::<_, Error>((account, closing))
        };
        let (account, closing) = self.db.write(write).await?;
        self.notices.tell([account], Changed::Machines);
        Ok(closing)
    }
}
