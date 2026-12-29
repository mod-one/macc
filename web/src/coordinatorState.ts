import type { ApiCoordinatorAction, ApiCoordinatorStatus } from './api/models';

export function coordinatorIsRunning(status: ApiCoordinatorStatus | null): boolean {
  if (!status) return false;
  // Older servers only expose the last run and the task counts.
  return status.running ?? (status.last_run_status === 'running' || status.active > 0);
}

/** Landing route: live view while a coordinator or supervisor is at work. */
export function startPath(status: ApiCoordinatorStatus | null): string {
  return status && (coordinatorIsRunning(status) || status.supervisor_running) ? '/ops/live' : '/welcome';
}

export function coordinatorDisplay(status: ApiCoordinatorStatus | null) {
  if (!status) return { label: 'Unknown', tone: 'todo' as const };
  if (status.paused) return { label: 'Paused', tone: 'paused' as const, title: status.pause_reason ?? undefined };
  if (coordinatorIsRunning(status)) return { label: 'Running', tone: 'active' as const };

  const title = status.last_run_stop_reason;
  switch (status.last_run_status) {
    case 'blocked': return { label: 'Blocked', tone: 'failed' as const, title };
    case 'failed':
    case 'crashed': return { label: 'Stopped (error)', tone: 'failed' as const, title };
    case 'stopped':
    case 'stopped_by_user':
    case 'force_stopping': return { label: 'Stopped', tone: 'todo' as const, title };
    case 'success': return { label: 'Completed', tone: 'merged' as const, title };
    default:
      return status.blocked > 0
        ? { label: 'Blocked', tone: 'failed' as const }
        : { label: 'Idle', tone: 'todo' as const };
  }
}

export function coordinatorActionUnavailable(
  action: ApiCoordinatorAction,
  status: ApiCoordinatorStatus | null,
): string | undefined {
  if (!status) return 'Waiting for coordinator status.';
  const running = coordinatorIsRunning(status);
  switch (action) {
    case 'run':
      if (running) return 'The coordinator is already running.';
      if (status.paused) return 'Use Resume to continue the paused run.';
      return;
    case 'stop':
      if (!running) return 'The coordinator is stopped.';
      return;
    case 'dispatch':
    case 'advance':
    case 'reconcile':
    case 'sync':
    case 'cleanup':
      if (running) return 'Available when the coordinator is stopped.';
      return;
    default:
      return;
  }
}
