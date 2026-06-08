use std::collections::{HashMap, HashSet};
use std::path::Path;

use anyhow::Result;
use protobuf::{Enum, Message};
use scip::types::{Index, SymbolInformation};
use skipper_store::{EdgeRef, NodeRef, NoopProgress, Progress, Store};
use tracing::debug;

const KIND_CALL: i32 = 0;
const KIND_IMPL: i32 = 1;
const KIND_TYPE_OF: i32 = 3;
const KIND_REFERENCE: i32 = 4;

const ROLE_DEFINITION: i32 = 1;
const ROLE_IMPORT: i32 = 2;

pub fn ingest(
    scip_path: &Path,
    store: &Store,
    indexer_name: &str,
    synthesize_rust_impls: bool,
) -> Result<()> {
    ingest_with_root(
        scip_path,
        store,
        indexer_name,
        synthesize_rust_impls,
        None,
        &NoopProgress,
    )
}

/// Like `ingest`, but also reads source files under `workspace_root` to
/// synthesize IMPL edges from `#[derive(...)]` attributes. Pass `None`
/// when there is no on-disk source.
///
/// `synthesize_rust_impls` selects whether to run the rust-analyzer-specific
/// passes that recover IMPL edges from `impl#[X][T]` descriptors and
/// `#[derive(...)]` source — see [`Indexer::emits_rust_impl_descriptors`] in
/// `skipper-indexers`, which the caller consults to set this. Standard SCIP
/// (scip-python, …) emits `is_implementation` relationships directly and
/// passes `false`. `indexer_name` is recorded as node provenance only.
///
/// `progress` receives one `tick(1)` per SCIP document so callers can show a
/// real progress bar over the dominant ingest loop. Pass [`NoopProgress`]
/// when no UI is wanted.
pub fn ingest_with_root(
    scip_path: &Path,
    store: &Store,
    indexer_name: &str,
    synthesize_rust_impls: bool,
    workspace_root: Option<&Path>,
    progress: &dyn Progress,
) -> Result<()> {
    let bytes = std::fs::read(scip_path)?;
    let index = Index::parse_from_bytes(&bytes)?;
    debug!(
        docs = index.documents.len(),
        external = index.external_symbols.len(),
        "parsed SCIP index"
    );

    // RAII: if ingest_index returns Err, `tx` drops here and rolls back.
    let tx = store.transaction()?;
    ingest_index(
        &index,
        store,
        indexer_name,
        synthesize_rust_impls,
        workspace_root,
        progress,
    )?;
    tx.commit()
}

fn ingest_index(
    index: &Index,
    store: &Store,
    indexer: &str,
    synthesize_rust_impls: bool,
    workspace_root: Option<&Path>,
    progress: &dyn Progress,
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

    progress.set_total(index.documents.len() as u64);
    for doc in &index.documents {
        progress.tick(1);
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
                let Some((sl, sc, el, ec)) = parse_range(&occ.range) else {
                    debug!(symbol = occ.symbol.as_str(), len = occ.range.len(), "malformed SCIP range, skipping node");
                    continue;
                };
                store.upsert_node(NodeRef {
                    symbol: &occ.symbol,
                    kind,
                    name,
                    file: &doc.relative_path,
                    start_line: sl,
                    start_col: sc,
                    end_line: el,
                    end_col: ec,
                    signature: signature.as_deref(),
                    documentation: documentation.as_deref(),
                    indexer,
                })?;
            } else if occ.symbol_roles & ROLE_IMPORT == 0 {
                // Emit a call edge: enclosing_def → this symbol.
                //
                // `enc` may be a `local N` symbol (closure body, async block,
                // attribute-macro expansion like `#[tokio::main]`). `local`
                // symbols carry no navigable identity, so walk their
                // `enclosing_symbol` chain to the nearest non-local parent
                // before emitting. Without this, callers of e.g. `tokio::spawn`
                // from `#[tokio::main] fn main()` end up attributed to the
                // expanded async block, not to source-level `main()`.
                let ref_line = occ.range[0];
                if let Some(enc) = enclosing_def(&def_lines, &occ.enclosing_range, ref_line)
                    && enc != occ.symbol.as_str()
                    && let Some(src) = try_resolve_nonlocal(enc, &sym_info)
                    && src != occ.symbol.as_str()
                {
                    store.upsert_edge(EdgeRef {
                        src,
                        dst: &occ.symbol,
                        kind: KIND_CALL,
                        file: Some(&doc.relative_path),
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
                for k in rel_kinds(
                    rel.is_implementation,
                    rel.is_type_definition,
                    rel.is_reference,
                )
                .into_iter()
                .flatten()
                {
                    store.upsert_edge(EdgeRef {
                        src: &si.symbol,
                        dst: &rel.symbol,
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
            for k in rel_kinds(
                rel.is_implementation,
                rel.is_type_definition,
                rel.is_reference,
            )
            .into_iter()
            .flatten()
            {
                store.upsert_edge(EdgeRef {
                    src: &ext.symbol,
                    dst: &rel.symbol,
                    kind: k,
                    file: None,
                    line: None,
                })?;
            }
        }
    }

    // The two synthesis passes below decode rust-analyzer-specific SCIP:
    // `synthesize_impl_edges` reads `impl#[X][T]` symbol descriptors, and
    // `synthesize_derive_impl_edges` parses `#[derive(...)]` from Rust source.
    // Neither is meaningful for SCIP from other indexers (scip-python,
    // scip-typescript) — those emit standard relationship edges, already
    // handled above. The caller decides via the indexer's
    // `emits_rust_impl_descriptors()` capability, so we never scan for
    // descriptors that can't appear or Rust-parse e.g. `.py` files.
    if synthesize_rust_impls {
        let sym_to_file = build_sym_to_file(index);
        let per_file_imports = build_per_file_imports(index, &sym_info);

        // display-name → candidate symbols. Built once and shared between
        // `synthesize_impl_edges` and `synthesize_derive_impl_edges`, both of
        // which feed it into `resolve_with_imports` for trait/receiver lookup.
        let mut by_name: HashMap<&str, Vec<&str>> = HashMap::new();
        for (sym, si) in &sym_info {
            let n = si.display_name.as_str();
            if !n.is_empty() && !scip::symbol::is_local_symbol(sym) {
                by_name.entry(n).or_default().push(sym);
            }
        }

        synthesize_impl_edges(&sym_info, &by_name, &sym_to_file, &per_file_imports, store)?;
        if let Some(root) = workspace_root {
            synthesize_derive_impl_edges(
                index,
                &sym_info,
                &by_name,
                &per_file_imports,
                root,
                store,
            )?;
        }
    }

    Ok(())
}

/// `symbol → first defining file`. First-write-wins so the map is
/// deterministic across SCIP's stable document ordering.
fn build_sym_to_file(index: &Index) -> HashMap<&str, &str> {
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
            if occ.symbol.is_empty() || scip::symbol::is_local_symbol(&occ.symbol) {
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

/// Resolve a name via the file's own `use`-scope, falling back to
/// `resolve_by_name`'s global heuristic.
#[allow(clippy::too_many_arguments)]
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

/// Emit one `KIND_IMPL` edge per `#[derive(Trait)]` over struct/enum/union
/// items, parsed from source. rust-analyzer's SCIP doesn't visit these
/// synthetic impl blocks, so without this pass derive-driven impls are
/// missing. Type resolution is exact (same file as the derive); trait
/// resolution reuses `resolve_with_imports`.
fn synthesize_derive_impl_edges(
    index: &Index,
    sym_info: &HashMap<&str, &SymbolInformation>,
    by_name: &HashMap<&str, Vec<&str>>,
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
            if scip::symbol::is_local_symbol(&occ.symbol) {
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

    let trait_kind = scip::types::symbol_information::Kind::Trait.value();
    let mut emitted = 0usize;
    let mut seen: HashSet<(String, String)> = HashSet::new();

    for doc in &index.documents {
        let abs = workspace_root.join(&doc.relative_path);
        let src = match std::fs::read_to_string(&abs) {
            Ok(s) => s,
            Err(_) => continue,
        };
        let derives = skipper_rust_parse::derive_sites(&src);
        if derives.is_empty() {
            continue;
        }

        // Same-package context: pull from any def symbol in this document.
        let src_pkg = doc
            .occurrences
            .iter()
            .find(|o| !o.symbol.is_empty() && (o.symbol_roles & ROLE_DEFINITION) != 0)
            .and_then(|o| pkg_of(o.symbol.as_str()));

        for site in derives {
            let Some(&type_sym) =
                by_file_name.get(&(doc.relative_path.as_str(), site.type_name.as_str()))
            else {
                continue;
            };
            for trait_name in &site.traits {
                // Imports-first: if the file says `use serde::Deserialize`,
                // the derive's `Deserialize` is unambiguously that one — no
                // need for the same-package-deprefer heuristic. Falls back
                // when the derive uses a fully-qualified path or a glob-imported
                // name that SCIP didn't materialize as a per-name occurrence.
                let Some(trait_sym) = resolve_with_imports(
                    trait_name,
                    Some(doc.relative_path.as_str()),
                    per_file_imports,
                    by_name,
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
                store.upsert_edge(EdgeRef {
                    src: type_sym,
                    dst: trait_sym,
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

/// Emit one `KIND_IMPL` edge per `impl Trait for X` block, recovered
/// from rust-analyzer's structural `impl#[X][T]` symbol descriptors
/// (it emits no `is_implementation` relationships of its own).
fn synthesize_impl_edges(
    sym_info: &HashMap<&str, &SymbolInformation>,
    by_name: &HashMap<&str, Vec<&str>>,
    sym_to_file: &HashMap<&str, &str>,
    per_file_imports: &HashMap<(&str, &str), &str>,
    store: &Store,
) -> Result<()> {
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
            by_name,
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
            by_name,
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

        store.upsert_edge(EdgeRef {
            src: x_sym,
            dst: t_sym,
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

/// SCIP relationship flags aren't mutually exclusive — a single relationship
/// can be both `is_implementation` and `is_reference`, for example. Return
/// all matching edge kinds so callers can emit one edge per kind.
fn rel_kinds(is_impl: bool, is_type_def: bool, is_ref: bool) -> [Option<i32>; 3] {
    [
        is_impl.then_some(KIND_IMPL),
        is_type_def.then_some(KIND_TYPE_OF),
        is_ref.then_some(KIND_REFERENCE),
    ]
}

/// Walk `sym.enclosing_symbol` until we land on a non-`local` SCIP symbol,
/// or return `None` if the chain dead-ends in another local. `local N`
/// SCIP symbols (closure bodies, async blocks, macro expansions) have no
/// navigable identity, so callers want the nearest enclosing function or
/// method instead.
///
/// If `sym` is already non-local, returns `Some(sym)`. Cycle-guarded with
/// a small visited set in case rust-analyzer ever emits a self-referential
/// chain.
fn try_resolve_nonlocal<'a>(
    sym: &'a str,
    sym_info: &HashMap<&'a str, &'a SymbolInformation>,
) -> Option<&'a str> {
    if !scip::symbol::is_local_symbol(sym) {
        return Some(sym);
    }
    let mut cur = sym;
    let mut visited: HashSet<&str> = HashSet::new();
    while scip::symbol::is_local_symbol(cur) {
        if !visited.insert(cur) {
            return None;
        }
        let si = sym_info.get(cur)?;
        let next = si.enclosing_symbol.as_str();
        if next.is_empty() {
            return None;
        }
        cur = next;
    }
    Some(cur)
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

/// SCIP ranges are either `[line, start_col, end_col]` (single-line span) or
/// `[start_line, start_col, end_line, end_col]`. Any other shape is malformed
/// and indistinguishable from a legitimate origin-of-file (0,0,0,0) range, so
/// signal it as `None` and let callers decide whether to skip.
fn parse_range(range: &[i32]) -> Option<(i32, i32, i32, i32)> {
    match range.len() {
        3 => Some((range[0], range[1], range[0], range[2])),
        4 => Some((range[0], range[1], range[2], range[3])),
        _ => None,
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
    fn try_resolve_nonlocal_walks_chain_to_function() {
        use scip::types::SymbolInformation;
        let main_fn = "rust-analyzer cargo myapp 0.0.0 main().";
        let async_block = SymbolInformation {
            symbol: "local 0".into(),
            enclosing_symbol: main_fn.to_owned(),
            ..Default::default()
        };
        // A nested local (e.g. closure inside the async block) chains through.
        let closure = SymbolInformation {
            symbol: "local 1".into(),
            enclosing_symbol: "local 0".into(),
            ..Default::default()
        };
        let sym_info: HashMap<&str, &SymbolInformation> = HashMap::from([
            ("local 0", &async_block),
            ("local 1", &closure),
        ]);
        assert_eq!(try_resolve_nonlocal("local 0", &sym_info), Some(main_fn));
        assert_eq!(try_resolve_nonlocal("local 1", &sym_info), Some(main_fn));
        // Non-local input passes through unchanged.
        assert_eq!(try_resolve_nonlocal(main_fn, &sym_info), Some(main_fn));
    }

    #[test]
    fn try_resolve_nonlocal_dead_end_returns_none() {
        use scip::types::SymbolInformation;
        // Top-level local with no enclosing_symbol — no non-local exists, so
        // the resolver returns None and the caller skips edge emission.
        let orphan = SymbolInformation {
            symbol: "local 0".into(),
            enclosing_symbol: String::new(),
            ..Default::default()
        };
        let sym_info: HashMap<&str, &SymbolInformation> = HashMap::from([("local 0", &orphan)]);
        assert_eq!(try_resolve_nonlocal("local 0", &sym_info), None);
    }

    #[test]
    fn pkg_of_returns_third_token() {
        assert_eq!(
            pkg_of("rust-analyzer cargo serde 1.0.228 de/Deserialize#"),
            Some("serde")
        );
        assert_eq!(pkg_of("local 0"), None);
    }

    #[test]
    fn synthesize_rust_impls_flag_gates_impl_synthesis() {
        use scip::types::symbol_information::Kind;
        use scip::types::{Index, SymbolInformation};

        // A synthetic index carrying a rust-analyzer-style `impl#[A][B]`
        // descriptor plus the `A` struct and `B` trait it references. With the
        // synthesis flag on, `synthesize_impl_edges` resolves this to one IMPL
        // edge A→B; with it off (non-Rust SCIP) the pass is skipped — no edge.
        let a_sym = "rust-analyzer cargo foo 1.0.0 A#";
        let b_sym = "rust-analyzer cargo foo 1.0.0 B#";
        let impl_sym = "rust-analyzer cargo foo 1.0.0 impl#[A][B]";
        let mk = |symbol: &str, name: &str, kind: Kind| SymbolInformation {
            symbol: symbol.to_owned(),
            display_name: name.to_owned(),
            kind: kind.into(),
            ..Default::default()
        };
        let index = Index {
            external_symbols: vec![
                mk(a_sym, "A", Kind::Struct),
                mk(b_sym, "B", Kind::Trait),
                mk(impl_sym, "", Kind::Struct),
            ],
            ..Default::default()
        };

        let edges_for = |synthesize_rust_impls: bool| -> i64 {
            let dir = tempfile::tempdir().unwrap();
            let store = Store::open_or_init(&dir.path().join("skipper.db")).unwrap();
            let tx = store.transaction().unwrap();
            // The indexer name is provenance-only; the flag drives synthesis.
            ingest_index(&index, &store, "test", synthesize_rust_impls, None, &NoopProgress)
                .unwrap();
            tx.commit().unwrap();
            store.edge_count().unwrap()
        };

        // Flag on: the synthesis pass fires and resolves impl#[A][B] → A→B.
        assert_eq!(edges_for(true), 1);
        // Flag off (non-Rust SCIP): the descriptor-scanning pass is skipped.
        assert_eq!(edges_for(false), 0);
    }
}
