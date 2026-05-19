# Session Summary — skipper implementation

## Goal

Implement PLAN.md phases 0 → 2, stopping after Phase 2 for manual validation.

---

## Phase 0 — COMPLETE

Workspace scaffold was already in place. Verified:

- `cargo build --workspace` succeeds (all 6 crates compile).
- `cargo fmt --all --check` clean.
- `cargo clippy --workspace --all-targets -- -D warnings` clean.
- Binary `skipper --help` works.

---

## Phase 1 — IN PROGRESS (not yet started)

Next step is to implement Phase 1 in full:

### Files to write

1. **`crates/skipper-store/src/lib.rs`** — SQLite store
   - Embed `schema.sql` via `include_str!`
   - `Store::open(path)` → opens/creates DB, runs schema
   - `Store::ingest(index, indexer_name)` → writes nodes + edges (idempotent via `INSERT OR REPLACE`)
   - `Store::search(&self, query, limit) -> Result<Vec<Node>>`
   - `Store::node(&self, symbol) -> Result<Option<NodeDetail>>`
   - `Store::callers(&self, symbol, depth) -> Result<Vec<Edge>>`
   - `Store::callees(&self, symbol, depth) -> Result<Vec<Edge>>`
   - FTS5 sync triggers wired up in schema

2. **`crates/skipper-store/src/schema.sql`** — as specified in PLAN.md:
   - `meta`, `nodes`, `edges`, `nodes_fts` tables
   - Indexes on `nodes(file)`, `nodes(kind)`, `edges(dst)`, `edges(src)`
   - FTS5 content table + insert/delete/update triggers

3. **`crates/skipper-scip/src/lib.rs`** — SCIP ingestion
   - `ingest(index_path, store, indexer_name)` — reads protobuf SCIP, calls `Store::ingest`
   - Parses `SymbolInformation` from `Document.symbols` → nodes
   - Parses `Relationship` → edges (kind mapping: is_implementation→1, is_type_definition→3, is_reference→4)
   - Parses `Occurrence` with `SymbolRole::Definition` bit + `enclosing_range` → call edges (kind=0)
   - Extracts `display_name` (last descriptor component, or display_name field)
   - Stores `start_line/col/end_line/col` from first occurrence with Definition role
   - Skips local symbols (`local ` prefix)
   - Signature from `signature_documentation.text`; doc from `documentation[0]`

4. **`crates/skipper-indexers/src/lib.rs`** — hardcoded rust-analyzer runner
   - `run_rust_analyzer(workspace: &Path, out_dir: &Path) -> Result<PathBuf>`
   - Checks `rust-analyzer` is on PATH; errors with message if not
   - Spawns `rust-analyzer scip .` in `workspace` directory
   - Captures stderr; surfaces it on failure
   - Returns path to `<out_dir>/index.scip`

5. **`crates/skipper-cli/src/main.rs`** — CLI with two subcommands:
   - `skipper index <path>` → calls indexer, then ingest
   - `skipper query <text>` → calls `Store::search`, prints results to stdout

### Key SCIP API facts learned

- Read SCIP: `protobuf::Message::parse_from_bytes(&bytes)` → `scip::types::Index`
- `Index.documents: Vec<Document>` — each has `relative_path`, `symbols: Vec<SymbolInformation>`, `occurrences: Vec<Occurrence>`
- `SymbolInformation.kind: EnumOrUnknown<symbol_information::Kind>` — cast to i32 for SQLite
- `Occurrence.range: Vec<i32>` — 3 elements `[startLine, startChar, endChar]` or 4 `[startLine, startChar, endLine, endChar]`
- `Occurrence.symbol_roles: i32` — bitfield; `SymbolRole::Definition = 1`
- `Relationship.is_implementation`, `.is_reference`, `.is_type_definition`, `.is_definition` — booleans

### Edge kind mapping (0-indexed integers for SQLite)

```
0 = call        (occurrence with Definition role inside enclosing symbol)
1 = impl        (Relationship.is_implementation)
2 = extend      (not directly in SCIP; skip for now)
3 = type_of     (Relationship.is_type_definition)
4 = reference   (Relationship.is_reference)
```

### Acceptance criteria

- Index `tests/fixtures/serde` → ≥ 5,000 nodes
- `SELECT count(*) FROM nodes WHERE kind = 17` returns plausible number
- `skipper query Deserialize` returns `serde::de::Deserialize`
- Symbol strings round-trip identically
- Re-running `skipper index` is idempotent

---

## Phase 2 — NOT STARTED

After Phase 1 acceptance:

1. **`crates/skipper-mcp/src/lib.rs`** — rmcp server
   - Tools: `skipper_search`, `skipper_node`, `skipper_callers`, `skipper_callees`, `skipper_status`
   - All logging to stderr via `tracing_subscriber`
   - Zero stdout writes anywhere
2. **`skipper serve --mcp [--db <path>]`** subcommand in CLI
3. Scripted MCP e2e test in `tests/mcp_e2e.rs`

---

## Fixture submodule

`tests/fixtures/` is empty — serde must be added as a git submodule:
```
git submodule add https://github.com/serde-rs/serde tests/fixtures/serde
```

---

## Model note

Session was switched from Opus to Sonnet mid-session after exploring SCIP types.
Model is now **Sonnet 4.6**.
