#!/bin/bash
# Only a direct Git child of our disposable sync process may interrupt it.
set -eu
export PATH="$ORIGINAL_PATH"
if [[ $PPID != "$SYNC_PID" || ( $PWD != "$WORKER" && $PWD != "$ROOT" ) ]]; then exec git "$@"; fi
git "$@"
case "$BOUNDARY:$*" in
    "registry:log "*)
        [[ $PWD == "$ROOT" ]] || exit 0
        # History scans use pinned revisions. Verify the durable transition
        # instead of relying on the exact Git options or a symbolic ref.
        python3 - "$ROOT/.macc/state/coordinator.sqlite" <<'PY' || exit 0
import json, sqlite3, sys
with sqlite3.connect("file:" + sys.argv[1] + "?mode=ro", uri=True) as db:
    row = db.execute("SELECT payload_json FROM tasks WHERE task_id='A' AND state='todo'").fetchone()
    runtime = json.loads(row[0])["task_runtime"] if row else {}
    if runtime.get("claim_id") != "retained-dev" or not runtime.get("repair_resume", {}).get("base"):
        sys.exit(1)
PY
        ;;
    "contract-intent:ls-files -z -- worktree.prd.json"|"contract-file:ls-files -z -- worktree.prd.json")
        [[ $PWD == "$WORKER" ]] || exit 0
        # The ownership recheck runs on both sides of replacement. Interrupt
        # only when the durable intent and exact file prove this boundary.
        python3 - "$BOUNDARY" <<'PYTHON' || exit 0
import hashlib, json, pathlib, sys
record = json.loads(pathlib.Path(".macc/persistent/generated-project-files.json").read_bytes())
intent = record.get("scoped_write")
if not intent or intent["task"] != "A" or not intent["reviewed"]:
    sys.exit(1)
old = record["files"]["worktree.prd.json"]
new = intent["new_sha256"]
actual = hashlib.sha256(pathlib.Path("worktree.prd.json").read_bytes()).hexdigest()
if old != intent["old_sha256"] or old == new or actual != (old if sys.argv[1] == "contract-intent" else new):
    sys.exit(1)
PYTHON
        ;;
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
