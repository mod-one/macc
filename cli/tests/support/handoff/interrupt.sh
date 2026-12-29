#!/bin/bash
# Only a direct Git child of our disposable sync process may interrupt it.
set -eu
export PATH="$ORIGINAL_PATH"
if [[ $PPID != "$SYNC_PID" || ( $PWD != "$WORKER" && $PWD != "$ROOT" ) ]]; then exec git "$@"; fi
git "$@"
case "$BOUNDARY:$*" in
    "registry:log --format="*" main") [[ $PWD == "$ROOT" ]] || exit 0 ;;
    "contract:merge-tree --write-tree "*) ;;
    "receipt:read-tree "*)
        [[ ${GIT_INDEX_FILE:-} == */macc-repair-checkout-*/index && $# == 2 ]] || exit 0 ;;
    "files:read-tree -m -u "*) ;;
    "index:read-tree "*)
        [[ -z "${GIT_INDEX_FILE:-}" && $# == 2 ]] || exit 0 ;;
    "head:update-ref refs/heads/ai/future-ai/worker-01 "*) ;;
    "checkpoint:symbolic-ref --short HEAD")
        # This command can also run before publication. Observe the commit
        # through a read-only connection without taking MACC's session lock.
        python3 - "$ROOT/.macc/memory.db" <<'PY' || exit 0
import sqlite3, sys
with sqlite3.connect("file:" + sys.argv[1] + "?mode=ro", uri=True) as db:
    if not db.execute("SELECT 1 FROM task_checkpoints WHERE reason='verified_git_handoff' AND task_id='A'").fetchone():
        sys.exit(1)
PY
        ;;
    *) exit 0 ;;
esac
printf '%s' "$BOUNDARY" > "$ROOT/.macc/interrupted"
kill -KILL "$SYNC_PID"
