mod common;

use common::{indexed, load_expected, run_expected};

#[test]
#[ignore = "indexes serde with rust-analyzer; slow on first run"]
fn serde_quality() {
    let store = indexed("serde");
    let guard = store.0.lock().unwrap();
    let expected = load_expected("serde");
    run_expected("serde", &guard, &expected);
}

#[test]
#[ignore = "indexes ripgrep with rust-analyzer; slow on first run"]
fn ripgrep_quality() {
    let store = indexed("ripgrep");
    let guard = store.0.lock().unwrap();
    let expected = load_expected("ripgrep");
    run_expected("ripgrep", &guard, &expected);
}

#[test]
#[ignore = "indexes tokio with rust-analyzer; slow on first run"]
fn tokio_quality() {
    let store = indexed("tokio");
    let guard = store.0.lock().unwrap();
    let expected = load_expected("tokio");
    run_expected("tokio", &guard, &expected);
}

// ---- Non-Rust fixtures (scip-python / scip-typescript) ----
//
// These require the relevant SCIP indexer on PATH (`npm install -g
// @sourcegraph/scip-python` / `@sourcegraph/scip-typescript`); the Python ones
// also need a Python environment with `pip`. They skip cleanly when the tool is
// absent so the suite stays green on Rust-only setups. Sizes span tiny
// (itsdangerous) → mid (requests, zod) → large (django, rxjs).

/// True when `tool` can be invoked; otherwise prints why and returns false so
/// the caller skips.
fn tool_present(tool: &str, test: &str) -> bool {
    if std::process::Command::new(tool)
        .arg("--version")
        .output()
        .is_err()
    {
        eprintln!("skipping {test}: {tool} not on PATH");
        return false;
    }
    true
}

fn run_quality(name: &'static str) {
    let store = indexed(name);
    let guard = store.0.lock().unwrap();
    let expected = load_expected(name);
    run_expected(name, &guard, &expected);
}

#[test]
#[ignore = "indexes itsdangerous with scip-python; requires scip-python on PATH"]
fn itsdangerous_quality() {
    if tool_present("scip-python", "itsdangerous_quality") {
        run_quality("itsdangerous");
    }
}

#[test]
#[ignore = "indexes requests with scip-python; requires scip-python on PATH"]
fn requests_quality() {
    if tool_present("scip-python", "requests_quality") {
        run_quality("requests");
    }
}

#[test]
#[ignore = "indexes django with scip-python; large — ~1 min and ~4 GB RAM on first run"]
fn django_quality() {
    if tool_present("scip-python", "django_quality") {
        run_quality("django");
    }
}

#[test]
#[ignore = "indexes zod with scip-typescript; requires scip-typescript on PATH"]
fn zod_quality() {
    if tool_present("scip-typescript", "zod_quality") {
        run_quality("zod");
    }
}

#[test]
#[ignore = "indexes rxjs with scip-typescript; large — requires scip-typescript on PATH"]
fn rxjs_quality() {
    if tool_present("scip-typescript", "rxjs_quality") {
        run_quality("rxjs");
    }
}
