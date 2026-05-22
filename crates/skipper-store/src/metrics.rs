use std::collections::BTreeMap;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// Per-run snapshot of indexing work: timings, codebase totals, and provenance.
/// Persisted as JSON (a) in `meta` under `metrics.last_run` for fast lookup and
/// (b) in `index_runs` for short trend history.
#[derive(Debug, Default, Clone, Serialize, Deserialize, JsonSchema)]
pub struct RunMetrics {
    /// RFC3339 UTC when the run started.
    pub started_at: String,
    /// RFC3339 UTC when the run finished (after swap).
    pub finished_at: String,
    pub durations_ms: Durations,
    pub codebase: CodebaseStats,
    /// Size of the SCIP file ingested, in bytes.
    pub scip_bytes: u64,
    /// Identifier reported by the indexer (e.g. "rust-analyzer (binary)").
    pub indexer: String,
    /// "full" or "incremental".
    pub mode: String,
    /// On-disk path of the per-run log file, when one was set up.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub log_path: Option<String>,
}

#[derive(Debug, Default, Clone, Serialize, Deserialize, JsonSchema)]
pub struct Durations {
    pub workspace_detect: u64,
    pub scip_gen: u64,
    pub scip_parse: u64,
    pub db_write: u64,
    pub swap: u64,
    pub total: u64,
}

#[derive(Debug, Default, Clone, Serialize, Deserialize, JsonSchema)]
pub struct CodebaseStats {
    /// Distinct files referenced by node rows.
    pub files: i64,
    pub nodes_total: i64,
    /// Node count keyed by SCIP kind value (see `scip::types::symbol_information::Kind`).
    pub nodes_by_kind: BTreeMap<i32, i64>,
    pub edges_total: i64,
    /// Edge count keyed by skipper edge kind (0=call, 1=impl, 3=type_of, 4=reference).
    pub edges_by_kind: BTreeMap<i32, i64>,
}
