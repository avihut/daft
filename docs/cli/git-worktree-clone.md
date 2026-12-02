---
title: git-worktree-clone
description: Clone a repository into a worktree-based directory structure
---

# git worktree-clone

Clone a repository into a worktree-based directory structure

::: tip
This command is also available as `daft clone`. See [daft clone](./daft-clone.md).
:::

## Description

Clones a repository into a directory structure optimized for worktree-based
development. The resulting layout is:

    <repository-name>/.git    (bare repository metadata)
    <repository-name>/<branch>  (worktree for the checked-out branch)

The command first queries the remote to determine the default branch (main,
master, or other configured default), then performs a bare clone and creates
the initial worktree. This structure allows multiple worktrees to be created
as siblings, each containing a different branch.

If the repository contains a .daft/hooks/ directory and the repository is
trusted, lifecycle hooks are executed. See git-daft(1) for hook management.

With several branches (-b, repeatable) on a terminal, progress is a table that
follows the rows being worked on until you scroll it with the arrow keys or
j/k, PgUp/PgDn, or g/G. However the run ends, the whole table is then printed
as ordinary output, with a count of what became of its rows. Ctrl+C starts no further worktree and exits with 130.

## Usage

```
git worktree-clone [OPTIONS] <REPOSITORY_URL>
```

## Arguments

| Argument | Description | Required |
|----------|-------------|----------|
| `<REPOSITORY_URL>` | The repository URL to clone (HTTPS or SSH) | Yes |

## Options

| Option | Description | Default |
|--------|-------------|----------|
| `-b, --branch <BRANCH>` | Branch to check out (repeatable; use HEAD or @ for default branch) |  |
| `-n, --no-checkout` | Perform a bare clone only; do not create any worktree (requires a bare layout: contained or contained-flat) |  |
| `-q, --quiet` | Operate quietly; suppress progress reporting |  |
| `-v, --verbose` | Increase verbosity (-v for hook details, -vv for full sequential output) |  |
| `-a, --all-branches` | Create a worktree for each remote branch, not just the default |  |
| `--trust-hooks` | Trust the repository and allow hooks to run without prompting |  |
| `--skip-hooks <SELECTOR>` | Skip hooks this run (all | <hook> | tag:<tag> | <job>); repeatable/comma-separated |  |
| `--hooks <MODE>` | How this run's hook jobs execute | `auto` |
| `-r, --remote <REMOTE>` | Organize worktree under this remote folder (enables multi-remote mode) |  |
| `--no-cd` | Do not change directory to the new worktree |  |
| `--layout <LAYOUT>` | Worktree layout to use for this repository |  |
| `--columns <COLUMNS>` | Columns to display (comma-separated). Replace: name,base,age. Modify defaults: +col,-col. Available: name, path, size, base, changes, remote, age, annotation, owner, hash, last-commit |  |
| `-x, --exec <EXEC>` | Run a command in the worktree after setup completes (repeatable) |  |
| `--install` | Run `daft install` in the new worktree(s) after a successful clone (implies --trust-hooks) |  |
| `--git-exclude` | With --install: add /daft.yml to .git/info/exclude without prompting |  |

## Global Options

| Option | Description |
|--------|-------------|
| `-h`, `--help` | Print help information |
| `-V`, `--version` | Print version information |

## See Also

- [git-worktree-init](./git-worktree-init.md)
- [git-worktree-checkout](./git-worktree-checkout.md)

