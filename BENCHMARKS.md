# skipper — Benchmarks

Phase 8 baseline numbers, captured 2026-05-21 on Apple aarch64 / 10 cores / 24 GiB,
Linux 7.0.0-14-generic, Rust 1.94 (workspace pin). All measurements run against
the pinned fixtures under `tests/fixtures/` (serde 1.0.228, ripgrep 15.1.0,
tokio 1.51.3), using the default `rust-analyzer` (binary) backend.

Re-run: `cargo bench -p skipper-scip` (the criterion benches), and the
hand-driven full-index commands at the bottom of this file.

---

## Full-index wall time (cold)

`skipper index <fixture>` — `rust-analyzer scip` + SCIP ingest + atomic swap.
No `.skipper/` cache; the rust-analyzer toolchain itself is warm
(prior runs already populated its on-disk salsa cache under `~/.cache`).

| Fixture | Nodes  | Edges   | Wall time | Peak RSS |
|---------|-------:|--------:|----------:|---------:|
| serde   | 5 248  | 40 816  |    9.3 s  |  998 MiB |
| ripgrep | 6 727  | 44 181  |    5.4 s  | 1 028 MiB |
| tokio   | 9 672  | 110 699 |   20.8 s  | 2 155 MiB |

Target (PLAN.md Phase 8): tokio < 30 s on a warm cache — met with ~30% headroom.

---

## Ingest only

Just the SCIP parse + node/edge writes + impl-edge synthesis stage. Cached
`index.scip` per fixture; the rust-analyzer step is excluded. Criterion
samples (n=10), median of 10 runs.

| Fixture | SCIP size | Median ingest | Throughput  |
|---------|----------:|--------------:|------------:|
| serde   | 6.3 MiB   |       308 ms  | 20.4 MiB/s  |
| ripgrep | 7.3 MiB   |       350 ms  | 20.8 MiB/s  |
| tokio   | 18.5 MiB  |       963 ms  | 19.2 MiB/s  |

Throughput is ingest-bound (~20 MiB/s of SCIP regardless of fixture);
rust-analyzer itself accounts for the bulk of `skipper index` wall time
(e.g. ~20 s of 21 s on tokio).

---

## Store query latency

Criterion samples against the cached fixture DBs. Each row is "median of
median-CI" (criterion's middle estimate). All times wall-clock single-shot;
the DB is opened once per process, so SQLite page cache is hot.

Seed-symbol references see `crates/skipper-scip/benches/store_queries.rs`.

### `search` (FTS5, `limit=20`)

| Fixture | Query        | Median  |
|---------|--------------|--------:|
| serde   | Deserialize  | 207 µs  |
| serde   | Serializer   |  31 µs  |
| serde   | Visitor      |  68 µs  |
| ripgrep | WalkBuilder  |  39 µs  |
| ripgrep | Matcher      | 130 µs  |
| ripgrep | Searcher     |  52 µs  |
| tokio   | Runtime      | 311 µs  |
| tokio   | JoinHandle   |  37 µs  |
| tokio   | spawn        | 153 µs  |

### `node` (point lookup by symbol)

| Fixture | Median |
|---------|-------:|
| serde   |  5.0 µs |
| ripgrep |  5.1 µs |
| tokio   |  5.2–5.7 µs |

### `callers` / `callees` (BFS, depth=3)

| Fixture | Symbol                          | callers | callees |
|---------|---------------------------------|--------:|--------:|
| serde   | `Visitor::visit_str`            |  121 µs |  193 µs |
| serde   | `Serializer::serialize_str`     |  605 µs |  1.5 µs |
| ripgrep | `WalkBuilder::build`            |  795 µs |  318 µs |
| tokio   | `tokio::spawn`                  |  35.0 ms |  6.2 ms |
| tokio   | `Runtime::block_on`             |  23.7 ms |  9.0 ms |

### `impact_radius` (reverse BFS over CALL+IMPL)

| Fixture | Symbol               | Depth | Median  |
|---------|----------------------|------:|--------:|
| serde   | `Visitor#`           |     1 |  112 µs |
| serde   | `Visitor#`           |     3 |   5.3 ms |
| ripgrep | `WalkBuilder::build` |     3 |  717 µs |
| tokio   | `tokio::spawn`       |     2 |   6.7 ms |
| tokio   | `tokio::spawn`       |     3 |  35.6 ms |

### `build_context` (FTS + 1-hop expansion, no snippets)

| Fixture | Task         | max_nodes | Median  |
|---------|--------------|----------:|--------:|
| serde   | Visitor      |        8 |  361 µs |
| ripgrep | WalkBuilder  |        8 |  112 µs |
| tokio   | spawn        |        8 |  707 µs |

Snippet reads (`workspace_root: Some(...)`) add roughly one I/O per result;
the bench passes `None` so this measures the SQL hot path only.

---

## Targets vs measured

| Target (PLAN.md Phase 8)                          | Worst measured | Status |
|---------------------------------------------------|----------------|--------|
| `search` / `node` p95 < 50 ms on tokio-sized      |  search 311 µs (tokio/Runtime), node 5.7 µs       | ✅ 160× under |
| `callers` / `callees` at depth 3, p95 < 200 ms    | callers 35.0 ms (tokio/spawn)                     | ✅ 5.7× under |
| `impact` at depth 3, p95 < 1 s                    | impact 35.6 ms (tokio/spawn @ 3)                  | ✅ 28× under  |
| Full index on tokio < 30 s warm cache             | 20.8 s cold (rust-analyzer cache warm)            | ✅ 30% under  |

All targets met by at least one order of magnitude on the query side; the
expensive method (`callers`/`impact` on tokio::spawn at depth 3) ends up in
the tens of milliseconds, not the hundreds the targets allowed for.

The hot loop in every BFS-style method is the per-step
`SELECT ... FROM edges WHERE dst = ?1` against the `edges` table; the table
is indexed on `(dst)` (see `crates/skipper-store/src/schema.sql`), so each
hop is an indexed lookup. Latency scales with frontier size × depth — and
tokio::spawn's frontier hits the high hundreds by depth 3, hence the ~35 ms
plateau.

---

## How to reproduce

```sh
# 1. Prime fixture cache (one-time per machine; ~30s × 3 = ~90s if cold).
cargo test -p skipper-scip --test index_quality -- --nocapture

# 2. Run query benches. ~6 minutes total.
cargo bench -p skipper-scip --bench store_queries

# 3. Run ingest benches. ~5 minutes.
cargo bench -p skipper-scip --bench index_time

# 4. Full-index walltimes (manual; deletes per-fixture .skipper/ first).
cargo build --release -p skipper-cli
for fx in serde ripgrep tokio; do
  rm -rf "tests/fixtures/$fx/.skipper"
  /usr/bin/time -f '%E real %M maxrss' \
    ./target/release/skipper index "tests/fixtures/$fx"
done
```

Per-fixture criterion HTML reports land in
`target/criterion/<group>/<bench>/report/index.html`.

## When to update this file

Update when:
- a Store method or schema change is expected to move query latency by more than ~20 %;
- a new fixture is pinned;
- a new query method is added (give it a row);
- targets in PLAN.md change.

Don't update for run-to-run noise; criterion's CI band catches >5 % regressions
automatically and reports them in `target/criterion/.../change/estimates.json`.
