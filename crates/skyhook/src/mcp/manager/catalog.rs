//! Bounded startup-only tool discovery, including pagination and capability negotiation.
use super::super::transport::Client;
use super::StartupError;
use rmcp::model::{PaginatedRequestParams, Tool};
use std::collections::HashSet;

const MAX_TOOLS: usize = 1024;
const MAX_TOOL_BYTES: usize = 256 * 1024;
const MAX_CATALOG_BYTES: usize = 8 * 1024 * 1024;
/// A broken server must not exhaust memory by generating endless cursors.
const MAX_PAGES: usize = 1000;
const MAX_CURSOR_BYTES: usize = 4096;

/// A discovery bound a server's catalog broke.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum DiscoveryLimit {
    #[error("tool catalog exceeds size limit")]
    CatalogSize,
    #[error("duplicate tool name in discovery")]
    DuplicateName,
    #[error("tools/list cursor exceeds size limit")]
    CursorSize,
    #[error("repeated tools/list cursor")]
    RepeatedCursor,
    #[error("tools/list pagination limit exceeded")]
    Pages,
}

// Count encoded bytes without allocating another copy of a potentially large
// schema/result. These post-parse bounds complement the raw transport bound.
pub(super) fn bounded_json_size(value: &impl serde::Serialize, limit: usize) -> Option<usize> {
    let mut counter = skyhook_base::limits::ByteCount { bytes: 0, limit };
    serde_json::to_writer(&mut counter, value).ok()?;
    Some(counter.bytes)
}

#[derive(Debug, Default)]
pub(super) struct Discovery {
    pub(super) tools: Vec<Tool>,
    pub(super) oversized: Vec<String>,
}

pub(super) async fn discover(client: &Client) -> Result<Discovery, StartupError> {
    // A resources/prompts-only server must not receive unsupported tools/list.
    if client
        .peer_info()
        .is_none_or(|info| info.capabilities.tools.is_none())
    {
        return Ok(Discovery::default());
    }
    let mut discovery = Discovery::default();
    let mut remaining = MAX_CATALOG_BYTES;
    let mut names = HashSet::new();
    let mut cursors = HashSet::new();
    let mut params = None;
    for _ in 0..MAX_PAGES {
        let page = client
            .list_tools(params)
            .await
            .map_err(|error| StartupError::Discovery(super::request_error(error)))?;
        for tool in page.tools {
            // Skipped entries still count against the whole catalog, across pages.
            if names.len() >= MAX_TOOLS {
                return Err(DiscoveryLimit::CatalogSize.into());
            }
            let size = bounded_json_size(&tool, remaining).ok_or(DiscoveryLimit::CatalogSize)?;
            remaining -= size;
            if !names.insert(tool.name.to_string()) {
                return Err(DiscoveryLimit::DuplicateName.into());
            }
            if size > MAX_TOOL_BYTES {
                discovery.oversized.push(tool.name.into_owned());
            } else {
                discovery.tools.push(tool);
            }
        }
        let Some(next) = page.next_cursor else {
            return Ok(discovery);
        };
        if next.len() > MAX_CURSOR_BYTES {
            return Err(DiscoveryLimit::CursorSize.into());
        }
        if !cursors.insert(next.clone()) {
            return Err(DiscoveryLimit::RepeatedCursor.into());
        }
        params = Some(PaginatedRequestParams::default().with_cursor(Some(next)));
    }
    Err(DiscoveryLimit::Pages.into())
}

#[cfg(test)]
mod tests {
    use super::super::McpError;
    use super::super::tests::assert_process_reaped;
    use super::super::tests::{Fixture, failure, shutdown, start};
    use super::*;
    use crate::tests::bounded;
    use rmcp::ServiceExt;
    use rmcp::model::{
        ClientJsonRpcMessage, ClientRequest, ErrorData, InitializeResult, JsonObject,
        ListToolsResult, ServerCapabilities, ServerJsonRpcMessage, ServerResult,
    };
    use serde_json::json;
    use std::assert_matches;

    /// Pass the catalog as messages: discovery measures the serialized tools
    /// itself, without a second encoding and parsing of the full catalog here.
    async fn discovered(
        tools: bool,
        listed: Result<Vec<Tool>, ErrorData>,
    ) -> Result<Discovery, StartupError> {
        let mut capabilities = ServerCapabilities::default();
        if tools {
            capabilities.tools = Some(Default::default());
        } else {
            capabilities.resources = Some(Default::default());
        }
        let mut listed = Some(
            listed
                .map(ListToolsResult::with_all_items)
                .map(ServerResult::ListToolsResult),
        );
        let (send, mut receive) = tokio::sync::mpsc::unbounded_channel();
        let requests =
            futures_util::sink::unfold(send, move |send, message: ClientJsonRpcMessage| {
                if let Some((request, id)) = message.into_request() {
                    let result = match request {
                        ClientRequest::InitializeRequest(init) => {
                            let info = InitializeResult::new(capabilities.clone())
                                .with_protocol_version(init.params.protocol_version);
                            Ok(ServerResult::InitializeResult(info))
                        }
                        ClientRequest::ListToolsRequest(_) => listed.take().unwrap(),
                        _ => panic!("unexpected request: {request:?}"),
                    };
                    let reply = match result {
                        Ok(result) => ServerJsonRpcMessage::response(result, id),
                        Err(error) => ServerJsonRpcMessage::error(error, Some(id)),
                    };
                    send.send(reply).unwrap();
                }
                std::future::ready(Ok::<_, !>(send))
            });
        let replies = futures_util::stream::poll_fn(move |cx| receive.poll_recv(cx));
        let transport = rmcp::transport::sink_stream::SinkStreamTransport::new(requests, replies);
        let client = bounded(().serve(transport)).await.unwrap();
        bounded(discover(&client)).await
    }

    #[tokio::test]
    async fn discovery_limits_skip_and_reap_unusable_servers() {
        let tool = |name: String| Tool::new(name, "", JsonObject::new());
        // An oversized entry still consumes both count and byte budgets.
        let mut many: Vec<_> = (0..=MAX_TOOLS)
            .map(|index| tool(format!("tool_{index}")))
            .collect();
        many[0].description = Some("x".repeat(MAX_TOOL_BYTES).into());
        let mut large = vec![tool("one".into()), tool("two".into())];
        for entry in &mut large {
            entry.description = Some("x".repeat(MAX_CATALOG_BYTES / 2).into());
        }
        for (listed, limit) in [
            (large, DiscoveryLimit::CatalogSize),
            (many, DiscoveryLimit::CatalogSize),
            (vec![tool("same".into()); 2], DiscoveryLimit::DuplicateName),
        ] {
            let result = discovered(true, Ok(listed)).await;
            assert_matches!(result, Err(StartupError::Limit(found)) if found == limit);
        }
        // A failed tools/list also rejects the server, retaining discovery context.
        let error = ErrorData::invalid_params("fixture discovery error", None);
        let result = discovered(true, Err(error)).await;
        assert_matches!(
            result,
            Err(StartupError::Discovery(McpError::JsonRpc(-32602))),
            "{result:?}"
        );
        // A server rejected at discovery is skipped and its process reaped.
        let fixture = Fixture::new();
        let mut config = fixture.config();
        let repeated = "repeated_cursor";
        config["env"]["MCP_TEST_DISCOVERY"] = repeated.into();
        let configs = [(
            repeated.to_owned(),
            crate::mcp::manager::tests::server(config),
        )]
        .into();
        let (capabilities, workspace) = (Default::default(), std::env::temp_dir());
        let manager = start(&configs, &capabilities, &workspace, Default::default()).await;
        assert!(manager.catalog().is_empty());
        let limit = DiscoveryLimit::RepeatedCursor;
        assert_matches!(*failure(&manager, repeated), StartupError::Limit(l) if l == limit);
        assert_process_reaped(fixture.pid()).await;
        shutdown(&manager).await;
    }

    #[test]
    fn bounded_serialization_counts_without_unbounded_output_copy() {
        assert_eq!(bounded_json_size(&json!({"a": "b"}), 9), Some(9));
        assert_eq!(bounded_json_size(&json!({"a": "b"}), 8), None);
    }

    #[tokio::test]
    async fn resources_only_server_gets_no_tools_requests() {
        let error = ErrorData::invalid_params("unexpected tools/list", None);
        assert!(
            discovered(false, Err(error))
                .await
                .unwrap()
                .tools
                .is_empty()
        );
    }
}
