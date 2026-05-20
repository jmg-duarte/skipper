# Session Summary — skipper Phase 6a

## What was done

Phase 6a: in-process `ra_ap_*` indexer for the cold full-index path. The binary `rust-analyzer scip` invocation stays compiled in and runs whenever the `ra-inproc` cargo feature is off, so existing users keep their current path. The new indexer is preferred when both are compiled in (registry order + `find(detect)` selection) and stashes its `AnalysisHost` + `Vfs` after each load so Phase 6b can short-circuit the cold path.

Cardinality on serde lines up with the binary almost exactly (5 248 vs 5 248 nodes; 40 634 vs 40 819 edges, +0.5%). The initial 30% gap was traced to `CargoConfig::default()` leaving `sysroot: None` and `set_test: false`, which dropped every std-rooted symbol and every `#[cfg(test)]` edge.

This deviates from the original v1 non-goal "In-process `ra_ap_*` integration" — the user explicitly authorized the change to set up incremental graph building in a follow-up phase.

---

## Files written / modified

### `Cargo.toml` (workspace) — extended

- New `[workspace.dependencies]` entries for the rust-analyzer library crates, pinned at `0.0.333` (the release on 2026-05-18, in lockstep across the family):
  - `ide = { package = "ra_ap_ide", … }`
  - `ide-db = { package = "ra_ap_ide_db", … }`
  - `load-cargo = { package = "ra_ap_load-cargo", … }`
  - `vfs = { package = "ra_ap_vfs", … }`
  - `project-model = { package = "ra_ap_project_model", … }`
  - `rustc-hash = "2"`
- The `package = "..."` renames let the SCIP-emission code that we lift from rust-analyzer's `crates/rust-analyzer/src/cli/scip.rs` port without rewriting its `use ide::…; use ide_db::…;` imports.

### `crates/skipper-indexers/Cargo.toml`

- New cargo feature `ra-inproc`, default off, pulling in the optional `ra_ap_*` + `rustc-hash` + `scip` deps.
- Comment in the feature block notes that the build-time cost is significant (~100 extra crates, salsa + chalk + triomphe transitive) and that registry order makes ra-inproc preferred when on.

### `crates/skipper-indexers/src/ra_inproc.rs` — new

- ~450 LOC, lifted nearly verbatim from rust-analyzer's `cli/scip.rs` (the file's `SymbolGenerator`, `moniker_to_symbol`, `moniker_descriptors`, `compute_symbol_info`, `symbol_kind`, `text_range_to_scip_range`, `get_relative_filepath` helpers, plus the StaticIndex → SCIP iteration loop).
- `RustAnalyzerInprocIndexer { state: Arc<Mutex<Option<InprocState>>> }` — `&self` indexer with interior mutability so the trait stays unchanged. `InprocState { workspace, host, vfs }` is currently set after each `index()` call but not yet read; Phase 6b will consume it from `index_incremental`.
- `index()` runs the heavy work in `tokio::task::spawn_blocking` so the async runtime doesn't stall during the ~30s cold load.
- `CargoConfig` is **not** `::default()` — it explicitly sets `all_targets: true`, `set_test: true`, `sysroot: Some(RustLibSource::Discover)`. Without these the row counts diverge from the binary indexer by ~30%.
- `LoadCargoConfig` sets `proc_macro_processes: 1` (matches load-cargo's own integration tests; `0` disables proc-macro expansion entirely, which cuts derive-heavy edge counts in half on serde).

### `crates/skipper-indexers/src/lib.rs`

- Registers the new module under `#[cfg(feature = "ra-inproc")]`.
- `registry()` now lists ra-inproc **first** so the existing watcher selection (`find(|i| i.detect(...))`) preempts the binary indexer when both are compiled in.
- `#[allow(clippy::vec_init_then_push)]` on `registry()` — the conditional `#[cfg]`-gated pushes don't fit the `vec![]` literal pattern clippy suggests.

### `crates/skipper-cli/src/main.rs`

- `registry().first()` → `into_iter().find(|i| i.detect(&workspace))` so the CLI's selection matches the watcher's. Previously the CLI picked the first compiled-in indexer regardless of whether it detected the workspace; if ra-inproc was first in the registry but failed `detect()` (e.g., no `Cargo.toml`), the CLI would commit to it anyway.
- Split the empty-registry case ("rebuild with feature enabled") from the no-match case ("no compiled indexer recognized workspace") so the error message points the user at the right fix.
- Dropped the now-redundant post-selection `if !indexer.detect(...)` guard.
- `&*indexer` instead of `indexer.as_ref()` on the `Box<dyn Indexer>` — equivalent here, cleaner clippy.

### `crates/skipper-scip/Cargo.toml`

- New feature `ra-inproc = ["skipper-indexers/ra-inproc"]` so the comparison test can opt in with `cargo test -p skipper-scip --features ra-inproc`.

### `crates/skipper-scip/tests/common/mod.rs`

- `build()` factored into `build()` (selects via `find(detect)`) + `build_with(name, &dyn Indexer)` (does the work given an explicit indexer).
- New public `indexed_with(name, indexer_name) -> Result<FixtureStore>` for tests that need to address a specific indexer by `name()` rather than letting registry order pick.
- Cache path now namespaced by indexer slug: `target/skipper-fixtures/<indexer-slug>/<fixture>/skipper.db`. Without this, toggling `--features ra-inproc` between runs would reuse the binary indexer's DB and silently fail to exercise the new code path.
- `indexer_dir_name(name)` slugifies the indexer's `name()` (e.g. `"rust-analyzer (in-process)"` → `"rust-analyzer__in-process_"`) for the cache directory.
- `#![allow(dead_code)]` at the top: every test file imports the module via `mod common;` and uses a subset of its helpers, which trips the warning otherwise.

### `crates/skipper-scip/tests/inproc_compare.rs` — new

- Indexes serde with both indexers (via `indexed_with`), asserts each store satisfies the same `expected.toml` semantic assertions, then asserts row counts agree within 5%.
- Tolerance of 5% chosen as ~10× the observed 0.5% drift between the pinned `ra_ap_0.0.333` and a system `rust-analyzer` binary, so harmless ra-version bumps don't break the gate but config regressions like "someone reverted `set_test: true`" still trip it.
- Gated `#![cfg(feature = "ra-inproc")]` and marked `#[ignore]` (slow first run; needs `git submodule update --init`).

### `planning/PLAN.md`

- Removed "In-process `ra_ap_*` integration" from `## Explicit v1 non-goals`.
- Replaced the watcher follow-up entry: previously framed as "switch to ra_ap_*", now reframed as "warm state is held but `index_incremental` still cold-loads — that's the next phase".
- Status table updated: added "Warm incremental ra_ap_* sync" as next; left Phase 6 (impact/context) and Phase 7 (benchmarks) untouched.

---

## Tests added

| Crate | Test | Feature gate | Asserts |
|---|---|---|---|
| `skipper-scip` | `serde_inproc_matches_binary` | `ra-inproc`, `#[ignore]` | both stores pass `expected.toml`; node + edge counts agree within 5% |

Workspace test count: **21 → 21 + 1 ignored** (default features), **24 → 25** with `--features ra-inproc -- --ignored`.

---

## Acceptance criteria

| Criterion | Result |
|---|---|
| `cargo build --workspace --tests` (default) | ✅ clean |
| `cargo build --workspace --tests --features skipper-indexers/ra-inproc` | ✅ clean (63 crates compiled with feature on) |
| `cargo test --workspace` | ✅ 21 passed, 3 ignored (no regressions) |
| `cargo test -p skipper-scip --features ra-inproc --test inproc_compare -- --ignored` | ✅ 1 passed in 80.95s |
| `cargo clippy --workspace --tests --features skipper-indexers/ra-inproc` | ✅ no warnings |
| Cardinality alignment with binary indexer on serde | ✅ 0 % nodes, 0.5 % edges |

---

## Design notes

### Why both indexers stay compiled in (auto-fallback)

Cold `cargo build` with `ra-inproc` adds many minutes (salsa, chalk, ra_ap_* family). For users who don't want to pay that, the binary indexer remains the default. When `ra-inproc` *is* compiled in, the registry lists it first; `find(|i| i.detect(...))` in both the watcher and (newly) the CLI prefers it. If the in-proc load fails at runtime, we surface the error rather than silently falling back to the binary — true runtime fallback is a follow-up.

### The CargoConfig knobs that closed the 30% gap

`ra_ap_project_model::CargoConfig::default()` is sparse: `all_targets: false`, `set_test: false`, `sysroot: None`. Rust-analyzer's own binary builds its `CargoConfig` via `Config::cargo()` in `crates/rust-analyzer/src/config.rs`, which pulls these from user-facing settings that default to "discover" / `true`. The miss meant:

- `sysroot: None` — std-rooted symbols (`Vec`, `Option`, `core::ops::*`) didn't resolve, so all edges into the standard library disappeared.
- `set_test: false` — `#[cfg(test)]` modules were invisible, so every test-only call/use edge was dropped.
- `all_targets: false` — examples and benches weren't included, so their edges were dropped too.

Setting all three to the binary's defaults aligned the graphs to 0.5 % edge drift.

### Why `proc_macro_processes: 1` not `0`

The first cut used `0` (assumed "auto") and produced 28 224 edges to the binary's 40 634. The field is the literal number of proc-macro-server subprocesses to spawn — `0` means no server, which means no derive expansion, which means most of serde's `#[derive(Serialize)]`-driven edges vanish. `1` matches load-cargo's own integration tests (`crates/load-cargo/src/lib.rs:789`) and is enough to get full expansion for our cold-path use case. Higher values are for parallelism on huge workspaces; not relevant here.

### Per-indexer fixture cache

`target/skipper-fixtures/<name>/skipper.db` was a single per-fixture cache. If a user ran the existing `serde_quality` test, then enabled `--features ra-inproc` and re-ran, the cache (built by the binary indexer) would be reused — the in-proc indexer wouldn't get exercised. The fix: namespace by the indexer's `name()`. `target/skipper-fixtures/rust-analyzer/serde/` vs `target/skipper-fixtures/rust-analyzer__in-process_/serde/`. Old caches at the un-namespaced path are orphaned — users can `rm -rf target/skipper-fixtures` to reclaim.

### CLI selection alignment

The watcher already iterated via `find(|i| i.detect(...))` — the CLI did `registry().first()`. With ra-inproc inserted first in the registry, the CLI would commit to it for *any* workspace (even ones without `Cargo.toml`, where detect would say false). The CLI now mirrors the watcher's contract.

### State held but not yet consumed

`RustAnalyzerInprocIndexer::state` stores `Option<InprocState { workspace, host, vfs }>` after each `index()` call. Phase 6a never reads it back — every `index()` drops the previous state and reloads cold. The slot exists so Phase 6b can flip `index_incremental` from the default (which calls `index()` ⇒ full reload) to "apply VFS diffs to the held host, salsa-cancel + re-emit". The trait is unchanged; only the implementation evolves.

### What was NOT done (deferred to Phase 6b)

- Override `index_incremental` to reuse warm state. Until that lands, the watcher pays the full ~30s cold load on every debounced batch even with `--features ra-inproc` — same as without the feature.
- True runtime auto-fallback when `load_workspace_at` fails. The user explicitly chose "auto-fallback" as the design but Phase 6a treats `load_workspace_at` errors as fatal. Refining this is a follow-up if it bites in practice.

---

## Up next — Phase 6b (warm incremental ra_ap_* sync)

PLAN.md flags this as the next deliverable. The contract:

- Override `Indexer::index_incremental(workspace, changed, out_dir)` on `RustAnalyzerInprocIndexer`.
- If state is `None` or its `workspace` doesn't match: fall through to the cold `index_blocking` path.
- If state matches: read each changed file from disk, push into `state.vfs` via `set_file_contents`, take VFS changes, fold them into a `ChangeWithProcMacros`, apply via `state.host.raw_database_mut().apply_change(...)`, then re-emit SCIP through `emit_scip` (which iterates `StaticIndex.files` — salsa's per-query caches make this near-free for unaffected files).
- Acceptance: 2nd `skipper sync` on the tokio fixture drops from ~30s (cold) to sub-second.

The hard parts are likely the `ChangeWithProcMacros` construction (exact API in 0.0.333 needs verification) and handling file deletion / creation in the VFS, not the high-level flow.

---

## Model note

Session ran on **Opus 4.7** (1M context).
