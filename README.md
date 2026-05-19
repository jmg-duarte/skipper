# skipper

A backend-agnostic, Rust-first code knowledge graph exposed as a local MCP
server for Claude Code. SCIP is pronounced "skip"; a skipper navigates.

First backend: **rust-analyzer via SCIP**. Future backends slot in behind a
single `Indexer` trait. Local-only — no network, no auth, no telemetry. The
MCP transport is stdio and the database is a SQLite file in `.skipper/`.

## Quick start

```bash
cargo build --release
./target/release/skipper index /path/to/rust-project
./target/release/skipper query Deserialize
./target/release/skipper serve --mcp --db /path/to/rust-project/.skipper/skipper.db
```

`skipper index <path>` shells out to `rust-analyzer scip .`, ingests the
resulting `index.scip`, and writes nodes + edges into
`<path>/.skipper/skipper.db`. Re-running is idempotent.

## Wiring into Claude Code

Register skipper as an MCP server in `~/.claude.json` (or a project-local
`.claude.json`):

```json
{
  "mcpServers": {
    "skipper": {
      "type": "stdio",
      "command": "/absolute/path/to/skipper",
      "args": ["serve", "--mcp", "--db", "/absolute/path/to/project/.skipper/skipper.db"]
    }
  }
}
```

Absolute paths matter — Claude Code spawns the server from its own working
directory.

## Layout

```
crates/
  skipper-core/      shared types, Indexer trait
  skipper-scip/      SCIP -> Store ingestion
  skipper-store/     SQLite store + queries
  skipper-indexers/  one module per backend (rust-analyzer first)
  skipper-mcp/       rmcp server wiring
  skipper-cli/       clap binary (`skipper`)
tests/fixtures/      pinned git submodules (serde, ripgrep, tokio)
```

## Non-goals (v1)

Additional indexers (TypeScript, Python), in-process `ra_ap_*`, distribution
beyond `cargo build --release`, auth, remote mode, telemetry. See `planning/PLAN.md`.
