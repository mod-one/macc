# Development commit and review recovery

The provider closes its development checkpoint before the performer commits.
The phase driver reconciles that checkpoint before the next phase. Publication
requires a matching task, run, epoch, claim, worker branch and commit event,
a clean direct child of the recorded revision, the same content inventory
and unchanged authority. The published checkpoint records the claim so a
restart can finish updating the registry without creating a second checkpoint.

Native phase ownership spans the registry launch intent through collection.
A concurrent decision sync can still record a pending decision. It defers
idle recovery while this task owns its phase. An expired session lease may
be reclaimed only after confirming that its owner is absent.

On restart, paired native dispatch and output records identify the attempt.
The driver reconciles the reservation against recorded starts. Ambiguous
reservations remain charged. Legacy suspended evidence can account for a
single reserved invocation but cannot authorize a verdict. Only a verified
terminal result can continue through the existing decision and Git postchecks.
No session identifier authorizes another provider call. The response readiness
indicator reports delivery checks independently of a later operational stop.

See [review limits](../REVIEW_CYCLES.md) for the operator policy.
