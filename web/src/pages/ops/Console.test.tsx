import { act, render, screen } from '@testing-library/react';
import { MemoryRouter } from 'react-router-dom';
import { expect, it, vi } from 'vitest';
import { useCoordinatorStore } from '../../store';
import Console from './Console';

vi.mock('../../api/client', () => ({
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
