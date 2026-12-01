use super::GitCommand;
use super::oxide;
use anyhow::{Context, Result};
use std::path::Path;
use std::process::Command;

impl GitCommand {
    /// Check if a specific worktree path has uncommitted or untracked changes.
    pub fn has_uncommitted_changes_in(&self, worktree_path: &Path) -> Result<bool> {
        let output = Command::new("git")
            .args(["status", "--porcelain"])
            .current_dir(worktree_path)
            .output()
            .context("Failed to execute git status command")?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            anyhow::bail!("Git status failed: {}", stderr);
        }

        let stdout =
            String::from_utf8(output.stdout).context("Failed to parse git status output")?;
        Ok(!stdout.trim().is_empty())
    }

    /// Check if working directory has uncommitted or untracked changes
    pub fn has_uncommitted_changes(&self) -> Result<bool> {
        let repo = self.gix_repo()?;
        // Capability check: standing in a bare repository (or inside a git
        // dir) there is no worktree for gix to diff, so the question falls
        // through to `git status`, which reports git's own error for that
        // state. The handle follows the cwd (#868), so this is the only way
        // a bare handle is seen here.
        if repo.workdir().is_some() {
            return oxide::has_uncommitted_changes(&repo);
        }
        let output = Command::new("git")
            .args(["status", "--porcelain"])
            .output()
            .context("Failed to execute git status command")?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            anyhow::bail!("Git status failed: {}", stderr);
        }

        let stdout =
            String::from_utf8(output.stdout).context("Failed to parse git status output")?;
        Ok(!stdout.trim().is_empty())
    }
}
