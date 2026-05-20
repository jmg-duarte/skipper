# skipper — Implementation Plan

A backend-agnostic, Rust-first code knowledge graph exposed as a local MCP server for Claude Code.
First backend: **rust-analyzer via SCIP**. Future backends slot in behind a single `Indexer` trait.

Name: **skipper** — SCIP is pronounced "skip", and a skipper navigates.

---

## Status

Phases 0–5 are complete. Indexer trait + refactor landed (commit `7c5dcc3`), fixture-backed quality tests are green across serde / ripgrep / tokio (commit `9ad112b`), and the watcher + atomic-swap sync path landed in Phase 5. See SUMMARY-01.md, SUMMARY-02.md, SUMMARY-03.md for Phase 0–2 implementation notes.

| Phase | State |
|---|---|
| 3 — `Indexer` trait + refactor | ✅ done (`7c5dcc3`) |
| 4 — Index quality tests | ✅ done (`9ad112b`) |
| 5 — File watcher + incremental sync | ✅ done |
| 6 — Impact + context tools | ⏭ next |
| 7 — Latency benchmarks | ⏳ pending |

### Open follow-ups

Real defects / known limitations the gate caught. Don't let them rot — address before or during the phase that depends on them.

- **No `impl` edges from rust-analyzer's SCIP.** `is_implementation` relationships aren't emitted on any of the three fixtures (0 impl edges across the board). The PLAN.md trait-impl assertion can't be written until ingest gains an alternate path (likely: synthesize impl edges from SCIP `Kind` info on impl-block definitions). Blocks the `impact` tool in Phase 6 if not fixed first.
- **Macro-expansion attribution gap.** `#[tokio::main]` callers of `tokio::spawn` route through expanded async blocks (kind=Local), not back to source-level `main()`. Currently tokio.toml asserts call-edge volume instead. May be a rust-analyzer SCIP limitation; revisit once the watcher exists and we can A/B with smaller hand-written cases.
- ~~**DB corruption under concurrent CLI + MCP access.**~~ ✅ Fixed in Phase 5: all index/sync paths write to `<db>.tmp` via `Store::open_staging` and atomically rename via `Store::commit_swap`. MCP server reopens its `Arc<Mutex<Store>>` after every swap.
- **No `.gitignore` honoring in the watcher.** Phase 5 hard-codes `target/`, `.skipper/`, `.git/` exclusions by directory name. A file under e.g. `crates/foo/vendor/` would still trigger a re-index. v2 work item: integrate the `ignore` crate (already a workspace dep) into the watcher's `path_is_relevant` check.
- **Watcher re-runs the full `rust-analyzer scip .` per debounced batch.** The default `index_incremental` impl re-runs the full indexer, so every change pays the full index cost. On `tokio` this is ~30s, which is a real interactive nuisance during edit-heavy sessions. v2 work item: switch to `ra_ap_*` in-process or invent a per-file mode for `rust-analyzer scip`.
- **No lockfile protecting the staging path.** A concurrent `skipper sync` and `skipper serve --watch` both write to `<db>.tmp` and would clobber each other. v1 mitigation: don't run them at the same time. v2: take an exclusive file lock on `<db>.tmp` before opening staging.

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

## Phase 3 — `Indexer` trait + refactor ✅ DONE

**Goal:** Now that you've used skipper for real and the shape is settled, split the Phase 1 work behind a trait so future backends slot in cleanly.

**Starting point:** `skipper-indexers` currently exposes `run_rust_analyzer(workspace, out_dir)` directly; the CLI calls it directly. `skipper-core` has only common types. No `Indexer` trait exists yet.

**`skipper-core/src/indexer.rs`:**

```rust
use std::path::{Path, PathBuf};

#[async_trait::async_trait]
pub trait Indexer: Send + Sync {
    /// Stable identifier, e.g. "rust-analyzer".
    fn name(&self) -> &'static str;

    /// Does this workspace look like something I can index?
    /// e.g. RustAnalyzerIndexer checks for `Cargo.toml`.
    fn detect(&self, workspace: &Path) -> bool;

    /// File extensions this indexer claims. Used by the watcher
    /// to route changes to the right indexer.
    fn extensions(&self) -> &'static [&'static str];

    /// Run a full index. Return path to emitted `.scip` file.
    async fn index(&self, workspace: &Path, out_dir: &Path) -> anyhow::Result<PathBuf>;

    /// Optional incremental. Default re-runs full index.
    async fn index_incremental(
        &self,
        workspace: &Path,
        _changed: &[PathBuf],
        out_dir: &Path,
    ) -> anyhow::Result<PathBuf> {
        self.index(workspace, out_dir).await
    }
}
```

**Refactor:**

- Move Phase 1's rust-analyzer logic into `skipper-indexers::rust_analyzer::RustAnalyzerIndexer` implementing the trait.
- `skipper-indexers::registry()` returns `Vec<Box<dyn Indexer>>` based on enabled Cargo features (default: `rust-analyzer`).
- Ingestion code in `skipper-scip` takes a `&dyn Indexer` plus an emitted `.scip` path and writes to the `Store`.

**Acceptance:**

- All Phase 1 and Phase 2 tests still pass, now flowing through the trait.
- A `MockIndexer` returning a fixed `index.scip` from `tests/fixtures/golden/` substitutes cleanly in unit tests.
- Nothing above `skipper-scip` references rust-analyzer by name. Grep to confirm.

**Out of scope:** actually implementing non-Rust indexers (Indexer trait is ready; future backends are post-v1).

---

## Phase 4 — Index quality tests (Benchmark Layer 1) ✅ DONE

**Goal:** Prove the graph isn't silently lying. These tests are the regression gate for everything that follows.

**Build** `tests/index_quality.rs`:

Hand-curate ~10 assertions per fixture. Examples:

- **serde:** `search("Deserialize")` returns `serde::de::Deserialize` at its canonical file/line.
- **tokio:** callers of `tokio::spawn` include known examples in `#[tokio::main]`-annotated functions. *This specifically tests rust-analyzer's macro expansion came through.*
- **ripgrep:** `WalkBuilder::build` appears in callees chain; `Walk::new` is reachable.
- **trait impls:** for `std::fmt::Display`, ≥ N implementors are present in the impl edges.

Commit assertions as `tests/fixtures/<repo>/expected.toml` so they're inspectable and reviewable.

**Acceptance:**

- All quality assertions pass on a freshly-indexed fixture set.
- `cargo test --workspace` is green on all three OS targets.

---

## Phase 5 — File watcher + incremental sync ✅ DONE

**Goal:** Keep the graph fresh as you edit, so manual testing reflects real-time state.

**Build:**

- `skipper sync [path]` — one-shot incremental, callable manually.
- Watch mode in the MCP server: on startup, spawn `notify-debouncer-full` with a 2-second debounce window, filtered to the union of `indexer.extensions()` from every registered indexer.
- On debounced event batch: call `indexer.index_incremental(changed_files)`, re-ingest the SCIP output, UPSERT nodes, DELETE+INSERT edges scoped to affected files.

**v1 simplification (document clearly in README):** `RustAnalyzerIndexer::index_incremental` may just re-run full `rust-analyzer scip .`. The warm `target/` cache makes this fast enough for most repos. v2 work item: switch to `ra_ap_*` in-process.

**Acceptance:**

- Modify a file in the `serde` fixture, save, and within 5 s observe affected nodes have updated metadata.
- After the debounce window expires, no `skipper_search` call returns stale data.
- Manual test: edit a file in your test project, ask Claude Code about the new symbol immediately, confirm it appears.

---

## Phase 6 — Impact + context tools

**Goal:** The two non-trivial graph queries that earn the agent-efficiency win.

**Build:**

- `Store::impact_radius(symbol, depth)` — transitive callers plus implementors, deduped. Same BFS as `callers` but traversing both `call` and `impl` edges.
- `Store::build_context(task: &str, max_nodes: usize)` — FTS5 search by name, expand by 1-hop callers/callees, rank by edge count, read source snippets from disk for the top N. Markdown output by default; JSON optional.
- Two new MCP tools: `skipper_impact`, `skipper_context`.

**Tool descriptions matter.** Include guidance in the MCP tool description that mirrors the original CodeGraph's pattern: *"do not re-read files skipper_context already returned source for; the snippets are complete and authoritative."*

**Acceptance:**

- `skipper_impact` on `tokio::spawn` at depth=2 returns ≥ 50 symbols, none nonsense.
- `skipper_context("retry logic")` against `ripgrep` returns plausible files — verify by eye.
- Manual test: ask Claude Code "explain how task spawning works in this codebase" against the tokio fixture; agent should make ≤ 5 tool calls total.

---

## Phase 7 — Latency benchmarks (Benchmark Layer 2)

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

## Explicit v1 non-goals

- Additional indexers (TypeScript, Python, etc.). The `Indexer` trait is ready; implementations come later.
- In-process `ra_ap_*` integration. Shelling out to `rust-analyzer scip` is fine for v1.
- Distribution beyond `cargo build --release`. No npm wrapper, no Homebrew, no GitHub Releases binaries. Local-only development build.
- Auth, remote mode, HTTP transport, OAuth. MCP stdio only.
- Telemetry of any kind.
- Layer 3 agent-behavior benchmarks (design later).
- Multiple unrelated workspaces under one DB.

---

## Agent guidance — read this before starting any phase

1. **When you hit a design decision not specified above, STOP and ask the human.** Examples requiring a question: changing the SQL schema, adding an MCP tool, modifying the `Indexer` trait signature, picking a different crate than the pinned stack.
2. **Do not invent a parallel data model.** If you find yourself writing `enum NodeKind { Function, Class, Method, ... }`, stop. Use `scip::symbol_information::Kind` directly. Cast to/from `i32` at the SQLite boundary.
3. **No stdout writes in the MCP code path.** The #1 footgun. Grep for `print` before declaring any phase from 2 onward complete.
4. **Test against real fixtures, not synthetic snippets.** Every quality assertion lives under `tests/fixtures/{serde,ripgrep,tokio}`.
5. **Commit at each phase boundary.** Don't stack phases into one commit. Each phase's acceptance criteria are the gate.
6. **If `rust-analyzer scip` fails on a fixture, that is a bug in our invocation, not in rust-analyzer.** Capture stderr and surface it.
7. **The trait boundary is a contract.** After Phase 3 lands, no code above `skipper-scip` is allowed to know what language it's working with.

---

## Suggested phase ordering

```
3 → 4 → 5 → 6 → 7   ← we are here, starting at 6.
```
