# Workspace Review 01

Consolidated findings from a parallel review of all seven crates in the
workspace. Each crate was reviewed independently against the same brief
(simplification, delegation, correctness, performance, test bugs, naming,
docs). The highest-signal items across crates are surfaced below.

## Highest-leverage simplifications

- **skipper-indexers ra_inproc.rs:280-316** — the lock-then-recurse pattern takes the state mutex twice on the cold-fall-through path (and triggers an `expect`). Restructure to one acquisition.
- **skipper-mcp tools** — return typed `Vec<NodeView>`/`Vec<EdgeView>` via `schemars` instead of hand-formatted strings. Lets clients consume structured JSON and lets rmcp set `is_error`.
- **skipper-cli** — `Index` and `Sync` differ only in one flag; `--db` + `--watch` derivation repeats across subcommands. Flatten into a shared `DbArg`/`WorkspaceArgs`.

## Delegation wins

- **scip crate** has `is_local_symbol()` — used nowhere; `starts_with("local ")` is open-coded 6 times in `skipper-scip`.
- **skipper-indexers** copies ~200 lines of SCIP emission verbatim from `rust-analyzer/crates/rust-analyzer/src/cli/scip.rs`. Upstreaming a `pub` export is the long-term play; in the meantime, drop `#[derive(Clone)] on TokenSymbols` and restructure `lib.rs:658` to avoid the per-token clone.
- **skipper-mcp watcher** — manual `WalkBuilder` + `.gitignore` re-parse re-implements what `ignore::WalkBuilder` already does internally with `.git_ignore(true)`. *(Addressed by documentation, not refactor: `ignore::dir::Ignore` is `pub(crate)`, so the watcher's path-test API has no public alternative short of pulling in `git2`. Justification lifted into the `LayeredGitignore` rustdoc so future readers don't re-flag.)*
- **skipper-cli** — `clap` `value_parser!` with range constraints would unify the unbounded `--limit` with the MCP cap of 100.

## Performance

- **skipper-store** — `bfs` issues one round-trip per node; rewrite as `WITH RECURSIVE` for large depths.
- **skipper-store** — missing `temp_store=MEMORY` pragma; `cache_size=10000` (~40 MB) is OK for staging but under-tuned for the MCP read connection.
- **skipper-indexers** — `emit_scip` is a full re-emit on every incremental sync, including when `applied_any == false`. Short-circuit on no-op.
- **skipper-indexers** — entire incremental sync (including `emit_scip`) runs under the state mutex, blocking concurrent MCP reads. Release the lock before emit using `analysis()` snapshot. *(Addressed by documentation: MCP reads go through `skipper_store::Store` and never touch `InprocState`, so today the state mutex only serializes back-to-back watcher reindexes — which we want. A comment in `incremental_blocking` records the snapshot-based recipe to apply if/when a live-analysis read path is introduced.)*
- **skipper-scip** — every upsert clones strings; switching the Store API to `&str`/`Cow<str>` would roughly halve allocation count on full-index runs.
- **skipper-scip** — the derive-impl scan and impl-block synthesis each build `by_name` independently. Build once in `ingest_index` and pass it.

## Test issues worth fixing

- **skipper-scip tests/inproc_warm.rs:126** — `warm * 4 < cold` wall-time assertion is flaky on loaded CI. Replace with an instrumentation counter on cold loads.
- **skipper-scip tests/impl_edges.rs:62-69** — silently returns success when the cached SCIP fixture is missing. `#[ignore]` or `panic!` with a hint.
- **skipper-mcp tests/mcp_e2e.rs** — every test only checks `!is_error.unwrap_or(false)`; tighten with `assert!(!text.starts_with("error:"))` now that handlers can actually set `is_error`.
- **skipper-mcp tests** — no negative cases at all (symbol not found, invalid params, oversized limit, empty query).
- **skipper-cli** — zero tests; `assert_cmd` smoke tests would catch clap regressions.

## Naming

- **skipper-indexers** `RustAnalyzerIndexer` (binary, out-of-process) vs `RustAnalyzerInprocIndexer` is a confusable pair. Rename the former to `RustAnalyzerBinaryIndexer`; rename feature `rust-analyzer` to `ra-binary` to mirror `ra-inproc`. Distinguish display names in logs (`"rust-analyzer/binary"` vs `"rust-analyzer/inproc"`).
- **skipper-store** `Store::open` opens *and* migrates — rename to `open_or_init` or split. `commit_swap` reads as "commit then swap"; it *is* the swap — call it `swap_into_place` or `promote_to`.
- **skipper-scip** `resolve_to_nonlocal` can return a local symbol — violates its name. Rename to `try_resolve_nonlocal` returning `Option<&str>`.
- **skipper-mcp** `SymbolParam` (singular) vs the plural neighbors. `skipper_status` conflates "is the server up" with "what's in the index"; consider `skipper_index_info`.
- **skipper-cli** `Sync` doesn't sync to a remote; rename to `reindex` or `refresh`. `Query` should be `search` to match the MCP tool name.

## Docs to tighten

- **skipper-indexers/Cargo.toml:11-14** and **ra_inproc.rs:1-14** — references to "Phase 6"/"Phase 6b" are stale (current work is Phase 10). Drop phase references; they age badly.
- **skipper-mcp tool descriptions** — `skipper_context` is 4 sentences with implementation detail ("FTS-searches, expands by 1-hop, ranks by edge density"). `skipper_callers/callees` mention "BFS traversal" — useless to the LLM. These strings ship to models, ruthlessly trim.
- **skipper-mcp lib.rs:117-123** — `maybe_fallback` doc lists three conditions, one of which is not actually implemented (selective fallback on load errors). Doc claims behavior the code doesn't have.
- **skipper-store** — `open_staging` (10-line rationale) and `commit_swap` (3 paragraphs) ramble. Move algorithmic notes into block comments inside the function, keep rustdoc to the public contract.
- **skipper-scip ingest_with_root** (lib.rs:23-30), **build_sym_to_file** (204-211), and `:312-320`/`:432-440` — multi-paragraph docs that should be one sentence or hoisted to a module doc.
