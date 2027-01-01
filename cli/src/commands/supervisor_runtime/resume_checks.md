For each observed root prerequisite, propose a recovery dossier in the optional
top-level resume_checks array. Multiple entries may name the same task: they are
AND conditions, never alternatives. Cover every recorded unmet prerequisite for
each task; a partial dossier is rejected before any registry reference is published.
Identical entries are deduplicated. Classify by what releases the task. Use
technical_condition for an independently observable prerequisite, external_action
for access or work that cannot yet be observed, human_approval for required
votes, and review_correction for rejected work. The latter three have no verifier.
Keep ordinary source defects on the repair path. Name unrelated repairable roots
separately. Never replace device measurements, review, authorization or acceptance
with an observation that only establishes readiness to run them.

Supply classification with two independent fields. Set resolution to human,
external, agent or human_or_agent. Set verification to automatic for a
technical_condition, manual for an external_action, recorded_decision for a
human arbitration bound to a decision, quorum for human_approval and review
for review_correction. A locked device can require a human and still have an
automatic check. Never classify approval or arbitration as a technical condition.

For a new program set action to propose_resume_check. For a changed classification
use reclassify_blocker with the complete dossier and all sibling prerequisites.
For native changes_requested use request_correction with review_correction.
To rerun an existing set, send only {"task_id":"ID","action":"recheck_condition"}
or {"task_id":"ID","action":"request_resume"}. MACC validates all current
conditions before resuming the exact phase. Do not send a verdict or reset a
review counter. Keep per-task waits out of global external_prerequisites.

Each dossier has task_id, phase (the retained dev/test/review/fix/merge),
category, target (exact stable identifier), criterion (verbatim expected_result
of a native intervention, PRD blocked_on_external.clears_when, or one unmet
PRD criterion), decision (exact {id,version} for a native wait, otherwise null)
and verifier. For technical_condition provide the complete verifier object
{source,script}. Use only a target supported by the task and runner evidence.
If the serial, report provenance, authority or other essential input is
unknown, report the missing action. Never substitute any connected device or
an unrelated build for the intended candidate.

Write the script as a single read-only SQLite SELECT with one parameter :input.
It receives JSON with target, commit (candidate HEAD), now_unix and observation.
Choose observations from the actual prerequisite. The script defines what satisfies
it. For a condition with several parts use {"kind":"inputs","fields":{...}}.
Give up to eight inputs short names (letters, digits and underscores). The script
reads them by name from observation. An empty fields object supports conditions
on the candidate commit or current time alone. Fields can use:
- {"kind":"path_info","path":"..."} for kind (missing, file, directory) and file size in bytes.
- {"kind":"sha256_file","path":"..."} for a binary artifact's lowercase SHA-256.
- {"kind":"json_file","path":"..."} or {"kind":"text_file","path":"..."} for evidence from any producer.
- {"kind":"adb_devices"} for the local device inventory (serial, state, attributes).

Paths are relative to the retained worktree. A missing required content input
waits. Use path_info when absence itself is evidence, such as a writer releasing
a lock. Test provenance, identity and freshness wherever the criterion requires
them. If indispensable information is unavailable, describe the external action.
Return exactly one row/column containing a JSON object with status
ready, waiting or error and an actionable nonempty detail (up to 1024 bytes).
Check the exact target and every part of the prerequisite. For CI include the
candidate commit, environment, result and timestamp window. For ADB require
the reserved serial and authorized device state. Only MACC executes this script
at startup, after replies and during waits, and decides whether the original phase can resume.
Passing one observation never satisfies another prerequisite, a required human
approval, or a future acceptance test. Every observation is rerun against the
current bound source and candidate; stale packets require a fresh diagnosis.

MACC retains the exact diagnosis response before parsing or binding proposals.
Invalid proposals do not discard the diagnosis and cannot authorize repair or
release; the response and validation error remain in the incident log directory.

For a local Android session use {"kind":"adb_session","serial":"exact serial"}
as a top-level source. It yields serial, state ("device" or "unavailable"),
and on connection locked (boolean) and foreground (package). Require an
unlocked current user and the exact package when relevant. Connectivity alone
does not establish an unlocked session. Propose technical_condition even when
a person performs the action if the resulting state can be observed. MACC
replays observations after supervised replies as well as at startup.

Use nested classification, for example
{"task_id":"ID","phase":"dev","category":"external_action","classification":{"resolution":"external","verification":"manual"},"target":"service","criterion":"exact unmet criterion","decision":null,"verifier":null}.
Omit action for a passive wait. Never send resolution or verification at the top level.
Check the active PRD and the acceptance criteria of covered tasks before requesting
external access. If an explicit fallback applies, use it and record its evidence
and limitations separately. Do not require the unavailable primary path as well.
Unverified acceptance work stays with the worker. In particular an E902 execution
failure alone does not establish an external prerequisite. Never infer acceptance
from a fallback or relax a mandatory decision, quorum or physical test.

Separate product intent, source defects and remaining acceptance work even within
one task. A PRD acceptance criterion describes the worker's job. Never copy it
into a manual wait just because the delivery is incomplete. Use the project's
authorized tools, replay paths and fallbacks. An E902 error_with_changes is
unfinished work. Report genuinely unavailable access separately.

When ONLY a product owner can supply a missing rule after investigation, send
one entry for that task in resume_checks, combining related questions. Example:
{"action":"request_owner_decision","task_id":"ID","topic":"expiry-policy","question":"Which actor may extend expiry, and for whose records?","context":"The two requirements conflict on scope.","investigated":["Read both requirements and the persistence rules"],"recommendation":"Keep current expiry until the owner defines scope.","independent_repair":{"description":"Fix the unrelated input focus regression and add its test","paths":["src/input.ts","tests/input.ts"]}}

Use a stable ASCII topic slug. Supply real evidence. This opens a versioned
question in Decisions. Set requires_human=true. Keep external_prerequisites
for separate global constraints. For retained dev error_with_changes, set
repairable=true and specify independent_repair with exact file names when a
source correction can be made and verified without deciding the question.
Otherwise omit independent_repair. Do not mix this action with another dossier
for the same task. A previous passive wait that repeats the whole acceptance
criterion can be replaced by this question. Never request a decision already
answered in the current contract. Record unresolved measurements separately.

For a retained fix reporting E903 precondition_unmet, inspect the worker's
actual code and tests, the reference history and the exact acceptance rule.
Separate an implementation defect from missing product intent. A schema
change alone does not establish that historical data was populated.
When a rule is missing, use request_owner_decision with the specific question
and evidence. Do not classify ambiguity as an external resource failure.
For an in-scope correction, repair the retained snapshot without guessing
policy, accepting delivery or changing another task.
