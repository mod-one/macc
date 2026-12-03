import type {Decision,DecisionSnapshot,SupervisorResponse} from '../api/decisions';

function matchesResponse(record:SupervisorResponse,current:Decision) {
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
  const labels = {queued:'Waiting for supervisor',processing:'Supervisor processing',awaiting_approval:'Authorization required',applying:'Applying changes',applied:'Changes applied',no_change:'No effects applied',failed:'Treatment failed',superseded:'Superseded response'};
  return <details open={!!current.resolution}><summary>Response recorded, delivered, acknowledged and effects applied</summary>
    {current.resolution && <p>Response recorded. Independent verification remains a separate check.</p>}
    {responses.map(r=><section key={r.id} aria-label="Supervisor response processing" className="my-3 rounded border border-[var(--border)] p-3">
      <h4>Recipient: supervisor · {labels[r.status]}</h4>
      <dl className="grid grid-cols-2 gap-2 text-sm">
        <dt>Recorded</dt><dd>{r.recorded_at}</dd>
        <dt>Delivered to supervisor</dt><dd>{r.delivered_at??'Pending'}</dd>
        <dt>Acknowledged by supervisor</dt><dd>{r.acknowledged_at??'Pending'}</dd>
        <dt>Effects applied</dt><dd>{r.status==='no_change'?'None; verification remains separate':r.applied_at??'Not applied'}</dd>
      </dl>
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
