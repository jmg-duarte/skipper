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
    let store = Store::open(&dir.path().join("test.db")).unwrap();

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
        "skipper_status",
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
async fn skipper_status_returns_counts() {
    let (_dir, store) = make_test_store();
    let client = make_client(store).await;
    let result = client
        .peer()
        .call_tool(CallToolRequestParams::new("skipper_status"))
        .await
        .unwrap();
    let text = assert_success(&result);
    assert!(text.contains("nodes: 2"), "expected nodes: 2 in {text:?}");
    assert!(text.contains("edges: 1"), "expected edges: 1 in {text:?}");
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
    let text = assert_success(&result);
    // bar calls foo; impact(foo) must include bar with its file:line hydrated.
    assert!(text.contains("test_crate::bar"), "got: {text:?}");
    assert!(text.contains("src/lib.rs"), "got: {text:?}");
    assert!(text.contains("impacted symbol"), "got: {text:?}");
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
