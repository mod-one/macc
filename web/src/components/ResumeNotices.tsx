import { Link, useSearchParams } from 'react-router-dom';
import type { DecisionSnapshot } from '../api/decisions';
import type { ApiCoordinatorStatus } from '../api/models';
import { responseParams, scopedResume, type ResumeRefusal } from '../resumeSummary';
import { RetainedReviewPath } from './RetainedReviewPath';

function Notice({ item, snapshot }: { item: ResumeRefusal; snapshot?: DecisionSnapshot | null }) {
  const linked = 'run_id' in item;
  const review = linked ? item.needs_review : item.status === 'needs_review';
  const job = snapshot?.supervisor_responses?.find(row => row.id === item.job_id && row.plan_id === item.plan_id);
  const binding = review && job?.resume?.find(row =>
    row.plan_id === item.plan_id && row.task_id === item.task_id && row.status === 'needs_review' &&
    (linked ? row.origin_run_id === item.run_id && row.origin_epoch === item.epoch :
      row.origin_run_id == null && row.origin_epoch == null && row.origin_claim_id == null &&
      row.checkpoint_id === item.checkpoint_id && row.checked_at === item.checked_at));
  const scope = item.impact === 'coordinator' ? 'Coordinator start blocked' : 'Worker only';
  const label = linked ? 'Current resume refusal' : 'Unlinked response';
  return (
    <section aria-label={label} className="mb-3 space-y-1 rounded-md border border-[var(--warning)] p-3 text-sm [overflow-wrap:anywhere]">
      <strong className="text-[var(--warning)]">{label} · {scope}</strong>
      {!linked && <p>No recorded origin. This check cannot be attributed to the displayed stop.</p>}
      <p>{item.task_id} · Plan {item.plan_id} · Response <code>{item.job_id}</code></p>
      {linked
        ? <p>Run {item.run_id} · Epoch {item.epoch}</p>
        : <p>{item.status.replaceAll('_', ' ')}{item.checked_at && <> · Checked {item.checked_at}</>}</p>}
      {!linked && item.checkpoint_id && <p>Checkpoint <code>{item.checkpoint_id}</code></p>}
      <p className="whitespace-pre-wrap">{item.reason}</p>
      {job && <p>Decision {job.decision_id} · Answer v{job.answer_version} · Recorded {job.recorded_at}</p>}
      {binding && binding.checkpoint_id && binding.review_sha256 && (
        <div>
          {linked && <p>Checkpoint <code>{binding.checkpoint_id}</code></p>}
          <p>SHA-256 <code>{binding.review_sha256}</code></p>
        </div>
      )}
      {review && <RetainedReviewPath />}
      {snapshot === undefined && (
        <Link className="text-[var(--accent)] underline" to={`/ops/inbox/decisions?${responseParams(item)}`}>
          {review ? 'Open retained review instructions' : 'Inspect response'} · {item.task_id}
        </Link>
      )}
    </section>
  );
}

export function ResumeNotices({ rows }: { rows: ResumeRefusal[] }) {
  return <>{rows.map(item => <Notice key={responseParams(item).toString()} item={item} />)}</>;
}

// Applied answers need not appear in the list of pending human decisions.
// Resolve links only against the latest scoped summary, never URL-supplied advice.
export function InboxResumeDetail({ status, snapshot }: {
  status: ApiCoordinatorStatus | null;
  snapshot: DecisionSnapshot | null;
}) {
  const [params] = useSearchParams();
  if (!params.has('response')) return null;
  if (!status) return <p role="status">Loading response…</p>;
  const item = scopedResume(status)?.rows.find(row => {
    const target = responseParams(row);
    return ['plan', 'task', 'response', 'run', 'epoch', 'origin'].every(key => params.get(key) === target.get(key));
  });
  return item ? <Notice item={item} snapshot={snapshot} /> :
    <p role="status">This response no longer matches the current summary. Check the coordinator console.</p>;
}
