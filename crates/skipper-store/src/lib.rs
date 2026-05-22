use std::collections::{BTreeMap, HashSet, VecDeque};
use std::fs::File;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use rusqlite::{Connection, OptionalExtension, Transaction, params};

pub mod metrics;
pub mod progress;

pub use metrics::{CodebaseStats, Durations, RunMetrics};
pub use progress::{NoopProgress, Progress};

const SCHEMA: &str = include_str!("schema.sql");

const META_KEY_LAST_RUN: &str = "metrics.last_run";

pub struct Store {
    conn: Connection,
    path: PathBuf,
    /// Advisory lock held for the lifetime of a staging `Store`. `None` for
    /// regular (read/query) opens. Released on drop.
    _lock: Option<File>,
}

/// RAII transaction guard. Rolls back on drop unless [`commit`](Self::commit)
/// is called. Issued by [`Store::transaction`].
pub struct StoreTx<'a> {
    tx: Transaction<'a>,
}

impl StoreTx<'_> {
    pub fn commit(self) -> Result<()> {
        self.tx.commit()?;
        Ok(())
    }
}

#[derive(Debug, Clone)]
pub struct Node {
    pub symbol: String,
    pub kind: i32,
    pub name: String,
    pub file: String,
    pub start_line: i32,
    pub start_col: i32,
    pub end_line: i32,
    pub end_col: i32,
    pub signature: Option<String>,
    pub documentation: Option<String>,
    pub indexer: String,
}

#[derive(Debug)]
pub struct Edge {
    pub src: String,
    pub dst: String,
    pub kind: i32,
    pub file: Option<String>,
    pub line: Option<i32>,
}

/// Borrowed view of `Node` for the write path. Lets `upsert_node` accept
/// callers' `&str` slices without allocating an owned `Node`.
pub struct NodeRef<'a> {
    pub symbol: &'a str,
    pub kind: i32,
    pub name: &'a str,
    pub file: &'a str,
    pub start_line: i32,
    pub start_col: i32,
    pub end_line: i32,
    pub end_col: i32,
    pub signature: Option<&'a str>,
    pub documentation: Option<&'a str>,
    pub indexer: &'a str,
}

impl<'a> From<&'a Node> for NodeRef<'a> {
    fn from(n: &'a Node) -> Self {
        Self {
            symbol: &n.symbol,
            kind: n.kind,
            name: &n.name,
            file: &n.file,
            start_line: n.start_line,
            start_col: n.start_col,
            end_line: n.end_line,
            end_col: n.end_col,
            signature: n.signature.as_deref(),
            documentation: n.documentation.as_deref(),
            indexer: &n.indexer,
        }
    }
}

/// Borrowed view of `Edge` for the write path.
pub struct EdgeRef<'a> {
    pub src: &'a str,
    pub dst: &'a str,
    pub kind: i32,
    pub file: Option<&'a str>,
    pub line: Option<i32>,
}

impl<'a> From<&'a Edge> for EdgeRef<'a> {
    fn from(e: &'a Edge) -> Self {
        Self {
            src: &e.src,
            dst: &e.dst,
            kind: e.kind,
            file: e.file.as_deref(),
            line: e.line,
        }
    }
}

impl Store {
    pub fn open_or_init(path: &Path) -> Result<Self> {
        let conn = Connection::open(path)?;
        // cache_size is given in KiB when negative, so -65536 = 64 MiB (up
        // from the implicit 40 MiB at 10 000 4-KiB pages); helps the
        // long-lived MCP read connection keep the working set hot.
        // temp_store=MEMORY keeps ORDER BY / DISTINCT / recursive-CTE
        // scratch off disk, which matters most for the BFS recursive CTE.
        conn.execute_batch(
            "PRAGMA journal_mode=WAL;
             PRAGMA synchronous=NORMAL;
             PRAGMA cache_size=-65536;
             PRAGMA temp_store=MEMORY;",
        )?;
        conn.execute_batch(SCHEMA)?;
        Ok(Self {
            conn,
            path: path.to_path_buf(),
            _lock: None,
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Begin a transaction. The returned guard rolls back automatically on
    /// drop; call [`StoreTx::commit`] to make changes durable. Writes issued
    /// through the original `Store` while the guard is alive participate in
    /// the same transaction (one shared SQLite connection).
    pub fn transaction(&self) -> Result<StoreTx<'_>> {
        let tx = self.conn.unchecked_transaction()?;
        Ok(StoreTx { tx })
    }

    /// Open a fresh staging DB at `<target>.tmp` under an exclusive
    /// advisory lock on `<target>.lock`. Blocks if another writer holds
    /// the lock; use [`Store::try_open_staging`] for a non-blocking probe.
    /// Pair with [`Store::swap_into_place`] to publish atomically.
    pub fn open_staging(target: &Path) -> Result<Self> {
        // The lock serializes concurrent writers (e.g. `skipper reindex`
        // racing the MCP server's watcher) so they don't clobber each
        // other's `.tmp` file. Any prior staging is removed first,
        // including its WAL/SHM sidecars.
        Self::open_staging_inner(target, true)
    }

    /// Non-blocking variant: returns `Ok(None)` if another writer holds the
    /// lock instead of waiting.
    pub fn try_open_staging(target: &Path) -> Result<Option<Self>> {
        match Self::open_staging_inner(target, false) {
            Ok(s) => Ok(Some(s)),
            Err(e) if e.downcast_ref::<WouldBlock>().is_some() => Ok(None),
            Err(e) => Err(e),
        }
    }

    fn open_staging_inner(target: &Path, blocking: bool) -> Result<Self> {
        let staging = staging_path(target);
        if let Some(parent) = staging.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("creating {}", parent.display()))?;
        }
        let lock = acquire_lock(target, blocking)?;
        remove_db_files(&staging)?;
        let mut store = Self::open_or_init(&staging)?;
        store._lock = Some(lock);
        Ok(store)
    }

    /// Atomically replace `target` with the staging DB and release the
    /// staging lock. Consumes `self` so the SQLite connection is closed
    /// before the rename.
    pub fn swap_into_place(mut self, target: &Path) -> Result<()> {
        let staging_path = self.path.clone();
        // Hold the staging lock across the rename. If we released it
        // before, a second writer arriving between `drop(self)` and the
        // rename would wipe our `.tmp` file via `remove_db_files` (in
        // `open_staging_inner`) and the rename would fail with ENOENT.
        let lock = self._lock.take();
        // Drop the SQLite connection (and the now-empty Store) to flush the
        // WAL and release any OS-level file handles before the rename. With
        // the last conn gone, SQLite checkpoints and removes <staging>-wal/-shm.
        drop(self);
        // Defensive: clear any staging sidecars SQLite didn't tear down. Does
        // not affect target or concurrent readers.
        remove_sidecars(&staging_path)?;
        // Rename first: atomic on POSIX, replaces target's inode. Concurrent
        // readers retain their fds to the OLD inode (held as unlinked); new
        // openers see the new DB.
        std::fs::rename(&staging_path, target).with_context(|| {
            format!(
                "renaming {} -> {}",
                staging_path.display(),
                target.display()
            )
        })?;
        // Remove the OLD target's sidecars. A stale -wal next to the new DB
        // would be discarded by SQLite (salt mismatch), but cleaning up keeps
        // the on-disk state tidy and avoids edge-case behavior on non-Linux.
        // Sidecar removal AFTER rename so we never pull a -wal out from under
        // a still-running reader on the *old* inode.
        remove_sidecars(target)?;
        drop(lock);
        Ok(())
    }

    pub fn node_count(&self) -> Result<i64> {
        Ok(self
            .conn
            .query_row("SELECT count(*) FROM nodes", [], |r| r.get(0))?)
    }

    pub fn edge_count(&self) -> Result<i64> {
        Ok(self
            .conn
            .query_row("SELECT count(*) FROM edges", [], |r| r.get(0))?)
    }

    pub fn edge_count_by_kind(&self, kind: i32) -> Result<i64> {
        Ok(self.conn.query_row(
            "SELECT count(*) FROM edges WHERE kind = ?1",
            [kind],
            |r| r.get(0),
        )?)
    }

    /// Distinct file count across all `nodes` rows.
    pub fn file_count(&self) -> Result<i64> {
        Ok(self
            .conn
            .query_row("SELECT count(DISTINCT file) FROM nodes", [], |r| r.get(0))?)
    }

    /// Node count grouped by `kind`. Returns an ordered map for deterministic
    /// JSON output.
    pub fn node_counts_by_kind(&self) -> Result<BTreeMap<i32, i64>> {
        let mut stmt = self
            .conn
            .prepare("SELECT kind, count(*) FROM nodes GROUP BY kind")?;
        let mut out = BTreeMap::new();
        for row in stmt.query_map([], |r| Ok((r.get::<_, i32>(0)?, r.get::<_, i64>(1)?)))? {
            let (k, c) = row?;
            out.insert(k, c);
        }
        Ok(out)
    }

    /// Edge count grouped by `kind`.
    pub fn edge_counts_by_kind(&self) -> Result<BTreeMap<i32, i64>> {
        let mut stmt = self
            .conn
            .prepare("SELECT kind, count(*) FROM edges GROUP BY kind")?;
        let mut out = BTreeMap::new();
        for row in stmt.query_map([], |r| Ok((r.get::<_, i32>(0)?, r.get::<_, i64>(1)?)))? {
            let (k, c) = row?;
            out.insert(k, c);
        }
        Ok(out)
    }

    /// Persist `metrics` as the last-run snapshot in `meta`.
    pub fn set_last_run_metrics(&self, metrics: &RunMetrics) -> Result<()> {
        let json = serde_json::to_string(metrics).context("serializing RunMetrics")?;
        self.set_meta(META_KEY_LAST_RUN, &json)
    }

    /// Read the most recent run's metrics from `meta`, if any.
    pub fn get_last_run_metrics(&self) -> Result<Option<RunMetrics>> {
        let Some(s) = self.get_meta(META_KEY_LAST_RUN)? else {
            return Ok(None);
        };
        Ok(Some(
            serde_json::from_str(&s).context("deserializing RunMetrics from meta")?,
        ))
    }

    /// Append `metrics` to the `index_runs` history table and trim to the
    /// 20 most recent rows. The trim runs in the same transaction as the
    /// insert so concurrent reads never see a brief overflow.
    pub fn record_run(&self, metrics: &RunMetrics) -> Result<()> {
        let json = serde_json::to_string(metrics).context("serializing RunMetrics")?;
        let tx = self.conn.unchecked_transaction()?;
        tx.execute(
            "INSERT INTO index_runs (finished_at, metrics_json) VALUES (?1, ?2)",
            params![&metrics.finished_at, &json],
        )?;
        tx.execute(
            "DELETE FROM index_runs WHERE id NOT IN (\
                 SELECT id FROM index_runs ORDER BY finished_at DESC, id DESC LIMIT 20\
             )",
            [],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Return up to `limit` most recent runs from `index_runs`, newest first.
    /// Rows that fail to deserialize are skipped with a warning rather than
    /// taking down the whole query.
    pub fn recent_runs(&self, limit: usize) -> Result<Vec<RunMetrics>> {
        let mut stmt = self.conn.prepare(
            "SELECT metrics_json FROM index_runs ORDER BY finished_at DESC, id DESC LIMIT ?1",
        )?;
        let mut out = Vec::new();
        for row in stmt.query_map([limit as i64], |r| r.get::<_, String>(0))? {
            let s = row?;
            match serde_json::from_str::<RunMetrics>(&s) {
                Ok(m) => out.push(m),
                Err(e) => tracing::warn!(error = %e, "skipping malformed index_runs row"),
            }
        }
        Ok(out)
    }

    /// Inbound edges of a specific kind pointing at `symbol`. One row per
    /// (src, dst, kind, file, line); callers that need unique sources should
    /// dedupe themselves.
    pub fn edges_to(&self, symbol: &str, kind: i32) -> Result<Vec<Edge>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT src, dst, kind, file, line FROM edges WHERE dst = ?1 AND kind = ?2",
        )?;
        let rows = stmt
            .query_map(params![symbol, kind], row_to_edge)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    pub fn clear(&self) -> Result<()> {
        self.conn.execute_batch(
            "BEGIN; DELETE FROM edges; DELETE FROM nodes; DELETE FROM meta; DELETE FROM index_runs; COMMIT;",
        )?;
        Ok(())
    }

    pub fn upsert_node<'a>(&self, node: impl Into<NodeRef<'a>>) -> Result<()> {
        let n = node.into();
        let mut stmt = self.conn.prepare_cached(
            "INSERT OR REPLACE INTO nodes \
             (symbol, kind, name, file, start_line, start_col, end_line, end_col, signature, documentation, indexer) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
        )?;
        stmt.execute(params![
            n.symbol, n.kind, n.name, n.file,
            n.start_line, n.start_col, n.end_line, n.end_col,
            n.signature, n.documentation, n.indexer
        ])?;
        Ok(())
    }

    pub fn upsert_edge<'a>(&self, edge: impl Into<EdgeRef<'a>>) -> Result<()> {
        let e = edge.into();
        let mut stmt = self.conn.prepare_cached(
            "INSERT OR IGNORE INTO edges (src, dst, kind, file, line) VALUES (?1, ?2, ?3, ?4, ?5)",
        )?;
        stmt.execute(params![
            e.src,
            e.dst,
            e.kind,
            e.file.unwrap_or(""),
            e.line.unwrap_or(-1)
        ])?;
        Ok(())
    }

    pub fn search(&self, query: &str, limit: usize) -> Result<Vec<Node>> {
        // SCIP `Local` kind: deprioritize so traits/functions surface ahead of
        // shadowed local variables that happen to share a name.
        const KIND_LOCAL: i32 = 61;
        if query.trim().is_empty() {
            return Ok(Vec::new());
        }
        let pattern = fts5_prefix_phrase(query);
        let mut stmt = self.conn.prepare(
            "SELECT n.symbol, n.kind, n.name, n.file, n.start_line, n.start_col, \
                    n.end_line, n.end_col, n.signature, n.documentation, n.indexer \
             FROM nodes n JOIN nodes_fts ON n.rowid = nodes_fts.rowid \
             WHERE nodes_fts MATCH ?1 \
             ORDER BY (n.name = ?2) DESC, (n.kind != ?3) DESC, rank \
             LIMIT ?4",
        )?;
        let nodes = stmt
            .query_map(params![pattern, query, KIND_LOCAL, limit as i64], row_to_node)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(nodes)
    }

    pub fn node(&self, symbol: &str) -> Result<Option<Node>> {
        let mut stmt = self.conn.prepare(
            "SELECT symbol, kind, name, file, start_line, start_col, \
                    end_line, end_col, signature, documentation, indexer \
             FROM nodes WHERE symbol = ?1",
        )?;
        Ok(stmt.query_map([symbol], row_to_node)?.next().transpose()?)
    }

    pub fn callers(&self, symbol: &str, depth: u32) -> Result<Vec<Edge>> {
        self.bfs(symbol, depth.min(5), false)
    }

    pub fn callees(&self, symbol: &str, depth: u32) -> Result<Vec<Edge>> {
        self.bfs(symbol, depth.min(5), true)
    }

    pub fn set_meta(&self, key: &str, value: &str) -> Result<()> {
        self.conn.execute(
            "INSERT OR REPLACE INTO meta (key, value) VALUES (?1, ?2)",
            params![key, value],
        )?;
        Ok(())
    }

    pub fn get_meta(&self, key: &str) -> Result<Option<String>> {
        let mut stmt = self
            .conn
            .prepare_cached("SELECT value FROM meta WHERE key = ?1")?;
        Ok(stmt.query_row([key], |r| r.get(0)).optional()?)
    }

    /// Builds a Markdown context dump around `task`: FTS5-searches for seed
    /// symbols, expands each by one hop in both directions (callers + callees),
    /// scores candidates (seeds +10, every related-edge mention +1), keeps the
    /// top `max_nodes` by score (ties break lexicographically), and renders
    /// signature + doc + on-disk source snippet for each.
    ///
    /// `workspace_root` is used to resolve the relative file paths stored in
    /// nodes back to absolute paths for snippet reading. When `None`, snippets
    /// are omitted and the markdown still includes the symbol-level summary.
    pub fn build_context(
        &self,
        task: &str,
        max_nodes: usize,
        workspace_root: Option<&Path>,
    ) -> Result<String> {
        if max_nodes == 0 {
            return Ok(format!("# Context for {task:?}\n\n_max_nodes is 0_\n"));
        }

        let seeds = self.search(task, max_nodes.saturating_mul(3).max(10))?;
        if seeds.is_empty() {
            return Ok(format!(
                "# Context for {task:?}\n\nNo matching symbols found via FTS search.\n"
            ));
        }

        let mut score: std::collections::HashMap<String, i32> =
            std::collections::HashMap::new();
        let mut nodes_by_sym: std::collections::HashMap<String, Node> =
            std::collections::HashMap::new();
        for n in &seeds {
            *score.entry(n.symbol.clone()).or_insert(0) += 10;
            nodes_by_sym.insert(n.symbol.clone(), n.clone());
        }

        for seed in &seeds {
            let mut stmt_in = self
                .conn
                .prepare_cached("SELECT DISTINCT src FROM edges WHERE dst = ?1")?;
            for src in stmt_in
                .query_map([&seed.symbol], |r| r.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?
            {
                *score.entry(src).or_insert(0) += 1;
            }
            let mut stmt_out = self
                .conn
                .prepare_cached("SELECT DISTINCT dst FROM edges WHERE src = ?1")?;
            for dst in stmt_out
                .query_map([&seed.symbol], |r| r.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?
            {
                *score.entry(dst).or_insert(0) += 1;
            }
        }

        let mut ranked: Vec<(String, i32)> = score.into_iter().collect();
        ranked.sort_unstable_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        ranked.truncate(max_nodes);

        for (sym, _) in &ranked {
            if !nodes_by_sym.contains_key(sym)
                && let Some(n) = self.node(sym)?
            {
                nodes_by_sym.insert(sym.clone(), n);
            }
        }

        let mut out = String::new();
        out.push_str(&format!("# Context for {task:?}\n\n"));
        out.push_str(&format!(
            "Top {} symbol(s) ranked by FTS match + 1-hop edge weight. \
             Snippets are read directly from disk; they are authoritative — \
             do not re-read these files.\n\n",
            ranked.len()
        ));

        for (sym, sc) in &ranked {
            let Some(node) = nodes_by_sym.get(sym) else {
                out.push_str(&format!(
                    "## `{sym}`\n\n_no node row; reference-only symbol (score {sc})_\n\n"
                ));
                continue;
            };

            out.push_str(&format!(
                "## `{}` — {}:{}\n\n",
                node.name,
                node.file,
                node.start_line + 1
            ));
            out.push_str(&format!("- symbol: `{}`\n", node.symbol));
            out.push_str(&format!("- kind: {}\n", node.kind));
            out.push_str(&format!("- score: {sc}\n\n"));
            if let Some(sig) = &node.signature {
                out.push_str(&format!("**Signature:** `{sig}`\n\n"));
            }
            if let Some(doc) = &node.documentation
                && !doc.is_empty()
            {
                out.push_str(doc);
                out.push_str("\n\n");
            }
            if let Some(root) = workspace_root {
                let abs = root.join(&node.file);
                match read_snippet(&abs, node.start_line, node.end_line) {
                    Ok(snippet) if !snippet.is_empty() => {
                        out.push_str("```rust\n");
                        out.push_str(&snippet);
                        if !snippet.ends_with('\n') {
                            out.push('\n');
                        }
                        out.push_str("```\n\n");
                    }
                    Ok(_) => out.push_str("_empty snippet_\n\n"),
                    Err(e) => {
                        out.push_str(&format!("_snippet unavailable: {e}_\n\n"));
                    }
                }
            }
        }
        Ok(out)
    }

    /// Symbols transitively impacted by a change to `start`, returned in BFS
    /// order (closest first, deduped, seed excluded).
    ///
    /// Equivalent to reverse BFS following *any* inbound edge — both `KIND_CALL`
    /// (callers, transitively) and `KIND_IMPL` (types implementing a trait).
    /// For a function symbol this is the transitive-callers set; for a trait
    /// it additionally includes every implementor reachable within `depth`.
    pub fn impact_radius(&self, start: &str, depth: u32) -> Result<Vec<String>> {
        let depth = depth.min(5);
        let mut visited = HashSet::new();
        let mut queue = VecDeque::new();
        let mut result: Vec<String> = Vec::new();

        visited.insert(start.to_owned());
        queue.push_back((start.to_owned(), 0u32));

        while let Some((sym, d)) = queue.pop_front() {
            if d >= depth {
                continue;
            }
            let mut stmt = self
                .conn
                .prepare_cached("SELECT DISTINCT src FROM edges WHERE dst = ?1")?;
            let rows = stmt
                .query_map([&sym], |r| r.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            for src in rows {
                if visited.insert(src.clone()) {
                    result.push(src.clone());
                    queue.push_back((src, d + 1));
                }
            }
        }
        Ok(result)
    }

    fn bfs(&self, start: &str, depth: u32, forward: bool) -> Result<Vec<Edge>> {
        // Single recursive CTE rather than one round-trip per node. The
        // `nodes` CTE materializes everything reachable in `< depth` hops
        // (so its outbound/inbound edges are at depth `<= depth`); UNION
        // dedupes on (sym, d) so cycles terminate. The outer SELECT then
        // picks all edges whose anchor side is in that frontier.
        let sql = if forward {
            "WITH RECURSIVE nodes(sym, d) AS (
                 SELECT ?1, 0
                 UNION
                 SELECT e.dst, n.d + 1
                 FROM edges e JOIN nodes n ON e.src = n.sym
                 WHERE n.d + 1 < ?2
             )
             SELECT DISTINCT e.src, e.dst, e.kind, e.file, e.line
             FROM edges e
             WHERE e.src IN (SELECT sym FROM nodes)"
        } else {
            "WITH RECURSIVE nodes(sym, d) AS (
                 SELECT ?1, 0
                 UNION
                 SELECT e.src, n.d + 1
                 FROM edges e JOIN nodes n ON e.dst = n.sym
                 WHERE n.d + 1 < ?2
             )
             SELECT DISTINCT e.src, e.dst, e.kind, e.file, e.line
             FROM edges e
             WHERE e.dst IN (SELECT sym FROM nodes)"
        };
        let mut stmt = self.conn.prepare_cached(sql)?;
        let edges = stmt
            .query_map(params![start, depth as i64], row_to_edge)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(edges)
    }
}

/// Build an FTS5 prefix-phrase MATCH pattern from arbitrary user input.
/// Wraps the query in double quotes (escaping embedded `"` by doubling) and
/// appends `*` so the last token matches by prefix. Keeps `:`, `^`, parens,
/// and `NEAR` from being parsed as FTS5 operators.
fn fts5_prefix_phrase(query: &str) -> String {
    let escaped = query.replace('"', "\"\"");
    format!("\"{escaped}\"*")
}

/// Read a contiguous line range from a file as a snippet. `start_line` and
/// `end_line` are 0-based and *inclusive*; the returned string preserves
/// line breaks but does NOT include the trailing newline of the last line.
fn read_snippet(path: &Path, start_line: i32, end_line: i32) -> Result<String> {
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("reading {}", path.display()))?;
    let lines: Vec<&str> = text.lines().collect();
    if lines.is_empty() {
        return Ok(String::new());
    }
    let start = (start_line.max(0) as usize).min(lines.len());
    let end_exclusive = ((end_line.max(0) as usize) + 1).min(lines.len());
    if start >= end_exclusive {
        return Ok(String::new());
    }
    Ok(lines[start..end_exclusive].join("\n"))
}

fn row_to_node(row: &rusqlite::Row) -> rusqlite::Result<Node> {
    Ok(Node {
        symbol: row.get(0)?,
        kind: row.get(1)?,
        name: row.get(2)?,
        file: row.get(3)?,
        start_line: row.get(4)?,
        start_col: row.get(5)?,
        end_line: row.get(6)?,
        end_col: row.get(7)?,
        signature: row.get(8)?,
        documentation: row.get(9)?,
        indexer: row.get(10)?,
    })
}

fn row_to_edge(row: &rusqlite::Row) -> rusqlite::Result<Edge> {
    let file: String = row.get(3)?;
    let line: i32 = row.get(4)?;
    Ok(Edge {
        src: row.get(0)?,
        dst: row.get(1)?,
        kind: row.get(2)?,
        file: if file.is_empty() { None } else { Some(file) },
        line: if line == -1 { None } else { Some(line) },
    })
}

/// Path used for the staging DB: `target` with a `.tmp` suffix appended (not
/// substituted), so e.g. `foo/skipper.db` -> `foo/skipper.db.tmp`.
pub fn staging_path(target: &Path) -> PathBuf {
    let mut s = target.as_os_str().to_owned();
    s.push(".tmp");
    PathBuf::from(s)
}

/// Path of the sibling lockfile used to serialize writers.
///
/// We don't lock the live DB itself because:
/// 1. `swap_into_place` renames a fresh inode into place; `flock` binds to the
///    inode, so a second writer arriving after the rename would acquire a
///    *different* lock on the new inode and race past.
/// 2. On Windows, `File::lock` uses `LockFileEx` over the entire file, which
///    would conflict with SQLite's own byte-range locks inside the running
///    MCP server.
///
/// A stable sibling file sidesteps both. The file is never renamed; SQLite
/// never opens it; flock semantics are sufficient.
pub fn lock_path(target: &Path) -> PathBuf {
    let mut s = target.as_os_str().to_owned();
    s.push(".lock");
    PathBuf::from(s)
}

/// Sentinel error returned by `acquire_lock` when the caller asked for a
/// non-blocking attempt and another writer already holds the lock.
#[derive(Debug)]
struct WouldBlock;

impl std::fmt::Display for WouldBlock {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("another writer holds the staging lock")
    }
}

impl std::error::Error for WouldBlock {}

fn acquire_lock(target: &Path, blocking: bool) -> Result<File> {
    let path = lock_path(target);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("creating {}", parent.display()))?;
    }
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&path)
        .with_context(|| format!("opening lockfile {}", path.display()))?;
    if blocking {
        file.lock()
            .with_context(|| format!("locking {}", path.display()))?;
    } else {
        match file.try_lock() {
            Ok(()) => {}
            Err(std::fs::TryLockError::WouldBlock) => return Err(WouldBlock.into()),
            Err(std::fs::TryLockError::Error(e)) => {
                return Err(anyhow::Error::from(e)
                    .context(format!("try_lock {}", path.display())));
            }
        }
    }
    Ok(file)
}

fn remove_db_files(path: &Path) -> Result<()> {
    remove_if_exists(path)?;
    remove_sidecars(path)
}

fn remove_sidecars(path: &Path) -> Result<()> {
    for suffix in ["-wal", "-shm", "-journal"] {
        let mut p = path.as_os_str().to_owned();
        p.push(suffix);
        remove_if_exists(&PathBuf::from(p))?;
    }
    Ok(())
}

fn remove_if_exists(path: &Path) -> Result<()> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e).with_context(|| format!("removing {}", path.display())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn sample_node(symbol: &str) -> Node {
        Node {
            symbol: symbol.to_owned(),
            kind: 17,
            name: symbol.split("::").last().unwrap_or(symbol).to_owned(),
            file: "src/lib.rs".to_owned(),
            start_line: 0,
            start_col: 0,
            end_line: 1,
            end_col: 1,
            signature: None,
            documentation: None,
            indexer: "test".to_owned(),
        }
    }

    #[test]
    fn open_staging_writes_to_tmp_path() {
        let dir = tempdir().unwrap();
        let target = dir.path().join("skipper.db");
        let staging = Store::open_staging(&target).unwrap();
        assert_eq!(staging.path(), staging_path(&target));
        assert!(staging.path().exists());
        assert!(!target.exists());
    }

    #[test]
    fn swap_into_place_replaces_target_atomically() {
        let dir = tempdir().unwrap();
        let target = dir.path().join("skipper.db");

        // Seed the live DB with an old node.
        {
            let live = Store::open_or_init(&target).unwrap();
            live.upsert_node(&sample_node("old::node")).unwrap();
        }

        // Stage new content and swap.
        let staging = Store::open_staging(&target).unwrap();
        staging.upsert_node(&sample_node("new::node")).unwrap();
        staging.swap_into_place(&target).unwrap();

        // Staging path is gone; target has the new data.
        assert!(!staging_path(&target).exists());
        let reopened = Store::open_or_init(&target).unwrap();
        assert!(reopened.node("new::node").unwrap().is_some());
        assert!(reopened.node("old::node").unwrap().is_none());
    }

    #[test]
    fn open_staging_clears_prior_staging_file() {
        let dir = tempdir().unwrap();
        let target = dir.path().join("skipper.db");

        // First staging round: write a node, then drop without commit.
        {
            let staging = Store::open_staging(&target).unwrap();
            staging.upsert_node(&sample_node("first")).unwrap();
        }
        assert!(staging_path(&target).exists());

        // Second staging round must start clean.
        let staging = Store::open_staging(&target).unwrap();
        assert_eq!(staging.node_count().unwrap(), 0);
    }

    #[test]
    fn open_staging_creates_lockfile() {
        let dir = tempdir().unwrap();
        let target = dir.path().join("skipper.db");
        let _staging = Store::open_staging(&target).unwrap();
        assert!(
            lock_path(&target).exists(),
            "expected lockfile next to staging DB"
        );
    }

    #[test]
    fn try_open_staging_returns_none_when_locked() {
        let dir = tempdir().unwrap();
        let target = dir.path().join("skipper.db");
        let _staging = Store::open_staging(&target).unwrap();

        // Second non-blocking attempt while the first is alive should yield
        // None, not block and not error.
        let blocked = Store::try_open_staging(&target).unwrap();
        assert!(blocked.is_none());
    }

    #[test]
    fn try_open_staging_succeeds_after_commit() {
        let dir = tempdir().unwrap();
        let target = dir.path().join("skipper.db");

        let staging = Store::open_staging(&target).unwrap();
        staging.swap_into_place(&target).unwrap();

        // Lock should be released after swap_into_place consumed the staging Store.
        let second = Store::try_open_staging(&target).unwrap();
        assert!(second.is_some());
    }

    #[test]
    fn try_open_staging_succeeds_after_drop() {
        let dir = tempdir().unwrap();
        let target = dir.path().join("skipper.db");

        {
            let _staging = Store::open_staging(&target).unwrap();
        } // dropped without commit; lock released

        let next = Store::try_open_staging(&target).unwrap();
        assert!(next.is_some());
    }

    #[test]
    fn build_context_renders_top_matches_with_snippets() {
        let dir = tempdir().unwrap();
        let store = Store::open_or_init(&dir.path().join("ctx.db")).unwrap();

        // Set up two source files; the test workspace root is `dir.path()`.
        let src_dir = dir.path().join("src");
        std::fs::create_dir(&src_dir).unwrap();
        std::fs::write(
            src_dir.join("a.rs"),
            "fn retry_once() {}\nfn retry_loop() {}\nfn unrelated() {}\n",
        )
        .unwrap();
        std::fs::write(src_dir.join("b.rs"), "fn caller_of_retry() {}\n").unwrap();

        let mk = |sym: &str, name: &str, file: &str, line: i32| Node {
            symbol: sym.to_owned(),
            kind: 17,
            name: name.to_owned(),
            file: file.to_owned(),
            start_line: line,
            start_col: 0,
            end_line: line,
            end_col: 1,
            signature: Some(format!("fn {name}()")),
            documentation: None,
            indexer: "test".to_owned(),
        };
        store.upsert_node(&mk("crate::a::retry_once", "retry_once", "src/a.rs", 0)).unwrap();
        store.upsert_node(&mk("crate::a::retry_loop", "retry_loop", "src/a.rs", 1)).unwrap();
        store.upsert_node(&mk("crate::a::unrelated", "unrelated", "src/a.rs", 2)).unwrap();
        store.upsert_node(&mk("crate::b::caller_of_retry", "caller_of_retry", "src/b.rs", 0)).unwrap();

        // caller_of_retry calls retry_once — should appear in expanded set
        // even though it doesn't match the FTS query on its own.
        store
            .upsert_edge(&Edge {
                src: "crate::b::caller_of_retry".to_owned(),
                dst: "crate::a::retry_once".to_owned(),
                kind: 0,
                file: Some("src/b.rs".to_owned()),
                line: Some(0),
            })
            .unwrap();

        let md = store
            .build_context("retry", 5, Some(dir.path()))
            .unwrap();

        assert!(md.contains("retry_once"), "seed retry_once must appear");
        assert!(md.contains("retry_loop"), "seed retry_loop must appear");
        assert!(
            md.contains("caller_of_retry"),
            "expansion must pull in caller_of_retry via edges"
        );
        assert!(!md.contains("unrelated"), "non-matching node must not appear");

        // Snippet must be embedded — `retry_once` lives at line 1 of src/a.rs.
        assert!(
            md.contains("fn retry_once()"),
            "snippet of retry_once should be inlined"
        );
        // The 'snippets are authoritative' hint is the agent-coordination
        // instruction; verify it's wired into the rendered output.
        assert!(md.contains("authoritative"));
    }

    #[test]
    fn build_context_empty_query() {
        let dir = tempdir().unwrap();
        let store = Store::open_or_init(&dir.path().join("e.db")).unwrap();
        let md = store.build_context("nothing_matches_here", 5, None).unwrap();
        assert!(md.contains("No matching symbols found"));
    }

    #[test]
    fn search_handles_fts5_special_chars() {
        let dir = tempdir().unwrap();
        let store = Store::open_or_init(&dir.path().join("s.db")).unwrap();
        store.upsert_node(&sample_node("crate::weird::foo")).unwrap();

        // Each of these would break unescaped FTS5 MATCH parsing.
        for q in ["foo:bar", "foo^bar", "(foo)", "NEAR foo", "foo\"bar"] {
            // Just verify no error — match results are irrelevant for the
            // safety claim.
            store.search(q, 10).expect("must not break FTS5 parsing");
        }

        // The well-formed token still works.
        let r = store.search("foo", 10).unwrap();
        assert!(r.iter().any(|n| n.symbol == "crate::weird::foo"));
    }

    #[test]
    fn search_matches_documentation_and_signature() {
        let dir = tempdir().unwrap();
        let store = Store::open_or_init(&dir.path().join("ftsdoc.db")).unwrap();
        let mut n = sample_node("crate::oblique");
        n.name = "do_thing".into();
        n.signature = Some("fn do_thing(retries: u32)".into());
        n.documentation = Some("Performs the magnificent retry dance.".into());
        store.upsert_node(&n).unwrap();

        // Doc-text token must be findable.
        let r1 = store.search("magnificent", 10).unwrap();
        assert!(r1.iter().any(|node| node.symbol == "crate::oblique"));

        // Signature token must be findable.
        let r2 = store.search("retries", 10).unwrap();
        assert!(r2.iter().any(|node| node.symbol == "crate::oblique"));
    }

    #[test]
    fn search_empty_query_returns_empty() {
        let dir = tempdir().unwrap();
        let store = Store::open_or_init(&dir.path().join("e.db")).unwrap();
        assert!(store.search("", 10).unwrap().is_empty());
        assert!(store.search("   ", 10).unwrap().is_empty());
    }

    #[test]
    fn last_run_metrics_roundtrip() {
        let dir = tempdir().unwrap();
        let store = Store::open_or_init(&dir.path().join("rm.db")).unwrap();
        assert!(store.get_last_run_metrics().unwrap().is_none());

        let m = RunMetrics {
            started_at: "2026-05-22T00:00:00Z".into(),
            finished_at: "2026-05-22T00:00:01Z".into(),
            durations_ms: Durations { total: 1234, ..Default::default() },
            scip_bytes: 42,
            indexer: "test".into(),
            mode: "full".into(),
            ..Default::default()
        };
        store.set_last_run_metrics(&m).unwrap();
        let got = store.get_last_run_metrics().unwrap().unwrap();
        assert_eq!(got.indexer, "test");
        assert_eq!(got.durations_ms.total, 1234);
        assert_eq!(got.scip_bytes, 42);
    }

    #[test]
    fn record_run_trims_to_twenty() {
        let dir = tempdir().unwrap();
        let store = Store::open_or_init(&dir.path().join("rr.db")).unwrap();

        for i in 0..25 {
            let mut m = RunMetrics::default();
            // finished_at is monotonic so DESC ordering is unambiguous.
            m.finished_at = format!("2026-05-22T00:00:{:02}Z", i);
            m.indexer = format!("run-{i}");
            store.record_run(&m).unwrap();
        }

        let recent = store.recent_runs(100).unwrap();
        assert_eq!(recent.len(), 20, "index_runs must be trimmed to 20 rows");
        // Newest first: run-24 leads.
        assert_eq!(recent[0].indexer, "run-24");
        assert_eq!(recent[19].indexer, "run-5");
    }

    #[test]
    fn count_helpers_match_explicit_inserts() {
        let dir = tempdir().unwrap();
        let store = Store::open_or_init(&dir.path().join("c.db")).unwrap();

        let mk = |sym: &str, kind: i32, file: &str| Node {
            symbol: sym.into(),
            kind,
            name: sym.into(),
            file: file.into(),
            start_line: 0,
            start_col: 0,
            end_line: 0,
            end_col: 0,
            signature: None,
            documentation: None,
            indexer: "test".into(),
        };
        store.upsert_node(&mk("a", 17, "src/a.rs")).unwrap(); // kind 17
        store.upsert_node(&mk("b", 17, "src/a.rs")).unwrap(); // kind 17
        store.upsert_node(&mk("c", 26, "src/b.rs")).unwrap(); // kind 26

        assert_eq!(store.file_count().unwrap(), 2);
        let by_kind = store.node_counts_by_kind().unwrap();
        assert_eq!(by_kind.get(&17).copied(), Some(2));
        assert_eq!(by_kind.get(&26).copied(), Some(1));

        store
            .upsert_edge(&Edge {
                src: "a".into(),
                dst: "b".into(),
                kind: 0,
                file: None,
                line: None,
            })
            .unwrap();
        store
            .upsert_edge(&Edge {
                src: "a".into(),
                dst: "c".into(),
                kind: 1,
                file: None,
                line: None,
            })
            .unwrap();
        let e_by_kind = store.edge_counts_by_kind().unwrap();
        assert_eq!(e_by_kind.get(&0).copied(), Some(1));
        assert_eq!(e_by_kind.get(&1).copied(), Some(1));
    }

    #[test]
    fn meta_roundtrip() {
        let dir = tempdir().unwrap();
        let store = Store::open_or_init(&dir.path().join("m.db")).unwrap();
        assert_eq!(store.get_meta("workspace_root").unwrap(), None);
        store.set_meta("workspace_root", "/abs/path").unwrap();
        assert_eq!(
            store.get_meta("workspace_root").unwrap().as_deref(),
            Some("/abs/path")
        );
        // Upsert overwrites.
        store.set_meta("workspace_root", "/other").unwrap();
        assert_eq!(
            store.get_meta("workspace_root").unwrap().as_deref(),
            Some("/other")
        );
    }

    #[test]
    fn impact_radius_traverses_both_call_and_impl_edges() {
        let dir = tempdir().unwrap();
        let store = Store::open_or_init(&dir.path().join("impact.db")).unwrap();

        // Graph: caller -call-> Trait,  ImplA -impl-> Trait,  outer -call-> ImplA
        //
        // impact_radius(Trait) should reach: caller (CALL), ImplA (IMPL),
        // and at depth>=2, outer (transitive CALL of ImplA).
        const KIND_CALL: i32 = 0;
        const KIND_IMPL: i32 = 1;
        for sym in ["Trait", "caller", "ImplA", "outer"] {
            store.upsert_node(&sample_node(sym)).unwrap();
        }
        let e = |src: &str, dst: &str, kind: i32| Edge {
            src: src.to_owned(),
            dst: dst.to_owned(),
            kind,
            file: None,
            line: None,
        };
        store.upsert_edge(&e("caller", "Trait", KIND_CALL)).unwrap();
        store.upsert_edge(&e("ImplA", "Trait", KIND_IMPL)).unwrap();
        store.upsert_edge(&e("outer", "ImplA", KIND_CALL)).unwrap();

        let d1 = store.impact_radius("Trait", 1).unwrap();
        let s: std::collections::HashSet<_> = d1.iter().map(String::as_str).collect();
        assert!(s.contains("caller"), "depth=1 should include CALL caller");
        assert!(s.contains("ImplA"), "depth=1 should include IMPL implementor");
        assert!(!s.contains("outer"), "depth=1 should not reach outer");

        let d2 = store.impact_radius("Trait", 2).unwrap();
        let s: std::collections::HashSet<_> = d2.iter().map(String::as_str).collect();
        assert!(s.contains("outer"), "depth=2 should follow CALL through ImplA to outer");
        assert!(!s.contains("Trait"), "seed must be excluded from the result");
    }

    #[test]
    fn open_staging_blocks_concurrent_writer() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::thread;
        use std::time::{Duration, Instant};

        let dir = tempdir().unwrap();
        let target = dir.path().join("skipper.db");
        let staging1 = Store::open_staging(&target).unwrap();

        let target_clone = target.clone();
        let second_acquired = Arc::new(AtomicBool::new(false));
        let acquired_flag = second_acquired.clone();
        let t2 = thread::spawn(move || {
            let start = Instant::now();
            let staging2 = Store::open_staging(&target_clone).unwrap();
            acquired_flag.store(true, Ordering::SeqCst);
            (start.elapsed(), staging2)
        });

        // Give the second thread time to attempt acquisition.
        thread::sleep(Duration::from_millis(150));
        assert!(
            !second_acquired.load(Ordering::SeqCst),
            "second open_staging unexpectedly acquired the lock while the first was alive",
        );

        // Releasing the first writer should unblock the second.
        staging1.swap_into_place(&target).unwrap();

        let (elapsed, _staging2) = t2.join().unwrap();
        assert!(
            elapsed >= Duration::from_millis(100),
            "expected second open_staging to block ~150 ms; got {elapsed:?}"
        );
    }
}
