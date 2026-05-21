//! Criterion benches for `Store` query methods against the three pinned
//! fixtures (`serde`, `ripgrep`, `tokio`).
//!
//! Reuses the cached fixture DBs under `target/skipper-fixtures/<indexer>/<fixture>/`
//! that `tests/common/mod.rs` produces — first `cargo test` run primes the cache,
//! `cargo bench` reads it.

use std::hint::black_box;
use std::time::Duration;

use criterion::{BenchmarkId, Criterion, criterion_group, criterion_main};
use skipper_store::Store;

#[path = "../tests/common/mod.rs"]
mod common;

fn bench_store(c: &mut Criterion) {
    for fixture in ["serde", "ripgrep", "tokio"] {
        let fs = common::indexed(fixture);
        let store_guard = fs.0.lock().unwrap();
        let store: &Store = &store_guard;

        bench_search(c, fixture, store);
        bench_node(c, fixture, store);
        bench_callers_callees(c, fixture, store);
        bench_impact(c, fixture, store);
        bench_context(c, fixture, store);
    }
}

fn search_queries(fixture: &str) -> &'static [&'static str] {
    match fixture {
        "serde" => &["Deserialize", "Serializer", "Visitor"],
        "ripgrep" => &["WalkBuilder", "Matcher", "Searcher"],
        "tokio" => &["Runtime", "JoinHandle", "spawn"],
        _ => unreachable!(),
    }
}

fn node_symbols(fixture: &str) -> &'static [&'static str] {
    match fixture {
        "serde" => &[
            "rust-analyzer cargo serde_core 1.0.228 de/Deserialize#",
            "rust-analyzer cargo serde_core 1.0.228 de/Visitor#",
        ],
        "ripgrep" => &[
            "rust-analyzer cargo ignore 0.4.24 walk/WalkBuilder#",
            "rust-analyzer cargo ignore 0.4.24 walk/impl#[WalkBuilder]build().",
        ],
        "tokio" => &[
            "rust-analyzer cargo tokio 1.51.3 runtime/runtime/Runtime#",
            "rust-analyzer cargo tokio 1.51.3 task/spawn/spawn().",
        ],
        _ => unreachable!(),
    }
}

/// (label, symbol, depth) tuples for callers/callees/impact benches.
fn edge_seeds(fixture: &str) -> &'static [(&'static str, &'static str, u32)] {
    match fixture {
        "serde" => &[
            (
                "Visitor::visit_str",
                "rust-analyzer cargo serde_core 1.0.228 de/Visitor#visit_str().",
                3,
            ),
            (
                "Serializer::serialize_str",
                "rust-analyzer cargo serde_core 1.0.228 ser/Serializer#serialize_str().",
                3,
            ),
        ],
        "ripgrep" => &[(
            "WalkBuilder::build",
            "rust-analyzer cargo ignore 0.4.24 walk/impl#[WalkBuilder]build().",
            3,
        )],
        "tokio" => &[
            (
                "tokio::spawn",
                "rust-analyzer cargo tokio 1.51.3 task/spawn/spawn().",
                3,
            ),
            (
                "Runtime::block_on",
                "rust-analyzer cargo tokio 1.51.3 runtime/runtime/impl#[Runtime]block_on().",
                3,
            ),
        ],
        _ => unreachable!(),
    }
}

fn impact_seeds(fixture: &str) -> &'static [(&'static str, &'static str, u32)] {
    match fixture {
        "serde" => &[
            // Trait with ≈38 implementors — exercises reverse BFS across IMPL edges.
            (
                "Visitor#@1",
                "rust-analyzer cargo serde_core 1.0.228 de/Visitor#",
                1,
            ),
            (
                "Visitor#@3",
                "rust-analyzer cargo serde_core 1.0.228 de/Visitor#",
                3,
            ),
        ],
        "ripgrep" => &[(
            "WalkBuilder::build@3",
            "rust-analyzer cargo ignore 0.4.24 walk/impl#[WalkBuilder]build().",
            3,
        )],
        "tokio" => &[
            (
                "spawn@2",
                "rust-analyzer cargo tokio 1.51.3 task/spawn/spawn().",
                2,
            ),
            (
                "spawn@3",
                "rust-analyzer cargo tokio 1.51.3 task/spawn/spawn().",
                3,
            ),
        ],
        _ => unreachable!(),
    }
}

fn context_tasks(fixture: &str) -> &'static [&'static str] {
    match fixture {
        "serde" => &["Visitor"],
        "ripgrep" => &["WalkBuilder"],
        "tokio" => &["spawn"],
        _ => unreachable!(),
    }
}

fn bench_search(c: &mut Criterion, fixture: &str, store: &Store) {
    let mut group = c.benchmark_group(format!("store/{fixture}/search"));
    group.measurement_time(Duration::from_secs(5));
    for &q in search_queries(fixture) {
        group.bench_with_input(BenchmarkId::from_parameter(q), &q, |b, &q| {
            b.iter(|| store.search(black_box(q), black_box(20)).unwrap())
        });
    }
    group.finish();
}

fn bench_node(c: &mut Criterion, fixture: &str, store: &Store) {
    let mut group = c.benchmark_group(format!("store/{fixture}/node"));
    group.measurement_time(Duration::from_secs(5));
    for (i, &sym) in node_symbols(fixture).iter().enumerate() {
        group.bench_with_input(BenchmarkId::from_parameter(i), &sym, |b, &sym| {
            b.iter(|| store.node(black_box(sym)).unwrap())
        });
    }
    group.finish();
}

fn bench_callers_callees(c: &mut Criterion, fixture: &str, store: &Store) {
    let mut group = c.benchmark_group(format!("store/{fixture}/callers"));
    group.measurement_time(Duration::from_secs(8));
    for &(label, sym, depth) in edge_seeds(fixture) {
        group.bench_with_input(
            BenchmarkId::from_parameter(label),
            &(sym, depth),
            |b, &(sym, depth)| b.iter(|| store.callers(black_box(sym), black_box(depth)).unwrap()),
        );
    }
    group.finish();

    let mut group = c.benchmark_group(format!("store/{fixture}/callees"));
    group.measurement_time(Duration::from_secs(8));
    for &(label, sym, depth) in edge_seeds(fixture) {
        group.bench_with_input(
            BenchmarkId::from_parameter(label),
            &(sym, depth),
            |b, &(sym, depth)| b.iter(|| store.callees(black_box(sym), black_box(depth)).unwrap()),
        );
    }
    group.finish();
}

fn bench_impact(c: &mut Criterion, fixture: &str, store: &Store) {
    let mut group = c.benchmark_group(format!("store/{fixture}/impact"));
    // impact_radius walks the inbound-edge closure — slower than the other
    // methods. Smaller sample size keeps the bench wall time bounded.
    group.measurement_time(Duration::from_secs(10));
    group.sample_size(20);
    for &(label, sym, depth) in impact_seeds(fixture) {
        group.bench_with_input(
            BenchmarkId::from_parameter(label),
            &(sym, depth),
            |b, &(sym, depth)| {
                b.iter(|| store.impact_radius(black_box(sym), black_box(depth)).unwrap())
            },
        );
    }
    group.finish();
}

fn bench_context(c: &mut Criterion, fixture: &str, store: &Store) {
    let mut group = c.benchmark_group(format!("store/{fixture}/context"));
    group.measurement_time(Duration::from_secs(8));
    group.sample_size(20);
    for &task in context_tasks(fixture) {
        group.bench_with_input(BenchmarkId::from_parameter(task), &task, |b, &task| {
            b.iter(|| {
                // None workspace_root: skip the on-disk snippet read so we
                // measure the SQL hot path, not filesystem latency.
                store
                    .build_context(black_box(task), black_box(8), None)
                    .unwrap()
            })
        });
    }
    group.finish();
}

criterion_group!(benches, bench_store);
criterion_main!(benches);
