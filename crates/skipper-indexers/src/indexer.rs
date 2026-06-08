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

    /// Whether this indexer's SCIP encodes trait impls as rust-analyzer-style
    /// `impl#[X][T]` symbol descriptors (and leans on `#[derive(...)]` in
    /// source) rather than emitting standard SCIP `is_implementation`
    /// relationships. When `true`, ingest runs extra passes to recover those
    /// IMPL edges; standard SCIP indexers (scip-python, scip-typescript) emit
    /// the relationships directly, so they leave this `false`.
    ///
    /// This is the typed capability the ingest layer keys off of — it must not
    /// sniff `name()`, which is human-facing metadata in another crate.
    fn emits_rust_impl_descriptors(&self) -> bool {
        false
    }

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
