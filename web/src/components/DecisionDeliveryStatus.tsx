import { RetainedReviewPath } from './RetainedReviewPath';
import type {Decision,DecisionSnapshot,SupervisorResponse} from '../api/decisions';

function matchesResponse(record:Pick<SupervisorResponse,'decision_id'|'answer_version'|'original'>,current:Decision) {
  if(record.decision_id!==current.id || !current.resolution) return false;
  if(record.original) {
    const original=record.original.resolution;
    const response=current.resolution;
    return !!original && original.answered_version===response.answered_version
      && original.recorded_at===response.recorded_at && original.text===response.text
      && original.actor===response.actor && original.origin===response.origin
      && original.response_mode===response.response_mode
      && original.selected_option_id===response.selected_option_id;
  }
  // The job binds the committed response, one revision after the answered request.
  return record.answer_version===(current.resolution.answered_version!=null
    ? current.resolution.answered_version+1 : current.version);
}

export function DecisionDeliveryStatus({current,snapshot}:{current:Decision;snapshot:DecisionSnapshot}) {
  const rows=snapshot.delivery?.filter(r=>r.decisions.some(d=>d.id===current.id && d.version===current.version))??[];
  const responses=snapshot.supervisor_responses?.filter(r=>matchesResponse(r,current))??[];
  const directives=snapshot.project_instructions?.filter(d=>matchesResponse({decision_id:d.original.id,answer_version:d.version,original:d.original},current))??[];
  const plans=snapshot.project_instruction_plans?.filter(p=>directives.some(d=>d.id===p.directive_id && d.version===p.directive_version))??[];
  const labels = {queued:'Waiting for supervisor',processing:'Supervisor processing',awaiting_approval:'Authorization required',applying:'Applying changes',applied:'Changes applied',no_change:'No effects applied',failed:'Treatment failed',superseded:'Superseded response'};
  return <details open={!!current.resolution}><summary>Response recorded, delivered, acknowledged and effects applied</summary>
    {current.resolution && <p>Response recorded. Independent verification remains a separate check.</p>}
    {plans.length>0 && <section aria-label="Project instruction results" className="my-3 rounded border border-[var(--border)] p-3">
      <h4>Project instruction: {plans.length} PRD result(s)</h4>
      <p>Each plan is reviewed separately. An applied plan is not a successful verification.</p>
      <ul>{plans.map(p=><li key={`${p.directive_id}:${p.directive_version}:${p.source}`} className="my-2">
        <strong>{p.source}</strong> · {p.status.replaceAll('_',' ')}<p>{p.detail}</p>
      </li>)}</ul>
    </section>}
    {responses.map(r=><section key={r.id} aria-label="Supervisor response processing" className="my-3 rounded border border-[var(--border)] p-3">
      <h4>Recipient: supervisor · {labels[r.status]}</h4>
      {plans.some(p=>p.response_id===r.id) && <p>PRD: {plans.find(p=>p.response_id===r.id)?.source}</p>}
      <dl className="grid grid-cols-2 gap-2 text-sm">
        <dt>Recorded</dt><dd>{r.recorded_at}</dd>
        <dt>Delivered to supervisor</dt><dd>{r.delivered_at??'Pending'}</dd>
        <dt>Acknowledged by supervisor</dt><dd>{r.acknowledged_at??'Pending'}</dd>
        <dt>Effects applied</dt><dd>{r.status==='no_change'?'None; verification remains separate':r.applied_at??'Not applied'}</dd>
      </dl>
      {(r.status==='applied'||r.status==='no_change') && !r.resume?.length && <p>Worker resume not verified. Applied effects do not prove execution.</p>}
      {r.resume?.map(resume=><div key={`${resume.plan_id}:${resume.task_id}`} className="my-2" aria-label="Worker resume status">
        <p>Worker {resume.task_id} · plan v{resume.graph_version} · {resume.status.replaceAll('_',' ')}</p>
        <p>{resume.reason}</p>
        {resume.status==='needs_review' && resume.plan_id===r.plan_id && (
          <div className="break-all">
            <p>Plan {resume.plan_id} · Response {r.id}</p>
            {resume.checkpoint_id && <p>Checkpoint <code>{resume.checkpoint_id}</code></p>}
            {resume.review_sha256 && <p>SHA-256 <code>{resume.review_sha256}</code></p>}
            <RetainedReviewPath />
          </div>
        )}
        <p>Worker started: {resume.worker_started_at??'Not observed'} · Context ACK observed: {resume.acknowledged_at??'Pending'}</p>
      </div>)}
      {r.status==='queued' && <p>Waiting for supervisor processing. If it is stopped, start it explicitly; sending this response did not start it.</p>}
      {r.interpretation && <p className="whitespace-pre-wrap">Supervisor interpretation (not your original message): {r.interpretation}</p>}
      {r.detail && <p className="whitespace-pre-wrap">{r.detail}</p>}
      {r.proposal_decision_id && <p>Proposed effects decision: {r.proposal_decision_id}. Review it in the inbox.</p>}
    </section>)}
    {current.resolution?.response_mode==='custom' && responses.length===0 && <p>Supervisor processing status unavailable. Recording your response does not mean changes were applied.</p>}
    <h4>Recipient: worker · independent verification</h4>
    {rows.length===0?<p>Delivery pending · acknowledgement pending · independent check pending for this response version.</p>:
      <div className="overflow-auto"><table className="w-full text-left text-xs"><thead><tr><th>Task / phase</th><th>Current context</th><th>Delivered</th><th>ACK</th><th>Review evidence</th></tr></thead>
        <tbody>{rows.map(r=><tr key={r.task+':'+r.phase}><td>{r.task} / {r.phase}</td><td>{r.current?'Current':'Refresh required'}</td><td>{r.delivered?'Yes':'Pending'}</td><td>{r.acknowledged?'Received':'Pending'}</td><td>{r.compliance?.[current.id]?.status??'Not independently checked'} {r.compliance?.[current.id]?.evidence}</td></tr>)}</tbody>
      </table></div>}
  </details>;
}
