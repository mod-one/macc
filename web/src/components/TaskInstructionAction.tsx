import { useId, useRef, useState } from 'react';
import { Link } from 'react-router-dom';
import { mutateDecisions } from '../api/decisions';
import type { ApiRegistryTask } from '../api/models';
import { useIsOwner } from '../stores/ownershipStore';
import { Button } from './Button';
import { RightDrawer } from './RightDrawer';

type Task = Pick<ApiRegistryTask, 'id' | 'state' | 'title' | 'lastError' | 'resultExplanation'>;

/** Instructions request supervised reconciliation; they never assert successful checks. */
export function TaskInstructionAction({ task }: { task: Task }) {
  const isOwner = useIsOwner();
  const [open, setOpen] = useState(false);
  const [instruction, setInstruction] = useState('');
  const [instructionScope, setInstructionScope] = useState<'task'|'project'>('task');
  const [evidence, setEvidence] = useState('');
  const [pending, setPending] = useState(false);
  const inFlight = useRef(false);
  const [error, setError] = useState<string | null>(null);
  const [receipt, setReceipt] = useState<{ id: string; version: number; status: string; notice?: string } | null>(null);
  const id = useId();
  const eligible = task.state === 'blocked' && isOwner;

  async function send() {
    if (!eligible || !instruction.trim() || receipt || inFlight.current) return;
    inFlight.current = true;
    setPending(true);
    setError(null);
    try {
      const result = await mutateDecisions({
        action: 'unblock_instruction', task_id: task.id, instruction, evidence,
        ...(instructionScope==='project'?{instruction_scope:'project'}:{}),
      });
      if (!result || typeof result !== 'object'
        || !('id' in result) || typeof result.id !== 'string'
        || !('version' in result) || typeof result.version !== 'number'
        || !('status' in result) || typeof result.status !== 'string') {
        throw new Error('No decision receipt was returned. Inspect Inbox before retrying; your draft is kept.');
      }
      const notice = 'notice' in result && typeof result.notice === 'string' ? result.notice : undefined;
      setReceipt({ id: result.id, version: result.version, status: result.status, notice });
    } catch (reason) {
      setError(reason instanceof Error ? reason.message : 'Could not record the instruction. Your draft is kept.');
    } finally {
      inFlight.current = false;
      setPending(false);
    }
  }

  if (task.state !== 'blocked' && !open && !receipt) return null;
  return (
    <>
      <Button
        disabled={!eligible && !receipt}
        title={!isOwner ? 'Request control to submit an instruction.' : 'Request a change, not a retry or a successful verification.'}
        onClick={() => setOpen(true)}
      >
        {receipt ? 'View instruction receipt' : 'Request a change'}
      </Button>
      <RightDrawer
        open={open}
        onOpenChange={setOpen}
        title={`Request a change: ${task.id}`}
        description="Send your exact instruction to the supervisor. Evidence is optional; no prerequisite is marked satisfied and no task is restarted by this action."
        footer={
          <div className="flex flex-wrap gap-3">
            <Button onClick={() => void send()} disabled={!eligible || !instruction.trim() || pending || !!receipt}>
              {pending ? 'Recording instruction...' : 'Send instruction'}
            </Button>
            <Button onClick={() => setOpen(false)}>{receipt ? 'Close' : 'Later (keep draft)'}</Button>
          </div>
        }
      >
        <div className="space-y-5">
          <div className="text-sm text-[var(--text-secondary)]">
            <strong>Current blocker</strong>
            <p className="whitespace-pre-wrap">{task.resultExplanation || task.lastError || 'Inspect the task prerequisites in the registry.'}</p>
          </div>
          <div className="space-y-2">
            <label htmlFor={`${id}-instruction`} className="block font-medium">Instruction to supervisor</label>
            <textarea
              id={`${id}-instruction`} rows={7} value={instruction} disabled={pending || !!receipt}
              onChange={(event) => setInstruction(event.target.value)}
              className="w-full rounded-md border border-[var(--border)] bg-[var(--bg-primary)] p-3 focus-visible:outline focus-visible:outline-2 focus-visible:outline-[var(--accent)]"
              placeholder="Use the current configuration. Defer the unavailable checks, report what remains unverified, and continue feasible work."
            />
          </div>
          <div>
            <label htmlFor={`${id}-scope`} className="mt-3 block text-sm">Instruction scope</label>
            <select id={`${id}-scope`} value={instructionScope} disabled={pending || !!receipt} onChange={e=>setInstructionScope(e.target.value as 'task'|'project')} className="w-full rounded border border-[var(--border)] bg-[var(--bg-secondary)] p-2">
              <option value="task">This task and its dependent work</option>
              <option value="project">Entire current project: all queued and future PRDs</option>
            </select>
            {instructionScope==='project' && <p className="text-sm">All queued PRDs will be examined now. Future PRDs inherit this directive until revocation. No other project is affected; no check or change is approved by this message.</p>}
          </div>
          <details>
            <summary className="cursor-pointer text-[var(--accent)]">Attach evidence or observation (optional)</summary>
            <label htmlFor={`${id}-evidence`} className="mt-3 block text-sm">Evidence / observation, not an instruction or a passed check</label>
            <textarea
              id={`${id}-evidence`} rows={4} value={evidence} disabled={pending || !!receipt}
              onChange={(event) => setEvidence(event.target.value)}
              className="mt-2 w-full rounded-md border border-[var(--border)] bg-[var(--bg-primary)] p-3 focus-visible:outline focus-visible:outline-2 focus-visible:outline-[var(--accent)]"
            />
          </details>
          <p className="text-sm text-[var(--text-secondary)]">
            The originating task is in the active PRD. Task scope keeps its existing boundary;
            explicit project scope reconciles the whole queue without selecting or restoring a retained plan.
          </p>
          <p className="text-sm text-[var(--text-secondary)]">
            The supervisor will prepare any necessary changes. Important effects require their own authorization.
            Deferred checks remain obligations, not successful verifications.
          </p>
          <p className="text-sm">
            An instruction can change acceptance criteria, defer a check to a later verification task, or add a task.
            It cannot declare a check passed, mark a task validated, or merge work that was not delivered.
          </p>
          {!eligible && !receipt && <p role="alert">{!isOwner ? 'Request control before sending. Your draft is kept.' : 'This task is no longer blocked. Review its current state before requesting a change.'}</p>}
          {error && <p role="alert" className="whitespace-pre-wrap text-[var(--error)]">{error}</p>}
          {receipt && (
            <div role="status" className="space-y-2 rounded-md border border-[var(--border)] p-3">
              <p><strong>{receipt.status === 'awaiting_supervisor' ? 'Instruction recorded' : 'Instruction draft saved'}</strong>: {receipt.id} v{receipt.version}</p>
              <p>Status: {receipt.status === 'awaiting_supervisor' ? 'Awaiting supervisor' : receipt.status}</p>
              <p>No task was unblocked or verification declared successful by this submission.</p>
              {receipt.notice && <p className="whitespace-pre-wrap">{receipt.notice}</p>}
              {receipt.status === 'awaiting_supervisor'
                ? <p>Delivery, acknowledgement and applied effects are separate steps. If the supervisor is stopped, start it with <code>macc supervisor start</code>.</p>
                : <p>No response was transmitted. Open Inbox to review and independently approve the exact response through the configured broker or a signed approver challenge. Your text is preserved.</p>}
              <Link to="/ops/inbox" className="text-[var(--accent)] underline">Track this instruction in Inbox</Link>
              <Button disabled={!eligible} onClick={() => {
                setReceipt(null); setInstruction(''); setEvidence(''); setError(null);
              }}>Write another instruction</Button>
            </div>
          )}
        </div>
      </RightDrawer>
    </>
  );
}
