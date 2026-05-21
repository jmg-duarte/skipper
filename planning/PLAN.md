# skipper — Implementation Plan

A backend-agnostic, Rust-first code knowledge graph exposed as a local MCP server for Claude Code.
First backend: **rust-analyzer via SCIP**. Future backends slot in behind a single `Indexer` trait.

Name: **skipper** — SCIP is pronounced "skip", and a skipper navigates.

---

## Status

Phases 0–5 are complete (see `git log` for history; SUMMARY-01.md … SUMMARY-04.md document early phases).

Phase 6a landed in commit `c85ad89`: the in-process `ra_ap_*` indexer for the cold full-index path, behind the `ra-inproc` cargo feature (default off). The binary `rust-analyzer scip` invocation stays compiled in and remains the default, so existing users keep their current path. When `ra-inproc` is enabled the new indexer wins via registry order + `find(detect)` selection.

Phase 6 (warm incremental sync) lands here: `RustAnalyzerInprocIndexer::index_incremental` now reuses the warm `AnalysisHost` + `Vfs` from `self.state`, drives source changes through `Vfs::set_file_contents` + `take_changes` + `ChangeWithProcMacros`, and re-emits SCIP via the cached salsa graph. Acceptance: `inproc_warm.rs` shows cold ≈ 14s vs warm ≈ 20ms on a single-file edit (~700× speedup) against a synthetic crate. Cargo.toml/Cargo.lock edits and workspace mismatches cold-fall-through to a full reload.

Phases were renumbered when the ra_ap_* split was inserted ahead of impact/context and benchmarks. New numbering below; SUMMARY-04.md's reference to "Phase 6 = impact + context tools" matches the **new Phase 7**.

| Phase | State |
|---|---|
| 6 — Warm incremental ra_ap_* sync | ✅ done |
| 7 — Impact + context tools | ✅ done |
| 8 — Latency benchmarks | ✅ done |
| 9 — Derive-driven IMPL edges | ✅ done |

Phase 7 landed: `Store::impact_radius` does reverse BFS over CALL + IMPL edges; `Store::build_context` runs FTS5 + 1-hop expansion + ranked source snippets; two new MCP tools `skipper_impact` and `skipper_context` are wired up. Impl edges are synthesized from the `impl#[X][T]` descriptor in rust-analyzer's SCIP symbols (since `is_implementation` rows are never emitted) — `crates/skipper-scip/src/lib.rs::synthesize_impl_edges`. Across the fixtures: 168 (ripgrep) / 182 (serde) / 262 (tokio) IMPL edges synthesized. Workspace root is persisted to `meta.workspace_root` during sync so `build_context` can resolve snippet paths even without `--watch`. Acceptance: `tokio.toml` asserts impact(`tokio::spawn`, depth=2) ≥ 50 symbols; `serde.toml` asserts impact(`Visitor#`, depth=1) ≥ 20 implementors (the previously-blocked trait-impl assertion); `ripgrep.toml` asserts `build_context("WalkBuilder")` returns markdown containing the seed and its source path.

Phase 8 landed: criterion benches under `crates/skipper-scip/benches/` for the query side (`store_queries.rs`) and the ingest pipeline (`index_time.rs`), plus hand-driven full-index walltimes in `BENCHMARKS.md` at the repo root. The headline numbers (Apple aarch64 / 10 cores): full `skipper index tokio` 20.8 s cold (target < 30 s); `impact_radius(tokio::spawn, depth=3)` 36 ms median (target < 1 s); `callers(tokio::spawn, depth=3)` 35 ms median (target < 200 ms); `search` and `node` low-µs across all fixtures. Every Phase 8 target is met by ≥ 5× headroom. Benches reuse `tests/common/mod.rs` via `#[path = ...]` so the existing fixture-cache helper keeps a single source of truth for fixture wiring.

Phase 9 landed: derive-driven IMPL edges. rust-analyzer's SCIP traversal walks source-file tokens, so `#[derive(Trait)]`-generated impl blocks (which are synthetic, not on disk) never produced `impl#[X][Trait]` symbols — `impact_radius` on `Serialize`/`Deserialize` undercounted by 90%+. The `synthesize_derive_impl_edges` pass in `crates/skipper-scip/src/lib.rs` reads each SCIP document's source file via `workspace_root.join(doc.relative_path)`, runs the **`skipper-rust-parse`** crate's `derive_sites()` scanner over `#[derive(…)]` and `#[cfg_attr(p, derive(…))]` attributes attached to `struct|enum|union` items, and emits one IMPL edge per (type, trait) pair. Type resolution is exact (the derive lives directly above its target, so we pin to a `(file, display_name)` map); trait resolution prefers per-file `use`-statement imports (`build_per_file_imports`) and falls back to the same-package-deprefer heuristic. `ingest` gained a public `ingest_with_root` variant; production callers (`skipper-cli`, `skipper-mcp`'s watcher) pass `Some(workspace)`, synthetic SCIP tests pass `None`. The serde fixture jumped from 182 → 577 IMPL edges; `impact` assertions in `tests/fixtures/expected/serde.toml` enforce ≥100 implementors each for `Deserialize#` and `Serialize#` (observed: 218 / 184).

The Rust source parsing lives in `crates/skipper-rust-parse/` (a new workspace crate): `syn::parse_file` + a recursive visitor that descends into module bodies, function bodies, and impl-block items. `cfg_attr` predicates evaluate against `SKIPPER_CARGO_FEATURES` — permissive when unset (`feature = "x"` always true; matches `--all-features` IDE semantics), strict when set to a comma list. Compound predicates `not(...)`, `all(...)`, `any(...)` recurse. The crate ships 12 unit tests covering both modes plus the corner cases (raw strings, nested block comments, parse errors, nested items).

**Fixture dev workflow.** The `tests/common` helper now reuses a cached `target/skipper-fixtures/<indexer>/<fixture>/index.scip` if one exists, so iterating on ingest code only costs a sub-second re-ingest. Drop just the `skipper.db` files to pick up ingest changes; pass `SKIPPER_FIXTURE_REFRESH=1` to force rust-analyzer to regenerate the SCIP itself.

### Open follow-ups

Defects / known limitations the gates caught. Don't let them rot — address before or during the phase that depends on them.

- **Impl-edge resolution falls back to same-package-deprefer when imports are absent.** SCIP's `ROLE_IMPORT` occurrences feed a per-file `(file, name) → symbol` map (`build_per_file_imports`); when the file the impl lives in actually imports a `T`, that import wins. Files without an explicit `use T` (e.g. globs, prelude-only, fully-qualified paths) fall through to the −10 same-pkg-bonus heuristic. Acceptable for v1; precision only degrades when two crates expose unrelated traits with the same simple name *and* the impl-site file doesn't import either.
- **`#[cfg_attr(predicate, derive(...))]` evaluates permissively by default.** The derive scan now expands conditional derives. With `SKIPPER_CARGO_FEATURES` unset (or `all`), every `feature = "x"` check evaluates true (max-recall default, matches `--all-features` IDE semantics). With an explicit list, `feature = "x"` is checked against the set. `cfg(test)`, `target_os = …`, etc. always evaluate true (we don't know the build target). Compound predicates `not(...)`, `all(...)`, `any(...)` recurse. Predicates we don't recognize default to true (still permissive).
- **Macro-expansion attribution gap.** `#[tokio::main]` callers of `tokio::spawn` route through expanded async blocks (kind=Local), not back to source-level `main()`. Currently `tokio.toml` asserts call-edge volume instead. May be a rust-analyzer SCIP limitation; revisit with smaller hand-written cases when convenient.
- **No runtime auto-fallback when in-proc fails.** If `load_workspace_at` errors at runtime, we surface the error rather than falling through to the binary indexer. Rare in practice (toolchain drift, OOM); revisit if it bites.
- **Warm incremental can't pick up new files outside existing source roots.** `Vfs::set_file_contents` auto-allocates a `FileId` for unseen paths, but rust-analyzer's source-root partition is set once during `load_workspace_at` and not re-derived on incremental sync. New `.rs` files inside an existing crate's `src/` directory work (they fall under the crate's source root), but a file that would create a new crate or move outside any source root would be silently dropped on the warm path. Falls back to cold load when `Cargo.toml`/`Cargo.lock` change; revisit if users hit the in-between case.
- **Nested `.gitignore`s in the watcher.** v1 reads only the workspace-root `.gitignore`. A `.gitignore` in `crates/foo/` is ignored. v2: per-directory cache, or `WalkBuilder` semantics inside the matcher.

---

## Vision

A single static binary that:

1. Indexes a Rust workspace into a local SQLite graph (via `rust-analyzer scip`).
2. Exposes MCP tools (search, callers, callees, impact, context) to Claude Code over stdio.
3. Watches files and incrementally re-indexes.
4. Is architected so adding TypeScript, Python, etc. is one new module behind the `Indexer` trait — nothing else changes.

**Local-only.** Everything runs on the user's machine. No network, no auth, no telemetry. The MCP transport is stdio. The database is a SQLite file in `.skipper/`.

## Non-negotiable principles

1. **SCIP is the universal data model.** Do not invent a parallel internal symbol/occurrence model. The graph store reads SCIP and writes SCIP-shaped rows.
2. **The `Indexer` trait is the only language-specific seam.** Everything from SCIP ingestion upward is generic.
3. **MCP stdio = zero stdout writes.** All logging goes to **stderr** via `tracing_subscriber`. A single `println!` will silently kill the server.
4. **Test against real fixtures from day one.** Pin `serde`, `ripgrep`, and `tokio` as git submodules under `tests/fixtures/`.
5. **Stop and ask the human for any architecture decision not specified here.** Don't invent.

## Toolchain

- Rust edition **2024**, `rust-version = "1.94"`, workspace `resolver = "3"`.

## Pinned stack

| Crate | Version | Features |
|---|---|---|
| `tokio` | 1.x | `["full"]` |
| `rmcp` | 1.7 | `["server", "transport-io", "macros", "schemars"]` |
| `rusqlite` | 0.37 | `["bundled-full"]` (enables FTS5) |
| `scip` | 0.7 | — |
| `notify` | 8 | — |
| `notify-debouncer-full` | 0.5 | — |
| `clap` | 4 | `["derive"]` |
| `ignore` | 0.4 | — |
| `tracing` + `tracing-subscriber` | latest | `tracing-subscriber` with `["env-filter"]` |
| `async-trait` | 0.1 | — |
| `schemars` | 1 | — |
| `serde` + `serde_json` | latest | `serde` with `["derive"]` |
| `anyhow` + `thiserror` | latest | — |

---

## Phase 6 — Warm incremental ra_ap_* sync

**Goal:** Make 2nd+ syncs in a long-running `skipper serve --watch` (or repeated `skipper sync .` invocations within a single process) sub-second by reusing the held `AnalysisHost` + `Vfs` from Phase 6a, instead of cold-loading the workspace each time.

**Background:** Phase 6a (commit `f4e9cda`) added `RustAnalyzerInprocIndexer` and stashes `InprocState { workspace, host, vfs }` after each `index()`. The trait's default `index_incremental` still calls `index()` (cold load), so every debounced batch pays the ~30s `load_workspace_at` cost. This phase wires the warm path through.

**Build:**

- Override `Indexer::index_incremental(workspace, changed, out_dir)` on `RustAnalyzerInprocIndexer`.
- **Cold-fall-through.** If `self.state` is `None` or its `workspace` doesn't match the call's workspace, drop the stale state and delegate to `index_blocking` (full cold load + restash). If `Cargo.toml` or any `Cargo.lock` is in `changed`, also cold-load — crate-graph changes are out of scope for this phase.
- **Warm path.** Lock `self.state` for the duration of the sync:
  1. For each `changed` path: read the file from disk (or detect deletion); call `state.vfs.set_file_contents(VfsPath::from(abs), contents)`.
  2. Drain via `state.vfs.take_changes()`.
  3. Fold the resulting `ChangedFile`s into a `hir::ChangeWithProcMacros`.
  4. `state.host.apply_change(change)`.
  5. Re-emit SCIP via the existing `emit_scip(&state.host, &state.vfs, &state.workspace, out_dir)`. Salsa's per-query caches make this near-free for files that didn't move.

**API verification needed before implementing** (against pinned `ra_ap_* 0.0.333`):

- `ChangeWithProcMacros` construction — is `change_file(file_id, Option<Arc<str>>)` still the method? Where does the type re-export from (`hir::`, `ide_db::base_db::`)?
- `AnalysisHost::apply_change(change)` — confirm signature; older revisions took plain `Change`, not `ChangeWithProcMacros`.
- File creation (new `.rs` file appears): does `vfs.set_file_contents` on an unknown path auto-assign a `FileId`, or do we need to register through the source-root config?
- File deletion: does `set_file_contents(path, None)` suffice, or do we need a separate `vfs.delete(path)`?

**Acceptance:**

- 1st `skipper sync .` on `tests/fixtures/tokio` (cold load): ~30s, unchanged vs Phase 6a.
- 2nd `skipper sync .` after a single-file edit, **same process** (long-running test harness — `cargo sync` from CLI spawns a fresh process so the state is cold per invocation): **< 1s wall time.** Headline criterion.
- `inproc_compare.rs` still passes — semantic equivalence preserved across the warm path.
- New test (`inproc_warm.rs`): index serde, edit a function in a tempdir clone, run `index_incremental`, assert the resulting store reflects the mutation (the new symbol appears in `search`, the old one's edges change).

**Out of scope (defer to a later phase if it bites):**

- Crate-graph changes (`Cargo.toml` edits, new deps). Fall through to cold load.
- Selective per-file SCIP emission. Re-emit the whole graph and rely on salsa caches.
- Cancellation: a second sync arriving while one is in progress just blocks on the mutex. Watcher debouncing already batches close-in-time events.

---

## Phase 7 — Impact + context tools

**Goal:** The two non-trivial graph queries that earn the agent-efficiency win.

**Build:**

- `Store::impact_radius(symbol, depth)` — transitive callers plus implementors, deduped. Same BFS as `callers` but traversing both `call` and `impl` edges. **Depends on the `impl` edges follow-up above.**
- `Store::build_context(task: &str, max_nodes: usize)` — FTS5 search by name, expand by 1-hop callers/callees, rank by edge count, read source snippets from disk for the top N. Markdown output by default; JSON optional.
- Two new MCP tools: `skipper_impact`, `skipper_context`.

**Tool descriptions matter.** Include guidance in the MCP tool description that mirrors the original CodeGraph's pattern: *"do not re-read files skipper_context already returned source for; the snippets are complete and authoritative."*

**Acceptance:**

- `skipper_impact` on `tokio::spawn` at depth=2 returns ≥ 50 symbols, none nonsense.
- `skipper_context("retry logic")` against `ripgrep` returns plausible files — verify by eye.
- Manual test: ask Claude Code "explain how task spawning works in this codebase" against the tokio fixture; agent should make ≤ 5 tool calls total.

---

## Phase 8 — Latency benchmarks (Benchmark Layer 2)

**Goal:** Quantify and pin the performance budget so regressions are caught early.

**Build:**

- `criterion` benches in `benches/` for each `Store` method against all three fixtures.
- `benches/index_time.rs` — full-index wall time per fixture.
- A `BENCHMARKS.md` committed at repo root, updated when numbers change meaningfully.

**Target numbers** (agent: adjust based on what you actually measure, but flag big misses):

- `search` / `node`: p95 < 50 ms on `tokio`-sized repos.
- `callers` / `callees` at depth 3: p95 < 200 ms.
- `impact` at depth 3: p95 < 1 s.
- Full index on `tokio`: < 30 s on a warm cache.

**Layer 3 (agent-behavior) is explicitly post-v1.** Sketch the harness using `claude -p "<question>" --output-format stream-json` parsing tool-call events, but do not gate v1 on it.

---

## Phase 9 — Derive-driven IMPL edges

**Goal:** Make `impact_radius` on derive-heavy traits (`Serialize`, `Deserialize`, etc.) match user intuition. rust-analyzer's SCIP walker visits source-file tokens, so it never emits `impl#[X][T]` for `#[derive(T)] struct X` — the impl block is synthesized, not on disk. Before this phase, serde's `impact_radius(Deserialize#, depth=1)` returned ~5 implementors (hand-written only) against a fixture with ~400 derive sites.

**Build:**

- New `synthesize_derive_impl_edges` in `crates/skipper-scip/src/lib.rs`. Iterates `Index::documents`, reads each source file at `workspace_root.join(doc.relative_path)`, runs `scan_derives()` (a small in-tree tokenizer-ish scanner), and emits one `KIND_IMPL` edge per (type, trait) pair.
- `scan_derives` handles multi-line `#[derive(...)]`, `::path::To::Trait` last-segment extraction, stacked attributes between the derive and the type, `pub`/`pub(crate)` modifiers, line and block comments, and string-literal-safe `#[` matching. Skips `#[cfg_attr(...)]` (no cfg predicate evaluation in v1).
- Type resolution is exact: a `(file, display_name) → defining symbol` map, built from definition occurrences in the SCIP, pins each derive's receiver to the symbol defined in that exact file. Trait resolution reuses the existing `resolve_by_name` (with the same "deprefer same-package" heuristic that fixed the `serde_test_suite::fake_serde::Deserialize` shadowing in Phase 7).
- New public `ingest_with_root(scip_path, store, indexer, workspace_root: Option<&Path>)`. The old `ingest(...)` keeps its 3-arg signature and delegates with `None` so callers that don't have a workspace (purely synthetic test SCIPs) stay terse. Production callers (`skipper-cli`, `skipper-mcp::watcher`) pass `Some(workspace)`.

**Acceptance:**

- 8 new unit tests for the scanner (simple, multi-line, `cfg_attr` skip, item-reset, multiple items, in-string `#[derive]`, block comments, path stripping).
- `tests/impl_edges.rs` asserts ≥ 100 IMPL edges into each of `serde_core::Deserialize#` and `serde_core::Serialize#`. Pre-Phase-9 baseline was ~5 / ~3.
- `tests/fixtures/expected/serde.toml` adds two `[[impact]]` assertions (`Deserialize#` and `Serialize#`, depth=1, min_count=100). The fixture's `[[impact]] Visitor#` assertion remains the regression check for hand-written impls.
- Observed serde fixture: 182 → 577 total IMPL edges (3.2×); Deserialize 218, Serialize 184.

**Out of scope:**

- Evaluating `#[cfg_attr(predicate, derive(…))]` against the active feature set.
- Macro-expanded derive sites (e.g. `define_my_struct!(…)` that expands to `#[derive(…)] struct …`).
- Per-method IMPL edges from inside a derive (we only emit the type-level IMPL).

---

## Explicit v1 non-goals

- Additional indexers (TypeScript, Python, etc.). The `Indexer` trait is ready; implementations come later.
- Distribution beyond `cargo build --release`. No npm wrapper, no Homebrew, no GitHub Releases binaries. Local-only development build.
- Auth, remote mode, HTTP transport, OAuth. MCP stdio only.
- Telemetry of any kind.
- Layer 3 agent-behavior benchmarks (design later).
- Multiple unrelated workspaces under one DB.

---

## Agent guidance — read this before starting any phase

1. **When you hit a design decision not specified above, STOP and ask the human.** Examples requiring a question: changing the SQL schema, adding an MCP tool, modifying the `Indexer` trait signature, picking a different crate than the pinned stack.
2. **Do not invent a parallel data model.** If you find yourself writing `enum NodeKind { Function, Class, Method, ... }`, stop. Use `scip::symbol_information::Kind` directly. Cast to/from `i32` at the SQLite boundary.
3. **No stdout writes in the MCP code path.** The #1 footgun. Grep for `print` before declaring any phase complete.
4. **Test against real fixtures, not synthetic snippets.** Every quality assertion lives under `tests/fixtures/{serde,ripgrep,tokio}`.
5. **Commit at each phase boundary.** Don't stack phases into one commit. Each phase's acceptance criteria are the gate.
6. **If `rust-analyzer scip` fails on a fixture, that is a bug in our invocation, not in rust-analyzer.** Capture stderr and surface it.
7. **The trait boundary is a contract.** No code above `skipper-scip` is allowed to know what language it's working with.
