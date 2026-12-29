#!/usr/bin/env bash
# Exercise the performer entry point with offline IPC and file transport.
set -euo pipefail

runner="$(cd "$(dirname "$0")/.." && pwd)/performer.sh"
project="$(mktemp -d)"
trap 'rm -rf "$project"' EXIT
worker="$project/.macc/worktree/worker-01"
mkdir -p "$worker/.macc"
git -C "$worker" init -q -b main
git -C "$worker" -c user.name=Fixture -c user.email=fixture@example.invalid commit -q --allow-empty -m base
printf '%s\n' '{"branch":"main","base_branch":"main"}' > "$worker/.macc/worktree.json"
printf '%s\n' '{}' > "$worker/.macc/tool.json"
printf '%s\n' '{"tasks":[{"id":"T","gate":{"kind":"human_approval"}}]}' > "$worker/worktree.prd.json"

# A human gate gives a deterministic native phase failure without invoking any tool.
run_gate() {
  local result=0
  LC_ALL=C COORD_EVENTS_FILE="$1" MACC_COORDINATOR_IPC_ADDR="$2" MACC_COORDINATOR_IPC_ADDR_FILE="" \
    MACC_CLAIM_ID=claim COORDINATOR_RUN_ID=run COORDINATOR_EPOCH=3 MACC_PERFORMER_GENERATION=generation \
    timeout 10 bash "$runner" --repo "$project" --worktree "$worker" --task-id T --tool fixture \
    --registry "$project/registry.json" --prd "$worker/worktree.prd.json" >"$project/output" 2>&1 || result=$?
  if [[ $result != 1 ]]; then
    echo "Expected gate refusal, got exit $result" >&2
    cat "$project/output" >&2
    exit 1
  fi
}

run_gate "" offline
shopt -s nullglob
events=("$project/.macc/state/performer-outbox/"*.json)
if [[ ${#events[@]} != 1 ]]; then
  cat "$project/output" >&2
  exit 1
fi
jq -e '.seq == 3 and .type == "phase_result" and .status == "failed" and .payload.error_code == "E908"
  and .task_id == "T" and .phase == "dev" and .claim_id == "claim" and .coordinator_epoch == 3
  and .run_id == "run" and .performer_generation == "generation"' "${events[0]}" >/dev/null
echo 'PASS: offline terminal evidence retained under the project with its original assignment'

# Neither a stale directory nor an older producer's live counter belongs to us.
counter="$worker/.macc/tmp/event-seq-run.txt"
mkdir -p "$counter.lock"
stream="$project/events.jsonl"
run_gate "$stream" ""
[[ -d "$counter.lock" && ! -e "$counter" ]]
printf '42\n' >"$counter"
printf 'other writer\n' >"$counter.lock/owner"
run_gate "$stream" offline
[[ $(<"$counter") == 42 && $(<"$counter.lock/owner") == "other writer" ]]
jq -se 'map(.seq) == [1,2,3,1,2,3] and (map(.event_id) | unique | length) == 6
  and map(.type) == ["started","progress","phase_result","started","progress","phase_result"]
  and all(.[] | select(.type == "phase_result"); .status == "failed" and .payload.error_code == "E908")' \
  "$stream" >/dev/null
echo 'PASS: file and fallback events bypass legacy locks and preserve other writers'

# A directory gives a deterministic append failure even when run as root.
run_gate "$project" offline
grep -Fq "type=phase_result" "$project/output"
grep -Fq "$project: Is a directory" "$project/output"
grep -Fq "$project: Is a directory" "$worker/.macc/log/performer/T.md"
echo 'PASS: event file errors identify the destination and filesystem failure'
