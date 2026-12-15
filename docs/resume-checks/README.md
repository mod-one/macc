# Resuming a blocked task

Restore the missing condition. When the supervisor is running with automatic restart enabled, MACC rechecks it and resumes eligible work. For a manual start, run `macc coordinator run` in the project. In the TUI, use **Operate → Coordinator live → Run coordinator**. Select a blocked row to see its condition, retained phase and most recent result. A missing phone, an unauthorized transport and a failure to contact the runner's ADB server can require different operator actions.

| What the task is waiting for | What releases it |
| --- | --- |
| Technical condition | A current, successful observation of the recorded prerequisite |
| External action | The named access or action. A subsequent diagnosis can bind a check when the result becomes observable |
| Human approval | The existing revision, evidence, roles and quorum rules |
| Review correction | A correction through the retained review workflow |

A successful readiness check resumes the task's work. For example, Android measurements still execute in the retained worker after the reserved device is reachable. The coordinator records an observed intervention as machine evidence. The task still goes through its normal validation and publication rules.

## Supervisor dossier

The supervisor can include a `resume_checks` array in its diagnosis. Each item names the task, phase (`dev`, `test`, `review`, `fix` or `merge`), category, target and exact criterion. A native intervention also requires its decision ID and version. A technical item includes a verifier with `source` and `script`. Other categories omit the verifier. The supervisor generates each script for the incident without requiring the operator to register a command.

MACC stores the complete dossier under `.macc/state/resume-checks/`. The registry references its SHA-256 ID. The dossier binds the script digest, PRD contract, error and attempt, candidate commit, worker assignment and decision version when applicable. An altered dossier, decision, phase or candidate leaves the task blocked. Checks run before dispatch on the active PRD. While the coordinator is stopped on a blockage or failure, the supervisor also replays checks after processing an operator response and periodically while waiting. The normal queue wake rules, manual stops and automatic restart policy still apply. Opening the TUI or refreshing status reads the recorded result.

## Writing a check

The script is a read-only SQLite query. It receives a single named parameter, `:input`, containing a JSON object with `observation`, `target`, `commit` and `now_unix`. It must return exactly one cell containing a JSON object such as `{"status":"waiting","detail":"Unlock the reserved phone and authorize the runner"}`. Valid statuses are `ready`, `waiting` and `error`. Write the detail for the operator and omit secrets.

| Source | Observation supplied to the script |
| --- | --- |
| `{"kind":"inputs","fields":{...}}` | Object of up to eight named observations. The script can combine their evidence. Empty fields allow checks against the target, candidate commit or current time alone. |
| `{"kind":"path_info","path":"export/writer.lock"}` | Object with a `kind` of `missing`, `directory` or `file`. A file also includes its length in `bytes`. |
| `{"kind":"sha256_file","path":"export/dataset.bin"}` | Lowercase SHA-256 of a regular file up to 64 MiB, computed while streaming it. |
| `{"kind":"adb_devices"}` | Inventory from the local ADB server on port 5037, including serial, transport state and reported attributes |
| `{"kind":"json_file","path":"reports/ci.json"}` | Parsed JSON from the retained worktree, or from the project for an unassigned task |
| `{"kind":"text_file","path":"reports/runner.txt"}` | UTF-8 text from a runner artifact, using the same path rules |

Project artifact paths are relative and cannot traverse symlinks or hidden directories. CI should deliver its report to the retained worktree. The check can validate fields such as candidate SHA, runner identity, environment and age. The report's producer is responsible for its authenticity. Missing JSON, text and digest inputs yield a wait naming the path. Use `path_info` when the script needs to evaluate absence. An unreadable file, invalid result, unavailable ADB server or exhausted execution budget yields a verifier error. The runner bounds observation size, SQL instructions, result size and execution time.

For example, a dataset import can wait for an exact binary export and the release of its writer lock. Set the target to the expected digest from the task and use this source with the [import check](import.sql).

```json
{
  "kind": "inputs",
  "fields": {
    "digest": {"kind": "sha256_file", "path": "export/dataset.bin"},
    "lock": {"kind": "path_info", "path": "export/writer.lock"}
  }
}
```

The supervisor chooses the fields and writes the query for each incident. Field names contain 1–64 ASCII letters, digits or underscores. Groups use a single deadline and a 128 KiB limit on their combined JSON. Each field is a single observation. A live system outside the supported inputs can publish evidence to the retained working directory. When it cannot provide observable evidence, its access or action stays pending.

The examples are executed by the regression tests. The [device check](adb.sql) matches the reserved serial and requires an authorized transport. The [CI check](ci.sql) requires a passing result for the candidate commit and target environment, finished within the last hour.


## Supervised responses and shared observations

Resolution and verification are independent. In each dossier the supervisor can supply
`"classification":{"resolution":"human","verification":"automatic"}` for a device
that someone must unlock. Resolution can be `external` for a service outage, `agent`
for a missing dependency or `human_or_agent` for test environment setup.
Verification can also be `manual`, `recorded_decision`, `quorum` or `review`.
Existing packets without classification keep their original content addresses.

A technical check runs on coordinator and supervisor startup, after operator
responses and during waits. The periodic delay doubles from 5 seconds to
5 minutes, rounded up to the next watchdog tick. A response or run change
resets the delay. MACC rechecks earlier waiters when a shared input recovers.
A stopped run can wake only under the current restart policy and matching run,
task and PRD. Draining and explicit stops take precedence.

For a task intervention, use `propose_resume_check` for a new program or
`reclassify_blocker` to change the classification. Both require the original
scope. `recheck_condition` and `request_resume` use the recorded checks.
`request_correction` resumes an authorized fix while preserving the review
counter. A new review still requires a remaining slot. PRD edits follow the
versioned `replan` path and its existing approval policy.
For compatibility, a supervisor can return `keep_blocked` with an optional `verification` containing `target` and `verifier`. MACC binds this to the existing criterion and records the operator response separately. A reply alone supplies no independent evidence. Existing technical checks are reused only when the answered version, policy and retained candidate still match. Within one replay, identical raw observations may be reused for up to three seconds. Each task still validates its own bindings and runs its own query. File readings are isolated by worktree and commit.

Use `{"kind":"adb_session","serial":"reserved-serial"}` with the [unlock check](adb-session.sql) when authorized transport alone is insufficient. The observation includes the current user’s lock state and the foreground package when known. A test that requires a particular foreground package must check that too.

## Recovering existing waits

When a task is waiting on a scoped external intervention and has no check,
or only an old unclassified external-action packet, MACC can request a
`resume_check_diagnosis`. This includes earlier `keep_blocked` responses.
One durable job per decision revision preserves the operator exchange across
restarts. The supervisor can propose a verifier or explain why the action
still needs manual verification. The job cannot edit the PRD, change settings,
approve work or consume a review slot. An explicit manual classification,
an approval or a changed contract retains its own authority requirements.

Periodic checks include parked PRDs. Each observation is bound to the task,
candidate and PRD it belongs to. An observed intervention records a decision
receipt. A ready external PRD condition makes the entry eligible for another
turn and is checked again on activation. The active PRD keeps its workers
until the normal queue handoff. No observation awards delivery credit.

## Review protocol

MACC records unknown or duplicate identifiers against the original review attempt. A negative finding with one unambiguously shortened UUID (one or two missing characters) can be reattached to its binding on a changes-requested verdict. MACC never reconstructs a passing result. Ambiguous identifiers and missing evidence require protocol reconciliation. Human review requests retain their governance requirements.

A concrete noncompliance on a complete acknowledged review overrides a contradictory OK. The requested fix may run after the last review slot. The fix does not authorize another review or replace a mandatory publication verdict.
