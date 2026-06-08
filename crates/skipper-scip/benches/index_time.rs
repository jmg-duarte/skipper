//! Bench wall-clock for SCIP ingestion into a fresh `Store`, per fixture.
//!
//! This measures only the ingest pipeline (SCIP parse + node/edge writes +
//! impl-edge synthesis) — the rust-analyzer step is treated as fixed cost
//! and skipped via the on-disk SCIP cache that `common::indexed` populates.
//! Full-index (ra + ingest) wall times are captured separately in
//! `BENCHMARKS.md` since they're too slow for Criterion's repeated-sample model.

use std::hint::black_box;
use std::path::PathBuf;
use std::time::Duration;

use criterion::{BatchSize, BenchmarkId, Criterion, criterion_group, criterion_main};
use skipper_indexers::Indexer;
use skipper_store::Store;

#[path = "../tests/common/mod.rs"]
mod common;

fn pick_indexer() -> Box<dyn Indexer> {
    skipper_indexers::registry()
        .into_iter()
        .next()
        .expect("at least one indexer should be compiled in")
}

/// Resolve the cached `index.scip` for `fixture`. Calls `common::indexed`
/// first so the cache is primed on a cold checkout (one-time cost).
fn cached_scip(fixture: &'static str, indexer_name: &str) -> PathBuf {
    let _ = common::indexed(fixture);
    let dir_name: String = indexer_name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let path = common::workspace_root()
        .join("target/skipper-fixtures")
        .join(dir_name)
        .join(fixture)
        .join("index.scip");
    assert!(
        path.is_file(),
        "expected cached SCIP at {} (run `cargo test -p skipper-scip` first to prime the fixture cache)",
        path.display()
    );
    path
}

fn bench_ingest(c: &mut Criterion) {
    let indexer = pick_indexer();
    let mut group = c.benchmark_group("ingest");
    // Ingest takes ~hundreds of ms to a few seconds per fixture; keep
    // sample_size at criterion's minimum to bound bench wall time.
    group.sample_size(10);
    group.measurement_time(Duration::from_secs(60));

    for fixture in ["serde", "ripgrep", "tokio"] {
        let scip = cached_scip(fixture, indexer.name());
        let scip_bytes = std::fs::metadata(&scip).unwrap().len();
        let fixture_root = common::fixture_path(fixture);
        group.throughput(criterion::Throughput::Bytes(scip_bytes));
        group.bench_with_input(
            BenchmarkId::from_parameter(fixture),
            &scip,
            |b, scip_path| {
                b.iter_batched(
                    || {
                        let tmp = tempfile::tempdir().unwrap();
                        let store = Store::open_or_init(&tmp.path().join("skipper.db")).unwrap();
                        (tmp, store)
                    },
                    |(_tmp, store)| {
                        skipper_scip::ingest_with_root(
                            black_box(scip_path),
                            black_box(&store),
                            black_box(indexer.name()),
                            black_box(indexer.emits_rust_impl_descriptors()),
                            black_box(Some(fixture_root.as_path())),
                            &skipper_store::NoopProgress,
                        )
                        .unwrap();
                    },
                    BatchSize::PerIteration,
                )
            },
        );
    }
    group.finish();
}

criterion_group!(benches, bench_ingest);
criterion_main!(benches);
