# P0-C: task checkpoints and session rotation

## Ownership and boundaries

`core::session_store::checkpoints` owns provider-neutral task context. It uses the
same canonical `.macc/memory.db`, authority lock, transactional writes and private
consistent backups as P0-B. The coordinator runtime remains authoritative for task
states, review cycles, approval, testing and merge. A checkpoint never completes a
task, satisfies dependencies, creates a commit or changes Git files.

The module separates the typed record, Git/source inspection, schema rollout,
persistence and invocation lifecycle. Shared adapter runners call the local
`macc session-store` transport; no provider-name dispatch or undocumented native
compaction commands are introduced.

Checkpoints are active on newly migrated SQLite stores. Existing P0-B SQLite
stores retain their previous behavior until an explicit checkpoint schema
upgrade. JSON projects retain P0-A behavior. Stop coordinator, supervisor and
runners before the reviewed upgrade; it creates a SQLite-consistent backup first.
The checkpoint schema has its own additive version (`checkpoint_schema_version=1`)
and does not replace or downgrade the P0-B ownership schema.

## Record and evidence

Each immutable, checksummed `task_checkpoints` row includes:

- Project UUID, task, semantic role, tool, phase, canonical execution root and branch.
- Git HEAD, content digest and a separate combined index/content digest. Partially
  staged changes, unstaged edits, deleted files and untracked nonignored files
  contribute to evidence. Runtime `.macc/` files and `worktree.prd.json` are
  excluded from the implementation-content digest.
- The mandatory scoped PRD task plus global constraints and source policies.
  Mutable dispatch/review fields are excluded from its source hash. Explicit
  task `source_refs`, `spec_files` and `references` file arrays are pinned by hash;
  references outside the execution root are rejected. Remote/log/PRD references
  remain references, not fetched content.
- Acceptance IDs (existing IDs or stable ordinal labels within the pinned PRD),
  changed files, remaining work, decisions, test results, blocking issues, review
  evidence, source/memory references and next action.
- Schema/source validation and a reason. Narrative fields are deterministic.
  Unobserved test commands are labelled `not_observed`; provider exit success is
  never converted into passing acceptance tests or delivered work.

Current checkpoint generation does not synthesize semantic completed steps from
conversation logs. It preserves current Git evidence and unresolved outcomes and
asks the next invocation to revalidate criteria. The normalized provider outcome
and current coordinator review/error evidence survive continuation. No raw
provider transcript is imported. Known secret patterns and credential keys are
redacted before persistence or display; this is defense in depth, not permission
to put secrets in a PRD.

A record exceeding its configured byte budget fails explicitly. Mandatory task
criteria are never silently truncated. The Git reader rejects non-UTF8 names,
submodules/special files, inventories above 100,000 files and individual files
above 64 MiB; these need operator reconciliation or a future dedicated evidence
adapter. Ignored build outputs are outside the implementation digest.

## Invocation lifecycle

1. The shared SQLite runner prepares a checkpoint before acquiring a provider
   lease. It verifies repository membership, task sources, branch and retained
   worktree. No other lease may own that execution root.
2. An unchanged task/role/tool/configuration resumes the eligible P0-B transcript.
   A tool/configuration change or the invocation limit rotates eligible old
   transcripts, preserving lineage and all Git work. Switching back to a prior
   tool also starts a fresh transcript; transcripts are never portable.
3. Acquire compares the captured context inside the lease transaction, preventing
   a stale context handle from being transplanted to another task or Git state.
4. The invocation receives the checkpoint plus its normal task/phase prompt.
   A fresh provider session must emit:
   `MACC_CHECKPOINT_ACK: <checkpoint-id> task=<task-id> phase=<phase>`.
   Plain text and text contained in JSON/JSONL are accepted. Missing
   acknowledgement prevents accepting a successful invocation and retires that
   transcript. Nonzero/quota failures retain their original failure semantics.
5. After provider exit, a fenced checkpoint write records current Git evidence and
   outcome before lease release. Signal cleanup stops the provider, captures an
   interrupted checkpoint where possible, and retires the transcript.

Preparation, acquisition and finish reserve the task and execution worktree
before reading file contents. The same reservation protects the source worker
for a detached merge repair. During hashing, other tasks may publish checkpoints
and the owner may renew its lease. O2 uses the same captured context for its
freshness preflight. Publication rechecks the active checkpoint, authority,
attempt, decision binding, session policy, Git references, index and file
identities, including ignored specifications. A change discards the pending
capture. Finish also checks the original lease token and generation again.

### Measuring publication cost

The final Git check under session authority still scales with inventory size.
From 256 paths per checkout, up to four readers collect file identities.
MACC hashes every result in the original sorted order. If a reader cannot
start, the caller checks its entire slice. Unlocked scans remain serial within
each task so concurrent captures do not multiply their reader counts.

Debug events named `Session authority publication` distinguish
`checkpoint-prepare`, `session-acquire`, `checkpoint-finish` and
`checkpoint-apply`. Compare `held_us` (lock hold excluding acquisition wait)
with `stamp_us` (final Git inventory checks), `path_count` (inventory entries
outside `.macc/`) and `index_bytes` (Git stage listing size). Apply totals
include both checkouts when they differ. Explicit ignored references are
checked separately. Holds of at least two seconds also update the single
`.macc/state/tool-sessions.json.lock.slow` diagnostic with `held_ms` and
the publication metrics. A timing event does not imply a successful commit.

Run the opt-in measurement on the filesystem of interest by setting
`TMPDIR` to a writable directory there. It uses disposable Git repositories
and compares one and four readers with both native latency and an additional
1 ms delay per final file identity read. Use the zero-delay samples to assess
the local filesystem. The injected delay only models metadata latency.

```sh
cargo test --locked -p macc-core --lib measure_publication_by_path_count -- --ignored --nocapture
```

The table gives median lock hold times in milliseconds for three runs on
local Linux ext4 using the Rust test profile. The repositories contained
indexed and untracked paths. Each column pair compares the same publication
with one or four readers. The delay applies only to final file identity reads.

| Paths | Publication | Local, 1 | Local, 4 | +1 ms, 1 | +1 ms, 4 |
|---:|---|---:|---:|---:|---:|
| 256 | Prepare | 63.2 | 48.8 | 354.8 | 122.8 |
| 256 | Acquire | 51.4 | 53.6 | 356.3 | 122.4 |
| 256 | Finish | 66.9 | 56.1 | 364.3 | 136.3 |
| 256 | Apply | 50.4 | 56.8 | 344.7 | 127.4 |
| 2,048 | Prepare | 103.3 | 101.4 | 2,460.4 | 725.3 |
| 2,048 | Acquire | 96.0 | 89.3 | 2,396.1 | 648.4 |
| 2,048 | Finish | 113.4 | 120.1 | 2,442.5 | 670.1 |
| 2,048 | Apply | 110.1 | 108.3 | 2,448.7 | 687.2 |

Overlapping reads reduced the simulated latency cost. Local timings varied
in both directions. These measurements do not predict production throughput
or bound the hold time on a filesystem that serializes requests.

### Ownership during capture

Ownership lookups and supervisor evidence revisions use short read-only SQLite
snapshots. They see committed evidence and cannot authorize execution. If
checkpoint access is temporarily busy, the response stays applied and reports
`waiting_resource`. The next launch check retries the observation. Independent
roots remain eligible under the normal dependency rules.

A decision submitted during execution must not prevent this final capture or
the recording of the provider session ID. Both use the current lease and fencing
generation. The checkpoint retains the decision binding actually used by that
invocation; `validation.capture` separately records whether fresh authority is
needed and the precise refusal (for example `DM_PENDING`). Saving evidence is
not permission to continue or acceptance of the result. Acquire, heartbeat and
resume still enforce current decisions. A clean provider exit with a verified
acknowledgement can release its transcript without inventing a session failure;
an interrupted or unverified provider remains ineligible.

An approved native plan revision and changed worker bytes are separate checks.
The recorded supervisor proposal may authorize the exact contract transition,
but it cannot authorize unrelated file changes. Missing final capture or changed
retained content requires an explicit current-digest-bound worktree review;
the original checkpoint and source history remain intact. A successful preview
does not publish the reconciliation or start a worker.

Dispatch and recovery use the same scoped PRD for each graph revision.
Device sessions include the validation contracts for the task, dependencies
and covered tasks, plus the Android flag where applicable. When reconciliation
writes the revised PRD it also updates the generated-file ownership record
that dispatch checks before launch.

Before replacing `worktree.prd.json`, MACC persists a `scoped_write` intent in
the worker's `.macc/persistent/generated-project-files.json`. It binds the
canonical worker, task, exact old and new SHA-256 digests and source PRD.
An absent old digest denotes creation. For checkpoint recovery the authority
also binds the checkpoint, claim, execution fingerprint and applicable approval
receipt. The old digest stays authoritative until a single inventory update
records the new digest and retires the intent.

After interruption, preview validates the current authority and reports
`scoped_publication_pending` without changing the inventory. Apply can finish
from the exact old bytes or finalize ownership of the exact replacement.
An unrelated edit, lost provenance, changed claim or withdrawn approval
requires reconciliation. Even equivalent JSON with different bytes cannot
establish ownership. A contract written before this protocol and missing
its matching inventory cannot be automatically adopted.

Concurrent launch and supervisor previews disable optional Git writes with
`GIT_OPTIONAL_LOCKS=0`. Worktree diffs and tree construction use a private index
because Git can still refresh cached file metadata during a diff.
Previews share the handoff guard and check for real Git writers before and
after inspection. An active writer leaves the affected task in
`waiting_resource`. MACC leaves Git locks in place.

Before using an observation, the launch gate compares the saved plan, response
and stopped attempt with the inspected snapshot under the decision writer lock.
If another observer updated a resume item, MACC reloads and rechecks that item
outside the lock, even when its own observation did not change. After three
contested inspections, launch returns `resume_observation_changed` with
`MACC-PRD-RESOURCE-WAIT`. A changed answer or task identity requires a new
launch check.

Both preview and apply release the project session lock for content hashing,
retained-file comparisons and inventory preparation. Apply reserves the task
and both the original and assigned worktrees until publication completes.
This lets another task read its checkpoint during a long scan. A conflicting
launch or lease request returns `MACC-PRD-RESOURCE-WAIT` without waiting under
the project lock. The operating system releases reservations on process exit.

Apply captures fresh content even after a successful preview. Before writing,
MACC reacquires the project lock and checks the active checkpoint and validation
state, leases, attempt ownership, plan and decision binding, contract, Git HEAD,
index and file identities. This includes explicit specification references
ignored by Git. A changed input invalidates the capture and requires a fresh
preview. No checkpoint is published on a failed check.

When the reference advances during a decision recovery, MACC pins the worker
content and staged index separately. Before checkout it records the expected
commit, original and merged trees, and both index versions for the retained
claim. Each checkout uses a new private index directory. MACC never removes
a Git lock. A busy worker index or interrupted Git checkout defers the
handoff until the next sync without spending a repair attempt. Sync updates
dependent tasks with the current root cause in the same pass.

A restart can finish a partial checkout when each path matches its recorded
original or intended version and the branch, index and claim still match.
Unexpected edits require reconciliation. Preview leaves the checkout intact.
The Git handoff receipt binds the originating checkpoint and decision context,
the reviewed contract receipt digest, the task, branch, worker, claim and both
Git revisions. A new checkpoint is published against the final checkout
before the task is requeued. Its reconciliation event references the exact
handoff receipt. If startup finds the new HEAD with the old checkpoint, it
may finish that publication only for the recorded index and retained files.
If the checkpoint was already published, startup reuses it without granting
credit for a worker launch. A different descendant cannot substitute for the
verified revision.

The registry records the verified checkpoint and its originating claim.
When dispatch allocates a new claim, it transfers ownership in the same
registry write only if the previous claim, task, phase, branch, worktree and
revision match. Preflight checks that binding and the retained index and
files again. Changing the claim separately invalidates the handoff. The
worker must acknowledge the new checkpoint and decision context before its
work can be accepted.

`SIGKILL`, machine loss or a failed checkpoint write cannot produce a trustworthy
post-invocation record. Existing lease quarantine remains mandatory. Once the
retained worktree is idle, preparation deterministically reconciles changed Git
state against the same branch and pinned sources, preserving objections and
requiring acceptance revalidation. Unexpected content changes rotate the old
transcript. A coordinator-created commit with unchanged file content can retain
the same performer transcript; index/HEAD reconciliation is still recorded.

Source/branch/worktree changes, history rewrites, missing evidence and checksum
mismatches stop invocation for reconciliation. The shared runner reports the
existing `precondition_unmet` contract with concrete conditions; development
stops retrying E903, and native phases check it before any automatic commit. Explicit reconciliation shows prior
and current evidence, requires the reviewed current SHA-256, and checks it again
on Apply. It captures current sources without changing files or treating the old
record as completion. Reconciliation rotates eligible old transcripts.

Adapters without native session resume still use checkpoint ownership and fresh
invocations; no resume syntax or synthetic native capability is assumed.
Changes to mandatory sources during an invocation are retained as evidence but
marked `needs_reconciliation`; they cannot silently replace the prior contract.

Independent reviewers keep a separate role. Development and correction use the
performer role, retain review objections and keep the existing review budget:
one completed rejected review at `max_review_cycles: 1` still permits its
correction and configured validation. WIP commits remain partial delivery.

The low-level ownership `acquire` protocol remains backwards compatible for
non-runner consumers. A supplied checkpoint handle is verified and fenced; MACC's
shared SQLite runner always supplies one when this feature is active. New
invocation integrations must use prepare/acquire/finish together.

## Drain semantics

`coordinator::drain` is shared by stop requests, selection and completion checks.
The snapshot includes claimed/development, testing, review, requested corrections,
PR-open, merge-queued tasks and parked same-worktree continuations. Active
performer/merge jobs hold drain even when their task state has already changed.
A captured task parked back in `todo` remains pending and may resume in its
retained worktree; unrelated tasks cannot dispatch. Terminal/blocked tasks leave
the active set. Missing/corrupt drain evidence requires reconciliation rather than
silently declaring completion. Task failures still follow existing coordinator
blocking semantics; a drain does not convert them into success.

## Configuration and interactive clients

Both clients use the shared typed field catalog and canonical revision-checked
settings transaction:

```yaml
session_management:
  checkpoints:
    max_content_bytes: 16384   # 2048..65536; fail rather than truncate criteria
    rotate_after_uses: 20       # 1..1000; next invocation boundary
```

These settings are editable in **TUI J → Sessions** and **Web Setup → Sessions**,
with validation/preview, Apply, defaults, override removal and stale-draft
protection. Rotation never occurs in the middle of a provider call.

For a retained response marked `needs_review`, press **I** for Inbox, **4** for
Reviews, select the task and press **Enter**. In the recorded decision, **r**
opens its review or the task list for a response covering multiple workers.
The dialog shows the affected scope, checkpoint and SHA-256. Press **d** to
toggle context and Git evidence. **Esc** or **Enter** defers review. **c**
keeps the local work and requests resume after MACC rechecks the response
and digest. A changed or unavailable preview requires a fresh review.
This confirmation leaves task acceptance and the worker ACK outstanding.

In the TUI, press **h** within Sessions for checkpoint inventory and recovery:
Up/Down selects, Enter inspects, **p** previews reconciliation, **a** applies the
reviewed plan, **x** cancels, **u** previews schema upgrade, PageUp/PageDown scrolls.
The Web checkpoint section offers filtering, inspection, upgrade planning and
reviewed reconciliation. Both use core services; mutations retain ownership gates.
Existing session Close remains available to deliberately start a fresh transcript
at the next invocation while keeping checkpoint and session metadata.

```bash
macc session-store upgrade
macc session-store upgrade --apply --expected-sha256 <reviewed-source-hash>
macc session-store checkpoint <checkpoint-id>
macc session-store reconcile <checkpoint-id>
macc session-store reconcile <checkpoint-id> --expected-sha256 <reviewed-current-hash>
```

`checkpoint-prepare` and `checkpoint-finish` are bounded JSON-on-stdin runner
operations. Web uses `GET /api/v1/sessions/checkpoints/{id}` and
`GET/POST /api/v1/sessions/checkpoints/{id}/reconcile`; upgrade reuses the reviewed
`GET/POST /api/v1/sessions/authority/upgrade` contract. Read-only views do not
expose lease tokens. SQLite backups include checkpoints. JSON rollback retains
them in SQLite and its consistent snapshot; JSON execution does not use them.

P0-D [usage accounting](USAGE_TELEMETRY.md) now shares invocation ownership and
checkpoint phase boundaries. Adaptive token-pressure triggers, semantic memory
promotion and native compaction capability probes remain later work packages.


## Integration merge repair

The coordinator's private `<primary-checkout>/.macc/worktree/integration` slot has a dedicated
merge-repair contract. Before invoking its ordinary adapter runner, the merge hook
calls `session-store merge-repair-prepare` with the source task worktree and pinned
base/feature revisions, then explicitly selects role `merge_fix`, phase `merge`.
The checkpoint validates the same Git project, exact integration slot, task ID,
mandatory sources, HEAD ancestry and any MERGE_HEAD against those pinned inputs.
It captures index stages, conflict file content and untracked work; it never stages,
resets or resolves files itself. Successful completion can advance detached HEAD
only to a commit containing both inputs. An ordinary performer cannot opt into
this contract in its normal task worktree.

Interrupted repair evidence remains capturable. Changed mandatory sources require
reviewed reconciliation through the existing checkpoint workflow, which understands
the same pinned repair contract. The manifest is runtime evidence in the private
slot's `.macc/merge-repair.json`; it does not replace lease fencing or grant task
acceptance. No SQLite schema change is required. JSON-mode projects retain their
existing runner path with an explicitly independent merge-repair role.


Merge-hook output is captured in private stdout/stderr log files while the child
runs, avoiding a full-pipe deadlock with verbose agents. Execution is bounded by
its timeout/output limit and terminated as an owned process group. Publishing
requires a successful hook exit and no explicit failure/precondition verdict,
plus a completed conflict-free merge. A commit alone cannot bypass a failed
checkpoint/source validation. Existing successful legacy hooks without markers
remain compatible.

## Finalization headroom

`session_management.checkpoints.max_finish_content_bytes` defaults to 65536 and
is configurable in the shared Sessions catalog (2048..262144; at least the start
limit). The starting checkpoint pins this separate allowance for evidence added
during execution. Initial checkpoints obey `max_content_bytes`. On resumption,
mandatory task context must still fit that limit, while changed paths, retained
objections and outcome evidence use the current `max_finish_content_bytes` budget.
When the changed-file list would exceed the budget, MACC stores the complete JSON
list in `checkpoint_file_inventories` in the same SQLite transaction. The
checkpoint records its count and SHA-256 under `validation.changed_file_inventory`.
Use `macc session-store checkpoint <id> --files` to read the complete verified list.
The Git content digest, required criteria, decisions and review objections stay
in the checkpoint. A reconciliation preview computes the same reference in memory.
Size errors include actual bytes, the budget and the setting to inspect.

A branch change in the same idle execution worktree is recaptured automatically
when the task/specification hashes are unchanged and the current HEAD descends
from the checkpoint revision. MACC records the old/new branches, rotates the
provider session, retains objections and requires acceptance criteria to be
revalidated. Different worktrees, changed specifications and divergent Git
histories still require reviewed reconciliation. Existing checkpoints already
marked `needs_reconciliation` are not silently cleared, including legacy records
whose original reason cannot be established. See [runner reliability](COORDINATOR_RUN_RELIABILITY.md).
