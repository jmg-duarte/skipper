//! One-off probe: do `#[derive(Trait)]`-generated impls appear as
//! `impl#[X][Trait]` SCIP symbols in either of the indexers' outputs?
//!
//! Reads the cached SCIP files under `target/skipper-fixtures/<indexer>/serde/`
//! and tallies impl-block descriptors by target trait. Not an assertion test —
//! prints findings via `eprintln!` so `cargo test ... -- --nocapture` shows them.
//!
//! Run:
//!   cargo test -p skipper-scip --test derive_impl_probe -- --ignored --nocapture

use std::collections::HashMap;
use std::path::PathBuf;

use protobuf::Message;
use scip::types::Index;

fn read_index(p: &PathBuf) -> Option<Index> {
    let bytes = std::fs::read(p).ok()?;
    Index::parse_from_bytes(&bytes).ok()
}

fn workspace_target() -> PathBuf {
    // CARGO_MANIFEST_DIR = .../crates/skipper-scip
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    manifest
        .parent()
        .and_then(|p| p.parent())
        .map(|p| p.join("target/skipper-fixtures"))
        .expect("workspace target dir")
}

fn tally(index: &Index, label: &str) {
    let mut by_trait: HashMap<String, usize> = HashMap::new();
    let mut total = 0usize;
    let mut samples: Vec<(String, String)> = Vec::new();
    let mut deserialize_receivers: Vec<String> = Vec::new();
    let mut deserialize_receiver_files: Vec<String> = Vec::new();

    // Build a map from impl-block prefix → first containing document for that symbol.
    // We'll use it to find which file each `impl#[X][Deserialize]` lives in.
    let mut sym_to_file: HashMap<&str, &str> = HashMap::new();
    for doc in &index.documents {
        for s in &doc.symbols {
            sym_to_file.entry(s.symbol.as_str()).or_insert(&doc.relative_path);
        }
    }

    let mut all_syms: Vec<&str> = index
        .documents
        .iter()
        .flat_map(|d| d.symbols.iter())
        .map(|s| s.symbol.as_str())
        .chain(index.external_symbols.iter().map(|s| s.symbol.as_str()))
        .collect();
    all_syms.sort_unstable();
    all_syms.dedup();

    for sym in all_syms {
        let Some((x, t, _end)) = parse_impl(sym) else {
            continue;
        };
        total += 1;
        *by_trait.entry(t.to_owned()).or_default() += 1;
        if samples.len() < 6 {
            samples.push((sym.to_owned(), format!("{x} -> {t}")));
        }
        let trimmed = t.trim_matches('`');
        if trimmed == "Deserialize<'de>" || trimmed.starts_with("Deserialize<") {
            deserialize_receivers.push(x.to_owned());
            if let Some(f) = sym_to_file.get(sym) {
                deserialize_receiver_files.push((*f).to_owned());
            }
        }
    }

    eprintln!("\n==== {label} ====");
    eprintln!("total impl-block symbols: {total}");

    let mut rows: Vec<(String, usize)> = by_trait.into_iter().collect();
    rows.sort_by_key(|r| std::cmp::Reverse(r.1));
    eprintln!("top 20 targets:");
    for (t, c) in rows.iter().take(20) {
        eprintln!("  {c:>5}  {t}");
    }

    eprintln!("samples:");
    for (sym, summary) in &samples {
        eprintln!("  [{summary}]");
        eprintln!("    {sym}");
    }

    // Look specifically for derive-trait targets that are well-known.
    let derives = ["Deserialize", "Serialize", "Debug", "Clone", "PartialEq"];
    eprintln!("derive-targets:");
    for d in derives {
        let stripped = format!("`{d}<'de>`");
        let count = rows
            .iter()
            .filter(|(name, _)| {
                let trimmed = name.trim_matches('`');
                trimmed == d || trimmed.starts_with(&format!("{d}<")) || name == &stripped
            })
            .map(|(_, c)| *c)
            .sum::<usize>();
        eprintln!("  {d:<14} {count}");
    }

    eprintln!("Deserialize-impl receivers (deduped, sorted):");
    deserialize_receivers.sort();
    deserialize_receivers.dedup();
    for r in &deserialize_receivers {
        eprintln!("  {r}");
    }

    eprintln!("Deserialize-impl receiver files (count by file):");
    let mut file_counts: HashMap<String, usize> = HashMap::new();
    for f in &deserialize_receiver_files {
        *file_counts.entry(f.clone()).or_default() += 1;
    }
    let mut files: Vec<(String, usize)> = file_counts.into_iter().collect();
    files.sort_by_key(|r| std::cmp::Reverse(r.1));
    for (f, c) in &files {
        eprintln!("  {c:>3}  {f}");
    }
}

fn parse_impl(sym: &str) -> Option<(&str, &str, usize)> {
    const NEEDLE: &str = "impl#[";
    let bytes = sym.as_bytes();
    let mut search_from = 0usize;
    let start = loop {
        let pos = sym[search_from..].find(NEEDLE).map(|p| search_from + p)?;
        if pos == 0 {
            return None;
        }
        let prev = bytes[pos - 1];
        if prev == b' ' || prev == b'/' {
            break pos + "impl#".len();
        }
        search_from = pos + NEEDLE.len();
    };
    let (x, x_consumed) = read_bracket(&sym[start..])?;
    let after = start + x_consumed;
    let (t, t_consumed) = read_bracket(&sym[after..])?;
    Some((x, t, after + t_consumed))
}

fn read_bracket(s: &str) -> Option<(&str, usize)> {
    let bytes = s.as_bytes();
    if bytes.first()? != &b'[' {
        return None;
    }
    let mut i = 1usize;
    let mut in_backtick = false;
    while i < bytes.len() {
        let c = bytes[i];
        if in_backtick {
            if c == b'`' {
                if i + 1 < bytes.len() && bytes[i + 1] == b'`' {
                    i += 2;
                    continue;
                }
                in_backtick = false;
            }
            i += 1;
        } else {
            match c {
                b'`' => {
                    in_backtick = true;
                    i += 1;
                }
                b']' => return Some((&s[1..i], i + 1)),
                _ => i += 1,
            }
        }
    }
    None
}

#[test]
#[ignore]
fn probe_derive_impls() {
    let target = workspace_target();
    let binary = target.join("rust-analyzer/serde/index.scip");
    let inproc = target.join("rust-analyzer__in-process_/serde/index.scip");

    let mut found_any = false;
    if let Some(idx) = read_index(&binary) {
        tally(&idx, "binary rust-analyzer (default)");
        found_any = true;
    } else {
        eprintln!("no binary SCIP at {}", binary.display());
    }
    if let Some(idx) = read_index(&inproc) {
        tally(&idx, "ra-inproc");
        found_any = true;
    } else {
        eprintln!("no in-proc SCIP at {}", inproc.display());
    }
    assert!(
        found_any,
        "no cached SCIPs found; run a serde fixture test first to populate target/skipper-fixtures/"
    );
}
