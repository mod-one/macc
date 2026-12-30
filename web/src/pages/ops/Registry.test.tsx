import { act, fireEvent, render, screen, waitFor } from '@testing-library/react';
import { beforeEach, describe, expect, it, vi } from 'vitest';
import { MemoryRouter } from 'react-router-dom';
import Registry from './Registry';
import { abandonTask, reassignTask, requeueTask } from '../../api/client';

const getRegistryTasksMock = vi.fn();
const getConfigMock = vi.fn();
const runAction = vi.fn();
vi.mock('../../store', () => ({
  useCoordinatorStore: (select: (s: object) => unknown) => select({ runAction, pendingAction: null }),
}));
vi.mock('../../stores/ownershipStore', () => ({ useIsOwner: () => true }));
vi.mock('../../api/decisions', () => ({ mutateDecisions: vi.fn() }));

vi.mock('../../api/client', () => ({
  getRegistryTasks: (...args: unknown[]) => getRegistryTasksMock(...args),
  getConfig: (...args: unknown[]) => getConfigMock(...args),
  requeueTask: vi.fn(),
  reassignTask: vi.fn(),
  abandonTask: vi.fn(),
}));

describe('Registry page', () => {
  beforeEach(() => {
    getRegistryTasksMock.mockReset();
    getConfigMock.mockReset();
  });

  it('offers neutral instructions from the blocked task inspector', async () => {
    getRegistryTasksMock.mockResolvedValue([{
      id: 'BLOCKED', state: 'blocked', title: 'Implement feasible work',
      lastError: 'Environment unavailable', resultExplanation: null, events: [],
    }]);
    getConfigMock.mockResolvedValue({ enabledTools: [] });
    render(<MemoryRouter initialEntries={[{ pathname: '/ops/registry', state: { selectedTaskId: 'BLOCKED' } }]}><Registry /></MemoryRouter>);
    fireEvent.click(await screen.findByRole('button', { name: 'Request a change' }));
    expect(await screen.findByLabelText('Instruction to supervisor')).toHaveValue('');
    expect(screen.getByText('Attach evidence or observation (optional)')).toBeInTheDocument();
    expect(screen.getByRole('button', { name: 'Send instruction' })).toBeDisabled();
  });

  it('explains a held correction and keeps reassignment separate from retry', async () => {
    const task = { id: 'A', state: 'blocked', revision: 'v1', currentPhase: 'fix',
      tool: 'first', worktree: { branch: 'retained' }, retryBlockReason: 'Restore the limit to two.', events: [] };
    getRegistryTasksMock.mockResolvedValue([task]);
    getConfigMock.mockResolvedValue({ enabledTools: ['first', 'second'] });
    render(<MemoryRouter initialEntries={[{ pathname: '/ops/registry', state: { selectedTaskId: 'A' } }]}><Registry /></MemoryRouter>);
    expect(await screen.findByText('Restore the limit to two.')).toBeInTheDocument();
    expect(screen.getByRole('button', { name: 'Retry retained phase' })).toBeDisabled();
    fireEvent.click(screen.getByRole('button', { name: 'Reassign' }));
    expect(await screen.findByText(/preserves the worker, phase and failure/)).toBeInTheDocument();
    fireEvent.change(screen.getByDisplayValue('FIRST'), { target: { value: 'second' } });
    fireEvent.click(screen.getByRole('button', { name: 'Reassign' }));
    expect(await screen.findByText(/Tool saved/)).toHaveTextContent('resume separately');
    expect(reassignTask).toHaveBeenCalledWith('A', expect.objectContaining({ tool: 'second', expectedRevision: 'v1' }));
    expect(requeueTask).not.toHaveBeenCalled();
  });

  it('submits the observed revision and refreshes once on conflict without repeating the action', async () => {
    const task = { id: 'A', state: 'blocked', revision: 'v1', events: [] };
    getRegistryTasksMock.mockResolvedValueOnce([task]).mockResolvedValue([{ ...task, revision: 'v2' }]);
    getConfigMock.mockResolvedValue({ enabledTools: [] });
    vi.mocked(requeueTask).mockRejectedValueOnce(new Error('Task A changed'));
    render(<MemoryRouter initialEntries={[{ pathname: '/ops/registry', state: { selectedTaskId: 'A' } }]}><Registry /></MemoryRouter>);
    fireEvent.click(await screen.findByRole('button', { name: 'Requeue' }));
    expect(await screen.findByRole('alert')).toHaveTextContent('Task A changed');
    expect(requeueTask).toHaveBeenCalledWith('A', { kind: 'requeue', expectedRevision: 'v1' });
    expect(requeueTask).toHaveBeenCalledTimes(1);
    expect(getRegistryTasksMock).toHaveBeenCalledTimes(2);
  });

  it('keeps the original confirmation revision when polling updates the task', async () => {
    const task = { id: 'A', state: 'blocked', revision: 'v1', events: [] };
    getRegistryTasksMock.mockResolvedValueOnce([task]).mockResolvedValue([{ ...task, revision: 'v2' }]);
    getConfigMock.mockResolvedValue({ enabledTools: [] });
    const timer = vi.spyOn(window, 'setInterval');
    try {
      render(<MemoryRouter initialEntries={[{ pathname: '/ops/registry', state: { selectedTaskId: 'A' } }]}><Registry /></MemoryRouter>);
      fireEvent.click(await screen.findByRole('button', { name: 'Abandon' }));
      const refresh = timer.mock.calls.find(([, delay]) => delay === 10000)?.[0];
      if (typeof refresh !== 'function') throw new Error('Missing registry refresh');
      await act(async () => { refresh(); });
      expect(getRegistryTasksMock).toHaveBeenCalledTimes(2);
      fireEvent.change(screen.getByRole('textbox'), { target: { value: 'CONFIRM' } });
      fireEvent.click(screen.getByRole('button', { name: 'Abandon Task' }));
      await waitFor(() => expect(abandonTask).toHaveBeenCalledWith('A', { kind: 'abandon', expectedRevision: 'v1' }));
    } finally {
      timer.mockRestore();
    }
  });

  it('resumes a checkpoint incident and displays the observed worker result', async () => {
    getRegistryTasksMock.mockResolvedValue([{
      id: 'A', state: 'blocked', checkpointPrelaunch: true, events: [],
      retainedAttempt: 'Work retained on worker-01', lastError: 'Recovery blocked before performer start',
      resultExplanation: 'RC-03 verification still open',
    }]);
    getConfigMock.mockResolvedValue({ enabledTools: [] });
    runAction.mockResolvedValue({ resume_message: 'A · performer running · worker-01' });
    render(<MemoryRouter initialEntries={[{ pathname: '/ops/registry', state: { selectedTaskId: 'A' } }]}><Registry /></MemoryRouter>);
    expect(await screen.findByText(/Performer result · RC-03/)).toBeInTheDocument();
    fireEvent.click(screen.getByRole('button', { name: 'Resume retained work' }));
    expect(runAction).toHaveBeenCalledWith('resume');
    expect(await screen.findByText('A · performer running · worker-01')).toBeInTheDocument();
  });

  it('opens the selected task from navigation state', async () => {
    getRegistryTasksMock.mockResolvedValue([
      {
        id: 'task-1',
        title: 'First task',
        priority: '1',
        state: 'todo',
        tool: 'codex',
        attempts: 0,
        heartbeat: null,
        delayedUntil: null,
        currentPhase: 'plan',
        lastError: null,
        lastErrorCode: null,
        resultExplanation: null,
        description: null,
        objective: null,
        result: null,
        steps: [],
        notes: null,
        assignee: null,
        worktree: null,
        events: [],
        updatedAt: null,
        gateVerdict: null,
        gateRequiredVerdict: null,
        externalBlockReason: null,
        externalBlockClearsWhen: null,
        externalBlockTrackingId: null,
        externalBlockSource: null,
      },
      {
        id: 'task-2',
        title: 'Second task',
        priority: '2',
        state: 'active',
        tool: 'codex',
        attempts: 1,
        heartbeat: null,
        delayedUntil: null,
        currentPhase: 'dev',
        lastError: null,
        lastErrorCode: null,
        resultExplanation: null,
        description: null,
        objective: null,
        result: null,
        steps: [],
        notes: null,
        assignee: null,
        worktree: null,
        events: [],
        updatedAt: null,
        reviewSummary: '2/2 reviews used · 2/2 corrections completed · no review verdict for the corrected revision',
        gateVerdict: 'rejected',
        gateRequiredVerdict: 'accepted',
        externalBlockReason: 'Observation window has not run',
        externalBlockClearsWhen: 'GAP-WP4-017 is accepted',
        externalBlockTrackingId: 'GAP-WP4-017',
        externalBlockSource: 'prd',
      },
    ]);
    getConfigMock.mockResolvedValue({ enabledTools: ['codex'] });

    render(
      <MemoryRouter
        initialEntries={[
          {
            pathname: '/ops/registry',
            state: { selectedTaskId: 'task-2' },
          },
        ]}
      >
        <Registry />
      </MemoryRouter>,
    );

    await waitFor(() => {
      expect(screen.getByText('Current Phase')).toBeInTheDocument();
      expect(screen.getByText('dev')).toBeInTheDocument();
      expect(screen.getByText(/2\/2 corrections completed/)).toHaveTextContent('no review verdict for the corrected revision');
      expect(screen.getByText(/Gate verdict:/)).toHaveTextContent(
        'Gate verdict: rejected · required: accepted',
      );
      expect(screen.getByText(/External block:/)).toHaveTextContent(
        'External block: Observation window has not run · Clears when: GAP-WP4-017 is accepted · Tracking: GAP-WP4-017 · Source: prd',
      );
    });
  });
});
