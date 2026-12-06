import { render, screen } from '@testing-library/react';
import { describe, expect, it } from 'vitest';
import type { ApiSupervisorLive } from '../api/models';
import { SupervisorRow } from './SupervisorRow';
import { elapsedLabel } from './elapsedLabel';

const now = new Date('2026-10-12T02:21:30Z');
const base: ApiSupervisorLive = {
  running: true,
  active: true,
  status: 'validating',
  attempt: 1,
  incident_id: 'run-1-2',
  task_ids: ['WEB-BFF-002'],
  tool: 'claude',
  activity: 'Validation 3/5: pnpm run test',
  started_at: '2026-10-12T02:00:00Z',
  phase_started_at: '2026-10-12T02:17:00Z',
  diagnosis: 'scope gap',
  reason: null,
  next_action: null,
  target_branch: 'feat/p0p1',
  worktree: null,
  log_dir: null,
  findings: ['Improve X', 'Improve Y'],
};

describe('SupervisorRow', () => {
  it('keeps an applied plan with blocked resume visible without calling it a repair', () => {
    render(<ul><SupervisorRow supervisor={{ ...base, kind: 'response', active: false, status: 'resume_needs_review', activity: 'Plan effects applied; worker restart blocked', reason: 'CORE: Review preserved worker changes', next_action: 'Review the retained-work diff' }} /></ul>);
    expect(screen.getByText('Doing: Plan effects applied; worker restart blocked')).toBeInTheDocument();
    expect(screen.getByText('Reason: CORE: Review preserved worker changes')).toBeInTheDocument();
  });

  it('shows a queued custom response without fabricating a process or prompt receipt', () => {
    render(<ul><SupervisorRow supervisor={{ ...base, kind: 'response', job_id: 'job-1', active: false, status: 'queued', activity: 'Response queued', tool: null }} now={now} /></ul>);
    expect(screen.getByText('response WEB-BFF-002')).toBeInTheDocument();
    expect(screen.getByTestId('supervisor-row')).toHaveAttribute('data-job-id', 'job-1');
    expect(screen.getByText('AI started: not observed | Prompt sent: not confirmed')).toBeInTheDocument();
    expect(screen.getByText('Heartbeat is process liveness, not proof of progress or success.')).toBeInTheDocument();
    expect(screen.queryByText(/^repair WEB/)).not.toBeInTheDocument();
  });

  it('shows real response execution metadata independently of repair reports', () => {
    render(<ul><SupervisorRow supervisor={{ ...base, kind: 'response', status: 'analyzing', spawned_at: '2026-10-12T02:17:00Z', prompt_delivered_at: '2026-10-12T02:17:01Z', last_heartbeat: '2026-10-12T02:21:25Z', model: 'test-model', effort: 'high' }} now={now} /></ul>);
    expect(screen.getByText('Model: test-model / high')).toBeInTheDocument();
    expect(screen.getByText('HB 5s')).toBeInTheDocument();
    expect(screen.getByText(/Prompt sent: 2026-10-12T02:17:01Z/)).toBeInTheDocument();
  });

  it('labels the row as supervisor work and shows the current step', () => {
    render(<ul><SupervisorRow supervisor={base} now={now} /></ul>);

    expect(screen.getByText('Supervisor')).toBeInTheDocument();
    expect(screen.getByText('repair WEB-BFF-002')).toBeInTheDocument();
    expect(screen.getByText('validating')).toBeInTheDocument();
    expect(screen.getByText('Doing: Validation 3/5: pnpm run test')).toBeInTheDocument();
    expect(screen.getByText('Age 21m')).toBeInTheDocument();
    expect(screen.getByText('Phase age 4m')).toBeInTheDocument();
    expect(screen.getByText('HB -')).toBeInTheDocument();
    expect(screen.queryByText(/^Reason:/)).not.toBeInTheDocument();
  });

  it('shows the reason and next step when the intervention waits', () => {
    render(
      <ul>
        <SupervisorRow
          supervisor={{
            ...base,
            active: false,
            status: 'escalated',
            activity: null,
            task_ids: [],
            reason: 'Validation failed: pnpm run test',
            next_action: 'Fix the failing command',
          }}
          now={now}
        />
      </ul>,
    );

    expect(screen.getByText('incident run-1-2')).toBeInTheDocument();
    expect(screen.getByText('Reason: Validation failed: pnpm run test')).toBeInTheDocument();
    expect(screen.getByText('Next: Fix the failing command')).toBeInTheDocument();
  });

  it('explains the retained slot after recovery', () => {
    const notice = 'supervisor-01 retained · untracked file ".codex/config.toml"';
    render(<ul><SupervisorRow supervisor={{ ...base, active: false, status: 'recovered', activity: null, cleanup_notice: notice }} /></ul>);
    expect(screen.getByText(notice)).toBeInTheDocument();
  });

  it('formats elapsed time and tolerates missing timestamps', () => {
    expect(elapsedLabel('2026-10-12T02:21:00Z', now)).toBe('30s');
    expect(elapsedLabel('2026-10-12T01:16:30Z', now)).toBe('1h05m');
    expect(elapsedLabel(null, now)).toBe('-');
  });
});
