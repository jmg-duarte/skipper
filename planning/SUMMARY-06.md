# Session Summary — Phase 9 + Phase 10

## Overview

Two phases in one sitting:

1. **Phase 9 — Derive-driven IMPL edges.** Closed the biggest accuracy gap in skipper's graph: `impact_radius` on derive-heavy traits (`Serialize`, `Deserialize`, …) had been undercounting implementors by 90%+ because rust-analyzer's SCIP emission walks source-file tokens and skips the synthetic impl blocks produced by `derive` macros.

2. **Phase 10 — Resolution & robustness sweep.** Closed the six open follow-ups left after Phase 9, plus two structural refactors the user requested mid-session (`syn` swap, new `skipper-rust-parse` crate). Each fix is its own commit so reverts are surgical.

Total: **9 commits** on `main`, **zero failing tests**, **`planning/PLAN.md`'s open-follow-ups list now empty.**

---

## Phase 9 — Derive-driven IMPL edges

### Background

rust-analyzer's StaticIndex traversal visits tokens that live in on-disk source files. `#[derive(Trait)]` expands to a synthetic `impl Trait for X { … }` block that exists only in the macro-expansion output — it has no source tokens. So the SCIP emitter never sees it, and the `impl#[X][Trait]` symbol descriptor that `synthesize_impl_edges` reads (added in Phase 7) is never produced for derive-generated impls.

Concretely on the `serde` fixture (v1.0.228 + test_suite):
- `test_suite/` has 391 `#[derive(Deserialize)]` sites and 303 `#[derive(Serialize)]` sites.
- Only **5** Deserialize impls and **3** Serialize impls had previously surfaced as `impact_radius` results (the hand-written ones in `serde_core/src/de/impls.rs`).

### Fix

New `synthesize_derive_impl_edges` pass in `crates/skipper-scip/src/lib.rs`:

1. For each `Index::documents` entry, read the source file via `workspace_root.join(doc.relative_path)`.
2. Run a derive-attribute scanner (initially a 200-LOC hand-rolled state machine; replaced mid-Phase-10 with `syn` — see below).
3. For each `(type_name, derived_trait)` pair:
   - Look up `type_name` in a file-scoped `(file, display_name) → defining_symbol` map (exact match, since the derive site is directly above its target).
   - Look up the trait via `resolve_by_name` (heuristic with same-package depreferred, since traits are usually imported).
   - Emit one `KIND_IMPL` edge: `type_symbol → trait_symbol`.

### Signature change

`pub fn ingest(scip_path, store, indexer)` kept the 3-arg form for backwards compatibility (synthetic test SCIPs that have no on-disk source). New `pub fn ingest_with_root(scip_path, store, indexer, workspace_root: Option<&Path>)` carries the workspace root through to the derive synthesizer. Production callers (`skipper-cli`, `skipper-mcp::watcher`) pass `Some(workspace)`.

### Results

| Fixture | IMPL edges before | IMPL edges after | Δ |
|---|---|---|---|
| serde | 182 | 577 | +217% |
| `Deserialize#` implementors | 5 | 218 | +43× |
| `Serialize#` implementors | 3 | 184 | +60× |

New `[[impact]]` assertions in `tests/fixtures/expected/serde.toml` enforce ≥ 100 implementors each for `Deserialize#` and `Serialize#`. New regression test `tests/impl_edges.rs::serde_impl_edges_synthesized` asserts ≥ 100 each at the SCIP-ingest layer too.

### Commit

`28392e5 Phase 9: derive-driven IMPL edges`

---

## Phase 10 — Resolution & robustness sweep

The six follow-ups from Phase 9, each addressed in its own commit, plus two structural refactors.

### 10a. Replace hand-rolled scanner with `syn`

The Phase-9 scanner was a ~200-line state machine: tokenize attributes, modifiers, type keywords; strip comments; track string literals. It worked but mishandled nested block comments, missed types defined inside `fn` bodies (a serde `test_suite/` idiom), and was the kind of code that quietly accumulates edge cases.

Swap for `syn::parse_file` + a small recursive `visit_items` walker. `syn` is already transitively in the dep tree (via `serde_derive`), so the cost is one explicit dep and a marginal compile-time bump.

Wins:
- **Correctness.** Nested types in `fn` bodies now visited (via `Stmt::Item`), nested block comments handled, raw strings handled — anything the Rust compiler accepts.
- **Maintainability.** −285 / +136 LOC. Four small functions: `visit_items`, `visit_block_items`, `push_if_derives`, `collect_derive_paths`.
- **Robustness.** Parse failures return an empty list instead of producing garbage edges (new test `scan_derives_on_unparseable_input_returns_empty`).

Serde fixture IMPL count unchanged at 577 / 218 / 184 — the additional fn-body coverage doesn't add edges because those nested types get `local`-mangled SCIP symbols which the `by_file_name` map already filters out. **Pure refactor, no behavior drift.**

**Commit:** `1f5e90f Replace hand-rolled derive scanner with syn`

### 10b. Imports-first impl-edge resolution

Previously, both `synthesize_impl_edges` (hand-written impls) and `synthesize_derive_impl_edges` (derive sites) resolved a trait name via the global `by_name` map + a heuristic that depreferred same-package matches by −10. That works for serde (`serde_test_suite::fake_serde::Deserialize` loses to `serde_core::Deserialize`), but the precision wasn't grounded in anything stronger than name-arithmetic.

Now: SCIP's `ROLE_IMPORT` occurrences feed a `(file, name) → fully-qualified symbol` map (`build_per_file_imports`). When resolving a trait `T` in file `F`, check that map first — if the file actually `use`s a `T`, it's unambiguously that one. The heuristic only fires for files without an explicit `use` (glob imports, prelude-only, fully-qualified paths).

Also added `build_sym_to_file` so `synthesize_impl_edges` can recover an impl block's file from its symbol, then consult the import scope.

New test `resolve_with_imports_prefers_imported_symbol` exercises the path directly with a synthetic `SymbolInformation`.

Serde fixture counts unchanged — the heuristic was already routing correctly. The win is in the long-tail precision case where the heuristic alone would coin-flip.

**Commit:** `70b4381 Impl-edge resolution: imports-first lookup`

### 10c. `cfg_attr(predicate, derive(...))` expansion

Phase 9 deliberately skipped `#[cfg_attr(feature = "x", derive(Foo))]` because under-emitting was viewed as preferable to over-emitting when the cfg context wasn't known. Phase 10 reverses that judgment: for a navigation tool, recall matters more than precision.

New `CfgContext` in the scanner, configured from `SKIPPER_CARGO_FEATURES`:
- **Unset or `"all"`** → permissive mode: every `feature = "x"` predicate evaluates true. `cfg(test)`, `target_os = "linux"`, etc. also true. Matches `--all-features` IDE semantics.
- **Comma-separated list** (`"alloc,std,serde"`) → strict: `feature = "x"` matches only listed names.

Compound predicates recurse: `not(p)`, `all(p1, p2)`, `any(p1, p2)`. Predicates we don't understand default to true (still permissive).

Only ripgrep's fixture has cfg_attr-derive sites in our test set (4 sites under `feature = "arbitrary"` for `derive(arbitrary::Arbitrary)`). Quality tests still pass.

**Commit:** `2b389b2 Expand cfg_attr(predicate, derive(...)) with permissive eval`

### 10d. Extract Rust parsing to `skipper-rust-parse` crate

User-requested mid-session. The syn-based scanner and `CfgContext` were sitting inside `skipper-scip` alongside SCIP-domain logic; lifting them out gives each crate a single concern: SCIP ingestion vs. Rust source parsing.

New workspace crate `crates/skipper-rust-parse/`:
- `pub struct DeriveSite { type_name, traits }` — typed return value instead of `(String, Vec<String>)` tuples.
- `pub fn derive_sites(src) -> Vec<DeriveSite>` (auto context from env).
- `pub fn derive_sites_with_cfg(src, &CfgContext)` (explicit context for tests).
- `pub struct CfgContext` with `from_env`, `permissive`, `with_features`.
- 12 unit tests covering simple/multi-line/path-stripping, cfg_attr permissive vs. strict, compound predicates, string-embedded-attribute robustness, nested block comments, module + fn-body walking, unparseable input.

`skipper-scip`'s `Cargo.toml` swaps `syn.workspace = true` for `skipper-rust-parse.workspace = true`. `synthesize_derive_impl_edges` calls `skipper_rust_parse::derive_sites(&src)` and iterates `DeriveSite` structs.

**Commit:** `35fef8b Extract Rust source parsing to skipper-rust-parse crate`

### 10e. Resolve macro-expansion local symbols to source-level parent

Before: a call-edge whose enclosing definition resolves to a `local N` SCIP symbol (closure body, async block, attribute-macro expansion like `#[tokio::main]` or `#[tokio::test]`) emitted with `local N` as the edge's `src`. These edges were navigationally dead — `local N` has no display name, no file location users can act on. This was the gap the original `tokio.toml` worked around by asserting call-edge *volume* instead of specific callers.

rust-analyzer's SCIP emitter records each local symbol's containing item via `SymbolInformation.enclosing_symbol`. New `resolve_to_nonlocal` walks that chain until landing on a non-local function/method (or the chain dead-ends, in which case the edge is skipped — the local was at top scope and has no useful parent).

Edge emission now uses this when the enclosing definition is local. **Verified on the tokio fixture: zero `local N` callers of `tokio::spawn` remain after re-ingest.**

Tightened `tests/fixtures/expected/tokio.toml` to require `test_macro_can_be_used_via_use` (a `#[tokio::test]` fn that calls `spawn`) among the callers. This is the assertion the original PLAN gap was blocking.

**Commit:** `080a353 Resolve macro-expansion local symbols to their source-level parent`

### 10f. Runtime fallback from ra-inproc to the binary indexer

Previously, if `RustAnalyzerInprocIndexer::index()` or `index_incremental()` failed (`load_workspace_at` returning an error, toolchain drift, OOM during salsa cache prefill), the failure surfaced directly and the watcher/CLI stopped. With the `rust-analyzer` cargo feature also compiled in (the default), retry via the binary `rust-analyzer scip` path before giving up.

Opt out via `SKIPPER_RA_INPROC_NO_FALLBACK=1` for debugging in-proc failures (the fallback would otherwise mask them in logs).

Falls back equally for cold and incremental paths since the incremental codepath cold-falls-through on stale state — the same failure mode applies. After a fallback, in-proc warm state is dropped so the next sync starts clean.

**Commit:** `75f759b ra-inproc: runtime fallback to binary indexer on failure`

### 10g. Cold-fall-through on new files in warm incremental

`Vfs::set_file_contents` auto-allocates a `FileId` for any unseen path, but rust-analyzer's source-root partition is set during `load_workspace_at` and not re-derived on incremental sync. A new `.rs` file (especially one creating a fresh crate) would land in the Vfs as a `FileId` nobody owns: file text visible, but no crate, no module, no semantic effect.

Add `any_new_file`: walks the changed-path list and returns `Some(path)` for the first one whose canonicalized form has no `FileId` in the live `Vfs` (yet exists on disk). `incremental_blocking` checks this before entering the warm path; on `Some`, drop state and cold-load via `index_blocking`, which rebuilds the source-root partition.

New regression test `warm_incremental_cold_loads_on_new_file`: constructs a workspace with `mod added;` placeholder, cold-loads, creates `added.rs` after-the-fact, calls `index_incremental` with the new file, and asserts `brand_new_function` shows up in the resulting store.

**Commit:** `3be5581 ra-inproc: cold-fall-through when warm sync sees a new file`

### 10h. Nested `.gitignore` honoring in watcher

Previously the watcher only loaded the workspace-root `.gitignore`. A `crates/foo/.gitignore` (or any nested file) was silently ignored — polyglot/monorepo layouts could end up watching paths git itself wouldn't track.

Replace single `Gitignore` with `LayeredGitignore`: walks the workspace via `ignore::WalkBuilder` (with explicit prune list for `target/.git/.skipper/node_modules`), discovers all `.gitignore` files, builds one `Gitignore` per containing directory. `is_ignored` applies layers shallowest-first so deeper rules override shallower ones — matching git's "last matching pattern wins" semantics.

Two new tests gate this:
- `nested_gitignore_excludes_files_in_subcrate` — verifies a `crates/foo/.gitignore`'s rules are scoped to `crates/foo/` (a sibling crate isn't affected) AND that the workspace-root `.gitignore` still applies inside that subtree.
- `nested_negation_re_includes_against_outer_rule` — verifies an inner `!keeper.gen.rs` overrides an outer `*.gen.rs`, matching git's exact behavior.

Tricky implementation detail: `WalkBuilder` by default hides dotfiles, which would have hidden `.gitignore` itself. Set `hidden(false)`, then disable `git_ignore`/`git_global`/`git_exclude`/`parents` since the goal is to *find* `.gitignore` files, not have them filtered out. Pruning of `target/.git/.skipper/node_modules` happens via `filter_entry`.

**Commit:** `e89e93a watcher: honor nested .gitignore files`

---

## Test surface

Workspace test counts (default features):

| Crate | Before Phase 9 | After Phase 10 |
|---|---|---|
| `skipper-scip` (lib) | 12 | 14 (added: derive synthesizers, resolve helpers) |
| `skipper-rust-parse` (lib) | — | 12 (new crate) |
| `skipper-mcp::watcher` | 5 | 9 (added: nested-gitignore tests) |
| `skipper-scip::impl_edges` | 1 | 1 (tightened) |
| `skipper-scip::inproc_warm` | 1 | 2 (added: new-file cold-fall-through) |
| Fixture-quality assertions (serde / ripgrep / tokio) | 27 | 31 (added: 2 derive impacts on serde, 1 caller specificity on tokio) |

All tests pass on `cargo test --workspace` and `cargo test -p skipper-scip --features ra-inproc --include-ignored`. Clippy is clean on the workspace (one pre-existing warning in `scip_inspect`).

---

## Files modified / added

### New
- `crates/skipper-rust-parse/Cargo.toml`
- `crates/skipper-rust-parse/src/lib.rs` (380 LOC including 12 unit tests)
- `planning/SUMMARY-06.md` (this file)
- `crates/skipper-scip/tests/derive_impl_probe.rs` (one-off `#[ignore]` diagnostic, kept for future use)

### Modified
- `Cargo.toml` (workspace) — registered new crate, added `syn` workspace dep
- `crates/skipper-scip/Cargo.toml` — swapped `syn` for `skipper-rust-parse`
- `crates/skipper-scip/src/lib.rs` — the bulk of Phase 9/10 graph work
- `crates/skipper-scip/tests/common/mod.rs` — pass workspace root to ingest
- `crates/skipper-scip/tests/impl_edges.rs` — tightened Deserialize/Serialize gates
- `crates/skipper-scip/tests/inproc_warm.rs` — new-file test
- `crates/skipper-scip/benches/index_time.rs` — pass workspace root
- `crates/skipper-cli/src/main.rs` — use `ingest_with_root`
- `crates/skipper-mcp/src/watcher.rs` — `LayeredGitignore`, `ingest_with_root`
- `crates/skipper-indexers/src/ra_inproc.rs` — `maybe_fallback`, `any_new_file`, new-file detection
- `tests/fixtures/expected/serde.toml` — Deserialize / Serialize impact assertions
- `tests/fixtures/expected/tokio.toml` — `test_macro_can_be_used_via_use` caller assertion
- `planning/PLAN.md` — Phase 9 + 10 narratives, status table, known-design-choices section

---

## Commit log (chronological)

```
e89e93a watcher: honor nested .gitignore files
3be5581 ra-inproc: cold-fall-through when warm sync sees a new file
75f759b ra-inproc: runtime fallback to binary indexer on failure
080a353 Resolve macro-expansion local symbols to their source-level parent
35fef8b Extract Rust source parsing to skipper-rust-parse crate
2b389b2 Expand cfg_attr(predicate, derive(...)) with permissive eval
70b4381 Impl-edge resolution: imports-first lookup
1f5e90f Replace hand-rolled derive scanner with syn
28392e5 Phase 9: derive-driven IMPL edges
```

---

## Up next

The PLAN's open-follow-ups list is empty. Remaining items deliberately deferred:

- **Layer 3 agent-behavior benchmarks** — sketched in Phase 8 doc, explicitly post-v1.
- **Additional indexers** (TypeScript, Python, …) — the `Indexer` trait is ready, implementations are out of scope.
- **Distribution beyond `cargo build --release`** — local-only dev build remains the deliverable.
- **`SKIPPER_CFG_ATTR=strict` mode without `SKIPPER_CARGO_FEATURES`** set — currently the strict path requires the user to enumerate features; could grow a Cargo.toml-parsing default. Low priority.
- **Runtime gitignore reload** — `LayeredGitignore` is built once at watcher startup. If a `.gitignore` is added or edited at runtime, the change isn't picked up. Same scope ceiling as the original v1.

---

## Model note

Session ran on **Opus 4.7 (1M context)**.
