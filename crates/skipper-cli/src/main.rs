use std::path::PathBuf;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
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

#[derive(Subcommand)]
enum Commands {
    /// Index a Rust workspace into .skipper/skipper.db
    Index {
        /// Path to the workspace root (must contain Cargo.toml)
        #[arg(default_value = ".")]
        path: PathBuf,
    },
    /// Search the index with a text query
    Query {
        text: String,
        /// Path to the skipper.db file
        #[arg(long, default_value = ".skipper/skipper.db")]
        db: PathBuf,
        /// Maximum number of results
        #[arg(short, long, default_value_t = 20)]
        limit: usize,
    },
    /// Start the MCP server (stdio transport)
    Serve {
        /// Path to the skipper.db file
        #[arg(long, default_value = ".skipper/skipper.db")]
        db: PathBuf,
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
        Commands::Index { path } => cmd_index(path).await,
        Commands::Query { text, db, limit } => cmd_query(text, db, limit),
        Commands::Serve { db } => skipper_mcp::run(&db).await,
    }
}

async fn cmd_index(workspace: PathBuf) -> Result<()> {
    let workspace = workspace
        .canonicalize()
        .context("workspace path does not exist")?;

    if !workspace.join("Cargo.toml").exists() {
        anyhow::bail!("no Cargo.toml found in {}", workspace.display());
    }

    let skipper_dir = workspace.join(".skipper");
    std::fs::create_dir_all(&skipper_dir)?;

    let db_path = skipper_dir.join("skipper.db");
    let store = skipper_store::Store::open(&db_path)?;
    store.clear()?;

    let scip_path = skipper_indexers::run_rust_analyzer(&workspace, &skipper_dir).await?;
    skipper_scip::ingest(&scip_path, &store, skipper_indexers::INDEXER_NAME)?;

    let nodes = store.node_count()?;
    let edges = store.edge_count()?;
    eprintln!(
        "indexed {nodes} nodes, {edges} edges → {}",
        db_path.display()
    );
    Ok(())
}

fn cmd_query(text: String, db: PathBuf, limit: usize) -> Result<()> {
    let store = skipper_store::Store::open(&db)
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
