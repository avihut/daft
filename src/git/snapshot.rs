//! Carrying uncommitted changes: apply first, clear the source last (#1082).
//!
//! A [`Snapshot`] holds a worktree's uncommitted changes in a commit
//! `git stash apply` accepts, without touching the worktree, the index or the
//! stash list. The source keeps everything until git says that it's applied, so a
//! refused apply, a failing hook or a killed daft leaves nothing to restore.
//!
//! The clear has two rules, and the code follows from them:
//!
//! 1. Nothing is cleared unless the target is proven to be the worktree that was
//!    named, and git says that the changes were applied there. Whether all of them
//!    were, after a merge driver, isn't checked. See [`Snapshot::copy_to`], the only
//!    way to a clear being [`Snapshot::move_to`].
//! 2. The clear writes over and removes only paths the snapshot holds. Everything
//!    else is created where nothing is, without overwriting. Its one known gap is
//!    in [`Snapshot::clear`].

use super::op_state;
use crate::utils::git_command_at;
use anyhow::{Context, Result, bail};
use std::collections::{BTreeSet, HashSet};
use std::io::{BufRead, BufReader, Seek, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};
use tempfile::TempPath;

/// How long to wait for the git process that holds the index lock.
const LOCK_WAIT: Duration = Duration::from_secs(10);

/// What there was to carry.
pub enum Changes {
    /// The worktree is clean.
    None,
    /// It isn't, but git can't save what makes it dirty.
    Unsaveable,
    Taken(Snapshot),
}

/// What clearing the source came to.
#[derive(Debug, PartialEq)]
pub enum Cleared {
    Yes,
    /// Nothing in the source was touched, for this reason.
    Untouched(String),
    /// git failed while it was clearing, for this reason.
    Interrupted(String),
}

/// A worktree's uncommitted changes, as a commit, and the trees to check it by.
pub struct Snapshot {
    worktree: PathBuf,
    /// Where daft was started: git keeps that directory while it clears.
    cwd: PathBuf,
    head: String,
    /// The tracked files, as they are in the worktree and in the index.
    tracked: String,
    index: String,
    /// The untracked files, or `None` when there are none.
    untracked: Option<String>,
    commit: String,
}

impl Snapshot {
    /// Snapshot the worktree `dir` is in. `cwd` is where daft was started.
    pub fn take(dir: &Path, cwd: &Path) -> Result<Changes> {
        Self::take_between(dir, cwd, || ())
    }

    /// [`Self::take`], with a step after git has saved the tracked files.
    fn take_between(dir: &Path, cwd: &Path, between: impl FnOnce()) -> Result<Changes> {
        let worktree = git_path(dir, "--show-toplevel")?;
        let git = |args: &[&str]| line(git(&worktree, None).args(args));

        // Empty when no tracked file changed, submodules aside.
        let stash = git(&["stash", "create"])?;
        between();
        let untracked = untracked_tree(&worktree)?;
        if stash.is_empty() && untracked.is_none() {
            return Ok(match is_dirty(&worktree)? {
                true => Changes::Unsaveable,
                false => Changes::None,
            });
        }

        // From the stash alone when there is one: HEAD can move meanwhile.
        let head = match stash.as_str() {
            "" => git(&["rev-parse", "HEAD"])?,
            stash => git(&["rev-parse", &format!("{stash}^1")])?,
        };
        let (tracked, index) = match stash.as_str() {
            "" => (head.clone(), head.clone()),
            stash => (stash.to_string(), format!("{stash}^2")),
        };
        let tracked = git(&["rev-parse", &format!("{tracked}^{{tree}}")])?;
        let index = git(&["rev-parse", &format!("{index}^{{tree}}")])?;

        // The shape of a stash: HEAD, the index, and the untracked files. git stash
        // does without an identity too.
        let commit = |tree: &str, parents: &[&str]| {
            let mut commit = self::git(&worktree, None);
            commit.args(["-c", "user.name=daft", "-c", "user.email=daft@localhost"]);
            commit.args(["commit-tree", "-m", "daft: carried changes", tree]);
            line(commit.args(parents.iter().flat_map(|parent| ["-p", *parent])))
        };
        let index_commit = commit(&index, &[&head])?;
        let commit = match &untracked {
            None => commit(&tracked, &[&head, &index_commit])?,
            Some(tree) => commit(&tracked, &[&head, &index_commit, &commit(tree, &[])?])?,
        };
        Ok(Changes::Taken(Self {
            cwd: cwd.to_path_buf(),
            worktree,
            head,
            tracked,
            index,
            untracked,
            commit,
        }))
    }

    /// The worktree the changes come from.
    pub fn worktree(&self) -> &Path {
        &self.worktree
    }

    /// Apply the changes in the worktree at `target`. A refusal can leave part
    /// of them there.
    ///
    /// What git finds at `target` has to be the worktree registered there, and not
    /// the source. From a directory that isn't a worktree any more git finds another,
    /// and applies the changes to that; and where they already are, applying them
    /// does nothing and succeeds.
    pub fn copy_to(&self, target: &Path) -> Result<()> {
        let found = git_path(target, "--git-dir")?;
        let registered = registered(&git_path(&self.worktree, "--git-common-dir")?, target);
        if !same_dir(&found, &registered)
            || !same_dir(&git_path(target, "--show-toplevel")?, target)
            || same_dir(&found, &git_path(&self.worktree, "--git-dir")?)
        {
            bail!(
                "'{}' is not another worktree of this repository",
                target.display()
            );
        }
        line(git(target, None).args(["stash", "apply", &self.commit])).map(drop)
    }

    /// Apply the changes in the worktree at `target`, and then take them out of
    /// the one they came from.
    pub fn move_to(&self, target: &Path) -> Result<Cleared> {
        self.copy_to(target).map(|()| self.clear())
    }

    /// The submodules and embedded repositories in the source that have changes
    /// of their own: git can't save those, so they stay.
    pub fn left_behind(&self) -> Result<Vec<PathBuf>> {
        let ours = git_path(&self.worktree, "--git-common-dir")?;
        let all = self.names(None, &["diff-files", "--ignore-submodules=none"])?;
        let files = self.names(None, &["diff-files"])?;
        let mut left: Vec<_> = all.difference(&files).cloned().collect();
        // A file that a repository replaced is in both lists.
        let changed = self.names(None, &["diff-files", "--diff-filter=T"])?;
        let root = &self.worktree;
        let is_dir = |p: &&PathBuf| root.join(p).symlink_metadata().is_ok_and(|m| m.is_dir());
        left.extend(changed.iter().filter(is_dir).cloned());
        for path in untracked(&self.worktree)?.split(|byte| *byte == 0) {
            let path = gix::path::from_byte_slice(path.strip_suffix(b"/").unwrap_or_default())
                .expect("well-formed UTF-8 on windows");
            let repo = self.worktree.join(path);
            // A worktree of this repository is in the source, and not of it.
            if !path.as_os_str().is_empty()
                && !same_dir(&git_path(&repo, "--git-common-dir")?, &ours)
                && is_dirty(&repo)?
            {
                left.push(path.to_path_buf());
            }
        }
        left.sort();
        left.dedup();
        Ok(left)
    }

    /// Take the changes out of the worktree they came from, if it still holds
    /// exactly them.
    ///
    /// git does the checking and the clearing, and overwrites only what the
    /// snapshot holds. First a checkout from the snapshot to HEAD, without the
    /// paths the snapshot lacks: it verifies every path before it writes the first,
    /// and touches no other. (What it overwrites in between it doesn't see, as in
    /// any checkout: an edit of a carried file in that instant, tracked or not, is lost.)
    /// Then the paths it lacks, created where nothing is: a checkout would take
    /// away what is there if git ignores it, or if it is a repository.
    ///
    /// Nothing can be staged or committed meanwhile, because a git process of ours
    /// holds the index lock.
    fn clear(&self) -> Cleared {
        match IndexLock::hold(&self.worktree) {
            Ok(lock) => self.clear_with(lock, || ()),
            Err(e) => Cleared::Untouched(format!("its index can't be locked: {e:#}")),
        }
    }

    /// Clear under `lock`, with a step after the checks and before the checkout.
    fn clear_with(&self, mut lock: IndexLock, between: impl FnOnce()) -> Cleared {
        let checkout = match self.check() {
            Ok(checkout) => checkout,
            Err(e) => return Cleared::Untouched(format!("{e:#}")),
        };
        between();
        if let Err(e) = self.intact(&checkout).and_then(|()| lock.held()) {
            return Cleared::Untouched(format!("{e:#}"));
        }
        if let Err(e) = line(self.checkout(&checkout, &[])) {
            // A refusal and a failure halfway look the same, so look at the source.
            return match self.intact(&checkout) {
                Ok(()) => Cleared::Untouched(format!("{e:#}")),
                Err(_) => Cleared::Interrupted(format!("{e:#}")),
            };
        }
        // Whatever came of putting files back, the index has to match the rest.
        let restored = self.restore(&checkout);
        let written = self.write_index(&checkout, &mut lock);
        match written
            .and(restored)
            .and_then(|()| self.check_removed(&checkout))
        {
            Ok(()) => Cleared::Yes,
            Err(e) => Cleared::Interrupted(format!("{e:#}")),
        }
    }

    /// Check what git's checkout doesn't, and prepare it: an index that holds
    /// the snapshot, and the snapshot as one tree.
    fn check(&self) -> Result<Checkout> {
        // Clearing now would leave the operation to be concluded without them.
        if let Some(op) = op_state::probe_op_state(&self.worktree) {
            bail!("it is {}", op.kind.label());
        }
        if line(git(&self.worktree, None).args(["rev-parse", "HEAD"]))? != self.head {
            bail!("its HEAD moved meanwhile");
        }
        let path = line(git(&self.worktree, None).args(["rev-parse", "--git-path", "index"]))?;
        let index = self.worktree.join(path);
        let scratch = copy_of(&index)?;
        let git = |args: &[&str]| line(git(&self.worktree, Some(&scratch)).args(args));
        if git(&["write-tree"])? != self.index {
            bail!("changes were staged or unstaged meanwhile");
        }
        git(&["read-tree", "--reset", &self.tracked])?;
        if let Some(untracked) = &self.untracked {
            let list = ["ls-tree", "-r", "-z", untracked];
            let files = output(self::git(&self.worktree, None).args(list), &[])?;
            let add = ["update-index", "-z", "--index-info"];
            output(self::git(&self.worktree, Some(&scratch)).args(add), &files)?;
        }
        // Reports what differs from the snapshot; the checkout decides.
        let _ = git(&["update-index", "-q", "--refresh"]);
        // git's snapshot has a staged file that isn't in the worktree any more. HEAD
        // doesn't have it either, so there is nothing to do about it.
        let added = [
            "diff-index",
            "--cached",
            "--no-renames",
            "--diff-filter=A",
            &self.head,
        ];
        let added = self.names(Some(&scratch), &added)?;
        let missing = self.names(Some(&scratch), &["diff-files", "--diff-filter=DT"])?;
        self.forget(&scratch, added.intersection(&missing))?;
        let from = git(&["write-tree"])?;
        self.prepare(index, scratch, from)
    }

    /// The paths that differ, says this git command of `index`.
    fn names(&self, index: Option<&Path>, diff: &[&str]) -> Result<HashSet<PathBuf>> {
        let mut list = git(&self.worktree, index);
        list.args(&diff[..1])
            .args(["-z", "--name-only", "--ignore-submodules=all"]);
        let names = output(list.args(&diff[1..]), &[])?;
        let names = names
            .split(|byte| *byte == 0)
            .filter(|name| !name.is_empty());
        Ok(names.map(to_path).collect())
    }

    /// Take `paths` out of `index`.
    fn forget<'a>(&self, index: &Path, paths: impl Iterator<Item = &'a PathBuf>) -> Result<()> {
        let forget = ["update-index", "-z", "--force-remove", "--stdin"];
        output(
            git(&self.worktree, Some(index)).args(forget),
            &joined(paths),
        )
        .map(drop)
    }

    /// Sort the paths that change by what may happen to them.
    fn prepare(&self, index: PathBuf, scratch: TempPath, from: String) -> Result<Checkout> {
        let list = |args: &[&str]| output(git(&self.worktree, None).args(args), &[]);
        let next = copy_of(&index)?;
        line(git(&self.worktree, Some(&next)).args(["read-tree", "--reset", &self.head]))?;

        // What is in a repository is not in the snapshot, so neither is that.
        let listed = list(&["ls-tree", "-r", "-z", &from])?;
        let files = listed.split(|byte| *byte == 0);
        let files = files.filter(|file| !file.starts_with(b"160000"));
        let names = files.filter_map(|file| file.splitn(2, |byte| *byte == b'\t').nth(1));
        let held: HashSet<_> = names.map(to_path).collect();

        let [mut carried, mut removed] = [HashSet::new(), HashSet::new()];
        let [mut restored, mut submodules] = [BTreeSet::new(), BTreeSet::new()];
        let diff = list(&["diff-tree", "-r", "-z", "--no-renames", &from, &self.head])?;
        let mut fields = diff.split(|byte| *byte == 0);
        while let (Some(modes), Some(name)) = (fields.next(), fields.next()) {
            let mut modes = modes.split(|byte| *byte == b' ');
            match (modes.next(), modes.next()) {
                (Some(b":160000"), Some(b"000000" | b"160000")) => false,
                (_, Some(b"000000")) => removed.insert(to_path(name)),
                (Some(b":000000"), Some(b"160000")) => submodules.insert(to_path(name)),
                (Some(b":000000" | b":160000"), _) => restored.insert(to_path(name)),
                _ => false,
            };
            carried.insert(to_path(name));
        }

        // Where case doesn't count, git has the old and the new name of one file.
        // Removing the one removes the other, so that has to be created again.
        let id = |path: &PathBuf| identity(&self.worktree.join(path));
        let gone: HashSet<_> = removed.iter().filter_map(id).collect();
        let twin = |path: &&PathBuf| id(path).is_some_and(|id| gone.contains(&id));
        let twins: HashSet<_> = held.difference(&removed).filter(twin).cloned().collect();
        let twin_ids: HashSet<_> = twins.iter().filter_map(id).collect();
        removed.retain(|path| id(path).is_none_or(|id| !twin_ids.contains(&id)));
        carried.extend(twins.iter().cloned());
        restored.extend(twins);

        // The rest is written with the attributes in it, and it would come last.
        if let Some(path) = restored.iter().find(|p| p.ends_with(".gitattributes")) {
            bail!("git needs '{}' to write the rest", path.display());
        }

        let most = copy_of(&next)?;
        self.forget(&most, restored.union(&submodules))?;
        let to = line(git(&self.worktree, Some(&most)).arg("write-tree"))?;
        Ok(Checkout {
            index,
            scratch,
            next,
            from,
            to,
            held,
            carried,
            removed,
            restored,
            submodules,
        })
    }

    /// The checkout from the snapshot to HEAD, less what the snapshot lacks.
    fn checkout(&self, checkout: &Checkout, flags: &[&str]) -> Command {
        let mut cmd = git(&self.worktree, Some(&checkout.scratch));
        cmd.args(["read-tree", "-m", "-u", "--no-recurse-submodules"])
            .args(flags)
            .args([&checkout.from, &checkout.to]);
        if self.cwd.is_dir() {
            cmd.current_dir(&self.cwd);
        }
        cmd
    }

    /// Create what the snapshot lacks. Without `-f`, git overwrites nothing.
    fn restore(&self, checkout: &Checkout) -> Result<()> {
        let mut create = git(&self.worktree, Some(&checkout.next));
        create.args(["checkout-index", "-z", "--stdin"]);
        let created = output(&mut create, &joined(self.lacked(checkout))).map(drop);
        created.context("not everything could be put back")
    }

    /// What has to be created. A submodule whose directory is there doesn't.
    fn lacked<'a>(&self, checkout: &'a Checkout) -> impl Iterator<Item = &'a PathBuf> {
        let lacks = |path: &&PathBuf| {
            let meta = self.worktree.join(path).symlink_metadata();
            !meta.is_ok_and(|meta| meta.is_dir())
        };
        let submodules = checkout.submodules.iter().filter(lacks);
        checkout.restored.iter().chain(submodules)
    }

    /// Whether the source still holds exactly what is carried.
    fn intact(&self, checkout: &Checkout) -> Result<()> {
        line(self.checkout(checkout, &["--dry-run"])).context("it is not as it was carried")?;
        // A checkout writes a missing file without asking: it isn't there to lose.
        let edited = self.names(Some(&checkout.scratch), &["diff-files"])?;
        if let Some(path) = edited.intersection(&checkout.carried).next() {
            bail!("'{}' is not as it was carried", path.display());
        }
        let mut lacked = self.lacked(checkout);
        match lacked.find_map(|path| self.in_the_way(path, &checkout.held)) {
            Some(path) => bail!("'{}' is in the way", path.display()),
            None => Ok(()),
        }
    }

    /// What stands where `path` has to be created, if the snapshot lacks it.
    fn in_the_way(&self, path: &Path, held: &HashSet<PathBuf>) -> Option<PathBuf> {
        let mut at = PathBuf::new();
        for part in path {
            at.push(part);
            let full = self.worktree.join(&at);
            match full.symlink_metadata() {
                Err(_) => return None,
                Ok(meta) if !meta.is_dir() => return (!held.contains(&at)).then_some(at),
                // Nothing is created in a repository or another worktree.
                Ok(_) if full.join(".git").exists() => return Some(at),
                Ok(_) => {}
            }
        }
        // A directory. The snapshot has to hold everything in it.
        let Ok(entries) = self.worktree.join(&at).read_dir() else {
            return Some(at);
        };
        // git puts nothing over an empty directory either.
        let mut entries = entries.peekable();
        if entries.peek().is_none() {
            return Some(at);
        }
        entries.find_map(|entry| match entry {
            Ok(entry) => self.in_the_way(&at.join(entry.file_name()), held),
            Err(_) => Some(at.clone()),
        })
    }

    /// git only warns about a file it can't remove, and exits 0.
    fn check_removed(&self, checkout: &Checkout) -> Result<()> {
        let nothing = HashSet::new();
        let mut removed = checkout.removed.iter();
        match removed.find(|path| self.in_the_way(path, &nothing).as_ref() == Some(path)) {
            Some(path) => bail!("'{}' is still there", path.display()),
            None => Ok(()),
        }
    }

    /// Replace the index by the checkout's own, which has what it wrote, read to HEAD.
    /// Ours to replace: we hold its lock.
    fn write_index(&self, checkout: &Checkout, lock: &mut IndexLock) -> Result<()> {
        let index = |args: &[&str]| line(git(&self.worktree, Some(&checkout.scratch)).args(args));
        index(&["read-tree", "--reset", &self.head])?;
        let _ = index(&["update-index", "-q", "--refresh"]);
        lock.held()?;
        std::fs::rename(&checkout.scratch, &checkout.index).context("Failed to write the index")?;
        Ok(())
    }
}

/// Whether the worktree `dir` is in has uncommitted changes of any kind.
pub fn is_dirty(dir: &Path) -> Result<bool> {
    let status = ["status", "--porcelain", "--untracked-files=normal"];
    Ok(!output(git(dir, None).args(status), &[])?.is_empty())
}

/// A path as git prints it.
fn to_path(name: &[u8]) -> PathBuf {
    gix::path::from_byte_slice(name)
        .expect("well-formed UTF-8 on windows")
        .into()
}

/// `paths` as git reads them.
fn joined<'a>(paths: impl Iterator<Item = &'a PathBuf>) -> Vec<u8> {
    let mut joined = Vec::new();
    for path in paths {
        joined.extend_from_slice(
            &gix::path::into_bstr(path.as_path())
                .expect("prefix path doesn't contain ill-formed UTF-8"),
        );
        joined.push(0);
    }
    joined
}

/// The directory git names for `dir`.
fn git_path(dir: &Path, which: &str) -> Result<PathBuf> {
    line(git(dir, None).args(["rev-parse", which])).map(|path| dir.join(path))
}

/// The git directory of the worktree registered at `path`. The main worktree isn't
/// registered; its git directory is the common one.
fn registered(common: &Path, path: &Path) -> PathBuf {
    // The thing itself, not what it leads to: that can be another worktree.
    let here = identity(path);
    let is_there = |git_dir: &PathBuf| {
        let file = std::fs::read_to_string(git_dir.join("gitdir")).unwrap_or_default();
        let dot_git = git_dir.join(file.trim_end_matches(['\r', '\n']));
        here.is_some() && dot_git.parent().and_then(identity) == here
    };
    let entries = common.join("worktrees").read_dir().into_iter().flatten();
    let mut git_dirs = entries.flatten().map(|entry| entry.path());
    git_dirs.find(is_there).unwrap_or_else(|| common.into())
}

/// Which file it is, whatever it is called.
#[cfg(unix)]
fn identity(path: &Path) -> Option<impl Eq + std::hash::Hash + use<>> {
    use std::os::unix::fs::MetadataExt;
    path.symlink_metadata()
        .ok()
        .map(|meta| (meta.dev(), meta.ino()))
}

#[cfg(not(unix))]
fn identity(path: &Path) -> Option<impl Eq + std::hash::Hash + use<>> {
    path.canonicalize().ok()
}

/// Whether `a` and `b` are one directory, however they are spelled.
pub fn same_dir(a: &Path, b: &Path) -> bool {
    let identity = |path: &Path| identity(&path.canonicalize().ok()?);
    identity(a).is_some() && identity(a) == identity(b)
}

/// What a clear needs to know.
struct Checkout {
    index: PathBuf,
    /// An index of the snapshot, and one of HEAD.
    scratch: TempPath,
    next: TempPath,
    /// The trees git's checkout goes from and to.
    from: String,
    to: String,
    /// The files the snapshot holds.
    held: HashSet<PathBuf>,
    /// Of the paths that change: all, those that go, and those to be created,
    /// files and submodules.
    carried: HashSet<PathBuf>,
    removed: HashSet<PathBuf>,
    restored: BTreeSet<PathBuf>,
    submodules: BTreeSet<PathBuf>,
}

/// The untracked files of `worktree`, and its embedded repositories, which end in
/// a slash.
fn untracked(worktree: &Path) -> Result<Vec<u8>> {
    let list = ["ls-files", "-o", "-z", "--exclude-standard"];
    output(git(worktree, None).args(list), &[])
}

/// The untracked files of `worktree` as a tree, or `None` if there are none.
/// An embedded repository can't be in one.
fn untracked_tree(worktree: &Path) -> Result<Option<String>> {
    let listed = untracked(worktree)?;
    let files: Vec<&[u8]> = listed
        .split_inclusive(|byte| *byte == 0)
        .filter(|path| !path.ends_with(b"/\0"))
        .collect();
    if files.is_empty() {
        return Ok(None);
    }
    let dir = tempfile::tempdir()?;
    let index = dir.path().join("index");
    let add = ["update-index", "-z", "--add", "--remove", "--stdin"];
    output(git(worktree, Some(&index)).args(add), &files.concat())?;
    line(git(worktree, Some(&index)).arg("write-tree")).map(Some)
}

/// A copy of `index` beside it.
fn copy_of(index: &Path) -> Result<TempPath> {
    let dir = index.parent().context("The index has no directory")?;
    let copy = tempfile::Builder::new()
        .prefix("daft-index-")
        .tempfile_in(dir)?
        .into_temp_path();
    std::fs::copy(index, &copy).context("Failed to copy the index")?;
    Ok(copy)
}

/// git in `dir`, with `index` instead of the worktree's own.
fn git(dir: &Path, index: Option<&Path>) -> Command {
    let mut cmd = git_command_at(dir);
    if let Some(index) = index {
        cmd.env("GIT_INDEX_FILE", index);
    }
    cmd
}

/// Run `cmd`, and return what it wrote to stdout, without its newline.
fn line(mut cmd: impl std::borrow::BorrowMut<Command>) -> Result<String> {
    let out = output(cmd.borrow_mut(), &[])?;
    let out = String::from_utf8_lossy(&out);
    Ok(out.trim_end_matches(['\r', '\n']).to_string())
}

fn output(cmd: &mut Command, stdin: &[u8]) -> Result<Vec<u8>> {
    let mut input = tempfile::tempfile()?;
    input.write_all(stdin)?;
    input.rewind()?;
    let out = cmd.stdin(input).output().context("Failed to execute git")?;
    if out.status.success() {
        return Ok(out.stdout);
    }
    // `git stash apply` reports conflicts on stdout only.
    match String::from_utf8_lossy(&out.stderr).trim() {
        "" => bail!("the changes conflict with what is there"),
        stderr => bail!("{stderr}"),
    }
}

/// A git process that holds a worktree's index lock. git made the lock and git
/// removes it, also when daft dies: the process then reads the end of its input.
struct IndexLock(Child);

impl IndexLock {
    fn hold(worktree: &Path) -> Result<Self> {
        // checkout-index takes the lock before it reads a path, or dies. So its
        // complaint about a path that can't exist says that it has the lock; that
        // a lock file exists would not, as it can be anybody's.
        let nowhere = format!("daft-{}", uuid::Uuid::now_v7());
        let mut lock = Self(
            git(worktree, None)
                .args(["checkout-index", "-u", "--stdin"])
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::piped())
                .spawn()
                .context("Failed to execute git")?,
        );
        let said = BufReader::new(lock.0.stderr.take().context("git has no stderr")?);
        lock.tell(&nowhere);
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for line in said.lines().map_while(Result::ok) {
                let _ = tx.send(line);
            }
        });
        let deadline = Instant::now() + LOCK_WAIT;
        let mut complaint = None;
        while let Ok(line) = rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            if line.contains(&nowhere) {
                return Ok(lock);
            }
            complaint.get_or_insert(line);
        }
        bail!(complaint.unwrap_or_else(|| "git did not answer".to_string()))
    }

    /// Somebody may have ended the process, and with it the lock.
    fn held(&mut self) -> Result<()> {
        match self.0.try_wait() {
            Ok(None) => Ok(()),
            _ => bail!("the lock of its index was lost"),
        }
    }

    /// Best effort: a process that is gone can't be told anything.
    fn tell(&mut self, line: &str) {
        if let Some(stdin) = &mut self.0.stdin {
            let _ = writeln!(stdin, "{line}").and_then(|()| stdin.flush());
        }
    }
}

impl Drop for IndexLock {
    fn drop(&mut self) {
        // It dies of a badly quoted path, and so without writing the index.
        self.tell("\"");
        drop(self.0.stdin.take());
        let deadline = Instant::now() + LOCK_WAIT;
        while matches!(self.0.try_wait(), Ok(None)) {
            if Instant::now() > deadline {
                let _ = self.0.kill();
                let _ = self.0.wait();
                return;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    /// A repository with a source and a target worktree, and changes of every
    /// kind in the source.
    struct Repo {
        dir: tempfile::TempDir,
    }

    impl Repo {
        fn new() -> Self {
            let repo = Self {
                dir: tempfile::tempdir().unwrap(),
            };
            fs::create_dir(repo.source()).unwrap();
            repo.git(&["init", "-q", "-b", "main"]);
            // No identity on purpose: git stash does without one.
            for (key, value) in [
                ("user.useConfigOnly", "true"),
                ("commit.gpgsign", "false"),
                ("core.hooksPath", "/nonexistent"),
                ("core.excludesFile", "/nonexistent"),
            ] {
                repo.git(&["config", key, value]);
            }
            for file in ["f", "g", "h", "gone"] {
                repo.write(file, file);
            }
            repo.write(".gitignore", "*.log\n");
            repo.git(&["add", "."]);
            repo.commit("one");
            repo.git(&["worktree", "add", "-q", "-b", "other", "../target"]);
            fs::remove_file(repo.path("gone")).unwrap();
            repo.write("f", "CARRIED");
            repo.write("u", "CARRIED-U");
            repo.write("staged", "ST");
            repo.git(&["add", "staged"]);
            repo
        }
        fn source(&self) -> PathBuf {
            self.dir.path().join("source")
        }
        fn target(&self) -> PathBuf {
            self.dir.path().join("target")
        }
        fn path(&self, file: &str) -> PathBuf {
            self.source().join(file)
        }
        fn write(&self, file: &str, content: &str) {
            let path = self.path(file);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, content).unwrap();
        }
        fn read(&self, file: &str) -> String {
            fs::read_to_string(self.path(file)).unwrap_or_default()
        }
        fn try_git(&self, args: &[&str]) -> Result<String> {
            line(git(&self.source(), None).args(args))
        }
        fn git(&self, args: &[&str]) -> String {
            self.try_git(args)
                .unwrap_or_else(|e| panic!("{args:?}: {e}"))
        }
        fn commit(&self, message: &str) {
            let ident = ["-c", "user.name=T", "-c", "user.email=t@t"];
            self.git(&[&ident[..], &["commit", "-q", "-m", message]].concat());
        }
        fn snapshot(&self) -> Snapshot {
            match Snapshot::take(&self.source(), &self.source()).unwrap() {
                Changes::Taken(snapshot) => snapshot,
                _ => panic!("there are changes to take"),
            }
        }
        fn applied(&self) -> Snapshot {
            let snapshot = self.snapshot();
            snapshot.copy_to(&self.target()).unwrap();
            snapshot
        }
        fn in_target(&self, file: &str) -> String {
            fs::read_to_string(self.target().join(file)).unwrap_or_default()
        }
        fn hold(&self) -> IndexLock {
            IndexLock::hold(&self.source()).unwrap()
        }
        fn lock(&self) -> PathBuf {
            self.path(".git/index.lock")
        }
        /// Nothing of daft's is left in the git directory.
        fn assert_tidy(&self) {
            let left = fs::read_dir(self.path(".git")).unwrap();
            let left: Vec<_> = left.map(|f| f.unwrap().file_name()).collect();
            assert!(!self.lock().exists(), "{left:?}");
            let ours = |f: &std::ffi::OsString| f.to_string_lossy().contains("daft-index");
            assert!(!left.iter().any(ours), "{left:?}");
            assert_eq!(
                self.git(&["stash", "list"]),
                "",
                "the stash is never written"
            );
        }
    }

    #[test]
    fn a_move_takes_everything_and_leaves_what_it_does_not_hold() {
        let repo = Repo::new();
        repo.write("x.log", "IGNORED");
        repo.write("new/x.log", "IGNORED-TOO");
        repo.write("new/y", "Y");
        repo.git(&["init", "-q", "embedded"]);
        repo.write("embedded/e", "E");
        repo.git(&["worktree", "add", "-q", "-b", "nested", "wt/nested"]);
        repo.write("wt/nested/own", "N");
        let before = repo.git(&["status", "--porcelain"]);
        let snapshot = repo.applied();
        assert_eq!(
            repo.git(&["status", "--porcelain"]),
            before,
            "taking it touches nothing"
        );

        assert_eq!(snapshot.clear(), Cleared::Yes);
        for (file, content) in [
            ("f", "CARRIED"),
            ("u", "CARRIED-U"),
            ("staged", "ST"),
            ("new/y", "Y"),
        ] {
            assert_eq!(repo.in_target(file), content);
        }
        assert_eq!(repo.read("f"), "f");
        for file in ["u", "staged", "new/y"] {
            assert!(!repo.path(file).exists(), "{file}");
        }
        for (file, content) in [
            ("x.log", "IGNORED"),
            ("new/x.log", "IGNORED-TOO"),
            ("embedded/e", "E"),
            ("wt/nested/own", "N"),
        ] {
            assert_eq!(repo.read(file), content);
        }
        assert_eq!(repo.git(&["diff", "--cached", "--name-only"]), "");
        repo.assert_tidy();
    }

    /// Every kind of edit, in the one window that is left: after daft's checks,
    /// before git's checkout. `true`: it is in what is carried, so the source is
    /// left alone. `false`: it isn't, so the source is cleared around it.
    #[test]
    fn an_edit_after_the_checks_stays_in_the_source() {
        type Edit = (&'static str, bool, fn(&Repo), fn(&Repo) -> bool);
        let edits: [Edit; 12] = [
            (
                "the carried file",
                true,
                |r| r.write("f", "LATER"),
                |r| r.read("f") == "LATER",
            ),
            (
                "the carried file, same size and mtime",
                true,
                |r| {
                    let mtime = fs::metadata(r.path("f")).unwrap().modified().unwrap();
                    r.write("f", "CARRIEX");
                    let file = fs::File::options().write(true).open(r.path("f")).unwrap();
                    file.set_modified(mtime).unwrap();
                },
                |r| r.read("f") == "CARRIEX",
            ),
            (
                "the carried untracked file",
                true,
                |r| r.write("u", "L"),
                |r| r.read("u") == "L",
            ),
            (
                "the carried file deleted",
                true,
                |r| fs::remove_file(r.path("f")).unwrap(),
                |r| !r.path("f").exists(),
            ),
            (
                "the carried untracked file deleted",
                true,
                |r| fs::remove_file(r.path("u")).unwrap(),
                |r| !r.path("u").exists(),
            ),
            (
                "a file where the changes have none",
                true,
                |r| r.write("gone", "NEW"),
                |r| r.read("gone") == "NEW",
            ),
            (
                "the untracked file became a directory",
                true,
                |r| {
                    fs::remove_file(r.path("u")).unwrap();
                    r.write("u/in", "DEEP");
                },
                |r| r.read("u/in") == "DEEP",
            ),
            (
                "another tracked file",
                false,
                |r| r.write("g", "LATER"),
                |r| r.read("g") == "LATER",
            ),
            (
                "a new file",
                false,
                |r| r.write("n", "NEW"),
                |r| r.read("n") == "NEW",
            ),
            (
                "a new directory",
                false,
                |r| r.write("d/n", "NEW"),
                |r| r.read("d/n") == "NEW",
            ),
            (
                "another file deleted",
                false,
                |r| fs::remove_file(r.path("h")).unwrap(),
                |r| !r.path("h").exists(),
            ),
            (
                "staging and committing, which the lock refuses",
                false,
                |r| {
                    r.write("g", "STAGED");
                    assert!(r.try_git(&["add", "g"]).is_err());
                    let ident = ["-c", "user.name=T", "-c", "user.email=t@t"];
                    let commit = [&ident[..], &["commit", "-qam", "mine"]].concat();
                    assert!(r.try_git(&commit).is_err());
                },
                |r| r.read("g") == "STAGED",
            ),
        ];
        for (name, is_carried, edit, kept) in edits {
            let repo = Repo::new();
            let index = repo.git(&["ls-files", "-s"]);
            let cleared = repo.applied().clear_with(repo.hold(), || edit(&repo));
            assert!(kept(&repo), "{name}: lost");
            match is_carried {
                true => {
                    assert!(
                        matches!(cleared, Cleared::Untouched(_)),
                        "{name}: {cleared:?}"
                    );
                    assert_eq!(repo.git(&["ls-files", "-s"]), index, "{name}");
                    assert_eq!(repo.read("staged"), "ST", "{name}");
                }
                false => {
                    assert_eq!(cleared, Cleared::Yes, "{name}");
                    assert_eq!(repo.read("f"), "f", "{name}");
                }
            }
            assert_eq!(repo.in_target("f"), "CARRIED", "{name}");
            repo.assert_tidy();
        }
    }

    /// What git's checkout would not notice, and daft checks under the lock.
    #[test]
    fn a_change_of_the_index_or_head_leaves_the_source_alone() {
        type Edit = (&'static str, fn(&Repo));
        let edits: [Edit; 3] = [
            ("its HEAD moved", |r| r.commit("mine")),
            ("staged", |r| {
                // In no file any more, only in the index.
                r.write("g", "ONLY-STAGED");
                r.git(&["add", "g"]);
                r.write("g", "g");
            }),
            ("staged", |r| {
                r.git(&["reset", "-q", "staged"]);
            }),
        ];
        for (why, edit) in edits {
            let repo = Repo::new();
            let snapshot = repo.applied();
            edit(&repo);
            let before = (
                repo.git(&["status", "--porcelain"]),
                repo.git(&["ls-files", "-s"]),
            );
            match snapshot.clear() {
                Cleared::Untouched(said) => assert!(said.contains(why), "{said}"),
                cleared => panic!("{why}: {cleared:?}"),
            }
            let after = (
                repo.git(&["status", "--porcelain"]),
                repo.git(&["ls-files", "-s"]),
            );
            assert_eq!(before, after);
            repo.assert_tidy();
        }
    }

    /// Cleared in the middle of a merge, the next commit would conclude it
    /// without the other side.
    #[test]
    fn an_operation_in_progress_is_not_cleared() {
        let repo = Repo::new();
        let snapshot = repo.applied();
        fs::write(
            repo.path(".git/MERGE_HEAD"),
            repo.git(&["rev-parse", "HEAD"]),
        )
        .unwrap();
        let cleared = snapshot.clear();
        assert!(
            matches!(&cleared, Cleared::Untouched(why) if why.starts_with("it is ")),
            "{cleared:?}"
        );
        assert_eq!(
            (repo.read("f"), repo.read("u")),
            ("CARRIED".into(), "CARRIED-U".into())
        );
        repo.assert_tidy();
    }

    /// A lock file that exists says nothing about whose it is, and not every git
    /// command that would lock says at once that it couldn't.
    #[test]
    fn a_busy_index_is_not_cleared_and_keeps_its_lock() {
        let repo = Repo::new();
        let snapshot = repo.applied();
        fs::write(repo.lock(), "somebody else's").unwrap();
        let cleared = snapshot.clear();
        // What git says first; last it says to remove the lock by hand.
        let Cleared::Untouched(why) = cleared else {
            panic!("{cleared:?}")
        };
        assert!(
            why.contains("index.lock") && !why.contains("remove"),
            "{why}"
        );
        assert_eq!(repo.read("f"), "CARRIED");
        assert_eq!(fs::read_to_string(repo.lock()).unwrap(), "somebody else's");
    }

    /// The process that holds the lock outlives daft by one read: its input ends
    /// with daft. Dropped, killed or told, it leaves no lock and the same index.
    #[test]
    fn the_index_lock_goes_with_daft() {
        let repo = Repo::new();
        let index = fs::read(repo.path(".git/index")).unwrap();
        let ends: [fn(IndexLock); 2] = [drop, |mut lock| {
            // What a killed daft leaves behind: the end of its input.
            drop(lock.0.stdin.take());
            lock.0.wait().unwrap();
        }];
        for end in ends {
            let lock = IndexLock::hold(&repo.source()).unwrap();
            assert!(repo.try_git(&["add", "u"]).is_err(), "the lock is held");
            end(lock);
            assert!(!repo.lock().exists());
        }
        assert_eq!(repo.git(&["ls-files", "u"]), "");
        repo.git(&["status"]);
        assert_eq!(
            fs::read(repo.path(".git/index")).unwrap().len(),
            index.len()
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_parent_swapped_for_a_symlink_deletes_nothing_outside() {
        let repo = Repo::new();
        repo.write("new/a", "SAME");
        repo.write("../elsewhere/a", "SAME");
        let cleared = repo.applied().clear_with(repo.hold(), || {
            fs::rename(repo.path("new"), repo.path("../moved")).unwrap();
            std::os::unix::fs::symlink("../elsewhere", repo.path("new")).unwrap();
        });
        assert!(matches!(cleared, Cleared::Untouched(_)), "{cleared:?}");
        assert_eq!(repo.read("../elsewhere/a"), "SAME");
    }

    /// `git reset --hard` and then `git clean` would delete `secret`: the
    /// snapshot doesn't hold it, and nothing ignores it once `.gitignore` is back.
    #[test]
    fn what_a_carried_gitignore_hides_survives() {
        let repo = Repo::new();
        repo.write(".gitignore", "*.log\nsecret\n");
        repo.write("secret", "KEEP");
        assert_eq!(repo.applied().clear(), Cleared::Yes);
        assert_eq!(repo.read(".gitignore"), "*.log\n");
        assert_eq!(repo.read("secret"), "KEEP");
    }

    #[test]
    fn a_clear_that_fails_midway_does_not_say_untouched() {
        let repo = Repo::new();
        let snapshot = repo.applied();
        fs::create_dir_all(repo.path(".git/info")).unwrap();
        repo.write(".git/info/attributes", "f filter=x\n");
        repo.git(&["config", "filter.x.required", "true"]);
        repo.git(&["config", "filter.x.clean", "cat"]);
        // git learns that it can't write `f` back only when it does.
        repo.git(&["config", "filter.x.smudge", "false"]);
        let cleared = snapshot.clear();
        assert!(matches!(cleared, Cleared::Interrupted(_)), "{cleared:?}");
        assert_eq!(repo.in_target("f"), "CARRIED");
        repo.assert_tidy();
    }

    /// The same, when all it had done was to put back a file the changes delete.
    #[test]
    fn a_clear_that_only_restored_a_file_does_not_say_untouched() {
        let repo = Repo::new();
        repo.git(&["reset", "-q", "--hard"]);
        fs::remove_file(repo.path("u")).unwrap();
        for file in ["g", "h"] {
            fs::remove_file(repo.path(file)).unwrap();
        }
        let snapshot = repo.applied();
        fs::create_dir_all(repo.path(".git/info")).unwrap();
        repo.write(".git/info/attributes", "h filter=x\n");
        repo.git(&["config", "filter.x.required", "true"]);
        repo.git(&["config", "filter.x.smudge", "false"]);
        let cleared = snapshot.clear();
        assert_eq!(repo.read("g"), "g");
        assert!(matches!(cleared, Cleared::Interrupted(_)), "{cleared:?}");
    }

    /// git only warns about an untracked file it can't remove.
    #[cfg(unix)]
    #[test]
    fn a_file_that_cannot_be_removed_is_not_called_cleared() {
        use std::os::unix::fs::PermissionsExt;
        for tracked in [false, true] {
            let repo = Repo::new();
            if tracked {
                repo.write("dir/file", "one");
                repo.git(&["add", "dir/file"]);
                repo.commit("dir");
            }
            repo.write("dir/file", "MINE");
            let snapshot = repo.snapshot();
            let mode = |mode| {
                fs::set_permissions(repo.path("dir"), fs::Permissions::from_mode(mode)).unwrap()
            };
            mode(0o555);
            let cleared = snapshot.clear();
            mode(0o755);
            // Root can remove it all the same.
            if repo.read("dir/file") == "MINE" {
                assert!(
                    matches!(cleared, Cleared::Interrupted(_)),
                    "{tracked}: {cleared:?}"
                );
            }
            repo.assert_tidy();
        }
    }

    /// A directory in HEAD where the snapshot has a file is not a file left.
    #[test]
    fn a_directory_that_comes_back_is_not_a_file_left_behind() {
        let repo = Repo::new();
        repo.write("dir/file", "one");
        repo.git(&["add", "dir/file"]);
        repo.commit("dir");
        fs::remove_dir_all(repo.path("dir")).unwrap();
        repo.write("dir", "now a file");
        assert_eq!(repo.snapshot().clear(), Cleared::Yes);
        assert_eq!(repo.read("dir/file"), "one");
    }

    /// Its git child killed, anybody can stage: that index is not daft's to replace.
    #[test]
    fn a_lock_that_is_lost_is_not_relied_on() {
        for before_the_checks in [false, true] {
            let repo = Repo::new();
            let snapshot = repo.applied();
            let mut lock = IndexLock::hold(&repo.source()).unwrap();
            lock.0.kill().unwrap();
            lock.0.wait().unwrap();
            // SIGKILL leaves git's lock file, as it does for any git command.
            let _ = fs::remove_file(repo.lock());
            let staged = |repo: &Repo| {
                repo.write("g", "ONLY-STAGED");
                repo.git(&["add", "g"]);
                repo.write("g", "g");
            };
            if before_the_checks {
                staged(&repo);
            }
            let cleared = snapshot.clear_with(lock, || {
                if !before_the_checks {
                    staged(&repo);
                }
            });
            assert!(matches!(cleared, Cleared::Untouched(_)), "{cleared:?}");
            assert_eq!(repo.git(&["show", ":g"]), "ONLY-STAGED");
            assert_eq!(repo.read("f"), "CARRIED");
        }
    }

    /// A commit while the snapshot is taken: what is applied must not reverse it.
    #[cfg(unix)]
    #[test]
    fn a_commit_while_it_is_taken_is_not_reversed_in_the_target() {
        let repo = Repo::new();
        let old = repo.git(&["rev-parse", "HEAD"]);
        let taken = Snapshot::take_between(&repo.source(), &repo.source(), || {
            repo.write("g", "COMMITTED");
            repo.git(&["add", "g"]);
            repo.commit("g");
        });
        let Changes::Taken(snapshot) = taken.unwrap() else {
            panic!("there are changes to take")
        };
        assert_eq!(snapshot.head, old);
        line(git(&repo.target(), None).args(["merge", "-q", "--ff-only", "main"])).unwrap();
        snapshot.copy_to(&repo.target()).unwrap();
        assert_eq!(repo.in_target("g"), "COMMITTED");
        assert!(matches!(snapshot.clear(), Cleared::Untouched(_)));
    }

    #[test]
    fn the_directory_daft_was_started_in_is_kept() {
        let repo = Repo::new();
        repo.write("new/sub/u", "U");
        let cwd = repo.path("new/sub");
        let Changes::Taken(snapshot) = Snapshot::take(&cwd, &cwd).unwrap() else {
            panic!("there are changes to take")
        };
        snapshot.copy_to(&repo.target()).unwrap();
        assert_eq!(snapshot.clear(), Cleared::Yes);
        assert!(cwd.is_dir() && !repo.path("new/sub/u").exists());
        assert_eq!(repo.in_target("new/sub/u"), "U");
    }

    /// Applying the changes where they are has nothing to do, and succeeds. From a
    /// directory that isn't a worktree, git finds another.
    #[test]
    fn the_target_is_another_worktree_of_this_repository() {
        let repo = Repo::new();
        repo.git(&["worktree", "add", "-q", "-b", "third", "../third"]);
        repo.git(&["clone", "-q", "--shared", ".", "../clone"]);
        repo.git(&["add", "-A"]);
        let snapshot = repo.snapshot();
        let at = |path: &str| repo.source().join(path);
        for plain in ["plain", "../third/plain", "../target/plain"] {
            fs::create_dir(at(plain)).unwrap();
        }
        let mut wrong = vec![".", "./", "../source", "plain", "../third/plain"];
        wrong.extend(["../target/plain", "../clone", "missing", ".git"]);
        // A copy of the source: its path is another, its index and HEAD are not.
        repo.git(&["worktree", "add", "-q", "-b", "linked", "../linked"]);
        fs::write(at("../linked/f"), "LINKED").unwrap();
        line(git(&at("../linked"), None).args(["add", "f"])).unwrap();
        fs::create_dir(at("../copy")).unwrap();
        fs::copy(at("../linked/.git"), at("../copy/.git")).unwrap();
        let Changes::Taken(linked) = Snapshot::take(&at("../linked"), &repo.source()).unwrap()
        else {
            panic!("there are changes to take")
        };
        assert!(linked.copy_to(&at("../copy")).is_err());
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink("source", at("../link")).unwrap();
            wrong.push("../link");
        }
        for path in wrong {
            assert!(snapshot.copy_to(&at(path)).is_err(), "{path}");
        }
        for path in ["../third", "../target", "../clone"] {
            let status = git(&at(path), None)
                .args(["status", "--porcelain"])
                .output();
            assert!(status.unwrap().stdout.is_empty(), "{path} was touched");
        }
        #[cfg(unix)]
        {
            // A link where a worktree was: to where it was moved, and to another.
            fs::rename(at("../third"), at("../moved")).unwrap();
            std::os::unix::fs::symlink("target", at("../third")).unwrap();
            assert!(snapshot.copy_to(&at("../third")).is_err());
            fs::remove_file(at("../third")).unwrap();
            std::os::unix::fs::symlink("moved", at("../third")).unwrap();
            assert!(snapshot.copy_to(&at("../third")).is_ok());
        }
        assert!(snapshot.copy_to(&repo.target()).is_ok());
    }

    /// git calls a file modified without looking, if the index has another size.
    #[test]
    fn the_index_has_what_the_checkout_wrote() {
        for (attributes, config) in [
            ("*.bat text eol=crlf\n", ""),
            ("", "core.autocrlf"),
            ("*.bat ident\n", ""),
        ] {
            for edited in [true, false] {
                let name = format!("{attributes:?} {config} {edited}");
                let repo = Repo::new();
                repo.git(&["reset", "-q", "--hard"]);
                if !config.is_empty() {
                    repo.git(&["config", config, "true"]);
                }
                repo.write(".gitattributes", attributes);
                repo.write("x.bat", "$Id$\nb\n");
                repo.git(&["add", ".gitattributes", "x.bat"]);
                repo.commit("a file that git writes in another size");
                let target = ["reset", "-q", "--hard", "main"];
                line(git(&repo.target(), None).args(target)).unwrap();
                match edited {
                    true => repo.write("x.bat", "$Id$\nb\nc\n"),
                    false => fs::remove_file(repo.path("x.bat")).unwrap(),
                }
                let snapshot = repo.applied();
                assert_eq!(snapshot.clear(), Cleared::Yes, "{name}");
                assert_eq!(repo.git(&["status", "--porcelain"]), "", "{name}");
            }
        }
    }

    /// As a reset does, the clear takes away what a sparse checkout leaves out.
    #[test]
    fn a_file_outside_a_sparse_checkout_stays_outside() {
        let repo = Repo::new();
        repo.git(&["reset", "-q", "--hard"]);
        for file in ["in/x", "out/x"] {
            repo.write(file, "x");
        }
        repo.git(&["add", "in", "out"]);
        repo.commit("two directories");
        let target = ["reset", "-q", "--hard", "main"];
        line(git(&repo.target(), None).args(target)).unwrap();
        repo.git(&["sparse-checkout", "set", "in"]);
        repo.write("out/x", "CARRIED");
        repo.git(&["add", "--sparse", "out/x"]);
        assert_eq!(repo.applied().clear(), Cleared::Yes);
        assert_eq!(repo.in_target("out/x"), "CARRIED");
        assert!(!repo.path("out/x").exists());
        assert_eq!(repo.git(&["status", "--porcelain"]), "");
        assert_eq!(repo.git(&["ls-files", "-t", "out/x"]), "S out/x");
    }

    /// git writes the rest with what a `.gitattributes` says, so it can't come last.
    #[test]
    fn a_gitattributes_to_put_back_ends_as_a_copy() {
        for (attributes, how) in [
            (".gitattributes", "rm"),
            ("d/.gitattributes", "git rm"),
            (".gitattributes", "mv"),
        ] {
            let repo = Repo::new();
            repo.git(&["reset", "-q", "--hard"]);
            repo.write(attributes, "*.txt text eol=crlf\n");
            repo.write("d/f.txt", "a\r\nb\r\n");
            repo.git(&["add", attributes, "d/f.txt"]);
            repo.commit("attributes");
            let target = ["reset", "-q", "--hard", "main"];
            line(git(&repo.target(), None).args(target)).unwrap();
            repo.write("d/f.txt", "a\r\nb\r\nc\r\n");
            match how {
                "rm" => fs::remove_file(repo.path(attributes)).unwrap(),
                "git rm" => drop(repo.git(&["rm", "-q", attributes])),
                _ => drop(repo.git(&["mv", attributes, "was"])),
            }
            let before = repo.git(&["status", "--porcelain"]);
            match repo.applied().clear() {
                Cleared::Untouched(why) => assert!(why.contains(attributes), "{how}: {why}"),
                cleared => panic!("{attributes}, {how}: {cleared:?}"),
            }
            assert_eq!(repo.read("d/f.txt"), "a\r\nb\r\nc\r\n", "{how}");
            assert_eq!(repo.git(&["status", "--porcelain"]), before, "{how}");
        }
    }

    /// git on macOS records a worktree's name composed, however it was given.
    #[test]
    fn a_target_is_found_however_its_name_is_composed() {
        let repo = Repo::new();
        let target = repo.dir.path().join("cafe\u{301}");
        repo.git(&[
            "worktree",
            "add",
            "-q",
            "-b",
            "nfd",
            target.to_str().unwrap(),
        ]);
        repo.snapshot().copy_to(&target).unwrap();
        assert_eq!(fs::read_to_string(target.join("f")).unwrap(), "CARRIED");
    }

    /// git puts no file over an empty directory, so the clear doesn't begin.
    #[test]
    fn an_empty_directory_where_a_file_goes_back_is_in_the_way() {
        for inside in ["", "empty"] {
            let repo = Repo::new();
            repo.git(&["rm", "-q", "--cached", "g"]);
            fs::remove_file(repo.path("g")).unwrap();
            fs::create_dir_all(repo.path("g").join(inside)).unwrap();
            let before = repo.git(&["status", "--porcelain"]);
            match repo.applied().clear() {
                Cleared::Untouched(why) => assert!(why.contains("is in the way"), "{why}"),
                cleared => panic!("{inside:?}: {cleared:?}"),
            }
            assert_eq!(repo.git(&["status", "--porcelain"]), before);
            assert!(repo.path("g").join(inside).is_dir());
        }
    }

    /// A repository where a file was is named as staying behind, once.
    #[test]
    fn a_repository_in_place_of_a_file_is_named() {
        for dirty in [false, true] {
            let repo = Repo::new();
            fs::remove_file(repo.path("g")).unwrap();
            repo.git(&["init", "-q", "g"]);
            repo.write("g/x", "x");
            repo.git(&["-C", "g", "add", "x"]);
            let ident = ["-c", "user.name=T", "-c", "user.email=t@t"];
            repo.git(&[&ident[..], &["-C", "g", "commit", "-q", "-m", "x"]].concat());
            if dirty {
                repo.write("g/x", "EDITED");
            }
            let left = repo.snapshot().left_behind().unwrap();
            assert_eq!(left, vec![PathBuf::from("g")], "{dirty}");
        }
    }

    /// HEAD has `way`, the changes delete it, and this is there instead. git's
    /// checkout would take all of these away.
    #[test]
    fn what_stands_in_the_way_of_a_restored_path_is_not_cleared_away() {
        type Way = (&'static str, fn(&Repo));
        let ways: [Way; 8] = [
            ("way/x", |r| r.write("way/x", "KEEP")),
            ("way", |r| r.write("way", "KEEP")),
            ("way/w", |r| {
                r.git(&["init", "-q", "way"]);
                r.write("way/w", "KEEP");
            }),
            ("way/staged", |r| {
                let ident = ["-c", "user.name=T", "-c", "user.email=t@t"];
                r.git(&["init", "-q", "way"]);
                r.write("way/staged", "KEEP");
                let empty = ["-C", "way", "commit", "-q", "--allow-empty", "-m", "e"];
                r.git(&[&ident[..], &empty].concat());
                r.git(&["-c", "advice.addEmbeddedRepo=false", "add", "-f", "way"]);
            }),
            ("way/own", |r| {
                r.git(&["worktree", "add", "-q", "-b", "nested", "way"]);
                r.write("way/own", "KEEP");
            }),
            ("deep/w", |r| {
                r.git(&["init", "-q", "deep"]);
                r.write("deep/w", "KEEP");
            }),
            ("deep", |r| r.write("deep", "KEEP")),
            ("deep/er", |r| r.write("deep/er", "KEEP")),
        ];
        for (kept, put) in ways {
            for excluded in [true, false] {
                let repo = Repo::new();
                repo.write("way", "HEAD");
                repo.write("deep/er/file", "HEAD");
                repo.git(&["add", "-f", "way", "deep"]);
                repo.commit("way");
                repo.git(&["rm", "-q", "-r", "way", "deep"]);
                if excluded {
                    fs::create_dir_all(repo.path(".git/info")).unwrap();
                    repo.write(".git/info/exclude", "/way\n/deep\n");
                }
                put(&repo);
                let before = repo.git(&["status", "--porcelain"]);
                let snapshot = repo.snapshot();
                let cleared = snapshot.clear();
                let has = |tree: &str| {
                    let content =
                        repo.try_git(&["show", &format!("{}{tree}:{kept}", snapshot.commit)]);
                    content.is_ok_and(|content| content == "KEEP")
                };
                if has("") || has("^3") {
                    assert_eq!(cleared, Cleared::Yes, "{kept} {excluded}");
                } else {
                    assert_eq!(repo.read(kept), "KEEP", "{kept} {excluded}: {cleared:?}");
                    assert!(
                        matches!(cleared, Cleared::Untouched(_)),
                        "{kept}: {cleared:?}"
                    );
                    assert_eq!(repo.git(&["status", "--porcelain"]), before);
                }
            }
        }
    }

    /// One path in every state in which a clear once lost something: what HEAD has
    /// there, what the index has, what is on the disk, and whether git ignores it.
    #[test]
    fn no_state_of_a_path_loses_content() {
        let ident = ["-c", "user.name=T", "-c", "user.email=t@t"];
        let disks = ["ignored files", "files", "repository", "worktree"];
        let states = ["file", "link"].into_iter().flat_map(|head| {
            let indexes = ["absent", "gitlink", "dir"].into_iter();
            indexes.flat_map(move |index| disks.map(move |disk| (head, index, disk)))
        });
        for ((head, index, disk), excluded) in states.flat_map(|s| [(s, true), (s, false)]) {
            let name = format!("{head}, {index}, {disk}, {excluded}");
            let repo = Repo::new();
            let blob = repo.git(&["hash-object", "-w", "f"]);
            let add = |mode: &str, id: &str, path: &str| {
                let entry = format!("{mode},{id},{path}");
                repo.git(&["update-index", "--add", "--cacheinfo", &entry]);
            };
            add(if head == "file" { "100644" } else { "120000" }, &blob, "p");
            repo.commit("p");
            repo.git(&["update-index", "--force-remove", "p"]);
            fs::create_dir_all(repo.path(".git/info")).unwrap();
            let ignored = if disk == "ignored files" {
                "/p/x\n/p/in\n"
            } else {
                ""
            };
            let all = if excluded { "/p\n" } else { "" };
            repo.write(".git/info/exclude", &format!("{ignored}{all}"));
            let mut id = blob.clone();
            match disk {
                "repository" => {
                    repo.git(&["init", "-q", "p"]);
                    let empty = ["-C", "p", "commit", "-q", "--allow-empty", "-m", "e"];
                    repo.git(&[&ident[..], &empty].concat());
                    id = repo.git(&["-C", "p", "rev-parse", "HEAD"]);
                }
                "worktree" => drop(repo.git(&["worktree", "add", "-q", "-b", "nested", "p"])),
                _ => {}
            }
            for file in ["p/x", "p/in"] {
                repo.write(file, "KEEP");
            }
            match index {
                "gitlink" => add("160000", &id, "p"),
                "dir" => add("100644", &blob, "p/in"),
                _ => {}
            }
            let snapshot = repo.snapshot();
            let before = repo.git(&["ls-files", "-s"]);
            let cleared = snapshot.clear();
            for file in ["p/x", "p/in"] {
                let saved = ["", "^3"].iter().any(|tree| {
                    let blob = format!("{}{tree}:{file}", snapshot.commit);
                    repo.try_git(&["show", &blob])
                        .is_ok_and(|content| content == "KEEP")
                });
                assert!(
                    saved || repo.read(file) == "KEEP",
                    "{name}: lost {file}: {cleared:?}"
                );
            }
            if let Cleared::Untouched(_) = cleared {
                assert_eq!(repo.git(&["ls-files", "-s"]), before, "{name}");
                assert!(
                    ["x", "in"]
                        .iter()
                        .all(|f| repo.read(&format!("p/{f}")) == "KEEP")
                );
            } else {
                assert_eq!(cleared, Cleared::Yes, "{name}");
            }
        }
    }

    /// At no moment: not before the checks, not after them, and not while git
    /// checks out.
    #[cfg(unix)]
    #[test]
    fn a_deleted_file_that_comes_back_is_not_overwritten() {
        use std::os::unix::fs::PermissionsExt;
        for moment in [
            "before the checks",
            "after the checks",
            "during the checkout",
        ] {
            let repo = Repo::new();
            repo.write("build.log", "HEAD");
            repo.git(&["add", "-f", "build.log"]);
            repo.commit("log");
            fs::remove_file(repo.path("build.log")).unwrap();
            let snapshot = repo.applied();
            if moment == "before the checks" {
                repo.write("build.log", "LATE");
            }
            if moment == "during the checkout" {
                // git runs this when it writes `f`.
                let smudge = repo.dir.path().join("smudge");
                fs::write(&smudge, "#!/bin/sh\ncat\nprintf LATE > build.log\n").unwrap();
                fs::set_permissions(&smudge, fs::Permissions::from_mode(0o755)).unwrap();
                fs::create_dir_all(repo.path(".git/info")).unwrap();
                repo.write(".git/info/attributes", "f filter=x\n");
                repo.git(&["config", "filter.x.smudge", smudge.to_str().unwrap()]);
            }
            let cleared = snapshot.clear_with(repo.hold(), || {
                if moment == "after the checks" {
                    repo.write("build.log", "LATE");
                }
            });
            assert_eq!(repo.read("build.log"), "LATE", "{moment}: {cleared:?}");
            assert_ne!(cleared, Cleared::Yes, "{moment}");
            if moment == "during the checkout" {
                // Everything else is cleared, and the index says so.
                assert_eq!(repo.git(&["status", "--porcelain"]), " M build.log");
            } else {
                assert!(
                    matches!(cleared, Cleared::Untouched(_)),
                    "{moment}: {cleared:?}"
                );
            }
            repo.assert_tidy();
        }
    }

    /// git's snapshot then has both names, where the disk has one file.
    #[test]
    fn a_rename_of_the_case_alone_is_undone() {
        for edited in [false, true] {
            let repo = Repo::new();
            repo.write("Case", "HEAD");
            repo.git(&["add", "Case"]);
            repo.commit("case");
            repo.git(&["mv", "Case", "case"]);
            if edited {
                repo.write("case", "EDITED");
            }
            let cleared = repo.snapshot().clear();
            assert_eq!(cleared, Cleared::Yes, "{edited}");
            assert_eq!(repo.git(&["status", "--porcelain"]), "", "{edited}");
            let names = fs::read_dir(repo.source()).unwrap();
            let names: Vec<_> = names.map(|f| f.unwrap().file_name()).collect();
            assert!(names.contains(&"Case".into()), "{names:?}");
            assert_eq!(repo.read("Case"), "HEAD");
        }
    }

    /// `git rm --cached` of a submodule leaves its directory, and so does the clear.
    #[test]
    fn a_submodule_that_comes_back_needs_no_directory() {
        for with_dir in [true, false] {
            let repo = Repo::new();
            let ident = ["-c", "user.name=T", "-c", "user.email=t@t"];
            repo.git(&["init", "-q", "sub"]);
            repo.write("sub/w", "KEEP");
            let empty = ["-C", "sub", "commit", "-q", "--allow-empty", "-m", "e"];
            repo.git(&[&ident[..], &empty].concat());
            repo.git(&["-c", "advice.addEmbeddedRepo=false", "add", "sub"]);
            repo.commit("sub");
            repo.git(&["rm", "-q", "--cached", "sub"]);
            if !with_dir {
                fs::remove_dir_all(repo.path("sub")).unwrap();
            }
            assert_eq!(repo.snapshot().clear(), Cleared::Yes);
            assert_eq!(repo.git(&["diff", "--cached", "--name-only"]), "");
            assert!(repo.path("sub").is_dir());
            assert_eq!(repo.read("sub/w"), if with_dir { "KEEP" } else { "" });
        }
    }

    /// A submodule that was added stays where it is.
    #[test]
    fn a_submodule_that_goes_is_not_a_file_left_behind() {
        let repo = Repo::new();
        repo.git(&["init", "-q", "sub"]);
        let ident = ["-c", "user.name=T", "-c", "user.email=t@t"];
        let empty = ["-C", "sub", "commit", "-q", "--allow-empty", "-m", "e"];
        repo.git(&[&ident[..], &empty].concat());
        repo.git(&["-c", "advice.addEmbeddedRepo=false", "add", "sub"]);
        assert_eq!(repo.snapshot().clear(), Cleared::Yes);
        assert_eq!(repo.git(&["status", "--porcelain"]), "?? sub/");
        assert!(repo.path("sub/.git").is_dir());
    }

    /// git's snapshot has them, and the worktree doesn't.
    #[test]
    fn staged_files_that_were_deleted_are_not_taken_for_edits() {
        let repo = Repo::new();
        for file in ["n", "dir/n"] {
            repo.write(file, "NEW");
        }
        repo.git(&["add", "n", "dir"]);
        fs::remove_file(repo.path("n")).unwrap();
        fs::remove_dir_all(repo.path("dir")).unwrap();
        repo.write("dir", "a file where it was");
        assert_eq!(repo.snapshot().clear(), Cleared::Yes);
        assert_eq!(repo.git(&["status", "--porcelain"]), "");
    }

    /// Two tracked files with one inode are not two names of one file.
    #[cfg(unix)]
    #[test]
    fn hard_links_lose_nothing() {
        let repo = Repo::new();
        repo.write("a", "SAME");
        fs::hard_link(repo.path("a"), repo.path("b")).unwrap();
        fs::write(repo.path("../outside"), "").unwrap();
        fs::remove_file(repo.path("../outside")).unwrap();
        fs::hard_link(repo.path("a"), repo.path("../outside")).unwrap();
        repo.git(&["add", "a", "b"]);
        repo.commit("links");
        // `b` goes, and `c` is a third name of what stays.
        fs::hard_link(repo.path("a"), repo.path("c")).unwrap();
        repo.git(&["rm", "-q", "--cached", "b"]);
        let snapshot = repo.snapshot();
        assert_eq!(snapshot.clear(), Cleared::Yes);
        assert_eq!(
            (repo.read("a"), repo.read("b")),
            ("SAME".into(), "SAME".into())
        );
        assert_eq!(repo.read("../outside"), "SAME");
        assert_eq!(repo.git(&["status", "--porcelain"]), "");
        assert_eq!(
            repo.git(&["show", &format!("{}^3:c", snapshot.commit)]),
            "SAME"
        );
        // And an edit through the other name is an edit of both.
        repo.write("f", "AGAIN");
        fs::hard_link(repo.path("a"), repo.path("c")).unwrap();
        let cleared = repo.snapshot().clear_with(repo.hold(), || {
            let mut file = fs::File::options()
                .append(true)
                .open(repo.path("a"))
                .unwrap();
            file.write_all(b"LATE").unwrap();
        });
        assert!(matches!(cleared, Cleared::Untouched(_)), "{cleared:?}");
        assert_eq!(repo.read("a"), "SAMELATE");
    }

    /// What the changes hold themselves is not in the way.
    #[cfg(unix)]
    #[test]
    fn a_file_a_directory_and_a_link_that_took_each_others_place_are_undone() {
        let repo = Repo::new();
        repo.write("dir/in", "HEAD");
        std::os::unix::fs::symlink("f", repo.path("link")).unwrap();
        repo.git(&["add", "dir", "link"]);
        repo.commit("kinds");
        fs::remove_file(repo.path("g")).unwrap();
        repo.write("g/now/a directory", "X");
        fs::remove_dir_all(repo.path("dir")).unwrap();
        repo.write("dir", "now a file");
        fs::remove_file(repo.path("link")).unwrap();
        repo.write("link/now a directory", "X");
        fs::remove_file(repo.path("h")).unwrap();
        std::os::unix::fs::symlink("f", repo.path("h")).unwrap();
        assert_eq!(repo.snapshot().clear(), Cleared::Yes);
        assert_eq!(repo.git(&["status", "--porcelain"]), "");
        assert_eq!(repo.read("dir/in"), "HEAD");
        assert_eq!(fs::read_link(repo.path("link")).unwrap(), Path::new("f"));
        repo.assert_tidy();
    }

    /// The files of a directory that was a link are gone with it, even when the
    /// link leads to files of the same names.
    #[cfg(unix)]
    #[test]
    fn files_behind_a_restored_link_are_not_files_left_behind() {
        let repo = Repo::new();
        repo.write("real/x", "HEAD");
        std::os::unix::fs::symlink("real", repo.path("link")).unwrap();
        repo.git(&["add", "real", "link"]);
        repo.commit("link");
        fs::remove_file(repo.path("link")).unwrap();
        repo.write("link/x", "MINE");
        assert_eq!(repo.applied().clear(), Cleared::Yes);
        assert_eq!(repo.read("real/x"), "HEAD");
    }

    /// Its git child killed while git checks out: the index isn't daft's any more.
    #[cfg(unix)]
    #[test]
    fn an_index_whose_lock_was_lost_during_the_checkout_is_not_replaced() {
        use std::os::unix::fs::PermissionsExt;
        let repo = Repo::new();
        let snapshot = repo.applied();
        let lock = repo.hold();
        let smudge = repo.dir.path().join("smudge");
        let script = format!(
            "#!/bin/sh\ncat\nkill -9 {}\nsleep 0.2\nrm -f .git/index.lock\n\
             unset GIT_INDEX_FILE\nprintf ONLY-STAGED > g\ngit add g\nprintf g > g\n",
            lock.0.id()
        );
        fs::write(&smudge, script).unwrap();
        fs::set_permissions(&smudge, fs::Permissions::from_mode(0o755)).unwrap();
        fs::create_dir_all(repo.path(".git/info")).unwrap();
        repo.write(".git/info/attributes", "f filter=x\n");
        repo.git(&["config", "filter.x.smudge", smudge.to_str().unwrap()]);
        let cleared = snapshot.clear_with(lock, || ());
        assert!(matches!(cleared, Cleared::Interrupted(_)), "{cleared:?}");
        assert_eq!(repo.git(&["show", ":g"]), "ONLY-STAGED");
    }

    #[test]
    fn what_stays_behind_is_named_only_when_it_has_changes() {
        let repo = Repo::new();
        let ident = ["-c", "user.name=T", "-c", "user.email=t@t"];
        let empty = |dir: &str| {
            let commit = ["-C", dir, "commit", "-q", "--allow-empty", "-m", "e"];
            repo.git(&[&ident[..], &commit].concat());
        };
        for dir in ["sub mod", "other", "dir/embedded"] {
            repo.git(&["init", "-q", dir]);
            empty(dir);
        }
        repo.git(&[
            "-c",
            "advice.addEmbeddedRepo=false",
            "add",
            "sub mod",
            "other",
        ]);
        repo.commit("submodules");
        repo.git(&["worktree", "add", "-q", "-b", "nested", "wt/nested"]);
        repo.write("wt/nested/own", "another worktree's change");
        let left = || {
            let mut left = repo.snapshot().left_behind().unwrap();
            left.sort();
            left
        };
        assert_eq!(left(), Vec::<PathBuf>::new(), "all are clean");
        repo.write("sub mod/x", "X");
        repo.write("a SM.. c d e f g h i", "not a submodule");
        repo.write("dir/embedded/x", "X");
        assert_eq!(left(), ["dir/embedded", "sub mod"].map(PathBuf::from));
        empty("other");
        assert_eq!(
            left(),
            ["dir/embedded", "other", "sub mod"].map(PathBuf::from)
        );
    }

    #[test]
    fn a_snapshot_that_is_gone_changes_nothing() {
        let repo = Repo::new();
        let snapshot = repo.snapshot();
        repo.git(&["gc", "-q", "--prune=now"]);
        assert!(snapshot.copy_to(&repo.target()).is_err());
        assert_eq!(
            (repo.read("f"), repo.read("u")),
            ("CARRIED".into(), "CARRIED-U".into())
        );
    }

    #[test]
    fn what_git_cannot_save_is_not_taken_for_clean() {
        let repo = Repo::new();
        repo.git(&["reset", "-q", "--hard"]);
        fs::remove_file(repo.path("u")).unwrap();
        let take = || Snapshot::take(&repo.source(), &repo.source()).unwrap();
        assert!(matches!(take(), Changes::None));
        repo.git(&["init", "-q", "embedded"]);
        assert!(matches!(take(), Changes::Unsaveable));
        // Tracked as a submodule, and dirty inside.
        let ident = ["-c", "user.name=T", "-c", "user.email=t@t"];
        let empty = ["-C", "embedded", "commit", "-q", "--allow-empty", "-m", "e"];
        repo.git(&[&ident[..], &empty].concat());
        repo.git(&["add", "embedded"]);
        repo.commit("embedded");
        assert!(matches!(take(), Changes::None));
        repo.git(&[&ident[..], &empty].concat());
        assert!(matches!(take(), Changes::Unsaveable));
        repo.assert_tidy();
    }
}
