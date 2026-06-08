use std::path::{Path, PathBuf};

use anyhow::Result;
use async_trait::async_trait;
use skipper_indexers::Indexer;
use skipper_store::Store;
use tempfile::tempdir;

const GOLDEN_SCIP: &str =
    concat!(env!("CARGO_MANIFEST_DIR"), "/../../tests/fixtures/golden/index.scip");

struct MockIndexer;

#[async_trait]
impl Indexer for MockIndexer {
    fn name(&self) -> &'static str {
        "mock"
    }

    fn detect(&self, _workspace: &Path) -> bool {
        true
    }

    fn extensions(&self) -> &'static [&'static str] {
        &["rs"]
    }

    // The golden fixture is real rust-analyzer SCIP, so it carries
    // `impl#[X][T]` descriptors — declare the capability so synthesis runs.
    fn emits_rust_impl_descriptors(&self) -> bool {
        true
    }

    async fn index(&self, _workspace: &Path, out_dir: &Path) -> Result<PathBuf> {
        let dst = out_dir.join("index.scip");
        tokio::fs::copy(GOLDEN_SCIP, &dst).await?;
        Ok(dst)
    }
}

#[tokio::test]
async fn ingest_through_mock_indexer_populates_store() {
    let dir = tempdir().unwrap();
    let store = Store::open_or_init(&dir.path().join("test.db")).unwrap();

    let indexer = MockIndexer;
    let scip_path = indexer
        .index(dir.path(), dir.path())
        .await
        .expect("mock index() should copy the golden SCIP");

    skipper_scip::ingest(
        &scip_path,
        &store,
        indexer.name(),
        indexer.emits_rust_impl_descriptors(),
    )
    .expect("ingest should succeed");

    let nodes = store.node_count().unwrap();
    let edges = store.edge_count().unwrap();
    assert!(nodes > 0, "expected nodes from golden fixture, got {nodes}");
    assert!(edges > 0, "expected edges from golden fixture, got {edges}");

    // Verify indexer.name() flows through to stored rows.
    let any_node = store
        .search("ingest", 1)
        .unwrap()
        .into_iter()
        .next()
        .expect("golden fixture should contain symbol matching 'ingest'");
    assert_eq!(any_node.indexer, "mock");
}
