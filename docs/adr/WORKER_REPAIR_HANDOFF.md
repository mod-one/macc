# Returning a supervisor correction to its worker

## Context

A worker can retain a partial delivery after its execution budget is spent.
Publishing a repair that overlaps that delivery could import unreviewed changes.
A path collision alone cannot tell whether two edits conflict.

## Decision

Pin the original HEAD, index and non-ignored content before replay. Use Git
objects and temporary checkouts to reconcile each side with the current
reference. Merge the staged supervisor correction and the worker snapshot
using that reference as their common parent. Limit conflict resolution to
the listed text files in a disposable checkout. Validate the result in a
private checkout with the reconciled worker snapshot as HEAD. This makes the staged diff show the exact correction
to the independent verifier. Preserve the resulting tree identity through the
native unblock service and check the recorded task revision under coordination
and worktree locks. Keep recovery refs for the previous worker content and index.

Only a changed candidate with one eligible owner can be returned through this
path. A worker handoff publishes no application commit, grants no review verdict
and satisfies no approval. Ordinary publication retains its overlap guard.

## Consequences

The validation checkout needs enough disk space for the retained content.
Ignored dependencies and local device evidence stay in the original worktree.
A failed validation, unresolved conflict, concurrent branch update or ambiguous owner leaves the
worker available for reconciliation. The worker must rerun candidate-specific
acceptance checks after handoff.
