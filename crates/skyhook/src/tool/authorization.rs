use std::{
    collections::HashMap,
    sync::{Arc, Mutex, PoisonError},
};

use futures_util::future::{BoxFuture, FutureExt as _, Shared, WeakShared};

use crate::{job::CancellationToken, session::SessionStore, target::TargetRegistry};
use skyhook_base::job::JobId;
use skyhook_config::target::Revisions;
use skyhook_display::identity::AgentId;
use skyhook_display::session::RuntimeEvent;
use skyhook_display::tool::policy::{ApprovalGrant, CapabilitySet, PermissionUse};
use skyhook_tools::arguments::Arguments;

use super::policy::{Approval, Policy, PolicyDecision};
use skyhook_display::tool::policy::AuthorizationRequest;

#[derive(Clone)]
pub(crate) struct AuthorizationSubject {
    pub agent: AgentId,
    pub job: JobId,
    pub parent: Option<JobId>,
    pub capabilities: CapabilitySet,
    pub cancellation: CancellationToken,
}

/// What a policy sees of one invocation, for its admission and every later
/// request. The tool's own arguments keep their namespace.
#[derive(Debug, Default, serde::Serialize)]
pub(crate) struct AuthorizationArguments {
    pub(crate) tool: Arguments,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) route: Option<crate::target::RouteArguments>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) source: Option<SourceArguments>,
}

#[derive(Clone, Debug, serde::Serialize)]
pub(crate) struct SourceArguments {
    pub(crate) path: skyhook_base::path::TargetPath,
    pub(crate) target: skyhook_config::target::TargetRef,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) route: Option<crate::target::RouteArguments>,
}

impl AuthorizationArguments {
    /// The document a request shows.
    pub(crate) fn document(&self) -> serde_json::Value {
        serde_json::to_value(self).expect("JSON values and strings serialize")
    }
}

/// Calls proposing the same grants can wait together for those grants. Only
/// the requesting call takes the decision itself. The last waiter to leave
/// withdraws the prompt.
type ApprovalFuture = Shared<BoxFuture<'static, Result<(), AuthorizationError>>>;

#[derive(Clone)]
pub(crate) struct AuthorizationCoordinator {
    policy: Arc<dyn Policy>,
    state: Arc<Mutex<ApprovalState>>,
    /// The session whose target revisions grants and decisions count for.
    targets: SessionStore,
}

/// Grants last as long as the coordinator: a reopened session asks again.
#[derive(Default)]
struct ApprovalState {
    /// Each grant with the route of the target its resource names, as approved.
    grants: Vec<(ApprovalGrant, Revisions)>,
    decisions: HashMap<u64, Decision>,
    next_decision: u64,
}

/// Take out of `grants` those approved for a route `targets` no longer bear out: each
/// counts only while the route it was approved for stands.
fn lapsed(
    grants: &mut Vec<(ApprovalGrant, Revisions)>,
    targets: &TargetRegistry,
) -> Vec<ApprovalGrant> {
    let lapsed = grants.extract_if(.., |(_, approved)| !targets.stands(approved));
    lapsed.map(|(grant, _)| grant).collect()
}

struct Decision {
    /// What another call can wait for instead of proposing again.
    proposals: Vec<ApprovalGrant>,
    /// Only calls that may ask someone can wait together.
    asking: Asking,
    future: WeakShared<BoxFuture<'static, Result<(), AuthorizationError>>>,
    /// The route of each target its call's permissions name, granted or not.
    revisions: Vec<Revisions>,
    revoked: CancellationToken,
}

impl AuthorizationCoordinator {
    /// A coordinator counting grants and decisions only for the revisions of
    /// `targets`' targets they were approved or asked for.
    pub fn new(policy: Arc<dyn Policy>, targets: SessionStore) -> Self {
        Self {
            policy,
            state: Arc::default(),
            targets,
        }
    }

    pub(crate) fn policy(&self) -> &Arc<dyn Policy> {
        &self.policy
    }

    fn state(&self) -> std::sync::MutexGuard<'_, ApprovalState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Read the session's targets.
    fn read<T>(&self, read: impl FnOnce(&TargetRegistry) -> T) -> T {
        self.targets.read(|state| read(&state.targets))
    }

    /// Withdraw the decisions asked about a route that no longer stands, and the grants
    /// approved for one; a call waiting for a decision plans again.
    pub(crate) fn revoke(&self) {
        let mut state = self.state();
        let lapsed = self.read(|targets| {
            let revoked = |_: &u64, decision: &mut Decision| {
                !(decision.revisions.iter()).all(|route| targets.stands(route))
            };
            for (_, decision) in state.decisions.extract_if(revoked) {
                decision.revoked.cancel();
            }
            lapsed(&mut state.grants, targets)
        });
        self.lapse(lapsed);
    }

    /// Tell the session's viewers the grants `lapsed` no longer stand: outside the
    /// session's state, which a publication never waits behind.
    fn lapse(&self, lapsed: Vec<ApprovalGrant>) {
        if !lapsed.is_empty() {
            self.targets.post(RuntimeEvent::Lapsed(lapsed));
        }
    }

    /// Ask the policy for what `permissions` need beyond the grants held, waiting
    /// first for any overlapping proposals to settle. A call
    /// naming a target whose route has changed since, or asking from a connection
    /// `admitted` along such a route, is refused as redefined.
    pub(crate) async fn authorize(
        &self,
        subject: &AuthorizationSubject,
        tool: &str,
        permissions: Vec<PermissionUse>,
        arguments: &AuthorizationArguments,
        admitted: &[Revisions],
        asking: Asking,
    ) -> Result<(), AuthorizationError> {
        if permissions
            .iter()
            .any(|use_| !subject.capabilities.contains(&use_.capability))
        {
            return Err(AuthorizationError::Unavailable(tool.to_owned()));
        }
        let mut unique = Vec::with_capacity(permissions.len());
        for permission in permissions {
            if !unique.contains(&permission) {
                unique.push(permission);
            }
        }
        let approval = async {
            loop {
                match self.pending(subject, tool, &unique, arguments, admitted, asking)? {
                    None => return Ok(()),
                    Some(Pending::Asked(future)) => return future.await,
                    Some(Pending::Joined(future)) => {
                        // Recheck routes and grants regardless of another call's answer.
                        let _ = future.await;
                    }
                }
            }
        };
        subject
            .cancellation
            .run_until_cancelled(approval)
            .await
            .unwrap_or(Err(AuthorizationError::Cancelled))
    }

    /// The decision `permissions` wait for, asked by this call or joined from
    /// another; none once usable grants cover them, or they read the session's own
    /// spill files. Target revisions are read under this lock, so no grant counts,
    /// and no decision is asked, for one replaced.
    fn pending(
        &self,
        subject: &AuthorizationSubject,
        tool: &str,
        permissions: &[PermissionUse],
        arguments: &AuthorizationArguments,
        admitted: &[Revisions],
        asking: Asking,
    ) -> Result<Option<Pending>, AuthorizationError> {
        let mut state = self.state();
        let grants = &mut state.grants;
        let (lapsed, asked) = self.targets.read(|session| {
            let targets = &session.targets;
            let lapsed = lapsed(grants, targets);
            let asked = (permissions.iter()).map(|use_| targets.revisions(&use_.resource));
            let asked = (admitted.iter().all(|route| targets.stands(route)))
                .then(|| asked.collect::<Option<Vec<_>>>())
                .flatten();
            let covered = |use_: &&PermissionUse| {
                session.spills.covers(use_, targets)
                    || (grants.iter())
                        .any(|(grant, _)| grant.covers(&use_.capability, &use_.resource))
            };
            let needed = (permissions.iter()).filter(|use_| !covered(use_)).cloned();
            (
                lapsed,
                asked.map(|asked| (asked, needed.collect::<Vec<_>>())),
            )
        });
        self.lapse(lapsed);
        let (asked, needed) = asked.ok_or(AuthorizationError::TargetRedefined)?;
        if needed.is_empty() {
            return Ok(None);
        }
        let proposals = (needed.iter())
            .filter_map(PermissionUse::proposed_grant)
            .collect::<Vec<_>>();
        state
            .decisions
            .retain(|_, decision| decision.future.upgrade().is_some());
        // A call that cannot ask must neither wait for a prompt nor hold one open.
        let shared = (state.decisions.values())
            .filter(|decision| {
                (asking, decision.asking) == (Asking::Allowed, Asking::Allowed)
                    && decision.proposals.iter().any(|key| proposals.contains(key))
            })
            .find_map(|decision| decision.future.upgrade());
        if let Some(future) = shared {
            return Ok(Some(Pending::Joined(future)));
        }
        state.next_decision += 1;
        let id = state.next_decision;
        let revoked = CancellationToken::new();
        let decision = self.decision(
            subject,
            tool.to_owned(),
            needed,
            arguments.document(),
            proposals.clone(),
            asking,
        );
        let (coordinator, cancelled) = (self.clone(), revoked.clone());
        let future = async move {
            let result = tokio::select! {
                biased;
                () = cancelled.cancelled() => return Err(AuthorizationError::TargetRedefined),
                result = decision => result,
            };
            coordinator.finish(id, result)
        };
        let future = future.boxed().shared();
        let decision = Decision {
            proposals,
            asking,
            future: future.downgrade().expect("a new decision has not finished"),
            revisions: asked,
            revoked,
        };
        state.decisions.insert(id, decision);
        Ok(Some(Pending::Asked(future)))
    }

    /// Keep what decision `id` granted, unless a redefinition replaced a target
    /// it was asked about: one that finishes after it is refused, as one before
    /// it is revoked.
    fn finish(
        &self,
        id: u64,
        result: Result<Vec<ApprovalGrant>, AuthorizationError>,
    ) -> Result<(), AuthorizationError> {
        let mut state = self.state();
        let decision = state
            .decisions
            .remove(&id)
            .ok_or(AuthorizationError::TargetRedefined)?;
        let grants = result?;
        let approved = self.read(|targets| {
            let approved = grants.into_iter().filter_map(|grant| {
                let revisions = targets.revisions(&grant.resource)?;
                Some((grant, revisions))
            });
            let standing = decision.revisions.iter().all(|route| targets.stands(route));
            standing.then(|| approved.collect::<Vec<_>>())
        });
        for (grant, revisions) in approved.ok_or(AuthorizationError::TargetRedefined)? {
            state.grants.retain(|(known, _)| known != &grant);
            self.targets.post(RuntimeEvent::Granted(grant.clone()));
            state.grants.push((grant, revisions));
        }
        Ok(())
    }

    fn decision(
        &self,
        subject: &AuthorizationSubject,
        tool: String,
        permissions: Vec<PermissionUse>,
        arguments: serde_json::Value,
        proposals: Vec<ApprovalGrant>,
        asking: Asking,
    ) -> BoxFuture<'static, Result<Vec<ApprovalGrant>, AuthorizationError>> {
        let policy = self.policy.clone();
        let request = AuthorizationRequest {
            agent: subject.agent.clone(),
            job: subject.job,
            parent: subject.parent,
            tool,
            permissions,
            arguments,
        };
        let decided = async move {
            let decision = match (policy.authorize(request), asking) {
                (Approval::Decided(decision), _) => decision,
                (Approval::Ask(_), Asking::Never) => PolicyDecision::not_approved(),
                (Approval::Ask(asked), Asking::Allowed) => asked.await,
            };
            match decision {
                PolicyDecision::Deny { reason } => Err(AuthorizationError::Denied(reason)),
                PolicyDecision::Allow { grants } => {
                    if let Some(grant) = grants
                        .iter()
                        .find(|grant| !proposals.iter().any(|proposal| proposal.permits(grant)))
                    {
                        return Err(AuthorizationError::InvalidGrant(format!(
                            "policy returned an unproposed grant for {:?}",
                            grant.capability
                        )));
                    }
                    Ok(grants)
                }
            }
        };
        // Fail the requesting call, not the waiter that happens to poll it.
        let decided = std::panic::AssertUnwindSafe(decided).catch_unwind();
        decided
            .map(|decided| decided.unwrap_or(Err(AuthorizationError::PolicyFailed)))
            .boxed()
    }
}

/// A decision a call waits for.
enum Pending {
    Asked(ApprovalFuture),
    /// Another call's, for an overlapping proposal.
    Joined(ApprovalFuture),
}

/// Whether a decision may ask anyone. One for a call naming a path outside the
/// root that does not resolve may not: asking would tell the call it exists.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
pub enum Asking {
    Allowed,
    Never,
}

impl Asking {
    /// Whether a call whose path preflight left `unresolved` may ask anyone.
    pub const fn for_unresolved<T>(unresolved: &Option<T>) -> Self {
        match unresolved {
            Some(_) => Self::Never,
            None => Self::Allowed,
        }
    }
}

#[derive(Clone, Debug, thiserror::Error, serde::Deserialize, serde::Serialize)]
pub enum AuthorizationError {
    #[error("{0}")]
    Denied(String),
    #[error("cancelled")]
    Cancelled,
    #[error("{0}")]
    InvalidGrant(String),
    /// The named tool needs a capability its subject lacks.
    #[error("tool `{0}` is unavailable in this context")]
    Unavailable(String),
    /// The policy stopped before deciding; nothing was denied or allowed.
    #[error("authorization could not be decided")]
    PolicyFailed,
    /// The call names a target since redefined: a stale route or revision, or a
    /// pending decision the redefinition revoked. An approval never carries over
    /// to a replaced target.
    #[error("target was redefined")]
    TargetRedefined,
}

/// The one tool-facing reading of an authorization failure. What the failure left
/// behind is the call site's to say: only admission knows nothing had started.
impl From<AuthorizationError> for skyhook_tools::error::AdmissionError {
    fn from(error: AuthorizationError) -> Self {
        match error {
            AuthorizationError::Denied(reason) => Self::denied(reason),
            AuthorizationError::Cancelled => Self::cancelled(),
            AuthorizationError::Unavailable(tool) => Self::unavailable(&tool),
            AuthorizationError::InvalidGrant(_)
            | AuthorizationError::PolicyFailed
            | AuthorizationError::TargetRedefined => Self::failed(error),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::assert_matches;

    use super::*;
    use skyhook_display::identity::SessionId;
    use skyhook_display::tool::policy::{Capability, ResourceId};

    fn subject(cancellation: CancellationToken) -> AuthorizationSubject {
        AuthorizationSubject {
            agent: AgentId::root(SessionId::from_bytes([9; 16])),
            job: JobId::new(1).unwrap(),
            parent: None,
            capabilities: CapabilitySet::default(),
            cancellation,
        }
    }

    /// A coordinator over a new session's targets, and the session it keeps open.
    async fn coordinator(
        policy: Arc<dyn Policy>,
    ) -> (crate::tests::TestRuntime, AuthorizationCoordinator) {
        let session = crate::tests::TestRuntime::new().await;
        let coordinator = AuthorizationCoordinator::new(policy, session.store.clone());
        (session, coordinator)
    }

    async fn authorize(
        coordinator: &AuthorizationCoordinator,
        subject: &AuthorizationSubject,
        resource: &ResourceId,
    ) -> Result<(), AuthorizationError> {
        let permission = PermissionUse::exact(Capability::Write, resource.clone());
        let arguments = AuthorizationArguments::default();
        coordinator
            .authorize(
                subject,
                "tool",
                vec![permission],
                &arguments,
                &[],
                Asking::Allowed,
            )
            .await
            .map(drop)
    }

    /// A grant is cached for any resource; a denial is not, so the call asks again.
    #[tokio::test]
    async fn grants_are_cached_for_arbitrary_resources_but_denials_are_not() {
        let (prompts, mut asked) = tokio::sync::mpsc::unbounded_channel();
        let policy = Arc::new(crate::tests::PromptingPolicy(prompts));
        let (_session, coordinator) = coordinator(policy).await;
        let subject = subject(CancellationToken::new());
        let resource = ResourceId::mcp("server", "operation");
        let denied = authorize(&coordinator, &subject, &resource);
        let refuse = async { drop(asked.recv().await.unwrap()) };
        let denied = tokio::join!(denied, refuse).0;
        assert_matches!(denied, Err(AuthorizationError::Denied(_)));
        let first = authorize(&coordinator, &subject, &resource);
        let answer = async { asked.recv().await.unwrap().1.send(()).unwrap() };
        tokio::join!(first, answer).0.unwrap();
        authorize(&coordinator, &subject, &resource).await.unwrap();
        assert!(asked.try_recv().is_err());
    }

    /// Two fetches propose the same file grant but send it to different origins.
    /// Only a scope grant carries over, and even then not for the network request.
    #[tokio::test]
    async fn overlapping_approvals_share_only_the_granted_scope() {
        use crate::interaction::{UiInteraction, policy::HostApprovalPolicy};
        use skyhook_config::target::TargetRef;
        use skyhook_display::interaction::{ApprovalMode, ApprovalReply, Asked, PromptAnswer};
        let upload = PermissionUse::exact(
            Capability::Read,
            ResourceId::Path {
                target: TargetRef::Root,
                components: vec!["/".into(), "upload".into()],
            },
        );
        let network = |url: &str| {
            PermissionUse::new(
                Capability::Network,
                ResourceId::network(&TargetRef::Root, url),
            )
        };
        let (one, two) = ("https://one.test", "https://two.test");
        for answer in [
            ApprovalReply::Deny {
                reason: Some("not to one".parse().unwrap()),
            },
            ApprovalReply::Allow,
            ApprovalReply::Grant,
        ] {
            let (ui, mut prompts) = UiInteraction::new();
            let mode = tokio::sync::watch::channel(ApprovalMode::Ask).1;
            let (_session, coordinator) =
                coordinator(Arc::new(HostApprovalPolicy { ui, mode })).await;
            let first = subject(CancellationToken::new());
            let second = AuthorizationSubject {
                job: JobId::new(2).unwrap(),
                ..subject(CancellationToken::new())
            };
            let fetch = async |subject: &AuthorizationSubject, url: &str| {
                let mut arguments = AuthorizationArguments::default();
                arguments.tool.insert("url".into(), url.into());
                let body = serde_json::json!({"kind":"file","path":"/upload"});
                arguments.tool.insert("body".into(), body);
                coordinator
                    .authorize(
                        subject,
                        "fetch",
                        vec![upload.clone(), network(url)],
                        &arguments,
                        &[],
                        Asking::Allowed,
                    )
                    .await
            };
            let mut first = Box::pin(fetch(&first, one));
            let mut second = Box::pin(fetch(&second, two));
            assert!(futures_util::poll!(&mut first).is_pending());
            assert!(futures_util::poll!(&mut second).is_pending());
            let prompt = prompts.try_recv().unwrap();
            assert!(prompts.try_recv().is_err());
            prompt
                .answer(PromptAnswer::Approval(answer.clone()))
                .unwrap();
            let result = crate::tests::bounded(first).await;
            let mut needed = vec![network(two)];
            match answer {
                ApprovalReply::Deny { .. } => {
                    assert_matches!(result, Err(AuthorizationError::Denied(_)))
                }
                _ => result.unwrap(),
            }
            if answer != ApprovalReply::Grant {
                needed.insert(0, upload.clone());
            }
            assert!(futures_util::poll!(&mut second).is_pending());
            let prompt = prompts.try_recv().unwrap();
            let Asked::Approval(request) = &*prompt.asked else {
                panic!("fetch approval")
            };
            assert_eq!(request.arguments["tool"]["url"], two);
            assert_eq!(request.permissions, needed);
            prompt
                .answer(PromptAnswer::Approval(ApprovalReply::Allow))
                .unwrap();
            crate::tests::bounded(second).await.unwrap();
        }
    }

    /// A decision lasts while any call waits for it: cancelling one waiter
    /// leaves it to the others, whom it then allows, and once the last stops
    /// waiting the policy's prompt is withdrawn.
    #[tokio::test]
    async fn a_decision_lasts_while_any_call_waits_for_it() {
        for answered in [true, false] {
            let (prompts, mut asked) = tokio::sync::mpsc::unbounded_channel();
            let policy = Arc::new(crate::tests::PromptingPolicy(prompts));
            let (_session, coordinator) = coordinator(policy).await;
            let resource = ResourceId::session("shared");
            let first = CancellationToken::new();
            let spawned = tokio::spawn({
                let (coordinator, resource) = (coordinator.clone(), resource.clone());
                let subject = subject(first.clone());
                async move { authorize(&coordinator, &subject, &resource).await }
            });
            let (_, mut reply) = crate::tests::bounded(asked.recv()).await.unwrap();
            let second = CancellationToken::new();
            let second_subject = subject(second.clone());
            let mut waiting = Box::pin(authorize(&coordinator, &second_subject, &resource));
            assert!(futures_util::poll!(&mut waiting).is_pending());
            first.cancel();
            let cancelled = spawned.await.unwrap();
            assert_matches!(cancelled, Err(AuthorizationError::Cancelled));
            assert!(futures_util::poll!(&mut waiting).is_pending());
            assert!(!reply.is_closed());
            if answered {
                reply.send(()).unwrap();
                crate::tests::bounded(waiting).await.unwrap();
            } else {
                second.cancel();
                let cancelled = crate::tests::bounded(waiting).await;
                assert_matches!(cancelled, Err(AuthorizationError::Cancelled));
                crate::tests::bounded(reply.closed()).await;
            }
            assert!(asked.try_recv().is_err());
        }
    }

    /// Panics once released.
    struct PanickingPolicy(tokio::sync::mpsc::UnboundedSender<tokio::sync::oneshot::Sender<()>>);

    impl Policy for PanickingPolicy {
        fn authorize(&self, _: AuthorizationRequest) -> Approval<'_> {
            Approval::Ask(Box::pin(async move {
                let (release, released) = tokio::sync::oneshot::channel();
                self.0.send(release).unwrap();
                let _ = released.await;
                panic!("policy panicked")
            }))
        }
    }

    /// A policy failure belongs to its own call. A waiter gets its own decision.
    #[tokio::test]
    async fn a_panicking_policy_fails_only_its_own_call() {
        let (prompts, mut asked) = tokio::sync::mpsc::unbounded_channel();
        let (_session, coordinator) = coordinator(Arc::new(PanickingPolicy(prompts))).await;
        let (subject, resource) = (
            subject(CancellationToken::new()),
            ResourceId::session("one"),
        );
        let mut asking = Box::pin(authorize(&coordinator, &subject, &resource));
        let mut joined = Box::pin(authorize(&coordinator, &subject, &resource));
        assert!(futures_util::poll!(&mut asking).is_pending());
        assert!(futures_util::poll!(&mut joined).is_pending());
        asked.try_recv().unwrap().send(()).unwrap();
        assert!(futures_util::poll!(&mut joined).is_pending());
        let failed = crate::tests::bounded(asking).await;
        assert_matches!(failed, Err(AuthorizationError::PolicyFailed));
        asked.try_recv().unwrap().send(()).unwrap();
        let failed = crate::tests::bounded(joined).await;
        assert_matches!(failed, Err(AuthorizationError::PolicyFailed));
    }

    async fn with_jump(session: &crate::tests::TestRuntime) {
        use crate::target::tests::definition;
        let targets = vec![
            definition("edge", ".", None),
            definition("home", ".", None),
            definition("behind", ".", Some("home")),
        ];
        crate::session::tests::define(&session.store, session.agent.clone(), targets).await;
    }

    /// The destination holds its revision while its jump gains a hop.
    async fn extend_jump(session: &crate::tests::TestRuntime) {
        let jump = crate::target::tests::definition("home", ".", Some("edge"));
        let added = session
            .store
            .read(|state| state.targets.upsert(jump))
            .unwrap();
        crate::session::tests::define(&session.store, session.agent.clone(), vec![added]).await;
    }

    /// A grant counts only while the route it was approved for is the whole route its
    /// target has: once its jump gains a hop the destination itself is at the same
    /// revision, but a write there is asked again. The session's viewers see each grant
    /// while it stands.
    #[tokio::test]
    async fn a_grant_lapses_when_its_targets_route_gains_a_hop() {
        use skyhook_config::target::{TargetName, TargetRef};
        // The revocation a redefinition asks for lapses the grant at once; else the next
        // call that would use it does.
        for revoked in [true, false] {
            let (prompts, mut asked) = tokio::sync::mpsc::unbounded_channel();
            let policy = Arc::new(crate::tests::PromptingPolicy(prompts));
            let (session, coordinator) = coordinator(policy).await;
            let name = |name: &str| -> TargetName { name.parse().unwrap() };
            with_jump(&session).await;
            let store = &session.store;
            let route =
                || store.read(|state| state.targets.route(&name("behind")).unwrap().identity());
            assert_eq!(route(), [(name("home"), 1), (name("behind"), 1)]);
            let subject = subject(CancellationToken::new());
            let resource = ResourceId::Path {
                target: TargetRef::Named(name("behind")),
                components: vec!["/".into(), "srv".into(), "file".into()],
            };
            let first = authorize(&coordinator, &subject, &resource);
            let answer = async { asked.recv().await.unwrap().1.send(()).unwrap() };
            crate::tests::bounded(async { tokio::join!(first, answer).0 })
                .await
                .unwrap();
            let shown = || store.observe().snapshot.views.grants;
            let granted = ApprovalGrant::exact(Capability::Write, resource.clone());
            // A grant told again is still one grant.
            store.post(RuntimeEvent::Granted(granted.clone()));
            assert_eq!(shown(), [granted]);
            extend_jump(&session).await;
            assert_eq!(
                route(),
                [(name("edge"), 1), (name("home"), 2), (name("behind"), 1)]
            );
            if revoked {
                coordinator.revoke();
                assert!(shown().is_empty());
            }
            let mut again = Box::pin(authorize(&coordinator, &subject, &resource));
            assert!(futures_util::poll!(&mut again).is_pending());
            assert!(asked.try_recv().is_ok());
            assert!(shown().is_empty(), "{revoked}");
        }
    }

    /// If a jump gains a hop while a decision waits, revocation withdraws the
    /// prompt. Answering first grants nothing either: the call is refused as
    /// redefined, and the next asks afresh along the new route.
    #[tokio::test]
    async fn a_decision_whose_route_changes_is_withdrawn_and_grants_nothing() {
        use skyhook_config::target::{TargetName, TargetRef};
        for revoked in [true, false] {
            let (prompts, mut asked) = tokio::sync::mpsc::unbounded_channel();
            let policy = Arc::new(crate::tests::PromptingPolicy(prompts));
            let (session, coordinator) = coordinator(policy).await;
            let name = |name: &str| -> TargetName { name.parse().unwrap() };
            with_jump(&session).await;
            let subject = subject(CancellationToken::new());
            let resource = ResourceId::Path {
                target: TargetRef::Named(name("behind")),
                components: vec!["/".into(), "srv".into(), "file".into()],
            };
            let mut first = Box::pin(authorize(&coordinator, &subject, &resource));
            assert!(futures_util::poll!(&mut first).is_pending());
            let (_, reply) = crate::tests::bounded(asked.recv()).await.unwrap();
            extend_jump(&session).await;
            let withdrawn = if revoked {
                coordinator.revoke();
                Some(reply)
            } else {
                reply.send(()).unwrap();
                None
            };
            let first = crate::tests::bounded(first).await;
            assert_matches!(first, Err(AuthorizationError::TargetRedefined), "{revoked}");
            assert!(withdrawn.is_none_or(|reply| reply.is_closed()));
            let mut again = Box::pin(authorize(&coordinator, &subject, &resource));
            assert!(futures_util::poll!(&mut again).is_pending());
            assert!(asked.try_recv().is_ok(), "{revoked}");
        }
    }

    /// A request that cannot ask gets a neutral denial without joining an
    /// overlapping prompt, and cannot keep it open after the asker leaves.
    #[tokio::test]
    async fn unasked_calls_do_not_wait_for_approvals() {
        let (prompts, mut asked) = tokio::sync::mpsc::unbounded_channel();
        let policy = Arc::new(crate::tests::PromptingPolicy(prompts));
        let (_session, coordinator) = coordinator(policy).await;
        let subject = subject(CancellationToken::new());
        let resource = ResourceId::session("one");
        let mut first = Box::pin(authorize(&coordinator, &subject, &resource));
        assert!(futures_util::poll!(&mut first).is_pending());
        let (_, reply) = asked.try_recv().unwrap();
        let arguments = AuthorizationArguments::default();
        let unasked = coordinator.authorize(
            &subject,
            "tool",
            vec![PermissionUse::exact(Capability::Write, resource.clone())],
            &arguments,
            &[],
            Asking::Never,
        );
        let error = crate::tests::bounded(unasked).await.unwrap_err();
        assert_matches!(error, AuthorizationError::Denied(reason) if reason == "operation not approved");
        drop(first);
        assert!(reply.is_closed());
    }
}
