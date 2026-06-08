//! In-process rust-analyzer indexer using the `ra_ap_*` library crates.
//!
//! The SCIP-emission logic is lifted nearly verbatim from rust-analyzer's
//! `crates/rust-analyzer/src/cli/scip.rs`. When bumping the pinned ra_ap_*
//! version, re-diff against upstream and pull in any structural changes.
//!
//! Unlike the binary indexer in `ra_binary.rs` (which spawns
//! `rust-analyzer scip`), this one keeps an `AnalysisHost` + `Vfs` warm in
//! `self.state`. Warm incremental sync feeds only changed files into
//! `Vfs::set_file_contents`, drains via `take_changes`, and
//! `AnalysisHost::apply_change` — letting salsa skip work for everything
//! that didn't move. Crate-graph edits (`Cargo.toml`/`Cargo.lock`) and any
//! workspace mismatch fall through to the cold full-load path.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result, anyhow};
use async_trait::async_trait;
use ide::{
    AnalysisHost, LineCol, Moniker, MonikerDescriptorKind, MonikerIdentifier, MonikerResult,
    StaticIndex, StaticIndexedFile, SymbolInformationKind, TextRange, TokenId, TokenStaticData,
    VendoredLibrariesConfig,
};
use ide_db::ChangeWithProcMacros;
use rustc_hash::{FxHashMap, FxHashSet};
use scip::types::{self as scip_types, SymbolInformation};
use crate::Indexer;
use tracing::{info, warn};
use vfs::{AbsPathBuf, FileId, Vfs, VfsPath};

pub struct RustAnalyzerInprocIndexer {
    state: Arc<Mutex<Option<InprocState>>>,
    /// Bumped once each time `cold_load` runs (cold full index or
    /// cold-fall-through from incremental). Exposed for tests that need a
    /// deterministic way to check the warm path didn't silently fall back.
    cold_loads: Arc<AtomicU64>,
    /// Fallback used when `load_workspace_at` returns an error at runtime
    /// (toolchain drift, corrupt `Cargo.lock`, OOM during salsa cache
    /// prefill). Other failure sites — `emit_scip` invariant bails,
    /// out-dir write errors — are surfaced directly because the binary
    /// indexer would hit them too. Only present when the `ra-binary`
    /// cargo feature is also enabled.
    ///
    /// `SKIPPER_RA_INPROC_NO_FALLBACK=1` opts out so the original error
    /// surfaces instead of the binary indexer's.
    #[cfg(feature = "ra-binary")]
    fallback: crate::ra_binary::RustAnalyzerBinaryIndexer,
}

impl Default for RustAnalyzerInprocIndexer {
    fn default() -> Self {
        Self {
            state: Arc::new(Mutex::new(None)),
            cold_loads: Arc::new(AtomicU64::new(0)),
            #[cfg(feature = "ra-binary")]
            fallback: crate::ra_binary::RustAnalyzerBinaryIndexer,
        }
    }
}

impl RustAnalyzerInprocIndexer {
    /// True when the user has opted out of binary fallback (env var set).
    /// We honor this both for `index` (cold load) and `index_incremental`
    /// (which falls through to cold load on stale state).
    fn fallback_disabled() -> bool {
        std::env::var_os("SKIPPER_RA_INPROC_NO_FALLBACK").is_some()
    }

    /// Number of cold loads performed by this indexer instance. Bumps on
    /// every `index` call and on every cold-fall-through from
    /// `index_incremental`. Test hook: stays flat across a successful warm
    /// sync.
    pub fn cold_load_count(&self) -> u64 {
        self.cold_loads.load(Ordering::Relaxed)
    }
}

struct InprocState {
    workspace: AbsPathBuf,
    host: AnalysisHost,
    vfs: Vfs,
}

#[async_trait]
impl Indexer for RustAnalyzerInprocIndexer {
    fn name(&self) -> &'static str {
        "rust-analyzer/inproc"
    }

    fn detect(&self, workspace: &Path) -> bool {
        workspace.join("Cargo.toml").is_file()
    }

    fn extensions(&self) -> &'static [&'static str] {
        &["rs"]
    }

    fn emits_rust_impl_descriptors(&self) -> bool {
        true
    }

    async fn index(&self, workspace: &Path, out_dir: &Path) -> Result<PathBuf> {
        let state = self.state.clone();
        let cold_loads = self.cold_loads.clone();
        let workspace_owned = workspace.to_path_buf();
        let out_dir_owned = out_dir.to_path_buf();
        let result = tokio::task::spawn_blocking(move || {
            index_blocking(&state, &cold_loads, &workspace_owned, &out_dir_owned)
        })
        .await
        .map_err(|e| anyhow!("ra-inproc index task panicked: {e}"))?;
        self.maybe_fallback(result, workspace, out_dir).await
    }

    async fn index_incremental(
        &self,
        workspace: &Path,
        changed: &[PathBuf],
        out_dir: &Path,
    ) -> Result<PathBuf> {
        let state = self.state.clone();
        let cold_loads = self.cold_loads.clone();
        let workspace_owned = workspace.to_path_buf();
        let changed_owned = changed.to_vec();
        let out_dir_owned = out_dir.to_path_buf();
        let result = tokio::task::spawn_blocking(move || {
            incremental_blocking(
                &state,
                &cold_loads,
                &workspace_owned,
                &changed_owned,
                &out_dir_owned,
            )
        })
        .await
        .map_err(|e| anyhow!("ra-inproc incremental task panicked: {e}"))?;
        self.maybe_fallback(result, workspace, out_dir).await
    }
}

/// Wrapper attached at sites where falling back to the binary
/// `rust-analyzer scip` could plausibly recover (workspace load failures from
/// toolchain drift, corrupt `Cargo.lock`, etc.). Failures *outside* these
/// sites — bad out-dir permissions, invariant bails inside emit_scip — are
/// surfaced directly because the binary indexer would hit the same issue.
#[derive(Debug)]
struct InprocLoadFailure(Box<dyn std::error::Error + Send + Sync + 'static>);

impl std::fmt::Display for InprocLoadFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "ra-inproc workspace load failed: {}", self.0)
    }
}

impl std::error::Error for InprocLoadFailure {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(self.0.as_ref())
    }
}

fn is_recoverable_load_error(err: &anyhow::Error) -> bool {
    err.chain()
        .any(|e| e.downcast_ref::<InprocLoadFailure>().is_some())
}

impl RustAnalyzerInprocIndexer {
    /// Fall back to the binary `rust-analyzer scip` only when the in-proc
    /// failure was tagged as a workspace-load problem. Other failures
    /// (out-dir write, emit_scip invariant) would recur under the binary,
    /// so we surface them directly.
    async fn maybe_fallback(
        &self,
        result: Result<PathBuf>,
        workspace: &Path,
        out_dir: &Path,
    ) -> Result<PathBuf> {
        let err = match result {
            Ok(p) => return Ok(p),
            Err(e) => e,
        };
        if Self::fallback_disabled() || !is_recoverable_load_error(&err) {
            return Err(err);
        }
        #[cfg(feature = "ra-binary")]
        {
            warn!(
                "ra-inproc workspace load failed: {err:#}. \
                 Falling back to `rust-analyzer scip`. \
                 Set SKIPPER_RA_INPROC_NO_FALLBACK=1 to surface the original error."
            );
            // Drop any half-built warm state so the next sync doesn't try to
            // reuse a partially-populated host.
            *self.state.lock().expect("ra-inproc state mutex poisoned") = None;
            return self.fallback.index(workspace, out_dir).await;
        }
        #[cfg(not(feature = "ra-binary"))]
        {
            let _ = (workspace, out_dir);
            Err(err)
        }
    }
}

fn index_blocking(
    state: &Arc<Mutex<Option<InprocState>>>,
    cold_loads: &AtomicU64,
    workspace: &Path,
    out_dir: &Path,
) -> Result<PathBuf> {
    // Drop any stale state before loading so peak memory stays at ~1
    // InprocState rather than 2.
    *state.lock().expect("ra-inproc state mutex poisoned") = None;
    let (new_state, scip_path) = cold_load(cold_loads, workspace, out_dir)?;
    *state.lock().expect("ra-inproc state mutex poisoned") = Some(new_state);
    Ok(scip_path)
}

/// Cold-load the workspace and emit a fresh SCIP. Pure: no lock interaction —
/// callers install the returned `InprocState` themselves. Bumps `cold_loads`
/// so tests can confirm a warm sync didn't fall back.
fn cold_load(
    cold_loads: &AtomicU64,
    workspace: &Path,
    out_dir: &Path,
) -> Result<(InprocState, PathBuf)> {
    cold_loads.fetch_add(1, Ordering::Relaxed);
    info!("ra-inproc: loading workspace at {}", workspace.display());
    let start = std::time::Instant::now();

    let abs_workspace = workspace
        .canonicalize()
        .with_context(|| format!("canonicalize {}", workspace.display()))?;
    let root = AbsPathBuf::assert_utf8(abs_workspace).normalize();

    // CargoConfig defaults skip sysroot discovery and `#[cfg(test)]` code,
    // which leaves a lot of edges on the table compared to what
    // `rust-analyzer scip` emits via its own config. Explicitly opt into the
    // ones the binary indexer enables.
    //
    // `SKIPPER_CARGO_FEATURES` selects which crate features rust-analyzer
    // resolves against (otherwise feature-gated modules are invisible to
    // the indexer). Format mirrors cargo's: `all` for `--all-features`,
    // or a comma-separated list (optionally prefixed with `!default,` to
    // disable default features). Unset = cargo's defaults.
    let cargo_config = project_model::CargoConfig {
        all_targets: true,
        set_test: true,
        sysroot: Some(project_model::RustLibSource::Discover),
        features: parse_features_env(),
        ..Default::default()
    };
    let num_worker_threads = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4);
    let load_cargo_config = load_cargo::LoadCargoConfig {
        load_out_dirs_from_check: true,
        with_proc_macro_server: load_cargo::ProcMacroServerChoice::Sysroot,
        prefill_caches: true,
        num_worker_threads,
        // 0 disables proc-macro expansion entirely. Setting to 1 matches
        // load-cargo's own integration tests (`crates/load-cargo/src/lib.rs`)
        // and is required to get derive macros (and thus most edges from
        // serde-style codebases) emitted.
        proc_macro_processes: 1,
    };
    let no_progress = &|s: String| info!("ra-inproc loading: {s}");

    let (db, vfs, _proc_macro_server) = load_cargo::load_workspace_at(
        root.as_path().as_ref(),
        &cargo_config,
        &load_cargo_config,
        no_progress,
    )
    .map_err(|e| anyhow::Error::new(InprocLoadFailure(e.into())))?;
    info!("ra-inproc: workspace loaded in {:?}", start.elapsed());

    let host = AnalysisHost::with_database(db);
    let scip_path = emit_scip(&host, &vfs, &root, out_dir)?;

    Ok((
        InprocState {
            workspace: root,
            host,
            vfs,
        },
        scip_path,
    ))
}

/// Parses `SKIPPER_CARGO_FEATURES` into a `CargoFeatures` selection.
///
/// - Unset or empty → cargo's defaults (default features on, no extras).
/// - `"all"` → `CargoFeatures::All` (equivalent to `--all-features`).
/// - Comma-separated list → those features are activated. Including the
///   literal token `!default` disables the default feature set, matching
///   `cargo --no-default-features`.
fn parse_features_env() -> project_model::CargoFeatures {
    let raw = match std::env::var("SKIPPER_CARGO_FEATURES") {
        Ok(s) => s,
        Err(_) => return project_model::CargoFeatures::default(),
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return project_model::CargoFeatures::default();
    }
    if trimmed.eq_ignore_ascii_case("all") {
        return project_model::CargoFeatures::All;
    }
    let mut features = Vec::new();
    let mut no_default_features = false;
    for token in trimmed.split(',').map(str::trim).filter(|t| !t.is_empty()) {
        if token == "!default" {
            no_default_features = true;
        } else {
            features.push(token.to_owned());
        }
    }
    project_model::CargoFeatures::Selected {
        features,
        no_default_features,
    }
}

fn incremental_blocking(
    state: &Arc<Mutex<Option<InprocState>>>,
    cold_loads: &AtomicU64,
    workspace: &Path,
    changed: &[PathBuf],
    out_dir: &Path,
) -> Result<PathBuf> {
    let abs_workspace = workspace
        .canonicalize()
        .with_context(|| format!("canonicalize {}", workspace.display()))?;
    let root = AbsPathBuf::assert_utf8(abs_workspace).normalize();

    // Crate-graph changes are out of scope: fall through to cold load so
    // load_workspace_at rebuilds the crate graph and source roots. Filter
    // out Cargo.toml/Cargo.lock under vendored deps, target/, .git/, etc. —
    // those don't affect the workspace's crate graph.
    let crate_graph_changed = changed
        .iter()
        .any(|p| is_workspace_manifest_change(workspace, p));

    let mut guard = state.lock().expect("ra-inproc state mutex poisoned");

    // Decide cold-fall-through vs warm sync under a single lock acquisition.
    //
    // New-file detection note: `Vfs::set_file_contents` auto-allocates a
    // FileId for any unseen path, but the source-root partition is baked in
    // at `load_workspace_at` time and isn't re-derived on incremental sync.
    // A new .rs file that creates a fresh crate (or otherwise lives outside
    // any existing source root) would become a FileId nobody owns — its
    // contents are visible via FileText but no crate or module references
    // it, so it has zero semantic effect. `Vfs::file_id` returns None for
    // such paths, so we cold-fall-through to let `load_workspace_at` rebuild
    // the partition with the new file in place.
    let cold_reason: Option<String> = if crate_graph_changed {
        Some("crate-graph change detected".to_string())
    } else {
        match guard.as_ref() {
            None => Some("no warm state for this workspace".to_string()),
            Some(s) if s.workspace != root => Some("workspace mismatch".to_string()),
            Some(s) => any_new_file(&s.vfs, workspace, changed)
                .map(|f| format!("new file detected ({f})")),
        }
    };

    if let Some(reason) = cold_reason {
        info!("ra-inproc: {reason}; cold-loading workspace");
        // Free the existing state before loading so peak memory stays at
        // ~1 InprocState rather than 2.
        *guard = None;
        drop(guard);
        let (new_state, scip_path) = cold_load(cold_loads, workspace, out_dir)?;
        *state.lock().expect("ra-inproc state mutex poisoned") = Some(new_state);
        return Ok(scip_path);
    }

    // `cold_reason == None` implies `guard` is `Some(_)` with a matching
    // workspace — fall through to the warm sync without an `expect`.
    let Some(st) = guard.as_mut() else {
        unreachable!("cold_reason==None implies state is populated");
    };

    let start = std::time::Instant::now();
    let mut change = ChangeWithProcMacros::default();

    for path in changed {
        let Some((abs, vfs_path)) = resolve_changed_path(workspace, path) else {
            warn!(
                "ra-inproc: skipping unresolvable changed path: {}",
                path.display()
            );
            continue;
        };

        match std::fs::read(&abs) {
            Ok(bytes) => {
                st.vfs.set_file_contents(vfs_path, Some(bytes));
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                st.vfs.set_file_contents(vfs_path, None);
            }
            Err(e) => return Err(anyhow!("read {}: {e}", abs.display())),
        }
    }

    let mut applied_any = false;
    for (_, file) in st.vfs.take_changes() {
        match file.change {
            vfs::Change::Create(v, _) | vfs::Change::Modify(v, _) => match String::from_utf8(v) {
                Ok(text) => {
                    change.change_file(file.file_id, Some(text));
                    applied_any = true;
                }
                Err(_) => warn!(
                    "ra-inproc: non-utf8 contents for file_id {:?}, skipping",
                    file.file_id
                ),
            },
            vfs::Change::Delete => {
                change.change_file(file.file_id, None);
                applied_any = true;
            }
        }
    }

    if !applied_any {
        // No vfs changes after canonicalization: the watcher fired but
        // nothing rust-analyzer cares about actually moved. Re-emitting
        // would just rewrite the prior SCIP byte-for-byte.
        info!(
            "ra-inproc: warm incremental sync no-op ({} files) in {:?}",
            changed.len(),
            start.elapsed()
        );
        return Ok(out_dir.join("index.scip"));
    }
    st.host.apply_change(change);
    // emit_scip runs under the state lock. No public caller takes this lock
    // for *reads* today — the MCP server queries `skipper_store::Store`
    // exclusively and never touches `InprocState`, so the only thing this
    // lock serializes is back-to-back watcher reindexes (which we want
    // serialized anyway). If we ever add a live-analysis read path through
    // `RustAnalyzerInprocIndexer`, drop the lock here by capturing an
    // `AnalysisHost::analysis()` snapshot + cloning the Vfs/root first, then
    // running emit_scip on the snapshot.
    let scip_path = emit_scip(&st.host, &st.vfs, &st.workspace, out_dir)?;
    info!(
        "ra-inproc: warm incremental sync ({} files) in {:?}",
        changed.len(),
        start.elapsed()
    );
    Ok(scip_path)
}

/// Walks `changed` paths looking for one that's brand new to the Vfs.
///
/// "New" means: the file exists on disk *and* `Vfs::file_id` returns None
/// for its canonicalized path — so no warm-state FileId is associated
/// with it. We cold-fall-through in that case because the source-root
/// partition (set during `load_workspace_at`) won't include the auto-
/// allocated FileId, leaving the file semantically invisible despite the
/// VFS having its contents.
///
/// Returns `Some(reason)` for the first new file found (used in log
/// output) or `None` when every changed file is either already known to
/// the Vfs or absent from disk (a pure deletion, which uses an existing
/// FileId).
fn any_new_file(vfs: &Vfs, workspace: &Path, changed: &[PathBuf]) -> Option<String> {
    for path in changed {
        // canonicalize fails on non-existent paths — treat them as deletions
        // (which use an existing FileId via set_file_contents(None)).
        if !path_exists(workspace, path) {
            continue;
        }
        let Some((_, vfs_path)) = resolve_changed_path(workspace, path) else {
            continue;
        };
        if vfs.file_id(&vfs_path).is_none() {
            return Some(format!("{}", path.display()));
        }
    }
    None
}

/// Returns true if the changed path is a Cargo.toml/Cargo.lock that belongs
/// to the workspace's own crate graph (i.e. not under a tree we know never
/// contributes member manifests: `target/`, `vendor/`, `node_modules/`,
/// `.git/`, `.cargo/`). Paths outside `workspace` are treated conservatively
/// as significant; the worst case is an unnecessary cold reload.
fn is_workspace_manifest_change(workspace: &Path, p: &Path) -> bool {
    let Some(name) = p.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    if name != "Cargo.toml" && name != "Cargo.lock" {
        return false;
    }
    let abs = if p.is_absolute() {
        p.to_path_buf()
    } else {
        workspace.join(p)
    };
    let Ok(rel) = abs.strip_prefix(workspace) else {
        return true;
    };
    for comp in rel.components() {
        let Some(s) = comp.as_os_str().to_str() else {
            continue;
        };
        if matches!(
            s,
            "target" | "vendor" | "node_modules" | ".git" | ".cargo"
        ) {
            return false;
        }
    }
    true
}

fn path_exists(workspace: &Path, path: &Path) -> bool {
    let raw = if path.is_absolute() {
        path.to_path_buf()
    } else {
        workspace.join(path)
    };
    raw.exists()
}

/// Resolve a changed path to (absolute_path, VfsPath). For deletions
/// (`canonicalize` fails on the file itself) we canonicalize the parent
/// directory and append the filename, which produces a VfsPath that matches
/// the canonical path Vfs holds — so `set_file_contents(_, None)` actually
/// finds the existing FileId instead of allocating a new one.
fn resolve_changed_path(workspace: &Path, path: &Path) -> Option<(PathBuf, VfsPath)> {
    let raw_abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        workspace.join(path)
    };
    let canonical = if let Ok(abs) = raw_abs.canonicalize() {
        abs
    } else {
        let parent = raw_abs.parent()?.canonicalize().ok()?;
        let name = raw_abs.file_name()?;
        parent.join(name)
    };
    let abs_utf8 = canonical
        .to_str()
        .and_then(|s| AbsPathBuf::try_from(s).ok())
        .map(|p| p.normalize())?;
    let vfs_path = VfsPath::from(abs_utf8);
    Some((canonical, vfs_path))
}

fn emit_scip(host: &AnalysisHost, vfs: &Vfs, root: &AbsPathBuf, out_dir: &Path) -> Result<PathBuf> {
    let db = host.raw_database();
    let analysis = host.analysis();

    let vendored_libs_config = VendoredLibrariesConfig::Included {
        workspace_root: &root.clone().into(),
    };
    let si = StaticIndex::compute(&analysis, vendored_libs_config);

    let metadata = scip_types::Metadata {
        version: scip_types::ProtocolVersion::UnspecifiedProtocolVersion.into(),
        tool_info: Some(scip_types::ToolInfo {
            name: "skipper-ra-inproc".to_owned(),
            version: env!("CARGO_PKG_VERSION").to_owned(),
            arguments: vec![],
            special_fields: Default::default(),
        })
        .into(),
        project_root: format!("file://{root}"),
        text_document_encoding: scip_types::TextEncoding::UTF8.into(),
        special_fields: Default::default(),
    };

    let mut documents = Vec::new();
    let mut token_ids_referenced: FxHashSet<TokenId> = FxHashSet::default();
    let mut token_ids_emitted: FxHashSet<TokenId> = FxHashSet::default();
    let mut file_ids_emitted: FxHashSet<FileId> = FxHashSet::default();
    let mut nonlocal_symbols_emitted: FxHashSet<String> = FxHashSet::default();
    let mut symbol_generator = SymbolGenerator::default();

    for StaticIndexedFile {
        file_id, tokens, ..
    } in si.files
    {
        symbol_generator.clear_document_local_state();

        let Some(relative_path) = get_relative_filepath(vfs, root, file_id) else {
            continue;
        };
        let line_index = ide_db::line_index(db, file_id);

        let mut occurrences = Vec::new();
        let mut symbols = Vec::new();

        for (text_range, id) in tokens.into_iter() {
            let token = si.tokens.get(id).unwrap();

            let Some(ts) = symbol_generator.token_symbols(id, token) else {
                continue;
            };

            let is_defined_in_this_document = match token.definition {
                Some(def) => def.file_id == file_id,
                _ => false,
            };
            if is_defined_in_this_document {
                if token_ids_emitted.insert(id) {
                    let is_local = scip::symbol::is_local_symbol(&ts.symbol);
                    let already_seen =
                        !is_local && !nonlocal_symbols_emitted.insert(ts.symbol.clone());
                    let should_emit = if already_seen {
                        if ts.is_inherent_impl {
                            false
                        } else {
                            warn!(
                                "ra-inproc: duplicate scip symbol {} at {relative_path}",
                                ts.symbol
                            );
                            true
                        }
                    } else {
                        true
                    };
                    if should_emit {
                        symbols.push(compute_symbol_info(
                            ts.symbol.clone(),
                            ts.enclosing_symbol.clone(),
                            token,
                        ));
                    }
                }
            } else {
                token_ids_referenced.insert(id);
            }

            let is_definition = match token.definition {
                Some(def) => def.file_id == file_id && def.range == text_range,
                _ => false,
            };

            let mut symbol_roles: i32 = 0;
            if is_definition {
                symbol_roles |= scip_types::SymbolRole::Definition as i32;
            }

            let enclosing_range = match token.definition_body {
                Some(def_body) if def_body.file_id == file_id => {
                    text_range_to_scip_range(line_index, def_body.range)
                }
                _ => Vec::new(),
            };

            occurrences.push(scip_types::Occurrence {
                range: text_range_to_scip_range(line_index, text_range),
                symbol: ts.symbol.clone(),
                symbol_roles,
                override_documentation: Vec::new(),
                syntax_kind: Default::default(),
                diagnostics: Vec::new(),
                special_fields: Default::default(),
                enclosing_range,
            });
        }

        if occurrences.is_empty() {
            continue;
        }

        let position_encoding =
            scip_types::PositionEncoding::UTF8CodeUnitOffsetFromLineStart.into();
        documents.push(scip_types::Document {
            relative_path,
            language: "rust".to_owned(),
            occurrences,
            symbols,
            text: String::new(),
            position_encoding,
            special_fields: Default::default(),
        });
        if !file_ids_emitted.insert(file_id) {
            anyhow::bail!("invariant violation: SCIP document emitted for the same file twice");
        }
    }

    // External symbols: referenced but not defined in any emitted document.
    let mut external_symbols = Vec::new();
    for id in token_ids_referenced.difference(&token_ids_emitted) {
        let id = *id;
        let token = si.tokens.get(id).unwrap();
        let Some(definition) = token.definition else {
            continue;
        };
        let def_file_id = definition.file_id;
        if file_ids_emitted.contains(&def_file_id) {
            continue;
        }
        if get_relative_filepath(vfs, root, def_file_id).is_none() {
            continue;
        }
        let Some(ts) = symbol_generator.token_symbols(id, token) else {
            continue;
        };
        external_symbols.push(compute_symbol_info(
            ts.symbol.clone(),
            ts.enclosing_symbol.clone(),
            token,
        ));
    }

    let index = scip_types::Index {
        metadata: Some(metadata).into(),
        documents,
        external_symbols,
        special_fields: Default::default(),
    };

    let out_path = out_dir.join("index.scip");
    scip::write_message_to_file(&out_path, index)
        .map_err(|err| anyhow!("failed to write SCIP to {}: {err}", out_path.display()))?;
    info!("ra-inproc: SCIP index written to {}", out_path.display());
    Ok(out_path)
}

// -------------------- lifted helpers from rust-analyzer cli/scip.rs --------------------

struct TokenSymbols {
    symbol: String,
    enclosing_symbol: Option<String>,
    is_inherent_impl: bool,
}

#[derive(Default)]
struct SymbolGenerator {
    token_to_symbols: FxHashMap<TokenId, Option<TokenSymbols>>,
    local_count: usize,
}

impl SymbolGenerator {
    fn clear_document_local_state(&mut self) {
        self.local_count = 0;
    }

    fn token_symbols(&mut self, id: TokenId, token: &TokenStaticData) -> Option<&TokenSymbols> {
        let mut local_count = self.local_count;
        let entry = self
            .token_to_symbols
            .entry(id)
            .or_insert_with(|| {
                Some(match token.moniker.as_ref()? {
                    MonikerResult::Moniker(moniker) => TokenSymbols {
                        symbol: scip::symbol::format_symbol(moniker_to_symbol(moniker)),
                        enclosing_symbol: None,
                        // inherent impls are represented as impl#[SelfType]
                        is_inherent_impl: matches!(
                            &moniker.identifier.description[..],
                            [.., descriptor, _]
                                if descriptor.desc == MonikerDescriptorKind::Type
                                    && descriptor.name == "impl"
                        ),
                    },
                    MonikerResult::Local { enclosing_moniker } => {
                        let local_symbol = scip::types::Symbol::new_local(local_count);
                        local_count += 1;
                        TokenSymbols {
                            symbol: scip::symbol::format_symbol(local_symbol),
                            enclosing_symbol: enclosing_moniker
                                .as_ref()
                                .map(moniker_to_symbol)
                                .map(scip::symbol::format_symbol),
                            is_inherent_impl: false,
                        }
                    }
                })
            });
        self.local_count = local_count;
        entry.as_ref()
    }
}

fn moniker_to_symbol(moniker: &Moniker) -> scip_types::Symbol {
    scip_types::Symbol {
        scheme: "rust-analyzer".into(),
        package: Some(scip_types::Package {
            manager: "cargo".to_owned(),
            name: moniker.package_information.name.clone(),
            version: moniker
                .package_information
                .version
                .clone()
                .unwrap_or_else(|| ".".to_owned()),
            special_fields: Default::default(),
        })
        .into(),
        descriptors: moniker_descriptors(&moniker.identifier),
        special_fields: Default::default(),
    }
}

fn moniker_descriptors(identifier: &MonikerIdentifier) -> Vec<scip_types::Descriptor> {
    use scip_types::descriptor::Suffix::*;
    identifier
        .description
        .iter()
        .map(|desc| {
            new_descriptor_str(
                &desc.name,
                match desc.desc {
                    MonikerDescriptorKind::Namespace => Namespace,
                    MonikerDescriptorKind::Type => Type,
                    MonikerDescriptorKind::Term => Term,
                    MonikerDescriptorKind::Method => Method,
                    MonikerDescriptorKind::TypeParameter => TypeParameter,
                    MonikerDescriptorKind::Parameter => Parameter,
                    MonikerDescriptorKind::Macro => Macro,
                    MonikerDescriptorKind::Meta => Meta,
                },
            )
        })
        .collect()
}

fn new_descriptor_str(
    name: &str,
    suffix: scip_types::descriptor::Suffix,
) -> scip_types::Descriptor {
    scip_types::Descriptor {
        name: name.to_owned(),
        disambiguator: "".to_owned(),
        suffix: suffix.into(),
        special_fields: Default::default(),
    }
}

fn compute_symbol_info(
    symbol: String,
    enclosing_symbol: Option<String>,
    token: &TokenStaticData,
) -> SymbolInformation {
    let documentation = match &token.documentation {
        Some(doc) => vec![doc.as_str().to_owned()],
        None => vec![],
    };
    let position_encoding = scip_types::PositionEncoding::UTF8CodeUnitOffsetFromLineStart.into();
    let signature_documentation = token.signature.clone().map(|text| scip_types::Document {
        relative_path: "".to_owned(),
        language: "rust".to_owned(),
        text,
        position_encoding,
        ..Default::default()
    });
    scip_types::SymbolInformation {
        symbol,
        documentation,
        relationships: Vec::new(),
        special_fields: Default::default(),
        kind: symbol_kind(token.kind).into(),
        display_name: token.display_name.clone().unwrap_or_default(),
        signature_documentation: signature_documentation.into(),
        enclosing_symbol: enclosing_symbol.unwrap_or_default(),
    }
}

fn symbol_kind(kind: SymbolInformationKind) -> scip_types::symbol_information::Kind {
    use scip_types::symbol_information::Kind as ScipKind;
    match kind {
        SymbolInformationKind::AssociatedType => ScipKind::AssociatedType,
        SymbolInformationKind::Attribute => ScipKind::Attribute,
        SymbolInformationKind::Constant => ScipKind::Constant,
        SymbolInformationKind::Enum => ScipKind::Enum,
        SymbolInformationKind::EnumMember => ScipKind::EnumMember,
        SymbolInformationKind::Field => ScipKind::Field,
        SymbolInformationKind::Function => ScipKind::Function,
        SymbolInformationKind::Macro => ScipKind::Macro,
        SymbolInformationKind::Method => ScipKind::Method,
        SymbolInformationKind::Module => ScipKind::Module,
        SymbolInformationKind::Parameter => ScipKind::Parameter,
        SymbolInformationKind::SelfParameter => ScipKind::SelfParameter,
        SymbolInformationKind::StaticMethod => ScipKind::StaticMethod,
        SymbolInformationKind::StaticVariable => ScipKind::StaticVariable,
        SymbolInformationKind::Struct => ScipKind::Struct,
        SymbolInformationKind::Trait => ScipKind::Trait,
        SymbolInformationKind::TraitMethod => ScipKind::TraitMethod,
        SymbolInformationKind::Type => ScipKind::Type,
        SymbolInformationKind::TypeAlias => ScipKind::TypeAlias,
        SymbolInformationKind::TypeParameter => ScipKind::TypeParameter,
        SymbolInformationKind::Union => ScipKind::Union,
        SymbolInformationKind::Variable => ScipKind::Variable,
    }
}

fn text_range_to_scip_range(
    line_index: &ide_db::line_index::LineIndex,
    range: TextRange,
) -> Vec<i32> {
    let LineCol {
        line: start_line,
        col: start_col,
    } = line_index.line_col(range.start());
    let LineCol {
        line: end_line,
        col: end_col,
    } = line_index.line_col(range.end());

    if start_line == end_line {
        vec![start_line as i32, start_col as i32, end_col as i32]
    } else {
        vec![
            start_line as i32,
            start_col as i32,
            end_line as i32,
            end_col as i32,
        ]
    }
}

fn get_relative_filepath(vfs: &Vfs, root: &AbsPathBuf, file_id: FileId) -> Option<String> {
    Some(
        vfs.file_path(file_id)
            .as_path()?
            .strip_prefix(root)?
            .as_str()
            .to_owned(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn workspace_manifest_filter_basics() {
        let ws = Path::new("/repo");

        assert!(is_workspace_manifest_change(ws, Path::new("Cargo.toml")));
        assert!(is_workspace_manifest_change(
            ws,
            Path::new("/repo/crates/foo/Cargo.toml")
        ));
        assert!(is_workspace_manifest_change(ws, Path::new("Cargo.lock")));

        assert!(!is_workspace_manifest_change(
            ws,
            Path::new("/repo/target/debug/Cargo.toml")
        ));
        assert!(!is_workspace_manifest_change(
            ws,
            Path::new("/repo/vendor/serde/Cargo.toml")
        ));
        assert!(!is_workspace_manifest_change(
            ws,
            Path::new("/repo/.git/modules/foo/Cargo.toml")
        ));
        assert!(!is_workspace_manifest_change(
            ws,
            Path::new("/repo/crates/foo/src/lib.rs")
        ));
    }

    // Combined into one test because parse_features_env reads a process-wide
    // env var; cargo test runs unit tests in parallel by default, and separate
    // tests would race each other.
    #[test]
    fn parse_features_env_all_paths() {
        // SAFETY: parse_features_env is the only reader of this env var and
        // we serialize sequencing here within a single test thread.
        unsafe { std::env::remove_var("SKIPPER_CARGO_FEATURES") };
        match parse_features_env() {
            project_model::CargoFeatures::Selected {
                features,
                no_default_features,
            } => {
                assert!(features.is_empty());
                assert!(!no_default_features);
            }
            project_model::CargoFeatures::All => panic!("default should not be All"),
        }

        unsafe { std::env::set_var("SKIPPER_CARGO_FEATURES", "ALL") };
        assert!(matches!(
            parse_features_env(),
            project_model::CargoFeatures::All
        ));

        unsafe { std::env::set_var("SKIPPER_CARGO_FEATURES", "!default,foo,bar") };
        if let project_model::CargoFeatures::Selected {
            features,
            no_default_features,
        } = parse_features_env()
        {
            assert_eq!(features, vec!["foo".to_owned(), "bar".to_owned()]);
            assert!(no_default_features);
        } else {
            panic!("expected Selected");
        }
        unsafe { std::env::remove_var("SKIPPER_CARGO_FEATURES") };
    }

    #[test]
    fn is_recoverable_load_error_detects_marker() {
        let raw: anyhow::Error = anyhow!("disk full");
        assert!(!is_recoverable_load_error(&raw));

        let tagged = anyhow::Error::new(InprocLoadFailure(
            std::io::Error::other("toolchain mismatch").into(),
        ));
        assert!(is_recoverable_load_error(&tagged));
    }
}
