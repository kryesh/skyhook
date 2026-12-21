//! The machines a session's account may use, as the session's targets, and the streams
//! to them.

use std::sync::Arc;

use futures_util::future::BoxFuture;
use skyhook::remote::{Caller, ConnectorError, Lent, MachineHost, MachineRequest, Machines};
use skyhook_display::MachineId;

use crate::{
    account::AccountId,
    link::{self, Links, Machine, PeerId, Sought, Unreachable},
};

/// The machines a session of `account`, rooted on the machine `root` where it is rooted on
/// one, may use as its targets, and how it reaches them.
struct Usable {
    links: Arc<Links>,
    account: AccountId,
    root: Option<PeerId>,
}

pub(super) fn machines(
    links: &Arc<Links>,
    account: AccountId,
    root: Option<PeerId>,
) -> Arc<dyn MachineHost> {
    Arc::new(Usable {
        links: links.clone(),
        account,
        root,
    })
}

impl Usable {
    /// Each enrolled machine the account may use that is a target, by its name: one name
    /// is one machine, the account's own before the system's. The one the session is
    /// rooted on, a target or not, is told apart.
    async fn read(&self) -> Result<Machines, Unreachable> {
        let usable = self.links.usable(self.account).await?;
        let named = link::named(usable, |machine| {
            machine.is_target() || Some(machine.peer.id) == self.root
        });
        Ok(Machines {
            targets: named.into_values().map(Machine::target).collect(),
            root: self.root.map(MachineId::from),
        })
    }
}

impl MachineHost for Usable {
    fn machines(&self) -> BoxFuture<'_, Result<Machines, ConnectorError>> {
        Box::pin(async move { Ok(self.read().await?) })
    }

    fn connect(&self, request: MachineRequest) -> BoxFuture<'_, Result<Lent, ConnectorError>> {
        Box::pin(async move {
            let sought = Sought::Target {
                machine: request.machine.into(),
                workspace: request.workspace,
                target: request.target,
            };
            Ok(self
                .links
                .reach(self.account, &sought, Caller::Session)
                .await?)
        })
    }
}

#[cfg(test)]
pub(super) mod tests {
    use serde_json::{Value, json};
    use skyhook_base::host::Platform;
    use skyhook_display::Attendance::Attended;
    use skyhook_display::Opening;

    use crate::{
        account::{Role as Granted, tests::account},
        config::Named,
        layer::Layer,
        link::{Enrols, Whose},
        sessions::{
            machine::{
                self,
                tests::{Daemon, begun, called, closed, enrolled, on, system, workspace},
            },
            tests::{Hosted, open},
        },
        tests::bounded,
    };

    /// An SSH target on this machine at a port nothing listens on, with the SSH settings
    /// `ssh` and the further settings `rest`.
    fn ssh(ssh: &str, rest: &str) -> String {
        format!("{{host: 127.0.0.1, transport: {{ssh: {{port: 1, {ssh}}}}}, {rest}}}")
    }

    /// The arguments of a command run on `target`.
    fn on_target(target: &str) -> Value {
        json!({"command": "true", "target": target})
    }

    /// Once `daemon` begins serving a stream as a target, in its user's home directory,
    /// past the streams of sessions rooted on its machine.
    async fn started(daemon: &mut Daemon) {
        let running = daemon.running.as_mut().unwrap();
        while running.begun().await != "." {}
    }

    /// The daemon of a machine of `account`'s own named `name`.
    pub(crate) async fn owned(hosted: &Hosted, account: &str, name: &'static str) -> Daemon {
        let leave = crate::account::tests::caller(&hosted.app.accounts, account).await;
        let own = Enrols::Account(Whose::Own);
        let token = hosted.app.links.rotate(leave.leave(), own).await.unwrap();
        enrolled(hosted, &token.reveal(), name).await
    }

    fn result(told: &str) -> Value {
        let text: String = serde_json::from_str(told).unwrap();
        let mut view: Value = serde_json::from_str(&text).unwrap();
        view["result"].take()
    }

    fn root_only() -> Value {
        json!({(Platform::current().os.as_str()): {"root": {}}})
    }

    /// Every machine an account may use, the system's granted to it and its own, is a
    /// target of its sessions, listed by nothing of how it is reached, and a call on it
    /// runs there; the machine a session is rooted on is not listed again. Nothing of a
    /// machine the account may not use is listed.
    #[tokio::test]
    async fn every_machine_an_account_may_use_is_a_target_of_its_sessions() {
        let mut hosted = Hosted::start().await;
        account(&hosted.app.accounts, "bob", Granted::User).await;
        let rooted = system(&hosted, "peer", &["alice", "bob"]).await;
        let mut gpu = system(&hosted, "gpu", &["alice"]).await;
        let _own = owned(&hosted, "alice", "mine").await;
        let directory = tempfile::tempdir().unwrap();
        let workspace = workspace(directory.path());

        let alice = hosted.connect("alice").await;
        let viewer = open(&alice, on(rooted.id, &workspace), None).await.unwrap();
        let mut turn = begun(&mut hosted, &viewer).await;
        let calls = [
            ("targets", json!({})),
            ("targets", json!({"target":"gpu"})),
            ("exec", on_target("gpu")),
        ];
        let [targets, gpu_view, _] = turn.step(&mut hosted, &viewer, calls).await;
        turn.done(&hosted).await;
        let os = Platform::current().os;
        assert_eq!(
            result(&targets),
            json!({(os.as_str()): {
                "root": {}, "gpu": {"type":"daemon"}, "mine": {"type":"daemon"}
            }})
        );
        assert_eq!(
            result(&gpu_view),
            json!({
                "name":"gpu", "type":"daemon", "os":os, "source":"server", "workspace":"."
            })
        );
        started(&mut gpu).await;

        let bob = hosted.connect("bob").await;
        let viewer = open(&bob, on(rooted.id, &workspace), None).await.unwrap();
        let targets = called(&mut hosted, &viewer, "targets", json!({})).await;
        assert_eq!(result(&targets), root_only());
    }

    /// What a session is told of its account's machines names each one machine: the
    /// account's own of a name in place of the system's, as the account's layer's, and
    /// the machine it is rooted on told apart from its targets.
    #[tokio::test]
    async fn an_accounts_own_machine_takes_its_name_and_the_root_is_told_apart() {
        use skyhook_base::decode::Layer::{System, User};
        use skyhook_config::target::{Endpoint, Source, TargetDefinition};
        let hosted = Hosted::start().await;
        account(&hosted.app.accounts, "bob", Granted::User).await;
        let rooted = system(&hosted, "peer", &["bob"]).await;
        let shared = system(&hosted, "gpu", &["bob"]).await;
        let own = owned(&hosted, "bob", "gpu").await;
        let bob = crate::account::tests::caller(&hosted.app.accounts, "bob").await;
        let usable = super::Usable {
            links: hosted.app.links.clone(),
            account: bob.account.id,
            root: Some(rooted.id.into()),
        };
        let machines = bounded(usable.read()).await.unwrap();
        let reached = |target: &TargetDefinition| {
            let endpoint = target.endpoint.clone();
            (target.name.to_string(), endpoint, target.source)
        };
        let daemon = |name: &str, daemon: &Daemon, layer| {
            let peer = crate::link::PeerId::from(daemon.id);
            (
                name.to_owned(),
                Endpoint::Daemon(peer.into()),
                Source::Host(layer),
            )
        };
        let targets = Vec::from_iter(machines.targets.iter().map(reached));
        assert_eq!(
            targets,
            [daemon("gpu", &own, User), daemon("peer", &rooted, System)]
        );
        assert_eq!(machines.root, Some(rooted.id));
        let shadowed = super::Usable {
            root: Some(shared.id.into()),
            ..usable
        };
        let machines = bounded(shadowed.read()).await.unwrap();
        assert_eq!(machines.root, Some(shared.id));
        assert_eq!(
            Vec::from_iter(machines.targets.iter().map(reached)),
            targets
        );
    }

    /// A session's definition of a machine admits no connection once the account may no
    /// longer use the machine, though the session still holds the definition.
    #[tokio::test]
    async fn a_withdrawn_machines_definition_connects_no_more() {
        let mut hosted = Hosted::start().await;
        let rooted = system(&hosted, "peer", &["alice"]).await;
        let mut gpu = system(&hosted, "gpu", &["alice"]).await;
        let directory = tempfile::tempdir().unwrap();
        let workspace = workspace(directory.path());
        let alice = hosted.connect("alice").await;
        let viewer = open(&alice, on(rooted.id, &workspace), None).await.unwrap();
        let mut turn = begun(&mut hosted, &viewer).await;
        turn.step(&mut hosted, &viewer, [("exec", on_target("gpu"))])
            .await;
        started(&mut gpu).await;
        let root = crate::account::tests::caller(&hosted.app.accounts, "root").await;
        let withdrawn = hosted.app.links.withdraw(
            root.admin().unwrap(),
            gpu.id.into(),
            crate::account::tests::name("alice"),
        );
        withdrawn.await.unwrap().await;
        let [refused] = turn
            .step(&mut hosted, &viewer, [("exec", on_target("gpu"))])
            .await;
        turn.done(&hosted).await;
        let unavailable = "no machine named `gpu` is available to this session";
        assert!(refused.contains(unavailable), "{refused}");
    }

    /// An account's own machine, once revoked, is no target of its sessions.
    #[tokio::test]
    async fn a_revoked_own_machine_is_no_target() {
        let mut hosted = Hosted::start().await;
        let rooted = system(&hosted, "peer", &["alice"]).await;
        let mine = owned(&hosted, "alice", "mine").await;
        let root = crate::account::tests::caller(&hosted.app.accounts, "root").await;
        let revoked = hosted.app.links.revoke(
            root.admin().unwrap(),
            crate::link::Role::Machine,
            mine.id.into(),
        );
        revoked.await.unwrap().await;
        let directory = tempfile::tempdir().unwrap();
        let workspace = workspace(directory.path());
        let alice = hosted.connect("alice").await;
        let viewer = open(&alice, on(rooted.id, &workspace), None).await.unwrap();
        let targets = called(&mut hosted, &viewer, "targets", json!({})).await;
        assert_eq!(result(&targets), root_only());
    }

    /// A call on a machine's target whose daemon is offline fails at once, as does one on
    /// a target whose origin it is, naming the machine.
    #[tokio::test]
    async fn a_call_on_an_offline_machines_target_fails_at_once() {
        let mut hosted = Hosted::start().await;
        let rooted = system(&hosted, "peer", &["alice"]).await;
        let mut offline = system(&hosted, "win-lab", &["alice"]).await;
        let lab = ssh("user: u", "origin: win-lab");
        hosted
            .put("alice", Layer::User, "targets", "lab-db", &lab)
            .await;
        let directory = tempfile::tempdir().unwrap();
        let workspace = workspace(directory.path());
        let alice = hosted.connect("alice").await;
        offline.stop(&alice).await;
        let viewer = open(&alice, on(rooted.id, &workspace), None).await.unwrap();
        let mut turn = begun(&mut hosted, &viewer).await;
        let calls = [
            ("exec", on_target("win-lab")),
            ("exec", on_target("lab-db")),
        ];
        let printed = turn.step(&mut hosted, &viewer, calls).await;
        turn.done(&hosted).await;
        let failed =
            "connect win-lab failed: the machine `win-lab` is offline; operation did not start";
        for printed in printed {
            assert!(printed.contains(failed), "{printed}");
        }
    }

    /// A machine whose daemon is out of date is not connected: a call on it in a session
    /// that holds it fails as on an offline machine, and no session opened or resumed from
    /// then on takes it, nor a target routed through it, which reading the layer marks.
    #[tokio::test]
    async fn an_out_of_date_machine_is_offline_to_its_sessions_and_no_target_of_later_ones() {
        enum Then {
            Held,
            Resumed,
            Opened,
        }
        let directory = tempfile::tempdir().unwrap();
        let workspace = workspace(directory.path());
        // Each session after the machine is out of date on a server of its own, side by
        // side.
        let outdated = async |then| {
            let mut hosted = Hosted::start().await;
            let rooted = system(&hosted, "peer", &["alice"]).await;
            let mut gpu = system(&hosted, "gpu", &["alice"]).await;
            let lab = ssh("user: u", "origin: gpu");
            hosted
                .put("alice", Layer::User, "targets", "lab-db", &lab)
                .await;
            let alice = hosted.connect("alice").await;
            let viewer = open(&alice, on(rooted.id, &workspace), None).await.unwrap();
            let session = viewer.facts().id;
            gpu.outdate(&hosted, &alice).await;
            let viewer = match then {
                Then::Held => {
                    let printed = called(&mut hosted, &viewer, "exec", on_target("gpu")).await;
                    let offline =
                        "connect gpu failed: the machine `gpu` is offline; operation did not start";
                    assert!(printed.contains(offline), "{printed}");
                    return;
                }
                Then::Resumed => {
                    drop(viewer);
                    closed(&hosted, "alice", session).await;
                    let resumed = alice.open(Opening::resume(session, Attended));
                    bounded(resumed).await.unwrap()
                }
                Then::Opened => {
                    let caller = crate::account::tests::caller(&hosted.app.accounts, "alice");
                    let caller = caller.await;
                    let read = hosted.app.configs.read(&caller, Layer::User, Named::Config);
                    let read = serde_json::to_value(read.await.unwrap()).unwrap();
                    let unknown = json!({"unknown_origin": "gpu"});
                    assert_eq!(read["entries"][0]["fault"], unknown);
                    open(&alice, on(rooted.id, &workspace), None).await.unwrap()
                }
            };
            let targets = called(&mut hosted, &viewer, "targets", json!({})).await;
            assert_eq!(result(&targets), root_only(), "{targets}");
        };
        let then = [Then::Held, Then::Resumed, Then::Opened];
        futures_util::future::join_all(then.map(outdated)).await;
    }

    /// A machine or a target that goes, or changes, after a target was written routed
    /// through it leaves the configuration as it is: launches and later writes go on, the
    /// target is no part of the account's sessions, nor is one routed through it, and
    /// reading the layer marks each with the link of its route at fault.
    #[tokio::test]
    async fn a_target_whose_machine_goes_is_marked_unusable_and_left_out() {
        let mut hosted = Hosted::start().await;
        let rooted = system(&hosted, "peer", &["alice"]).await;
        let gpu = system(&hosted, "gpu", &["alice"]).await;
        let lab = ssh("user: u", "origin: gpu");
        hosted
            .put("alice", Layer::User, "targets", "lab-db", &lab)
            .await;
        // A jump through a target of the name, which leaves the machine's name to it.
        let gateway = ssh("user: u", "");
        hosted
            .put("root", Layer::System, "targets", "gpu", &gateway)
            .await;
        let jumped = ssh("user: u", "via: gpu");
        hosted
            .put("root", Layer::System, "targets", "jumped", &jumped)
            .await;
        // And targets routed through those, marked with the next link of the chain.
        let through = ssh("user: u", "via: jumped");
        hosted
            .put("root", Layer::System, "targets", "through", &through)
            .await;
        let deep = ssh("user: u", "origin: lab-db");
        hosted
            .put("alice", Layer::User, "targets", "deep", &deep)
            .await;
        // A jump that comes to start from another origin than the target jumping, and one
        // that comes to be no SSH target.
        for (name, target) in [
            ("gateway", ssh("user: u", "")),
            ("jump", ssh("user: u", "")),
            ("relay", ssh("user: u", "")),
        ] {
            hosted
                .put("root", Layer::System, "targets", name, &target)
                .await;
        }
        let mismatched = ssh("user: u", "via: jump");
        hosted
            .put("alice", Layer::User, "targets", "mismatched", &mismatched)
            .await;
        let relayed = ssh("user: u", "via: relay");
        hosted
            .put("alice", Layer::User, "targets", "relayed", &relayed)
            .await;
        let moved = ssh("user: u", "origin: gateway");
        hosted
            .put("root", Layer::System, "targets", "jump", &moved)
            .await;
        let winrm =
            "{host: 127.0.0.1, transport: {winrm: {user: u, password: pw, auth: basic, tls: off}}}";
        hosted
            .put("root", Layer::System, "targets", "relay", winrm)
            .await;
        let leave = crate::account::tests::caller(&hosted.app.accounts, "root").await;
        let gone = hosted.app.configs.change(
            leave.leave_in(Layer::System).unwrap(),
            Layer::System,
            Named::Config,
            vec![(
                crate::config::tests::entry("targets", "gpu"),
                crate::config::Change::Delete,
            )],
            Vec::new(),
        );
        gone.await.unwrap();
        let root = crate::account::tests::caller(&hosted.app.accounts, "root").await;
        let withdrawn = hosted.app.links.withdraw(
            root.admin().unwrap(),
            gpu.id.into(),
            crate::account::tests::name("alice"),
        );
        withdrawn.await.unwrap().await;
        let revoked = hosted.app.links.revoke(
            root.admin().unwrap(),
            crate::link::Role::Machine,
            gpu.id.into(),
        );
        revoked.await.unwrap().await;
        hosted
            .put(
                "alice",
                Layer::User,
                "targets",
                "other",
                &ssh("user: u", ""),
            )
            .await;
        let faults = async |account: &str, layer| {
            let caller = crate::account::tests::caller(&hosted.app.accounts, account).await;
            let read = hosted.app.configs.read(&caller, layer, Named::Config);
            let listed = serde_json::to_value(read.await.unwrap()).unwrap();
            let entries = listed["entries"].as_array().unwrap().iter();
            let faulted = entries.filter(|entry| entry.get("fault").is_some());
            let faults = faulted.map(|entry| (entry["name"].clone(), entry["fault"].clone()));
            faults.collect::<Vec<_>>()
        };
        let user = faults("alice", Layer::User).await;
        let unknown = json!({"unknown_origin": "gpu"});
        let unusable = json!({"unusable_origin": "lab-db"});
        let unroutable = json!({"unroutable_via": "jump"});
        let unjumpable = json!({"unjumpable_via": "relay"});
        assert_eq!(
            user,
            [
                (json!("lab-db"), unknown),
                (json!("deep"), unusable),
                (json!("mismatched"), unroutable),
                (json!("relayed"), unjumpable)
            ]
        );
        let system = faults("root", Layer::System).await;
        let unknown = json!({"unknown_via": "gpu"});
        let unusable = json!({"unusable_via": "jumped"});
        assert_eq!(
            system,
            [(json!("jumped"), unknown), (json!("through"), unusable)]
        );

        let directory = tempfile::tempdir().unwrap();
        let workspace = workspace(directory.path());
        let alice = hosted.connect("alice").await;
        let viewer = open(&alice, on(rooted.id, &workspace), None).await.unwrap();
        let targets = called(&mut hosted, &viewer, "targets", json!({})).await;
        let mut expected = root_only();
        expected["linux"]["gateway"] = json!({});
        expected["linux"]["jump"] = json!({"origin": "gateway"});
        expected["linux"]["other"] = json!({});
        expected["windows"]["relay"] = json!({});
        assert_eq!(result(&targets), expected);
    }

    /// A hidden machine is no target from the change on: a call running on it finishes
    /// there and its stream ends after it, a session's next call on it is refused, no
    /// session lists it, and no target is routed through it, nor written so; sessions are
    /// still rooted on it.
    #[tokio::test]
    async fn a_hidden_machine_is_no_target_and_no_origin_and_still_roots_sessions() {
        let hide = async |hosted: &Hosted, gpu: &Daemon| {
            let root = crate::account::tests::caller(&hosted.app.accounts, "root").await;
            let hidden = crate::link::MachineSettings {
                target: Some(crate::link::Visibility::Hidden),
                ..Default::default()
            };
            let set = (hosted.app.links).set(root.admin().unwrap(), gpu.id.into(), hidden);
            set.await.unwrap();
        };
        let directory = tempfile::tempdir().unwrap();
        let workspace = workspace(directory.path());
        // A session at work on the machine as it is hidden, and the sessions after, each
        // on a server of its own, side by side.
        let working = async || {
            let mut hosted = Hosted::start().await;
            let rooted = system(&hosted, "peer", &["alice"]).await;
            let mut gpu = system(&hosted, "gpu", &["alice"]).await;
            let alice = hosted.connect("alice").await;
            let viewer = open(&alice, on(rooted.id, &workspace), None).await.unwrap();
            let [begun, released, finished] =
                ["begun", "released", "finished"].map(|name| directory.path().join(name));
            let command = format!(
                "touch {}; while [ ! -e {} ]; do sleep 0.01; done; touch {}",
                begun.display(),
                released.display(),
                finished.display()
            );
            let running = json!({"command": command, "target": "gpu", "bg": true});
            let mut turn = machine::tests::begun(&mut hosted, &viewer).await;
            turn.step(&mut hosted, &viewer, [("exec", running)]).await;
            crate::tests::until(async || begun.exists().then_some(())).await;
            hide(&hosted, &gpu).await;
            // The session refuses a call on the machine before the running one may finish.
            let [refused] = turn
                .step(&mut hosted, &viewer, [("exec", on_target("gpu"))])
                .await;
            let hidden = "connect gpu failed: the machine `gpu` is not available as a target; \
                          operation did not start";
            assert!(refused.contains(hidden), "{refused}");
            std::fs::write(&released, "").unwrap();
            assert_eq!(gpu.running.as_mut().unwrap().ended().await.0, ".");
            assert!(finished.exists());
            // The finished job is told to the model in a request of its own.
            hosted.model.says("done");
            bounded(hosted.model.asked()).await;
            turn.done(&hosted).await;
        };
        let after = async || {
            let mut hosted = Hosted::start().await;
            let rooted = system(&hosted, "peer", &["alice"]).await;
            let gpu = system(&hosted, "gpu", &["alice"]).await;
            let lab = ssh("user: u", "origin: gpu");
            hosted
                .put("alice", Layer::User, "targets", "lab-db", &lab)
                .await;
            hide(&hosted, &gpu).await;
            let alice = hosted.connect("alice").await;
            let viewer = open(&alice, on(rooted.id, &workspace), None).await.unwrap();
            let targets = called(&mut hosted, &viewer, "targets", json!({})).await;
            assert_eq!(result(&targets), root_only());
            let written = hosted.written("alice", Layer::User, "targets", "again", &lab);
            assert!(matches!(written.await, Err(crate::Error::Refused(_))));
            open(&alice, on(gpu.id, &workspace), None).await.unwrap();
        };
        tokio::join!(working(), after());
    }
}
