use std::collections::BTreeMap;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::target::{Source, TargetDefinition, TargetError, TargetRegistry};
use crate::tool::catalog::{Admitted, RegistryError, ToolOptions, serialized};
use crate::{
    target::TargetRouter,
    tool::{ToolError, ToolRegistryBuilder, catalog::Invocation},
};
use skyhook_base::failure::Effects;
use skyhook_base::host::Os;
use skyhook_config::target::{
    Connection, ConnectionKind, Endpoint, Password, SshAuthKind, TargetConfig, TargetName,
    TargetRef,
};
use skyhook_display::tool::policy::{Capability, PermissionUse, ResourceId};
use skyhook_tools::{error::AdmissionError, schema::shared_result_schema};
use skyhook_worker::origin::winrm::{AuthKind, TlsKind};

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct TargetsArgs {
    /// Return only this target's details, including type, workspace, host and authentication method. May be `root`
    target: Option<TargetRef>,
}

type Discovery<'a> = BTreeMap<Os, BTreeMap<&'a str, Destination<'a>>>;

#[serde_with::skip_serializing_none]
#[derive(Serialize, JsonSchema)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Destination<'a> {
    Daemon,
    #[serde(untagged)]
    Route {
        origin: Option<&'a str>,
        via: Option<&'a str>,
    },
}

fn discover(targets: &TargetRegistry, root_os: Os) -> Discovery<'_> {
    let mut groups = Discovery::new();
    groups.entry(root_os).or_default().insert(
        TargetName::RESERVED,
        Destination::Route {
            origin: None,
            via: None,
        },
    );
    for target in targets.iter() {
        let destination = match &target.endpoint {
            Endpoint::Daemon(_) => Destination::Daemon,
            Endpoint::Remote(remote) => Destination::Route {
                origin: remote.origin.target().map(TargetName::as_str),
                via: remote.via.as_ref().map(TargetName::as_str),
            },
        };
        groups
            .entry(target.os)
            .or_default()
            .insert(target.name.as_str(), destination);
    }
    groups
}

#[derive(JsonSchema)]
#[serde(deny_unknown_fields)]
struct TargetAddArgs {
    /// Session-wide name; root is reserved
    name: TargetName,
    #[serde(flatten)]
    config: TargetConfig,
}

/// The configuration reads the arguments' own entries, `name` aside, where `flatten`
/// would buffer them first: a refused one keeps its place among the arguments.
impl<'de> Deserialize<'de> for TargetAddArgs {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Arguments;
        impl<'de> serde::de::Visitor<'de> for Arguments {
            type Value = TargetAddArgs;

            fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
                formatter.write_str("a target's name and configuration")
            }

            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                map: A,
            ) -> Result<Self::Value, A::Error> {
                let mut name = None;
                let named = Named {
                    map,
                    name: &mut name,
                };
                let config =
                    TargetConfig::deserialize(serde::de::value::MapAccessDeserializer::new(named))?;
                let name = name.ok_or_else(|| serde::de::Error::missing_field("name"))?;
                Ok(TargetAddArgs { name, config })
            }
        }
        deserializer.deserialize_map(Arguments)
    }
}

/// A map's entries but `name`, whose value it keeps.
struct Named<'a, A> {
    map: A,
    name: &'a mut Option<skyhook_config::target::TargetName>,
}

impl<'de, A: serde::de::MapAccess<'de>> serde::de::MapAccess<'de> for Named<'_, A> {
    type Error = A::Error;

    fn next_key_seed<K: serde::de::DeserializeSeed<'de>>(
        &mut self,
        seed: K,
    ) -> Result<Option<K::Value>, A::Error> {
        while let Some(key) = self.map.next_key::<String>()? {
            if key != "name" {
                let key = serde::de::IntoDeserializer::into_deserializer(key);
                return seed.deserialize(key).map(Some);
            }
            *self.name = Some(self.map.next_value()?);
        }
        Ok(None)
    }

    fn next_value_seed<V: serde::de::DeserializeSeed<'de>>(
        &mut self,
        seed: V,
    ) -> Result<V::Value, A::Error> {
        self.map.next_value_seed(seed)
    }
}

/// local identifies the session's root; ssh and winrm identify a remote target; daemon identifies a machine linked to the server
#[derive(Clone, Copy, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum TargetKind {
    Local,
    Daemon,
    #[serde(untagged)]
    Remote(ConnectionKind),
}

/// Where a listed target comes from: built in, for the session's root; server, for a machine linked to the server; or its definition's source.
#[derive(Clone, Copy, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum SourceView {
    Builtin,
    Server,
    Config,
    Session,
}

/// The root's own access, or how SSH or WinRM authenticates.
#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
enum AuthView {
    Local,
    #[serde(untagged)]
    Ssh(SshAuthKind),
    #[serde(untagged)]
    Winrm(AuthKind),
}

#[serde_with::skip_serializing_none]
#[derive(Serialize, JsonSchema)]
struct TargetView {
    name: String,
    r#type: TargetKind,
    os: Os,
    source: SourceView,
    host: Option<String>,
    user: Option<String>,
    port: Option<u16>,
    workspace: skyhook_base::path::TargetPath,
    via: Option<String>,
    origin: Option<String>,
    #[schemars(with = "Option<String>")]
    auth: Option<AuthView>,
    forward_agent: Option<bool>,
    /// How a WinRM target trusts its listener, without a CA path or fingerprint
    #[schemars(with = "Option<String>")]
    tls: Option<TlsKind>,
    kdc: Option<String>,
}

impl TargetView {
    fn root(os: Os) -> Self {
        Self {
            name: TargetRef::Root.to_string(),
            r#type: TargetKind::Local,
            os,
            source: SourceView::Builtin,
            host: Some("localhost".into()),
            user: None,
            port: None,
            workspace: skyhook_tools::spec::DEFAULT_PATH.into(),
            via: None,
            origin: None,
            auth: Some(AuthView::Local),
            forward_agent: Some(false),
            tls: None,
            kdc: None,
        }
    }

    /// A machine the server links, which is listed by nothing of how it is reached.
    fn daemon(target: TargetDefinition) -> Self {
        Self {
            name: target.name.into(),
            r#type: TargetKind::Daemon,
            os: target.os,
            source: SourceView::Server,
            host: None,
            user: None,
            port: None,
            workspace: target.workspace,
            via: None,
            origin: None,
            auth: None,
            forward_agent: None,
            tls: None,
            kdc: None,
        }
    }
}

/// The single-target view an account also reads for a target of a more trusted layer.
pub(crate) fn shown(target: TargetDefinition) -> serde_json::Value {
    serde_json::to_value(TargetView::from(target)).expect("a target's view serializes")
}

impl From<TargetDefinition> for TargetView {
    fn from(target: TargetDefinition) -> Self {
        let Endpoint::Remote(remote) = target.endpoint else {
            return Self::daemon(target);
        };
        let kind = remote.connection.kind();
        let (user, port, auth, forward_agent, tls, kdc) = match remote.connection {
            Connection::Ssh(ssh) => (
                ssh.user.map(String::from),
                ssh.port,
                AuthView::Ssh(ssh.auth.kind()),
                ssh.forward_agent,
                None,
                None,
            ),
            Connection::Winrm(winrm) => (
                Some(winrm.auth.user()),
                winrm.port,
                AuthView::Winrm(winrm.auth.kind()),
                false,
                Some(winrm.tls.kind()),
                winrm.auth.kdc().map(ToString::to_string),
            ),
        };
        Self {
            name: target.name.into(),
            r#type: TargetKind::Remote(kind),
            os: target.os,
            source: match target.source {
                Source::Host(_) | Source::RootFile => SourceView::Config,
                Source::Session => SourceView::Session,
            },
            host: Some(remote.host),
            user,
            port: port.map(std::num::NonZeroU16::get),
            workspace: target.workspace,
            via: remote.via.map(String::from),
            origin: remote.origin.target().cloned().map(String::from),
            auth: Some(auth),
            forward_agent: Some(forward_agent),
            tls,
            kdc,
        }
    }
}

pub(super) fn register(
    builder: &mut ToolRegistryBuilder,
    router: TargetRouter,
    root_os: Os,
) -> Result<(), RegistryError> {
    let listed = router.clone();
    builder.register(
        "targets",
        "List execution targets by OS and name or inspect one, without connecting. For each destination, `origin` starts the connection (default `root`), `via` is the SSH jump and `daemon` marks a server-linked machine",
        ToolOptions::default()
            .requires(Capability::Targets)
            .result::<Discovery>(),
        move |args: TargetsArgs| {
            let router = listed.clone();
            let Some(target) = args.target else {
                return Ok(Admitted::host(Invocation::new(move |_| async move {
                    router.targets(|targets| serialized(discover(targets, root_os)))
                })));
            };
            let inspect = Invocation::new(move |_| async move {
                let view = match target {
                    TargetRef::Root => TargetView::root(root_os),
                    TargetRef::Named(name) => router.targets(|targets| targets.get(&name))
                        .map_err(|error| ToolError::from(error).effects(Effects::Unchanged))?
                        .into(),
                };
                serialized(view)
            });
            Ok(Admitted::host(inspect).with_result_schema(shared_result_schema::<TargetView>()))
        },
    )?;
    builder.register(
        "target_add",
        r#"Add or replace a session target without connecting to it or changing your current target.

Example: `tool.target_add({name:"db", host:"db.internal", transport:{ssh:{}}, via:"bastion"})`.
ssh.options can run commands and a password env, file or command is read on the origin, so they also require exec"#,
        ToolOptions::new(vec![Capability::Write])
            .requires(Capability::Targets)
            .permission_resource(ResourceId::session("targets")),
        move |args: TargetAddArgs| {
            let definition = args.config.check(args.name.into(), Source::Session)
                .map_err(|error| AdmissionError::from(TargetError::from(error)).effects(Effects::Unchanged))?;
            let permissions = add_permissions(&args.config);
            let router = router.clone();
            let invocation = Invocation::unit(move |context| async move {
                router
                    .add(definition, context.invocation_subject()?)
                    .await?;
                Ok(())
            });
            Ok(Admitted {
                permissions,
                ..Admitted::host(invocation)
            })
        },
    )?;
    Ok(())
}

/// Options can run commands on the origin, and any password but a literal is read
/// from it: its environment, a file there or a command it runs.
fn add_permissions(config: &TargetConfig) -> Vec<PermissionUse> {
    let password = config.transport.password().and_then(Password::given);
    let read = password.is_some_and(|password| password.literal().is_none());
    let options = config
        .transport
        .ssh()
        .is_some_and(|ssh| !ssh.options.is_empty());
    let reaches = read || options;
    (reaches.then(|| PermissionUse::new(Capability::Exec, ResourceId::session("targets"))))
        .into_iter()
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn saved_target_failures_hide_submitted_aliases_from_reduced_capabilities() {
        use crate::tests::{RecordingPolicy, TestRuntime};
        use skyhook_base::failure::Subject;
        use skyhook_display::tool::policy::CapabilitySet;
        use skyhook_tools::diagnostic::FailureSite;

        let runtime = TestRuntime::new().await;
        let policy = RecordingPolicy::allowing();
        let router = TargetRouter::over(&runtime.jobs, runtime.root.path(), policy.clone());
        let mut builder = ToolRegistryBuilder::default();
        register(&mut builder, router.clone(), Os::Linux).unwrap();
        let mut privileged = CapabilitySet::default();
        privileged.insert(Capability::Targets);
        let executor = runtime
            .routed_executor(builder, router.clone())
            .with_capabilities(privileged.clone());
        // The definition alone rules out a jump through root. Unknown names
        // below are refused against the registry when the tool runs.
        let invalid =
            serde_json::json!({"name":"db", "host":"db", "transport":{"ssh":{}}, "via":"root"});
        let error = executor
            .run_model(&runtime.agent, "target_add", invalid)
            .await
            .unwrap_err();
        assert_eq!(
            error.diagnostic().context.subject,
            Subject::argument(["via"])
        );
        assert!(policy.requests.lock().unwrap().is_empty());
        assert!(runtime.jobs.list(&runtime.agent).await.unwrap().is_empty());
        let mut reduced = privileged;
        reduced.remove(&Capability::Targets);
        for (tool, arguments, field) in [
            (
                "targets",
                serde_json::json!({"target":"private-requested"}),
                "target",
            ),
            (
                "target_add",
                serde_json::json!({"name":"private-requested","host":"host","transport":{"ssh":{}},"via":"private-jump"}),
                "via",
            ),
            (
                "target_add",
                serde_json::json!({"name":"private-requested","host":"host","transport":{"ssh":{}},"origin":"private-origin"}),
                "origin",
            ),
        ] {
            let result = executor
                .run_model(&runtime.agent, tool, arguments)
                .await
                .unwrap();
            assert!(result.is_error);
            let envelope = runtime.jobs.snapshot(result.job).await.unwrap();
            let diagnostic = envelope.diagnostic.as_ref().unwrap();
            assert_eq!(diagnostic.context.subject, Subject::argument([field]));
            assert_eq!(diagnostic.context.site, FailureSite::Host);
            assert_eq!(diagnostic.context.effects, Effects::Unchanged);
            let inspection = envelope.response_view(&reduced, None).into_value();
            assert!(!inspection.to_string().contains("private"), "{inspection}");
        }
        router.shutdown().await;
    }

    /// A refused SSH user or option names the argument it is in. A user is one word,
    /// while an option's value may hold spaces.
    #[tokio::test]
    async fn refused_ssh_text_names_its_argument() {
        use crate::{tests::TestRuntime, tool::policy::AllowAll};
        use skyhook_base::failure::Subject;
        use skyhook_display::tool::policy::CapabilitySet;
        use std::sync::Arc;

        let runtime = TestRuntime::new().await;
        let router = TargetRouter::test(&runtime, [], Arc::new(AllowAll)).await;
        let mut builder = ToolRegistryBuilder::default();
        register(&mut builder, router.clone(), Os::Linux).unwrap();
        let mut capabilities = CapabilitySet::default();
        capabilities.insert(Capability::Targets);
        let executor = runtime.executor(builder).with_capabilities(capabilities);
        let add = async |ssh: serde_json::Value| {
            let arguments =
                serde_json::json!({"name": "db", "host": "db", "transport": {"ssh": ssh}});
            let added = executor.run_model(&runtime.agent, "target_add", arguments);
            match added.await {
                Ok(added) => {
                    assert!(!added.is_error, "{}", added.output.value);
                    None
                }
                Err(error) => Some(error.diagnostic().context.subject),
            }
        };
        let user = Subject::argument(["transport", "ssh", "user"]);
        // An option names no argument of its own, so its name is not quoted.
        let options = Subject::argument(["transport", "ssh", "options", "*"]);
        for (ssh, refused) in [
            (serde_json::json!({"user": "a\u{7}b"}), Some(&user)),
            (serde_json::json!({"user": " "}), Some(&user)),
            (serde_json::json!({"user": "deploy user"}), Some(&user)),
            (
                serde_json::json!({"options": {"Server Alive": "1"}}),
                Some(&options),
            ),
            (
                serde_json::json!({"options": {"LogLevel": ""}}),
                Some(&options),
            ),
            (
                serde_json::json!({"user": "deploy", "options": {"ProxyCommand": "nc %h %p"}}),
                None,
            ),
        ] {
            assert_eq!(add(ssh.clone()).await.as_ref(), refused, "{ssh}");
        }
        router.shutdown().await;
    }

    /// Both views use the root's startup facts even while the root can't answer.
    #[tokio::test]
    async fn targets_list_the_sealed_root_without_connecting() {
        use crate::{
            tests::{TestRuntime, bounded},
            tool::executor::ToolExecutor,
        };
        use skyhook_display::tool::policy::CapabilitySet;
        let runtime = TestRuntime::new().await;
        let root = crate::remote::tests::ShimFactory::new();
        let policy = std::sync::Arc::new(crate::tool::policy::AllowAll);
        let router = TargetRouter::connected(&runtime.jobs, root, policy);
        let mut facts = skyhook_worker::local::Local::new(runtime.root.path().into()).facts();
        facts.platform.os = Os::Windows;
        let mut builder = ToolRegistryBuilder::default();
        register(&mut builder, router.clone(), facts.platform.os).unwrap();
        let mut capabilities = CapabilitySet::default();
        capabilities.insert(Capability::Targets);
        let executor =
            ToolExecutor::new(builder.build(), runtime.jobs.clone(), router.clone(), facts)
                .with_capabilities(capabilities);
        let listing = executor.run_host(&runtime.agent, "targets", serde_json::json!({}));
        let listed = bounded(listing).await.unwrap();
        assert_eq!(
            listed.output.value,
            serde_json::json!({"windows":{"root":{}}})
        );
        let inspect = executor.run_host(
            &runtime.agent,
            "targets",
            serde_json::json!({"target":"root"}),
        );
        assert_eq!(
            bounded(inspect).await.unwrap().output.value,
            serde_json::json!({
                "name":"root", "type":"local", "os":"windows", "source":"builtin", "host":"localhost",
                "workspace":".", "auth":"local", "forward_agent":false
            })
        );
        router.shutdown().await;
    }

    #[tokio::test]
    async fn targets_group_destinations_by_os_and_inspect_one_at_a_time() {
        use crate::{
            target::tests::{daemon, definition, remote_mut, winrm},
            tests::TestRuntime,
            tool::policy::AllowAll,
        };
        use serde_json::json;
        use skyhook_config::target::Origin;
        use skyhook_display::tool::policy::CapabilitySet;

        let runtime = TestRuntime::new().await;
        let mut gateway = definition("gateway", ".", None);
        let mut database = definition("database", "/srv", Some("gateway"));
        for target in [&mut gateway, &mut database] {
            remote_mut(target).origin = Origin::Target("build".parse().unwrap());
        }
        let mut workstation = daemon("workstation", 1);
        workstation.os = Os::Windows;
        let targets = [
            definition("bastion", ".", None),
            definition("build", ".", Some("bastion")),
            gateway,
            database,
            workstation,
            winrm("reports", Some("database")),
        ];
        let router = TargetRouter::test(&runtime, targets, std::sync::Arc::new(AllowAll)).await;
        let mut builder = ToolRegistryBuilder::default();
        register(&mut builder, router.clone(), Os::Linux).unwrap();
        let executor = runtime
            .routed_executor(builder, router.clone())
            .with_capabilities(CapabilitySet::from_iter([Capability::Targets]));
        let call = async |args| {
            executor
                .run_host(&runtime.agent, "targets", args)
                .await
                .unwrap()
                .output
                .value
        };
        assert_eq!(
            call(json!({})).await,
            json!({
                "linux": {
                    "root": {}, "bastion": {}, "build": {"via":"bastion"},
                    "gateway": {"origin":"build"}, "database": {"origin":"build","via":"gateway"}
                },
                "windows": {"workstation": {"type":"daemon"}, "reports": {"origin":"database"}}
            })
        );
        assert_eq!(
            call(json!({"target":"database"})).await,
            json!({
                "name":"database", "type":"ssh", "os":"linux", "source":"config",
                "host":"database.example.com", "workspace":"/srv", "origin":"build", "via":"gateway",
                "auth":"agent", "forward_agent":false
            })
        );
        router.shutdown().await;
    }

    #[test]
    fn target_views_omit_absent_routing_and_hide_key_paths() {
        let view =
            |target: TargetDefinition| serde_json::to_value(TargetView::from(target)).unwrap();
        let mut build = crate::target::tests::definition("build", "/srv", Some("gateway"));
        *crate::target::tests::ssh_mut(&mut build) = serde_json::from_value(
            serde_json::json!({"key": "secret-key", "password": "secret-passphrase"}),
        )
        .unwrap();
        let keyed = view(build);
        assert!(!keyed.to_string().contains("secret"), "{keyed}");
        assert_eq!(keyed["auth"], "key");
        // WinRM shows its method and trust as SSH shows its method, without a CA path.
        let config = serde_json::json!({"host": "win", "transport": {"winrm": {
            "user": "alice@CORP", "password": "secret-password", "auth": "kerberos",
            "kdc": "dc.corp", "tls": {"ca": "~/secret-ca.pem"}, "port": 15986}}});
        let config = serde_json::from_value(config).unwrap();
        let win = TargetConfig::check(&config, "win".into(), Source::Session).unwrap();
        let view = view(win);
        assert!(!view.to_string().contains("secret"), "{view}");
        let shape = ["type", "user", "auth", "tls", "kdc", "port"].map(|field| &view[field]);
        assert_eq!(
            serde_json::json!(shape),
            serde_json::json!(["winrm", "alice@CORP", "kerberos", "ca", "dc.corp", 15986])
        );
    }

    #[test]
    fn add_requires_exec_for_options_and_passwords_read_on_the_origin() {
        let capabilities = |config: serde_json::Value| {
            let config = serde_json::from_value(config).unwrap();
            let permissions = add_permissions(&config).into_iter();
            permissions
                .map(|permission| permission.capability)
                .collect::<Vec<_>>()
        };
        let ssh = |ssh| serde_json::json!({"host": "h", "transport": {"ssh": ssh}});
        let winrm = |password| {
            serde_json::json!({"host": "h", "transport": {"winrm": {"user": "u",
                "password": password, "auth": "negotiate", "tls": "system"}}})
        };
        for (config, expected) in [
            (ssh(serde_json::json!({})), Vec::new()),
            (ssh(serde_json::json!({"password": "literal"})), Vec::new()),
            (
                ssh(serde_json::json!({"password": {"env": "P"}})),
                vec![Capability::Exec],
            ),
            (
                ssh(serde_json::json!({"key": "~/k", "password": {"file": "~/p"}})),
                vec![Capability::Exec],
            ),
            (
                ssh(serde_json::json!({"password": {"command": "pass show p"}})),
                vec![Capability::Exec],
            ),
            (
                ssh(serde_json::json!({"options": {"ServerAliveInterval": "15"}})),
                vec![Capability::Exec],
            ),
            (winrm(serde_json::json!("literal")), Vec::new()),
            (
                winrm(serde_json::json!({"env": "P"})),
                vec![Capability::Exec],
            ),
            (
                winrm(serde_json::json!({"file": "~/p"})),
                vec![Capability::Exec],
            ),
            (
                winrm(serde_json::json!({"command": ["pass", "p"]})),
                vec![Capability::Exec],
            ),
        ] {
            assert_eq!(capabilities(config), expected);
        }
    }

    /// Admission validates against this schema before serde runs.
    #[test]
    fn the_schema_takes_every_password_form_and_rejects_unknown_fields() {
        let schema = serde_json::to_value(schemars::schema_for!(TargetAddArgs)).unwrap();
        let valid = |ssh: serde_json::Value| {
            let arguments = serde_json::json!({"name":"db","host":"db","transport":{"ssh":ssh}});
            jsonschema::is_valid(&schema, &arguments)
        };
        for password in [
            serde_json::json!("pw"),
            serde_json::json!({"env": "P"}),
            serde_json::json!({"command": "pass show db"}),
            serde_json::json!({"command": ["pass", "show", "db"]}),
            serde_json::json!({"file": "~/pw"}),
        ] {
            assert!(
                valid(serde_json::json!({"password": password})),
                "{password}"
            );
        }
        let invalid =
            serde_json::json!({"name":"db","host":"db","transport":{"ssh":{}},"target":"root"});
        assert!(!jsonschema::is_valid(&schema, &invalid), "{schema}");
    }
}
