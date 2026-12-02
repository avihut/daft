---
title: daft carry
description: Transfer uncommitted changes to other worktrees
---

# daft carry

Transfer uncommitted changes to other worktrees

## Usage

```
daft carry [OPTIONS] <TARGETS>
```

This is equivalent to `git worktree-carry`. All options and arguments are
the same.

## Description

Transfers uncommitted changes (staged, unstaged, and untracked files) from
the current worktree to one or more target worktrees.

When a single target is specified without --copy, changes are moved. When
--copy is specified or multiple targets are given, changes are copied while
remaining in the source worktree.

The changes are applied to the target first, and cleared from the source last.
daft never writes to the stash list, so your own stashes keep their places. If
git refuses a target or reports a conflict, the source keeps all the changes,
the target may hold part of them, and the exit status is 1.

A source that git finds edited before it clears it, or that is in the middle of
a merge, rebase or similar, is not cleared: the move ends as a copy, says so,
and the exit status is 1. So is a source where something that isn't part of the
changes is in the way of a file to put back, for example an ignored directory,
an empty directory or a repository where the last commit has a file, and one
where the changes delete or move a `.gitattributes`: git needs it to write the
other files. git checks all the files and then writes or removes them, so an
edit to a carried file in that instant, tracked or untracked, can be lost, as
with any `git checkout`, `reset` or `stash push`. So can a change that a custom
merge driver (such as `merge=ours`) leaves out of the target while git says it
was applied.

Changes inside submodules and embedded repositories can't be carried. They stay
behind, and one line names them. When there is nothing else to carry, the exit
status is 1.

## See Also

- [git worktree-carry](./git-worktree-carry.md) for full options reference
