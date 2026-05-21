use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use anyhow::Result;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::{ServerHandler, ServiceExt, tool, tool_handler, tool_router};
use schemars::JsonSchema;
use serde::Deserialize;
use skipper_store::Store;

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
struct SymbolParam {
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

pub struct SkipperServer {
    store: Arc<Mutex<Store>>,
    workspace_root: Option<PathBuf>,
}

impl SkipperServer {
    pub fn new(store: Store) -> Self {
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
    pub async fn skipper_search(&self, p: Parameters<SearchParams>) -> String {
        let store = lock_store(&self.store);
        match store.search(&p.0.query, p.0.limit.unwrap_or(20).min(100) as usize) {
            Ok(nodes) => {
                if nodes.is_empty() {
                    return format!("no results for {:?}", p.0.query);
                }
                let mut out = String::new();
                for n in &nodes {
                    out.push_str(&format!(
                        "{} (kind={}) {}:{}\n",
                        n.symbol,
                        n.kind,
                        n.file,
                        n.start_line + 1
                    ));
                }
                out.push_str(&format!("{} result(s)", nodes.len()));
                out
            }
            Err(e) => format!("error: {e}"),
        }
    }

    #[tool(
        description = "Get full details for a specific symbol: kind, file, line range, signature, and documentation."
    )]
    pub async fn skipper_node(&self, p: Parameters<SymbolParam>) -> String {
        let store = lock_store(&self.store);
        match store.node(&p.0.symbol) {
            Ok(Some(n)) => {
                let mut out = format!(
                    "symbol: {}\nkind: {}\nfile: {}\nlines: {}-{}\n",
                    n.symbol,
                    n.kind,
                    n.file,
                    n.start_line + 1,
                    n.end_line + 1
                );
                if let Some(sig) = &n.signature {
                    out.push_str(&format!("signature: {sig}\n"));
                }
                if let Some(doc) = &n.documentation {
                    out.push_str(&format!("documentation: {doc}\n"));
                }
                out.push_str(&format!("indexer: {}", n.indexer));
                out
            }
            Ok(None) => format!("symbol not found: {}", p.0.symbol),
            Err(e) => format!("error: {e}"),
        }
    }

    #[tool(
        description = "Find all callers of a symbol via BFS traversal. Returns src -> dst edges with file/line where available."
    )]
    pub async fn skipper_callers(&self, p: Parameters<TraverseParams>) -> String {
        let store = lock_store(&self.store);
        match store.callers(&p.0.symbol, p.0.depth.unwrap_or(3)) {
            Ok(edges) => format_edges(&edges),
            Err(e) => format!("error: {e}"),
        }
    }

    #[tool(
        description = "Find all callees of a symbol via BFS traversal. Returns src -> dst edges with file/line where available."
    )]
    pub async fn skipper_callees(&self, p: Parameters<TraverseParams>) -> String {
        let store = lock_store(&self.store);
        match store.callees(&p.0.symbol, p.0.depth.unwrap_or(3)) {
            Ok(edges) => format_edges(&edges),
            Err(e) => format!("error: {e}"),
        }
    }

    #[tool(
        description = "Estimate the blast radius of changing a symbol. Returns all transitively-impacted symbols: callers (recursive) plus any types that implement the symbol if it's a trait. Use this before refactoring to scope what needs review."
    )]
    pub async fn skipper_impact(&self, p: Parameters<TraverseParams>) -> String {
        let store = lock_store(&self.store);
        let depth = p.0.depth.unwrap_or(3);
        match store.impact_radius(&p.0.symbol, depth) {
            Ok(symbols) => {
                if symbols.is_empty() {
                    return format!("no impact found for {} at depth {depth}", p.0.symbol);
                }
                let mut out = String::new();
                for sym in &symbols {
                    // Best-effort hydrate to file:line; impact set can include
                    // symbols (e.g. external traits) that have no node row.
                    match store.node(sym) {
                        Ok(Some(n)) => {
                            out.push_str(&format!(
                                "{sym}  ({}:{})\n",
                                n.file,
                                n.start_line + 1
                            ));
                        }
                        _ => {
                            out.push_str(sym);
                            out.push('\n');
                        }
                    }
                }
                out.push_str(&format!(
                    "{} impacted symbol(s) at depth {depth}",
                    symbols.len()
                ));
                out
            }
            Err(e) => format!("error: {e}"),
        }
    }

    #[tool(
        description = "Build a focused Markdown context dump for a task (e.g. \"retry logic\", \"how does spawning work\"). FTS-searches for matching symbols, expands by 1-hop callers/callees, ranks by edge density, and inlines the source for each. The snippets are complete and authoritative — do NOT re-read the files that this tool already returned source for."
    )]
    pub async fn skipper_context(&self, p: Parameters<ContextParams>) -> String {
        let store = lock_store(&self.store);
        let max_nodes = p.0.max_nodes.unwrap_or(8).min(30) as usize;
        match store.build_context(&p.0.task, max_nodes, self.workspace_root.as_deref()) {
            Ok(md) => md,
            Err(e) => format!("error: {e}"),
        }
    }

    #[tool(description = "Return node and edge counts for the current index.")]
    pub async fn skipper_status(&self) -> String {
        let store = lock_store(&self.store);
        let nodes = store.node_count().unwrap_or(0);
        let edges = store.edge_count().unwrap_or(0);
        format!("nodes: {nodes}\nedges: {edges}")
    }
}

/// Acquire the store mutex, recovering from poisoning. Any prior panicking
/// handler must not be allowed to take down the entire server; readers don't
/// rely on the inner state being half-modified because individual handlers
/// don't mutate the store directly (the watcher does, atomically, by
/// commit_swap and replacing the inner Store).
fn lock_store(store: &Mutex<Store>) -> std::sync::MutexGuard<'_, Store> {
    store.lock().unwrap_or_else(|e| e.into_inner())
}

fn format_edges(edges: &[skipper_store::Edge]) -> String {
    if edges.is_empty() {
        return "no edges found".to_owned();
    }
    let mut out = String::new();
    for e in edges {
        let loc = match (&e.file, e.line) {
            (Some(f), Some(l)) => format!(" {}:{}", f, l + 1),
            _ => String::new(),
        };
        out.push_str(&format!(
            "{} -> {} (kind={}){}\n",
            e.src, e.dst, e.kind, loc
        ));
    }
    out.push_str(&format!("{} edge(s)", edges.len()));
    out
}

#[tool_handler]
impl ServerHandler for SkipperServer {}

pub async fn run(db_path: &Path, watch: WatchConfig) -> Result<()> {
    let store = Store::open(db_path)?;
    let server = SkipperServer::new(store);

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
