# Runner finalization and retained worktrees

## Streamed protocol and usage

A checkpoint acknowledgement proves the current task/phase was presented to a
fresh session. It is not interchangeable with a success marker. Output adapters
must preserve assistant protocol text across all turns, not just the last answer.
`UsageSpec.text_arrays` declares event selectors, a collection pointer, item
selectors and text pointers relative to each collection item. User, tool and
thinking blocks are not assistant protocol text. Scalar text projections remain
compatible for existing adapters. Numeric parsing still uses only the terminal
aggregate selected by `event_match`, never the concatenated assistant text.

An adapter may declare `required_for_checkpoint: true`. A live checkpoint then
requests its declared protocol output even in passive usage mode. This is a
protocol requirement, not an inferred token estimate. The current multi-turn
adapter uses stream JSON and verbose assistant events. The format declarations
live in ToolSpec, with no provider-name dispatch in the collector. The output
profile change conservatively rotates incompatible native sessions; retained Git
work stays on the same task branch. See [usage telemetry](USAGE_TELEMETRY.md).

## Decision attempt identifiers and failed launch preparation

Native dispatch generates an opaque `coordinator-<UUID>` claim. The same claim
is used by the runtime ledger, performer fencing environment and development
decision context. Task names and timestamps remain separate metadata; their
characters and length cannot invalidate a decision attempt. Existing persisted
claims and decision receipts are retained, and require no schema migration.

Decision context issuance validates the attempt identifier and phase before
context construction or available-session rotation. Attempt identifiers must
contain 1–128 ASCII letters, digits, hyphens or underscores. Errors distinguish
an invalid attempt from an unsupported phase and identify the affected task.

If preparation or process creation fails before a performer starts, MACC records
`E901` with origin `dispatch_preparation` and event
`dispatch_preparation_failed`. The owned task becomes blocked/failed, releasing
its resource locks while retaining the branch, staged/unstaged work and native
provider-session identity. Cleanup checks the claim and refuses to overwrite a
newer reservation or a task that already has a PID. Errors after a successful
process spawn are not treated as pre-launch failures. A failed task is not
reported as a provider success or silently retried with unchanged invalid input.

## Checkpoint execution-context drift (E903)

`MACC-CHECKPOINT-CONTEXT-DRIFT` identifies a checkpoint that no longer matches
the task's actual execution context. It remains an `E903` precondition failure,
not a provider failure or quota condition. Dependent tasks retain `E905`.

Dispatch checks checkpoint readiness before launching the performer. Recovery
uses the registry's retained worker, its verified branch, and the same scoped
authoritative PRD projection as dispatch. It never assumes that the worker named
in an old checkpoint is still the task's worker. Old unintegrated work must be
preserved and integrated before a checkpoint can move to another worker.

Before each dev, fix, review or test attempt, MACC compares the retained
checkpoint with the final worker and decision context. Unblock requests stay
blocked until reconciliation succeeds. The audit receipt keeps the request ID,
timestamp and request hash. The decision context carries the operator's
observation and author. A supervisor restart retains that observation and keeps
its own diagnostic out of the prompt.

When another checkpoint capture owns the task or worktree, reconciliation
reports `checkpoint_capture_busy` with `MACC-PRD-RESOURCE-WAIT`. The coordinator
keeps the approved answer and the current failure counters. An idle run retries
on its normal sync ticks for up to five minutes from the first wait. After
that window the next registry sync can still resume the task once the lock is
free. For an exhausted pre-upgrade counter, MACC checks the exact stored wait,
plan revision, stage inputs and checkpoint authority before reopening that
stage. The normal publication checks still apply.

During dispatch, a checkpoint capture protects its task and checkout.
It does not reserve the resources of a former occupant of that checkout.
MACC checks the current claim, worker and run epoch for resource locks. It
compares a live session with its process identity, request, acquisition
receipt and generation. An unverifiable lease stays fenced until release
or verified dead-owner expiry.

The coordinator rechecks temporary conflicts on ordinary scheduling ticks.
Independent work can proceed while a retained phase waits. Waiting does not
reserve another review or spend a performer retry. On restart MACC checks for
surviving processes, captures and leases before reclaiming a dead worker.
A supervisor can restart a previously stopped queue after checking the PRD,
dependencies, retained assignment, review limit and current resource owners.
The normal startup recovery and phase checks still apply.

In Coordinator Live, retained rows remain visible. Only a verified performer
or a live native phase counts as active. A saved running status without live
evidence appears as STALE. HB is blank for inactive rows.

If worker preparation publishes a new checkpoint during a launch check,
MACC discards the stale preview and checks the affected response item again.
It reloads decision authority, execution receipts, worker ownership and leases.
An invocation can replace a verified handoff only with compatible task and
decision bindings, the same retained Git state and a verified claim. A new
checkpoint alone cannot prove that the worker started or acknowledged the answer.
Checkpoint replacements and competing response writes share a limit of three
inspection passes. Continued contention returns `MACC-PRD-RESOURCE-WAIT`.
Retry the launch check after publication without resubmitting the answer.
Direct reconciliation of an obsolete checkpoint still fails.

When a restart is refused, `macc status`, `macc coordinator status`, the TUI and
the Web Console show whether the refusal blocks coordinator startup or only
the affected worker. A current refusal takes precedence over advice from
the original stop. An **Unlinked response** has no recorded incident origin.
It remains separate even if its plan and task match the stop.

For a retained diff, follow the Web Console link to the response details.
To inspect and confirm the diff, run `macc tui` in the same project, open
**[I] Inbox → [4] Reviews**, select the matching plan, task and response,
then press **Enter**. Verify the checkpoint and SHA-256 before confirming.
MACC revalidates the review when you confirm it.

The TUI and checkpoint reports identify changed fields such as bindings,
policy, repair evidence and individual source hashes. Older checkpoints may
only identify the aggregate context digest. A repeat with the same retained
work and decision binding stops automatic restarts after one retry. Check
`checkpoint-recovery.json` in the incident directory before retrying.

For a suspended PRD, replay projects resolved decisions onto the matching
saved registry after checking the plan, owner and remaining gates. The active
PRD keeps its workers. The restored plan still has to reconcile the retained
phase, verify its checkout and satisfy dependencies before dispatch.

An unchanged contract can be aligned automatically. If enabled, supervisor
repair and automatic restart use this deterministic recovery without requiring
an AI diagnosis or source commit. A reviewed reconciliation followed by a
supervisor retry can also resume the task. Task acceptance, device evidence and
human gates are not inferred from checkpoint recovery.

When MACC has already authorized and published the exact next contract revision
(an applied supervisor proposal or a binding worker decision), recovery checks
the decision, committed patch and old/new task projections instead of asking
for the same decision again. This also works for decisions published before
the restart. The session event records the decision ID, version and patch digest.
The worker resumes the retained phase; its previous review does not certify the
revised implementation. A different worker checkout, unrecognized local edits
or an unexplained contract change are not covered by that decision.

Changed requirements without this publication evidence require explicit review:

```sh
macc session-store reconcile <current-checkpoint-id>
macc session-store --json reconcile <current-checkpoint-id>
macc session-store reconcile <current-checkpoint-id> --expected-sha256 <preview-sha256>
macc coordinator unblock-task --task <task-id> --evidence "Reviewed current task contract; criteria require revalidation"
```

The first command is a **preview**. Review its task fields and the JSON old/new
contract before applying. TUI and Web reconciliation use the same domain
operation and fingerprint. Apply materializes the reviewed PRD in the actual
resume worker and creates a replacement checkpoint. The preview is bound to
the source checkpoint, worker contents, registry assignment and authoritative
PRD; changes require a fresh preview. Superseded checkpoint IDs are rejected
with the current ID. No database schema upgrade is required.

`coordinator sync` reports pending checkpoint recovery, including its stable
code and next command. It does not silently approve changed requirements.
`unblock-task` checks checkpoint readiness both before and after integrating a
repaired base, and leaves the task blocked if its contract still needs review.
Session events record the previous/replacement checkpoints, diagnostic,
fingerprint and whether reconciliation was automatic. Coordinator events and
structured tracing identify preflight blocks; supervisor evidence is archived
as `checkpoint-recovery.json`. A stable checkpoint revision is part of the
supervisor wait context, so applying a reviewed reconciliation wakes it without
requiring a Git change or another repeated diagnosis.

## Checkpoint size and finalization

Initial checkpoints retain the strict `max_content_bytes` bound and fail before
provider execution when mandatory criteria cannot fit. Resumed checkpoints also
validate their mandatory context against that limit, while retained execution
evidence uses the current finish budget. The separate
`session_management.checkpoints.max_finish_content_bytes` defaults to 65536 bytes,
allows 2048..262144 and must be at least the start limit. It reserves space for
changed paths, retained objections and outcome evidence accumulated during work.
The starting checkpoint pins this finish limit, so an in-flight policy edit does
not shrink an invocation's allowance. Old starting checkpoints without this field
use the effective finish limit. Both limits are configurable through CLI session
policy, TUI Sessions settings and Web Setup → Sessions via the shared catalog.
No schema migration, silent limit override or mandatory-criteria truncation occurs.
An actual overflow remains an explicit persistence failure and preserves Git work.

## Stall diagnosis

The watchdog compares two consecutive overdue observations of the same run,
process, epoch and operation. It rechecks progress under the coordinator tick
lock before signalling the registered session. An operator pause suspends stall
detection. The stall report records the operation, its duration and the last
recorded coordinator and worker heartbeats.

## Native phase cancellation

On Linux, cancellation first asks the live launcher to finish session cleanup.
The launcher has up to 30 seconds to exit. MACC reaps it once and stops
heartbeats. Any further termination targets only verified members of the
original process group with the matching launch generation. A detached process
can inherit output streams without giving MACC authority to terminate it.

On Unix, the output drain ends at EOF or two seconds after launcher exit.
Cancellation shortens that limit to 200 milliseconds from exit. MACC saves
the bytes received on both streams. A cancelled phase stays `suspended`.
An otherwise successful exit with open streams at the deadline records
`output_incomplete` and cannot authorize a verdict from partial output.

## Retry and terminal events

During an IPC outage the performer first tries the configured event file.
A successful append completes delivery. If no file is configured or the append
fails, the performer atomically queues the original `phase_result` or `failed`
record under `.macc/state/performer-outbox/`. Append failures still appear on
stderr and in the task log. A non-retryable rejection of a terminal event
prevents fallback, including a replacement failure from the exit trap.

The coordinator imports queued records before reclaiming dead workers and checks
the originating assignment. A superseded event remains available as a
`.rejected` file. Replay preserves the event ID and performer generation so
SQLite records the result only once even if the IPC acknowledgement was lost.

A transient internal execution attempt with another attempt available emits
`progress/running`, not `phase_result/failed`. A terminal phase failure stops the
performer's retry loop, including when IPC acknowledgement fails. This prevents
an internal retry racing the coordinator's failure-grace process cleanup.

Output/checkpoint failures append their specific `MACC_TASK_RESULT_EXP` and a
`MACC_RUNNER_ERROR` code. Missing protocol output uses E103; infrastructure
finalization failures use E901. These do not become success merely because the
provider printed a success marker. Existing quota, precondition and tool-switch
semantics remain intact. Static prompt instructions use a quoted heredoc; task
paths and other dynamic context are printed as data outside it.

## Worktree activity

The shared read model distinguishes:

- `in_progress`: an assigned execution state with a live performer PID.
- `blocked`: a task reserves this slot; its unfinished work is retained.
- `waiting`: an assigned active workflow state without a live performer.
- `retained`: uncommitted work without a current blocking/active assignment.
- `idle`: a clean unassigned slot; not a claim that it may bypass reuse guards.
- `supervisor` / `integration`: supporting workspaces, not task performers.

CLI `macc worktree list`, TUI Home and Web worktrees use this interpretation.
Directory count is not concurrency. A blocked dirty slot must not be recycled for
a different task merely to maintain one directory per tool. No retention,
cleanup, commit reconciliation or task-acceptance rule is relaxed.

## Supervisor destinations and progress

The diagnosis has optional `macc_repair_required` and `external_prerequisites`
fields. Non-blocking MACC improvement hints do not prevent application repair.
A required product update instead publishes a stable incident report under
`.macc/reports/macc-defects/` with status `reported_unfixed`, the original evidence
location and the separate MACC source/runtime destination. It does not spend
application repair rounds trying to patch an installed MACC binary. Missing
devices/authority remain explicit waits. These diagnoses reuse the existing durable
wait policy; no automatic repeated diagnosis occurs without relevant changes.
Installing/restarting a different MACC executable invalidates the cached diagnosis,
including reinstalls of uncommitted builds. See [supervisor recovery](SUPERVISOR.md).

While an AI subprocess runs, the supervisor records PID, elapsed seconds and
stdout/stderr sizes every five seconds in `agent-status.json`, its intervention
report and live health. Empty output is explicitly described as awaiting first
output with unverified progress. Liveness/output volume never proves a successful
repair. Existing configured deadlines, process-group cleanup, tests and AI
verification gates remain in effect; no live project settings are changed.

Provider output reference: [Claude Code programmatic output](https://code.claude.com/docs/en/headless#stream-responses).

## Supervisor handoff after prerequisite repair

An authorized unblock reconciles retained worker content with the repaired reference,
then explicitly permits one dispatch into that same branch/worktree. Full content
and the original index are pinned in private recovery refs before any changes;
conflicts preserve the original worker and remain blocked. A supervisor repair
cannot copy an unfinished task into a generic repair commit or attest its delivery.
See [supervisor handoff](SUPERVISOR.md#retained-task-handoff-and-repair-traceability)
for recovery artifacts, retry semantics and the distinction between
`repair_integrated`, `restart_requested` and verified `recovered` execution.

## Concurrent registry actions

The Web registry returns an opaque `revision` on each task. Send the revision
shown to the operator as `expectedRevision` when requeuing, reassigning,
abandoning, retrying or requesting testing or review. A confirmation dialog
keeps the original revision across background refreshes. Heartbeat updates alone
do not invalidate it.

The native writer checks the current assignment, task and resource ownership
under the SQLite write transaction or JSON registry lock. It updates dependency
diagnostics before acknowledging the action. On HTTP 409, reload the task and
review the current state before deciding again. Clients that omit the revision
get a server-side baseline when the request arrives. This cannot detect changes
between viewing a task and sending the request.

A coordinator snapshot that predates an operator edit to a task it contains
is rejected with `registry_task_conflict`. Reload the registry and recompute
the proposed changes before publishing again.

## Confirming failure actions

The CLI asks once for retry (including `--tool`), salvage and release.
It asks twice for
`macc failure abandon <TASK_ID>` and `macc failure restore <TASK_ID>`.
Each prompt requires its own `y` or `yes` answer. A blank line, EOF or any other answer cancels the
action. Neither a pipe nor Cargo environment variables grant consent.
These commands have no blanket `--yes` option.

Only idle blocked tasks are eligible. MACC rechecks the task after the
operator answers and refuses a changed assignment or failure. A merged task
cannot be abandoned or retried.

### Holding a failed worker for inspection

`macc failure salvage <TASK_ID>` keeps the task blocked and records a manual
review hold on the current assignment. The original phase, error, claim,
branch and review budget are preserved. Sync, restart and advance skip
recovery for this task. Independent tasks can still run.

1. Read the hold ID and failure with `macc failure show <TASK_ID>`.
2. Use `macc failure inspect-diff <TASK_ID>` to inventory tracked changes
   and untracked evidence. Inspect any omitted files in the assigned worktree.
3. Run `macc failure release <TASK_ID> --hold <HOLD_ID> --evidence "<review findings>"`
   and confirm once. MACC records the findings against that hold and checks
   that the assignment still matches. A stale ID cannot release a newer hold.

Release removes only the manual hold. Normal recovery checks still apply to
the original failure. The operator review grants no approval or reviewer slot.

### Inspecting a failed worker

`macc failure inspect-diff <TASK_ID>` requires a verified worker and branch.
A missing or ambiguous assignment stops inspection. The command never falls
back to the main checkout.

The report counts tracked paths with staged or unstaged changes and all
untracked paths visible to Git. A tracked path changed in both places counts
once. A rename appears as a deletion and an addition. Git ignore rules apply
to untracked paths. Each list shows up to 40 escaped names, with a 240-byte
prefix per path. The report flags shortened names and counts omitted names.

Separate staged and unstaged text previews use a private copy of the index.
Each preview is limited to 16 KiB or 240 lines and flags truncation. Binary
and untracked contents are omitted. For the complete inventory run
`git --no-optional-locks status --short --untracked-files=all --no-renames`
in the worker shown by the report.

### Retrying a failed worker

CLI retry and Web retry/requeue require a failed attempt. A retained phase
keeps its worker, claim and charged reviews. Changing the tool in Registry
preserves the failure and requires a separate resume. If a lowered review
limit holds a requested correction, restore the [eligible limit](REVIEW_CYCLES.md)
and resume the coordinator. The next advance reconsiders the retained fix
without granting an extra review. An incomplete worker binding requires
reconciliation before retry.

For unattended project restores, `macc restore --backup <name> --yes`
authorizes that project restore only. When `macc init` finds a matching save
without a terminal, choose `--restore <name>` to restore it or `--fresh` to
ignore it and initialize a new baseline.

## Restoring a failed worker

`macc failure restore <TASK_ID>` previews the worker, claim, branch, revision,
Git backup and affected paths. It requires an idle blocked task and two explicit
confirmations. Closing stdin or declining either prompt cancels the operation.
Only the files and index of that worker are restored. The command keeps HEAD
and the task state unchanged and prints the recovery refs for the previous work.

During retained repair handoff MACC records the latest pinned content and index
in `macc-retained-backup.json` in the linked checkout's Git administrative
directory. Restore requires that receipt to match the current assignment and
HEAD, with both Git objects still pinned. A missing receipt (including an
older backup), a different claim, an advanced HEAD or an active worker stops
the restore. Changes during confirmation require a new preview.

Project safety backups are separate. Use `macc restore --backup <name> --dry-run`
to inspect the project target before requesting a project restore.

## Revision-checked unblock commands

`macc coordinator unblock-task --task <id> --evidence <proof>` uses a control
request when the coordinator is alive. It carries a unique request ID and the
fingerprint of the task inspected by the client. The owning coordinator processes
it between lifecycle phases (also while paused), rechecks the fingerprint and
blocked state, reconciles the retained worktree, saves the state and then returns
an acknowledgement. Offline unblocks use the same repair/validation operation.
A live endpoint failure does not silently fall back to a competing registry write.

A repeated request ID with identical contents is acknowledged without applying the
transition again, even if the task has since advanced. A changed payload or stale
fingerprint is rejected. `task_unblocked` records remain informational audit events;
replaying them cannot reopen delivered work, erase a later failure or reset a PID.
The task retains a small `unblock_control` receipt; the next claim consumes the
existing `repair_resume` authorization as before.

The IPC transport has one five-second connect/write/read deadline, bounded replies
and numeric loopback addresses only. The server discards queued commands whose acknowledgement wait was cancelled
or whose queue deadline expired. A client timeout does not establish cancellation:
inspect the task before retrying, as an accepted repair may still complete. Async callers use `control::send().await`
or `spawn_blocking` for the synchronous service API so the listener and owner loop
remain schedulable. No provider or model is involved in an unblock request.

### Instructions are not evidence of resolution

Use `macc coordinator unblock-task --task <id> --instruction "Use the current configuration; defer the unavailable checks and report what remains"`
when the task needs a change of plan rather than an assertion that its blocker is
fixed. Optional `--evidence <observation>` attaches the exact observation separately.
The instruction creates a versioned decision awaiting the supervisor; the command
reports **recorded**, not **unblocked**, and does not clear errors or reset the task.
Decision management must be explicitly enabled. A stopped supervisor is not started
automatically. Inspect the returned decision with `macc decisions show <id>`.

In **TUI Coordinator Live**, select a blocked task and press `e` (**Request a task
change**). Type the instruction directly; the separate evidence/observation field
is optional. `Ctrl+S` sends it, `Tab` moves between fields/buttons, and `Esc` keeps
the draft in this client session. Blocked tasks remain selectable even when they
have no typed resume check. A plan change while composing rejects the submission
rather than attaching the message to a different contract.

In the **Web Console** or **Registry task detail**, use **Request a change**. The
same neutral instruction and optional observation are submitted through the native
decision API. Both interfaces show the decision/version receipt and its waiting
status, preserve the draft on errors, and direct the operator to **Inbox** to track
delivery, acknowledgement, and authorized effects. Neither action runs a verifier,
starts the supervisor, nor requeues the blocked task.

These instruction entry points target the **active PRD only**. The native helper
does not yet accept a retained-plan selector. TUI/API reject a task ID found in
another registered plan instead of silently choosing its active-plan homonym.
Use the retained task's plan-scoped decision in Inbox; this form does not switch
the active registry or restore retained work.

The evidence-only path above remains available. Its durable `unblock_control`
receipt now retains the exact evidence text, application time and operator identity
in addition to the request ID/hash. Evidence is not a declaration of verification
success or permission to waive acceptance criteria.

For decision replies, `macc decisions answer <id> --version <n> --text "<exact message>"`
uses neutral `custom` mode. Selecting `--option`, `--fields-file` or `--response-type`
explicitly uses `structured` mode; `--response-mode custom|structured` overrides that
selection, with contradictory inputs rejected by core. No `performed=yes` is inferred.
The decisions HTTP API accepts `response_mode` on `action: answer` (omitted means
custom) and `action: unblock_instruction` with `task_id`, `instruction` and optional
`evidence`. Both clients distinguish recording from transmission, acknowledgement
and application of effects; a recorded response is not a passed check.

Checkpoint migration is automatic only between existing `worker-<digits>` or
`slot-<digits>` worktrees immediately under the project's `.macc/worktree/` pool.
Both must belong to the same repository and contain the same task in their scoped
PRD. Present MACC metadata must match the real branch and slot identity. Both slots
must have no active session lease. Moving to the main checkout or an unrelated
worktree requires explicit reconciliation, rather than a slot-name heuristic.

## Deterministic CLI regression fixtures

Adapter-only Apply/catalogue tests configure fixture tools explicitly and disable
native preparation/network checks in their temporary project. Tests of indexing
and provider preparation use their own initialized Git fixtures and controlled
processes; real provider installation remains opt-in. Local HTTP fixtures own and
join their server threads, bound request reads and I/O, and serve multiple requests
without leaking an accept loop. Tests should not depend on tools or cached GitHub
availability installed on the developer's machine.


## Reserved scratch ownership and phase-preserving recovery

Integration scratch is never a performer candidate. Both allocation and merge
preparation enforce this rule under shared role locks; see
[worktree ownership and recovery](PERSISTENT_PROJECT_STATE.md#disjoint-worktree-roles-and-retained-collision-recovery).
A local retained-work conflict blocks that task instead of aborting decision
refresh for the whole registry. Dependency diagnostics follow the current root
cause and unchanged diagnostics are deduplicated.

After a merge, MACC detaches a clean worker at its integrated commit and records that commit in the worker metadata. A later PRD can reuse the slot after checking its ownership, Git state and ancestry against the next task's base. Checkout preserves ignored files and refuses a path collision. Dirty workers, unmerged commits and slots assigned to a retained retry stay available for recovery. `max_parallel` limits concurrent tasks. Retained workers and the integration and supervisor worktrees can raise the directory count above that limit.

Recovery returns to the retained test, correction, review or publication phase.

For a blocked task with a failed test, use
`macc coordinator retry-phase --retry-task <task-id> --retry-phase test`.
This queues one required test on the retained worker and preserves the failure
diagnostic and claim. If the coordinator is stopped, start it with
`macc coordinator run`. The TUI starts the run after a successful retry request.
The test runs even when automatic testing is disabled. A failed retry blocks the
task again. Only a successful result for the current request permits advancement
to `testing`. At that point use the normal coordinator run to continue.
The retry consumes no review slot and does not support `--skip`.

When recovery requires a fresh independent review, MACC can schedule it even
if optional reviews are disabled. Every reviewer attempt counts toward the
same [per-task review limit](REVIEW_CYCLES.md) (`max_review_cycles`).

Once all slots are used, MACC skips further reviews. For example, with a
limit of two, if the second review requests changes, MACC runs the requested
correction and the configured tests. If they succeed, MACC queues the merge
without a third review or a new verdict. It never rewrites `reviewed_commit`
to cover changed content.
Publication can still stop if the decision context or reviewed revision is
stale, an applicable decision is pending, or a required check failed.

Approval gates that require evidence, such as a pull request review, require the prescribed human quorum on the subject revision under every consultation policy. For gates eligible for delegation, the explicit `never_ask` policy derives authority from the
resolved durable decision bound to the exact subject revision, gate contract and
current policy. The ledger evaluator verifies the same authority rather than
alternating between delegated approval and zero human quorum. Revocation,
subject/policy changes and a live verified human rejection or changes-request
invalidate delegation. Delegation never creates human votes.

An open approval or a pending human decision keeps an idle run available while
queued work depends on that wait, including through intermediate tasks. An
unrelated external intervention can coexist with these waits. The dispatch
diagnosis names the dependency path to the approval. Independent work that
cannot dispatch still receives its own diagnosis.

### External decision prerequisites

When a performer stops with `precondition_unmet`, the final response can include its
decision acknowledgement between the explanation, named prerequisites and result.
MACC keeps the task evidence together and checks the acknowledgement separately.
If the performer omits both details, the coordinator can use an unresolved external
intervention owned by that task to explain the stop.

The run summary and supervisor identify the task that owns the decision and the
action in Decisions. A dependent task waiting on the same request remains affected
even if the owner finished its invocation or returned to the queue. Independent
failures retain their own causes. Providing native test evidence and resolving the
decision are still required before delivery can proceed.

### Apply during worker reuse

For a local skill in a Git checkout, Preview and Apply use a snapshot of the
working-tree bytes for tracked files and untracked, non-ignored files under
the selected skill. The lockfile records the same snapshot and installed file
digests. Git applies its normal ignore rules, including nested rules and local
excludes. An included symlink stops preparation and the diagnostic names the
skill and relative path. Ignored capture artifacts can remain on the worker.

If preparation fails before performer launch, the coordinator records the task,
worker, stage and Apply log. After correcting the reported cause, retry the
retained dev phase from Coordinator Live or with
`macc coordinator retry-phase --retry-task <task-id> --retry-phase dev`.
MACC rebuilds and applies the plan on that worker before starting the performer.
