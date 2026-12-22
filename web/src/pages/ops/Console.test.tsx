import { act, render, screen } from '@testing-library/react';
import { MemoryRouter } from 'react-router-dom';
import { expect, it, vi } from 'vitest';
import { useCoordinatorStore } from '../../store';
import Console from './Console';
import { getSnapshot } from '../../api/client';

vi.mock('../../api/client', () => ({
  getSnapshot: vi.fn().mockResolvedValue({ supervisor: null }),
  getRegistryTasks: vi.fn().mockResolvedValue([]),
  getWorktrees: vi.fn().mockResolvedValue([]),
}));
vi.mock('../../stores/ownershipStore', () => ({ useIsOwner: () => true }));
vi.mock('../../components/ToolCooldownPanel', () => ({ ToolCooldownPanel: () => null }));
vi.mock('../../components/TakeoverNotificationToast', () => ({ TakeoverNotificationToast: () => null }));

it('updates the controls when a live run with no workers stops', async () => {
  const running = {
    total: 1, todo: 1, active: 0, blocked: 0, merged: 0,
    running: true, paused: false, pause_reason: null, pause_task_id: null, pause_phase: null,
    latest_error: null, failure_report: null,
  };
  useCoordinatorStore.setState({ status: running });
  await act(async () => { render(<Console />, { wrapper: MemoryRouter }); });

  expect(screen.getByRole('heading', { name: 'Running' })).toBeVisible();
  expect(screen.getByRole('button', { name: 'Run coordinator' })).toBeDisabled();
  expect(screen.getByRole('button', { name: 'Stop' })).toBeEnabled();
  expect(screen.getByRole('button', { name: 'Signal resume' })).toBeEnabled();

  act(() => useCoordinatorStore.setState({ status: { ...running, running: false, last_run_status: 'stopped' } }));
  expect(screen.getByRole('heading', { name: 'Stopped' })).toBeVisible();
  expect(screen.getByRole('button', { name: 'Run coordinator' })).toBeEnabled();
  expect(screen.getByRole('button', { name: 'Stop' })).toBeDisabled();
});

it.each(['response', 'repair'] as const)('shows a live supervisor %s without workers', async (kind) => {
  vi.mocked(getSnapshot, { partial: true }).mockResolvedValueOnce({
    supervisor: {
      kind, active: true, running: true, status: 'processing', task_ids: ['T-10'],
      tool: 'fixture', activity: 'Checking retained work', findings: [], attempt: 1,
      incident_id: 'incident-1', started_at: null, phase_started_at: null,
      diagnosis: null, reason: null, next_action: null, target_branch: null,
      worktree: null, log_dir: null,
    },
  });
  render(<Console />, { wrapper: MemoryRouter });
  const row = await screen.findByTestId('supervisor-row');
  expect(row).toHaveTextContent(`${kind} T-10`);
  expect(row).toHaveTextContent('Checking retained work');
  expect(screen.queryByText('No active workers.')).not.toBeInTheDocument();
});
