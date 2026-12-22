//! What an account's display connections are told of what the account holds. Each change
//! of its saved workspaces, session rows, hosts and configuration is pushed in commit
//! order to the subscriptions that follow them. Each change of an account record goes to
//! its own account's subscribers and every admin's. Subscribers to a draft's catalog are
//! told only what kind of document changed and read the catalog again. What owns each
//! event tells the accounts it concerns.

use std::{
    collections::HashMap,
    sync::{Mutex, PoisonError},
};

use skyhook::display::local::{HostsTold, RowChanges};
use skyhook_display::config::effective::ConfigurationDelta;
use skyhook_display::config::row::Named;
use skyhook_display::{Missed, RowChange, Selection, WorkspacePush, identity::HostName};
use std::sync::Arc;
use tokio::sync::broadcast;

use skyhook_display::accounts::AccountDelta;

use crate::account::{AccountChange, AccountId};
use crate::config::{Pushes, Reader, Routing};
use crate::link::{Concerned, Told};

/// How many notices a subscription to a draft's catalog that takes none holds before it
/// lags, which reads the catalog again as one notice does.
const HELD: usize = 16;

/// How many row changes a subscription that takes none is kept, after which it lags and
/// reads what it holds afresh.
const ROWS_HELD: usize = 64;

/// How many changes of accounts a subscription to them that takes none is kept, after
/// which it lags and reads them afresh.
const ACCOUNTS_HELD: usize = 64;

/// What each account some display connection follows is told, and each change of any
/// account's record, for the subscriptions that hold every account.
pub(crate) struct Notices {
    followed: Mutex<HashMap<AccountId, Followed>>,
    every_account: broadcast::Sender<AccountChange>,
    /// What a change of machines is read of the configuration by, for what it pushes.
    routing: Routing,
}

impl Notices {
    pub(crate) fn new(routing: Routing) -> Self {
        Self {
            followed: Mutex::default(),
            every_account: broadcast::channel(ACCOUNTS_HELD).0,
            routing,
        }
    }

    pub(crate) fn routing(&self) -> &Routing {
        &self.routing
    }
}

struct Followed {
    /// That what the account's new sessions launch from may have changed, by the document
    /// that changed.
    reconfigured: broadcast::Sender<Named>,
    rows: broadcast::Sender<RowChanges>,
    searches: Option<broadcast::Sender<RowChanges>>,
    /// Each change of the account's own record, for the subscriptions that hold it alone.
    account: broadcast::Sender<AccountChange>,
    hosts: broadcast::Sender<HostsTold>,
    workspaces: broadcast::Sender<WorkspacePush>,
    selections: broadcast::Sender<Arc<Saved>>,
    /// Each change of each document's configuration as each reader of it reads it, made
    /// as a subscription first follows it and let go once none does.
    configuration: HashMap<(Named, Reader), broadcast::Sender<ConfigurationTold>>,
    /// Each change of every other account's own skills, for the subscriptions of the
    /// account's admin's sign-ins that show them.
    their_skills: broadcast::Sender<ConfigurationTold>,
}

/// Only an active search needs the first prompt alongside row changes.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Listing {
    Rows,
    Search,
}

impl Followed {
    fn push(&self, changes: RowChanges) {
        if let Some(searches) = &self.searches {
            drop(searches.send(changes.clone()));
        }
        drop(self.rows.send(changes));
    }

    fn listing(&self) -> Option<Listing> {
        if self
            .searches
            .as_ref()
            .is_some_and(|stream| stream.receiver_count() > 0)
        {
            Some(Listing::Search)
        } else if self.rows.receiver_count() > 0 {
            Some(Listing::Rows)
        } else {
            None
        }
    }
}

/// The key stays on the server. A recent picker sees only the choice, and a
/// draft sees only submissions for its own product and place.
pub(crate) struct Saved {
    pub peer: Option<i64>,
    pub path: String,
    pub product: HostName,
    pub selection: Selection,
}

impl Notices {
    pub(crate) fn selections(&self, account: AccountId) -> broadcast::Receiver<Arc<Saved>> {
        self.following(account, |followed| followed.selections.subscribe())
    }

    pub(crate) fn saved(&self, account: AccountId, saved: Saved) {
        if let Some(followed) = self.held().get(&account) {
            let _ = followed.selections.send(Arc::new(saved));
        }
    }
}

pub(crate) fn selections<T: Send + 'static>(
    told: broadcast::Receiver<Arc<Saved>>,
    pick: impl Fn(&Saved) -> Option<T> + Send + 'static,
) -> futures_util::stream::BoxStream<'static, Result<T, Missed>> {
    Box::pin(futures_util::stream::try_unfold(
        (told, pick),
        |(mut told, pick)| async move {
            loop {
                let saved = told.recv().await?;
                if let Some(item) = pick(&saved) {
                    return Ok(Some((item, (told, pick))));
                }
            }
        },
    ))
}

/// What is told of a document's configuration as one reader of it reads it.
#[derive(Clone, Debug)]
pub(crate) enum ConfigurationTold {
    /// What changed, in the order it did.
    Changed(Arc<[ConfigurationDelta]>),
    /// What the account may read of it changed as a whole, as its role does: it is read
    /// afresh.
    Afresh,
}

impl Notices {
    fn held(&self) -> std::sync::MutexGuard<'_, HashMap<AccountId, Followed>> {
        self.followed.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// What `follow` takes of what `account`'s connections are told, kept from now on.
    fn following<T>(&self, account: AccountId, follow: impl FnOnce(&mut Followed) -> T) -> T {
        let mut held = self.held();
        follow(held.entry(account).or_insert_with(|| Followed {
            reconfigured: broadcast::channel(HELD).0,
            rows: broadcast::channel(ROWS_HELD).0,
            searches: None,
            account: broadcast::channel(ACCOUNTS_HELD).0,
            hosts: broadcast::channel(ROWS_HELD).0,
            workspaces: broadcast::channel(ROWS_HELD).0,
            selections: broadcast::channel(ROWS_HELD).0,
            configuration: HashMap::new(),
            their_skills: broadcast::channel(ROWS_HELD).0,
        }))
    }

    /// Told each time what `account`'s new sessions launch from may have changed, from now
    /// on, by the document that changed.
    pub(crate) fn reconfigured(&self, account: AccountId) -> broadcast::Receiver<Named> {
        self.following(account, |followed| followed.reconfigured.subscribe())
    }

    /// Tell each subscription to a draft's catalog of `account`, or of every account where
    /// it names none, that `document` changed, which may change what new sessions launch
    /// from.
    pub(crate) fn redraft(&self, account: Option<AccountId>, document: &Named) {
        let held = self.held();
        let followed = concerned(&held, account);
        for (_, followed) in followed {
            drop(followed.reconfigured.send(document.clone()));
        }
    }

    /// Each change of `document`'s configuration as `account` reads it from now on, as an
    /// admin reads it and as any other reader does, the subscription keeping the one it
    /// reads by: asked where a read's snapshot is pinned, as [`rows`](Self::rows) is.
    pub(crate) fn configuration(
        &self,
        account: AccountId,
        document: &Named,
    ) -> [(Reader, broadcast::Receiver<ConfigurationTold>); 2] {
        self.following(account, |followed| {
            // A sender is let go with its last receiver, as the next subscription comes.
            (followed.configuration).retain(|_, sender| sender.receiver_count() > 0);
            [Reader::Admin, Reader::Account].map(|reader| {
                let key = (document.clone(), reader);
                let sender = (followed.configuration.entry(key))
                    .or_insert_with(|| broadcast::channel(ROWS_HELD).0);
                (reader, sender.subscribe())
            })
        })
    }

    /// Each account, and how it reads it, whose configuration of `document` a subscription
    /// follows: of `account` alone where it names one, else of every account. Asked by a
    /// turn that changes the document, which reads it for them only then.
    pub(crate) fn configured(
        &self,
        document: &Named,
        account: Option<AccountId>,
    ) -> Vec<(AccountId, Reader)> {
        let held = self.held();
        let followed = concerned(&held, account);
        let readers = followed.flat_map(|(id, followed)| {
            let read = followed
                .configuration
                .iter()
                .filter(|((named, _), sender)| named == document && sender.receiver_count() > 0);
            read.map(|((_, reader), _)| (*id, *reader))
        });
        readers.collect()
    }

    /// Push each of `changes` to the subscriptions of `document` of the account and reader
    /// it names: told once the turn that made them has committed, before the next begins.
    pub(crate) fn push_configuration(&self, document: &Named, changes: Pushes) {
        let held = self.held();
        for ((account, reader), deltas) in changes {
            if deltas.is_empty() {
                continue;
            }
            let key = (document.clone(), reader);
            let sender = held
                .get(&account)
                .and_then(|held| held.configuration.get(&key));
            if let Some(sender) = sender {
                drop(sender.send(ConfigurationTold::Changed(deltas.into())));
            }
        }
    }

    /// Push `delta` to every subscription of the shared configuration of `account`, or of
    /// every account where it names none, however it reads it.
    pub(crate) fn push_shared(&self, account: Option<AccountId>, delta: ConfigurationDelta) {
        let delta: Arc<[ConfigurationDelta]> = Arc::new([delta]);
        let held = self.held();
        let followed = concerned(&held, account);
        for (_, followed) in followed {
            let senders = followed.configuration.iter();
            let shared = senders.filter(|((named, _), _)| *named == Named::Config);
            for (_, sender) in shared {
                drop(sender.send(ConfigurationTold::Changed(delta.clone())));
            }
        }
    }

    /// Each change of every other account's own skills than `account`'s from now on, for a
    /// subscription of an admin's sign-in of it that shows them.
    pub(crate) fn their_skills(
        &self,
        account: AccountId,
    ) -> broadcast::Receiver<ConfigurationTold> {
        self.following(account, |followed| followed.their_skills.subscribe())
    }

    /// Whether a subscription of another account than `of` shows every other account's
    /// skills, which a change of `of`'s own is read for only then.
    pub(crate) fn shows_their_skills(&self, of: AccountId) -> bool {
        let held = self.held();
        let others = held.iter().filter(|(account, _)| **account != of);
        others
            .into_iter()
            .any(|(_, followed)| followed.their_skills.receiver_count() > 0)
    }

    /// Push `delta`, of the account `of`'s own skills, to every subscription of another
    /// account that shows them.
    pub(crate) fn push_their_skills(&self, of: AccountId, delta: ConfigurationDelta) {
        let delta: Arc<[ConfigurationDelta]> = Arc::new([delta]);
        let held = self.held();
        for (_, followed) in held.iter().filter(|(account, _)| **account != of) {
            drop(
                followed
                    .their_skills
                    .send(ConfigurationTold::Changed(delta.clone())),
            );
        }
    }

    /// Push `delta`, of the account `of`'s own, to every subscription to the shared
    /// configuration that another account reads as an admin reads it.
    pub(crate) fn push_admins(&self, of: AccountId, delta: ConfigurationDelta) {
        let delta: Arc<[ConfigurationDelta]> = Arc::new([delta]);
        let held = self.held();
        let others = held.iter().filter(|(account, _)| **account != of);
        for (_, followed) in others {
            let senders = followed.configuration.iter();
            let admins = senders
                .filter(|((named, reader), _)| *named == Named::Config && *reader == Reader::Admin);
            for (_, sender) in admins {
                drop(sender.send(ConfigurationTold::Changed(delta.clone())));
            }
        }
    }

    /// Tell every subscription to the configuration of `account` that what it may read
    /// changed as a whole, as its role does: each reads it afresh.
    fn reconfigure(&self, account: AccountId) {
        if let Some(followed) = self.held().get(&account) {
            for sender in followed.configuration.values() {
                drop(sender.send(ConfigurationTold::Afresh));
            }
        }
    }

    /// Each change of `account`'s sessions' rows from now on. Asked between the commits
    /// of the turns that push them, where a read's snapshot is pinned
    /// (`Database::read_pinned`), so that a list read in it holds every change pushed
    /// before and none pushed after.
    pub(crate) fn rows(&self, account: AccountId, search: bool) -> broadcast::Receiver<RowChanges> {
        self.following(account, |followed| {
            if search {
                followed
                    .searches
                    .get_or_insert_with(|| broadcast::channel(ROWS_HELD).0)
                    .subscribe()
            } else {
                followed.rows.subscribe()
            }
        })
    }

    pub(crate) fn listing(&self, account: AccountId) -> Option<Listing> {
        self.held().get(&account).and_then(Followed::listing)
    }

    /// Each account whose sessions' rows a subscription follows.
    pub(crate) fn listened(&self) -> Vec<(AccountId, Listing)> {
        self.held()
            .iter()
            .filter_map(|(account, followed)| Some((*account, followed.listing()?)))
            .collect()
    }

    /// Push each of `changes`, in order, to the subscriptions of the account whose session
    /// it is of, each account's together: told once the turn that made them has committed,
    /// before the next begins.
    pub(crate) fn push(&self, changes: impl IntoIterator<Item = (AccountId, RowChange)>) {
        let mut changes = changes.into_iter().peekable();
        let Some((account, first)) = changes.next() else {
            return;
        };
        if changes.peek().is_none() {
            if let Some(followed) = self.held().get(&account) {
                followed.push(Arc::new([first]));
            }
            return;
        }
        let mut by_account = HashMap::from([(account, vec![first])]);
        for (account, change) in changes {
            by_account.entry(account).or_default().push(change);
        }
        let held = self.held();
        for (account, changes) in by_account {
            if let Some(followed) = held.get(&account) {
                followed.push(changes.into());
            }
        }
    }

    pub(crate) fn workspaces(&self, account: AccountId) -> broadcast::Receiver<WorkspacePush> {
        self.following(account, |followed| followed.workspaces.subscribe())
    }

    pub(crate) fn push_workspace(&self, account: AccountId, change: WorkspacePush) {
        if let Some(followed) = self.held().get(&account) {
            drop(followed.workspaces.send(change));
        }
    }

    /// Each change of `account`'s own record, and each of every account's, from now on:
    /// the subscription keeps the one it holds. Asked between the commits of the turns
    /// that push them, as [`rows`](Self::rows) is.
    pub(crate) fn accounts(
        &self,
        account: AccountId,
    ) -> (
        broadcast::Receiver<AccountChange>,
        broadcast::Receiver<AccountChange>,
    ) {
        let own = self.following(account, |followed| followed.account.subscribe());
        (own, self.every_account.subscribe())
    }

    /// Whether a subscription holds `account`'s record: asked by a turn that changes it,
    /// which reads it for them only then.
    pub(crate) fn following_account(&self, account: AccountId) -> bool {
        let held = self.held();
        let own = held.get(&account);
        self.every_account.receiver_count() > 0
            || own.is_some_and(|followed| followed.account.receiver_count() > 0)
    }

    /// Push the change of `account`'s record that `delta` makes to the subscriptions that
    /// hold it, made only where one does: told once the turn that made it has committed,
    /// before the next begins.
    pub(crate) fn push_account(&self, account: AccountId, delta: impl FnOnce() -> AccountDelta) {
        let held = self.held();
        let own = (held.get(&account)).map(|followed| &followed.account);
        let senders = own.into_iter().chain([&self.every_account]);
        let mut senders = senders
            .filter(|sender| sender.receiver_count() > 0)
            .peekable();
        if senders.peek().is_none() {
            return;
        }
        let change = AccountChange {
            account,
            delta: delta(),
        };
        for sender in senders {
            drop(sender.send(change.clone()));
        }
    }

    /// Each change of the hosts `account` lists from now on, asked where a read's snapshot
    /// is pinned, as [`rows`](Self::rows) is.
    pub(crate) fn hosts(&self, account: AccountId) -> broadcast::Receiver<HostsTold> {
        self.following(account, |followed| followed.hosts.subscribe())
    }

    /// Whether any subscription follows the hosts any account lists: asked by a turn that
    /// changes a host, which reads it for them only then.
    pub(crate) fn hosted(&self) -> bool {
        let held = self.held();
        (held.values()).any(|followed| followed.hosts.receiver_count() > 0)
    }

    /// Whether any subscription follows the hosts `account` lists.
    pub(crate) fn hosting(&self, account: AccountId) -> bool {
        let held = self.held();
        held.get(&account)
            .is_some_and(|followed| followed.hosts.receiver_count() > 0)
    }

    /// Push each change of the hosts `told` names, in order, to the subscriptions of the
    /// account it names, each account's together, as [`push`](Self::push) does a row's,
    /// and what it pushes the subscriptions to the shared configuration.
    pub(crate) fn push_hosts(&self, told: Told) {
        let Told {
            hosts,
            configuration,
            redrafted,
        } = told;
        self.push_configuration(&Named::Config, configuration);
        match redrafted {
            Concerned::Nobody => {}
            Concerned::Every => self.redraft(None, &Named::Config),
            Concerned::Accounts(accounts) => {
                for account in accounts {
                    self.redraft(Some(account), &Named::Config);
                }
            }
        }
        let mut by_account = HashMap::<_, Vec<_>>::new();
        for (account, change) in hosts {
            by_account.entry(account).or_default().push(change);
        }
        let held = self.held();
        for (account, changes) in by_account {
            if let Some(followed) = held.get(&account) {
                drop(followed.hosts.send(HostsTold::Changed(changes.into())));
            }
        }
    }

    /// `account`'s role changed. What it lists, reads and drafts follows its role, so each
    /// of its subscriptions to them reads afresh, and is pushed each later change by its
    /// role then.
    pub(crate) fn rerole(&self, account: AccountId) {
        self.rehost(account);
        self.reconfigure(account);
        self.redraft(Some(account), &Named::Config);
    }

    /// Tell every subscription that reads the configuration as an admin reads it that what
    /// it holds is to be read afresh, as where an account goes, and its rows and grants
    /// with it.
    pub(crate) fn reread_admins(&self) {
        for followed in self.held().values() {
            let admins = followed.configuration.iter();
            let admins = admins.filter(|((_, reader), _)| *reader == Reader::Admin);
            for (_, sender) in admins {
                drop(sender.send(ConfigurationTold::Afresh));
            }
        }
    }

    /// Tell the subscriptions to the hosts `account` lists that what it may list changed
    /// as a whole, as its role does: each reads them afresh.
    fn rehost(&self, account: AccountId) {
        if let Some(followed) = self.held().get(&account) {
            drop(followed.hosts.send(HostsTold::Afresh));
        }
    }

    /// Tell every subscription to the hosts that what it holds is to be read afresh, as
    /// where what changed of a host could not be read.
    pub(crate) fn rehost_every(&self) {
        for followed in self.held().values() {
            drop(followed.hosts.send(HostsTold::Afresh));
        }
    }

    /// `account` is gone: nothing more is told it.
    pub(crate) fn forget(&self, account: AccountId) {
        self.held().remove(&account);
    }
}

/// What is followed of `account`, or of every account where it names none.
fn concerned(
    held: &HashMap<AccountId, Followed>,
    account: Option<AccountId>,
) -> impl Iterator<Item = (&AccountId, &Followed)> {
    let one = account.map(|account| held.get_key_value(&account));
    let every = account.is_none().then(|| held.iter());
    one.into_iter().flatten().chain(every.into_iter().flatten())
}

#[cfg(test)]
pub(crate) mod tests {
    use skyhook::display::{ListSubscription, Sessions};
    use skyhook_display::identity::SessionId;
    use skyhook_display::{List, ListPush, Place, Rename, RowDelta, SessionList, SessionRow};

    use crate::{
        account::tests::caller,
        sessions::tests::{Hosted, SPEAKS, directory, open, registered, tether},
        tests::bounded,
    };

    /// The notices of a server hosting the test products.
    pub(crate) fn notices() -> std::sync::Arc<super::Notices> {
        let products = crate::config::tests::products();
        std::sync::Arc::new(super::Notices::new(crate::config::Routing::new(&products)))
    }

    /// Every session a connection lists, newest first, kept by its subscription.
    pub(crate) struct Followed {
        list: SessionList,
        subscription: ListSubscription,
    }

    impl Followed {
        pub(crate) async fn new(sessions: &Sessions) -> Self {
            let query = List::newest().query;
            let (page, subscription) = bounded(sessions.subscribe_list(query.clone()))
                .await
                .unwrap();
            let list = SessionList::of(&query, page);
            Self { list, subscription }
        }

        /// What is pushed next, which the list takes.
        pub(crate) async fn next(&mut self) -> ListPush {
            let push = bounded(self.subscription.recv()).await.unwrap();
            self.list.apply(push.clone());
            push
        }

        /// What `found` finds of `session`'s row, or of its absence, once the pushes have
        /// made the list hold it.
        pub(crate) async fn until<T>(
            &mut self,
            session: SessionId,
            found: impl Fn(Option<&SessionRow>) -> Option<T>,
        ) -> T {
            loop {
                let row = self.list.rows().iter().find(|row| row.id == session);
                if let Some(found) = found(row) {
                    return found;
                }
                self.next().await;
            }
        }
    }

    /// The session the first row a push holds is of.
    fn first(push: &ListPush) -> Option<SessionId> {
        let ListPush::Changed(delta) = push else {
            return None;
        };
        match delta.rows.first()? {
            RowDelta::Upsert(row) => Some(row.id),
            RowDelta::Removed(session) => Some(*session),
        }
    }

    /// Each change of a session's row is pushed to the subscriptions of its own account,
    /// so each of its connections lists what another changed without reading it again,
    /// and to no other account's; a terminal's subscription holds only the sessions its
    /// client rooted in its directory. A session opened, renamed and deleted, and one a
    /// terminal opened.
    #[tokio::test]
    async fn a_rows_change_is_pushed_to_its_own_accounts_subscriptions_alone() {
        let hosted = Hosted::start().await;
        let (web, other) = (hosted.connect("alice").await, hosted.connect("alice").await);
        let root = hosted.connect("root").await;
        let identity = registered(&hosted, "alice").await;
        let (_directory, directory) = directory();
        let terminal = tether(&hosted, &identity, &directory, SPEAKS)
            .await
            .unwrap();
        let mut theirs = Followed::new(&other).await;
        let mut others = Followed::new(&root).await;
        let mut terminals = Followed::new(&terminal.sessions).await;
        let viewer = open(&web, Place::Scratch, None).await.unwrap();
        let session = viewer.facts().id;
        theirs.until(session, |row| row.map(drop)).await;
        let title = Some("named".to_owned());
        bounded(viewer.call(Rename { title })).await.unwrap();
        let titled = |row: Option<&SessionRow>| {
            let title = row?.summary.title.as_ref()?;
            (title.text.as_ref() == "named").then_some(())
        };
        theirs.until(session, titled).await;
        // Nothing of a session in the scratch place came before the terminal's own.
        let own = terminal.open("skyhook").await.facts().id;
        assert_eq!(first(&terminals.next().await), Some(own));
        theirs.until(own, |row| row.map(drop)).await;
        let alice = caller(&hosted.app.accounts, "alice").await;
        bounded(hosted.app.delete_session(&alice, session))
            .await
            .unwrap();
        theirs
            .until(session, |row| row.is_none().then_some(()))
            .await;
        // Nothing of another account's came before its own.
        let mine = open(&root, Place::Scratch, None).await.unwrap();
        assert_eq!(first(&others.next().await), Some(mine.facts().id));
    }
}
