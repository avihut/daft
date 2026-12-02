//! Core logic for the `git-worktree-carry` command.
//!
//! Transfers uncommitted changes from the current worktree to one or more
//! target worktrees: they are applied first, and cleared from the source last.

use crate::core::ProgressSink;
use crate::git::GitCommand;
use crate::git::snapshot::{Changes, Snapshot, same_dir};
use crate::utils::{change_directory, get_current_directory};
use anyhow::Result;
use std::path::{Path, PathBuf};

/// Input parameters for the carry operation.
pub struct CarryParams {
    /// Target worktrees by directory name or branch name.
    pub targets: Vec<String>,
    /// If true, copy changes instead of moving them.
    pub copy: bool,
}

/// A successfully resolved carry target.
pub struct CarryTarget {
    /// Display name (relative to project root).
    pub name: String,
    /// Absolute path to the worktree.
    pub path: PathBuf,
}

/// A target that failed during carry.
pub struct CarryFailure {
    /// Display name of the target.
    pub name: String,
    /// Error description.
    pub error: String,
}

/// Result of a carry operation.
#[derive(Default)]
pub struct CarryResult {
    /// Targets where changes were successfully applied.
    pub successes: Vec<CarryTarget>,
    /// Targets that failed.
    pub failures: Vec<CarryFailure>,
    /// Whether copy mode was used (explicit --copy or multiple targets).
    pub copy_mode: bool,
    /// Path to cd into after the operation.
    pub cd_target: PathBuf,
    /// Why a move left the changes in the source too.
    pub not_cleared: Option<String>,
    /// What could not be carried along with the rest, in words.
    pub left_behind: Option<String>,
    /// True if there are changes, but none git can save.
    pub nothing_to_carry: bool,
    /// True if there were no changes to carry.
    pub no_changes: bool,
    /// True if no valid targets remained after resolution.
    pub no_valid_targets: bool,
    /// Errors from target resolution (before any changes were made).
    pub resolution_errors: Vec<String>,
}

impl CarryResult {
    /// Whether something that was asked for did not happen.
    pub fn failed(&self) -> bool {
        !self.failures.is_empty()
            || !self.resolution_errors.is_empty()
            || self.not_cleared.is_some()
            || self.nothing_to_carry
    }
}

/// Execute the carry operation.
///
/// Snapshots uncommitted changes from the current worktree and applies them
/// to the specified targets. Returns a structured result describing what
/// happened, without performing any output.
pub fn execute(
    params: &CarryParams,
    git: &GitCommand,
    project_root: &Path,
    progress: &mut dyn ProgressSink,
) -> Result<CarryResult> {
    let source_worktree = git.get_current_worktree_path()?;

    // Check for uncommitted changes
    if !git.has_uncommitted_changes()? {
        return Ok(CarryResult {
            cd_target: source_worktree,
            no_changes: true,
            ..Default::default()
        });
    }

    // Resolve all targets upfront (fail fast if any are invalid)
    let mut resolved_targets: Vec<CarryTarget> = Vec::new();
    let mut resolution_errors: Vec<String> = Vec::new();

    for target in &params.targets {
        match git.resolve_worktree_path(target, project_root) {
            Ok(path) => {
                if same_dir(&path, &source_worktree) {
                    progress
                        .on_warning(&format!("Skipping '{}': already in this worktree", target));
                    continue;
                }
                let name = path
                    .strip_prefix(project_root)
                    .ok()
                    .and_then(|p| p.to_str())
                    .unwrap_or("unknown")
                    .to_string();
                resolved_targets.push(CarryTarget { name, path });
            }
            Err(e) => {
                resolution_errors.push(format!("'{}': {}", target, e));
            }
        }
    }

    // If there are resolution errors, bail before making changes
    if !resolution_errors.is_empty() {
        return Ok(CarryResult {
            cd_target: source_worktree,
            resolution_errors,
            ..Default::default()
        });
    }

    // If no valid targets remain, exit
    if resolved_targets.is_empty() {
        return Ok(CarryResult {
            cd_target: source_worktree,
            no_valid_targets: true,
            ..Default::default()
        });
    }

    // Determine copy mode: explicit --copy flag OR multiple targets
    let copy_mode = params.copy || resolved_targets.len() > 1;

    // Snapshot the changes; the source keeps them
    let snapshot = match Snapshot::take(&source_worktree, &get_current_directory()?)? {
        Changes::Taken(snapshot) => snapshot,
        none => {
            return Ok(CarryResult {
                cd_target: source_worktree,
                nothing_to_carry: matches!(none, Changes::Unsaveable),
                no_changes: matches!(none, Changes::None),
                ..Default::default()
            });
        }
    };

    // Apply to each target
    let mut successes: Vec<CarryTarget> = Vec::new();
    let mut failures: Vec<CarryFailure> = Vec::new();
    let mut not_cleared = None;

    for target in resolved_targets {
        progress.on_step(&format!("Applying changes to '{}'...", target.name));
        // Move mode clears the source, once the target has the changes
        let applied = match copy_mode {
            true => snapshot.copy_to(&target.path).map(|()| None),
            false => snapshot.move_to(&target.path).map(super::why_not_cleared),
        };
        match applied {
            Ok(why) => {
                progress.on_debug(&format!("Changes applied to '{}'", target.name));
                successes.push(target);
                not_cleared = why;
            }
            Err(e) => failures.push(CarryFailure {
                name: target.name,
                error: format!("Failed to apply changes: {e:#}"),
            }),
        }
    }

    let left_behind = match successes.is_empty() {
        true => None,
        false => super::left_behind(&snapshot),
    };

    // Change to the last successful target, or stay in source
    let last_target_path = successes
        .last()
        .map(|t| t.path.clone())
        .unwrap_or(source_worktree);
    // No error from here on: it would hide what happened
    let cd_target = change_directory(&last_target_path)
        .and_then(|()| get_current_directory())
        .unwrap_or(last_target_path);

    Ok(CarryResult {
        successes,
        failures,
        copy_mode,
        cd_target,
        not_cleared,
        left_behind,
        ..Default::default()
    })
}
