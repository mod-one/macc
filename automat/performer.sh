#!/usr/bin/env bash
set -euo pipefail

usage() {
  cat <<'EOF'
Usage:
  performer.sh --repo <path> --worktree <path> --task-id <id> --tool <tool> --registry <path> --prd <path>
               [--resume-attempt <n>] [--base-ref <ref>]

Env vars:
  PERFORMER_MAX_ITERATIONS  Max tasks to run before stopping (default: 50)
  PERFORMER_TOOL_MAX_ATTEMPTS Max attempts per task (default: 2)
  PERFORMER_SLEEP_SECONDS   Pause between tasks (default: 2)
EOF
}

repo=""
worktree=""
task_id=""
tool=""
registry=""
prd=""
# Continuation support: when the coordinator re-dispatches a task that was
# parked after reporting `error_with_changes`, it passes the attempt number and
# the base ref so the prompt can describe what was already committed instead of
# asking the tool to start over on top of its own half-finished work.
resume_attempt="${MACC_RESUME_ATTEMPT:-0}"
base_ref="${MACC_BASE_REF:-}"
performer_log_dir=""
task_log_file=""
EVENT_FILE="${COORD_EVENTS_FILE:-}"
EVENT_IPC_ADDR="${MACC_COORDINATOR_IPC_ADDR:-}"
# Path to the coordinator's well-known IPC address file.  Used for
# coordinator-restart reconnection: when IPC fails, performer re-reads
# this file and retries with the new address.
EVENT_IPC_ADDR_FILE="${MACC_COORDINATOR_IPC_ADDR_FILE:-}"
EVENT_SOURCE="${MACC_EVENT_SOURCE:-}"
EVENT_TASK_ID="${MACC_EVENT_TASK_ID:-}"
EVENT_RUN_ID="${COORDINATOR_RUN_ID:-$(date +%s%N)-$$}"
EVENT_COORDINATOR_EPOCH="${COORDINATOR_EPOCH:-0}"
if [[ ! "$EVENT_COORDINATOR_EPOCH" =~ ^[0-9]+$ ]]; then
  EVENT_COORDINATOR_EPOCH=0
fi
EVENT_CLAIM_ID="${MACC_CLAIM_ID:-}"
EVENT_SEQ=0
LAST_EVENT_ERROR=""
HEARTBEAT_PID=""
CURRENT_PHASE="dev"
LAST_ERROR_CODE=""
LAST_ERROR_ORIGIN=""
LAST_ERROR_MESSAGE=""
TERMINAL_EVENT_EMITTED="false"
TERMINAL_EVENT_REJECTED="false"
PHASE_FAILURE_REPORTED="false"

PERFORMER_MAX_ITERATIONS="${PERFORMER_MAX_ITERATIONS:-50}"
PERFORMER_TOOL_MAX_ATTEMPTS="${PERFORMER_TOOL_MAX_ATTEMPTS:-2}"
PERFORMER_SLEEP_SECONDS="${PERFORMER_SLEEP_SECONDS:-2}"
PERFORMER_SPINNER="${PERFORMER_SPINNER:-true}"

while [[ $# -gt 0 ]]; do
  case "$1" in
    --repo) repo="$2"; shift 2 ;;
    --worktree) worktree="$2"; shift 2 ;;
    --task-id) task_id="$2"; shift 2 ;;
    --tool) tool="$2"; shift 2 ;;
    --registry) registry="$2"; shift 2 ;;
    --prd) prd="$2"; shift 2 ;;
    --resume-attempt) resume_attempt="$2"; shift 2 ;;
    --base-ref) base_ref="$2"; shift 2 ;;
    -h|--help) usage; exit 0 ;;
    *) echo "Unknown arg: $1" >&2; usage; exit 1 ;;
  esac
done

if [[ -n "$EVENT_TASK_ID" && -n "$task_id" && "$EVENT_TASK_ID" != "$task_id" ]]; then
  LAST_ERROR_CODE="E901"
  LAST_ERROR_ORIGIN="performer"
  LAST_ERROR_MESSAGE="event task id mismatch"
  echo "Error: MACC_EVENT_TASK_ID mismatch. env=$EVENT_TASK_ID arg=$task_id" >&2
  exit 1
fi

if [[ -z "$EVENT_SOURCE" ]]; then
  EVENT_SOURCE="performer:${tool:-unknown}:${EVENT_RUN_ID}"
fi
if [[ -z "$EVENT_TASK_ID" ]]; then
  EVENT_TASK_ID="${task_id:-unknown}"
fi

if [[ -z "$repo" || -z "$worktree" || -z "$task_id" || -z "$tool" || -z "$registry" || -z "$prd" ]]; then
  LAST_ERROR_CODE="E901"
  LAST_ERROR_ORIGIN="performer"
  LAST_ERROR_MESSAGE="missing required args"
  echo "Error: missing required args" >&2
  usage
  exit 1
fi

if [[ ! -d "$worktree" ]]; then
  LAST_ERROR_CODE="E301"
  LAST_ERROR_ORIGIN="performer"
  LAST_ERROR_MESSAGE="worktree path does not exist"
  echo "Error: worktree path does not exist: $worktree" >&2
  exit 1
fi

if [[ ! -f "$prd" ]]; then
  LAST_ERROR_CODE="E302"
  LAST_ERROR_ORIGIN="performer"
  LAST_ERROR_MESSAGE="PRD file not found"
  echo "Error: PRD file not found: $prd" >&2
  exit 1
fi

if ! command -v jq >/dev/null 2>&1; then
  LAST_ERROR_CODE="E901"
  LAST_ERROR_ORIGIN="performer"
  LAST_ERROR_MESSAGE="jq is required"
  echo "Error: jq is required" >&2
  exit 1
fi

cd "$worktree"

evidence_helper="$(dirname "${BASH_SOURCE[0]}")/completion_evidence.sh"
if [[ ! -f "$evidence_helper" ]]; then
  evidence_helper="${worktree}/.macc/automation/completion_evidence.sh"
fi
source "$evidence_helper"
source "$(dirname "$evidence_helper")/result_protocol.sh"

tool_json="${worktree}/.macc/tool.json"
worktree_meta="${worktree}/.macc/worktree.json"

if [[ ! -f "$tool_json" ]]; then
  LAST_ERROR_CODE="E303"
  LAST_ERROR_ORIGIN="performer"
  LAST_ERROR_MESSAGE="tool.json not found"
  echo "Error: tool.json not found in worktree: $tool_json" >&2
  exit 1
fi

if [[ ! -f "$worktree_meta" ]]; then
  LAST_ERROR_CODE="E304"
  LAST_ERROR_ORIGIN="performer"
  LAST_ERROR_MESSAGE="worktree metadata not found"
  echo "Error: worktree metadata not found in worktree: $worktree_meta" >&2
  exit 1
fi

if [[ -z "$base_ref" ]]; then
  base_ref="$(jq -r '.base_branch // ""' "$worktree_meta")"
fi

expected_branch="$(jq -r '.branch // ""' "$worktree_meta")"
current_branch="$(git rev-parse --abbrev-ref HEAD 2>/dev/null || true)"
if [[ -z "$expected_branch" ]]; then
  LAST_ERROR_CODE="E305"
  LAST_ERROR_ORIGIN="performer"
  LAST_ERROR_MESSAGE="expected branch missing from worktree metadata"
  echo "Error: expected branch missing from worktree metadata: $worktree_meta" >&2
  exit 1
fi
if [[ -z "$current_branch" || "$current_branch" != "$expected_branch" ]]; then
  LAST_ERROR_CODE="E306"
  LAST_ERROR_ORIGIN="git"
  LAST_ERROR_MESSAGE="worktree branch mismatch expected=${expected_branch} actual=${current_branch:-unknown}"
  echo "Error: worktree branch mismatch. expected=$expected_branch actual=${current_branch:-unknown}" >&2
  exit 1
fi

on_exit() {
  local rc=$?
  heartbeat_stop
  if [[ "$rc" -ne 0 && "$TERMINAL_EVENT_EMITTED" != "true" && "$TERMINAL_EVENT_REJECTED" != "true" ]]; then
    must_emit_performer_event "failed" "$CURRENT_PHASE" "failed" "$(build_error_payload "$rc")" || true
    TERMINAL_EVENT_EMITTED="true"
  fi
}
trap on_exit EXIT

performer_log_dir="${worktree}/.macc/log/performer"
mkdir -p "$performer_log_dir"

task_log_path() {
  local id="$1"
  local safe
  safe="$(printf '%s' "$id" | tr '[:space:]' '-' | tr -cd '[:alnum:]_.-')"
  if [[ -z "$safe" ]]; then
    safe="task"
  fi
  echo "${performer_log_dir}/${safe}.md"
}

log_task_header_if_needed() {
  local path="$1"
  local id="$2"
  local title="$3"
  if [[ ! -f "$path" ]]; then
    cat >"$path" <<EOF
# Performer log for task ${id}

- Tool: ${tool}
- Worktree: ${worktree}
- PRD: ${prd}

EOF
  fi
}

log_task_line() {
  local msg="$1"
  if [[ -n "$task_log_file" ]]; then
    printf '%s\n' "$msg" >>"$task_log_file"
  fi
}

# log_debug_line: write to task log only when MACC_DEBUG=1 is set.
# Use this for verbose entries that add noise in normal operation:
#   - full prompt dump (### Prompt)
#   - runner invocation line (- Runner:)
#   - attempt headers (## Attempt N/M)
log_debug_line() {
  if [[ "${MACC_DEBUG:-0}" == "1" ]]; then
    log_task_line "$@"
  fi
}

ipc_addr_display() {
  local addr="${EVENT_IPC_ADDR:-}"
  if [[ -n "$addr" ]]; then
    printf '%s' "$addr"
  else
    printf '%s' "<unset>"
  fi
}

ipc_event_preview() {
  local event_line="$1"
  local preview=""
  preview="$(
    jq -r '
      "type=\(.type // "<missing>") event_id=\(.event_id // "<missing>") status=\(.status // "<missing>") phase=\(.phase // "<missing>") has_result_kind=\((((.payload.result_kind? // "") | tostring | length) > 0))"
    ' <<<"$event_line" 2>/dev/null
  )"
  if [[ -n "$preview" ]]; then
    printf '%s' "$preview"
  else
    printf '%s' 'type=<parse_failed> event_id=<unknown> status=<unknown> phase=<unknown> has_result_kind=<unknown>'
  fi
}

emit_performer_event() {
  local event_type="$1"
  local phase="${2:-}"
  local status="${3:-}"
  local payload_json="${4:-}"
  [[ -n "$EVENT_FILE" || -n "$EVENT_IPC_ADDR" ]] || return 0
  [[ -n "$EVENT_SOURCE" ]] || EVENT_SOURCE="performer:${tool}:${EVENT_RUN_ID}"
  [[ -n "$EVENT_TASK_ID" ]] || EVENT_TASK_ID="$task_id"
  local seq
  if [[ "$event_type" == heartbeat ]]; then
    # This replaceable observation has no replay cursor or shared sequence lock.
    seq="$(date +%s%N)"
  else
    # Only the parent emits replayable events. Both transports use its local
    # sequence, while SQLite assigns the durable cross-producer ingest_cursor.
    EVENT_SEQ=$((EVENT_SEQ + 1))
    seq="$EVENT_SEQ"
  fi
  if [[ -z "$payload_json" ]]; then payload_json="{}"; elif ! jq -e 'type == "object"' <<<"$payload_json" >/dev/null 2>&1; then
    payload_json="$(jq -nc --arg value "$payload_json" '{value:$value}')"
  fi
  local event_line=""
  local jq_err_file=""
  local jq_err=""
  jq_err_file="$(mktemp)"
  if ! event_line="$(jq -nc \
    --arg schema_version "1" \
    --arg event_id "${EVENT_TASK_ID}-${seq}-$$-$(date +%s%N)" \
    --arg run_id "$EVENT_RUN_ID" \
    --argjson coordinator_epoch "$EVENT_COORDINATOR_EPOCH" \
    --arg claim_id "$EVENT_CLAIM_ID" \
    --arg generation "${MACC_PERFORMER_GENERATION:-}" \
    --argjson seq "$seq" \
    --arg ts "$(date -u +"%Y-%m-%dT%H:%M:%SZ")" \
    --arg source "$EVENT_SOURCE" \
    --arg task_id "$EVENT_TASK_ID" \
    --arg type "$event_type" \
    --arg phase "$phase" \
    --arg status "$status" \
    --argjson payload "$payload_json" \
    '({
      schema_version:$schema_version,
      event_id:$event_id,
      run_id:$run_id,
      coordinator_epoch:$coordinator_epoch,
      seq:$seq,
      ts:$ts,
      source:$source,
      task_id:$task_id,
      type:$type,
      status:$status,
      payload:$payload
    }
    + (if $generation != "" then {performer_generation:$generation} else {} end)
    + (if $claim_id != "" then {claim_id:$claim_id} else {} end)
    + (if $phase    != "" then {phase:$phase}       else {} end))' 2>"$jq_err_file")"; then
    jq_err="$(tr '\n' ' ' <"$jq_err_file" | sed 's/[[:space:]]\\+/ /g')"
    rm -f "$jq_err_file"
    LAST_EVENT_ERROR="event json build failed: addr=$(ipc_addr_display) type=${event_type} status=${status} phase=${phase:-<empty>} jq_stderr=${jq_err:-<empty>}"
    return 1
  fi
  rm -f "$jq_err_file"
  if [[ -z "$event_line" ]]; then
    LAST_EVENT_ERROR="empty event json: addr=$(ipc_addr_display) type=${event_type} status=${status} phase=${phase:-<empty>}"
    return 1
  fi
  if [[ -n "$EVENT_IPC_ADDR" ]]; then
    if send_event_via_ipc "$event_line"; then return 0; elif [[ $? -eq 2 ]]; then return 2; fi
    local new_addr=""
    if [[ -r "$EVENT_IPC_ADDR_FILE" ]]; then
      new_addr="$(tr -d '[:space:]' < "$EVENT_IPC_ADDR_FILE")"
    fi
    if [[ -n "$new_addr" && "$new_addr" != "$EVENT_IPC_ADDR" ]]; then
      EVENT_IPC_ADDR="$new_addr"
      if send_event_via_ipc "$event_line"; then return 0; elif [[ $? -eq 2 ]]; then return 2; fi
    fi
  fi
  if [[ -n "$EVENT_FILE" ]]; then
    if [[ "$event_type" == heartbeat ]]; then
      local snapshot="${HEARTBEAT_FILE:?missing heartbeat destination}"
      printf '%s\n' "$event_line" >"${snapshot}.tmp" && mv -- "${snapshot}.tmp" "$snapshot"
      return $?
    fi
    # Capture both redirection and write errors for stderr and the task log.
    local write_error
    if write_error="$(printf '%s\n' "$event_line" 2>&1 >>"$EVENT_FILE")"; then
      return 0
    fi
    LAST_EVENT_ERROR="cannot append to $EVENT_FILE: $write_error"
  fi
  # A lost ACK can mean SQLite already has this event. Replay the exact
  # original line, including its event ID and assignment generation.
  if [[ -n "$EVENT_IPC_ADDR" && ( "$event_type" == phase_result || "$event_type" == failed ) ]]; then
    local dir="$repo/.macc/state/performer-outbox" pending
    mkdir -p -- "$dir" || return 1
    pending="$(mktemp "$dir/$(date +%s%N)-XXXXXXXX")" || return 1
    if printf '%s\n' "$event_line" >"$pending" && mv -- "$pending" "$pending.json"; then
      if [[ -n "$EVENT_FILE" ]]; then
        local warning="Warning: file fallback failed for type=$event_type task=$EVENT_TASK_ID: $LAST_EVENT_ERROR"
        echo "$warning" >&2
        log_task_line "- $warning" || true
      fi
      echo "Terminal performer event retained for coordinator replay: $event_type ($pending.json)" >&2
      return 0
    fi
    rm -f -- "$pending"
  fi
  return 1
}

send_event_via_ipc() {
  local event_line="$1"
  local addr_display=""
  local preview=""
  local host="${EVENT_IPC_ADDR%:*}"
  local port="${EVENT_IPC_ADDR##*:}"
  local event_id=""
  local ack_line=""
  local ack_ok=""
  local ack_event_id=""
  LAST_EVENT_ERROR=""
  addr_display="$(ipc_addr_display)"
  preview="$(ipc_event_preview "$event_line")"
  if [[ -z "$host" || -z "$port" || "$host" == "$port" ]]; then
    LAST_EVENT_ERROR="invalid ipc addr: addr=${addr_display} event_id_extracted=false preview=\"${preview}\""
    return 1
  fi
  event_id="$(jq -r '.event_id // empty' <<<"$event_line" 2>/dev/null)"
  if [[ -z "$event_id" ]]; then
    LAST_EVENT_ERROR="missing event_id: addr=${addr_display} event_id_extracted=false preview=\"${preview}\""
    return 1
  fi
  (
    exec 9<>"/dev/tcp/${host}/${port}" || exit 1
    printf '%s\n' "$event_line" >&9 || exit 1
    IFS= read -r -t 2 ack_line <&9 || exit 1
    ack_ok="$(jq -r '.ok // false' <<<"$ack_line" 2>/dev/null)" || exit 1
    ack_event_id="$(jq -r '.event_id // empty' <<<"$ack_line" 2>/dev/null)" || exit 1
    [[ "$ack_event_id" == "$event_id" ]] || exit 1
    if [[ "$ack_ok" != "true" ]]; then
      # A retained claim can legitimately outlive its coordinator epoch.
      if jq -e '.retryable == true' <<<"$ack_line" >/dev/null; then exit 1; fi
      exit 2
    fi
    exec 9>&- 9<&-
  ) >/dev/null 2>&1
  local rc=$?
  if [[ $rc -eq 0 ]]; then
    return 0
  fi
  if [[ $rc -eq 2 ]]; then
    LAST_EVENT_ERROR="coordinator rejected performer event $event_id"
    return 2
  fi
  if command -v python3 >/dev/null 2>&1; then
    local py_err=""
    py_err="$(python3 - "$host" "$port" "$event_line" 2>&1 <<'PY'
import json, socket, sys
host, port, payload = sys.argv[1], int(sys.argv[2]), sys.argv[3]
event_id = json.loads(payload).get("event_id", "")
if not event_id:
    print("missing event_id")
    raise SystemExit(1)
with socket.create_connection((host, port), timeout=2) as sock:
    sock.sendall(payload.encode("utf-8") + b"\n")
    sock.settimeout(2)
    ack = b""
    while not ack.endswith(b"\n"):
        chunk = sock.recv(4096)
        if not chunk:
            print("no ack received")
            raise SystemExit(1)
        ack += chunk
try:
    ack_payload = json.loads(ack.decode("utf-8").strip())
except Exception as exc:
    print(f"ack parse error: {exc}")
    raise SystemExit(1)
if ack_payload.get("event_id") != event_id:
    print(f"ack event_id mismatch: {ack_payload.get('event_id')} != {event_id}")
    raise SystemExit(1)
if not ack_payload.get("ok"):
    print(f"ack negative: {ack_payload}")
    raise SystemExit(1 if ack_payload.get("retryable") else 2)
PY
)"
    local py_rc=$?
    if [[ $py_rc -ne 0 ]]; then
      LAST_EVENT_ERROR="python ipc failed: addr=${addr_display} event_id_extracted=true preview=\"${preview}\" detail=${py_err//$'\n'/ }"
    fi
    return $py_rc
  fi
  LAST_EVENT_ERROR="tcp ipc failed: addr=${addr_display} event_id_extracted=true preview=\"${preview}\""
  return $rc
}

must_emit_performer_event() {
  local event_type="$1"
  local phase="${2:-}"
  local status="${3:-}"
  local payload_json="${4:-}"
  # A rejected terminal must not be reissued as a fresh failure if the
  # listener disappears before the caller or EXIT trap reports failure.
  if [[ "$TERMINAL_EVENT_REJECTED" == true ]]; then return 1; fi
  if [[ "$event_type" == phase_result && "$status" == failed ]]; then PHASE_FAILURE_REPORTED=true; fi
  if emit_performer_event "$event_type" "$phase" "$status" "$payload_json"; then
    return 0
  elif [[ $? -eq 2 && ( "$event_type" == phase_result || "$event_type" == failed ) ]]; then
    TERMINAL_EVENT_REJECTED=true
  fi
  if [[ -n "$EVENT_IPC_ADDR" || -n "$EVENT_FILE" ]]; then
    local source="${EVENT_SOURCE:-performer:${tool:-unknown}:${EVENT_RUN_ID}}"
    local detail="Error: failed to persist performer event: type=${event_type} task=${EVENT_TASK_ID:-$task_id} source=${source}"
    if [[ -n "$LAST_EVENT_ERROR" ]]; then
      detail="${detail} error=${LAST_EVENT_ERROR}"
    fi
    echo "$detail" >&2
    log_task_line "- ${detail}"
    return 1
  fi
  return 0
}

soft_emit_performer_event() {
  local event_type="$1"
  local phase="${2:-}"
  local status="${3:-}"
  local payload_json="${4:-}"
  if emit_performer_event "$event_type" "$phase" "$status" "$payload_json"; then
    return 0
  fi
  local source="${EVENT_SOURCE:-performer:${tool:-unknown}:${EVENT_RUN_ID}}"
  local detail="failed to persist non-terminal performer event: type=${event_type} task=${EVENT_TASK_ID:-$task_id} source=${source}"
  if [[ -n "$LAST_EVENT_ERROR" ]]; then
    detail="${detail} error=${LAST_EVENT_ERROR}"
  fi
  echo "Warning: ${detail}" >&2
  log_task_line "- Warning: ${detail}"
  return 0
}

set_last_error() {
  local code="$1"
  local origin="$2"
  local message="$3"
  LAST_ERROR_CODE="$code"
  LAST_ERROR_ORIGIN="$origin"
  LAST_ERROR_MESSAGE="$message"
}

build_error_payload() {
  local exit_code="$1"
  if ! command -v jq >/dev/null 2>&1; then
    printf '{"exit_code":%s}' "${exit_code:-0}"
    return 0
  fi
  jq -nc \
    --arg code "$LAST_ERROR_CODE" \
    --arg origin "$LAST_ERROR_ORIGIN" \
    --arg msg "$LAST_ERROR_MESSAGE" \
    --arg exit "$exit_code" \
    '({
      exit_code:($exit|tonumber?)
    }
    + (if $code   != "" then {error_code:$code} else {} end)
    + (if $origin != "" then {origin:$origin}   else {} end)
    + (if $msg    != "" then {message:$msg}     else {} end))'
}

heartbeat_start() {
  local runner_pid="$1" attempt="$2"
  [[ -n "$EVENT_FILE" || -n "$EVENT_IPC_ADDR" ]] || return 0
  local payload
  payload="$(jq -nc --argjson attempt "$attempt" '{attempt:$attempt}')"
  HEARTBEAT_FILE="${EVENT_FILE}.heartbeat.${runner_pid}.${attempt}.json"
  soft_emit_performer_event heartbeat "$CURRENT_PHASE" running "$payload"
  (
    while sleep 2 && kill -0 "$runner_pid" 2>/dev/null; do
      emit_performer_event heartbeat "$CURRENT_PHASE" running "$payload" || continue
    done
  ) &
  HEARTBEAT_PID=$!
}

heartbeat_stop() {
  if [[ -n "${HEARTBEAT_PID:-}" ]]; then
    kill "$HEARTBEAT_PID" >/dev/null 2>&1 || true
    wait "$HEARTBEAT_PID" >/dev/null 2>&1 || true
    HEARTBEAT_PID=""
  fi
}

spinner_enabled() {
  if [[ -n "${CI:-}" || -n "${MACC_NO_SPINNER:-}" ]]; then
    return 1
  fi
  if [[ "${PERFORMER_SPINNER}" != "true" ]]; then
    return 1
  fi
  [[ -t 2 ]]
}

spinner_start() {
  local msg="$1"
  if ! spinner_enabled; then
    return 0
  fi
  SPINNER_MSG="$msg"
  (
    local frames='|/-\'
    local i=0
    while true; do
      local ch="${frames:i%4:1}"
      printf '\r[%s] %s' "$ch" "$SPINNER_MSG" >&2
      i=$((i + 1))
      sleep 0.1
    done
  ) &
  SPINNER_PID=$!
}

spinner_stop() {
  local msg="$1"
  if [[ -n "${SPINNER_PID:-}" ]]; then
    kill "$SPINNER_PID" >/dev/null 2>&1 || true
    wait "$SPINNER_PID" >/dev/null 2>&1 || true
    SPINNER_PID=""
    if spinner_enabled; then
      printf '\r[done] %s\n' "$msg" >&2
    fi
  fi
}

tool_runner_path() {
  local runner
  runner="$(jq -r '.performer.runner // ""' "$tool_json")"
  if [[ -z "$runner" || "$runner" == "null" ]]; then
    echo ""
    return
  fi
  if [[ "$runner" = /* ]]; then
    echo "$runner"
  else
    echo "${repo}/${runner}"
  fi
}

JQ_ITEMS='
def task_items:
  if type == "array" then .
  elif type == "object" then (.tasks // .userStories // [])
  else []
  end;
task_items
'

# Read the explanation this task recorded on its previous attempt.
#
# The performer's own task log is the authoritative local record: it holds both
# the raw `MACC_TASK_RESULT_EXP:` line and the normalised `- Explanation:` line
# it writes after each attempt. Reading it here keeps the continuation prompt
# self-contained -- no dependency on coordinator state round-tripping back.
previous_result_explanation() {
  local id="$1"
  local path
  path="$(task_log_path "$id")"
  [[ -f "$path" ]] || return 0
  grep -E '^- Explanation:' "$path" | tail -n 1 | sed -E 's/^- Explanation:[[:space:]]*//'
}

# Summarise both committed and uncommitted work without changing the index.
build_prior_work_summary() {
  local base="$1" commits="" stat="" dirty=""
  if [[ -n "$base" ]] && git rev-parse --verify "$base" >/dev/null 2>&1; then
    commits="$(git log --oneline "${base}..HEAD" 2>/dev/null || true)"
    if [[ -n "$commits" ]]; then
      stat="$(git diff --stat "${base}..HEAD" 2>/dev/null | tail -n 40 || true)"
      printf 'Commits already made on this branch (not yet merged into %s):\n\n%s\n\nFiles changed:\n\n%s\n' "$base" "$commits" "$stat"
    fi
  fi
  dirty="$(git status --short -- . ':!performer.sh' ':!worktree.prd.json' 2>/dev/null || true)"
  if [[ -n "$dirty" ]]; then
    printf '\nUncommitted work retained from the previous performer (staged, unstaged and untracked files):\n\n%s\n' "$dirty"
  fi
}

build_continuation_section() {
  local task_id="$1"
  local prior_exp prior_work
  prior_exp="$(previous_result_explanation "$task_id")"
  if [[ "$prior_exp" =~ (quota|usage[[:space:]]+limit|session[[:space:]]+limit) ]]; then
    prior_exp="Previous attempt stopped due to provider quota limit (E602); retained work preserved."
  fi
  prior_work="$(build_prior_work_summary "$base_ref")"

  cat <<CONT

## CONTINUATION — this task was already started

This is attempt ${resume_attempt} of this task. A previous attempt implemented
part of it and stopped before finishing, possibly because its tool became
unavailable. You are continuing the SAME task on the SAME branch and worktree.
Prior commits, staged edits, unstaged edits and untracked files are retained.
Inspect and preserve that work even if this is a different tool or session.

Reason the previous attempt stopped:
${prior_exp:-(not recorded)}

${prior_work:-(no commits or uncommitted changes found; treat the task as unstarted only after inspecting its current files)}

Note: the base branch (${base_ref:-unknown}) may have advanced since those
commits were made, so files you touched may look different from what you left.

How to proceed:
1) FIRST assess the current state: inspect git status, git diff, git diff --cached,
   untracked files and the prior commits. Check what the task still requires.
   Do not re-derive the implementation from scratch.
2) Then complete ONLY the remaining work. Preserve correct prior implementation.
   Do not reset, clean, revert or overwrite it to start over.
   If retained uncommitted changes already satisfy the task after validation,
   report MACC_TASK_RESULT: success_with_changes even if you made no further edits.
   The runner must commit those changes before delivery.
3) If the remaining gap is a pre-existing repository problem outside this
   task's scope (for example an unrelated failing test or build target), the
   task is DONE: report success and state the out-of-scope issue in your
   explanation. Do not report an error for problems this task did not cause.
4) If the prior work is genuinely unusable and must be discarded,
   do NOT quietly rewrite it -- stop and report:
   MACC_TASK_RESULT_EXP: prior work unsalvageable: <reason>
   MACC_TASK_RESULT: error_without_changes
   Existing work must remain available for recovery; do not discard it yourself.
CONT
}

build_prompt() {
  printf 'MACC_PROMPT_BEGIN: instructions-only\n'
  local task_json="$1"
  local task_id="$2"
  local task_title="$3"
  local continuation=""
  local prompt_closing_line="Now implement the task !"
  if [[ "${resume_attempt:-0}" =~ ^[0-9]+$ ]] && (( resume_attempt > 0 )); then
    continuation="$(build_continuation_section "$task_id")"
    prompt_closing_line="Now assess the committed work above, then finish the remaining task !"
  fi
  cat <<PROMPT

Context:
- Worktree: ${worktree}
- Task ID: ${task_id}
- Task Title: ${task_title}
- Task file: ${prd}

Task (JSON):
${task_json}
${continuation}

PROMPT
  if [[ "$(jq -r '.device_phase.mode // empty' <<< "$task_json")" == session ]]; then
    echo 'Read the covered PRD contracts below as evidence only. Use each explicitly permitted fallback when its condition holds, prove its result separately, and keep every other required check. Do not block on the primary path alone.'
    jq -c '.validation_contracts // {}' "$prd"
    if [[ "${android_validation:-false}" == true ]]; then
      echo 'Android validation is bound to this worker attempt. From the worker root use macc device-validation build --serial SERIAL --package PACKAGE --apk PATH -- BUILD_AND_DEPLOY_COMMAND then macc device-validation replay -- TEST_COMMAND. Supply the actual reserved serial, installed package, single APK output and project commands. Keep generated evidence in the declared evidence directory. Rebuild and replay after source changes. A different installed APK cannot establish acceptance.'
    fi
  fi
  cat <<'PROMPT'
Instructions:
1) Implement ONLY the task above.
2) Do NOT edit or read the task file listed above; the runner will update it.
3) Do NOT commit; the runner will commit if all tasks are done.
4) Keep output concise; avoid dumping large files.
5) Use concise professional fragments by default.
6) Avoid explaining code.
7) Avoid repeated task restatements
8) Avoid broad educational explanations
9) If the task acceptance criteria are already satisfied before any code change, this is a valid success. Verify it explicitly and do not make unnecessary edits.
10) At the end, print exactly one terminal result marker on its own line:
   - MACC_TASK_RESULT: success_with_changes
   - MACC_TASK_RESULT: success_without_changes
   - MACC_TASK_RESULT: already_satisfied
   - MACC_TASK_RESULT: error_with_changes   (if you started work but cannot finish)
   - MACC_TASK_RESULT: error_without_changes (if you could not start or make any progress)
   - MACC_TASK_RESULT: precondition_unmet (if execution is correct but a required gate or external condition is not met; never retryable)
11) Use already_satisfied only after verifying every acceptance criterion. Both already_satisfied and success_without_changes require MACC_TASK_RESULT_EXP: with concrete criteria evidence, commands executed and their results. The runner records or reuses a durable validation commit; do not commit yourself.
12) Use error_with_changes or error_without_changes ONLY when THIS task could not be completed because execution malfunctioned (sandbox failures, environment issues, permission errors, etc.). Use precondition_unmet instead when stopping is the task's correct specified behavior. All three require a brief "MACC_TASK_RESULT_EXP:" line.
    With precondition_unmet, ALSO print one "MACC_TASK_PRECONDITION: <condition>" line per unsatisfied precondition, each on its own line, before the result marker. Name the concrete condition (the dependency verdict, approval, decision, data, or environment that is missing), not a generic summary. These lines are shown to the operator as the reason the task cannot be implemented yet.
13) Pre-existing repository problems that this task did not cause and is not scoped to fix are NOT a reason to report an error. If a repo-wide check (test suite, build, lint) fails only in areas unrelated to this task, and this task's own work is complete and verified, report success and note the unrelated failures in your explanation. Judge this task by its own acceptance criteria, not by the health of the whole repository.
14) If you finish successfully but forget the marker, the runner will infer the result from repository state; still print the marker explicitly.
15) If the task JSON contains `gate` (kind `verdict` or no kind), also print exactly one `MACC_TASK_GATE_VERDICT: accepted|rejected|pending` line. A successful task execution does not imply an accepted gate verdict. Never produce, simulate, or claim a human approval: approvals are recorded only by people through `macc coordinator approve`, and a verdict you print is ignored for `human_approval` gates. If your task needs an approval that has not been recorded, that is `precondition_unmet`, not something to decide yourself.

PROMPT
  if [[ -n "${MACC_DECISION_CONTEXT_FILE:-}" ]]; then
    "${MACC_DECISION_CLI:-macc}" --cwd "$MACC_DECISION_ROOT" decisions context --render | jq -er '.rendered' || return 1
  fi
  printf '\n%s\nMACC_PROMPT_END: instructions-only\n' "$prompt_closing_line"
}

# True when the task JSON declares `gate.kind: human_approval`.
is_human_approval_gate() {
  local task_json="$1"
  [[ "$(printf '%s' "$task_json" | jq -r '.gate.kind // empty' 2>/dev/null)" == "human_approval" ]]
}

extract_task_result_marker() {
  local output_file="$1"
  local raw=""
  raw="$(terminal_result_lines "$output_file" | grep -E '^MACC_TASK_RESULT:' | tail -n 1 | sed -E 's/^.*MACC_TASK_RESULT:[[:space:]]*//')"
  raw="$(printf '%s' "$raw" | tr '[:upper:]' '[:lower:]' | tr '-' '_' | tr -d '\r' | xargs)"
  case "$raw" in
    success_with_changes) printf '%s' "success_with_changes" ;;
    success_without_changes) printf '%s' "success_without_changes" ;;
    already_satisfied|already_done|noop_success) printf '%s' "already_satisfied" ;;
    error_with_changes) printf '%s' "error_with_changes" ;;
    error_without_changes|error|failed) printf '%s' "error_without_changes" ;;
    precondition_unmet|blocked) printf '%s' "precondition_unmet" ;;
    *) printf '%s' "" ;;
  esac
}

extract_task_result_exp() {
  local output_file="$1"
  local raw=""
  # Anchored at line start: tools that echo the prompt reproduce
  # `…a brief "MACC_TASK_RESULT_EXP:" line.` mid-sentence; when the tool then
  # omits its own explanation, an unanchored match would report `" line.` as
  # the explanation instead of the explicit missing-explanation placeholder.
  raw="$(terminal_result_lines "$output_file" | grep -E '^MACC_TASK_RESULT_EXP:' | tail -n 1 | sed -E 's/^[[:space:]]*MACC_TASK_RESULT_EXP:[[:space:]]*//')"
  printf '%s' "$raw" | tr -d '\r' | sed -E 's/^[[:space:]]+|[[:space:]]+$//g'
}

extract_task_gate_verdict() {
  local output_file="$1"
  local raw=""
  raw="$(terminal_result_lines "$output_file" | grep -E '^MACC_TASK_GATE_VERDICT:' | tail -n 1 | sed -E 's/^.*MACC_TASK_GATE_VERDICT:[[:space:]]*//')"
  raw="$(printf '%s' "$raw" | tr '[:upper:]' '[:lower:]' | tr '-' '_' | tr -d '\r' | xargs)"
  case "$raw" in
    accepted|rejected|pending) printf '%s' "$raw" ;;
    not_accepted) printf '%s' "rejected" ;;
    *) printf '%s' "" ;;
  esac
}

# One entry per `MACC_TASK_PRECONDITION:` line, in emission order, blank and
# duplicate lines dropped. Printed newline-separated so callers can iterate.
extract_task_preconditions() {
  local output_file="$1"
  # Anchored at line start: some tools (codex) echo the prompt into their
  # output, and the prompt itself contains `"MACC_TASK_PRECONDITION: <condition>"`
  # mid-sentence. An unanchored match turned that instruction into a bogus
  # first "condition" shown to the operator. A placeholder value (`<…>`) is
  # rejected for the same reason.
  terminal_result_lines "$output_file" | grep -E '^MACC_TASK_PRECONDITION:' \
    | sed -E 's/^[[:space:]]*MACC_TASK_PRECONDITION:[[:space:]]*//' \
    | tr -d '\r' \
    | sed -E 's/^[[:space:]]+|[[:space:]]+$//g' \
    | grep -vE '^<' \
    | awk 'NF && !seen[$0]++'
}

# The same list as a JSON array (`[]` when none), for the phase_result payload.
task_preconditions_json() {
  local output_file="$1"
  extract_task_preconditions "$output_file" | jq -R . | jq -sc .
}

# A terminal `error_*` result without an explanation leaves the coordinator --
# and the operator, and any later continuation attempt -- with no record of why
# the tool stopped. The prompt requires `MACC_TASK_RESULT_EXP:`; when the tool
# omits it anyway, substitute an explicit placeholder rather than propagating an
# empty string, so the gap is visible instead of silent.
resolve_task_result_exp() {
  local output_file="$1"
  local result_kind="$2"
  local exp=""
  exp="$(extract_task_result_exp "$output_file")"
  if [[ -z "$exp" && "$result_kind" == error_runner_exit ]]; then
    exp="$(sed -n 's/^Error:[[:space:]]*//p' "$output_file" | tail -1)"
  fi
  if [[ -z "$exp" && ( "$result_kind" == error_* || "$result_kind" == "precondition_unmet" ) ]]; then
    # A terminal error with no explanation is not accepted as-is: the tool's
    # own account is the only record of why it stopped, and the continuation
    # prompt for the next attempt is built from it. Substitute an explicit
    # statement of the omission so the failure is never unexplained, and make
    # the contract breach visible in the log and on stderr.
    exp="(no explanation provided: the tool reported ${result_kind} without the required MACC_TASK_RESULT_EXP line)"
    echo "Warning: ${result_kind} reported without MACC_TASK_RESULT_EXP" >&2
    log_task_line "- Warning: ${result_kind} reported without MACC_TASK_RESULT_EXP"
  fi
  printf '%s' "$exp"
}

# Reject a terminal result whose contract is incomplete.
#
# `error_*` markers must carry MACC_TASK_RESULT_EXP. The check is deliberately
# non-fatal: refusing to emit the terminal event at all would leave the
# coordinator with no record of the task's outcome, which is strictly worse
# than an error with a stated-missing explanation (see the fatal-on-rejection
# note on the "done" path below). Returns 1 so callers can log the breach.
validate_terminal_result_contract() {
  local output_file="$1"
  local result_kind="$2"
  [[ "$result_kind" == error_* || "$result_kind" == "precondition_unmet" ]] || return 0
  local raw
  raw="$(extract_task_result_exp "$output_file")"
  [[ -n "$raw" ]]
}

has_committable_changes() {
  if git status --porcelain | awk 'NF' | grep -q .; then
    if git status --porcelain | grep -vE '^[ MARCUD?!]{1,2} (performer\\.sh|worktree\\.prd\\.json)$' | awk 'NF' | grep -q .; then
      return 0
    fi
  fi
  return 1
}

detect_success_result_kind() {
  extract_task_result_marker "$1"
}


# Adapter-normalized provider records only; never scan command/source transcripts.
classify_provider_failure() {
  local inspection
  inspection="$(runner_output_inspection "$1" "${2:-1}")" || { set_last_error E103 output_protocol "Native runner-output inspection failed";return;}
  PROVIDER_OUTPUT="$(jq -r '.provider_output' <<<"$inspection")"
  local code
  code="$(jq -r '.error.error_code // empty' <<<"$inspection")"
  if [[ -n "$code" ]]; then
    set_last_error "$code" provider "$(jq -r '.error.raw_message' <<<"$inspection")"
  fi
}


run_tool() {
  local prompt_file="$1"
  local attempt="$2"
  local max_attempts="$3"
  local output_capture
  local script
  if [[ -n "${MACC_DECISION_CONTEXT_FILE:-}" ]]; then
    "${MACC_DECISION_CLI:-macc}" --cwd "$MACC_DECISION_ROOT" decisions receipt --prompt-file "$prompt_file" > /dev/null || return 1
  fi
  script="$(tool_runner_path)"
  if [[ -z "$script" || ! -x "$script" ]]; then
    set_last_error "E102" "performer" "tool runner not found or not executable"
    echo "Error: tool performer not found or not executable: ${script}" >&2
    return 1
  fi
  output_capture="$(mktemp)"

  log_debug_line "## Attempt ${attempt}/${max_attempts}"
  log_debug_line ""
  log_debug_line "- Runner: \`${script}\`"
  log_debug_line "- Started: $(date -u +"%Y-%m-%dT%H:%M:%SZ")"
  log_debug_line ""
  set +e
  soft_emit_performer_event "progress" "$CURRENT_PHASE" "running" "$(jq -nc --arg attempt "$attempt" --arg max "$max_attempts" '{attempt:($attempt|tonumber?), max_attempts:($max|tonumber?)}')"
  spinner_start "Running ${tool} (attempt ${attempt}/${max_attempts})"

  # Run the tool runner in background so we can capture its PID and let the
  # heartbeat loop verify liveness.  Output is written to the capture file
  # and appended to the task log after the runner exits.
  local session_args=()
  if [[ -n "$performer_session_id" ]]; then
    session_args=("--session-id" "$performer_session_id")
  fi
  MACC_PREFLIGHT_EXIT=75 MACC_PERFORMER_PROTOCOL_ONLY=1 MACC_SESSION_PHASE="${CURRENT_PHASE:-dev}" MACC_SESSION_ROLE=performer "$script" \
    --prompt-file "$prompt_file" \
    --tool-json "$tool_json" \
    --repo "$repo" \
    --worktree "$worktree" \
    --task-id "$task_id" \
    --attempt "$attempt" \
    --max-attempts "$max_attempts" \
    "${session_args[@]}" >"$output_capture" 2>&1 &
  local runner_pid=$!

  # Restart heartbeat with runner PID tracking — stops emitting if the
  # runner exits unexpectedly, so stale-heartbeat detection works.
  heartbeat_start "$runner_pid" "$attempt"

  wait "$runner_pid"
  local status=$?
  heartbeat_stop

  # Append captured output to the task log (replaces the previous tee pipe).
  cat "$output_capture" >>"$task_log_file" 2>/dev/null

  spinner_stop "Runner finished (${tool})"
  set -e

  # A preflight refusal cannot authorize a successful result. Preserve the
  # runner's terminal fields without asking an unstarted model for an ACK.
  local preflight=false
  if [[ "$status" == 75 && "$(tail -n 1 "$output_capture")" == "MACC_TASK_RESULT: precondition_unmet" ]]; then
    preflight=true
  fi
  if [[ -n "${MACC_DECISION_CONTEXT_FILE:-}" && "$status" -eq 0 ]]; then
    local decision_check
    if ! decision_check="$("${MACC_DECISION_CLI:-macc}" --cwd "$MACC_DECISION_ROOT" decisions complete --output-file "$output_capture" 2>&1)"; then
      printf '\nMACC_TASK_PRECONDITION: %s\nMACC_TASK_RESULT_EXP: Decision context verification did not pass: %s\nMACC_TASK_RESULT: precondition_unmet\n' "$decision_check" "$decision_check" >> "$output_capture"
      printf '%s\n' "$decision_check" >> "$task_log_file"
    fi
  fi

  # The runner may lose its lease after the provider already printed a result.
  # Only a trailing runner diagnostic on a failed invocation supersedes it.
  local runner_code="" runner_detail=""
  if (( status != 0 )); then
    local trailer
    trailer="$(tail -n 2 "$output_capture")"
    case "$trailer" in
      "MACC_RUNNER_ERROR: E901"$'\n'"MACC_TASK_RESULT_EXP: "*|"MACC_RUNNER_ERROR: E103"$'\n'"MACC_TASK_RESULT_EXP: "*)
        runner_code="${trailer%%$'\n'*}"
        runner_code="${runner_code#MACC_RUNNER_ERROR: }"
        runner_detail="${trailer#*$'\n'MACC_TASK_RESULT_EXP: }"
        ;;
    esac
  fi
  # A structured terminal precondition remains authoritative even when the
  # adapter propagates a non-zero exit. Never turn it into a quota/retry error.
  if [[ "$status" -eq 0 ]] || [[ -z "$runner_code" && "$(extract_task_result_marker "$output_capture")" == "precondition_unmet" ]]; then
    local result_kind=""
    local changed="false"
    result_kind="$(detect_success_result_kind "$output_capture")"
    if [[ -z "$result_kind" ]]; then
      set_last_error E103 output_protocol "Missing explicit MACC_TASK_RESULT; exit status and Git changes cannot prove delivery. Inspect raw transcript: $task_log_file"
      # Protocol failure is runner evidence, never a fabricated performer report.
      must_emit_performer_event "phase_result" "$CURRENT_PHASE" "failed" "$(jq -nc --arg code "$LAST_ERROR_CODE" --arg message "$LAST_ERROR_MESSAGE" --argjson exit_status "$status" '{error_code:$code,origin:"output_protocol",message:$message,result_exp:$message,exit_status:$exit_status}')"
      log_task_line "- Output protocol failure (E103): $LAST_ERROR_MESSAGE; raw transcript retained in $task_log_file"
      rm -f "$output_capture"
      return 1
    fi
    if [[ "${android_validation:-false}" == true && ( "$result_kind" == success_* || "$result_kind" == already_satisfied ) ]]; then
      local verification device_cli="${MACC_PROTOCOL_CLI:-${MACC_SESSION_SERVICE_BIN:-macc}}"
      if ! verification="$("$device_cli" device-validation verify 2>&1)"; then
        verification="${verification//$'\n'/ }"
        result_kind=error_with_changes
        set_last_error E902 device_validation "$verification"
      fi
      log_task_line "- Android verification: $verification"
    fi
    if [[ "$result_kind" == error_* || "$result_kind" == "precondition_unmet" ]]; then
      # The tool emitted an explicit error or precondition result marker
      # This is a failure or an intentional terminal block, not a successful
      # completion. Preserve the failed outcome.
      if [[ "$preflight" == true ]]; then
        set_last_error E903 checkpoint_preflight "Native checkpoint preflight failed"
      elif [[ "$result_kind" == "precondition_unmet" ]]; then
        set_last_error "E903" "precondition" "task precondition is not met"
      elif [[ -z "$LAST_ERROR_CODE" ]]; then
        set_last_error "E101" "runner" "tool reported ${result_kind}"
      fi
      local result_exp=""
      if [[ "${LAST_ERROR_ORIGIN:-}" == device_validation ]]; then
        result_exp="$LAST_ERROR_MESSAGE"
      else
        result_exp="$(resolve_task_result_exp "$output_capture" "$result_kind")"
      fi
      # The list of unsatisfied preconditions travels as a structured array so
      # every client can show "cannot be implemented because: …" verbatim.
      local unmet_json="[]"
      if [[ "$result_kind" == "precondition_unmet" ]]; then
        unmet_json="$(task_preconditions_json "$output_capture")"
        if [[ "$unmet_json" == "[]" ]]; then
          echo "Warning: precondition_unmet reported without any MACC_TASK_PRECONDITION line; only the summary explanation will be shown" >&2
          log_task_line "- Warning: precondition_unmet reported without MACC_TASK_PRECONDITION lines"
        fi
      fi
      must_emit_performer_event "phase_result" "$CURRENT_PHASE" "failed" "$(jq -nc \
        --arg attempt "$attempt" \
        --arg result_kind "$result_kind" \
        --arg exit_status "$status" \
        --arg code "$LAST_ERROR_CODE" \
        --arg origin "$LAST_ERROR_ORIGIN" \
        --arg message "$LAST_ERROR_MESSAGE" \
        --arg result_exp "$result_exp" \
        --argjson unmet "$unmet_json" \
        '({
          attempt:($attempt|tonumber?),
          result_kind:$result_kind,
          exit_status:($exit_status|tonumber)
        }
        + (if $code       != "" then {error_code:$code}       else {} end)
        + (if $origin     != "" then {origin:$origin}         else {} end)
        + (if $message    != "" then {message:$message}       else {} end)
        + (if $result_exp != "" then {result_exp:$result_exp} else {} end)
        + (if ($unmet|length) > 0 then {unmet_preconditions:$unmet} else {} end))')"
      log_task_line "- Result kind: ${result_kind}"
      if [[ -n "$result_exp" ]]; then
        log_task_line "- Explanation: ${result_exp}"
      fi
      if [[ "$unmet_json" != "[]" ]]; then
        while IFS= read -r unmet_item; do
          [[ -n "$unmet_item" ]] && log_task_line "- Unmet precondition: ${unmet_item}"
        done < <(extract_task_preconditions "$output_capture")
      fi
      log_task_line ""
      log_task_line "- Exit status: ${status} (failed due to ${result_kind})"
      log_task_line ""
      rm -f "$output_capture"
      return 1
    fi
    if [[ "$result_kind" == "success_with_changes" ]]; then
      changed="true"
    fi
    local result_exp=""
    result_exp="$(resolve_task_result_exp "$output_capture" "$result_kind")"
    COMPLETION_COMMIT_SHA=""
    COMPLETION_EVIDENCE_CREATED="false"
    local gate_verdict=""
    gate_verdict="$(extract_task_gate_verdict "$output_capture")"
    local reported_result_kind="$result_kind"
    if [[ "$result_kind" == "already_satisfied" || "$result_kind" == "success_without_changes" ]]; then
      if ! record_completion_evidence "$task_id" "$next_title" "$result_kind" "$result_exp" "$next_task_json" false "$gate_verdict"; then
        echo "Error: $LAST_ERROR_MESSAGE" >&2
        log_task_line "- Completion evidence refused: $LAST_ERROR_MESSAGE"
        rm -f "$output_capture"
        return 1
      fi
      # A validation commit is real unpublished Git work. It must traverse the
      # existing merge lane rather than the no-change fast path to merged.
      if [[ "$COMPLETION_EVIDENCE_CREATED" == "true" ]]; then
        result_kind="success_with_changes"
        changed="true"
      fi
    fi
    if ! validate_terminal_result_contract "$output_capture" "$result_kind"; then
      soft_emit_performer_event "contract_violation" "$CURRENT_PHASE" "warning" "$(jq -nc \
        --arg kind "$result_kind" \
        '{violation:"missing_result_explanation", result_kind:$kind}')" || true
    fi
    # Build the payload additively: optional string fields are merged in only
    # when non-empty. Do NOT use `field:($x|select(length>0))` inside the object
    # literal — jq's `select` yields `empty` for an empty string, and a field
    # whose value is `empty` collapses the ENTIRE object to no output. That is
    # what silently produced a `{}` payload (missing result_kind) and caused the
    # coordinator to reject successful terminal events.
    # Fatal on rejection: `run_tool` is invoked as the condition of an `if`
    # statement by its caller (`if run_tool ...; then`), which means `set -e`
    # is suspended for this entire function body -- a non-zero return from
    # must_emit_performer_event here would NOT abort the script on its own,
    # and `run_tool` would still `return "$status"` (the tool's own exit code,
    # unrelated to whether the terminal event was accepted). This previously
    # let the performer report success and exit 0 even though the
    # coordinator had rejected the only record of that success. An explicit
    # `exit 1` is required to terminate the script regardless of call context.
    if ! must_emit_performer_event "phase_result" "$CURRENT_PHASE" "done" "$(jq -nc \
      --arg attempt "$attempt" \
      --arg result_kind "$result_kind" \
      --argjson changed "$changed" \
      --arg result_exp "$result_exp" \
      --arg gate_verdict "$gate_verdict" \
      --arg completion_commit_sha "$COMPLETION_COMMIT_SHA" \
      --arg reported_result_kind "$reported_result_kind" \
      '({
        attempt:($attempt|tonumber?),
        changed:$changed,
        message:(if $result_kind == "already_satisfied" then "Task already satisfied; verified with no code changes required."
                 elif $result_kind == "success_without_changes" then "Task completed successfully with no repository changes."
                 elif $result_kind == "error_with_changes" then "Tool execution failed with repository changes."
                 elif $result_kind == "error_without_changes" then "Tool execution failed with no repository changes."
                 else "Task completed successfully with repository changes."
                 end)
      }
      + (if $result_kind != "" then {result_kind:$result_kind} else {} end)
      + (if $result_exp  != "" then {result_exp:$result_exp}  else {} end)
      + (if $gate_verdict != "" then {gate_verdict:$gate_verdict} else {} end)
      + (if $completion_commit_sha != "" then {completion_commit_sha:$completion_commit_sha,reported_result_kind:$reported_result_kind} else {} end))')"; then
      echo "Error: failed to persist terminal phase_result event (status=done); receipt required to complete the task" >&2
      log_task_line "- Exit status: ${status}"
      exit 1
    fi
    log_task_line "- Result kind: ${result_kind}"
    if [[ -n "$result_exp" ]]; then
      log_task_line "- Explanation: ${result_exp}"
    fi
    if [[ -n "$gate_verdict" ]]; then
      log_task_line "- Gate verdict: ${gate_verdict}"
    fi
  else
    # RL-PERFORMER-009: classify rate-limit signals before falling back to E101.
    PROVIDER_OUTPUT=""
    classify_provider_failure "$output_capture" "$status"
    if [[ -z "$LAST_ERROR_CODE" || "$LAST_ERROR_CODE" == "E101" ]]; then
      set_last_error "E101" "runner" "runner exited non-zero"
    fi
    if [[ -z "$runner_code" ]]; then
      runner_code="$(sed -n 's/^MACC_RUNNER_ERROR: \(E[0-9][0-9][0-9]\)$/\1/p' "$output_capture" | tail -1)"
    fi
    if [[ "$runner_code" == E103 || "$runner_code" == E901 ]]; then
      set_last_error "$runner_code" "runner" "${runner_detail:-checkpoint/output finalization failed; retained work requires inspection}"
    fi
    local result_exp=""
    if [[ "$LAST_ERROR_ORIGIN" == provider && ( "$LAST_ERROR_CODE" == E201 || "$LAST_ERROR_CODE" == E203 ) ]]; then
      result_exp="$LAST_ERROR_MESSAGE"
    elif [[ "$LAST_ERROR_CODE" == E602 ]]; then
      result_exp="provider quota exhausted (E602); retained work preserved"
    elif [[ "$LAST_ERROR_CODE" == E601 ]]; then
      result_exp="provider rate limited (E601); retry later"
    else
      result_exp="$(resolve_task_result_exp "$output_capture" "error_runner_exit")"
    fi
    # A retry is progress, never a terminal phase failure. Once a terminal
    # failure is published, the coordinator may stop this process immediately.
    local failure_event=phase_result failure_status=failed
    if (( attempt < max_attempts )) && [[ "$LAST_ERROR_CODE" == E101 ]]; then
      failure_event=progress
      failure_status=running
    fi
    must_emit_performer_event "$failure_event" "$CURRENT_PHASE" "$failure_status" "$(jq -nc \
      --arg attempt "$attempt" \
      --arg status "$status" \
      --arg code "$LAST_ERROR_CODE" \
      --arg origin "$LAST_ERROR_ORIGIN" \
      --arg message "$LAST_ERROR_MESSAGE" \
      --arg result_exp "$result_exp" \
      --arg provider_output "$PROVIDER_OUTPUT" \
      '({
        provider_output:$provider_output,
        attempt:($attempt|tonumber?),
        exit_status:($status|tonumber?)
      }
      + (if $code       != "" then {error_code:$code}       else {} end)
      + (if $origin     != "" then {origin:$origin}         else {} end)
      + (if $message    != "" then {message:$message}       else {} end)
      + (if $result_exp != "" then {result_exp:$result_exp} else {} end))')"
  fi
  log_task_line ""
  log_task_line "- Exit status: ${status}"
  log_task_line ""
  rm -f "$output_capture"

  # Refresh session ID from tool-sessions.json so subsequent iterations and
  # attempts reuse the session established by the tool runner.
  if [[ "$performer_session_enabled" == "true" ]]; then
    local new_sid
    new_sid="$(performer_read_session_id)"
    if [[ -n "$new_sid" && "$new_sid" != "$performer_session_id" ]]; then
      performer_session_id="$new_sid"
      log_task_line "- Session ID updated: ${performer_session_id}"
    elif [[ -z "$performer_session_id" && -n "$new_sid" ]]; then
      performer_session_id="$new_sid"
      log_task_line "- Session ID acquired: ${performer_session_id}"
    fi
  fi

  return "$status"
}

get_active_model() {
  local m=""
  if [[ -f "$tool_json" ]]; then
    if [[ -n "${MACC_MODEL_TIER:-}" && "${MACC_MODEL_ROUTING_MODE:-auto}" == "auto" ]]; then
      m="$(jq -r --arg t "$MACC_MODEL_TIER" '.model_tiers[$t].model // empty' "$tool_json" 2>/dev/null || true)"
    fi
    if [[ -z "$m" ]]; then
      m="$(jq -r '.model // empty' "$tool_json" 2>/dev/null || true)"
    fi
    if [[ -z "$m" ]]; then
      m="$(jq -r '.defaults.model // empty' "$tool_json" 2>/dev/null || true)"
    fi
  fi
  echo "$m"
}

get_active_effort() {
  local e=""
  if [[ -f "$tool_json" ]]; then
    if [[ -n "${MACC_MODEL_TIER:-}" && "${MACC_MODEL_ROUTING_MODE:-auto}" == "auto" ]]; then
      e="$(jq -r --arg t "$MACC_MODEL_TIER" '.model_tiers[$t].effort // empty' "$tool_json" 2>/dev/null || true)"
    fi
    if [[ -z "$e" ]]; then
      e="$(jq -r '.effort // empty' "$tool_json" 2>/dev/null || true)"
    fi
    if [[ -z "$e" ]]; then
      e="$(jq -r '.defaults.effort // empty' "$tool_json" 2>/dev/null || true)"
    fi
  fi
  echo "$e"
}

commit_changes() {
  local last_id="$1"
  local last_title="$2"

  local git_add_output=""
  local git_commit_output=""
  local stage_cli="${MACC_PROTOCOL_CLI:-${MACC_DECISION_CLI:-${MACC_SESSION_SERVICE_BIN:-macc}}}"
  if ! git_add_output="$("$stage_cli" --cwd "$PWD" worktree stage-task-changes 2>&1)"; then
    set_last_error "E202" "git" "Task staging failed: ${git_add_output:0:240}"
    return 1
  fi
  if git diff --cached --quiet; then
    echo "No task changes to commit."
    return 0
  fi
  # --- MACC commit message convention (see core/src/commit_message.rs) ---
  # Subject: <type>: <task_id>[ - <title>]
  # Trailers: [macc:task <id>] [macc:phase <phase>]
  local subject="feat: ${last_id}"
  if [[ -n "$last_title" ]]; then
    subject="feat: ${last_id} - ${last_title}"
  fi
  local trailer="[macc:task ${last_id}]"
  if [[ -n "$CURRENT_PHASE" ]]; then
    trailer="${trailer}
[macc:phase ${CURRENT_PHASE}]"
  fi
  if [[ -n "$tool" ]]; then
    trailer="${trailer}
[macc:tool ${tool}]"
  fi
  local model
  model="$(get_active_model)"
  if [[ -n "$model" ]]; then
    trailer="${trailer}
[macc:model ${model}]"
  fi
  local effort
  effort="$(get_active_effort)"
  if [[ -n "$effort" ]]; then
    trailer="${trailer}
[macc:effort ${effort}]"
  fi
  if [[ -z "$task_duration_seconds" && -n "$task_start_seconds" ]]; then
    local now_sec
    now_sec="$(date +%s)"
    task_duration_seconds=$(( now_sec - task_start_seconds ))
  fi
  if [[ -n "$task_duration_seconds" ]]; then
    trailer="${trailer}
[macc:duration ${task_duration_seconds}s]"
  fi
  if ! git_commit_output="$(git commit -m "$subject" -m "" -m "$trailer" 2>&1)"; then
    git_commit_output="${git_commit_output//$'\n'/ }"
    set_last_error "E201" "git" "git commit failed: ${git_commit_output:0:240}"
    return 1
  fi
  printf '%s\n' "$git_commit_output"
  local sha
  sha="$(git rev-parse HEAD 2>/dev/null || true)"
  local msg="${subject}"
  soft_emit_performer_event "commit_created" "$CURRENT_PHASE" "done" "$(jq -nc --arg sha "$sha" --arg message "$msg" '{sha:$sha, message:$message}')"
  echo "Committed changes: $subject"
}

# ---------------------------------------------------------------------------
# Session tracking — the coordinator performer reads and passes session IDs
# to the tool runner, just like the tool runner itself manages sessions for
# the underlying tool.
# ---------------------------------------------------------------------------
performer_session_id=""
performer_session_state_file="${repo}/.macc/state/tool-sessions.json"
performer_session_enabled="$(jq -r '.performer.session.enabled // false' "$tool_json")"
performer_session_scope="$(jq -r '.performer.session.scope // "worktree"' "$tool_json")"
performer_session_id_strategy="$(jq -r '.performer.session.id_strategy // "discovered"' "$tool_json")"

performer_session_key() {
  if [[ "$performer_session_scope" == "project" ]]; then
    echo "project"
  else
    echo "$worktree"
  fi
}

# Read an available session ID from tool-sessions.json for this tool from the UUID pool.
performer_read_session_id() {
  [[ -f "$performer_session_state_file" ]] || { echo ""; return 0; }
  local sids
  sids="$(jq -r --arg tool "$tool" '
    (.tools[$tool].sessions // {}) | to_entries[] |
    select(
      (.value | type) == "object" and
      (.value.session_id == null) and
      ((.value.status // "available") != "active")
    ) |
    .key
  ' "$performer_session_state_file" 2>/dev/null)"
  local sid
  while IFS= read -r sid; do
    [[ -n "$sid" ]] && { echo "$sid"; return 0; }
  done <<< "$sids"

  # Also check sessions marked active whose owner PID has died
  sids="$(jq -r --arg tool "$tool" '
    (.tools[$tool].sessions // {}) | to_entries[] |
    select(
      (.value | type) == "object" and
      (.value.session_id == null) and
      ((.value.status // "available") == "active")
    ) |
    .key + "\t" + ((.value.owner_pid // "")|tostring)
  ' "$performer_session_state_file" 2>/dev/null)"
  local line entry_sid entry_pid
  while IFS= read -r line; do
    [[ -z "$line" ]] && continue
    entry_sid="${line%%$'\t'*}"
    entry_pid="${line#*$'\t'}"
    if [[ -n "$entry_pid" && "$entry_pid" =~ ^[0-9]+$ ]]; then
      if ! kill -0 "$entry_pid" 2>/dev/null; then
        echo "$entry_sid"
        return 0
      fi
    fi
  done <<< "$sids"

  echo ""
}

# Initialise performer_session_id from tool-sessions.json.
if [[ "$performer_session_enabled" == "true" ]]; then
  performer_session_id="$(performer_read_session_id)"
  if [[ -n "$performer_session_id" ]]; then
    echo "Performer: reusing session ${performer_session_id}" >&2
  fi
fi

task_start_seconds=""
task_duration_seconds=""
task_log_file="$(task_log_path "$task_id")"
log_task_header_if_needed "$task_log_file" "$task_id" "$task_id"
log_task_line "## Performer session"
log_task_line ""
log_task_line "- Task ID: ${task_id}"
log_task_line "- Coordinator IPC address: $(ipc_addr_display)"
log_task_line "- Started: $(date -u +"%Y-%m-%dT%H:%M:%SZ")"
log_task_line ""
soft_emit_performer_event "started" "$CURRENT_PHASE" "started" "$(jq -nc --arg tool "$tool" --arg worktree "$worktree" '{tool:$tool, worktree:$worktree}')"

# Snapshot the work list. Progress belongs to this invocation, never to the PRD.
assigned=""
if [[ -n "$EVENT_CLAIM_ID" || -n "${MACC_EVENT_TASK_ID:-}" ]]; then
  assigned="$task_id"
fi
pending="$(jq -c --arg assigned "$assigned" "${JQ_ITEMS}"'
  | if $assigned == "" then . else
      map(select((.id|tostring) == $assigned))
      | if length == 1 then . else error("Assigned task missing or duplicated: " + $assigned) end
    end
  | map(select(.passes != true))' "$prd")"
task_count="$(jq length <<< "$pending")"
for ((i=0; i<PERFORMER_MAX_ITERATIONS; i++)); do
  next_task_json="$(jq -c --argjson i "$i" '.[$i] // empty' <<< "$pending")"
  if [[ -z "$next_task_json" ]]; then
    # A passed PRD alone is ephemeral state. This shortcut requires an existing
    # reference-branch delivery; it cannot manufacture an unverified success.
    local_task_json="$(jq -c --arg id "$task_id" "${JQ_ITEMS} | map(select(.id == \$id)) | .[0] // {}" "$prd")"
    if ! record_completion_evidence "$task_id" "Previously validated task" "already_satisfied" \
        "Passed task matched a previously published MACC delivery commit" "$local_task_json" "true"; then
      echo "Error: $LAST_ERROR_MESSAGE" >&2
      exit 1
    fi
    # Fatal on rejection (see the "done" path in run_tool() for the full
    # rationale): do not set TERMINAL_EVENT_EMITTED or exit 0 unless the
    # terminal event has been persisted. Only transport failures permit
    # the on_exit trap's synthetic "failed" fallback.
    if ! must_emit_performer_event "phase_result" "$CURRENT_PHASE" "done" "$(jq -nc --arg sha "$COMPLETION_COMMIT_SHA" '{
      completion_commit_sha:$sha,
      attempt: 0,
      result_kind: "already_satisfied",
      changed: false,
      message: "Task already satisfied; no pending work remained in the worktree PRD."
    }')"; then
      echo "Error: failed to persist terminal phase_result event (status=already_satisfied)" >&2
      exit 1
    fi
    TERMINAL_EVENT_EMITTED="true"
    exit 0
  fi

  next_id="$(jq -r '.id' <<< "$next_task_json")"
  # Uncoordinated batch events, runner arguments and delivery evidence must
  # all identify the task at the current cursor.
  task_id="$next_id"
  EVENT_TASK_ID="$next_id"
  next_title="$(jq -r '.title // ""' <<< "$next_task_json")"
  task_log_file="$(task_log_path "$next_id")"
  log_task_header_if_needed "$task_log_file" "$next_id" "$next_title"
  log_task_line "## Processing task ${next_id}"
  log_task_line ""
  log_task_line "- Title: ${next_title}"
  log_task_line "- Started: $(date -u +"%Y-%m-%dT%H:%M:%SZ")"
  task_start_seconds="$(date +%s)"
  log_task_line ""
  echo "Performer: task ${next_id} (${tool})"
  soft_emit_performer_event "progress" "$CURRENT_PHASE" "running" "$(jq -nc --arg task "$next_id" --arg title "$next_title" '{task_id:$task, title:$title}')"

  # A human approval gate is a coordinator checkpoint, never agent work: the
  # coordinator does not dispatch it, and if something does anyway the
  # performer must refuse rather than let a model "approve" it.
  if is_human_approval_gate "$next_task_json"; then
    set_last_error "E908" "approval" "human approval gate dispatched to a performer"
    log_task_line "- Refused: ${next_id} is a human approval gate; it is decided with \`macc coordinator approve\`, not by a performer."
    echo "Error: ${next_id} is a human approval gate and must not be run by a performer." >&2
    if must_emit_performer_event "phase_result" "$CURRENT_PHASE" "failed" "$(jq -nc --arg id "$next_id" '{
      attempt: 0,
      result_kind: "error_without_changes",
      error_code: "E908",
      origin: "approval",
      message: "human approval gate dispatched to a performer",
      result_exp: ("Task " + $id + " is a human approval gate. Only `macc coordinator approve|reject|request-changes` can decide it; the performer refused to run it.")
    }')"; then
      TERMINAL_EVENT_EMITTED="true"
    fi
    exit 1
  fi

  android_validation="$(jq -r '.android_validation // false' "$prd")"
  prompt_file="$(mktemp)"
  build_prompt "$next_task_json" "$next_id" "$next_title" >"$prompt_file"
  if [[ "${MACC_DEBUG:-0}" == "1" ]]; then
    log_task_line "### Prompt"
    log_task_line '---'
    log_task_line ""
    cat "$prompt_file" >>"$task_log_file"
    log_task_line '---'
    log_task_line ""
  fi

  tool_success=false
  PHASE_FAILURE_REPORTED=false
  for ((attempt=1; attempt<=PERFORMER_TOOL_MAX_ATTEMPTS; attempt++)); do
    if [[ "${android_validation:-false}" == true ]]; then
      export MACC_DEVICE_TASK="$next_id" MACC_DEVICE_ATTEMPT="$$-${RANDOM}-$attempt-$SECONDS"
    fi
    if run_tool "$prompt_file" "$attempt" "$PERFORMER_TOOL_MAX_ATTEMPTS"; then
      tool_success=true
      break
    else
      attempt_rc=$?
      echo "Tool failed for task ${next_id} (attempt ${attempt}/${PERFORMER_TOOL_MAX_ATTEMPTS})" >&2
      # Let the coordinator select another tool instead of spending another attempt.
      if [[ "$PHASE_FAILURE_REPORTED" == true || "$LAST_ERROR_CODE" != E101 ]]; then
        break
      fi
    fi
  done
  if [[ "$tool_success" != "true" ]]; then
    rm -f "$prompt_file"
    if [[ -z "$LAST_ERROR_CODE" ]]; then
      set_last_error "E101" "runner" "tool execution failed"
    fi
    must_emit_performer_event "failed" "$CURRENT_PHASE" "failed" "$(jq -nc --arg task "$next_id" --arg code "$LAST_ERROR_CODE" --arg origin "$LAST_ERROR_ORIGIN" --arg message "$LAST_ERROR_MESSAGE" '({task_id:$task, reason:"tool execution failed"} + (if $code != "" then {error_code:$code} else {} end) + (if $origin != "" then {origin:$origin} else {} end) + (if $message != "" then {message:$message} else {} end))')"
    TERMINAL_EVENT_EMITTED="true"
    echo "Error: tool execution failed for task ${next_id}" >&2
    exit 1
  fi
  rm -f "$prompt_file"

  log_task_line "- Completed: $(date -u +"%Y-%m-%dT%H:%M:%SZ")"
  task_end_seconds="$(date +%s)"
  if [[ -n "$task_start_seconds" ]]; then
    task_duration_seconds=$(( task_end_seconds - task_start_seconds ))
  fi
  log_task_line ""

  commit_changes "$next_id" "$next_title"
  if (( i + 1 == task_count )); then
    TERMINAL_EVENT_EMITTED="true"
    exit 0
  fi

  sleep "$PERFORMER_SLEEP_SECONDS"
done

echo "Error: max iterations reached (${PERFORMER_MAX_ITERATIONS})" >&2
exit 1
