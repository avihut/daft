//! Core logic for `daft repo remove`.
//!
//! Resolves a repo target from a path or cwd, enumerates its worktrees,
//! and provides the per-task execution helpers used by the command.

use anyhow::{Context, Result, anyhow, bail};
use std::path::{Path, PathBuf};

pub use crate::core::worktree::prune::WorktreeEntry;

/// Identity of a repo to be removed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoTarget {
    pub bare_git_dir: PathBuf,
    pub project_root: PathBuf,
}

/// Resolve a repo target from an optional user-supplied path.
///
/// When `path` is `None`, the current working directory is used. The path must
/// be inside (or equal to) a Git repository. The bare git dir is resolved via
/// `gix::discover` + `repo.common_dir()`; the `project_root` is taken as the
/// parent of the bare git dir.
pub fn resolve_repo(path: Option<&Path>) -> Result<RepoTarget> {
    let start = match path {
        Some(p) => p.to_path_buf(),
        None => std::env::current_dir().context("could not determine current directory")?,
    };
    if !start.exists() {
        bail!("{}: no such file or directory", start.display());
    }
    // Canonicalize `start` upfront so subsequent path joins are unambiguous:
    // gitoxide's `repo.common_dir()` can come back relative to the *process*
    // cwd, and with a relative `start` the join below double-prefixed
    // (`<rel-start>/<rel-start>/.git`). Anchoring `start` to an absolute path
    // removes the ambiguity. Regression: bash test
    // `repo_remove_relative_path_from_parent`.
    let start = std::fs::canonicalize(&start)
        .with_context(|| format!("could not canonicalize {}", start.display()))?;

    let common_dir = gix::discover(&start)
        .map_err(|_| anyhow!("{} is not inside a Git repository", start.display()))?
        .common_dir()
        .to_path_buf();
    let common_dir = if common_dir.is_absolute() {
        common_dir
    } else {
        start.join(common_dir)
    };
    let bare_git_dir = std::fs::canonicalize(&common_dir)
        .with_context(|| format!("could not canonicalize {}", common_dir.display()))?;
    let project_root = bare_git_dir
        .parent()
        .ok_or_else(|| anyhow!("git dir {} has no parent", bare_git_dir.display()))?
        .to_path_buf();
    Ok(RepoTarget {
        bare_git_dir,
        project_root,
    })
}

/// Enumerate the checked-out worktrees of `target`.
///
/// Opens the repo via `gix::open` and combines `repo.workdir()` (main
/// worktree) with `repo.worktrees()` (linked worktrees); the bare entry is
/// never included.
///
/// Operates against the bare git dir directly so the call still works when the
/// current working directory is the worktree being removed.
pub fn enumerate_worktrees(target: &RepoTarget) -> Result<Vec<WorktreeEntry>> {
    let repo = gix::open(&target.bare_git_dir)
        .with_context(|| format!("gix::open({}) failed", target.bare_git_dir.display()))?;

    let mut out = Vec::new();
    let mut seen: Vec<PathBuf> = Vec::new();

    if let Some(workdir) = repo.workdir() {
        let path = std::fs::canonicalize(workdir).unwrap_or_else(|_| workdir.to_path_buf());
        let (branch, is_detached) = head_branch_for_repo(&repo);
        seen.push(path.clone());
        out.push(WorktreeEntry {
            path,
            branch,
            is_bare: false,
            is_detached,
            // Repo removal identifies worktrees by path, never by content, so
            // the extra ref lookup per entry would buy nothing.
            head: None,
        });
    }

    for proxy in repo.worktrees().context("gix repo.worktrees() failed")? {
        // Skip linked worktrees whose base path can't be resolved (broken
        // symlinks, manually `rm -rf`'d worktrees that weren't pruned).
        // `git worktree list --porcelain` would still emit the stale entry,
        // but for removal that's moot: the bare dir's `worktrees/<name>/`
        // admin entry is destroyed when we `fs::remove_dir_all` the bare's
        // git_common_dir afterwards, so skipping the entry here just means we
        // don't attempt a redundant (and impossible) filesystem removal of a
        // path that's already gone.
        let path = match proxy.base() {
            Ok(p) => std::fs::canonicalize(&p).unwrap_or(p),
            Err(_) => continue,
        };
        if seen.iter().any(|p| p == &path) {
            continue;
        }
        let branch = read_worktree_head_branch(proxy.git_dir());
        let is_detached = branch.is_none();
        seen.push(path.clone());
        out.push(WorktreeEntry {
            path,
            branch,
            is_bare: false,
            is_detached,
            head: None,
        });
    }
    Ok(out)
}

fn head_branch_for_repo(repo: &gix::Repository) -> (Option<String>, bool) {
    match repo.head_ref() {
        Ok(Some(r)) => (Some(r.name().shorten().to_string()), false),
        Ok(None) => (None, true),
        Err(_) => (None, true),
    }
}

fn read_worktree_head_branch(git_dir: &Path) -> Option<String> {
    let head = std::fs::read_to_string(git_dir.join("HEAD")).ok()?;
    head.trim()
        .strip_prefix("ref: refs/heads/")
        .map(str::to_string)
}

/// Outcome of removing a single worktree from the filesystem.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RemoveWorktreeOutcome {
    /// `git worktree remove --force` succeeded cleanly.
    Removed,
    /// `git worktree remove --force` failed; we removed the directory directly
    /// and ran `git worktree prune`.
    RemovedViaFallback,
}

/// Remove a single worktree from disk.
///
/// First tries `git --git-dir <bare> worktree remove --force <path>`. If that
/// fails or leaves the directory in place, falls back to `rm -rf` followed by
/// `git worktree prune` so the bare repo's administrative state is consistent.
pub fn remove_worktree_filesystem(
    target: &RepoTarget,
    worktree_path: &Path,
    interrupt: Option<&crate::git::cancel::CancelFlag>,
) -> Result<RemoveWorktreeOutcome> {
    let mut cmd = std::process::Command::new("git");
    cmd.arg("--git-dir")
        .arg(&target.bare_git_dir)
        .args(["worktree", "remove", "--force"])
        .arg(worktree_path);
    let run = |cmd: &mut std::process::Command| match interrupt {
        Some(interrupt) => interrupt.output(cmd),
        None => cmd.output(),
    };
    let try_git_remove = run(&mut cmd).context("git worktree remove failed to launch")?;

    if try_git_remove.status.success() && !worktree_path.exists() {
        return Ok(RemoveWorktreeOutcome::Removed);
    }

    // A git that was killed is no reason to delete the directory some other
    // way: whoever did it wanted this to stop.
    if interrupt.is_some() && try_git_remove.status.code().is_none() {
        bail!("git worktree remove was killed");
    }
    if worktree_path.exists() {
        remove_dir_all(worktree_path, interrupt)
            .with_context(|| format!("rm -rf {} failed", worktree_path.display()))?;
    }
    // `worktree prune` runs after we've already removed the bare git dir in
    // some flows (e.g. `daft repo remove --force` removes worktrees then the
    // bare dir). The binary then errors with "fatal: not a git repository"
    // on stderr — harmless, since this is a best-effort `_ = …` call, but
    // noisy in test logs. Redirect both streams so the cleanup is silent.
    let _ = run(std::process::Command::new("git")
        .arg("--git-dir")
        .arg(&target.bare_git_dir)
        .args(["worktree", "prune"])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null()));
    Ok(RemoveWorktreeOutcome::RemovedViaFallback)
}

/// `std::fs::remove_dir_all` for a run that an interrupt ends: it stops at the
/// next entry, where dying on the spot would have stopped it.
fn remove_dir_all(
    path: &Path,
    interrupt: Option<&crate::git::cancel::CancelFlag>,
) -> std::io::Result<()> {
    #[cfg(unix)]
    if let Some(interrupt) = interrupt
        && path.symlink_metadata()?.is_dir()
    {
        let dir = Some(nix::dir::Type::Directory);
        remove_entry(nix::fcntl::AT_FDCWD, path.as_os_str(), dir, interrupt)?;
        interrupt.hold_if_cancelled();
        return Ok(());
    }
    #[cfg(not(unix))]
    let _ = interrupt;
    std::fs::remove_dir_all(path)
}

/// One entry and what is in it, by descriptor and without following links, as
/// std does it.
#[cfg(unix)]
fn remove_entry(
    parent: std::os::fd::BorrowedFd,
    name: &std::ffi::OsStr,
    kind: Option<nix::dir::Type>,
    interrupt: &crate::git::cancel::CancelFlag,
) -> nix::Result<()> {
    use nix::dir::{Dir, Type};
    use nix::errno::Errno;
    use nix::fcntl::OFlag;
    use nix::unistd::{UnlinkatFlags, unlinkat};
    use std::os::{fd::AsFd, unix::ffi::OsStrExt};

    interrupt.hold_if_cancelled();
    let flags = OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC;
    let dir = match kind {
        None | Some(Type::Directory) => {
            Dir::openat(parent, name, flags, nix::sys::stat::Mode::empty())
        }
        Some(_) => Err(Errno::ENOTDIR),
    };
    let mut dir = match dir {
        Err(Errno::ENOTDIR | Errno::ELOOP) => {
            return unlinkat(parent, name, UnlinkatFlags::NoRemoveDir);
        }
        dir => dir?,
    };
    for entry in dir.iter().collect::<nix::Result<Vec<_>>>()? {
        let name = entry.file_name().to_bytes();
        if name != b"." && name != b".." {
            let name = std::ffi::OsStr::from_bytes(name);
            match remove_entry(dir.as_fd(), name, entry.file_type(), interrupt) {
                // Someone else took it.
                Ok(()) | Err(Errno::ENOENT) => {}
                failed => return failed,
            }
        }
    }
    interrupt.hold_if_cancelled();
    unlinkat(parent, name, UnlinkatFlags::RemoveDir)
}

/// Remove the bare git directory for `target`, remove the project root
/// directory itself if empty, and clean up the trust DB entry.
///
/// **Never walks above `target.project_root`.** A previous version walked up
/// the parent chain removing empty directories, which could consume the
/// user's containing directory (e.g. `/tmp/sandbox/test/` after removing
/// `/tmp/sandbox/test/myrepo`). Anything above the project root is user
/// territory and must not be touched.
///
/// Trust DB cleanup is best-effort — failures to load or save the database
/// are swallowed because the repo is already gone at that point.
pub fn remove_bare_directory(
    target: &RepoTarget,
    interrupt: Option<&crate::git::cancel::CancelFlag>,
) -> Result<()> {
    if let Some(interrupt) = interrupt {
        interrupt.hold_if_cancelled();
    }
    // Tombstone the catalog entry while daft-id and the paths still exist —
    // removed repos stay addressable (`daft hooks jobs --repo`, re-clone by
    // name). Best-effort; if deletion fails below, the next in-repo command
    // resurrects the entry via lazy registration.
    crate::catalog::note_repo_removed(&target.bare_git_dir, &target.project_root);
    if target.bare_git_dir.exists() {
        remove_dir_all(&target.bare_git_dir, interrupt)
            .with_context(|| format!("rm -rf {} failed", target.bare_git_dir.display()))?;
    }
    // Remove project_root itself when empty (it is the layout boundary the
    // user identified by passing the path or running from inside it). Do NOT
    // walk to its parent — that's user-owned space.
    if target.project_root.exists() {
        let is_empty = std::fs::read_dir(&target.project_root)
            .map(|mut it| it.next().is_none())
            .unwrap_or(false);
        if is_empty {
            let _ = std::fs::remove_dir(&target.project_root);
        }
    }
    // Drop trust DB entry. Best-effort. `update_if` only rewrites the file when
    // `reset_repo` actually removed something; otherwise it leaves (and never
    // creates) the user's real `repos.json` (and tests that don't sandbox it).
    let _ = crate::hooks::TrustDatabase::update_if(|db| Ok(db.reset_repo(&target.bare_git_dir)));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serial_test::serial;
    use std::process::{Command, Stdio};

    fn init_repo(dir: &Path) {
        Command::new("git")
            .arg("init")
            .arg("-q")
            .arg(dir)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .unwrap();
    }

    #[test]
    fn resolve_repo_from_repo_root() {
        let tmp = tempfile::tempdir().unwrap();
        init_repo(tmp.path());
        let target = resolve_repo(Some(tmp.path())).unwrap();
        assert_eq!(target.project_root, tmp.path().canonicalize().unwrap());
        assert!(target.bare_git_dir.ends_with(".git"));
    }

    #[test]
    fn resolve_repo_from_subdirectory() {
        let tmp = tempfile::tempdir().unwrap();
        init_repo(tmp.path());
        let sub = tmp.path().join("nested/dir");
        std::fs::create_dir_all(&sub).unwrap();
        let target = resolve_repo(Some(&sub)).unwrap();
        assert_eq!(target.project_root, tmp.path().canonicalize().unwrap());
    }

    #[test]
    fn resolve_repo_errors_for_non_git_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let err = resolve_repo(Some(tmp.path())).unwrap_err().to_string();
        assert!(
            err.contains("not inside a Git repository"),
            "unexpected error: {err}"
        );
    }

    #[test]
    #[serial]
    fn resolve_repo_handles_relative_path_from_parent() {
        // Serial: this test mutates the process-global cwd (set_current_dir
        // below) to exercise relative-path resolution. Without joining the
        // global serial group it races any concurrent cwd-reading test — e.g.
        // checkout::timeline_tests, whose execute() reads cwd — flaking them
        // under a parallel run. Restoring cwd on the happy path is not enough;
        // the corruption is during the window, not after.
        // CI regression: `daft repo remove <relative-path>` from the parent
        // dir failed with "could not canonicalize <rel>/<rel>/.git" —
        // gitoxide's `repo.common_dir()` returned a path relative to the
        // *process* cwd, not relative to `start`, so the naive
        // `start.join(common_dir)` double-prefixed the directory.
        let tmp = tempfile::tempdir().unwrap();
        let canonical_tmp = tmp.path().canonicalize().unwrap();
        let repo_dir = canonical_tmp.join("myrepo");
        std::fs::create_dir(&repo_dir).unwrap();
        init_repo(&repo_dir);

        // Switch into the parent and pass a relative path to the repo
        // — the same shape a user types: `daft repo remove myrepo`.
        let prev_cwd = std::env::current_dir().unwrap();
        std::env::set_current_dir(&canonical_tmp).unwrap();
        let result = resolve_repo(Some(Path::new("myrepo")));
        // Restore before asserting so a panic doesn't leak cwd into other
        // tests in the same process.
        std::env::set_current_dir(prev_cwd).unwrap();

        let target = result.unwrap_or_else(|e| panic!("relative path failed: {e:#}"));
        assert_eq!(target.project_root, repo_dir);
        assert!(target.bare_git_dir.ends_with(".git"));
    }

    #[test]
    fn resolve_repo_errors_for_missing_path() {
        let err = resolve_repo(Some(Path::new("/definitely/does/not/exist/xyz123")))
            .unwrap_err()
            .to_string();
        assert!(err.contains("no such file or directory"), "{err}");
    }

    /// Initialize a repo at `dir` and create one initial commit. Returns when
    /// the initial commit is in place so worktrees can be checked out off it.
    fn init_repo_with_commit(dir: &Path) {
        init_repo(dir);
        std::fs::write(dir.join("README"), b"hi").unwrap();
        Command::new("git")
            .current_dir(dir)
            .args(["add", "."])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .unwrap();
        Command::new("git")
            .current_dir(dir)
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@t.com")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@t.com")
            .args(["commit", "-q", "-m", "init"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .unwrap();
    }

    #[test]
    fn enumerate_worktrees_returns_only_main_for_fresh_repo() {
        let tmp = tempfile::tempdir().unwrap();
        init_repo_with_commit(tmp.path());

        let target = resolve_repo(Some(tmp.path())).unwrap();
        let worktrees = enumerate_worktrees(&target).unwrap();
        assert_eq!(worktrees.len(), 1);
        assert_eq!(worktrees[0].path, tmp.path().canonicalize().unwrap());
    }

    #[test]
    fn enumerate_worktrees_lists_main_and_linked() {
        let tmp = tempfile::tempdir().unwrap();
        init_repo_with_commit(tmp.path());
        let wt = tmp.path().join("wt-feat");
        Command::new("git")
            .current_dir(tmp.path())
            .args(["worktree", "add", wt.to_str().unwrap(), "-b", "feat"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .unwrap();

        let target = resolve_repo(Some(tmp.path())).unwrap();
        let mut worktrees = enumerate_worktrees(&target).unwrap();
        worktrees.sort_by(|a, b| a.path.cmp(&b.path));
        assert_eq!(
            worktrees.len(),
            2,
            "expected 2 worktrees, got {worktrees:?}"
        );
        let branches: Vec<&str> = worktrees
            .iter()
            .map(|e| e.branch.as_deref().unwrap_or("<detached>"))
            .collect();
        assert!(
            branches.contains(&"feat"),
            "missing feat branch: {branches:?}"
        );
    }

    #[test]
    fn remove_bare_directory_removes_bare_and_empty_project_root_only() {
        let tmp = tempfile::tempdir().unwrap();
        let project = tmp.path().join("myrepo");
        std::fs::create_dir_all(&project).unwrap();
        Command::new("git")
            .arg("init")
            .arg("--bare")
            .arg("-q")
            .arg(project.join(".git"))
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .unwrap();
        let bare = project.join(".git");
        assert!(bare.exists());

        let target = RepoTarget {
            bare_git_dir: bare.clone(),
            project_root: project.clone(),
        };
        remove_bare_directory(&target, None).unwrap();
        assert!(!bare.exists(), "bare dir should be gone");
        assert!(!project.exists(), "empty project root should be cleaned up");
        assert!(
            tmp.path().exists(),
            "parent of project_root must NEVER be removed, even when empty"
        );
    }

    #[test]
    fn remove_bare_directory_does_not_delete_empty_parent_of_project_root() {
        // Critical regression test: an earlier implementation walked up the
        // parent chain removing empty directories, which could consume the
        // user's containing directory (e.g. /tmp/sandbox/test/ after removing
        // /tmp/sandbox/test/myrepo). Anything above project_root is user
        // territory.
        let tmp = tempfile::tempdir().unwrap();
        let parent = tmp.path().join("test");
        let project = parent.join("myrepo");
        std::fs::create_dir_all(&project).unwrap();
        Command::new("git")
            .arg("init")
            .arg("--bare")
            .arg("-q")
            .arg(project.join(".git"))
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .unwrap();
        let bare = project.join(".git");

        // `parent` contains only `myrepo/`, so it would become empty after
        // project_root removal — the bug under test.
        let target = RepoTarget {
            bare_git_dir: bare.clone(),
            project_root: project.clone(),
        };
        remove_bare_directory(&target, None).unwrap();

        assert!(!bare.exists(), "bare dir should be gone");
        assert!(!project.exists(), "empty project root should be removed");
        assert!(
            parent.exists(),
            "parent of project_root must NOT be removed even when empty after the operation \
             (would consume the user's containing directory)"
        );
    }

    #[test]
    fn remove_bare_directory_leaves_non_empty_parent_alone() {
        let tmp = tempfile::tempdir().unwrap();
        let project = tmp.path().join("myrepo");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::write(project.join("README"), b"hi").unwrap();
        Command::new("git")
            .arg("init")
            .arg("--bare")
            .arg("-q")
            .arg(project.join(".git"))
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .unwrap();
        let bare = project.join(".git");

        let target = RepoTarget {
            bare_git_dir: bare.clone(),
            project_root: project.clone(),
        };
        remove_bare_directory(&target, None).unwrap();
        assert!(!bare.exists());
        assert!(
            project.exists(),
            "non-empty project root must not be removed"
        );
    }

    /// Everything goes and nothing outside does, as with the one in std.
    #[cfg(unix)]
    #[test]
    fn an_interruptible_deletion_takes_the_tree_and_follows_no_link() {
        use crate::git::cancel::CancelFlag;
        use std::os::unix::fs::symlink;

        let tmp = tempfile::tempdir().unwrap();
        let outside = tmp.path().join("outside");
        std::fs::create_dir(&outside).unwrap();
        std::fs::write(outside.join("kept"), "").unwrap();
        let tree = tmp.path().join("tree");
        std::fs::create_dir_all(tree.join("a/b/c")).unwrap();
        for file in ["f", ".hidden", "a/f", "a/b/c/f"] {
            std::fs::write(tree.join(file), "").unwrap();
        }
        symlink(&outside, tree.join("a/link")).unwrap();
        symlink(tmp.path().join("nowhere"), tree.join("dangling")).unwrap();
        let flag = CancelFlag::new();

        remove_dir_all(&tree, Some(&flag)).unwrap();
        assert!(!tree.exists());
        assert!(outside.join("kept").exists());

        let link = tmp.path().join("link");
        symlink(&outside, &link).unwrap();
        remove_dir_all(&link, Some(&flag)).unwrap();
        assert!(link.symlink_metadata().is_err());
        assert!(outside.join("kept").exists());

        let missing = remove_dir_all(&tmp.path().join("missing"), Some(&flag)).unwrap_err();
        assert_eq!(missing.kind(), std::io::ErrorKind::NotFound);
    }

    /// Where std's refuses, this one does, for the same reason.
    #[cfg(unix)]
    #[test]
    fn an_interruptible_deletion_fails_where_the_one_in_std_does() {
        use crate::git::cancel::CancelFlag;
        use std::os::unix::fs::{PermissionsExt, symlink};

        type Setup = fn(&Path);
        let cases: [(&str, Setup); 6] = [
            ("a directory that can't be read", |tree| {
                std::fs::create_dir_all(tree.join("shut/in")).unwrap();
                let shut = std::fs::Permissions::from_mode(0o000);
                std::fs::set_permissions(tree.join("shut"), shut).unwrap();
            }),
            ("a directory that can't be written to", |tree| {
                std::fs::create_dir_all(tree.join("shut/in")).unwrap();
                let shut = std::fs::Permissions::from_mode(0o500);
                std::fs::set_permissions(tree.join("shut"), shut).unwrap();
            }),
            ("a deep tree", |tree| {
                std::fs::create_dir_all(tree.join(["d"; 200].join("/"))).unwrap();
            }),
            ("a file", |tree| std::fs::write(tree, "").unwrap()),
            ("a link to a directory", |tree| {
                symlink(tree.parent().unwrap(), tree).unwrap();
            }),
            ("nothing", |_| {}),
        ];
        for (case, setup) in cases {
            let outcome = |remove: &dyn Fn(&Path) -> std::io::Result<()>| {
                let tmp = tempfile::tempdir().unwrap();
                let tree = tmp.path().join("tree");
                setup(&tree);
                let result = remove(&tree).map_err(|e| e.raw_os_error());
                let left = tree.symlink_metadata().is_ok();
                let open = std::fs::Permissions::from_mode(0o700);
                let _ = std::fs::set_permissions(tree.join("shut"), open);
                (result, left)
            };
            let flag = CancelFlag::new();
            assert_eq!(
                outcome(&|tree| remove_dir_all(tree, Some(&flag))),
                outcome(&|tree| std::fs::remove_dir_all(tree)),
                "{case}"
            );
        }
    }

    /// What was a directory when it was listed and is a link by the time it is
    /// opened: the link goes, what it points at stays.
    #[cfg(unix)]
    #[test]
    fn a_link_swapped_in_for_a_directory_is_not_followed() {
        let tmp = tempfile::tempdir().unwrap();
        let outside = tmp.path().join("outside");
        std::fs::create_dir(&outside).unwrap();
        std::fs::write(outside.join("kept"), "").unwrap();
        let swapped = tmp.path().join("swapped");
        std::os::unix::fs::symlink(&outside, &swapped).unwrap();
        remove_entry(
            nix::fcntl::AT_FDCWD,
            swapped.as_os_str(),
            Some(nix::dir::Type::Directory),
            &crate::git::cancel::CancelFlag::new(),
        )
        .unwrap();
        assert!(swapped.symlink_metadata().is_err());
        assert!(outside.join("kept").exists());
    }

    /// Entries that vanish while they are being deleted are not a failure.
    #[cfg(unix)]
    #[test]
    fn two_deletions_of_one_tree_both_succeed() {
        use crate::git::cancel::CancelFlag;

        let tmp = tempfile::tempdir().unwrap();
        let tree = tmp.path().join("tree");
        for dir in 0..40 {
            let dir = tree.join(dir.to_string());
            std::fs::create_dir_all(&dir).unwrap();
            for file in 0..40 {
                std::fs::write(dir.join(file.to_string()), "").unwrap();
            }
        }
        let flag = CancelFlag::new();
        let remove = || match remove_dir_all(&tree, Some(&flag)) {
            // The other one had the root as well.
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => panic!("{e}"),
            _ => {}
        };
        std::thread::scope(|scope| {
            scope.spawn(remove);
            scope.spawn(remove);
        });
        assert!(!tree.exists());
    }

    /// An interrupt stops a deletion that is under way, as dying would have.
    #[cfg(unix)]
    #[test]
    fn an_interrupt_stops_a_deletion_at_the_next_entry() {
        use crate::git::cancel::CancelFlag;
        use std::sync::Arc;

        const FILES: usize = 2000;
        let stopped_midway = || {
            let tmp = tempfile::tempdir().unwrap();
            let tree = tmp.path().join("tree/deep");
            std::fs::create_dir_all(&tree).unwrap();
            for n in 0..FILES {
                std::fs::write(tree.join(n.to_string()), "").unwrap();
            }
            let first = std::fs::read_dir(&tree).unwrap().next().unwrap().unwrap();
            let flag = Arc::new(CancelFlag::new());
            let (on_worker, root) = (Arc::clone(&flag), tmp.path().join("tree"));
            std::thread::spawn(move || remove_dir_all(&root, Some(&on_worker)));
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
            while first.path().exists() && std::time::Instant::now() < deadline {}
            flag.escalate();
            let left = || std::fs::read_dir(&tree).map_or(0, |dir| dir.count());
            std::thread::sleep(std::time::Duration::from_millis(100));
            let after = left();
            std::thread::sleep(std::time::Duration::from_millis(300));
            after > 0 && left() == after
        };
        // A loaded machine can finish it before this thread gets to interrupt.
        assert!((0..10).any(|_| stopped_midway()));
    }

    /// The fallback that deletes the directory by hand is not for a run that
    /// is being interrupted.
    #[test]
    fn an_interrupted_run_never_reaches_the_fallback_deletion() {
        use crate::git::cancel::CancelFlag;

        let remove = |flag: CancelFlag, wait: u64| {
            let tmp = tempfile::tempdir().unwrap();
            let worktree = tmp.path().join("wt");
            std::fs::create_dir(&worktree).unwrap();
            let target = RepoTarget {
                bare_git_dir: tmp.path().join("not-a-repo.git"),
                project_root: tmp.path().to_path_buf(),
            };
            let (path, (tx, rx)) = (worktree.clone(), std::sync::mpsc::channel());
            std::thread::spawn(move || {
                // Git can't remove it: without an interrupt the fallback does.
                let removed = remove_worktree_filesystem(&target, &path, Some(&flag));
                let _ = tx.send(removed.is_ok());
            });
            let returned = rx.recv_timeout(std::time::Duration::from_secs(wait));
            (returned.ok(), worktree.exists())
        };
        assert_eq!(remove(CancelFlag::new(), 30), (Some(true), false));
        let interrupted = CancelFlag::new();
        interrupted.escalate();
        assert_eq!(remove(interrupted, 1), (None, true));
    }

    #[test]
    fn remove_worktree_filesystem_deletes_dir_and_runs_git_remove() {
        let tmp = tempfile::tempdir().unwrap();
        init_repo_with_commit(tmp.path());

        let wt = tmp.path().join("wt-feat");
        Command::new("git")
            .current_dir(tmp.path())
            .args(["worktree", "add", wt.to_str().unwrap(), "-b", "feat"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .unwrap();
        assert!(wt.exists(), "worktree was not created");

        let target = resolve_repo(Some(tmp.path())).unwrap();
        let outcome = remove_worktree_filesystem(&target, &wt, None).unwrap();
        assert!(matches!(
            outcome,
            RemoveWorktreeOutcome::Removed | RemoveWorktreeOutcome::RemovedViaFallback
        ));
        assert!(!wt.exists(), "worktree should have been removed");
    }
}
