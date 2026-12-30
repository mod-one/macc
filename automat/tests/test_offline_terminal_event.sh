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
    MACC_EVENT_TASK_ID=T MACC_EVENT_SOURCE=performer:fixture:run \
    MACC_CLAIM_ID=claim COORDINATOR_RUN_ID=run COORDINATOR_EPOCH=3 MACC_PERFORMER_GENERATION=generation \
    timeout 10 bash "$runner" --repo "$project" --worktree "$worker" --task-id T --tool fixture \
    --registry "$project/registry.json" --prd "$worker/worktree.prd.json" >"$project/output" 2>&1 || result=$?
  if [[ $result != 1 ]]; then
    echo "Expected gate refusal, got exit $result" >&2
    cat "$project/output" >&2
    exit 1
  fi
}

shopt -s nullglob
outbox="$project/.macc/state/performer-outbox"
check_terminal() {
  local events=("$outbox"/*.json)
  if [[ ${#events[@]} != 1 ]]; then
    cat "$project/output" >&2
    echo "Expected exactly one terminal event, found ${#events[@]}" >&2
    exit 1
  fi
  jq -e '.seq == 3 and .type == "phase_result" and .status == "failed" and .payload.error_code == "E908"
    and .task_id == "T" and .phase == "dev" and .claim_id == "claim" and .coordinator_epoch == 3
    and .run_id == "run" and .performer_generation == "generation" and (.event_id | length > 0)' "${events[0]}" >/dev/null
  mv -- "${events[0]}" "$project/terminal.json"
}

# A directory gives a deterministic append failure even when run as root.
run_gate "$project" offline
check_terminal
grep -F "type=phase_result" "$project/output" | grep -F "$project: Is a directory" >/dev/null
grep -F "type=phase_result" "$worker/.macc/log/performer/T.md" | grep -F "$project: Is a directory" >/dev/null
# Feed the actual queued bytes to the SQLite replay regression.
if [[ ${1:-} == --emit-dual-failure ]]; then
  cat "$project/terminal.json"
  exit 0
fi
echo 'PASS: failed file fallback preserves the terminal result and append diagnostic'

run_gate "" offline
check_terminal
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
events=("$outbox"/*.json)
[[ ${#events[@]} == 0 ]]

# A peer which receives the terminal record and then goes away. An explicit
# refusal must never turn into offline evidence, even in the exit trap.
for reply in lost rejected; do
  coproc PEER { python3 - "$project/received" "$reply" <<'PYTHON'
import json, socket, sys
with socket.socket() as listener:
    listener.settimeout(8)
    listener.bind(("127.0.0.1", 0))
    listener.listen()
    print("127.0.0.1:%d" % listener.getsockname()[1], flush=True)
    while True:
        sock, _ = listener.accept()
        sock.settimeout(8)
        with sock, sock.makefile("rb") as stream:
            raw = stream.readline()
            event = json.loads(raw)
            terminal = event["type"] == "phase_result"
            if terminal:
                listener.close()
                with open(sys.argv[1], "wb") as target:
                    target.write(raw)
                if sys.argv[2] == "lost":
                    break
            ack = dict(event_id=event["event_id"], ok=not terminal, retryable=False)
            sock.sendall((json.dumps(ack) + "\n").encode())
            if terminal:
                break
PYTHON
  }
  peer_pid=$PEER_PID
  read -r -t 5 addr <&"${PEER[0]}"
  if [[ "$reply" == lost ]]; then
    run_gate "$project" "$addr"
    check_terminal
    cmp "$project/received" "$project/terminal.json"
  else
    run_gate "$project/rejected.jsonl" "$addr"
    grep -Fq 'coordinator rejected performer event' "$project/output"
    events=("$outbox"/*.json)
    [[ ${#events[@]} == 0 && ! -e "$project/rejected.jsonl" ]]
  fi
  wait "$peer_pid"
done
echo 'PASS: lost ACK preserves original bytes and authority rejection prevents fallback'

# A failed spool must not be reported as a successful delivery.
rmdir "$outbox"
printf 'occupied\n' >"$outbox"
run_gate "$project" offline
grep -F 'failed to persist performer event: type=phase_result' "$project/output" | grep -F "$project: Is a directory" >/dev/null
[[ $(<"$outbox") == occupied ]]
if grep -Fq 'retained for coordinator replay' "$project/output"; then
  cat "$project/output" >&2
  exit 1
fi
echo 'PASS: an unavailable outbox reports persistence failure'
