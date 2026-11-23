//! Host-placed research tools, one per action on the session's research graph. A tool is
//! offered to the agents whose capabilities permit it, so the tools an agent holds are what
//! it may do.

mod query;
mod research;

use std::{fmt::Display, future::Future, sync::Arc};

use schemars::JsonSchema;
use serde::{Serialize, de::DeserializeOwned};
use skyhook::tool::catalog::{
    Admitted, Invocation, RegistryError, ToolOptions, ToolPlacement, serialized,
};
use skyhook::tool::{ToolContext, ToolError, ToolRegistry, ToolRegistryBuilder};
use skyhook_display::tool::policy::{Capability, ResourceId};
use skyhook_tools::schema::result_schema;

use crate::store::Store;
use skyhook_display::identity::AgentId;

/// Where a tool's description gives its result.
enum Documented {
    /// In the `Result:` line generated from its type.
    Generated,
    /// In its own words, where the generated type would outrun them.
    Described,
}

/// One research tool, offered to agents holding `requires`.
struct Tool<'a> {
    name: &'a str,
    description: &'a str,
    requires: &'a [Capability],
    documented: Documented,
}

impl Tool<'_> {
    /// Register the tool, whose `work` is handed the research of the session that calls
    /// it. Internal bookkeeping needs capability authority, not a second human approval:
    /// Read is the execution capability, and the session's run is the approval resource.
    fn register<I, O, W>(
        self,
        builder: &mut ToolRegistryBuilder,
        work: impl Fn(Store, ToolContext, I) -> W + Send + Sync + 'static,
    ) -> Result<(), RegistryError>
    where
        I: DeserializeOwned + JsonSchema + Send + 'static,
        O: Serialize + JsonSchema + Send + 'static,
        W: Future<Output = Result<O, ToolError>> + Send + 'static,
    {
        let mut options = ToolOptions::new(vec![Capability::Read])
            .placement(ToolPlacement::Host)
            .permission_resource(ResourceId::Session {
                name: "security.run".to_owned(),
            });
        for capability in self.requires {
            options = options.requires(capability.clone());
        }
        let described = matches!(self.documented, Documented::Described);
        if !described {
            options = options.result::<O>();
        }
        let work = Arc::new(work);
        builder.register(self.name, self.description, options, move |input: I| {
            let work = work.clone();
            let invocation = Invocation::new(move |context: ToolContext| async move {
                let work =
                    Store::of_session(context.extension()).map(|store| work(store, context, input));
                serialized(work.map_err(ToolError::failed)?.await?)
            });
            let admitted = Admitted::host(invocation);
            Ok(match described {
                true => admitted.with_result_schema(result_schema::<O>()),
                false => admitted,
            })
        })?;
        Ok(())
    }

    /// A tool that only reads: its work runs on a reader beside the writer.
    fn reads<I, O, E>(
        self,
        builder: &mut ToolRegistryBuilder,
        work: impl Fn(&Store, I) -> Result<O, E> + Send + Sync + 'static,
    ) -> Result<(), RegistryError>
    where
        I: DeserializeOwned + JsonSchema + Send + 'static,
        O: Serialize + JsonSchema + Send + 'static,
        E: Display,
    {
        let work = Arc::new(work);
        self.register(builder, move |store, _, input| {
            let (reader, work) = (store.clone(), work.clone());
            async move {
                let read = move || work(&reader, input).map_err(ToolError::failed);
                store.reading(read).await
            }
        })
    }

    /// A tool whose work is its transactions, in the writer's turn.
    fn writes<I, O, E>(
        self,
        builder: &mut ToolRegistryBuilder,
        work: impl Fn(&Store, &AgentId, I) -> Result<O, E> + Send + Sync + 'static,
    ) -> Result<(), RegistryError>
    where
        I: DeserializeOwned + JsonSchema + Send + 'static,
        O: Serialize + JsonSchema + Send + 'static,
        E: Display,
    {
        let work = Arc::new(work);
        self.register(builder, move |store, context, input| {
            let (writer, work) = (store.clone(), work.clone());
            async move {
                let write =
                    move || work(&writer, context.agent(), input).map_err(ToolError::failed);
                store.writing(write).await
            }
        })
    }
}

/// The research tools, which act on the tables of the session that calls them.
pub(crate) fn registry() -> Result<ToolRegistry, RegistryError> {
    let mut builder = ToolRegistryBuilder::default();
    research::register(&mut builder)?;
    query::register(&mut builder)?;
    Ok(builder.build())
}

#[cfg(test)]
pub(crate) mod tests {
    use std::{future::Future, sync::Arc, time::Duration};

    use serde_json::{Value, json};
    use skyhook::agent::SessionHandle;
    use skyhook_display::identity::SessionId;
    use skyhook_display::tool::policy::CapabilitySet;

    use super::*;
    use crate::{
        capabilities::SecurityCapability,
        store::{Error, RunOptions, StatusChange},
    };

    pub(crate) async fn bounded<T>(future: impl Future<Output = T>) -> T {
        tokio::time::timeout(Duration::from_secs(30), future)
            .await
            .expect("test deadline")
    }

    /// Serves a session's root in a directory with this process's own worker, as a
    /// host's connector hands one over, with a cache directory of its own; its serving
    /// ends with its connection. What the root is asked passes its tap.
    struct Served {
        directory: std::path::PathBuf,
        cache: tempfile::TempDir,
        tap: Arc<Tap>,
    }

    /// Lists the operations a served root is asked for, and can hold the next removal.
    #[derive(Default)]
    pub(crate) struct Tap {
        asked: std::sync::Mutex<Vec<String>>,
        holding: std::sync::Mutex<Option<tokio::sync::oneshot::Receiver<()>>>,
        held: tokio::sync::Notify,
    }

    impl Tap {
        /// The operations asked for since last asked, each as its wire variant names it.
        pub(crate) fn asked(&self) -> Vec<String> {
            std::mem::take(&mut *self.asked.lock().unwrap())
        }

        /// Keep the next removal, and all asked after it, from the root until the sender
        /// returned is sent to or dropped.
        pub(crate) fn hold_removal(&self) -> tokio::sync::oneshot::Sender<()> {
            let (release, released) = tokio::sync::oneshot::channel();
            *self.holding.lock().unwrap() = Some(released);
            release
        }

        /// Once a removal is held.
        pub(crate) async fn removal_held(&self) {
            bounded(self.held.notified()).await;
        }

        /// Pass `sent`'s frames on to `forwarded`, noting each call, holding as asked.
        async fn pass(
            &self,
            mut sent: impl tokio::io::AsyncRead + Unpin,
            mut forwarded: impl tokio::io::AsyncWrite + Unpin,
        ) {
            use skyhook_worker::protocol::{Calls, ClientFrame, FrameReader, write_frame};
            use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
            // The client's version precedes its frames.
            let Ok(version) = sent.read_u32().await else {
                return;
            };
            if forwarded.write_u32(version).await.is_err() {
                return;
            }
            let mut sent = FrameReader::new(sent, Calls::Peer);
            type Frame = ClientFrame<skyhook_root::Operations>;
            while let Ok(Some(frame)) = sent.next::<Frame>().await {
                if let ClientFrame::Call { op, .. } = &frame
                    && let Ok(Value::Object(op)) = serde_json::to_value(op)
                {
                    let removal = op.contains_key("Remove");
                    self.asked.lock().unwrap().extend(op.keys().cloned());
                    let holding = removal.then(|| self.holding.lock().unwrap().take());
                    if let Some(released) = holding.flatten() {
                        self.held.notify_one();
                        let _ = released.await;
                    }
                }
                if write_frame(&mut forwarded, &frame).await.is_err() {
                    return;
                }
            }
        }
    }

    impl skyhook::remote::RootConnector for Served {
        fn connect(
            &self,
        ) -> futures_util::future::BoxFuture<
            '_,
            Result<skyhook::remote::Lent, skyhook::remote::ConnectorError>,
        > {
            let settings = skyhook_worker::target::Settings {
                authorization_root: self.directory.to_str().unwrap().to_owned(),
            };
            let (client, tapped) = tokio::io::duplex(64 * 1024);
            let (near, worker) = tokio::io::duplex(64 * 1024);
            let (input, output) = tokio::io::split(worker);
            let cache = Some(self.cache.path().to_owned());
            let root = |local: skyhook_worker::local::Local| {
                skyhook_root::Root::from(local.caching_in(cache))
            };
            let serve = skyhook_worker::protocol::serve::serve::<skyhook_root::Operations>;
            tokio::spawn(serve(input, output, settings, root));
            let ((sent, mut answers), (mut answered, forwarded)) =
                (tokio::io::split(tapped), tokio::io::split(near));
            let tap = self.tap.clone();
            tokio::spawn(async move { tap.pass(sent, forwarded).await });
            tokio::spawn(async move { tokio::io::copy(&mut answered, &mut answers).await });
            let (output, input) = tokio::io::split(client);
            Box::pin(std::future::ready(Ok(
                skyhook_worker::origin::transport::Transport {
                    input: Box::new(input),
                    output: Box::new(output),
                    owner: Box::new(()),
                }
                .into(),
            )))
        }
    }

    /// The input of [`ROOT_FILES`].
    #[derive(serde::Deserialize, JsonSchema)]
    #[serde(deny_unknown_fields)]
    struct NoInput {}

    /// A tool that keeps the files of its session's root for the fixture, as every tool of
    /// the session is handed them.
    const ROOT_FILES: &str = "fixture_root_files";

    pub(crate) struct Fixture {
        /// Where the harness keeps its sessions, and works unless its root is served
        /// elsewhere.
        pub(crate) root: tempfile::TempDir,
        pub(crate) session: SessionHandle,
        files: Arc<std::sync::OnceLock<skyhook::tool::RootFiles>>,
    }
    impl Fixture {
        pub(crate) async fn new(capabilities: CapabilitySet) -> Self {
            Self::built(capabilities, crate::store::tests::harness).await
        }

        /// A session whose root a connector serves from `directory`, through `tap`.
        pub(crate) async fn served(
            capabilities: CapabilitySet,
            directory: &std::path::Path,
            tap: Arc<Tap>,
        ) -> Self {
            let served = Served {
                directory: directory.to_owned(),
                cache: tempfile::tempdir().unwrap(),
                tap,
            };
            let root = skyhook::agent::Root::Remote(Arc::new(served));
            let harness = |sessions: &std::path::Path| {
                let provider = Arc::new(crate::store::tests::NoRequests);
                crate::store::tests::harness_rooted(root, sessions, provider)
            };
            Self::built(capabilities, harness).await
        }

        pub(crate) async fn built(
            capabilities: CapabilitySet,
            harness: impl FnOnce(&std::path::Path) -> skyhook::agent::HarnessConfig,
        ) -> Self {
            let root = tempfile::tempdir().unwrap();
            let files = Arc::new(std::sync::OnceLock::new());
            let mut tools = ToolRegistryBuilder::default();
            tools.extend(&registry().unwrap()).unwrap();
            let kept = files.clone();
            let options = ToolOptions::new(vec![Capability::Read]).placement(ToolPlacement::Host);
            let keep = move |NoInput {}| {
                let kept = kept.clone();
                Ok(Admitted::host(Invocation::new(move |context| async move {
                    let _ = kept.set(context.root()?.clone());
                    serialized(())
                })))
            };
            let options = options.result::<()>();
            (tools.register(ROOT_FILES, "Keep the root's files", options, keep)).unwrap();
            let mut config = harness(root.path());
            crate::store::tests::rooted(&mut config, capabilities);
            config.policy = Arc::new(skyhook::tool::policy::AllowAll);
            config.tools = tools.build();
            let harness = skyhook::agent::Harness::new(config).await.unwrap();
            let session = harness
                .new_session(SessionId::generate().unwrap())
                .await
                .unwrap();
            let store = Store::of(session.store().extension().unwrap());
            let workable = crate::store::tests::workable();
            tokio::task::spawn_blocking(move || {
                store.open_run(Some(RunOptions::default()), &workable)
            })
            .await
            .unwrap()
            .unwrap();
            Self {
                root,
                session,
                files,
            }
        }

        /// The files of the session's root, as one of its tools is handed them. The call
        /// is journaled, so it comes before any record a fixture writes in the journal's
        /// place.
        pub(crate) async fn files(&self) -> skyhook::tool::RootFiles {
            self.script(format!("await tool.{ROOT_FILES}({{}});")).await;
            self.files.get().expect("the tool ran").clone()
        }

        pub(crate) async fn script(&self, source: impl Into<String>) -> Value {
            bounded(self.session.run_script(source))
                .await
                .unwrap()
                .value["value"]
                .clone()
        }

        pub(crate) async fn call(&self, name: &str, action: Value) -> Value {
            self.script(format!("return await tool.{name}({action});"))
                .await
        }

        pub(crate) async fn success(&self, name: &str, action: Value) -> Value {
            let response = self.call(name, action).await;
            assert_ne!(response["state"], "failed", "{response}");
            assert!(response["error"].is_null(), "{response}");
            response["result"].clone()
        }

        pub(crate) async fn close(self) {
            bounded(self.session.shutdown()).await.unwrap();
        }
    }

    /// The research tools surfaced to an agent holding `capabilities`, without their prefix,
    /// sorted.
    pub(crate) fn offered(registry: &ToolRegistry, capabilities: &CapabilitySet) -> Vec<String> {
        let agent = AgentId::root(skyhook_display::identity::SessionId::from_bytes([0; 16]));
        let surface = registry.surface_for_agent(capabilities, &agent);
        let names = surface.specs().map(|spec| spec.name.as_str());
        let mut names: Vec<_> = (names.filter_map(|name| name.strip_prefix("research_")))
            .map(str::to_owned)
            .collect();
        names.sort();
        names
    }

    pub(crate) fn capabilities(extra: impl IntoIterator<Item = Capability>) -> CapabilitySet {
        [Capability::Read].into_iter().chain(extra).collect()
    }

    /// Each capability admits its tools at the surface, and the executor refuses a field a
    /// tool does not define at any depth before the call reaches the store, so a misspelt or
    /// renamed field is an error rather than silently dropped, a missing one, and a status
    /// its node's kind does not take.
    #[tokio::test]
    async fn tools_follow_capabilities_at_the_surface_and_the_executor() {
        use SecurityCapability::{Coordinate, Research, Scheduled, Test, Verdict};
        let [research, verdict, test, scheduled, coordinate] =
            [Research, Verdict, Test, Scheduled, Coordinate].map(SecurityCapability::capability);
        let registry = registry().unwrap();
        // A schema compiles at its tool's first call: every tool's does.
        let every = SecurityCapability::ALL.map(SecurityCapability::capability);
        let every = capabilities(every.into_iter().chain([Capability::Write]));
        let agent = AgentId::root(skyhook_display::identity::SessionId::from_bytes([0; 16]));
        for spec in registry.surface_for_agent(&every, &agent).specs() {
            let admitted = spec.admit(skyhook::tool::catalog::InvocationKind::Script, json!({}));
            let error = admitted.err().map(|error| error.to_string());
            assert!(
                !error.unwrap_or_default().contains("does not compile"),
                "{}",
                spec.name
            );
        }
        let researcher = capabilities([research.clone()]);
        let offered = |granted: &CapabilitySet| offered(&registry, granted);
        let reads = ["history", "list", "node", "search", "synthesis", "task"];
        let with = |extra: &[&str]| {
            let mut names: Vec<_> = reads.iter().chain(extra).map(|n| n.to_string()).collect();
            names.sort();
            names
        };
        for (granted, writes) in [
            (capabilities([]), &[][..]),
            (capabilities([verdict.clone()]), &[]),
            (
                capabilities([verdict.clone(), Capability::Write]),
                &["report"],
            ),
            (capabilities([test.clone()]), &["test"]),
            (capabilities([scheduled]), &["begin"]),
            (capabilities([coordinate]), &["generate", "startable"]),
        ] {
            assert_eq!(offered(&granted), with(writes));
        }
        // Only the root mode schedules the run and writes its reports out, and only a mode
        // the scheduler launches, whose instructions begin its work, can begin work.
        for (mode, preset) in crate::modes::tests::editions() {
            let granted: CapabilitySet = preset.capabilities.into();
            let offers = |tool: &str| offered(&granted).iter().any(|name| name == tool);
            let root = mode == crate::modes::root();
            assert_eq!(offers("startable"), root, "{mode}");
            assert_eq!(offers("generate"), root, "{mode}");
            let begins = (preset.instructions.unwrap().as_str()).contains("`research_begin`");
            assert_eq!(offers("begin"), root || begins, "{mode}");
        }
        // A validator decides verdicts; a tester records what it observes, but never decides
        // verdicts.
        for (granted, with, without) in [
            (
                &researcher,
                &["upsert", "assess"][..],
                &["verdict", "test"][..],
            ),
            (
                &capabilities([research.clone(), verdict]),
                &["upsert", "verdict"],
                &["test"],
            ),
            (
                &capabilities([research, test]),
                &["evidence", "test"],
                &["verdict", "begin"],
            ),
        ] {
            let tools = offered(granted);
            assert!(
                with.iter().all(|a| tools.iter().any(|b| b == a))
                    && !without.iter().any(|a| tools.iter().any(|b| b == a)),
                "{tools:?}"
            );
        }

        let fixture = Fixture::new(researcher).await;
        let history = || fixture.success("research_history", json!({}));
        let before = history().await["items"].clone();
        let component =
            json!({"record":{"kind":"component","title":"parser","body":"parses","input":false}});
        let mut unknown = component.clone();
        unknown["priority"] = json!("high");
        for (tool, call) in [
            ("research_upsert", unknown),
            ("research_node", json!({})),
            ("research_synthesis", json!({"page":{}})),
            (
                "research_set_status",
                json!({"record":{"kind":"premise","id":1,"status":"swept"},"note":"n"}),
            ),
            (
                "research_list",
                json!({"record":{"kind":"flaw","status":"holds"}}),
            ),
        ] {
            let refused = fixture.call(tool, call.clone()).await;
            assert_eq!(refused["state"], "failed", "{call}: {refused}");
        }
        assert_eq!(
            history().await["items"],
            before,
            "refused calls must not write audit records"
        );
        // An edit names its node's kind: what the kind takes is admitted, and nothing else.
        let id = fixture.success("research_upsert", component).await;
        let edit = json!({"record":{"kind":"component","id":id,"title":"request parser"}});
        fixture.success("research_upsert", edit).await;
        let foreign = json!({"record":{"kind":"component","id":id,"scope":"code"}});
        let refused = fixture.call("research_upsert", foreign).await;
        let error = refused["error"].as_str().unwrap();
        assert!(
            error.contains("`/record` failed: property `scope`"),
            "{error}"
        );
        // A check names at least one premise it rests on, missing and empty alike: the schema
        // refuses it, and the record read without it says what to name.
        let mut record = json!({"kind":"state","id":1,"status":"checked"});
        for (rests_on, refusal) in [
            (None, "`/record` failed: missing required field `rests_on`"),
            (
                Some(json!([])),
                "`/record/rests_on` failed: minimum items 1",
            ),
        ] {
            if let Some(rests_on) = rests_on {
                record["rests_on"] = rests_on;
            }
            let unrested = json!({"record":record,"note":"n"});
            let refused = fixture.call("research_set_status", unrested).await;
            let error = refused["error"].as_str().unwrap();
            assert!(error.contains(refusal), "{error}");
            let read = serde_json::from_value::<StatusChange>(record.clone());
            let error = read.unwrap_err().to_string();
            assert!(error.contains(&Error::Unrested.to_string()), "{error}");
        }
        fixture.close().await;
    }
}
