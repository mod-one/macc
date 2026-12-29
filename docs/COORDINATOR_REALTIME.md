# Coordinator Realtime Orchestrator Design (Short)

Status: Implemented (v1 event contract) + Iterating

Scope: make `macc coordinator` a realtime, event-driven orchestrator with strict state transitions, durable recovery, and actionable live UX.

## 1) Goals

- Make task/runtime state unambiguous (no "it already finished?" confusion).
- Replace polling-heavy progression with event-driven progression.
- Expose performer progress/results in near-realtime in TUI.
- Support crash-safe resume with durable cursor + idempotent event handling.
- Keep tool adapters and CLI/TUI tool-agnostic.

Non-goals:

- Replace git/worktree model.
- Introduce external message broker as hard dependency.

## 2) Foundation: strict state model

Use two state dimensions per task:

1) Workflow state (`task.state`):
- `todo`, `claimed`, `in_progress`, `pr_open`, `changes_requested`, `queued`, `merged`, `blocked`, `abandoned`

2) Runtime state (`task.task_runtime.status`):
- `idle`, `dispatched`, `running`, `phase_done`, `failed`, `stale`

Runtime details (`task.task_runtime`):
- `session_id`, `pid`, `started_at`, `last_heartbeat`, `current_phase`, `last_error`, `attempt`

Key rule:
- `in_progress` means business work exists and is tracked.
- `dispatched/running/phase_done/failed` describe process execution lifecycle only.

## 3) Event contract (versioned)

Run `macc coordinator events-export` to write the SQLite event history in
ingestion order to `.macc/log/coordinator/events.jsonl`. Each line is a
JSON object conforming to the [v1 schema](schemas/coordinator-event.v1.schema.json)
(JSON Schema Draft 2020-12).

- `schema_version` is the string `"1"`. Use `event_id` for deduplication.
- `seq` is a nonnegative producer-local integer. Live SQLite readers also
  supply `ingest_cursor`. Portable snapshots omit that database position.
- `ts` is an RFC 3339 timestamp. `source` identifies the producer, for example
  `coordinator:native` or `coordinator-worktree:A:123`.
- `task_id` identifies task events. Run-wide events may use `-`.
- `type` names a concrete event such as `prd_queue_started`, `worktree_resumed`,
  `coordinator_heartbeat`, `phase_result` or `ownership_claimed`.
- Optional `phase` values are `dev`, `test`, `review`, `fix`, `merge`, `run`,
  `ownership`, `dispatch`, `session`, `approval` and `resume`.
- `status` is a nonempty string specific to the event. Optional `payload` is
  an object. Consumers should preserve unknown extension fields.

### Compatibility

The v1 schema includes previously emitted names that were missing from its
enumerations. This is an additive correction to the published vocabulary.
Existing names, field meanings, event IDs and producer sequences stay unchanged.
Readers with a pinned copy of the old schema must update it. Incompatible
changes to the envelope or to the meaning of an existing name require a new version.

Native emitters use `EventKind`. The IPC listener, offline terminal replay and
native writers check the same v1 contract, including `EventPhase`. The explicit
export omits missing payloads and legacy empty or `-` phase placeholders. If a
row cannot be represented, MACC reports its position before replacing files.
Use `storage-export` for a storage snapshot without the v1 conformance check.
Neither command changes historical SQLite events.

### Checking an export

Linux CI runs the offline handoff fixture with a real coordinator and shell
performer. It compares the CLI export to the stored records and checks each
line against the schema, including the date-time format. To run locally with
the same validator, use a temporary virtual environment.

```bash
validator=$(mktemp -d)
python3 -m venv "$validator"
"$validator/bin/python" -m pip install jsonschema==4.26.0 rfc3339-validator==0.1.4
MACC_EVENT_SCHEMA_PYTHON="$validator/bin/python" cargo test -p macc-cli --locked --test supervisor_handoff event_export::
```

## 4) Event-driven coordinator loops

Split coordinator into logical loops:

1) Scheduler loop:
- picks `todo` tasks eligible for dispatch.

2) Event consumer loop:
- tails JSONL, applies transitions immediately.
- persists cursor in `.macc/state/coordinator.cursor`:
  - `path`, `inode`, `offset`, `last_event_id`, `updated_at`

During dev, fix, review and test, the runner records a heartbeat at process launch and every two seconds while the child runs. SQLite keeps the last observation for each task assignment, phase and attempt in `worker_heartbeats`. Live clients and stale-worker detection read these observations independently of the event replay cursor.

3) Runtime monitor loop:
- heartbeat timeout detection (`running` with stale heartbeat -> `stale` action).

Concurrency model:
- one lock for registry write, no long global lock around process waits.
- event handlers must be idempotent.

## 5) Failure handling and user gating

Blocking failures (example: git merge error) trigger pause mode:

- coordinator sets `paused=true` in runtime state.
- TUI shows red blocking panel with:
  - cause
  - failed step
  - suggested fix command(s)
  - choices: `Retry step`, `Skip`, `Stop`, `Open logs`

Resume behavior:
- `Retry step` reruns the same failed phase only.
- If failure persists, same gate is shown again.

## 6) live behavior target

Coordinator Live becomes event-first:

- Timeline per task: `dispatch -> running -> review -> merge`
- Instant fields:
  - `current_phase`
  - `% progress` (if emitted)
  - `last_event_age`
  - `last_error`
  - `next_action`
- Existing spinners remain visual hint only; source of truth is event stream.

## 7) Reliability guardrails

- Event dedup by `event_id`.
- SQLite schema 4 assigns an immutable, increasing `ingest_cursor` to each stored event.
  Migration preserves the old row positions and event IDs. Duplicate inserts and
  heartbeat pruning can leave gaps. A new producer may restart its own `seq` at 1.
- Each performer keeps one in-memory sequence for replayable events across IPC
  and file fallback. Heartbeats use separate snapshots. Legacy `event-seq-*.txt`
  files and lock directories are ignored and left untouched. If an event append
  fails, check stderr or the task log for the destination and filesystem error.
- Live readers, the loop breaker and native replay follow insertion order.
  Native replay resolves the last applied event ID to its stored position.
  Raw snapshots preserve the producer envelope for JSON export and import.
- Backpressure:
  - periodic rotation of events JSONL (`EVENT_LOG_MAX_BYTES`, `EVENT_LOG_KEEP_FILES`)
  - compaction of `processed_event_ids` (`PROCESSED_EVENT_IDS_MAX`)
- Crash safety:
  - cursor persisted after successful apply
  - replay-safe transition handlers

## 8) Rollout plan (PR sequence)

PR-1: State model groundwork
- Add `task_runtime` structure.
- Add strict transition table tests in core.

PR-2: Event schema + producer library
- Shared event model + validation.
- Performer emits `started/progress/phase_result/failed/heartbeat`.

PR-3: Cursor + consumer
- Implement durable cursor + idempotent apply.
- Add replay/out-of-order tests.

PR-4: Coordinator loop split
- Separate scheduler vs consumer vs monitor.
- Remove long wait paths that hide realtime updates.

PR-5: TUI live event view
- Timeline, phase status, error panel with Retry/Skip/Stop.

PR-6: Pause/resume flow
- Blocking failure gate + targeted retry of failed phase.

PR-7: Cleanup and compatibility
- Deprecate legacy polling-only paths.
- Migration notes for old registry files.

PR-8: Docs + runbook finalization
- Update `README.md`, `MACC.md`, and operational examples.

## 9) Compatibility and migration notes

- Keep `task.state` backward-compatible during migration.
- `task_runtime` is additive first, mandatory later.
- Legacy snapshot decoding defaults an absent `schema_version` to `"1"`. Explicit export checks the resulting record.
