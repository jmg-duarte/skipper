use skipper_core::Indexer;

#[cfg(feature = "rust-analyzer")]
pub mod rust_analyzer;

pub fn registry() -> Vec<Box<dyn Indexer>> {
    let mut out: Vec<Box<dyn Indexer>> = Vec::new();
    #[cfg(feature = "rust-analyzer")]
    out.push(Box::new(rust_analyzer::RustAnalyzerIndexer));
    out
}
