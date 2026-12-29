import { act, fireEvent, render, screen, waitFor } from '@testing-library/react';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { MemoryRouter, Route, Routes, useLocation } from 'react-router-dom';
import { useCoordinatorStore } from '../store';
import { useIsOwner } from '../stores/ownershipStore';
import Layout from './Layout';

vi.mock(import('../stores/ownershipStore'), async (original) => ({
  ...await original(),
  useIsOwner: vi.fn<typeof useIsOwner>(),
}));

vi.mock('./GitGraphPanel', () => ({
  default: () => null,
}));

vi.mock('./GlobalSearch', () => ({
  default: () => null,
}));

vi.mock('../hooks/useNotificationCenter', () => ({
  useNotificationCenter: vi.fn(),
}));

const paused = {
  total: 1, todo: 0, active: 0, blocked: 1, merged: 0, running: false, paused: true,
  pause_reason: 'Awaiting resume', pause_task_id: 'A', pause_phase: 'dev',
  latest_error: null, failure_report: null,
};

beforeEach(() => {
  vi.mocked(useIsOwner).mockReturnValue(true);
  useCoordinatorStore.setState({
    status: paused, isLoadingStatus: false, loadError: null, pendingAction: null,
    // Keep Layout's polling from overwriting the state under test.
    loadStatus: async () => useCoordinatorStore.getState().status,
  });
});

afterEach(() => {
  useCoordinatorStore.setState(useCoordinatorStore.getInitialState(), true);
});

function RouteProbe() {
  const location = useLocation();
  return <div data-testid="route-probe">{location.pathname}</div>;
}

function renderLayout(initialPath = '/welcome'): void {
  render(
    <MemoryRouter initialEntries={[initialPath]}>
      <Routes>
        <Route path="/" element={<Layout />}>
          <Route path="welcome" element={<div>Welcome Page</div>} />
          <Route path="dashboard" element={<div>Dashboard Page</div>} />
          <Route path="*" element={<RouteProbe />} />
        </Route>
      </Routes>
    </MemoryRouter>,
  );
}

async function searchForResume() {
  renderLayout();
  fireEvent.keyDown(window, { key: 'k', ctrlKey: true });
  const input = await screen.findByPlaceholderText('Type a command or search routes...');
  fireEvent.change(input, { target: { value: 'resume' } });
}

describe('Layout command palette integration', () => {
  it('opens on Ctrl+K and closes on Escape', async () => {
    renderLayout();

    expect(screen.queryByPlaceholderText('Type a command or search routes...')).not.toBeInTheDocument();

    fireEvent.keyDown(window, { key: 'k', ctrlKey: true });

    expect(await screen.findByPlaceholderText('Type a command or search routes...')).toBeInTheDocument();

    fireEvent.keyDown(document, { key: 'Escape' });

    await waitFor(() => {
      expect(screen.queryByPlaceholderText('Type a command or search routes...')).not.toBeInTheDocument();
    });
  });

  it('filters commands by typed query for the owner of a paused coordinator', async () => {
    await searchForResume();

    expect(await screen.findByRole('button', { name: /Resume Coordinator/i })).toBeInTheDocument();
    expect(screen.queryByRole('button', { name: /Go to Dashboard/i })).not.toBeInTheDocument();
  });

  it('shows Resume only after the owner receives the first status', async () => {
    useCoordinatorStore.setState({ status: null, isLoadingStatus: true });
    await searchForResume();
    expect(screen.queryByRole('button', { name: /Resume Coordinator/i })).not.toBeInTheDocument();

    act(() => useCoordinatorStore.setState({ status: paused, isLoadingStatus: false }));
    expect(screen.getByRole('button', { name: /Resume Coordinator/i })).toBeVisible();
  });

  it.each([
    { reason: 'viewer access', owner: false, state: {} },
    { reason: 'a pending action', owner: true, state: { pendingAction: 'resume' as const } },
    { reason: 'a status error', owner: true, state: { loadError: 'Offline' } },
  ])('hides Resume for $reason even with a paused status', async ({ owner, state }) => {
    vi.mocked(useIsOwner).mockReturnValue(owner);
    useCoordinatorStore.setState(state);
    await searchForResume();
    expect(screen.queryByRole('button', { name: /Resume Coordinator/i })).not.toBeInTheDocument();
  });

  it('executes selected command on Enter', async () => {
    renderLayout('/welcome');

    fireEvent.keyDown(window, { key: 'k', ctrlKey: true });

    const input = await screen.findByPlaceholderText('Type a command or search routes...');
    fireEvent.change(input, { target: { value: 'dashboard' } });
    fireEvent.keyDown(input, { key: 'Enter' });

    expect(await screen.findByText('Dashboard Page')).toBeInTheDocument();
    expect(screen.queryByPlaceholderText('Type a command or search routes...')).not.toBeInTheDocument();
  });
});
