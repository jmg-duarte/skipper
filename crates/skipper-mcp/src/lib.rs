use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use anyhow::Result;
use rmcp::handler::server::wrapper::Json;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::{ServerHandler, ServiceExt, tool, tool_handler, tool_router};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use skipper_store::{Edge, Node, RunMetrics, Store};

mod watcher;

/// Controls file-watch behavior for [`run`]. CLI decides; library executes.
#[derive(Debug, Clone)]
pub enum WatchConfig {
    Disabled,
    Enabled { workspace: PathBuf },
}

#[derive(Deserialize, JsonSchema)]
struct SearchParams {
    /// Full-text search query
    query: String,
    /// Maximum results to return (default 20, max 100)
    limit: Option<u32>,
}

#[derive(Deserialize, JsonSchema)]
struct SymbolParams {
    /// SCIP symbol string (e.g. "rust-analyzer cargo serde 1.0.0 de/Deserialize#")
    symbol: String,
}

#[derive(Deserialize, JsonSchema)]
struct TraverseParams {
    /// SCIP symbol string
    symbol: String,
    /// BFS depth (default 3, capped at 5)
    depth: Option<u32>,
}

#[derive(Deserialize, JsonSchema)]
struct ContextParams {
    /// Free-text task description (e.g. "retry logic", "task spawning").
    /// Used as an FTS5 query to seed the context.
    task: String,
    /// Maximum number of symbols to include (default 8, max 30).
    max_nodes: Option<u32>,
}

/// Public projection of `skipper_store::Node`. Lines are 1-based here so
/// clients can quote them straight into editor commands without an offset.
#[derive(Debug, Serialize, JsonSchema)]
struct NodeView {
    symbol: String,
    kind: i32,
    name: String,
    file: String,
    start_line: i32,
    end_line: i32,
    #[serde(skip_serializing_if = "Option::is_none")]
    signature: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    documentation: Option<String>,
    indexer: String,
}

impl From<&Node> for NodeView {
    fn from(n: &Node) -> Self {
        Self {
            symbol: n.symbol.clone(),
            kind: n.kind,
            name: n.name.clone(),
            file: n.file.clone(),
            start_line: n.start_line + 1,
            end_line: n.end_line + 1,
            signature: n.signature.clone(),
            documentation: n.documentation.clone(),
            indexer: n.indexer.clone(),
        }
    }
}

/// Public projection of `skipper_store::Edge`. `line` is 1-based.
#[derive(Debug, Serialize, JsonSchema)]
struct EdgeView {
    src: String,
    dst: String,
    kind: i32,
    #[serde(skip_serializing_if = "Option::is_none")]
    file: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    line: Option<i32>,
}

impl From<&Edge> for EdgeView {
    fn from(e: &Edge) -> Self {
        Self {
            src: e.src.clone(),
            dst: e.dst.clone(),
            kind: e.kind,
            file: e.file.clone(),
            line: e.line.map(|l| l + 1),
        }
    }
}

/// One row of an impact-radius result: a symbol plus a best-effort
/// hydrated location (None for symbols with no node row, e.g. externals).
#[derive(Debug, Serialize, JsonSchema)]
struct ImpactView {
    symbol: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    file: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    line: Option<i32>,
}

#[derive(Debug, Serialize, JsonSchema)]
struct StatusView {
    nodes: i64,
    edges: i64,
    /// Absolute path of the live skipper.db backing this server.
    db_path: String,
    /// Workspace root recorded at index time. `None` if the DB was created
    /// outside of `skipper index` / `skipper reindex` (e.g. raw store init).
    #[serde(skip_serializing_if = "Option::is_none")]
    workspace_root: Option<String>,
    /// RFC3339 UTC timestamp of the most recent successful (re)index. `None`
    /// for DBs created before this field was introduced.
    #[serde(skip_serializing_if = "Option::is_none")]
    last_indexed_at: Option<String>,
    /// Most recent indexing run's metrics (codebase totals, phase timings,
    /// SCIP bytes, indexer name, mode). `None` for DBs from before this
    /// field existed.
    #[serde(skip_serializing_if = "Option::is_none")]
    metrics: Option<RunMetrics>,
    /// Up to 5 prior runs, newest first. Empty for fresh DBs.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    recent_runs: Vec<RunMetrics>,
    /// Path to the per-process server log file (under `$TMPDIR/skipper/`).
    /// Users can attach this to bug reports for inspection of watcher
    /// behavior. `None` if the server failed to open a log file at startup.
    #[serde(skip_serializing_if = "Option::is_none")]
    log_path: Option<String>,
}

// MCP requires tool outputSchema to have an `object` root, so list-returning
// tools wrap their payload in a single-field struct rather than returning the
// list directly.

#[derive(Debug, Serialize, JsonSchema)]
struct SearchResult {
    nodes: Vec<NodeView>,
}

#[derive(Debug, Serialize, JsonSchema)]
struct NodeResult {
    node: Option<NodeView>,
}

#[derive(Debug, Serialize, JsonSchema)]
struct EdgeList {
    edges: Vec<EdgeView>,
}

#[derive(Debug, Serialize, JsonSchema)]
struct ImpactList {
    impacted: Vec<ImpactView>,
}

pub struct SkipperServer {
    store: Arc<Mutex<Store>>,
    workspace_root: Option<PathBuf>,
    /// Per-process log file shown in `skipper_index_info` so users can find
    /// the file to attach to bug reports.
    log_path: Option<PathBuf>,
}

impl SkipperServer {
    pub fn new(store: Store) -> Self {
        Self::with_log(store, None)
    }

    pub fn with_log(store: Store, log_path: Option<PathBuf>) -> Self {
        // Workspace root is read from the DB's `meta` table when present, so
        // `skipper_context` can resolve relative file paths against disk even
        // when the server was started without --watch.
        let workspace_root = store
            .get_meta("workspace_root")
            .ok()
            .flatten()
            .map(PathBuf::from);
        Self {
            store: Arc::new(Mutex::new(store)),
            workspace_root,
            log_path,
        }
    }

    /// Handle to the live store. The watcher uses this to atomically replace
    /// the inner `Store` after a successful re-index + swap.
    pub fn store_handle(&self) -> Arc<Mutex<Store>> {
        self.store.clone()
    }
}

#[tool_router]
impl SkipperServer {
    #[tool(
        description = "Search for symbols by name using full-text search. Returns symbol string, kind, file and line for each match."
    )]
    pub async fn skipper_search(
        &self,
        p: Parameters<SearchParams>,
    ) -> Result<Json<SearchResult>, String> {
        let store = lock_store(&self.store);
        let nodes = store
            .search(&p.0.query, p.0.limit.unwrap_or(20).min(100) as usize)
            .map_err(|e| format!("search failed: {e}"))?;
        Ok(Json(SearchResult {
            nodes: nodes.iter().map(NodeView::from).collect(),
        }))
    }

    #[tool(
        description = "Get full details for a specific symbol: kind, file, line range, signature, and documentation. Returns null when no node has that symbol."
    )]
    pub async fn skipper_node(
        &self,
        p: Parameters<SymbolParams>,
    ) -> Result<Json<NodeResult>, String> {
        let store = lock_store(&self.store);
        let node = store
            .node(&p.0.symbol)
            .map_err(|e| format!("node lookup failed: {e}"))?;
        Ok(Json(NodeResult {
            node: node.as_ref().map(NodeView::from),
        }))
    }

    #[tool(
        description = "Find symbols that call the given symbol, transitively up to `depth` hops."
    )]
    pub async fn skipper_callers(
        &self,
        p: Parameters<TraverseParams>,
    ) -> Result<Json<EdgeList>, String> {
        let store = lock_store(&self.store);
        let edges = store
            .callers(&p.0.symbol, clamp_depth(p.0.depth))
            .map_err(|e| format!("callers traversal failed: {e}"))?;
        Ok(Json(EdgeList {
            edges: edges.iter().map(EdgeView::from).collect(),
        }))
    }

    #[tool(
        description = "Find symbols that the given symbol calls, transitively up to `depth` hops."
    )]
    pub async fn skipper_callees(
        &self,
        p: Parameters<TraverseParams>,
    ) -> Result<Json<EdgeList>, String> {
        let store = lock_store(&self.store);
        let edges = store
            .callees(&p.0.symbol, clamp_depth(p.0.depth))
            .map_err(|e| format!("callees traversal failed: {e}"))?;
        Ok(Json(EdgeList {
            edges: edges.iter().map(EdgeView::from).collect(),
        }))
    }

    #[tool(
        description = "Estimate the blast radius of changing a symbol. Returns all transitively-impacted symbols: callers (recursive) plus any types that implement the symbol if it's a trait. Use this before refactoring to scope what needs review."
    )]
    pub async fn skipper_impact(
        &self,
        p: Parameters<TraverseParams>,
    ) -> Result<Json<ImpactList>, String> {
        let store = lock_store(&self.store);
        let depth = clamp_depth(p.0.depth);
        let symbols = store
            .impact_radius(&p.0.symbol, depth)
            .map_err(|e| format!("impact_radius failed: {e}"))?;
        let mut impacted = Vec::with_capacity(symbols.len());
        for sym in symbols {
            // Best-effort hydrate to file:line; impact set can include
            // symbols (e.g. external traits) that have no node row.
            let (file, line) = match store.node(&sym) {
                Ok(Some(n)) => (Some(n.file), Some(n.start_line + 1)),
                _ => (None, None),
            };
            impacted.push(ImpactView {
                symbol: sym,
                file,
                line,
            });
        }
        Ok(Json(ImpactList { impacted }))
    }

    #[tool(
        description = "Return Markdown context for a task (e.g. \"retry logic\"): the most relevant symbols with signature, docs, and source snippets inlined. The snippets are authoritative — do not re-read those files."
    )]
    pub async fn skipper_context(&self, p: Parameters<ContextParams>) -> Result<String, String> {
        let store = lock_store(&self.store);
        let max_nodes = p.0.max_nodes.unwrap_or(8).min(30) as usize;
        store
            .build_context(&p.0.task, max_nodes, self.workspace_root.as_deref())
            .map_err(|e| format!("build_context failed: {e}"))
    }

    #[tool(
        description = "Return health info for the live index: node/edge counts, the DB path, the indexed workspace root, the timestamp of the most recent (re)index, recent run metrics (timings + codebase totals), and the on-disk path of the server's log file."
    )]
    pub async fn skipper_index_info(&self) -> Result<Json<StatusView>, String> {
        let store = lock_store(&self.store);
        let nodes = store
            .node_count()
            .map_err(|e| format!("node_count failed: {e}"))?;
        let edges = store
            .edge_count()
            .map_err(|e| format!("edge_count failed: {e}"))?;
        let db_path = store.path().display().to_string();
        // Read fresh — workspace_root and last_indexed_at can be (re)written
        // by the watcher after a reindex+swap, so don't reuse the cached
        // SkipperServer.workspace_root from construction time.
        let workspace_root = store.get_meta("workspace_root").ok().flatten();
        let last_indexed_at = store.get_meta("last_indexed_at").ok().flatten();
        // Metrics may be absent on DBs created before this telemetry landed
        // or before the first run finishes; both `metrics` and `recent_runs`
        // gracefully degrade in that case.
        let metrics = store.get_last_run_metrics().ok().flatten();
        let recent_runs = store.recent_runs(5).unwrap_or_default();
        Ok(Json(StatusView {
            nodes,
            edges,
            db_path,
            workspace_root,
            last_indexed_at,
            metrics,
            recent_runs,
            log_path: self.log_path.as_ref().map(|p| p.display().to_string()),
        }))
    }
}

/// Default BFS depth when the caller omits one.
const DEFAULT_DEPTH: u32 = 3;
/// Max BFS depth honored by `skipper_callers`/`skipper_callees`/`skipper_impact`.
/// Matches the cap inside the store; documented in the tool param schema.
const MAX_DEPTH: u32 = 5;

fn clamp_depth(depth: Option<u32>) -> u32 {
    depth.unwrap_or(DEFAULT_DEPTH).min(MAX_DEPTH)
}

/// Acquire the store mutex, recovering from poisoning. Any prior panicking
/// handler must not be allowed to take down the entire server; readers don't
/// rely on the inner state being half-modified because individual handlers
/// don't mutate the store directly (the watcher does, atomically, by
/// swap_into_place and replacing the inner Store).
fn lock_store(store: &Mutex<Store>) -> std::sync::MutexGuard<'_, Store> {
    store.lock().unwrap_or_else(|e| e.into_inner())
}

#[tool_handler]
impl ServerHandler for SkipperServer {}

pub async fn run(db_path: &Path, watch: WatchConfig) -> Result<()> {
    run_with_log(db_path, watch, None).await
}

/// Variant of [`run`] that lets the CLI thread the per-process log path into
/// the server so it shows up in `skipper_index_info` responses.
pub async fn run_with_log(
    db_path: &Path,
    watch: WatchConfig,
    log_path: Option<PathBuf>,
) -> Result<()> {
    let store = Store::open_or_init(db_path)?;
    let server = SkipperServer::with_log(store, log_path);

    let _watcher = match watch {
        WatchConfig::Disabled => None,
        WatchConfig::Enabled { workspace } => Some(watcher::spawn(
            workspace,
            db_path.to_path_buf(),
            server.store_handle(),
        )?),
    };

    let service = server.serve(rmcp::transport::io::stdio()).await?;
    service.waiting().await?;
    Ok(())
}
