mod indexer;
pub use indexer::Indexer;

#[cfg(feature = "ra-binary")]
pub mod ra_binary;

#[cfg(feature = "ra-inproc")]
pub mod ra_inproc;

#[cfg(feature = "scip-python")]
pub mod scip_python;

#[cfg(feature = "scip-typescript")]
pub mod scip_typescript;

/// Indexers available to the watcher and CLI. Order matters: callers pick
/// the first to `detect()` the workspace, so `ra-inproc` is listed before
/// the binary indexer when both are compiled in, and the Rust indexers come
/// before language indexers like `scip-python` so Rust wins detection ties in
/// a polyglot repo (the v1 single-indexer-per-workspace model).
#[allow(clippy::vec_init_then_push)]
pub fn registry() -> Vec<Box<dyn Indexer>> {
    let mut out: Vec<Box<dyn Indexer>> = Vec::new();
    #[cfg(feature = "ra-inproc")]
    out.push(Box::new(ra_inproc::RustAnalyzerInprocIndexer::default()));
    #[cfg(feature = "ra-binary")]
    out.push(Box::new(ra_binary::RustAnalyzerBinaryIndexer));
    #[cfg(feature = "scip-python")]
    out.push(Box::new(scip_python::ScipPythonIndexer));
    #[cfg(feature = "scip-typescript")]
    out.push(Box::new(scip_typescript::ScipTypescriptIndexer));
    out
}
