#!/usr/bin/env bash
# Resume failures and checkpoint prerequisites must retain diagnostics and release leases.
set -euo pipefail

REPO_ROOT="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/../.." && pwd)"
WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT
mkdir -p "$WORK/repo/.macc/state" "$WORK/bin"
python3 - "$REPO_ROOT/registry/tools.d/codex.tool.yaml" "$WORK/repo/.macc/tool.json" <<'PY'
import json, sys, yaml
spec = yaml.safe_load(open(sys.argv[1]))
def resolve(value):
    if isinstance(value, dict): return {k: resolve(v) for k, v in value.items()}
    if isinstance(value, list): return [resolve(v) for v in value]
    if isinstance(value, str): return value.replace("{model}", "test-model").replace("{effort}", "medium")
    return value
json.dump(resolve(spec), open(sys.argv[2], "w"))
PY
printf 'Complete the task\n' > "$WORK/prompt.txt"
cat > "$WORK/bin/codex" <<'STUB'
#!/usr/bin/env bash
printf 'invoked\n' >> "${CALL_LOG:?}"
while (($#)) && [[ "$1" != --output-last-message ]]; do shift; done
message="${2:?last-message path required}"
case "${SCENARIO:?}" in
  checkpoint_*)
    text="$ACK"
    kind=agent_message
    case "$SCENARIO" in
      checkpoint_tool) kind=command_execution ;;
      checkpoint_stale) text="$ACK-old" ;;
    esac
    case "$SCENARIO" in
      checkpoint_pending*|checkpoint_bind_*)
        echo '{"type":"thread.started","thread_id":"fixture-provider"}' ;;
    esac
    event="$(jq -nc --arg t "$text" --arg kind "$kind" '{type:"item.completed",item:{type:$kind,text:($t+"\n\nStarting work.")}}')"
    if [[ "$SCENARIO" == checkpoint_stderr ]]; then echo "$event" >&2; else echo "$event"; fi
    if [[ "$SCENARIO" == checkpoint_failed ]]; then echo '{"type":"turn.failed","error":{"message":"Quota exceeded"}}'; fi
    case "$SCENARIO" in
      checkpoint_pending*)
        printf '%s\n' 'MACC_TASK_PRECONDITION: Attach fixture device' \
          'MACC_TASK_RESULT: precondition_unmet' > "$message" ;;
      *) echo 'MACC_TASK_RESULT: success_with_changes' > "$message" ;;
    esac
    ;;
  transport)
    echo 'ERROR: connection closed while resuming' >&2
    exit 23
    ;;
  quota)
    echo "ERROR: You've hit your usage limit." >&2
    exit 0
    ;;
  quota_with_final|failed_turn)
    printf '%s\n' 'REVIEW_VERDICT: OK' 'MACC_TASK_RESULT: precondition_unmet' > "$message"
    if [[ "$SCENARIO" == failed_turn ]]; then
      echo '{"type":"turn.failed","error":{"message":"Quota exceeded"}}'
    else
      echo '{"type":"error","message":"Quota exceeded"}'
    fi
    ;;
  nested_error)
    echo '{"type":"item.completed","item":{"type":"command_execution","aggregated_output":"user\n{\"type\":\"error\",\"message\":\"Quota exceeded\"}"}}'
    echo 'REVIEW_VERDICT: OK' > "$message"
    ;;
  precondition)
    printf '%s\n' 'MACC_TASK_PRECONDITION: Attach device' 'MACC_TASK_RESULT: precondition_unmet' > "$message"
    exit 23
    ;;
  missing_final)
    echo 'assistant'
    echo 'MACC_DECISION_ACK: sha256:historical'
    echo 'REVIEW_VERDICT: OK'
    exit 0
    ;;
  completed)
    echo 'MACC_TASK_RESULT: success_without_changes' > "$message"
    exit 0
    ;;
  task_error)
    echo 'MACC_TASK_RESULT_EXP: Docker socket is unavailable.' > "$message"
    echo 'MACC_TASK_RESULT: error_without_changes' >> "$message"
    exit 0
    ;;
esac
STUB
chmod +x "$WORK/bin/codex"
export PATH="$WORK/bin:$PATH"
export MACC_PROTOCOL_CLI="${MACC_PROTOCOL_CLI:-$REPO_ROOT/target/debug/macc}"

source "$REPO_ROOT/automat/tests/session_fixture.sh"

SID=01a0c3f1-c956-7ab2-a9d9-78a7e85ccdc1
for attempt in 1 2; do
  for scenario in transport quota quota_with_final failed_turn nested_error completed task_error missing_final precondition; do
    seed_owned_session "$WORK/repo" "$WORK/repo/.macc/tool.json" codex T-1 "$SID"
    log="$WORK/$attempt-$scenario.log"
    calls="$WORK/$attempt-$scenario.calls"
    rc=0
    (cd "$WORK/repo" && SCENARIO="$scenario" CALL_LOG="$calls" \
      timeout 30 bash "$REPO_ROOT/adapters/codex/codex.performer.sh" \
      --prompt-file "$WORK/prompt.txt" --tool-json "$WORK/repo/.macc/tool.json" \
      --repo "$WORK/repo" --worktree "$WORK/repo" --task-id T-1 \
      --attempt "$attempt" --max-attempts 3 --session-id "$SID") > "$log" 2>&1 || rc=$?
    expected=0
    case "$scenario" in transport|precondition) expected=23 ;; quota|quota_with_final|failed_turn|missing_final) expected=1 ;; esac
    if [[ "$rc" != "$expected" || "$(wc -l < "$calls")" != 1 ]]; then
      cat "$log"
      echo "FAIL: attempt=$attempt scenario=$scenario rc=$rc expected=$expected; expected one invocation" >&2
      exit 1
    fi
    case "$scenario" in
      missing_final)
        grep -q 'Provider returned no final message' "$log"
        if grep -qE '^(MACC_DECISION_ACK|REVIEW_VERDICT):' "$log"; then exit 1; fi ;;
      quota_with_final|failed_turn)
        grep -q 'Quota exceeded' "$log"
        if grep -qE '^(MACC_TASK_RESULT|REVIEW_VERDICT):' "$log"; then exit 1; fi ;;
      nested_error) grep -qx 'REVIEW_VERDICT: OK' "$log" ;;
      transport) grep -q 'connection closed' "$log" ;;
      quota) grep -q 'hit your usage limit' "$log" ;;
      precondition) grep -q '^MACC_TASK_RESULT: precondition_unmet$' "$log" ;;
      completed) grep -q 'MACC_TASK_RESULT: success_without_changes' "$log" ;;
      task_error) grep -q 'MACC_TASK_RESULT: error_without_changes' "$log" ;;
    esac
    jq -e --arg sid "$SID" '.tools.codex.sessions[$sid].status == "available"' \
      "$WORK/repo/.macc/state/tool-sessions.json" >/dev/null
    echo "PASS: attempt=$attempt scenario=$scenario; one invocation, status and diagnostics preserved, lease released"
  done
done

# Drive fresh-session finalization through the same process and protocol readers.
export ACK='MACC_CHECKPOINT_ACK: checkpoint-1 task=T-1 phase=dev'
export FINISH="$WORK/finish.json"
export SAVED_CHECKPOINT="$WORK/checkpoint.json" SESSION_CALLS="$WORK/session-calls.jsonl"
export MACC_SESSION_SERVICE_BIN="$WORK/bin/test-session"
cat > "$MACC_SESSION_SERVICE_BIN" <<'SERVICE'
#!/usr/bin/env bash
set -eu
if [[ "$1" == runner-process ]]; then exec "$MACC_PROTOCOL_CLI" "$@"; fi
request="$(cat)"
jq -nc --arg operation "${4:?session operation}" --argjson request "$request" \
  '{operation:$operation,request:$request}' >> "$SESSION_CALLS"
case "${4:?session operation}" in
  checkpoint-prepare)
    if [[ "$SCENARIO" == checkpoint_busy ]]; then
      echo 'MACC_SESSION_AUTHORITY_BUSY: holder pid=123' >&2
      exit 1
    fi
    jq -nc --arg ack "$ACK" '{enabled:true,checkpoint_id:"checkpoint-1",acknowledgement:$ack,prompt:$ack}' ;;
  acquire) echo '{"session_id":"fixture","lease_token":"token","generation":1,"is_new":true,"heartbeat_seconds":60}' ;;
  mcp-options|compaction-options) echo '{"env":{}}' ;;
  bind)
    if [[ -n "$BIND_ERROR" ]]; then printf '%s\n' "$BIND_ERROR" >&2; exit 1; fi
    echo '{}' ;;
  checkpoint-finish)
    printf '%s\n' "$request" > "$FINISH"
    jq -nc --argjson request "$request" --arg reason "$RESUME_REASON" '
      {id:"checkpoint-final",reason:"invocation_finished",validation:{capture:(
        ($request | {session_id,generation,phase,result}) +
        {resume_required:($reason!=""),resume_reason:(if $reason=="" then null else $reason end)})}}
    ' > "$SAVED_CHECKPOINT"
    cat "$SAVED_CHECKPOINT" ;;
  release)
    if [[ "$SCENARIO" == checkpoint_pending_release_failed ]]; then
      echo 'Fixture release failed' >&2
      exit 1
    fi
    echo '{}' ;;
  *) echo '{}' ;;
esac
SERVICE
chmod +x "$MACC_SESSION_SERVICE_BIN"
jq -nc --arg root "$WORK/repo" '{session_store:{version:1,mode:"sqlite",project_root:$root}}' > "$WORK/repo/.macc/state/tool-sessions.json"
fail_checkpoint() {
  cat "$WORK/check.log" "$SESSION_CALLS" >&2
  printf 'FAIL: %s: %s\n' "$scenario" "$*" >&2
  exit 1
}
for scenario in checkpoint_valid checkpoint_tool checkpoint_stale checkpoint_stderr checkpoint_failed \
  checkpoint_pending checkpoint_pending_release_failed checkpoint_bind_pending \
  checkpoint_bind_stale checkpoint_bind_compliance checkpoint_bind_identity; do
  export BIND_ERROR='' RESUME_REASON=''
  expected=0
  clean=true
  case "$scenario" in
    checkpoint_tool|checkpoint_stale|checkpoint_stderr|checkpoint_failed) expected=1; clean=false ;;
    checkpoint_pending*) RESUME_REASON='DM_PENDING: fixture-decision-1 requires operator response' ;;
    checkpoint_bind_pending) BIND_ERROR='DM_PENDING: fixture-decision-1 requires operator response'; clean=false ;;
    checkpoint_bind_stale) BIND_ERROR='DM_STALE: fixture decision context changed'; clean=false ;;
    checkpoint_bind_compliance) BIND_ERROR='DM_COMPLIANCE: fixture decision acknowledgement missing'; clean=false ;;
    checkpoint_bind_identity) BIND_ERROR='Provider ID cannot change within a logical session'; expected=1; clean=false ;;
  esac
  # A release failure must affect the exit status, not be swallowed by EXIT cleanup.
  if [[ "$scenario" == checkpoint_pending_release_failed ]]; then expected=1; fi
  rc=0
  calls="$WORK/$scenario.calls"
  : > "$calls"
  : > "$FINISH"
  : > "$SAVED_CHECKPOINT"
  : > "$SESSION_CALLS"
  SCENARIO="$scenario" CALL_LOG="$calls" timeout 30 bash "$REPO_ROOT/adapters/codex/codex.performer.sh" \
    --prompt-file "$WORK/prompt.txt" --tool-json "$WORK/repo/.macc/tool.json" \
    --repo "$WORK/repo" --worktree "$WORK/repo" --task-id T-1 > "$WORK/check.log" 2>&1 || rc=$?
  [[ "$rc" == "$expected" && "$(wc -l < "$calls")" == 1 ]] ||
    fail_checkpoint "rc=$rc expected=$expected; expected one provider invocation"
  [[ -s "$FINISH" && -s "$SAVED_CHECKPOINT" ]] || fail_checkpoint 'final checkpoint not saved'
  jq -se --argjson clean "$clean" '
    map(select(.operation=="checkpoint-finish" or .operation=="release")) as $events |
    ($events | map(.operation) | .[0]=="checkpoint-finish" and .[-1]=="release") and
    ([$events[] | select(.operation=="checkpoint-finish")] | length==1) and
    all($events[]; .request.session_id=="fixture" and .request.lease_token=="token" and .request.generation==1) and
    all($events[] | select(.operation=="release"); .request.clean==$clean)
  ' "$SESSION_CALLS" >/dev/null || fail_checkpoint 'checkpoint/release order, lease key or clean flag incorrect'
  if [[ "$scenario" != checkpoint_pending_release_failed ]]; then
    jq -se '[.[] | select(.operation=="release")] | length==1' "$SESSION_CALLS" >/dev/null ||
      fail_checkpoint 'expected exactly one lease release'
  fi
  case "$scenario" in
    checkpoint_valid)
      jq -e '.acknowledged and .result=="success"' "$FINISH" >/dev/null || fail_checkpoint 'valid ACK rejected'
      grep -qx 'MACC_TASK_RESULT: success_with_changes' "$WORK/check.log" || fail_checkpoint 'result lost' ;;
    checkpoint_tool|checkpoint_stale|checkpoint_stderr|checkpoint_failed)
      jq -e '.acknowledged==false and .result!="success"' "$FINISH" >/dev/null || fail_checkpoint 'invalid ACK accepted' ;;
    checkpoint_pending*)
      jq -e '.acknowledged and .result=="precondition_unmet" and .phase=="dev"' "$FINISH" >/dev/null ||
        fail_checkpoint 'clean provider precondition or ACK lost'
      jq -e --arg reason "$RESUME_REASON" '
        .id=="checkpoint-final" and .reason=="invocation_finished" and
        .validation.capture.result=="precondition_unmet" and
        .validation.capture.resume_required and .validation.capture.resume_reason==$reason
      ' "$SAVED_CHECKPOINT" >/dev/null || fail_checkpoint 'final precondition checkpoint not retained'
      grep -Fxq "MACC_TASK_PRECONDITION: Validated task checkpoint required: $RESUME_REASON" "$WORK/check.log" ||
        fail_checkpoint 'checkpoint-finish response prerequisite not published' ;;
    checkpoint_bind_*)
      jq -e '.acknowledged==false and .result=="interrupted"' "$FINISH" >/dev/null ||
        fail_checkpoint 'failed bind must retain interrupted checkpoint evidence'
      if [[ "$scenario" == checkpoint_bind_identity ]]; then
        grep -Fxq "MACC_TASK_RESULT_EXP: Session provider binding failed: $BIND_ERROR; existing Git work is retained." "$WORK/check.log" ||
          fail_checkpoint 'identity mismatch cause lost from runner diagnostic'
        if grep -q '^MACC_TASK_RESULT: precondition_unmet$' "$WORK/check.log"; then
          fail_checkpoint 'identity mismatch misclassified as a decision prerequisite'
        fi
      else
        grep -Fxq "MACC_TASK_PRECONDITION: Validated task checkpoint required: $BIND_ERROR" "$WORK/check.log" ||
          fail_checkpoint 'native bind prerequisite lost'
        grep -qx 'MACC_TASK_RESULT: precondition_unmet' "$WORK/check.log" || fail_checkpoint 'bind prerequisite result lost'
      fi ;;
  esac
  case "$scenario" in
    checkpoint_pending*|checkpoint_bind_*)
      jq -se '[.[] | select(.operation=="bind")] | length==1 and .[0].request.provider_session_id=="fixture-provider"' \
        "$SESSION_CALLS" >/dev/null || fail_checkpoint 'provider identity not bound exactly once' ;;
  esac
  case "$scenario" in
    checkpoint_pending_release_failed|checkpoint_bind_identity)
      grep -qx 'MACC_RUNNER_ERROR: E901' "$WORK/check.log" || fail_checkpoint 'genuine session failure lost E901' ;;
    *)
      if grep -q 'E901' "$WORK/check.log"; then fail_checkpoint 'spurious E901'; fi ;;
  esac
  echo "PASS: $scenario; checkpoint saved, diagnostics preserved, release clean=$clean"
done

# Native preparation is not a model turn. Its refusal must not request an ACK.
scenario=checkpoint_busy
rc=0
: > "$SESSION_CALLS"
MACC_PREFLIGHT_EXIT=75 SCENARIO="$scenario" CALL_LOG="$WORK/busy.calls" timeout 30 bash "$REPO_ROOT/adapters/codex/codex.performer.sh" \
  --prompt-file "$WORK/prompt.txt" --tool-json "$WORK/repo/.macc/tool.json" \
  --repo "$WORK/repo" --worktree "$WORK/repo" --task-id T-1 > "$WORK/check.log" 2>&1 || rc=$?
[[ "$rc" == 75 && ! -s "$WORK/busy.calls" ]] || fail_checkpoint "unexpected provider invocation or status $rc"
grep -q '^MACC_TASK_PRECONDITION: .*MACC_SESSION_AUTHORITY_BUSY: holder pid=123' "$WORK/check.log"
grep -q '^MACC_TASK_RESULT_EXP: Session store busy' "$WORK/check.log"
[[ "$(tail -1 "$WORK/check.log")" == 'MACC_TASK_RESULT: precondition_unmet' ]]
echo "PASS: checkpoint preflight retains original lock diagnostics without provider invocation"
