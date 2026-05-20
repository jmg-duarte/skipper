use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use notify::{RecommendedWatcher, RecursiveMode};
use notify_debouncer_full::{
    DebounceEventResult, Debouncer, RecommendedCache, new_debouncer,
};
use skipper_core::Indexer;
use skipper_store::Store;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tracing::{error, info, warn};

/// Hard-coded directory names we never want the watcher to surface events for.
/// Watching them would cause re-index loops (e.g. rust-analyzer touching
/// `target/`, or our own writes to `.skipper/`).
const IGNORED_DIR_COMPONENTS: &[&str] = &["target", ".skipper", ".git"];

pub struct WatcherHandle {
    _debouncer: Debouncer<RecommendedWatcher, RecommendedCache>,
    task: JoinHandle<()>,
}

impl Drop for WatcherHandle {
    fn drop(&mut self) {
        self.task.abort();
    }
}

pub fn spawn(
    workspace: PathBuf,
    db_path: PathBuf,
    store_handle: Arc<Mutex<Store>>,
) -> Result<WatcherHandle> {
    let workspace = workspace.canonicalize().with_context(|| {
        format!("watch workspace does not exist: {}", workspace.display())
    })?;

    let indexers = skipper_indexers::registry();
    let indexer: Arc<dyn Indexer> = indexers
        .into_iter()
        .find(|i| i.detect(&workspace))
        .map(Arc::from)
        .ok_or_else(|| {
            anyhow!(
                "no indexer detected workspace at {}",
                workspace.display()
            )
        })?;

    let extensions: Arc<HashSet<String>> = Arc::new(
        indexer
            .extensions()
            .iter()
            .map(|s| (*s).to_string())
            .collect(),
    );

    let skipper_dir = workspace.join(".skipper");
    std::fs::create_dir_all(&skipper_dir)
        .with_context(|| format!("creating {}", skipper_dir.display()))?;

    let (tx, mut rx) = mpsc::channel::<Vec<PathBuf>>(8);

    let extensions_cb = extensions.clone();
    let workspace_cb = workspace.clone();
    let mut debouncer = new_debouncer(
        Duration::from_secs(2),
        None,
        move |result: DebounceEventResult| match result {
            Ok(events) => {
                let mut changed: Vec<PathBuf> = Vec::new();
                for ev in events {
                    for p in &ev.event.paths {
                        if path_is_relevant(p, &workspace_cb, &extensions_cb) {
                            changed.push(p.clone());
                        }
                    }
                }
                changed.sort();
                changed.dedup();
                if !changed.is_empty()
                    && let Err(e) = tx.blocking_send(changed)
                {
                    warn!(error = %e, "dropping watcher batch: receiver gone");
                }
            }
            Err(errs) => warn!(?errs, "watcher reported errors"),
        },
    )
    .context("failed to start file-watch debouncer")?;

    debouncer
        .watch(&workspace, RecursiveMode::Recursive)
        .with_context(|| format!("watching {}", workspace.display()))?;

    info!(workspace = %workspace.display(), "watching workspace");

    let task = tokio::spawn(async move {
        while let Some(changed) = rx.recv().await {
            info!(count = changed.len(), "debounced batch");
            if let Err(e) =
                sync_once(&*indexer, &workspace, &db_path, &changed, &store_handle).await
            {
                error!(error = ?e, "watcher reindex failed");
            }
        }
    });

    Ok(WatcherHandle {
        _debouncer: debouncer,
        task,
    })
}

fn path_is_relevant(
    path: &Path,
    workspace: &Path,
    extensions: &HashSet<String>,
) -> bool {
    let Some(ext) = path.extension().and_then(|s| s.to_str()) else {
        return false;
    };
    if !extensions.contains(ext) {
        return false;
    }
    let rel = path.strip_prefix(workspace).unwrap_or(path);
    !rel.components().any(|c| {
        c.as_os_str()
            .to_str()
            .is_some_and(|s| IGNORED_DIR_COMPONENTS.contains(&s))
    })
}

async fn sync_once(
    indexer: &dyn Indexer,
    workspace: &Path,
    db_path: &Path,
    changed: &[PathBuf],
    store_handle: &Arc<Mutex<Store>>,
) -> Result<()> {
    let out_dir = db_path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| workspace.join(".skipper"));

    let scip_path = indexer
        .index_incremental(workspace, changed, &out_dir)
        .await
        .context("indexer.index_incremental failed")?;

    let staging =
        Store::open_staging(db_path).context("opening staging DB")?;
    skipper_scip::ingest(&scip_path, &staging, indexer)
        .context("ingesting SCIP into staging DB")?;
    let nodes = staging.node_count().unwrap_or(0);
    let edges = staging.edge_count().unwrap_or(0);
    staging
        .commit_swap(db_path)
        .context("committing staging swap")?;

    // Reopen the live store inside the running MCP server so subsequent
    // queries see the freshly-swapped DB.
    let new_store = Store::open(db_path).context("reopening live store")?;
    *store_handle.lock().unwrap() = new_store;

    info!(nodes, edges, "reindexed and swapped");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relevant_rs_in_workspace() {
        let ws = PathBuf::from("/ws");
        let ext: HashSet<String> = ["rs".into()].into_iter().collect();
        assert!(path_is_relevant(
            &PathBuf::from("/ws/src/lib.rs"),
            &ws,
            &ext
        ));
    }

    #[test]
    fn ignores_target_and_skipper_and_git() {
        let ws = PathBuf::from("/ws");
        let ext: HashSet<String> = ["rs".into()].into_iter().collect();
        assert!(!path_is_relevant(
            &PathBuf::from("/ws/target/debug/build/foo.rs"),
            &ws,
            &ext
        ));
        assert!(!path_is_relevant(
            &PathBuf::from("/ws/.skipper/skipper.db"),
            &ws,
            &ext
        ));
        assert!(!path_is_relevant(
            &PathBuf::from("/ws/.git/hooks/x.rs"),
            &ws,
            &ext
        ));
    }

    #[test]
    fn ignores_wrong_extension() {
        let ws = PathBuf::from("/ws");
        let ext: HashSet<String> = ["rs".into()].into_iter().collect();
        assert!(!path_is_relevant(
            &PathBuf::from("/ws/README.md"),
            &ws,
            &ext
        ));
    }
}
