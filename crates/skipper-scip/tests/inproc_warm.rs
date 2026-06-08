//! Acceptance test for warm incremental `ra_ap_*` sync.
//!
//! Cold-loads a tiny throwaway crate, edits a source file, then calls
//! `index_incremental` on the **same** indexer instance so the warm
//! `AnalysisHost` + `Vfs` stashed in `self.state` get reused. Asserts:
//!   1. The post-incremental store reflects the edit (new symbol appears,
//!      old symbol disappears).
//!   2. `RustAnalyzerInprocIndexer::cold_load_count` stays at 1 across the
//!      warm sync — proving we hit the salsa-cached path instead of silently
//!      cold-falling-through. (Replaces an earlier wall-time ratio assertion
//!      that was flaky on loaded CI.)
//!
//! Gated to `ra-inproc` so the test is invisible without the feature.

#![cfg(feature = "ra-inproc")]

use std::path::Path;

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
    let cold_scip = rt
        .block_on(indexer.index(workspace, &cold_dir))
        .expect("cold index");
    assert_eq!(indexer.cold_load_count(), 1, "expected exactly one cold load");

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
    let warm_scip = rt
        .block_on(indexer.index_incremental(workspace, std::slice::from_ref(&lib_rs), &warm_dir))
        .expect("warm incremental");
    // The whole point of the warm path is that it does NOT cold-fall-through.
    // A wall-time ratio used to gatekeep this and was flaky on loaded CI;
    // the instrumentation counter is deterministic instead.
    assert_eq!(
        indexer.cold_load_count(),
        1,
        "warm sync should reuse the warm state, not cold-fall-through"
    );

    let warm_store = ingest_into_store(
        &warm_scip,
        &indexer,
        tmp.path().join("warm.db").as_path(),
        workspace,
    );
    assert_node_exists(&warm_store, "renamed_function");
    assert_node_absent(&warm_store, "original_function");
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
    let store = Store::open_or_init(db_path).expect("open store");
    store.clear().expect("clear store");
    skipper_scip::ingest_with_root(
        scip_path,
        &store,
        indexer.name(),
        indexer.emits_rust_impl_descriptors(),
        Some(workspace),
        &skipper_store::NoopProgress,
    )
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
