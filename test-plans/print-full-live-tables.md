---
branch: daft-1081/print-full-live-tables
---

# Live tables print in full

Run in tmux on its own socket with `history-limit` raised before the session is
created, in a repo with 41 worktrees, at 30 and at 70 rows. Read the result with
`capture-pane -p -S -`.

## Exit print

- [x] `list`, `list --columns +size`, `sync`, `sync -v`, `prune`, `prune -v`:
      every row once and in order, one header, the size total after the rows
- [x] The prompt is on its own line after the table, at 30 and at 70 rows
- [x] No run of blank lines above the prompt, at either height
- [x] No copy of the live rows is left in scrollback

## Live window

- [x] `prune -v` in 12 rows: phases and column header stay at the top, the
      footer at the bottom, the marker above it counts the lines out of view
- [x] It follows the rows being pruned until `g`, then `j` moves it by a line
- [x] Resize while `list --columns +size` runs, in tmux and in xterm.js: 30 to
      15, 20 and 80 rows, 15 and back, 110 to 150 columns, and the same from 70
      rows. One header and no duplicate rows in scrollback. Narrowing a region
      that then no longer fits leaves its wrapped lines there.

## Ctrl-C and an external kill

On `prune`, `clone -b … -b …` and `repo remove --purge`, with a slow hook:

- [x] `Ctrl-C` prints the table, with `⊘ interrupted` on the rows being worked
      on and `waiting` on the rest, and exits with 130
- [x] No worktree is removed or created after it, and no hook starts
- [x] `kill -TERM` and `kill -HUP` do the same, and exit with 143 and 129
- [x] A git that the interrupt kills is no answer: `prune` leaves the worktree
      it was removing in `.git/.daft/trash/` with its `.origin` guard, or in
      place, and `repo remove --purge` begins no other removal
- [x] Ctrl-C while `prune` removes the worktree it was run in, after the table,
      kills it on the spot as before
- [x] Afterwards `stty -a` has `icanon isig echo`, and the cursor is shown

## Summary line

- [x] `list`, `list -a`, `list --all-repos` (one per repository),
      `repo list     --columns +size`: the rows counted by kind, under the size
      total
- [x] `prune`, `sync`, `clone -b … -b …`, `repo remove --purge`: the rows and
      what became of them
- [x] Piped, every one of them is byte for byte what it was, and so are
      `--format json` and `--format tsv`

## `shared manage`

- [x] With more worktrees than lines the cursor stays in view to the last entry
      and back to the first (render-path test)
