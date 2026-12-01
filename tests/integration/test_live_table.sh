#!/bin/bash

# Integration tests for what the live tables leave in the terminal (#1081).
#
# With more rows than the screen has lines, every table must print all of its
# rows on the way out, in order, as ordinary lines, with the prompt on a line
# of its own after them and no flood of blank lines before them. The loop, the
# layout and each cell are unit-tested in `output::tui::{driver,window,render}`;
# what needs a real terminal is that each command's own table gets there.
#
# This cannot be a YAML scenario: the live tables only render on a TTY.

source "$(dirname "${BASH_SOURCE[0]}")/test_framework.sh"

LT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
LT_ROWS=30

# Run daft under a PTY. The framework's DAFT_TESTING turns the palette and the
# background spawns off; the spawns are suppressed one by one instead, and TERM
# is pinned because a bare CI runner has none.
_lt_pty() {
    env -u DAFT_TESTING \
        TERM=xterm-256color \
        DAFT_NO_UPDATE_CHECK=1 \
        DAFT_NO_TRUST_PRUNE=1 \
        DAFT_NO_LOG_CLEAN=1 \
        DAFT_NO_HINTS=1 \
        python3 "$LT_DIR/pty_run.py" "$@"
}

_lt_branches() { seq -f 'w%02g' 1 "$LT_ROWS"; }

# A bare remote with branches w01..w30, and nothing cloned yet.
_lt_remote() {
    local remote branch
    remote=$(create_test_remote "$1" "master") || return 1
    for branch in $(_lt_branches); do
        git -C "$remote" branch "$branch" master || return 1
    done
    echo "$remote"
}

# The same, cloned, with a worktree per branch; leaves the caller in master/.
_lt_repo() {
    local remote branch
    remote=$(_lt_remote "$1") || return 1
    git-worktree-clone --layout contained "$remote" >/dev/null 2>&1 || return 1
    cd "$1/master" || return 1
    git fetch -q origin || return 1
    for branch in $(_lt_branches); do
        git worktree add -q "../$branch" "$branch" >/dev/null 2>&1 || return 1
    done
}

# The log left all rows, once each and in order, and nothing the print must
# not contain: a loading bar, a spinner, or rows out of order.
# Usage: _lt_assert_printed <log> <screen-rows> [<name-prefix>]
_lt_assert_printed() {
    local log="$1" screen="$2" prefix="${3:-w}" out got want
    if ! out=$(python3 "$LT_DIR/final_print.py" "$log" "$screen" 2>&1); then
        log_error "$out"
        return 1
    fi
    LT_PRINTED="$out"
    want=$(seq -f "${prefix}%02g" 1 "$LT_ROWS")
    got=$(grep -oE "(^| )${prefix}[0-9][0-9] " <<<"$out" | tr -d ' ')
    if [[ "$got" != "$want" ]]; then
        log_error "printed rows differ from the table's:"
        diff <(echo "$want") <(echo "$got") | head -10
        return 1
    fi
    if grep -q '▬' <<<"$out" || python3 -c '
import sys
sys.exit(any("⠀" <= c <= "⣿" for c in sys.stdin.read()) is False)' <<<"$out"; then
        log_error "a loading bar or a spinner was printed"
        return 1
    fi
}

test_live_table_list_prints_every_row_and_the_total() {
    _lt_repo "lt-list" || return 1
    local log="$TEMP_BASE_DIR/lt-list.log"
    _lt_pty "$log" daft list --columns +size || return 1
    _lt_assert_printed "$log" 24 || return 1
    if ! tail -n 4 <<<"$LT_PRINTED" | grep -qE '[0-9][BKMG]'; then
        log_error "the size total is missing after the rows"
        return 1
    fi
}

test_live_table_list_prints_every_row_on_ctrl_c_and_esc() {
    _lt_repo "lt-keys" || return 1
    local log="$TEMP_BASE_DIR/lt-keys.log" key
    # A bulk tree and one walker keep the walk running when the key lands.
    python3 - "$PWD/../w01/.bulk" <<'PY'
import os, sys
for i in range(1500):
    os.makedirs(os.path.join(sys.argv[1], "d%04d" % i, "s"))
PY
    # Esc twice: the first gives up the sizes, the second the rest.
    for key in '\x03' '\x1b'; do
        _lt_pty --send-after "w01:$key" --send-after "esc again:$key" "$log" \
            env DAFT_SIZE_WALK_JOBS=1 daft list --columns +size || return 1
        _lt_assert_printed "$log" 24 || return 1
    done
}

test_live_table_sync_prints_every_row() {
    _lt_repo "lt-sync" || return 1
    local log="$TEMP_BASE_DIR/lt-sync.log" screen
    _lt_pty "$log" daft sync || return 1
    _lt_assert_printed "$log" 24 || return 1
    # -v used to reserve 16 lines per worktree, at any height.
    for screen in 24 60; do
        _lt_pty --size "${screen}x80" "$log" daft sync -v || return 1
        _lt_assert_printed "$log" "$screen" || return 1
    done
}

test_live_table_prune_prints_every_row() {
    _lt_repo "lt-prune" || return 1
    local log="$TEMP_BASE_DIR/lt-prune.log" screen
    _lt_pty "$log" daft prune || return 1
    _lt_assert_printed "$log" 24 || return 1
    for screen in 24 60; do
        _lt_pty --size "${screen}x80" "$log" daft prune -v || return 1
        _lt_assert_printed "$log" "$screen" || return 1
    done
}

test_live_table_clone_prints_every_row_without_bars() {
    local remote branch log="$TEMP_BASE_DIR/lt-clone.log" args=()
    remote=$(_lt_remote "lt-clone") || return 1
    for branch in $(_lt_branches); do
        args+=(-b "$branch")
    done
    _lt_pty "$log" daft clone --layout contained "$remote" "${args[@]}" || return 1
    _lt_assert_printed "$log" 24 || return 1
}

test_live_table_repo_remove_prints_every_row() {
    _lt_repo "lt-remove" || return 1
    local root log="$TEMP_BASE_DIR/lt-remove.log"
    root=$(cd .. && pwd)
    cd "$root/.." || return 1
    _lt_pty "$log" daft repo remove --purge --force "$root" || return 1
    _lt_assert_printed "$log" 24 || return 1
}

test_live_table_repo_list_prints_every_row_and_the_total() {
    local log="$TEMP_BASE_DIR/lt-repos.log" iso="$TEMP_BASE_DIR/lt-repos-catalog" name
    mkdir -p "$iso" || return 1
    for name in $(seq -f 'r%02g' 1 "$LT_ROWS"); do
        # In a directory of their own, so the Path column never reads as a name.
        git init -q "repos/$name" || return 1
        DAFT_DATA_DIR="$iso" daft repo add "$PWD/repos/$name" >/dev/null 2>&1 || return 1
    done
    _lt_pty "$log" env DAFT_DATA_DIR="$iso" daft repo list --columns +size || return 1
    _lt_assert_printed "$log" 24 r || return 1
    if ! tail -n 4 <<<"$LT_PRINTED" | grep -qE '[0-9][BKMG]'; then
        log_error "the size total is missing after the rows"
        return 1
    fi
}

# --- Test runner ---
run_live_table_tests() {
    run_test "live_table_list_prints_every_row_and_the_total" test_live_table_list_prints_every_row_and_the_total
    run_test "live_table_list_prints_every_row_on_ctrl_c_and_esc" test_live_table_list_prints_every_row_on_ctrl_c_and_esc
    run_test "live_table_sync_prints_every_row" test_live_table_sync_prints_every_row
    run_test "live_table_prune_prints_every_row" test_live_table_prune_prints_every_row
    run_test "live_table_clone_prints_every_row_without_bars" test_live_table_clone_prints_every_row_without_bars
    run_test "live_table_repo_remove_prints_every_row" test_live_table_repo_remove_prints_every_row
    run_test "live_table_repo_list_prints_every_row_and_the_total" test_live_table_repo_list_prints_every_row_and_the_total
}

# Main execution (when run directly)
if [[ "${BASH_SOURCE[0]}" == "${0}" ]]; then
    setup
    run_live_table_tests
    print_summary
    exit $?
fi
