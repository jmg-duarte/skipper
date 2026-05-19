use std::collections::{HashSet, VecDeque};
use std::path::Path;

use anyhow::Result;
use rusqlite::{Connection, params};

const SCHEMA: &str = include_str!("schema.sql");

pub struct Store {
    conn: Connection,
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
        Ok(Self { conn })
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
