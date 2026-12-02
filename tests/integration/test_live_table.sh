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

# The print ended with this line of counts.
_lt_assert_summary() {
    if [[ "$(tail -n 1 <<<"$LT_PRINTED")" != "$1" ]]; then
        log_error "expected the last line to be '$1', got:"
        tail -n 3 <<<"$LT_PRINTED"
        return 1
    fi
}

test_live_table_list_prints_every_row_and_the_total() {
    _lt_repo "lt-list" || return 1
    local log="$TEMP_BASE_DIR/lt-list.log"
    _lt_pty "$log" daft list --columns +size || return 1
    _lt_assert_printed "$log" 24 || return 1
    if ! tail -n 2 <<<"$LT_PRINTED" | grep -qE '[0-9][BKMG]'; then
        log_error "the size total is missing after the rows"
        return 1
    fi
    _lt_assert_summary "31 worktrees"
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
    _lt_assert_summary "31 worktrees · 1 up to date · 30 skipped" || return 1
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
    _lt_assert_summary "31 worktrees · 31 up to date" || return 1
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
    if ! grep -qx "30 worktrees · 30 updated" <<<"$LT_PRINTED"; then
        log_error "the summary is missing under clone's table"
        return 1
    fi
}

test_live_table_repo_remove_prints_every_row() {
    _lt_repo "lt-remove" || return 1
    local root log="$TEMP_BASE_DIR/lt-remove.log"
    root=$(cd .. && pwd)
    cd "$root/.." || return 1
    _lt_pty "$log" daft repo remove --purge --force "$root" || return 1
    _lt_assert_printed "$log" 24 || return 1
    if ! grep -qx "31 worktrees · 31 pruned" <<<"$LT_PRINTED"; then
        log_error "the summary is missing under repo remove's table"
        return 1
    fi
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
    _lt_assert_summary "30 repositories" || return 1
    if ! tail -n 2 <<<"$LT_PRINTED" | grep -qE '[0-9][BKMG]'; then
        log_error "the size total is missing after the rows"
        return 1
    fi
}

# The static tables end with the same counts, but only in a terminal.
test_live_table_static_tables_end_with_counts_in_a_terminal() {
    _lt_repo "lt-static" || return 1
    local log="$TEMP_BASE_DIR/lt-static.log" iso="$TEMP_BASE_DIR/lt-static-catalog" seen args
    mkdir -p "$iso" || return 1
    # The last non-blank line, without its colors.
    last() { sed -E $'s/\x1b\\[[0-9;?]*[a-zA-Z]//g; s/\r//g' "$1" | grep -v '^ *$' | tail -n 1; }
    expect_last() {
        _lt_pty "$log" env DAFT_NO_LIVE=1 DAFT_DATA_DIR="$iso" "${@:2}" || return 1
        seen=$(last "$log")
        if [[ "$seen" != "$1" ]]; then
            log_error "${*:2}: expected the last line to be '$1', got '$seen'"
            return 1
        fi
    }
    expect_last " 31 worktrees" daft list || return 1
    expect_last " 31 worktrees" daft list --columns +size || return 1
    git branch -q topic || return 1
    expect_last " 31 worktrees · 3 branches" daft list -b || return 1
    expect_last " 1 repository" daft repo list || return 1
    expect_last " 1 repository" daft repo list --columns +size || return 1
    expect_last " 1 repository · 31 worktrees" daft repo list -w || return 1
    git init -q ../../lt-static-other || return 1
    DAFT_DATA_DIR="$iso" daft repo add "$PWD/../../lt-static-other" >/dev/null 2>&1 || return 1
    DAFT_DATA_DIR="$iso" daft repo remove lt-static-other >/dev/null 2>&1 || return 1
    expect_last " 1 repository · 1 removed" daft repo list --all || return 1

    # Nothing is added for a reader that isn't a person.
    for args in "list" "list --columns +size" "repo list" "repo list -w"; do
        if DAFT_DATA_DIR="$iso" daft $args 2>/dev/null | grep -qE '[0-9] (worktree|repositor)'; then
            log_error "daft $args: counts in piped output"
            return 1
        fi
    done
    for args in "list --format json" "repo list --format json"; do
        _lt_pty "$log" env DAFT_DATA_DIR="$iso" daft $args || return 1
        if grep -qE '[0-9] (worktree|repositor)' "$log"; then
            log_error "daft $args: counts in structured output"
            return 1
        fi
    done
}

# Ctrl-C on the commands that delete or create worktrees. The ^S that follows
# it stops the terminal's output, so the print can't finish for as long as a
# hook takes: workers that don't stand still would go on to the next step, or
# the next worktree, in that time. ^Q lets the print through.
_lt_interrupted() {
    local log="$1" rc=0
    shift
    # Wide, so the Status column has room to say what became of a row.
    _lt_pty --ctty --size 24x160 --send-after "$LT_CUE:\\x03\\x13" --send-later '4:\x11' "$log" "$@" || rc=$?
    if [[ $rc -ne 130 ]]; then
        log_error "expected exit 130 after Ctrl-C, got $rc"
        return 1
    fi
    _lt_assert_printed "$log" 24 || return 1
    if ! grep -q "waiting" <<<"$LT_PRINTED"; then
        log_error "every worktree was started after Ctrl-C"
        return 1
    fi
}

# A slow, trusted pre-remove hook in every worktree (they run the one in the
# worktree being removed) that leaves a mark for each one it ran in.
_lt_slow_hook() {
    local branch
    mkdir -p .daft/hooks || return 1
    printf '#!/bin/sh\necho ran >>"%s"\nsleep 1\n' "$1" >.daft/hooks/worktree-pre-remove
    chmod +x .daft/hooks/worktree-pre-remove
    # Or prune would skip the worktrees as dirty.
    echo .daft >>"$(git rev-parse --git-common-dir)/info/exclude"
    for branch in $(_lt_branches); do
        cp -R .daft "../$branch/" || return 1
    done
    daft hooks trust --force >/dev/null 2>&1
}

# Nothing was removed, and no hook started once the run was over.
_lt_assert_untouched() {
    local root="$1" marks="$2" before branch
    if ! grep -q "⊘ interrupted" <<<"$LT_PRINTED"; then
        log_error "the rows that were being removed are not marked as interrupted"
        return 1
    fi
    for branch in $(_lt_branches); do
        if [[ ! -e "$root/$branch/README.md" ]]; then
            log_error "$branch was removed after Ctrl-C"
            return 1
        fi
    done
    before=$(wc -l <"$marks")
    sleep 2
    if [[ $before -lt 1 || $before -ge $LT_ROWS || $(wc -l <"$marks") -ne $before ]]; then
        log_error "hooks ran for $before worktrees at the end, $(wc -l <"$marks") later"
        return 1
    fi
}

test_live_table_prune_starts_nothing_after_ctrl_c() {
    _lt_repo "lt-prune-int" || return 1
    local root log="$TEMP_BASE_DIR/lt-prune-int.log" branch
    root=$(cd .. && pwd)
    _lt_slow_hook "$root/marks" || return 1
    : >"$root/marks"
    for branch in $(_lt_branches); do
        git branch -q -u "origin/$branch" "$branch" || return 1
        git push -q origin --delete "$branch" || return 1
    done
    LT_CUE=pre-remove _lt_interrupted "$log" daft prune -v || return 1
    _lt_assert_untouched "$root" "$root/marks"
}

test_live_table_repo_remove_starts_nothing_after_ctrl_c() {
    _lt_repo "lt-remove-int" || return 1
    local root log="$TEMP_BASE_DIR/lt-remove-int.log"
    root=$(cd .. && pwd)
    _lt_slow_hook "$root/marks" || return 1
    : >"$root/marks"
    cd "$root/.." || return 1
    LT_CUE=pre-remove _lt_interrupted "$log" daft repo remove --purge -y "$root" || return 1
    _lt_assert_untouched "$root" "$root/marks" || return 1
    if ! git -C "$root/master" rev-parse -q --verify HEAD >/dev/null; then
        log_error "the repository itself was removed after Ctrl-C"
        return 1
    fi
}

# A git that the interrupt reaches first: every one of a kind that runs dies of
# it, and daft gets the signal half a second later, twice in a row, as a
# hangup can arrive (from the kernel and from the shell). Workers that take the death
# for an answer have that long to try another way, or to go on to the next
# worktree; whatever they begin then runs the real git, and is written down.
# Usage: _lt_dying_git <dir> <what its arguments contain> <signal>
_lt_dying_git() {
    local dir="$1" what="$2" signal="$3"
    mkdir -p "$dir" || return 1
    cat >"$dir/git" <<SHIM
#!/bin/sh
case "\$*" in *"$what"*)
    # The table's own columns ask for the status first.
    seen="$dir/seen-\$(basename "\$PWD")"
    if [ "$what" = "status --porcelain" ] && mkdir "\$seen" 2>/dev/null; then
        :
    elif [ -e "$dir/fired" ] && [ "$what" = "worktree remove" ]; then
        echo "\$(date +%s.%N) \$*" >>"$dir/late"
    else
        sleep 0.5
        if mkdir "$dir/fired" 2>/dev/null; then
            (sleep 0.5; kill -$signal \$PPID; sleep 0.001; kill -$signal \$PPID) >/dev/null 2>&1 &
        fi
        { date +%s.%N; grep -E '^Sig(Ign|Blk)' /proc/\$\$/status 2>/dev/null; } >>"$dir/deaths"
        kill -$signal \$\$
    fi ;;
esac
exec "$(command -v git)" "\$@"
SHIM
    chmod +x "$dir/git"
}

# Run daft with that git, and leave its exit code in LT_RC.
# Usage: _lt_dead_git_run <git dir> <log> <command...>
_lt_dead_git_run() {
    local bin="$1" log="$2"
    shift 2
    LT_RC=0 LT_BIN="$bin" LT_LOG="$log"
    _lt_pty --size 24x160 "$log" env PATH="$bin:$PATH" "$@" || LT_RC=$?
    if [[ ! -e "$bin/fired" ]]; then
        log_error "the interrupt was never sent: the test proves nothing"
        _lt_dump
        return 1
    fi
    sleep 1
    if [[ -s "$bin/late" ]]; then
        log_error "a removal began after the interrupt:"
        _lt_dump
        return 1
    fi
    _lt_assert_printed "$log" 24 || {
        _lt_dump
        return 1
    }
}

# What a failed run with a dying git looked like: what CI keeps of it.
_lt_dump() {
    echo "  exit $LT_RC; this shell: $(grep -E '^Sig(Ign|Blk)' /proc/$$/status 2>/dev/null | tr '\n' ' ')"
    if [[ -e "$LT_BIN/fired" ]]; then
        echo "  fired: $(stat -c %.9Y "$LT_BIN/fired" 2>/dev/null || stat -f %Fm "$LT_BIN/fired")"
    fi
    sed 's/^/  died: /' "$LT_BIN/deaths" 2>/dev/null | head -24
    sed 's/^/  late: /' "$LT_BIN/late" 2>/dev/null | head -5
    python3 - "$LT_LOG" <<'PY'
import sys
log = open(sys.argv[1], "rb").read()
erase = log.rfind(b"\x1b[2K")
print("  after the last erase:", repr(log[erase : erase + 600]))
print("  the end:", repr(log[-1500:]))
PY
}

_lt_assert_rc() {
    if [[ $LT_RC -ne $1 ]]; then
        log_error "expected exit $1, got $LT_RC"
        _lt_dump
        return 1
    fi
}

# Usage: _lt_assert_nothing_late <root>
_lt_assert_nothing_late() {
    local root="$1" branch kept=0
    # In place, or moved aside under its guard, as when daft dies on the spot.
    for branch in $(_lt_branches); do
        [[ -e "$root/$branch/README.md" ]] && kept=$((kept + 1))
    done
    kept=$((kept + $(find "$root/.git/.daft/trash" -mindepth 2 -maxdepth 2 -name README.md 2>/dev/null | wc -l)))
    if [[ $kept -ne $LT_ROWS ]]; then
        log_error "$kept of $LT_ROWS worktrees are still there"
        return 1
    fi
    if ! grep -q "⊘ interrupted" <<<"$LT_PRINTED" || ! grep -q "waiting" <<<"$LT_PRINTED" ||
        grep -E ' w[0-9][0-9] ' <<<"$LT_PRINTED" | grep -qvE '^(⊘ interrupted|waiting) '; then
        log_error "the rows don't say that nothing became of them:"
        grep -E ' w[0-9][0-9] ' <<<"$LT_PRINTED" | grep -vE '^(⊘ interrupted|waiting) ' | head -3
        return 1
    fi
}

test_live_table_prune_stops_at_a_git_the_interrupt_killed() {
    _lt_repo "lt-prune-dead" || return 1
    local root log="$TEMP_BASE_DIR/lt-prune-dead.log" branch rc=0
    root=$(cd .. && pwd)
    for branch in $(_lt_branches); do
        git branch -q -u "origin/$branch" "$branch" || return 1
        git push -q origin --delete "$branch" || return 1
    done
    _lt_dying_git "$root/../bin" "worktree remove" INT || return 1
    _lt_dead_git_run "$root/../bin" "$log" daft prune || return 1
    _lt_assert_nothing_late "$root" || return 1
    _lt_assert_rc 130
}

# A check that the interrupt killed says nothing of the worktree.
test_live_table_prune_takes_no_answer_from_a_killed_status() {
    _lt_repo "lt-prune-status" || return 1
    local root log="$TEMP_BASE_DIR/lt-prune-status.log" branch
    root=$(cd .. && pwd)
    for branch in $(_lt_branches); do
        git branch -q -u "origin/$branch" "$branch" || return 1
        git push -q origin --delete "$branch" || return 1
    done
    _lt_dying_git "$root/../bin" "status --porcelain" HUP || return 1
    _lt_dead_git_run "$root/../bin" "$log" daft prune || return 1
    if grep -E ' w[0-9][0-9] ' <<<"$LT_PRINTED" | grep -q "up to date"; then
        log_error "a row was called up to date after the interrupt:"
        grep "up to date" <<<"$LT_PRINTED" | head -3
        _lt_dump
        return 1
    fi
    for branch in $(_lt_branches); do
        if [[ ! -e "$root/$branch/README.md" ]] &&
            grep -qE "^waiting .* $branch " <<<"$LT_PRINTED"; then
            log_error "$branch is gone, and its row says waiting"
            return 1
        fi
    done
    _lt_assert_rc 129
}

# After the table closes prune removes the worktree it was run in. A signal
# there kills daft on the spot, as it did before daft handled it.
test_live_table_prune_dies_of_a_signal_after_the_table() {
    _lt_repo "lt-prune-after" || return 1
    local root log="$TEMP_BASE_DIR/lt-prune-after.log" bin rc=0
    root=$(cd .. && pwd)
    bin="$root/../bin"
    git branch -q -u origin/w30 w30 && git push -q origin --delete w30 || return 1
    mkdir -p "$bin" || return 1
    printf '#!/bin/sh\ncase "$*" in *"worktree remove"*) echo x >>"%s/fired"; kill -INT $PPID; sleep 2; exit 1 ;; esac\nexec "%s" "$@"\n' \
        "$bin" "$(command -v git)" >"$bin/git"
    chmod +x "$bin/git"
    cd "$root/w30" || return 1
    _lt_pty --size 24x160 "$log" env PATH="$bin:$PATH" daft prune || rc=$?
    cd "$root/master" || return 1
    if [[ $(wc -l <"$bin/fired" 2>/dev/null || echo 0) -ne 1 ]]; then
        log_error "removals begun: $(wc -l <"$bin/fired" 2>/dev/null), expected the one that sends the signal"
        return 1
    fi
    # 254: -SIGINT, where an exit of daft's own would be 130.
    if [[ $rc -ne 254 ]]; then
        log_error "daft was expected to die of the signal, and exited with $rc"
        return 1
    fi
    if ! ls -d "$root"/.git/.daft/trash/w30-*/README.md >/dev/null 2>&1; then
        log_error "the worktree is not in the trash, where dying left it"
        return 1
    fi
}

test_live_table_repo_remove_stops_at_a_git_the_interrupt_killed() {
    _lt_repo "lt-remove-dead" || return 1
    local root log="$TEMP_BASE_DIR/lt-remove-dead.log" rc=0
    root=$(cd .. && pwd)
    _lt_dying_git "$root/../bin" "worktree remove" INT || return 1
    cd "$root/.." || return 1
    _lt_dead_git_run "$root/../bin" "$log" daft repo remove --purge -y "$root" || return 1
    _lt_assert_nothing_late "$root" || return 1
    _lt_assert_rc 130
}

# Deleting the directory by hand is for a git that refused, not for one that was
# killed, whatever killed it.
test_live_table_repo_remove_keeps_what_a_killed_git_left() {
    _lt_repo "lt-remove-killed" || return 1
    local root log="$TEMP_BASE_DIR/lt-remove-killed.log" bin="$PWD/../../bin" branch rc=0
    root=$(cd .. && pwd)
    mkdir -p "$bin" || return 1
    printf '#!/bin/sh\ncase "$*" in *"worktree remove"*) kill -KILL $$ ;; esac\nexec "%s" "$@"\n' \
        "$(command -v git)" >"$bin/git"
    chmod +x "$bin/git"
    cd "$root/.." || return 1
    _lt_pty --size 24x160 "$log" \
        env PATH="$bin:$PATH" daft repo remove --purge -y "$root" || rc=$?
    if [[ $rc -eq 0 ]]; then
        log_error "a killed git was reported as a success"
        return 1
    fi
    for branch in master $(_lt_branches); do
        if ! git -C "$root/$branch" rev-parse -q --verify HEAD >/dev/null; then
            log_error "$branch was deleted by hand"
            return 1
        fi
    done
}

test_live_table_clone_creates_nothing_after_ctrl_c() {
    local remote branch log="$TEMP_BASE_DIR/lt-clone-int.log" args=() made=()
    # A long name, for a print too big to leave through a stopped terminal.
    local name="lt-clone-int-$(printf 'x%.0s' {1..80})"
    remote=$(_lt_remote "$name") || return 1
    for branch in $(_lt_branches); do
        args+=(-b "$branch")
    done
    LT_CUE="setting up" _lt_interrupted "$log" \
        daft clone --layout contained "$remote" "${args[@]}" || return 1
    # One may have been past the last check when the Ctrl-C landed.
    for branch in $(grep -oE "^waiting +w[0-9][0-9]" <<<"$LT_PRINTED" | grep -oE "w[0-9]+$"); do
        [[ -e "$name/$branch" ]] && made+=("$branch")
    done
    if [[ ${#made[@]} -gt 1 ]]; then
        log_error "created after Ctrl-C: ${made[*]}"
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
    run_test "live_table_static_tables_end_with_counts_in_a_terminal" test_live_table_static_tables_end_with_counts_in_a_terminal
    run_test "live_table_prune_starts_nothing_after_ctrl_c" test_live_table_prune_starts_nothing_after_ctrl_c
    run_test "live_table_repo_remove_starts_nothing_after_ctrl_c" test_live_table_repo_remove_starts_nothing_after_ctrl_c
    run_test "live_table_prune_stops_at_a_git_the_interrupt_killed" test_live_table_prune_stops_at_a_git_the_interrupt_killed
    run_test "live_table_prune_takes_no_answer_from_a_killed_status" test_live_table_prune_takes_no_answer_from_a_killed_status
    run_test "live_table_prune_dies_of_a_signal_after_the_table" test_live_table_prune_dies_of_a_signal_after_the_table
    run_test "live_table_repo_remove_stops_at_a_git_the_interrupt_killed" test_live_table_repo_remove_stops_at_a_git_the_interrupt_killed
    run_test "live_table_repo_remove_keeps_what_a_killed_git_left" test_live_table_repo_remove_keeps_what_a_killed_git_left
    run_test "live_table_clone_creates_nothing_after_ctrl_c" test_live_table_clone_creates_nothing_after_ctrl_c
}

# Main execution (when run directly)
if [[ "${BASH_SOURCE[0]}" == "${0}" ]]; then
    setup
    run_live_table_tests
    print_summary
    exit $?
fi
