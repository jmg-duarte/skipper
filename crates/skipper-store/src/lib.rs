use std::collections::{HashSet, VecDeque};
use std::fs::File;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use rusqlite::{Connection, params};

const SCHEMA: &str = include_str!("schema.sql");

pub struct Store {
    conn: Connection,
    path: PathBuf,
    /// Advisory lock held for the lifetime of a staging `Store`. `None` for
    /// regular (read/query) opens. Released on drop.
    _lock: Option<File>,
}

#[derive(Debug)]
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

impl Store {
    pub fn open(path: &Path) -> Result<Self> {
        let conn = Connection::open(path)?;
        conn.execute_batch(
            "PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL; PRAGMA cache_size=10000;",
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

    /// Open a fresh staging DB at `<target>.tmp`, holding an exclusive advisory
    /// lock on `<target>.lock` for the lifetime of the returned `Store`.
    ///
    /// Any prior staging file is removed first (including WAL/SHM sidecars).
    /// Writes go into the staging DB until you call [`Store::commit_swap`] to
    /// atomically replace `target`. The lock serializes concurrent writers
    /// (e.g. `skipper sync` racing the MCP server's watcher), preventing two
    /// writers from clobbering each other's staging file.
    ///
    /// This call **blocks** if another writer holds the lock; for tests or
    /// non-blocking probes, use [`Store::try_open_staging`].
    pub fn open_staging(target: &Path) -> Result<Self> {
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
        let mut store = Self::open(&staging)?;
        store._lock = Some(lock);
        Ok(store)
    }

    /// Atomically replace `target` with the staging DB.
    ///
    /// Consumes the staging `Store` so the connection is closed before rename.
    /// Any old WAL/SHM sidecars next to `target` are removed so a stale WAL
    /// doesn't get reapplied on top of the new file.
    pub fn commit_swap(self, target: &Path) -> Result<()> {
        let staging_path = self.path.clone();
        drop(self);
        // Drop sidecars belonging to the old target first; the staging DB was
        // opened in WAL mode but a fresh checkpoint on close means the swapped
        // file is self-contained, so we don't need to move its sidecars too.
        remove_sidecars(target)?;
        remove_sidecars(&staging_path)?;
        std::fs::rename(&staging_path, target).with_context(|| {
            format!(
                "renaming {} -> {}",
                staging_path.display(),
                target.display()
            )
        })?;
        Ok(())
    }

    pub fn execute_batch(&self, sql: &str) -> Result<()> {
        self.conn.execute_batch(sql)?;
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

    pub fn clear(&self) -> Result<()> {
        self.conn.execute_batch(
            "BEGIN; DELETE FROM edges; DELETE FROM nodes; DELETE FROM meta; COMMIT;",
        )?;
        Ok(())
    }

    pub fn upsert_node(&self, n: &Node) -> Result<()> {
        self.conn.execute(
            "INSERT OR REPLACE INTO nodes \
             (symbol, kind, name, file, start_line, start_col, end_line, end_col, signature, documentation, indexer) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
            params![
                n.symbol, n.kind, n.name, n.file,
                n.start_line, n.start_col, n.end_line, n.end_col,
                n.signature, n.documentation, n.indexer
            ],
        )?;
        Ok(())
    }

    pub fn upsert_edge(&self, e: &Edge) -> Result<()> {
        self.conn.execute(
            "INSERT OR IGNORE INTO edges (src, dst, kind, file, line) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                e.src,
                e.dst,
                e.kind,
                e.file.as_deref().unwrap_or(""),
                e.line.unwrap_or(-1)
            ],
        )?;
        Ok(())
    }

    pub fn search(&self, query: &str, limit: usize) -> Result<Vec<Node>> {
        // SCIP `Local` kind: deprioritize so traits/functions surface ahead of
        // shadowed local variables that happen to share a name.
        const KIND_LOCAL: i32 = 61;
        let pattern = format!("{query}*");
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

    fn bfs(&self, start: &str, depth: u32, forward: bool) -> Result<Vec<Edge>> {
        let mut visited = HashSet::new();
        let mut queue = VecDeque::new();
        let mut result = Vec::new();

        visited.insert(start.to_owned());
        queue.push_back((start.to_owned(), 0u32));

        let sql_fwd = "SELECT src, dst, kind, file, line FROM edges WHERE src = ?1";
        let sql_rev = "SELECT src, dst, kind, file, line FROM edges WHERE dst = ?1";

        while let Some((sym, d)) = queue.pop_front() {
            if d >= depth {
                continue;
            }
            let sql = if forward { sql_fwd } else { sql_rev };
            let mut stmt = self.conn.prepare_cached(sql)?;
            let edges: Vec<Edge> = stmt
                .query_map([&sym], row_to_edge)?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            for edge in edges {
                let next = if forward {
                    edge.dst.clone()
                } else {
                    edge.src.clone()
                };
                if visited.insert(next.clone()) {
                    queue.push_back((next, d + 1));
                }
                result.push(edge);
            }
        }
        Ok(result)
    }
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
/// 1. `commit_swap` renames a fresh inode into place; `flock` binds to the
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
    fn commit_swap_replaces_target_atomically() {
        let dir = tempdir().unwrap();
        let target = dir.path().join("skipper.db");

        // Seed the live DB with an old node.
        {
            let live = Store::open(&target).unwrap();
            live.upsert_node(&sample_node("old::node")).unwrap();
        }

        // Stage new content and swap.
        let staging = Store::open_staging(&target).unwrap();
        staging.upsert_node(&sample_node("new::node")).unwrap();
        staging.commit_swap(&target).unwrap();

        // Staging path is gone; target has the new data.
        assert!(!staging_path(&target).exists());
        let reopened = Store::open(&target).unwrap();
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
        staging.commit_swap(&target).unwrap();

        // Lock should be released after commit_swap consumed the staging Store.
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
        staging1.commit_swap(&target).unwrap();

        let (elapsed, _staging2) = t2.join().unwrap();
        assert!(
            elapsed >= Duration::from_millis(100),
            "expected second open_staging to block ~150 ms; got {elapsed:?}"
        );
    }
}
