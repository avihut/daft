/// Dynamic completion helper for shell completions
///
/// This module provides the hidden `__complete` command that shells invoke
/// to get dynamic completion suggestions (e.g., branch names).
///
/// Performance target: < 50ms response time
use anyhow::{Context, Result};
use clap::Parser;

use crate::core::columns::{CompletionColumn, CompletionColumnSelection};
use crate::hooks::yaml_config_loader;

#[derive(Parser)]
#[command(name = "daft-complete")]
#[command(about = "Internal helper for dynamic shell completions (not for direct use)")]
#[command(hide = true)]
struct Args {
    #[arg(help = "Command requesting completions")]
    command: String,

    #[arg(help = "Word prefix to complete")]
    word: String,

    #[arg(short, long, help = "Position of the word being completed (0-indexed)")]
    position: Option<usize>,

    #[arg(
        short,
        long,
        help = "Enable verbose error output for debugging completion issues"
    )]
    verbose: bool,

    #[arg(
        long,
        help = "When no local matches are found for the prefix, run `git fetch` \
                with a spinner and re-resolve"
    )]
    fetch_on_miss: bool,
}

pub fn run() -> Result<()> {
    // When called as a subcommand, skip "daft" and "__complete" from args
    let mut args_vec: Vec<String> = crate::cli::argv().to_vec();

    // If args start with [daft, __complete, ...], keep only [daft, ...]
    // to make clap parse correctly
    if args_vec.len() >= 2 && args_vec[1] == "__complete" {
        args_vec.remove(1); // Remove "__complete", keep "daft" for clap
    }

    let args = Args::parse_from(&args_vec);

    // Completions must never crash — return empty results on any error
    // (e.g. outside a git repository).
    let suggestions = match complete(
        &args.command,
        args.position.unwrap_or(1),
        &args.word,
        args.verbose,
        args.fetch_on_miss,
    ) {
        Ok(s) => s,
        Err(_) => return Ok(()),
    };

    for suggestion in suggestions {
        println!("{}", suggestion);
    }

    Ok(())
}

/// Provide context-aware completions based on command and position
fn complete(
    command: &str,
    position: usize,
    word: &str,
    verbose: bool,
    fetch_on_miss: bool,
) -> Result<Vec<String>> {
    match (command, position) {
        // git-worktree-checkout: rich grouped completions (same as daft-go),
        // plus forge PR/MR targets (pr:/mr: tokens and cached PR numbers).
        ("git-worktree-checkout", 1) => {
            let mut entries = complete_rich_branches(word, &CONFIG_CHECKOUT)?;
            entries.extend(complete_forge_targets(word, None));
            Ok(format_entries_as_strings(&entries))
        }

        // git-worktree-clone: repository URL (no dynamic completion for now)
        ("git-worktree-clone", 1) => Ok(vec![]),

        // git-worktree-init: repository name (no dynamic completion)
        ("git-worktree-init", 1) => Ok(vec![]),

        // git-worktree-carry: worktree-only completions
        ("git-worktree-carry", _) => Ok(format_entries_as_strings(&complete_rich_branches(
            word,
            &CONFIG_CARRY,
        )?)),

        // git-worktree-fetch: worktree-only completions
        ("git-worktree-fetch", _) => Ok(format_entries_as_strings(&complete_rich_branches(
            word,
            &CONFIG_FETCH,
        )?)),

        // git-worktree-exec: worktree-only completions, current worktree included
        ("git-worktree-exec", _) => Ok(format_entries_as_strings(&complete_rich_branches(
            word,
            &CONFIG_EXEC,
        )?)),

        // git-worktree-warm: worktree-only completions. Position-blind on
        // purpose — the sole positional (the worktree to warm) and `--from`
        // (the worktree to copy from) name the same kind of thing, and the
        // shells route the flag's value through this arm at `--position 1`.
        // The current worktree stays in the candidate set: it is the default
        // target, and `warm develop --from develop` has to be *offered* so the
        // same-worktree refusal can explain itself.
        //
        // `.` is deliberately not offered. It does satisfy the path tier —
        // `project_root.join(".")` is the project root — but that is the bare
        // container in a contained layout, which warm now refuses, and the
        // *root* worktree rather than the current one in a flat layout.
        // Neither is what someone typing `.` means.
        ("git-worktree-warm", _) => Ok(format_entries_as_strings(&complete_rich_branches(
            word,
            &CONFIG_WARM,
        )?)),

        // git-worktree-branch: worktree + local completions for deletion
        ("git-worktree-branch", _) => Ok(format_entries_as_strings(&complete_rich_branches(
            word,
            &CONFIG_BRANCH,
        )?)),

        // daft-go: grouped worktree/local/remote completions with fetch-on-miss,
        // plus forge PR/MR targets (pr:/mr: tokens and cached PR numbers).
        // Forge targets are folded in by complete_daft_go itself — appending
        // them here would hide them from the fetch-on-miss decision, and the
        // fetch would fire (spinner scribbling over the command line) for
        // words like `p` that already complete to `pr:`.
        ("daft-go", 1) => Ok(format_entries_as_strings(&complete_daft_go(
            word,
            fetch_on_miss,
        )?)),

        // daft-go position 2: branches of the catalog repo named at
        // position 1 (the shell passes it via DAFT_COMPLETE_GO_FIRST),
        // plus that repo's forge pr:/mr: targets.
        ("daft-go", 2) => {
            let first = std::env::var("DAFT_COMPLETE_GO_FIRST").unwrap_or_default();
            Ok(format_entries_as_strings(&complete_go_second(&first, word)))
        }

        // daft-start position 1: catalog repo names only (#725) — a NEW
        // branch name has nothing to complete, and repo candidates double as
        // collision warnings for the two-name guess.
        ("daft-start", 1) => Ok(format_entries_as_strings(&catalog_repo_entries(
            word,
            &Default::default(),
        ))),

        // daft-start position 2: the new branch when position 1 names a live
        // repo (nothing to complete); otherwise the local base branch. The
        // shell passes position 1 via DAFT_COMPLETE_START_FIRST.
        ("daft-start", 2) => {
            let first = std::env::var("DAFT_COMPLETE_START_FIRST").unwrap_or_default();
            match start_second_slot(&first) {
                StartSecondSlot::NewBranchInRepo | StartSecondSlot::Blocked => Ok(vec![]),
                StartSecondSlot::LocalBase => Ok(format_entries_as_strings(
                    &complete_rich_branches(word, &CONFIG_CHECKOUT)?,
                )),
            }
        }

        // daft-start position 3: base branches inside the target repo of the
        // three-name form (empty when position 1 isn't a live repo — the
        // local form has no third argument). Forge-free, unlike `go <repo>`'s
        // branch slot: this is a base, and the create-family guard rejects
        // basing a new branch on a PR/MR ref.
        ("daft-start", 3) => {
            let first = std::env::var("DAFT_COMPLETE_START_FIRST").unwrap_or_default();
            let entries: Vec<_> = complete_go_second(&first, word)
                .into_iter()
                .filter(|e| e.group != CompletionGroup::Forge)
                .collect();
            Ok(format_entries_as_strings(&entries))
        }

        // daft-start: nothing beyond position 3
        ("daft-start", _) => Ok(vec![]),

        // repo-name: catalog repo names (for `daft repo info`, `--repo`
        // flags, and clone-by-name). Includes removed entries — they stay
        // addressable for log lookup and re-clone.
        ("repo-name", _) => Ok(format_entries_as_strings(&complete_repo_names(word))),

        // daft-remove: worktree + local completions for deletion. When
        // `--repo <name>` is already on the line (the shell passes it via
        // DAFT_COMPLETE_REPO_FLAG), the removal targets that repo, so Tab
        // offers *its* branches — the cwd repo's would be wrong answers on a
        // destructive verb (#749).
        ("daft-remove", _) => {
            let repo_flag = std::env::var("DAFT_COMPLETE_REPO_FLAG").unwrap_or_default();
            if repo_flag.is_empty() {
                let mut entries = complete_rich_branches(word, &CONFIG_REMOVE)?;
                // Sandboxes are removal targets addressed by dirname (#53).
                if let Ok(repo) = discover_repo() {
                    entries.extend(sandbox_entries(&repo, word));
                }
                Ok(format_entries_as_strings(&entries))
            } else {
                Ok(format_entries_as_strings(&cross_repo_branches(
                    &repo_flag, word,
                )))
            }
        }

        // daft-rename: worktree-only completions
        ("daft-rename", _) => Ok(format_entries_as_strings(&complete_rich_branches(
            word,
            &CONFIG_RENAME,
        )?)),

        // git-worktree-push: single branch positional (worktree + local).
        // Position-agnostic like every other single-positional command: the
        // shells pass the raw word index, which counts flags, so keying on 1
        // would drop completions after `daft push --force-with-lease <TAB>`.
        ("git-worktree-push", _) => Ok(format_entries_as_strings(&complete_rich_branches(
            word,
            &CONFIG_PUSH,
        )?)),

        // git-worktree-prune: no arguments
        ("git-worktree-prune", _) => Ok(vec![]),

        // hooks run: complete configured hook types
        ("hooks-run", 1) => complete_configured_hooks(word),

        // daft run: complete task names defined in daft.yml
        ("daft-run", 1) => complete_task_names(word),

        // daft env: complete declared env value names from daft.yml
        ("daft-env", 1) => complete_env_names(word),

        // hooks run --job: complete job names for a hook type
        ("hooks-run-job", 1) => complete_hook_jobs(word, verbose),

        // --skip-hooks <SELECTOR>: complete the selector vocabulary
        // (all / hook-type names / job names / tag:<tag>) from daft.yml
        ("skip-hooks-value", 1) => complete_skip_hooks(word),

        // layout transform / layout default / clone --layout: complete layout names
        // layout transform --pivot: the worktrees that could take the
        // repository root — only checked-out branches qualify, a branch with no
        // worktree has no directory to promote.
        ("layout-pivot", _) => Ok(format_entries_as_strings(&complete_rich_branches(
            word,
            &CONFIG_PIVOT,
        )?)),

        ("layout-transform", 1) | ("layout-default", 1) | ("layout-value", 1) => {
            complete_layouts(word)
        }

        // config get/set/unset <KEY>: every setting in the registry.
        ("config-key", _) => complete_config_keys(word),

        // config set <KEY> <VALUE>: the values that key accepts. The key
        // travels in DAFT_COMPLETE_CONFIG_KEY because the __complete protocol
        // carries only the word under the cursor.
        ("config-value", _) => complete_config_values(word),

        // config list --category <NAME>: the functional groupings.
        ("config-category", _) => complete_config_categories(word),

        // shared-files: complete declared shared file paths from daft.yml
        ("shared-files", _) => complete_shared_files(word),

        // relation-label: labels of relations declared in the current
        // worktree's daft.yml (for `daft repo unlink`). Manifest read only —
        // no catalog open on the Tab path.
        ("relation-label", _) => complete_relation_labels(word),

        // shared-worktrees: complete worktree directory names
        ("shared-worktrees", _) => complete_worktree_names(word),

        // hooks jobs: complete job addresses (names, invocation IDs, composite).
        // Entries are KIND-tagged and pre-padded by `format_section_rows`; the
        // zsh wrapper splits by KIND and emits one `compadd -V` per group so
        // categories cluster (job names, then invocations, then worktrees).
        // No cross-section value alignment needed — each group has its own.
        ("hooks-jobs-job", 1) => complete_job_addresses(word),

        // hooks jobs retry: complete retry targets (hook types, invocation IDs, job names with failures)
        ("hooks-jobs-retry", 1) => complete_retry_targets(word).map(align_completion_columns),

        ("hooks-jobs-retry-worktree", 1) => {
            complete_retry_worktrees(word).map(align_completion_columns)
        }
        ("hooks-jobs-worktree", 1) => {
            complete_listing_worktrees(word).map(align_completion_columns)
        }
        ("hooks-jobs-hook-filter", 1) => complete_hook_types(word).map(align_completion_columns),

        // Default: no completions
        _ => Ok(vec![]),
    }
}

// ---------------------------------------------------------------------------
// Gitoxide helpers — repo discovery and time formatting
// ---------------------------------------------------------------------------

/// Every setting key, with its one-line help.
///
/// The registry and nothing else: no config read, no repo discovery, no
/// subprocess. This runs on every Tab, and answering "which settings exist" has
/// never needed to open anything.
fn complete_config_keys(prefix: &str) -> Result<Vec<String>> {
    // Behaviors first: they are what someone reaching for "turn remote sync
    // off" is looking for, and there are only ever a handful of them.
    let behaviors = crate::core::settings_spec::BEHAVIORS
        .iter()
        .filter(|behavior| behavior.name.starts_with(prefix))
        .map(|behavior| format!("{}\t{}", behavior.name, behavior.help));

    Ok(behaviors
        .chain(
            crate::core::settings_spec::all_specs()
                .into_iter()
                .filter(|spec| spec.key.starts_with(prefix))
                .map(|spec| format!("{}\t{}", spec.key, spec.help)),
        )
        .collect())
}

/// The categories `--category` accepts, with how many settings each holds.
///
/// Spelled the way the filter matches: `parse_category` also accepts the label
/// with spaces and ampersands stripped, but offering "Push & Sync" would put a
/// word the shell has to quote under the cursor. The count is the gloss because
/// "which of these is worth filtering to" is the question at this prompt.
///
/// Const table only — same Tab-path budget as the key completer.
fn complete_config_categories(prefix: &str) -> Result<Vec<String>> {
    let specs = crate::core::settings_spec::all_specs();
    Ok(crate::core::settings_spec::Category::all()
        .iter()
        .map(|category| (category, category.label().replace([' ', '&'], "")))
        .filter(|(_, name)| name.to_lowercase().starts_with(&prefix.to_lowercase()))
        .map(|(category, name)| {
            let count = specs
                .iter()
                .filter(|spec| spec.category == *category)
                .count();
            let plural = if count == 1 { "setting" } else { "settings" };
            format!("{name}\t{count} {plural}")
        })
        .collect())
}

/// The values the already-typed key accepts.
///
/// Closed-vocabulary types offer their variants with the gloss; everything else
/// offers its default, which is the value most people are reaching for when
/// they Tab at an empty slot. An unknown or absent key completes nothing rather
/// than guessing.
fn complete_config_values(prefix: &str) -> Result<Vec<String>> {
    let Ok(key) = std::env::var("DAFT_COMPLETE_CONFIG_KEY") else {
        return Ok(vec![]);
    };
    Ok(config_values_for(&key, prefix))
}

/// The completion body, with the earlier word passed in rather than read from
/// the environment — so it is testable without an env var and a `#[serial]`.
fn config_values_for(key: &str, prefix: &str) -> Vec<String> {
    // A behavior takes preset names, not values — `true` would be nonsense in
    // the slot after `remote-sync`.
    if let Some(behavior) = crate::core::settings_spec::find_behavior(key) {
        return behavior
            .presets
            .iter()
            .map(|preset| format!("{}\t{}", preset.name, preset.label))
            .filter(|entry| entry.starts_with(prefix))
            .collect();
    }

    // Git-aware matching, so a key the user typed in a different case still
    // finds its row — the same rule `daft config set` resolves through.
    let Ok(spec) = crate::commands::config::resolve::lookup(key) else {
        return vec![];
    };

    let entries: Vec<String> = match spec.ty.variants() {
        Some(variants) => variants
            .iter()
            .map(|(value, gloss)| format!("{value}\t{gloss}"))
            .collect(),
        None => spec
            .default
            .value()
            .map(|value| vec![format!("{value}\tthe default")])
            .unwrap_or_default(),
    };

    entries
        .into_iter()
        .filter(|entry| entry.starts_with(prefix))
        .collect()
}

/// Discover the git repository from the current working directory via gitoxide.
/// This avoids spawning a subprocess and reuses the in-process gix object cache.
fn discover_repo() -> Result<gix::Repository> {
    let cwd = std::env::current_dir().context("Failed to get current working directory")?;
    let repo = gix::discover(&cwd).context("Failed to discover git repository")?;
    Ok(repo)
}

/// Format a Unix epoch timestamp as a human-readable relative time string
/// matching git's `%(committerdate:relative)` output (e.g. "3 days ago").
fn format_relative_time(epoch_secs: i64) -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64;
    let delta = now.saturating_sub(epoch_secs);
    if delta < 0 {
        return "in the future".to_string();
    }
    let delta = delta as u64;

    const MINUTE: u64 = 60;
    const HOUR: u64 = 60 * MINUTE;
    const DAY: u64 = 24 * HOUR;
    const WEEK: u64 = 7 * DAY;
    const MONTH: u64 = 30 * DAY;
    const YEAR: u64 = 365 * DAY;

    if delta < 90 {
        let n = delta;
        return if n == 1 {
            "1 second ago".to_string()
        } else {
            format!("{n} seconds ago")
        };
    }
    if delta < 90 * MINUTE {
        let n = delta / MINUTE;
        return if n == 1 {
            "1 minute ago".to_string()
        } else {
            format!("{n} minutes ago")
        };
    }
    if delta < 36 * HOUR {
        let n = delta / HOUR;
        return if n == 1 {
            "1 hour ago".to_string()
        } else {
            format!("{n} hours ago")
        };
    }
    if delta < 14 * DAY {
        let n = delta / DAY;
        return if n == 1 {
            "1 day ago".to_string()
        } else {
            format!("{n} days ago")
        };
    }
    if delta < 10 * WEEK {
        let n = delta / WEEK;
        return if n == 1 {
            "1 week ago".to_string()
        } else {
            format!("{n} weeks ago")
        };
    }
    if delta < YEAR {
        let n = delta / MONTH;
        return if n == 1 {
            "1 month ago".to_string()
        } else {
            format!("{n} months ago")
        };
    }
    let years = delta / YEAR;
    let months = (delta % YEAR) / MONTH;
    if months == 0 {
        if years == 1 {
            "1 year ago".to_string()
        } else {
            format!("{years} years ago")
        }
    } else if years == 1 {
        format!("1 year, {months} months ago")
    } else {
        format!("{years} years, {months} months ago")
    }
}

/// Read the branch checked out in a worktree from its private git dir's HEAD file.
/// Returns `None` for detached HEAD or unreadable files.
fn worktree_branch_from_gitdir(git_dir: &std::path::Path) -> Option<String> {
    let head_contents = std::fs::read_to_string(git_dir.join("HEAD")).ok()?;
    let trimmed = head_contents.trim();
    trimmed
        .strip_prefix("ref: refs/heads/")
        .map(|s| s.to_string())
}

/// Commit metadata extracted from a ref for completion display.
pub(crate) struct RefInfo {
    age: String,
    author: String,
}

/// Peel a reference to its commit and return the committer timestamp
/// (as a relative-time string) and the author name. Returns empty
/// strings on failure (tag that doesn't point to a commit, corrupt
/// object, etc.).
fn ref_commit_info(reference: &mut gix::Reference<'_>) -> RefInfo {
    let empty = || RefInfo {
        age: String::new(),
        author: String::new(),
    };
    let id = match reference.peel_to_id() {
        Ok(id) => id.detach(),
        Err(_) => return empty(),
    };
    let repo = reference.repo();
    let object = match repo.find_object(id) {
        Ok(o) => o,
        Err(_) => return empty(),
    };
    let commit = match object.try_into_commit() {
        Ok(c) => c,
        Err(_) => return empty(),
    };
    let age = commit
        .committer()
        .ok()
        .and_then(|s| s.time().ok())
        .map(|t| format_relative_time(t.seconds))
        .unwrap_or_default();
    let author = commit
        .author()
        .ok()
        .map(|s| s.name.to_string())
        .unwrap_or_default();
    RefInfo { age, author }
}

/// Collect `(branch, path)` pairs for every worktree (main + linked) that
/// has a branch checked out. Detached HEADs and bare repos are skipped.
fn collect_worktrees(repo: &gix::Repository) -> Vec<(String, std::path::PathBuf)> {
    let mut result = Vec::new();

    // Current worktree (main or linked — whichever we discovered from).
    if let Some(workdir) = repo.workdir()
        && let Ok(Some(head_ref)) = repo.head_ref()
    {
        let branch = head_ref.name().shorten().to_string();
        result.push((branch, workdir.to_path_buf()));
    }
    // Detached HEAD → skip (no branch).

    // When discovered from a linked worktree, the main worktree is not
    // listed by repo.worktrees() and repo.workdir() returns the linked
    // worktree's dir. Detect this (git_dir != common_dir) and collect
    // the main worktree separately. common_dir may be a relative path
    // (git stores `../..` in the commondir file), so canonicalize it.
    let is_linked = repo.git_dir() != repo.common_dir();
    if is_linked {
        let common = std::fs::canonicalize(repo.common_dir()).ok();
        if let Some(ref common) = common
            && let Some(main_workdir) = common.parent()
        {
            let already = result.iter().any(|(_, p)| p == main_workdir);
            if !already && let Some(branch) = worktree_branch_from_gitdir(common) {
                result.push((branch, main_workdir.to_path_buf()));
            }
        }
    }

    // Linked worktrees — skip any that duplicate an already-collected path
    // (the current worktree or the main worktree added above).
    let collected_paths: Vec<std::path::PathBuf> = result.iter().map(|(_, p)| p.clone()).collect();
    let proxies = match repo.worktrees() {
        Ok(p) => p,
        Err(_) => return result,
    };
    for proxy in proxies {
        let branch = match worktree_branch_from_gitdir(proxy.git_dir()) {
            Some(b) => b,
            None => continue, // detached or unreadable
        };
        let path = match proxy.base() {
            Ok(p) => p,
            Err(_) => continue,
        };
        if collected_paths.iter().any(|cp| cp == &*path) {
            continue; // already collected
        }
        result.push((branch, path));
    }

    result
}

/// Collect `(branch, RefInfo)` pairs for a given ref prefix via gitoxide.
/// `keep` gates by short name BEFORE the commit metadata is peeled —
/// `ref_commit_info` costs object-DB reads per ref, so callers that only
/// want a completion-prefix's worth of refs must not pay for the whole
/// namespace (a repo with thousands of tags would otherwise peel them all
/// on every Tab keypress).
fn collect_refs_with_info(
    repo: &gix::Repository,
    prefix: &str,
    keep: impl Fn(&str) -> bool,
) -> Vec<(String, RefInfo)> {
    let platform = match repo.references() {
        Ok(p) => p,
        Err(_) => return Vec::new(),
    };
    let references = match platform.prefixed(prefix) {
        Ok(r) => r,
        Err(_) => return Vec::new(),
    };

    let mut result = Vec::new();
    for ref_result in references {
        let mut reference = match ref_result {
            Ok(r) => r,
            Err(_) => continue,
        };
        let short_name = reference.name().shorten().to_string();
        if !keep(&short_name) {
            continue;
        }
        let info = ref_commit_info(&mut reference);
        result.push((short_name, info));
    }
    result
}

/// Collect `(branch, RefInfo)` pairs for every local branch.
fn collect_local_branches(repo: &gix::Repository) -> Vec<(String, RefInfo)> {
    collect_refs_with_info(repo, "refs/heads/", |_| true)
}

/// Sandbox worktrees (#53) as completion entries: detached, so invisible to
/// every branch collection, yet immediate navigation/removal targets by
/// directory name. Read from the identity records; a record whose worktree
/// is gone is skipped.
fn sandbox_entries(repo: &gix::Repository, prefix: &str) -> Vec<CompletionEntry> {
    let records = crate::core::worktree::identity_store::read_identities(repo.common_dir());
    let mut entries: Vec<CompletionEntry> = records
        .values()
        .filter(|r| r.kind.is_sandbox())
        .filter(|r| r.branch.starts_with(prefix))
        .filter(|r| {
            std::path::Path::new(&r.worktree_path)
                .join(".git")
                .is_file()
        })
        .map(|r| CompletionEntry {
            name: r.branch.clone(),
            group: CompletionGroup::Worktree,
            description: match r.pinned_commit.as_deref() {
                Some(pin) => format!("sandbox @ {}", &pin[..pin.len().min(7)]),
                None => "sandbox".to_string(),
            },
        })
        .collect();
    entries.sort_by(|a, b| a.name.cmp(&b.name));
    entries
}

/// Collect `(branch, RefInfo)` pairs for every remote-tracking
/// branch across all remotes.
fn collect_remote_branches(repo: &gix::Repository) -> Vec<(String, RefInfo)> {
    collect_refs_with_info(repo, "refs/remotes/", |_| true)
}

/// Collect the current worktree's branch, if any — used to exclude it
/// from the completion list. Returns `None` if HEAD is detached, if
/// the current directory is outside a git repository, or if we're in
/// a bare repository (e.g., the root of a contained layout where HEAD
/// points to the default branch but no worktree corresponds to CWD).
fn current_worktree_branch(repo: &gix::Repository) -> Option<String> {
    // In a bare repository there is no "current worktree" to exclude.
    repo.workdir()?;
    repo.head_ref()
        .ok()
        .flatten()
        .map(|r| r.name().shorten().to_string())
}

/// Top-level completion helper for `daft go`. Collects real git data,
/// catalog repos, and forge `pr:`/`mr:` targets, applies grouping rules,
/// and returns the ordered candidate list. When `fetch_on_miss` is true,
/// the prefix matched nothing at all, and a fetch could still surface a
/// matching branch (a word containing `:` never gains one), runs
/// `git fetch` with a spinner and re-resolves.
pub(crate) fn complete_daft_go(prefix: &str, fetch_on_miss: bool) -> Result<Vec<CompletionEntry>> {
    use std::time::Instant;

    use crate::core::settings::{defaults, keys};

    let timings = std::env::var("DAFT_COMPLETE_TIMINGS").is_ok();
    let t_total = Instant::now();

    let t = Instant::now();
    let repo = match discover_repo() {
        Ok(repo) => repo,
        // Outside any git repo, `daft go` is a pure catalog jump — offer
        // live repo names (plus the forge syntax tokens) instead of nothing.
        Err(_) => {
            let mut entries = catalog_repo_entries(prefix, &Default::default());
            append_forge_group(&mut entries, prefix, timings);
            return Ok(entries);
        }
    };
    let d_discover = t.elapsed();

    // Read remote config + go-specific fetch-on-miss setting + columns.
    let t = Instant::now();
    let (default_remote, multi_remote_enabled) = read_remote_config(&repo);
    let go_fetch_on_miss = repo
        .config_snapshot()
        .boolean(keys::GO_FETCH_ON_MISS)
        .unwrap_or(defaults::GO_FETCH_ON_MISS);
    let columns = read_completion_columns(&repo);
    let d_settings = t.elapsed();

    let check_tracked = columns.contains(&CompletionColumn::TrackedChanges);
    let check_untracked = columns.contains(&CompletionColumn::Untracked);

    let cwd = std::env::current_dir().ok();
    let collect = |repo: &gix::Repository, timings: bool| -> Vec<CompletionEntry> {
        let t = Instant::now();
        let worktrees = collect_worktrees(repo);
        let d_wt = t.elapsed();

        let t = Instant::now();
        let statuses = collect_worktree_statuses(&worktrees, check_tracked, check_untracked);
        let d_statuses = t.elapsed();

        let t = Instant::now();
        let local = collect_local_branches(repo);
        let d_local = t.elapsed();

        let t = Instant::now();
        let remote = collect_remote_branches(repo);
        let d_remote = t.elapsed();

        let t = Instant::now();
        let current_branch = current_worktree_branch(repo);
        let d_current = t.elapsed();

        let t = Instant::now();
        let mut entries = build_rich_completions(
            &worktrees,
            &local,
            &remote,
            current_branch.as_deref(),
            &default_remote,
            multi_remote_enabled,
            prefix,
            cwd.as_deref(),
            &columns,
            &statuses,
        );
        // Sandbox worktrees (#53): detached, so invisible to every branch
        // collection above, yet immediate navigation targets by dirname.
        entries.extend(sandbox_entries(repo, prefix));
        // Tags: `daft go <tag>` opens the tag's sandbox, so tags are
        // legitimate destinations. They ride the `local` group — a local
        // ref without a worktree — with a description that says what they
        // are. Counted before the fetch-on-miss decision on purpose: a
        // matching tag must suppress the fetch.
        let claimed: std::collections::HashSet<&str> =
            entries.iter().map(|e| e.name.as_str()).collect();
        let mut tags: Vec<CompletionEntry> = collect_refs_with_info(repo, "refs/tags/", |name| {
            name.starts_with(prefix) && !claimed.contains(name)
        })
        .into_iter()
        .map(|(name, info)| CompletionEntry {
            name,
            group: CompletionGroup::Local,
            description: format!("tag \u{b7} {} \u{b7} {}", info.age, info.author),
        })
        .collect();
        tags.sort_by(|a, b| a.name.cmp(&b.name));
        entries.extend(tags);
        let d_build = t.elapsed();

        if timings {
            eprintln!(
                "[timings] worktrees        : {:>7.1}ms",
                d_wt.as_secs_f64() * 1000.0
            );
            eprintln!(
                "[timings] wt_statuses      : {:>7.1}ms",
                d_statuses.as_secs_f64() * 1000.0
            );
            eprintln!(
                "[timings] local_branches   : {:>7.1}ms",
                d_local.as_secs_f64() * 1000.0
            );
            eprintln!(
                "[timings] remote_branches  : {:>7.1}ms",
                d_remote.as_secs_f64() * 1000.0
            );
            eprintln!(
                "[timings] current_branch   : {:>7.1}ms",
                d_current.as_secs_f64() * 1000.0
            );
            eprintln!(
                "[timings] build            : {:>7.1}ms",
                d_build.as_secs_f64() * 1000.0
            );
        }

        entries
    };

    if timings {
        eprintln!(
            "[timings] repo_discover    : {:>7.1}ms",
            d_discover.as_secs_f64() * 1000.0
        );
        eprintln!(
            "[timings] settings_load    : {:>7.1}ms",
            d_settings.as_secs_f64() * 1000.0
        );
    }

    let mut entries = collect(&repo, timings);
    append_catalog_group(&mut entries, prefix);
    append_forge_group(&mut entries, prefix, timings);

    // A catalog-repo or forge match counts as a hit: no point fetching refs
    // when the word already names another repo or a pr:/mr: target — the
    // spinner would scribble over the command line for nothing.
    if !fetch_on_miss || !go_fetch_on_miss || !fetch_could_surface_match(prefix, &entries) {
        if timings {
            eprintln!(
                "[timings] total            : {:>7.1}ms",
                t_total.elapsed().as_secs_f64() * 1000.0
            );
        }
        return Ok(entries);
    }

    let common_dir = repo.common_dir().to_path_buf();
    let git_common_dir = common_dir.canonicalize().unwrap_or(common_dir);
    let marker = git_common_dir.join("daft_complete_last_fetch");
    if !should_run_fetch(&marker, std::time::Duration::from_secs(30)) {
        if timings {
            eprintln!(
                "[timings] total            : {:>7.1}ms",
                t_total.elapsed().as_secs_f64() * 1000.0
            );
        }
        return Ok(entries);
    }

    let t = Instant::now();
    let spinner =
        crate::completion_spinner::Spinner::start(&format!("Fetching refs from {default_remote}…"));

    let fetch_result = std::process::Command::new("git")
        .args([
            "fetch",
            "--quiet",
            "--no-tags",
            "--no-recurse-submodules",
            &default_remote,
        ])
        .output();
    let _ = fetch_result;

    if let Some(s) = spinner {
        s.stop();
    }
    let d_fetch = t.elapsed();

    let _ = touch_fetch_marker(&marker);

    if timings {
        eprintln!(
            "[timings] fetch            : {:>7.1}ms",
            d_fetch.as_secs_f64() * 1000.0
        );
    }

    let mut entries = collect(&repo, timings);
    append_catalog_group(&mut entries, prefix);
    append_forge_group(&mut entries, prefix, timings);

    if timings {
        eprintln!(
            "[timings] total            : {:>7.1}ms",
            t_total.elapsed().as_secs_f64() * 1000.0
        );
    }

    Ok(entries)
}

/// Case-insensitive prefix match for repo-name completion. Catalog names are
/// validated to a restricted ASCII set (see `normalize::validate_catalog_name`),
/// so an ASCII-case fold is exact. Users don't recall a repo's exact casing —
/// `daft repo info AP<Tab>` should still surface `api`.
///
/// The shell layer must match case-insensitively too: a case-sensitive
/// `compgen -W`/`compadd` re-filter drops these candidates again even though
/// this helper returned them (see the completion scripts' repo-name arms).
fn repo_name_matches(name: &str, prefix: &str) -> bool {
    let (name, prefix) = (name.as_bytes(), prefix.as_bytes());
    name.len() >= prefix.len() && name[..prefix.len()].eq_ignore_ascii_case(prefix)
}

/// Live catalog repos matching `prefix`, excluding names in `exclude`
/// (branches always shadow repo names in `daft go`; a shadowed repo is
/// reachable via `--repo`). Hot-path contract: silent, never creates.
fn catalog_repo_entries(
    prefix: &str,
    exclude: &std::collections::BTreeSet<String>,
) -> Vec<CompletionEntry> {
    let Ok(Some(catalog)) = crate::catalog::Catalog::open_ro() else {
        return Vec::new();
    };
    let Ok(rows) = catalog.list(false) else {
        return Vec::new();
    };
    // Canonicalize like `repo list` does: catalog rows store canonical
    // paths, so a symlinked cwd (macOS /tmp) would otherwise never
    // relativize.
    let cwd = std::env::current_dir()
        .ok()
        .and_then(|p| p.canonicalize().ok());
    rows.into_iter()
        .filter(|row| repo_name_matches(&row.name, prefix) && !exclude.contains(&row.name))
        .map(|row| CompletionEntry {
            description: crate::output::format::display_path(&row.path, cwd.as_deref()),
            name: row.name,
            group: CompletionGroup::Repo,
        })
        .collect()
}

/// Append the trailing catalog-repo group to a `daft go` completion list.
fn append_catalog_group(entries: &mut Vec<CompletionEntry>, prefix: &str) {
    let existing: std::collections::BTreeSet<String> =
        entries.iter().map(|e| e.name.clone()).collect();
    entries.extend(catalog_repo_entries(prefix, &existing));
}

/// Append the forge `pr:`/`mr:` group to a `daft go` completion list.
/// Folded in before the fetch-on-miss decision so a forge candidate counts
/// as a hit like any other — otherwise `daft go p<Tab>` would fetch (and
/// spin) despite having `pr:` to offer.
fn append_forge_group(entries: &mut Vec<CompletionEntry>, prefix: &str, timings: bool) {
    let t = std::time::Instant::now();
    entries.extend(complete_forge_targets(prefix, None));
    if timings {
        eprintln!(
            "[timings] forge            : {:>7.1}ms",
            t.elapsed().as_secs_f64() * 1000.0
        );
    }
}

/// What the slot after `daft start <first>` means — the completion mirror of
/// `decode_start_grammar`, including its collision outcome.
enum StartSecondSlot {
    /// `first` names a live repo elsewhere: the slot is a NEW branch there.
    NewBranchInRepo,
    /// `first` is shadowed by a local branch: every reading of
    /// `start <first> <second>` is rejected, so suggesting anything would
    /// steer into a guaranteed failure.
    Blocked,
    /// Ordinary local `<branch> <base>`: the slot is a base.
    LocalBase,
}

/// Classify the slot after `first`. Silent and hot-path: this runs on every
/// Tab keypress, so the catalog read (SQLite) is consulted before any `git`
/// fork — only a catalog hit can change the answer, which keeps the common
/// `daft start feat/x <TAB>` free of a subprocess here.
fn start_second_slot(first: &str) -> StartSecondSlot {
    if first.is_empty() {
        return StartSecondSlot::LocalBase;
    }
    match crate::commands::checkout::probe_start_repo(first) {
        Ok(crate::commands::checkout::StartRepoProbe::Live) => {
            if crate::commands::checkout::local_branch_exists(first) {
                StartSecondSlot::Blocked
            } else {
                StartSecondSlot::NewBranchInRepo
            }
        }
        // Unknown, stale, tombstoned, the current repo, or an unreadable
        // catalog: none of these make the slot a cross-repo branch name.
        _ => StartSecondSlot::LocalBase,
    }
}

/// Position-2 completion for `daft go <repo> <branch>`: branches of the
/// repo named by `DAFT_COMPLETE_GO_FIRST` (set by the shell snippets), plus
/// that repo's forge `pr:`/`mr:` targets — the branch slot accepts them
/// (`daft go api pr:9` opens api's PR 9), so Tab offers the *target* repo's
/// candidates, not the caller's. Empty when the first word isn't a live
/// catalog repo — position 2 then means a base branch for `-b`, which keeps
/// its default completion (and stays forge-free: the create-family guard
/// rejects basing a new branch on a PR ref).
fn complete_go_second(first_word: &str, prefix: &str) -> Vec<CompletionEntry> {
    let Some(row) = live_catalog_repo(first_word) else {
        return Vec::new();
    };
    let root = std::path::Path::new(&row.path);
    let mut entries = repo_branch_entries(root, &row.name, prefix, true);
    entries.extend(complete_forge_targets(prefix, Some(root)));
    entries
}

/// Branches of the catalog repo named by a `--repo <name>` already on the
/// command line, which the shell snippets pass via `DAFT_COMPLETE_REPO_FLAG`.
///
/// A miss completes *nothing* rather than falling back to the cwd repo:
/// offering the caller's branches for a removal aimed elsewhere would suggest
/// names that don't exist in the target — on a destructive verb.
fn cross_repo_branches(needle: &str, prefix: &str) -> Vec<CompletionEntry> {
    let Some(row) = live_catalog_repo(needle) else {
        return Vec::new();
    };
    // Local heads only: `daft remove` deletes local branches, and even
    // `--remote` names the local branch whose upstream is being deleted.
    repo_branch_entries(std::path::Path::new(&row.path), &row.name, prefix, false)
}

/// Resolve a catalog repo needle to a live, on-disk entry for completion.
///
/// Resolves through the same [`Catalog::resolve`](crate::catalog::Catalog::resolve)
/// precedence the command itself uses (`resolve_repo_arg`): name → uuid →
/// canonical path / git-common-dir → removed name. Matching by name alone would
/// leave the uuid and path spellings — which the command will happily execute —
/// completing nothing.
///
/// Holds the hot-path contract in one place: silent on every failure. An empty
/// needle, a dead store, an unknown or tombstoned name, or a recorded path
/// that no longer exists all yield `None` — never an error, never stderr. The
/// tombstone and path-exists filters mirror the bar `resolve_repo_arg` enforces
/// before it will operate, so completion offers a target iff the command would
/// act on it.
fn live_catalog_repo(needle: &str) -> Option<crate::store::models::CatalogRepoRow> {
    if needle.is_empty() {
        return None;
    }
    let Ok(Some(catalog)) = crate::catalog::Catalog::open_ro() else {
        return None;
    };
    let Ok(Some(row)) = catalog.resolve(needle) else {
        return None;
    };
    if row.removed_at.is_some() {
        return None;
    }
    std::path::Path::new(&row.path).is_dir().then_some(row)
}

/// Branch names of the repo at `root`, deduped, described by the repo's
/// catalog name. `include_remote` widens the set to remote-tracking branches
/// for slots that accept them (`go <repo> <branch>`).
fn repo_branch_entries(
    root: &std::path::Path,
    repo_name: &str,
    prefix: &str,
    include_remote: bool,
) -> Vec<CompletionEntry> {
    let mut globs = vec!["for-each-ref", "--format=%(refname)", "refs/heads"];
    if include_remote {
        globs.push("refs/remotes");
    }
    let Ok(out) = crate::utils::git_command_at(root).args(&globs).output() else {
        return Vec::new();
    };
    if !out.status.success() {
        return Vec::new();
    }
    let mut seen = std::collections::BTreeSet::new();
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|line| {
            // Full refnames disambiguate slashed branch names from remote
            // prefixes: refs/heads/<branch> vs refs/remotes/<remote>/<branch>.
            let name = line.trim();
            if let Some(branch) = name.strip_prefix("refs/heads/") {
                return Some(branch.to_string());
            }
            let rest = name.strip_prefix("refs/remotes/")?;
            let (_, branch) = rest.split_once('/')?;
            if branch == "HEAD" {
                return None;
            }
            Some(branch.to_string())
        })
        .filter(|name| name.starts_with(prefix) && seen.insert(name.clone()))
        .map(|name| CompletionEntry {
            name,
            group: CompletionGroup::Local,
            description: repo_name.to_string(),
        })
        .collect()
}

/// Suggest common branch name patterns for new branches
#[allow(dead_code)]
fn suggest_new_branch_names(prefix: &str) -> Vec<String> {
    let patterns = [
        "feature/",
        "bugfix/",
        "hotfix/",
        "release/",
        "fix/",
        "feat/",
        "chore/",
        "docs/",
        "test/",
        "refactor/",
    ];

    patterns
        .iter()
        .filter(|pattern| pattern.starts_with(prefix))
        .map(|pattern| pattern.to_string())
        .collect()
}

/// Complete available layout names (built-in + custom from global config).
///
/// Output format: `name\tdescription — template` (tab-separated for shells
/// that support descriptions).
fn complete_layouts(prefix: &str) -> Result<Vec<String>> {
    use crate::core::global_config::GlobalConfig;
    use crate::core::layout::BuiltinLayout;

    let mut entries: Vec<String> = Vec::new();

    // Built-in layouts
    let descriptions: &[(&str, &str)] = &[
        ("contained", "Bare repo, worktrees inside"),
        ("contained-classic", "Regular clone, worktrees beside it"),
        ("contained-flat", "Bare repo, flat branch dirs"),
        ("sibling", "Worktrees next to repo (default)"),
        ("nested", "Hidden .worktrees/ subdir"),
        ("centralized", "Worktrees in XDG data dir"),
    ];

    for builtin in BuiltinLayout::all() {
        let name = builtin.name();
        if !name.starts_with(prefix) {
            continue;
        }
        let desc = descriptions
            .iter()
            .find(|(n, _)| *n == name)
            .map(|(_, d)| *d)
            .unwrap_or("");
        let layout = builtin.to_layout();
        entries.push(format!("{name}\t{desc:<36}— {}", layout.template));
    }

    // Custom layouts from global config
    if let Ok(config) = GlobalConfig::load() {
        for (name, custom) in &config.layouts {
            if !name.starts_with(prefix) {
                continue;
            }
            // Skip if it shadows a built-in (already listed)
            if BuiltinLayout::from_name(name).is_some() {
                continue;
            }
            let desc = "custom";
            entries.push(format!("{name}\t{desc:<36}— {}", custom.template));
        }
    }

    Ok(entries)
}

/// Complete configured hook types from the current worktree's daft.yml.
fn complete_configured_hooks(prefix: &str) -> Result<Vec<String>> {
    let worktree_root = find_worktree_root().ok();
    let root = match worktree_root {
        Some(ref r) => r.as_path(),
        None => return Ok(vec![]),
    };

    let config = yaml_config_loader::load_merged_config(root).ok().flatten();

    match config {
        Some(cfg) => {
            let mut names: Vec<String> = cfg
                .hooks
                .keys()
                .filter(|name| name.starts_with(prefix))
                .cloned()
                .collect();
            names.sort();
            Ok(names)
        }
        None => Ok(vec![]),
    }
}

/// Complete task names for `daft run <TAB>` from the current worktree's merged
/// daft.yml. A single in-process config read — no subprocess — to stay within
/// the `__complete` latency budget.
fn complete_task_names(prefix: &str) -> Result<Vec<String>> {
    let Some(root) = find_worktree_root().ok() else {
        return Ok(vec![]);
    };
    let config = yaml_config_loader::load_merged_config(root.as_path())
        .ok()
        .flatten();

    match config {
        Some(cfg) => {
            let mut names: Vec<String> = cfg
                .tasks
                .keys()
                .filter(|name| name.starts_with(prefix))
                .cloned()
                .collect();
            names.sort();
            Ok(names)
        }
        None => Ok(vec![]),
    }
}

/// Complete declared env value names (ports and values) from the current
/// worktree's daft.yml `env:` section. Ad-hoc names are unenumerable by
/// definition, so an undeclared schema completes to nothing.
fn complete_env_names(prefix: &str) -> Result<Vec<String>> {
    let Some(root) = find_worktree_root().ok() else {
        return Ok(vec![]);
    };
    let config = yaml_config_loader::load_merged_config(root.as_path())
        .ok()
        .flatten();
    let Some(env) = config.and_then(|c| c.env) else {
        return Ok(vec![]);
    };
    let mut names: Vec<String> = env
        .resolved_ports()
        .into_iter()
        .map(|(name, _)| name)
        .chain(env.values.unwrap_or_default().into_keys())
        .filter(|name| name.starts_with(prefix))
        .collect();
    names.sort();
    names.dedup();
    Ok(names)
}

/// Complete `--skip-hooks` selector values from the current worktree's
/// daft.yml: the `all` wildcard, the configured lifecycle hook-type names
/// (e.g. `worktree-post-create`, `post-clone`), every job name, and a
/// `tag:<tag>` entry per declared tag — the full selector vocabulary, ordered
/// by category (wildcard → hooks → jobs → tags). Only daft lifecycle hook
/// keys are offered as hook-type selectors, since those are the only names the
/// executor matches wholesale. Falls back to just `all` outside a worktree.
fn complete_skip_hooks(prefix: &str) -> Result<Vec<String>> {
    let mut out: Vec<String> = Vec::new();
    if "all".starts_with(prefix) {
        out.push("all".to_string());
    }

    let Some(root) = find_worktree_root().ok() else {
        return Ok(out);
    };
    let Some(cfg) = yaml_config_loader::load_merged_config(root.as_path())
        .ok()
        .flatten()
    else {
        return Ok(out);
    };

    // Intentionally union job names and tags across *all* configured hooks,
    // not just the hook(s) that would fire for the command being completed.
    // Determining the firing set per command would mean re-deriving create-vs-
    // navigate at completion time (repo-state dependent); the
    // wider vocabulary is the cheaper, predictable choice. A consequence is that
    // e.g. `daft go --skip-hooks <Tab>` may offer a `post-clone` job name that
    // never runs for `go` — harmless (an unmatched selector just warns).
    let mut hooks: Vec<String> = Vec::new();
    let mut jobs: Vec<String> = Vec::new();
    let mut tags: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    for (hook_name, def) in &cfg.hooks {
        if crate::hooks::HookType::from_yaml_name(hook_name).is_some() {
            hooks.push(hook_name.clone());
        }
        for job in yaml_config_loader::get_effective_jobs(def) {
            if let Some(name) = job.name {
                jobs.push(name);
            }
            if let Some(job_tags) = job.tags {
                tags.extend(job_tags);
            }
        }
    }
    hooks.sort();
    hooks.dedup();
    jobs.sort();
    jobs.dedup();

    out.extend(hooks.into_iter().filter(|h| h.starts_with(prefix)));
    out.extend(jobs.into_iter().filter(|j| j.starts_with(prefix)));
    out.extend(
        tags.into_iter()
            .map(|t| format!("tag:{t}"))
            .filter(|s| s.starts_with(prefix)),
    );
    out.dedup();
    Ok(out)
}

/// Complete job names within a hook type.
///
/// The hook type is passed via the `DAFT_COMPLETE_HOOK` environment variable.
fn complete_hook_jobs(prefix: &str, _verbose: bool) -> Result<Vec<String>> {
    let hook_name = match std::env::var("DAFT_COMPLETE_HOOK") {
        Ok(name) => name,
        Err(_) => return Ok(vec![]),
    };

    let worktree_root = find_worktree_root().ok();
    let root = match worktree_root {
        Some(ref r) => r.as_path(),
        None => return Ok(vec![]),
    };

    let config = yaml_config_loader::load_merged_config(root).ok().flatten();

    let config = match config {
        Some(c) => c,
        None => return Ok(vec![]),
    };

    let hook_def = match config.hooks.get(&hook_name) {
        Some(def) => def,
        None => return Ok(vec![]),
    };

    let jobs = yaml_config_loader::get_effective_jobs(hook_def);
    let mut entries: Vec<String> = jobs
        .iter()
        .filter_map(|j| {
            let name = j.name.as_ref()?;
            if !name.starts_with(prefix) {
                return None;
            }
            Some(if let Some(ref desc) = j.description {
                format!("{name}\t{desc}")
            } else {
                name.clone()
            })
        })
        .collect();
    entries.sort();
    entries.dedup();
    Ok(entries)
}

/// Complete declared shared file paths from daft.yml.
fn complete_shared_files(prefix: &str) -> Result<Vec<String>> {
    let root = find_project_root().ok();
    let root = match root {
        Some(ref r) => r.as_path(),
        None => return Ok(vec![]),
    };

    let paths = crate::core::shared::read_shared_paths(root).unwrap_or_default();
    let mut entries: Vec<String> = paths
        .into_iter()
        .filter(|p| p.starts_with(prefix))
        .collect();
    entries.sort();
    Ok(entries)
}

/// Complete relation labels for `daft repo unlink <TAB>`. Sources labels from
/// the *same* file `unlink` edits — the located manifest — rather than the
/// merged view (`current_repo_relations()`), which folds in `extends:` and
/// daft.local.yml. Offering a label declared only in an overlay would suggest
/// something `unlink` can't remove (it edits one physical daft.yml), so
/// completion and the command must read the same source. Manifest read only,
/// no catalog open — cheaper than the merged walk, too.
fn complete_relation_labels(prefix: &str) -> Result<Vec<String>> {
    let text = crate::commands::repo::relation_io::locate_manifest()
        .map(|target| target.text)
        .unwrap_or_default();
    let entries = crate::catalog::relations_edit::parse_relations(&text).unwrap_or_default();
    let mut labels: Vec<String> = entries
        .iter()
        .map(|entry| entry.label().to_string())
        .filter(|label| label.starts_with(prefix))
        .collect();
    labels.sort();
    labels.dedup();
    Ok(labels)
}

/// Complete worktree directory names.
fn complete_worktree_names(prefix: &str) -> Result<Vec<String>> {
    let paths = crate::core::shared::list_worktree_paths().unwrap_or_default();
    let mut entries: Vec<String> = paths
        .iter()
        .filter_map(|p| {
            let name = p.file_name()?.to_string_lossy().to_string();
            if name.starts_with(prefix) {
                Some(name)
            } else {
                None
            }
        })
        .collect();
    entries.sort();
    entries.dedup();
    Ok(entries)
}

/// Complete job addresses for `hooks jobs logs/cancel/retry`.
///
/// Supports three levels of colon-separated addressing:
/// - `name` or `abcd` (0 colons): job names from latest invocation + short IDs
/// - `abcd:name` (1 colon): jobs within a specific invocation OR invocations for a worktree
/// - `worktree:abcd:name` (2 colons): jobs within a specific worktree+invocation
fn complete_job_addresses(prefix: &str) -> Result<Vec<String>> {
    use crate::coordinator::adapters::SqliteJobsStore;
    use crate::coordinator::log_store::LogStore;

    let repo_hash = match crate::core::repo_identity::compute_repo_id() {
        Ok(h) => h,
        Err(_) => return Ok(vec![]),
    };

    let store = match LogStore::for_repo(&repo_hash) {
        Ok(s) => s,
        Err(_) => return Ok(vec![]),
    };
    // The completion entry-point pays a single SQLite open per Tab press;
    // each colon-branch below reuses the same store for batched
    // `list_jobs_for_invocation` queries (one query per invocation, not
    // one query per job). On a populated state dir this keeps the
    // critical path comparable to the previous meta.json filesystem scan.
    let job_store = SqliteJobsStore::for_repo_base(&store.base_dir).ok();

    let current_worktree = crate::core::repo::get_current_branch().unwrap_or_default();
    let now = chrono::Utc::now();

    let colon_count = prefix.matches(':').count();

    match colon_count {
        0 => {
            // First level: job names from latest invocation + invocation short IDs
            let invocations = store
                .list_invocations_for_worktree(&current_worktree)
                .unwrap_or_default();
            let mut entries = Vec::new();

            // Job names from the latest invocation
            let mut job_rows: Vec<(String, Vec<String>)> = Vec::new();
            if let Some(latest) = invocations.last() {
                let metas = jobs_for_invocation(&job_store, &repo_hash, &latest.invocation_id);
                for meta in &metas {
                    if meta.name.starts_with(prefix) {
                        let short_id = &latest.invocation_id[..4.min(latest.invocation_id.len())];
                        let ago = crate::output::format::shorthand_from_seconds(
                            now.signed_duration_since(latest.created_at).num_seconds(),
                        );
                        job_rows.push((
                            meta.name.clone(),
                            vec![
                                job_status_icon(&meta.status).to_string(),
                                format!("-- {ago} ago"),
                                format!("[{short_id}]"),
                            ],
                        ));
                    }
                }
            }
            entries.extend(format_section_rows("JOB", job_rows));

            // Invocation short IDs
            let mut inv_rows: Vec<(String, Vec<String>)> = Vec::new();
            for inv in &invocations {
                let short_id = &inv.invocation_id[..4.min(inv.invocation_id.len())];
                if short_id.starts_with(prefix) {
                    let ago = crate::output::format::shorthand_from_seconds(
                        now.signed_duration_since(inv.created_at).num_seconds(),
                    );
                    let job_count =
                        jobs_for_invocation(&job_store, &repo_hash, &inv.invocation_id).len();
                    inv_rows.push((
                        short_id.to_string(),
                        vec![
                            inv.trigger_command.clone(),
                            format!("-- {ago} ago"),
                            format!("({job_count} job{})", if job_count == 1 { "" } else { "s" }),
                        ],
                    ));
                }
            }
            entries.extend(format_section_rows("INV", inv_rows));

            // Worktree-name drill-down candidates. The current worktree's
            // invocations are already shown above as bare short IDs, so
            // skip it here to avoid noise. The trailing `:` lets the user
            // chain straight into the colon_count==1 branch (which handles
            // `feature:1f2b` → invocation IDs under that worktree).
            let all_invocations = store.list_invocations().unwrap_or_default();
            let worktrees = store.list_distinct_worktrees().unwrap_or_default();
            entries.extend(worktree_drilldown_entries(
                &all_invocations,
                &worktrees,
                &current_worktree,
                prefix,
                now,
            ));

            Ok(entries)
        }
        1 => {
            // After one colon: try as inv:job, then as worktree:inv
            let (before, after) = prefix.split_once(':').unwrap_or(("", ""));

            let invocations = store
                .list_invocations_for_worktree(&current_worktree)
                .unwrap_or_default();
            let matching: Vec<_> = invocations
                .iter()
                .filter(|inv| inv.invocation_id.starts_with(before))
                .collect();

            if matching.len() == 1 {
                // inv:job completions
                let inv = matching[0];
                let short_id = &inv.invocation_id[..4.min(inv.invocation_id.len())];
                let metas = jobs_for_invocation(&job_store, &repo_hash, &inv.invocation_id);
                let mut rows: Vec<(String, Vec<String>)> = Vec::new();
                for meta in &metas {
                    if meta.name.starts_with(after) {
                        rows.push((
                            format!("{short_id}:{}", meta.name),
                            vec![job_status_icon(&meta.status).to_string()],
                        ));
                    }
                }
                return Ok(format_section_rows("JOB", rows));
            }

            // Try as worktree: prefix
            let wt_invocations = store
                .list_invocations_for_worktree(before)
                .unwrap_or_default();
            let mut rows: Vec<(String, Vec<String>)> = Vec::new();
            for inv in &wt_invocations {
                let short_id = &inv.invocation_id[..4.min(inv.invocation_id.len())];
                if short_id.starts_with(after) {
                    let ago = crate::output::format::shorthand_from_seconds(
                        now.signed_duration_since(inv.created_at).num_seconds(),
                    );
                    rows.push((
                        format!("{before}:{short_id}"),
                        vec![inv.trigger_command.clone(), format!("-- {ago} ago")],
                    ));
                }
            }
            Ok(format_section_rows("INV", rows))
        }
        2 => {
            // worktree:inv:job
            let parts: Vec<&str> = prefix.rsplitn(3, ':').collect();
            let (job_prefix, inv_prefix, wt) = (parts[0], parts[1], parts[2]);
            let invocations = store.list_invocations_for_worktree(wt).unwrap_or_default();
            let matching: Vec<_> = invocations
                .iter()
                .filter(|inv| inv.invocation_id.starts_with(inv_prefix))
                .collect();

            if matching.len() != 1 {
                return Ok(vec![]);
            }
            let inv = matching[0];
            let short_id = &inv.invocation_id[..4.min(inv.invocation_id.len())];
            let metas = jobs_for_invocation(&job_store, &repo_hash, &inv.invocation_id);
            let mut rows: Vec<(String, Vec<String>)> = Vec::new();
            for meta in &metas {
                if meta.name.starts_with(job_prefix) {
                    rows.push((
                        format!("{wt}:{short_id}:{}", meta.name),
                        vec![job_status_icon(&meta.status).to_string()],
                    ));
                }
            }
            Ok(format_section_rows("JOB", rows))
        }
        _ => Ok(vec![]),
    }
}

/// Batched per-invocation job lookup for the completion hot path.
///
/// Each `daft __complete` invocation pays one SQLite open; this helper
/// turns each per-invocation pass into a single `list_jobs_for_invocation`
/// query instead of one filesystem `read_meta` call per job dir. Returns
/// an empty vec when the store hasn't been opened yet or when the query
/// fails (completion is best-effort — silence beats panicking on Tab).
fn jobs_for_invocation(
    job_store: &Option<crate::coordinator::adapters::SqliteJobsStore>,
    repo_hash: &str,
    invocation_id: &str,
) -> Vec<crate::coordinator::log_store::JobMeta> {
    use crate::coordinator::ports::JobsStorePort;
    let Some(js) = job_store else {
        return Vec::new();
    };
    js.list_jobs_for_invocation(repo_hash, invocation_id)
        .unwrap_or_default()
        .into_iter()
        .map(crate::coordinator::log_store::job_meta_from_row)
        .collect()
}

/// Build worktree-drill-down entries for the colon_count==0 branch of
/// `hooks-jobs-job` completion. Pure helper extracted for unit testing —
/// `complete_job_addresses` itself depends on global repo state.
///
/// Emits one `<wt>:\tworktree\t<count>, <ago>` entry per distinct worktree
/// that (a) is not the current worktree, (b) starts with `prefix`. The
/// trailing colon lets the shell hand off to the colon_count==1 branch
/// once the user accepts the candidate.
fn worktree_drilldown_entries(
    invocations: &[crate::coordinator::log_store::InvocationMeta],
    distinct_worktrees: &[String],
    current_worktree: &str,
    prefix: &str,
    now: chrono::DateTime<chrono::Utc>,
) -> Vec<String> {
    let mut rows: Vec<(String, Vec<String>)> = Vec::new();
    for wt in distinct_worktrees {
        if wt == current_worktree {
            continue;
        }
        if !wt.starts_with(prefix) {
            continue;
        }
        let wt_invs: Vec<_> = invocations.iter().filter(|i| i.worktree == *wt).collect();
        let inv_count = wt_invs.len();
        let latest = wt_invs.iter().map(|i| i.created_at).max();
        let ago = latest
            .map(|t| {
                crate::output::format::shorthand_from_seconds(
                    now.signed_duration_since(t).num_seconds(),
                )
            })
            .unwrap_or_else(|| "unknown".to_string());
        rows.push((
            format!("{wt}:"),
            vec![
                "worktree".to_string(),
                format!(
                    "{inv_count} invocation{}, {ago} ago",
                    if inv_count == 1 { "" } else { "s" },
                ),
            ],
        ));
    }
    format_section_rows("WT", rows)
}

/// Map a `JobStatus` to its display icon + label as used in completion
/// menu descriptions. The same mapping appears in three colon-count
/// branches of `complete_job_addresses` plus `complete_retry_targets`,
/// so it's centralized here.
fn job_status_icon(status: &crate::coordinator::log_store::JobStatus) -> &'static str {
    use crate::coordinator::log_store::JobStatus;
    match status {
        JobStatus::Completed => "\u{2713} completed",
        JobStatus::Failed => "\u{2717} failed",
        JobStatus::Running => "\u{27f3} running",
        JobStatus::Cancelling => "\u{27f3} cancelling",
        JobStatus::Cancelled => "\u{2014} cancelled",
        JobStatus::Crashed => "\u{2717} crashed",
        JobStatus::Skipped => "\u{2014} skipped",
        JobStatus::Unknown => "\u{2717} unknown",
    }
}

/// Format a completion section as `KIND\t<value>\t<display>` lines.
///
/// `kind` is a short tag (e.g. `JOB`, `INV`, `WT`) the zsh wrapper uses
/// to bucket entries into separate `compadd -V <kind>` groups so they
/// cluster instead of intermixing alphabetically. `<value>` is the bare
/// token inserted on accept; `<display>` is the fully formatted line
/// shown in the menu, with the value padded to the section-wide max
/// width plus per-cell padding so columns align within the group.
///
/// Bash users see only `<value>` (its wrapper drops the KIND prefix);
/// fish completions register flags declaratively and bypass this path.
///
/// `visible_width` is used so multi-byte status icons (`✓`, `✗`, `⟳`)
/// and any future ANSI in cell content size correctly.
fn format_section_rows(kind: &str, rows: Vec<(String, Vec<String>)>) -> Vec<String> {
    if rows.is_empty() {
        return Vec::new();
    }
    let max_value_width = rows
        .iter()
        .map(|(v, _)| crate::output::format::visible_width(v))
        .max()
        .unwrap_or(0);
    let n_cells = rows.iter().map(|(_, c)| c.len()).max().unwrap_or(0);
    let mut max_cell_widths = vec![0usize; n_cells];
    for (_, cells) in &rows {
        for (i, cell) in cells.iter().enumerate() {
            let w = crate::output::format::visible_width(cell);
            if w > max_cell_widths[i] {
                max_cell_widths[i] = w;
            }
        }
    }
    rows.into_iter()
        .map(|(value, cells)| {
            let value_pad =
                max_value_width.saturating_sub(crate::output::format::visible_width(&value));
            let padded_value = format!("{value}{}", " ".repeat(value_pad));
            let padded_cells: Vec<String> = cells
                .iter()
                .enumerate()
                .map(|(i, cell)| {
                    let w = crate::output::format::visible_width(cell);
                    let pad = max_cell_widths[i].saturating_sub(w);
                    format!("{cell}{}", " ".repeat(pad))
                })
                .collect();
            let display = format!("{padded_value}  {}", padded_cells.join(" "));
            format!("{kind}\t{value}\t{display}")
        })
        .collect()
}

/// Pad the value column of `<value>\t<description>`-shaped completion
/// entries so the description column starts at the same x position
/// regardless of value width. The zsh wrapper replaces `\t` with two
/// spaces and emits the descriptions verbatim, so without this the menu
/// shows ragged columns. Bash users see the value-only candidates and
/// are unaffected; entries that don't carry a `\t` pass through.
fn align_completion_columns(entries: Vec<String>) -> Vec<String> {
    let max_value_width = entries
        .iter()
        .filter_map(|e| {
            e.split_once('\t')
                .map(|(v, _)| crate::output::format::visible_width(v))
        })
        .max()
        .unwrap_or(0);

    entries
        .into_iter()
        .map(|e| match e.split_once('\t') {
            Some((value, rest)) => {
                let pad =
                    max_value_width.saturating_sub(crate::output::format::visible_width(value));
                let padding = " ".repeat(pad);
                format!("{value}\t{padding}{rest}")
            }
            None => e,
        })
        .collect()
}

/// Complete retry targets for `hooks jobs retry <TAB>`.
///
/// Offers three categories of completions filtered to things that actually have
/// failed or cancelled jobs:
/// - Hook types with failures
/// - Invocation short IDs with failures
/// - Job names from the most recent failing invocation
fn complete_retry_targets(prefix: &str) -> Result<Vec<String>> {
    use crate::coordinator::adapters::SqliteJobsStore;
    use crate::coordinator::log_store::{JobStatus, LogStore};

    let repo_hash = match crate::core::repo_identity::compute_repo_id() {
        Ok(h) => h,
        Err(_) => return Ok(vec![]),
    };

    let store = match LogStore::for_repo(&repo_hash) {
        Ok(s) => s,
        Err(_) => return Ok(vec![]),
    };
    let job_store = SqliteJobsStore::for_repo_base(&store.base_dir).ok();

    let current_worktree = crate::core::repo::get_current_branch().unwrap_or_default();
    let now = chrono::Utc::now();
    let invocations = store
        .list_invocations_for_worktree(&current_worktree)
        .unwrap_or_default();

    let mut entries = Vec::new();

    // 1. Hook types with failures
    let mut hooks_with_failures: std::collections::HashMap<String, (usize, usize)> =
        std::collections::HashMap::new();
    for inv in &invocations {
        let failed_count = jobs_for_invocation(&job_store, &repo_hash, &inv.invocation_id)
            .into_iter()
            .filter(|m| matches!(m.status, JobStatus::Failed | JobStatus::Cancelled))
            .count();
        if failed_count > 0 {
            let entry = hooks_with_failures
                .entry(inv.hook_type.clone())
                .or_insert((0, 0));
            entry.0 += failed_count;
            entry.1 += 1;
        }
    }
    for (hook, (failed, inv_count)) in &hooks_with_failures {
        if hook.starts_with(prefix) {
            entries.push(format!(
                "{hook}\thook -- {failed} failed across {inv_count} invocation{}",
                if *inv_count == 1 { "" } else { "s" },
            ));
        }
    }

    // 2. Invocation short IDs with failures
    for inv in &invocations {
        let short_id = &inv.invocation_id[..4.min(inv.invocation_id.len())];
        if !short_id.starts_with(prefix) {
            continue;
        }
        let failed_count = jobs_for_invocation(&job_store, &repo_hash, &inv.invocation_id)
            .into_iter()
            .filter(|m| matches!(m.status, JobStatus::Failed | JobStatus::Cancelled))
            .count();
        if failed_count > 0 {
            let ago = crate::output::format::shorthand_from_seconds(
                now.signed_duration_since(inv.created_at).num_seconds(),
            );
            entries.push(format!(
                "{short_id}\tinvocation -- {}, {failed_count} failed, {ago} ago",
                inv.trigger_command,
            ));
        }
    }

    // 3. Job names from latest invocation with failures
    for inv in invocations.iter().rev() {
        let failed_jobs: Vec<_> = jobs_for_invocation(&job_store, &repo_hash, &inv.invocation_id)
            .into_iter()
            .filter(|m| matches!(m.status, JobStatus::Failed | JobStatus::Cancelled))
            .collect();
        if !failed_jobs.is_empty() {
            let short_id = &inv.invocation_id[..4.min(inv.invocation_id.len())];
            let ago = crate::output::format::shorthand_from_seconds(
                now.signed_duration_since(inv.created_at).num_seconds(),
            );
            for meta in &failed_jobs {
                if meta.name.starts_with(prefix) {
                    entries.push(format!(
                        "{}\tjob -- failed in {short_id}, {ago} ago",
                        meta.name,
                    ));
                }
            }
            break;
        }
    }

    Ok(entries)
}

fn complete_retry_worktrees(prefix: &str) -> Result<Vec<String>> {
    use crate::coordinator::adapters::SqliteJobsStore;
    use crate::coordinator::log_store::{JobStatus, LogStore};

    let repo_hash = match crate::core::repo_identity::compute_repo_id() {
        Ok(h) => h,
        Err(_) => return Ok(vec![]),
    };
    let store = match LogStore::for_repo(&repo_hash) {
        Ok(s) => s,
        Err(_) => return Ok(vec![]),
    };
    let job_store = SqliteJobsStore::for_repo_base(&store.base_dir).ok();

    let now = chrono::Utc::now();
    let invocations = store.list_invocations().unwrap_or_default();

    let mut worktree_stats: std::collections::HashMap<
        String,
        (usize, chrono::DateTime<chrono::Utc>),
    > = std::collections::HashMap::new();
    for inv in &invocations {
        let failed = jobs_for_invocation(&job_store, &repo_hash, &inv.invocation_id)
            .into_iter()
            .filter(|m| matches!(m.status, JobStatus::Failed | JobStatus::Cancelled))
            .count();
        let entry = worktree_stats
            .entry(inv.worktree.clone())
            .or_insert((0, inv.created_at));
        entry.0 += failed;
        if inv.created_at > entry.1 {
            entry.1 = inv.created_at;
        }
    }

    let mut entries = Vec::new();
    for (wt, (failed, latest)) in &worktree_stats {
        if *failed == 0 {
            continue;
        }
        if wt.starts_with(prefix) {
            let ago = crate::output::format::shorthand_from_seconds(
                now.signed_duration_since(*latest).num_seconds(),
            );
            entries.push(format!("{wt}\tworktree\t{failed} failed, {ago} ago"));
        }
    }
    Ok(entries)
}

fn complete_listing_worktrees(prefix: &str) -> Result<Vec<String>> {
    use crate::coordinator::log_store::LogStore;

    let repo_hash = match crate::core::repo_identity::compute_repo_id() {
        Ok(h) => h,
        Err(_) => return Ok(vec![]),
    };
    let store = match LogStore::for_repo(&repo_hash) {
        Ok(s) => s,
        Err(_) => return Ok(vec![]),
    };

    let now = chrono::Utc::now();
    let invocations = store.list_invocations().unwrap_or_default();
    let worktrees = store.list_distinct_worktrees().unwrap_or_default();

    let mut entries = Vec::new();
    for wt in &worktrees {
        if !wt.starts_with(prefix) {
            continue;
        }
        let wt_invs: Vec<_> = invocations.iter().filter(|i| i.worktree == *wt).collect();
        let latest = wt_invs.iter().map(|i| i.created_at).max();
        let ago = latest
            .map(|t| {
                crate::output::format::shorthand_from_seconds(
                    now.signed_duration_since(t).num_seconds(),
                )
            })
            .unwrap_or_else(|| "unknown".to_string());
        let inv_count = wt_invs.len();
        entries.push(format!(
            "{wt}\tworktree\t{inv_count} invocation{}, {ago} ago",
            if inv_count == 1 { "" } else { "s" },
        ));
    }
    Ok(entries)
}

fn complete_hook_types(prefix: &str) -> Result<Vec<String>> {
    use crate::coordinator::log_store::LogStore;

    let repo_hash = match crate::core::repo_identity::compute_repo_id() {
        Ok(h) => h,
        Err(_) => return Ok(vec![]),
    };
    let store = match LogStore::for_repo(&repo_hash) {
        Ok(s) => s,
        Err(_) => return Ok(vec![]),
    };

    let invocations = store.list_invocations().unwrap_or_default();
    let mut hook_counts: std::collections::HashMap<String, usize> =
        std::collections::HashMap::new();
    for inv in &invocations {
        *hook_counts.entry(inv.hook_type.clone()).or_insert(0) += 1;
    }

    let mut entries = Vec::new();
    for (hook, count) in &hook_counts {
        if hook.starts_with(prefix) {
            entries.push(format!(
                "{hook}\thook\t{count} invocation{}",
                if *count == 1 { "" } else { "s" },
            ));
        }
    }
    Ok(entries)
}

/// Find the project root (parent of git common dir).
fn find_project_root() -> Result<std::path::PathBuf> {
    let repo = discover_repo()?;
    let common_dir = repo.common_dir().to_path_buf();
    let canonical = common_dir.canonicalize().with_context(|| {
        format!(
            "Failed to canonicalize git directory: {}",
            common_dir.display()
        )
    })?;
    canonical
        .parent()
        .map(|p| p.to_path_buf())
        .ok_or_else(|| anyhow::anyhow!("Git common dir has no parent"))
}

/// Find the worktree root directory (for completions).
fn find_worktree_root() -> Result<std::path::PathBuf> {
    let repo = discover_repo()?;
    repo.workdir()
        .map(|p| p.to_path_buf())
        .ok_or_else(|| anyhow::anyhow!("Not inside a worktree (bare repository)"))
}

/// Read multi-remote and default-remote settings from the repo's in-memory
/// config snapshot (zero subprocess overhead).
fn read_remote_config(repo: &gix::Repository) -> (String, bool) {
    use crate::core::settings::{defaults, keys};

    let config = repo.config_snapshot();
    let multi_remote_enabled = config
        .boolean(keys::multi_remote::ENABLED)
        .unwrap_or(defaults::MULTI_REMOTE_ENABLED);
    let default_remote = if multi_remote_enabled {
        config
            .string(keys::multi_remote::DEFAULT_REMOTE)
            .map(|v| v.to_string())
            .unwrap_or_else(|| defaults::MULTI_REMOTE_DEFAULT_REMOTE.to_string())
    } else {
        config
            .string(keys::REMOTE)
            .map(|v| v.to_string())
            .unwrap_or_else(|| defaults::REMOTE.to_string())
    };
    (default_remote, multi_remote_enabled)
}

/// Read the completion columns config from the repo's in-memory config
/// snapshot (zero subprocess overhead). Falls back to defaults on missing
/// or invalid config.
fn read_completion_columns(repo: &gix::Repository) -> Vec<CompletionColumn> {
    use crate::core::settings::keys;

    let config = repo.config_snapshot();
    match config.string(keys::completions::BRANCHES_COLUMNS) {
        Some(value) => CompletionColumnSelection::parse(&value.to_string())
            .unwrap_or_else(|_| CompletionColumn::completion_defaults().to_vec()),
        None => CompletionColumn::completion_defaults().to_vec(),
    }
}

/// Status flags for a worktree branch (tracked changes / untracked files).
pub(crate) struct WorktreeStatus {
    has_tracked_changes: bool,
    has_untracked: bool,
}

/// Check dirty status for all worktrees in parallel using gitoxide.
/// Returns a map from branch name to status flags.
/// Returns an empty map when both flags are false (zero cost path).
fn collect_worktree_statuses(
    worktrees: &[(String, std::path::PathBuf)],
    check_tracked: bool,
    check_untracked: bool,
) -> std::collections::HashMap<String, WorktreeStatus> {
    use std::collections::HashMap;

    if !check_tracked && !check_untracked {
        return HashMap::new();
    }

    std::thread::scope(|scope| {
        let handles: Vec<_> = worktrees
            .iter()
            .map(|(name, path)| {
                let name = name.clone();
                let path = path.clone();
                scope.spawn(move || {
                    let (tracked, untracked) =
                        crate::git::oxide::worktree_dirty_status(&path).unwrap_or((false, false));
                    (
                        name,
                        WorktreeStatus {
                            has_tracked_changes: check_tracked && tracked,
                            has_untracked: check_untracked && untracked,
                        },
                    )
                })
            })
            .collect();

        handles
            .into_iter()
            .filter_map(|h| h.join().ok())
            .collect::<HashMap<_, _>>()
    })
}

/// Shared rich branch completion entry point. Discovers the repo, reads
/// config, collects branch/worktree data according to `config`, and
/// returns grouped completion entries.
fn complete_rich_branches(
    prefix: &str,
    config: &RichCompletionConfig,
) -> Result<Vec<CompletionEntry>> {
    let repo = discover_repo()?;
    let (default_remote, multi_remote_enabled) = read_remote_config(&repo);
    let columns = read_completion_columns(&repo);

    let worktrees = if config.include_worktrees {
        collect_worktrees(&repo)
    } else {
        Vec::new()
    };
    let local = if config.include_local || config.include_worktrees {
        // Always collect local branches when worktrees are included —
        // needed to look up commit ages for worktree entries.
        collect_local_branches(&repo)
    } else {
        Vec::new()
    };
    let remote = if config.include_remote {
        collect_remote_branches(&repo)
    } else {
        Vec::new()
    };
    let current_branch = if config.exclude_current {
        current_worktree_branch(&repo)
    } else {
        None
    };

    let check_tracked = columns.contains(&CompletionColumn::TrackedChanges);
    let check_untracked = columns.contains(&CompletionColumn::Untracked);
    let statuses = collect_worktree_statuses(&worktrees, check_tracked, check_untracked);

    let cwd = std::env::current_dir().ok();
    let mut entries = build_rich_completions(
        &worktrees,
        &local,
        &remote,
        current_branch.as_deref(),
        &default_remote,
        multi_remote_enabled,
        prefix,
        cwd.as_deref(),
        &columns,
        &statuses,
    );

    // If the config excludes local branches but we collected them for
    // worktree age lookup, strip them from the output.
    if !config.include_local {
        entries.retain(|e| e.group != CompletionGroup::Local);
    }

    Ok(entries)
}

/// Format rich completion entries as tab-separated strings for the shell
/// completion protocol: `<name>\t<group>\t<description>`.
/// Catalog repo names matching `word` as a prefix. Hot-path contract: one
/// read-only open, never creates the catalog, empty on any failure, no
/// stderr. Live entries come first; removed names complete too (dimly
/// useful for `repo info` / `hooks jobs --repo` / re-clone) but never
/// shadow a live one.
fn complete_repo_names(word: &str) -> Vec<CompletionEntry> {
    let Ok(Some(catalog)) = crate::catalog::Catalog::open_ro() else {
        return Vec::new();
    };
    let Ok(rows) = catalog.list(true) else {
        return Vec::new();
    };
    let mut seen = std::collections::BTreeSet::new();
    rows.iter()
        .filter(|row| repo_name_matches(&row.name, word))
        .filter(|row| seen.insert(row.name.clone()))
        .map(|row| CompletionEntry {
            name: row.name.clone(),
            group: CompletionGroup::Repo,
            description: if row.removed_at.is_some() {
                "removed".to_string()
            } else {
                row.path.clone()
            },
        })
        .collect()
}

fn format_entries_as_strings(entries: &[CompletionEntry]) -> Vec<String> {
    entries
        .iter()
        .map(|e| format!("{}\t{}\t{}", e.name, e.group.as_str(), e.description))
        .collect()
}

/// Whether the fetch-on-miss fallback could possibly help: the word matched
/// no candidate of any kind, and a fetch could still surface a matching
/// branch. A word containing `:` never gains one — colon is illegal in git
/// refnames — so `pr:`/`mr:` targets and pasted URLs stay pure local
/// lookups no matter how stale the remote refs are.
fn fetch_could_surface_match(prefix: &str, entries: &[CompletionEntry]) -> bool {
    entries.is_empty() && !prefix.is_empty() && !prefix.contains(':')
}

/// Return `true` if the cooldown marker is missing or older than
/// `cooldown`. Used to decide whether the fetch-on-miss path should run.
fn should_run_fetch(marker: &std::path::Path, cooldown: std::time::Duration) -> bool {
    let metadata = match std::fs::metadata(marker) {
        Ok(m) => m,
        Err(_) => return true,
    };
    let mtime = match metadata.modified() {
        Ok(t) => t,
        Err(_) => return true,
    };
    match std::time::SystemTime::now().duration_since(mtime) {
        Ok(age) => age >= cooldown,
        Err(_) => true,
    }
}

/// Create or update the cooldown marker to reflect a just-completed fetch.
fn touch_fetch_marker(marker: &std::path::Path) -> std::io::Result<()> {
    if let Some(parent) = marker.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .open(marker)?;
    filetime::set_file_mtime(
        marker,
        filetime::FileTime::from_system_time(std::time::SystemTime::now()),
    )?;
    Ok(())
}

/// Forge PR/MR targets for the checkout/go branch slots. NEVER invokes
/// `gh`/`glab` — this runs on every Tab keypress, and the hard rule is that
/// the completion path stays local: the literal syntax tokens, the repo's
/// `branch.<name>.merge` config, and the forge-PR cache are the only sources.
/// Best-effort throughout: any failure yields fewer entries, never an error
/// (noise on the Tab path leaks into the shell).
///
/// `repo_root` picks the repo the candidates come from: `None` is the repo
/// the cwd sits in (position 1), `Some(root)` a catalog repo addressed
/// cross-repo — `daft go <repo> pr:<Tab>` completes against the *target*
/// repo's cache and branch config, not the caller's.
fn complete_forge_targets(word: &str, repo_root: Option<&std::path::Path>) -> Vec<CompletionEntry> {
    let mut entries = Vec::new();

    // Literal syntax tokens while the user could still be typing one.
    for (token, description) in [
        (
            "pr:",
            "check out a GitHub pull request by number (a pasted PR/MR URL works too)",
        ),
        ("mr:", "check out a GitLab merge request by number"),
    ] {
        if token.starts_with(word) && word.len() < token.len() {
            entries.push(CompletionEntry {
                name: token.to_string(),
                group: CompletionGroup::Forge,
                description: description.to_string(),
            });
        }
    }
    if !(word.starts_with("pr:") || word.starts_with("mr:")) {
        return entries;
    }

    let mut seen = std::collections::HashSet::new();

    // One bulk cache read serves both sections below: open rows become
    // candidates, and any row supplies status/owner metadata for a PR the
    // user has checked out locally. The cross-repo hash derives from the
    // target's live git dir (not the catalog row's recorded uuid) so it
    // matches what `__refresh-forge` keyed the cache with, even if the repo
    // was re-created since it was cataloged.
    let repo_hash = match repo_root {
        None => crate::core::repo_identity::compute_repo_id().ok(),
        Some(root) => crate::core::repo::git_common_dir_at(root).and_then(|common| {
            crate::core::repo_identity::compute_repo_id_from_common_dir(&common).ok()
        }),
    };
    let rows = repo_hash
        .map(|repo_hash| crate::commands::forge_cache::read_prs(&repo_hash))
        .unwrap_or_default();

    // Cache-backed candidates: the open PRs/MRs from the last refresh. Open
    // only — an open PR's head branch is alive by definition, while a
    // merged/closed PR's branch has usually been deleted on the forge, so it
    // is no longer a useful `go` target (and the Tab path must not ask the
    // forge whether it survived). The description carries two more
    // tab-separated columns — the status glyph as of the last refresh and the
    // PR author — which zsh/fish render alongside the title. Stored titles and
    // authors are sanitized at the persistence boundary, so they are safe for
    // the completion stream.
    for row in &rows {
        if row.state != "open" {
            continue;
        }
        let name = format!("{}:{}", row.kind, row.number);
        if !name.starts_with(word) || !seen.insert(name.clone()) {
            continue;
        }
        entries.push(CompletionEntry {
            name,
            group: CompletionGroup::Forge,
            description: format!("{}\t{}\t{}", row_status_glyph(row), row.author, row.title),
        });
    }

    // Config-backed candidates: PRs already checked out locally
    // (`branch.<name>.merge = refs/pull/N/head`) that the loop above didn't
    // offer — a cold cache, or a PR that merged/closed since checkout. The
    // local branch demonstrably exists, so `go` remains a navigation target
    // regardless of the PR's forge state. One git config read; status/owner
    // columns fill from the cache row when the snapshot still has one.
    let config_dir = match repo_root {
        None => std::env::current_dir().ok(),
        Some(root) => Some(root.to_path_buf()),
    };
    if let Some(dir) = config_dir
        && let Ok(output) = crate::utils::git_command_at(&dir)
            .args(["config", "--get-regexp", r"^branch\..*\.merge$"])
            .output()
        && output.status.success()
    {
        // The same forge-ref shape parser as the list PR-rows path (pr_rows),
        // so completion and `daft list` never disagree about what a forge ref
        // looks like. (The selection differs slightly: list reads typed
        // tracking, which needs a configured `branch.<name>.remote` as well;
        // this read keys off `branch.<name>.merge` alone.)
        // HashMap iteration order is unstable — sort for deterministic
        // completion output (by kind, then number).
        let mut checked_out: Vec<_> = crate::core::worktree::pr_rows::parse_branch_forge_refs(
            &String::from_utf8_lossy(&output.stdout),
        )
        .into_iter()
        .collect();
        checked_out.sort_by(|a, b| {
            a.1.kind
                .tag()
                .cmp(b.1.kind.tag())
                .then(a.1.number.cmp(&b.1.number))
        });
        for (branch, forge_ref) in checked_out {
            let name = format!("{}:{}", forge_ref.kind.tag(), forge_ref.number);
            if !name.starts_with(word) || !seen.insert(name.clone()) {
                continue;
            }
            let cached = rows
                .iter()
                .find(|r| r.kind == forge_ref.kind.tag() && r.number == forge_ref.number);
            let (glyph, owner) =
                cached.map_or(("", ""), |r| (row_status_glyph(r), r.author.as_str()));
            entries.push(CompletionEntry {
                name,
                group: CompletionGroup::Forge,
                description: format!("{glyph}\t{owner}\tchecked out: {branch}"),
            });
        }
    }

    entries
}

/// The colorless status glyph for a cached PR row — the same vocabulary the
/// list column falls back to when colors are off (`✓`/`✗`/`●` CI, `◆` merged,
/// `○` closed, empty for open-without-CI). Completion display strings can't
/// carry color, so the glyph is the status column.
fn row_status_glyph(row: &crate::store::models::ForgePrRow) -> &'static str {
    use crate::core::worktree::forge_ref::{CiStatus, PrStatus};
    let ci = row.ci_status.as_deref().and_then(CiStatus::parse);
    PrStatus::from_state_and_ci(&row.state, ci).glyph()
}

/// Which group a completion entry belongs to, used for visual separation
/// in shells that support per-item tags.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CompletionGroup {
    /// Branch has a worktree — immediate navigation target.
    Worktree,
    /// Local branch without a worktree.
    Local,
    /// Remote-tracking branch not mirrored locally.
    Remote,
    /// A repository from the repo catalog (cross-repo navigation).
    Repo,
    /// A forge PR/MR target (`pr:`/`mr:` tokens and cached PR numbers).
    Forge,
}

impl CompletionGroup {
    fn as_str(self) -> &'static str {
        match self {
            CompletionGroup::Worktree => "worktree",
            CompletionGroup::Local => "local",
            CompletionGroup::Remote => "remote",
            CompletionGroup::Repo => "repo",
            CompletionGroup::Forge => "forge",
        }
    }
}

/// A single completion candidate emitted by `daft __complete` for rich
/// branch completions.
#[derive(Debug, Clone)]
pub(crate) struct CompletionEntry {
    pub name: String,
    pub group: CompletionGroup,
    pub description: String,
}

/// Configuration for which groups to include in rich branch completions.
struct RichCompletionConfig {
    /// Include worktree branches (branches checked out in a worktree).
    include_worktrees: bool,
    /// Include local branches not checked out in any worktree.
    include_local: bool,
    /// Include remote-tracking branches.
    include_remote: bool,
    /// Exclude the branch checked out in the current worktree.
    exclude_current: bool,
}

// Per-command completion configurations.

const CONFIG_CHECKOUT: RichCompletionConfig = RichCompletionConfig {
    include_worktrees: true,
    include_local: true,
    include_remote: true,
    exclude_current: true,
};

const CONFIG_REMOVE: RichCompletionConfig = RichCompletionConfig {
    include_worktrees: true,
    include_local: true,
    include_remote: false,
    exclude_current: false,
};

const CONFIG_RENAME: RichCompletionConfig = RichCompletionConfig {
    include_worktrees: true,
    include_local: false,
    include_remote: false,
    exclude_current: false,
};

const CONFIG_CARRY: RichCompletionConfig = RichCompletionConfig {
    include_worktrees: true,
    include_local: false,
    include_remote: false,
    exclude_current: true,
};

const CONFIG_FETCH: RichCompletionConfig = RichCompletionConfig {
    include_worktrees: true,
    include_local: false,
    include_remote: false,
    exclude_current: false,
};

const CONFIG_EXEC: RichCompletionConfig = RichCompletionConfig {
    include_worktrees: true,
    include_local: false,
    include_remote: false,
    exclude_current: false,
};

/// `daft warm [<worktree>] [--from <worktree>]`: both slots address an existing
/// worktree, so only checked-out branches qualify — a bare local branch has no
/// directory to copy into or out of. The current worktree is included: it is
/// the default target and a valid `--from` when the target is a sibling.
const CONFIG_WARM: RichCompletionConfig = RichCompletionConfig {
    include_worktrees: true,
    include_local: false,
    include_remote: false,
    exclude_current: false,
};

/// `daft layout transform --pivot <branch>`: the worktree that takes the
/// repository root of a bare repository. Only checked-out branches qualify —
/// a branch with no worktree has no directory to promote. The current one is
/// a perfectly good pivot, so it stays in.
const CONFIG_PIVOT: RichCompletionConfig = RichCompletionConfig {
    include_worktrees: true,
    include_local: false,
    include_remote: false,
    exclude_current: false,
};

const CONFIG_BRANCH: RichCompletionConfig = RichCompletionConfig {
    include_worktrees: true,
    include_local: true,
    include_remote: false,
    exclude_current: false,
};

/// `daft push <branch>`: any pushable branch — checked-out worktree branches
/// first (the command's raison d'être), then plain local branches (pushed
/// from the invoking cwd). Remote-tracking names are not pushable targets.
/// The current branch stays in (pushing it is the valid no-op resolution).
const CONFIG_PUSH: RichCompletionConfig = RichCompletionConfig {
    include_worktrees: true,
    include_local: true,
    include_remote: false,
    exclude_current: false,
};

/// Pure grouping/dedupe/filter/sort function for rich branch completions.
///
/// Takes already-collected git data and produces a flat, ordered list of
/// completion entries: worktrees first, then local branches, then remote
/// branches. Within each group, entries are sorted alphabetically.
///
/// Dedupe rules: worktree shadows local and remote; local shadows remote.
/// Shadowing is by stripped-name comparison — a remote-only branch whose
/// stripped name collides with a local or worktree branch is dropped.
///
/// The current worktree (if any) is excluded from the worktree group.
///
/// In single-remote mode, the leading `<default_remote>/` prefix is
/// stripped from remote-branch names. In multi-remote mode the full
/// `<remote>/<branch>` form is preserved. HEAD symrefs (`origin/HEAD`,
/// etc.) are always dropped.
///
/// Entries whose name doesn't start with `prefix` are filtered out.
#[allow(clippy::too_many_arguments)]
pub(crate) fn build_rich_completions(
    worktrees: &[(String, std::path::PathBuf)],
    local_branches: &[(String, RefInfo)],
    remote_branches: &[(String, RefInfo)],
    current_worktree_branch: Option<&str>,
    default_remote: &str,
    multi_remote: bool,
    prefix: &str,
    cwd: Option<&std::path::Path>,
    columns: &[CompletionColumn],
    statuses: &std::collections::HashMap<String, WorktreeStatus>,
) -> Vec<CompletionEntry> {
    use std::collections::HashSet;

    let show_age = columns.contains(&CompletionColumn::Age);
    let show_author = columns.contains(&CompletionColumn::Author);
    let show_path = columns.contains(&CompletionColumn::Path);

    // Worktree group: exclude the current worktree's branch.
    // Look up the commit info from local_branches for each worktree, and
    // pack age, author, and path into the description as "age\tauthor\tpath".
    // Disabled columns emit empty strings to keep the field count fixed.
    let mut wt_entries: Vec<CompletionEntry> = worktrees
        .iter()
        .filter(|(name, _)| Some(name.as_str()) != current_worktree_branch)
        .filter(|(name, _)| name.starts_with(prefix))
        .map(|(name, path)| {
            let info = local_branches
                .iter()
                .find(|(n, _)| n == name)
                .map(|(_, i)| i);
            let age = if show_age {
                info.map(|i| i.age.as_str()).unwrap_or("")
            } else {
                ""
            };
            let author = if show_author {
                info.map(|i| i.author.as_str()).unwrap_or("")
            } else {
                ""
            };
            let display_path = if show_path {
                cwd.and_then(|base| pathdiff::diff_paths(path, base))
                    .unwrap_or_else(|| path.to_path_buf())
            } else {
                std::path::PathBuf::new()
            };

            // Append dirty indicators to the display name.
            let mut display_name = name.clone();
            if let Some(status) = statuses.get(name.as_str()) {
                if status.has_tracked_changes {
                    display_name.push('*');
                }
                if status.has_untracked {
                    display_name.push('?');
                }
            }

            CompletionEntry {
                name: display_name,
                group: CompletionGroup::Worktree,
                description: format!("{}\t{}\t{}", age, author, display_path.display()),
            }
        })
        .collect();
    wt_entries.sort_by(|a, b| a.name.cmp(&b.name));

    // wt_names uses the clean branch name (without indicators) for dedup.
    let wt_names: HashSet<&str> = worktrees
        .iter()
        .filter(|(name, _)| Some(name.as_str()) != current_worktree_branch)
        .filter(|(name, _)| name.starts_with(prefix))
        .map(|(name, _)| name.as_str())
        .collect();

    // Local group: drop anything already in the worktree group.
    let mut local_entries: Vec<CompletionEntry> = local_branches
        .iter()
        .filter(|(name, _)| !wt_names.contains(name.as_str()))
        .filter(|(name, _)| name.starts_with(prefix))
        .map(|(name, info)| {
            let age = if show_age { info.age.as_str() } else { "" };
            let author = if show_author {
                info.author.as_str()
            } else {
                ""
            };
            CompletionEntry {
                name: name.clone(),
                group: CompletionGroup::Local,
                description: format!("{}\t{}", age, author),
            }
        })
        .collect();
    local_entries.sort_by(|a, b| a.name.cmp(&b.name));

    let local_names: HashSet<&str> = local_entries.iter().map(|e| e.name.as_str()).collect();

    // Remote group: drop HEAD symrefs, prefix-strip in single-remote mode,
    // dedupe against worktree + local by stripped name.
    let prefix_to_strip = format!("{default_remote}/");
    let mut remote_entries: Vec<CompletionEntry> = remote_branches
        .iter()
        .filter(|(name, _)| {
            // Drop HEAD symrefs (`origin/HEAD`) and the collapsed HEAD
            // short-form (git emits the bare remote name `origin` for the
            // remote HEAD symref via `for-each-ref --format=%(refname:short)`).
            // Any legitimate remote-tracking branch has a `/` separating
            // the remote name from the branch path.
            !name.ends_with("/HEAD") && name != "HEAD" && name.contains('/')
        })
        .filter_map(|(name, info)| {
            let display = if multi_remote {
                name.clone()
            } else if let Some(stripped) = name.strip_prefix(&prefix_to_strip) {
                stripped.to_string()
            } else {
                // In single-remote mode, a remote from a non-default remote
                // is unusual — keep its full name rather than inventing a
                // shadowing rule.
                name.clone()
            };
            if wt_names.contains(display.as_str()) || local_names.contains(display.as_str()) {
                return None;
            }
            if !display.starts_with(prefix) {
                return None;
            }
            let age = if show_age { info.age.as_str() } else { "" };
            let author = if show_author {
                info.author.as_str()
            } else {
                ""
            };
            Some(CompletionEntry {
                name: display,
                group: CompletionGroup::Remote,
                description: format!("{}\t{}", age, author),
            })
        })
        .collect();
    remote_entries.sort_by(|a, b| a.name.cmp(&b.name));

    let mut out = Vec::with_capacity(wt_entries.len() + local_entries.len() + remote_entries.len());
    out.extend(wt_entries);
    out.extend(local_entries);
    out.extend(remote_entries);
    out
}

/// Format rich completion entries as tab-separated lines for the
/// shell completion protocol: `<name>\t<group>\t<description>`.
#[allow(dead_code)]
pub(crate) fn format_rich_completions(entries: &[CompletionEntry]) -> String {
    let mut out = String::new();
    for entry in entries {
        out.push_str(&entry.name);
        out.push('\t');
        out.push_str(entry.group.as_str());
        out.push('\t');
        out.push_str(&entry.description);
        out.push('\n');
    }
    out
}

#[cfg(test)]
mod tests {
    /// Config-key completion is the whole registry and nothing else.
    ///
    /// It must stay a pure table lookup: this runs on every Tab, and reaching
    /// for the resolver — which does gitoxide discovery — would put a repo
    /// open on the keystroke path.
    #[test]
    fn config_key_completion_offers_every_setting() {
        let all = complete_config_keys("").unwrap();
        assert_eq!(
            all.len(),
            crate::core::settings_spec::all_specs().len()
                + crate::core::settings_spec::BEHAVIORS.len(),
            "every setting and every behavior — both are things `set` accepts"
        );

        // The prefix is carved off a real key rather than typed out: it cannot
        // drift from the registry, and a key-shaped literal here would owe the
        // drift gate a row it is not.
        let key = crate::core::settings::keys::MERGE_STYLE;
        let prefix = &key[..key.len() - "yle".len()];

        let merge = complete_config_keys(prefix).unwrap();
        assert!(merge.iter().any(|e| e.starts_with(&format!("{key}\t"))));
        assert!(merge.iter().all(|e| e.starts_with(prefix)));
        assert!(
            merge.iter().all(|e| e.contains('\t')),
            "each entry carries its help after a tab"
        );

        assert!(
            complete_config_keys("daft.nothing-like-this")
                .unwrap()
                .is_empty()
        );
    }

    /// A behavior name has to be offered in the key slot, or the only way to
    /// discover `remote-sync` is to already know it.
    #[test]
    fn config_key_completion_offers_behavior_names_too() {
        let offered = complete_config_keys("remote").unwrap();
        assert!(
            offered
                .iter()
                .any(|entry| entry.starts_with("remote-sync\t")),
            "{offered:?}"
        );
        assert!(
            offered.iter().all(|entry| entry.contains('\t')),
            "a behavior carries its help like a key does"
        );
    }

    /// The value slot after a behavior is a preset name. Offering `true` there
    /// would complete something `set` refuses.
    #[test]
    fn config_value_completion_offers_presets_for_a_behavior() {
        let values: Vec<String> = config_values_for("remote-sync", "")
            .into_iter()
            .map(|entry| entry.split('\t').next().unwrap().to_string())
            .collect();
        assert_eq!(values, vec!["off", "on"]);

        assert_eq!(
            config_values_for("remote-sync", "o").len(),
            2,
            "both presets start with o"
        );
        assert!(config_values_for("remote-sync", "z").is_empty());

        // A key still completes its own values, unchanged.
        let fetch = config_values_for(crate::core::settings::keys::CHECKOUT_FETCH, "");
        assert!(fetch.iter().any(|entry| entry.starts_with("true\t")));
    }

    use super::*;

    #[test]
    fn forge_tokens_offered_while_typing_the_prefix() {
        // Empty word and partial prefixes offer the literal syntax tokens.
        for word in ["", "p", "pr"] {
            let names: Vec<String> = complete_forge_targets(word, None)
                .into_iter()
                .map(|e| e.name)
                .collect();
            assert!(names.contains(&"pr:".to_string()), "word {word:?}");
        }
        let names: Vec<String> = complete_forge_targets("m", None)
            .into_iter()
            .map(|e| e.name)
            .collect();
        assert_eq!(names, vec!["mr:"]);
        // An ordinary branch-name prefix gets no forge noise.
        assert!(complete_forge_targets("feat", None).is_empty());
    }

    #[test]
    fn forge_entries_use_the_forge_group() {
        for entry in complete_forge_targets("", None) {
            assert_eq!(entry.group.as_str(), "forge");
        }
    }

    /// A cross-repo root that no longer exists (or was never a repo) yields
    /// no candidates and no error — and, with a `pr:`-prefixed word, provably
    /// never falls back to the cwd repo's cache or config.
    #[test]
    fn forge_targets_at_a_dead_root_yield_nothing() {
        let dead = std::path::Path::new("/nonexistent/daft-completion-test");
        assert!(complete_forge_targets("pr:", Some(dead)).is_empty());
        // The literal tokens still offer while typing the prefix — they
        // don't depend on the repo existing.
        let names: Vec<String> = complete_forge_targets("p", Some(dead))
            .into_iter()
            .map(|e| e.name)
            .collect();
        assert_eq!(names, vec!["pr:"]);
    }

    #[test]
    fn fetch_on_miss_only_fires_when_a_fetch_could_help() {
        let no_candidates: Vec<CompletionEntry> = Vec::new();
        let forge_token = vec![CompletionEntry {
            name: "pr:".to_string(),
            group: CompletionGroup::Forge,
            description: String::new(),
        }];
        // A genuine branch-word miss still fetches.
        assert!(fetch_could_surface_match("fea", &no_candidates));
        // Any candidate is a hit — here the pr: syntax token that
        // `daft go p<Tab>` completes to. Fetching would only draw the
        // spinner over the user's command line.
        assert!(!fetch_could_surface_match("p", &forge_token));
        // `:` is illegal in refnames: no fetch can make a branch match
        // pr:99, even with an empty forge cache.
        assert!(!fetch_could_surface_match("pr:99", &no_candidates));
        // Bare <Tab> never fetches.
        assert!(!fetch_could_surface_match("", &no_candidates));
    }

    /// The forge completion's status column speaks the list column's
    /// colorless glyph vocabulary — and stays empty for an open PR without
    /// CI, so the column doesn't invent a state the forge never reported.
    #[test]
    fn forge_completion_status_glyphs_match_the_list_column() {
        let row = |state: &str, ci: Option<&str>| crate::store::models::ForgePrRow {
            repo_hash: "hash".into(),
            kind: "pr".into(),
            number: 7,
            title: "t".into(),
            state: state.into(),
            head_branch: "b".into(),
            is_cross_repo: false,
            ci_status: ci.map(str::to_string),
            url: String::new(),
            author: "alice".into(),
            head_repo_owner: String::new(),
            updated_at: None,
            fetched_at: chrono::Utc::now(),
        };
        assert_eq!(row_status_glyph(&row("open", Some("pass"))), "✓");
        assert_eq!(row_status_glyph(&row("open", Some("fail"))), "✗");
        assert_eq!(row_status_glyph(&row("open", Some("pending"))), "●");
        assert_eq!(row_status_glyph(&row("open", None)), "");
        assert_eq!(row_status_glyph(&row("merged", None)), "◆");
        assert_eq!(row_status_glyph(&row("closed", None)), "○");
    }

    #[test]
    fn test_suggest_new_branch_names() {
        let suggestions = suggest_new_branch_names("fea");
        assert!(suggestions.contains(&"feature/".to_string()));

        let suggestions = suggest_new_branch_names("hot");
        assert!(suggestions.contains(&"hotfix/".to_string()));

        let suggestions = suggest_new_branch_names("");
        assert!(suggestions.len() >= 10); // All patterns
    }

    #[test]
    fn test_suggest_new_branch_names_no_match() {
        let suggestions = suggest_new_branch_names("xyz");
        assert!(suggestions.is_empty());
    }

    // Tests for the rich completion grouping function.

    fn default_columns() -> &'static [CompletionColumn] {
        CompletionColumn::completion_defaults()
    }

    fn empty_statuses() -> std::collections::HashMap<String, WorktreeStatus> {
        std::collections::HashMap::new()
    }

    fn wt(name: &str, path: &str) -> (String, std::path::PathBuf) {
        (name.to_string(), std::path::PathBuf::from(path))
    }

    fn br(name: &str, age: &str) -> (String, RefInfo) {
        (
            name.to_string(),
            RefInfo {
                age: age.to_string(),
                author: String::new(),
            },
        )
    }

    fn br_author(name: &str, age: &str, author: &str) -> (String, RefInfo) {
        (
            name.to_string(),
            RefInfo {
                age: age.to_string(),
                author: author.to_string(),
            },
        )
    }

    #[test]
    fn rich_completions_group_order_is_worktrees_then_local_then_remote() {
        let entries = build_rich_completions(
            &[wt("master", "/tmp/repo/master")],
            &[br("feat/local", "4 days ago")],
            &[br("origin/bug/xyz", "3 weeks ago")],
            None, // no current worktree
            "origin",
            false, // single-remote mode
            "",
            None,
            default_columns(),
            &empty_statuses(),
        );
        let groups: Vec<CompletionGroup> = entries.iter().map(|e| e.group).collect();
        assert_eq!(
            groups,
            vec![
                CompletionGroup::Worktree,
                CompletionGroup::Local,
                CompletionGroup::Remote,
            ],
            "worktrees must come first, then local, then remote"
        );
    }

    #[test]
    fn rich_completions_sort_within_group_alphabetically() {
        let entries = build_rich_completions(
            &[wt("b", "/tmp/b"), wt("a", "/tmp/a")],
            &[br("z", "1 day ago"), br("m", "2 days ago")],
            &[],
            None,
            "origin",
            false,
            "",
            None,
            default_columns(),
            &empty_statuses(),
        );
        let names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, vec!["a", "b", "m", "z"]);
    }

    #[test]
    fn rich_completions_local_shadows_remote() {
        let entries = build_rich_completions(
            &[],
            &[br("feat/shared", "1 day ago")],
            &[br("origin/feat/shared", "2 days ago")],
            None,
            "origin",
            false,
            "",
            None,
            default_columns(),
            &empty_statuses(),
        );
        assert_eq!(entries.len(), 1, "remote should be shadowed by local");
        assert_eq!(entries[0].name, "feat/shared");
        assert_eq!(entries[0].group, CompletionGroup::Local);
    }

    #[test]
    fn rich_completions_worktree_shadows_local_and_remote() {
        let entries = build_rich_completions(
            &[wt("master", "/tmp/master")],
            &[br("master", "1 day ago")],
            &[br("origin/master", "2 days ago")],
            None,
            "origin",
            false,
            "",
            None,
            default_columns(),
            &empty_statuses(),
        );
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].name, "master");
        assert_eq!(entries[0].group, CompletionGroup::Worktree);
    }

    #[test]
    fn rich_completions_exclude_current_worktree() {
        let entries = build_rich_completions(
            &[wt("master", "/tmp/master"), wt("feat/x", "/tmp/feat-x")],
            &[],
            &[],
            Some("feat/x"),
            "origin",
            false,
            "",
            None,
            default_columns(),
            &empty_statuses(),
        );
        let names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, vec!["master"]);
    }

    #[test]
    fn rich_completions_strip_remote_prefix_in_single_remote_mode() {
        let entries = build_rich_completions(
            &[],
            &[],
            &[br("origin/bug/xyz", "3 weeks ago")],
            None,
            "origin",
            false,
            "",
            None,
            default_columns(),
            &empty_statuses(),
        );
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].name, "bug/xyz");
        assert_eq!(entries[0].group, CompletionGroup::Remote);
    }

    #[test]
    fn rich_completions_keep_remote_prefix_in_multi_remote_mode() {
        let entries = build_rich_completions(
            &[],
            &[],
            &[
                br("origin/bug/xyz", "3 weeks ago"),
                br("fork/feat/y", "2 days ago"),
            ],
            None,
            "origin",
            true, // multi-remote mode
            "",
            None,
            default_columns(),
            &empty_statuses(),
        );
        let names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, vec!["fork/feat/y", "origin/bug/xyz"]);
    }

    #[test]
    fn rich_completions_filter_by_prefix() {
        let entries = build_rich_completions(
            &[wt("master", "/tmp/master")],
            &[br("feat/x", "1d"), br("fix/y", "2d")],
            &[br("origin/bug/z", "3w")],
            None,
            "origin",
            false,
            "fe",
            None,
            default_columns(),
            &empty_statuses(),
        );
        let names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, vec!["feat/x"]);
    }

    #[test]
    fn rich_completions_drop_remote_head_symrefs() {
        let entries = build_rich_completions(
            &[],
            &[],
            &[
                br("origin/HEAD", "just now"),
                br("origin/master", "1 day ago"),
            ],
            None,
            "origin",
            false,
            "",
            None,
            default_columns(),
            &empty_statuses(),
        );
        let names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, vec!["master"]);
    }

    #[test]
    fn format_rich_completions_emits_tab_separated_name_group_description() {
        let entries = vec![
            CompletionEntry {
                name: "master".into(),
                group: CompletionGroup::Worktree,
                description: "2 hours ago\tAlice\t/tmp/wt/master".into(),
            },
            CompletionEntry {
                name: "feat/bar".into(),
                group: CompletionGroup::Local,
                description: "4 days ago\tBob".into(),
            },
        ];
        let out = format_rich_completions(&entries);
        assert_eq!(
            out,
            "master\tworktree\t2 hours ago\tAlice\t/tmp/wt/master\nfeat/bar\tlocal\t4 days ago\tBob\n"
        );
    }

    #[test]
    fn rich_completions_empty_input_returns_empty() {
        let entries = build_rich_completions(
            &[],
            &[],
            &[],
            None,
            "origin",
            false,
            "",
            None,
            default_columns(),
            &empty_statuses(),
        );
        assert!(entries.is_empty());
    }

    #[test]
    fn rich_completions_non_matching_prefix_returns_empty() {
        let entries = build_rich_completions(
            &[wt("master", "/tmp/master")],
            &[br("feat/x", "1d")],
            &[br("origin/bug/y", "2d")],
            None,
            "origin",
            false,
            "zzz",
            None,
            default_columns(),
            &empty_statuses(),
        );
        assert!(entries.is_empty());
    }

    #[test]
    fn rich_completions_prefix_filter_applies_after_remote_strip() {
        // In single-remote mode, the user sees `bug/xyz` (not `origin/bug/xyz`).
        // The prefix filter must match against the stripped display name.
        let entries = build_rich_completions(
            &[],
            &[],
            &[br("origin/bug/xyz", "3w")],
            None,
            "origin",
            false,
            "bu",
            None,
            default_columns(),
            &empty_statuses(),
        );
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].name, "bug/xyz");
        assert_eq!(entries[0].group, CompletionGroup::Remote);
    }

    #[test]
    fn rich_completions_multi_remote_dedupe_keeps_distinct_display_names() {
        // In multi-remote mode, `origin/feat/x` and `fork/feat/x` are distinct
        // display names and both must survive — they don't shadow each other.
        let entries = build_rich_completions(
            &[],
            &[],
            &[br("origin/feat/x", "1d"), br("fork/feat/x", "2d")],
            None,
            "origin",
            true, // multi-remote
            "",
            None,
            default_columns(),
            &empty_statuses(),
        );
        let names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, vec!["fork/feat/x", "origin/feat/x"]);
    }

    #[test]
    fn rich_completions_drop_bare_remote_name_symref_collapse() {
        // `git for-each-ref refs/remotes/ --format=%(refname:short)` emits
        // the bare remote name (`origin`) as the short name for
        // `refs/remotes/origin/HEAD`. This is the collapsed form that our
        // `/HEAD` suffix filter misses, so it needs its own filter rule.
        let entries = build_rich_completions(
            &[],
            &[],
            &[
                br("origin", "2 hours ago"),
                br("origin/master", "1 day ago"),
            ],
            None,
            "origin",
            false,
            "",
            None,
            default_columns(),
            &empty_statuses(),
        );
        let names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(
            names,
            vec!["master"],
            "bare remote name `origin` must be filtered out"
        );
    }

    #[test]
    fn rich_completions_drop_bare_remote_name_in_multi_remote_mode() {
        // In multi-remote mode, bare remote names are equally bogus — git
        // still collapses `refs/remotes/<remote>/HEAD` to just `<remote>`.
        let entries = build_rich_completions(
            &[],
            &[],
            &[
                br("origin", "1 day ago"),
                br("fork", "2 days ago"),
                br("origin/feat/x", "1 hour ago"),
            ],
            None,
            "origin",
            true,
            "",
            None,
            default_columns(),
            &empty_statuses(),
        );
        let names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, vec!["origin/feat/x"]);
    }

    #[test]
    fn fetch_cooldown_allows_fetch_when_marker_missing() {
        let tmp = tempfile::tempdir().unwrap();
        let marker = tmp.path().join("daft_complete_last_fetch");
        assert!(
            should_run_fetch(&marker, std::time::Duration::from_secs(30)),
            "missing marker must allow fetch"
        );
    }

    #[test]
    fn fetch_cooldown_blocks_fetch_within_window() {
        let tmp = tempfile::tempdir().unwrap();
        let marker = tmp.path().join("daft_complete_last_fetch");
        touch_fetch_marker(&marker).unwrap();
        assert!(
            !should_run_fetch(&marker, std::time::Duration::from_secs(30)),
            "freshly touched marker must block fetch"
        );
    }

    #[test]
    fn fetch_cooldown_allows_fetch_after_window() {
        let tmp = tempfile::tempdir().unwrap();
        let marker = tmp.path().join("daft_complete_last_fetch");
        touch_fetch_marker(&marker).unwrap();
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(31);
        filetime::set_file_mtime(&marker, filetime::FileTime::from_system_time(old)).unwrap();
        assert!(
            should_run_fetch(&marker, std::time::Duration::from_secs(30)),
            "marker older than cooldown must allow fetch"
        );
    }

    // --- format_relative_time tests ---

    fn now_secs() -> i64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64
    }

    #[test]
    fn relative_time_seconds() {
        assert_eq!(format_relative_time(now_secs() - 30), "30 seconds ago");
        assert_eq!(format_relative_time(now_secs() - 1), "1 second ago");
    }

    #[test]
    fn relative_time_minutes() {
        assert_eq!(format_relative_time(now_secs() - 120), "2 minutes ago");
        assert_eq!(format_relative_time(now_secs() - 60 * 45), "45 minutes ago");
    }

    #[test]
    fn relative_time_hours() {
        assert_eq!(format_relative_time(now_secs() - 3600 * 3), "3 hours ago");
    }

    #[test]
    fn relative_time_days() {
        assert_eq!(format_relative_time(now_secs() - 86400 * 5), "5 days ago");
    }

    #[test]
    fn relative_time_weeks() {
        assert_eq!(format_relative_time(now_secs() - 86400 * 21), "3 weeks ago");
    }

    #[test]
    fn relative_time_months() {
        assert_eq!(
            format_relative_time(now_secs() - 86400 * 90),
            "3 months ago"
        );
    }

    #[test]
    fn relative_time_years() {
        assert_eq!(
            format_relative_time(now_secs() - 86400 * 400),
            "1 year, 1 months ago"
        );
        assert_eq!(
            format_relative_time(now_secs() - 86400 * 800),
            "2 years, 2 months ago"
        );
    }

    // --- RichCompletionConfig behavior tests ---

    #[test]
    fn rich_completions_worktree_only_returns_no_local_or_remote() {
        // When only worktrees are requested (like daft-rename),
        // local and remote groups must be stripped even if data is provided.
        let worktrees = vec![wt("main", "/repo/main"), wt("feat", "/repo/feat")];
        let local = vec![
            br("main", "1 day ago"),
            br("feat", "2 days ago"),
            br("dev", "3 days ago"),
        ];
        let remote = vec![br("origin/ci", "4 days ago")];

        let entries = build_rich_completions(
            &worktrees,
            &local,
            &remote,
            None,
            "origin",
            false,
            "",
            None,
            default_columns(),
            &empty_statuses(),
        );

        // build_rich_completions returns all groups — the caller filters.
        // Simulate what complete_rich_branches does with include_local=false:
        let filtered: Vec<_> = entries
            .into_iter()
            .filter(|e| e.group == CompletionGroup::Worktree)
            .collect();
        assert_eq!(filtered.len(), 2);
        assert!(
            filtered
                .iter()
                .all(|e| e.group == CompletionGroup::Worktree)
        );
    }

    #[test]
    fn rich_completions_no_remote_returns_worktrees_and_local() {
        // When remote is excluded (like daft-remove), only worktree + local.
        let worktrees = vec![wt("main", "/repo/main")];
        let local = vec![br("main", "1 day ago"), br("dev", "2 days ago")];
        let remote = vec![br("origin/ci", "3 days ago")];

        let entries = build_rich_completions(
            &worktrees,
            &local,
            &remote,
            None,
            "origin",
            false,
            "",
            None,
            default_columns(),
            &empty_statuses(),
        );

        // Simulate exclude_remote by filtering.
        let filtered: Vec<_> = entries
            .into_iter()
            .filter(|e| e.group != CompletionGroup::Remote)
            .collect();
        assert_eq!(filtered.len(), 2); // main (worktree), dev (local)
        let groups: Vec<_> = filtered.iter().map(|e| e.group).collect();
        assert!(groups.contains(&CompletionGroup::Worktree));
        assert!(groups.contains(&CompletionGroup::Local));
    }

    #[test]
    fn rich_completions_exclude_current_false_keeps_current_in_worktree_group() {
        // When exclude_current is false (like daft-remove), the current
        // worktree branch should appear in the worktree group.
        let worktrees = vec![wt("main", "/repo/main"), wt("feat", "/repo/feat")];
        let local = vec![br("main", "1 day ago"), br("feat", "2 days ago")];

        // Pass None as current branch (exclude_current: false behavior)
        let entries = build_rich_completions(
            &worktrees,
            &local,
            &[],
            None,
            "origin",
            false,
            "",
            None,
            default_columns(),
            &empty_statuses(),
        );
        let wt_names: Vec<&str> = entries
            .iter()
            .filter(|e| e.group == CompletionGroup::Worktree)
            .map(|e| e.name.as_str())
            .collect();
        assert!(
            wt_names.contains(&"main"),
            "main should be in worktree group"
        );
        assert!(
            wt_names.contains(&"feat"),
            "feat should be in worktree group"
        );

        // Compare with Some("main") — main removed from worktree group
        let entries = build_rich_completions(
            &worktrees,
            &local,
            &[],
            Some("main"),
            "origin",
            false,
            "",
            None,
            default_columns(),
            &empty_statuses(),
        );
        let wt_names: Vec<&str> = entries
            .iter()
            .filter(|e| e.group == CompletionGroup::Worktree)
            .map(|e| e.name.as_str())
            .collect();
        assert!(
            !wt_names.contains(&"main"),
            "main should be excluded from worktree group"
        );
        assert!(
            wt_names.contains(&"feat"),
            "feat should remain in worktree group"
        );
    }

    #[test]
    fn format_entries_as_strings_produces_tab_separated_output() {
        let entries = vec![
            CompletionEntry {
                name: "main".to_string(),
                group: CompletionGroup::Worktree,
                description: "1 day ago\tAlice\t/repo/main".to_string(),
            },
            CompletionEntry {
                name: "dev".to_string(),
                group: CompletionGroup::Local,
                description: "2 days ago\tBob".to_string(),
            },
        ];
        let strings = format_entries_as_strings(&entries);
        assert_eq!(strings[0], "main\tworktree\t1 day ago\tAlice\t/repo/main");
        assert_eq!(strings[1], "dev\tlocal\t2 days ago\tBob");
    }

    #[test]
    fn rich_completions_author_propagates_to_all_groups() {
        let entries = build_rich_completions(
            &[wt("master", "/tmp/wt/master")],
            &[
                br_author("master", "1 day ago", "Alice"),
                br_author("feat/local", "3 days ago", "Bob"),
            ],
            &[br_author("origin/feat/remote", "5 days ago", "Charlie")],
            None,
            "origin",
            false,
            "",
            None,
            default_columns(),
            &empty_statuses(),
        );
        // Worktree entry has age + author + path
        let wt_entry = entries.iter().find(|e| e.name == "master").unwrap();
        assert!(wt_entry.description.contains("Alice"));
        assert!(wt_entry.description.contains("1 day ago"));

        // Local entry has age + author
        let local_entry = entries.iter().find(|e| e.name == "feat/local").unwrap();
        assert_eq!(local_entry.description, "3 days ago\tBob");

        // Remote entry has age + author
        let remote_entry = entries.iter().find(|e| e.name == "feat/remote").unwrap();
        assert_eq!(remote_entry.description, "5 days ago\tCharlie");
    }

    #[test]
    fn rich_completions_dirty_indicators_append_to_worktree_names() {
        let mut statuses = std::collections::HashMap::new();
        statuses.insert(
            "master".to_string(),
            WorktreeStatus {
                has_tracked_changes: true,
                has_untracked: true,
            },
        );
        statuses.insert(
            "feat".to_string(),
            WorktreeStatus {
                has_tracked_changes: true,
                has_untracked: false,
            },
        );
        let entries = build_rich_completions(
            &[wt("master", "/tmp/master"), wt("feat", "/tmp/feat")],
            &[br("master", "1d"), br("feat", "2d")],
            &[],
            None,
            "origin",
            false,
            "",
            None,
            default_columns(),
            &statuses,
        );
        let names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
        assert!(
            names.contains(&"master*?"),
            "expected master*? got {names:?}"
        );
        assert!(names.contains(&"feat*"), "expected feat* got {names:?}");
    }

    #[test]
    fn rich_completions_dirty_indicators_not_on_local_or_remote() {
        let mut statuses = std::collections::HashMap::new();
        statuses.insert(
            "master".to_string(),
            WorktreeStatus {
                has_tracked_changes: true,
                has_untracked: true,
            },
        );
        let entries = build_rich_completions(
            &[wt("master", "/tmp/master")],
            &[br("master", "1d"), br("feat/local", "2d")],
            &[br("origin/feat/remote", "3d")],
            None,
            "origin",
            false,
            "",
            None,
            default_columns(),
            &statuses,
        );
        // Local and remote entries should never have indicators
        let local = entries.iter().find(|e| e.name == "feat/local").unwrap();
        assert!(!local.name.contains('*'));
        assert!(!local.name.contains('?'));
        let remote = entries.iter().find(|e| e.name == "feat/remote").unwrap();
        assert!(!remote.name.contains('*'));
        assert!(!remote.name.contains('?'));
    }

    #[test]
    fn rich_completions_columns_disable_age_emits_empty() {
        let columns = &[CompletionColumn::Author, CompletionColumn::Path];
        let entries = build_rich_completions(
            &[wt("master", "/tmp/master")],
            &[br_author("master", "1 day ago", "Alice")],
            &[],
            None,
            "origin",
            false,
            "",
            None,
            columns,
            &empty_statuses(),
        );
        let wt = entries.iter().find(|e| e.name == "master").unwrap();
        // Description is "age\tauthor\tpath" — age should be empty
        let parts: Vec<&str> = wt.description.split('\t').collect();
        assert_eq!(parts[0], "", "age should be empty when Age column disabled");
        assert_eq!(parts[1], "Alice", "author should still be present");
    }

    #[test]
    fn rich_completions_columns_disable_author_emits_empty() {
        let columns = &[CompletionColumn::Age, CompletionColumn::Path];
        let entries = build_rich_completions(
            &[],
            &[br_author("feat", "2 days ago", "Bob")],
            &[],
            None,
            "origin",
            false,
            "",
            None,
            columns,
            &empty_statuses(),
        );
        let local = entries.iter().find(|e| e.name == "feat").unwrap();
        let parts: Vec<&str> = local.description.split('\t').collect();
        assert_eq!(parts[0], "2 days ago", "age should be present");
        assert_eq!(
            parts[1], "",
            "author should be empty when Author column disabled"
        );
    }

    fn inv(
        id: &str,
        worktree: &str,
        ago_secs: i64,
    ) -> crate::coordinator::log_store::InvocationMeta {
        let now = chrono::Utc::now();
        crate::coordinator::log_store::InvocationMeta {
            invocation_id: id.to_string(),
            worktree: worktree.to_string(),
            hook_type: "worktree-post-create".to_string(),
            trigger_command: "worktree-post-create".to_string(),
            created_at: now - chrono::Duration::seconds(ago_secs),
        }
    }

    #[test]
    fn worktree_drilldown_skips_current_and_emits_trailing_colon() {
        let now = chrono::Utc::now();
        let invocations = vec![
            inv("1f2b000000000000", "feature", 60),
            inv("907e000000000000", "master", 120),
        ];
        let worktrees = vec!["feature".to_string(), "master".to_string()];

        let entries = worktree_drilldown_entries(&invocations, &worktrees, "master", "", now);

        // `master` is the current worktree → skipped. `feature` emitted with
        // trailing `:` so the shell can chain into the colon_count==1 branch.
        // After kind tagging: `WT\tfeature:\t…`.
        assert_eq!(entries.len(), 1, "got: {entries:?}");
        assert!(
            entries[0].starts_with("WT\tfeature:\t"),
            "expected `WT\\tfeature:\\t…`, got {:?}",
            entries[0]
        );
        assert!(
            entries[0].contains("worktree"),
            "expected `worktree` annotation, got {:?}",
            entries[0]
        );
        assert!(
            entries[0].contains("1 invocation"),
            "expected invocation count, got {:?}",
            entries[0]
        );
    }

    #[test]
    fn worktree_drilldown_filters_by_prefix() {
        let now = chrono::Utc::now();
        let invocations = vec![
            inv("aaaa000000000000", "feat-auth", 60),
            inv("bbbb000000000000", "fix-typo", 60),
            inv("cccc000000000000", "chore-deps", 60),
        ];
        let worktrees = vec![
            "feat-auth".to_string(),
            "fix-typo".to_string(),
            "chore-deps".to_string(),
        ];

        let entries = worktree_drilldown_entries(&invocations, &worktrees, "master", "f", now);
        assert_eq!(
            entries.len(),
            2,
            "expected feat-auth + fix-typo, got {entries:?}"
        );
        // After kind tagging, entries start with `WT\t<value>\t…`.
        assert!(entries.iter().any(|e| e.starts_with("WT\tfeat-auth:\t")));
        assert!(entries.iter().any(|e| e.starts_with("WT\tfix-typo:\t")));
    }

    #[test]
    fn format_section_rows_emits_kind_value_display_with_padded_cells() {
        let rows = vec![
            (
                "4eef".to_string(),
                vec![
                    "hooks jobs retry".to_string(),
                    "-- 4h ago".to_string(),
                    "(3 jobs)".to_string(),
                ],
            ),
            (
                "907e".to_string(),
                vec![
                    "worktree-post-create".to_string(),
                    "-- 13h ago".to_string(),
                    "(5 jobs)".to_string(),
                ],
            ),
        ];
        let out = format_section_rows("INV", rows);
        assert_eq!(out.len(), 2);
        // Format: KIND\t<bare-value>\t<padded-display>
        // Both values are 4 chars → max_value_width=4, no value padding.
        // Cell 0 max = 20 → "hooks jobs retry" gets 4 trailing spaces.
        // Cell 1 max = 10 → "-- 4h ago" gets 1 trailing space.
        // Cell 2 max = 8 (both) → no padding.
        // Display = "<padded_value>  <cells joined by ' '>" = "4eef  hooks jobs retry     -- 4h ago  (3 jobs)"
        assert_eq!(
            out[0],
            "INV\t4eef\t4eef  hooks jobs retry     -- 4h ago  (3 jobs)"
        );
        assert_eq!(
            out[1],
            "INV\t907e\t907e  worktree-post-create -- 13h ago (5 jobs)"
        );
    }

    #[test]
    fn format_section_rows_uses_visible_width_for_multibyte_icons() {
        let rows = vec![
            (
                "a".to_string(),
                vec!["\u{2717} failed".to_string(), "extra".to_string()],
            ),
            (
                "b".to_string(),
                vec!["\u{2713} completed".to_string(), "extra".to_string()],
            ),
        ];
        let out = format_section_rows("JOB", rows);
        // Cell 0 max visible width = 11. "✗ failed" (8 visible) → 3 trailing spaces;
        // plus the 1-space cell joiner = 4 spaces total between "failed" and "extra".
        assert!(
            out[0].contains("\u{2717} failed    extra"),
            "got: {:?}",
            out[0]
        );
        assert!(
            out[1].contains("\u{2713} completed extra"),
            "got: {:?}",
            out[1]
        );
    }

    #[test]
    fn format_section_rows_pads_value_column_within_section() {
        // Mixed value widths within section: helper pads the value column
        // (in the display string) to the section-wide max — the bare value
        // in column 1 stays unpadded so insertion remains clean.
        let rows = vec![
            ("a".to_string(), vec!["x".to_string()]),
            ("longer".to_string(), vec!["x".to_string()]),
        ];
        let out = format_section_rows("JOB", rows);
        // First column unpadded (raw value); display column has padded value.
        assert_eq!(out[0], "JOB\ta\ta       x");
        assert_eq!(out[1], "JOB\tlonger\tlonger  x");
    }

    #[test]
    fn format_section_rows_empty_input_returns_empty() {
        assert!(format_section_rows("JOB", vec![]).is_empty());
    }

    #[test]
    fn align_completion_columns_pads_value_to_max_width() {
        let entries = vec![
            "4eef\thooks jobs retry".to_string(),
            "warm-build\t✗ failed".to_string(),
            "feature:\tworktree".to_string(),
        ];
        // Longest value is "warm-build" (10). Padding for "4eef" is 6, for
        // "feature:" is 2, for "warm-build" is 0.
        let aligned = align_completion_columns(entries);
        assert_eq!(aligned[0], "4eef\t      hooks jobs retry");
        assert_eq!(aligned[1], "warm-build\t✗ failed");
        assert_eq!(aligned[2], "feature:\t  worktree");
    }

    #[test]
    fn align_completion_columns_passes_through_entries_without_tab() {
        // Bash users get only the value-side; entries without tabs (rare,
        // but possible if a completer emits raw values) shouldn't crash.
        let entries = vec!["bare-value".to_string(), "with\tdesc".to_string()];
        let aligned = align_completion_columns(entries);
        assert_eq!(aligned[0], "bare-value");
        assert_eq!(aligned[1], "with\tdesc");
    }

    #[test]
    fn align_completion_columns_handles_empty_input() {
        let aligned = align_completion_columns(vec![]);
        assert!(aligned.is_empty());
    }

    #[test]
    fn worktree_drilldown_pluralizes_invocation_count() {
        let now = chrono::Utc::now();
        let invocations = vec![
            inv("1111000000000000", "feature", 30),
            inv("2222000000000000", "feature", 60),
            inv("3333000000000000", "feature", 90),
        ];
        let worktrees = vec!["feature".to_string()];

        let entries = worktree_drilldown_entries(&invocations, &worktrees, "master", "", now);
        assert_eq!(entries.len(), 1);
        assert!(
            entries[0].contains("3 invocations,"),
            "expected `3 invocations,` (plural), got {:?}",
            entries[0]
        );
    }

    #[test]
    fn repo_name_matches_is_case_insensitive_prefix() {
        // Fold both directions: an uppercase prefix matches a lowercase name
        // and vice versa — the case the shells' default matching misses.
        assert!(repo_name_matches("api", "AP"));
        assert!(repo_name_matches("API", "ap"));
        assert!(repo_name_matches("Api-Client", "api-c"));
        // An empty prefix matches everything (bare `<Tab>`).
        assert!(repo_name_matches("api", ""));
        // A prefix longer than the name, or a genuine mismatch, does not.
        assert!(!repo_name_matches("api", "apix"));
        assert!(!repo_name_matches("api", "web"));
    }
}
