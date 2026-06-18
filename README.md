# skipper

A backend-agnostic, Rust-first code knowledge graph exposed as a local MCP
server for Claude Code. SCIP is pronounced "skip"; a skipper navigates.

Grep finds strings. Skipper finds **symbols and edges**: where something is
defined, who calls it, what it calls, what would break if you changed it.
The graph is built from SCIP, so resolution matches what your editor sees —
not what regex guesses.

Backends, all behind a single `Indexer` trait, all via SCIP:

| Language | Backend | Detected by |
|---|---|---|
| Rust | rust-analyzer | `Cargo.toml` |
| Python | scip-python | `pyproject.toml` / `setup.py` / `setup.cfg` / `requirements.txt` / top-level `.py` |
| TypeScript / JavaScript | scip-typescript | `tsconfig.json` / `jsconfig.json` / `package.json` |

The first matching backend wins (one per workspace, v1). Local-only — no
network, no auth, no telemetry. MCP over stdio; the database is a SQLite file
in `.skipper/`.

---

## Prerequisites

- **Rust toolchain** (edition 2024; see `rust-toolchain.toml`) to build skipper.
- The backend for your language, on `PATH`:
  - Rust — `rustup component add rust-analyzer`
  - Python — `npm install -g @sourcegraph/scip-python` (Node 16+; activate your
    virtualenv first so dependency symbols resolve)
  - TS/JS — `npm install -g @sourcegraph/scip-typescript` (Node 16+; run
    `npm install` first for cross-package resolution)

Verify the backend with `<tool> --version`.

---

## Install

```bash
git clone https://github.com/<you>/skipper.git
cd skipper
cargo install --path crates/skipper-cli   # → ~/.cargo/bin/skipper
```

Verify: `skipper --version`. (Or `cargo build --release` for
`./target/release/skipper` if you're hacking on skipper itself.)

The three SCIP backends ship as default features (`ra-binary`, `scip-python`,
`scip-typescript`), each a thin shell-out. The optional `ra-inproc` feature
runs rust-analyzer in-process for sub-second incremental reindex at the cost of
a heavier build — opt in with `--no-default-features --features ra-inproc`.

---

## Index a project

From the **workspace root** of the project you want to index:

```bash
skipper index .       # first-time index → <workspace>/.skipper/skipper.db
skipper reindex .     # re-index + atomic swap; safe while the server is live
```

Indexing shells out to the detected backend, so first-time runs are dominated
by that tool's analysis time. Add `.skipper/` to `.gitignore` unless you mean
to share it.

---

## Wire it into Claude Code

Skipper speaks MCP over stdio. **Absolute paths matter** — Claude Code spawns
the server from its own directory, not yours.

Per-project `<project>/.mcp.json`:

```json
{
  "mcpServers": {
    "skipper": {
      "type": "stdio",
      "command": "/absolute/path/to/skipper",
      "args": ["serve", "--db", "/absolute/path/to/project/.skipper/skipper.db"]
    }
  }
}
```

Then enable it and pre-approve the tools in
`<project>/.claude/settings.local.json` (without the allow-list, every query
prompts and Claude falls back to `grep`):

```json
{
  "enableAllProjectMcpServers": true,
  "enabledMcpjsonServers": ["skipper"],
  "permissions": { "allow": ["mcp__skipper__*"] }
}
```

For a global setup, put the same `mcpServers` block in `~/.claude.json` (one
entry per indexed project, each pinned to its own `.skipper/skipper.db`).

Verify inside Claude Code by asking *"Is skipper healthy?"* — that hits
`skipper_index_info` and should report node/edge counts and the workspace path.

`skipper serve` runs a ~500 ms debounced file watcher, so edits reindex
automatically. Reindex manually after a big checkout/rebase, or disable the
watcher with `--no-watch`.

---

## CLI

```bash
skipper index [PATH]      # first-time index (default: .)
skipper reindex [PATH]    # re-index + atomic swap
skipper search <TEXT>     # symbol search from the terminal
skipper serve --db <DB>   # start the MCP server (stdio)
```

## MCP tools

| Tool | What it does |
|---|---|
| `skipper_search` | Find symbols by name → kind, location, signature. |
| `skipper_node` | Full detail for one symbol: signature, source, doc. |
| `skipper_callers` | Who calls this symbol. |
| `skipper_callees` | What this symbol calls. |
| `skipper_impact` | Transitive callers — "what breaks if I change this?" |
| `skipper_context` | Focused context bundle for a task or area (one call). |
| `skipper_index_info` | Index health: counts, DB path, workspace, last-indexed time. |

---

## Troubleshooting

- **"not initialized"** — the `--db` path doesn't exist; run `skipper index .`.
- **`<backend>: command not found`** — install the backend for your language
  (see Prerequisites) and confirm it's on `PATH`.
- **Claude doesn't see the tools** — check both `enableAllProjectMcpServers` and
  `enabledMcpjsonServers` in `settings.local.json`, confirm absolute paths, then
  restart the session.
- **Claude keeps using `grep`** — add `mcp__skipper__*` to `permissions.allow`.
- **Stale results after a big edit** — run `skipper reindex .` and re-query.

---

## Layout

```
crates/
  skipper-core/      shared types, Indexer trait
  skipper-scip/      SCIP -> Store ingestion
  skipper-store/     SQLite store + queries
  skipper-indexers/  one module per backend (rust-analyzer, scip-python, scip-typescript)
  skipper-mcp/       rmcp server wiring
  skipper-cli/       clap binary (`skipper`)
tests/fixtures/      real projects pinned as git submodules, per language
```

Tests pull the fixtures via submodules — clone with `--recurse-submodules`, or
run `git submodule update --init` after cloning. See `planning/PLAN.md` for the
roadmap and remaining non-goals (auth, remote mode, telemetry).
