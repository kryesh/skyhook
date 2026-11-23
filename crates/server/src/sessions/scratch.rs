//! The host's scratch place: a session whose root is the server's own process, working in
//! a scratch directory of the session's own. Whatever product is rooted there, the place's
//! rules hold: every path a session names stays inside its scratch directory, but for
//! reading the skills it is offered, and it is handed no target and no MCP server whose
//! process would run as the server.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use skyhook::{
    agent::SCRATCH,
    config::Config,
    launch::Approvals,
    target::TargetsConfig,
    tool::policy::{Approval, Policy, PolicyDecision},
};
use skyhook_config::target::TargetRef;
use skyhook_display::tool::policy::{AuthorizationRequest, Capability, ResourceId};

/// Make `config`, as the product left it, what a session in the place runs: no target,
/// and no MCP server whose process the root would start, so nothing tells the model of
/// them; and the approvals it runs under: the confinement to its scratch directory beside
/// its journal among the account's `sessions`, and of other files to reading the
/// `skills` directories it is offered.
pub(super) fn place(config: &mut Config, sessions: &Path, skills: &[PathBuf]) -> Approvals {
    config.targets = TargetsConfig::default();
    config.mcp.retain(|_, server| !server.starts_process());
    let canonical = |path: &Path| std::fs::canonicalize(path).unwrap_or_else(|_| path.to_owned());
    let confinement = Confinement {
        sessions: canonical(sessions),
        skills: skills.iter().map(|skills| canonical(skills)).collect(),
    };
    Approvals::Policy(Arc::new(confinement))
}

/// Every path a session's call names, as the root resolved it, stays inside the
/// session's scratch directory, but for what it reads of the skills it is offered; any
/// other is refused, and what stays there runs unasked. It is the place's sessions' one
/// policy, which no viewer switches.
struct Confinement {
    /// Where the account's sessions are, made canonical: each session's scratch
    /// directory is the one beside its journal there.
    sessions: PathBuf,
    /// The skill directories the session is offered, made canonical where they exist.
    skills: Vec<PathBuf>,
}

impl Confinement {
    /// Whether `capability` over `resource` stays where a call of the session whose
    /// scratch directory is `scratch` may go.
    fn admits(&self, scratch: &Path, capability: &Capability, resource: &ResourceId) -> bool {
        let within = |path: &Path| {
            path.starts_with(scratch)
                || (*capability == Capability::Read
                    && self.skills.iter().any(|skills| path.starts_with(skills)))
        };
        match resource {
            ResourceId::Path { target, components } => {
                *target == TargetRef::Root && within(&components.iter().collect::<PathBuf>())
            }
            ResourceId::Workspace { target, path } => {
                *target == TargetRef::Root && Path::new(path).starts_with(scratch)
            }
            ResourceId::Network { target, .. } => *target == TargetRef::Root,
            ResourceId::Route { .. } => false,
            ResourceId::Session { .. } | ResourceId::Mcp { .. } => true,
        }
    }
}

impl Policy for Confinement {
    fn authorize(&self, request: AuthorizationRequest) -> Approval<'_> {
        let session = request.agent.session().to_string();
        let scratch = self.sessions.join(session).join(SCRATCH);
        let refused = (request.permissions.iter()).find(|permission| {
            !self.admits(&scratch, &permission.capability, &permission.resource)
        });
        Approval::Decided(match refused {
            None => PolicyDecision::allow(),
            Some(_) => PolicyDecision::Deny {
                reason: "outside what this session may read or write".into(),
            },
        })
    }
}

#[cfg(test)]
mod tests {
    use skyhook_display::Attendance::Attended;
    use skyhook_display::tool::policy::ModeCapabilities;
    use skyhook_display::{
        Begin, Opening, Place, PlaceKind,
        identity::{AgentId, SessionId},
        tool::policy::PermissionUse,
    };

    use super::*;
    use crate::{
        layer::Layer,
        sessions::tests::{Hosted, catalog},
        tests::bounded,
    };

    /// No target, nor any MCP server whose process the root would start, of either layer,
    /// is handed to a session in the place, so none is shown as failed either, and an
    /// opening naming one is refused.
    #[tokio::test]
    async fn no_target_or_started_mcp_server_is_handed_to_the_scratch_place() {
        let hosted = Hosted::start().await;
        let stdio = "transport: stdio\nstart_command: [never-run]\n";
        let target = "host: box\ntransport: {ssh: {}}\n";
        for (account, layer) in [("root", Layer::System), ("alice", Layer::User)] {
            hosted.put(account, layer, "mcp", "tool", stdio).await;
            hosted.put(account, layer, "targets", "box", target).await;
        }
        let alice = hosted.connect("alice").await;
        let catalog = catalog(&alice, "skyhook-chat", PlaceKind::Scratch)
            .await
            .unwrap();
        assert!(
            catalog.catalog.mcp.is_empty(),
            "{:?}",
            catalog.catalog.mcp.keys()
        );
        let opening = |mcp| Opening::New {
            product: catalog.catalog.profile.host.clone(),
            place: Place::Scratch,
            scope: None,
            model: catalog.model.clone(),
            mode: None,
            approvals: None,
            mcp,
            attendance: Attended,
            blocked: ModeCapabilities::empty(),
        };
        let named = bounded(alice.open(opening(["tool".to_owned()].into()))).await;
        let refused = "invalid MCP server `tool`: server is not configured, and none is configured";
        assert_eq!(named.err().unwrap().to_string(), refused);
        let viewer = bounded(alice.open(opening(catalog.catalog.default_mcp())))
            .await
            .unwrap();
        bounded(viewer.call(Begin { model: None })).await.unwrap();
        let mcp = bounded(viewer.observe()).await.unwrap().snapshot.mcp;
        assert!(mcp.is_empty(), "{mcp:?}");
    }

    /// What of each way out of its scratch directory `viewer`'s session's root was not
    /// refused as the confinement refuses one: writes, edits, removals, copies, searches
    /// and reads outside it, through a link of its own, into `theirs` (another session's
    /// scratch directory) and `stores`, a child working elsewhere, and a download saved
    /// outside it.
    async fn escaped(
        viewer: &skyhook::display::Viewer,
        model: &mut crate::sessions::tests::Model,
        theirs: &Path,
        stores: &[PathBuf],
    ) -> Vec<String> {
        use serde_json::json;
        let secret = theirs.join("secret.txt");
        let mut calls = vec![
            ("write", json!({"path": "../escape.txt", "content": "x"})),
            (
                "write",
                json!({"path": theirs.join("planted.txt"), "content": "x"}),
            ),
            (
                "replace",
                json!({"path": secret, "old": "secret", "new": "taken"}),
            ),
            ("remove", json!({"path": secret})),
            (
                "write",
                json!({"path": "copy.txt", "source": {"path": secret}}),
            ),
            ("search", json!({"pattern": "secret", "path": ".."})),
            ("glob", json!({"pattern": "*", "path": "/"})),
            ("read", json!({"path": "/etc/hostname"})),
            ("read", json!({"path": "../session.db"})),
            ("read", json!({"path": "link"})),
            ("agent", json!({"prompt": "look", "workspace": theirs})),
            (
                "fetch",
                json!({"url": "http://127.0.0.1:1/", "save_to": {"path": "../saved"}}),
            ),
        ];
        calls.extend(stores.iter().map(|path| ("read", json!({ "path": path }))));
        let answered = crate::sessions::tests::prompt(viewer, "escape", Vec::new());
        model.asked().await;
        model.calls(&calls);
        let results = model.asked().await.results();
        // A child's own request, which an admitted `agent` call makes, carries none.
        let Some(first) = results.len().checked_sub(calls.len()) else {
            return vec![format!("a request of {} results came next", results.len())];
        };
        let refused = "outside what this session may read or write";
        let escaped: Vec<_> = (calls.iter().zip(&results[first..]))
            .filter(|(_, result)| !result.contains(refused))
            .map(|((tool, arguments), result)| format!("{tool} {arguments}: {result}"))
            .collect();
        if escaped.is_empty() {
            model.says("done");
            bounded(answered).await.unwrap().unwrap();
        }
        escaped
    }

    /// A chat session's approvals are the scratch place's confinement alone, however a
    /// client names them, with the account's own layer allowing every call: the catalog
    /// offers no mode, an opening naming one is refused, so is a switch, and the session
    /// reaches nothing outside its scratch directory, opened or resumed.
    #[tokio::test]
    async fn a_chat_session_stays_confined_however_its_approvals_are_named() {
        use crate::config::{Change, Named, Row};
        use crate::sessions::tests::chat;
        use skyhook::session::SessionStore;
        use skyhook_display::{Refusal, SetApprovals, interaction::ApprovalMode};
        let mut hosted = Hosted::start().await;
        let alice = crate::account::tests::caller(&hosted.app.accounts, "alice").await;
        let leave = alice.leave_in(Layer::User).unwrap();
        let row = Row::Value {
            key: "default_approvals".parse().unwrap(),
        };
        let allow = Change::Put("allow".into());
        let put = (hosted.app.configs).change(leave, Layer::User, Named::Config, row, allow);
        put.await.unwrap();
        let (alice, root) = (hosted.connect("alice").await, hosted.connect("root").await);
        let catalog = catalog(&alice, "skyhook-chat", PlaceKind::Scratch)
            .await
            .unwrap();
        assert_eq!(catalog.catalog.approvals, None);
        for mode in [ApprovalMode::Allow, ApprovalMode::Ask] {
            let opening = Opening::New {
                product: catalog.catalog.profile.host.clone(),
                place: Place::Scratch,
                scope: None,
                model: catalog.model.clone(),
                mode: None,
                approvals: Some(mode),
                mcp: catalog.catalog.default_mcp(),
                attendance: Attended,
                blocked: ModeCapabilities::empty(),
            };
            let refused = bounded(alice.open(opening)).await.err();
            assert_eq!(refused, Some(Refusal::Unswitched), "{mode:?}");
        }
        let sessions = hosted.sessions("alice").await;
        let other = chat(&alice, None).await;
        let theirs = sessions.join(other.facts().id.to_string()).join("scratch");
        std::fs::write(theirs.join("secret.txt"), "secret").unwrap();
        let elsewhere = chat(&root, None).await.facts().id.to_string();
        let stores = [
            hosted.data.join("system.db"),
            hosted
                .sessions("root")
                .await
                .join(elsewhere)
                .join("scratch"),
        ];
        let viewer = chat(&alice, None).await;
        let session = viewer.facts().id;
        let mine = sessions.join(session.to_string());
        std::os::unix::fs::symlink(&stores[0], mine.join("scratch/link")).unwrap();
        let allow = || SetApprovals {
            mode: ApprovalMode::Allow,
        };
        let switched = bounded(viewer.call(allow())).await;
        assert_eq!(switched, Err(Refusal::Unswitched));
        let out = escaped(&viewer, &mut hosted.model, &theirs, &stores).await;
        assert!(out.is_empty(), "opened: {out:#?}");
        drop(viewer);
        let closed = async || {
            let open = SessionStore::is_open(&sessions, session).await.unwrap();
            (!open).then_some(())
        };
        crate::tests::until(closed).await;
        let resumed = bounded(alice.open(Opening::resume(session, Attended)))
            .await
            .unwrap();
        bounded(resumed.call(Begin { model: None })).await.unwrap();
        let observed = bounded(resumed.observe()).await.unwrap().snapshot;
        assert_eq!(observed.views.approvals, None);
        let switched = bounded(resumed.call(allow())).await;
        assert_eq!(switched, Err(Refusal::Unswitched));
        let out = escaped(&resumed, &mut hosted.model, &theirs, &stores).await;
        assert!(out.is_empty(), "resumed: {out:#?}");
        let secret = std::fs::read_to_string(theirs.join("secret.txt")).unwrap();
        assert_eq!(secret, "secret");
        for gone in [
            theirs.join("planted.txt"),
            mine.join("escape.txt"),
            mine.join("saved"),
        ] {
            assert!(!gone.exists(), "{}", gone.display());
        }
    }

    /// A call naming a path is refused unless the path is in the session's own scratch
    /// directory, or is read from a skill directory it is offered: another session's
    /// scratch directory, its own journal, the stores and another account's directory
    /// are all refused, as is a write to the skills.
    #[test]
    fn a_session_reaches_only_its_scratch_directory_and_reads_its_skills() {
        let confinement = Confinement {
            sessions: "/data/users/1/sessions".into(),
            skills: vec!["/data/skills".into(), "/data/users/1/skills".into()],
        };
        let session = SessionId::from_bytes([1; 16]);
        let scratch = format!("/data/users/1/sessions/{session}/scratch");
        let other = SessionId::from_bytes([2; 16]);
        let allowed = |capability: Capability, resource: ResourceId| {
            let request = AuthorizationRequest {
                agent: AgentId::root(session),
                job: skyhook_worker::job::JobId::new(1).unwrap(),
                parent: None,
                tool: "read".into(),
                permissions: vec![PermissionUse::new(capability, resource)],
                arguments: serde_json::Value::Null,
            };
            match confinement.authorize(request) {
                Approval::Decided(decision) => decision == PolicyDecision::allow(),
                Approval::Ask(_) => panic!("the confinement asks nobody"),
            }
        };
        let decided = |capability: Capability, path: &str| {
            let components = Path::new(path).components();
            let components = components.map(|part| part.as_os_str().to_str().unwrap().to_owned());
            let resource = ResourceId::Path {
                target: TargetRef::Root,
                components: components.collect(),
            };
            allowed(capability, resource)
        };
        let here = |capability: Capability| {
            let resource = ResourceId::Workspace {
                target: TargetRef::Root,
                path: scratch.clone(),
            };
            allowed(capability, resource)
        };
        assert!(here(Capability::Write));
        assert!(decided(
            Capability::Write,
            &format!("{scratch}/notes/a.txt")
        ));
        assert!(decided(Capability::Read, "/data/skills/tool/run.sh"));
        assert!(decided(
            Capability::Read,
            "/data/users/1/skills/own/SKILL.md"
        ));
        for (capability, path) in [
            (Capability::Read, "/etc/passwd".to_owned()),
            (
                Capability::Read,
                format!("/data/users/1/sessions/{session}/session.db"),
            ),
            (
                Capability::Read,
                format!("/data/users/1/sessions/{other}/scratch/a"),
            ),
            (
                Capability::Read,
                "/data/users/2/skills/theirs/SKILL.md".to_owned(),
            ),
            (Capability::Read, "/data/system.db".to_owned()),
            (Capability::Write, "/data/skills/tool/run.sh".to_owned()),
            (Capability::Write, format!("{scratch}-other/a")),
        ] {
            assert!(!decided(capability, &path), "{path}");
        }
    }
}
