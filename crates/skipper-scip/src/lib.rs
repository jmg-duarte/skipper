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

    synthesize_impl_edges(&sym_info, store)?;
    if let Some(root) = workspace_root {
        synthesize_derive_impl_edges(index, &sym_info, root, store)?;
    }

    Ok(())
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
                let Some(trait_sym) = resolve_by_name(
                    trait_name,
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
        // Receiver: same-package is correct nearly always (the impl block lives
        // alongside the type it impls for), so apply a positive bonus.
        let Some(x_sym) = resolve_by_name(x_name, &by_name, src_pkg, 10, false, trait_kind, sym_info)
        else {
            continue;
        };
        // Trait: same-package is *usually wrong* — the trait is imported from
        // another crate. Apply a negative bonus so the resolver prefers a
        // foreign-crate match (e.g. `serde_core/de/Deserialize#`) over a
        // shadowing local one (e.g. `serde_test_suite/fake_serde/Deserialize#`).
        // Falls back to the same-package match if no foreign candidate exists.
        let Some(t_sym) = resolve_by_name(t_name, &by_name, src_pkg, -10, true, trait_kind, sym_info)
        else {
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
/// has at least one derive, with the simple identifier of each derived
/// trait (last path segment).
///
/// Intentionally minimal: handles
///   - multi-line `#[derive(...)]`,
///   - `#[derive(::path::To::Trait)]` (last segment wins),
///   - chained attributes between the derive and the item (`#[serde(...)]`,
///     doc-comments, etc.),
///   - `pub`, `pub(crate)`, `pub(in path)` modifiers,
///   - line comments and block comments.
///
/// Intentionally skipped:
///   - `#[cfg_attr(predicate, derive(...))]` — without evaluating the cfg
///     predicate we'd emit edges that don't exist in the chosen build, which
///     is worse than emitting none.
///   - Raw string literals containing `#[` (very rare in attribute zones).
///   - Macro invocations that expand to derives — not detectable from source.
fn scan_derives(src: &str) -> Vec<(String, Vec<String>)> {
    let stripped = strip_rust_comments(src);
    let bytes = stripped.as_bytes();
    let n = bytes.len();
    let mut out = Vec::new();
    let mut pending: Vec<String> = Vec::new();
    let mut i = 0usize;

    while i < n {
        // Whitespace doesn't change pending state.
        if bytes[i].is_ascii_whitespace() {
            i += 1;
            continue;
        }

        // Attribute `#[...]` or `#![...]`.
        if bytes[i] == b'#' && i + 1 < n && (bytes[i + 1] == b'[' || bytes[i + 1] == b'!') {
            let body_start = if bytes[i + 1] == b'!' {
                if i + 2 >= n || bytes[i + 2] != b'[' {
                    pending.clear();
                    i += 1;
                    continue;
                }
                i + 3
            } else {
                i + 2
            };
            let Some(close) = find_matching(bytes, body_start - 1, b'[', b']') else {
                break;
            };
            let body = &stripped[body_start..close];
            if let Some(traits) = parse_derive_body(body) {
                pending.extend(traits);
            }
            // Non-derive attributes (including `#[cfg_attr(...)]`) are
            // transparent — they may stack with a derive over the same item.
            i = close + 1;
            continue;
        }

        // Modifier `pub`, optionally followed by `(...)`.
        if matches_keyword(bytes, i, "pub") {
            i += 3;
            while i < n && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            if i < n && bytes[i] == b'(' {
                let Some(close) = find_matching(bytes, i, b'(', b')') else {
                    break;
                };
                i = close + 1;
            }
            continue;
        }

        // Type def: `struct|enum|union NAME`.
        if let Some(kw_len) = type_keyword(bytes, i) {
            i += kw_len;
            while i < n && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            let name_start = i;
            while i < n && is_ident_byte(bytes[i]) {
                i += 1;
            }
            if i > name_start && !pending.is_empty() {
                let name = stripped[name_start..i].to_owned();
                out.push((name, std::mem::take(&mut pending)));
            }
            pending.clear();
            continue;
        }

        // Anything else (an `impl`, `fn`, `use`, identifier mid-expression,
        // a stray punctuation, etc.) breaks the attribute zone. Reset and
        // skip past whatever this is — advance to the next whitespace so we
        // don't get stuck mid-token.
        pending.clear();
        while i < n && !bytes[i].is_ascii_whitespace() {
            i += 1;
        }
    }
    out
}

fn parse_derive_body(body: &str) -> Option<Vec<String>> {
    // The attribute body looks like `derive(Foo, ::path::Bar)`. We tolerate
    // surrounding whitespace and a leading `derive` keyword followed by `(`.
    let body = body.trim();
    let after = body.strip_prefix("derive")?.trim_start();
    let inner = after.strip_prefix('(')?.strip_suffix(')')?;
    let mut traits = Vec::new();
    for raw in inner.split(',') {
        let s = raw.trim();
        if s.is_empty() {
            continue;
        }
        let last = s.rsplit("::").next().unwrap_or(s).trim();
        // Strip any trailing generic args, just in case (unusual in derives).
        let cutoff = last.find(['<', ' ']).unwrap_or(last.len());
        let name = &last[..cutoff];
        if !name.is_empty() && name.chars().all(|c| c.is_alphanumeric() || c == '_') {
            traits.push(name.to_owned());
        }
    }
    if traits.is_empty() { None } else { Some(traits) }
}

fn matches_keyword(bytes: &[u8], i: usize, kw: &str) -> bool {
    let end = i + kw.len();
    if end > bytes.len() {
        return false;
    }
    if &bytes[i..end] != kw.as_bytes() {
        return false;
    }
    // Must not be part of a larger identifier.
    let prev_ok = i == 0 || !is_ident_byte(bytes[i - 1]);
    let next_ok = end == bytes.len() || !is_ident_byte(bytes[end]);
    prev_ok && next_ok
}

fn type_keyword(bytes: &[u8], i: usize) -> Option<usize> {
    for kw in ["struct", "enum", "union"] {
        if matches_keyword(bytes, i, kw) {
            return Some(kw.len());
        }
    }
    None
}

fn is_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

/// Find the byte position of the closing bracket that matches the opening
/// bracket at `open_pos`. Tracks nesting; ignores brackets inside string
/// or char literals.
fn find_matching(bytes: &[u8], open_pos: usize, open: u8, close: u8) -> Option<usize> {
    let n = bytes.len();
    let mut depth = 1i32;
    let mut i = open_pos + 1;
    while i < n {
        let b = bytes[i];
        // Skip over string literals to avoid balancing brackets inside.
        if b == b'"' {
            i += 1;
            while i < n && bytes[i] != b'"' {
                if bytes[i] == b'\\' && i + 1 < n {
                    i += 2;
                } else {
                    i += 1;
                }
            }
            i += 1;
            continue;
        }
        if b == b'\'' {
            // Could be a lifetime (e.g. 'a) or a char literal ('x' or '\n'),
            // not always closed. Advance past the next char-like span. If the
            // 4th-or-so char is a `'`, it's a char literal; otherwise drop.
            let start = i;
            i += 1;
            if i < n && bytes[i] == b'\\' && i + 1 < n {
                i += 2;
            } else {
                i += 1;
            }
            if i < n && bytes[i] == b'\'' {
                i += 1;
            } else {
                // Treat as lifetime: rewind and skip the leading apostrophe only.
                i = start + 1;
            }
            continue;
        }
        if b == open {
            depth += 1;
        } else if b == close {
            depth -= 1;
            if depth == 0 {
                return Some(i);
            }
        }
        i += 1;
    }
    None
}

/// Replace Rust comments with spaces, preserving byte offsets. Handles line
/// comments (`// ... \n`), block comments (`/* ... */`, non-nested), and
/// leaves string/char literals untouched.
fn strip_rust_comments(src: &str) -> String {
    let bytes = src.as_bytes();
    let n = bytes.len();
    let mut out = Vec::with_capacity(n);
    let mut i = 0usize;
    while i < n {
        let b = bytes[i];
        // String literal: copy through as-is.
        if b == b'"' {
            out.push(b);
            i += 1;
            while i < n {
                let c = bytes[i];
                out.push(c);
                if c == b'\\' && i + 1 < n {
                    out.push(bytes[i + 1]);
                    i += 2;
                    continue;
                }
                i += 1;
                if c == b'"' {
                    break;
                }
            }
            continue;
        }
        // Line comment.
        if b == b'/' && i + 1 < n && bytes[i + 1] == b'/' {
            while i < n && bytes[i] != b'\n' {
                out.push(b' ');
                i += 1;
            }
            continue;
        }
        // Block comment (non-nested for simplicity; nesting is legal but rare).
        if b == b'/' && i + 1 < n && bytes[i + 1] == b'*' {
            out.push(b' ');
            out.push(b' ');
            i += 2;
            while i + 1 < n && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                out.push(if bytes[i] == b'\n' { b'\n' } else { b' ' });
                i += 1;
            }
            // Consume the closing `*/`.
            if i + 1 < n {
                out.push(b' ');
                out.push(b' ');
                i += 2;
            }
            continue;
        }
        out.push(b);
        i += 1;
    }
    String::from_utf8(out).unwrap_or_else(|_| src.to_owned())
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
    fn scan_derives_skips_cfg_attr() {
        // We deliberately don't expand cfg_attr in v1 (would emit edges that
        // don't exist for the chosen feature set).
        let src = r#"
            #[cfg_attr(feature = "x", derive(Deserialize))]
            struct A;
        "#;
        let got = scan_derives(src);
        assert!(got.is_empty(), "got {got:?}");
    }

    #[test]
    fn scan_derives_resets_on_unrelated_item() {
        let src = r#"
            #[derive(Foo)]
            fn not_a_type() {}
            #[derive(Bar)]
            struct Real;
        "#;
        let got = scan_derives(src);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].0, "Real");
        assert_eq!(got[0].1, vec!["Bar"]);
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
        // r##"..."## so the inner `"#` of the embedded snippet doesn't end
        // the raw string.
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
    fn scan_derives_block_comments() {
        let src = r#"
            /* block /* not nested handled */
            #[derive(Hidden)] struct H;
            */
            #[derive(Visible)]
            struct V;
        "#;
        let got = scan_derives(src);
        // Non-nested block comment: the inner `*/` ends the block. So the
        // first `#[derive(Hidden)] struct H;` IS exposed. Just check Visible
        // is captured — Hidden is collateral and acceptable.
        assert!(
            got.iter().any(|(name, _)| name == "V"),
            "expected to find V, got {got:?}"
        );
    }

    #[test]
    fn parse_derive_body_strips_paths() {
        assert_eq!(
            parse_derive_body("derive(Foo, ::serde::Deserialize, crate::Bar)"),
            Some(vec![
                "Foo".to_string(),
                "Deserialize".to_string(),
                "Bar".to_string(),
            ])
        );
    }

    #[test]
    fn parse_derive_body_rejects_non_derive() {
        assert_eq!(parse_derive_body("serde(rename = \"x\")"), None);
        assert_eq!(parse_derive_body("derive()"), None);
        assert_eq!(parse_derive_body("derive"), None);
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
