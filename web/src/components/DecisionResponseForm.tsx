import React from 'react';
import type {Decision, DecisionSnapshot, InterventionResponse} from '../api/decisions';
import {
  answerMode, approveSupervisorProposal, changeResponseMode, choiceText, customResponse, decisionAnswer, deferVerification, responseFieldRequired,
  responseMode, responseProblems, responseTypes, type DecisionDraft,
} from './decisionResponse';
import {ApprovalConditions, DecisionEvidence} from './DecisionEvidence';
import {DecisionProposalApproval} from './DecisionProposalApproval';

interface Props {
  current: Decision; snapshot: DecisionSnapshot; draft: DecisionDraft;
  update: (change: Partial<DecisionDraft>) => void;
  busy: boolean; stale: boolean; selectedPatch: unknown;
  attestation: string; setAttestation: (value: string) => void;
  send: (body: Record<string, unknown>) => Promise<void>;
  challenge: (body: Record<string, unknown>) => Promise<void>;
  run: (intent: Record<string, unknown>, message: string) => Promise<void>;
  onError: (message: string) => void;
}
export function DecisionResponseForm({current, snapshot, draft, update, busy, stale, selectedPatch, attestation, setAttestation, send, challenge, run, onError}: Props) {
  const [errors, setErrors] = React.useState<Record<string, string>>({});
  const ref = React.useRef<HTMLFormElement>(null);
  const intervention = current.request.kind === 'intervention';
  const custom = answerMode(draft)==='custom';
  const mode=responseMode(current,draft);
  const answering = (draft.outcome ?? 'answer') === 'answer';
  const manualProof = snapshot.policy.trust_mode === 'secure_approval' && !snapshot.approval_broker_available;
  const fields = custom ? [] : (current.request.response_fields ?? []).filter(f => !intervention || mode!=='defer_observation' && !['performed', 'result'].includes(f.id));
  const changeField = (id: string, value: string) => {
    update({responseMode:'structured', fields: {...draft.fields, [id]: value}});
    setErrors(old => {const next = {...old}; delete next[id]; return next;});
  };
  const idFor = (name: string) => `decision-response-${name}`;
  const validate = (proof: boolean) => {
    if (busy || stale) return false;
    const problems = responseProblems(current, draft);
    if (proof && manualProof) {
      try { if (!attestation.trim() || typeof JSON.parse(attestation) !== 'object') throw new Error(); }
      catch { problems.__attestation = 'Paste the independent approver attestation for this exact response, or prepare its challenge below.'; }
    }
    setErrors(problems);
    const first = Object.keys(problems)[0];
    if (first) {
      const element = document.getElementById(idFor(first));
      for (let parent = element?.parentElement; parent; parent = parent.parentElement) {
        if (parent instanceof HTMLDetailsElement) parent.open = true;
      }
      element?.focus();
      // Error messages change layout after this event: reveal the field once
      // React has committed them, including above the fixed mobile footer.
      window.requestAnimationFrame?.(() => element?.scrollIntoView?.({block: 'center', inline: 'nearest'}));
      return false;
    }
    return true;
  };
  const fieldClass = 'block w-full rounded-lg border border-[var(--border)] bg-[var(--bg-secondary)] p-3 focus:outline-none focus:ring-2 focus:ring-[var(--accent)] aria-[invalid=true]:border-[var(--error)]';
  const issue = (name: string) => errors[name] && <p id={`${idFor(name)}-error`} className="mt-1 text-sm text-[var(--error)]">{errors[name]}</p>;
  const a11y = (name: string) => ({id: idFor(name), 'aria-invalid': !!errors[name], 'aria-describedby': errors[name] ? `${idFor(name)}-error` : undefined});
  return <form id="decision-response" ref={ref} noValidate onSubmit={e => {e.preventDefault(); if (validate(true)) void send(decisionAnswer(current, draft));}} className="space-y-4">
    {Object.keys(errors).length > 0 && <p role="alert" className="rounded-lg border border-[var(--error)] p-3 text-sm">Your response has not been sent. Complete the highlighted fields; your draft is kept.</p>}
    <DecisionProposalApproval current={current} draft={draft} disabled={busy || stale} onApply={()=>{
      const approval=approveSupervisorProposal(current,draft);
      if(approval){update(approval);setErrors({});}
    }}/>
    <label className="block text-sm font-medium" htmlFor={idFor('text')}>{custom ? 'Your response' : intervention && answering || !!draft.option || !!choiceText(current,draft) ? 'Additional note (optional)' : 'Answer / conditions / remarks'}</label>
    <textarea {...a11y('text')} autoFocus rows={custom ? 5 : 3} value={draft.text} onChange={e => {update({text: e.target.value}); setErrors(old => {const next = {...old}; delete next.text; return next;});}} className={fieldClass} />{issue('text')}
    {custom && <p className="text-sm text-[var(--text-secondary)]">Your exact words are recorded for the supervisor. This does not claim an action was performed, approve an operation or pass a check. If the supervisor is stopped, the response waits; sending does not start it.</p>}
    {custom && <label className="block text-sm font-medium">Instruction scope
      <select value={draft.instructionScope??'task'} disabled={busy || stale} onChange={e=>update({instructionScope:e.target.value as 'task'|'project'})} className={fieldClass}>
        <option value="task">This task and its dependent work</option>
        <option value="project">Entire current project: all queued and future PRDs</option>
      </select>
      {draft.instructionScope==='project' && <span className="block text-sm font-normal text-[var(--text-secondary)]">Every queued PRD will be examined now, separately. Future PRDs inherit this directive until it is revoked. No other project is affected; consequential changes still require MACC authorization.</span>}
    </label>}
    <div className="flex flex-wrap gap-2">
      {!custom && <button type="button" className="rounded border px-3 py-2" onClick={()=>{update(customResponse(draft));setErrors({});}}>Write a custom answer</button>}
      <button type="button" className="rounded border px-3 py-2" onClick={()=>{update(deferVerification(draft));setErrors({});}}>Defer verification and continue implementation</button>
    </div>
    {custom && draft.effects==='replan' && <p role="status" className="text-sm">Plan revision requested. Your text is preserved; review it before sending. Deferred checks remain obligations, not passed checks. The supervisor prepares changes subject to MACC policy.</p>}
    <details><summary className="cursor-pointer text-sm">More options: structured responses</summary>
    <button type="button" className="rounded border px-3 py-2" onClick={()=>{update({responseMode:'structured'});setErrors({});}}>Use structured fields</button>
    <label className="block text-sm font-medium">Response outcome
      <select value={draft.outcome ?? 'answer'} onChange={e => {update({responseMode:'structured', outcome: e.target.value as DecisionDraft['outcome'], applyPatch: false, conditions: []}); setErrors({});}} className={fieldClass}>
        <option value="answer">Answer</option>
        <option value="reject">{intervention ? 'I cannot do this — keep dependent work stopped' : 'Reject — keep dependent work stopped'}</option>
        <option value="investigate">Ask the performer to investigate further</option>
        <option value="request_changes">Request changes</option>
      </select>
    </label></details>
    {current.request.options.length > 0 && <details open={!custom || undefined}><summary className="cursor-pointer text-sm">Suggested responses</summary><fieldset className="space-y-2"><legend className="mb-2 text-sm font-medium">Choose an option or provide a custom answer</legend>
      {current.request.options.map(option => <label key={option.id} className={`flex cursor-pointer items-start gap-3 rounded-lg border p-3 ${draft.option === option.id ? 'border-[var(--accent)] bg-[var(--bg-secondary)]' : 'border-[var(--border)]'}`}>
        <input type="radio" name="decision-option" checked={!custom && draft.option === option.id} onChange={() => {const fields={...draft.fields};delete fields.intervention_response;delete fields.performed;delete fields.result;update({responseMode:'structured', option: option.id, fields, outcome:option.intervention_response==='unable'?'reject':'answer', applyPatch: false});setErrors({});}} className="mt-1" />
        <span><span className="font-medium">{option.label}</span>{option.id === current.request.recommended_option_id && <span className="ml-2 text-xs text-[var(--text-secondary)]">Recommended</span>}</span>
      </label>)}
      <label className="flex items-center gap-3 rounded-lg border border-[var(--border)] p-3"><input type="radio" name="decision-option" checked={custom} onChange={() => {update(customResponse(draft));setErrors({});}} />Custom answer — no predefined option or patch</label>
    </fieldset></details>}
    {intervention && !custom && <label className="block text-sm font-medium">Intervention response type
      <select {...a11y('intervention_response')} value={mode==='custom'?'':mode} onChange={e=>{update(changeResponseMode(current,draft,e.target.value as InterventionResponse));setErrors({});}} className={fieldClass}>
        <option value="" disabled>Choose a response type explicitly</option>
        {Object.entries(responseTypes).map(([value,label])=><option key={value} value={value}>{label}</option>)}
      </select>{issue('intervention_response')}
      {mode!=='completed' && <p className="text-sm">This records your explicit choice. Observations remain unverified until independent checks pass or an authorized revision changes the requirement.</p>}
    </label>}
    {intervention && answering && mode==='completed' && <section className="space-y-3 rounded-lg border border-[var(--border)] bg-[var(--bg-secondary)] p-3">
      <label className="flex items-start gap-2"><input {...a11y('performed')} aria-required type="checkbox" checked={draft.fields?.performed === 'yes'} onChange={e => changeField('performed', e.target.checked ? 'yes' : 'no')} className="mt-1" />I performed the requested action</label>{issue('performed')}
      <label className="block text-sm font-medium" htmlFor={idFor('result')}>Actual observed result / command output <span aria-hidden="true">*</span></label>
      <textarea {...a11y('result')} aria-required rows={3} placeholder="What happened? Include the requested device status, port or command output." value={draft.fields?.result ?? ''} onChange={e => changeField('result', e.target.value)} className={fieldClass} />{issue('result')}
      <p className="text-xs text-[var(--text-secondary)]">Report what you actually observed. The performer will verify it independently. Do not paste passwords or tokens.</p>
    </section>}
    {fields.map(field => <div key={field.id}>
      <label htmlFor={field.choices.length>0&&field.choices.length<=6?undefined:idFor(field.id)} className="mb-1 block text-sm font-medium">{field.label}{responseFieldRequired(current,draft,field.id,field.required) ? ' *' : ' (optional)'}</label>
      {field.choices.length > 0 && field.choices.length <= 6 ? <div {...a11y(field.id)} role="group" aria-label={field.label} tabIndex={-1} className="flex flex-wrap gap-2 rounded-lg focus:outline-none focus:ring-2 focus:ring-[var(--accent)]">{field.choices.map(choice=><button key={choice} type="button" aria-pressed={draft.fields?.[field.id]===choice} onClick={()=>changeField(field.id,choice)} className={`min-w-20 rounded-lg border px-4 py-2 ${draft.fields?.[field.id]===choice?'border-[var(--accent)] bg-[var(--accent-bg)]':'border-[var(--border)]'}`}>{choice}</button>)}</div> : field.choices.length > 6 ? <select {...a11y(field.id)} aria-required={responseFieldRequired(current,draft,field.id,field.required)} value={draft.fields?.[field.id] ?? ''} onChange={e => changeField(field.id, e.target.value)} className={fieldClass}><option value="">Choose…</option>{field.choices.map(choice => <option key={choice}>{choice}</option>)}</select>
        : <textarea {...a11y(field.id)} aria-required={responseFieldRequired(current,draft,field.id,field.required)} rows={field.multiline ? 3 : 1} value={draft.fields?.[field.id] ?? ''} onChange={e => changeField(field.id, e.target.value)} className={fieldClass} />}{issue(field.id)}
    </div>)}
    {!custom && ['approval', 'authorization'].includes(current.request.kind) && !fields.some(f => f.id === 'evidence') && <label className="block">Approval evidence *<textarea {...a11y('evidence')} value={draft.fields?.evidence ?? ''} onChange={e => changeField('evidence', e.target.value)} className={fieldClass} />{issue('evidence')}</label>}
    {!custom && !!selectedPatch && <label className="flex items-start gap-2 rounded-lg border border-[var(--border)] p-3"><input type="checkbox" checked={!!draft.applyPatch} onChange={e => update({applyPatch: e.target.checked})} className="mt-1" />Apply the exact displayed graph patch with this answer</label>}
    {manualProof && <section className="space-y-2 rounded-lg border p-3">
      <p className="text-sm">An independent approver must sign this exact response.</p>
      <button type="button" disabled={busy || stale} onClick={() => {if (validate(false)) void challenge(decisionAnswer(current, draft));}} className="rounded border px-3 py-2">Prepare approver challenge</button>
      <label className="block">Isolated approver attestation JSON<textarea {...a11y('__attestation')} value={attestation} onChange={e => setAttestation(e.target.value)} className={fieldClass} />{issue('__attestation')}</label>
    </section>}
    <details className="rounded-lg border border-[var(--border)] p-3"><summary className="cursor-pointer text-sm font-medium">Attach evidence and advanced response options</summary><div className="mt-3 space-y-3">
      <DecisionEvidence value={draft.artifacts ?? []} onChange={artifacts => update({artifacts})} available={snapshot.artifacts ?? []} onError={onError} plan={snapshot.plan?.id ?? ''} run={run} />
      {!custom && answering && <ApprovalConditions value={draft.conditions ?? []} onChange={conditions => update({conditions, applyPatch: false})} />}
      {!custom && <label className="block"><input {...a11y('advisory')} type="checkbox" checked={draft.advisory} onChange={e => update({advisory: e.target.checked, applyPatch: false})} />Advisory guidance, not a binding requirement{issue('advisory')}</label>}
      <label className="block">Effect on the task plan<select value={draft.effects ?? 'auto'} onChange={e => update({effects: e.target.value as DecisionDraft['effects'], applyPatch: false})} className={fieldClass}><option value="auto">Prepare required task-plan changes before resuming</option><option value="no_graph_change">Explicitly confirm the current task plan remains valid</option><option value="replan">Prepare a new task plan for this answer</option></select></label>
    </div></details>
  </form>;
}
