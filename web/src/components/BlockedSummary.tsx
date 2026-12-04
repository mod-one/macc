import type { ApiBlockedBreakdown } from '../api/models';

/** Render backend attribution, never infer roots from messages in the browser. */
export function BlockedSummary({ breakdown }: { breakdown: ApiBlockedBreakdown }) {
  return (
    <p className="text-xs text-[var(--text-secondary)]" data-testid="blocked-breakdown">
      {breakdown.roots} root block(s), {breakdown.external_waits} external wait(s), {breakdown.dependents} dependent task(s)
    </p>
  );
}
