# skipper

A backend-agnostic, Rust-first code knowledge graph exposed as a local MCP
server for Claude Code. SCIP is pronounced "skip"; a skipper navigates.

Backends: **rust-analyzer** (Rust), **scip-python** (Python), and
**scip-typescript** (TypeScript/JavaScript), all via SCIP and all behind a
single `Indexer` trait — more languages slot in the same way. Local-only — no
network, no auth, no telemetry. The MCP transport is stdio and the database is
a SQLite file in `.skipper/`.

---

## Why

Grep finds strings. Skipper finds **symbols and edges**: where something is
defined, who calls it, what it calls, what would break if you changed it.
The index is built from rust-analyzer's SCIP output, so resolution matches
what your editor sees — not what regex guesses.

Reads are sub-millisecond. Edits trigger a debounced reindex automatically.
The server speaks MCP over stdio, so Claude Code, Cursor, and any other
MCP client can drive it.

---

## Prerequisites

- **Rust toolchain** (`rustup`, edition 2024). Check `rust-toolchain.toml` or
  the workspace `rust-version` (currently **1.94**).
- **rust-analyzer** on `PATH`. The default indexer shells out to
  `rust-analyzer scip .`. Install via rustup:
  ```bash
  rustup component add rust-analyzer
  ```
  Verify: `rust-analyzer --version`.
- **For Python projects** — **scip-python** on `PATH` (the Python indexer
  shells out to it):
  ```bash
  npm install -g @sourcegraph/scip-python
  ```
  Requires Node 16+. scip-python resolves dependency symbols against the
  active Python environment, so activate your virtualenv before indexing (it
  also needs a `pip` on `PATH` to enumerate installed packages). Verify:
  `scip-python --version`.
- **For TypeScript/JavaScript projects** — **scip-typescript** on `PATH`:
  ```bash
  npm install -g @sourcegraph/scip-typescript
  ```
  Requires Node 16+. Install the project's `node_modules` first for the best
  cross-package resolution. Verify: `scip-typescript --version`.
- A project to index. Skipper picks an indexer by what it finds at the
  workspace root: `Cargo.toml` → Rust; `pyproject.toml` / `setup.py` /
  `setup.cfg` / `requirements.txt` / top-level `.py` files → Python;
  `tsconfig.json` / `jsconfig.json` / `package.json` → TypeScript/JavaScript.
  In a polyglot repo the first matching indexer wins (one per workspace, v1).

---

## Install

### Option A — `cargo install` (recommended)

Installs the `skipper` binary into `~/.cargo/bin/` (which should already be
on your `PATH` if you set up rustup normally):

```bash
git clone https://github.com/<you>/skipper.git
cd skipper
cargo install --path crates/skipper-cli
```

Verify: `skipper --version`.

### Option B — local release build

If you'd rather keep the binary in the source tree (e.g. you're hacking on
skipper itself):

```bash
cargo build --release
# binary lives at ./target/release/skipper
```

### Feature flags

The indexer implementations ship behind cargo features:

| Feature     | What it does                                                                     | When to pick it |
|-------------|----------------------------------------------------------------------------------|------------------|
| `ra-binary` (default) | Shells out to `rust-analyzer scip .` on each reindex.               | Most users. Smaller build, simpler. |
| `scip-python` (default) | Shells out to `scip-python index` for Python workspaces.          | Indexing Python. Thin shell-out, no extra build cost. |
| `scip-typescript` (default) | Shells out to `scip-typescript index` for TS/JS workspaces.   | Indexing TypeScript/JavaScript. Thin shell-out, no extra build cost. |
| `ra-inproc` | Runs `ra_ap_*` crates in-process for warm incremental reindex (sub-second after the first cold load). | Heavy editing sessions where reindex latency matters. Bigger build, longer first compile. |

Switch with `--features`:

```bash
cargo install --path crates/skipper-cli --no-default-features --features ra-inproc
```

---

## First-time setup for a project

From the **workspace root** of the project you want to index:

```bash
skipper index .
```

This shells out to `rust-analyzer scip .`, ingests the resulting
`index.scip`, and writes nodes + edges to `<workspace>/.skipper/skipper.db`.

- **Idempotent.** Re-running just updates the DB.
- **Large workspaces take a while.** First-time indexing is dominated by
  rust-analyzer's analysis time, which scales with crate count.
- **Add `.skipper/` to `.gitignore`** unless you have a reason to share it.

You can also re-run safely while the MCP server is live:

```bash
skipper reindex .
```

`reindex` builds into a staging path and atomically swaps the DB into place,
so existing readers (the MCP server) see a consistent view.

---

## Wire it into Claude Code

Skipper speaks MCP over stdio. You can register it **per-project** (visible
only inside that repo) or **globally** (visible in every project).

Either way, **absolute paths matter** — Claude Code spawns the server from
its own working directory, not yours.

### Per-project — `.mcp.json` at the project root

Create `<project>/.mcp.json`:

```json
{
  "mcpServers": {
    "skipper": {
      "type": "stdio",
      "command": "/absolute/path/to/skipper",
      "args": [
        "serve",
        "--db",
        "/absolute/path/to/project/.skipper/skipper.db"
      ]
    }
  }
}
```

Then enable it in `<project>/.claude/settings.local.json`:

```json
{
  "enableAllProjectMcpServers": true,
  "enabledMcpjsonServers": ["skipper"]
}
```

### Global — `~/.claude.json`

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

You'll need one server entry per indexed project (each pinned to its own
`.skipper/skipper.db`).

### Pre-approve the tools (avoid permission prompts)

Add the skipper tool names to the `permissions.allow` list in
`.claude/settings.local.json`:

```json
{
  "permissions": {
    "allow": [
      "mcp__skipper__skipper_index_info",
      "mcp__skipper__skipper_search",
      "mcp__skipper__skipper_node",
      "mcp__skipper__skipper_callers",
      "mcp__skipper__skipper_callees",
      "mcp__skipper__skipper_impact",
      "mcp__skipper__skipper_context"
    ]
  }
}
```

Without these, every structural query triggers a permission prompt and
Claude will fall back to `grep`.

### Verify it's wired up

Inside Claude Code, ask: *"Is skipper healthy?"* — that triggers the
`skipper_index_info` tool. You should see node/edge counts and the indexed
workspace path.

---

## Keeping the index fresh

`skipper serve` runs a debounced file watcher (~500 ms) over the workspace
derived from `--db` (or pass `--watch <path>` explicitly). Edits trigger an
automatic reindex, so day-to-day you don't need to do anything.

When to reindex manually:

- After a `git checkout` that touches many files.
- After pulling a large rebase or merge.
- If `skipper_index_info` reports stale node counts.

```bash
skipper reindex .
```

To disable the watcher entirely (e.g. CI):

```bash
skipper serve --db .skipper/skipper.db --no-watch
```

---

## CLI quick reference

```bash
skipper index [PATH]      # First-time index (default: .)
skipper reindex [PATH]    # Re-run indexer + atomic swap (safe while serving)
skipper search <TEXT>     # Symbol search from the terminal (mirrors the MCP tool)
skipper serve --db <DB>   # Start the MCP server (stdio)
```

`skipper search` is handy for sanity checks without going through Claude:

```bash
skipper search Deserialize --limit 10
```

---

## MCP tools

| Tool                 | What it does                                                              |
|----------------------|---------------------------------------------------------------------------|
| `skipper_search`     | Find symbols by name. Returns kind, location, signature.                  |
| `skipper_node`       | Full detail for one symbol: signature, source, doc.                       |
| `skipper_callers`    | Who calls this symbol.                                                    |
| `skipper_callees`    | What this symbol calls.                                                   |
| `skipper_impact`     | Transitive callers — "what would break if I change this?"                 |
| `skipper_context`    | Focused context bundle for a task or area (one call).                     |
| `skipper_index_info` | Index health: node/edge counts, DB path, workspace root, RFC3339 last-indexed timestamp. |

---

## Troubleshooting

**"not initialized" from the MCP server.**
The `--db` path doesn't exist yet. Run `skipper index .` from the workspace
root.

**`rust-analyzer: command not found` during indexing.**
Install it via `rustup component add rust-analyzer`, or point `PATH` at a
standalone build.

**Claude Code doesn't see the tools.**
Check `.claude/settings.local.json` has both `enableAllProjectMcpServers:
true` *and* the server listed under `enabledMcpjsonServers`. Confirm
absolute paths in `.mcp.json`. Restart the Claude Code session after
editing MCP config.

**Tools work but Claude keeps using `grep`.**
Add the `mcp__skipper__*` entries to `permissions.allow` (see above). Without
them, each tool call prompts for permission and Claude often falls back.

**Stale results after a big edit.**
The watcher debounces ~500 ms. For larger changes (rebase, checkout), run
`skipper reindex .` once and re-query.

**Server is slow to start.**
First serve after install warms SQLite + opens the DB. Subsequent starts are
fast. If indexing itself is slow, try the `ra-inproc` feature.

---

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

---

## Non-goals (v1)

Additional indexers (TypeScript, Python), distribution beyond
`cargo install`, auth, remote mode, telemetry. See `planning/PLAN.md`.
