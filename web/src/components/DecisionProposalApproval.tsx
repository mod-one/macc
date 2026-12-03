import type {Decision} from '../api/decisions';
import {supervisorProposal, supervisorProposalAccepted, type DecisionDraft} from './decisionResponse';

export function DecisionProposalApproval({current,draft,disabled,onApply}:{
  current:Decision;draft:DecisionDraft;disabled:boolean;onApply:()=>void;
}) {
  const proposal=supervisorProposal(current);
  if(!proposal) return current.request.topic?.startsWith('supervisor-response:') && current.request.options.some(o=>o.id==='apply')
    ? <p role="alert">The complete supervisor proposal cannot be verified. Refresh the request before approving changes. You can still send a custom response.</p> : null;
  const selected=supervisorProposalAccepted(current,draft);
  const contextOnly=proposal.proposed_patch===null && proposal.configuration===null;
  return <section aria-label="Supervisor proposal approval" className="space-y-3 rounded-lg border border-[var(--border)] p-3">
    <h4 className="font-medium">{contextOnly ? 'Review the exact context proposal' : 'Review the exact proposed changes'}</h4>
    <p className="text-sm">Request {current.id} · Version {current.version}</p>
    {proposal.consequences.length>0 && <ul className="list-disc pl-5 text-sm">{proposal.consequences.map((text,index)=><li key={index}>{text}</li>)}</ul>}
    <p className="text-sm">{contextOnly ? 'No plan or configuration changes. Accepting this context does not mark any verification as successful.' : <>{proposal.proposed_patch!==null ? 'Task-plan changes' : 'No task-plan patch'}{proposal.configuration!==null ? ' + configuration changes (bound to the recorded revision)' : ''}</>}</p>
    <pre aria-label="Exact supervisor proposal" className="max-h-60 overflow-auto whitespace-pre-wrap text-xs">{JSON.stringify(proposal.proposal,null,2)}</pre>
    <details><summary>Original response (unchanged)</summary><pre className="whitespace-pre-wrap text-xs">{proposal.originalText}</pre></details>
    <p className="text-sm">Accepting selects only this displayed proposal for your response. Send answer records your approval under MACC policy. It does not mark deferred checks as passed.</p>
    <button type="button" disabled={disabled} onClick={onApply} aria-pressed={!!selected} className="rounded-lg border border-[var(--accent)] px-4 py-2 font-medium">{contextOnly ? 'Accept context proposal' : 'Apply proposed changes'}</button>
    {selected && <p role="status" className="text-sm">Exact proposal selected for approval. Send answer to submit; no changes have been applied yet.</p>}
  </section>;
}
