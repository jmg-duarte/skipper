use std::fs::{File, OpenOptions};
use std::path::PathBuf;

use anyhow::{Context, Result};
use tracing_appender::non_blocking::{NonBlocking, WorkerGuard};

/// Where per-run logs live: `$TMPDIR/skipper/`. Created if absent. Lazy: only
/// called by `setup_for_*` so non-indexing commands (`search`) don't touch the
/// filesystem.
pub fn log_dir() -> PathBuf {
    std::env::temp_dir().join("skipper")
}

/// Per-run log file for one indexing invocation.
pub struct LogSink {
    pub path: PathBuf,
    pub writer: NonBlocking,
    /// Must outlive the tracing subscriber so background flushes finish before
    /// the process exits. The CLI keeps this alive for the duration of `main`.
    pub _guard: WorkerGuard,
}

/// Set up a fresh log file for an indexing run. The filename embeds an
/// RFC3339 UTC timestamp with `:` replaced by `-` for filesystems that
/// can't store colons (Windows, FAT).
pub fn setup_index_log() -> Result<LogSink> {
    let now = time::OffsetDateTime::now_utc()
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap_or_else(|_| "unknown-time".to_string())
        .replace(':', "-");
    setup_log(&format!("index-{now}.log"))
}

/// Set up a long-lived log file for an MCP server run. Re-used across watcher
/// reindexes (one file per `skipper serve` process).
pub fn setup_server_log() -> Result<LogSink> {
    setup_log(&format!("watcher-{}.log", std::process::id()))
}

fn setup_log(file_name: &str) -> Result<LogSink> {
    let dir = log_dir();
    std::fs::create_dir_all(&dir)
        .with_context(|| format!("creating log dir {}", dir.display()))?;
    let path = dir.join(file_name);
    let file: File = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .with_context(|| format!("opening log file {}", path.display()))?;
    let (writer, guard) = tracing_appender::non_blocking(file);
    Ok(LogSink {
        path,
        writer,
        _guard: guard,
    })
}

/// Best-effort cleanup: keep the `keep` most recent `index-*.log` files in
/// the log dir, unlink the rest. Errors are logged and ignored — the user
/// would rather have a noisy log dir than a panicking CLI.
pub fn prune_old_index_logs(keep: usize) {
    let dir = log_dir();
    let read = match std::fs::read_dir(&dir) {
        Ok(r) => r,
        Err(_) => return,
    };
    let mut entries: Vec<(std::time::SystemTime, PathBuf)> = read
        .filter_map(Result::ok)
        .filter(|e| {
            e.file_name()
                .to_str()
                .is_some_and(|n| n.starts_with("index-") && n.ends_with(".log"))
        })
        .filter_map(|e| {
            let meta = e.metadata().ok()?;
            let mtime = meta.modified().ok()?;
            Some((mtime, e.path()))
        })
        .collect();
    entries.sort_by_key(|e| std::cmp::Reverse(e.0)); // newest first
    for (_, path) in entries.into_iter().skip(keep) {
        if let Err(e) = std::fs::remove_file(&path) {
            tracing::warn!(error = %e, path = %path.display(), "could not remove old log");
        }
    }
}

