use super::GitCommand;
use super::cancel;
use super::oxide;
use crate::styles;
use crate::utils::git_command_at;
use anyhow::{Context, Result};
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

/// How long a single-ref `ls-remote` probe waits before giving up.
///
/// Matched to `WITNESS_FETCH_TIMEOUT` in `commands::forge_cache`, the other
/// bounded network call on the branch-removal validation path, for the same
/// reason it gives: an unreachable host would otherwise stall a command that
/// has no progress display for the wait and nothing to cancel. A bounded wait
/// turns "hung" into "slow once, then refuses with a reason".
const LS_REMOTE_TIMEOUT: Duration = Duration::from_secs(15);

/// Which pipe a teed `git push` output line arrived on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PushStream {
    Stdout,
    Stderr,
}

/// Tee sink for live `git push` output lines (called from the pipe-drain
/// threads, hence `Sync`; lifetime-parametric so callers can borrow).
pub type PushOutputTee<'a> = dyn Fn(PushStream, &str) + Sync + 'a;

/// Options threaded through every push primitive into [`GitCommand::run_push`].
pub struct PushOptions<'a> {
    /// When `false`, pass `--no-verify` so git skips the repo's `pre-push`
    /// hook. Defaults to `true`: daft honors the hook (issue #599).
    pub verify: bool,
    /// Tee sink: every output line is forwarded here as it arrives, in
    /// addition to being captured in [`PushIo`]. Keeps the git layer free of
    /// presenter types — the composition layer bridges this to `JobPresenter`.
    pub on_output: Option<&'a PushOutputTee<'a>>,
}

impl Default for PushOptions<'_> {
    fn default() -> Self {
        Self {
            verify: true,
            on_output: None,
        }
    }
}

/// Captured result of a `git push` subprocess.
///
/// A push that ran and failed (hook rejection, non-fast-forward, transport)
/// is `Ok` with `success: false` so callers can inspect both streams before
/// deciding severity. `Err` means the push did not produce a verdict: the
/// subprocess could not be spawned, or — for a supervised push (sync) — it
/// was torn down mid-run, surfacing as the typed [`cancel::OperationCancelled`]
/// (cancel flag went active) or [`cancel::NeedsTerminal`] (job-control-stopped
/// on an interactive auth prompt). Callers branch on those types rather than
/// treating every `Err` as a spawn failure.
#[derive(Debug)]
pub struct PushIo {
    pub success: bool,
    /// Captured stdout: `--porcelain` ref-status lines plus any pre-push hook
    /// stdout (parse with [`crate::git::push_porcelain::parse_push_report`]).
    pub stdout: String,
    /// Captured stderr: hook stderr, transport errors, git diagnostics.
    pub stderr: String,
}

impl PushIo {
    /// Collapse into the legacy contract: bail with stderr when the push
    /// failed. For call sites that keep today's coarse error handling.
    pub fn into_result(self) -> Result<Self> {
        if self.success {
            Ok(self)
        } else {
            anyhow::bail!("Git push failed: {}", self.stderr);
        }
    }
}

/// A regular file with at least one executable bit set (git's own criterion
/// for whether a hook runs; a non-executable hook file is ignored).
fn is_executable_file(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(path)
            .map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
            .unwrap_or(false)
    }
    #[cfg(not(unix))]
    {
        path.is_file()
    }
}

/// Drain one pipe of the push subprocess line-by-line, teeing each line to
/// `on_output` (when set) and accumulating the full stream.
fn drain_push_pipe<R: Read>(
    pipe: R,
    stream: PushStream,
    on_output: Option<&PushOutputTee<'_>>,
) -> String {
    let mut captured = String::new();
    for line in BufReader::new(pipe).lines().map_while(Result::ok) {
        if let Some(tee) = on_output {
            tee(stream, &line);
        }
        captured.push_str(&line);
        captured.push('\n');
    }
    captured
}

impl GitCommand {
    pub fn fetch(&self, remote: &str, prune: bool) -> Result<()> {
        // git_command_at (not a raw `git`) scrubs any inherited GIT_DIR so
        // the fetch targets the cwd's repo — not the hook-calling repo when
        // sync runs inside a git hook — mirroring run_push's hardening.
        let cwd = std::env::current_dir().context("Failed to resolve current directory")?;
        let mut cmd = git_command_at(&cwd);
        cmd.args(["fetch", remote]);

        if prune {
            cmd.arg("--prune");
        }

        self.hold_if_interrupted();
        let output = cancel::output_with_cancel(&mut cmd, self.cancel_flag())
            .context("Failed to execute git fetch command")?;
        self.hold_if_killed(output.status);

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            anyhow::bail!("Git fetch failed: {}", stderr);
        }

        Ok(())
    }

    pub fn fetch_refspec(&self, remote: &str, refspec: &str) -> Result<()> {
        // git_command_at (not a raw `git`) scrubs any inherited GIT_DIR so the
        // fetch targets the cwd's repo — not the hook-calling repo when daft
        // runs inside a git hook (e.g. post-checkout) — mirroring `fetch`/
        // `run_push`. Load-bearing for forge PR checkout, whose fork fetch is
        // the whole mechanism.
        let cwd = std::env::current_dir().context("Failed to resolve current directory")?;
        let mut cmd = git_command_at(&cwd);
        cmd.args(["fetch", remote, refspec]);

        if self.quiet {
            cmd.arg("--quiet");
        }

        let output = cancel::output_with_cancel(&mut cmd, self.cancel_flag())
            .context("Failed to execute git fetch command")?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            anyhow::bail!("Git fetch with refspec failed: {}", stderr);
        }

        Ok(())
    }

    /// Shared seam for every daft-initiated `git push` (issue #599).
    ///
    /// - Runs via [`git_command_at`] so `-C <cwd>` is authoritative even when
    ///   daft itself runs inside a git hook (inherited `GIT_DIR` is scrubbed),
    ///   and so the repo's `pre-push` hook fires in the right worktree.
    /// - Always passes `--porcelain`: the machine-stable ref-status report on
    ///   stdout is what callers parse (see `push_porcelain`). Never passes
    ///   `--quiet` — it suppresses those ref-status lines; quietness is a
    ///   display decision made by the capture/tee layer above.
    /// - `--no-verify` is added only when `opts.verify` is `false`. This is
    ///   the single place that literal may appear (grep-gated by test).
    fn run_push(&self, push_args: &[&str], cwd: &Path, opts: &PushOptions) -> Result<PushIo> {
        if self
            .cancel_flag()
            .is_some_and(cancel::CancelFlag::is_cancelled)
        {
            return Err(cancel::OperationCancelled.into());
        }

        let mut cmd = git_command_at(cwd);
        cmd.args(["push", "--porcelain"]);
        if !opts.verify {
            cmd.arg("--no-verify");
        }
        cmd.args(push_args);
        // Governor jobserver export (#678): the hook inherits git's env.
        if let Some(supervision) = self.push_supervision.as_ref() {
            for (key, value) in &supervision.env {
                cmd.env(key, value);
            }
        }

        // Isolated supervision: a supervised push (sync) runs in its own
        // process group so escalations tear the whole pre-push hook subtree
        // down by pgid, and a hook stage that job-control-stops freezes its
        // own group instead of daft's (#663); a background-group `/dev/tty`
        // read (interactive auth) surfaces as `NeedsTerminal`. Unsupervised
        // pushes (checkout-branch autopush, branch delete/rename) pass no
        // flag, so `supervise_command` keeps them in the caller's foreground
        // group and terminal auth prompts + Ctrl+C behave exactly as before.
        // The wait gates on the pipe drains: hook descendants inherit the
        // write-ends and can outlive git, so the loop must run until EOF or a
        // stopped/TERM-immune holder would wedge a join with nobody watching
        // the flag (the #663 wedge). All of that lives in `supervise_command`
        // — the one skeleton shared with the fetch/pull/rebase seams.
        // A fresh budget per push unit (see `PushSupervision::timeout`).
        let clock = self
            .push_supervision
            .as_ref()
            .and_then(|s| s.timeout)
            .map(|limit| std::sync::Arc::new(cancel::UnitClock::new(limit)));
        if let Some(clock) = &clock
            && let Some(on_clock) = self
                .push_supervision
                .as_ref()
                .and_then(|s| s.on_clock.as_ref())
        {
            on_clock(std::sync::Arc::clone(clock));
        }
        let supervise_opts = cancel::SuperviseOpts {
            mode: cancel::SupervisionMode::Isolated,
            on_spawn: self
                .push_supervision
                .as_ref()
                .and_then(|s| s.on_spawn.as_deref()),
            clock: clock.clone(),
        };
        let (verdict, stdout, stderr) = cancel::supervise_command(
            &mut cmd,
            self.cancel_flag(),
            supervise_opts,
            |pipe| drain_push_pipe(pipe, PushStream::Stdout, opts.on_output),
            |pipe| drain_push_pipe(pipe, PushStream::Stderr, opts.on_output),
        )
        .context("Failed to execute git push command")?;

        match verdict {
            cancel::Verdict::Completed(status) => Ok(PushIo {
                success: status.success(),
                stdout,
                stderr,
            }),
            cancel::Verdict::Cancelled => Err(cancel::OperationCancelled.into()),
            cancel::Verdict::StoppedOnTty => Err(cancel::NeedsTerminal.into()),
            cancel::Verdict::TimedOut => Err(cancel::OperationTimedOut {
                limit: clock.map(|c| c.limit()).unwrap_or_default(),
            }
            .into()),
        }
    }

    /// Absolute path of the repo's executable `pre-push` hook (as seen
    /// from `cwd`) — native or via `core.hooksPath` (lefthook, husky,
    /// pre-commit all register through one of those two mechanisms).
    /// `None` when no executable hook is installed.
    ///
    /// The resolved path is also the resource governor's profile identity
    /// (#678): its content hash keys the learned `hook_profiles` row.
    pub fn pre_push_hook_path(&self, cwd: &Path) -> Option<PathBuf> {
        let mut cmd = git_command_at(cwd);
        cmd.args(["rev-parse", "--git-path", "hooks"]);
        cmd.stdin(Stdio::null()).stderr(Stdio::null());
        let output = cmd.output().ok()?;
        if !output.status.success() {
            return None;
        }
        let raw = String::from_utf8_lossy(&output.stdout);
        let rel = raw.trim();
        if rel.is_empty() {
            return None;
        }
        // `--git-path` prints relative to git's cwd (our `-C <cwd>`).
        let hooks_dir = if Path::new(rel).is_absolute() {
            PathBuf::from(rel)
        } else {
            cwd.join(rel)
        };
        let hook = hooks_dir.join("pre-push");
        is_executable_file(&hook).then_some(hook)
    }

    /// One `git push` for many branches (#678 batched strategy): the
    /// pre-push hook fires once with every ref on stdin. Callers attribute
    /// per-branch outcomes from the porcelain report on stdout.
    pub(crate) fn push_branches(
        &self,
        remote: &str,
        branches: &[String],
        force_with_lease: bool,
        cwd: &Path,
        opts: &PushOptions,
    ) -> Result<PushIo> {
        let mut args: Vec<&str> = Vec::with_capacity(branches.len() + 2);
        if force_with_lease {
            args.push("--force-with-lease");
        }
        args.push(remote);
        for branch in branches {
            args.push(branch);
        }
        self.run_push(&args, cwd, opts)
    }

    /// Whether the repo (as seen from `cwd`) has an executable `pre-push`
    /// hook installed. Used to existence-gate the synthetic `pre-push`
    /// reporting phase so a hook-less repo never renders a hollow phase
    /// header.
    pub fn pre_push_hook_exists(&self, cwd: &Path) -> bool {
        self.pre_push_hook_path(cwd).is_some()
    }

    /// Push a branch and set upstream, running from a specific directory,
    /// optionally with --force-with-lease.
    pub fn push_set_upstream_from(
        &self,
        remote: &str,
        branch: &str,
        cwd: &Path,
        force_with_lease: bool,
        opts: &PushOptions,
    ) -> Result<PushIo> {
        if force_with_lease {
            self.run_push(
                &["--set-upstream", "--force-with-lease", remote, branch],
                cwd,
                opts,
            )
        } else {
            self.run_push(&["--set-upstream", remote, branch], cwd, opts)
        }
    }

    pub fn set_upstream(&self, remote: &str, branch: &str) -> Result<()> {
        let upstream = format!("{remote}/{branch}");
        let output = Command::new("git")
            .args(["branch", &format!("--set-upstream-to={upstream}"), branch])
            .output()
            .context("Failed to execute git branch command")?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            anyhow::bail!("Git set upstream failed: {}", stderr);
        }

        Ok(())
    }

    /// Push a branch from a specific directory, optionally with --force-with-lease.
    ///
    /// Required for parallel workers where `set_current_dir` would race.
    pub fn push_from(
        &self,
        remote: &str,
        branch: &str,
        cwd: &Path,
        force_with_lease: bool,
        opts: &PushOptions,
    ) -> Result<PushIo> {
        if force_with_lease {
            self.run_push(&["--force-with-lease", remote, branch], cwd, opts)
        } else {
            self.run_push(&[remote, branch], cwd, opts)
        }
    }

    /// Delete a remote branch via `git push <remote> --delete <branch>`,
    /// running from a specific directory.
    pub fn push_delete_from(
        &self,
        remote: &str,
        branch: &str,
        cwd: &Path,
        opts: &PushOptions,
    ) -> Result<PushIo> {
        self.run_push(&[remote, "--delete", branch], cwd, opts)
    }

    /// Pull from remote with specified arguments
    pub fn pull(&self, args: &[&str]) -> Result<String> {
        self.pull_in(args, None)
    }

    /// Pull with an explicit working directory.
    ///
    /// When `dir` is `Some`, the git command runs in that directory instead
    /// of inheriting the process CWD. This is required for parallel workers
    /// where `set_current_dir` would race.
    pub fn pull_in(&self, args: &[&str], dir: Option<&Path>) -> Result<String> {
        // git_command_at scrubs inherited GIT_* so -C is authoritative even
        // inside a git hook. Parallel workers pass an explicit dir; the
        // no-dir path falls back to the process cwd.
        let mut cmd = match dir {
            Some(d) => git_command_at(d),
            None => git_command_at(
                &std::env::current_dir().context("Failed to resolve current directory")?,
            ),
        };

        // Force colored diff stats even when stdout is captured,
        // so the output renders correctly when printed to the terminal.
        if styles::colors_enabled() {
            cmd.args(["-c", "color.diff=always"]);
        }

        cmd.arg("pull");

        for arg in args {
            cmd.arg(arg);
        }

        if self.quiet {
            cmd.arg("--quiet");
        }

        let output = cancel::output_with_cancel(&mut cmd, self.cancel_flag())
            .context("Failed to execute git pull command")?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            anyhow::bail!("Git pull failed: {}", stderr);
        }

        String::from_utf8(output.stdout).context("Failed to parse git pull output")
    }

    /// Pull from remote with inherited stdio, so git's progress output flows to the terminal.
    ///
    /// Unlike `pull()`, this does not capture output. It uses `Stdio::inherit()` for both
    /// stdout and stderr, making git's remote progress and ref update lines visible.
    pub fn pull_passthrough(&self, args: &[&str]) -> Result<()> {
        let mut cmd = Command::new("git");
        cmd.arg("pull");

        for arg in args {
            cmd.arg(arg);
        }

        if self.quiet {
            cmd.arg("--quiet");
        }

        cmd.stdout(Stdio::inherit()).stderr(Stdio::inherit());

        let status = cmd.status().context("Failed to execute git pull command")?;

        if !status.success() {
            anyhow::bail!("Git pull failed with exit code: {}", status);
        }

        Ok(())
    }

    /// Reset the current branch to a given target (e.g., `origin/master`).
    ///
    /// Runs `git reset --hard <target>`.
    pub fn reset_hard(&self, target: &str) -> Result<()> {
        let mut cmd = Command::new("git");
        cmd.args(["reset", "--hard", target]);

        if self.quiet {
            cmd.arg("--quiet");
        }

        let output = cmd
            .output()
            .context("Failed to execute git reset --hard command")?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            anyhow::bail!("Git reset --hard failed: {}", stderr);
        }

        Ok(())
    }

    /// The gix arm of the ls-remote family is only sound for a *configured*
    /// remote whose fetch refspecs cover all of `refs/heads/`.
    ///
    /// gix derives its protocol-v2 ref-prefix filter from those refspecs, so
    /// whatever they leave out never reaches the ref map and reads back as
    /// "absent from the remote". Two shapes fail that way:
    ///
    /// - **No refspecs at all** — an ad-hoc URL remote (`remote_at`) or a
    ///   fresh bare clone yields an *empty* ref map, so every branch looks
    ///   missing. Clone probes branches by URL from inside the bare repo it
    ///   just created, which is exactly that trap (#733 graduation
    ///   regression: multi-branch clone created no worktrees).
    /// - **A narrow refspec** — `+refs/heads/main:refs/remotes/origin/main`,
    ///   what `git clone --single-branch`/`--depth` leaves behind and a
    ///   state `daft doctor` only warns about, advertises just that one
    ///   branch. Presence of *some* refspec is therefore not enough to trust
    ///   the arm: `daft prune` read a live upstream as gone and deleted the
    ///   worktree of a merged branch, and `daft checkout <branch>` refused
    ///   to create a worktree for a branch that exists.
    ///
    /// Coverage is decided by `RefSpecRef::prefix()` — gix's own derivation
    /// of the prefix it will send — so this gate cannot drift from what the
    /// server is actually asked for. Anything it does not vouch for
    /// (URL-shaped remotes, no-repo contexts, refspec-less or narrow
    /// remotes, patterns with no Git-compatible prefix) takes the git CLI
    /// arm, which handles them uniformly.
    fn gix_repo_for_remote(&self, remote: &str) -> Option<gix::Repository> {
        let repo = self.gix_repo().ok()?;
        let covers_all_heads = match repo.try_find_remote(remote) {
            Some(Ok(remote_obj)) => remote_obj
                .refspecs(gix::remote::Direction::Fetch)
                .iter()
                .any(|spec| {
                    // `refs/heads/*` → `refs/heads/` and `refs/*` → `refs/`
                    // both cover every head; `refs/heads/main` (exact) and
                    // `refs/heads/feat/*` do not.
                    spec.to_ref()
                        .prefix()
                        .is_some_and(|prefix| b"refs/heads/".starts_with(prefix.as_ref()))
                }),
            _ => false,
        };
        covers_all_heads.then_some(repo)
    }

    /// Execute git ls-remote with symref to get remote HEAD.
    ///
    /// `remote` may be a URL or a configured remote name — the git CLI
    /// resolves both. It is CLI-always because the gix arm was unsound for
    /// the URL callers (`get_default_branch` probes an unconfigured URL, so
    /// gix's empty ref map made default-branch detection fail), and the CLI
    /// serves the remote-name callers (`get_default_branch_local`'s fallback,
    /// `get_default_branch_from_remote_head`) equally well, so there is no
    /// call site that would benefit from a gix arm here.
    pub fn ls_remote_symref(&self, remote: &str) -> Result<String> {
        let output = Command::new("git")
            .args(["ls-remote", "--symref", remote, "HEAD"])
            .output()
            .context("Failed to execute git ls-remote command")?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            anyhow::bail!("Git ls-remote failed: {}", stderr);
        }

        String::from_utf8(output.stdout).context("Failed to parse git ls-remote output")
    }

    /// Whether one specific branch exists on a remote.
    ///
    /// Always the git CLI, which passes `refs/heads/<branch>` to the server
    /// and gets a one-ref answer back. gix cannot express that: its ref
    /// prefixes come from the remote's configured refspecs, and
    /// `ref_map`'s `extra_refspecs` only *add* prefixes, so the gix arm
    /// downloads the full advertisement and filters it client-side. Callers
    /// ask this in a loop — `prune` probes every branch that has a worktree
    /// — so on a large monorepo that turns N cheap single-ref queries into
    /// N full ref advertisements. Bulk listing still uses gix via
    /// `list_remote_branches`, where fetching every head is the point.
    pub fn ls_remote_branch_exists(&self, remote_name: &str, branch: &str) -> Result<bool> {
        // output_with_cancel so a supervised caller (sync gone-branch check)
        // can cancel a stalled network probe; unsupervised callers block.
        let mut cmd = Command::new("git");
        cmd.args([
            "ls-remote",
            "--heads",
            remote_name,
            &format!("refs/heads/{branch}"),
        ]);
        let output = cancel::output_with_cancel(&mut cmd, self.cancel_flag())
            .context("Failed to execute git ls-remote command")?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            anyhow::bail!("Git ls-remote failed: {}", stderr);
        }

        let stdout =
            String::from_utf8(output.stdout).context("Failed to parse git ls-remote output")?;
        Ok(!stdout.trim().is_empty())
    }

    /// The OID a remote currently holds for one specific branch.
    ///
    /// The wire-truth counterpart to `refs/remotes/<remote>/<branch>`, which
    /// is only a local cache — it keeps naming commits the remote dropped in
    /// a server-side delete or a force-push backwards. Callers that must
    /// prove the remote *still* holds a commit, rather than that it held it
    /// at the last fetch, ask here and pay a round trip for the answer.
    ///
    /// `Ok(None)` means the remote answered and does not have the branch;
    /// `Err` means the question could not be asked at all. Those are
    /// different facts and callers must not collapse them — one is evidence,
    /// the other is the absence of evidence.
    ///
    /// Deliberately a sibling of [`Self::ls_remote_branch_exists`] rather
    /// than its implementation: that one reports mere non-emptiness, so
    /// routing it through OID parsing would turn an unparseable body into a
    /// different answer for the prune and sync loops that call it.
    ///
    /// Runs strictly non-interactively and under a bounded wait, because the
    /// callers are validation paths with no cancel flag attached: there is
    /// nothing to interrupt a stalled connection, and a prompt would render
    /// underneath a live spinner where nobody would see it. Three separate
    /// mouths have to be stopped —
    /// `GIT_TERMINAL_PROMPT=0` for git's own credential helper, ssh
    /// `BatchMode` for key passphrases and unknown-host confirmations (which
    /// that variable does not reach), and [`LS_REMOTE_TIMEOUT`] for a remote
    /// that completes the handshake and then goes quiet.
    ///
    /// The ssh option is *appended to* whatever ssh command the repository
    /// already configures rather than replacing it: clobbering a
    /// `core.sshCommand` that selects a deploy key would turn a working setup
    /// into an auth failure, which this probe would then report as an
    /// unreachable remote — a false refusal, strictly worse than the hang.
    pub fn ls_remote_branch_oid(&self, remote_name: &str, branch: &str) -> Result<Option<String>> {
        let mut cmd = Command::new("git");
        cmd.args([
            "ls-remote",
            "--heads",
            remote_name,
            &format!("refs/heads/{branch}"),
        ])
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_SSH_COMMAND", self.batch_mode_ssh_command());
        let output = cancel::output_with_deadline(&mut cmd, self.cancel_flag(), LS_REMOTE_TIMEOUT)
            .map_err(|e| {
                if e.is::<cancel::OperationTimedOut>() {
                    anyhow::anyhow!(
                        "no answer from '{remote_name}' within {}s",
                        LS_REMOTE_TIMEOUT.as_secs()
                    )
                } else {
                    e.context("Failed to execute git ls-remote command")
                }
            })?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            anyhow::bail!("Git ls-remote failed: {}", stderr.trim());
        }

        let stdout =
            String::from_utf8(output.stdout).context("Failed to parse git ls-remote output")?;
        Ok(stdout
            .lines()
            .next()
            .and_then(|line| line.split_whitespace().next())
            .map(str::to_string))
    }

    /// The repository's own ssh command with `BatchMode=yes` appended, so a
    /// probe never blocks on a passphrase or an unknown-host confirmation.
    ///
    /// Precedence deliberately matches git's: an explicit `GIT_SSH_COMMAND`
    /// in the environment wins over `core.sshCommand`, and a repo that
    /// configures neither gets a plain `ssh`. In every case the caller's own
    /// choice of binary and flags survives — only the interactivity is
    /// removed.
    fn batch_mode_ssh_command(&self) -> String {
        let configured = std::env::var("GIT_SSH_COMMAND")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| {
                let out = git_command_at(Path::new("."))
                    .args(["config", "--get", "core.sshCommand"])
                    .output()
                    .ok()?;
                let value = String::from_utf8(out.stdout).ok()?.trim().to_string();
                (out.status.success() && !value.is_empty()).then_some(value)
            })
            .unwrap_or_else(|| "ssh".to_string());
        format!("{configured} -o BatchMode=yes")
    }

    /// Point `refs/remotes/<remote>/HEAD` at `branch`, locally.
    ///
    /// The explicit-branch counterpart to [`Self::remote_set_head_auto`]: no
    /// network, because the caller already knows the answer. `--auto` asks the
    /// remote; this states it.
    ///
    /// `cwd`-explicit for the same reason [`Self::config_set_at`] is — the push
    /// seam carries its own working directory (sync pushes run from arbitrary
    /// worktree paths), so a process-rooted write would land in whichever repo
    /// daft happened to be standing in. Goes through
    /// [`crate::utils::git_command_at`] so an inherited `GIT_DIR` can't
    /// retarget it either.
    ///
    /// Git refuses unless `refs/remotes/<remote>/<branch>` already exists, so
    /// callers should treat failure as best-effort rather than fatal.
    pub fn remote_set_head(&self, remote: &str, branch: &str, cwd: &std::path::Path) -> Result<()> {
        let output = crate::utils::git_command_at(cwd)
            .args(["remote", "set-head", remote, branch])
            .output()
            .context("Failed to execute git remote set-head command")?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            anyhow::bail!("Git remote set-head failed: {}", stderr);
        }
        Ok(())
    }

    pub fn remote_set_head_auto(&self, remote: &str) -> Result<()> {
        let output = Command::new("git")
            .args(["remote", "set-head", remote, "--auto"])
            .output()
            .context("Failed to execute git remote set-head command")?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            anyhow::bail!("Git remote set-head failed: {}", stderr);
        }

        Ok(())
    }

    /// List all configured remotes.
    pub fn remote_list(&self) -> Result<Vec<String>> {
        oxide::remote_list(&self.gix_repo()?)
    }

    /// Check if a remote exists.
    pub fn remote_exists(&self, remote: &str) -> Result<bool> {
        let remotes = self.remote_list()?;
        Ok(remotes.contains(&remote.to_string()))
    }

    /// Get the URL of a remote.
    /// Rebase the current branch onto `base`.
    ///
    /// Returns the combined stdout+stderr on success. On failure (e.g., conflicts),
    /// returns an error with the combined output.
    pub fn rebase(&self, base: &str) -> Result<String> {
        self.rebase_in(base, None, false)
    }

    /// Rebase with an explicit working directory.
    ///
    /// When `dir` is `Some`, the git command runs in that directory instead
    /// of inheriting the process CWD. Required for parallel workers.
    pub fn rebase_in(&self, base: &str, dir: Option<&Path>, autostash: bool) -> Result<String> {
        // git_command_at scrubs inherited GIT_* so -C is authoritative even
        // inside a git hook (parallel workers pass an explicit dir; the
        // no-dir path falls back to the process cwd).
        let mut cmd = match dir {
            Some(d) => git_command_at(d),
            None => git_command_at(
                &std::env::current_dir().context("Failed to resolve current directory")?,
            ),
        };
        cmd.args(["rebase", base]);
        if autostash {
            cmd.arg("--autostash");
        }

        let output = cancel::output_with_cancel(&mut cmd, self.cancel_flag())
            .context("Failed to execute git rebase command")?;

        let combined = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );

        if !output.status.success() {
            anyhow::bail!("{}", combined.trim());
        }

        Ok(combined)
    }

    /// Abort an in-progress rebase.
    pub fn rebase_abort(&self) -> Result<()> {
        self.rebase_abort_in(None)
    }

    /// Abort rebase with an explicit working directory.
    pub fn rebase_abort_in(&self, dir: Option<&Path>) -> Result<()> {
        let mut cmd = Command::new("git");
        if let Some(d) = dir {
            cmd.current_dir(d);
        }
        cmd.args(["rebase", "--abort"]);

        let output = cmd
            .output()
            .context("Failed to execute git rebase --abort command")?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            anyhow::bail!("Git rebase --abort failed: {}", stderr);
        }

        Ok(())
    }

    pub fn remote_get_url(&self, remote: &str) -> Result<String> {
        oxide::remote_get_url(&self.gix_repo()?, remote)
    }

    /// List all branches on a remote.
    ///
    /// Every branch on `remote`, by name, straight from the remote.
    ///
    /// Always a network listing. Its callers (`daft clone`, the multi-branch
    /// probe) ask from a bare repo they just created, where
    /// `refs/remotes/<remote>/` is still empty — a fresh clone's remote heads
    /// land on `refs/heads/*` until the first fetch — so a local-ref shortcut
    /// could only ever answer "no branches" there. Reading local refs is
    /// precisely what made multi-branch clone create no worktrees (#733
    /// graduation regression); `remote_branch_names` is the on-disk view.
    ///
    /// Bulk listing is where the gix arm pays off: one connection, the whole
    /// advertisement, no subprocess. Single-ref existence deliberately does
    /// *not* route here — see `ls_remote_branch_exists`.
    pub fn list_remote_branches(&self, remote: &str) -> Result<Vec<String>> {
        if let Some(repo) = self.gix_repo_for_remote(remote) {
            return oxide::remote_branch_heads(&repo, remote);
        }
        // URL-shaped remote or no usable repo (e.g. during clone) — git CLI.
        // Routed through output_with_cancel so a supervised caller (sync's
        // gone-branch identification) can tear a stalled network ls-remote
        // down on the first Ctrl+C; unsupervised callers (clone) pass no
        // flag and get a classic blocking run.
        let mut cmd = Command::new("git");
        cmd.args(["ls-remote", "--heads", remote]);

        let output = cancel::output_with_cancel(&mut cmd, self.cancel_flag())
            .context("Failed to execute git ls-remote command")?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            anyhow::bail!("Git ls-remote failed: {}", stderr);
        }

        let stdout =
            String::from_utf8(output.stdout).context("Failed to parse git ls-remote output")?;
        Ok(parse_ls_remote_heads(&stdout))
    }
}

/// Branch names out of `git ls-remote --heads` output (`<oid>\t<ref>` lines).
fn parse_ls_remote_heads(output: &str) -> Vec<String> {
    output
        .lines()
        .filter_map(|line| {
            line.split('\t')
                .nth(1)
                .and_then(|r| r.strip_prefix("refs/heads/"))
                .map(str::to_string)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    #[test]
    fn ls_remote_heads_parse_keeps_branch_names_only() {
        let output = "0123456789abcdef0123456789abcdef01234567\trefs/heads/main\n\
                      89abcdef0123456789abcdef0123456789abcdef\trefs/heads/feat/x\n\
                      fedcba9876543210fedcba9876543210fedcba98\trefs/tags/v1\n\
                      not a ls-remote line\n";
        assert_eq!(super::parse_ls_remote_heads(output), ["main", "feat/x"]);
    }

    fn rs_files_under(dir: &Path, acc: &mut Vec<std::path::PathBuf>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                rs_files_under(&path, acc);
            } else if path.extension().is_some_and(|e| e == "rs") {
                acc.push(path);
            }
        }
    }

    /// #599 grep-gate: the no-verify push flag may appear only in
    /// `run_push`'s verify toggle. Every push must route through that seam —
    /// no primitive, call site, or raw `Command` may hardcode the bypass.
    #[test]
    fn no_verify_literal_only_in_run_push() {
        // Assembled at runtime so this test doesn't match itself. The
        // surrounding quotes keep git's unrelated no-verify-signatures
        // completion strings out of scope: only the exact quoted flag
        // literal is gated.
        let needle = format!("\"--no-{}\"", "verify");
        let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut files = Vec::new();
        rs_files_under(&src, &mut files);
        assert!(
            files.len() > 100,
            "src/ walk looks broken ({} files)",
            files.len()
        );

        let this_file = Path::new(file!())
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap();
        let mut offenders = Vec::new();
        let mut in_run_push_file = 0usize;
        for file in &files {
            let Ok(content) = std::fs::read_to_string(file) else {
                continue;
            };
            let count = content.matches(&needle).count();
            if count == 0 {
                continue;
            }
            if file.file_name().and_then(|n| n.to_str()) == Some(this_file)
                && file.parent().is_some_and(|p| p.ends_with("git"))
            {
                in_run_push_file = count;
            } else {
                offenders.push(file.display().to_string());
            }
        }

        assert!(
            offenders.is_empty(),
            "the no-verify push flag must only appear inside run_push (src/git/remote.rs); found in: {offenders:?}"
        );
        assert_eq!(
            in_run_push_file, 1,
            "expected exactly one no-verify occurrence in remote.rs (run_push's toggle)"
        );
    }
}
