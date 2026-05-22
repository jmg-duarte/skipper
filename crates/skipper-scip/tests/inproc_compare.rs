//! Cross-checks the in-process `ra_ap_*` indexer against the binary
//! `rust-analyzer scip` indexer on a real fixture.
//!
//! Quality bar: semantic equivalence (both stores satisfy the curated
//! `expected.toml` assertions) **and** row counts within `TOLERANCE`.
//!
//! ## Why a tolerance instead of an equality check
//!
//! The two indexers use different rust-analyzer versions — the binary path
//! takes whatever `rust-analyzer` is on `$PATH`, while the in-process path
//! is pinned to a specific `ra_ap_*` release. Even after matching
//! `CargoConfig` (sysroot discovery, `set_test`, `all_targets`), residual
//! version-to-version drift produces a small delta: on serde we observed
//! 5 248 vs 5 248 nodes (exact) and 40 634 vs 40 819 edges (+0.5%).
//!
//! `TOLERANCE = 0.05` (5%) is set ~10× the observed drift so the test is
//! robust to harmless ra-bumps but still catches the kinds of regressions
//! that previously masked themselves as "just configuration": the original
//! 30% gap came from `CargoConfig::default()` leaving `sysroot: None` and
//! `set_test: false`, which silently dropped every std-rooted symbol and
//! every `#[cfg(test)]` edge.
//!
//! Gated to `ra-inproc` so the test is invisible without the feature.
//! `#[ignore]` because it indexes serde twice; run with
//! `cargo test -p skipper-scip --features ra-inproc -- --ignored`.

#![cfg(feature = "ra-inproc")]

mod common;

use common::{FixtureStore, indexed_with, load_expected, run_expected};

const BINARY_NAME: &str = "rust-analyzer/binary";
const INPROC_NAME: &str = "rust-analyzer/inproc";
/// Allowed proportional drift between the two indexers' row counts. See
/// the module doc-comment for how this was chosen.
const TOLERANCE: f64 = 0.05;

#[test]
#[ignore = "indexes serde twice (binary + in-proc); very slow on first run"]
fn serde_inproc_matches_binary() {
    let binary = indexed_with("serde", BINARY_NAME)
        .expect("binary indexer failed to build fixture store");
    let inproc = indexed_with("serde", INPROC_NAME)
        .expect("in-proc indexer failed to build fixture store");

    let expected = load_expected("serde");
    run_expected("serde:binary", &binary.0.lock().unwrap(), &expected);
    run_expected("serde:inproc", &inproc.0.lock().unwrap(), &expected);

    assert_counts_close("serde", &binary, &inproc, TOLERANCE);
}

fn assert_counts_close(label: &str, binary: &FixtureStore, inproc: &FixtureStore, tolerance: f64) {
    let (bn, be) = {
        let s = binary.0.lock().unwrap();
        (
            s.node_count().expect("binary node_count"),
            s.edge_count().expect("binary edge_count"),
        )
    };
    let (in_, ie) = {
        let s = inproc.0.lock().unwrap();
        (
            s.node_count().expect("inproc node_count"),
            s.edge_count().expect("inproc edge_count"),
        )
    };
    eprintln!(
        "{label}: binary nodes={bn} edges={be} | inproc nodes={in_} edges={ie} \
         | node_diff={:.2}% edge_diff={:.2}%",
        pct_diff(bn as i64, in_ as i64),
        pct_diff(be as i64, ie as i64),
    );
    assert_within(label, "nodes", bn as i64, in_ as i64, tolerance);
    assert_within(label, "edges", be as i64, ie as i64, tolerance);
}

fn assert_within(label: &str, kind: &str, a: i64, b: i64, tolerance: f64) {
    let frac = pct_diff(a, b) / 100.0;
    assert!(
        frac <= tolerance,
        "{label} {kind}: binary={a} vs inproc={b} differ by {:.2}% (tolerance {:.0}%)",
        frac * 100.0,
        tolerance * 100.0
    );
}

fn pct_diff(a: i64, b: i64) -> f64 {
    let max = a.max(b).max(1) as f64;
    (a - b).unsigned_abs() as f64 / max * 100.0
}
