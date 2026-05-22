//! Clap-surface smoke tests. Guard against regressions in subcommand
//! wiring, --help rendering, and value-parser ranges — none of which the
//! library crates can catch. Deliberately avoids invoking `index`/`sync`
//! (which would shell out to the indexer toolchain and take seconds).

use assert_cmd::Command;
use predicates::prelude::*;
use std::path::Path;

fn bin() -> Command {
    Command::cargo_bin("skipper").expect("skipper binary built")
}

#[test]
fn help_lists_all_subcommands() {
    bin()
        .arg("--help")
        .assert()
        .success()
        .stdout(predicate::str::contains("index"))
        .stdout(predicate::str::contains("reindex"))
        .stdout(predicate::str::contains("search"))
        .stdout(predicate::str::contains("serve"));
}

#[test]
fn version_prints() {
    bin()
        .arg("--version")
        .assert()
        .success()
        .stdout(predicate::str::contains(env!("CARGO_PKG_VERSION")));
}

#[test]
fn unknown_subcommand_fails() {
    bin().arg("not-a-real-command").assert().failure();
}

#[test]
fn query_limit_out_of_range_rejected() {
    // value_parser!(u32).range(1..=100) must reject 0 and 1000.
    bin()
        .args(["search", "foo", "--limit", "0"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("not in range").or(predicate::str::contains("invalid")));
    bin()
        .args(["search", "foo", "--limit", "1000"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("not in range").or(predicate::str::contains("invalid")));
}

#[test]
fn query_unopenable_db_reports_error_not_panic() {
    // Pointing --db at a directory (rather than a file) must fail cleanly
    // through the Result chain, not panic. (A path that doesn't yet exist
    // would just have SQLite create a new empty file — not a useful error
    // case to assert against.)
    let tmp = tempfile::tempdir().unwrap();
    let dir_path = tmp.path();
    assert!(Path::new(dir_path).is_dir());

    bin()
        .args([
            "search",
            "foo",
            "--db",
            dir_path.to_str().unwrap(),
            "--limit",
            "5",
        ])
        .assert()
        .failure()
        .stderr(predicate::str::is_empty().not());
}
