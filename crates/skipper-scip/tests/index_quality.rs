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
