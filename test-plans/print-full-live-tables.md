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

## `shared manage`

- [x] With more worktrees than lines the cursor stays in view to the last entry
      and back to the first (render-path test)
