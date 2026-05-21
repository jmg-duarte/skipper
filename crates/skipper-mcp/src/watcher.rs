use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use ignore::gitignore::{Gitignore, GitignoreBuilder};
use notify::{RecommendedWatcher, RecursiveMode};
use notify_debouncer_full::{
    DebounceEventResult, Debouncer, RecommendedCache, new_debouncer,
};
use skipper_core::Indexer;
use skipper_store::Store;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tracing::{error, info, warn};

/// Hard-coded directory names we always skip, even if the workspace has no
/// `.gitignore` or the gitignore patterns don't cover them. Watching these
/// would cause re-index loops (rust-analyzer touching `target/`, our own
/// writes to `.skipper/`) or surface noise (`.git/` internals).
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

    let gitignore = Arc::new(build_gitignore(&workspace));

    let (tx, mut rx) = mpsc::channel::<Vec<PathBuf>>(8);

    let extensions_cb = extensions.clone();
    let workspace_cb = workspace.clone();
    let gitignore_cb = gitignore.clone();
    let mut debouncer = new_debouncer(
        Duration::from_secs(2),
        None,
        move |result: DebounceEventResult| match result {
            Ok(events) => {
                let mut changed: Vec<PathBuf> = Vec::new();
                for ev in events {
                    for p in &ev.event.paths {
                        if path_is_relevant(p, &workspace_cb, &extensions_cb, &gitignore_cb) {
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
    gitignore: &Gitignore,
) -> bool {
    let Some(ext) = path.extension().and_then(|s| s.to_str()) else {
        return false;
    };
    if !extensions.contains(ext) {
        return false;
    }
    let rel = path.strip_prefix(workspace).unwrap_or(path);
    if rel.components().any(|c| {
        c.as_os_str()
            .to_str()
            .is_some_and(|s| IGNORED_DIR_COMPONENTS.contains(&s))
    }) {
        return false;
    }
    // `matched_path_or_any_parents` walks ancestors too, so a rule like
    // `target/` correctly excludes `target/debug/foo.rs`.
    if gitignore
        .matched_path_or_any_parents(path, /* is_dir */ false)
        .is_ignore()
    {
        return false;
    }
    true
}

/// Build a gitignore matcher from the workspace's root `.gitignore`.
///
/// v1 only reads the root file; nested `.gitignore`s in subdirectories are
/// not honored. The hard-coded `IGNORED_DIR_COMPONENTS` list still applies
/// on top, so projects without a `.gitignore` are not exposed to re-index
/// loops on `target/`.
fn build_gitignore(workspace: &Path) -> Gitignore {
    let mut builder = GitignoreBuilder::new(workspace);
    let root_gitignore = workspace.join(".gitignore");
    if root_gitignore.is_file()
        && let Some(e) = builder.add(&root_gitignore)
    {
        warn!(error = ?e, path = %root_gitignore.display(), "failed to load .gitignore");
    }
    builder.build().unwrap_or_else(|e| {
        warn!(error = ?e, "failed to compile gitignore matcher; running without it");
        Gitignore::empty()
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
    skipper_scip::ingest_with_root(&scip_path, &staging, indexer, Some(workspace))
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
    use tempfile::tempdir;

    fn empty_gitignore() -> Gitignore {
        Gitignore::empty()
    }

    #[test]
    fn relevant_rs_in_workspace() {
        let ws = PathBuf::from("/ws");
        let ext: HashSet<String> = ["rs".into()].into_iter().collect();
        let gi = empty_gitignore();
        assert!(path_is_relevant(
            &PathBuf::from("/ws/src/lib.rs"),
            &ws,
            &ext,
            &gi
        ));
    }

    #[test]
    fn ignores_target_and_skipper_and_git() {
        let ws = PathBuf::from("/ws");
        let ext: HashSet<String> = ["rs".into()].into_iter().collect();
        let gi = empty_gitignore();
        assert!(!path_is_relevant(
            &PathBuf::from("/ws/target/debug/build/foo.rs"),
            &ws,
            &ext,
            &gi
        ));
        assert!(!path_is_relevant(
            &PathBuf::from("/ws/.skipper/skipper.db"),
            &ws,
            &ext,
            &gi
        ));
        assert!(!path_is_relevant(
            &PathBuf::from("/ws/.git/hooks/x.rs"),
            &ws,
            &ext,
            &gi
        ));
    }

    #[test]
    fn ignores_wrong_extension() {
        let ws = PathBuf::from("/ws");
        let ext: HashSet<String> = ["rs".into()].into_iter().collect();
        let gi = empty_gitignore();
        assert!(!path_is_relevant(
            &PathBuf::from("/ws/README.md"),
            &ws,
            &ext,
            &gi
        ));
    }

    #[test]
    fn gitignore_pattern_excludes_path() {
        // Write a workspace with a .gitignore that excludes `vendor/`.
        let dir = tempdir().unwrap();
        let ws = dir.path().to_path_buf();
        std::fs::write(ws.join(".gitignore"), "vendor/\ngenerated.rs\n").unwrap();

        let gi = build_gitignore(&ws);
        let ext: HashSet<String> = ["rs".into()].into_iter().collect();

        // Directory pattern matches descendant files via parent walk.
        assert!(!path_is_relevant(
            &ws.join("crates/foo/vendor/lib.rs"),
            &ws,
            &ext,
            &gi
        ));
        // File pattern matches the path itself.
        assert!(!path_is_relevant(
            &ws.join("src/generated.rs"),
            &ws,
            &ext,
            &gi
        ));
        // Non-matching .rs file under workspace passes through.
        assert!(path_is_relevant(
            &ws.join("src/lib.rs"),
            &ws,
            &ext,
            &gi
        ));
    }

    #[test]
    fn missing_gitignore_is_tolerated() {
        // No .gitignore in the workspace — builder returns an empty matcher
        // that ignores nothing, and the hard-coded list still applies.
        let dir = tempdir().unwrap();
        let ws = dir.path().to_path_buf();
        let gi = build_gitignore(&ws);
        let ext: HashSet<String> = ["rs".into()].into_iter().collect();

        assert!(path_is_relevant(
            &ws.join("src/lib.rs"),
            &ws,
            &ext,
            &gi
        ));
        // target/ still rejected by the hard-coded safety net even without .gitignore.
        assert!(!path_is_relevant(
            &ws.join("target/debug/foo.rs"),
            &ws,
            &ext,
            &gi
        ));
    }

    #[test]
    fn negation_rule_in_gitignore_re_includes_path() {
        let dir = tempdir().unwrap();
        let ws = dir.path().to_path_buf();
        std::fs::write(
            ws.join(".gitignore"),
            "build/\n!build/keep.rs\n",
        )
        .unwrap();

        let gi = build_gitignore(&ws);
        let ext: HashSet<String> = ["rs".into()].into_iter().collect();

        // Most files under build/ are ignored.
        assert!(!path_is_relevant(
            &ws.join("build/foo.rs"),
            &ws,
            &ext,
            &gi
        ));
        // But an explicitly negated file is re-included.
        assert!(path_is_relevant(
            &ws.join("build/keep.rs"),
            &ws,
            &ext,
            &gi
        ));
    }
}
