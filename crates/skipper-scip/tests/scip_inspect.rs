//! One-off inspection test. Run with:
//!   SCIP_INSPECT_PATH=target/skipper-fixtures/rust-analyzer/serde/index.scip \
//!   cargo test -p skipper-scip --test scip_inspect -- --nocapture --include-ignored
//!
//! Prints relationship-flag tallies, kind histogram, and sample symbols so we
//! can decide how to synthesize impl edges.

use std::collections::HashMap;

use protobuf::Message;
use scip::types::{Index, SymbolInformation};

#[test]
#[ignore = "inspection only; pass SCIP_INSPECT_PATH"]
fn dump() {
    let Ok(path) = std::env::var("SCIP_INSPECT_PATH") else {
        eprintln!("scip_inspect: SCIP_INSPECT_PATH not set, skipping");
        return;
    };
    let bytes = std::fs::read(&path).expect("read scip");
    let index = Index::parse_from_bytes(&bytes).expect("parse scip");
    eprintln!("docs: {}", index.documents.len());
    eprintln!("externals: {}", index.external_symbols.len());

    let mut sym_info: HashMap<&str, &SymbolInformation> = HashMap::new();
    for ext in &index.external_symbols {
        sym_info.insert(ext.symbol.as_str(), ext);
    }
    let mut local_si = 0usize;
    for doc in &index.documents {
        for si in &doc.symbols {
            sym_info.insert(si.symbol.as_str(), si);
            local_si += 1;
        }
    }
    eprintln!("local SymbolInformation: {local_si}");
    eprintln!("total unique sym->info entries: {}", sym_info.len());

    let mut n_impl = 0;
    let mut n_typedef = 0;
    let mut n_ref = 0;
    let mut samples_impl = Vec::<(String, String)>::new();
    let mut samples_typedef = Vec::<(String, String)>::new();
    for si in sym_info.values() {
        for rel in &si.relationships {
            if rel.is_implementation {
                n_impl += 1;
                if samples_impl.len() < 5 {
                    samples_impl.push((si.symbol.clone(), rel.symbol.clone()));
                }
            }
            if rel.is_type_definition {
                n_typedef += 1;
                if samples_typedef.len() < 5 {
                    samples_typedef.push((si.symbol.clone(), rel.symbol.clone()));
                }
            }
            if rel.is_reference {
                n_ref += 1;
            }
        }
    }
    eprintln!("rels: impl={n_impl} typedef={n_typedef} ref={n_ref}");
    for (a, b) in &samples_impl {
        eprintln!("  IMPL  {a} -> {b}");
    }
    for (a, b) in &samples_typedef {
        eprintln!("  TYPE  {a} -> {b}");
    }

    let mut kind_counts: HashMap<i32, usize> = HashMap::new();
    for si in sym_info.values() {
        *kind_counts.entry(si.kind.value()).or_insert(0) += 1;
    }
    let mut k: Vec<_> = kind_counts.into_iter().collect();
    k.sort_unstable_by(|a, b| b.1.cmp(&a.1));
    eprintln!("kind histogram (top 20):");
    for (kind, count) in k.iter().take(20) {
        eprintln!("  {kind}: {count}");
    }

    let mut impl_like: Vec<&str> = sym_info
        .keys()
        .filter(|s| s.contains("impl") || s.contains("[impl]"))
        .copied()
        .collect();
    impl_like.sort();
    eprintln!("`impl`-mentioning symbols ({} total, first 30):", impl_like.len());
    for s in impl_like.iter().take(30) {
        eprintln!("  {s}");
    }

    if let Some(doc) = index.documents.iter().find(|d| !d.symbols.is_empty()) {
        eprintln!("\nfirst doc: {} ({} symbols)", doc.relative_path, doc.symbols.len());
        for si in doc.symbols.iter().take(40) {
            eprintln!(
                "  kind={:>2} name={:?} sym={}",
                si.kind.value(),
                si.display_name,
                si.symbol
            );
            for rel in &si.relationships {
                eprintln!(
                    "    rel impl={} typedef={} ref={} sym={}",
                    rel.is_implementation,
                    rel.is_type_definition,
                    rel.is_reference,
                    rel.symbol
                );
            }
        }
    }
}
