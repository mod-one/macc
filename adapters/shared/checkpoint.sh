#!/usr/bin/env bash
# Provider-neutral checkpoint transport. Context validation and rotation are Rust services.
checkpoint_enabled=false
checkpoint_finished=false
checkpoint_prompt_file=""
checkpoint_ack=""
checkpoint_id=""
checkpoint_phase="${MACC_SESSION_PHASE:-dev}"
prepare_checkpoint() {
  local context diagnostic
  diagnostic="$(mktemp)" || return 1
  if ! context="$(jq -nc --argjson identity "$session_identity" --arg phase "$checkpoint_phase" '{identity:$identity,phase:$phase}' | session_service checkpoint-prepare 2>"$diagnostic")"; then
    checkpoint_precondition "$(cat "$diagnostic")${context:+ $context}"
    rm -f -- "$diagnostic"
    return 2
  fi
  rm -f -- "$diagnostic"
  checkpoint_enabled="$(jq -r .enabled <<<"$context")"
  [[ "$checkpoint_enabled" == true ]] || return 0
  checkpoint_id="$(jq -r .checkpoint_id <<<"$context")"
  checkpoint_ack="$(jq -r .acknowledgement <<<"$context")"
  checkpoint_prompt_file="$(mktemp "${TMPDIR:-/tmp}/macc-checkpoint-prompt.XXXXXX")" || return 1
  cat -- "$prompt_file" > "$checkpoint_prompt_file"
  jq -r .prompt <<<"$context" >> "$checkpoint_prompt_file"
  prompt_file="$checkpoint_prompt_file"
  prompt_text="$(cat -- "$prompt_file")"
}
finish_checkpoint() {
  [[ "$checkpoint_enabled" == true && "$checkpoint_finished" == false && -n "$sqlite_lease_key" ]] || return 0
  if [[ "${provider_quiesced:-true}" != true ]]; then
    echo 'MACC_RUNNER_ERROR: E901' >&2
    echo 'MACC_TASK_RESULT_EXP: Provider process cleanup was not confirmed; checkpoint finalization refused. Inspect the invocation and stop its remaining tools before reviewed recovery; work retained.' >&2
    return 1
  fi
  local result="$1" acknowledged="$2"
  checkpoint_finished=true
  local response
  if ! response="$(jq -nc --argjson key "$sqlite_lease_key" --arg phase "$checkpoint_phase" --arg result "$result" --argjson ack "$acknowledged" \
      '$key+{phase:$phase,result:$result,acknowledged:$ack}' | session_service checkpoint-finish 2>&1)"; then
    echo "$response" >&2
    if [[ "$response" == *"requires reconciliation"* || "$response" == *"DM_PENDING:"* || "$response" == *"DM_STALE:"* || "$response" == *"DM_COMPLIANCE:"* ]]; then checkpoint_precondition "$response"; return 2; fi
    echo 'Error: task checkpoint could not be persisted; existing Git work is retained' >&2
    printf 'MACC_RUNNER_ERROR: E901\nMACC_TASK_RESULT_EXP: Checkpoint finalization failed: %s; existing Git work is retained.\n' "$(printf '%s' "$response" | tr '\n' ' ')" >&2
    return 1
  fi
  checkpoint_finished=true
  if [[ "$(jq -r '.validation.capture.resume_required // false' <<<"$response")" == true ]]; then
    checkpoint_precondition "$(jq -r '.validation.capture.resume_reason' <<<"$response")"
    return 2
  fi
}

checkpoint_acknowledged() {
  if [[ -n "${final_message_file:-}" ]]; then
    [[ "${checkpoint_event_ack:-false}" == true ]] || grep -Fxq -- "$checkpoint_ack" "$final_protocol_file"
    return
  fi
  grep -Fxq -- "$checkpoint_ack" "$output_capture" && return 0
  # Structured output has already projected only adapter-declared assistant text.
  # Never accept an ACK merely echoed by a tool/thinking block in raw JSON.
  [[ "${usage_structured:-false}" == true ]] && return 1
  # Legacy passive JSON/JSONL output remains supported. No provider names.
  jq -Rrs '. as $raw | try (fromjson | .. | strings) catch ($raw | split("\n")[] | fromjson? | .. | strings)' "$output_capture" 2>/dev/null | grep -Fx -- "$checkpoint_ack" >/dev/null
}

checkpoint_precondition() {
  printf 'MACC_TASK_PRECONDITION: Validated task checkpoint required: %s\n' "$(printf '%s' "$1" | tr '\n' ' ')"
  if [[ "$1" == *MACC_SESSION_AUTHORITY_BUSY* ]]; then
    echo 'MACC_TASK_RESULT_EXP: Session store busy after bounded retries. Retry native checkpoint preflight when the authority lock is available.'
  elif [[ "$1" == *"DM_PENDING:"* || "$1" == *"DM_STALE:"* || "$1" == *"DM_COMPLIANCE:"* ]]; then
    echo 'MACC_TASK_RESULT_EXP: Native decision prerequisite is unresolved; inspect the recorded decision and preserve the existing work.'
  else
    echo 'MACC_TASK_RESULT_EXP: Checkpoint validation requires reconciliation before another AI invocation; existing work is preserved.'
  fi
  echo 'MACC_TASK_RESULT: precondition_unmet'
}
