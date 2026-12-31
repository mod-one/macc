import examples from '../../../../core/tests/fixtures/resume_summaries.json';
import type { ApiCoordinatorRunSummary, ApiCoordinatorStatus } from '../../api/models';
import Inbox from './Inbox';
import { useInboxStore } from '../../stores/inboxStore';
import type { DecisionSnapshot } from '../../api/decisions';
import { act, fireEvent, render, screen, within } from '@testing-library/react';
import { MemoryRouter, Route, Routes } from 'react-router-dom';
import { expect, it, vi } from 'vitest';
import { useCoordinatorStore } from '../../store';
import Console from './Console';
import { getSnapshot } from '../../api/client';

vi.mock('../../api/client', () => ({
  ApiClientError: class extends Error {},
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

function stopped(summary: ApiCoordinatorRunSummary): ApiCoordinatorStatus {
  return {
    total: 15, todo: 0, active: 0, blocked: 2, merged: 13,
    running: false, paused: false, pause_reason: null, pause_task_id: null, pause_phase: null,
    latest_error: null, failure_report: null, last_run_status: 'blocked', last_run_summary: summary,
  };
}

const cases = examples as Record<keyof typeof examples, ApiCoordinatorRunSummary>;

async function renderStop(summary: ApiCoordinatorRunSummary) {
  useCoordinatorStore.setState({ status: stopped(summary) });
  await act(async () => {
    render(
      <MemoryRouter initialEntries={['/ops/console']}>
        <Routes>
          <Route path="/ops/console" element={<Console />} />
          <Route path="/ops/inbox/decisions" element={<Inbox section="decisions" />} />
        </Routes>
      </MemoryRouter>,
    );
  });
}

it('keeps an unlinked refusal separate from historical E902 advice', async () => {
  await renderStop(cases.legacy);
  const notice = screen.getByRole('region', { name: 'Unlinked response' });
  expect(notice).toHaveTextContent('Coordinator start blocked');
  expect(notice).toHaveTextContent('No recorded origin');
  expect(notice).toHaveTextContent('Checkpoint capture in progress');
  expect(screen.queryByText(/foreign|Current resume refusal/)).toBeNull();
  expect(screen.getByText(/Historical advice · Retry original task/)).toBeVisible();
  expect(screen.getByText(/E902/)).toBeVisible();
  fireEvent.click(within(notice).getByRole('link'));
  expect(screen.getByRole('region', { name: 'Unlinked response' })).toHaveTextContent('legacy-1');
});

it.each([['worker', 'Worker only'], ['coordinator', 'Coordinator start blocked']] as const)(
  'scopes the %s refusal and links the exact applied response to review instructions',
  async (key, label) => {
    await renderStop(cases[key]);
    const notice = screen.getByRole('region', { name: 'Current resume refusal' });
    expect(notice).toHaveTextContent(label);
    expect(notice).toHaveTextContent('Review retained changes');
    expect(screen.getByText(/Original coordinator stop/)).toBeVisible();
    expect(screen.getByText(/Initial replay failed/)).toBeVisible();
    expect(screen.queryByText(/Retry original task|Old supervisor action|foreign/)).toBeNull();
    if (key === 'coordinator') {
      expect(screen.getByRole('region', { name: 'Unlinked response' })).toHaveTextContent('kept-1');
    }
    const link = within(notice).getByRole('link', { name: /retained review instructions/i });
    expect(link.getAttribute('href')).toContain('response=resp%2Fa%3Ab');
    fireEvent.click(link);
    const detail = screen.getByRole('region', { name: 'Current resume refusal' });
    expect(detail).toHaveTextContent('resp/a:b');
    expect(detail).toHaveTextContent('[I] Inbox → [4] Reviews');
    expect(detail).toHaveTextContent('SHA-256');
    const observation = {
      plan_id: 'plan-38', task_id: 'DEVICE-C', graph_version: 2, status: 'needs_review',
      origin_run_id: 'run-38', origin_epoch: 2, checkpoint_id: 'retained-2', review_sha256: 'b'.repeat(64),
    };
    const decisions: DecisionSnapshot = {
      enabled: true, events: [], plan: null, decisions: [],
      policy: {
        enabled: true, human_question_min_risk: 'high', trust_mode: 'local_trust',
        max_context_bytes: 131072, max_request_bytes: 65536, mandatory_human_triggers: [],
      },
      supervisor_responses: [{
        id: 'resp/a:b', plan_id: 'plan-38', decision_id: 'decision-38', answer_version: 4, status: 'applied',
        recorded_at: '2026-12-28T13:43:00Z',
        resume: [{ ...observation, origin_epoch: 1, checkpoint_id: 'wrong-checkpoint' }, observation],
      }],
    };
    act(() => useInboxStore.setState({ decisions }));
    expect(detail).toHaveTextContent('decision-38');
    expect(detail).toHaveTextContent('retained-2');
    expect(detail).toHaveTextContent('b'.repeat(64));
    expect(detail).not.toHaveTextContent('wrong-checkpoint');
    act(() => useInboxStore.setState({ decisions: null }));
    act(() => useCoordinatorStore.setState({ status: stopped({ ...cases[key], epoch: 3 }) }));
    expect(screen.getByText(/no longer matches/)).toBeVisible();
    expect(screen.queryByText('resp/a:b')).toBeNull();
  },
);

it('ignores a foreign plan, stale incident, missing epoch and a different task', async () => {
  await renderStop(cases.foreign);
  for (const summary of [cases.foreign, ...[
    { epoch: 3 }, { epoch: undefined }, { run_id: 'another' }, { task_id: 'another' }, { plan_id: null },
  ].map(patch => ({ ...cases.worker, ...patch }))]) {
    act(() => useCoordinatorStore.setState({ status: stopped(summary) }));
    expect(screen.queryByText(/foreign|Current resume refusal|Unlinked response/)).toBeNull();
    expect(screen.getByText(/Next: Retry original task/)).toBeVisible();
  }
});

it('displays the sync report and replaces it on a successful retry', async () => {
  const previous = useCoordinatorStore.getState().runAction;
  const runAction = vi.fn()
    .mockRejectedValueOnce(new Error('Sync partially completed on main\n  merged  a\n  conflict  b\n    review  final.txt'))
    .mockResolvedValueOnce({ sync_message: 'Sync completed on main\n  merged  b' });
  useCoordinatorStore.setState({ runAction });
  try {
    await renderStop(cases.legacy);
    const sync = screen.getByRole('button', { name: 'Sync' });
    fireEvent.click(sync);
    expect(await screen.findByText(/Sync partially completed/)).toHaveTextContent('merged a conflict b review final.txt');
    fireEvent.click(sync);
    expect(await screen.findByText(/Sync completed on main/)).toHaveTextContent('merged b');
    expect(screen.queryByText(/Sync partially completed/)).not.toBeInTheDocument();
  } finally {
    useCoordinatorStore.setState({ runAction: previous });
  }
});
