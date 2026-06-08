use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use crate::Indexer;
use tracing::info;

pub struct RustAnalyzerBinaryIndexer;

#[async_trait]
impl Indexer for RustAnalyzerBinaryIndexer {
    fn name(&self) -> &'static str {
        "rust-analyzer/binary"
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
        check_rust_analyzer()?;

        info!("running rust-analyzer scip in {}", workspace.display());

        let output = tokio::process::Command::new("rust-analyzer")
            .args(["scip", "."])
            .current_dir(workspace)
            .output()
            .await
            .context("failed to spawn rust-analyzer")?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            bail!("rust-analyzer scip failed:\n{stderr}");
        }

        // rust-analyzer writes index.scip to the current directory (workspace)
        let src = workspace.join("index.scip");
        if !src.exists() {
            bail!(
                "rust-analyzer scip succeeded but {src} was not created",
                src = src.display()
            );
        }

        let dst = out_dir.join("index.scip");
        tokio::fs::rename(&src, &dst).await.with_context(|| {
            format!(
                "failed to move {src} to {dst}",
                src = src.display(),
                dst = dst.display()
            )
        })?;

        info!("SCIP index written to {}", dst.display());
        Ok(dst)
    }
}

fn check_rust_analyzer() -> Result<()> {
    std::process::Command::new("rust-analyzer")
        .arg("--version")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map_err(|_| {
            anyhow::anyhow!(
                "rust-analyzer not found on PATH\n\
             Install it with: rustup component add rust-analyzer"
            )
        })?;
    Ok(())
}
