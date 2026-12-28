//! Host-placed research tools, one per action on the session's research graph. A tool is
//! offered to the agents whose capabilities permit it, so the tools an agent holds are what
//! it may do.

mod query;
mod research;

use std::{fmt::Display, future::Future, sync::Arc};

use schemars::JsonSchema;
use serde::{Serialize, de::DeserializeOwned};
use skyhook::tool::catalog::{
    Admitted, Invocation, RegistryError, ResultDocs as Documented, ToolOptions, ToolPlacement,
    serialized,
};
use skyhook::tool::{ToolContext, ToolError, ToolRegistry, ToolRegistryBuilder};
use skyhook_display::tool::policy::{Capability, ResourceId};

use crate::store::Store;
use skyhook_display::identity::AgentId;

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
            .result::<O>()
            .result_docs(self.documented)
            .placement(ToolPlacement::Host)
            .permission_resource(ResourceId::Session {
                name: "security.run".to_owned(),
            });
        for capability in self.requires {
            options = options.requires(capability.clone());
        }
        let work = Arc::new(work);
        builder.register(self.name, self.description, options, move |input: I| {
            let work = work.clone();
            let invocation = Invocation::new(move |context: ToolContext| async move {
                let work =
                    Store::of_session(context.extension()).map(|store| work(store, context, input));
                serialized(work.map_err(ToolError::failed)?.await?)
            });
            Ok(Admitted::host(invocation))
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

    /// The input of [`Fixture::with_files`]'s tool.
    #[derive(serde::Deserialize, JsonSchema)]
    #[serde(deny_unknown_fields)]
    struct NoInput {}

    pub(crate) struct Fixture {
        /// Where the harness keeps its sessions, and works unless its root is served
        /// elsewhere.
        pub(crate) root: tempfile::TempDir,
        pub(crate) session: SessionHandle,
    }
    impl Fixture {
        pub(crate) async fn new(capabilities: CapabilitySet) -> Self {
            Self::built(
                capabilities,
                registry().unwrap(),
                crate::store::tests::harness,
            )
            .await
        }

        /// Get the root's files as a tool of the session is handed them, before any records
        /// the fixture writes in the journal's place.
        pub(crate) async fn with_files(
            capabilities: CapabilitySet,
            harness: impl FnOnce(&std::path::Path) -> skyhook::agent::HarnessConfig,
        ) -> (Self, skyhook::tool::RootFiles) {
            const ROOT_FILES: &str = "fixture_root_files";
            let files = Arc::new(std::sync::OnceLock::new());
            let mut tools = ToolRegistryBuilder::default();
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
            let fixture = Self::built(capabilities, tools.build(), harness).await;
            fixture
                .script(format!("await tool.{ROOT_FILES}({{}});"))
                .await;
            (fixture, files.get().expect("the tool ran").clone())
        }

        pub(crate) async fn built(
            capabilities: CapabilitySet,
            tools: ToolRegistry,
            harness: impl FnOnce(&std::path::Path) -> skyhook::agent::HarnessConfig,
        ) -> Self {
            let root = tempfile::tempdir().unwrap();
            let mut config = harness(root.path());
            crate::store::tests::rooted(&mut config, capabilities);
            config.policy = Arc::new(skyhook::tool::policy::AllowAll);
            config.tools = tools;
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
            Self { root, session }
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
        let surface = registry.surface_for_agent(capabilities, Default::default(), &agent);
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
        for spec in registry
            .surface_for_agent(&every, Default::default(), &agent)
            .specs()
        {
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
            (
                capabilities([coordinate]),
                &["answer", "revision", "startable"],
            ),
        ] {
            assert_eq!(offered(&granted), with(writes));
        }
        // Only the root mode schedules the run and answers its request, and only a mode the scheduler launches, whose instructions begin its work, can begin work.
        for (mode, preset) in crate::modes::tests::editions() {
            let granted: CapabilitySet = preset.capabilities.into();
            let tools = offered(&granted);
            let offers = |tool: &str| tools.iter().any(|name| name == tool);
            let root = mode == crate::modes::root();
            assert_eq!(offers("startable") && offers("answer"), root, "{mode}");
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

        let fixture = Fixture::built(researcher, registry, crate::store::tests::harness).await;
        let history = || fixture.success("research_history", json!({}));
        let before = history().await["items"].clone();
        let component = json!({"records":[{"kind":"component","title":"parser","body":"parses","in_scope":true}]});
        let mut unknown = component.clone();
        unknown["priority"] = json!("high");
        for (tool, call) in [
            ("research_upsert", unknown),
            ("research_node", json!({})),
            ("research_node", json!({"ids":[99]})),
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
        let absent = json!({"kind":"component","id":99,"title":"absent"});
        let half = json!({"records":[component["records"][0], absent]});
        let refused = fixture.call("research_upsert", half).await;
        let error = refused["error"].as_str().unwrap();
        assert!(
            error.contains("`/records/1`: no component with id 99"),
            "{error}"
        );
        assert_eq!(history().await["items"], before, "all records or none");
        // An edit names its node's kind: what the kind takes is admitted, and nothing else.
        let id = fixture.success("research_upsert", component).await[0].clone();
        let edit = json!({"kind":"component","id":id,"title":"request parser"});
        fixture
            .success("research_upsert", json!({"records":[edit]}))
            .await;
        let foreign = json!({"records":[edit, {"kind":"component","id":id,"scope":"code"}]});
        let refused = fixture.call("research_upsert", foreign).await;
        let error = refused["error"].as_str().unwrap();
        assert!(
            error.contains("`/records/1` failed: property `scope`"),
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
