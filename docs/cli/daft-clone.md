---
title: daft clone
description: Clone a repository into a worktree-based directory structure
---

# daft clone

Clone a repository into a worktree-based directory structure

## Usage

```
daft clone [OPTIONS] <REPOSITORY_URL>
```

This is equivalent to `git worktree-clone`. All options and arguments are
the same.

## Description

Clones a repository into a directory structure optimized for worktree-based
development. The resulting layout is:

    <repository-name>/.git    (bare repository metadata)
    <repository-name>/<branch>  (worktree for the checked-out branch)

The command first queries the remote to determine the default branch (main,
master, or other configured default), then performs a bare clone and creates
the initial worktree.

With several branches on a terminal, progress is a table that follows the rows
being worked on. It scrolls when it is [longer than the
terminal](./daft-list.md#long-tables), and is printed in full when the run ends,
with [a count of what became of its rows](./daft-list.md#row-counts).
`Ctrl+C` starts no further worktree, prints the table as it stands, and exits
with 130.

## See Also

- [git worktree-clone](./git-worktree-clone.md) for full options reference
