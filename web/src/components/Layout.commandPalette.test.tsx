import { fireEvent, render, screen, waitFor } from '@testing-library/react';
import { describe, expect, it, vi } from 'vitest';
import { MemoryRouter, Route, Routes, useLocation } from 'react-router-dom';
import Layout from './Layout';

// Coordinator commands require a loaded status and ownership of the project.
vi.mock(import('../api/client'), async (original) => ({
  ...await original(),
  getStatus: async () => ({
    total: 1, todo: 0, active: 0, blocked: 1, merged: 0, running: false, paused: true,
    pause_reason: 'Awaiting resume', pause_task_id: 'A', pause_phase: 'dev',
    latest_error: null, failure_report: null,
  }),
}));
vi.mock(import('../stores/ownershipStore'), async (original) => ({
  ...await original(),
  useIsOwner: () => true,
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

  it('filters commands by typed query', async () => {
    renderLayout();

    fireEvent.keyDown(window, { key: 'k', ctrlKey: true });

    const input = await screen.findByPlaceholderText('Type a command or search routes...');
    fireEvent.change(input, { target: { value: 'resume' } });

    expect(await screen.findByRole('button', { name: /Resume Coordinator/i })).toBeInTheDocument();
    expect(screen.queryByRole('button', { name: /Go to Dashboard/i })).not.toBeInTheDocument();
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
