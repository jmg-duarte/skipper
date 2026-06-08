use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow};
use ignore::gitignore::{Gitignore, GitignoreBuilder};
use ignore::{Match, WalkBuilder};
use notify::{RecommendedWatcher, RecursiveMode};
use notify_debouncer_full::{
    DebounceEventResult, Debouncer, RecommendedCache, new_debouncer,
};
use skipper_indexers::Indexer;
use skipper_store::{CodebaseStats, Durations, RunMetrics, Store};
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

    let gitignore = Arc::new(LayeredGitignore::build(&workspace));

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
    gitignore: &LayeredGitignore,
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
    if gitignore.is_ignored(path, false) {
        return false;
    }
    true
}

/// Multi-`.gitignore` matcher. Holds one `Gitignore` per `.gitignore` file
/// discovered under the workspace, each rooted at its containing directory.
/// `is_ignored` applies them outer-to-inner so deeper rules can override
/// shallower ones — matching git's own semantics.
///
/// Why we re-implement what looks like the `ignore` crate's job: that crate
/// exposes a *walker* (`WalkBuilder::git_ignore(true)`) which respects
/// nested `.gitignore` during traversal, but its internal layered matcher
/// (`ignore::dir::Ignore`) is `pub(crate)`. The watcher reacts to `notify`
/// events at arbitrary paths and needs `is_ignored(&Path)` — a path-test
/// API the crate doesn't expose. The realistic alternatives are pulling in
/// `git2` for `Repository::is_path_ignored` (heavy, requires a git repo)
/// or polling via the walker (wrong shape for an event-driven watcher), so
/// we lift the per-file `Gitignore` matchers ourselves.
///
/// Nested `.gitignore` files in `target/`, `.git/`, etc. are *not* loaded:
/// the `filter_entry` below prunes those directories so we never descend
/// into a multi-GB `target/`. Adding rules from an ignored subtree would
/// be wasted work.
///
/// Built once at watcher startup. We don't re-read `.gitignore`s if they
/// change at runtime — that's a v2 concern. The hard-coded
/// `IGNORED_DIR_COMPONENTS` list applies on top, so projects with no
/// `.gitignore` at all are still protected from `target/` re-index loops.
struct LayeredGitignore {
    layers: Vec<(PathBuf, Gitignore)>,
}

impl LayeredGitignore {
    fn build(workspace: &Path) -> Self {
        let mut layers = Vec::new();
        // Walker config:
        //   - `hidden(false)` — `.gitignore` is a dotfile, so the default
        //     hidden-skip would never yield it.
        //   - `git_ignore(false)` + `git_global(false)` — we want to *find*
        //     `.gitignore` files, not have them filtered out. Skipping
        //     noise dirs (target/, .git/, etc.) is handled by `filter_entry`
        //     instead, which lets us prune deterministically without needing
        //     a root-level `.gitignore` to know about target/.
        //   - `parents(false)` — don't traverse parents of the workspace
        //     looking for git config. We only care about in-workspace files.
        let walker = WalkBuilder::new(workspace)
            .hidden(false)
            .git_ignore(false)
            .git_global(false)
            .git_exclude(false)
            .parents(false)
            .filter_entry(|entry| {
                // Always allow the root entry. For descendants, prune known
                // noise directories so we don't walk a multi-GB target/.
                if entry.depth() == 0 {
                    return true;
                }
                let name = entry.file_name().to_string_lossy();
                !matches!(
                    name.as_ref(),
                    "target" | ".git" | ".skipper" | "node_modules"
                )
            })
            .build();
        for entry in walker.filter_map(Result::ok) {
            if entry.file_name() != ".gitignore" {
                continue;
            }
            let path = entry.path();
            let dir = match path.parent() {
                Some(d) => d.to_owned(),
                None => continue,
            };
            let mut builder = GitignoreBuilder::new(&dir);
            if let Some(e) = builder.add(path) {
                warn!(error = ?e, path = %path.display(), "failed to load .gitignore");
                continue;
            }
            match builder.build() {
                Ok(gi) => layers.push((dir, gi)),
                Err(e) => {
                    warn!(error = ?e, path = %path.display(), "failed to compile .gitignore");
                }
            }
        }
        // Shallowest first so outer rules are applied before inner ones —
        // inner files can then re-include or further exclude.
        layers.sort_by_key(|(d, _)| d.components().count());
        info!(layers = layers.len(), "loaded .gitignore matchers");
        Self { layers }
    }

    /// Empty matcher — never matches anything. Test-only constructor.
    #[cfg(test)]
    fn empty() -> Self {
        Self { layers: Vec::new() }
    }

    /// Single-layer matcher rooted at `workspace`. Used by the existing
    /// in-memory-pattern tests, which build a `Gitignore` directly via
    /// `add_line` without an on-disk file.
    #[cfg(test)]
    fn from_single(workspace: &Path, gi: Gitignore) -> Self {
        Self {
            layers: vec![(workspace.to_owned(), gi)],
        }
    }

    /// Apply each layer whose root is an ancestor of `path`, in
    /// shallowest-first order. Last non-`None` verdict wins, matching git's
    /// rule of "the last matching pattern decides".
    ///
    /// `is_dir` follows the gitignore-spec convention: directory-only
    /// patterns (`target/`) only match when this is set.
    fn is_ignored(&self, path: &Path, is_dir: bool) -> bool {
        let mut ignored = false;
        for (dir, gi) in &self.layers {
            if !path.starts_with(dir) {
                continue;
            }
            match gi.matched_path_or_any_parents(path, is_dir) {
                Match::Ignore(_) => ignored = true,
                Match::Whitelist(_) => ignored = false,
                Match::None => {}
            }
        }
        ignored
    }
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

    let run_started = Instant::now();
    let started_at = now_rfc3339();

    let t1 = Instant::now();
    let scip_path = indexer
        .index_incremental(workspace, changed, &out_dir)
        .await
        .context("indexer.index_incremental failed")?;
    let scip_gen_ms = t1.elapsed().as_millis() as u64;
    let scip_bytes = std::fs::metadata(&scip_path).map(|m| m.len()).unwrap_or(0);

    let t2 = Instant::now();
    let staging =
        Store::open_staging(db_path).context("opening staging DB")?;
    skipper_scip::ingest_with_root(
        &scip_path,
        &staging,
        indexer.name(),
        indexer.emits_rust_impl_descriptors(),
        Some(workspace),
        &skipper_store::NoopProgress,
    )
    .context("ingesting SCIP into staging DB")?;
    let db_write_ms = t2.elapsed().as_millis() as u64;
    // Re-persist meta — staging starts empty, so without these the live DB
    // would lose `workspace_root` (and `skipper_context` snippet resolution)
    // after the first watcher reindex.
    if let Some(ws) = workspace.to_str() {
        staging
            .set_meta("workspace_root", ws)
            .context("setting workspace_root meta")?;
    }
    if let Ok(now) = time::OffsetDateTime::now_utc()
        .format(&time::format_description::well_known::Rfc3339)
    {
        staging
            .set_meta("last_indexed_at", &now)
            .context("setting last_indexed_at meta")?;
    }

    let codebase = CodebaseStats {
        files: staging.file_count().unwrap_or(0),
        nodes_total: staging.node_count().unwrap_or(0),
        nodes_by_kind: staging.node_counts_by_kind().unwrap_or_default(),
        edges_total: staging.edge_count().unwrap_or(0),
        edges_by_kind: staging.edge_counts_by_kind().unwrap_or_default(),
    };

    let t3 = Instant::now();
    staging
        .swap_into_place(db_path)
        .context("swapping staging into place")?;
    let swap_ms = t3.elapsed().as_millis() as u64;

    let mut metrics = RunMetrics {
        started_at,
        finished_at: now_rfc3339(),
        durations_ms: Durations {
            workspace_detect: 0,
            scip_gen: scip_gen_ms,
            scip_parse: 0,
            db_write: db_write_ms,
            swap: swap_ms,
            total: run_started.elapsed().as_millis() as u64,
        },
        codebase: codebase.clone(),
        scip_bytes,
        indexer: indexer.name().to_string(),
        mode: "incremental".into(),
        // The watcher's log file is the long-lived per-process file the CLI
        // opens at `skipper serve` startup. We don't have the path here, so
        // `skipper_index_info` surfaces it from the server's own state.
        log_path: None,
    };

    // Reopen the live store inside the running MCP server so subsequent
    // queries see the freshly-swapped DB. Recover from a poisoned mutex
    // rather than crashing the watcher.
    let new_store = Store::open_or_init(db_path).context("reopening live store")?;
    if let Err(e) = new_store.set_last_run_metrics(&metrics) {
        warn!(error = ?e, "failed to persist last_run_metrics");
    }
    if let Err(e) = new_store.record_run(&metrics) {
        warn!(error = ?e, "failed to append index_runs row");
    }
    *store_handle
        .lock()
        .unwrap_or_else(|e| e.into_inner()) = new_store;

    // total includes the live-DB metrics write too — keep the displayed
    // figure consistent with the on-disk one.
    metrics.durations_ms.total = run_started.elapsed().as_millis() as u64;

    info!(
        nodes = codebase.nodes_total,
        edges = codebase.edges_total,
        scip_gen_ms,
        db_write_ms,
        total_ms = metrics.durations_ms.total,
        "reindexed and swapped"
    );
    Ok(())
}

fn now_rfc3339() -> String {
    time::OffsetDateTime::now_utc()
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn empty() -> LayeredGitignore {
        LayeredGitignore::empty()
    }

    /// Build a single-layer `LayeredGitignore` rooted at `ws` from an
    /// inline pattern string — convenient for tests that don't need on-disk
    /// `.gitignore` files. Mirrors the old `build_gitignore` shape.
    fn single_from_patterns(ws: &Path, patterns: &[&str]) -> LayeredGitignore {
        let mut builder = GitignoreBuilder::new(ws);
        for p in patterns {
            builder
                .add_line(None, p)
                .expect("test patterns should compile");
        }
        let gi = builder.build().expect("test gitignore should compile");
        LayeredGitignore::from_single(ws, gi)
    }

    #[test]
    fn relevant_rs_in_workspace() {
        let ws = PathBuf::from("/ws");
        let ext: HashSet<String> = ["rs".into()].into_iter().collect();
        let gi = empty();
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
        let gi = empty();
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
        let gi = empty();
        assert!(!path_is_relevant(
            &PathBuf::from("/ws/README.md"),
            &ws,
            &ext,
            &gi
        ));
    }

    #[test]
    fn gitignore_pattern_excludes_path() {
        let dir = tempdir().unwrap();
        let ws = dir.path().to_path_buf();
        std::fs::write(ws.join(".gitignore"), "vendor/\ngenerated.rs\n").unwrap();

        let gi = LayeredGitignore::build(&ws);
        let ext: HashSet<String> = ["rs".into()].into_iter().collect();

        assert!(!path_is_relevant(
            &ws.join("crates/foo/vendor/lib.rs"),
            &ws,
            &ext,
            &gi
        ));
        assert!(!path_is_relevant(
            &ws.join("src/generated.rs"),
            &ws,
            &ext,
            &gi
        ));
        assert!(path_is_relevant(
            &ws.join("src/lib.rs"),
            &ws,
            &ext,
            &gi
        ));
    }

    #[test]
    fn missing_gitignore_is_tolerated() {
        let dir = tempdir().unwrap();
        let ws = dir.path().to_path_buf();
        let gi = LayeredGitignore::build(&ws);
        let ext: HashSet<String> = ["rs".into()].into_iter().collect();

        assert!(path_is_relevant(
            &ws.join("src/lib.rs"),
            &ws,
            &ext,
            &gi
        ));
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
        std::fs::write(ws.join(".gitignore"), "build/\n!build/keep.rs\n").unwrap();

        let gi = LayeredGitignore::build(&ws);
        let ext: HashSet<String> = ["rs".into()].into_iter().collect();

        assert!(!path_is_relevant(
            &ws.join("build/foo.rs"),
            &ws,
            &ext,
            &gi
        ));
        assert!(path_is_relevant(
            &ws.join("build/keep.rs"),
            &ws,
            &ext,
            &gi
        ));
    }

    #[test]
    fn nested_gitignore_excludes_files_in_subcrate() {
        // crates/foo/.gitignore adds rules that the workspace-root .gitignore
        // doesn't know about. This is the v1 → v2 follow-up the PLAN
        // called out.
        let dir = tempdir().unwrap();
        let ws = dir.path().to_path_buf();
        let nested_dir = ws.join("crates/foo");
        std::fs::create_dir_all(&nested_dir).unwrap();
        std::fs::write(ws.join(".gitignore"), "vendor/\n").unwrap();
        std::fs::write(nested_dir.join(".gitignore"), "generated.rs\n").unwrap();

        let gi = LayeredGitignore::build(&ws);
        let ext: HashSet<String> = ["rs".into()].into_iter().collect();

        // The nested .gitignore catches generated.rs inside crates/foo/.
        assert!(!path_is_relevant(
            &nested_dir.join("src/generated.rs"),
            &ws,
            &ext,
            &gi
        ));
        // But the rule is scoped to crates/foo/: a same-named file under
        // a sibling crate is NOT ignored by the nested matcher.
        let other = ws.join("crates/bar");
        std::fs::create_dir_all(&other).unwrap();
        assert!(path_is_relevant(
            &other.join("src/generated.rs"),
            &ws,
            &ext,
            &gi
        ));
        // Workspace-root rules still apply to crates/foo/.
        assert!(!path_is_relevant(
            &nested_dir.join("vendor/lib.rs"),
            &ws,
            &ext,
            &gi
        ));
    }

    #[test]
    fn nested_negation_re_includes_against_outer_rule() {
        // Outer ignores `*.gen.rs`; an inner crate whitelists keeper.gen.rs.
        // Inner-most rule wins, just like git.
        let dir = tempdir().unwrap();
        let ws = dir.path().to_path_buf();
        let nested = ws.join("crates/keeper");
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::write(ws.join(".gitignore"), "*.gen.rs\n").unwrap();
        std::fs::write(nested.join(".gitignore"), "!keeper.gen.rs\n").unwrap();

        let gi = LayeredGitignore::build(&ws);
        let ext: HashSet<String> = ["rs".into()].into_iter().collect();

        assert!(!path_is_relevant(
            &ws.join("other.gen.rs"),
            &ws,
            &ext,
            &gi
        ));
        assert!(path_is_relevant(
            &nested.join("keeper.gen.rs"),
            &ws,
            &ext,
            &gi
        ));
    }

    #[test]
    fn single_from_patterns_helper_works() {
        // Smoke test for the test helper itself — make sure tests that rely
        // on inline patterns (rather than on-disk files) keep working.
        let ws = PathBuf::from("/ws");
        let gi = single_from_patterns(&ws, &["*.bak"]);
        assert!(gi.is_ignored(&PathBuf::from("/ws/src/foo.bak"), false));
        assert!(!gi.is_ignored(&PathBuf::from("/ws/src/foo.rs"), false));
    }
}
