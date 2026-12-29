import type { ApiCoordinatorStatus, ApiResumeBlocker, ApiUnlinkedResume } from './api/models';
import { coordinatorIsRunning } from './coordinatorState';

export type ResumeRefusal = ApiResumeBlocker | ApiUnlinkedResume;

// Core verifies claim and decision authority. Never join a project-wide live
// supervisor row to the last stop by task name, even on older servers.
export function scopedResume(status: ApiCoordinatorStatus | null) {
  const summary = status?.last_run_summary;
  if (!summary?.plan_id || !summary.task_id || coordinatorIsRunning(status) ||
      !['blocked', 'paused', 'failed', 'crashed'].includes(summary.status)) return null;

  const matches = (item: ResumeRefusal) => item.plan_id === summary.plan_id &&
    item.task_id === summary.task_id && !!item.job_id &&
    (item.impact === 'coordinator' || item.impact === 'worker');
  const item = summary.resume_blocker;
  const linked = item && matches(item) && summary.run_id && item.run_id === summary.run_id &&
    Number.isSafeInteger(summary.epoch) && item.epoch === summary.epoch ? item : null;
  const unlinked = (summary.unlinked_responses ?? []).filter(row => matches(row) && !('run_id' in row));
  if (!linked && !unlinked.length) return null;
  return { linked, rows: linked ? [linked, ...unlinked] : unlinked };
}

export function responseParams(item: ResumeRefusal) {
  const params = new URLSearchParams({
    plan: item.plan_id, task: item.task_id, response: item.job_id,
  });
  if ('run_id' in item) {
    params.set('run', item.run_id);
    params.set('epoch', String(item.epoch));
  } else {
    params.set('origin', 'unlinked');
  }
  return params;
}
