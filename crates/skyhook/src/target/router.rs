use crate::job::CancellationToken;
use crate::tool::authorization::AuthorizationError;
use crate::tool::target_tools::ExecutionTarget;
use crate::{
    remote::{Caller, ConnectedRoot, PreparedConnection, RemoteError, RemoteManager},
    session::{Command, CoreState, Plan, SessionError, SessionStore},
    tool::{
        ToolError,
        authorization::{AuthorizationCoordinator, AuthorizationSubject},
    },
};
use skyhook_base::failure::{Effects, Operation, Subject};
use skyhook_display::identity::AgentId;
use skyhook_display::session::SessionEvent;
use skyhook_tools::diagnostic::{FailureSite, PartialContext};

use crate::target::TargetError;
use crate::target::{
    ConfiguredPasswords, ConfiguredTargets, Reach, Reader, Route, TargetDefinition,
};
use skyhook_config::target::TargetName;
use skyhook_worker::{
    local::Local,
    op::Running,
    protocol::Wire,
    target::{Facts, Target},
};

use super::TargetRegistry;

#[derive(Clone)]
pub(crate) struct TargetRouter {
    store: SessionStore,
    remote: RemoteManager,
    authorization: AuthorizationCoordinator,
    passwords: ConfiguredPasswords,
    root: std::sync::Arc<RootMachine>,
}

/// The session's root, which alone serves what only a root does: this process's
/// machine in the session's workspace, with what a root keeps for its session, or
/// the machine its host's connector reaches.
#[derive(Clone)]
pub(crate) enum RootMachine {
    /// The root in this process.
    Here(skyhook_root::Root),
    Connected(ConnectedRoot),
}

impl RootMachine {
    pub(crate) fn machine(&self) -> Machine {
        match self {
            Self::Here(root) => Machine::Here(AsRef::<Local>::as_ref(root).clone()),
            Self::Connected(root) => Machine::Root(root.clone()),
        }
    }

    /// Start `operation`, which only a root serves, on the root, for `caller`. Each
    /// operation reaches the root anew, so one whose connection failed runs over the
    /// next; one for the session that waits for an offline root stops waiting only once it
    /// is dropped.
    pub(crate) async fn run<O: skyhook_root::Wire>(
        &self,
        operation: O,
        caller: Caller,
    ) -> Result<Running<O, RemoteError>, RemoteError> {
        match self {
            Self::Here(root) => Ok(root.run(operation).widen()),
            Self::Connected(root) => root.run(operation, &CancellationToken::new(), caller).await,
        }
    }
}

impl From<Local> for RootMachine {
    fn from(local: Local) -> Self {
        Self::Here(local.into())
    }
}

/// A machine the session works on without a route: this process's own, in one
/// directory of it, or its root's where the host's connector reaches it.
#[derive(Clone)]
pub(crate) enum Machine {
    Here(Local),
    Root(ConnectedRoot),
}

impl Machine {
    /// The machine, reached: a root over a connection is connected as a call on it
    /// would connect it, for `caller`, waiting for it while it is offline as `caller` says, unless
    /// `cancellation` stops the wait.
    pub(crate) async fn reached(
        &self,
        cancellation: &CancellationToken,
        caller: Caller,
    ) -> Result<ExecutionTarget, RemoteError> {
        Ok(match self {
            Self::Here(local) => ExecutionTarget::Local(local.clone()),
            Self::Root(root) => {
                ExecutionTarget::Remote(root.connection(cancellation, caller).await?)
            }
        })
    }

    pub(crate) async fn facts(
        &self,
        cancellation: &CancellationToken,
    ) -> Result<Facts, RemoteError> {
        let reached = self.reached(cancellation, Caller::Session).await?;
        Ok(reached.facts())
    }

    /// What the machine is known to report without reaching it: a root over a
    /// connection is known by the connection that stands, if one does.
    pub(crate) fn known_facts(&self) -> Option<Facts> {
        match self {
            Self::Here(local) => Some(local.facts()),
            Self::Root(root) => root.facts(),
        }
    }
}

impl From<Local> for Machine {
    fn from(local: Local) -> Self {
        Self::Here(local)
    }
}

/// What the session does on a machine for itself, as no tool's call: each operation
/// reaches the machine anew, so one whose connection failed runs over the next, and
/// only dropping it stops its wait for a connection.
impl Target for Machine {
    type Unreachable = RemoteError;

    async fn run<O: Wire>(&self, operation: O) -> Result<Running<O, RemoteError>, RemoteError> {
        let reached = self
            .reached(&CancellationToken::new(), Caller::Session)
            .await?;
        reached.run(operation).await
    }
}

/// A registration's failure to commit: a refused or indeterminate append.
struct Unsaved(ToolError);

impl From<SessionError> for Unsaved {
    fn from(error: SessionError) -> Self {
        let effects = match &error {
            SessionError::JournalFailed(cause)
                if matches!(*cause.as_ref(), SessionError::Unconfirmed(_)) =>
            {
                Effects::Unknown
            }
            _ => Effects::Unchanged,
        };
        Self(registration_error(error.into(), Operation::Save, effects))
    }
}

impl TargetRouter {
    pub fn new(
        store: SessionStore,
        remote: RemoteManager,
        authorization: AuthorizationCoordinator,
        passwords: ConfiguredPasswords,
        root: RootMachine,
    ) -> Self {
        Self {
            store,
            remote,
            authorization,
            passwords,
            root: root.into(),
        }
    }

    pub(crate) fn root(&self) -> Machine {
        self.root.machine()
    }

    pub(crate) fn root_machine(&self) -> &RootMachine {
        &self.root
    }

    /// How a viewer reaches what the root holds of its jobs' output.
    pub(crate) fn viewer_reach(&self) -> crate::job::output::ViewerReach {
        crate::job::output::ViewerReach::new(self.root.clone())
    }

    /// The root's files, handed for `agent`.
    pub(crate) fn root_files(&self, agent: &AgentId) -> crate::tool::RootFiles {
        let (root, store) = (self.root.clone(), self.store.clone());
        let policy = self.authorization.policy().clone();
        crate::tool::RootFiles::new(root, store, agent.clone(), policy)
    }

    /// The coordinator whose grants and decisions this router's redefinitions revoke.
    pub(crate) fn authorization(&self) -> &AuthorizationCoordinator {
        &self.authorization
    }

    /// The environment naming the SSH agent the root offers a process it runs, as the
    /// root answers now.
    pub(crate) async fn agent_environment(
        &self,
    ) -> Result<skyhook_worker::origin::ProcessEnvironment, RemoteError> {
        let asked = self.root.run(skyhook_root::Agent, Caller::Session).await?;
        let root = skyhook_config::target::TargetRef::Root;
        (asked.end().await?).map_err(|error| crate::remote::Unnamed::from(error).reaching(&root))
    }

    /// What the session's root keeps of the configuration files it reads.
    pub(crate) async fn root_file(&self) -> Result<skyhook_config::file::RootFile, RemoteError> {
        let Ok(file) = self
            .root
            .run(skyhook_root::RootFile, Caller::Session)
            .await?
            .end()
            .await?;
        Ok(file)
    }

    /// What configures the session's targets: the machines its host links, `host`, its
    /// host's configured targets, over them, and `files`, the targets of its root's own
    /// configuration file and of its workspace's, over both in that order, each later one
    /// replacing a target of its name whole, each of `host` beside what may read its
    /// password. Judge routes with the journal's origin bindings and leave out targets
    /// whose passwords those origins cannot read, with everything routed through them.
    /// The root machine participates in this judgment but is not a second target.
    pub(crate) async fn configure(
        &self,
        host: Vec<(TargetDefinition, Reader)>,
        files: [skyhook_config::target::FileTargets; 2],
    ) -> Result<super::Configuration, RemoteError> {
        let machines = self.remote.machines().await?;
        let root = machines.root;
        let files = files
            .into_iter()
            .flatten()
            .map(|target| (target, Reader::Origin));
        let targets = ConfiguredTargets::of(machines.targets)
            .overlaid(host)
            .overlaid(files);
        let (targets, excluded) = self.targets(|registry| targets.readable(registry, root));
        Ok(super::Configuration {
            entries: self.passwords.read(targets, root),
            excluded,
            root,
        })
    }

    pub(crate) async fn shutdown(&self) {
        self.remote.shutdown().await;
    }

    /// Add `definition` at its next revision, [retiring](Self::retire) what it changes.
    pub(crate) async fn add(
        &self,
        definition: TargetDefinition,
        subject: &AuthorizationSubject,
    ) -> Result<TargetDefinition, ToolError> {
        let rejected = |error: TargetError| {
            Unsaved(registration_error(
                error.into(),
                Operation::Validate,
                Effects::Unchanged,
            ))
        };
        let (agent, cancellation) = (subject.agent.clone(), subject.cancellation.clone());
        let router = self.clone();
        let upsert = move |state: &CoreState| {
            let destination = state.targets.upsert(definition).map_err(rejected)?;
            if cancellation.is_cancelled() {
                let cancelled = ToolError::cancelled();
                let error = registration_error(cancelled, Operation::Prepare, Effects::Unchanged);
                return Err(Unsaved(error));
            }
            let defined = [destination.clone()];
            let upserted = SessionEvent::TargetsUpserted {
                targets: super::pins(&defined),
            };
            let plan = Plan::new(vec![(agent, upserted)], move |state, _| {
                state.defer(move || router.retire());
                destination
            });
            Ok(plan.defining(defined))
        };
        let committed = self.store.commit(Command::Journal, upsert).await;
        committed.map_err(|Unsaved(error)| error)
    }

    /// Withdraw what the session's targets, as they now stand, no longer bear out: the
    /// decisions asked about a route since changed, and the pooled connections along
    /// one. Asked whenever the targets change.
    pub(crate) fn retire(&self) {
        self.authorization.revoke();
        (self.remote).invalidate(|reached| self.targets(|targets| targets.stands(reached)));
    }

    /// Read the session's targets.
    pub(crate) fn targets<T>(&self, read: impl FnOnce(&TargetRegistry) -> T) -> T {
        self.store.read(|state| read(&state.targets))
    }

    /// The route to `target`.
    pub fn resolve(&self, target: &TargetName) -> Result<Route, TargetError> {
        self.targets(|targets| targets.route(target))
    }

    /// Connect as `reach` names, admitted only while every target on its route is
    /// at the revision it was planned for, read against the session's targets as
    /// its pooled startup is joined or started, and once it connected. A replaced
    /// revision, or a startup a redefinition stopped, is refused as redefined:
    /// its call plans again.
    pub async fn prepare(
        &self,
        reach: Reach,
        workspace: Vec<skyhook_base::path::TargetPath>,
        subject: &AuthorizationSubject,
    ) -> Result<PreparedConnection, RemoteError> {
        let redefined = || RemoteError::from(AuthorizationError::TargetRedefined);
        // A route that no longer resolves changed too; planning again reports why.
        let current = |revisions: &[(TargetName, u64)]| {
            (revisions.is_empty() || self.targets(|targets| targets.stands(revisions)))
                .then_some(())
                .ok_or_else(redefined)
        };
        let connecting = (self.remote).connection(
            reach,
            workspace,
            subject.job,
            &subject.cancellation,
            &current,
        );
        let prepared = connecting.await?;
        match current(prepared.admitted()) {
            // Admitted: later redefinition does not revoke this snapshot.
            Ok(()) if self.remote.is_current(&prepared) => Ok(prepared),
            refused => {
                self.remote.discard(&prepared);
                Err(refused.err().unwrap_or_else(redefined))
            }
        }
    }
}

/// Registration happens on the session host. Target validation keeps the argument
/// it rejected; other failures are attributed to the registration stage.
fn registration_error(error: ToolError, operation: Operation, effects: Effects) -> ToolError {
    error.or(
        PartialContext::new(operation, Subject::Label("target registration".into()))
            .at(FailureSite::Host)
            .effects(effects),
    )
}

#[cfg(test)]
mod tests {
    use skyhook_display::tool::policy::{Capability, PermissionUse, ResourceId};
    use std::assert_matches;
    use std::sync::{Arc, atomic::Ordering};

    use super::*;
    use crate::tool::authorization::Asking;
    use crate::{
        job::CancellationToken,
        remote::tests::{ConnectionFactory, ShimFactory},
        tests::RecordingPolicy,
        tool::policy::PolicyDecision,
    };
    use skyhook_base::job::JobId;
    use skyhook_display::identity::{AgentId, SessionId};
    use skyhook_tools::diagnostic::{Cause, PartialDiagnostic};

    impl TargetRouter {
        /// A router over the targets of `jobs`' session, approving with `policy`, whose
        /// connections use the default factory and whose root is in `workspace`, spilling
        /// where the session does.
        pub(crate) fn over(
            jobs: &crate::job::JobManager,
            workspace: &std::path::Path,
            policy: std::sync::Arc<dyn crate::tool::policy::Policy>,
        ) -> Self {
            let store = jobs.store().clone();
            let root = Local::new(workspace.into()).spilling_in(jobs.spill().root.clone());
            let (catalog, passwords, shutdown) = Default::default();
            let agents = root.authentication().clone();
            let remote =
                RemoteManager::new(catalog, passwords, shutdown, agents, None, jobs.clone());
            let authorization = AuthorizationCoordinator::new(policy, store.clone());
            Self::new(
                store,
                remote,
                authorization,
                Default::default(),
                root.into(),
            )
        }

        /// [`over`](Self::over), whose root `connector` reaches.
        pub(crate) fn connected(
            jobs: &crate::job::JobManager,
            connector: std::sync::Arc<dyn crate::remote::RootConnector>,
            policy: std::sync::Arc<dyn crate::tool::policy::Policy>,
        ) -> Self {
            let store = jobs.store().clone();
            let (catalog, passwords, shutdown) = Default::default();
            let (remote, root) = RemoteManager::connected(
                catalog,
                passwords,
                shutdown,
                connector,
                None,
                jobs.clone(),
            );
            let authorization = AuthorizationCoordinator::new(policy, store.clone());
            Self::new(
                store,
                remote,
                authorization,
                Default::default(),
                RootMachine::Connected(root),
            )
        }

        /// [`over`](Self::over) `runtime`'s targets, with `definitions` added, rooted in
        /// its directory.
        pub(crate) async fn test(
            runtime: &crate::tests::TestRuntime,
            definitions: impl IntoIterator<Item = TargetDefinition>,
            policy: std::sync::Arc<dyn crate::tool::policy::Policy>,
        ) -> Self {
            let targets = TargetRegistry::from_definitions(definitions)
                .unwrap()
                .list();
            crate::session::tests::define(&runtime.store, runtime.agent.clone(), targets).await;
            Self::over(&runtime.jobs, runtime.root.path(), policy)
        }

        /// The credential `target`'s password is, if it reads one.
        pub(crate) fn password(
            &self,
            target: &TargetName,
        ) -> Option<Result<skyhook_worker::secret::Credential, crate::target::PasswordUnconfigured>>
        {
            let route = self.resolve(target).ok()?;
            let target = &route.destination;
            let password = target.remote()?.connection.password()?;
            Some(
                self.passwords
                    .credential(&target.name, password, &route.origin),
            )
        }

        /// Connect with `factory` instead.
        pub(crate) fn with_connection_factory(
            mut self,
            factory: std::sync::Arc<dyn crate::remote::tests::ConnectionFactory>,
        ) -> Self {
            self.remote = self.remote.with_connection_factory(factory);
            self
        }

        /// Reach machines as `machines` says.
        pub(crate) fn with_machines(
            mut self,
            machines: std::sync::Arc<dyn crate::remote::MachineHost>,
        ) -> Self {
            self.remote = self.remote.with_machines(machines);
            self
        }
    }

    /// Allows, adopting the proposed grants.
    fn recording() -> Arc<RecordingPolicy> {
        RecordingPolicy::deciding(|request| PolicyDecision::Allow {
            grants: request.proposed_grants().collect(),
        })
    }

    fn target(name: &str, via: Option<&str>) -> TargetDefinition {
        crate::target::tests::definition(name, format!("/{name}"), via)
    }

    fn name(name: &str) -> TargetName {
        name.parse().unwrap()
    }

    fn definitions(targets: &[(&str, Option<&str>)]) -> Vec<TargetDefinition> {
        targets
            .iter()
            .map(|(name, via)| target(name, *via))
            .collect()
    }

    #[test]
    fn routes_derive_permissions_and_arguments_from_their_definitions() {
        let edge = crate::target::tests::winrm("edge", None);
        let edged = || skyhook_config::target::Origin::Target(name("edge"));
        let mut gateway = target("gateway", None);
        gateway.revision = 7;
        crate::target::tests::remote_mut(&mut gateway).origin = edged();
        crate::target::tests::ssh_mut(&mut gateway).user = Some("ops".parse().unwrap());
        let mut destination = target("build", Some("gateway"));
        destination.revision = 19;
        crate::target::tests::remote_mut(&mut destination).origin = edged();
        let registry = super::TargetRegistry::from_definitions([edge, gateway, destination]);
        let route = registry.unwrap().route(&name("build")).unwrap();
        let hops = vec![(name("edge"), 1), (name("gateway"), 7), (name("build"), 19)];
        let resource = ResourceId::route(name("build"), hops);
        let permission = |capability| PermissionUse::exact(capability, resource.clone());
        assert_eq!(route.permissions(), [permission(Capability::Targets)]);
        // An approval shows where each hop leads and who logs in there, the origin
        // and the jump as well as the destination.
        let hop = |target: &str, user: Option<&str>| crate::target::RouteHop::Remote {
            name: name(target),
            host: format!("{target}.example.com"),
            user: user.map(str::to_owned),
        };
        assert_eq!(
            route.authorization_arguments().route,
            [
                hop("edge", Some("alice")),
                hop("gateway", Some("ops")),
                hop("build", None)
            ]
        );
        // A machine its host links is shown as what it is, with no host.
        let lab = crate::target::tests::daemon("lab", 7);
        let registry = super::TargetRegistry::from_definitions([lab]).unwrap();
        let arguments = registry
            .route(&name("lab"))
            .unwrap()
            .authorization_arguments();
        let hops = serde_json::json!([{"name": "lab", "type": "daemon"}]);
        assert_eq!(serde_json::to_value(arguments.route).unwrap(), hops);
    }

    fn subject() -> AuthorizationSubject {
        let mut capabilities = skyhook_display::tool::policy::CapabilitySet::default();
        capabilities.insert(Capability::Targets);
        AuthorizationSubject {
            agent: AgentId::root(SessionId::from_bytes([7; 16])),
            job: JobId::new(17).unwrap(),
            parent: Some(JobId::new(11).unwrap()),
            capabilities,
            cancellation: CancellationToken::new(),
        }
    }

    fn subject_for(store: &SessionStore) -> AuthorizationSubject {
        let mut subject = subject();
        subject.agent = AgentId::root(store.id());
        subject
    }

    async fn replace_target(router: &TargetRouter, definition: TargetDefinition) {
        let subject = subject_for(&router.store);
        router.add(definition, &subject).await.unwrap();
    }

    /// A router over a new session's targets, `targets` added.
    async fn router(
        targets: impl IntoIterator<Item = TargetDefinition>,
        policy: Arc<RecordingPolicy>,
        factory: Option<Arc<dyn ConnectionFactory>>,
    ) -> (tempfile::TempDir, TargetRouter) {
        let session = crate::tests::TestRuntime::new().await;
        let mut router = TargetRouter::test(&session, targets, policy).await;
        if let Some(factory) = factory {
            router = router.with_connection_factory(factory);
        }
        (session.root, router)
    }

    async fn prepare(
        router: &TargetRouter,
        subject: &AuthorizationSubject,
    ) -> Result<PreparedConnection, RemoteError> {
        let route = router.resolve(&name("build")).unwrap();
        approve(router, &route, subject).await?;
        let reach = Reach::from(route);
        router
            .prepare(reach, vec!["/override".into()], subject)
            .await
    }

    async fn approve(
        router: &TargetRouter,
        route: &Route,
        subject: &AuthorizationSubject,
    ) -> Result<(), RemoteError> {
        let permissions = route.permissions();
        let arguments = serde_json::to_value(route.authorization_arguments())
            .expect("route arguments serialize");
        let authorize = router.authorization.authorize(
            subject,
            "connect_target".to_owned(),
            permissions,
            arguments,
            &[],
            Asking::Allowed,
        );
        Ok(authorize.await?)
    }

    fn spawn_prepare(
        router: &TargetRouter,
        subject: AuthorizationSubject,
    ) -> tokio::task::JoinHandle<Result<PreparedConnection, RemoteError>> {
        let router = router.clone();
        tokio::spawn(async move { prepare(&router, &subject).await })
    }

    #[tokio::test]
    async fn admitted_route_snapshot_survives_later_registry_mutation() {
        let factory = ShimFactory::new();
        let targets = definitions(&[("gateway", None), ("build", Some("gateway"))]);
        let (_root, router) = router(targets, recording(), Some(factory.clone())).await;
        let resolve = || (router.resolve(&name("build"))).unwrap();
        let admitted = resolve();
        factory.ready.add_permits(1);
        let prepared = prepare(&router, &subject()).await.unwrap();
        assert!(router.remote.is_current(&prepared));

        // Redefining a jump or the destination changes the route's identity.
        let mut previous = admitted.identity();
        for redefined in [target("gateway", None), target("build", Some("gateway"))] {
            replace_target(&router, redefined).await;
            let current = resolve().identity();
            assert_ne!(previous, current);
            previous = current;
        }
        assert_eq!(admitted.destination.revision, 1);
        // Invalidation removes pool reuse; it does not consume the admitted handle.
        assert!(!router.remote.is_current(&prepared));
        assert_eq!(factory.starts.load(Ordering::SeqCst), 1);
        drop(prepared);
        router.shutdown().await;
    }

    /// A route redefined before it connects is refused as redefined without
    /// starting or asking anything, and one redefined while its connection, or
    /// its origin's, starts stops that startup and drops what it started: its
    /// caller plans again.
    #[tokio::test]
    async fn a_stale_route_snapshot_is_refused_and_its_startup_stopped() {
        for (during_startup, origin) in [(false, false), (true, false), (true, true)] {
            let policy = recording();
            let factory = ShimFactory::new();
            let mut build = target("build", Some("gateway"));
            if origin {
                let remote = crate::target::tests::remote_mut(&mut build);
                (remote.via, remote.origin) = (
                    None,
                    skyhook_config::target::Origin::Target(name("gateway")),
                );
            }
            let targets = [target("gateway", None), build];
            let (_root, router) = router(targets, policy.clone(), Some(factory.clone())).await;
            let prepared = if during_startup {
                let preparing = spawn_prepare(&router, subject());
                factory.wait_for_handshake().await;
                replace_target(&router, target("gateway", None)).await;
                crate::tests::bounded(preparing).await.unwrap()
            } else {
                let subject = subject();
                let stale = (router.resolve(&name("build"))).unwrap();
                approve(&router, &stale, &subject).await.unwrap();
                replace_target(&router, target("gateway", None)).await;
                let stale = Reach::from(stale);
                crate::tests::bounded(router.prepare(stale, vec!["/override".into()], &subject))
                    .await
            };
            assert!(matches!(
                prepared.err().map(|refused| refused.fault),
                Some(crate::remote::RemoteFault::Authorization(
                    AuthorizationError::TargetRedefined
                ))
            ));
            let started = usize::from(during_startup);
            crate::tests::bounded(async {
                while factory.counts() != (started, started) {
                    tokio::task::yield_now().await;
                }
            })
            .await;
            assert_eq!(policy.requests.lock().unwrap().len(), 1);
            router.shutdown().await;
        }
    }

    /// A committed replacement warns both existing and new viewers. Restoring
    /// the route clears only its warning, not the session's other diagnostics.
    #[tokio::test]
    async fn replacing_a_dependency_updates_route_warnings() {
        use skyhook_display::session::RuntimeEvent;
        let mut targets = definitions(&[("jump", None), ("prod", Some("jump"))]);
        for target in &mut targets {
            target.source = crate::target::Source::Host(skyhook_base::decode::Layer::System);
        }
        let (_root, router) = router(targets, recording(), None).await;
        router.store.post(RuntimeEvent::Prepared {
            mcp: Default::default(),
            warnings: vec!["other".into()],
        });
        let mut updates = router.store.published();
        for (replacement, displaced) in [("jump", true), ("prod", false)] {
            replace_target(&router, target(replacement, None)).await;
            let warnings = crate::tests::bounded(async {
                loop {
                    if let RuntimeEvent::Prepared { warnings, .. } =
                        updates.recv().await.unwrap().event
                    {
                        return warnings;
                    }
                }
            })
            .await;
            assert_eq!(warnings, router.store.observe().snapshot.warnings);
            assert_eq!(warnings[0], "other");
            assert_eq!(
                warnings
                    .iter()
                    .any(|warning| warning.contains("`prod`") && warning.contains("system")),
                displaced
            );
        }
        router.shutdown().await;
    }

    #[tokio::test]
    async fn cancelled_registration_changes_nothing() {
        let (_root, router) = router([], recording(), None).await;
        let subject = subject_for(&router.store);
        subject.cancellation.cancel();
        let error = router
            .add(target("cancelled", None), &subject)
            .await
            .unwrap_err();
        let diagnostic = error.diagnostic();
        assert_eq!(diagnostic.cause, Cause::Cancelled);
        assert_eq!(diagnostic.context.site, FailureSite::Host);
        assert_eq!(diagnostic.context.effects, Effects::Unchanged);
        let added = router.targets(|targets| targets.get(&name("cancelled")));
        assert!(added.is_err());
        router.shutdown().await;
    }

    /// A registration that fails to save reports what it may have changed: an
    /// append the journal definitely refused changed nothing; one whose journal
    /// failed once it committed may have saved it.
    #[tokio::test]
    async fn a_failed_target_save_reports_what_it_may_have_changed() {
        use crate::session::SessionError;
        for (cause, effects) in [
            (SessionError::Unconfirmed(None), Effects::Unknown),
            (SessionError::WriterLost, Effects::Unchanged),
        ] {
            let Unsaved(error) = SessionError::JournalFailed(std::sync::Arc::new(cause)).into();
            let diagnostic = error.diagnostic();
            assert_eq!(diagnostic.context.operation, Operation::Save);
            assert_eq!(diagnostic.context.effects, effects);
        }
        // Another session's agent is refused after normalization and graph validation.
        let (_root, router) = router(definitions(&[("first", None)]), recording(), None).await;
        let error = router
            .add(target("second", None), &subject())
            .await
            .unwrap_err();
        let diagnostic = error.diagnostic();
        assert_eq!(
            diagnostic.cause,
            PartialDiagnostic::from(&SessionError::NoAgent(subject().agent)).cause
        );
        assert_eq!(diagnostic.context.operation, Operation::Save);
        assert_eq!(diagnostic.context.site, FailureSite::Host);
        assert_eq!(diagnostic.context.effects, Effects::Unchanged);
        assert!(
            router
                .targets(|targets| targets.get(&name("second")))
                .is_err()
        );
    }

    /// A grant counts only for the target revisions it was approved for: once a
    /// redefinition commits, no grant naming that target, or one routed through
    /// it, is usable, whatever its resource, even before its revoke runs. A call
    /// naming a replaced route, or a request from a connection admitted at one,
    /// is refused unasked, even where a grant at the new revision covers it.
    #[tokio::test]
    async fn a_redefinition_leaves_no_grant_naming_its_target_usable() {
        let policy = recording();
        let targets = [target("build", None), target("deep", Some("build"))];
        let (_root, router) = router(targets, policy.clone(), None).await;
        let mut caller = subject_for(&router.store);
        caller.capabilities.insert(Capability::Write);
        let path = |target: &str| crate::tests::path_resource(&target.parse().unwrap(), "/src");
        let mcp = ResourceId::mcp("server", "operation");
        let asked = || policy.requests.lock().unwrap().len();
        let authorize = async |resource: &ResourceId| {
            let permission = PermissionUse::exact(Capability::Write, resource.clone());
            let (tool, arguments) = ("tool".to_owned(), serde_json::Value::Null);
            let authorize = (router.authorization).authorize(
                &caller,
                tool,
                vec![permission],
                arguments,
                &[],
                Asking::Allowed,
            );
            authorize.await.map(|()| asked())
        };
        for resource in [path("build"), path("deep"), mcp.clone()] {
            authorize(&resource).await.unwrap();
        }
        assert_eq!(asked(), 3);
        let stale = (router.resolve(&name("build"))).unwrap();
        replace_target(&router, target("build", None)).await;
        assert_eq!(authorize(&mcp).await.unwrap(), 3);
        assert_eq!(authorize(&path("build")).await.unwrap(), 4);
        assert_eq!(authorize(&path("deep")).await.unwrap(), 5);
        let (tool, arguments) = ("connect_target".to_owned(), serde_json::Value::Null);
        let route = (router.authorization).authorize(
            &caller,
            tool,
            stale.permissions(),
            arguments,
            &[],
            Asking::Allowed,
        );
        assert_matches!(route.await, Err(AuthorizationError::TargetRedefined));
        let (tool, arguments) = ("tool".to_owned(), serde_json::Value::Null);
        let permission = PermissionUse::exact(Capability::Write, path("build"));
        let admitted = [stale.identity()];
        let forwarded = (router.authorization).authorize(
            &caller,
            tool,
            vec![permission],
            arguments,
            &admitted,
            Asking::Allowed,
        );
        assert_matches!(forwarded.await, Err(AuthorizationError::TargetRedefined));
        assert_eq!(asked(), 5);
        // Journaled without the router, so nothing revokes what it replaces.
        let redefined = router.targets(|targets| targets.upsert(target("build", None)));
        let redefined = vec![redefined.unwrap()];
        crate::session::tests::define(&router.store, caller.agent.clone(), redefined).await;
        assert_eq!(authorize(&path("deep")).await.unwrap(), 6);
    }

    /// The passwords a session reads are those its latest reading of what configures its
    /// targets gave, as a retry of a session whose first opening failed reads them again:
    /// a target the configuration added since has the password it now gives.
    #[tokio::test]
    async fn a_second_reading_of_the_configured_targets_holds_the_passwords_it_gives() {
        let (_root, router) = router([], recording(), None).await;
        let winrm = |name| (crate::target::tests::winrm(name, None), Reader::Origin);
        let first = vec![winrm("edge")];
        router.configure(first, Default::default()).await.unwrap();
        let second = vec![winrm("edge"), winrm("added")];
        router.configure(second, Default::default()).await.unwrap();
        let configured = skyhook_config::target::Password::Configured;
        let held =
            (router.passwords).credential(&name("added"), &configured, &crate::target::Start::Root);
        let literal = skyhook_worker::secret::Credential::Literal("pw".into());
        assert_eq!(held, Ok(literal));
    }

    /// A target whose password one machine alone may read, written as where it is read
    /// from, is part of a session only while its origin is that machine, as the host's
    /// machines are now: not while the name means another, as a system machine of the
    /// name the host gives in place of the account's own one it no longer gives as a
    /// target, hidden or out of date, nor while a target of the session's root's file
    /// has the name.
    #[tokio::test]
    async fn a_password_bound_to_a_machine_is_configured_only_from_that_machine() {
        use crate::remote::{Lent, MachineHost, MachineRequest, Machines};
        use crate::target::tests::daemon;
        use skyhook_base::machine::MachineId;
        /// Gives a session these machines, and connects none.
        struct Linking(Machines);
        impl MachineHost for Linking {
            fn machines(
                &self,
            ) -> futures_util::future::BoxFuture<'_, Result<Machines, crate::remote::ConnectorError>>
            {
                Box::pin(async { Ok(self.0.clone()) })
            }

            fn connect(
                &self,
                _: MachineRequest,
            ) -> futures_util::future::BoxFuture<'_, Result<Lent, crate::remote::ConnectorError>>
            {
                unreachable!("configuring connects nothing")
            }
        }
        let systems = |machine| TargetDefinition {
            source: skyhook_config::target::Source::Host(skyhook_base::decode::Layer::System),
            ..daemon("mine", machine)
        };
        let lab: TargetDefinition = {
            let config = serde_json::json!({
                "host": "h", "origin": "mine",
                "transport": {"ssh": {"user": "u", "password": {"env": "PW"}}},
            });
            let config: skyhook_config::target::TargetConfig =
                serde_json::from_value(config).unwrap();
            config
                .check("lab".into(), crate::target::tests::CONFIGURED)
                .unwrap()
        };
        let filed = || {
            let file = serde_json::json!({"mine": {"host": "h", "transport": {"ssh": {}}}});
            serde_json::from_value::<skyhook_config::target::FileTargets>(file).unwrap()
        };
        let machines = |targets, root| Machines { targets, root };
        let cases = [
            (
                machines(vec![daemon("mine", 1)], None),
                Default::default(),
                true,
            ),
            (machines(vec![systems(2)], None), Default::default(), false),
            (
                machines(vec![daemon("mine", 1)], Some(MachineId(1))),
                Default::default(),
                true,
            ),
            (
                machines(vec![systems(2)], Some(MachineId(2))),
                Default::default(),
                false,
            ),
            (machines(vec![daemon("mine", 1)], None), filed(), false),
        ];
        for (linked, file, kept) in cases {
            let (_root, router) = router([], recording(), None).await;
            let held = format!("{linked:?}");
            let router = router.with_machines(Arc::new(Linking(linked)));
            let host = vec![(lab.clone(), Reader::Machine(MachineId(1)))];
            let files = [file, Default::default()];
            let configured = router.configure(host, files).await.unwrap();
            let configured = configured.entries.contains_key(&name("lab"));
            assert_eq!(configured, kept, "{held}");
        }
    }
}
