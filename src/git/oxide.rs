//! Gitoxide-based implementations of git operations.
//!
//! Each function is the in-process implementation behind a `GitCommand`
//! method — the only one since #883 removed the git-subprocess arm and its
//! opt-out setting (gitoxide had been the default since #733). The
//! operations with no gix implementation (clone, fetch, push, pull, rebase,
//! `worktree add`/`remove`, stash, config writes, …) stay subprocess calls
//! on `GitCommand`; they are not a backend, they are how the op is done.

use super::{BranchTracking, UpstreamRef};
use anyhow::{Context, Result};
use gix::Repository;
use gix::bstr::ByteSlice;
use gix::remote::Direction;
use std::path::PathBuf;

// --- Group 1: Repository Discovery & State ---

/// gitoxide equivalent of `git rev-parse --git-common-dir`
pub fn rev_parse_git_common_dir(repo: &Repository) -> Result<String> {
    let common_dir = repo.common_dir();
    common_dir
        .to_str()
        .map(|s| s.to_string())
        .context("Common dir path is not valid UTF-8")
}

/// gitoxide equivalent of `git rev-parse --git-dir` (success = inside a repo)
pub fn is_inside_git_repo() -> Result<bool> {
    let cwd = std::env::current_dir().context("Failed to get current working directory")?;
    Ok(gix::discover(&cwd).is_ok())
}

/// gitoxide equivalent of `git rev-parse --is-inside-work-tree`
///
/// Note: We check only `workdir().is_some()` rather than `!is_bare()` because
/// gitoxide reports `is_bare() == true` for linked worktrees of bare repos,
/// even though those worktrees have a valid working directory.
pub fn rev_parse_is_inside_work_tree(repo: &Repository) -> Result<bool> {
    Ok(repo.workdir().is_some())
}

/// gitoxide equivalent of `git rev-parse --is-bare-repository`
///
/// Note: We use `workdir().is_none()` instead of `is_bare()` because gitoxide
/// reports `is_bare() == true` for linked worktrees of bare repos, but git CLI
/// reports `false` since the worktree has a working directory.
pub fn rev_parse_is_bare_repository(repo: &Repository) -> Result<bool> {
    Ok(repo.workdir().is_none())
}

/// gitoxide equivalent of `git rev-parse --git-dir`
pub fn get_git_dir(repo: &Repository) -> Result<String> {
    let git_dir = repo.git_dir();
    git_dir
        .to_str()
        .map(|s| s.to_string())
        .context("Git dir path is not valid UTF-8")
}

/// gitoxide equivalent of `git rev-parse --show-toplevel`
pub fn get_current_worktree_path(repo: &Repository) -> Result<PathBuf> {
    repo.workdir()
        .map(|p| p.to_path_buf())
        .context("Not inside a worktree (bare repository)")
}

// --- Group 2: References & Branches ---

/// gitoxide equivalent of `git symbolic-ref --short HEAD`
///
/// Reads the name HEAD points at, not the reference it resolves to, so an
/// unborn branch (a fresh `git init` / `daft init`, before the first commit)
/// answers its name exactly as `git symbolic-ref --short HEAD` does. Only a
/// detached HEAD is an error — the same shape as git's "ref HEAD is not a
/// symbolic ref".
pub fn symbolic_ref_short_head(repo: &Repository) -> Result<String> {
    match repo.head_name().context("Failed to read HEAD")? {
        Some(name) => Ok(name.shorten().to_string()),
        None => anyhow::bail!("HEAD is detached"),
    }
}

/// gitoxide equivalent of `git show-ref --verify --quiet <ref_name>`
pub fn show_ref_exists(repo: &Repository, ref_name: &str) -> Result<bool> {
    Ok(repo.try_find_reference(ref_name)?.is_some())
}

/// Short names of every local branch — `refs/heads/*` with the prefix
/// removed — in ref order.
pub fn local_branch_names(repo: &Repository) -> Result<Vec<String>> {
    ref_names_under(repo, "refs/heads/")
}

/// Branch names on `remote` as the remote-tracking refs on disk record them
/// — `refs/remotes/<remote>/*` with the prefix removed — without the
/// remote's symbolic `HEAD`, which is a pointer at one of the others, not a
/// branch.
pub fn remote_branch_names(repo: &Repository, remote: &str) -> Result<Vec<String>> {
    Ok(ref_names_under(repo, &format!("refs/remotes/{remote}/"))?
        .into_iter()
        .filter(|name| name != "HEAD")
        .collect())
}

/// Every reference under `prefix` (which ends in `/`), named relative to it.
///
/// Typed where `git for-each-ref --format='%(refname:short)'` was text: the
/// callers only ever wanted the names, and the format mini-language the gix
/// arm used to emulate for them is gone with #884.
fn ref_names_under(repo: &Repository, prefix: &str) -> Result<Vec<String>> {
    debug_assert!(
        prefix.ends_with('/'),
        "ref prefix must end in '/', got {prefix:?}"
    );
    let platform = repo.references()?;
    let references = platform.prefixed(prefix)?;
    let mut names = Vec::new();
    for reference in references {
        let reference = reference.map_err(|e| anyhow::anyhow!("Failed to read reference: {e}"))?;
        let full = reference.name().as_bstr().to_string();
        if let Some(name) = full.strip_prefix(prefix) {
            names.push(name.to_string());
        }
    }
    Ok(names)
}

/// What every local branch's configuration says it tracks, and whether the
/// tracked ref is still here — see [`BranchTracking`].
///
/// Branches without a `branch.<name>.remote` entry are not listed. The
/// tracking ref is the one git itself resolves: the merge ref mapped through
/// the remote's fetch refspecs (`Repository::branch_remote_tracking_ref_name`),
/// or the merge ref itself for the local pseudo-remote `.`. A configuration
/// that maps to nothing — a URL remote, a narrow refspec that does not cover
/// the branch, a `refs/pull/*` upstream — has no tracking ref and is never
/// `gone`, exactly where `git branch -vv` shows no upstream at all. (The
/// `branch -vv` emulation this replaces hand-built `refs/remotes/<remote>/
/// <merge>` and called all three of those gone.)
pub fn branch_tracking(repo: &Repository) -> Result<Vec<BranchTracking>> {
    let platform = repo.references()?;
    let mut out = Vec::new();
    for reference in platform.prefixed("refs/heads/")? {
        let reference = reference.map_err(|e| anyhow::anyhow!("Failed to read reference: {e}"))?;
        let name = reference.name();
        let branch = name.shorten().to_string();
        let Some(remote) = repo.branch_remote_name(branch.as_str(), Direction::Fetch) else {
            continue;
        };
        let remote = remote.as_bstr().to_string();
        // `branch.<name>.merge` exactly as configured. gix's
        // `branch_remote_ref_name` would normalize a bare `main` to
        // `refs/heads/main`, but git does not: a merge value without a
        // `refs/` prefix is "not stored as a remote-tracking branch" and
        // resolves to no upstream at all (`git branch -vv` shows nothing,
        // `@{upstream}` fails), so it is kept raw and never mapped.
        let merge = repo
            .config_snapshot()
            .string(format!("branch.{branch}.merge").as_str())
            .map(|m| m.to_string());
        let mappable = merge.as_deref().is_some_and(|m| m.starts_with("refs/"));
        let tracking_ref = if !mappable {
            None
        } else if remote == "." {
            merge.clone()
        } else {
            match repo.branch_remote_tracking_ref_name(name, Direction::Fetch) {
                Some(Ok(tracking)) => Some(tracking.as_bstr().to_string()),
                _ => None,
            }
        };
        // A ref-read error is not "absent": only a clean miss is gone.
        let upstream = match tracking_ref {
            None => UpstreamRef::Unmapped,
            Some(tracking) => match repo.try_find_reference(tracking.as_str()) {
                Ok(None) => UpstreamRef::Gone(tracking),
                _ => UpstreamRef::Present(tracking),
            },
        };
        out.push(BranchTracking {
            branch,
            remote,
            merge,
            upstream,
        });
    }
    Ok(out)
}

// --- Group 3: Config Reading ---

/// gitoxide equivalent of `git config --get <key>`
pub fn config_get(repo: &Repository, key: &str) -> Result<Option<String>> {
    let config = repo.config_snapshot();
    Ok(config.string(key).map(|v| v.to_string()))
}

/// gitoxide equivalent of `git config --global --get <key>`
///
/// Opens a standalone repository to read global config only.
pub fn config_get_global(key: &str) -> Result<Option<String>> {
    // Use git's global config by opening config from environment
    // This reads ~/.gitconfig and XDG config
    let config = gix::config::File::from_globals().context("Failed to read global git config")?;
    // gix::config::File::string() takes key as impl AsKey
    Ok(config.string(key).map(|v| v.to_string()))
}

/// Every `<section>.*` entry visible from this repository, tagged with the
/// file and scope it came from.
///
/// There is no subprocess equivalent worth having: `git config --list
/// --show-origin --show-scope` would need parsing, and asking `--get` per key
/// per scope would be hundreds of processes and still could not distinguish a
/// value set in `~/.gitconfig` from the same value set in `.git/config`.
/// gitoxide keeps one `Section` per (header, source file) pair in load order,
/// so a single walk over the merged snapshot yields every layer's answer with
/// its provenance intact — which is the whole substance of the settings
/// screen's ladder.
///
/// Keys are returned exactly as spelled in the file. Git matches section and
/// value names case-insensitively but subsection names case-**sensitively**,
/// so canonicalizing here would erase the difference between
/// `daft.checkoutBranch.carry` and a typo'd `daft.checkoutbranch.carry` that
/// git stores as a separate, inert subsection.
pub fn config_entries_prefixed(
    repo: &Repository,
    section_name: &str,
) -> Result<Vec<super::config::ConfigEntry>> {
    Ok(config_entries_in(&repo.config_snapshot(), section_name))
}

/// The same enumeration from outside any repository: system and global config
/// only, read the way [`config_get_global`] reads a single key.
///
/// `daft config` has to work from anywhere — a user standing in their home
/// directory should still see what their `~/.gitconfig` sets, and be able to
/// change it. Returning nothing here would make every setting look unset.
pub fn config_entries_global(section_name: &str) -> Result<Vec<super::config::ConfigEntry>> {
    let file = gix::config::File::from_globals().context("Failed to read global git config")?;
    Ok(config_entries_in(&file, section_name))
}

/// The shared walk. Takes the parsed config rather than a repository so the
/// in-repo and global paths cannot drift in how they read provenance.
fn config_entries_in(
    config: &gix::config::File,
    section_name: &str,
) -> Vec<super::config::ConfigEntry> {
    use super::config::ConfigEntry;
    use std::collections::HashSet;

    let mut entries = Vec::new();

    let Some(sections) = config.sections_by_name(section_name) else {
        return entries;
    };

    for section in sections {
        let meta = section.meta();
        let scope = scope_for_source(meta.source);
        let subsection = section.header().subsection_name().map(|s| s.to_string());
        let body = section.body();

        // A name repeated inside one section resolves to its last value, the
        // way git does; visiting it once keeps the ladder from showing the
        // same rung twice.
        let mut seen = HashSet::new();

        for name in body.value_names() {
            if !seen.insert(name.to_ascii_lowercase()) {
                continue;
            }
            let Some(value) = body.value(&name) else {
                continue;
            };
            let key = match &subsection {
                Some(sub) => format!("{section_name}.{sub}.{name}"),
                None => format!("{section_name}.{name}"),
            };
            entries.push(ConfigEntry {
                key,
                value: value.to_string(),
                scope,
                origin_path: meta.path.clone(),
            });
        }
    }

    entries
}

/// Collapse gitoxide's ten config sources onto the five layers a user can
/// reason about.
///
/// `Git` and `User` are both "global" — the XDG file and `~/.gitconfig` are
/// two spellings of the same scope, and `git config --global` writes whichever
/// exists. Everything process-scoped (`GIT_CONFIG_KEY_N`, `git -c`, an
/// in-process override) collapses to `Ephemeral`: they outrank every file and
/// there is nothing to write, so the screen must show them as the winner and
/// refuse to treat them as a target.
fn scope_for_source(source: gix::config::Source) -> super::config::ConfigScope {
    use super::config::ConfigScope;
    use gix::config::Source;

    match source {
        Source::GitInstallation | Source::System => ConfigScope::System,
        Source::Git | Source::User => ConfigScope::Global,
        Source::Local => ConfigScope::Local,
        Source::Worktree => ConfigScope::Worktree,
        Source::Env | Source::Cli | Source::Api | Source::EnvOverride => ConfigScope::Ephemeral,
    }
}

// --- Group 4: Status & Commit Info ---

/// gitoxide equivalent of `git status --porcelain` (checking for non-empty output)
///
/// Checks both HEAD-vs-index (staged changes) and index-vs-worktree (unstaged
/// changes + untracked files). Uses the full status iterator to match git CLI
/// behavior.
pub fn has_uncommitted_changes(repo: &Repository) -> Result<bool> {
    use gix::status::UntrackedFiles;

    let status = repo
        .status(gix::progress::Discard)
        .context("Failed to get repository status")?;

    // Use the full iterator which checks both tree-index (staged) and
    // index-worktree (unstaged + untracked) changes. This matches
    // `git status --porcelain` which reports all of these.
    //
    // Use UntrackedFiles::Files to emit individual untracked files rather
    // than collapsing directories, and disable empty directory emission to
    // match git CLI behavior (git ignores empty directories).
    let mut iter = status
        .untracked_files(UntrackedFiles::Files)
        .dirwalk_options(|opts| opts.emit_empty_directories(false))
        .into_iter(Vec::<gix::bstr::BString>::new())
        .context("Failed to iterate status")?;

    // If there's at least one item, there are uncommitted changes
    if let Some(item) = iter.next() {
        let _item = item.context("Failed to read status item")?;
        return Ok(true);
    }

    Ok(false)
}

/// Check a worktree for tracked changes and untracked files separately.
///
/// Returns `(has_tracked_changes, has_untracked)` where:
/// - `has_tracked_changes` is true if there are modified/staged/removed
///   tracked files or conflicts
/// - `has_untracked` is true if untracked files exist (excluding empty dirs)
///
/// Opens the worktree as a fresh `gix::Repository` so it can be called
/// from any thread (each thread gets its own repo instance).
pub fn worktree_dirty_status(worktree_path: &std::path::Path) -> Result<(bool, bool)> {
    use gix::status::UntrackedFiles;
    use gix::status::index_worktree::iter::Summary;

    let repo = gix::open(worktree_path)
        .with_context(|| format!("Failed to open repository at {}", worktree_path.display()))?;

    let status = repo
        .status(gix::progress::Discard)
        .context("Failed to get repository status")?;

    let iter = status
        .untracked_files(UntrackedFiles::Files)
        .dirwalk_options(|opts| opts.emit_empty_directories(false))
        .into_index_worktree_iter(Vec::<gix::bstr::BString>::new())
        .context("Failed to iterate status")?;

    let mut has_tracked = false;
    let mut has_untracked = false;
    for item_result in iter {
        let item = match item_result {
            Ok(i) => i,
            Err(_) => continue,
        };
        match item.summary() {
            Some(Summary::Added) => has_untracked = true,
            Some(_) => has_tracked = true,
            None => {} // NeedsUpdate — not a real change
        }
        if has_tracked && has_untracked {
            break;
        }
    }

    Ok((has_tracked, has_untracked))
}

/// Gitoxide-native commit metadata retrieval for a named ref.
///
/// Returns `(timestamp, short_hash, subject)` where:
/// - timestamp is seconds since Unix epoch
/// - short_hash is the first 7 characters of the commit hash
/// - subject is the first line of the commit message
pub fn get_commit_metadata_for_ref(
    repo: &Repository,
    ref_name: &str,
) -> Result<(i64, String, String)> {
    let reference = repo
        .find_reference(ref_name)
        .with_context(|| format!("Failed to find reference '{ref_name}'"))?;
    let commit = reference
        .into_fully_peeled_id()
        .with_context(|| format!("Failed to peel reference '{ref_name}'"))?
        .object()
        .context("Failed to find object")?
        .try_into_commit()
        .map_err(|_| anyhow::anyhow!("Reference '{ref_name}' does not point to a commit"))?;

    let timestamp = commit.time().context("Failed to read commit time")?.seconds;
    let full_hex = commit.id().to_hex().to_string();
    let short_hash = full_hex[..7.min(full_hex.len())].to_string();
    let subject = commit
        .message_raw_sloppy()
        .lines()
        .next()
        .unwrap_or_default()
        .to_str_lossy()
        .to_string();

    Ok((timestamp, short_hash, subject))
}

/// Gitoxide-native commit metadata retrieval for a worktree HEAD.
///
/// Opens the repository at the given path, reads the HEAD commit, and extracts
/// the same three fields as `get_commit_metadata_for_ref`.
pub fn get_commit_metadata_for_head(
    worktree_path: &std::path::Path,
) -> Result<(i64, String, String)> {
    let repo = gix::open(worktree_path).context("Failed to open repository at worktree path")?;
    let commit = repo.head_commit().context("Failed to read HEAD commit")?;

    let timestamp = commit.time().context("Failed to read commit time")?.seconds;
    let full_hex = commit.id().to_hex().to_string();
    let short_hash = full_hex[..7.min(full_hex.len())].to_string();
    let subject = commit
        .message_raw_sloppy()
        .lines()
        .next()
        .unwrap_or_default()
        .to_str_lossy()
        .to_string();

    Ok((timestamp, short_hash, subject))
}

/// gitoxide equivalent of `git rev-list --count <range>`
///
/// Supports ranges like "A..B" and "A...B".
pub fn rev_list_count(repo: &Repository, range: &str) -> Result<u32> {
    // Parse the range - could be "A..B", "A...B", or a single ref
    if let Some((from_str, to_str)) = range.split_once("..") {
        let to_str = to_str.strip_prefix('.').unwrap_or(to_str);

        let to_id = repo
            .rev_parse_single(to_str.as_bytes())
            .with_context(|| format!("Failed to resolve '{to_str}'"))?;

        let from_id = repo
            .rev_parse_single(from_str.as_bytes())
            .with_context(|| format!("Failed to resolve '{from_str}'"))?;

        // Find the merge base between the two refs. Commits reachable from
        // `to_id` but not from `from_id` are those between `to_id` and the
        // merge base. If no merge base exists, count all ancestors of `to_id`.
        let merge_base = repo
            .merge_base(from_id.detach(), to_id.detach())
            .ok()
            .flatten()
            .map(|id| id.detach());

        let mut count: u32 = 0;
        let walk = repo
            .rev_walk([to_id.detach()])
            .all()
            .context("Failed to start revision walk")?;

        for info_result in walk {
            let info = info_result.context("Failed during revision walk")?;
            if Some(info.id) == merge_base {
                break;
            }
            count += 1;
        }

        Ok(count)
    } else {
        // Single ref - count all ancestors
        let id = repo
            .rev_parse_single(range.as_bytes())
            .with_context(|| format!("Failed to resolve '{range}'"))?;

        let mut count: u32 = 0;
        let walk = repo
            .rev_walk([id.detach()])
            .all()
            .context("Failed to start revision walk")?;

        for info_result in walk {
            let _info = info_result.context("Failed during revision walk")?;
            count += 1;
        }

        Ok(count)
    }
}

// --- Group 5: Remote Info (local data) ---

/// gitoxide equivalent of `git remote`
pub fn remote_list(repo: &Repository) -> Result<Vec<String>> {
    Ok(repo
        .remote_names()
        .iter()
        .map(|name| name.to_string())
        .collect())
}

/// gitoxide equivalent of `git remote get-url <remote>`
pub fn remote_get_url(repo: &Repository, remote_name: &str) -> Result<String> {
    let remote = repo
        .find_remote(remote_name)
        .with_context(|| format!("Remote '{remote_name}' not found"))?;
    let url = remote
        .url(Direction::Fetch)
        .context("Remote has no fetch URL")?;
    Ok(url.to_bstring().to_string())
}

// --- Group 6: Remote Network ---
//
// NOTE: These functions require a real, discovered Repository — they cannot
// work with an ephemeral bare repo because gitoxide's `ref_map()` does not
// properly negotiate refs with anonymous remotes on freshly-initialized repos.
// When no local repo exists (e.g. during clone), the callers in git.rs fall
// through to the git CLI subprocess path instead.

/// Every branch on `remote`, by name, straight from the remote's
/// advertisement — what `git ls-remote --heads <remote>` lists, typed.
///
/// Lists every head — there is no single-branch variant on purpose. gix
/// takes its protocol-v2 ref prefixes from the remote's configured
/// refspecs, so narrowing to one ref can only ever be a client-side filter
/// over the full advertisement, i.e. the cost of the whole listing with
/// none of the benefit. `GitCommand::ls_remote_branch_exists` uses the CLI
/// for that instead.
///
/// `remote` must be a configured remote whose fetch refspecs cover
/// `refs/heads/` — the dispatch (`GitCommand::gix_repo_for_remote`)
/// guarantees it. An ad-hoc URL remote would produce an empty ref map (no
/// refspecs → no ref prefixes) and a narrow refspec a partial one, which is
/// exactly the trap that routes those probes to the CLI.
pub fn remote_branch_heads(repo: &Repository, remote: &str) -> Result<Vec<String>> {
    let remote_obj = match repo.try_find_remote(remote) {
        Some(Ok(r)) => r,
        _ => anyhow::bail!("remote '{remote}' is not configured (URL remotes take the CLI path)"),
    };

    let connection = remote_obj
        .connect(Direction::Fetch)
        .context("Failed to connect to remote")?;

    let (ref_map, _outcome) = connection
        .ref_map(gix::progress::Discard, Default::default())
        .context("Failed to get ref map from remote")?;

    Ok(ref_map
        .remote_refs
        .iter()
        .filter_map(|remote_ref| {
            let full_ref_name = match remote_ref {
                gix::protocol::handshake::Ref::Direct { full_ref_name, .. }
                | gix::protocol::handshake::Ref::Symbolic { full_ref_name, .. }
                | gix::protocol::handshake::Ref::Peeled { full_ref_name, .. }
                | gix::protocol::handshake::Ref::Unborn { full_ref_name, .. } => full_ref_name,
            };
            full_ref_name
                .to_str()
                .ok()?
                .strip_prefix("refs/heads/")
                .map(str::to_string)
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serial_test::serial;
    use std::process::Command;
    use tempfile::tempdir;

    /// Git environment variables that must be stripped from test subprocesses.
    /// When tests run inside a git hook (e.g., pre-push), git sets these
    /// variables, which would redirect test git commands to the host repo
    /// instead of the temp test repo — causing commits, config writes, and
    /// other mutations to land in the host repo.
    const GIT_ENV_VARS: &[&str] = &[
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_INDEX_FILE",
        "GIT_OBJECT_DIRECTORY",
        "GIT_ALTERNATE_OBJECT_DIRECTORIES",
        "GIT_COMMON_DIR",
        "GIT_CEILING_DIRECTORIES",
    ];

    /// Create a git Command with hook-inherited environment variables stripped.
    fn git_cmd() -> Command {
        let mut cmd = Command::new("git");
        for var in GIT_ENV_VARS {
            cmd.env_remove(var);
        }
        cmd
    }

    /// Strip git environment variables from the current process.
    ///
    /// This prevents `gix::open`/`gix::discover` from being influenced by
    /// a parent git hook's environment. Only safe in `#[serial]` tests.
    fn strip_git_env() {
        for var in GIT_ENV_VARS {
            unsafe {
                std::env::remove_var(var);
            }
        }
    }

    /// Helper to create a test repo with a commit.
    ///
    /// NOTE: All git CLI commands use `git_cmd()` to strip hook-inherited
    /// env vars and explicit `current_dir(&path)` to avoid accidentally
    /// running in the host repo. CWD is only set temporarily for
    /// `gix::open` (which internally calls `current_dir()`) and restored
    /// immediately after. Tests using this helper must be `#[serial]` to
    /// avoid CWD races with parallel tests.
    fn create_test_repo() -> (tempfile::TempDir, Repository) {
        let dir = tempdir().unwrap();
        let path = dir.path().canonicalize().unwrap();

        // Strip git env vars from process so gix::open isn't affected either
        strip_git_env();

        // Initialize with git CLI for reliable setup — all commands use
        // git_cmd() (strips GIT_DIR etc.) and explicit current_dir.
        git_cmd()
            .args(["init", "-b", "main"])
            .arg(&path)
            .current_dir(&path)
            .output()
            .unwrap();

        git_cmd()
            .args(["config", "user.email", "test@test.com"])
            .current_dir(&path)
            .output()
            .unwrap();

        git_cmd()
            .args(["config", "user.name", "Test"])
            .current_dir(&path)
            .output()
            .unwrap();

        // Create initial commit
        std::fs::write(path.join("file.txt"), "hello").unwrap();
        git_cmd()
            .args(["add", "."])
            .current_dir(&path)
            .output()
            .unwrap();
        git_cmd()
            .args(["commit", "-m", "initial"])
            .current_dir(&path)
            .output()
            .unwrap();

        // gix::open internally calls current_dir() — temporarily set CWD to
        // the temp dir so it doesn't fail if another test deleted its temp dir.
        let saved_cwd = std::env::current_dir().ok();
        std::env::set_current_dir(&path).unwrap();
        let repo = gix::open(&path).unwrap();
        if let Some(cwd) = saved_cwd {
            let _ = std::env::set_current_dir(cwd);
        }
        (dir, repo)
    }

    /// Re-open the repo at `path` after the git CLI changed refs or config.
    /// `gix::open` resolves `current_dir()` internally, so the cwd is moved
    /// there for the call and restored right after (callers are `#[serial]`).
    fn reopen(path: &std::path::Path) -> Repository {
        let saved = std::env::current_dir().ok();
        std::env::set_current_dir(path).unwrap();
        let repo = gix::open(path).unwrap();
        if let Some(cwd) = saved {
            let _ = std::env::set_current_dir(cwd);
        }
        repo
    }

    #[test]
    #[serial]
    fn test_rev_parse_git_common_dir() {
        let (_dir, repo) = create_test_repo();
        let result = rev_parse_git_common_dir(&repo).unwrap();
        assert!(result.ends_with(".git"));
    }

    #[test]
    #[serial]
    fn test_is_inside_git_repo() {
        // This test genuinely needs set_current_dir because is_inside_git_repo()
        // uses std::env::current_dir() internally. Save and restore CWD to avoid
        // polluting other tests.
        let saved_cwd = std::env::current_dir().unwrap();
        let (_dir, _repo) = create_test_repo();
        std::env::set_current_dir(_dir.path()).unwrap();
        let result = is_inside_git_repo().unwrap();
        std::env::set_current_dir(&saved_cwd).unwrap();
        assert!(result);
    }

    #[test]
    #[serial]
    fn test_rev_parse_is_inside_work_tree() {
        let (_dir, repo) = create_test_repo();
        assert!(rev_parse_is_inside_work_tree(&repo).unwrap());
    }

    #[test]
    #[serial]
    fn test_rev_parse_is_bare_repository() {
        let (_dir, repo) = create_test_repo();
        assert!(!rev_parse_is_bare_repository(&repo).unwrap());
    }

    #[test]
    #[serial]
    fn test_get_git_dir() {
        let (_dir, repo) = create_test_repo();
        let result = get_git_dir(&repo).unwrap();
        assert!(result.ends_with(".git"));
    }

    #[test]
    #[serial]
    fn test_get_current_worktree_path() {
        let (dir, repo) = create_test_repo();
        let result = get_current_worktree_path(&repo).unwrap();
        // On macOS, /var is a symlink to /private/var, so we canonicalize both sides
        let expected = dir.path().canonicalize().unwrap();
        let actual = result.canonicalize().unwrap();
        assert_eq!(actual, expected);
    }

    #[test]
    #[serial]
    fn test_symbolic_ref_short_head() {
        let (_dir, repo) = create_test_repo();
        let result = symbolic_ref_short_head(&repo).unwrap();
        assert_eq!(result, "main");
    }

    /// An unborn HEAD (fresh `git init`, no commit yet) names its branch,
    /// as `git symbolic-ref --short HEAD` does; only a detached HEAD errs.
    /// `daft init` leaves the new worktree in exactly this state, and
    /// `daft exec` / `daft push` ask the current branch there.
    #[test]
    #[serial]
    fn test_symbolic_ref_short_head_unborn_and_detached() {
        strip_git_env();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().canonicalize().unwrap();
        git_cmd()
            .args(["init", "-b", "main"])
            .current_dir(&path)
            .output()
            .unwrap();
        let repo = gix::discover(&path).unwrap();
        assert_eq!(
            symbolic_ref_short_head(&repo).unwrap(),
            "main",
            "an unborn branch still has a name"
        );

        git_cmd()
            .args([
                "-c",
                "commit.gpgsign=false",
                "commit",
                "--allow-empty",
                "-m",
                "seed",
            ])
            .current_dir(&path)
            .env("GIT_AUTHOR_NAME", "Test")
            .env("GIT_AUTHOR_EMAIL", "test@test.com")
            .env("GIT_COMMITTER_NAME", "Test")
            .env("GIT_COMMITTER_EMAIL", "test@test.com")
            .output()
            .unwrap();
        git_cmd()
            .args(["checkout", "--detach", "--quiet"])
            .current_dir(&path)
            .output()
            .unwrap();
        let repo = gix::discover(&path).unwrap();
        let err = symbolic_ref_short_head(&repo).unwrap_err();
        assert!(err.to_string().contains("detached"), "got: {err}");
    }

    #[test]
    #[serial]
    fn test_show_ref_exists() {
        let (_dir, repo) = create_test_repo();
        assert!(show_ref_exists(&repo, "refs/heads/main").unwrap());
        assert!(!show_ref_exists(&repo, "refs/heads/nonexistent").unwrap());
    }

    #[test]
    #[serial]
    fn local_branch_names_are_short_and_complete() {
        let (dir, _repo) = create_test_repo();
        let path = dir.path().canonicalize().unwrap();
        for branch in ["feature/login", "release.2.x"] {
            git_cmd()
                .args(["branch", branch])
                .current_dir(&path)
                .output()
                .unwrap();
        }
        let repo = reopen(&path);

        let names = local_branch_names(&repo).unwrap();
        assert_eq!(names, ["feature/login", "main", "release.2.x"]);
    }

    /// Remote names come back relative to the remote, nested names intact,
    /// and the remote's symbolic `HEAD` is not a branch.
    #[test]
    #[serial]
    fn remote_branch_names_strip_the_remote_and_drop_head() {
        let (dir, _repo) = create_test_repo();
        let path = dir.path().canonicalize().unwrap();
        for r in [
            "refs/remotes/origin/main",
            "refs/remotes/origin/team/x",
            "refs/remotes/other/main",
        ] {
            git_cmd()
                .args(["update-ref", r, "HEAD"])
                .current_dir(&path)
                .output()
                .unwrap();
        }
        git_cmd()
            .args([
                "symbolic-ref",
                "refs/remotes/origin/HEAD",
                "refs/remotes/origin/main",
            ])
            .current_dir(&path)
            .output()
            .unwrap();
        let repo = reopen(&path);

        assert_eq!(
            remote_branch_names(&repo, "origin").unwrap(),
            ["main", "team/x"]
        );
        assert_eq!(remote_branch_names(&repo, "other").unwrap(), ["main"]);
        assert!(remote_branch_names(&repo, "nowhere").unwrap().is_empty());
        // Local branches are not remote branches.
        assert_eq!(local_branch_names(&repo).unwrap(), ["main"]);
    }

    #[test]
    #[serial]
    fn test_config_get() {
        let (_dir, repo) = create_test_repo();
        let result = config_get(&repo, "user.email").unwrap();
        assert_eq!(result, Some("test@test.com".to_string()));

        let result = config_get(&repo, "nonexistent.key").unwrap();
        assert!(result.is_none());
    }

    /// Set a key in the temp repo's *local* config only. Never `--global`:
    /// this suite must not touch the developer's `~/.gitconfig`.
    fn set_local(dir: &std::path::Path, key: &str, value: &str) {
        let mut cmd = Command::new("git");
        cmd.args(["config", "--local", key, value]).current_dir(dir);
        for var in GIT_ENV_VARS {
            cmd.env_remove(var);
        }
        assert!(cmd.output().unwrap().status.success());
    }

    #[test]
    #[serial]
    fn config_entries_report_key_value_and_scope() {
        let (dir, _repo) = create_test_repo();
        set_local(dir.path(), "daft.autocd", "false");
        set_local(dir.path(), "daft.checkout.fetch", "true");
        set_local(dir.path(), "daft.hooks.output.tailLines", "12");

        let repo = gix::open(dir.path()).unwrap();
        let entries = config_entries_prefixed(&repo, "daft").unwrap();

        // The developer's own global daft config may be visible too, so
        // assert on this repo's layer.
        let local: Vec<_> = entries
            .iter()
            .filter(|e| e.scope == crate::git::ConfigScope::Local)
            .collect();

        let find = |key: &str| local.iter().find(|e| e.key == key);
        assert_eq!(find("daft.autocd").map(|e| e.value.as_str()), Some("false"));
        assert_eq!(
            find("daft.checkout.fetch").map(|e| e.value.as_str()),
            Some("true")
        );
        // Git stores this as `[daft "hooks.output"] tailLines`; the key must
        // come back reassembled, dots and camelCase intact.
        assert_eq!(
            find("daft.hooks.output.tailLines").map(|e| e.value.as_str()),
            Some("12")
        );

        assert!(
            local
                .iter()
                .all(|e| e.origin_path.as_deref().is_some_and(|p| p.exists())),
            "a local entry must name the file it came from"
        );
    }

    #[test]
    #[serial]
    fn config_entries_preserve_subsection_case() {
        // Git compares subsections case-sensitively, so these are two
        // distinct keys — and the reader must not fold them together, or the
        // screen would credit a typo'd key as the real setting.
        let (dir, _repo) = create_test_repo();
        set_local(dir.path(), "daft.checkoutBranch.carry", "true");
        set_local(dir.path(), "daft.checkoutbranch.carry", "false");

        let repo = gix::open(dir.path()).unwrap();
        let entries = config_entries_prefixed(&repo, "daft").unwrap();
        let keys: Vec<&str> = entries.iter().map(|e| e.key.as_str()).collect();

        assert!(keys.contains(&"daft.checkoutBranch.carry"), "got {keys:?}");
        assert!(keys.contains(&"daft.checkoutbranch.carry"), "got {keys:?}");
    }

    #[test]
    #[serial]
    fn config_entries_are_empty_for_a_repo_with_no_daft_config() {
        let (dir, _repo) = create_test_repo();
        let repo = gix::open(dir.path()).unwrap();
        let local: Vec<_> = config_entries_prefixed(&repo, "definitelyNotASection").unwrap();
        assert!(local.is_empty());
    }

    #[test]
    #[serial]
    fn test_has_uncommitted_changes_clean() {
        let (_dir, repo) = create_test_repo();
        let result = has_uncommitted_changes(&repo).unwrap();
        assert!(!result);
    }

    #[test]
    #[serial]
    fn test_has_uncommitted_changes_dirty() {
        let (dir, repo) = create_test_repo();
        // Modify a tracked file
        std::fs::write(dir.path().join("file.txt"), "modified").unwrap();
        let result = has_uncommitted_changes(&repo).unwrap();
        assert!(result);
    }

    #[test]
    #[serial]
    fn test_has_uncommitted_changes_staged() {
        let (dir, _repo) = create_test_repo();
        let path = dir.path().canonicalize().unwrap();
        // Create and stage a new file (but don't commit)
        std::fs::write(path.join("staged.txt"), "staged content").unwrap();
        git_cmd()
            .args(["add", "staged.txt"])
            .current_dir(&path)
            .output()
            .unwrap();

        // Re-open to see index changes
        let saved_cwd = std::env::current_dir().ok();
        std::env::set_current_dir(&path).unwrap();
        let repo = gix::open(&path).unwrap();
        if let Some(cwd) = saved_cwd {
            let _ = std::env::set_current_dir(cwd);
        }
        let result = has_uncommitted_changes(&repo).unwrap();
        assert!(result, "Should detect staged (index) changes");
    }

    #[test]
    #[serial]
    fn test_has_uncommitted_changes_untracked() {
        let (dir, repo) = create_test_repo();
        // Add an untracked file (not git-added)
        std::fs::write(dir.path().join("untracked.txt"), "new file").unwrap();
        let result = has_uncommitted_changes(&repo).unwrap();
        assert!(result, "Should detect untracked files");
    }

    /// gix gates every non-Unicode `working-tree-encoding` codec behind a
    /// cargo feature. Dropping one still compiles, and then status errors on
    /// any repository that uses it, so this covers each feature's group.
    #[test]
    #[serial]
    fn test_has_uncommitted_changes_reads_legacy_encodings() {
        for encoding in ["windows-1252", "KOI8-R", "Shift_JIS", "GB18030"] {
            let (dir, _repo) = create_test_repo();
            let path = dir.path().canonicalize().unwrap();
            let attributes = format!("*.enc text working-tree-encoding={encoding}\n");
            std::fs::write(path.join(".gitattributes"), attributes).unwrap();
            std::fs::write(path.join("a.enc"), "plain\n").unwrap();
            for args in [&["add", "."][..], &["commit", "-q", "-m", "encoded"]] {
                let out = git_cmd().args(args).current_dir(&path).output().unwrap();
                assert!(out.status.success(), "{encoding}: git {args:?}: {out:?}");
            }
            // A moved mtime makes status re-read the content through the codec.
            let file = std::fs::File::options()
                .write(true)
                .open(path.join("a.enc"))
                .unwrap();
            file.set_modified(std::time::SystemTime::UNIX_EPOCH)
                .unwrap();

            let dirty = has_uncommitted_changes(&reopen(&path));
            assert!(matches!(dirty, Ok(false)), "{encoding}: {dirty:?}");
        }
    }

    #[test]
    #[serial]
    fn test_has_uncommitted_changes_empty_dirs() {
        let (dir, _repo) = create_test_repo();
        let path = dir.path().canonicalize().unwrap();
        // Create empty directories (git ignores these)
        std::fs::create_dir_all(path.join("subdir/deep")).unwrap();
        // Re-open to pick up filesystem changes
        let saved_cwd = std::env::current_dir().ok();
        std::env::set_current_dir(&path).unwrap();
        let repo = gix::open(&path).unwrap();
        if let Some(cwd) = saved_cwd {
            let _ = std::env::set_current_dir(cwd);
        }

        let result = has_uncommitted_changes(&repo).unwrap();
        assert!(
            !result,
            "Empty directories should NOT count as changes (matches git behavior)"
        );
    }

    #[test]
    #[serial]
    fn test_remote_list_empty() {
        let (_dir, repo) = create_test_repo();
        let result = remote_list(&repo).unwrap();
        assert!(result.is_empty());
    }

    #[test]
    #[serial]
    fn test_worktree_path_matches_git_in_bare_layout() {
        strip_git_env();
        let dir = tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();

        // Create bare repo layout like daft does
        let git_dir = root.join(".git");
        git_cmd()
            .args(["init", "--bare"])
            .arg(&git_dir)
            .output()
            .unwrap();

        // Add main worktree
        let main_wt = root.join("main");
        git_cmd()
            .args(["worktree", "add", "--orphan", "-b", "main"])
            .arg(&main_wt)
            .current_dir(&git_dir)
            .output()
            .unwrap();

        // Create initial commit
        std::fs::write(main_wt.join("file.txt"), "hello").unwrap();
        git_cmd()
            .args(["config", "user.email", "test@test.com"])
            .current_dir(&main_wt)
            .output()
            .unwrap();
        git_cmd()
            .args(["config", "user.name", "Test"])
            .current_dir(&main_wt)
            .output()
            .unwrap();
        git_cmd()
            .args(["add", "."])
            .current_dir(&main_wt)
            .output()
            .unwrap();
        git_cmd()
            .args(["commit", "-m", "initial"])
            .current_dir(&main_wt)
            .output()
            .unwrap();

        // Add linked worktree
        let test_wt = root.join("test-1");
        git_cmd()
            .args(["worktree", "add", "-b", "test-1"])
            .arg(&test_wt)
            .arg("main")
            .current_dir(&git_dir)
            .output()
            .unwrap();

        // gix::discover internally calls current_dir() — temporarily set CWD
        let saved_cwd = std::env::current_dir().ok();
        std::env::set_current_dir(&test_wt).unwrap();
        let repo = gix::ThreadSafeRepository::discover(&test_wt)
            .unwrap()
            .to_thread_local();
        if let Some(cwd) = saved_cwd {
            let _ = std::env::set_current_dir(cwd);
        }
        let gix_workdir = repo.workdir().unwrap().to_path_buf();

        // Get path from git rev-parse --show-toplevel
        let git_output = git_cmd()
            .args(["rev-parse", "--show-toplevel"])
            .current_dir(&test_wt)
            .output()
            .unwrap();
        let git_toplevel = PathBuf::from(String::from_utf8(git_output.stdout).unwrap().trim());

        // Get path from git worktree list --porcelain
        let wt_list_output = git_cmd()
            .args(["worktree", "list", "--porcelain"])
            .current_dir(&test_wt)
            .output()
            .unwrap();
        let wt_list_str = String::from_utf8(wt_list_output.stdout).unwrap();
        let porcelain_path = wt_list_str
            .lines()
            .find(|l| l.starts_with("worktree ") && l.contains("test-1"))
            .map(|l| PathBuf::from(l.strip_prefix("worktree ").unwrap()))
            .unwrap();

        eprintln!("gix workdir:          {:?}", gix_workdir);
        eprintln!("git --show-toplevel:  {:?}", git_toplevel);
        eprintln!("git worktree list:    {:?}", porcelain_path);

        assert_eq!(
            gix_workdir, git_toplevel,
            "gix workdir doesn't match git show-toplevel"
        );
        assert_eq!(
            gix_workdir, porcelain_path,
            "gix workdir doesn't match git worktree list porcelain"
        );
    }

    #[test]
    #[serial]
    fn test_is_inside_work_tree_linked_worktree() {
        // Test that linked worktrees of bare repos are NOT considered bare
        strip_git_env();
        let dir = tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();

        // Create bare repo layout like daft does
        let git_dir = root.join(".git");
        git_cmd()
            .args(["init", "--bare"])
            .arg(&git_dir)
            .output()
            .unwrap();

        let main_wt = root.join("main");
        git_cmd()
            .args(["worktree", "add", "--orphan", "-b", "main"])
            .arg(&main_wt)
            .current_dir(&git_dir)
            .output()
            .unwrap();

        std::fs::write(main_wt.join("file.txt"), "hello").unwrap();
        git_cmd()
            .args(["config", "user.email", "test@test.com"])
            .current_dir(&main_wt)
            .output()
            .unwrap();
        git_cmd()
            .args(["config", "user.name", "Test"])
            .current_dir(&main_wt)
            .output()
            .unwrap();
        git_cmd()
            .args(["add", "."])
            .current_dir(&main_wt)
            .output()
            .unwrap();
        git_cmd()
            .args(["commit", "-m", "initial"])
            .current_dir(&main_wt)
            .output()
            .unwrap();

        // Discover from linked worktree
        let saved_cwd = std::env::current_dir().ok();
        std::env::set_current_dir(&main_wt).unwrap();
        let repo = gix::ThreadSafeRepository::discover(&main_wt)
            .unwrap()
            .to_thread_local();
        if let Some(cwd) = saved_cwd {
            let _ = std::env::set_current_dir(cwd);
        }

        eprintln!("is_bare: {}", repo.is_bare());
        eprintln!("workdir: {:?}", repo.workdir());
        eprintln!("git_dir: {:?}", repo.git_dir());

        let result = rev_parse_is_inside_work_tree(&repo).unwrap();
        assert!(
            result,
            "Linked worktree should be inside work tree, is_bare={}, workdir={:?}",
            repo.is_bare(),
            repo.workdir()
        );
    }

    #[test]
    #[serial]
    fn test_rev_list_count() {
        let (dir, _repo) = create_test_repo();
        // Add another commit
        std::fs::write(dir.path().join("file2.txt"), "hello2").unwrap();
        git_cmd()
            .args(["add", "."])
            .current_dir(dir.path())
            .output()
            .unwrap();
        git_cmd()
            .args(["commit", "-m", "second"])
            .current_dir(dir.path())
            .output()
            .unwrap();

        // Re-open to see new commit — set CWD temporarily for gix::open
        let path = dir.path().canonicalize().unwrap();
        let saved_cwd = std::env::current_dir().ok();
        std::env::set_current_dir(&path).unwrap();
        let repo = gix::open(&path).unwrap();
        if let Some(cwd) = saved_cwd {
            let _ = std::env::set_current_dir(cwd);
        }
        let count = rev_list_count(&repo, "HEAD").unwrap();
        assert_eq!(count, 2);
    }

    #[test]
    #[serial]
    fn test_rev_list_count_range() {
        let (dir, _repo) = create_test_repo();
        let path = dir.path().canonicalize().unwrap();

        // Create a branch, add a commit to main, then check the range
        git_cmd()
            .args(["branch", "feature"])
            .current_dir(&path)
            .output()
            .unwrap();

        // Add commit only to main (not feature)
        std::fs::write(path.join("file2.txt"), "hello2").unwrap();
        git_cmd()
            .args(["add", "."])
            .current_dir(&path)
            .output()
            .unwrap();
        git_cmd()
            .args(["commit", "-m", "second"])
            .current_dir(&path)
            .output()
            .unwrap();

        let saved_cwd = std::env::current_dir().ok();
        std::env::set_current_dir(&path).unwrap();
        let repo = gix::open(&path).unwrap();
        if let Some(cwd) = saved_cwd {
            let _ = std::env::set_current_dir(cwd);
        }

        // main has 1 commit ahead of feature
        let count = rev_list_count(&repo, "feature..main").unwrap();
        assert_eq!(count, 1, "main should be 1 commit ahead of feature");

        // feature has 0 commits ahead of main
        let count = rev_list_count(&repo, "main..feature").unwrap();
        assert_eq!(count, 0, "feature should be 0 commits ahead of main");
    }

    /// Set a key in the temp repo's local config.
    fn cfg(path: &std::path::Path, key: &str, value: &str) {
        git_cmd()
            .args(["config", key, value])
            .current_dir(path)
            .output()
            .unwrap();
    }

    /// Run a git command in the temp repo, asserting success.
    fn git_ok(path: &std::path::Path, args: &[&str]) {
        let out = git_cmd().args(args).current_dir(path).output().unwrap();
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    /// `branch_tracking` against every upstream shape git distinguishes,
    /// cross-checked against what `git branch -vv` / `%(upstream:track)` say
    /// for the same repository:
    ///
    /// * a present upstream is not gone; the same upstream after
    ///   `fetch --prune` took its ref is (`[origin/feature: gone]`);
    /// * `branch.<n>.remote = .` resolves to the local ref (`[main]`), and is
    ///   gone only once that local branch is deleted;
    /// * a URL remote and a `refs/pull/<n>/head` upstream map to no tracking
    ///   ref — git shows no upstream for them — so they are never gone;
    /// * a remote without a merge ref is listed with `merge: None`;
    /// * a bare merge value (`merge = nothere`) is kept raw and maps to
    ///   nothing — git resolves no upstream from it, so it is not gone
    ///   although no such remote branch exists;
    /// * a dotted branch name keys its own config (`branch.release.2.x.*`);
    /// * a branch with no tracking config is not listed at all.
    #[test]
    #[serial]
    fn branch_tracking_reads_every_upstream_shape() {
        let (dir, _repo) = create_test_repo();
        let path = dir.path().canonicalize().unwrap();
        git_ok(
            &path,
            &["remote", "add", "origin", "https://example.com/repo.git"],
        );
        for branch in [
            "feature",
            "local",
            "local-gone",
            "pr-7",
            "url",
            "half",
            "bare",
            "release.2.x",
            "untracked",
            "doomed",
        ] {
            git_ok(&path, &["branch", branch]);
        }
        cfg(&path, "branch.feature.remote", "origin");
        cfg(&path, "branch.feature.merge", "refs/heads/feature");
        git_ok(
            &path,
            &["update-ref", "refs/remotes/origin/feature", "HEAD"],
        );
        cfg(&path, "branch.local.remote", ".");
        cfg(&path, "branch.local.merge", "refs/heads/main");
        cfg(&path, "branch.local-gone.remote", ".");
        cfg(&path, "branch.local-gone.merge", "refs/heads/doomed");
        git_ok(&path, &["branch", "-D", "doomed"]);
        cfg(&path, "branch.pr-7.remote", "origin");
        cfg(&path, "branch.pr-7.merge", "refs/pull/7/head");
        cfg(&path, "branch.url.remote", "https://example.com/other.git");
        cfg(&path, "branch.url.merge", "refs/heads/main");
        cfg(&path, "branch.half.remote", "origin");
        // A bare merge value: git resolves no upstream from it, even though
        // a branch of that name is absent on the remote.
        cfg(&path, "branch.bare.remote", "origin");
        cfg(&path, "branch.bare.merge", "nothere");
        cfg(&path, "branch.release.2.x.remote", "origin");
        cfg(&path, "branch.release.2.x.merge", "refs/heads/release.2.x");
        git_ok(
            &path,
            &["update-ref", "refs/remotes/origin/release.2.x", "HEAD"],
        );

        let repo = reopen(&path);
        let tracking = branch_tracking(&repo).unwrap();
        let by_name = |name: &str| {
            tracking
                .iter()
                .find(|t| t.branch == name)
                .unwrap_or_else(|| panic!("{name} missing from {tracking:?}"))
        };

        let feature = by_name("feature");
        assert_eq!(feature.remote, "origin");
        assert_eq!(feature.merge.as_deref(), Some("refs/heads/feature"));
        assert_eq!(
            feature.upstream,
            UpstreamRef::Present("refs/remotes/origin/feature".into()),
            "the remote-tracking ref is present"
        );

        let local = by_name("local");
        assert_eq!(local.remote, ".");
        assert_eq!(
            local.upstream,
            UpstreamRef::Present("refs/heads/main".into()),
            "the local upstream branch exists: git shows [main]"
        );

        let local_gone = by_name("local-gone");
        assert_eq!(
            local_gone.upstream,
            UpstreamRef::Gone("refs/heads/doomed".into()),
            "the local upstream branch was deleted"
        );

        let pr = by_name("pr-7");
        assert_eq!(pr.merge.as_deref(), Some("refs/pull/7/head"));
        assert_eq!(
            pr.upstream,
            UpstreamRef::Unmapped,
            "a head ref maps to no tracking ref"
        );

        let url = by_name("url");
        assert_eq!(url.remote, "https://example.com/other.git");
        assert_eq!(
            url.upstream,
            UpstreamRef::Unmapped,
            "no refspecs to map through"
        );

        let half = by_name("half");
        assert_eq!(half.merge, None);
        assert_eq!(half.upstream, UpstreamRef::Unmapped);

        let bare = by_name("bare");
        assert_eq!(bare.merge.as_deref(), Some("nothere"), "kept as configured");
        assert_eq!(
            bare.upstream,
            UpstreamRef::Unmapped,
            "git: not stored as a remote-tracking branch — so not gone, though \
             refs/remotes/origin/nothere is absent"
        );

        let dotted = by_name("release.2.x");
        assert_eq!(dotted.merge.as_deref(), Some("refs/heads/release.2.x"));
        assert!(!dotted.gone());

        assert!(
            !tracking
                .iter()
                .any(|t| t.branch == "untracked" || t.branch == "main"),
            "branches without tracking config are not listed: {tracking:?}"
        );
        // Ref order, like every other listing.
        let names: Vec<&str> = tracking.iter().map(|t| t.branch.as_str()).collect();
        let mut sorted = names.clone();
        sorted.sort_unstable();
        assert_eq!(names, sorted);

        // Now `git fetch --prune` takes the remote-tracking ref away.
        git_ok(&path, &["update-ref", "-d", "refs/remotes/origin/feature"]);
        let repo = reopen(&path);
        let tracking = branch_tracking(&repo).unwrap();
        let feature = tracking.iter().find(|t| t.branch == "feature").unwrap();
        assert_eq!(
            feature.upstream,
            UpstreamRef::Gone("refs/remotes/origin/feature".into()),
            "the tracked ref is known and absent: [origin/feature: gone]"
        );
    }

    /// The tracking ref follows the remote's fetch refspec, not a
    /// `refs/remotes/<remote>/<branch>` convention: a narrow refspec (what
    /// `git clone --single-branch` leaves behind) maps the one branch it
    /// names and nothing else, so a second branch has no tracking ref and is
    /// not gone — the mimic this replaces looked for
    /// `refs/remotes/origin/feature`, found nothing, and called it gone.
    #[test]
    #[serial]
    fn branch_tracking_follows_the_fetch_refspec() {
        let (dir, _repo) = create_test_repo();
        let path = dir.path().canonicalize().unwrap();
        git_ok(
            &path,
            &["remote", "add", "origin", "https://example.com/repo.git"],
        );
        cfg(
            &path,
            "remote.origin.fetch",
            "+refs/heads/main:refs/remotes/origin/main",
        );
        git_ok(&path, &["branch", "feature"]);
        cfg(&path, "branch.main.remote", "origin");
        cfg(&path, "branch.main.merge", "refs/heads/main");
        cfg(&path, "branch.feature.remote", "origin");
        cfg(&path, "branch.feature.merge", "refs/heads/feature");

        let repo = reopen(&path);
        let tracking = branch_tracking(&repo).unwrap();
        let by_name = |name: &str| tracking.iter().find(|t| t.branch == name).unwrap();

        let main = by_name("main");
        assert_eq!(
            main.upstream,
            UpstreamRef::Gone("refs/remotes/origin/main".into()),
            "mapped, and not fetched yet"
        );
        let feature = by_name("feature");
        assert_eq!(
            feature.upstream,
            UpstreamRef::Unmapped,
            "outside the refspec"
        );
    }
}
