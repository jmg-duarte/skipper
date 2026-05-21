mod indexer;
pub use indexer::Indexer;

#[cfg(feature = "rust-analyzer")]
pub mod rust_analyzer;

#[cfg(feature = "ra-inproc")]
pub mod ra_inproc;

/// Indexers available to the watcher and CLI. Order matters: callers pick
/// the first to `detect()` the workspace, so `ra-inproc` is listed before
/// the binary indexer when both are compiled in.
#[allow(clippy::vec_init_then_push)]
pub fn registry() -> Vec<Box<dyn Indexer>> {
    let mut out: Vec<Box<dyn Indexer>> = Vec::new();
    #[cfg(feature = "ra-inproc")]
    out.push(Box::new(ra_inproc::RustAnalyzerInprocIndexer::default()));
    #[cfg(feature = "rust-analyzer")]
    out.push(Box::new(rust_analyzer::RustAnalyzerIndexer));
    out
}
