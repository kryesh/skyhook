//! The peers enrolled with the server, as its store keeps them and its API shows them,
//! and what an admin and a peer's own account may change about them.

use std::{
    collections::{BTreeMap, HashSet},
    fmt,
    sync::Arc,
};

use skyhook_base::decode::Layer;
use skyhook_config::target::{Endpoint, Source, TargetDefinition};

use serde::Deserialize;
use skyhook::db::{Cell, Cells, Db, DbResult, corrupt, params, spelling};
use skyhook_base::{enums::Kinds, hex::Digest, host::Platform, path::TargetPath};
use skyhook_display::{
    ClientId, Closure, HostId, MachineId, OutOfDate, PeerVersion, WorkspacePush,
};
use skyhook_link::{PublicKey, Purpose};

use super::{Error, Links, Notices, Online, VERSION, hosts::Watched, online::Scope};
use crate::account::{self, Account, AccountId, AccountName, Leave};
use crate::sessions::{Watching, Which};

/// Whether a peer's key admits it, and whether a machine is a target of the sessions of
/// the accounts that may use it: as the store keeps them and a listing shows them.
pub(crate) use skyhook_display::{PeerStatus, Visibility};

/// The name a peer is listed by, a machine's or a client's alike: clients may share one.
pub(crate) use skyhook_config::target::MachineName;

/// What a peer is to the server: a machine's daemon, the system's or an account's own,
/// or a command line registered to an account, which it acts as.
pub(crate) use skyhook_link::Role;

/// Whose a peer is, with the account named as `A`: by its id, or as a listing shows it,
/// by its name.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Kinds)]
#[kinds(name = OwnerKind)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Owner<A = AccountId> {
    /// The system's: a machine, which admins grant accounts the use of.
    System,
    Account(A),
}

impl Owner {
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

    pub(super) fn stored(kind: Role, account: Option<AccountId>) -> DbResult<Self> {
        match (kind, account.map_or(Owner::System, Owner::Account)) {
            (Role::Machine, owner) => Ok(Self::Machine(owner)),
            (Role::Client, Owner::Account(account)) => Ok(Self::Client(account)),
            (Role::Client, Owner::System) => Err(corrupt("a client has no account")),
        }
    }
}

/// Names one peer, of either kind. An id is never given twice.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Deserialize)]
#[serde(transparent)]
pub(crate) struct PeerId(pub(crate) i64);

impl Cell for PeerId {
    fn take(cells: &mut Cells<'_>) -> DbResult<Self> {
        cells.integer().map(Self)
    }
}

impl PeerId {
    pub(crate) fn host(self, kind: Role) -> HostId {
        match kind {
            Role::Machine => HostId::Machine(self.into()),
            Role::Client => HostId::Client(ClientId(self.0)),
        }
    }
}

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
    /// The key is a peer's of a kind and owner that makes no connection of that purpose.
    Elsewhere(Role),
    Revoked,
    Enrolled(Admitted),
}

impl Kept {
    /// What `key` is admitted as at the endpoint for `purpose`. Every peer dials its
    /// streams; a machine and a client each their own control connection; and a client,
    /// or a command line attached through the key of one of an account's own machines, a
    /// display connection. A system machine's key connects to no display: it stands for
    /// no account.
    pub(super) fn of(db: &Db, key: &PublicKey, purpose: Purpose) -> DbResult<Self> {
        let sql = "SELECT id, account, name, status, kind FROM peer WHERE public_key = ?1";
        let kept = db.query_row(sql, params![&key.as_bytes()[..]], |row| {
            let mut cells = Cells::of(row);
            let (id, account) = cells.read()?;
            let stored = cells.text()?;
            let status = spelling(&mut cells);
            let kind = spelling(&mut cells)?;
            let class = Class::stored(kind, account)?;
            let connects = match purpose {
                Purpose::Control(role) => kind == role,
                Purpose::Display => class.owner() != Owner::System,
                Purpose::Stream => true,
            };
            if !connects {
                return Ok(Self::Elsewhere(kind));
            }
            Ok(match status? {
                PeerStatus::Revoked => Self::Revoked,
                PeerStatus::Enrolled => Self::Enrolled(Admitted {
                    id,
                    class,
                    name: name(stored)?,
                }),
            })
        })?;
        Ok(kept.unwrap_or(Self::Unknown))
    }
}

/// Whether `peer`'s key admits it, or none once the peer is deleted: no other peer ever
/// takes its id.
pub(super) fn status(db: &Db, peer: PeerId) -> DbResult<Option<PeerStatus>> {
    let sql = "SELECT status FROM peer WHERE id = ?1";
    db.query_row(sql, params![peer.0], |row| spelling(&mut Cells::of(row)))
}

fn name(stored: &str) -> DbResult<MachineName> {
    (stored.parse()).map_err(|_| corrupt(format!("{stored:?} is no peer's name")))
}

pub(super) fn taken(
    db: &Db,
    owner: Owner,
    name: &MachineName,
    except: Option<PeerId>,
) -> DbResult<bool> {
    // An account's own machine also cannot take the address of rows the account
    // already wrote for a system machine. A system enrolment has no such account.
    let sql = "SELECT 1 FROM peer WHERE kind = ?1 AND status = ?2 AND account IS ?3 \
               AND name = ?4 AND id IS NOT ?5 \
               UNION ALL SELECT 1 FROM configuration_row WHERE ?3 IS NOT NULL \
               AND account = ?3 AND machine_name = ?4 AND machine IS NOT ?5";
    let values = params![
        Role::Machine,
        PeerStatus::Enrolled,
        owner.account(),
        name.as_str(),
        except.map(|peer| peer.0)
    ];
    Ok(db.select_one::<()>(sql, values)?.is_some())
}

/// A system rename or grant must not put a grantee's rows under the name of
/// one of its own machines. Check the result in the same write, before publication.
fn unshadowed(db: &Db, machine: PeerId) -> Result<(), Error> {
    let sql = "SELECT p.name FROM configuration_row r JOIN peer p \
               ON p.account = r.account AND p.name = r.machine_name \
               WHERE r.machine = ?1 AND p.kind = ?2 AND p.status = ?3";
    let values = params![machine.0, Role::Machine, PeerStatus::Enrolled];
    if let Some(name) = db.query_row(sql, values, |row| name(Cells::of(row).text()?))? {
        return Err(Error::MachineTaken(name));
    }
    Ok(())
}

fn number(stored: i64) -> DbResult<u32> {
    u32::try_from(stored).map_err(|_| corrupt(format!("{stored} is no version number")))
}

/// The server's own versions, as a peer's listing shows them.
pub(super) const SERVER: PeerVersion = PeerVersion {
    link: VERSION.link,
    protocol: VERSION.protocol,
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Peer {
    pub(crate) id: PeerId,
    pub(crate) name: MachineName,
    /// Its public key, as the peer itself writes it.
    pub(crate) key: String,
    pub(crate) platform: Platform,
    pub(crate) status: PeerStatus,
    /// When it was enrolled, in milliseconds since the Unix epoch.
    pub(crate) enrolled: i64,
    /// Whether the server holds a control connection of its now.
    pub(crate) online: bool,
    /// Set while the peer has no connection because the server last refused it for the
    /// versions it stated.
    pub(crate) out_of_date: Option<OutOfDate>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Machine {
    pub(crate) owner: Owner<AccountName>,
    /// Where its calls as a target run; none is its daemon user's home directory.
    pub(crate) workspace: Option<TargetPath>,
    pub(crate) target: Visibility,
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

/// What follows `SELECT` to read peers: the columns [`Peer::read`] reads, of each
/// `peer p` and the `outdated o` it may have.
macro_rules! peer_select {
    () => {
        "p.id, p.name, p.public_key, p.os, p.arch, p.status, p.enrolled, o.link, o.protocol \
         FROM peer p LEFT JOIN outdated o ON o.peer = p.id"
    };
}
pub(super) use peer_select;

impl Peer {
    pub(super) fn read(
        cells: &mut Cells<'_>,
        online: impl FnOnce(PeerId) -> bool,
    ) -> DbResult<Self> {
        let id = cells.read()?;
        let online = online(id);
        let name = name(cells.text()?)?;
        let key = Digest::<32>::from_bytes(cells.read()?).to_string();
        let platform = Platform {
            os: cells.read()?,
            arch: spelling(cells)?,
        };
        let status = spelling(cells)?;
        let enrolled = cells.read()?;
        let stated = cells.read::<Option<i64>>()?.zip(cells.read()?);
        let speaks = match stated {
            Some((link, protocol)) => Some(PeerVersion {
                link: number(link)?,
                protocol: number(protocol)?,
            }),
            None => None,
        };
        // What a peer stated to be refused says nothing once it is connected, or once
        // the server speaks that version itself.
        let out_of_date = speaks.filter(|speaks| !online && *speaks != SERVER);
        Ok(Self {
            id,
            name,
            key,
            platform,
            status,
            enrolled,
            online,
            out_of_date: out_of_date.map(|speaks| OutOfDate {
                speaks,
                server: SERVER,
            }),
        })
    }
}

pub(super) enum Among {
    All,
    System,
    /// The one of this id, whoever may use it.
    Peer(PeerId),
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
                " ORDER BY p.id"
            )
        };
    }
    // A text for each, as a statement is planned before it is bound: `?2 IS NULL OR`
    // would read every machine for one account, and the account's for one machine; one
    // machine's grant is read by its key, not among the account's.
    let (sql, values) = match among {
        Among::All => (machines!(), params![Role::Machine]),
        Among::System => (machines!(" AND p.account IS NULL"), params![Role::Machine]),
        Among::Peer(id) => (machines!(" AND p.id = ?2"), params![Role::Machine, id.0]),
        Among::Usable(account) => (
            machines!(
                " AND p.id IN (SELECT id FROM peer WHERE account = ?2 AND kind = ?1 \
                 UNION ALL SELECT machine FROM machine_grant WHERE account = ?2)"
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
        let mut cells = Cells::of(row);
        let owner = match cells.read::<Option<String>>()? {
            Some(name) => Owner::Account(account::stored_name(&name)?),
            None => Owner::System,
        };
        Ok(Machine {
            owner,
            workspace: cells.read::<Option<String>>()?.map(TargetPath::from),
            target: spelling(&mut cells)?,
            peer: Peer::read(&mut cells, &online)?,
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
    let kept = |machine: &Machine| machine.peer.status == PeerStatus::Enrolled && kept(machine);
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

/// The machines `account` owns as the server's record of each says, by name and id, every
/// enrolled one among them, hidden and out-of-date ones included: what its layer's rows
/// bound to one of them name.
pub(crate) fn owned_machines(
    db: &Db,
    account: AccountId,
) -> DbResult<BTreeMap<MachineName, MachineId>> {
    let sql = "SELECT name, id FROM peer \
               WHERE kind = ?1 AND owner = ?2 AND account = ?3 AND status = ?4";
    let values = params![
        Role::Machine,
        OwnerKind::Account,
        account.0,
        PeerStatus::Enrolled
    ];
    let owned = db.query(sql, values, |row| {
        let mut cells = Cells::of(row);
        Ok((name(cells.text()?)?, cells.read::<PeerId>()?.into()))
    })?;
    Ok(owned.into_iter().collect())
}

/// The machines a layer can route through, which ones belong to the account, and
/// (when checking machine names in a write) where its sessions may root.
#[derive(Default)]
pub(crate) struct Machines {
    pub(crate) targets: Vec<TargetDefinition>,
    pub(crate) owned: BTreeMap<MachineName, MachineId>,
    system: BTreeMap<MachineName, MachineId>,
}

impl Machines {
    /// A machine row names the account's own machine first, even if it is hidden
    /// or out of date and a system machine of that name is the target instead.
    pub(crate) fn root(&self, name: &MachineName) -> Option<MachineId> {
        self.owned
            .get(name)
            .or_else(|| self.system.get(name))
            .copied()
    }

    pub(crate) fn read(
        db: &Db,
        owner: Option<AccountId>,
        online: &HashSet<PeerId>,
    ) -> DbResult<Self> {
        Self::for_rows(db, owner, online, true, false)
    }

    /// Read only ownership when neither targets nor root names are needed.
    pub(crate) fn for_rows(
        db: &Db,
        owner: Option<AccountId>,
        online: &HashSet<PeerId>,
        targets: bool,
        roots: bool,
    ) -> DbResult<Self> {
        let mut read = Self::default();
        if !targets && !roots {
            if let Some(owner) = owner {
                read.owned = owned_machines(db, owner)?;
            }
            return Ok(read);
        }
        let among = owner.map_or(Among::System, Among::Usable);
        let machines = listed(db, among, |peer| online.contains(&peer))?;
        for machine in &machines {
            if machine.peer.status != PeerStatus::Enrolled {
                continue;
            }
            let layer = match machine.owner {
                Owner::Account(_) => &mut read.owned,
                Owner::System if roots => &mut read.system,
                Owner::System => continue,
            };
            layer.insert(machine.peer.name.clone(), machine.peer.id.into());
        }
        if targets {
            let targets = named(machines, Machine::is_target);
            read.targets = targets.into_values().map(Machine::target).collect();
        }
        Ok(read)
    }
}

/// Whose peers `viewer` sees and acts on: every account's for an admin, with no account
/// to narrow them to, and its own for a user.
fn scope(viewer: &Account) -> Option<i64> {
    match viewer.role {
        account::Role::Admin => None,
        account::Role::User => Some(viewer.id.0),
    }
}

/// The peer `leave` may change, checked in the turn that changes it.
fn managed(
    db: &Db,
    leave: Leave,
    kind: Role,
    peer: PeerId,
) -> Result<(MachineName, PeerStatus, Class), Error> {
    let scope = scope(&leave.stands(db)??);
    let sql = "SELECT name, status, account FROM peer \
               WHERE id = ?1 AND kind = ?2 AND (?3 IS NULL OR account = ?3)";
    let found = db.query_row(sql, params![peer.0, kind, scope], |row| {
        let mut cells = Cells::of(row);
        let name = name(cells.text()?)?;
        let status = spelling(&mut cells)?;
        Ok((name, status, Class::stored(kind, cells.read()?)?))
    })?;
    found.ok_or(Error::NoPeer(kind, peer))
}

/// Fail unless `machine` is one of the system's machines, the only ones granted.
fn machine(db: &Db, machine: PeerId) -> Result<(), Error> {
    let sql = "SELECT 1 FROM peer WHERE id = ?1 AND kind = ?2 AND owner = ?3";
    let values = params![machine.0, Role::Machine, OwnerKind::System];
    let found = db.select_one::<()>(sql, values)?;
    found.ok_or(Error::NoPeer(Role::Machine, machine))
}

fn grantee(db: &Db, machine: PeerId, name: AccountName) -> Result<AccountId, Error> {
    self::machine(db, machine)?;
    let account = Account::find(db, &name)?;
    Ok(account.ok_or(Error::NoAccount(name))?.id)
}

impl Links {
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
        let (online, notices) = (self.online.clone(), self.notices.clone());
        let watched = notices.clone();
        let hide = (settings.target == Some(Visibility::Hidden)).then(|| online.clone());
        let write = move |db: &Db| -> Result<_, Error> {
            let (was, _, class) = managed(db, leave, Role::Machine, machine)?;
            let owner = class.owner();
            let mut hosts = Watched::before(db, &watched, &online, &[(class, machine)])?;
            let MachineSettings {
                name,
                workspace,
                target,
            } = settings;
            // Its sessions' rows name it where their accounts may use it.
            let mut renamed = Vec::new();
            if let Some(name) = &name {
                if taken(db, owner, name, Some(machine))? {
                    return Err(Error::MachineTaken(name.clone()));
                }
                hosts.rows_changing(db, machine, None, Some(name))?;
                let watching = Watching::before(db, &watched, rooted(machine, None))?;
                let sql = "UPDATE peer SET name = ?2 WHERE id = ?1";
                db.execute(sql, params![machine.0, name.as_str()])?;
                if owner == Owner::System {
                    unshadowed(db, machine)?;
                }
                crate::sessions::placed(db, &rooted(machine, None))?;
                renamed = watching.after(db)?;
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
            let hosts = hosts.after(db, &online)?;
            Ok(((owner, was, name, workspace, target), renamed, hosts))
        };
        let pushed = move |(changed, renamed, hosts)| {
            if let Some(online) = hide {
                online.bar(machine);
            }
            notices.push(renamed);
            notices.push_hosts(hosts);
            changed
        };
        let (owner, was, name, workspace, target) = self.db.write_told(write, pushed).await?;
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
    /// any for an admin, and for a user one of its own. Once committed its key admits it
    /// no more, the sessions rooted on it are ended and its streams told. Its streams
    /// and connections end once what returns has been awaited.
    pub(crate) async fn revoke(
        &self,
        leave: Leave,
        kind: Role,
        peer: PeerId,
    ) -> Result<impl Future<Output = ()> + Send + use<>, Error> {
        let write = move |db: &Db, online: &Online, watched: &Arc<Notices>| {
            let (name, _, class) = managed(db, leave, kind, peer)?;
            let mut hosts = Watched::before(db, watched, online, &[(class, peer)])?;
            if kind == Role::Machine {
                hosts.rows_changing(db, peer, None, None)?;
            }
            let sql = "UPDATE peer SET status = ?2 WHERE id = ?1";
            db.execute(sql, params![peer.0, PeerStatus::Revoked])?;
            let closure = match kind {
                Role::Machine => Closure::MachineRevoked,
                Role::Client => Closure::Revoked,
            };
            Ok((Scope::Peer(peer), closure, (name, hosts.after(db, online)?)))
        };
        let (name, closing) = self
            .ending(write, |notices, (name, hosts)| {
                notices.push_hosts(hosts);
                name
            })
            .await?;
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
        let write = move |db: &Db, online: &Online, watched: &Arc<Notices>| {
            let (name, status, _) = managed(db, leave, kind, peer)?;
            if status == PeerStatus::Enrolled {
                return Err(Error::Enrolled(kind, peer));
            }
            let which = Which::Rooted {
                kind,
                peer,
                account: None,
            };
            let watching = Watching::before(db, watched, which)?;
            // A revoked peer is in no route, so its deletion alters nothing of the
            // configuration.
            let hosts = Watched::online(db, watched, online, [(kind, peer)])?;
            // A withdrawn grant may already have removed the host from a subscriber's
            // listing. Its own saved paths are lost only by this cascade.
            let saved = crate::sessions::saved_on(db, peer)?;
            crate::sessions::uproot(db, kind, peer)?;
            db.execute("DELETE FROM peer WHERE id = ?1", params![peer.0])?;
            let closure = match kind {
                Role::Machine => Closure::MachineDeleted,
                Role::Client => Closure::ClientDeleted,
            };
            let changes = (name, watching.uprooted(), hosts.after(db, online)?, saved);
            Ok((Scope::Peer(peer), closure, changes))
        };
        let (name, closing) = self
            .ending(write, move |notices, (name, uprooted, hosts, saved)| {
                for account in saved {
                    notices.push_workspace(account, WorkspacePush::Deleted(peer.host(kind)));
                }
                notices.push(uprooted);
                notices.push_hosts(hosts);
                name
            })
            .await?;
        tracing::info!(peer = peer.0, kind = kind.as_str(), %name, "deleted a peer");
        Ok(closing)
    }

    /// Grant the system's machine `machine`, all of it, to the account named `account`.
    pub(crate) async fn grant(
        &self,
        leave: Leave,
        machine: PeerId,
        account: AccountName,
    ) -> Result<(), Error> {
        let (online, notices) = (self.online.clone(), self.notices.clone());
        let watched = notices.clone();
        let write = move |db: &Db| -> Result<_, Error> {
            leave.stands(db)??;
            let account = grantee(db, machine, account)?;
            let watching = Watching::before(db, &watched, rooted(machine, Some(account)))?;
            let hosts = Watched::grant(db, &watched, &online, machine, account)?;
            let sql = "INSERT INTO machine_grant (machine, account) VALUES (?1, ?2) \
                       ON CONFLICT (machine, account) DO NOTHING";
            db.execute(sql, params![machine.0, account.0])?;
            unshadowed(db, machine)?;
            crate::sessions::placed(db, &rooted(machine, Some(account)))?;
            Ok((watching.after(db)?, hosts.after(db, &online)?))
        };
        let pushed = move |(named, hosts)| {
            notices.push(named);
            notices.push_hosts(hosts);
        };
        self.db.write_told(write, pushed).await
    }

    /// Take the machine `machine` back from the account named `account`, closing the
    /// account's use of it once committed. The streams end once what returns has been
    /// awaited.
    pub(crate) async fn withdraw(
        &self,
        leave: Leave,
        machine: PeerId,
        account: AccountName,
    ) -> Result<impl Future<Output = ()> + Send + use<>, Error> {
        let write = move |db: &Db, online: &Online, watched: &Arc<Notices>| {
            leave.stands(db)??;
            let account = grantee(db, machine, account)?;
            let watching = Watching::before(db, watched, rooted(machine, Some(account)))?;
            let hosts = Watched::grant(db, watched, online, machine, account)?;
            let sql = "DELETE FROM machine_grant WHERE machine = ?1 AND account = ?2";
            db.execute(sql, params![machine.0, account.0])?;
            crate::sessions::placed(db, &rooted(machine, Some(account)))?;
            let changes = (watching.after(db)?, hosts.after(db, online)?);
            Ok((
                Scope::Use(machine, account),
                Closure::MachineWithdrawn,
                changes,
            ))
        };
        let ((), closing) = self
            .ending(write, |notices, (unnamed, hosts)| {
                notices.push(unnamed);
                notices.push_hosts(hosts);
            })
            .await?;
        Ok(closing)
    }
}

/// The sessions rooted on `machine`, of `account` alone where it names one.
fn rooted(machine: PeerId, account: Option<AccountId>) -> Which {
    Which::Rooted {
        kind: Role::Machine,
        peer: machine,
        account,
    }
}
