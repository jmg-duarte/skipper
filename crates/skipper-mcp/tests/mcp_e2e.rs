use rmcp::model::{CallToolRequestParams, CallToolResult};
use rmcp::{ClientHandler, ServiceExt};
use skipper_mcp::SkipperServer;
use skipper_store::{Edge, Node, Store};
use tempfile::tempdir;

/// Assert success: `is_error` flag is unset/false **and** the text payload
/// doesn't impersonate one of our `Err("…")` strings (which all start with
/// the failing operation name and a colon). Catches handlers that
/// accidentally return success while emitting an error-shaped body.
fn assert_success(result: &CallToolResult) -> &str {
    assert!(
        !result.is_error.unwrap_or(false),
        "tool reported is_error: {:?}",
        result.content
    );
    let text = result.content[0].as_text().unwrap().text.as_str();
    assert!(
        !text.starts_with("error:")
            && !text.contains(" failed:")
            && !text.contains("not found:"),
        "text body looks like an error message: {text:?}"
    );
    text
}

fn make_test_store() -> (tempfile::TempDir, Store) {
    let dir = tempdir().unwrap();
    let store = Store::open_or_init(&dir.path().join("test.db")).unwrap();

    store
        .upsert_node(&Node {
            symbol: "test_crate::foo".to_owned(),
            kind: 17,
            name: "foo".to_owned(),
            file: "src/lib.rs".to_owned(),
            start_line: 0,
            start_col: 0,
            end_line: 4,
            end_col: 1,
            signature: Some("pub fn foo()".to_owned()),
            documentation: Some("Does foo.".to_owned()),
            indexer: "test".to_owned(),
        })
        .unwrap();

    store
        .upsert_node(&Node {
            symbol: "test_crate::bar".to_owned(),
            kind: 17,
            name: "bar".to_owned(),
            file: "src/lib.rs".to_owned(),
            start_line: 6,
            start_col: 0,
            end_line: 9,
            end_col: 1,
            signature: None,
            documentation: None,
            indexer: "test".to_owned(),
        })
        .unwrap();

    store
        .upsert_edge(&Edge {
            src: "test_crate::bar".to_owned(),
            dst: "test_crate::foo".to_owned(),
            kind: 0,
            file: Some("src/lib.rs".to_owned()),
            line: Some(7),
        })
        .unwrap();

    (dir, store)
}

async fn make_client(
    store: Store,
) -> rmcp::service::RunningService<rmcp::RoleClient, impl ClientHandler> {
    let server = SkipperServer::new(store);
    let (server_transport, client_transport) = tokio::io::duplex(65536);
    tokio::spawn(async move {
        if let Ok(svc) = server.serve(server_transport).await {
            let _ = svc.waiting().await;
        }
    });
    ().serve(client_transport).await.unwrap()
}

#[tokio::test]
async fn tools_list_returns_all_tools() {
    let (_dir, store) = make_test_store();
    let client = make_client(store).await;
    let result = client.peer().list_tools(Default::default()).await.unwrap();
    let names: Vec<_> = result.tools.iter().map(|t| t.name.as_ref()).collect();
    for expected in [
        "skipper_search",
        "skipper_node",
        "skipper_callers",
        "skipper_callees",
        "skipper_index_info",
        "skipper_impact",
        "skipper_context",
    ] {
        assert!(
            names.contains(&expected),
            "missing tool {expected}; got {names:?}"
        );
    }
    assert_eq!(result.tools.len(), 7, "got {names:?}");
}

#[tokio::test]
async fn skipper_index_info_returns_counts() {
    let (_dir, store) = make_test_store();
    let client = make_client(store).await;
    let result = client
        .peer()
        .call_tool(CallToolRequestParams::new("skipper_index_info"))
        .await
        .unwrap();
    assert!(!result.is_error.unwrap_or(false));
    let structured = result.structured_content.as_ref().unwrap();
    assert_eq!(structured["nodes"], 2);
    assert_eq!(structured["edges"], 1);
}

#[tokio::test]
async fn skipper_search_finds_symbol() {
    let (_dir, store) = make_test_store();
    let client = make_client(store).await;
    let args = serde_json::json!({"query": "foo"});
    let result = client
        .peer()
        .call_tool(
            CallToolRequestParams::new("skipper_search")
                .with_arguments(args.as_object().unwrap().clone()),
        )
        .await
        .unwrap();
    let text = assert_success(&result);
    assert!(text.contains("test_crate::foo"), "got: {text:?}");
}

#[tokio::test]
async fn skipper_node_returns_details() {
    let (_dir, store) = make_test_store();
    let client = make_client(store).await;
    let args = serde_json::json!({"symbol": "test_crate::foo"});
    let result = client
        .peer()
        .call_tool(
            CallToolRequestParams::new("skipper_node")
                .with_arguments(args.as_object().unwrap().clone()),
        )
        .await
        .unwrap();
    let text = assert_success(&result);
    assert!(text.contains("test_crate::foo"));
    assert!(text.contains("pub fn foo()"));
}

#[tokio::test]
async fn skipper_callers_finds_edge() {
    let (_dir, store) = make_test_store();
    let client = make_client(store).await;
    let args = serde_json::json!({"symbol": "test_crate::foo", "depth": 2});
    let result = client
        .peer()
        .call_tool(
            CallToolRequestParams::new("skipper_callers")
                .with_arguments(args.as_object().unwrap().clone()),
        )
        .await
        .unwrap();
    let text = assert_success(&result);
    assert!(text.contains("test_crate::bar"), "got: {text:?}");
}

#[tokio::test]
async fn skipper_callees_finds_edge() {
    let (_dir, store) = make_test_store();
    let client = make_client(store).await;
    let args = serde_json::json!({"symbol": "test_crate::bar", "depth": 2});
    let result = client
        .peer()
        .call_tool(
            CallToolRequestParams::new("skipper_callees")
                .with_arguments(args.as_object().unwrap().clone()),
        )
        .await
        .unwrap();
    let text = assert_success(&result);
    assert!(text.contains("test_crate::foo"), "got: {text:?}");
}

#[tokio::test]
async fn skipper_impact_returns_callers_set() {
    let (_dir, store) = make_test_store();
    let client = make_client(store).await;
    let args = serde_json::json!({"symbol": "test_crate::foo", "depth": 2});
    let result = client
        .peer()
        .call_tool(
            CallToolRequestParams::new("skipper_impact")
                .with_arguments(args.as_object().unwrap().clone()),
        )
        .await
        .unwrap();
    assert!(!result.is_error.unwrap_or(false));
    // bar calls foo; impact(foo) must include bar with its file:line hydrated.
    let structured = result.structured_content.as_ref().unwrap();
    let rows = structured["impacted"].as_array().unwrap();
    let bar = rows
        .iter()
        .find(|r| r["symbol"] == "test_crate::bar")
        .unwrap_or_else(|| panic!("test_crate::bar missing in {structured}"));
    assert_eq!(bar["file"], "src/lib.rs");
}

#[tokio::test]
async fn skipper_context_returns_markdown() {
    let (_dir, store) = make_test_store();
    let client = make_client(store).await;
    let args = serde_json::json!({"task": "foo", "max_nodes": 5});
    let result = client
        .peer()
        .call_tool(
            CallToolRequestParams::new("skipper_context")
                .with_arguments(args.as_object().unwrap().clone()),
        )
        .await
        .unwrap();
    let text = assert_success(&result);
    assert!(text.contains("# Context for"), "got: {text:?}");
    assert!(text.contains("test_crate::foo"), "got: {text:?}");
    // Workspace root isn't set in the test store, so snippets are omitted —
    // but the summary block + symbol entries must still render.
    assert!(text.contains("authoritative"));
}

// -- Negative-path coverage --------------------------------------------------

#[tokio::test]
async fn skipper_node_symbol_not_found_returns_ok_null() {
    // Missing symbol is not an error; the tool returns Json(None) which
    // serializes to a JSON null. Catches regressions where this gets
    // reclassified as an error.
    let (_dir, store) = make_test_store();
    let client = make_client(store).await;
    let args = serde_json::json!({"symbol": "test_crate::does_not_exist"});
    let result = client
        .peer()
        .call_tool(
            CallToolRequestParams::new("skipper_node")
                .with_arguments(args.as_object().unwrap().clone()),
        )
        .await
        .unwrap();
    assert!(!result.is_error.unwrap_or(false), "miss should not be is_error");
    let structured = result.structured_content.as_ref().unwrap();
    assert!(
        structured["node"].is_null(),
        "expected node:null, got {structured}"
    );
}

#[tokio::test]
async fn skipper_search_empty_query_returns_no_results() {
    // Empty query is not a server error — the store explicitly returns an
    // empty result set rather than running an FTS5 match on "".
    let (_dir, store) = make_test_store();
    let client = make_client(store).await;
    let args = serde_json::json!({"query": ""});
    let result = client
        .peer()
        .call_tool(
            CallToolRequestParams::new("skipper_search")
                .with_arguments(args.as_object().unwrap().clone()),
        )
        .await
        .unwrap();
    assert!(!result.is_error.unwrap_or(false));
    let structured = result.structured_content.as_ref().unwrap();
    let rows = structured["nodes"].as_array().unwrap();
    assert!(rows.is_empty(), "expected empty nodes, got {structured}");
}

#[tokio::test]
async fn skipper_search_oversized_limit_is_clamped() {
    // limit=10_000 must be clamped to 100 inside the handler; tool returns
    // a success result rather than rejecting the call.
    let (_dir, store) = make_test_store();
    let client = make_client(store).await;
    let args = serde_json::json!({"query": "foo", "limit": 10_000});
    let result = client
        .peer()
        .call_tool(
            CallToolRequestParams::new("skipper_search")
                .with_arguments(args.as_object().unwrap().clone()),
        )
        .await
        .unwrap();
    let _ = assert_success(&result);
}

#[tokio::test]
async fn skipper_node_missing_required_param_errors() {
    // schema-required `symbol` missing → rmcp rejects the call before
    // dispatching, surfacing it as an error in the tool result.
    let (_dir, store) = make_test_store();
    let client = make_client(store).await;
    let args = serde_json::json!({});
    let outcome = client
        .peer()
        .call_tool(
            CallToolRequestParams::new("skipper_node")
                .with_arguments(args.as_object().unwrap().clone()),
        )
        .await;
    // Either the call returns a CallToolResult with is_error=true, or rmcp
    // converts the param error into a JSON-RPC error before the result lands;
    // both shapes are acceptable signals of a rejected call.
    match outcome {
        Ok(result) => assert!(
            result.is_error.unwrap_or(false),
            "missing required arg should set is_error: {:?}",
            result.content
        ),
        Err(_) => {}
    }
}
