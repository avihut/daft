#!/usr/bin/env bash
# Shared framework for daft benchmark suite.
# Source this from scenario scripts.

set -euo pipefail

BENCH_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
RESULTS_DIR="$BENCH_DIR/results"
HISTORY_DIR="$BENCH_DIR/history"
TEMP_BASE="/tmp/daft-bench"

RED='\033[0;31m'
GREEN='\033[0;32m'
YELLOW='\033[1;33m'
BLUE='\033[0;34m'
NC='\033[0m'

log()         { echo -e "${BLUE}[bench]${NC} $*"; }
log_success() { echo -e "${GREEN}[+]${NC} $*"; }
log_warn()    { echo -e "${YELLOW}[!]${NC} $*"; }
log_error()   { echo -e "${RED}[-]${NC} $*"; }

require_hyperfine() {
    if ! command -v hyperfine >/dev/null 2>&1; then
        log_error "hyperfine not found. Install: brew install hyperfine"
        exit 1
    fi
}

require_daft() {
    if ! command -v git-worktree-clone >/dev/null 2>&1; then
        log_error "daft not in PATH. Run: mise run dev"
        exit 1
    fi
}

setup_bench_env() {
    require_hyperfine
    require_daft
    mkdir -p "$RESULTS_DIR" "$HISTORY_DIR" "$TEMP_BASE"

    export GIT_AUTHOR_NAME="Bench User"
    export GIT_AUTHOR_EMAIL="bench@example.com"
    export GIT_COMMITTER_NAME="Bench User"
    export GIT_COMMITTER_EMAIL="bench@example.com"

    # Isolated git config — never touch global
    export GIT_CONFIG_GLOBAL="$TEMP_BASE/.gitconfig"
    touch "$GIT_CONFIG_GLOBAL"
}

# Let daft run hooks in the benchmark repos, and only there.
#
# daft skips the hooks of an untrusted repo, and trust is stored in its config
# dir. Point daft at throwaway dirs so trusting a fixture never touches the
# developer's real trust database, and refuse to run on a binary that ignores
# DAFT_*_DIR (a release build, or a system daft on PATH).
setup_hooks_env() {
    export DAFT_CONFIG_DIR="$TEMP_BASE/daft/config"
    export DAFT_DATA_DIR="$TEMP_BASE/daft/data"
    export DAFT_STATE_DIR="$TEMP_BASE/daft/state"

    local key dirs
    dirs="$(daft __dirs 2>/dev/null)" || dirs=""
    for key in config data state; do
        if ! grep -qF "$key"$'\t'"$TEMP_BASE/daft/$key" <<<"$dirs"; then
            log_error "daft ignores its DAFT_*_DIR overrides; refusing to trust benchmark repos. Run: mise run dev"
            exit 1
        fi
    done
}

# Print a command that fails unless hooks left their files in a worktree.
# Pass it to hyperfine as --conclude: it runs after every timed run, outside
# the measurement, and a failure aborts the benchmark.
#
# Usage: assert_hooks_ran <worktree> <post-clone|worktree-post-create>...
assert_hooks_ran() {
    local worktree="$1" hook marker checks=""
    shift
    for hook in "$@"; do
        case "$hook" in
            post-clone)           marker=".tool-versions" ;;
            worktree-post-create) marker=".mise.local.toml" ;;
            *) log_error "Unknown hook: $hook"; return 1 ;;
        esac
        checks+="${checks:+ && }test -e $worktree/$marker"
    done
    echo "{ $checks; } || { echo 'hooks did not run in $worktree' >&2; exit 1; }"
}

cleanup_bench() {
    rm -rf "$TEMP_BASE"
}

# Run a hyperfine comparison: daft vs git, one shared --prepare.
#
# Usage: bench_compare <name> <prepare_cmd> <daft_cmd> <git_cmd> [extra hyperfine flags...]
#
# (Until #883 this also ran a git-subprocess variant of daft, toggled through
# the gitoxide opt-out key; that backend is gone.)
#
# WARNING: Extra flags passed via "$@" must NOT include --prepare, because
# hyperfine pairs --prepare flags positionally with commands. Adding an
# extra --prepare would shift the pairing and produce wrong results.
bench_compare() {
    local name="$1"
    local prepare_cmd="$2"
    local daft_cmd="$3"
    local git_cmd="$4"
    shift 4

    local json_out="$RESULTS_DIR/${name}.json"
    local md_out="$RESULTS_DIR/${name}.md"

    log "Running: $name"

    # Show command output on failure (CI debugging) but not in normal runs
    local show_output=()
    if [[ "${CI:-}" == "true" ]]; then
        show_output=(--show-output)
    fi

    hyperfine \
        --warmup 3 \
        --min-runs 10 \
        "${show_output[@]}" \
        "$@" \
        --prepare "$prepare_cmd" \
        --export-json "$json_out" \
        --export-markdown "$md_out" \
        --command-name "daft" "$daft_cmd" \
        --command-name "git" "$git_cmd"

    log_success "Saved: $json_out"
}

trap cleanup_bench EXIT
