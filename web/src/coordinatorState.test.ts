import { expect, it } from 'vitest';
import type { ApiCoordinatorStatus } from './api/models';
import { coordinatorActionUnavailable, coordinatorDisplay } from './coordinatorState';

const idle: ApiCoordinatorStatus = {
  total: 3, todo: 3, active: 0, blocked: 0, merged: 0, paused: false,
  pause_reason: null, pause_task_id: null, pause_phase: null,
  latest_error: null, failure_report: null, running: false,
};

it('disables launch and manual maintenance while a run is alive with no active tasks', () => {
  const running = { ...idle, running: true };
  expect(coordinatorDisplay(running).label).toBe('Running');
  for (const action of ['run', 'dispatch', 'advance', 'reconcile', 'sync', 'cleanup'] as const) {
    expect(coordinatorActionUnavailable(action, running)).toBeDefined();
  }
  expect(coordinatorActionUnavailable('stop', running)).toBeUndefined();
  expect(coordinatorActionUnavailable('resume', running)).toBeUndefined();
});

it('keeps resume available while paused and does not infer a live process from retained tasks', () => {
  const paused = { ...idle, paused: true, active: 1 };
  expect(coordinatorDisplay(paused).label).toBe('Paused');
  expect(coordinatorActionUnavailable('run', paused)).toMatch(/Resume/);
  expect(coordinatorActionUnavailable('stop', paused)).toBeDefined();
  expect(coordinatorActionUnavailable('resume', paused)).toBeUndefined();

  const stopped = { ...paused, paused: false, last_run_status: 'stopped' };
  expect(coordinatorDisplay(stopped).label).toBe('Stopped');
  expect(coordinatorActionUnavailable('run', stopped)).toBeUndefined();
});

it('supports old API responses and waits for initial status', () => {
  expect(coordinatorDisplay({ ...idle, running: undefined, active: 1 }).label).toBe('Running');
  expect(coordinatorActionUnavailable('run', null)).toBeDefined();
});
