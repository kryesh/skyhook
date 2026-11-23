//! What an account's display connections are told changed of what the account holds: by
//! kind alone, lossy and repeatable, so a connection that misses one asks again what it
//! shows and loses nothing. What owns each event tells the accounts it concerns.

use std::{
    collections::HashMap,
    sync::{Mutex, PoisonError},
};

use skyhook_display::wire::Changed;
use tokio::sync::broadcast;

use crate::account::AccountId;

/// How many notices a connection that takes none holds before it is told everything.
const HELD: usize = 16;

/// The notices of each account some display connection follows.
#[derive(Default)]
pub(crate) struct Notices(Mutex<HashMap<AccountId, broadcast::Sender<Changed>>>);

impl Notices {
    fn held(&self) -> std::sync::MutexGuard<'_, HashMap<AccountId, broadcast::Sender<Changed>>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// What a display connection of `account` is told changed, from now on.
    pub(crate) fn follow(&self, account: AccountId) -> broadcast::Receiver<Changed> {
        let mut held = self.held();
        let sender = held
            .entry(account)
            .or_insert_with(|| broadcast::channel(HELD).0);
        sender.subscribe()
    }

    /// Tell the display connections of each of `accounts` that `changed` changed of what
    /// that account holds.
    pub(crate) fn tell(&self, accounts: impl IntoIterator<Item = AccountId>, changed: Changed) {
        let held = self.held();
        for account in accounts {
            if let Some(sender) = held.get(&account) {
                drop(sender.send(changed));
            }
        }
    }

    /// Tell every account's display connections that `changed` changed of what each
    /// holds, as a change to what every account shares does.
    pub(crate) fn tell_every(&self, changed: Changed) {
        for sender in self.held().values() {
            drop(sender.send(changed));
        }
    }

    /// `account` is gone: nothing more is told it.
    pub(crate) fn forget(&self, account: AccountId) {
        self.held().remove(&account);
    }
}

#[cfg(test)]
mod tests {
    use skyhook::display::Sessions;
    use skyhook_display::Attendance::Attended;
    use skyhook_display::identity::SessionId;
    use skyhook_display::{List, Opening, Place, Rename, Shutdown, wire::Changed};
    use tokio::sync::broadcast;

    use crate::{
        account::tests::{caller, name},
        config::{Change, Named, Row},
        layer::Layer,
        link::{MachineSettings, Role},
        sessions::tests::{Hosted, SPEAKS, directory, open, prompt, registered, system, tether},
        tests::{bounded, until},
    };

    /// What `sessions`' server tells it changed, from now on.
    fn follow(sessions: &Sessions) -> broadcast::Receiver<Changed> {
        let Sessions::Remote(remote) = sessions else {
            unreachable!("a display connection is remote");
        };
        remote.changes()
    }

    /// What `sessions` was told changed before what it asks now is answered: a reply is
    /// posted after every notice the connection was told before it was asked.
    async fn told(sessions: &Sessions, changes: &mut broadcast::Receiver<Changed>) -> Vec<Changed> {
        bounded(sessions.call(List)).await.unwrap();
        let mut told = Vec::new();
        while let Ok(changed) = changes.try_recv() {
            told.push(changed);
        }
        told
    }

    /// Whether `session`'s row, as `sessions` lists it, says its root works.
    async fn working(sessions: &Sessions, session: SessionId) -> bool {
        let rows = bounded(sessions.call(List)).await.unwrap();
        let row = rows.into_iter().find(|row| row.id == session).unwrap();
        row.summary.turn == skyhook_display::session::RootTurn::Working
    }

    /// An account's connections are each told, by kind, what of the account's changed as
    /// it changes, and another account's are told nothing of it: its sessions as one is
    /// opened, closed, reopened, opened to read or deleted, as what a row of one open
    /// shows changes, or as the command line one was rooted on is deleted; its machines
    /// as one it may use is granted it, edited, goes offline or online, is withdrawn from
    /// it or revoked; and its configuration as its own layer changes, as every account's
    /// is as the system's does.
    #[tokio::test]
    async fn an_account_is_told_what_of_its_own_changed() {
        let mut hosted = Hosted::start().await;
        let alice = [hosted.connect("alice").await, hosted.connect("alice").await];
        let root = hosted.connect("root").await;
        let mut theirs = alice.each_ref().map(follow);
        let mut others = follow(&root);
        // `heard` waits for a notice told after the change returned, as what a session
        // holds is told once its change has settled.
        let mut changed = async |kind: Changed, everyone: bool, heard: bool| {
            for (sessions, changes) in alice.iter().zip(&mut theirs) {
                let first = match heard {
                    true => Some(bounded(changes.recv()).await.unwrap()),
                    false => None,
                };
                let told: Vec<_> = first
                    .into_iter()
                    .chain(told(sessions, changes).await)
                    .collect();
                let only = told.iter().all(|told| *told == kind);
                assert!(!told.is_empty() && only, "{kind:?}: {told:?}");
            }
            let told = told(&root, &mut others).await;
            assert_eq!(told.is_empty(), !everyone, "{kind:?}: {told:?}");
        };
        let viewer = open(&alice[0], Place::Scratch, None).await.unwrap();
        let session = viewer.facts().id;
        changed(Changed::Sessions, false, false).await;
        // Its root starting work and finishing it, and its title, as its row shows them.
        let answered = prompt(&viewer, "hi", Vec::new());
        hosted.model.asked().await;
        changed(Changed::Sessions, false, true).await;
        assert!(working(&alice[1], session).await);
        hosted.model.says("done");
        bounded(answered).await.unwrap().unwrap();
        changed(Changed::Sessions, false, true).await;
        until(async || (!working(&alice[1], session).await).then_some(())).await;
        let title = Some("named".to_owned());
        bounded(viewer.call(Rename { title })).await.unwrap();
        changed(Changed::Sessions, false, true).await;
        bounded(viewer.call(Shutdown)).await.unwrap();
        drop(viewer);
        changed(Changed::Sessions, false, false).await;
        let resumed = bounded(alice[1].open(Opening::resume(session, Attended))).await;
        changed(Changed::Sessions, false, false).await;
        bounded(resumed.unwrap().call(Shutdown)).await.unwrap();
        changed(Changed::Sessions, false, false).await;
        let own = caller(&hosted.app.accounts, "alice").await;
        bounded(hosted.app.delete_session(&own, session))
            .await
            .unwrap();
        changed(Changed::Sessions, false, false).await;

        let admin = caller(&hosted.app.accounts, "root").await.admin().unwrap();
        let links = &hosted.app.links;
        let mut daemon = system(&hosted, "box", &["alice"]).await;
        changed(Changed::Machines, false, false).await;
        let settings = MachineSettings {
            name: Some("crate".parse().unwrap()),
            ..MachineSettings::default()
        };
        bounded(links.set(admin, daemon.id.into(), settings))
            .await
            .unwrap();
        changed(Changed::Machines, false, false).await;
        daemon.stop(&alice[0]).await;
        changed(Changed::Machines, false, false).await;
        daemon.start(&hosted).await;
        changed(Changed::Machines, false, false).await;
        let withdrawn = bounded(links.withdraw(admin, daemon.id.into(), name("alice"))).await;
        bounded(withdrawn.unwrap()).await;
        changed(Changed::Machines, false, false).await;
        bounded(links.grant(admin, daemon.id.into(), name("alice")))
            .await
            .unwrap();
        changed(Changed::Machines, false, false).await;
        // Offline, so its revocation alone tells it.
        daemon.stop(&alice[0]).await;
        changed(Changed::Machines, false, false).await;
        let revoked = bounded(links.revoke(admin, Role::Machine, daemon.id.into())).await;
        bounded(revoked.unwrap()).await;
        changed(Changed::Machines, false, false).await;

        let identity = registered(&hosted, "alice").await;
        let (_directory, directory) = directory();
        let terminal = tether(&hosted, &identity, &directory, SPEAKS)
            .await
            .unwrap();
        let viewer = open(&terminal.sessions, Place::Own, None).await.unwrap();
        let rooted = viewer.facts().id;
        bounded(viewer.call(Shutdown)).await.unwrap();
        drop(viewer);
        changed(Changed::Sessions, false, false).await;
        let clients = links.clients(&own.account).await.unwrap();
        let client = clients[0].peer.id;
        let revoked = bounded(links.revoke(own.leave(), Role::Client, client)).await;
        bounded(revoked.unwrap()).await;
        let deleted = bounded(links.delete(own.leave(), Role::Client, client)).await;
        bounded(deleted.unwrap()).await;
        changed(Changed::Sessions, false, false).await;
        // A session whose command line was deleted is opened to read.
        let read = bounded(alice[0].open(Opening::resume(rooted, Attended))).await;
        changed(Changed::Sessions, false, false).await;
        bounded(read.unwrap().call(Shutdown)).await.unwrap();
        changed(Changed::Sessions, false, false).await;

        let depth = || Row::Value {
            key: "max_child_depth".parse().unwrap(),
        };
        let configs = &hosted.app.configs;
        let put = |body: &str| Change::Put(body.to_owned());
        let change = configs.change(own.leave(), Layer::User, Named::Config, depth(), put("2"));
        bounded(change).await.unwrap();
        changed(Changed::Configuration, false, false).await;
        let change = configs.change(admin, Layer::System, Named::Config, depth(), put("3"));
        bounded(change).await.unwrap();
        changed(Changed::Configuration, true, false).await;
    }
}
