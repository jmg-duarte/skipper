use std::io::IsTerminal;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use anyhow::{Context, Result};
use clap::{Args, Parser, Subcommand};
use skipper_mcp::WatchConfig;
use skipper_store::{
    CodebaseStats, Durations, NoopProgress, Progress, RunMetrics, Store,
};
use tracing_subscriber::layer::{Layer, SubscriberExt};
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::EnvFilter;

mod logfile;
mod progress;

use progress::IndicatifProgress;

#[derive(Parser)]
#[command(
    name = "skipper",
    version,
    about = "Local code knowledge graph for Rust and Python workspaces"
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

/// Workspace path shared by subcommands that run the indexer.
#[derive(Args)]
struct WorkspaceArg {
    /// Path to the workspace root (e.g. a Cargo.toml or pyproject.toml dir)
    #[arg(default_value = ".")]
    path: PathBuf,
}

/// `--db` flag shared by subcommands that read an existing index.
#[derive(Args)]
struct DbArg {
    /// Path to the skipper.db file
    #[arg(long, default_value = ".skipper/skipper.db")]
    db: PathBuf,
}

#[derive(Subcommand)]
enum Commands {
    /// Index a workspace (Rust or Python) into .skipper/skipper.db
    Index {
        #[command(flatten)]
        workspace: WorkspaceArg,
    },
    /// Re-run the indexer and atomically swap the DB.
    ///
    /// v1: equivalent to `index` since the default `index_incremental` impl
    /// re-runs the full indexer. The atomic swap means it's safe to call
    /// while `skipper serve` is running.
    Reindex {
        #[command(flatten)]
        workspace: WorkspaceArg,
    },
    /// Search the index for symbols by name (matches the `skipper_search` MCP tool)
    Search {
        text: String,
        #[command(flatten)]
        db: DbArg,
        /// Maximum number of results (1..=100, mirroring the MCP search cap)
        #[arg(short, long, default_value_t = 20, value_parser = clap::value_parser!(u32).range(1..=100))]
        limit: u32,
    },
    /// Start the MCP server (stdio transport)
    Serve {
        #[command(flatten)]
        db: DbArg,
        /// Workspace to watch for changes (overrides the path derived from
        /// `--db`). If neither is set and `--db` looks like
        /// `<ws>/.skipper/skipper.db`, the workspace is derived from `<ws>`.
        #[arg(long)]
        watch: Option<PathBuf>,
        /// Disable file watching even if a workspace could be derived.
        #[arg(long, conflicts_with = "watch")]
        no_watch: bool,
    },
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    // Subcommand decides whether — and where — a file log is attached. Search
    // is read-only and emits nothing interesting, so it stays stderr-only.
    let log_sink = match &cli.command {
        Commands::Index { .. } | Commands::Reindex { .. } => {
            // Keep 9 prior files; with the new file we open below this yields
            // a 10-file steady state.
            logfile::prune_old_index_logs(9);
            logfile::setup_index_log().ok()
        }
        Commands::Serve { .. } => logfile::setup_server_log().ok(),
        Commands::Search { .. } => None,
    };
    init_tracing(log_sink.as_ref());
    if let Some(sink) = log_sink.as_ref() {
        eprintln!("(logging to {})", sink.path.display());
    }

    let log_path = log_sink.as_ref().map(|s| s.path.clone());

    let result = match cli.command {
        Commands::Index { workspace } => {
            run_index(workspace.path, IndexMode::Full, log_path).await
        }
        Commands::Reindex { workspace } => {
            run_index(workspace.path, IndexMode::Incremental, log_path).await
        }
        Commands::Search { text, db, limit } => cmd_search(text, db.db, limit as usize),
        Commands::Serve {
            db,
            watch,
            no_watch,
        } => {
            let watch = resolve_watch(&db.db, watch, no_watch);
            skipper_mcp::run_with_log(&db.db, watch, log_path).await
        }
    };

    // Drop sink last so the appender's worker thread flushes pending writes
    // before the process exits.
    drop(log_sink);
    result
}

fn init_tracing(log_sink: Option<&logfile::LogSink>) {
    let stderr_layer = tracing_subscriber::fmt::layer()
        .with_writer(std::io::stderr)
        .with_filter(EnvFilter::from_default_env());
    let registry = tracing_subscriber::registry().with(stderr_layer);
    match log_sink {
        Some(sink) => {
            let file_layer = tracing_subscriber::fmt::layer()
                .with_writer(sink.writer.clone())
                .with_ansi(false)
                // File logs are independent of RUST_LOG so users always get
                // INFO+ in the file they ship for bug reports, regardless of
                // what they've set in their shell. DEBUG/TRACE can still be
                // opted in via SKIPPER_LOG.
                .with_filter(
                    EnvFilter::try_from_env("SKIPPER_LOG")
                        .unwrap_or_else(|_| EnvFilter::new("info")),
                );
            registry.with(file_layer).init();
        }
        None => registry.init(),
    }
}

enum IndexMode {
    Full,
    Incremental,
}

/// Install a Ctrl-C handler that flips an atomic flag on the first signal.
/// A second signal force-exits the process. The flag is consumed at safe
/// checkpoints in `run_index` so the user can interrupt cleanly without
/// risking a half-committed staging DB.
fn install_interrupt_flag() -> Arc<AtomicBool> {
    let flag = Arc::new(AtomicBool::new(false));
    let watcher = flag.clone();
    tokio::spawn(async move {
        loop {
            if tokio::signal::ctrl_c().await.is_err() {
                return;
            }
            if watcher.swap(true, Ordering::SeqCst) {
                // Second Ctrl-C — force exit.
                eprintln!("\nforced exit (second Ctrl-C)");
                std::process::exit(130);
            }
            eprintln!(
                "\n(Ctrl-C) finishing current step before exiting; press again to force exit"
            );
        }
    });
    flag
}

fn check_interrupted(flag: &AtomicBool) -> Result<()> {
    if flag.load(Ordering::SeqCst) {
        anyhow::bail!("interrupted; staging discarded");
    }
    Ok(())
}

async fn run_index(
    workspace: PathBuf,
    mode: IndexMode,
    log_path: Option<PathBuf>,
) -> Result<()> {
    let interrupted = install_interrupt_flag();
    let run_started = Instant::now();
    let started_at = now_rfc3339();

    // Indicatif on a real terminal, no-op otherwise. The no-op path matters
    // for `2>some.log` redirection and CI: spinner escape codes there are
    // noise that breaks log parsers.
    let progress: Box<dyn Progress> = if std::io::stderr().is_terminal() {
        Box::new(IndicatifProgress::new())
    } else {
        Box::new(NoopProgress)
    };

    progress.phase("detect");
    let t0 = Instant::now();
    let workspace = workspace
        .canonicalize()
        .context("workspace path does not exist")?;
    let indexers = skipper_indexers::registry();
    if indexers.is_empty() {
        anyhow::bail!(
            "no indexers compiled in; rebuild with at least one indexer feature enabled"
        );
    }
    let indexer = indexers
        .into_iter()
        .find(|i| i.detect(&workspace))
        .with_context(|| {
            format!(
                "no compiled indexer recognized workspace at {}",
                workspace.display()
            )
        })?;
    let workspace_detect_ms = t0.elapsed().as_millis() as u64;

    let skipper_dir = workspace.join(".skipper");
    std::fs::create_dir_all(&skipper_dir)?;
    let db_path = skipper_dir.join("skipper.db");

    progress.phase("scip:gen");
    let t1 = Instant::now();
    let scip_path = match mode {
        IndexMode::Full => indexer.index(&workspace, &skipper_dir).await?,
        IndexMode::Incremental => {
            indexer
                .index_incremental(&workspace, &[], &skipper_dir)
                .await?
        }
    };
    let scip_gen_ms = t1.elapsed().as_millis() as u64;
    let scip_bytes = std::fs::metadata(&scip_path).map(|m| m.len()).unwrap_or(0);
    progress.finish(&format!(
        "SCIP generated ({} MiB)",
        scip_bytes / (1024 * 1024)
    ));
    check_interrupted(&interrupted)?;

    progress.phase("scip:parse + db:write");
    let t2 = Instant::now();
    let staging = Store::open_staging(&db_path)?;
    skipper_scip::ingest_with_root(
        &scip_path,
        &staging,
        indexer.name(),
        indexer.emits_rust_impl_descriptors(),
        Some(&workspace),
        progress.as_ref(),
    )?;
    let db_write_ms = t2.elapsed().as_millis() as u64;
    progress.finish("ingest complete");
    // Persist workspace root so `skipper_context` can resolve relative file
    // paths back to disk even when `skipper serve` runs without `--watch`.
    if let Some(ws) = workspace.to_str() {
        staging.set_meta("workspace_root", ws)?;
    }
    if let Ok(now) = time::OffsetDateTime::now_utc()
        .format(&time::format_description::well_known::Rfc3339)
    {
        staging.set_meta("last_indexed_at", &now)?;
    }

    let codebase = collect_codebase_stats(&staging)?;

    // Record metrics inside the staging DB BEFORE swap so the row that
    // becomes live is atomic with the rest of the index.
    let mut metrics = RunMetrics {
        started_at,
        finished_at: String::new(), // filled in after swap
        durations_ms: Durations {
            workspace_detect: workspace_detect_ms,
            scip_gen: scip_gen_ms,
            // scip_parse + db_write are fused under ingest_with_root; report
            // the combined cost as db_write and leave scip_parse 0. Refining
            // would require splitting the ingest API, which we can do later.
            scip_parse: 0,
            db_write: db_write_ms,
            swap: 0,
            total: 0,
        },
        codebase: codebase.clone(),
        scip_bytes,
        indexer: indexer.name().to_string(),
        mode: match mode {
            IndexMode::Full => "full".into(),
            IndexMode::Incremental => "incremental".into(),
        },
        log_path: log_path.as_ref().map(|p| p.display().to_string()),
    };

    check_interrupted(&interrupted)?;
    progress.phase("db:swap");
    let t3 = Instant::now();
    staging.swap_into_place(&db_path)?;
    let swap_ms = t3.elapsed().as_millis() as u64;

    metrics.durations_ms.swap = swap_ms;
    metrics.durations_ms.total = run_started.elapsed().as_millis() as u64;
    metrics.finished_at = now_rfc3339();

    // Write metrics into the live DB after swap so the persisted blob carries
    // the real `swap` + `total` numbers (they're zero at staging time). The
    // metrics row is observational; a write failure here doesn't invalidate
    // the index just published.
    if let Ok(live) = Store::open_or_init(&db_path) {
        if let Err(e) = live.set_last_run_metrics(&metrics) {
            tracing::warn!(error = %e, "could not persist last_run_metrics");
        }
        if let Err(e) = live.record_run(&metrics) {
            tracing::warn!(error = %e, "could not append index_runs row");
        }
    }
    progress.finish("swapped");

    print_summary(&db_path, &metrics);
    Ok(())
}

fn collect_codebase_stats(store: &Store) -> Result<CodebaseStats> {
    Ok(CodebaseStats {
        files: store.file_count()?,
        nodes_total: store.node_count()?,
        nodes_by_kind: store.node_counts_by_kind()?,
        edges_total: store.edge_count()?,
        edges_by_kind: store.edge_counts_by_kind()?,
    })
}

fn now_rfc3339() -> String {
    time::OffsetDateTime::now_utc()
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap_or_default()
}

fn print_summary(db_path: &std::path::Path, m: &RunMetrics) {
    eprintln!();
    eprintln!(
        "indexed {} nodes, {} edges across {} files → {}",
        m.codebase.nodes_total,
        m.codebase.edges_total,
        m.codebase.files,
        db_path.display()
    );
    eprintln!(
        "  timings: detect={}ms scip_gen={}ms db_write={}ms swap={}ms total={}ms",
        m.durations_ms.workspace_detect,
        m.durations_ms.scip_gen,
        m.durations_ms.db_write,
        m.durations_ms.swap,
        m.durations_ms.total,
    );
    if !m.codebase.nodes_by_kind.is_empty() {
        let top: Vec<String> = m
            .codebase
            .nodes_by_kind
            .iter()
            .map(|(k, v)| format!("k{k}={v}"))
            .collect();
        eprintln!("  nodes by kind: {}", top.join(" "));
    }
}

fn resolve_watch(db: &std::path::Path, explicit: Option<PathBuf>, no_watch: bool) -> WatchConfig {
    if no_watch {
        return WatchConfig::Disabled;
    }
    if let Some(workspace) = explicit {
        return WatchConfig::Enabled { workspace };
    }
    // Derive: <ws>/.skipper/skipper.db -> <ws>
    let derived = db
        .parent()
        .filter(|p| p.file_name().is_some_and(|n| n == ".skipper"))
        .and_then(|p| p.parent())
        .map(PathBuf::from);
    match derived {
        Some(workspace) => WatchConfig::Enabled { workspace },
        None => WatchConfig::Disabled,
    }
}

fn cmd_search(text: String, db: PathBuf, limit: usize) -> Result<()> {
    let store = skipper_store::Store::open_or_init(&db)
        .with_context(|| format!("failed to open {}", db.display()))?;
    let nodes = store.search(&text, limit)?;
    if nodes.is_empty() {
        println!("no results for {text:?}");
        return Ok(());
    }
    for n in &nodes {
        println!(
            "{} (kind={}) {}:{}",
            n.symbol,
            n.kind,
            n.file,
            n.start_line + 1
        );
    }
    println!("{} result(s)", nodes.len());
    Ok(())
}
