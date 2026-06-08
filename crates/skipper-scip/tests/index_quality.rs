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

// ---- Python fixtures (scip-python) ----
//
// Require `scip-python` on PATH (`npm install -g @sourcegraph/scip-python`)
// and a Python environment with `pip` (scip-python enumerates installed
// packages). They skip cleanly when scip-python is absent so the suite stays
// green on Rust-only setups. The trio spans sizes: itsdangerous is tiny,
// requests mid-sized, django the large/stress fixture.

/// True when scip-python can be invoked; otherwise prints why and returns
/// false so the caller skips.
fn scip_python_present(test: &str) -> bool {
    if std::process::Command::new("scip-python")
        .arg("--version")
        .output()
        .is_err()
    {
        eprintln!("skipping {test}: scip-python not on PATH");
        return false;
    }
    true
}

fn python_quality(name: &'static str) {
    let store = indexed(name);
    let guard = store.0.lock().unwrap();
    let expected = load_expected(name);
    run_expected(name, &guard, &expected);
}

#[test]
#[ignore = "indexes itsdangerous with scip-python; requires scip-python on PATH"]
fn itsdangerous_quality() {
    if scip_python_present("itsdangerous_quality") {
        python_quality("itsdangerous");
    }
}

#[test]
#[ignore = "indexes requests with scip-python; requires scip-python on PATH"]
fn requests_quality() {
    if scip_python_present("requests_quality") {
        python_quality("requests");
    }
}

#[test]
#[ignore = "indexes django with scip-python; large — ~1 min and ~4 GB RAM on first run"]
fn django_quality() {
    if scip_python_present("django_quality") {
        python_quality("django");
    }
}
