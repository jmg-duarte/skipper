use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Context, Result};
use clap::{Args, Parser, Subcommand};
use skipper_mcp::WatchConfig;
use tracing_subscriber::EnvFilter;

#[derive(Parser)]
#[command(
    name = "skipper",
    version,
    about = "Local code knowledge graph for Rust workspaces"
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

/// Workspace path shared by subcommands that run the indexer.
#[derive(Args)]
struct WorkspaceArg {
    /// Path to the workspace root (must contain Cargo.toml)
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
    /// Index a Rust workspace into .skipper/skipper.db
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
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(EnvFilter::from_default_env())
        .init();

    let cli = Cli::parse();
    match cli.command {
        Commands::Index { workspace } => run_index(workspace.path, IndexMode::Full).await,
        Commands::Reindex { workspace } => run_index(workspace.path, IndexMode::Incremental).await,
        Commands::Search { text, db, limit } => cmd_search(text, db.db, limit as usize),
        Commands::Serve {
            db,
            watch,
            no_watch,
        } => {
            let watch = resolve_watch(&db.db, watch, no_watch);
            skipper_mcp::run(&db.db, watch).await
        }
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

async fn run_index(workspace: PathBuf, mode: IndexMode) -> Result<()> {
    let interrupted = install_interrupt_flag();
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

    let skipper_dir = workspace.join(".skipper");
    std::fs::create_dir_all(&skipper_dir)?;
    let db_path = skipper_dir.join("skipper.db");

    let scip_path = match mode {
        IndexMode::Full => indexer.index(&workspace, &skipper_dir).await?,
        IndexMode::Incremental => {
            indexer
                .index_incremental(&workspace, &[], &skipper_dir)
                .await?
        }
    };
    check_interrupted(&interrupted)?;

    let staging = skipper_store::Store::open_staging(&db_path)?;
    skipper_scip::ingest_with_root(&scip_path, &staging, indexer.name(), Some(&workspace))?;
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
    let nodes = staging.node_count()?;
    let edges = staging.edge_count()?;
    // Last safe interrupt point: once swap_into_place starts, the rename is
    // atomic at the filesystem level, so we run it without interruption
    // checks. A second Ctrl-C still force-exits via install_interrupt_flag.
    check_interrupted(&interrupted)?;
    staging.swap_into_place(&db_path)?;

    eprintln!(
        "indexed {nodes} nodes, {edges} edges → {}",
        db_path.display()
    );
    Ok(())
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
