use std::collections::HashMap;
use std::path::Path;

use anyhow::Result;
use protobuf::Message;
use scip::types::{Index, SymbolInformation};
use skipper_core::Indexer;
use skipper_store::{Edge, Node, Store};
use tracing::debug;

const KIND_CALL: i32 = 0;
const KIND_IMPL: i32 = 1;
const KIND_TYPE_OF: i32 = 3;
const KIND_REFERENCE: i32 = 4;

const ROLE_DEFINITION: i32 = 1;
const ROLE_IMPORT: i32 = 2;

pub fn ingest(scip_path: &Path, store: &Store, indexer: &dyn Indexer) -> Result<()> {
    let bytes = std::fs::read(scip_path)?;
    let index = Index::parse_from_bytes(&bytes)?;
    debug!(
        docs = index.documents.len(),
        external = index.external_symbols.len(),
        "parsed SCIP index"
    );

    store.execute_batch("BEGIN")?;
    let result = ingest_index(&index, store, indexer.name());
    if result.is_err() {
        let _ = store.execute_batch("ROLLBACK");
    } else {
        store.execute_batch("COMMIT")?;
    }
    result
}

fn ingest_index(index: &Index, store: &Store, indexer: &str) -> Result<()> {
    // Build symbol → SymbolInformation lookup (doc-local overrides external)
    let mut sym_info: HashMap<&str, &SymbolInformation> =
        HashMap::with_capacity(index.external_symbols.len() + 1024);
    for ext in &index.external_symbols {
        sym_info.insert(ext.symbol.as_str(), ext);
    }
    for doc in &index.documents {
        for si in &doc.symbols {
            sym_info.insert(si.symbol.as_str(), si);
        }
    }

    for doc in &index.documents {
        // Definition occurrences sorted by start_line for enclosing-symbol lookup
        let mut def_lines: Vec<(i32, &str)> = doc
            .occurrences
            .iter()
            .filter(|o| !o.symbol.is_empty() && !o.range.is_empty())
            .filter(|o| o.symbol_roles & ROLE_DEFINITION != 0)
            .map(|o| (o.range[0], o.symbol.as_str()))
            .collect();
        def_lines.sort_unstable_by_key(|(l, _)| *l);

        for occ in &doc.occurrences {
            if occ.symbol.is_empty() || occ.range.is_empty() {
                continue;
            }
            let is_def = occ.symbol_roles & ROLE_DEFINITION != 0;

            if is_def {
                let si = sym_info.get(occ.symbol.as_str()).copied();
                let name = si
                    .map(|s| s.display_name.as_str())
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| symbol_short_name(&occ.symbol));
                let kind = si.map(|s| s.kind.value()).unwrap_or(0);
                let documentation = si
                    .map(|s| s.documentation.join("\n"))
                    .filter(|s| !s.is_empty());
                let signature = si.and_then(|s| {
                    s.signature_documentation
                        .as_ref()
                        .map(|d| d.text.clone())
                        .filter(|t| !t.is_empty())
                });
                let (sl, sc, el, ec) = parse_range(&occ.range);
                store.upsert_node(&Node {
                    symbol: occ.symbol.clone(),
                    kind,
                    name: name.to_owned(),
                    file: doc.relative_path.clone(),
                    start_line: sl,
                    start_col: sc,
                    end_line: el,
                    end_col: ec,
                    signature,
                    documentation,
                    indexer: indexer.to_owned(),
                })?;
            } else if occ.symbol_roles & ROLE_IMPORT == 0 {
                // Emit a call edge: enclosing_def → this symbol
                let ref_line = occ.range[0];
                if let Some(enc) = enclosing_def(&def_lines, &occ.enclosing_range, ref_line)
                    && enc != occ.symbol.as_str()
                {
                    store.upsert_edge(&Edge {
                        src: enc.to_owned(),
                        dst: occ.symbol.clone(),
                        kind: KIND_CALL,
                        file: Some(doc.relative_path.clone()),
                        line: Some(ref_line),
                    })?;
                }
            }
        }

        // Relationship edges from this document's SymbolInformation
        for si in &doc.symbols {
            for rel in &si.relationships {
                if rel.symbol.is_empty() {
                    continue;
                }
                if let Some(k) = rel_kind(
                    rel.is_implementation,
                    rel.is_type_definition,
                    rel.is_reference,
                ) {
                    store.upsert_edge(&Edge {
                        src: si.symbol.clone(),
                        dst: rel.symbol.clone(),
                        kind: k,
                        file: None,
                        line: None,
                    })?;
                }
            }
        }
    }

    // Relationship edges from external symbols
    for ext in &index.external_symbols {
        for rel in &ext.relationships {
            if rel.symbol.is_empty() {
                continue;
            }
            if let Some(k) = rel_kind(
                rel.is_implementation,
                rel.is_type_definition,
                rel.is_reference,
            ) {
                store.upsert_edge(&Edge {
                    src: ext.symbol.clone(),
                    dst: rel.symbol.clone(),
                    kind: k,
                    file: None,
                    line: None,
                })?;
            }
        }
    }

    Ok(())
}

fn rel_kind(is_impl: bool, is_type_def: bool, is_ref: bool) -> Option<i32> {
    if is_impl {
        Some(KIND_IMPL)
    } else if is_type_def {
        Some(KIND_TYPE_OF)
    } else if is_ref {
        Some(KIND_REFERENCE)
    } else {
        None
    }
}

// Returns the symbol of the definition that encloses `ref_line`.
// Prefers `enclosing_range` when set; falls back to last def at or before `ref_line`.
fn enclosing_def<'a>(
    def_lines: &[(i32, &'a str)],
    enclosing_range: &[i32],
    ref_line: i32,
) -> Option<&'a str> {
    if !enclosing_range.is_empty() {
        let enc_start = enclosing_range[0];
        let pos = def_lines.partition_point(|(l, _)| *l < enc_start);
        if pos < def_lines.len() && def_lines[pos].0 == enc_start {
            return Some(def_lines[pos].1);
        }
    }
    // Fallback: last definition at or before ref_line
    let pos = def_lines.partition_point(|(l, _)| *l <= ref_line);
    if pos > 0 {
        Some(def_lines[pos - 1].1)
    } else {
        None
    }
}

fn parse_range(range: &[i32]) -> (i32, i32, i32, i32) {
    match range.len() {
        3 => (range[0], range[1], range[0], range[2]),
        4 => (range[0], range[1], range[2], range[3]),
        _ => (0, 0, 0, 0),
    }
}

fn symbol_short_name(symbol: &str) -> &str {
    let desc = symbol.split_whitespace().last().unwrap_or(symbol);
    let after_sep = desc
        .rfind(['/', '#', '.'])
        .map(|i| &desc[i + 1..])
        .unwrap_or(desc);
    let trimmed = after_sep.trim_end_matches(|c: char| !c.is_alphanumeric() && c != '_');
    if trimmed.is_empty() { desc } else { trimmed }
}
