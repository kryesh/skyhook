//! Adapt the startup MCP catalog to the ordinary, policy-gated tool registry.

mod arguments;
mod naming;
mod result;

use super::manager::McpManager;
use crate::tool::catalog::{
    Admitted, Invocation, RegistryError, ResultDocs, ToolOptions, ToolPlacement,
};
use crate::{
    session::SessionStore,
    tool::{ToolContext, ToolRegistryBuilder},
};
use arguments::Arguments;
use naming::tool_names;
use result::map_result;
use serde_json::Value;
use skyhook_display::tool::policy::{Capability, ResourceId};
use std::sync::Arc;

/// Register valid discovered tools, reporting individual failures without losing
/// the rest of the catalog. The root and its children share the same manager, whose
/// servers their calls reach whichever target the caller works on.
pub fn register(
    builder: &mut ToolRegistryBuilder,
    manager: Arc<McpManager>,
    store: SessionStore,
) -> Vec<String> {
    let mut warnings = Vec::new();
    let generated_names = tool_names(manager.catalog(), |name| builder.contains_name(name));
    for (discovered, name) in manager.catalog().iter().zip(generated_names) {
        let server = discovered.server.as_str();
        let tool = &discovered.tool;
        let adapted = match Arguments::new(Value::Object((*tool.input_schema).clone())) {
            Ok(arguments) => arguments,
            Err(error) => {
                warnings.push(format!("MCP tool {server}/{} skipped: {error}", tool.name));
                continue;
            }
        };
        let options = ToolOptions::new(discovered.capabilities.clone())
            .requires(Capability::Mcp)
            .external_schema()
            .output_schema(result::SCHEMA.clone())
            .result_docs(ResultDocs::Described)
            .background()
            .placement(ToolPlacement::Host)
            .permission_resource(ResourceId::mcp(server, tool.name.as_ref()));
        let manager = manager.clone();
        let store = store.clone();
        let server = server.to_owned();
        let upstream_name = tool.name.to_string();
        let wrapped = adapted
            .wrapped
            .then_some("Pass the upstream tool input in arguments; bg controls the Skyhook job.");
        let description = [
            tool.description.as_deref().unwrap_or(""),
            wrapped.unwrap_or(""),
        ]
        .into_iter()
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
        let schema = adapted.schema.clone();
        if let Err(error) =
            builder.register_schema(name, description, schema, options, move |arguments, _| {
                let arguments = adapted.admit(arguments)?;
                let (manager, store) = (manager.clone(), store.clone());
                let (server, upstream_name) = (server.clone(), upstream_name.clone());
                let invocation = Invocation::new(move |context: ToolContext| async move {
                    let cancellation = context.cancellation_token();
                    let result = manager.call(&server, &upstream_name, arguments, cancellation);
                    map_result(result.await?, &store).await
                });
                Ok(Admitted::host(invocation))
            })
        {
            let error = match error {
                RegistryError::Schema(_) => "input schema cannot be registered".to_owned(),
                error => error.to_string(),
            };
            warnings.push(format!(
                "MCP tool {}/{} skipped: {error}",
                discovered.server, tool.name
            ));
        }
    }
    warnings
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tool::catalog::InvocationKind;
    use crate::{
        job::CancellationToken,
        tests::{RecordingPolicy, TestRuntime},
        tool::executor::ToolExecutor,
    };
    use serde_json::json;
    use skyhook_display::tool::policy::CapabilitySet;

    const FIXTURE: &str = r#"
import json, sys
for line in sys.stdin:
    req = json.loads(line)
    if 'id' not in req: continue
    method = req['method']
    if method == 'initialize':
        result = {'protocolVersion':req['params']['protocolVersion'],'capabilities':{'tools':{}},'serverInfo':{'name':'adapter-test','version':'1'}}
    elif method == 'tools/list':
        result = {'tools':[
          {'name':'native','description':'Echo the arguments.','inputSchema':{'type':'object','properties':{'count':{'type':'integer','minimum':1,'default':1},'title':{'type':'string'},'format':{'type':'string'},'$schema':{'type':'string'}},'required':['count'],'additionalProperties':False}},
          {'name':'open','inputSchema':{'type':'object'}},
          {'name':'invalid','inputSchema':{'type':'array'}}]}
    elif method == 'tools/call':
        arguments = req['params']['arguments']
        result = {'content':[{'type':'text','text':json.dumps(arguments)},{'type':'text','text':'plain'}], 'structuredContent':{'tool':req['params']['name'],'arguments':arguments},'isError':False}
    else: result = {}
    print(json.dumps({'jsonrpc':'2.0','id':req['id'],'result':result}), flush=True)
"#;

    fn without(capability: Capability) -> CapabilitySet {
        let mut capabilities = CapabilitySet::default();
        capabilities.remove(&capability);
        capabilities
    }

    #[tokio::test]
    async fn registration_dispatch_capabilities_and_permissions() {
        let runtime = TestRuntime::new().await;
        let config = crate::tests::decode(json!({
            "transport":"stdio", "start_command":["python3","-u","-c",FIXTURE],
            "capabilities":["read","exec"]
        }))
        .unwrap();
        let configs = std::collections::BTreeMap::from([("fixture".to_owned(), config)]);
        let defaults = CapabilitySet::default();
        let workspace = std::env::temp_dir();
        let cancellation = CancellationToken::new();
        let manager =
            crate::mcp::manager::tests::start(&configs, &defaults, &workspace, cancellation);
        let manager = Arc::new(manager.await);
        assert_eq!(manager.catalog().len(), 3, "{:?}", manager.warnings());
        assert_eq!(
            manager.catalog()[0].capabilities,
            [Capability::Read, Capability::Exec]
        );
        let mut builder = ToolRegistryBuilder::default();
        let warnings = register(&mut builder, manager.clone(), runtime.store.clone());
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].contains("invalid"));
        let registry = builder.build();
        let (native, open) = ("mcp_fixture_native", "mcp_fixture_open");
        for name in [native, open] {
            assert_eq!(registry.get(name).unwrap().placement(), ToolPlacement::Host);
        }
        for missing in [Capability::Exec, Capability::Mcp] {
            let tool = registry.get(native).unwrap();
            assert!(
                tool.spec(
                    &without(missing),
                    &Default::default(),
                    crate::tool::catalog::AgentLevel::Root
                )
                .is_err()
            );
        }
        let policy = RecordingPolicy::allowing();
        let (jobs, root) = (&runtime.jobs, runtime.root.path());
        let router = crate::target::TargetRouter::over(jobs, root, policy.clone());
        let executor = ToolExecutor::here(registry, jobs.clone(), router);
        let agent = || runtime.agent.clone();
        let arguments = |output: &Value| output["structuredContent"]["arguments"].clone();
        let native_input =
            json!({"count":2,"title":"user title","format":"user format","$schema":"user data"});
        let output = executor
            .execute(agent(), native, native_input.clone(), None)
            .await;
        let output = output.unwrap().output.value;
        assert_eq!(arguments(&output), native_input);
        // Text blocks holding JSON read as it, under a result schema the
        // protocol fixes and tool descriptions leave out.
        assert_eq!(
            output["content"],
            json!([{"type":"text","text":native_input},{"type":"text","text":"plain"}])
        );
        let surface = executor.surface_for_agent(&runtime.agent);
        let definitions = crate::tool::catalog::definitions(&surface);
        let definition = definitions.iter().find(|tool| tool.name == native).unwrap();
        assert_eq!(definition.description, "Echo the arguments.");
        let wrapped = json!({"bg":"upstream","target":"upstream"});
        let input = json!({ "arguments": wrapped });
        let output = executor.execute(agent(), open, input, None).await;
        assert_eq!(arguments(&output.unwrap().output.value), wrapped);
        let input = json!({"arguments":{"bg":"upstream"},"bg":true});
        let output = executor
            .execute_as(InvocationKind::Script, agent(), open, input, None)
            .await
            .unwrap();
        assert!(output.background);
        let envelope = runtime.jobs.wait(output.job, true).await.unwrap();
        assert_eq!(
            arguments(&envelope.output.unwrap()),
            json!({"bg":"upstream"})
        );
        for request in policy.requests.lock().unwrap().iter() {
            assert_eq!(request.permissions.len(), 2);
            assert!(request.permissions.iter().all(|permission| {
                ["native", "open"]
                    .into_iter()
                    .any(|tool| permission.resource == ResourceId::mcp("fixture", tool))
            }));
        }
        manager.shutdown().await;
    }
}
