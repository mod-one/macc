import { render, screen } from '@testing-library/react';
import { MemoryRouter, Route, Routes } from 'react-router-dom';
import { beforeEach, expect, it, vi } from 'vitest';
import type { ApiCoordinatorStatus } from '../api/models';
import Start from './Start';
import { startPath } from '../coordinatorState';

const api = vi.hoisted(() => ({ status: vi.fn() }));
vi.mock('../api/client', () => ({ getStatus: api.status }));

function status(overrides: Partial<ApiCoordinatorStatus>): ApiCoordinatorStatus {
  return {
    running: false, supervisor_running: false, total: 0, todo: 0, active: 0, blocked: 0, merged: 0,
    paused: false, pause_reason: null, ...overrides,
  } as ApiCoordinatorStatus;
}

function open() {
  render(
    <MemoryRouter initialEntries={['/']}>
      <Routes>
        <Route path="/" element={<Start />} />
        <Route path="/ops/live" element={<p>Coordinator Live</p>} />
        <Route path="/welcome" element={<p>Welcome</p>} />
      </Routes>
    </MemoryRouter>,
  );
}

beforeEach(() => {
  api.status.mockReset();
});

it('opens on Coordinator Live while the coordinator runs', async () => {
  api.status.mockResolvedValue(status({ running: true }));
  open();
  expect(await screen.findByText('Coordinator Live')).toBeTruthy();
});

it('opens on Coordinator Live while only the supervisor runs', async () => {
  api.status.mockResolvedValue(status({ supervisor_running: true }));
  open();
  expect(await screen.findByText('Coordinator Live')).toBeTruthy();
});

it('opens on Welcome when nothing runs', async () => {
  api.status.mockResolvedValue(status({}));
  open();
  expect(await screen.findByText('Welcome')).toBeTruthy();
  expect(startPath(null)).toBe('/welcome');
});

it('opens on Welcome when the server is unavailable', async () => {
  api.status.mockRejectedValue(new Error('offline'));
  open();
  expect(await screen.findByText('Welcome')).toBeTruthy();
});
