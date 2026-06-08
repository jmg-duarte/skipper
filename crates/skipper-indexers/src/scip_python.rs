use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use tracing::info;

use crate::Indexer;

/// Fixed `--project-version` we hand scip-python. SCIP symbols embed the
/// project version, and scip-python's auto-detection is fragile: projects with
/// a statically-declared version get it, but those with dynamic versioning
/// (setuptools-scm, `__version__` read at runtime, …) fall back to the *git
/// commit hash*. That makes the symbol namespace change on every commit even
/// when the code is unchanged, and bakes a 40-char SHA into every symbol.
/// skipper treats the version as an opaque namespace token (it never compares
/// versions), so pinning it to a constant keeps symbols stable and readable.
const PROJECT_VERSION: &str = "0.0.0";

/// Indexes Python workspaces by shelling out to Sourcegraph's `scip-python`
/// (<https://github.com/sourcegraph/scip-python>). Mirrors the binary
/// rust-analyzer indexer: run the tool in the workspace, then move the emitted
/// `index.scip` into `out_dir`.
///
/// `scip-python` must be on PATH (`npm install -g @sourcegraph/scip-python`),
/// requires Node 16+, and resolves dependency symbols against the active Python
/// environment — so the user's virtualenv should be activated before indexing.
pub struct ScipPythonIndexer;

#[async_trait]
impl Indexer for ScipPythonIndexer {
    fn name(&self) -> &'static str {
        "scip-python"
    }

    fn detect(&self, workspace: &Path) -> bool {
        const MARKERS: &[&str] = &[
            "pyproject.toml",
            "setup.py",
            "setup.cfg",
            "requirements.txt",
        ];
        if MARKERS.iter().any(|m| workspace.join(m).is_file()) {
            return true;
        }
        // Fall back to a top-level `.py` file for script-style projects that
        // carry no packaging metadata.
        has_top_level_py(workspace)
    }

    fn extensions(&self) -> &'static [&'static str] {
        &["py", "pyi"]
    }

    async fn index(&self, workspace: &Path, out_dir: &Path) -> Result<PathBuf> {
        check_scip_python().await?;

        let project = project_name(workspace);
        // Write straight into out_dir via `--output`. Unlike rust-analyzer's
        // `scip` subcommand (which only emits to cwd), scip-python takes an
        // output path, so we avoid leaving a stray index.scip in the user's
        // source tree on an interrupt between write and move. The path is made
        // absolute because scip-python resolves a relative `--output` against
        // its cwd, which we set to the workspace below.
        let dst = std::path::absolute(out_dir.join("index.scip"))
            .unwrap_or_else(|_| out_dir.join("index.scip"));
        info!(
            project = %project,
            "running scip-python index in {}",
            workspace.display()
        );

        let output = tokio::process::Command::new("scip-python")
            .args([
                "index",
                ".",
                "--project-name",
                &project,
                "--project-version",
                PROJECT_VERSION,
                "--output",
            ])
            .arg(&dst)
            .current_dir(workspace)
            .output()
            .await
            .context("failed to spawn scip-python")?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            bail!("scip-python index failed:\n{stderr}");
        }

        if !dst.exists() {
            bail!(
                "scip-python index succeeded but {dst} was not created",
                dst = dst.display()
            );
        }

        info!("SCIP index written to {}", dst.display());
        Ok(dst)
    }
}

/// scip-python requires a `--project-name`; it namespaces the emitted symbols.
/// Derive it from the workspace directory name, falling back to a neutral
/// default for edge cases like `/`. `file_name()` works whether or not the
/// path is canonicalized.
fn project_name(workspace: &Path) -> String {
    workspace
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("project")
        .to_owned()
}

fn has_top_level_py(workspace: &Path) -> bool {
    let Ok(entries) = std::fs::read_dir(workspace) else {
        return false;
    };
    entries
        .flatten()
        .any(|e| e.path().extension().is_some_and(|ext| ext == "py"))
}

async fn check_scip_python() -> Result<()> {
    tokio::process::Command::new("scip-python")
        .arg("--version")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .await
        .map_err(|_| {
            anyhow::anyhow!(
                "scip-python not found on PATH\n\
                 Install it with: npm install -g @sourcegraph/scip-python\n\
                 (requires Node 16+; activate your virtualenv so dependency \
                 symbols resolve)"
            )
        })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_packaging_markers() {
        let dir = tempfile::tempdir().unwrap();
        let idx = ScipPythonIndexer;
        assert!(!idx.detect(dir.path()));
        std::fs::write(dir.path().join("pyproject.toml"), "").unwrap();
        assert!(idx.detect(dir.path()));
    }

    #[test]
    fn detects_top_level_py_without_metadata() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("main.py"), "print(1)\n").unwrap();
        assert!(ScipPythonIndexer.detect(dir.path()));
    }

    #[test]
    fn ignores_dir_with_no_python_signal() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("Cargo.toml"), "").unwrap();
        assert!(!ScipPythonIndexer.detect(dir.path()));
    }

    #[test]
    fn project_name_uses_dir_name() {
        assert_eq!(project_name(Path::new("/home/x/coolproj")), "coolproj");
    }
}
