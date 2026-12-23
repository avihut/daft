#!/usr/bin/env bash
# Benchmark: git-worktree-clone with hooks vs manual git clone + manual hook work
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
source "$SCRIPT_DIR/../bench_framework.sh"
source "$SCRIPT_DIR/../fixtures/create_repo.sh"

setup_bench_env
setup_hooks_env

for size in small medium large; do
    log "=== Clone with hooks benchmark: $size ==="

    REPO="$TEMP_BASE/fixture-clone-hooks-${size}.git"
    create_bare_repo_with_hooks "$REPO" "$size"

    DEST="$TEMP_BASE/clone-hooks-run-${size}"

    # daft side: --trust-hooks, because a fresh clone is untrusted and daft
    # would skip its hooks. The trust write is part of the timed run.
    DAFT_CMD="mkdir -p $DEST/daft && cd $DEST/daft && git-worktree-clone -q --trust-hooks file://$REPO"

    # git side: clone + manually replicate hook work with parallelism
    GIT_CMD="git clone --bare file://$REPO $DEST/git-repo/.git 2>/dev/null \
&& git -C $DEST/git-repo/.git worktree add $DEST/git-repo/main main 2>/dev/null \
&& ( cd $DEST/git-repo/main \
  && ( echo \"export PROJECT_ROOT=\$(pwd)\" > .envrc & touch .tool-versions & wait ) \
  && sleep 0.05 \
  && ( echo \"export WORKTREE=\$(pwd)\" > .envrc & touch .mise.local.toml & wait ) \
  && sleep 0.03 )"

    bench_compare \
        "clone-hooks-${size}" \
        "rm -rf $DEST" \
        "$DAFT_CMD" \
        "$GIT_CMD" \
        --conclude "$(assert_hooks_ran "$DEST/daft/fixture-clone-hooks-${size}" post-clone worktree-post-create)" \
        --conclude "$(assert_hooks_ran "$DEST/git-repo/main" post-clone worktree-post-create)"

    log_success "Clone with hooks ($size) done"
done
