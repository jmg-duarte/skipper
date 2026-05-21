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
    workspace_root().join("target/skipper-fixtures/rust-analyzer/serde/index.scip")
}

fn serde_fixture_root() -> PathBuf {
    workspace_root().join("tests/fixtures/serde")
}

fn workspace_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf()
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
    let fixture_root = serde_fixture_root();
    // Pass the serde fixture root so the derive-scan pass can read source
    // files alongside the cached SCIP and synthesize `#[derive(Trait)]` IMPL
    // edges. Without this, derive-generated impls are missed (rust-analyzer's
    // SCIP doesn't visit synthetic impl blocks).
    let workspace_root = if fixture_root.is_dir() {
        Some(fixture_root.as_path())
    } else {
        None
    };
    skipper_scip::ingest_with_root(&scip, &store, &StubIndexer, workspace_root)
        .expect("ingest succeeds");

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
    // Hand-written impls come from rust-analyzer's `impl#[X][Visitor]`
    // descriptors; `Deserialize`/`Serialize` get the bulk of theirs from the
    // separate derive-attribute scan below.
    let trait_sym = "rust-analyzer cargo serde_core 1.0.228 de/Visitor#";
    let implementors = store.edges_to(trait_sym, KIND_IMPL).unwrap();
    assert!(
        implementors.len() >= 20,
        "expected ≥ 20 IMPL edges pointing at {trait_sym}, got {}",
        implementors.len()
    );

    // Derive-driven IMPL edges: `synthesize_derive_impl_edges` reads source
    // files for each SCIP document and emits one edge per
    // `#[derive(Trait)]`-over-`struct|enum|union` pair. Without this pass we'd
    // only see hand-written impls (~5 for Deserialize, ~3 for Serialize) since
    // rust-analyzer's SCIP doesn't traverse derive-macro expansions.
    //
    // The current fixture (serde 1.0.228 + test_suite) yields ~218 Deserialize
    // and ~184 Serialize impls combined; thresholds picked at ≥ 100 each give
    // ~2× headroom for derive-count drift across serde bumps.
    let deser = store
        .edges_to(
            "rust-analyzer cargo serde_core 1.0.228 de/Deserialize#",
            KIND_IMPL,
        )
        .unwrap();
    let ser = store
        .edges_to(
            "rust-analyzer cargo serde_core 1.0.228 ser/Serialize#",
            KIND_IMPL,
        )
        .unwrap();
    assert!(
        deser.len() >= 100,
        "expected ≥ 100 IMPL edges to serde_core's Deserialize (hand-written + \
         derive-synthesized), got {}",
        deser.len()
    );
    assert!(
        ser.len() >= 100,
        "expected ≥ 100 IMPL edges to serde_core's Serialize, got {}",
        ser.len()
    );
}
