//! Verifies that `skipper_scip::ingest` synthesizes IMPL edges from
//! rust-analyzer's SCIP output. rust-analyzer never emits
//! `is_implementation` relationship rows — instead it encodes the impl block
//! structurally in the symbol descriptor (`impl#[X][T]…`). This test ingests
//! a pre-built SCIP for the `serde` fixture and asserts the synthesis
//! produces enough edges to make `impact_radius` meaningful for traits.
//!
//! Requires the cached SCIP at
//! `target/skipper-fixtures/rust-analyzer/serde/index.scip`. To populate it,
//! run the (slow) `serde_quality` test once with `--include-ignored`.

mod common;

use std::path::{Path, PathBuf};

use async_trait::async_trait;
use skipper_core::Indexer;
use skipper_store::Store;
use tempfile::tempdir;

// Mirror of skipper-scip's private constant.
const KIND_IMPL: i32 = 1;

struct StubIndexer;

#[async_trait]
impl Indexer for StubIndexer {
    fn name(&self) -> &'static str {
        "rust-analyzer"
    }
    fn detect(&self, _workspace: &Path) -> bool {
        true
    }
    fn extensions(&self) -> &'static [&'static str] {
        &["rs"]
    }
    async fn index(&self, _workspace: &Path, out_dir: &Path) -> anyhow::Result<PathBuf> {
        Ok(out_dir.join("index.scip"))
    }
}

fn cached_serde_scip() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .join("target/skipper-fixtures/rust-analyzer/serde/index.scip")
}

#[test]
fn serde_impl_edges_synthesized() {
    let scip = cached_serde_scip();
    if !scip.exists() {
        eprintln!(
            "skipping: cached SCIP not found at {}; \
             run `cargo test -p skipper-scip --test index_quality serde -- --include-ignored` once",
            scip.display()
        );
        return;
    }

    let dir = tempdir().unwrap();
    let db_path = if let Ok(p) = std::env::var("SKIPPER_DEBUG_DB") {
        std::path::PathBuf::from(p)
    } else {
        dir.path().join("serde.db")
    };
    let _ = std::fs::remove_file(&db_path);
    let store = Store::open(&db_path).unwrap();
    skipper_scip::ingest(&scip, &store, &StubIndexer).expect("ingest succeeds");

    let impl_count = store.edge_count_by_kind(KIND_IMPL).unwrap();
    assert!(
        impl_count >= 100,
        "expected ≥ 100 IMPL edges from serde, got {impl_count}"
    );

    // The existing serde fixture assertions (search / node / callers / callees)
    // must still pass after the impl-edge synthesis runs alongside the main
    // ingest. They're written against the same SCIP we just consumed.
    let expected = common::load_expected("serde");
    common::run_expected("serde-reingested", &store, &expected);

    // Spot-check: `Visitor` is the trait serde implements by hand the most.
    // (`Deserialize` itself is largely `#[derive]`-generated and the derive
    // macro doesn't expand under rust-analyzer's SCIP run, so only the
    // hand-written impls show up there.)
    let trait_sym = "rust-analyzer cargo serde_core 1.0.228 de/Visitor#";
    let implementors = store.edges_to(trait_sym, KIND_IMPL).unwrap();
    assert!(
        implementors.len() >= 20,
        "expected ≥ 20 IMPL edges pointing at {trait_sym}, got {}",
        implementors.len()
    );

    // And sanity-check the `Deserialize` trait is reachable — the
    // shadowing-package fix means hand-written impls now route to
    // serde_core's real trait instead of serde_test_suite's fake.
    let deser = store
        .edges_to(
            "rust-analyzer cargo serde_core 1.0.228 de/Deserialize#",
            KIND_IMPL,
        )
        .unwrap();
    assert!(
        deser.len() >= 5,
        "expected ≥ 5 hand-written impls of serde_core's Deserialize trait, got {}",
        deser.len()
    );
}
