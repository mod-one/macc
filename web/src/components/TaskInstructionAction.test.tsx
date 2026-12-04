import { fireEvent, render, screen, waitFor } from '@testing-library/react';
import { MemoryRouter } from 'react-router-dom';
import { beforeEach, expect, it, vi } from 'vitest';
import { TaskInstructionAction } from './TaskInstructionAction';

const api = vi.hoisted(() => ({ mutate: vi.fn(), owner: true }));
vi.mock('../api/decisions', () => ({ mutateDecisions: api.mutate }));
vi.mock('../stores/ownershipStore', () => ({ useIsOwner: () => api.owner }));
const task = { id: 'BLOCKED-1', state: 'blocked', title: 'Implement available work', lastError: '24H2 unavailable', resultExplanation: null };

beforeEach(() => {
  api.owner = true;
  api.mutate.mockReset().mockResolvedValue({ id: 'decision-1', version: 2, status: 'awaiting_supervisor' });
});

function show() {
  render(<MemoryRouter><TaskInstructionAction task={task} /></MemoryRouter>);
  fireEvent.click(screen.getByRole('button', { name: 'Request a change' }));
}

it('uses task scope by default and sends project scope only after explicit selection',async()=>{
  show();
  expect(screen.getByLabelText('Instruction scope')).toHaveValue('task');
  const exact='Use current environments for every task.';
  fireEvent.change(screen.getByLabelText('Instruction to supervisor'),{target:{value:exact}});
  fireEvent.change(screen.getByLabelText('Instruction scope'),{target:{value:'project'}});
  expect(api.mutate).not.toHaveBeenCalled();
  fireEvent.click(screen.getByRole('button',{name:'Send instruction'}));
  await waitFor(()=>expect(api.mutate).toHaveBeenCalledWith({action:'unblock_instruction',task_id:task.id,instruction:exact,evidence:'',instruction_scope:'project'}));
});

it('sends exact custom text without proof or structured assertions', async () => {
  show();
  expect(screen.getByRole('button', { name: 'Send instruction' })).toBeDisabled();
  const exact = '  Use the existing configuration.\nDefer unavailable checks and report them.  ';
  fireEvent.change(screen.getByLabelText('Instruction to supervisor'), { target: { value: exact } });
  fireEvent.click(screen.getByRole('button', { name: 'Send instruction' }));
  await waitFor(() => expect(api.mutate).toHaveBeenCalledWith({
    action: 'unblock_instruction', task_id: 'BLOCKED-1', instruction: exact, evidence: '',
  }));
  expect(await screen.findByRole('status')).toHaveTextContent('Awaiting supervisor');
  expect(screen.getByRole('status')).toHaveTextContent('No task was unblocked');
  expect(screen.getByRole('link', { name: /Track this instruction/ })).toHaveAttribute('href', '/ops/inbox');
  expect(screen.getByRole('button', { name: 'Send instruction' })).toBeDisabled();
  expect(api.mutate).toHaveBeenCalledTimes(1);
});

it('keeps observations separate from instructions and preserves draft on server rejection', async () => {
  api.mutate.mockRejectedValueOnce(new Error('Decisions disabled: enable explicitly before sending.'));
  show();
  fireEvent.change(screen.getByLabelText('Instruction to supervisor'), { target: { value: 'Continue feasible work.' } });
  fireEvent.click(screen.getByText('Attach evidence or observation (optional)'));
  const evidence = '  host=22H2\n24H2 not tested.  ';
  fireEvent.change(screen.getByLabelText(/Evidence \/ observation, not an instruction/), { target: { value: evidence } });
  fireEvent.click(screen.getByRole('button', { name: 'Send instruction' }));
  expect(await screen.findByRole('alert')).toHaveTextContent('Decisions disabled');
  expect(screen.getByLabelText('Instruction to supervisor')).toHaveValue('Continue feasible work.');
  expect(api.mutate).toHaveBeenCalledWith({ action: 'unblock_instruction', task_id: 'BLOCKED-1', instruction: 'Continue feasible work.', evidence });
  fireEvent.click(screen.getByRole('button', { name: 'Later (keep draft)' }));
  fireEvent.click(screen.getByRole('button', { name: 'Request a change' }));
  expect(screen.getByLabelText('Instruction to supervisor')).toHaveValue('Continue feasible work.');
  expect(screen.getByLabelText(/Evidence \/ observation, not an instruction/)).toHaveValue(evidence);
});

it('does not send on cancel, on blank instruction, or from viewer mode', () => {
  show();
  fireEvent.change(screen.getByLabelText('Instruction to supervisor'), { target: { value: '  \n  ' } });
  expect(screen.getByRole('button', { name: 'Send instruction' })).toBeDisabled();
  fireEvent.click(screen.getByRole('button', { name: 'Later (keep draft)' }));
  expect(api.mutate).not.toHaveBeenCalled();
  api.owner = false;
  fireEvent.click(screen.getByRole('button', { name: 'Request a change' }));
  expect(screen.getByRole('alert')).toHaveTextContent('Request control');
  expect(screen.getByRole('button', { name: 'Send instruction' })).toBeDisabled();
});

it('does not offer change requests on an unblocked task', () => {
  render(<MemoryRouter><TaskInstructionAction task={{ ...task, state: 'todo' }} /></MemoryRouter>);
  expect(screen.queryByRole('button')).not.toBeInTheDocument();
  expect(api.mutate).not.toHaveBeenCalled();
});

it('keeps a failed or incomplete receipt honest and prevents concurrent sends', async () => {
  let resolve!: (value: unknown) => void;
  api.mutate.mockReturnValue(new Promise((done) => { resolve = done; }));
  show();
  fireEvent.change(screen.getByLabelText('Instruction to supervisor'), { target: { value: 'Keep checks deferred.' } });
  fireEvent.click(screen.getByRole('button', { name: 'Send instruction' }));
  expect(screen.getByRole('button', { name: 'Recording instruction...' })).toBeDisabled();
  expect(api.mutate).toHaveBeenCalledTimes(1);
  resolve({});
  expect(await screen.findByRole('alert')).toHaveTextContent('No decision receipt');
  expect(screen.getByLabelText('Instruction to supervisor')).toHaveValue('Keep checks deferred.');
  expect(screen.queryByRole('status')).not.toBeInTheDocument();
});
