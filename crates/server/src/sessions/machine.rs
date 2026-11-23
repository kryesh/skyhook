//! The machine place: a session whose root is a machine its account may use, in a
//! workspace the account named there. Its tools run on the machine, its commands,
//! targets and MCP servers among them, approved as whoever attends it answers; the
//! server holds its skills and instruction text, as for a session in the scratch place.

use std::sync::Arc;

use skyhook::agent::Root;
use skyhook_display::{Machine, MachineId, MachineOwner, Refusal, identity::SessionId};
use skyhook_worker::op::TargetPath;

use super::failed;
use crate::{
    account::AccountId,
    link::{self, Links, Owner, PeerId, Sought, Status, Unreachable, Which},
};

/// The root of a session of `account` on `machine`, in its `workspace`, which the
/// machine resolves: a relative one under the home directory of the user its daemon runs
/// as. It is refused as one that does not exist unless the account may use the machine,
/// and refused at once, with why, while the machine is revoked, out of date or offline,
/// unless it is the session `resume` names. Every connection reaches it afresh, as long as the account may use the machine
/// then, waiting for the machine while it is offline.
pub(super) async fn root(
    links: &Arc<Links>,
    account: AccountId,
    machine: MachineId,
    workspace: &TargetPath,
    resume: Option<SessionId>,
) -> Result<Root, Refusal> {
    let machine = PeerId::from(machine);
    let usable = links.usable_machine(account, machine).await;
    let Some(link::Machine { peer, .. }) = usable.map_err(failed)? else {
        return Err(Refusal::NoMachine(machine.into()));
    };
    let which = || Which::Target(peer.name.clone().into());
    match (peer.status, peer.out_of_date) {
        _ if resume.is_some() => {}
        (Status::Revoked, _) => return Err(Unreachable::Revoked(which()).into()),
        (_, Some(out_of_date)) => {
            let which = which();
            return Err(Unreachable::OutOfDate { which, out_of_date }.into());
        }
        _ if !peer.online => return Err(Refusal::Offline(peer.name.clone())),
        _ => {}
    }
    let workspace = workspace.clone();
    Ok(links.root(account, Sought::Root { machine, workspace }))
}

/// The machines `account` may root a new session on: those it may use that are not
/// revoked.
pub(super) async fn usable(links: &Links, account: AccountId) -> Result<Vec<Machine>, Refusal> {
    let usable = links.usable(account).await.map_err(failed)?;
    let enrolled = usable
        .into_iter()
        .filter(|usable| usable.peer.status == Status::Enrolled);
    let listed = enrolled.map(|link::Machine { owner, peer, .. }| Machine {
        id: peer.id.into(),
        name: peer.name.to_string(),
        owner: match owner {
            Owner::System => MachineOwner::System,
            Owner::Account(name) => MachineOwner::Account(name.to_string()),
        },
        platform: peer.platform,
        online: peer.online,
    });
    Ok(listed.collect())
}

#[cfg(test)]
pub(super) mod tests {
    use skyhook_display::Attendance::Attended;
    use std::{collections::BTreeSet, path::Path};

    use tokio::io::AsyncWriteExt as _;

    use serde_json::json;
    use skyhook::{
        display::{Sessions, Updates, Viewer},
        session::SessionStore,
    };
    use skyhook_display::{
        Answer, Interrupt, List, Machines, Opening, Place, Site, Stats, Update,
        interaction::{ApprovalReply, PromptAnswer},
        session::RuntimeEvent,
    };
    use skyhook_link::{Identity, Refusal as Refused};
    use skyhook_worker::target::Platform;

    use super::*;
    use crate::{
        account::{
            Role as Granted,
            tests::{account, caller, name},
        },
        link::{
            Enrols, Role, Whose,
            tests::{MACHINE, Running, machine},
        },
        sessions::tests::{Asked, Hosted, ended, open, prompt},
        tests::{bounded, until},
    };

    /// A machine's daemon, enrolled and online, and the machine's id.
    pub(crate) struct Daemon {
        pub(crate) id: MachineId,
        identity: Identity,
        name: &'static str,
        pub(crate) running: Option<Running>,
    }

    /// The daemon of a machine named `name` enrolled with `token` on `hosted`, once it
    /// is online.
    pub(crate) async fn enrolled(hosted: &Hosted, token: &str, name: &'static str) -> Daemon {
        let identity = Identity::generate();
        let mut running = machine(&hosted.app, &identity, name, Some(token), MACHINE);
        running.admitted().await;
        let root = caller(&hosted.app.accounts, "root").await;
        let machines = hosted.app.links.machines(&root.account).await.unwrap();
        let key = identity.public_key().to_string();
        let enrolled = machines.iter().find(|machine| machine.peer.key == key);
        Daemon {
            id: enrolled.unwrap().peer.id.into(),
            identity,
            name,
            running: Some(running),
        }
    }

    /// The daemon of a machine of the system's named `name`, which `granted` may use.
    pub(crate) async fn system(hosted: &Hosted, named: &'static str, granted: &[&str]) -> Daemon {
        let root = caller(&hosted.app.accounts, "root").await.admin().unwrap();
        let token = hosted.app.links.rotate(root, Enrols::System).await.unwrap();
        let daemon = enrolled(hosted, &token.reveal(), named).await;
        for account in granted {
            let granting = hosted
                .app
                .links
                .grant(root, daemon.id.into(), name(account));
            granting.await.unwrap();
        }
        daemon
    }

    impl Daemon {
        /// Stop its daemon, once `sessions` lists the machine offline.
        pub(crate) async fn stop(&mut self, sessions: &Sessions) {
            self.running = None;
            until(async || {
                let listed = sessions.call(Machines).await.unwrap();
                let shown = listed.iter().find(|listed| listed.id == self.id)?;
                (!shown.online).then_some(())
            })
            .await;
        }

        /// Stop its daemon, and have one of another version refused as its machine, which
        /// is out of date from then on.
        pub(crate) async fn outdate(&mut self, hosted: &Hosted, sessions: &Sessions) {
            self.stop(sessions).await;
            let stale = machine(&hosted.app, &self.identity, self.name, None, MACHINE + 1);
            assert!(matches!(stale.refused().await, Refused::Version { .. }));
        }

        /// Run its daemon again, once it is online.
        pub(crate) async fn start(&mut self, hosted: &Hosted) {
            let mut running = machine(&hosted.app, &self.identity, self.name, None, MACHINE);
            running.admitted().await;
            self.running = Some(running);
        }
    }

    /// A directory of the machine, as the machine spells it.
    pub(crate) fn workspace(directory: &Path) -> TargetPath {
        let canonical = std::fs::canonicalize(directory).unwrap();
        TargetPath::new(canonical.to_str().unwrap())
    }

    pub(crate) fn on(machine: MachineId, workspace: &TargetPath) -> Place {
        Place::Machine {
            machine,
            workspace: workspace.clone(),
        }
    }

    /// The model's next request, every approval `viewer`'s session asks for until then
    /// allowed.
    pub(crate) async fn allowing(
        hosted: &mut Hosted,
        viewer: &Viewer,
        updates: &mut Updates,
    ) -> Asked {
        bounded(async {
            loop {
                tokio::select! {
                    asked = hosted.model.asked.recv() => return asked.unwrap(),
                    update = updates.recv() => {
                        if let Ok(Update::Event(update)) = update
                            && let RuntimeEvent::Asked { prompt, .. } = update.event
                        {
                            let answer = PromptAnswer::Approval(ApprovalReply::Allow);
                            let _ = viewer.call(Answer { prompt, answer }).await;
                        }
                    }
                }
            }
        })
        .await
    }

    /// A turn of a session, begun: its model asked, and not yet answered.
    pub(crate) struct Begun {
        pub(crate) answered: tokio::task::JoinHandle<Result<String, Refusal>>,
        pub(crate) updates: Updates,
    }

    pub(crate) async fn begun(hosted: &mut Hosted, viewer: &Viewer) -> Begun {
        let updates = bounded(viewer.observe()).await.unwrap().updates;
        let answered = prompt(viewer, "run it", Vec::new());
        hosted.model.asked().await;
        Begun { answered, updates }
    }

    impl Begun {
        /// What `viewer`'s session's model is told of `calls`, made together, every
        /// approval allowed.
        pub(crate) async fn step<const N: usize>(
            &mut self,
            hosted: &mut Hosted,
            viewer: &Viewer,
            calls: [(&str, serde_json::Value); N],
        ) -> [String; N] {
            hosted.model.calls(&calls);
            let mut results = allowing(hosted, viewer, &mut self.updates).await.results();
            let told = results.split_off(results.len() - N);
            told.try_into().unwrap()
        }

        /// Once the model ends the turn and the session answers.
        pub(crate) async fn done(self, hosted: &Hosted) {
            hosted.model.says("done");
            bounded(self.answered).await.unwrap().unwrap();
        }
    }

    /// What `viewer`'s session's model is told of its call of `tool` with `arguments`,
    /// every approval allowed, the session answering after.
    pub(crate) async fn called(
        hosted: &mut Hosted,
        viewer: &Viewer,
        tool: &str,
        arguments: serde_json::Value,
    ) -> String {
        let mut turn = begun(hosted, viewer).await;
        let [told] = turn.step(hosted, viewer, [(tool, arguments)]).await;
        turn.done(hosted).await;
        told
    }

    /// Why `viewer`'s next prompt is refused before its model is asked anything.
    async fn refused(viewer: &Viewer) -> String {
        let answered = bounded(prompt(viewer, "run it", Vec::new())).await;
        answered.unwrap().unwrap_err().to_string()
    }

    /// Once `viewer`'s session's root agent is at work or not, as `busy` says.
    pub(crate) async fn busy(viewer: &Viewer, busy: bool) {
        until(async || {
            let snapshot = viewer.observe().await.ok()?.snapshot;
            let root = &snapshot.activity[&viewer.facts().root];
            (root.state.is_busy() == busy).then_some(())
        })
        .await;
    }

    /// Once `account`'s session `session` is closed.
    pub(crate) async fn closed(
        hosted: &Hosted,
        account: &str,
        session: skyhook_display::identity::SessionId,
    ) {
        let sessions = hosted.sessions(account).await;
        until(async || (!SessionStore::is_open(&sessions, session).await.unwrap()).then_some(()))
            .await;
    }

    /// An account is listed the machines it may use, opens a session on one in a
    /// workspace there, and its commands run there, in that workspace. Closed, the
    /// session is listed, and resumed it runs on that machine, in that workspace, again.
    #[tokio::test]
    async fn a_session_on_a_machine_runs_its_commands_there_and_resumes_there() {
        let mut hosted = Hosted::start().await;
        let daemon = system(&hosted, "peer", &["alice"]).await;
        let alice = hosted.connect("alice").await;
        let listed = bounded(alice.call(Machines)).await.unwrap();
        let expected = Machine {
            id: daemon.id,
            name: "peer".to_owned(),
            owner: MachineOwner::System,
            platform: Platform::current(),
            online: true,
        };
        assert_eq!(listed, [expected]);
        let directory = tempfile::tempdir().unwrap();
        let workspace = workspace(directory.path());
        let viewer = open(&alice, on(daemon.id, &workspace), None).await.unwrap();
        let session = viewer.facts().id;
        let printed = called(&mut hosted, &viewer, "exec", json!({"command": "pwd"})).await;
        assert!(printed.contains(workspace.as_str()), "{printed}");

        drop((viewer, alice));
        closed(&hosted, "alice", session).await;
        let alice = hosted.connect("alice").await;
        let listed = bounded(alice.call(List)).await.unwrap();
        let site = Site::Machine {
            machine: daemon.id,
            name: Some("peer".to_owned()),
            workspace: workspace.clone(),
        };
        assert_eq!(listed.len(), 1);
        assert_eq!((listed[0].id, &listed[0].site), (session, &site));
        assert_eq!(listed[0].product.as_str(), "skyhook");
        let resumed = bounded(alice.open(Opening::resume(session, Attended)))
            .await
            .unwrap();
        let printed = called(&mut hosted, &resumed, "exec", json!({"command": "pwd"})).await;
        assert!(printed.contains(workspace.as_str()), "{printed}");
    }

    /// No account roots a session on a machine it may not use, nor resumes one there:
    /// another account's own machine, by an admin too, a system machine not granted to
    /// it, or one whose grant was withdrawn. It is told what it is told of a machine
    /// that does not exist, and is listed none of them; its session there is listed with
    /// the machine's id alone.
    #[tokio::test]
    async fn an_account_roots_no_session_on_a_machine_it_may_not_use() {
        let hosted = Hosted::start().await;
        let ungranted = system(&hosted, "ungranted", &[]).await;
        account(&hosted.app.accounts, "bob", Granted::User).await;
        let bob = caller(&hosted.app.accounts, "bob").await.leave();
        let own = Enrols::Account(Whose::Own);
        let token = hosted.app.links.rotate(bob, own).await.unwrap();
        let bobs = enrolled(&hosted, &token.reveal(), "peer").await;
        let granted = system(&hosted, "peer", &["alice"]).await;
        let directory = tempfile::tempdir().unwrap();
        let workspace = workspace(directory.path());

        let alice = hosted.connect("alice").await;
        let listed = bounded(alice.call(Machines)).await.unwrap();
        assert_eq!(
            Vec::from_iter(listed.iter().map(|listed| listed.id)),
            [granted.id]
        );
        let refused = async |sessions: &Sessions, machine: MachineId| {
            let refused = open(sessions, on(machine, &workspace), None).await;
            let message = refused.err().unwrap().to_string();
            assert_eq!(message, format!("You may use no machine {machine}"));
        };
        for machine in [ungranted.id, bobs.id, MachineId(999)] {
            refused(&alice, machine).await;
        }
        refused(&hosted.connect("root").await, bobs.id).await;

        let viewer = open(&alice, on(granted.id, &workspace), None)
            .await
            .unwrap();
        let session = viewer.facts().id;
        let root = caller(&hosted.app.accounts, "root").await.admin().unwrap();
        let withdrawn = hosted
            .app
            .links
            .withdraw(root, granted.id.into(), name("alice"));
        withdrawn.await.unwrap().await;
        drop((viewer, alice));
        closed(&hosted, "alice", session).await;
        let alice = hosted.connect("alice").await;
        let listed = bounded(alice.call(List)).await.unwrap();
        let unnamed = Site::Machine {
            machine: granted.id,
            name: None,
            workspace,
        };
        assert_eq!(listed[0].site, unnamed);
        let resumed = bounded(alice.open(Opening::resume(session, Attended))).await;
        let message = resumed.err().unwrap().to_string();
        assert_eq!(message, format!("You may use no machine {}", granted.id));
    }

    /// Work on a machine that is offline waits for it, and goes on once its daemon
    /// connects again; work interrupted while it waits stops waiting.
    #[tokio::test]
    async fn work_waits_for_its_machine_until_it_connects_or_is_interrupted() {
        let mut hosted = Hosted::start().await;
        let mut daemon = system(&hosted, "peer", &["alice"]).await;
        let alice = hosted.connect("alice").await;
        let directory = tempfile::tempdir().unwrap();
        let workspace = workspace(directory.path());
        let viewer = open(&alice, on(daemon.id, &workspace), None).await.unwrap();

        daemon.stop(&alice).await;
        let answered = prompt(&viewer, "hello", Vec::new());
        busy(&viewer, true).await;
        daemon.start(&hosted).await;
        hosted.model.asked().await;
        hosted.model.says("hello");
        assert_eq!(bounded(answered).await.unwrap().unwrap(), "hello");

        daemon.stop(&alice).await;
        let answered = prompt(&viewer, "hello again", Vec::new());
        busy(&viewer, true).await;
        bounded(viewer.call(Interrupt)).await.unwrap();
        let interrupted = bounded(answered).await.unwrap().unwrap_err();
        assert_eq!(interrupted, skyhook_display::Refusal::Interrupted);
        busy(&viewer, false).await;
    }

    /// What `account`'s session `session` journaled of its turns and jobs, one line per
    /// record, with `workspace` written as a placeholder, in no fixed order: jobs ending
    /// side by side record in none.
    pub(crate) async fn journaled(
        hosted: &Hosted,
        account: &str,
        session: SessionId,
        workspace: &str,
    ) -> Vec<String> {
        use skyhook::db::{Db, OpenMode};
        let account = caller(&hosted.app.accounts, account).await.account.id;
        let kept = hosted
            .app
            .layers
            .sessions(account)
            .join(session.to_string());
        let journal = Db::connect(&kept.join("session.db"), OpenMode::ReadOnly).unwrap();
        let sql = "SELECT e.agent || ' ' || e.kind, coalesce(t.state, f.state, ''), \
                   coalesce(j.tool || ' ' || j.background, ''), \
                   coalesce(d.operation || ' ' || d.subject || ' ' || d.site || ' ' || \
                   d.effects || ' ' || d.request || ' ' || d.cause, '') \
                   FROM entry e LEFT JOIN job_transition t ON t.entry = e.seq \
                   LEFT JOIN job_finish f ON f.entry = e.seq \
                   LEFT JOIN job j ON j.id = coalesce(t.job, f.job) \
                   LEFT JOIN job_finish_diagnostic d ON d.finish = e.seq \
                   UNION ALL SELECT 'tool_result', result, is_error || '', '' FROM tool_result";
        let records = journal.query(sql, Vec::new(), |row| {
            let columns = (0..4).map(|column| row.get::<String>(column));
            Ok(columns.collect::<Result<Vec<_>, _>>()?.join(" | "))
        });
        let mut records = records.unwrap();
        for record in &mut records {
            *record = record.replace(workspace, "<workspace>");
        }
        records.sort();
        records
    }

    /// Set `viewer`'s session at work on its root: a command running in the foreground,
    /// and a command and an agent, whose model is asked and answers nothing, in the
    /// background; once the session has taken output of both commands, so each waits on
    /// its process. A process begun on the root may not yet be the session's to wait on:
    /// a stop then finds its call still starting, and records it so.
    pub(crate) async fn at_work(hosted: &mut Hosted, viewer: &Viewer) {
        use skyhook_display::{SetApprovals, interaction::ApprovalMode};
        let mode = ApprovalMode::Allow;
        bounded(viewer.call(SetApprovals { mode })).await.unwrap();
        let mut updates = bounded(viewer.observe()).await.unwrap().updates;
        drop(prompt(viewer, "wait", Vec::new()));
        hosted.model.asked().await;
        let begun = json!(["sh", "-c", "echo begun; exec sleep 60"]);
        hosted.model.calls(&[
            ("exec", json!({"command": begun})),
            ("exec", json!({"command": begun, "bg": true})),
            ("agent", json!({"prompt": "help", "bg": true})),
        ]);
        hosted.model.asked().await;
        let (mut commands, mut output) = (BTreeSet::new(), BTreeSet::new());
        bounded(async {
            while commands.intersection(&output).count() < 2 {
                let Update::Event(update) = updates.recv().await.unwrap() else {
                    continue;
                };
                match update.event {
                    RuntimeEvent::Job(job) if job.spec.tool == "exec" => commands.insert(job.id),
                    RuntimeEvent::OutputChanged { job, .. } => output.insert(job),
                    _ => false,
                };
            }
        })
        .await;
    }

    /// A root taken away while its session works leaves the session as a terminal's quit
    /// leaves it: what runs there ends cancelled while the machine still answers, and
    /// only then does the session's stream to it end, in order, so the session's journal
    /// keeps the same records and its model reads the same. Taken away by the server's
    /// stop, by revoking the machine, by withdrawing the account's grant to it, and by
    /// the machine's daemon stopping in order; a stop whose machine reads nothing more
    /// completes once the machine's connection is lost. Reopened, the session rests
    /// interrupted and asks nothing until a continue, which runs once the machine may be
    /// used.
    #[tokio::test]
    async fn a_root_taken_away_leaves_a_session_as_a_quit_does() {
        use skyhook_display::{Closure, Continue, Missed, Shutdown};
        use skyhook_worker::protocol::serve::Ended;
        #[derive(Debug)]
        enum Ending {
            Quit,
            Stop,
            Lost,
            Revoked,
            Withdrawn,
            DaemonStopped,
        }
        // Each ending on a server of its own, side by side: the journal the quit leaves
        // is what the others are held to.
        let taken = async |ending: Ending| {
            let mut hosted = Hosted::start().await;
            let mut daemon = system(&hosted, "peer", &["alice"]).await;
            let alice = hosted.connect("alice").await;
            let directory = tempfile::tempdir().unwrap();
            let workspace = workspace(directory.path());
            let viewer = open(&alice, on(daemon.id, &workspace), None).await.unwrap();
            let session = viewer.facts().id;
            at_work(&mut hosted, &viewer).await;
            let mut updates = bounded(viewer.observe()).await.unwrap().updates;
            let root = caller(&hosted.app.accounts, "root").await.admin().unwrap();
            let (links, machine) = (hosted.app.links.clone(), daemon.id.into());
            match ending {
                Ending::Quit => bounded(viewer.call(Shutdown)).await.unwrap(),
                Ending::Stop => hosted.stop().await,
                Ending::Lost => {
                    daemon.running.as_ref().unwrap().mute();
                    hosted.stopping();
                    // Once each of the three jobs at work has ended.
                    let at = workspace.as_str();
                    until(async || {
                        let records = journaled(&hosted, "alice", session, at).await;
                        let finished = records
                            .iter()
                            .filter(|record| record.starts_with("1 job_finished"));
                        (finished.count() == 3).then_some(())
                    })
                    .await;
                    daemon.running = None;
                    hosted.stopped().await;
                }
                Ending::Revoked => {
                    links
                        .revoke(root, Role::Machine, machine)
                        .await
                        .unwrap()
                        .await
                }
                Ending::Withdrawn => {
                    links
                        .withdraw(root, machine, name("alice"))
                        .await
                        .unwrap()
                        .await
                }
                Ending::DaemonStopped => daemon.running.as_mut().unwrap().stop(),
            }
            closed(&hosted, "alice", session).await;
            let closure = match ending {
                Ending::Quit => Closure::Stopped,
                Ending::Stop | Ending::Lost => Closure::Stopping,
                Ending::Revoked => Closure::MachineRevoked,
                Ending::Withdrawn => Closure::MachineWithdrawn,
                Ending::DaemonStopped => Closure::MachineStopped,
            };
            assert_eq!(ended(&mut updates).await, Missed::Closed(closure));
            drop((viewer, alice));
            let records = journaled(&hosted, "alice", session, workspace.as_str()).await;
            if let Some(running) = &mut daemon.running {
                let ended = running.ended().await;
                let requested = (workspace.as_str().to_owned(), Ended::Requested);
                assert_eq!(ended, requested, "{ending:?}");
            }
            match ending {
                Ending::Stop | Ending::Lost => {
                    hosted.restart().await;
                    daemon.start(&hosted).await;
                }
                Ending::Withdrawn => {
                    let alice = hosted.connect("alice").await;
                    let refused = bounded(alice.open(Opening::resume(session, Attended))).await;
                    let refused = refused.err().unwrap().to_string();
                    assert_eq!(refused, format!("You may use no machine {}", daemon.id));
                    links.grant(root, machine, name("alice")).await.unwrap();
                }
                Ending::DaemonStopped => daemon.start(&hosted).await,
                Ending::Quit | Ending::Revoked => {}
            }
            let alice = hosted.connect("alice").await;
            let viewer = bounded(alice.open(Opening::resume(session, Attended)))
                .await
                .unwrap();
            let snapshot = bounded(viewer.observe()).await.unwrap().snapshot;
            assert!(
                snapshot.continuable() && !snapshot.phase.runs(),
                "{ending:?}"
            );
            assert!(hosted.model.asked.try_recv().is_err());
            let (model, mode) = crate::sessions::tests::root_runs(&viewer).await;
            let continued = bounded(viewer.call(Continue { model, mode })).await;
            match ending {
                Ending::Revoked => {
                    let refused = continued.err().unwrap().to_string();
                    let revoked = "the machine `peer` this session is rooted on was revoked";
                    assert!(refused.contains(revoked), "{refused}");
                }
                _ => {
                    continued.unwrap();
                    hosted.model.asked().await;
                }
            }
            (ending, records)
        };
        let endings = [
            Ending::Quit,
            Ending::Stop,
            Ending::Lost,
            Ending::Revoked,
            Ending::Withdrawn,
            Ending::DaemonStopped,
        ];
        let taken = futures_util::future::join_all(endings.map(taken)).await;
        let quit = &taken[0].1;
        for (ending, records) in &taken[1..] {
            assert_eq!(records, quit, "{ending:?}");
        }
    }

    /// A new session on a machine that is offline is refused at once, naming it; one
    /// already rooted there still resumes, its work waiting for the machine. One on a
    /// machine whose daemon is out of date, or that was revoked, is refused saying so.
    #[tokio::test]
    async fn a_new_session_on_a_machine_it_cannot_reach_is_refused_with_why() {
        let hosted = Hosted::start().await;
        let mut daemon = system(&hosted, "peer", &["alice"]).await;
        let alice = hosted.connect("alice").await;
        let directory = tempfile::tempdir().unwrap();
        let workspace = workspace(directory.path());
        let viewer = open(&alice, on(daemon.id, &workspace), None).await.unwrap();
        let session = viewer.facts().id;
        drop(viewer);
        closed(&hosted, "alice", session).await;

        daemon.stop(&alice).await;
        let refused = open(&alice, on(daemon.id, &workspace), None).await;
        assert_eq!(
            refused.err().unwrap().to_string(),
            "The machine `peer` is offline: open a session on it once its daemon is connected"
        );
        let resumed = bounded(alice.open(Opening::resume(session, Attended))).await;
        assert_eq!(resumed.unwrap().facts().id, session);

        daemon.outdate(&hosted, &alice).await;
        let refused = open(&alice, on(daemon.id, &workspace), None).await;
        let link = skyhook_link::VERSION;
        let outdated = format!(
            "the machine `peer` is out of date: its daemon speaks link {link} and protocol {}, \
             and the server link {link} and protocol {MACHINE}; update its daemon",
            MACHINE + 1
        );
        assert_eq!(refused.err().unwrap().to_string(), outdated);
        // Connecting as the server speaks leaves it up to date.
        daemon.start(&hosted).await;
        daemon.stop(&alice).await;
        let root = caller(&hosted.app.accounts, "root").await.admin().unwrap();
        let revoking = hosted
            .app
            .links
            .revoke(root, Role::Machine, daemon.id.into());
        revoking.await.unwrap().await;
        let refused = open(&alice, on(daemon.id, &workspace), None).await;
        assert_eq!(
            refused.err().unwrap().to_string(),
            "the machine `peer` was revoked"
        );
    }

    /// A workspace that is not an absolute path is resolved by the machine, under the
    /// home directory of the user its daemon runs as, climbing out of it too; the
    /// session works there and is kept at the absolute path it resolved.
    #[tokio::test]
    async fn a_relative_workspace_resolves_under_the_machine_users_home_and_is_kept_absolute() {
        let mut hosted = Hosted::start().await;
        let daemon = system(&hosted, "peer", &["alice"]).await;
        let alice = hosted.connect("alice").await;
        let directory = tempfile::tempdir().unwrap();
        let absolute = workspace(directory.path());
        let home = std::fs::canonicalize(std::env::home_dir().unwrap()).unwrap();
        let up = "../".repeat(home.components().count() - 1);
        let relative = TargetPath::new(format!("{up}{}", &absolute.as_str()[1..]));
        let viewer = open(&alice, on(daemon.id, &relative), None).await.unwrap();
        let printed = called(&mut hosted, &viewer, "exec", json!({"command": "pwd"})).await;
        assert!(printed.contains(absolute.as_str()), "{printed}");
        let account = caller(&hosted.app.accounts, "alice").await.account.id;
        let session = viewer.facts().id;
        let find = move |db: &skyhook::db::Db| super::super::index::find(db, account, session);
        let (_, kept) = hosted.app.layers.system.read(find).await.unwrap().unwrap();
        let rooted = super::super::index::Rooted::Machine {
            machine: daemon.id,
            workspace: absolute,
        };
        assert_eq!(kept, super::super::index::Kept::Rooted(rooted));
    }

    /// A session whose machine's daemon is found out of date fails its next work there
    /// at once: a call its model makes, as on a machine no longer available to it, and a
    /// viewer's prompt, with both versions.
    #[tokio::test]
    async fn a_session_whose_daemon_is_out_of_date_fails_at_once() {
        let mut hosted = Hosted::start().await;
        let mut daemon = system(&hosted, "peer", &["alice"]).await;
        let alice = hosted.connect("alice").await;
        let directory = tempfile::tempdir().unwrap();
        let workspace = workspace(directory.path());
        let viewer = open(&alice, on(daemon.id, &workspace), None).await.unwrap();
        let mut turn = begun(&mut hosted, &viewer).await;
        daemon.outdate(&hosted, &alice).await;
        let exec = ("exec", json!({"command": "true"}));
        let [told] = turn.step(&mut hosted, &viewer, [exec]).await;
        turn.done(&hosted).await;
        let reason = "connect root failed: the machine this session is rooted on is no longer \
                      available to it";
        assert!(told.contains(reason), "{told}");
        let printed = refused(&viewer).await;
        let link = skyhook_link::VERSION;
        let outdated = format!(
            "the machine `peer` this session is rooted on is out of date: its daemon speaks \
             link {link} and protocol {}, and the server link {link} and protocol {MACHINE}",
            MACHINE + 1
        );
        assert!(printed.contains(&outdated), "{printed}");
    }

    /// Deleting a revoked machine ends a view of a session on it, which its revocation
    /// left to resume, and keeps the session listed as one whose machine was deleted: a
    /// signed-in front end opens it to read, where a prompt is refused saying so, and a
    /// terminal opens none. The machine's key enrols again, as a new machine.
    #[tokio::test]
    async fn a_deleted_machines_session_is_kept_to_read_and_runs_no_more() {
        use crate::sessions::tests::{SPEAKS, directory, registered, tether};
        use skyhook_display::{Closure, Missed, Outline, Uprooted};
        let hosted = Hosted::start().await;
        let daemon = system(&hosted, "peer", &["alice"]).await;
        let alice = hosted.connect("alice").await;
        let kept = tempfile::tempdir().unwrap();
        let place = on(daemon.id, &workspace(kept.path()));
        let session = open(&alice, place, None).await.unwrap().facts().id;
        let root = caller(&hosted.app.accounts, "root").await.admin().unwrap();
        let (links, peer) = (&hosted.app.links, daemon.id.into());
        links.revoke(root, Role::Machine, peer).await.unwrap().await;
        let viewer = bounded(alice.open(Opening::resume(session, Attended))).await;
        let viewer = viewer.unwrap();
        let mut updates = bounded(viewer.observe()).await.unwrap().updates;
        bounded(links.delete(root, Role::Machine, peer))
            .await
            .unwrap()
            .await;
        let deleted = Missed::Closed(Closure::MachineDeleted);
        assert_eq!(ended(&mut updates).await, deleted);
        drop(viewer);
        closed(&hosted, "alice", session).await;

        let listed = bounded(alice.call(List)).await.unwrap();
        assert_eq!(listed[0].site, Site::Deleted(Uprooted::Machine));
        bounded(alice.call(Stats { session })).await.unwrap();
        let reader = bounded(alice.open(Opening::resume(session, Attended))).await;
        let reader = reader.unwrap();
        bounded(reader.call(Outline)).await.unwrap();
        let refused = bounded(prompt(&reader, "again", Vec::new())).await.unwrap();
        let deleted = "the machine this session is rooted on was deleted";
        let refused = refused.unwrap_err().to_string();
        assert!(refused.contains(deleted), "{refused}");
        let (_directory, directory) = directory();
        let identity = registered(&hosted, "alice").await;
        let terminal = tether(&hosted, &identity, &directory, SPEAKS)
            .await
            .unwrap();
        let opened = bounded(terminal.sessions.open(Opening::resume(session, Attended))).await;
        let refused = opened.err().unwrap().to_string();
        assert!(refused.contains(deleted), "{refused}");

        let token = links.rotate(root, Enrols::System).await.unwrap().reveal();
        let mut again = machine(&hosted.app, &daemon.identity, "peer", Some(&token), MACHINE);
        again.admitted().await;
        let admin = caller(&hosted.app.accounts, "root").await.account;
        let listed = links.machines(&admin).await.unwrap();
        let ids = Vec::from_iter(listed.iter().map(|listed| MachineId::from(listed.peer.id)));
        assert_eq!(ids.len(), 1);
        assert_ne!(ids[0], daemon.id);
    }

    /// A skill a session on a machine loads while a file of it is being uploaded is
    /// copied without the upload; the next load once the upload has landed brings the
    /// copy in step with the file it put there, and nothing else.
    #[tokio::test]
    async fn a_skill_loaded_while_a_file_of_it_uploads_is_copied_without_it_until_it_lands() {
        let mut hosted = Hosted::start().await;
        let daemon = system(&hosted, "peer", &["alice"]).await;
        let skill = "---\ndescription: A kit\n---\nUse it.";
        crate::skills::tests::placed(&hosted.data.join("skills"), "kit", skill);
        let (mut sending, body) = tokio::io::duplex(64);
        let (app, root) = (
            hosted.app.clone(),
            caller(&hosted.app.accounts, "root").await,
        );
        let upload = tokio::spawn(async move {
            let (name, path) = ("kit".parse().unwrap(), "notes.txt".to_owned());
            app.layers
                .put(&root, crate::layer::Layer::System, name, path, body)
                .await
        });
        sending.write_all(b"half of ").await.unwrap();
        let staging = hosted.data.join("staging");
        until(async || std::fs::read_dir(&staging).ok()?.next())
            .await
            .unwrap();

        let alice = hosted.connect("alice").await;
        let directory = tempfile::tempdir().unwrap();
        let workspace = workspace(directory.path());
        let viewer = open(&alice, on(daemon.id, &workspace), None).await.unwrap();
        let mut load = async || {
            let answered = prompt(&viewer, "load the kit", Vec::new());
            hosted.model.asked().await;
            hosted.model.calls(&[("skill", json!({"name": "kit"}))]);
            let results = hosted.model.asked().await.results();
            hosted.model.says("loaded");
            bounded(answered).await.unwrap().unwrap();
            let result: String = serde_json::from_str(&results[0]).unwrap();
            let location = result.split_once("\"path\":\"").unwrap().1;
            let copy = Path::new(location.split_once('"').unwrap().0);
            let mut held: Vec<_> = (std::fs::read_dir(copy).unwrap())
                .map(|entry| entry.unwrap().file_name().into_string().unwrap())
                .collect();
            held.sort();
            let notes = std::fs::read_to_string(copy.join("notes.txt")).ok();
            (held, notes)
        };
        assert_eq!(load().await, (vec!["SKILL.md".to_owned()], None));
        sending.write_all(b"the notes").await.unwrap();
        drop(sending);
        bounded(upload).await.unwrap().unwrap();
        let landed = vec!["SKILL.md".to_owned(), "notes.txt".to_owned()];
        assert_eq!(load().await, (landed, Some("half of the notes".to_owned())));
    }

    /// A session opened in a workspace through a link runs in the directory the link
    /// led to as it opened, where it is kept: its machine reconnected, with the link
    /// gone, it runs there still.
    #[tokio::test]
    async fn a_live_session_reconnects_to_the_directory_its_opening_resolved() {
        let mut hosted = Hosted::start().await;
        let mut daemon = system(&hosted, "peer", &["alice"]).await;
        let alice = hosted.connect("alice").await;
        let directory = tempfile::tempdir().unwrap();
        let base = Path::new(workspace(directory.path()).as_str()).to_owned();
        let (resolved, link) = (base.join("resolved"), base.join("link"));
        std::fs::create_dir(&resolved).unwrap();
        std::os::unix::fs::symlink(&resolved, &link).unwrap();
        let linked = TargetPath::new(link.to_str().unwrap());
        let viewer = open(&alice, on(daemon.id, &linked), None).await.unwrap();

        daemon.stop(&alice).await;
        std::fs::remove_file(&link).unwrap();
        daemon.start(&hosted).await;
        let printed = called(&mut hosted, &viewer, "exec", json!({"command": "pwd"})).await;
        assert!(printed.contains(resolved.to_str().unwrap()), "{printed}");
    }
}
