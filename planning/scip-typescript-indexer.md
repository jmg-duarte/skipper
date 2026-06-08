# TS/JS indexer (scip-typescript) — parked design context

> Parked design context for the TypeScript/JavaScript indexer. **Not yet
> scheduled** — promote to its own plan when ready. This builds on the
> Rust-only-synthesis-pass gate landed by the Python (`scip-python`) work, so
> that gate does not need to be redone here.
>
> The Python indexer is the template: this is the same shape with a different
> upstream tool and detection logic. See `planning/scip-python-indexer.md` /
> the Python `SUMMARY` once that work lands.

## Overview

Sourcegraph's **scip-typescript** (`@sourcegraph/scip-typescript`) indexes both
TypeScript and JavaScript and emits an `index.scip` into the working directory
by default — the same shell-out shape as `rust-analyzer scip` and
`scip-python`. It is **required on PATH** with a helpful install message
(`npm install -g @sourcegraph/scip-typescript`), the same policy chosen for
scip-python (no bundling, no auto-fetch).

The SCIP ingest pipeline (`crates/skipper-scip/src/lib.rs`) is already
language-agnostic for the core graph (nodes, occurrences, relationship/IMPL
edges, import scopes, `kind` read from SCIP `SymbolInformation.kind`). The two
Rust-specific passes (`synthesize_impl_edges`, `synthesize_derive_impl_edges`)
are gated on a Rust indexer name, so non-Rust SCIP flows through untouched. No
ingest changes are expected for TS/JS.

## `ScipTypescriptIndexer`

New `crates/skipper-indexers/src/scip_typescript.rs`, modeled on
`ra_binary.rs` / `scip_python.rs`:

- `name()` → `"scip-typescript"`.
- `detect()` → `tsconfig.json` || `jsconfig.json` || `package.json` at the
  workspace root.
- `extensions()` → `&["ts", "tsx", "mts", "cts", "js", "jsx", "mjs", "cjs"]`.
- `index()` → run `scip-typescript index` in the workspace, confirm
  `index.scip` was produced, `rename` it into `out_dir`. Argument selection:
  - `--infer-tsconfig` when only JS / `package.json` is present (no
    `tsconfig.json`).
  - `--yarn-workspaces` when `yarn.lock` is present; `--pnpm-workspaces` when
    `pnpm-lock.yaml` is present (mutually exclusive).
  - `--progress-bar` available for debugging.
- `check_scip_typescript()` PATH probe → install message
  `npm install -g @sourcegraph/scip-typescript`.
- `index_incremental()` → inherit the trait default (full re-index), same as
  scip-python and ra-binary.

## Wiring / tests / docs (same pattern as Python)

- Add a `scip-typescript` cargo feature in
  `crates/skipper-indexers/Cargo.toml`; `pub mod` it in `lib.rs`; push it into
  `registry()` after the Rust indexers (it can sit alongside `scip-python` —
  order only matters for detection ties in polyglot repos, where the first
  matching indexer wins).
- Add a compact TS/JS fixture (git submodule under `tests/fixtures/`, mirroring
  the serde/tokio/ripgrep pattern) and a `tests/fixtures/expected/<name>.toml`
  with a handful of assertions (search finds a known symbol;
  callers/callees on a known function; one impact assertion). Gate the test so
  it skips cleanly when `scip-typescript` isn't on PATH.
- Update `README.md` + `CLAUDE.md` to list TS/JS support and the
  `scip-typescript` prerequisite.

## TS/JS-specific risks / open questions

- **tsconfig discovery:** repos vary widely (root tsconfig, per-package
  tsconfig, none). v1 could require a root tsconfig or rely on
  `--infer-tsconfig`; revisit if real repos need per-package invocation.
- **Monorepo package managers:** the `--yarn-workspaces` / `--pnpm-workspaces`
  flags are mutually exclusive and lockfile-driven; npm-workspaces handling
  needs confirmation against the current scip-typescript CLI.
- **JS index quality:** scip-typescript notes that adding `@types/*`
  devDependencies improves JS results — outside skipper's control; worth a doc
  note.
- **Install dependency:** Node + the npm package, same prerequisite story as
  scip-python.

## Reference

- scip-typescript: https://github.com/sourcegraph/scip-typescript
- Sourcegraph docs: "Index a TypeScript or JavaScript repository".
