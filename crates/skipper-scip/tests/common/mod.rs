// Each test file pulls this module in via `mod common;`, but typically only
// uses a subset of the helpers — silence the dead_code warnings that result.
#![allow(dead_code)]

use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};

use anyhow::{Context, Result};
use serde::Deserialize;
use skipper_indexers::Indexer;
use skipper_store::Store;

pub fn workspace_root() -> PathBuf {
    // CARGO_MANIFEST_DIR is .../crates/skipper-scip; workspace root is two up.
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf()
}

pub fn fixture_path(name: &str) -> PathBuf {
    workspace_root().join("tests/fixtures").join(name)
}

pub struct FixtureStore(pub Mutex<Store>);

/// Returns a process-lifetime cached `Store` for the named fixture.
///
/// On first call: invokes the registered indexer (rust-analyzer) on the
/// fixture and ingests the SCIP into `target/skipper-fixtures/<name>/skipper.db`.
/// On subsequent calls: reuses the cached DB if it's populated.
///
/// Panics with a helpful message if the fixture submodule isn't initialized.
pub fn indexed(name: &'static str) -> &'static FixtureStore {
    static SERDE: OnceLock<FixtureStore> = OnceLock::new();
    static RIPGREP: OnceLock<FixtureStore> = OnceLock::new();
    static TOKIO: OnceLock<FixtureStore> = OnceLock::new();
    static ITSDANGEROUS: OnceLock<FixtureStore> = OnceLock::new();
    static REQUESTS: OnceLock<FixtureStore> = OnceLock::new();
    static DJANGO: OnceLock<FixtureStore> = OnceLock::new();
    static ZOD: OnceLock<FixtureStore> = OnceLock::new();
    static RXJS: OnceLock<FixtureStore> = OnceLock::new();

    let cell = match name {
        "serde" => &SERDE,
        "ripgrep" => &RIPGREP,
        "tokio" => &TOKIO,
        "itsdangerous" => &ITSDANGEROUS,
        "requests" => &REQUESTS,
        "django" => &DJANGO,
        "zod" => &ZOD,
        "rxjs" => &RXJS,
        other => panic!("unknown fixture: {other}"),
    };
    cell.get_or_init(|| match build(name) {
        Ok(fs) => fs,
        Err(e) => panic!("failed to build fixture store for {name}: {e:#}"),
    })
}

fn build(name: &str) -> Result<FixtureStore> {
    let fixture = ensure_fixture(name)?;
    let indexers = skipper_indexers::registry();
    let indexer = indexers
        .into_iter()
        .find(|i| i.detect(&fixture))
        .with_context(|| {
            format!(
                "no compiled indexer recognized fixture at {}",
                fixture.display()
            )
        })?;
    build_with(name, &*indexer)
}

/// Build a `FixtureStore` against an explicitly chosen indexer.
///
/// Looks up the indexer in `skipper_indexers::registry()` by `name()`, then
/// runs it against the fixture. The on-disk DB lives at
/// `target/skipper-fixtures/<indexer-name>/<fixture>/skipper.db` so the
/// binary vs in-process variants don't trample each other.
pub fn indexed_with(name: &str, indexer_name: &str) -> Result<FixtureStore> {
    let indexers = skipper_indexers::registry();
    let indexer = indexers
        .into_iter()
        .find(|i| i.name() == indexer_name)
        .with_context(|| {
            format!("indexer {indexer_name:?} not present in registry")
        })?;
    build_with(name, &*indexer)
}

fn build_with(name: &str, indexer: &dyn Indexer) -> Result<FixtureStore> {
    let fixture = ensure_fixture(name)?;
    if !indexer.detect(&fixture) {
        anyhow::bail!(
            "indexer {:?} does not recognize fixture at {}",
            indexer.name(),
            fixture.display()
        );
    }

    let cache_dir = workspace_root()
        .join("target/skipper-fixtures")
        .join(indexer_dir_name(indexer.name()))
        .join(name);
    std::fs::create_dir_all(&cache_dir)?;
    let db_path = cache_dir.join("skipper.db");

    if db_path.exists() {
        let store = Store::open_or_init(&db_path)?;
        if store.node_count().unwrap_or(0) > 0 {
            return Ok(FixtureStore(Mutex::new(store)));
        }
    }

    let store = Store::open_or_init(&db_path)?;
    store.clear()?;

    // Reuse a cached `index.scip` from a prior run if one is still on disk —
    // re-running rust-analyzer takes ~30s per fixture, while a re-ingest is
    // sub-second. To pick up ingest-code changes, drop just the `skipper.db`
    // files under `target/skipper-fixtures/`; the SCIP stays fresh enough.
    // Force a rust-analyzer re-run with `SKIPPER_FIXTURE_REFRESH=1`.
    let cached_scip = cache_dir.join("index.scip");
    let refresh = std::env::var("SKIPPER_FIXTURE_REFRESH").is_ok();
    let scip_path = if cached_scip.is_file() && !refresh {
        cached_scip
    } else {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        rt.block_on(indexer.index(&fixture, &cache_dir))
            .with_context(|| {
                format!(
                    "indexing fixture {name} with {:?} failed",
                    indexer.name()
                )
            })?
    };

    skipper_scip::ingest_with_root(
        &scip_path,
        &store,
        indexer.name(),
        indexer.emits_rust_impl_descriptors(),
        Some(&fixture),
        &skipper_store::NoopProgress,
    )
    .with_context(|| format!("ingesting SCIP for {name} failed"))?;

    Ok(FixtureStore(Mutex::new(store)))
}

fn ensure_fixture(name: &str) -> Result<PathBuf> {
    let fixture = fixture_path(name);
    // An uninitialized submodule leaves an empty directory; a populated one has
    // files. Check for any entry rather than a language-specific marker (e.g.
    // `Cargo.toml`) so the helper serves Rust and Python fixtures alike.
    let initialized = std::fs::read_dir(&fixture)
        .map(|mut d| d.next().is_some())
        .unwrap_or(false);
    if !initialized {
        anyhow::bail!(
            "fixture {name} not initialized at {}; run `git submodule update --init --recursive`",
            fixture.display()
        );
    }
    Ok(fixture)
}

fn indexer_dir_name(name: &str) -> String {
    name.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

// -------------------- expected.toml schema --------------------

#[derive(Debug, Deserialize, Default)]
pub struct Expected {
    #[serde(default)]
    pub search: Vec<SearchAssertion>,
    #[serde(default)]
    pub node: Vec<NodeAssertion>,
    #[serde(default)]
    pub callers: Vec<EdgesAssertion>,
    #[serde(default)]
    pub callees: Vec<EdgesAssertion>,
    #[serde(default)]
    pub impact: Vec<ImpactAssertion>,
    #[serde(default)]
    pub context: Vec<ContextAssertion>,
}

#[derive(Debug, Deserialize)]
pub struct SearchAssertion {
    pub query: String,
    /// Substring that must appear in at least one matching symbol.
    #[serde(default)]
    pub must_find_symbol_containing: Option<String>,
    #[serde(default)]
    pub min_results: Option<usize>,
}

#[derive(Debug, Deserialize)]
pub struct NodeAssertion {
    pub symbol: String,
    #[serde(default)]
    pub file_contains: Option<String>,
    /// One-based start line (matches user-facing display).
    #[serde(default)]
    pub start_line_1based: Option<i32>,
}

#[derive(Debug, Deserialize)]
pub struct EdgesAssertion {
    pub symbol: String,
    #[serde(default)]
    pub depth: Option<u32>,
    #[serde(default)]
    pub min_count: Option<usize>,
    /// Substring that must appear in at least one edge's src/dst symbol.
    #[serde(default)]
    pub must_include_symbol_containing: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct ImpactAssertion {
    pub symbol: String,
    #[serde(default)]
    pub depth: Option<u32>,
    #[serde(default)]
    pub min_count: Option<usize>,
    /// Substring that must appear in at least one impacted symbol.
    #[serde(default)]
    pub must_include_symbol_containing: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct ContextAssertion {
    pub task: String,
    #[serde(default)]
    pub max_nodes: Option<usize>,
    /// Substrings that must all appear in the rendered markdown.
    #[serde(default)]
    pub must_contain: Vec<String>,
}

pub fn load_expected(fixture_name: &str) -> Expected {
    let path = workspace_root()
        .join("tests/fixtures/expected")
        .join(format!("{fixture_name}.toml"));
    let text = std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
    toml::from_str(&text).unwrap_or_else(|e| panic!("parse {}: {e}", path.display()))
}

// -------------------- assertion runner --------------------

pub fn run_expected(name: &str, store: &Store, expected: &Expected) {
    let mut failures: Vec<String> = Vec::new();

    for a in &expected.search {
        let limit = a.min_results.unwrap_or(20).max(20);
        let nodes = match store.search(&a.query, limit) {
            Ok(n) => n,
            Err(e) => {
                failures.push(format!("search({:?}) errored: {e}", a.query));
                continue;
            }
        };
        if let Some(min) = a.min_results
            && nodes.len() < min
        {
            failures.push(format!(
                "search({:?}): got {} results, need at least {min}",
                a.query,
                nodes.len()
            ));
        }
        if let Some(needle) = &a.must_find_symbol_containing
            && !nodes.iter().any(|n| n.symbol.contains(needle))
        {
            failures.push(format!(
                "search({:?}): no result contains {:?}; got {:?}",
                a.query,
                needle,
                nodes.iter().map(|n| &n.symbol).collect::<Vec<_>>()
            ));
        }
    }

    for a in &expected.node {
        match store.node(&a.symbol) {
            Ok(Some(n)) => {
                if let Some(needle) = &a.file_contains
                    && !n.file.contains(needle)
                {
                    failures.push(format!(
                        "node({:?}): file {:?} does not contain {:?}",
                        a.symbol, n.file, needle
                    ));
                }
                if let Some(want_1based) = a.start_line_1based {
                    let got_1based = n.start_line + 1;
                    if got_1based != want_1based {
                        failures.push(format!(
                            "node({:?}): start_line {} != expected {}",
                            a.symbol, got_1based, want_1based
                        ));
                    }
                }
            }
            Ok(None) => failures.push(format!("node({:?}): not found", a.symbol)),
            Err(e) => failures.push(format!("node({:?}): errored: {e}", a.symbol)),
        }
    }

    let traverse = |edges_assertions: &[EdgesAssertion], kind: &str| -> Vec<String> {
        let mut out = Vec::new();
        for a in edges_assertions {
            let depth = a.depth.unwrap_or(3);
            let edges = if kind == "callers" {
                store.callers(&a.symbol, depth)
            } else {
                store.callees(&a.symbol, depth)
            };
            let edges = match edges {
                Ok(e) => e,
                Err(e) => {
                    out.push(format!("{kind}({:?}): errored: {e}", a.symbol));
                    continue;
                }
            };
            if let Some(min) = a.min_count
                && edges.len() < min
            {
                out.push(format!(
                    "{kind}({:?}): got {} edges, need at least {min}",
                    a.symbol,
                    edges.len()
                ));
            }
            if let Some(needle) = &a.must_include_symbol_containing
                && !edges
                    .iter()
                    .any(|e| e.src.contains(needle) || e.dst.contains(needle))
            {
                out.push(format!(
                    "{kind}({:?}): no edge contains {:?}",
                    a.symbol, needle
                ));
            }
        }
        out
    };

    failures.extend(traverse(&expected.callers, "callers"));
    failures.extend(traverse(&expected.callees, "callees"));

    for a in &expected.impact {
        let depth = a.depth.unwrap_or(3);
        let impacted = match store.impact_radius(&a.symbol, depth) {
            Ok(v) => v,
            Err(e) => {
                failures.push(format!("impact({:?}): errored: {e}", a.symbol));
                continue;
            }
        };
        if let Some(min) = a.min_count
            && impacted.len() < min
        {
            failures.push(format!(
                "impact({:?}, depth={depth}): got {} symbols, need at least {min}",
                a.symbol,
                impacted.len()
            ));
        }
        if let Some(needle) = &a.must_include_symbol_containing
            && !impacted.iter().any(|s| s.contains(needle))
        {
            failures.push(format!(
                "impact({:?}): no symbol contains {:?}",
                a.symbol, needle
            ));
        }
    }

    for a in &expected.context {
        let max_nodes = a.max_nodes.unwrap_or(8);
        let md = match store.build_context(&a.task, max_nodes, None) {
            Ok(s) => s,
            Err(e) => {
                failures.push(format!("context({:?}): errored: {e}", a.task));
                continue;
            }
        };
        for needle in &a.must_contain {
            if !md.contains(needle) {
                failures.push(format!(
                    "context({:?}): rendered markdown missing {:?}",
                    a.task, needle
                ));
            }
        }
    }

    if !failures.is_empty() {
        panic!(
            "fixture {name}: {} assertion(s) failed:\n  - {}",
            failures.len(),
            failures.join("\n  - ")
        );
    }
}

