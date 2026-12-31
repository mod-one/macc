# PRD queue transitions

`macc coordinator sync` and the native coordinator run share a queue transition service. CLI, TUI and Web launches use the same preview and runtime guards. No provider is invoked to manage the queue.

| Change | Behavior |
| --- | --- |
| Queue unchanged | Keep the cursor; a completed queue does not restart itself. |
| Strict append, old entries unchanged | Keep the cursor and previous delivery evidence. Resume the first new PRD after the old series finishes. |
| Replacement/reorder after completed delivery | Verify saved completed registries and gates, archive the old generation, and start at the first proposed PRD. |
| Replacement during an incomplete series | Require explicit review/acceptance. Never discard outstanding work. |
| Modified/reused delivered task identity | Reject reuse of a task ID from another recorded contract. Keep the original PRD contract or assign a fresh task ID. A reset cannot bypass this guard; an undelivered task may retain its ID after explicit review. |
| Live coordinator, claimed worker, active supervisor repair, dirty/unmerged worktree | Reject the transition until that work is integrated or explicitly resolved. |

Automatic replacement requires `completed` progress, a cursor at the end, all per-PRD completion snapshots satisfying the existing delivery/gate rules, and no unfinished current-registry tasks. Missing legacy evidence requires review rather than inferred completion. Append-only changes to a completed series use the same delivery check. The original PRD source files may have been removed; retained completion evidence remains authoritative for this check.

Read-only launch/Doctor previews select the proposed task source without accepting or changing queue progress. The native command rechecks under `.macc/state/prd-queue.lock` before importing tasks. An explicit `--prd` selection retains its existing separate behavior.

## Branch publication results

`macc coordinator sync` reports each candidate branch, its tasks and the affected paths. Use `macc coordinator sync --json` to read `reference_branch`, `outcome` and `branches` from standard output. Check the exit code even when some branches were merged.

| Outcome | CLI exit | Meaning |
| --- | --- | --- |
| `success` | 0 | All attempted publications succeeded. This includes a sync with only skipped branches or no candidates. |
| `partial` | 9 | At least one publication succeeded and another failed. Successful merges remain on the reference branch. |
| `failed` | 9 | A publication failed and no branch was confirmed merged in this pass. |

Each branch reports `merged`, `skipped_no_task_tags`, `skipped_task_state`, `conflict`, `base_moved` or `merge_failed`. A conflict lists the paths Git could not merge. Resolve them on the source branch and run sync again. If the reference moved, inspect its new tip before retrying. MACC verifies pending publication receipts before continuing.

The Web API returns the report in `sync_report` on success and in `error.context.sync_report` with HTTP 409 on publication failure. Errors before branch analysis keep their usual diagnostics and exit codes.

## Reverted deliveries

When `git revert` cancels a delivery on the reference branch, `macc coordinator sync` reopens the merged task and removes its delivery credit from cross-PRD dependencies. An earlier commit for the same task cannot satisfy the dependency. Reverting the revert restores the original evidence. A new qualifying delivery uses its own revision and must satisfy the applicable gates.

Keep Git's generated `This reverts commit …` line and the mainline parent for merge reverts. MACC cannot infer a revert from file edits alone. If MACC requests delivery verification, inspect the reported commit with `git show <sha>` and check that the full history and target are available before retrying.

## Continuing a stopped queue

Run `macc coordinator resume` to continue the current series. A reset refuses while the registry contains unfinished tasks. For an older reset, resume compares the registry with archived queue fingerprints, earlier deliveries and the durable decision plan. If the evidence identifies several PRDs, select a listed candidate with `macc coordinator --prd PATH resume`.

A verification explicitly disabled or superseded by a plan decision may finish its place in the queue without passing the check. It must be abandoned, quarantined by the decision, and have no attached worktree, worker PID or pending merge. Independent tasks in the next PRD can then run. A task requiring that verification does **not** receive dependency credit: MACC checks the archived delivery or gate verdict, not the queue position. An ordinary abandonment does not qualify.

Resume checks manually integrated task commits against the reference branch. An open external check appears alongside the Git result. Supply its result or request a governed deferral in the Inbox. With supervisor automatic restart enabled, MACC records the wait and rechecks it when the answer is recorded. Otherwise, run `macc coordinator resume` again. Dependent tasks become eligible when their prerequisites satisfy delivery.

### Resource reservations during an external wait

When the queue parks a PRD for a recorded decision or external prerequisite, MACC keeps the worker assignment and its local changes. Once the worker is idle and the session lease is clear, independent tasks can use its execution resources. Dependencies and required PRD completion still apply. Resume recalculates reservations, including those saved by earlier releases.

Within the active PRD, two failed tasks can keep separate worktrees that require the same execution resources. MACC waits for the performer group to exit and checks session leases before reuse. An eligible retry reacquires its exclusive resources when claimed. A task that exhausted its attempts keeps its changes and remains blocked.

`MACC-PRD-RESOURCE-WAIT` identifies an ownership conflict. Inspect the resource, owning task and run log before resuming. The supervisor can recheck old reservations and restart eligible work under the configured restart policy. This does not reset retry counts, clear decisions or mark dependencies as delivered.

Use `retained_resources` on a task to specify which of its `exclusive_resources` must stay reserved while parked. An empty list releases all execution resources during that wait.

```json
{
  "id": "VERIFY",
  "exclusive_resources": ["test-device-01", "documentation"],
  "retained_resources": ["test-device-01"]
}
```

If the field is omitted, MACC keeps names containing a whole component such as `device`, `lab`, `hardware`, `fixture`, `bench`, `tablet` or `phone` (case-insensitive, separated by non-alphanumeric characters). List any other dedicated equipment explicitly. A retained reservation identifies the owning task in the dispatch diagnostic. The task must reacquire all its exclusive resources to resume execution.

### Session contention and interrupted fixes

Checkpoint preparation and session acquisition wait for the project lock in three windows of 8, 16 and 32 seconds. Only lock acquisition repeats. If all three windows expire, `MACC_SESSION_AUTHORITY_BUSY` identifies the operation and last observed holder. No model acknowledgement is due before a provider starts. For a retained development attempt, use `macc coordinator resume` once the store is available.

The latest observations live beside `.macc/state/tool-sessions.json.lock`. The suffixes `.owner`, `.wait` and `.slow` record the last holder, retry and hold of at least two seconds respectively. These observations can outlive a process. Do not remove the lock file to force a retry.

A fix that resolves a merge in a managed worker can finish its checkpoint before the coordinator commits the resolution. MACC checks the worker, the original revision, the integration parent and the index. If an earlier runner stopped at this step, supervisor recovery can preserve the resolution in a local commit and resume the fix against the latest base. A local recovery commit grants no approval or delivery credit. Unresolved index entries require reconciliation.

## Review and acceptance

```sh
macc coordinator prds check
macc coordinator prds status
# Only for an intended change that needs explicit acceptance:
macc coordinator prds reset
# Non-interactive acceptance:
macc coordinator prds reset --confirm
macc coordinator sync
```

CLI reset explains the action and requires confirmation. The TUI queue editor retains its reset confirmation. In the Web launch dialog, **Review PRD queue change…** shows additions/removals/modifications and the old completion count. Acceptance requires a checkbox and pins the accepted PRD fingerprints; its revision must still match the saved progress, configuration and current PRD fingerprints. It resets progress without launching work, then refreshes launch conditions. Ownership checks and runtime/workspace guards still apply. Unfinished tasks outside the next PRD prevent registry replacement even after explicit acceptance.

API: `GET /api/v1/coordinator/prd-queue`; `POST /api/v1/coordinator/prd-queue/accept` with `{ "revision": "...", "confirmed": true }`. The POST requires the existing project owner gate.

### After editing a registered PRD

When `sync` detects a manual edit to a registered plan, it names the file, affected tasks and changed fields. In a terminal, `sync` shows the proposed values and asks for confirmation. Answer `y` to save the reviewed revision and continue syncing. Press Enter to keep the edit for later. Use `--no-interactive` to disable prompting or `--interactive` to request it explicitly. For a separate review, copy the `macc decisions graph reconcile-file --plan …` command from the error to preview the proposed revision. Review the operations, then run the confirmation command printed in `next`. If the file or plan changes in the meantime, generate a fresh preview. Projects using signed approval also require an attestation for the displayed challenge.

For manually integrated work with an outstanding external qualification, `sync` and `resume` can review a transfer between two queued PRDs. Replace one acceptance criterion on the blocked task, naming the later task, and append its qualification criterion to that later task. The preview identifies the integrated commit, open intervention and both contract edits. Approval records the deferral, updates both fingerprints at the current queue position and continues recovery. The target still requires validation. A separate `reconcile-file --confirm` records the transfer and prints the resume command.

After confirmation, run `macc coordinator sync`. The revision preserves the edited file's formatting. Existing delivery and task-state guards still apply. Use `prds reset` for queue progress and fresh task IDs for new contracts.

### PRD changes written by an approved decision

MACC commits the approved PRD in a dedicated editor worktree and integrates that commit into the configured local reference branch. The decision journal records the editor commit SHA. When a local edit prevents publication, preserve the edit and resolve the conflict, then run `macc decisions recover`. Recovery reuses the recorded commit and verifies the PRD contents before acknowledging the revision.

## History and diagnostics

Before automatic transitions and explicit resets, MACC writes a UUID generation under `.macc/state/prd-queue-history/`: previous progress, current registry, available per-PRD completion/transition registries and transition metadata. Completed-index files can then be reused by the next series without overwriting the archived proofs. Existing external delivery dependencies are preserved. Referenced commit identities and worktree metadata remain in the snapshots; this operation never resets files, deletes branches or performs a merge.

`MACC-PRD-QUEUE-TRANSITION` identifies changes needing attention. The CLI prints its actionable error once. The supervisor treats it as queue/configuration review, without paid AI diagnosis or an application source repair; queue/configuration changes update its waiting evidence.

No database schema migration is needed. Existing progress files remain readable. Existing projects with incomplete historical completion snapshots may need explicit review/reset once. This does not waive delivery gates or authorize destruction of retained work.
