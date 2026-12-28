//! The hosts an account lists, as its display records show them: the machines it may
//! use, or for an admin every machine, and its own clients, or for an admin every
//! account's. They are read whole for a listing and a subscription's first answer, and
//! each that a turn changes is read as each account that lists it sees it as the turn
//! begins and as it ends, and pushed to that account, where its row differs or it left
//! what the account lists, as the turn commits; one whose host's totals alone changed is
//! pushed as it is now.

use std::{collections::HashMap, sync::Arc};

use skyhook::db::{Cells, Db, DbResult, Selected, params, spelling};
use skyhook_display::{self as display, HostDelta, Hosts, MachineOwner};

use super::{
    Error, Links,
    online::Online,
    peer::{self, Among, Class, Machine, Owner, Peer, PeerId, Role, peer_select},
};
use crate::{
    account::{self, Account, AccountId, AccountName},
    notices::Notices,
};

/// An account as it lists hosts: an admin lists every one.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Lister {
    id: AccountId,
    name: AccountName,
    admin: bool,
}

impl Selected for Lister {
    fn select(cells: &mut Cells<'_>) -> DbResult<Self> {
        Ok(Self {
            id: cells.read()?,
            name: account::stored_name(cells.text()?)?,
            admin: spelling::<account::Role>(cells)? == account::Role::Admin,
        })
    }
}

impl Lister {
    fn of(account: &Account) -> Self {
        Self {
            id: account.id,
            name: account.name.clone(),
            admin: account.role == account::Role::Admin,
        }
    }

    /// Whether it may root sessions on `machine`, granted to `grantees`, and the names of
    /// those it shows: only an admin, and only of the system's machines.
    fn sees(
        &self,
        machine: &Machine,
        grantees: &[(AccountId, AccountName)],
    ) -> (bool, Option<Vec<String>>) {
        let uses = match &machine.owner {
            Owner::Account(owner) => *owner == self.name,
            Owner::System => grantees.iter().any(|(grantee, _)| *grantee == self.id),
        };
        let shown = |grantees: &[(AccountId, AccountName)]| {
            grantees.iter().map(|(_, name)| name.to_string()).collect()
        };
        let grants = (self.admin && machine.owner == Owner::System).then(|| shown(grantees));
        (uses, grants)
    }
}

/// One snapshot for the whole audience. Clone a file's settings only into its
/// owner's row, outside the lock that holds all the server's connections.
struct Client {
    peer: Peer,
    account: AccountName,
    terminals: Vec<Arc<display::Terminal>>,
    totals: Option<skyhook_base::host::HostTotals>,
}

impl Client {
    fn shown(&self, lister: &Lister) -> display::Client {
        let owner = self.account == lister.name;
        let terminals = self.terminals.iter().map(|terminal| {
            if owner {
                terminal.as_ref().clone()
            } else {
                names_only(terminal)
            }
        });
        display::Client {
            id: display::ClientId(self.peer.id.0),
            name: self.peer.name.to_string(),
            account: self.account.clone(),
            platform: self.peer.platform,
            key: self.peer.key.clone(),
            status: self.peer.status,
            enrolled: self.peer.enrolled,
            out_of_date: self.peer.out_of_date,
            terminals: terminals.collect(),
            totals: self.totals.clone(),
        }
    }
}

/// An admin of another account sees target and MCP server names alone.
fn names_only(terminal: &display::Terminal) -> display::Terminal {
    let serving = terminal.serving.as_ref().map(|serving| {
        let empty = || serde_json::Value::Object(Default::default());
        let file = &serving.file;
        display::Serving {
            root: serving.root.clone(),
            file: skyhook_config::shown::Shown {
                targets: file
                    .targets
                    .keys()
                    .map(|name| (name.clone(), empty()))
                    .collect(),
                mcp: file
                    .mcp
                    .keys()
                    .map(|name| (name.clone(), empty()))
                    .collect(),
            },
        }
    });
    display::Terminal {
        connected: terminal.connected,
        serving,
    }
}

impl Peer {
    /// A revocation's rows are read before commit. It ends every terminal at commit,
    /// though a machine's daemon stays connected while its sessions finish.
    fn terminals(&self, online: &Online) -> Vec<Arc<display::Terminal>> {
        match self.status {
            display::PeerStatus::Enrolled => online.terminals(self.id),
            display::PeerStatus::Revoked => Vec::new(),
        }
    }
}

impl Machine {
    fn shown(
        self,
        online: &Online,
        (uses, grants): (bool, Option<Vec<String>>),
    ) -> display::Machine {
        let peer = self.peer;
        let terminals = peer
            .terminals(online)
            .into_iter()
            .map(Arc::unwrap_or_clone)
            .collect();
        display::Machine {
            id: peer.id.into(),
            name: peer.name.to_string(),
            owner: match self.owner {
                Owner::System => MachineOwner::System,
                Owner::Account(name) => MachineOwner::Account(name),
            },
            platform: peer.platform,
            key: peer.key,
            status: peer.status,
            enrolled: peer.enrolled,
            out_of_date: peer.out_of_date,
            connected: online.connected(peer.id),
            workspace: self.workspace,
            target: self.target,
            uses,
            grants,
            totals: online.totals(peer.id),
            terminals,
        }
    }
}

/// The accounts each system machine, or only `machine`, is granted to, by name.
fn grants(
    db: &Db,
    machine: Option<PeerId>,
) -> DbResult<HashMap<PeerId, Vec<(AccountId, AccountName)>>> {
    macro_rules! grants {
        ($($filter:literal)?) => {
            concat!(
                "SELECT g.machine, g.account, a.name FROM machine_grant g \
                 JOIN account a ON a.id = g.account",
                $($filter,)?
                " ORDER BY g.machine, a.name"
            )
        };
    }
    // A text for each, as a statement is planned before it is bound: one machine's
    // grants are read by its key, not among every machine's.
    let (sql, values) = match machine {
        None => (grants!(), Vec::new()),
        Some(machine) => (grants!(" WHERE g.machine = ?1"), params![machine.0]),
    };
    let granted = db.query(sql, values, |row| {
        let mut cells = Cells::of(row);
        let (machine, account) = cells.read()?;
        Ok((machine, (account, account::stored_name(cells.text()?)?)))
    })?;
    let mut grants = HashMap::<_, Vec<_>>::new();
    for (machine, grantee) in granted {
        grants.entry(machine).or_default().push(grantee);
    }
    Ok(grants)
}

/// The machines `lister` lists, as `online` holds them now.
fn machines(db: &Db, lister: &Lister, online: &Online) -> DbResult<Vec<display::Machine>> {
    let connected = |peer| online.present(peer);
    if !lister.admin {
        let usable = peer::listed(db, Among::Usable(lister.id), connected)?;
        let shown = (usable.into_iter()).map(|machine| machine.shown(online, (true, None)));
        return Ok(shown.collect());
    }
    let grants = grants(db, None)?;
    let listed = peer::listed(db, Among::All, connected)?;
    let shown = listed.into_iter().map(|machine| {
        let grantees = grants.get(&machine.peer.id).map_or(&[][..], Vec::as_slice);
        let sees = lister.sees(&machine, grantees);
        machine.shown(online, sees)
    });
    Ok(shown.collect())
}

/// Which clients a read takes.
enum Clients {
    All,
    Of(AccountId),
    Peer(PeerId),
}

/// The clients `among` names, as `online` holds them now.
fn clients(db: &Db, among: Clients, online: &Online) -> DbResult<Vec<Client>> {
    macro_rules! clients {
        ($($filter:literal)?) => {
            concat!(
                "SELECT a.name, ",
                peer_select!(),
                " JOIN account a ON a.id = p.account WHERE p.kind = ?1",
                $($filter,)?
                " ORDER BY p.id"
            )
        };
    }
    // A text for each, as a statement is planned before it is bound.
    let (sql, values) = match among {
        Clients::All => (clients!(), params![Role::Client]),
        Clients::Of(account) => (
            clients!(" AND p.account = ?2"),
            params![Role::Client, account.0],
        ),
        Clients::Peer(peer) => (clients!(" AND p.id = ?2"), params![Role::Client, peer.0]),
    };
    db.query(sql, values, |row| {
        let mut cells = Cells::of(row);
        let account = account::stored_name(cells.text()?)?;
        let peer = Peer::read(&mut cells, |peer| online.present(peer))?;
        let terminals = peer.terminals(online);
        let totals = if terminals.is_empty() {
            None
        } else {
            online.totals(peer.id)
        };
        Ok(Client {
            peer,
            account,
            terminals,
            totals,
        })
    })
}

/// The clients `lister` lists.
fn listed_clients(db: &Db, lister: &Lister, online: &Online) -> DbResult<Vec<display::Client>> {
    let among = match lister.admin {
        true => Clients::All,
        false => Clients::Of(lister.id),
    };
    let clients = clients(db, among, online)?;
    Ok(clients
        .into_iter()
        .map(|client| client.shown(lister))
        .collect())
}

/// Every host the account `account` lists now, as `online` holds them; none once the
/// account is gone.
pub(crate) fn hosts(db: &Db, account: AccountId, online: &Online) -> DbResult<Hosts> {
    let Some(account) = Account::by_id(db, account)? else {
        return Ok(Hosts::default());
    };
    let lister = Lister::of(&account);
    Ok(Hosts {
        machines: machines(db, &lister, online)?,
        clients: listed_clients(db, &lister, online)?,
    })
}

/// The accounts that list the peer `peer`: a machine's owner and those it is granted to,
/// a client's account, and every admin.
fn audience(db: &Db, peer: PeerId) -> DbResult<Vec<Lister>> {
    let sql = "SELECT id, name, role FROM account WHERE role = ?2 \
               UNION SELECT a.id, a.name, a.role FROM peer p JOIN account a ON a.id = p.account \
               WHERE p.id = ?1 \
               UNION SELECT a.id, a.name, a.role FROM machine_grant g \
               JOIN account a ON a.id = g.account WHERE g.machine = ?1";
    db.select(sql, params![peer.0, account::Role::Admin])
}

/// Each account's row of one peer, as it lists it.
type Rows = Vec<(AccountId, HostDelta)>;

/// What a turn that changes peers pushes once it commits: each account's rows of them, and
/// what the change of its machines altered of what each reader of the shared
/// configuration reads.
#[derive(Default)]
pub(crate) struct Told {
    pub(crate) hosts: Rows,
    pub(crate) configuration: crate::config::Pushes,
    /// Whose drafts' catalogs the change of its machines may have made another.
    pub(crate) redrafted: Concerned,
}

/// Whom a turn's change of machines concerns: an account's own machine its account, and
/// a system machine every account. Changing a grant concerns only the grantee's routes
/// and drafts, not the other accounts that list the machine.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) enum Concerned {
    #[default]
    Nobody,
    Accounts(Vec<AccountId>),
    Every,
}

impl Concerned {
    pub(super) fn of(peers: impl IntoIterator<Item = Class>) -> Self {
        let mut accounts = Vec::new();
        for peer in peers {
            match peer {
                Class::Client(_) => {}
                Class::Machine(Owner::System) => return Self::Every,
                Class::Machine(Owner::Account(account)) => accounts.push(account),
            }
        }
        accounts.dedup();
        match accounts.is_empty() {
            true => Self::Nobody,
            false => Self::Accounts(accounts),
        }
    }
}

/// The peers a turn changes, of either kind, and the row of each that each account whose
/// hosts a subscription follows held as the turn began: what the turn changed of each is
/// read in it as the turn ends. It watches none where no account's hosts are followed,
/// which none can come to be in the turn: a subscription pins its first answer holding
/// the writer. Of a machine among them, it watches too what each reader of the shared
/// configuration that the machine concerns reads of what depends on the machines.
pub(crate) struct Watched {
    notices: Arc<Notices>,
    before: Vec<((Role, PeerId), Rows)>,
    rerouted: Option<crate::config::Watched>,
    theirs: Vec<crate::config::Theirs>,
    concerned: Concerned,
}

impl Watched {
    /// The row of each of `peers` that each account held as a turn that changes them
    /// begins, as `online` holds them then.
    pub(crate) fn before(
        db: &Db,
        notices: &Arc<Notices>,
        online: &Online,
        peers: &[(Class, PeerId)],
    ) -> DbResult<Self> {
        let concerned = Concerned::of(peers.iter().map(|&(class, _)| class));
        let listed = peers.iter().map(|&(class, peer)| (class.kind(), peer));
        Self::changing(db, notices, online, listed, concerned)
    }

    /// A grant or withdrawal changes the machine's row for admins too, but only the
    /// grantee can gain or lose the use of it.
    pub(super) fn grant(
        db: &Db,
        notices: &Arc<Notices>,
        online: &Online,
        machine: PeerId,
        account: AccountId,
    ) -> DbResult<Self> {
        let concerned = Concerned::Accounts(vec![account]);
        let mut watched =
            Self::changing(db, notices, online, [(Role::Machine, machine)], concerned)?;
        watched.rows_changing(db, machine, Some(account), None)?;
        Ok(watched)
    }

    /// Admins also follow other accounts' rows as written, independently of their
    /// own routes and of whether they can use this machine.
    pub(super) fn rows_changing(
        &mut self,
        db: &Db,
        machine: PeerId,
        account: Option<AccountId>,
        renamed: Option<&peer::MachineName>,
    ) -> DbResult<()> {
        let config = skyhook_display::config::row::Named::Config;
        let followed = self.notices.configured(&config, None);
        self.theirs = self
            .notices
            .routing()
            .machine_rows(db, machine, account, renamed, followed)?;
        Ok(())
    }

    fn changing(
        db: &Db,
        notices: &Arc<Notices>,
        online: &Online,
        peers: impl IntoIterator<Item = (Role, PeerId)>,
        concerned: Concerned,
    ) -> DbResult<Self> {
        let mut watched = Self::online(db, notices, online, peers)?;
        watched.rerouted = rerouting(db, notices, online, &concerned)?;
        watched.concerned = concerned;
        Ok(watched)
    }

    /// [`before`](Self::before), of a change of what is held online alone, which binds
    /// nothing of the configuration.
    pub(crate) fn online(
        db: &Db,
        notices: &Arc<Notices>,
        online: &Online,
        peers: impl IntoIterator<Item = (Role, PeerId)>,
    ) -> DbResult<Self> {
        let mut before = Vec::new();
        if notices.hosted() {
            for peer in peers {
                before.push((peer, Self::rows(db, notices, online, peer)?));
            }
        }
        let notices = notices.clone();
        Ok(Self {
            notices,
            before,
            rerouted: None,
            theirs: Vec::new(),
            concerned: Concerned::Nobody,
        })
    }

    /// `peers`, which a turn makes: no account held a row of them as it began. Whom its
    /// machines concern is `concerned`, and what the configuration's readers read as it
    /// began `rerouted`.
    pub(crate) fn made(
        notices: &Arc<Notices>,
        peers: impl IntoIterator<Item = (Role, PeerId)>,
        (concerned, rerouted): (Concerned, Option<crate::config::Watched>),
    ) -> Self {
        let before = match notices.hosted() {
            true => peers.into_iter().map(|peer| (peer, Vec::new())).collect(),
            false => Vec::new(),
        };
        let notices = notices.clone();
        Self {
            notices,
            before,
            rerouted,
            theirs: Vec::new(),
            concerned,
        }
    }

    /// The row each account held as a turn that deletes the account named `name` begins,
    /// of each of its peers and each machine granted to it.
    pub(crate) fn of_account(
        db: &Db,
        notices: &Arc<Notices>,
        online: &Online,
        name: &AccountName,
    ) -> DbResult<Self> {
        if !notices.hosted() {
            return Ok(Self::made(notices, [], (Concerned::Nobody, None)));
        }
        let sql = "SELECT p.kind, p.id, p.account FROM peer p JOIN account a ON a.id = p.account \
                   WHERE a.name = ?1 \
                   UNION ALL SELECT ?2, g.machine, NULL FROM machine_grant g \
                   JOIN account a ON a.id = g.account WHERE a.name = ?1";
        let values = params![name.as_str(), Role::Machine];
        let peers = db.query(sql, values, |row| {
            let mut cells = Cells::of(row);
            let kind = spelling(&mut cells)?;
            let (id, account) = cells.read()?;
            Ok((Class::stored(kind, account)?, id))
        })?;
        Self::before(db, notices, online, &peers)
    }

    /// What the turn changed of each peer, as `online` holds it now: to each account that
    /// lists it, its row where it differs from what it held, and to each that held one
    /// and lists it no longer, that it left.
    pub(crate) fn after(self, db: &Db, online: &Online) -> DbResult<Told> {
        let mut configuration = match self.rerouted {
            Some(watched) => (self.notices.routing()).after(watched, db, &online.peers())?,
            None => Vec::new(),
        };
        configuration.extend(self.notices.routing().changed_rows(db, self.theirs)?);
        let mut changes = Vec::new();
        for ((kind, peer), before) in self.before {
            let now = Self::rows(db, &self.notices, online, (kind, peer))?;
            let removed = peer.host(kind);
            let mut held = HashMap::<_, _>::from_iter(before);
            for (account, row) in now {
                if held.remove(&account).as_ref() != Some(&row) {
                    changes.push((account, row));
                }
            }
            for account in held.into_keys() {
                changes.push((account, HostDelta::Removed(removed)));
            }
        }
        Ok(Told {
            hosts: changes,
            configuration,
            redrafted: self.concerned,
        })
    }

    /// The row of `peer` as each account whose hosts are followed and that lists it sees
    /// it now: none of an account whose hosts nobody follows, and none at all once it is
    /// gone. Nothing of the peer is read where no such account lists it. Pushed as it
    /// is, it is what changes of every row of a peer whose host's totals alone changed.
    pub(crate) fn rows(
        db: &Db,
        notices: &Notices,
        online: &Online,
        (kind, peer): (Role, PeerId),
    ) -> DbResult<Rows> {
        let mut listers = audience(db, peer)?;
        listers.retain(|lister| notices.hosting(lister.id));
        if listers.is_empty() {
            return Ok(Vec::new());
        }
        Ok(match kind {
            Role::Machine => {
                let connected = |peer| online.present(peer);
                let Some(machine) = peer::listed(db, Among::Peer(peer), connected)?.pop() else {
                    return Ok(Vec::new());
                };
                let grants = match listers.iter().any(|lister| lister.admin) {
                    true => grants(db, Some(peer))?.remove(&peer).unwrap_or_default(),
                    false => Vec::new(),
                };
                let row = |lister: &Lister| {
                    let sees = match lister.admin {
                        true => lister.sees(&machine, &grants),
                        // A user lists only what it may use.
                        false => (true, None),
                    };
                    let machine = machine.clone().shown(online, sees);
                    (lister.id, HostDelta::Machine(machine))
                };
                listers.iter().map(row).collect()
            }
            Role::Client => {
                let Some(client) = clients(db, Clients::Peer(peer), online)?.pop() else {
                    return Ok(Vec::new());
                };
                let row = |lister: &Lister| {
                    let client = client.shown(lister);
                    (lister.id, HostDelta::Client(client))
                };
                listers.iter().map(row).collect()
            }
        })
    }
}

/// What each reader of the shared configuration that a change of machines `concerned`
/// concerns reads of what depends on the machines, as the turn begins, where any is
/// followed.
pub(crate) fn rerouting(
    db: &Db,
    notices: &Notices,
    online: &Online,
    concerned: &Concerned,
) -> DbResult<Option<crate::config::Watched>> {
    let config = skyhook_display::config::row::Named::Config;
    let followed = match concerned {
        Concerned::Nobody => Vec::new(),
        Concerned::Every => notices.configured(&config, None),
        Concerned::Accounts(accounts) => {
            let followed = accounts
                .iter()
                .flat_map(|account| notices.configured(&config, Some(*account)));
            followed.collect()
        }
    };
    if followed.is_empty() {
        return Ok(None);
    }
    Ok(Some(notices.routing().before(
        db,
        &online.peers(),
        followed,
    )?))
}

impl Links {
    /// The machines `viewer` lists: every machine for an admin, and for a user those it
    /// may use.
    pub(crate) async fn machines(&self, viewer: &Account) -> Result<Vec<display::Machine>, Error> {
        let (lister, online) = (Lister::of(viewer), self.online.clone());
        Ok(self
            .db
            .read(move |db| machines(db, &lister, &online))
            .await?)
    }

    /// The clients `viewer` lists: every client for an admin, and for a user its own.
    pub(crate) async fn clients(&self, viewer: &Account) -> Result<Vec<display::Client>, Error> {
        let (lister, online) = (Lister::of(viewer), self.online.clone());
        let read = move |db: &Db| listed_clients(db, &lister, &online);
        Ok(self.db.read(read).await?)
    }
}

#[cfg(test)]
mod tests {
    use axum::http::header::AUTHORIZATION;
    use skyhook::display::HostsSubscription;
    use skyhook_display::{HostsPush, Machine};
    use skyhook_link::{Identity, Terminal};
    use tokio_util::task::AbortOnDropHandle;

    use super::*;
    use crate::{
        account::{
            Role as Granted,
            tests::{account, caller, name, password},
        },
        link::{
            Enrols, MachineSettings,
            tests::{MACHINE, machine, mute},
        },
        sessions::tests::{
            Hosted, SPEAKS, directory, displayed, registered, tether, tether_showing,
        },
        tests::bounded,
    };

    /// A system machine whose daemon tells the server nothing, not even its host's
    /// totals, so that what each turn changes of its rows is pushed by that turn alone.
    struct Quiet {
        id: PeerId,
        identity: Identity,
        held: Option<AbortOnDropHandle<()>>,
    }

    impl Quiet {
        /// The machine named `named`, enrolled and online.
        async fn enrolled(hosted: &Hosted, named: &str) -> Self {
            let root = caller(&hosted.app.accounts, "root").await;
            let links = &hosted.app.links;
            let token = links.rotate(root.admin().unwrap(), Enrols::System).await;
            let identity = Identity::generate();
            let token = token.unwrap().reveal().to_owned();
            let (held, _) = mute(&hosted.app, &identity, Some(&token), named).await;
            let key = identity.public_key().to_string();
            let machines = links.machines(&root.account).await.unwrap();
            let enrolled = machines.iter().find(|machine| machine.key == key);
            Self {
                id: PeerId(enrolled.unwrap().id.0),
                identity,
                held: Some(held),
            }
        }

        async fn start(&mut self, hosted: &Hosted) {
            let (held, _) = mute(&hosted.app, &self.identity, None, "box").await;
            self.held = Some(held);
        }
    }

    /// The hosts a display connection of an account lists, kept by its subscription.
    struct Following {
        account: Account,
        hosts: Hosts,
        subscription: HostsSubscription,
    }

    impl Following {
        async fn new(hosted: &Hosted, account: &str) -> Self {
            let sessions = hosted.connect(account).await;
            let (hosts, subscription) = bounded(sessions.subscribe_hosts()).await.unwrap();
            Self {
                account: hosted.app.accounts.named(account).await,
                hosts,
                subscription,
            }
        }

        /// What is pushed next, which it then holds.
        async fn next(&mut self) -> HostsPush {
            let push = bounded(self.subscription.recv()).await.unwrap();
            self.hosts.apply(push.clone());
            push
        }

        /// Once the account is listed hosts that `settled` takes, and what it holds is
        /// them, as `GET /machines` and `GET /clients` list them: every change of them
        /// reaches it as a push.
        async fn agrees(&mut self, links: &Links, settled: impl Fn(&Hosts) -> bool) {
            bounded(async {
                loop {
                    let fresh = Hosts {
                        machines: links.machines(&self.account).await.unwrap(),
                        clients: links.clients(&self.account).await.unwrap(),
                    };
                    if settled(&fresh) && self.hosts == fresh {
                        return;
                    }
                    self.next().await;
                }
            })
            .await;
        }
    }

    fn online(hosts: &Hosts) -> bool {
        hosts.machines.first().is_some_and(Machine::online)
    }

    fn offline(hosts: &Hosts) -> bool {
        let machine = hosts.machines.first();
        machine.is_some_and(|machine| !machine.online() && machine.totals.is_none())
    }

    /// Whether what a push holds is of the account named `account`'s clients alone.
    fn of_client(push: &HostsPush, account: &str) -> bool {
        let HostsPush::Changed(deltas) = push else {
            return false;
        };
        let ours = |delta: &HostDelta| matches!(delta, HostDelta::Client(client) if client.account.as_str() == account);
        deltas.iter().all(ours)
    }

    /// A machine grant changes the account's routes for both kinds of reader and
    /// prompts its drafts alone. Editing the system machine still prompts everyone.
    #[tokio::test]
    async fn a_grant_changes_only_the_grantees_routes_and_drafts() {
        use crate::{config::Named, layer::Layer, notices::ConfigurationTold};
        use skyhook_display::config::effective::ConfigurationDelta;

        let hosted = Hosted::start().await;
        let links = &hosted.app.links;
        let daemon = Quiet::enrolled(&hosted, "box").await;
        let root = caller(&hosted.app.accounts, "root").await;
        let alice = caller(&hosted.app.accounts, "alice").await;
        let admin = root.admin().unwrap();
        let mut readers = links.notices.configuration(root.account.id, &Named::Config);
        let roots = links.notices.reconfigured(root.account.id);
        let mut alices = links.notices.reconfigured(alice.account.id);
        let mut changed = |granted| {
            for (_, reader) in &mut readers {
                let ConfigurationTold::Changed(changes) = reader.try_recv().unwrap() else {
                    panic!("a grant changes routes in place");
                };
                let [ConfigurationDelta::Routes(routes)] = &changes[..] else {
                    panic!("unexpected configuration change: {changes:?}");
                };
                let user = routes
                    .iter()
                    .find(|route| route.layer == Layer::User)
                    .unwrap();
                assert_eq!(user.origins.iter().any(|name| name == "box"), granted);
            }
        };
        bounded(links.grant(admin, daemon.id, name("root")))
            .await
            .unwrap();
        changed(true);
        let withdrawn = bounded(links.withdraw(admin, daemon.id, name("root")))
            .await
            .unwrap();
        bounded(withdrawn).await;
        changed(false);
        let renamed = MachineSettings {
            name: Some("crate".parse().unwrap()),
            ..MachineSettings::default()
        };
        bounded(links.set(admin, daemon.id, renamed)).await.unwrap();
        assert_eq!(roots.len(), 3);
        assert_eq!(alices.len(), 1);
        assert_eq!(alices.try_recv().unwrap(), Named::Config);
    }

    /// Each event of a peer reaches, as its row, the subscriptions of the accounts whose
    /// row of it changes, and as a removal those that listed it no more: a system machine
    /// an admin and the account granted it, as it is enrolled, granted, renamed, goes
    /// offline, is refused for its version, comes online, goes offline however its
    /// connection ends (lost, its daemon stopping in order, or revoked while online), is
    /// withdrawn and deleted, and the admin alone as it is granted to another account,
    /// which is then deleted with its client; and a client its account and the admin, as
    /// it is enrolled and a terminal of it comes and goes, its display connection held or
    /// not by a control connection, and as it is revoked while a terminal of it is online,
    /// the admin shown when it connected and its account what it serves. An account that
    /// lists neither is pushed nothing of them, and one whose role changes holds afresh
    /// what it lists then. A connection is pushed nothing from the turn that deletes its
    /// account or ends its sign-in. A row of a peer online shows the totals it told of its
    /// host, and none once it is offline. The machine's daemon tells none but where that
    /// is what is shown, so that no push of totals stands in for what a turn did not
    /// push.
    #[tokio::test]
    async fn each_peer_event_reaches_its_owner_grantees_and_admins_alone() {
        let hosted = Hosted::start().await;
        account(&hosted.app.accounts, "bob", Granted::User).await;
        let links = &hosted.app.links;
        let mut root = Following::new(&hosted, "root").await;
        let mut alice = Following::new(&hosted, "alice").await;
        let mut bob = Following::new(&hosted, "bob").await;
        let admin = caller(&hosted.app.accounts, "root").await.admin().unwrap();

        let mut daemon = Quiet::enrolled(&hosted, "box").await;
        bounded(links.grant(admin, daemon.id, name("alice")))
            .await
            .unwrap();
        let granted = |hosts: &Hosts| {
            let machine = hosts.machines.first();
            machine.is_some_and(|machine| machine.grants == Some(vec!["alice".to_owned()]))
        };
        root.agrees(links, |hosts| online(hosts) && granted(hosts))
            .await;
        assert!(!root.hosts.machines[0].uses);
        alice.agrees(links, online).await;
        assert_eq!(
            (
                alice.hosts.machines[0].uses,
                &alice.hosts.machines[0].grants
            ),
            (true, &None)
        );
        // A grant to another account, a client of its own and its deletion change the
        // admin's rows; they change nothing of alice's, who is pushed nothing of them.
        account(&hosted.app.accounts, "carol", Granted::User).await;
        bounded(links.grant(admin, daemon.id, name("carol")))
            .await
            .unwrap();
        registered(&hosted, "carol").await;
        let mut carol = Following::new(&hosted, "carol").await;
        carol.agrees(links, |hosts| hosts.clients.len() == 1).await;
        let grants = |hosts: &Hosts, granted: &[&str]| {
            let granted = granted.iter().map(|name| name.to_string()).collect();
            hosts.machines[0].grants == Some(granted)
        };
        let carols = |hosts: &Hosts| grants(hosts, &["alice", "carol"]) && hosts.clients.len() == 1;
        root.agrees(links, carols).await;
        let deleted = hosted.app.delete_account(admin, name("carol"));
        bounded(deleted).await.unwrap();
        let gone = |hosts: &Hosts| grants(hosts, &["alice"]) && hosts.clients.is_empty();
        root.agrees(links, gone).await;
        // Nothing is pushed to a connection from the turn that deletes its account, or
        // that ends its sign-in: carol's is not pushed that her client and the machine
        // left what she lists, nor a connection of alice's whose sign-in ended the rename.
        assert!(bounded(carol.subscription.recv()).await.is_err());
        let accounts = &hosted.app.accounts;
        let (token, _) = accounts.sign_in("alice", password("alice")).await.unwrap();
        let signed = accounts.authenticate(&token, chrono::Utc::now()).await;
        let signed = signed.unwrap().unwrap();
        let bearer = (AUTHORIZATION, format!("Bearer {}", token.reveal()));
        let leaving = hosted.display(&[bearer]).await.unwrap();
        let (_, mut left) = bounded(leaving.subscribe_hosts()).await.unwrap();
        let signed_out = accounts.sign_out(signed.leave(), signed.sign_in);
        bounded(signed_out).await.unwrap();
        let settings = MachineSettings {
            name: Some("crate".parse().unwrap()),
            ..MachineSettings::default()
        };
        bounded(links.set(admin, daemon.id, settings))
            .await
            .unwrap();
        let HostsPush::Changed(renamed) = alice.next().await else {
            panic!("alice's subscription lagged");
        };
        assert!(matches!(&renamed[..], [HostDelta::Machine(machine)] if machine.name == "crate"));
        assert!(bounded(left.recv()).await.is_err());
        for following in [&mut root, &mut alice] {
            following.agrees(links, |_| true).await;
            assert_eq!(following.hosts.machines[0].name, "crate");
        }
        daemon.held = None;
        for following in [&mut root, &mut alice] {
            following.agrees(links, offline).await;
        }
        let stale = machine(&hosted.app, &daemon.identity, "box", None, MACHINE + 1);
        assert!(matches!(
            stale.refused().await,
            skyhook_link::Refusal::Version { .. }
        ));
        let outdated = |hosts: &Hosts| hosts.machines[0].out_of_date.is_some();
        for following in [&mut root, &mut alice] {
            following
                .agrees(links, |hosts| offline(hosts) && outdated(hosts))
                .await;
        }
        daemon.start(&hosted).await;
        for following in [&mut root, &mut alice] {
            following.agrees(links, online).await;
        }
        // A daemon that tells its host's totals is shown them while it is online, and
        // offline without them however its connection ends: lost, as its daemon stops
        // in order, or as the machine is revoked.
        daemon.held = None;
        for following in [&mut root, &mut alice] {
            following.agrees(links, offline).await;
        }
        let told = |hosts: &Hosts| online(hosts) && hosts.machines[0].totals.is_some();
        let telling = async |followers: [&mut Following; 2]| {
            let mut telling = machine(&hosted.app, &daemon.identity, "box", None, MACHINE);
            telling.admitted().await;
            for following in followers {
                following.agrees(links, told).await;
            }
            telling
        };
        drop(telling([&mut root, &mut alice]).await);
        for following in [&mut root, &mut alice] {
            following.agrees(links, offline).await;
        }
        let mut stopping = telling([&mut root, &mut alice]).await;
        stopping.stop();
        for following in [&mut root, &mut alice] {
            following.agrees(links, offline).await;
        }
        drop(stopping);
        let revoking = telling([&mut root, &mut alice]).await;
        let revoked = links.revoke(admin, Role::Machine, daemon.id);
        bounded(bounded(revoked).await.unwrap()).await;
        revoking.told(skyhook_link::Refusal::Revoked).await;
        let revoked = |hosts: &Hosts| {
            offline(hosts) && hosts.machines[0].status == display::PeerStatus::Revoked
        };
        for following in [&mut root, &mut alice] {
            following.agrees(links, revoked).await;
        }
        let withdrawn = bounded(links.withdraw(admin, daemon.id, name("alice"))).await;
        bounded(withdrawn.unwrap()).await;
        alice.agrees(links, |_| true).await;
        assert!(alice.hosts.machines.is_empty());
        root.agrees(links, |hosts| hosts.machines[0].grants == Some(Vec::new()))
            .await;

        let identity = registered(&hosted, "alice").await;
        let enrolled = |hosts: &Hosts| hosts.clients.len() == 1;
        let (_directory, served) = directory();
        // A file's server started with a secret in its environment, as a command line
        // shows it.
        let file = "mcp:\n  files: {transport: stdio, start_command: [files], \
                    env: {FILES_TOKEN: env-secret-value}}\n";
        let file = skyhook_config::yaml::read(file, None).unwrap();
        let mcp = skyhook::mcp::McpServerConfig::file(&file, None).unwrap();
        let target = (
            "box".parse().unwrap(),
            serde_json::json!({"host": "box.lan"}),
        );
        let file = skyhook_config::shown::Shown {
            targets: [target].into(),
            mcp: skyhook::mcp::McpServerConfig::shown(&mcp),
        };
        let tethered = tether_showing("skyhook", &hosted, &identity, &served, SPEAKS, file);
        let terminal = tethered.await.unwrap();
        let shown = |hosts: &Hosts| enrolled(hosts) && hosts.clients[0].online();
        // The admin and the client's own account are shown when each terminal connected,
        // what it serves and the totals the terminal told; the account its file's targets
        // and servers with their settings, a server's environment by name alone, and the
        // admin their names alone.
        let told = |hosts: &Hosts| shown(hosts) && hosts.clients[0].totals.is_some();
        for following in [&mut root, &mut alice] {
            following.agrees(links, told).await;
        }
        let serving = &alice.hosts.clients[0].terminals[0].serving;
        let root_of = serving.as_ref().map(|serving| serving.root.clone());
        assert_eq!(root_of, Some(served.display().to_string()));
        let env = serving
            .as_ref()
            .map(|serving| serving.file.mcp["files"]["env"].clone());
        assert_eq!(env, Some(serde_json::json!({"FILES_TOKEN": {"set": true}})));
        let client = PeerId(alice.hosts.clients[0].id.0);
        let kept = format!("{:?}", hosted.app.links.online.terminals(client));
        for held in [
            kept,
            format!("{:?}", alice.hosts),
            format!("{:?}", root.hosts),
        ] {
            assert!(!held.contains("env-secret-value"), "{held}");
        }
        let mut named = alice.hosts.clients[0].terminals.clone();
        let file = &mut named[0].serving.as_mut().unwrap().file;
        let none = serde_json::json!({});
        for settings in (file.targets.values_mut()).chain(file.mcp.values_mut()) {
            assert_ne!(std::mem::replace(settings, none.clone()), none);
        }
        assert_eq!(root.hosts.clients[0].terminals, named);
        drop(terminal);
        let gone = |hosts: &Hosts| {
            enrolled(hosts) && !hosts.clients[0].online() && hosts.clients[0].totals.is_none()
        };
        for following in [&mut root, &mut alice] {
            following.agrees(links, gone).await;
        }
        // A display connection of a terminal no control connection holds is shown until
        // it ends.
        let displaying = displayed(&hosted, &identity, &served, Terminal::generate()).await;
        for following in [&mut root, &mut alice] {
            following.agrees(links, shown).await;
        }
        drop(displaying);
        for following in [&mut root, &mut alice] {
            following.agrees(links, gone).await;
        }
        // Online again as it is revoked, below.
        let revoking = tether(&hosted, &identity, &served, SPEAKS).await.unwrap();
        for following in [&mut root, &mut alice] {
            following.agrees(links, told).await;
        }
        let deleted = links.delete(admin, Role::Machine, daemon.id);
        bounded(bounded(deleted).await.unwrap()).await;
        root.agrees(links, |hosts| hosts.machines.is_empty()).await;

        // Nothing of alice's or the system's came to bob before his own.
        registered(&hosted, "bob").await;
        assert!(of_client(&bob.next().await, "bob"));
        root.agrees(links, |hosts| hosts.clients.len() == 2).await;
        // Nor of bob's before alice's own.
        let alices = caller(&hosted.app.accounts, "alice").await.leave();
        let client = PeerId(alice.hosts.clients[0].id.0);
        let revoked = links.revoke(alices, Role::Client, client);
        bounded(bounded(revoked).await.unwrap()).await;
        assert!(of_client(&alice.next().await, "alice"));
        let revoked = |hosts: &Hosts| {
            let client = &hosts.clients[0];
            let revoked = client.status == display::PeerStatus::Revoked;
            revoked && !client.online() && client.totals.is_none()
        };
        for following in [&mut root, &mut alice] {
            following.agrees(links, revoked).await;
        }
        drop(revoking);
        let promoted = hosted
            .app
            .accounts
            .set_role(admin, name("bob"), Granted::Admin);
        bob.account = bounded(promoted).await.unwrap();
        assert!(matches!(bob.next().await, HostsPush::Lagged(_)));
        bob.agrees(links, |hosts| hosts.clients.len() == 2).await;
    }
}
