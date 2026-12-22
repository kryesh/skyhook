//! Deleting a session for the account it belongs to: its record marked first, so nothing
//! lists or opens it again, then, in a task the server owns, its run ended where it is
//! open, its files removed and its record last.

use std::sync::Arc;

use skyhook::{
    db::{Db, DbError},
    display::local,
};
use skyhook_base::path::TargetPath;
use skyhook_display::identity::SessionId;

use super::index;
use crate::{
    Error, Server,
    account::{Account, AccountId, Caller},
    layer::removed,
    link::Sought,
};

impl Server {
    /// Delete `caller`'s session `session`. It is marked as being deleted, in a turn that
    /// finds the caller's sign-in standing, so from then on nothing lists it and opening
    /// it is refused as opening a session nobody has. The rest is done in a task the
    /// server owns, whatever becomes of the caller, and finished as the server next
    /// starts if it stops first: the session is ended where it is open, its viewers told
    /// why, its journal, its scratch directory and the output the server saved for it are
    /// removed, and then its record. Nothing in its workspace is touched. A session whose
    /// files are not all removed stays marked, its record kept: deleting it again, as
    /// one under way or left so, does the rest again.
    pub(crate) async fn delete_session(
        self: &Arc<Self>,
        caller: &Caller,
        session: SessionId,
    ) -> Result<(), Error> {
        let (server, caller) = (self.clone(), caller.clone());
        self.event(async move {
            let notices = server.links.notices.clone();
            let watched = notices.clone();
            let mark = move |account: &Account, db: &Db| {
                let left = index::watched(db, (account.id, session), watched.listing(account.id))?
                    .map(|was| (account.id, skyhook_display::RowChange::Left(was)));
                if !index::mark(db, account.id, session)? {
                    return Err(Error::NoSession(session));
                }
                Ok((account.id, left))
            };
            let pushed = move |(account, left)| {
                notices.push(left);
                account
            };
            let account = server
                .layers
                .turn_told(caller.leave(), mark, pushed)
                .await?;
            server.deleted(account, session).await?;
            tracing::info!(account = %caller.account.name, %session, "deleted a session");
            Ok(())
        })
        .await
    }

    /// Retry only recorded deletions. Unrecorded files may be newer than the store.
    pub(crate) async fn finish_deletions(self: &Arc<Self>) -> Result<(), DbError> {
        let recorded = self.layers.system.read(index::recorded).await?;
        self.layers.recover(recorded).await?;
        let marked = self.layers.system.read(index::deleting).await?;
        for (account, session) in marked {
            let server = self.clone();
            drop(self.tasks.spawn(async move {
                if server.deleted(account, session).await.is_ok() {
                    tracing::info!(account = account.0, %session, "finished deleting a session");
                }
            }));
        }
        Ok(())
    }

    /// Delete `account`'s session `session`, marked as being deleted. Its record, and
    /// with it the mark, goes only once its files have.
    async fn deleted(&self, account: AccountId, session: SessionId) -> Result<(), Error> {
        let held = self.held.lock().unwrap().get(&account).cloned();
        // Kept until the record is gone, so an open its connection admitted before the
        // mark does not open the session while its files are removed.
        let deleting = match held {
            Some(held) => Some(held.open.delete(session).await),
            None => None,
        };
        let named = session.to_string();
        let mut removing = Ok(());
        for kept in [self.layers.sessions(account), self.layers.spill(account)] {
            removing = removing.and(removed(&kept.join(&named)).await);
        }
        removing?;
        let unrecord = move |db: &Db| index::delete(db, session);
        let unrecorded = self.layers.system.write(unrecord).await;
        let machine = unrecorded.inspect_err(|error| {
            tracing::error!(%session, %error, "a deleted session's record was not removed");
        })?;
        drop(deleting);
        if let Some(machine) = machine {
            // The workspace might no longer exist. Ask only for the daemon's own
            // cache, without resolving a user path or holding up deletion.
            let sought = Sought::Root {
                machine,
                workspace: TargetPath::new("~"),
            };
            let root = self.links.root(account, sought);
            let stopping = self.stopping.clone();
            drop(self.tasks.spawn(async move {
                let cleanup = local::forget_snapshots(&*root, session);
                stopping.run_until_cancelled(cleanup).await;
            }));
        }
        Ok(())
    }
}

#[cfg(test)]
pub(super) mod tests {
    use axum::http::{Method, StatusCode};
    use futures_util::FutureExt as _;
    use skyhook::db::Db;
    use skyhook_display::Attendance::Attended;
    use skyhook_display::{Begin, Closure, List, Missed, Opening};

    use super::index;
    use crate::{
        account::tests::{caller, name},
        http::tests::{Answer, answered},
        sessions::{
            machine::tests::{Daemon, on, system, workspace},
            tests::{Hosted, chat, ended, open},
        },
        tests::{bounded, until},
    };

    /// What deleting `session` through the management API, signed in as `account`, is
    /// answered.
    async fn delete(hosted: &Hosted, account: &str, session: &str) -> Answer {
        let bearer = hosted.bearer(account).await;
        let path = format!("/api/v1/sessions/{session}");
        answered(&hosted.app, Method::DELETE, &path, &[bearer], None).await
    }

    fn snapshot(daemon: &Daemon, session: &str) -> std::path::PathBuf {
        use skyhook_worker::fs::spill::{self, SpillName};
        let spills = daemon.running.as_ref().unwrap().cache.path().join("spill");
        let name = SpillName::unique(&session, "job1-script");
        let (_, path) = spill::create(Some(&spills), &name).unwrap();
        path.native().to_owned()
    }

    /// A session deleted while open on a connected machine is ended, and its viewer's
    /// stream of it ends, its next call told why; its journal and the output the server
    /// saved and the daemon's script snapshot go, but its workspace stays. Another account deleting
    /// it is told it has no such session, as of one nobody has. One on a machine that is
    /// offline is deleted all the same.
    #[tokio::test]
    async fn deleting_a_session_ends_it_and_removes_its_files_but_not_its_workspace() {
        let hosted = Hosted::start().await;
        let mut daemon = system(&hosted, "peer", &["alice"]).await;
        let alice = hosted.connect("alice").await;
        let directory = tempfile::tempdir().unwrap();
        std::fs::write(directory.path().join("report.md"), "kept").unwrap();
        let workspace = workspace(directory.path());
        let viewer = open(&alice, on(daemon.id, &workspace), None).await.unwrap();
        let session = viewer.facts().id;
        let mut updates = bounded(viewer.observe()).await.unwrap().updates;
        let named = session.to_string();
        let cached = snapshot(&daemon, &named);
        let account = hosted.app.accounts.named("alice").await.id;
        let saved = hosted.app.layers.spill(account).join(&named);
        std::fs::create_dir_all(&saved).unwrap();
        let sessions = hosted.app.layers.sessions(account);
        let journal = sessions.join(&named);
        assert!(journal.is_dir());

        let unknown = skyhook_display::identity::SessionId::from_bytes([7; 16]).to_string();
        for session in [&named, &unknown] {
            let refused = delete(&hosted, "root", session).await;
            assert_eq!(refused.refusal(), (StatusCode::NOT_FOUND, "no_session"));
            let message = refused.body["message"].as_str().unwrap();
            assert_eq!(message, format!("you have no session {session}"));
        }
        until(async || hosted.app.tasks.is_empty().then_some(())).await;
        assert!(journal.is_dir() && cached.is_file());

        assert_eq!(
            delete(&hosted, "alice", &named).await.status,
            StatusCode::NO_CONTENT
        );
        assert_eq!(ended(&mut updates).await, Missed::Closed(Closure::Deleted));
        let told = bounded(viewer.call(Begin { choice: None })).await;
        assert_eq!(told.unwrap_err().to_string(), "This session was deleted");
        assert!(!journal.exists() && !saved.exists());
        until(async || (!cached.exists()).then_some(())).await;
        let report = std::fs::read_to_string(directory.path().join("report.md"));
        assert_eq!(report.unwrap(), "kept");
        assert!(
            bounded(alice.call(List::newest()))
                .await
                .unwrap()
                .rows
                .is_empty()
        );
        let resumed = bounded(alice.open(Opening::resume(session, Attended))).await;
        let refused = resumed.err().unwrap().to_string();
        assert_eq!(refused, format!("You have no session {session}"));

        let other = open(&alice, on(daemon.id, &workspace), None).await.unwrap();
        let other = other.facts().id.to_string();
        let cache = daemon.running.as_ref().unwrap().cache.clone();
        let offline = snapshot(&daemon, &other);
        daemon.stop(&alice).await;
        assert_eq!(
            delete(&hosted, "alice", &other).await.status,
            StatusCode::NO_CONTENT
        );
        assert!(!sessions.join(&other).exists());
        until(async || hosted.app.tasks.is_empty().then_some(())).await;
        assert!(offline.is_file());
        drop(cache);
    }

    #[tokio::test]
    async fn deleting_a_session_cannot_reach_a_machine_after_withdrawal() {
        let hosted = Hosted::start().await;
        let daemon = system(&hosted, "peer", &["alice"]).await;
        let alice = hosted.connect("alice").await;
        let directory = tempfile::tempdir().unwrap();
        let place = on(daemon.id, &workspace(directory.path()));
        let viewer = open(&alice, place, None).await.unwrap();
        let named = viewer.facts().id.to_string();
        let cached = snapshot(&daemon, &named);
        let root = caller(&hosted.app.accounts, "root").await.admin().unwrap();
        hosted
            .app
            .links
            .withdraw(root, daemon.id.into(), name("alice"))
            .await
            .unwrap()
            .await;
        assert_eq!(
            delete(&hosted, "alice", &named).await.status,
            StatusCode::NO_CONTENT
        );
        until(async || hosted.app.tasks.is_empty().then_some(())).await;
        assert!(cached.is_file());
    }

    /// Whether no session is marked as being deleted any more on `hosted`, and so none
    /// of those that were is kept.
    async fn none_deleting(hosted: &Hosted) -> bool {
        let marked = hosted.app.layers.system.read(index::deleting).await;
        marked.unwrap().is_empty()
    }

    /// A deletion its caller gives up on as soon as it is asked still finishes: the
    /// session's viewer is told it was deleted and its stream ends, and its journal and
    /// its record go.
    #[tokio::test]
    async fn a_deletion_given_up_on_still_finishes() {
        let hosted = Hosted::start().await;
        let alice = hosted.connect("alice").await;
        let viewer = chat(&alice, None).await;
        let session = viewer.facts().id;
        let mut updates = bounded(viewer.observe()).await.unwrap().updates;
        let journal = hosted.sessions("alice").await.join(session.to_string());
        let caller = caller(&hosted.app.accounts, "alice").await;
        let mut deleting = Box::pin(hosted.app.delete_session(&caller, session));
        assert!((&mut deleting).now_or_never().is_none());
        drop(deleting);
        assert_eq!(ended(&mut updates).await, Missed::Closed(Closure::Deleted));
        until(async || (!journal.exists() && none_deleting(&hosted).await).then_some(())).await;
    }

    /// A deletion whose files cannot all be removed keeps the session marked: its caller
    /// is told the server could not do it, the session is still neither listed nor
    /// opened, and deleting it again once the files can go finishes it.
    #[tokio::test]
    async fn a_deletion_whose_files_stay_keeps_its_mark_until_they_go() {
        let hosted = Hosted::start().await;
        let alice = hosted.connect("alice").await;
        let session = chat(&alice, None).await.facts().id;
        let named = session.to_string();
        let account = hosted.app.accounts.named("alice").await.id;
        let journal = hosted.app.layers.sessions(account).join(&named);
        // A file where the session's saved output would be a directory, which removing
        // that directory fails on.
        let saved = hosted.app.layers.spill(account).join(&named);
        std::fs::create_dir_all(saved.parent().unwrap()).unwrap();
        std::fs::write(&saved, "").unwrap();
        let refused = delete(&hosted, "alice", &named).await;
        let internal = (StatusCode::INTERNAL_SERVER_ERROR, "internal");
        assert_eq!(refused.refusal(), internal);
        assert_eq!(refused.body["message"], "the server could not do this");
        assert!(!none_deleting(&hosted).await);
        assert!(
            bounded(alice.call(List::newest()))
                .await
                .unwrap()
                .rows
                .is_empty()
        );
        let resumed = bounded(alice.open(Opening::resume(session, Attended))).await;
        let refused = resumed.err().unwrap().to_string();
        assert_eq!(refused, format!("You have no session {session}"));

        std::fs::remove_file(&saved).unwrap();
        let deleted = delete(&hosted, "alice", &named).await;
        assert_eq!(deleted.status, StatusCode::NO_CONTENT);
        assert!(none_deleting(&hosted).await && !journal.exists());
    }

    /// A deletion asked of a server that has stopped starts nothing: the server's tasks
    /// were all awaited, and the session stays recorded with its journal.
    #[tokio::test]
    async fn a_deletion_asked_of_a_stopped_server_starts_nothing() {
        let mut hosted = Hosted::start().await;
        let alice = hosted.connect("alice").await;
        let session = chat(&alice, None).await.facts().id;
        let journal = hosted.sessions("alice").await.join(session.to_string());
        let caller = caller(&hosted.app.accounts, "alice").await;
        let account = caller.account.id;
        hosted.stop().await;
        let deleting = hosted.app.delete_session(&caller, session);
        assert!(deleting.now_or_never().is_none());
        assert!(hosted.app.tasks.is_empty());
        let scope = crate::sessions::listed::tests::scope(&hosted, account);
        let find = move |db: &Db| index::find(db, &scope, session);
        assert!(hosted.app.layers.system.read(find).await.unwrap().is_some());
        assert!(journal.is_dir());
    }

    /// Recovery removes a marked session, but a missing index entry is no deletion:
    /// neither the journal nor its spill is adopted or removed on either restart.
    #[tokio::test]
    async fn a_deletion_a_stopped_server_left_is_finished_as_the_next_starts() {
        let mut hosted = Hosted::start().await;
        let alice = hosted.connect("alice").await;
        let session = chat(&alice, None).await.facts().id;
        let missing = chat(&alice, None).await.facts().id;
        let account = hosted.app.accounts.named("alice").await.id;
        let sessions = hosted.app.layers.sessions(account);
        let spill = hosted.app.layers.spill(account);
        let journal = sessions.join(session.to_string());
        let saved = spill.join(session.to_string());
        std::fs::create_dir_all(&saved).unwrap();
        let mark = move |db: &Db| index::mark(db, account, session);
        assert!(hosted.app.layers.system.write(mark).await.unwrap());
        hosted.stop().await;
        assert!(journal.is_dir());

        let forget = move |db: &Db| index::delete(db, missing);
        hosted.app.layers.system.write(forget).await.unwrap();
        let unrecorded = sessions.join(missing.to_string()).join("session.db");
        let bytes = std::fs::read(&unrecorded).unwrap();
        let output = spill.join(missing.to_string());
        std::fs::create_dir_all(&output).unwrap();
        let output = output.join("result");
        std::fs::write(&output, "kept").unwrap();
        for _ in 0..2 {
            hosted.restart().await;
            until(async || none_deleting(&hosted).await.then_some(())).await;
            assert!(!journal.exists() && !saved.exists());
            assert_eq!(std::fs::read(&unrecorded).unwrap(), bytes);
            assert_eq!(std::fs::read_to_string(&output).unwrap(), "kept");
            let alice = hosted.connect("alice").await;
            let listed = bounded(alice.call(List::newest())).await.unwrap();
            assert!(listed.rows.is_empty());
            let resumed = bounded(alice.open(Opening::resume(missing, Attended))).await;
            assert_eq!(
                resumed.err().unwrap().to_string(),
                format!("You have no session {missing}")
            );
            hosted.stop().await;
        }
    }
}
