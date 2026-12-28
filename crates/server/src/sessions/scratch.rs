//! The host's scratch place: a session whose root is the server's own process, working in
//! a scratch directory of the session's own. Whatever product is rooted there, the place's
//! rules hold: every path a session or its viewer names stays inside its scratch
//! directory, but for reading the skills it is offered, and it is handed no target and no MCP server but the
//! central ones, which the server's own process calls and none of which starts a process.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use skyhook::{
    agent::SCRATCH,
    config::Config,
    launch::Approvals,
    target::TargetsConfig,
    tool::policy::{Approval, Policy, PolicyDecision, ViewerBound},
};
use skyhook_config::target::TargetRef;
use skyhook_display::identity::SessionId;
use skyhook_display::tool::policy::{AuthorizationRequest, Capability, PermissionUse, ResourceId};

/// Make `config`, as the product left it, what a session in the place runs: no target,
/// and no MCP server but the central ones, so nothing tells the model of the others; and
/// the approvals it runs under: the confinement to its scratch directory beside its
/// journal among the account's `sessions`, and of other files to reading the `skills`
/// directories it is offered.
pub(super) fn place(config: &mut Config, sessions: &Path, skills: &[PathBuf]) -> Approvals {
    config.targets = TargetsConfig::default();
    config.mcp.retain(|_, server| server.is_central());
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
/// policy, which no viewer switches, and it holds a viewer's own file operations to the
/// same paths.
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

    /// Whether `permissions`, of a call of `session` or of a viewer's operation there, stay
    /// where the session may go: refused with why where one does not.
    fn refused<'a>(
        &self,
        session: SessionId,
        mut permissions: impl Iterator<Item = &'a PermissionUse>,
    ) -> Result<(), String> {
        let scratch = self.sessions.join(session.to_string()).join(SCRATCH);
        match permissions
            .all(|permission| self.admits(&scratch, &permission.capability, &permission.resource))
        {
            true => Ok(()),
            false => Err("outside what this session may read or write".into()),
        }
    }
}

impl Policy for Confinement {
    fn authorize(&self, request: AuthorizationRequest) -> Approval<'_> {
        let refused = self.refused(request.agent.session(), request.permissions.iter());
        Approval::Decided(match refused {
            Ok(()) => PolicyDecision::allow(),
            Err(reason) => PolicyDecision::Deny { reason },
        })
    }

    fn viewers(&self, session: SessionId) -> Option<ViewerBound<'_>> {
        Some(Box::new(move |permission| {
            self.refused(session, std::iter::once(permission))
        }))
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

    /// No target of either layer is handed to a session in the place, and of MCP servers
    /// only the central ones, which the server's process calls: the account's own and the
    /// system's granted to it. An opening naming another is refused.
    #[tokio::test]
    async fn no_target_and_only_central_mcp_servers_are_handed_to_the_scratch_place() {
        use crate::config::{Change, Grantee, Named, tests::entry};
        let hosted = Hosted::start().await;
        let central = "{transport: streamable_http, url: 'http://127.0.0.1:1/mcp'}";
        let target = "host: box\ntransport: {ssh: {}}\n";
        for (account, layer, name) in [
            ("root", Layer::System, "search"),
            ("root", Layer::System, "tool"),
            ("alice", Layer::User, "own"),
        ] {
            hosted.put(account, layer, "mcp", name, central).await;
        }
        let root = crate::account::tests::caller(&hosted.app.accounts, "root").await;
        let narrowed = vec![(entry("mcp", "tool"), Change::Withdraw(Grantee::Every))];
        let narrowed = hosted.app.configs.change(
            root.admin().unwrap(),
            Layer::System,
            Named::Config,
            narrowed,
            Vec::new(),
        );
        narrowed.await.unwrap();
        for (account, layer) in [("root", Layer::System), ("alice", Layer::User)] {
            hosted.put(account, layer, "targets", "box", target).await;
        }
        let alice = hosted.connect("alice").await;
        let catalog = catalog(&alice, "skyhook-chat", PlaceKind::Scratch)
            .await
            .unwrap();
        let offered = Vec::from_iter(catalog.catalog.mcp.keys());
        assert_eq!(offered, ["own", "search"]);
        let opening = |mcp| Opening::New {
            product: catalog.catalog.profile.host.clone(),
            place: Place::Scratch,
            scope: None,
            choice: catalog.choice.clone(),
            mode: None,
            approvals: None,
            mcp,
            attendance: Attended,
            blocked: ModeCapabilities::empty(),
            message: None,
        };
        let named = bounded(alice.open(opening(["tool".to_owned()].into()))).await;
        let refused = named.err().unwrap().to_string();
        assert!(
            refused.starts_with("invalid MCP server `tool`"),
            "{refused}"
        );
        let viewer = bounded(alice.open(opening(catalog.catalog.default_mcp())))
            .await
            .unwrap();
        bounded(viewer.call(Begin { choice: None })).await.unwrap();
        let mcp = bounded(viewer.observe()).await.unwrap().snapshot.mcp;
        assert_eq!(Vec::from_iter(mcp.keys()), ["own", "search"]);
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
                "copy",
                json!({"from": {"path": secret}, "to": {"path": "copy.txt"}}),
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
        use crate::config::{Named, Row};
        use crate::sessions::tests::chat;
        use skyhook::session::SessionStore;
        use skyhook_display::{Refusal, SetApprovals, interaction::ApprovalMode};
        let mut hosted = Hosted::start().await;
        let alice = crate::account::tests::caller(&hosted.app.accounts, "alice").await;
        let leave = alice.leave_in(Layer::User).unwrap();
        let row = Row::Value {
            machine: None,
            key: "default_approvals".parse().unwrap(),
        };
        let allow = crate::config::tests::put("allow");
        let put = (hosted.app.configs).change(
            leave,
            Layer::User,
            Named::Config,
            vec![(row, allow)],
            Vec::new(),
        );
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
                choice: catalog.choice.clone(),
                mode: None,
                approvals: Some(mode),
                mcp: catalog.catalog.default_mcp(),
                attendance: Attended,
                blocked: ModeCapabilities::empty(),
                message: None,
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
        bounded(resumed.call(Begin { choice: None })).await.unwrap();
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

    /// A viewer of a chat session reads, lists and saves the files of its scratch directory,
    /// and reaches nothing outside it: a path spelled absolute, one by `..`, and a link
    /// planted inside are each refused as the session's own tools are, a listing, a search
    /// and a save in pieces at its first piece among them, and nothing is written there.
    #[tokio::test]
    async fn a_chat_sessions_viewer_reaches_only_its_scratch_directory() {
        use crate::sessions::tests::chat;
        use skyhook_base::{bounded::Bounded, files::ReadFrom, path::TargetPath};
        use skyhook_display::WorkspaceEdit::{CreateFile, CreateFolder, Delete, Rename};
        use skyhook_display::{Find, ReadFile, Refusal, Rest, Save, Saved, Tree};
        let hosted = Hosted::start().await;
        let alice = hosted.connect("alice").await;
        let viewer = chat(&alice, None).await;
        let scratch = (hosted.sessions("alice").await)
            .join(viewer.facts().id.to_string())
            .join(SCRATCH);
        let system = hosted.data.join("system.db");
        std::os::unix::fs::symlink(&system, scratch.join("link")).unwrap();
        let read = |path: &str| ReadFile {
            path: TargetPath::new(path),
            from: ReadFrom::Start,
            limit: Bounded::new::<100>(),
        };
        let save = |path: &str| Save {
            path: TargetPath::new(path),
            content: b"mine".to_vec().into(),
            expected: None,
            rest: Rest::Last,
        };
        let saved = bounded(viewer.call(save("notes.txt"))).await;
        assert_eq!(saved, Ok(Ok(Saved::Replaced)));
        let read_back = bounded(viewer.call(read("notes.txt"))).await.unwrap();
        assert_eq!(read_back.unwrap().bytes.as_slice(), b"mine");
        let tree = Tree {
            dir: TargetPath::new("."),
        };
        assert!(bounded(viewer.call(tree)).await.unwrap().is_ok());
        let refused = Err(Refusal::Said(
            "outside what this session may read or write".into(),
        ));
        let system = system.to_str().unwrap();
        for path in [system, "../session.db", "link"] {
            let read = bounded(viewer.call(read(path))).await.map(drop);
            assert_eq!(read, refused, "read {path}");
        }
        for path in ["../escape.txt", "link"] {
            let saved = bounded(viewer.call(save(path))).await.map(drop);
            assert_eq!(saved, refused, "save {path}");
        }
        std::os::unix::fs::symlink("..", scratch.join("above")).unwrap();
        for edit in [
            CreateFolder {
                path: "above/folder".into(),
            },
            Rename {
                path: "notes.txt".into(),
                to: "../escape.txt".into(),
            },
            Rename {
                path: system.into(),
                to: "db".into(),
            },
            Delete {
                path: system.into(),
            },
        ] {
            assert_eq!(bounded(viewer.call(edit)).await.map(drop), refused);
        }
        // A final link belongs to the scratch directory, not to the directory it names.
        let moved = Rename {
            path: "above".into(),
            to: "alias".into(),
        };
        bounded(viewer.call(moved)).await.unwrap().unwrap();
        let delete = Delete {
            path: "alias".into(),
        };
        bounded(viewer.call(delete)).await.unwrap().unwrap();
        assert!(!scratch.join("alias").is_symlink());
        std::os::unix::fs::symlink("missing", scratch.join("dangling")).unwrap();
        let create = CreateFile {
            path: "dangling".into(),
        };
        bounded(viewer.call(create)).await.unwrap().unwrap_err();
        assert!(!scratch.join("missing").exists());
        let above = Tree {
            dir: TargetPath::new(".."),
        };
        assert_eq!(bounded(viewer.call(above)).await.map(drop), refused);
        let search = Find {
            dir: TargetPath::new(".."),
            pattern: "*".to_owned(),
        };
        assert_eq!(bounded(viewer.call(search)).await.map(drop), refused);
        let begun = Save {
            rest: Rest::More,
            ..save("../escape.txt")
        };
        assert_eq!(bounded(viewer.call(begun)).await.map(drop), refused);
        assert!(!scratch.join("../escape.txt").exists());
        assert_ne!(std::fs::read(system).unwrap(), b"mine");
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
                job: skyhook_base::job::JobId::new(1).unwrap(),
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

    /// Of the servers a launch hands the place, only the central ones are left: a
    /// root's, a command or an HTTP one, would be called from the server's process.
    #[test]
    fn the_place_keeps_only_central_servers() {
        use skyhook::mcp::McpServerConfig;
        let parse = |text| skyhook_config::yaml::parse::<McpServerConfig>(text).unwrap();
        let http = parse("transport: streamable_http\nurl: 'http://127.0.0.1:1/mcp'\n");
        let mut config = Config::default();
        let started = parse("transport: stdio\nstart_command: [never-run]\n");
        config.mcp.insert("rooted".into(), started);
        config.mcp.insert("rooted-http".into(), http.clone());
        config.mcp.insert("central".into(), http.central().unwrap());
        let sessions = tempfile::tempdir().unwrap();
        place(&mut config, sessions.path(), &[]);
        assert_eq!(Vec::from_iter(config.mcp.keys()), ["central"]);
    }
}
