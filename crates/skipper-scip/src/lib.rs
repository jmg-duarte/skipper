use std::collections::{HashMap, HashSet};
use std::path::Path;

use anyhow::Result;
use protobuf::{Enum, Message};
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
    ingest_with_root(scip_path, store, indexer, None)
}

/// Same as `ingest`, but also reads source files under `workspace_root` to
/// synthesize IMPL edges from `#[derive(Trait, …)]` attributes. rust-analyzer's
/// SCIP emission walks source-file tokens and skips the synthetic impl blocks
/// derive macros produce, so without this pass `impact_radius` on derive-heavy
/// traits (e.g. `Serialize`, `Deserialize`) drastically undercounts implementors.
///
/// Pass `None` for `workspace_root` when ingesting a synthetic SCIP that has
/// no on-disk source (the derive scan is a no-op in that case).
pub fn ingest_with_root(
    scip_path: &Path,
    store: &Store,
    indexer: &dyn Indexer,
    workspace_root: Option<&Path>,
) -> Result<()> {
    let bytes = std::fs::read(scip_path)?;
    let index = Index::parse_from_bytes(&bytes)?;
    debug!(
        docs = index.documents.len(),
        external = index.external_symbols.len(),
        "parsed SCIP index"
    );

    store.execute_batch("BEGIN")?;
    let result = ingest_index(&index, store, indexer.name(), workspace_root);
    if result.is_err() {
        let _ = store.execute_batch("ROLLBACK");
    } else {
        store.execute_batch("COMMIT")?;
    }
    result
}

fn ingest_index(
    index: &Index,
    store: &Store,
    indexer: &str,
    workspace_root: Option<&Path>,
) -> Result<()> {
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

    let sym_to_file = build_sym_to_file(index);
    let per_file_imports = build_per_file_imports(index, &sym_info);

    synthesize_impl_edges(&sym_info, &sym_to_file, &per_file_imports, store)?;
    if let Some(root) = workspace_root {
        synthesize_derive_impl_edges(index, &sym_info, &per_file_imports, root, store)?;
    }

    Ok(())
}

/// Build a `symbol → first defining file` map by walking definition occurrences
/// across all documents. Used by `synthesize_impl_edges` so that, given an
/// `impl#[X][T]` symbol, we can recover the file the impl lives in and
/// consult that file's import scope when resolving `T`.
///
/// Multiple definitions of the same symbol (rare but possible for re-exports
/// or duplicate emissions) keep the first one seen — deterministic given
/// SCIP's stable document ordering.
fn build_sym_to_file<'a>(index: &'a Index) -> HashMap<&'a str, &'a str> {
    let mut sym_to_file: HashMap<&str, &str> = HashMap::new();
    for doc in &index.documents {
        for occ in &doc.occurrences {
            if occ.symbol.is_empty() || (occ.symbol_roles & ROLE_DEFINITION) == 0 {
                continue;
            }
            sym_to_file
                .entry(occ.symbol.as_str())
                .or_insert(doc.relative_path.as_str());
        }
    }
    sym_to_file
}

/// Build a `(file, local_name) → fully-qualified symbol` map from import
/// occurrences. SCIP marks `use` sites with `ROLE_IMPORT`; the occurrence's
/// `symbol` is the imported path (e.g. `rust-analyzer cargo serde_core
/// 1.0.228 de/Deserialize#`), and `sym_info[symbol].display_name` gives the
/// name brought into scope (e.g. `Deserialize`).
///
/// We use this in `resolve_with_imports` to short-circuit ambiguous
/// name-based lookups: if the file under inspection actually imports a
/// `Deserialize`, that's almost certainly the trait we mean — no need for
/// the same-package-deprefer heuristic that handles the no-import case.
///
/// `use foo::Bar as Alias` would in principle want `Alias → foo::Bar`. SCIP
/// emits the import occurrence for the renamed name, so `display_name` is
/// already `Alias` and the entry is correct.
fn build_per_file_imports<'a>(
    index: &'a Index,
    sym_info: &HashMap<&'a str, &'a SymbolInformation>,
) -> HashMap<(&'a str, &'a str), &'a str> {
    let mut imports: HashMap<(&str, &str), &str> = HashMap::new();
    for doc in &index.documents {
        for occ in &doc.occurrences {
            if (occ.symbol_roles & ROLE_IMPORT) == 0 {
                continue;
            }
            if occ.symbol.is_empty() || occ.symbol.starts_with("local ") {
                continue;
            }
            // Prefer the SymbolInformation display name (canonical). Fall back
            // to the symbol's short name when SCIP didn't emit a SymbolInformation
            // row for this symbol (happens for some cross-crate refs).
            let name = sym_info
                .get(occ.symbol.as_str())
                .map(|si| si.display_name.as_str())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| symbol_short_name(occ.symbol.as_str()));
            if name.is_empty() {
                continue;
            }
            imports
                .entry((doc.relative_path.as_str(), name))
                .or_insert(occ.symbol.as_str());
        }
    }
    imports
}

/// Resolve a name by consulting the file's own import scope first; fall back
/// to the global name-based heuristic in `resolve_by_name`.
///
/// The fast path is the precise one: a `use foo::Bar` brings exactly one
/// `Bar` into the file's scope, and that's almost certainly the `Bar` an
/// `impl ... for Bar` or `#[derive(Bar)]` is referring to. The fallback path
/// covers traits referenced without an explicit `use` (e.g. via fully
/// qualified paths in source — `impl ::foo::Bar for ...` — which SCIP still
/// names by simple identifier at the impl-block symbol level).
fn resolve_with_imports<'a>(
    name: &str,
    current_file: Option<&str>,
    imports: &HashMap<(&str, &str), &'a str>,
    by_name: &HashMap<&str, Vec<&'a str>>,
    same_pkg: Option<&str>,
    same_pkg_bonus: i32,
    require_trait_kind: bool,
    trait_kind: i32,
    sym_info: &HashMap<&str, &SymbolInformation>,
) -> Option<&'a str> {
    if let Some(file) = current_file
        && let Some(&sym) = imports.get(&(file, name))
        && sym_info.contains_key(sym)
    {
        return Some(sym);
    }
    resolve_by_name(
        name,
        by_name,
        same_pkg,
        same_pkg_bonus,
        require_trait_kind,
        trait_kind,
        sym_info,
    )
}

/// Scan each document's source file for `#[derive(Trait, …)]` over
/// `struct|enum|union` items and emit one `KIND_IMPL` edge per (type, trait)
/// pair. Necessary because rust-analyzer's SCIP walks source tokens and
/// doesn't visit the synthetic impl blocks produced by `derive` macros, so
/// these edges are otherwise lost.
///
/// Type resolution is exact: the type must be defined in the same file as
/// the derive site (the derive lives directly above its target). Trait
/// resolution reuses `resolve_by_name` with the same "prefer cross-crate
/// trait, depreferred same-pkg" heuristic as `synthesize_impl_edges`.
fn synthesize_derive_impl_edges(
    index: &Index,
    sym_info: &HashMap<&str, &SymbolInformation>,
    per_file_imports: &HashMap<(&str, &str), &str>,
    workspace_root: &Path,
    store: &Store,
) -> Result<()> {
    // (file, display_name) → defining symbol. Built from definition
    // occurrences so we can pin "the type X being derived on" to the
    // symbol defined in this exact file.
    let mut by_file_name: HashMap<(&str, &str), &str> = HashMap::new();
    for doc in &index.documents {
        for occ in &doc.occurrences {
            if occ.symbol.is_empty() || (occ.symbol_roles & ROLE_DEFINITION) == 0 {
                continue;
            }
            if occ.symbol.starts_with("local ") {
                continue;
            }
            let Some(si) = sym_info.get(occ.symbol.as_str()) else {
                continue;
            };
            let name = si.display_name.as_str();
            if name.is_empty() {
                continue;
            }
            by_file_name
                .entry((doc.relative_path.as_str(), name))
                .or_insert(occ.symbol.as_str());
        }
    }

    // Name → candidate symbols, for trait resolution (mirrors the map built
    // in `synthesize_impl_edges`).
    let mut by_name: HashMap<&str, Vec<&str>> = HashMap::new();
    for (sym, si) in sym_info {
        let n = si.display_name.as_str();
        if !n.is_empty() && !sym.starts_with("local ") {
            by_name.entry(n).or_default().push(sym);
        }
    }

    let trait_kind = scip::types::symbol_information::Kind::Trait.value();
    let mut emitted = 0usize;
    let mut seen: HashSet<(String, String)> = HashSet::new();

    for doc in &index.documents {
        let abs = workspace_root.join(&doc.relative_path);
        let src = match std::fs::read_to_string(&abs) {
            Ok(s) => s,
            Err(_) => continue,
        };
        let derives = scan_derives(&src);
        if derives.is_empty() {
            continue;
        }

        // Same-package context: pull from any def symbol in this document.
        let src_pkg = doc
            .occurrences
            .iter()
            .find(|o| !o.symbol.is_empty() && (o.symbol_roles & ROLE_DEFINITION) != 0)
            .and_then(|o| pkg_of(o.symbol.as_str()));

        for (type_name, traits) in derives {
            let Some(&type_sym) =
                by_file_name.get(&(doc.relative_path.as_str(), type_name.as_str()))
            else {
                continue;
            };
            for trait_name in &traits {
                // Imports-first: if the file says `use serde::Deserialize`,
                // the derive's `Deserialize` is unambiguously that one — no
                // need for the same-package-deprefer heuristic. Falls back
                // when the derive uses a fully-qualified path or a glob-imported
                // name that SCIP didn't materialize as a per-name occurrence.
                let Some(trait_sym) = resolve_with_imports(
                    trait_name,
                    Some(doc.relative_path.as_str()),
                    per_file_imports,
                    &by_name,
                    src_pkg,
                    -10,
                    true,
                    trait_kind,
                    sym_info,
                ) else {
                    continue;
                };
                if type_sym == trait_sym {
                    continue;
                }
                let key = (type_sym.to_owned(), trait_sym.to_owned());
                if !seen.insert(key) {
                    continue;
                }
                store.upsert_edge(&Edge {
                    src: type_sym.to_owned(),
                    dst: trait_sym.to_owned(),
                    kind: KIND_IMPL,
                    file: None,
                    line: None,
                })?;
                emitted += 1;
            }
        }
    }

    debug!(derive_impl_edges = emitted, "synthesized derive impl edges");
    Ok(())
}

/// rust-analyzer's SCIP output emits no `is_implementation` relationship rows
/// — instead it encodes impl blocks structurally in the symbol descriptor:
/// `<pkg> module/path/impl#[ReceiverType][TraitName]…`. This walks all symbols,
/// extracts those descriptors, resolves the receiver and trait to canonical
/// symbol strings (by name, preferring same-package matches for the receiver
/// and `Kind::Trait` for the trait), and emits one `KIND_IMPL` edge per
/// impl-block: `receiver_type -> trait`. Reverse-BFS from a trait then yields
/// all of its implementors, which is what `impact_radius` builds on.
fn synthesize_impl_edges(
    sym_info: &HashMap<&str, &SymbolInformation>,
    sym_to_file: &HashMap<&str, &str>,
    per_file_imports: &HashMap<(&str, &str), &str>,
    store: &Store,
) -> Result<()> {
    // name -> candidate symbol strings (for trait/receiver resolution).
    let mut by_name: HashMap<&str, Vec<&str>> = HashMap::new();
    for (sym, si) in sym_info {
        let n = si.display_name.as_str();
        if !n.is_empty() && !sym.starts_with("local ") {
            by_name.entry(n).or_default().push(sym);
        }
    }

    let trait_kind = scip::types::symbol_information::Kind::Trait.value();
    let mut seen: HashSet<&str> = HashSet::new();
    let mut emitted = 0usize;
    let mut iter: Vec<&&str> = sym_info.keys().collect();
    // Deterministic order: makes the resulting DB reproducible run-to-run.
    iter.sort_unstable();

    for sym in iter {
        let Some((x_raw, t_raw, end)) = parse_impl_block(sym) else {
            continue;
        };
        let key = &sym[..end];
        if !seen.insert(key) {
            continue;
        }

        let x_name = normalize_descriptor(x_raw);
        let t_name = normalize_descriptor(t_raw);
        if x_name.is_empty() || t_name.is_empty() {
            continue;
        }

        let src_pkg = pkg_of(sym);
        // The file the impl block lives in — if the SCIP doc landed a
        // definition occurrence for the symbol. Used to consult that file's
        // use-statement imports for accurate trait resolution.
        let cur_file = sym_to_file.get(*sym).copied();
        // Receiver: same-package is correct nearly always (the impl block lives
        // alongside the type it impls for), so apply a positive bonus.
        let Some(x_sym) = resolve_with_imports(
            x_name,
            cur_file,
            per_file_imports,
            &by_name,
            src_pkg,
            10,
            false,
            trait_kind,
            sym_info,
        ) else {
            continue;
        };
        // Trait: same-package is *usually wrong* — the trait is imported from
        // another crate. Apply a negative bonus so the resolver prefers a
        // foreign-crate match (e.g. `serde_core/de/Deserialize#`) over a
        // shadowing local one (e.g. `serde_test_suite/fake_serde/Deserialize#`).
        // The imports-first lookup makes this even sharper: if the file says
        // `use serde::Deserialize`, we go straight to that symbol.
        let Some(t_sym) = resolve_with_imports(
            t_name,
            cur_file,
            per_file_imports,
            &by_name,
            src_pkg,
            -10,
            true,
            trait_kind,
            sym_info,
        ) else {
            continue;
        };
        if x_sym == t_sym {
            continue;
        }

        store.upsert_edge(&Edge {
            src: x_sym.to_owned(),
            dst: t_sym.to_owned(),
            kind: KIND_IMPL,
            file: None,
            line: None,
        })?;
        emitted += 1;
    }
    debug!(impl_edges = emitted, "synthesized impl edges");
    Ok(())
}

/// Locate `impl#[X][T]` inside a SCIP symbol and return `(X, T, end_index)`
/// where `end_index` is the position of the byte just past the second `]`.
/// Returns `None` for inherent impls (one bracket) or non-impl symbols.
///
/// The `impl#` descriptor can appear at the top level (preceded by the space
/// between version and descriptors, e.g. `<pkg> <ver> impl#[…]`) or nested
/// inside a module path (e.g. `<pkg> <ver> private/de/content/impl#[…]`), so
/// we match `impl#[` whose preceding byte is either a space or a `/`.
fn parse_impl_block(sym: &str) -> Option<(&str, &str, usize)> {
    const NEEDLE: &str = "impl#[";
    let bytes = sym.as_bytes();
    let mut search_from = 0usize;
    let start = loop {
        let pos = sym[search_from..].find(NEEDLE).map(|p| search_from + p)?;
        if pos == 0 {
            // Defensive: a symbol that *starts* with "impl#[" has no scheme/pkg
            // header. Not a real SCIP shape; treat as nope.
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

/// Read one `[...]` descriptor, accounting for backtick-quoted content. SCIP
/// escapes embedded backticks by doubling them. Returns the inner string
/// (without surrounding backticks stripped) and the total bytes consumed,
/// including the surrounding brackets.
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

/// Strip surrounding backticks and any generic / call / macro / reference
/// suffix so a bracketed descriptor like `` `Box<Foo<'a>>` `` reduces to the
/// bare name `Box`, which is what `display_name` carries in SymbolInformation.
fn normalize_descriptor(s: &str) -> &str {
    let mut s = s.trim();
    if s.starts_with('`') && s.ends_with('`') && s.len() >= 2 {
        s = &s[1..s.len() - 1];
    }
    let s = s.trim_start_matches(['&', '*']);
    let cutoff = s.find(['<', '(', '!', ' ']).unwrap_or(s.len());
    &s[..cutoff]
}

fn pkg_of(sym: &str) -> Option<&str> {
    sym.split_whitespace().nth(2)
}

/// Pick the best candidate symbol matching `name`. Scores each candidate by:
///   `same_pkg_bonus`   added when the candidate's package matches `same_pkg`
///                      (negative values *deprefer* same-package matches,
///                      e.g. for traits, which usually come from elsewhere).
///   +5  if `Kind::Trait` and `require_trait_kind` is set.
///   +1  symbol ends with `#` (type-like descriptor).
/// Ties break by lexicographically smallest symbol string so the resulting
/// DB is reproducible across HashMap iteration orders.
fn resolve_by_name<'a>(
    name: &str,
    by_name: &HashMap<&str, Vec<&'a str>>,
    same_pkg: Option<&str>,
    same_pkg_bonus: i32,
    require_trait_kind: bool,
    trait_kind: i32,
    sym_info: &HashMap<&str, &SymbolInformation>,
) -> Option<&'a str> {
    let candidates = by_name.get(name)?;
    let mut best: Option<&'a str> = None;
    let mut best_score = i32::MIN;
    for &c in candidates {
        let mut score = 0i32;
        if let Some(want) = same_pkg
            && pkg_of(c) == Some(want)
        {
            score += same_pkg_bonus;
        }
        if require_trait_kind
            && sym_info
                .get(c)
                .is_some_and(|si| si.kind.value() == trait_kind)
        {
            score += 5;
        }
        if c.ends_with('#') {
            score += 1;
        }
        let better = match best {
            None => true,
            Some(_) if score > best_score => true,
            Some(prev) if score == best_score && c < prev => true,
            _ => false,
        };
        if better {
            best_score = score;
            best = Some(c);
        }
    }
    best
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

/// Scan Rust source for `#[derive(Trait1, Trait2, …)]` attributes attached
/// to `struct`, `enum`, or `union` items. Returns one entry per type that
/// has at least one derive, with the simple identifier (last path segment)
/// of each derived trait.
///
/// Uses `syn::parse_file` for a real AST walk, which correctly handles
/// every Rust corner the hand-rolled scanner couldn't — raw strings, nested
/// block comments, complex attribute syntax, types defined inside function
/// bodies or `impl` blocks — and matches whatever the compiler accepts.
///
/// On a parse error (incomplete file, syntactically broken source, etc.)
/// returns an empty list rather than panicking. The ingest pipeline treats
/// the absence of derive edges as silent degradation; SCIP from
/// rust-analyzer is built against parseable code in practice.
///
/// Intentionally skipped at this layer:
///   - `#[cfg_attr(predicate, derive(...))]` — predicate evaluation lives
///     in a later phase (follow-up #2). We expose the cfg_attr case
///     separately so callers can decide.
///   - Macro invocations that expand to derives — not visible without
///     expanding the macro itself.
fn scan_derives(src: &str) -> Vec<(String, Vec<String>)> {
    scan_derives_with_ctx(src, &CfgCtx::from_env())
}

/// Internal entry point that takes an explicit `CfgCtx` so tests can exercise
/// strict-feature evaluation without setting process-wide environment
/// variables.
fn scan_derives_with_ctx(src: &str, ctx: &CfgCtx) -> Vec<(String, Vec<String>)> {
    let Ok(file) = syn::parse_file(src) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    visit_items(&file.items, ctx, &mut out);
    out
}

/// Evaluation context for `cfg_attr(predicate, ...)` predicates encountered
/// during the derive scan. Configured at scan-start from
/// `SKIPPER_CARGO_FEATURES`; the same format ra-inproc uses:
///
///   - unset or `"all"` → "permissive" mode: every `feature = "x"`
///     check is true. Other predicates (`cfg(test)`, `target_os = "linux"`,
///     etc.) are also true since we don't know the target. Maximizes recall —
///     the default for a navigation tool.
///   - comma-separated list (e.g. `"alloc,std"`) → strict mode: a
///     `feature = "x"` check is true only if `"x"` is in the listed set.
///     The literal token `!default` is recognized but does not affect
///     evaluation (we don't know which features are crate defaults from SCIP).
///
/// Compound predicates (`not(p)`, `all(p1, p2)`, `any(p1, p2)`) recurse.
/// Predicates we don't understand evaluate to true (permissive fallback).
struct CfgCtx {
    /// `true` when `feature = "x"` should always evaluate true (no
    /// strict feature gate is in effect).
    permissive_features: bool,
    /// Active features, populated only when `permissive_features = false`.
    features: HashSet<String>,
}

impl CfgCtx {
    fn from_env() -> Self {
        let Ok(raw) = std::env::var("SKIPPER_CARGO_FEATURES") else {
            return Self {
                permissive_features: true,
                features: HashSet::new(),
            };
        };
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("all") {
            return Self {
                permissive_features: true,
                features: HashSet::new(),
            };
        }
        let mut features = HashSet::new();
        for tok in trimmed.split(',').map(str::trim).filter(|t| !t.is_empty()) {
            if tok == "!default" {
                continue;
            }
            features.insert(tok.to_owned());
        }
        Self {
            permissive_features: false,
            features,
        }
    }

    /// Evaluate a single cfg predicate (the argument of `cfg(...)` or the
    /// first argument of `cfg_attr(...)`).
    ///
    /// `Meta::Path` (e.g. `test`, `unix`): always true — best effort, we
    /// don't know the build target.
    /// `Meta::NameValue` with path `feature`: checked against the active
    /// feature set (or always true in permissive mode).
    /// `Meta::NameValue` with other paths (`target_os`, `target_arch`, …):
    /// always true.
    /// `Meta::List` for `not`, `all`, `any`: recurse with the obvious
    /// logic. Anything else nested resolves to true.
    fn eval(&self, meta: &syn::Meta) -> bool {
        match meta {
            syn::Meta::Path(_) => true,
            syn::Meta::NameValue(nv) => {
                if !nv.path.is_ident("feature") {
                    return true;
                }
                if self.permissive_features {
                    return true;
                }
                if let syn::Expr::Lit(syn::ExprLit {
                    lit: syn::Lit::Str(s),
                    ..
                }) = &nv.value
                {
                    self.features.contains(&s.value())
                } else {
                    false
                }
            }
            syn::Meta::List(list) => {
                let Some(ident) = list.path.get_ident() else {
                    return true;
                };
                match ident.to_string().as_str() {
                    "not" => match list.parse_args::<syn::Meta>() {
                        Ok(inner) => !self.eval(&inner),
                        Err(_) => true,
                    },
                    "all" => match list.parse_args_with(
                        syn::punctuated::Punctuated::<syn::Meta, syn::Token![,]>::parse_terminated,
                    ) {
                        Ok(metas) => metas.iter().all(|m| self.eval(m)),
                        Err(_) => true,
                    },
                    "any" => match list.parse_args_with(
                        syn::punctuated::Punctuated::<syn::Meta, syn::Token![,]>::parse_terminated,
                    ) {
                        Ok(metas) => metas.iter().any(|m| self.eval(m)),
                        Err(_) => true,
                    },
                    _ => true,
                }
            }
        }
    }
}

/// Recursively walk `syn::Item`s, collecting (`type_name`, derived-trait names)
/// for every `struct`, `enum`, or `union`. Recurses into `mod` bodies,
/// `fn` bodies (`Stmt::Item`), and `impl` blocks (`ImplItem::Type` is not a
/// derive target but other items may live inside).
///
/// Splitting this from `scan_derives` keeps the recursion explicit and lets
/// tests target nested-item handling directly.
fn visit_items(items: &[syn::Item], ctx: &CfgCtx, out: &mut Vec<(String, Vec<String>)>) {
    for item in items {
        match item {
            syn::Item::Struct(s) => push_if_derives(&s.ident.to_string(), &s.attrs, ctx, out),
            syn::Item::Enum(e) => push_if_derives(&e.ident.to_string(), &e.attrs, ctx, out),
            syn::Item::Union(u) => push_if_derives(&u.ident.to_string(), &u.attrs, ctx, out),
            syn::Item::Mod(m) => {
                if let Some((_, items)) = &m.content {
                    visit_items(items, ctx, out);
                }
            }
            syn::Item::Fn(f) => visit_block_items(&f.block, ctx, out),
            syn::Item::Impl(i) => {
                // `impl` blocks can host nested types via `const`/`fn` etc.,
                // and consts/fns inside an impl can hold further items.
                for ii in &i.items {
                    if let syn::ImplItem::Fn(fun) = ii {
                        visit_block_items(&fun.block, ctx, out);
                    }
                }
            }
            _ => {}
        }
    }
}

/// Walk a `syn::Block`, descending into any `Stmt::Item` so that
/// `struct Foo;` defined inside a function body still produces derive
/// edges. (Common in serde's `test_suite/`, which puts type definitions
/// alongside the tests that use them.)
fn visit_block_items(block: &syn::Block, ctx: &CfgCtx, out: &mut Vec<(String, Vec<String>)>) {
    for stmt in &block.stmts {
        if let syn::Stmt::Item(item) = stmt {
            visit_items(std::slice::from_ref(item), ctx, out);
        }
    }
}

/// If `attrs` contain any `#[derive(...)]` (or `#[cfg_attr(p, derive(...))]`
/// whose predicate evaluates true under `ctx`), push `(type_name,
/// trait_names)` into `out`. Trait names are the last path segment of each
/// entry (`::serde::Deserialize` → `Deserialize`) to match the way SCIP
/// symbol names get resolved later.
fn push_if_derives(
    name: &str,
    attrs: &[syn::Attribute],
    ctx: &CfgCtx,
    out: &mut Vec<(String, Vec<String>)>,
) {
    let mut traits = Vec::new();
    for attr in attrs {
        if attr.path().is_ident("derive") {
            collect_derive_paths(attr, &mut traits);
        } else if attr.path().is_ident("cfg_attr") {
            collect_cfg_attr_derives(attr, ctx, &mut traits);
        }
    }
    if !traits.is_empty() {
        out.push((name.to_owned(), traits));
    }
}

/// Append each trait path inside `#[derive(A, B::C, ...)]` to `traits`,
/// keeping only the last segment (the trait's simple name).
///
/// `syn`'s `parse_nested_meta` parses the comma-separated paths inside the
/// derive attribute's parens, with proper handling of `::path::Trait` form.
/// Failure on any individual entry (extremely rare in real code) is silently
/// dropped: the next attribute or item still gets its chance.
fn collect_derive_paths(attr: &syn::Attribute, traits: &mut Vec<String>) {
    let _ = attr.parse_nested_meta(|meta| {
        if let Some(seg) = meta.path.segments.last() {
            traits.push(seg.ident.to_string());
        }
        Ok(())
    });
}

/// Handle `#[cfg_attr(predicate, attr1, attr2, ...)]`: evaluate the
/// predicate against `ctx`, and if true, look for any `derive(...)` among
/// the trailing meta items and append their trait names to `traits`.
///
/// The attribute's args are parsed as a comma-separated list of `Meta`,
/// so this naturally handles multiple stacked attributes within a single
/// `cfg_attr` (which is rare but legal). Inner attributes that aren't
/// `derive` (e.g. `cfg_attr(p, serde(rename = "x"))`) are silently ignored
/// here — they're someone else's concern.
fn collect_cfg_attr_derives(attr: &syn::Attribute, ctx: &CfgCtx, traits: &mut Vec<String>) {
    let Ok(metas) = attr.parse_args_with(
        syn::punctuated::Punctuated::<syn::Meta, syn::Token![,]>::parse_terminated,
    ) else {
        return;
    };
    let mut iter = metas.iter();
    let Some(pred) = iter.next() else { return };
    if !ctx.eval(pred) {
        return;
    }
    for inner in iter {
        if let syn::Meta::List(list) = inner
            && list.path.is_ident("derive")
        {
            let _ = list.parse_nested_meta(|m| {
                if let Some(seg) = m.path.segments.last() {
                    traits.push(seg.ident.to_string());
                }
                Ok(())
            });
        }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn read_bracket_simple() {
        let (inner, n) = read_bracket("[E]rest").unwrap();
        assert_eq!(inner, "E");
        assert_eq!(n, 3);
    }

    #[test]
    fn read_bracket_backtick_with_inner_brackets() {
        // Backticks let descriptors contain `<`, `>`, `,`, and even `]`.
        let s = "[`Deserialize<'de>`]tail";
        let (inner, n) = read_bracket(s).unwrap();
        assert_eq!(inner, "`Deserialize<'de>`");
        assert_eq!(&s[n..], "tail");
    }

    #[test]
    fn read_bracket_doubled_backtick_escape() {
        // SCIP escapes embedded backticks by doubling them — they must NOT
        // close the backtick-quoted run.
        let s = "[`weird``ident`]tail";
        let (inner, n) = read_bracket(s).unwrap();
        assert_eq!(inner, "`weird``ident`");
        assert_eq!(&s[n..], "tail");
    }

    #[test]
    fn read_bracket_no_open() {
        assert!(read_bracket("E]tail").is_none());
    }

    #[test]
    fn read_bracket_unterminated() {
        assert!(read_bracket("[unterminated").is_none());
    }

    #[test]
    fn parse_impl_block_trait_impl() {
        let sym =
            "rust-analyzer cargo serde_test_suite 0.0.0 impl#[E][`Deserialize<'de>`]deserialize().";
        let (x, t, end) = parse_impl_block(sym).unwrap();
        assert_eq!(x, "E");
        assert_eq!(t, "`Deserialize<'de>`");
        assert_eq!(&sym[..end], "rust-analyzer cargo serde_test_suite 0.0.0 impl#[E][`Deserialize<'de>`]");
    }

    #[test]
    fn parse_impl_block_with_module_path() {
        let sym = "rust-analyzer cargo serde 1.0.228 private/de/content/impl#[`ContentDeserializer<'de, E>`][`Deserializer<'de>`]deserialize_any().";
        let (x, t, _) = parse_impl_block(sym).unwrap();
        assert_eq!(x, "`ContentDeserializer<'de, E>`");
        assert_eq!(t, "`Deserializer<'de>`");
    }

    #[test]
    fn parse_impl_block_inherent_returns_none() {
        // Inherent impls have only one bracketed descriptor — no trait.
        let sym = "rust-analyzer cargo foo 0.0.0 impl#[E]method().";
        assert!(parse_impl_block(sym).is_none());
    }

    #[test]
    fn parse_impl_block_non_impl_returns_none() {
        let sym = "rust-analyzer cargo foo 0.0.0 mod/Foo#bar().";
        assert!(parse_impl_block(sym).is_none());
    }

    #[test]
    fn normalize_descriptor_strips_backticks_and_generics() {
        assert_eq!(normalize_descriptor("E"), "E");
        assert_eq!(normalize_descriptor("`Deserialize<'de>`"), "Deserialize");
        assert_eq!(
            normalize_descriptor("`ContentDeserializer<'de, E>`"),
            "ContentDeserializer"
        );
        assert_eq!(normalize_descriptor("Box"), "Box");
        // `&Foo` references still resolve to `Foo`.
        assert_eq!(normalize_descriptor("`&Foo`"), "Foo");
        // Macro-like descriptors strip at `!`.
        assert_eq!(normalize_descriptor("vec!"), "vec");
    }

    #[test]
    fn scan_derives_simple() {
        let src = r#"
            #[derive(Deserialize, Serialize)]
            pub struct Foo { x: u32 }
        "#;
        let got = scan_derives(src);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].0, "Foo");
        assert_eq!(got[0].1, vec!["Deserialize", "Serialize"]);
    }

    #[test]
    fn scan_derives_multiline_attrs() {
        let src = r#"
            // doc comment
            /// outer doc
            #[derive(
                Debug,
                Clone,
                ::serde::Deserialize,
            )]
            #[serde(rename_all = "kebab-case")]
            pub(crate) enum Color { Red, Green, Blue }
        "#;
        let got = scan_derives(src);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].0, "Color");
        assert_eq!(got[0].1, vec!["Debug", "Clone", "Deserialize"]);
    }

    #[test]
    fn scan_derives_cfg_attr_permissive_expands() {
        // Permissive mode (env unset / `all`): treat all feature predicates
        // as true and emit the inner derives. Max-recall default for a
        // navigation tool.
        let ctx = CfgCtx {
            permissive_features: true,
            features: HashSet::new(),
        };
        let src = r#"
            #[cfg_attr(feature = "x", derive(Deserialize))]
            struct A;
        "#;
        let got = scan_derives_with_ctx(src, &ctx);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].0, "A");
        assert_eq!(got[0].1, vec!["Deserialize"]);
    }

    #[test]
    fn scan_derives_cfg_attr_strict_gates_on_features() {
        // Strict mode: only emit when the predicate evaluates true against
        // the active feature set.
        let ctx_on = CfgCtx {
            permissive_features: false,
            features: HashSet::from(["x".to_owned()]),
        };
        let ctx_off = CfgCtx {
            permissive_features: false,
            features: HashSet::new(),
        };
        let src = r#"
            #[cfg_attr(feature = "x", derive(Deserialize))]
            struct A;
        "#;
        assert_eq!(scan_derives_with_ctx(src, &ctx_on).len(), 1);
        assert!(scan_derives_with_ctx(src, &ctx_off).is_empty());
    }

    #[test]
    fn scan_derives_cfg_attr_compound_predicates() {
        // not(feature = "x") flips. Strict mode without `x` makes the
        // negation true, so the derive expands.
        let ctx = CfgCtx {
            permissive_features: false,
            features: HashSet::new(),
        };
        let src = r#"
            #[cfg_attr(not(feature = "x"), derive(Deserialize))]
            struct A;

            #[cfg_attr(all(feature = "x", feature = "y"), derive(Serialize))]
            struct B;

            #[cfg_attr(any(feature = "x", feature = "y"), derive(Clone))]
            struct C;
        "#;
        let got = scan_derives_with_ctx(src, &ctx);
        let names: Vec<&str> = got.iter().map(|(n, _)| n.as_str()).collect();
        assert!(names.contains(&"A"), "A should expand (not(feature=x) is true)");
        assert!(!names.contains(&"B"), "B should not expand (all of inactive features)");
        assert!(!names.contains(&"C"), "C should not expand (any of inactive features)");
    }

    #[test]
    fn scan_derives_cfg_attr_non_derive_ignored() {
        // cfg_attr can wrap any attribute; we only care about `derive`.
        let ctx = CfgCtx {
            permissive_features: true,
            features: HashSet::new(),
        };
        let src = r#"
            #[cfg_attr(feature = "x", serde(rename_all = "kebab"))]
            #[derive(Foo)]
            struct A;
        "#;
        let got = scan_derives_with_ctx(src, &ctx);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].1, vec!["Foo"]);
    }

    #[test]
    fn scan_derives_handles_multiple_items() {
        let src = r#"
            #[derive(A)] struct One;
            #[derive(B, C)] enum Two { X }
            #[derive(D)] union Three { a: u32 }
        "#;
        let got = scan_derives(src);
        assert_eq!(got.len(), 3);
        assert_eq!(got[0], ("One".to_string(), vec!["A".to_string()]));
        assert_eq!(
            got[1],
            ("Two".to_string(), vec!["B".to_string(), "C".to_string()])
        );
        assert_eq!(got[2], ("Three".to_string(), vec!["D".to_string()]));
    }

    #[test]
    fn scan_derives_ignores_attrs_inside_strings() {
        // syn parses this correctly: the inner snippet is a string literal,
        // not source code. The hand-rolled scanner needed careful handling
        // for this; syn just works.
        let src = r##"
            const S: &str = "#[derive(Fake)] struct NotReal";
            #[derive(Real)]
            struct R;
        "##;
        let got = scan_derives(src);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].0, "R");
        assert_eq!(got[0].1, vec!["Real"]);
    }

    #[test]
    fn scan_derives_handles_nested_block_comments() {
        // The hand-rolled scanner mishandled `/* /* */ */`. syn does it right.
        let src = r#"
            /* outer /* inner */ still in outer */
            #[derive(Visible)]
            struct V;
        "#;
        let got = scan_derives(src);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].0, "V");
    }

    #[test]
    fn scan_derives_walks_module_bodies() {
        let src = r#"
            mod inner {
                #[derive(Nested)]
                pub struct Buried;
            }
        "#;
        let got = scan_derives(src);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].0, "Buried");
        assert_eq!(got[0].1, vec!["Nested"]);
    }

    #[test]
    fn scan_derives_walks_function_bodies() {
        // serde's `test_suite/` defines many types inside #[test] fn bodies.
        // The previous scanner missed these because it scanned linearly and
        // saw `fn` as a reset. syn walks into Stmt::Item.
        let src = r#"
            fn test_case() {
                #[derive(Deserialize)]
                struct Inner { x: u32 }
                let _: Inner = todo!();
            }
        "#;
        let got = scan_derives(src);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].0, "Inner");
        assert_eq!(got[0].1, vec!["Deserialize"]);
    }

    #[test]
    fn resolve_with_imports_prefers_imported_symbol() {
        use scip::types::SymbolInformation;
        let imported = "rust-analyzer cargo serde_core 1.0.228 de/Deserialize#";
        let shadow = "rust-analyzer cargo serde_test_suite 0.0.0 fake_serde/Deserialize#";
        let si_imported = SymbolInformation {
            symbol: imported.to_owned(),
            kind: scip::types::symbol_information::Kind::Trait.into(),
            display_name: "Deserialize".into(),
            ..Default::default()
        };
        let si_shadow = SymbolInformation {
            symbol: shadow.to_owned(),
            kind: scip::types::symbol_information::Kind::Trait.into(),
            display_name: "Deserialize".into(),
            ..Default::default()
        };
        let sym_info: HashMap<&str, &SymbolInformation> =
            HashMap::from([(imported, &si_imported), (shadow, &si_shadow)]);
        let by_name: HashMap<&str, Vec<&str>> =
            HashMap::from([("Deserialize", vec![imported, shadow])]);
        let imports: HashMap<(&str, &str), &str> =
            HashMap::from([(("foo/src/lib.rs", "Deserialize"), imported)]);

        // With the file's import in scope: pick the imported one, full stop.
        let got = resolve_with_imports(
            "Deserialize",
            Some("foo/src/lib.rs"),
            &imports,
            &by_name,
            Some("serde_test_suite"),
            -10,
            true,
            scip::types::symbol_information::Kind::Trait.value(),
            &sym_info,
        );
        assert_eq!(got, Some(imported));

        // Without a file context: fall back to the same-pkg-deprefer heuristic.
        let got_no_file = resolve_with_imports(
            "Deserialize",
            None,
            &imports,
            &by_name,
            Some("serde_test_suite"),
            -10,
            true,
            scip::types::symbol_information::Kind::Trait.value(),
            &sym_info,
        );
        assert_eq!(got_no_file, Some(imported));
    }

    #[test]
    fn scan_derives_on_unparseable_input_returns_empty() {
        // Should not panic — incomplete code might be passed in from a watcher
        // during a half-written edit.
        let got = scan_derives("fn broken( { struct Foo");
        assert!(got.is_empty());
    }

    #[test]
    fn pkg_of_returns_third_token() {
        assert_eq!(
            pkg_of("rust-analyzer cargo serde 1.0.228 de/Deserialize#"),
            Some("serde")
        );
        assert_eq!(pkg_of("local 0"), None);
    }
}
