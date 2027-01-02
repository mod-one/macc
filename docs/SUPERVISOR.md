# Supervisor recovery

The supervisor watches the canonical coordinator run and task registry, including
SQLite-only projects. It diagnoses terminal failures, blocked root tasks, crashed
engines and engines whose tick exceeds the configured stall threshold.

## Start and observe

```bash
macc coordinator run --supervisor
macc coordinator run --no-client --supervisor
macc supervisor status
macc supervisor report
```

TUI, Web and no-client launch all ask `Also start the supervisor ... [Y/n]` when
neither supervision flag is supplied. Unattended launch enables supervision by
default; `--no-supervisor` disables it. The supervisor starts before the client
attaches. Both daemons detach from the launching terminal. Closing the terminal
or disconnecting SSH does not stop them. `macc coordinator stop` stops the
attached supervisor too. Standalone `macc supervisor start --daemon` is supported.

A successful daemon start confirms the new supervisor generation has published
initial health and can receive stop requests. Retained worktree recovery can
continue beyond the launcher's ten-second wait. Follow `macc supervisor status`
or the TUI status strip while health is `starting`. The stage identifies worker
reconciliation, reservation checks, Git checkout, verification, ownership
publication, ledger loading or pending responses. With info logging enabled,
`.macc/log/supervisor/daemon.log` records each transition. A refreshed
`checked_at` indicates a responsive monitor. Completion requires the checkout
and ownership checks to succeed.

During checkout, the supervisor continues to watch the coordinator. Stopping
the supervisor interrupts its Git child and preserves the reservation for
verification on the next start. Leave the reservation and Git locks in place.
If the launcher reports a registered daemon still initializing, check status
before attempting another start.

For a stopped SQLite coordinator, startup checks workers from the last run
and epoch against their saved claims, heartbeats, process groups, leases and
terminal evidence. MACC can requeue an interrupted development claim with
no retained work. Other interrupted phases and unpublished work stay attached
for recovery. A live coordinator performs its own startup reconciliation.

See [resuming a blocked task](resume-checks/README.md) for supervisor-authored readiness checks and coordinator restart behavior.

## Intervention contract

1. Wait for the failed runtime to exit; stop recorded orphan performer groups.
2. Lock intervention against concurrent coordinator launches.
3. Ask the selected AI tool to diagnose logs, task requirements, structured
   preconditions and source. Preserve its MACC dysfunction/improvement findings.
   A task flagged with `out_of_scope_fix` names the paths, owned by another
   module, where its precondition must be fixed; the repair targets them.
4. Repair in an isolated Git worktree based on the tip of the coordinator
   reference branch (`automation.coordinator.reference_branch`), whichever
   branch the project root has checked out.
5. Run project validation, then ask the AI tool for an independent verification.
   Verification must leave the tested source unchanged. See
   [Baseline-aware validation](#baseline-aware-validation).
6. Commit the repair and publish it to the reference branch the same way the
   coordinator publishes task merges: a compare-and-swap of the ref when no
   worktree holds the branch, otherwise a fast-forward of the worktree that
   does. Integration is deferred if the branch moved or if local changes in
   that checkout overlap the repair; unrelated local changes do not block it.
   PRD, runtime metadata and environment files (`.env`, `.env.*`) are protected.
7. Reconcile retained worker content against the repaired reference through
   coordinator APIs before authorizing its next dispatch. Preserve the original
   task, branch and worktree. Conflicts keep the task blocked and all work retained.
8. Restart the managed coordinator, wait for readiness and observe the repaired
   roots making progress (or a successful completed run) before reporting
   `recovered`. At least one root must progress and none may be blocked; others
   can stay queued behind the concurrency limit. The observer checks every
   selected root for new failures before waiting on a retained E902. It matches
   the managed child and requires a live performer or a dispatch event from the
   new run and epoch. Native test, review, fix and merge attempts record
   `phase_dispatched` when execution begins, even if they reuse an earlier
   worker claim. A retained state or a phase preparation alone is insufficient.
   With `auto_restart: false`, report `repair_integrated` and show
   the manual start command.

Restart without repair: when the engine failed or crashed while every incident
task was between phases (`testing`, `reviewing`, `changes_requested`, `pr_open`,
`queued`), no task failed and nothing needs repairing. The supervisor then skips
diagnosis and repair, keeps those tasks in their state and restarts the
coordinator, which resumes their pending test, review, fix or merge (a
changes-requested review is handled by the fix phase it schedules). The AI
diagnosis can also choose this recovery with `restart_only: true` for another
engine-side stop. Each distinct stop (its reason and the tasks with their
states) is restarted at most once: if the same stop recurs after a restart, the
supervisor diagnoses and escalates instead of looping. The report records
`restart_only: true`; the ledger counts restarts under `restarts`.

Tasks left between phases by a stopped engine are part of the incident (repair
candidates), so a diagnosis naming them is accepted.

Human approvals, operator gates and missing external authority remain external.
A missing Git identity (checked before any AI call), a validation failure
introduced by the repair, rejected verification, deferred integration, timeout
or unavailable tool produces an escalation report. Monitoring failures are recorded and retried;
the daemon can resume after the underlying state problem is resolved.
Failed worktrees and logs remain available.
No reset or cleanup discards user changes. Existing task worktree attachments are
preserved for coordinator salvage/reconciliation on retry.

Tool selection uses `automation.supervisor.tool`, then the coordinator tool,
then the first enabled tool. ToolSpec command arguments, prompt transport,
model/effort settings and configured permission flags (including Codex `--yolo`)
are retained. Each tool invocation and validation command has a bounded timeout;
stopping the supervisor terminates their process groups.

## Baseline-aware validation

A validation command that fails with the repair is run again in the same slot on
the unmodified base, with the same installed dependencies and environment.

- A failure introduced by the repair goes back to the repair agent, subject to its round limit.
- If both executions fail, MACC compares complete flat TAP 13 reports with matching exit codes. Each report needs a plan and unique numbered results such as `not ok 1 - login`. A new failing test blocks publication. Existing failures are accepted only when every baseline test is accounted for.
- Missing, ambiguous or unsupported reports (including nested TAP, directives and logs above 4 MiB) leave validation indeterminate. Inspect `validation-N.log` and `baseline-N.log` in the intervention directory. The repair is retained even when AI verification is disabled.

While the base is checked out, the repair is held as a Git tree
named in `.macc/supervisor-restore-tree`; an interrupted baseline run is restored
on the next attempt and such a slot is never removed.

## Live visibility

The supervisor is not a coordinator task and is never counted in the task
registry. Clients show its intervention as a separate, labelled entry:

- **TUI, Coordinator Live:** a pinned `SUPERVISOR` row at the top of LIVE TASKS
  (`◆ SUP` while working, `! SUP` when it needs attention), in its own colour,
  with the repaired root task, phase, tool, total time and time in the phase.
  With no coordinator task selected, the detail pane becomes SUPERVISOR TASK
  DETAIL: current step, diagnosis, reason, next step, findings and log path.
- **Web dashboard:** a `Supervisor` entry above the workers, from the optional
  `supervisor` object of `GET /api/v1/snapshot` (also in `macc status --json`).

Phases are `detected`, `diagnosing`, `repairing`, `validating`, `verifying`,
`integrating`, `requeuing` and `restart_requested` (legacy: `restarting`); the report records the step in
progress (`activity`, for example `Validation 3/5: pnpm run test`) and the phase
start time. The entry disappears once the intervention recovers. An unrecovered
one stays visible until a coordinator runs again.

Custom responses use the same row with `kind: response`, `job_id` and `plan_id`.
They are read from the durable response queue, independently of repair reports:
queued, preparing, analyzing, validating, applying and waiting-for-approval work
remains visible even when the coordinator is running. Applied effects with pending
or blocked resume checks stay visible until the recorded worker-context receipt
or another terminal resume outcome. This does not claim that the task is accepted.

The TUI reports watchdog health separately from the active job or last
intervention. Completed responses that retain a prerequisite stay in Inbox
history. Their old heartbeats do not appear as active supervisor work.

Response execution details live under `.macc/state/supervisor-response-activity/`,
correlated to the job, attempt and owner. `agent-status.json` records `spawned_at`
only after spawn and `prompt_delivered_at` only after successful prompt transport.
`last_heartbeat` describes liveness, never acknowledgement, progress or success.
The LIVE read path neither reconciles responses nor acquires a supervisor lock.

If the provider rejected the selected model, correct the model and run
`macc supervisor config check`. On its next cycle the supervisor checks the
failure receipt, the current decision revision and the replacement model on
the same primary tool. It requeues the original answer only when the failed
attempt produced no acknowledgement, proposal or applied effect. Keeping the
same model does not trigger a retry. The usual approval rules still apply.

The shared queue snapshot also exposes `blocked_breakdown`: disjoint `roots`,
`external_waits` and `dependents` counts whose sum is the blocked task count.
CLI, TUI and Web show these separately; the supervisor never increases task totals.

## Repair rounds

Independent verification inspects the staged candidate on its original base,
including its changed documents, tests and applicable safeguards. A candidate
defect or a validation regression sends concrete feedback to the repair agent
in the same worktree. A verifier that needs a product or security decision to
assess the candidate returns `needs_decision`. The report retains the work and
explains the question.

`automation.supervisor.max_repair_rounds` (default 3) bounds the repair rounds
per attempt. Each invocation uses `intervention_timeout_seconds`. Later rounds
write `repair-round-N-*` and `verification-round-N-*` logs. Validation evidence
from earlier rounds is retained under `round-N/`.

The verifier is asked to collect all reproducible findings on its first pass.
The incident log keeps the last rejection in `last-defect.json`, including
findings from temporary checkouts. If a technical interruption leaves
`pending-validation.json` and the same repair source, MACC retries validation
before requesting another edit. The report separates source rounds from
reference reconciliation, conflict resolution and protocol correction.

After verification MACC pins the exact Git commit and records a candidate
receipt for the incident. An unpublished autonomous candidate on an older
base can be replayed and revalidated when the reference advances. This
technical pass uses zero new source rounds unless it exposes a defect.
Published repairs and decision-bound candidates retain their exact commit.

- `awaiting_approval` identifies the decision that must authorize publication.
  When decision management is enabled, the project policy applies to the exact
  candidate and task contract. The decision is visible in the Inbox when it needs an answer.
- `integration_deferred` preserves the candidate when the reference branch
  moves or a checkout has overlapping edits. The report names the commit and
  reason. MACC recognizes a later integration of that commit after checking the
  verified paths on the reference.
- `resume_pending` retains a published candidate while its worker or checkpoint
  needs reconciliation. MACC checks the installed files even for a worker
  already returned to `todo`. Even with decision management disabled, the resumed
  performer must acknowledge its delivered revision-bound context at startup.
  A final decision acknowledgement alone cannot satisfy that requirement.

## When an intervention waits

`macc supervisor status`, `macc supervisor report` and the supervisor entry
above show the reason of an unrecovered intervention, the exact next step
(`next_action` in the report), and the MACC improvements recommended by the
diagnosis (`diagnosis.macc_findings`).

## Configuration

```yaml
automation:
  supervisor:
    tool: codex
    # model and effort are optional overrides of the tool settings.
    watchdog_interval_seconds: 30
    max_restart_attempts: 3
    intervention_timeout_seconds: 3600
    max_repair_rounds: 3
    log_analysis_window_seconds: 300
    validation_commands:
      - npm run build
      - npm test
    report_output_path: .macc/log/supervisor/report.json
```

When validation commands are omitted or empty, supervisor tests are disabled.
Adding commands through CLI, TUI or Web enables tests automatically; clearing the
list disables them. A manual activation without commands is rejected with a
message explaining how to add them. Legacy YAML with `tests_enabled: true` and
no commands loads with tests disabled; supervisor startup and configuration
readiness explain that commands are missing, so missing test
configuration does not block repairs. Other supervisor checks remain enabled.
`log_analysis_window_seconds` also sets the stalled-tick threshold (minimum 30s).
During startup recovery and PRD synchronization the engine records the latest
completed recovery step per task in `.macc/state/coordinator-tick.json`. Both
the watchdog and restart observer use this record. A validated snapshot, a
checkout or a checkpoint or registry publication can extend the wait by up to
one window from completion. Repeating a step does not extend the wait.
The watchdog allows at most four windows per stage (20 minutes with a
300-second window).

An ordinary CLI start and a confirmed TUI or Web launch use a 30-second
window from process creation. Verified recovery steps for any task in the
same managed session, run and epoch can extend readiness up to four windows.
The preparation allowance sets a floor on both deadlines. MACC checks the
latest progress and readiness again at timeout. Rollback targets only the
original registered generation. The short observation after
`coordinator resume` remains informational.

For a supervised restart, one monotonic deadline covers launcher creation,
startup recovery, readiness and the first execution. The supervisor observes
the managed session before the engine writes its readiness file. Only new
steps for the selected tasks in the same process, run and epoch can extend
the deadline. The readiness file and a repeated step in a later sync do
not reset it. Native retained E902 restarts use the watchdog window. Other
restarts use 30 seconds. The total limit is four windows from launch. If
configured preparation requires more time, its startup allowance is a floor
for both the initial deadline and the limit.

At timeout the supervisor checks the launcher and reads the latest evidence
again before escalating. Milestones never establish performer startup or
task acceptance. After a confirmed stall, the watchdog records whether the
recovery time limit expired or a stage was inactive in
`.macc/log/supervisor/stall.json`. Its `recovery` field preserves the latest
completed step and timestamp per task from the final locked tick. Steps
recorded after the cap remain visible without extending the deadline or
resetting stall confirmation.

Legacy `events_log_path` and `crash_debounce_checks` do not control the new
canonical incident loop; JSON-only registry compatibility remains supported.

Attempt counts persist in `.macc/state/supervisor-interventions.json`, preventing
restarting the supervisor from silently resetting the retry budget. A successful
coordinator run resets the consecutive attempt count. After inspecting and
resolving an escalation, stop the supervisor and explicitly reset the budget:

```bash
macc supervisor stop
macc supervisor start --daemon --retry
```

The previous ledger is archived. Successful incident IDs stay deduplicated within
a ledger. Reports and isolated worktrees survive supervisor restarts.

For a blocked, failed or crashed run, an explicit retry supersedes the exact
graceful or forced stop recorded before the command began. MACC records that
stop in the attempt's `trigger.json` and keeps the original coordinator control
intact until the next run. This exception applies only to that supervisor
process and coordinator epoch. A new stop takes precedence, including one
issued during daemon startup. Starting without `--retry` still honors the
recorded stop. Runs marked `stopped` or `stopped_by_user` remain stopped.

## Evidence and architecture

- `.macc/state/supervisor-health.json`: health and latest intervention status.
- `.macc/log/supervisor/daemon.log`: daemon startup and runtime errors.
- `.macc/log/supervisor/latest.json`: latest intervention, diagnosis, MACC findings,
  validation commands, commit and restart identity.
- `.macc/log/supervisor/<incident>-attempt-N/`: phase prompts, stdout/stderr,
  validation logs, report and retained worktree.
- `.macc/log/coordinator/daemon-stderr.log`: coordinator startup errors.

Incident detection lives in core; CLI modules separate AI execution, isolated
repair, recovery and reporting. The TUI reads durable status and clears a stale
failure popup when the coordinator resumes. Legacy supervisor mode modules remain
available for compatibility; the CLI uses the complete incident recovery loop.

Regression tests use actual CLI processes, temporary Git projects and a
deterministic AI tool double. They do not call paid AI services. Run
`bash automat/tests/test_daemon_ownership.sh` or `make check`.

## Configure from CLI, TUI or Web

All clients persist the same `automation.supervisor` contract in `.macc/macc.yaml`.
Automatic repair, AI verification and restart default to **enabled**. Tests default
to **disabled** without commands and **enabled** when commands are present unless
explicitly disabled. These settings are independent from coordinator phase overrides.

- **CLI:** `macc supervisor config show` lists effective values and field help.
  `macc supervisor config set <field> <value>` updates one field transactionally;
  unknown fields and invalid values are rejected without changing the file.
  `macc supervisor config check` resolves the primary tool and runs its configured
  account check. It compares the effective model with the live catalog when the
  adapter exposes one and reports any unverified checks. It inspects validation
  commands without running tests or generating an AI response.
  The coordinator performs the same checks before claiming a task. If the
  session expired, renew it with the indicated command and resume the queue.
- **TUI:** Configuration → **Supervisor** (tab **7**). Enter/Space toggles
  booleans and cycles enabled tools. Left/Right adjusts positive numeric values.
  Use `e` for exact text entry, confirm with Enter, cancel with Esc. Optional overrides
  can be cleared to inherit. Validation commands open a row editor: `a` adds,
  Enter edits, `d` removes, Left/Right reorders, `s` accepts, Esc cancels. Then save
  the project configuration. Exact text entry also accepts `;;` or a JSON array.
  Invalid edits stay open for correction; ordinary save and undo apply.
- **Web:** Settings → **Supervisor**. Tool selection, independent phase toggles,
  numeric bounds, model/effort suggestions from tool descriptors, and command
  rows with add/remove/reorder avoid editing YAML. Empty command rows prevent
  saving. The last saved readiness lists configured checks or missing configuration.

```bash
macc supervisor config set tool codex
macc supervisor config set model ''
macc supervisor config set effort ''
macc supervisor config set validation_commands '["cd apps/web && npm test", "cargo test --manifest-path services/native/Cargo.toml --locked"]'
macc supervisor config check
```

The paths and commands above are examples: use the actual manifests, package
manager and scripts in your repository. Commands run sequentially with `sh -c`
from the **isolated repair worktree root**, not the operator checkout. Use
relative paths to subprojects; an absolute path to the operator checkout would
validate different source. Dependencies and external test services must be
available in the repair environment. An empty command list disables tests; MACC
does not automatically substitute a root workflow for the configured list.

### Repair policy switches

| Setting | Default | Effect when disabled |
| --- | --- | --- |
| `repair_enabled` | `true` | Diagnose and wait without editing or integrating source. Restart-only recovery is governed separately by `auto_restart`. |
| `tests_enabled` | Commands present: `true`; empty: `false` | Skip command execution; configured commands remain saved. Editing commands enables tests again. |
| `ai_verification_enabled` | `true` | Skip the separate AI verification invocation. |
| `auto_restart` | `true` | A successful repair is committed, integrated and requeued, but the coordinator stays stopped; restart-only recovery waits. |

Disabling both checks explicitly allows automatic integration without tests or
AI review. The intervention report records the disabled checks. Git publication
checks, protected-file restrictions and operator stop requests remain enforced.
No human diff approval is introduced. A human decision reported by the AI always
blocks integration, even if the response also says `verified: true`.

`tool`, `model` and `effort` apply through the tool abstraction layer. Empty
model/effort overrides inherit the selected tool configuration. `tool` falls back
to the coordinator tool and then the first enabled tool. No provider command is
hardcoded in the supervisor editor. Each AI call uses
`intervention_timeout_seconds`; each shell check uses the separate
`validation_timeout_seconds` (default 3600). Budgets and intervals must be positive.
Report/event paths can be relative to the project or absolute, as in earlier versions; relative paths make configurations portable. `crash_debounce_checks`
and `events_log_path` remain exposed for compatibility; the canonical incident
loop does not use them.

Changes apply on the next intervention; an already running intervention uses its
captured settings. A settings-only change wakes a waiting incident and reuses its
repairable diagnosis. External conditions and human decisions are diagnosed again
when their context changes. Source, reference, incident or tool-availability changes
invalidate that diagnosis. Missing commands now produce an actionable next step
and an early startup warning instead of suggesting a generic retry.

For an older running binary, install/restart with the updated MACC first. To
explicitly retry after configuration:

```bash
macc supervisor stop
macc supervisor start --daemon --retry
```

### Configuration implementation boundaries

The core supervisor settings catalogue owns field names, types, help and bounds;
CLI and TUI editors use it directly, and the Web API publishes the same metadata.
Validation command readiness also lives in core so readiness and runtime agree. The Web
API accepts a partial `supervisor` object and merges it transactionally; unrelated
coordinator settings and omitted supervisor fields are preserved. Runtime phase
policy stays in the supervisor recovery module; AI execution continues to use
ToolSpec adapters. No PRD schema or provider-specific runner interface changes
are required.

## Product defects and observable AI execution

Blocking installed-MACC defects are reported separately under
`.macc/reports/macc-defects/`; application repair is not claimed to fix MACC.
The diagnosis distinguishes required product updates from non-blocking improvement
hints and explicit external device/authority requirements. Such blocks use the
existing wait policy. After fixing/installing MACC, restart the supervisor so the
new executable identity invalidates the old diagnosis.

AI phases publish five-second liveness heartbeats with PID, elapsed time and
stdout/stderr sizes, including an explicit waiting-for-output state. These are
observations, not proof of repair progress or completion. Existing intervention
timeouts and process cleanup remain enforced. See
[runner reliability](COORDINATOR_RUN_RELIABILITY.md) for the exact contracts.

## Retained task handoff and repair traceability

Supervisor slots use named `macc/supervisor/<incident>-<base>` branches under
`.macc/worktree/supervisor-xx`. A clean integrated slot can be removed after
archiving evidence; its branch remains traceable. Existing owned detached slots
remain compatible and can finish their current intervention.

Repair commits fix prerequisites. They must not import unfinished implementations
or evidence from performer worktrees. Publication rejects paths currently edited
by incident workers. A separate handoff handles compatible edits for one worker.
Task completion requires the task's own acceptance evidence and delivery metadata.
A supervisor commit or private WIP snapshot never certifies task delivery.

### When the reference advances

MACC checks the incident marker, branch ownership and ancestry before replay.
It records the old and new tips, change category, status and recovery ref in
`reconciliation.json` in the intervention log. The ref stores the complete
non-ignored contents, its `-index` companion stores the index and `-head`
points at the previous supervisor commit. Inspect with `git show <ref>:<path>`
or list backups with `git for-each-ref refs/macc/recovery/`.

Only changes to repair and restart limits, watchdog and analysis intervals,
or intervention timeout can count as administrative settings. Source and
acceptance changes require a fresh diagnosis. A receipted copy of the runner
configuration is excluded from the private merge inputs after backup.

With repair and validation enabled, the supervisor may resolve text conflicts
in a disposable checkout. MACC imports only the conflicting paths and checks
for leftover conflict markers. Protected paths, binary conflicts, rewritten
history and concurrent changes require inspection. The TUI shows the current
reason and action before the original diagnosis.

### Returning a correction to a worker

For a blocked dev attempt with E902 and `error_with_changes`, MACC checks the
supervisor patch against retained tracked, staged and untracked paths. A single
eligible owner can receive the complete patch. MACC brings the supervisor and
worker snapshots onto the same reference using Git three-way merges. It checks
out the combined result in a temporary directory.
Configured validation commands and independent verification run there. At least
one validation method must be enabled. Unresolved conflicts, multiple owners, changed state,
governed prerequisites and failed checks prevent transfer.

MACC keeps merge results under `refs/macc/handoff/`. The final handoff's `combined` ref
points to a private Git commit. Its first parent records the supervisor input
and its second parent, when present, retains the previous combination. The
next repair merges only the change from that supervisor input onto the prior
combination. A different worker snapshot, index, assignment, reference,
incident or decision context starts a separate history. A saved tree carries
no verdict. Inspect the history with `git for-each-ref refs/macc/handoff/`.

The `stages/` subtree keeps history, index and working-copy resolutions
separate. MACC rechecks the conflicting paths against Git before reusing a
resolution for the same branch, input pair, backup, stage and authority.
The resolver receives the scoped task, the active PRD's reference rules
and applicable decisions. Disabling decision management leaves the active
PRD reference rules available for matching tasks.

When the resolver leaves marked blocks, MACC pins partial results under
`pending/` for the same inputs. A technical retry receives only paths with
remaining blocks and must preserve earlier resolutions. The TUI shows the
remaining paths and marker lines. The report includes the recovery refs.
Read a partial file with `git show <ref>:<path>`. The original worker and
supervisor directories need no manual conflict-marker cleanup.

Each conflicting stage has a technical limit of `max_repair_rounds`
bounded between two and ten calls. A no-op or malformed remaining block
does not replace the last valid partial. MACC retries from that partial
until resolution or the limit. Unauthorized edits, provider failures
and changed inputs can still stop the operation earlier.
The existing intervention timeout still applies. These calls use neither
source repair rounds nor coordinator review slots. When the rule remains
ambiguous, clarify the scoped requirement before retrying.

Every integrated worker patch passes a scope check and
`git diff --cached --check`. Documentation-only tasks with declared
specification targets allow those documents and the requested manifest.
MACC parses staged documentation JSON and leaves separate newly added
test files in the supervisor slot. Inspect `excluded-repair-files.json`
and `validation*-integrity.json` in the intervention log. Empty project
command lists leave these built-in checks active. Configure project-specific
commands separately under `automation.supervisor.validation_commands`.
An integrated delivery still needs configured tests or AI verification.

Coordinator completion records show `attempt` including redispatches and
`dispatch_attempt` within the current dispatch. For two retained retries,
the task numbers are 1, 2 and 3 even when each runner starts at 1.

After validation MACC rechecks ownership, the reference, HEAD, index and content.
It returns the result as unfinished changes on the original worker, preserving
its index. The intervention log records the tree and evidence in
`worker-patch.json`. The original phase must still establish acceptance.
Automatic restart follows the supervisor settings and restart budget. When
automatic restart is unavailable, the task remains queued for the next run.
The TUI reports pending files separately from commits ahead of the reference.

MACC archives invalid diagnosis JSON and requests one format correction before
registering any checks. Only invalid groups can be replaced. Unresolved groups
and their dependants stay blocked. If the combined response remains unreadable,
MACC can diagnose independent roots separately, one at a time. A verifier may
reformat an unambiguous original verdict while preserving its exact evidence.
Unexpected authority fields, missing verdicts and changed evidence stop transfer.
Protocol corrections consume no source repair rounds or task reviews.

See [worker repair handoff](adr/WORKER_REPAIR_HANDOFF.md) for the ownership rules.

### Published prerequisite repairs

On an authorized unblock, MACC pins the worker's full non-ignored content and its
original index as private Git refs under `refs/macc/recovery/`. The handoff record
in `.macc/log/repair-handoff/` identifies both refs and the old/reference commits.
After publication the supervisor verifies the exact approved files and commit
ancestry on the reference. It merges worker history, the index and unfinished
content separately. For text conflicts within the published paths, a configured
repair agent can combine both versions in a disposable checkout. A resolution
that simply takes either side, edits other paths or leaves conflict markers
stops the handoff.

When the worker and repair contribute to the same files, MACC checks the combined
result in a second private checkout. The configured tests and independent
verification must pass. At least one check must be enabled. Failure leaves
the original worker intact and the published commit available for retry.
Successful reconciliation preserves the worker branch, history, staged edits and
unstaged changes. Only the worker receives the combined changes.

MACC records the verified worker revision, index and content for the repair
paths. It checks them again when the performer acknowledges startup. A retry
after checkout can recover that receipt from the linked worktree without
publishing or resolving the same conflict again.

The `repair_resume` runtime marker authorizes one same-worktree dispatch without
consuming the implementation-error retry budget. The next claim consumes it;
subsequent implementation failures retain normal retry limits. Startup recovery
recognizes this handoff instead of misclassifying it as E902. Old attached
`todo/idle` tasks without explicit authorization remain protected by recovery.

Before publication, the supervisor archives a staged diff summary. Newly added
Vite/dependency/Python caches are left out of the commit, without deleting them.
Non-integrated files still prevent automatic removal of a slot.

For argument-based tools, prompts larger than 32 KiB are passed as a bounded
instruction referencing the complete archived UTF-8 phase prompt. No incident or
mandatory requirement is truncated. Stdin-based tools keep their native transport.
The ToolSpec continues to select the provider and its invocation arguments.

If a restarted run immediately fails or reblocks a root, its run ID and recorded
cause are reported and the intervention escalates. If resumption cannot be observed
within 15 seconds (for example, tasks still wait for a quota), MACC retains the
restart PID and reports that resumption is unverified. It does not announce recovery.
Clients also read timestamp-scoped structured coordinator error logs when the
SQLite event mirror has no failure, preserving causes such as E902 in the TUI.


## Integration ownership product defects

An integration checkout carrying performer ownership is a MACC product defect,
not permission for the application supervisor to reset it or patch the installed
runner. The supervisor reports the defect and preserves application work.
After the corrected MACC build is installed, the shared retained-task handoff
supports journaled recovery of a provable idle collision and uses normal
independent-review/publication checks. Unknown ownership remains escalated.
Application-specific validation-script recommendations must be assessed
separately; they do not justify weakening MACC review receipts.

## Android device sessions

A PRD session uses `device_phase.mode` set to `session` and
`device_phase.platform` set to `android`. Older sessions can be identified by
Android, APK or ADB references in their title, description, steps or scope
reference. An explicit platform takes precedence. Optional `device_phase.serial`
and `device_phase.package` pin the device and application.

The scoped PRD carries the validation criteria of the assigned task, its direct
dependencies and tasks in `device_phase.covers`. The performer and supervisor
must check the conditions of any permitted alternative, record which path ran and
retain other required checks. A successful simulation only covers the requirement
that explicitly allows it.

From the assigned worker root, wrap the project's actual commands. The following
example uses placeholder project scripts, an output path and environment values.

```sh
macc device-validation build --serial "$SERIAL" --package "$PACKAGE" --apk "$APK" -- ./build-and-install
macc device-validation replay -- ./run-device-checks
macc device-validation verify
```

The runner supplies the task and attempt identifiers. Build and install a single
APK inside the worker. Use a fresh build if a cached output lacks a corresponding
receipt. The device must support `adb shell pm path` and `sha256sum`. Split APKs
are unsupported. The receipt lives in `.macc/device-validation.json`. MACC compares
the installed digest with the local APK after deployment, before and after the
replay and at successful dev, fix or test completion. A changed candidate requires
a new build and replay. The source fingerprint includes HEAD and non-ignored
worktree content with a limited exception for evidence formats under the declared
docs manifest directory. Project commands remain responsible for building the
correct variant and covering the required interactions. A matching digest alone
does not establish functional acceptance.

## Partial repair while a product decision is pending

When only the product owner can supply a missing rule, the supervisor can send
`request_owner_decision` during diagnosis. MACC records a task clarification in
**Inbox → Decisions**. A stable topic, task and contract identify the question
across retries. The recommendation cannot answer it, even under `never_ask`.
Decision management must be enabled. Existing approval, access and review gates
retain their native workflows.

For a retained development delivery with `E902` and `error_with_changes`, the
supervisor may also identify an independent repair and list its exact files.
With repair and independent AI verification enabled, MACC validates this scope
in isolation and records `independent-repair.json`. Changes stay in the
supervisor worktree. Publication, worker handoff and acceptance remain blocked.
If the answer publishes a revised contract while the coordinator is stopped,
MACC matches the publication to the retained attempt, phase and checkpoint.
With automatic restart enabled and restart budget available, the supervisor
requests a coordinator restart. The coordinator verifies the retained work
and resumes the phase under the revised contract. The original owner answer
still identifies the same topic after unrelated publications. MACC checks the
authority and exact operation of every intervening publication. It compares
the task, its transitive dependencies and covered acceptance criteria at each
step. Reverting a change cannot restore an expired or invalidated answer.
An unrelated editor change needs a journaled authorization under the current
policy. If an older entry lacks this proof, MACC withholds automatic reuse.
A change to the worker contract needs its own task-scoped decision receipt.

An agent repeating a resolved question gets one opportunity to reassess the
recorded answer. Another duplicate leaves the task under native recovery
and independent repairs can proceed. It creates no Inbox item, protocol
correction or automatic permission to retry. A revoked answer cannot satisfy
a renewed question about the same topic.
All acceptance tests, independent verification and handoff rules still apply.

Coordinator Live shows the supervisor’s current activity separately from the
last coordinator stop. A response replaces the stop’s advice only when the
plan, task, run, coordinator epoch and retained claim match. The original
stop stays below the current cause and action.

For responses recorded before MACC stored the origin run, epoch and claim,
the last result shows **Unlinked response** when a current check still
blocks the same plan and task. Press `b` in Coordinator Live to inspect the
response IDs, checkpoints, reasons and launch impact. Use Page Up and Page
Down to scroll and Esc to return. MACC preserves the original stop’s advice
as historical context. It never infers a missing origin from a task name or
a later run. Responses with partial or conflicting origins stay outside
this notice.

`start_blocked` means the response prevents this plan from starting.
`worker_blocked` means the affected worker cannot resume and independent
work can proceed. When the scope cannot be verified, the supervisor row keeps
the recorded status, such as `resume_blocked`. Launch checks use the active
PRD, including newly published tasks. If a retained checkpoint fails but an
independent branch remains, native sync rechecks the affected task before
dispatch. Unresolved drift blocks that task (E903) and its dependants (E905).
Registry sync updates each dependency chain before saving. When a root returns
to `todo`, dependants lose its old E905 explanation in the same snapshot.
Other blockers still apply. Dispatch waits for each prerequisite to be satisfied.
If every remaining branch is affected, launch returns the checkpoint diagnostic.
An invalid plan projection still prevents launch.

Automatic sync counts failed decision previews, checkpoint refreshes and
post-checkout validations separately. Three failures at the same step with
unchanged inputs suspend that step. A changed assignment, plan, policy or
checkpoint, or new worker evidence, allows another check. Reinstating a wait
marker or renewing a session heartbeat does not renew the budget. A successful step clears its own failures.
Git reconciliation caches a refusal immediately when it can identify the
full candidate and target. When Git cannot read a tree or reference, it
allows up to three failures against the remaining evidence. Temporary Git
locks and session authority contention do not consume checkpoint attempts.
These limits do not grant any additional worker, repair or review attempts.

The supervisor prioritizes independent repairs over restart-only work. It records
the deferred tasks in `deferred-roots.json` and checks restart progress against
the tasks it actually requeued. During native recovery, a task-specific refusal
is recorded in `checkpoint-recovery-blocked.json`. Independent checkpoints can
still resume. A shared storage failure stops the recovery.

The supervisor runs one resume preview
at a time in the background, including across monitor retries. Watchdog checks
continue during the scan. The coordinator checks the current state synchronously
before launch.
Check the retained work and the response details before retrying.
You do not need to submit the same answer again.

An older unbound manual packet that merely repeats an acceptance criterion
can be retired when its exact recorded version still matches the failed delivery
and the native question has been saved. This never marks the criterion passed.
