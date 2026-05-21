//! Acceptance test for Phase 6 — warm incremental `ra_ap_*` sync.
//!
//! Cold-loads a tiny throwaway crate in a tempdir, then edits one source
//! file and calls `index_incremental` on the **same** indexer instance so
//! the warm `AnalysisHost` + `Vfs` stashed in `self.state` get reused.
//! Asserts that:
//!   1. The post-incremental store reflects the edit (new symbol appears,
//!      old symbol disappears).
//!   2. The warm sync is dramatically faster than the cold load — a sanity
//!      check that we're actually hitting the salsa-cached path instead of
//!      silently falling through to a full reload.
//!
//! We use a synthetic crate, not a fixture submodule: the warm-vs-cold
//! ratio is what matters here, and a tiny crate keeps the test fast in CI
//! (cold ~3s, warm <500ms on dev hardware).
//!
//! Gated to `ra-inproc` so the test is invisible without the feature.
//! Not `#[ignore]` — it should run by default to catch regressions.

#![cfg(feature = "ra-inproc")]

use std::path::Path;
use std::time::Instant;

use skipper_indexers::Indexer;
use skipper_indexers::ra_inproc::RustAnalyzerInprocIndexer;
use skipper_store::Store;

const CARGO_TOML: &str = r#"
[package]
name = "skipper_warm_fixture"
version = "0.0.0"
edition = "2021"

[lib]
path = "src/lib.rs"
"#;

const LIB_RS_BEFORE: &str = r#"
pub fn original_function() -> u32 {
    42
}

pub fn caller() -> u32 {
    original_function()
}
"#;

const LIB_RS_AFTER: &str = r#"
pub fn renamed_function() -> u32 {
    42
}

pub fn caller() -> u32 {
    renamed_function()
}
"#;

#[test]
fn warm_incremental_reflects_edit() {
    let tmp = tempfile::tempdir().expect("create tempdir");
    let workspace = tmp.path();
    let src_dir = workspace.join("src");
    std::fs::create_dir_all(&src_dir).expect("mkdir src");
    std::fs::write(workspace.join("Cargo.toml"), CARGO_TOML.trim_start())
        .expect("write Cargo.toml");
    let lib_rs = src_dir.join("lib.rs");
    std::fs::write(&lib_rs, LIB_RS_BEFORE.trim_start()).expect("write lib.rs");

    let indexer = RustAnalyzerInprocIndexer::default();
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("tokio runtime");

    // --- Cold path: full index() builds and stashes warm state.
    let cold_dir = tmp.path().join("cold");
    std::fs::create_dir_all(&cold_dir).expect("mkdir cold");
    let cold_start = Instant::now();
    let cold_scip = rt
        .block_on(indexer.index(workspace, &cold_dir))
        .expect("cold index");
    let cold_elapsed = cold_start.elapsed();

    let cold_store = ingest_into_store(
        &cold_scip,
        &indexer,
        tmp.path().join("cold.db").as_path(),
        workspace,
    );
    assert_node_exists(&cold_store, "original_function");
    assert_node_absent(&cold_store, "renamed_function");

    // --- Edit the source file on disk.
    std::fs::write(&lib_rs, LIB_RS_AFTER.trim_start()).expect("rewrite lib.rs");

    // --- Warm path: same indexer instance, so self.state is reused.
    let warm_dir = tmp.path().join("warm");
    std::fs::create_dir_all(&warm_dir).expect("mkdir warm");
    let warm_start = Instant::now();
    let warm_scip = rt
        .block_on(indexer.index_incremental(workspace, std::slice::from_ref(&lib_rs), &warm_dir))
        .expect("warm incremental");
    let warm_elapsed = warm_start.elapsed();

    let warm_store = ingest_into_store(
        &warm_scip,
        &indexer,
        tmp.path().join("warm.db").as_path(),
        workspace,
    );
    assert_node_exists(&warm_store, "renamed_function");
    assert_node_absent(&warm_store, "original_function");

    eprintln!(
        "inproc_warm: cold={cold_elapsed:?} warm={warm_elapsed:?} (workspace at {})",
        workspace.display()
    );

    // The cold load includes `cargo metadata` + sysroot discovery + proc-macro
    // server startup — even for an empty crate that's a few seconds. The warm
    // path skips all of that. A 4x speedup is a conservative floor that
    // catches "warm path silently falling through to cold reload" while
    // tolerating noisy CI hosts.
    assert!(
        warm_elapsed * 4 < cold_elapsed,
        "warm sync ({warm_elapsed:?}) should be substantially faster than cold ({cold_elapsed:?}); \
         the warm path is probably falling through to a full reload"
    );
}

/// New file appearing in the workspace must trigger cold-load even when
/// warm state exists. Without the new-file detection, `Vfs::set_file_contents`
/// silently allocates a FileId for it, but rust-analyzer's source-root
/// partition (set at `load_workspace_at` time) doesn't include it, so the
/// new symbols are invisible to the analysis.
#[test]
fn warm_incremental_cold_loads_on_new_file() {
    let tmp = tempfile::tempdir().expect("create tempdir");
    let workspace = tmp.path();
    let src_dir = workspace.join("src");
    std::fs::create_dir_all(&src_dir).expect("mkdir src");
    std::fs::write(workspace.join("Cargo.toml"), CARGO_TOML.trim_start())
        .expect("write Cargo.toml");
    let lib_rs = src_dir.join("lib.rs");
    // Initial lib.rs declares `mod added;` so the file we create later is
    // wired into the crate graph by the cold reload. Without this `mod`
    // declaration, even a cold load wouldn't see the new file.
    std::fs::write(&lib_rs, "pub mod added;\npub fn original_function() -> u32 { 42 }\n")
        .expect("write lib.rs");

    let indexer = RustAnalyzerInprocIndexer::default();
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("tokio runtime");

    let cold_dir = tmp.path().join("cold");
    std::fs::create_dir_all(&cold_dir).expect("mkdir cold");
    let _ = rt
        .block_on(indexer.index(workspace, &cold_dir))
        .expect("cold index");

    // Now create a brand new source file the indexer has never seen.
    let new_file = src_dir.join("added.rs");
    std::fs::write(&new_file, "pub fn brand_new_function() -> u32 { 7 }\n")
        .expect("write added.rs");

    let warm_dir = tmp.path().join("warm");
    std::fs::create_dir_all(&warm_dir).expect("mkdir warm");
    let warm_scip = rt
        .block_on(indexer.index_incremental(workspace, std::slice::from_ref(&new_file), &warm_dir))
        .expect("incremental sync on new file");

    let store = ingest_into_store(
        &warm_scip,
        &indexer,
        tmp.path().join("warm.db").as_path(),
        workspace,
    );
    // brand_new_function should show up in the resulting store. If the
    // warm-only path had been taken, the file's FileId would be outside
    // any source root and this assertion would fail.
    assert_node_exists(&store, "brand_new_function");
}

fn ingest_into_store(
    scip_path: &Path,
    indexer: &dyn Indexer,
    db_path: &Path,
    workspace: &Path,
) -> Store {
    let store = Store::open(db_path).expect("open store");
    store.clear().expect("clear store");
    skipper_scip::ingest_with_root(scip_path, &store, indexer.name(), Some(workspace))
        .expect("ingest scip");
    store
}

fn assert_node_exists(store: &Store, name: &str) {
    let hits = store.search(name, 50).expect("search");
    assert!(
        hits.iter().any(|n| n.name == name),
        "expected to find a node named {name:?}; got {:?}",
        hits.iter().map(|n| &n.name).collect::<Vec<_>>()
    );
}

fn assert_node_absent(store: &Store, name: &str) {
    let hits = store.search(name, 50).expect("search");
    assert!(
        !hits.iter().any(|n| n.name == name),
        "expected NOT to find a node named {name:?}; got {:?}",
        hits.iter().map(|n| &n.name).collect::<Vec<_>>()
    );
}
