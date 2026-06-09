use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use tracing::info;

use crate::Indexer;

/// Indexes TypeScript/JavaScript workspaces by shelling out to Sourcegraph's
/// `scip-typescript` (<https://github.com/sourcegraph/scip-typescript>).
/// Mirrors the scip-python indexer: run the tool with `--output` pointed
/// straight at `out_dir`, so nothing is dropped in the user's source tree.
///
/// `scip-typescript` must be on PATH (`npm install -g
/// @sourcegraph/scip-typescript`) and requires Node 16+. Dependency symbols
/// resolve best when the project's `node_modules` is installed; without it the
/// project's own symbols still index, but imports of third-party packages stay
/// unresolved.
pub struct ScipTypescriptIndexer;

#[async_trait]
impl Indexer for ScipTypescriptIndexer {
    fn name(&self) -> &'static str {
        "scip-typescript"
    }

    fn detect(&self, workspace: &Path) -> bool {
        ["tsconfig.json", "jsconfig.json", "package.json"]
            .iter()
            .any(|m| workspace.join(m).is_file())
    }

    fn extensions(&self) -> &'static [&'static str] {
        &["ts", "tsx", "mts", "cts", "js", "jsx", "mjs", "cjs"]
    }

    // emits_rust_impl_descriptors() stays false (the default): scip-typescript
    // emits standard SCIP `is_implementation` relationships, which ingest reads
    // directly — no rust-analyzer-style `impl#[X][T]` synthesis needed.

    async fn index(&self, workspace: &Path, out_dir: &Path) -> Result<PathBuf> {
        check_scip_typescript().await?;

        // Absolute so scip-typescript resolves it independently of its cwd
        // (which we set to the workspace below); also keeps the SCIP out of the
        // source tree.
        let dst = std::path::absolute(out_dir.join("index.scip"))
            .unwrap_or_else(|_| out_dir.join("index.scip"));

        let mut cmd = tokio::process::Command::new("scip-typescript");
        // Point scip-typescript at the workspace via `--cwd` rather than our
        // own process cwd. Setting the process cwd into a JS project trips
        // version managers (e.g. volta) that do directory-based node
        // resolution; `--cwd` keeps our cwd neutral while still indexing the
        // target.
        cmd.arg("index").arg("--cwd").arg(workspace).arg("--output").arg(&dst);
        // A JS-only project (no tsconfig.json) needs an inferred config.
        if !workspace.join("tsconfig.json").is_file() {
            cmd.arg("--infer-tsconfig");
        }
        // Monorepo workspaces — only with a *definitive* signal. A bare
        // yarn.lock/pnpm-lock.yaml routinely accompanies a single package;
        // passing the workspace flags then makes scip-typescript shell out to
        // `yarn workspaces info` (or the pnpm equivalent), which errors on a
        // non-workspace repo. pnpm-workspace.yaml is the canonical pnpm marker;
        // for yarn, require both a yarn.lock and an actual `workspaces` field.
        // npm-7+ workspaces (package-lock.json + a `workspaces` field, no
        // yarn.lock) are indexed as a single package — scip-typescript has no
        // --npm-workspaces flag to drive.
        if workspace.join("pnpm-workspace.yaml").is_file() {
            cmd.arg("--pnpm-workspaces");
        } else if workspace.join("yarn.lock").is_file() && declares_workspaces(workspace) {
            cmd.arg("--yarn-workspaces");
        }

        info!("running scip-typescript index in {}", workspace.display());
        let output = cmd
            .output()
            .await
            .context("failed to spawn scip-typescript")?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            bail!("scip-typescript index failed:\n{stderr}");
        }

        if !dst.exists() {
            bail!(
                "scip-typescript index succeeded but {dst} was not created",
                dst = dst.display()
            );
        }

        info!("SCIP index written to {}", dst.display());
        Ok(dst)
    }
}

/// Whether `package.json` declares a `workspaces` field (array, or the
/// `{ "packages": [...] }` object form) — the marker that the repo is an
/// npm/yarn workspaces monorepo rather than a single package that merely has a
/// lockfile.
fn declares_workspaces(workspace: &Path) -> bool {
    std::fs::read_to_string(workspace.join("package.json"))
        .ok()
        .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
        .is_some_and(|v| v.get("workspaces").is_some())
}

async fn check_scip_typescript() -> Result<()> {
    tokio::process::Command::new("scip-typescript")
        .arg("--version")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .await
        .map_err(|_| {
            anyhow::anyhow!(
                "scip-typescript not found on PATH\n\
                 Install it with: npm install -g @sourcegraph/scip-typescript\n\
                 (requires Node 16+)"
            )
        })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_typescript_markers() {
        let dir = tempfile::tempdir().unwrap();
        let idx = ScipTypescriptIndexer;
        assert!(!idx.detect(dir.path()));
        std::fs::write(dir.path().join("tsconfig.json"), "{}").unwrap();
        assert!(idx.detect(dir.path()));
    }

    #[test]
    fn detects_javascript_via_package_json() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("package.json"), "{}").unwrap();
        assert!(ScipTypescriptIndexer.detect(dir.path()));
    }

    #[test]
    fn ignores_dir_with_no_js_signal() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("Cargo.toml"), "").unwrap();
        assert!(!ScipTypescriptIndexer.detect(dir.path()));
    }

    #[test]
    fn workspaces_detected_only_with_workspaces_field() {
        let dir = tempfile::tempdir().unwrap();
        // A lockfile alone (single package) is not a workspaces monorepo.
        std::fs::write(dir.path().join("package.json"), r#"{"name":"x"}"#).unwrap();
        assert!(!declares_workspaces(dir.path()));
        // An explicit workspaces field is.
        std::fs::write(
            dir.path().join("package.json"),
            r#"{"name":"x","workspaces":["packages/*"]}"#,
        )
        .unwrap();
        assert!(declares_workspaces(dir.path()));
    }
}
