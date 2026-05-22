use std::path::{Path, PathBuf};

#[async_trait::async_trait]
pub trait Indexer: Send + Sync {
    /// Stable identifier, e.g. "rust-analyzer/binary".
    fn name(&self) -> &'static str;

    /// Does this workspace look like something I can index?
    /// e.g. `RustAnalyzerBinaryIndexer` checks for `Cargo.toml`.
    fn detect(&self, workspace: &Path) -> bool;

    /// File extensions this indexer claims. Used by the watcher
    /// to route changes to the right indexer.
    fn extensions(&self) -> &'static [&'static str];

    /// Run a full index. Return path to emitted `.scip` file.
    async fn index(&self, workspace: &Path, out_dir: &Path) -> anyhow::Result<PathBuf>;

    /// Optional incremental. Default re-runs full index.
    async fn index_incremental(
        &self,
        workspace: &Path,
        _changed: &[PathBuf],
        out_dir: &Path,
    ) -> anyhow::Result<PathBuf> {
        self.index(workspace, out_dir).await
    }
}
