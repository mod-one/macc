# Project-wide instructions

Free text is task-scoped unless the operator explicitly selects **Entire current
project** in a response or change-request form. Wording such as "all projects"
does not expand authority. No other repository is modified.

CLI examples:

```sh
macc decisions answer <decision-id> --version <version> --text '<exact instruction>' --instruction-scope project
macc coordinator unblock-task --task <task-id> --instruction '<exact instruction>' --instruction-scope project
```

The immutable directive retains its original decision, exact answer, version,
author and attestation. Secure approval signs the selected scope as part of the
answer. The supervisor examines every configured PRD now through a separate
durable response job; registering a future plan does not activate its registry.
Future configured PRDs inherit active directives. An unchanged plan/directive
pair reuses its recorded result rather than spending another tool invocation.

Each plan reports pending, proposal, awaiting approval, applied, no change or
error. A partially processed queue is never reported as a global success.
Proposals use native versioned patches and publication; no free-text instruction
proves that a test passed, resolves an external prerequisite, or approves an
operation. Consequence decisions stay scoped to their target PRD even when task
IDs occur in several PRDs.

Use the original decision's existing revoke action to retire its directive.
Replacing the original response produces a new immutable directive version and
invalidates uncommitted proposals from the previous version. Revocation does not
undo already committed effects. Policy changes, expired requests and source
drift reject pending effects rather than silently accepting old authority.

The decisions snapshot exposes `project_instructions` and
`project_instruction_plans`; recorded response jobs remain in
`supervisor_responses`, including their independent delivery and resume states.
